//! The Claude Code sandbox a lead runs in, written from its switches (D83, D89).

use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::handoff;
use crate::herd::{self, MergeGuard, Paths};
use crate::ledger::{AgentRecord, Ledger, Process, hosted_here};
use crate::private_names;
use crate::process::Procs;
use crate::spawn::SpawnRequest;
use crate::worker_sandbox::WorkerSandbox;
use crate::worktree::{same_dir, worktree_path};

/// `[lead] sandbox`: what happens to a lead whose sandbox can't start.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(serde::Serialize))]
#[serde(rename_all = "lowercase")]
pub enum SandboxMode {
    /// The lead isn't started.
    #[default]
    Require,
    /// The lead starts guarded by its tool hook alone.
    Prefer,
}

/// `[lead] unix_sockets`: the Unix sockets a lead may use besides none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(serde::Serialize))]
#[serde(rename_all = "lowercase")]
pub enum UnixSockets {
    All,
}

/// Why the sandbox can't start on this machine, and what would let it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unavailable {
    pub why: String,
    pub fix: String,
}

/// Whether a sandbox that starts keeps Unix sockets closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sockets {
    Blocked,
    /// Its seccomp filter is missing or lets a connect through.
    Open(Unavailable),
}

/// Asked with the repo of the herd whose member would run in the sandbox.
pub type Probe = fn(&Path) -> Result<Sockets, Unavailable>;

/// Why a member has no sandbox on native Windows, and where it would have one.
pub fn no_windows_sandbox() -> Unavailable {
    Unavailable {
        why: "Claude Code has no sandbox on native Windows".into(),
        fix: "run the herd in WSL2 to sandbox its members".into(),
    }
}

/// Older Claude Code prompts where these settings deny, or lets a repo's
/// settings loosen the sandbox.
const MIN_CLAUDE: [u64; 3] = [2, 1, 319];

/// The machine's answer: Claude Code new enough for these settings, and on
/// Linux and WSL2, bubblewrap and socat on PATH with bubblewrap able to make
/// a sandbox, and whether its seccomp filter blocks a Unix-socket connect.
/// macOS has its sandbox built in.
///
/// Claude Code has no way to run its own check short of starting a session,
/// so this tries what that check needs, with the `claude` found from `repo`,
/// or from a [lasting dir](crate::dirs::lasting) while that is missing.
pub fn probe(repo: &Path) -> Result<Sockets, Unavailable> {
    if cfg!(windows) {
        return Err(no_windows_sandbox());
    }
    let dir = &crate::dirs::repo_or_lasting(repo, crate::dirs::env);
    let version = output_within(
        std::process::Command::new("claude").arg("--version"),
        dir,
        PROBE_SECS,
    )
    .map_err(|e| Unavailable {
        why: format!("claude won't run: {e}"),
        fix: "install Claude Code".into(),
    })?;
    claude_new_enough(&String::from_utf8_lossy(&version.stdout))?;
    if cfg!(target_os = "macos") {
        return Ok(Sockets::Blocked);
    }
    if !cfg!(target_os = "linux") {
        return Err(Unavailable {
            why: "Claude Code's sandbox runs only on macOS, Linux and WSL2".into(),
            fix: "run leads on one of those".into(),
        });
    }
    let missing: Vec<&str> = [("bubblewrap", "bwrap"), ("socat", "socat")]
        .into_iter()
        .filter(|(_, program)| crate::on_path(program).is_none())
        .map(|(package, _)| package)
        .collect();
    if !missing.is_empty() {
        let missing = missing.join(" and ");
        return Err(Unavailable {
            why: format!("{missing} not installed"),
            fix: format!("install {missing}"),
        });
    }
    // Catches what PATH can't: WSL1, or user namespaces blocked by AppArmor or sysctl.
    let tried = output_within(
        std::process::Command::new("bwrap")
            .args(["--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc"])
            .args(["--unshare-pid", "true"]),
        dir,
        PROBE_SECS,
    );
    let fix = "run under WSL2, not WSL1, and let bubblewrap make user namespaces \
               (kernel.unprivileged_userns_clone, or an AppArmor profile for bwrap)";
    match tried {
        Ok(out) if out.status.success() => Ok(socket_filter(
            seccomp_filters(dir),
            dir,
            &std::env::temp_dir(),
        )),
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let last = stderr.lines().last().map(str::trim);
            let last = last.map_or("no message".into(), private_names::quoted);
            Err(Unavailable {
                why: format!("bubblewrap can't make a sandbox here: {last}"),
                fix: fix.into(),
            })
        }
        Err(e) => Err(Unavailable {
            why: format!("bubblewrap won't run: {e}"),
            fix: fix.into(),
        }),
    }
}

/// How the human gives Claude Code a seccomp filter where it has none.
pub const FILTER_FIX: &str = "npm install -g @anthropic-ai/sandbox-runtime";

/// How long each command the probe runs gets before it's killed.
const PROBE_SECS: u64 = 10;

/// A command that runs a program under a seccomp filter, and the program
/// that sets the filter up, as a fix names it.
struct Filter {
    program: &'static str,
    command: std::process::Command,
}

/// What one run of socat under a candidate seccomp filter showed.
#[derive(Debug, PartialEq, Eq)]
enum Tried {
    Blocked,
    ConnectedThrough,
    /// The filter failed to set itself up, socat unrun: its own error line.
    FailedSetup(String),
    /// Not a filter at all, such as a Claude Code that doesn't dispatch on `ARGV0`.
    NotAFilter,
}

/// Only socat's own denial counts as blocked: the filter's setup errors
/// (`apply-seccomp: …`) also end in `Operation not permitted`.
fn tried(succeeded: bool, stderr: &str) -> Tried {
    if let Some(line) = stderr
        .lines()
        .find(|line| line.trim_start().starts_with("apply-seccomp:"))
    {
        return Tried::FailedSetup(line.trim().into());
    }
    let socat = |said: &str| {
        stderr
            .lines()
            .any(|line| line.contains("socat[") && line.contains(said))
    };
    if succeeded && socat("successfully connected") {
        Tried::ConnectedThrough
    } else if !succeeded && socat("Operation not permitted") {
        Tried::Blocked
    } else {
        Tried::NotAFilter
    }
}

/// How the human gives the probe a temp dir it can use.
const TMP_FIX: &str = "set TMPDIR to a writable dir on a local filesystem";

/// What would let the probe's socket bind under TMPDIR, given why it didn't.
/// Rust refuses a path too long for `sun_path` itself, so that error alone is
/// an `InvalidInput` with no OS code; the OS's own `EINVAL` has one.
fn bind_fix(e: &std::io::Error) -> &'static str {
    if e.kind() == ErrorKind::InvalidInput && e.raw_os_error().is_none() {
        "set TMPDIR to a shorter path: a Unix socket's path under it is too long"
    } else {
        TMP_FIX
    }
}

/// Tries a Unix-socket connect under each of `filters` in turn, with socat,
/// which the sandbox needs anyway, from `cwd`, until one answers. The socket is
/// made under `tmp`.
fn socket_filter(filters: impl Iterator<Item = Filter>, cwd: &Path, tmp: &Path) -> Sockets {
    let open = |why: String, fix: String| Sockets::Open(Unavailable { why, fix });
    let Ok(dir) = tempfile::tempdir_in(tmp) else {
        return open(
            "no temp dir to try its seccomp filter in".into(),
            TMP_FIX.into(),
        );
    };
    let socket = dir.path().join("probe.sock");
    #[cfg(unix)]
    let bound = std::os::unix::net::UnixListener::bind(&socket);
    #[cfg(windows)]
    let bound: std::io::Result<()> = Err(crate::platform::unsupported("a Unix socket"));
    // `bound` keeps the socket listening until every filter is tried.
    if let Err(e) = &bound {
        return open(
            "no Unix socket to try its seccomp filter on".into(),
            bind_fix(e).into(),
        );
    }
    let mut failed = None;
    for Filter {
        program,
        mut command,
    } in filters
    {
        command
            .args(["socat", "-d", "-d", "-u", "OPEN:/dev/null"])
            .arg(format!("UNIX-CONNECT:{}", socket.display()));
        let result = match output_within(&mut command, cwd, PROBE_SECS) {
            Ok(out) => tried(out.status.success(), &String::from_utf8_lossy(&out.stderr)),
            Err(_) => Tried::NotAFilter,
        };
        match result {
            Tried::Blocked => return Sockets::Blocked,
            Tried::ConnectedThrough => {
                return open(
                    "its seccomp filter let a Unix-socket connect through".into(),
                    format!("update Claude Code, or {FILTER_FIX}"),
                );
            }
            Tried::FailedSetup(line) => {
                failed.get_or_insert((line, program));
            }
            Tried::NotAFilter => {}
        }
    }
    match failed {
        None => open(
            "Claude Code finds no seccomp filter to block them with".into(),
            FILTER_FIX.into(),
        ),
        Some((line, program)) => open(
            format!(
                "its seccomp filter can't set itself up: {}",
                private_names::quoted(&line)
            ),
            format!(
                "let it make user namespaces, as bubblewrap does \
                 (kernel.unprivileged_userns_clone, or an AppArmor profile for {program})"
            ),
        ),
    }
}

/// The seccomp filters Claude Code could use, looked up lazily: its native
/// binary's own, chosen by `ARGV0`, which a version manager's shim passes on,
/// then an npm install's helper where Claude Code looks for it.
fn seccomp_filters(dir: &Path) -> impl Iterator<Item = Filter> {
    let claude = crate::on_path("claude");
    let native = claude.clone().map(|claude| {
        let mut command = std::process::Command::new(claude);
        command.env("ARGV0", "apply-seccomp");
        Filter {
            program: "claude",
            command,
        }
    });
    let helpers = std::iter::once_with(move || npm_helpers(claude.as_deref(), dir)).flatten();
    native.into_iter().chain(helpers)
}

/// npm's `apply-seccomp` beside the `claude` on PATH, or in the global sandbox-runtime.
fn npm_helpers(claude: Option<&Path>, dir: &Path) -> Vec<Filter> {
    let Some(claude) = claude else {
        return vec![];
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        _ => return vec![],
    };
    let helper = Path::new("vendor/seccomp").join(arch).join("apply-seccomp");
    let package = claude
        .canonicalize()
        .ok()
        .and_then(|real| real.parent().map(Path::to_path_buf));
    let global = output_within(
        std::process::Command::new("npm").args(["root", "-g"]),
        dir,
        PROBE_SECS,
    )
    .ok()
    .filter(|out| out.status.success())
    .map(|out| PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
    .filter(|root| root.is_absolute())
    .map(|root| root.join("@anthropic-ai/sandbox-runtime"));
    package
        .into_iter()
        .flat_map(|dir| [dir.clone(), dir.join("../.."), dir.join("..")])
        .chain(global)
        .map(|dir| dir.join(&helper))
        .filter(|path| path.is_file())
        .map(|path| Filter {
            program: "apply-seccomp",
            command: std::process::Command::new(path),
        })
        .collect()
}

/// `command`'s output, with no stdin, run in `dir` and its own process group; once it,
/// or a descendant holding its output, has run `secs` seconds the group is
/// killed and this errs `TimedOut`.
fn output_within(
    command: &mut std::process::Command,
    dir: &Path,
    secs: u64,
) -> std::io::Result<std::process::Output> {
    command.current_dir(dir);
    crate::shell::run_within(command, std::time::Duration::from_secs(secs))
        .map_err(std::io::Error::other)?
        .ok_or_else(|| {
            std::io::Error::new(ErrorKind::TimedOut, format!("still running after {secs}s"))
        })
}

/// Whether one of WSL2's binfmt_misc entries for Windows programs is enabled here.
pub fn wsl_interop() -> bool {
    wsl_interop_in(Path::new("/proc/sys/fs/binfmt_misc"))
}

/// Newer WSL registers interop under suffixed names such as `WSLInterop-late`.
fn wsl_interop_in(binfmt: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(binfmt) else {
        return false;
    };
    entries.flatten().any(|entry| {
        entry
            .file_name()
            .to_string_lossy()
            .starts_with("WSLInterop")
            && std::fs::read_to_string(entry.path())
                .is_ok_and(|text| text.lines().next() == Some("enabled"))
    })
}

/// Checks `claude --version`'s output against [`MIN_CLAUDE`].
fn claude_new_enough(version: &str) -> Result<(), Unavailable> {
    let min = MIN_CLAUDE.map(|n| n.to_string()).join(".");
    let given = version.split_whitespace().next().unwrap_or_default();
    match crate::doctor::numbers(given) {
        Some(numbers) if numbers >= MIN_CLAUDE => Ok(()),
        _ => Err(Unavailable {
            why: format!(
                "Claude Code {:?} is older than {min}, or not a version",
                private_names::quoted(given)
            ),
            fix: format!("update Claude Code to {min} or later"),
        }),
    }
}

/// What loopherd keeps of a lead in its config dir, where the lead can't
/// write: its herd, the args its Claude starts with besides its settings, and
/// the `PATH` its unsandboxed watch and broker run under. `revive` trusts this
/// over the ledger, which the lead can write.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lead {
    pub herd: String,
    pub args: Vec<String>,
    /// The human's `PATH` as `lead` or `revive` last started it, less every
    /// entry the lead could plant a binary in. [`prepare`] sets it, whatever
    /// the caller passes; `None` in a record from before it was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

impl Lead {
    /// The record `prepare` kept for lead `name`, if any.
    pub fn kept(paths: &Paths, name: &str) -> Result<Option<Lead>> {
        let file = lead_file(paths, name);
        match std::fs::read_to_string(&file) {
            Ok(text) => serde_json::from_str(&text)
                .map(Some)
                // The parser's own words quote a value of the wrong type.
                .map_err(|e| match private_names::is_answering() {
                    true => anyhow::anyhow!(
                        "it isn't as loopherd writes it, at line {} column {}",
                        e.line(),
                        e.column()
                    ),
                    false => e.into(),
                })
                .with_context(|| format!("parse {}", private_names::path(&file))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("read {}", private_names::path(&file))),
        }
    }
}

fn is_not_found(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
    })
}

/// The worktree of every lead kept in loopherd's config dir, by name. A kept
/// record or herd file that can't be read is skipped: one bad file mustn't
/// stop every retire.
fn lead_worktrees(paths: &Paths) -> Vec<(String, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(paths.config_dir().join("sandbox")) else {
        return vec![];
    };
    entries
        .filter_map(|entry| {
            let file = entry.ok()?.file_name();
            let name = file.to_str()?.strip_suffix(".lead.json")?.to_string();
            let lead = Lead::kept(paths, &name).ok()??;
            let repo = herd::repo(paths, &lead.herd).ok()?;
            let worktree = worktree_path(&repo, &name);
            Some((name, worktree))
        })
        .collect()
}

/// The lead whose Claude started process `me`: an ancestor run with
/// `--settings` naming that lead's settings file, or one the ledger claims as
/// a kept lead's process, so a lead relaunched without its settings is still
/// one. Errs when an ancestor runs a lead from another config dir, which this
/// loopherd can't vouch for.
pub fn calling_lead(
    paths: &Paths,
    ledger: &dyn Ledger,
    procs: &dyn Procs,
    me: u32,
) -> Result<Option<String>> {
    let dir = paths.config_dir().join("sandbox");
    // Unreadable, it leaves the command line to tell.
    let entries = hosted_here(ledger.entries().unwrap_or_default(), ledger.host());
    let claimed: Vec<(String, Process)> = (entries.into_iter())
        .filter(|(name, lead)| !lead.retired && lead.is_lead() && lead_file(paths, name).is_file())
        .filter_map(|(name, lead)| Some((name, lead.process?)))
        .collect();
    let mut pid = procs.parent(me);
    while let Some(p) = pid.filter(|&p| p > 1) {
        let settings = procs.cmdline(p).into_iter().flat_map(|args| {
            args.windows(2)
                .filter(|pair| pair[0] == "--settings")
                .map(|pair| PathBuf::from(&pair[1]))
                .collect::<Vec<_>>()
        });
        for file in settings {
            let Some((at, name)) = lead_of_settings(&file) else {
                continue;
            };
            // A sandboxed worker's settings sit beside the leads'.
            if at.join(format!("{name}.member.json")).is_file() {
                continue;
            }
            if at == dir {
                return Ok(Some(name));
            }
            if at.join(format!("{name}.lead.json")).is_file() {
                let lead = match private_names::is_answering() {
                    // This ledger can't tell whether another loopherd's lead is a private one.
                    true => "a lead from another config dir".into(),
                    false => format!("lead {name} from {}", at.display()),
                };
                bail!(
                    "refused: an ancestor Claude runs {lead}, not from this loopherd's config \
                     dir {}",
                    paths.config_dir().display()
                );
            }
        }
        let started = procs.start(p);
        if let Some((name, _)) = claimed
            .iter()
            .find(|(_, process)| process.pid == p && Some(process.start) == started)
        {
            return Ok(Some(name.clone()));
        }
        pid = procs.parent(p);
    }
    Ok(None)
}

/// The first `PATH` entry that would let a lead choose which `loopherd` runs:
/// empty or relative (resolved from its cwd), or inside a dir it can write.
fn plantable_path_entry(path: Option<&std::ffi::OsStr>, writable: &[&Path]) -> Option<String> {
    std::env::split_paths(path?).find_map(|dir| {
        if dir.as_os_str().is_empty() {
            Some("an empty entry".to_string())
        } else if dir.is_relative() {
            Some(format!("the relative entry {}", dir.display()))
        } else {
            let inside = writable.iter().find(|w| within(&dir, w))?;
            Some(format!("{}, inside {}", dir.display(), inside.display()))
        }
    })
}

/// `path` less every entry a lead could plant a binary in: those
/// [`plantable_path_entry`] names, and any in the temp dir or, on Unix, under
/// a world-writable dir, such as its sandbox's temp dir, judged as written,
/// where it resolves, at each link on the way and at each dir a `..` leaves;
/// and any not UTF-8. Native Windows has no mode bits to read, and a lead
/// there runs unsandboxed, so it judges each entry as written alone, missing
/// another spelling of the same dir (a short name, a junction). `None`
/// when unset or when no entry is left, since an empty `PATH` searches the cwd.
fn recorded_path(path: Option<&std::ffi::OsStr>, writable: &[&Path]) -> Option<String> {
    let temp = std::env::temp_dir();
    let off_limits: Vec<PathBuf> = writable
        .iter()
        .copied()
        .chain([temp.as_path()])
        .flat_map(|dir| [dir.to_path_buf(), real_path(dir)])
        .collect();
    let reachable = |at: &Path| off_limits.iter().any(|w| within(at, w));
    let kept: Vec<String> = std::env::split_paths(path?)
        .filter(|dir| plantable_path_entry(Some(dir.as_os_str()), writable).is_none())
        .filter(|dir| match cfg!(windows) {
            true => !reachable(dir),
            false => path_walk(dir).is_some_and(|points| {
                std::iter::once(dir.as_path())
                    .chain(points.iter().map(PathBuf::as_path))
                    .all(|at| !reachable(at) && !under_world_writable(at))
            }),
        })
        .filter_map(|dir| dir.into_os_string().into_string().ok())
        .collect();
    let joined = std::env::join_paths(&kept).ok()?.into_string().ok()?;
    (!kept.is_empty()).then_some(joined)
}

/// Whether `dir` is `root` or inside it; on Windows, whatever their case.
fn within(dir: &Path, root: &Path) -> bool {
    #[cfg(windows)]
    {
        let lower = |p: &Path| PathBuf::from(p.to_string_lossy().to_lowercase());
        lower(dir).starts_with(lower(root))
    }
    #[cfg(unix)]
    dir.starts_with(root)
}

/// Every place entry `dir` passes through: where it lands, with its symlinks
/// resolved one component at a time, where each link it follows sits and
/// each dir a `..` leaves, since whoever can write there can repoint what
/// comes next. `None` past a link loop or a `..` out of a dir that doesn't exist.
fn path_walk(dir: &Path) -> Option<Vec<PathBuf>> {
    fn walk(dir: &Path, points: &mut Vec<PathBuf>, links: &mut usize) -> Option<PathBuf> {
        use std::path::Component;
        let mut at = PathBuf::from("/");
        for component in dir.components() {
            match component {
                Component::RootDir | Component::CurDir => {}
                Component::ParentDir if at.exists() => {
                    points.push(at.clone());
                    at.pop();
                }
                Component::Normal(name) => {
                    let next = at.join(name);
                    let is_link = next
                        .symlink_metadata()
                        .is_ok_and(|m| m.file_type().is_symlink());
                    if !is_link {
                        at = next;
                        continue;
                    }
                    if *links >= 40 {
                        return None;
                    }
                    *links += 1;
                    points.push(next.clone());
                    at = walk(&at.join(std::fs::read_link(&next).ok()?), points, links)?;
                }
                Component::ParentDir | Component::Prefix(_) => return None,
            }
        }
        Some(at)
    }
    let mut points = vec![];
    let end = walk(dir, &mut points, &mut 0)?;
    points.push(end);
    Some(points)
}

/// Whether a dir anyone may write holds `dir`.
#[cfg(unix)]
fn under_world_writable(dir: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    dir.ancestors().any(|d| {
        d.metadata()
            .is_ok_and(|m| m.permissions().mode() & 0o002 != 0)
    })
}

#[cfg(windows)]
fn under_world_writable(_: &Path) -> bool {
    false
}

/// The sandbox dir and lead name a lead's settings file `file` names.
fn lead_of_settings(file: &Path) -> Option<(PathBuf, String)> {
    let name = file.file_name()?.to_str()?.strip_suffix(".json")?;
    let at = file.parent()?;
    let is_settings = at.file_name()? == "sandbox"
        && ![".lead", ".mcp", ".member"]
            .iter()
            .any(|suffix| name.ends_with(suffix));
    is_settings.then(|| (at.to_path_buf(), name.to_string()))
}

/// Where a member's git would run, and how refusals name it.
struct Placement<'a> {
    subject: String,
    name: &'a str,
    /// The lead whose own worktree this may be: a lead's own ledger entry.
    own_lead: Option<&'a str>,
    herd: Option<&'a str>,
    repo: &'a Path,
    worktree: Option<&'a Path>,
    branch: Option<&'a str>,
}

/// Checks a ledger entry, which any lead can write, before loopherd runs git
/// outside the sandbox on its repo and worktree.
pub struct Guard {
    paths: Paths,
    /// The lead whose sandboxed Claude runs this loopherd, if one does.
    caller: Option<String>,
    /// The caller's herd, when it runs on another machine, which keeps its launch record.
    elsewhere_in: Option<String>,
}

impl Guard {
    pub fn new(paths: Paths, caller: Option<String>) -> Guard {
        Guard {
            paths,
            caller,
            elsewhere_in: None,
        }
    }

    /// The guard on what `lead`, running on another machine, asked this one to do in `herd`.
    pub fn for_lead_elsewhere(paths: Paths, lead: String, herd: String) -> Guard {
        Guard {
            paths,
            caller: Some(lead),
            elsewhere_in: Some(herd),
        }
    }

    /// Removes a retired lead's MCP config, and its settings once `ended`
    /// says its Claude has, so a running Claude keeps its sandbox; a
    /// sandboxed worker's settings, MCP config and kept record, once ended. A lead caller
    /// removes no lead's files: it could have forged the entry. Returns a
    /// line per file removed or failed.
    pub fn forget_launch(&self, record: &AgentRecord, ended: bool) -> Vec<String> {
        let name = record.name.as_str();
        // A lead can't write the config dir, so a member record there is no forgery of its.
        let member = crate::worker_sandbox::member_file(&self.paths, name);
        if member.is_file() {
            let files = [
                settings_file(&self.paths, name),
                mcp_file(&self.paths, name),
                member,
            ];
            return match ended {
                true => removed(files),
                false => vec![],
            };
        }
        if self.caller.is_some() {
            return vec![];
        }
        // A plain spawn may reuse a retired lead's name, whose files outlive a plain retire.
        if !record.may_be_lead() || !lead_file(&self.paths, name).is_file() {
            return vec![];
        }
        let mcp = mcp_file(&self.paths, name);
        let settings = ended.then(|| settings_file(&self.paths, name));
        removed(std::iter::once(mcp).chain(settings))
    }

    /// Why the lead running this loopherd, if one does, may not act on
    /// `record` at all: it isn't a member of the lead's own herd.
    pub fn caller_refusal(&self, record: &AgentRecord) -> Result<Option<String>> {
        self.herd_refusal(&record.name, record.herd.as_deref())
    }

    fn herd_refusal(&self, name: &str, herd: Option<&str>) -> Result<Option<String>> {
        let Some(caller) = &self.caller else {
            return Ok(None);
        };
        let own = match &self.elsewhere_in {
            Some(herd) => Some(herd.clone()),
            None => Lead::kept(&self.paths, caller)?.map(|lead| lead.herd),
        };
        Ok((own.is_none() || herd != own.as_deref()).then(|| {
            let caller = private_names::member(caller);
            format!("{name} isn't a member of {caller}'s herd, and {caller} runs this loopherd")
        }))
    }

    /// Why loopherd won't run git on `record`'s repo, its worktree, or the
    /// worktree its branch would be given, if it won't. A herd's member must
    /// be in its herd's repo, and when a lead runs this, its worktree must sit
    /// beside the herd's other worktrees. An entry whose herd file is gone is
    /// the human's to act on, as a hand-spawned one. No entry may name another lead's
    /// worktree, or a repo in a lead's worktree or the state dir, where a lead
    /// could have written its git config.
    pub fn path_refusal(&self, record: &AgentRecord) -> Result<Option<String>> {
        self.placement_refusal(&Placement {
            subject: format!("{}'s ledger entry", record.name),
            name: &record.name,
            own_lead: Some(&record.name),
            herd: record.herd.as_deref(),
            repo: &record.repo,
            worktree: record.worktree.as_deref(),
            branch: record.branch.as_deref(),
        })
    }

    /// [`Guard::path_refusal`] for the member `req` would spawn, at the
    /// worktree it would get, which may be an existing one for its branch.
    /// A lead may reuse an existing worktree only when an entry of its herd
    /// in `ledger`, hosted here, records it.
    pub fn spawn_refusal(&self, req: &SpawnRequest, ledger: &dyn Ledger) -> Result<Option<String>> {
        let placed = |worktree| Placement {
            subject: format!("adding {}", req.name),
            name: &req.name,
            own_lead: None,
            herd: req.member_of.as_ref().map(|m| m.herd.as_str()),
            repo: &req.repo,
            worktree,
            branch: req.branch(),
        };
        // Finding an existing worktree runs git, so the repo is checked first.
        if let Some(why) = self.placement_refusal(&placed(None))? {
            return Ok(Some(why));
        }
        let worktree = req.planned_worktree()?;
        if let Some(why) = self.placement_refusal(&placed(worktree.as_deref()))? {
            return Ok(Some(why));
        }
        let reused = worktree.filter(|w| self.for_lead() && w.exists());
        let (Some(worktree), Some(herd)) = (reused, &req.member_of) else {
            return Ok(None);
        };
        let entries = hosted_here(ledger.entries()?, ledger.host());
        let mut at_worktree = entries.values().filter(|entry| {
            entry
                .worktree
                .as_deref()
                .is_some_and(|w| same_dir(w, &worktree))
        });
        let own = |entry: &&AgentRecord| entry.herd.as_deref() == Some(herd.herd.as_str());
        if let Some(holder) = at_worktree.clone().find(|e| !e.retired && !own(e)) {
            let of = holder.herd.as_deref().map_or("no herd's".into(), |h| {
                format!("herd {}'s", private_names::herd(h))
            });
            return Ok(Some(format!(
                "adding {} would reuse worktree {}, which {of} {} holds",
                req.name,
                private_names::path(&worktree),
                private_names::member(&holder.name)
            )));
        }
        Ok((!at_worktree.any(|e| own(&e))).then(|| {
            format!(
                "adding {} would reuse worktree {}, which no ledger entry of herd {} records",
                req.name,
                worktree.display(),
                herd.herd
            )
        }))
    }

    fn placement_refusal(&self, placed: &Placement) -> Result<Option<String>> {
        let Placement {
            subject,
            name,
            own_lead,
            herd,
            repo: member_repo,
            worktree,
            branch,
        } = placed;
        if let Some(why) = self.herd_refusal(name, *herd)? {
            return Ok(Some(why));
        }
        let leads = lead_worktrees(&self.paths);
        let writable = leads
            .iter()
            .map(|(_, worktree)| worktree.as_path())
            .chain([self.paths.state.as_path()]);
        let inside = |path: &Path, dir: &Path| {
            let real = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
            real(path).starts_with(real(dir))
        };
        if let Some(dir) = writable.into_iter().find(|dir| inside(member_repo, dir)) {
            return Ok(Some(format!(
                "{subject} names repo {}, inside {}, which a lead can write",
                member_repo.display(),
                private_names::path(dir)
            )));
        }
        let branch_path = branch
            .filter(|b| !b.is_empty())
            .map(|b| worktree_path(member_repo, b));
        for path in worktree.iter().copied().chain(branch_path.as_deref()) {
            if let Some((lead, _)) = leads.iter().find(|(lead, worktree)| {
                Some(lead.as_str()) != *own_lead && same_dir(path, worktree)
            }) {
                return Ok(Some(format!(
                    "{subject} names lead {}'s worktree {}",
                    private_names::member(lead),
                    private_names::path(path)
                )));
            }
        }
        let Some(herd) = herd else {
            return Ok(None);
        };
        let repo = match herd::repo(&self.paths, herd) {
            Err(err) if !self.for_lead() && is_not_found(&err) => return Ok(None),
            found => found.with_context(|| {
                format!("herd {herd}'s file names no repo to check {subject} against")
            })?,
        };
        if !same_dir(member_repo, &repo) {
            return Ok(Some(format!(
                "{subject} names repo {}, not herd {herd}'s {}",
                member_repo.display(),
                repo.display()
            )));
        }
        // ensure_worktree reuses a branch's worktree wherever the human made it.
        if !self.for_lead() {
            return Ok(None);
        }
        let beside = worktree_path(&repo, "x");
        let in_place = |worktree: &Path| {
            worktree.file_name().is_some()
                && worktree
                    .parent()
                    .zip(beside.parent())
                    .is_some_and(|(a, b)| same_dir(a, b))
        };
        if let Some(worktree) = worktree.filter(|w| !in_place(w)) {
            return Ok(Some(format!(
                "{subject} names worktree {}, which isn't beside herd {herd}'s \
                 worktrees in {}",
                worktree.display(),
                beside.parent().unwrap_or(&repo).display()
            )));
        }
        Ok(None)
    }

    /// Claude Code's trust in the clones loopherd made.
    pub fn trust(&self) -> crate::trust::Trust {
        crate::trust::Trust::of(&self.paths)
    }

    /// Whether a lead runs this loopherd.
    pub fn for_lead(&self) -> bool {
        self.caller.is_some()
    }
}

/// Removes each of `files`, a line per file removed or failed.
fn removed(files: impl IntoIterator<Item = PathBuf>) -> Vec<String> {
    files
        .into_iter()
        .filter_map(|file| match std::fs::remove_file(&file) {
            Ok(()) => Some(format!("removed {}", file.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => Some(format!("warning: kept {}: {e}", file.display())),
        })
        .collect()
}

/// The files [`prepare`] keeps for lead `name`.
pub fn launch_files(paths: &Paths, name: &str) -> [PathBuf; 3] {
    [
        lead_file(paths, name),
        mcp_file(paths, name),
        settings_file(paths, name),
    ]
}

/// How a lead's Claude is started.
pub enum Launch {
    Sandboxed {
        settings: PathBuf,
        /// What loosens it: the human's own settings under `prefer`, or its herd's
        /// `unix_sockets` or `weaker_network_isolation`.
        warnings: Vec<String>,
        /// Why it can't block Unix sockets, started so under `prefer`.
        sockets_unblocked: Option<String>,
        mcp: PathBuf,
    },
    /// `prefer`, with why the sandbox can't start, and the args that may loosen it.
    HookOnly {
        why: String,
        /// Its permission rules, on native Windows, where no sandbox ever starts.
        settings: Option<PathBuf>,
        warnings: Vec<String>,
        mcp: PathBuf,
        /// [`built_in_mcp_denies`], for its command line when it has no settings.
        denied: [&'static str; 2],
    },
}

impl Launch {
    pub fn args(&self) -> Vec<String> {
        let (settings, mcp) = match self {
            Launch::Sandboxed { settings, mcp, .. } => (Some(settings), mcp),
            Launch::HookOnly { settings, mcp, .. } => (settings.as_ref(), mcp),
        };
        let mut args: Vec<String> = settings
            .map(|file| vec!["--settings".into(), file.display().to_string()])
            .unwrap_or_default();
        args.extend([
            "--strict-mcp-config".into(),
            "--mcp-config".into(),
            mcp.display().to_string(),
        ]);
        if let Launch::HookOnly {
            settings: None,
            denied,
            ..
        } = self
        {
            args.push(disallow_flag(denied));
        }
        args
    }

    /// Why the lead runs without its sandbox, if it does.
    pub fn hook_only(&self) -> Option<&str> {
        match self {
            Launch::Sandboxed { .. } => None,
            Launch::HookOnly { why, .. } => Some(why),
        }
    }

    /// Why the lead's sandbox can't block Unix sockets, if it can't.
    pub fn sockets_unblocked(&self) -> Option<&str> {
        match self {
            Launch::Sandboxed {
                sockets_unblocked, ..
            } => sockets_unblocked.as_deref(),
            Launch::HookOnly { .. } => None,
        }
    }

    /// The warnings the start carries: why it's hook-only, or what loosens its sandbox.
    pub fn warnings(&self, name: &str) -> Vec<String> {
        match self {
            Launch::Sandboxed { warnings, .. } => warnings.clone(),
            Launch::HookOnly { why, warnings, .. } => {
                [vec![hook_only_warning(name, why)], warnings.clone()].concat()
            }
        }
    }
}

/// Whether lead `name`'s herd opts it into every Unix socket.
pub fn sockets_open(paths: &Paths, herd: &str) -> Result<bool> {
    Ok(herd::lead_unix_sockets(paths, herd)? == Some(UnixSockets::All))
}

pub fn sockets_open_warning(name: &str, herd: &str) -> String {
    format!(
        "{name}'s sandbox lets it use any Unix socket, as herd {herd}'s [lead] unix_sockets = \
         \"all\" says, which reopens the herdr socket, your ssh agent and WSL2's Windows \
         interop to it"
    )
}

pub fn weaker_network_warning(name: &str, herd: &str) -> String {
    format!(
        "{name}'s sandbox lets it reach macOS's certificate service, com.apple.trustd.agent, as \
         herd {herd}'s [lead] weaker_network_isolation = true says, which could carry data out \
         past its network checks"
    )
}

pub fn sockets_unblocked_warning(name: &str, why: &str) -> String {
    format!(
        "{name}'s sandbox can't block Unix sockets ({why}), so herdr, your ssh agent and \
         WSL2's Windows interop stay open to it"
    )
}

/// A Windows lead started without its settings, which hold its permission rules
/// and name it to its loopherd commands.
pub fn without_settings_warning(name: &str) -> String {
    format!(
        "{name} was started without its settings, so its permission rules don't hold and its \
         loopherd commands skip its broker"
    )
}

pub fn hook_only_warning(name: &str, why: &str) -> String {
    format!("{name} runs without its sandbox ({why}), guarded by its tool hook alone")
}

/// Keeps `lead` in loopherd's config dir and writes its settings there from
/// its herd's `[lead]`; the settings keep it from writing either. Fails under
/// `require` when `probe` says the sandbox can't start, and for args that
/// pass their own `--settings`, which would displace or double the lead's.
/// `lead`'s args are fresh from its herd file and the command line.
pub fn prepare(
    paths: &Paths,
    name: &str,
    lead: &Lead,
    probe: impl Fn() -> Result<Sockets, Unavailable>,
) -> Result<Launch> {
    start(
        paths,
        name,
        lead,
        &probe,
        ArgsFrom::Fresh,
        std::env::var_os("PATH").as_deref(),
    )
}

/// [`prepare`] for a lead resuming with the args it was started with.
/// `probe` is asked at most once, and only for a lead that gets that far.
pub fn prepare_kept(
    paths: &Paths,
    name: &str,
    lead: &Lead,
    probe: &dyn Fn() -> Result<Sockets, Unavailable>,
) -> Result<Launch> {
    start(
        paths,
        name,
        lead,
        probe,
        ArgsFrom::Kept,
        std::env::var_os("PATH").as_deref(),
    )
}

/// Where the args a lead is judged by come from.
#[derive(Clone, Copy)]
enum ArgsFrom {
    /// Its herd file's, then the command line's, as `lead` starts it.
    Fresh,
    /// Kept from when it was started, as `revive` and `restart` find it.
    Kept,
}

/// Where the args ahead of a lead's command-line args came from.
pub enum Prefix<'a> {
    /// Herd `herd`'s shared args, which its workers take too.
    HerdArgs(&'a str, &'a [String]),
    /// Its herd's own `[lead].args`.
    LeadArgs(&'a [String]),
}

/// Why `args` pass each flag loopherd's launch of lead `name` takes, refused
/// under every mode. `prefix` is where the args ahead of the command line's
/// came from; `None` when that isn't known.
pub fn launch_flag_refusals(name: &str, args: &[String], prefix: Option<Prefix>) -> Vec<String> {
    let drop = |flag: &str| {
        let Some(prefix) = &prefix else {
            return "drop it from [lead].args, the herd's args and the command line".into();
        };
        let configured = match prefix {
            Prefix::HerdArgs(_, args) | Prefix::LeadArgs(args) => *args,
        };
        let command_line = &args[configured.len().min(args.len())..];
        let on_command_line = launch_flags_in(command_line).contains(&flag);
        if !launch_flags_in(configured).contains(&flag) {
            return "drop it from the command line".into();
        }
        match (prefix, on_command_line) {
            (Prefix::HerdArgs(herd, _), true) => format!(
                "{}, and drop it from the command line",
                herd_args_fix(herd, "it")
            ),
            (Prefix::HerdArgs(herd, _), false) => herd_args_fix(herd, "it"),
            (Prefix::LeadArgs(_), true) => "drop it from [lead].args and the command line".into(),
            (Prefix::LeadArgs(_), false) => "drop it from [lead].args".into(),
        }
    };
    launch_flags_in(args)
        .into_iter()
        .map(|flag| launch_flag_refusal(name, flag, &drop(flag), "[lead]"))
        .collect()
}

/// Which of loopherd's own launch flags `args` pass.
pub fn launch_flags_in(args: &[String]) -> Vec<&'static str> {
    ["--settings", "--mcp-config", "--strict-mcp-config"]
        .into_iter()
        .filter(|flag| {
            args.iter()
                .any(|a| a == flag || a.starts_with(&format!("{flag}=")))
        })
        .collect()
}

/// Why member `name` can't pass `flag`, with how to `drop` it; `table` is
/// the herd file table whose `mcp_servers` names its servers.
pub fn launch_flag_refusal(name: &str, flag: &str, drop: &str, table: &str) -> String {
    match flag {
        "--settings" => format!(
            "{name}'s args pass --settings, which its sandbox's settings file takes; {drop}, \
             and put those settings in ~/.claude/settings.json"
        ),
        _ => format!(
            "{name}'s args pass {flag}, which its launch takes; {drop}, and name the servers \
             it may use in {table} mcp_servers"
        ),
    }
}

/// The warnings `lead`'s fresh args start it with, failing where they'd
/// refuse its start, as `lead --dry-run` checks them.
pub fn fresh_arg_warnings(paths: &Paths, name: &str, lead: &Lead) -> Result<Vec<String>> {
    arg_warnings(paths, name, lead, ArgsFrom::Fresh)
}

fn arg_warnings(paths: &Paths, name: &str, lead: &Lead, from: ArgsFrom) -> Result<Vec<String>> {
    let configured = match from {
        ArgsFrom::Fresh => Some(herd::lead_args(paths, &lead.herd)?),
        ArgsFrom::Kept => None,
    };
    let prefix = configured.as_ref().map(|(args, shared)| match shared {
        true => Prefix::HerdArgs(&lead.herd, args),
        false => Prefix::LeadArgs(args),
    });
    if let Some(why) = launch_flag_refusals(name, &lead.args, prefix)
        .into_iter()
        .next()
    {
        bail!(why);
    }
    let configured = configured
        .as_ref()
        .map(|(args, shared)| (args.as_slice(), *shared));
    let disallowed = disallowed_args(&lead.herd, &lead.args, configured);
    if let Some(refusal) = disallowed_refusal(paths, name, &lead.herd, &disallowed, from)? {
        return Err(refusal);
    }
    Ok(disallowed
        .iter()
        .map(|arg| disallowed_warning(name, &arg.line))
        .collect())
}

fn start(
    paths: &Paths,
    name: &str,
    lead: &Lead,
    probe: &dyn Fn() -> Result<Sockets, Unavailable>,
    from: ArgsFrom,
    path: Option<&std::ffi::OsStr>,
) -> Result<Launch> {
    let arg_warnings = arg_warnings(paths, name, lead, from)?;
    let (_, mode) = herd::lead_sandbox(paths, &lead.herd)?;
    refuse_on_windows(paths, name, &lead.herd)?;
    let dir = paths.config_dir().join("sandbox");
    let mcp = mcp_file(paths, name);
    let mcp_text = serde_json::to_string_pretty(&mcp_config(paths, name, &lead.herd)?)? + "\n";
    let denied = built_in_mcp_denies(paths, &lead.herd)?;
    let keep_launch = || -> Result<()> {
        std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
        let worktree = worktree_path(&herd::repo(paths, &lead.herd)?, name);
        let kept = Lead {
            path: recorded_path(path, &[worktree.as_path(), paths.state.as_path()]),
            ..lead.clone()
        };
        let set = |path: &Option<String>| path.clone().filter(|p| !p.is_empty());
        let _keeping = crate::broker::hold_keep(paths, name)?;
        // An unreadable record hides the PATH the broker serves, so it owes a restart too.
        let changed = match Lead::kept(paths, name) {
            Ok(before) => before.is_some_and(|before| set(&before.path) != set(&kept.path)),
            Err(_) => true,
        };
        // Owed before the new PATH is kept, so a caller killed before restarting the broker still owes it.
        let kept_path = set(&kept.path);
        if changed {
            crate::broker::owe_restart(paths, name, kept_path.as_deref())?;
        } else {
            crate::broker::owe_restart_for_kept(paths, name, kept_path.as_deref())?;
        }
        // Replaced whole, so a keep killed or failing here leaves the old record readable.
        let record = serde_json::to_string_pretty(&kept)? + "\n";
        crate::broker::write_replacing(&lead_file(paths, name), &record)?;
        write_private(&mcp, &mcp_text).with_context(|| format!("write {}", mcp.display()))
    };
    if paths.native_windows {
        create_state(paths, name)?;
        let own = settings(paths, name, &lead.herd)?;
        keep_launch()?;
        let file = settings_file(paths, name);
        let text = serde_json::to_string_pretty(&own)? + "\n";
        write_private(&file, &text).with_context(|| format!("write {}", file.display()))?;
        return Ok(Launch::HookOnly {
            why: no_windows_sandbox().why,
            settings: Some(file),
            warnings: arg_warnings,
            mcp,
            denied,
        });
    }
    let by_credentials = herd::merge_guard(paths, &lead.herd)? == Some(MergeGuard::Credentials);
    let sockets = probe();
    if let Err(Unavailable { why, fix }) = sockets.clone() {
        if by_credentials {
            return Err(credentials_refusal(
                name,
                &format!(
                    "its sandbox can't start ({why}), and without it the lead could read your \
                     GitHub credentials; {fix}, or set [lead] merge_guard = \"hook\" in herd {}",
                    lead.herd
                ),
            ));
        }
        return match mode {
            SandboxMode::Prefer => keep_launch().map(|()| Launch::HookOnly {
                why,
                settings: None,
                warnings: arg_warnings,
                mcp,
                denied,
            }),
            SandboxMode::Require => Err(refusal(
                name,
                &lead.herd,
                &format!("its sandbox can't start: {why}; {fix}"),
            )),
        };
    }
    let mut sockets_unblocked = None;
    if let Ok(Sockets::Open(Unavailable { why, fix })) = sockets
        && !sockets_open(paths, &lead.herd)?
    {
        let herd = &lead.herd;
        match when_loosened(paths, herd)? {
            WhenLoosened::Warn => sockets_unblocked = Some((why, fix)),
            WhenLoosened::Refuse => bail!(
                "{name} can't run sandboxed: its sandbox can't block Unix sockets: {why}; \
                 {fix}, or set [lead] sandbox = \"prefer\" in herd {herd} to start it with \
                 them open"
            ),
            WhenLoosened::RefuseForCredentials => {
                return Err(credentials_refusal(
                    name,
                    &format!(
                        "its sandbox can't block Unix sockets ({why}), so it could use your ssh \
                         agent; {fix}, or set [lead] merge_guard = \"hook\" in herd {herd}"
                    ),
                ));
            }
        }
    }
    let repo = herd::repo(paths, &lead.herd)?;
    let worktree = worktree_path(&repo, name);
    let writable = [worktree.as_path(), paths.state.as_path()];
    if let Some(entry) = plantable_path_entry(path, &writable) {
        bail!(
            "{name} can't start: PATH has {entry}, where it could plant the loopherd its \
             watch runs outside its sandbox; drop that entry from PATH"
        );
    }
    // Before its settings, which name what it makes.
    create_state(paths, name)?;
    let own = settings(paths, name, &lead.herd)?;
    let loosened = loosenings(
        &paths.user_claude_dirs(),
        &paths.home,
        &worktree,
        linked_from(&worktree, &repo),
        &own,
    );
    if let Some(refusal) = loosened_refusal(paths, name, &lead.herd, &loosened)? {
        return Err(refusal);
    }
    let exposure = pinned_exposure(paths, Some(&own), &worktree);
    if let Some(why) = &exposure {
        let why = format!("{why}; move herd {}'s repo out of it", lead.herd);
        if let Some(refusal) = refusal_by_mode(paths, name, &lead.herd, &why)? {
            return Err(refusal);
        }
    }
    keep_launch()?;
    let file = settings_file(paths, name);
    let text = serde_json::to_string_pretty(&own)? + "\n";
    write_private(&file, &text).with_context(|| format!("write {}", file.display()))?;
    let mut warnings: Vec<String> = loosened
        .iter()
        .map(|line| loosened_warning(name, line))
        .chain(arg_warnings)
        .collect();
    if sockets_open(paths, &lead.herd)? {
        warnings.push(sockets_open_warning(name, &lead.herd));
    }
    if herd::lead_weaker_network_isolation(paths, &lead.herd)? {
        warnings.push(weaker_network_warning(name, &lead.herd));
    }
    if let Some((why, fix)) = &sockets_unblocked {
        warnings.push(format!("{}; {fix}", sockets_unblocked_warning(name, why)));
    }
    if let Some(why) = exposure {
        warnings.push(format!(
            "{name}'s sandbox can't keep it out of herd {}'s other worktrees: {why}; move the \
             repo out of it",
            lead.herd
        ));
    }
    Ok(Launch::Sandboxed {
        settings: file,
        warnings,
        sockets_unblocked: sockets_unblocked.map(|(why, _)| why),
        mcp,
    })
}

/// The deny rules that keep Claude Code's built-in MCP tools from a lead, which
/// `--strict-mcp-config` doesn't: it drops only configured servers (D490).
/// Denying `Artifact` keeps the `claude-artifacts` server from being added.
const BUILT_IN_MCP_DENIES: [&str; 2] = ["Artifact", "mcp__*"];

/// [`BUILT_IN_MCP_DENIES`] for a lead whose herd names servers: a deny outranks
/// any allow, so `mcp__*` would take those too.
const BUILT_IN_MCP_DENIES_BESIDE_NAMED: [&str; 2] = ["Artifact", "mcp__easel"];

fn built_in_mcp_denies(paths: &Paths, herd: &str) -> Result<[&'static str; 2]> {
    Ok(match herd::lead_mcp_servers(paths, herd)?.is_empty() {
        true => BUILT_IN_MCP_DENIES,
        false => BUILT_IN_MCP_DENIES_BESIDE_NAMED,
    })
}

/// The `denied` rules as one arg, which [`lead_args_before_launch`] drops.
fn disallow_flag(denied: &[&str]) -> String {
    format!("--disallowedTools={}", denied.join(","))
}

/// The only MCP servers lead `name` gets, by `--strict-mcp-config`: those its
/// herd's `[lead] mcp_servers` names, from the human's user scope in
/// their `.claude.json`. Local and project scope are the repo's, which members
/// and the lead can write.
fn mcp_config(paths: &Paths, name: &str, herd: &str) -> Result<Value> {
    let wanted = herd::lead_mcp_servers(paths, herd)?;
    user_scope_mcp_config(paths, &wanted)?.map_err(|server| {
        anyhow::anyhow!(unknown_mcp_server(
            paths, name, herd, "[lead]", &server, "a lead"
        ))
    })
}

/// An `--mcp-config` holding only the `wanted` servers, from the human's
/// user scope; `Err` names the first one it doesn't configure.
pub fn user_scope_mcp_config(
    paths: &Paths,
    wanted: &[String],
) -> Result<std::result::Result<Value, String>> {
    let mut servers = serde_json::Map::new();
    if wanted.is_empty() {
        return Ok(Ok(json!({"mcpServers": servers})));
    }
    let configured = user_mcp_servers(paths)?;
    for server in wanted {
        let Some(found) = configured.get(server) else {
            return Ok(Err(server.clone()));
        };
        servers.insert(server.clone(), found.clone());
    }
    Ok(Ok(json!({"mcpServers": servers})))
}

/// Why member `name` can't start with `server`, which herd `herd`'s `table`
/// names and the human's user scope doesn't configure.
pub fn unknown_mcp_server(
    paths: &Paths,
    name: &str,
    herd: &str,
    table: &str,
    server: &str,
    whom: &str,
) -> String {
    format!(
        "{name} can't start: herd {herd}'s {table} mcp_servers names {server:?}, which {} \
         doesn't configure in your user scope; add it with claude mcp add --scope user, or \
         drop it from mcp_servers (local and project scopes, claude.ai connectors and \
         plugins' servers can't be given to {whom})",
        user_mcp_file(paths).display()
    )
}

/// The `--mcp-config` file a sandboxed member's Claude is started with.
pub fn mcp_file(paths: &Paths, name: &str) -> PathBuf {
    paths
        .config_dir()
        .join("sandbox")
        .join(format!("{name}.mcp.json"))
}

pub fn user_mcp_file(paths: &Paths) -> PathBuf {
    paths.claude_json.clone()
}

/// The MCP servers the human's user scope configures, by name; none when
/// its `.claude.json` is missing.
pub fn user_mcp_servers(paths: &Paths) -> Result<serde_json::Map<String, Value>> {
    let file = user_mcp_file(paths);
    let config: Value = match std::fs::read_to_string(&file) {
        Ok(text) => {
            serde_json::from_str(&text).with_context(|| format!("parse {}", file.display()))?
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Value::Null,
        Err(e) => return Err(e).with_context(|| format!("read {}", file.display())),
    };
    Ok(match &config["mcpServers"] {
        Value::Object(servers) => servers.clone(),
        _ => serde_json::Map::new(),
    })
}

/// What the human's own Claude settings loosen in lead `name`'s sandbox, one
/// line per key, each naming its file.
/// A lead whose own settings can't be built is judged against none, so a
/// failure to build them doesn't hide these.
pub fn loosened(paths: &Paths, name: &str, herd: &str) -> Result<Vec<String>> {
    let own = settings(paths, name, herd).unwrap_or_else(|_| json!({}));
    let repo = herd::repo(paths, herd)?;
    let worktree = worktree_path(&repo, name);
    Ok(loosenings(
        &paths.user_claude_dirs(),
        &paths.home,
        &worktree,
        linked_from(&worktree, &repo),
        &own,
    ))
}

/// The repo whose main checkout lends lead `worktree` its local settings:
/// `repo` for a linked worktree; otherwise the tree itself, a clone or one
/// `lead` will clone, which reads only its own.
fn linked_from<'a>(worktree: &'a Path, repo: &'a Path) -> &'a Path {
    match worktree.join(".git").is_file() {
        true => repo,
        false => worktree,
    }
}

/// Why lead `name`'s sandbox can't keep it out of its herd's other worktrees
/// on this machine, if it can't. A lead `running_sandboxed` is judged by the
/// temp dirs its settings pin; any other by this process's env, as its next
/// start would be, since a stale settings file pins nothing it runs under.
pub fn exposed(
    paths: &Paths,
    name: &str,
    herd: &str,
    running_sandboxed: bool,
) -> Result<Option<String>> {
    let worktree = worktree_path(&herd::repo(paths, herd)?, name);
    let settings = running_sandboxed
        .then(|| kept_settings(paths, name))
        .flatten();
    Ok(pinned_exposure(paths, settings.as_ref(), &worktree))
}

/// How the temp dirs lead `name`'s settings pin open differ from those this
/// process's env would pin at its next start, if they do.
pub fn pin_mismatch(paths: &Paths, name: &str) -> Option<String> {
    let pinned = pinned_bases(paths, Some(&kept_settings(paths, name)?))?.open_roots();
    let current = claude_temp_bases(paths)?.open_roots();
    let real = |roots: &[PathBuf]| roots.iter().map(|root| real_path(root)).collect::<Vec<_>>();
    if real(&pinned) == real(&current) {
        return None;
    }
    let show = |roots: &[PathBuf]| {
        let roots: Vec<String> = roots
            .iter()
            .map(|root| root.display().to_string())
            .collect();
        roots.join(" and ")
    };
    Some(format!(
        "{name}'s settings pin {} as its sandbox's open temp dir, but this env gives {}, which \
         its next start would pin",
        show(&pinned),
        show(&current)
    ))
}

/// Lead `name`'s settings pin the temp dirs its sandbox opens.
pub fn pins_temp_dir(paths: &Paths, name: &str) -> bool {
    pinned_bases(paths, kept_settings(paths, name).as_ref()).is_some()
}

fn kept_settings(paths: &Paths, name: &str) -> Option<Value> {
    let text = std::fs::read_to_string(settings_file(paths, name)).ok()?;
    serde_json::from_str(&text).ok()
}

/// The bases `settings` pin; none without a `CLAUDE_CODE_TMPDIR` pin.
fn pinned_bases(paths: &Paths, settings: Option<&Value>) -> Option<TempBases> {
    let pinned = |name: &str| {
        settings?["env"][name]
            .as_str()
            .filter(|base| !base.is_empty())
            .map(PathBuf::from)
    };
    Some(TempBases {
        claude: pinned("CLAUDE_CODE_TMPDIR")?,
        os: pinned("TMPDIR").unwrap_or_else(|| os_temp_base(paths.env)),
    })
}

/// Why a member's sandbox can't keep it out of the other worktrees beside
/// `worktree`, if the temp dirs its `settings` pin hold it; those this
/// process's env gives when they pin none.
pub fn pinned_exposure(paths: &Paths, settings: Option<&Value>, worktree: &Path) -> Option<String> {
    let bases = pinned_bases(paths, settings).or_else(|| claude_temp_bases(paths))?;
    (bases.open_roots().iter()).find_map(|root| temp_dir_exposure(worktree, Some(root)))
}

/// The per-uid temp dir Claude Code's sandbox opens to writes that holds
/// `dir`, symlinks resolved, if one does.
pub fn temp_root_holding(paths: &Paths, dir: &Path) -> Option<PathBuf> {
    (claude_temp_bases(paths)?.open_roots().into_iter()).find(|root| holds(root, dir))
}

/// Pins in `settings` the temp dirs a member is checked against, so its pane,
/// whose env is herdr's, can't move them.
pub fn pin_temp_dirs(paths: &Paths, settings: &mut Value) {
    if let Some(bases) = claude_temp_bases(paths) {
        for (name, base) in bases.pins() {
            settings["env"][name] = json!(base.display().to_string());
        }
    }
}

/// Where Claude Code makes the per-uid temp dirs its sandbox opens to writes.
struct TempBases {
    /// `$CLAUDE_CODE_TMPDIR`, or its default.
    claude: PathBuf,
    /// The OS temp dir, where sandboxed commands get their own temp dir
    /// instead when the one in `claude` would be too long a path.
    os: PathBuf,
}

/// The longest `claude-<uid>` dir Claude Code (2.1.336) gives sandboxed
/// commands as their temp dir; past it, they get one in the OS temp dir.
const MAX_COMMAND_TEMP_DIR: usize = 44;

impl TempBases {
    fn open_roots(&self) -> Vec<PathBuf> {
        // Claude Code (2.1.347) measures it with `.` and doubled slashes collapsed (D155).
        let root: PathBuf = temp_root_in(self.claude.clone(), current_uid())
            .components()
            .collect();
        match root.as_os_str().len() > MAX_COMMAND_TEMP_DIR {
            true => vec![root, temp_root_in(self.os.clone(), current_uid())],
            false => vec![root],
        }
    }

    /// What a member's settings `env` pins: `TMPDIR` only when a long
    /// `CLAUDE_CODE_TMPDIR` opens the OS temp dir too.
    fn pins(&self) -> Vec<(&'static str, &Path)> {
        let mut pins = vec![("CLAUDE_CODE_TMPDIR", self.claude.as_path())];
        if self.open_roots().len() > 1 {
            pins.push(("TMPDIR", self.os.as_path()));
        }
        pins
    }
}

#[cfg(test)]
pub(crate) fn open_temp_roots(claude: PathBuf, os: PathBuf) -> Vec<PathBuf> {
    TempBases { claude, os }.open_roots()
}

/// The bases as this process's env has them, each the parent of its
/// `claude-<uid>`, so a sandboxed command whose base is that dir itself gets
/// the same. `None` under unit tests that don't set `CLAUDE_CODE_TMPDIR`, as
/// their own temp dirs may sit inside it.
fn claude_temp_bases(paths: &Paths) -> Option<TempBases> {
    if cfg!(test) && (paths.env)("CLAUDE_CODE_TMPDIR").is_none() {
        return None;
    }
    let normal = |base: PathBuf| {
        let root = temp_root_in(base, current_uid());
        root.parent().map_or(root.clone(), Path::to_path_buf)
    };
    Some(TempBases {
        claude: normal(temp_base_in(paths.env, cfg!(target_os = "macos"))),
        os: normal(os_temp_base(paths.env)),
    })
}

/// `$CLAUDE_CODE_TMPDIR`, else Claude Code's own default: `/tmp` on macOS,
/// the OS temp dir elsewhere. An empty variable counts as unset, as Claude Code has it.
fn temp_base_in(env: impl Fn(&str) -> Option<OsString>, macos: bool) -> PathBuf {
    match env("CLAUDE_CODE_TMPDIR").filter(|value| !value.is_empty()) {
        Some(base) => PathBuf::from(base),
        None if macos => PathBuf::from("/tmp"),
        None => os_temp_base(env),
    }
}

/// The OS temp dir as Node's `os.tmpdir()` finds it on Unix.
fn os_temp_base(env: impl Fn(&str) -> Option<OsString>) -> PathBuf {
    ["TMPDIR", "TMP", "TEMP"]
        .into_iter()
        .find_map(|name| env(name).filter(|value| !value.is_empty()))
        .map_or_else(|| PathBuf::from("/tmp"), PathBuf::from)
}

#[cfg(unix)]
fn current_uid() -> u32 {
    // SAFETY: getuid can't fail and touches no memory.
    unsafe { libc::getuid() }
}

#[cfg(windows)]
fn current_uid() -> u32 {
    0
}

/// A sandboxed Claude Code command gets the resolved root itself as its base.
fn temp_root_in(base: PathBuf, uid: u32) -> PathBuf {
    let dir = format!("claude-{uid}");
    match base.ends_with(&dir) {
        true => base,
        false => base.join(dir),
    }
}

/// `path` with its symlinks resolved, through its nearest existing ancestor.
fn real_path(path: &Path) -> PathBuf {
    path.ancestors()
        .find_map(|ancestor| {
            let real = ancestor.canonicalize().ok()?;
            Some(real.join(path.strip_prefix(ancestor).ok()?))
        })
        .unwrap_or_else(|| path.to_path_buf())
}

fn holds(root: &Path, dir: &Path) -> bool {
    real_path(dir).starts_with(real_path(root))
}

fn temp_dir_exposure(worktree: &Path, root: Option<&Path>) -> Option<String> {
    let root = root.filter(|root| holds(root, worktree))?;
    Some(format!(
        "its worktree {} is inside {}, which Claude Code's sandbox opens to writes, so the \
         herd's other worktrees and main checkout there are writable",
        private_names::path(worktree),
        private_names::path(root)
    ))
}

/// What a loosened sandbox does to a lead's start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WhenLoosened {
    /// `prefer`: it starts, warned.
    Warn,
    /// `require`: it doesn't start.
    Refuse,
    /// `merge_guard = "credentials"`, whose token a loosened sandbox could expose, under either mode.
    RefuseForCredentials,
}

pub fn when_loosened(paths: &Paths, herd: &str) -> Result<WhenLoosened> {
    let (_, mode) = herd::lead_sandbox(paths, herd)?;
    Ok(match (herd::merge_guard(paths, herd)?, mode) {
        (Some(MergeGuard::Credentials), _) => WhenLoosened::RefuseForCredentials,
        (_, SandboxMode::Require) => WhenLoosened::Refuse,
        (_, SandboxMode::Prefer) => WhenLoosened::Warn,
    })
}

pub fn loosened_warning(name: &str, line: &str) -> String {
    format!("{name}'s sandbox is loosened by {line}")
}

/// The refusal for a loosened sandbox, or `None` where it starts warned.
fn loosened_refusal(
    paths: &Paths,
    name: &str,
    herd: &str,
    loosened: &[String],
) -> Result<Option<anyhow::Error>> {
    if loosened.is_empty() {
        return Ok(None);
    }
    let why = format!(
        "your Claude settings loosen its sandbox: {}; remove those",
        loosened.join("; ")
    );
    refusal_by_mode(paths, name, herd, &why)
}

/// The refusal for a lead whose args aren't all allowlisted, or `None` where it starts warned.
fn disallowed_refusal(
    paths: &Paths,
    name: &str,
    herd: &str,
    disallowed: &[Disallowed],
    from: ArgsFrom,
) -> Result<Option<anyhow::Error>> {
    if disallowed.is_empty() {
        return Ok(None);
    }
    let from_source = |source| disallowed.iter().any(|arg| arg.source == source);
    let fix = match from {
        ArgsFrom::Fresh if from_source(Source::HerdArgs) => {
            match from_source(Source::CommandLine) {
                true => format!(
                    "{}, and drop those from the command line",
                    herd_args_fix(herd, "those from its args")
                ),
                false => herd_args_fix(herd, "those"),
            }
        }
        ArgsFrom::Fresh => "drop those".to_string(),
        ArgsFrom::Kept => {
            format!("retire it and start it again with loopherd lead {herd}, without those")
        }
    };
    let why = format!(
        "its args may loosen its sandbox or permissions: {}; a lead takes only {ALLOWED_ARGS}, \
         so {fix}",
        disallowed
            .iter()
            .map(|arg| arg.line.as_str())
            .collect::<Vec<_>>()
            .join("; ")
    );
    refusal_by_mode(paths, name, herd, &why)
}

/// How to keep `args` from a lead whose herd's args also start its workers.
pub fn herd_args_fix(herd: &str, args: &str) -> String {
    format!(
        "give herd {herd} a [lead].args without {args}, since its workers take the herd's args too"
    )
}

pub fn disallowed_warning(name: &str, line: &str) -> String {
    format!("{name} starts with an arg that may loosen its sandbox or permissions: {line}")
}

pub const ALLOWED_ARGS: &str =
    "--model, --effort, --verbose and --permission-mode default, manual, auto or plan";

/// An arg outside the allowlist, shown with its values and where it was set.
struct Disallowed {
    line: String,
    source: Source,
}

/// Where a lead's arg was set.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    /// The herd's `args`, which its workers take too.
    HerdArgs,
    LeadArgs,
    CommandLine,
    /// Kept from its start, the source not recorded.
    Kept,
}

/// Each of a lead's `args`, without loopherd's own launch flags, that the
/// allowlist doesn't cover. `configured` is what `args` start with from the
/// herd file and whether those are the herd's shared args; `None` means
/// they were kept from its start. D100 says why it's an allowlist.
fn disallowed_args(
    herd: &str,
    args: &[String],
    configured: Option<(&[String], bool)>,
) -> Vec<Disallowed> {
    let sources = match configured {
        None => vec![(
            args,
            "the args it was started with".to_string(),
            Source::Kept,
        )],
        Some((configured, shared)) => {
            let rest = &args[configured.len().min(args.len())..];
            let (shown, source) = match shared {
                true => (format!("herd {herd}'s args"), Source::HerdArgs),
                false => ("[lead].args".into(), Source::LeadArgs),
            };
            vec![
                (&args[..args.len() - rest.len()], shown, source),
                (rest, "the command line".into(), Source::CommandLine),
            ]
        }
    };
    sources
        .into_iter()
        .flat_map(|(args, shown, source)| {
            outside_allowlist(args)
                .into_iter()
                .map(move |arg| Disallowed {
                    line: format!("{arg}, from {shown}"),
                    source,
                })
        })
        .collect()
}

/// What herd `herd`'s file passes its lead outside the allowlist, one line
/// each, but for loopherd's own launch flags, which [`launch_flag_refusals`] names.
pub fn configured_disallowed_args(paths: &Paths, herd: &str) -> Result<Vec<String>> {
    let (configured, shared) = herd::lead_args(paths, herd)?;
    let configured = without_launch_flags(&configured);
    let disallowed = disallowed_args(herd, &configured, Some((&configured, shared)));
    Ok(disallowed.into_iter().map(|arg| arg.line).collect())
}

/// Each arg the allowlist doesn't cover, with the values that follow a flag.
pub fn outside_allowlist(args: &[String]) -> Vec<String> {
    let mut found = vec![];
    let mut at = 0;
    while at < args.len() {
        if let Some(taken) = allowed_len(&args[at..]) {
            at += taken;
            continue;
        }
        let mut shown = vec![args[at].as_str()];
        at += 1;
        if shown[0].starts_with('-') && !shown[0].contains('=') {
            while let Some(value) = args.get(at).filter(|a| !a.starts_with('-')) {
                shown.push(value);
                at += 1;
            }
        }
        found.push(shown.join(" "));
    }
    found
}

/// How many of `args` an allowlisted form at their start takes, if one does.
fn allowed_len(args: &[String]) -> Option<usize> {
    let (flag, inline) = match args[0].split_once('=') {
        Some((flag, value)) => (flag, Some(value)),
        None => (args[0].as_str(), None),
    };
    let fits = |value: &str| match flag {
        "--model" | "--effort" => !value.is_empty() && !value.starts_with('-'),
        "--permission-mode" => ["default", "manual", "auto", "plan"].contains(&value),
        _ => false,
    };
    match (flag, inline) {
        ("--verbose", None) => Some(1),
        (_, Some(value)) => fits(value).then_some(1),
        (_, None) => args.get(1).filter(|value| fits(value)).map(|_| 2),
    }
}

/// `why` refuses a lead under `require` or `merge_guard = "credentials"`; `None` under `prefer`.
fn refusal_by_mode(
    paths: &Paths,
    name: &str,
    herd: &str,
    why: &str,
) -> Result<Option<anyhow::Error>> {
    Ok(match when_loosened(paths, herd)? {
        WhenLoosened::Warn => None,
        WhenLoosened::Refuse => Some(anyhow::anyhow!(
            "{name} can't run sandboxed: {why}, or set [lead] sandbox = \"prefer\" in herd \
             {herd} to start it with them as warnings"
        )),
        WhenLoosened::RefuseForCredentials => Some(credentials_refusal(
            name,
            &format!("{why}, or set [lead] merge_guard = \"hook\" in herd {herd}"),
        )),
    })
}

/// Keys that loosen a sandbox when set to anything but `false` or an empty list.
const LOOSENING_SWITCHES: [(&str, &str); 10] = [
    (
        "/sandbox/filesystem/disabled",
        "turns its filesystem rules off",
    ),
    ("/sandbox/enableWeakerNestedSandbox", "weakens it"),
    ("/sandbox/allowNestedUserNamespaces", "weakens it"),
    ("/sandbox/enableWeakerNetworkIsolation", "weakens it"),
    ("/sandbox/allowAppleEvents", "lets it drive other apps"),
    (
        "/sandbox/network/httpProxyPort",
        "hands its network to your proxy, past its own checks on local addresses",
    ),
    (
        "/sandbox/network/socksProxyPort",
        "hands its network to your proxy, past its own checks on local addresses",
    ),
    (
        "/sandbox/network/allowLocalBinding",
        "lets it bind local ports on macOS",
    ),
    (
        "/sandbox/network/allowMachLookup",
        "opens macOS services to it",
    ),
    (
        "/sandbox/network/allowUnixSockets",
        "reopens those socket paths on macOS",
    ),
];

/// The tools whose `permissions.allow` rules open writes; the file tools run
/// outside the sandbox.
const WRITING_TOOLS: [&str; 4] = ["Edit", "Write", "MultiEdit", "NotebookEdit"];

/// What the human's Claude settings add to a lead's sandbox, whose own
/// settings are `own`: one line per loosening entry, naming its file. Of the
/// worktree's project and local settings only the permissions count, since
/// `--settings` locks their sandbox keys out. D100 says which keys reach a
/// lead, and why. `claude_dirs` hold the user settings, as
/// [`Paths::user_claude_dirs`] names them. `repo` is the one `worktree` is or
/// will be cut from.
pub fn loosenings(
    claude_dirs: &[PathBuf],
    home: &Path,
    worktree: &Path,
    repo: &Path,
    own: &Value,
) -> Vec<String> {
    let own_writes: Vec<PathBuf> = entries(&own["sandbox"]["filesystem"]["allowWrite"])
        .into_iter()
        .map(PathBuf::from)
        .collect();
    let mut found = vec![];
    for claude_dir in claude_dirs {
        let user_file = claude_dir.join("settings.json");
        if let Some(user) = read_settings(&user_file, &mut found) {
            found.extend(sandbox_loosenings(
                &user,
                &user_file,
                claude_dir,
                home,
                own,
                &own_writes,
            ));
            found.extend(permission_loosenings(
                &user,
                &user_file,
                claude_dir,
                worktree,
                home,
                &own_writes,
            ));
        }
    }
    let mut project_files = vec![
        worktree.join(".claude/settings.json"),
        worktree.join(".claude/settings.local.json"),
    ];
    // Claude Code keeps a worktree's local settings at its main checkout, but
    // anchors their `/` rules at the worktree.
    if let Some(main) = main_checkout(worktree, repo) {
        project_files.push(main.join(".claude/settings.local.json"));
    }
    for file in project_files {
        if let Some(project) = read_settings(&file, &mut found) {
            found.extend(permission_loosenings(
                &project,
                &file,
                worktree,
                worktree,
                home,
                &own_writes,
            ));
        }
    }
    found
}

/// The main checkout `worktree` is linked from, or for a worktree not yet
/// checked out, `repo`'s; `None` when that is `worktree` itself, isn't a git
/// checkout, or keeps its git dir apart, where Claude Code reads only the
/// worktree's own local settings.
fn main_checkout(worktree: &Path, repo: &Path) -> Option<PathBuf> {
    let checkout = if worktree.join(".git").exists() {
        worktree
    } else {
        repo
    };
    let common = crate::worktree::common_dir(checkout).ok()?;
    if common.file_name() != Some(".git".as_ref()) {
        return None;
    }
    // A relative `gitdir:` leaves `..` in the path, which no permission rule matches.
    let main = crate::file_hook::lexical(common.parent()?);
    (!same_dir(&main, worktree)).then_some(main)
}

/// A settings file's contents; `None` when it's missing or empty, or, noted
/// in `found`, when it can't be read or parsed. Claude's sandbox leaves a
/// zero-byte placeholder for a protected settings file that didn't exist.
fn read_settings(file: &Path, found: &mut Vec<String>) -> Option<Value> {
    let shown = private_names::path(file);
    match std::fs::read_to_string(file) {
        Ok(text) if text.is_empty() => None,
        Ok(text) => match serde_json::from_str(&text) {
            Ok(settings) => Some(settings),
            Err(e) => {
                found.push(format!("{shown}: can't parse it: {e}"));
                None
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            found.push(format!("{shown}: can't read it: {e}"));
            None
        }
    }
}

/// Only an exact match with a path the lead may write is no loosening:
/// beneath one, the lead could plant a symlink before it exists.
fn opens_writes(path: Option<PathBuf>, own_writes: &[PathBuf]) -> bool {
    !path.is_some_and(|path| own_writes.contains(&path))
}

fn sandbox_loosenings(
    user: &Value,
    file: &Path,
    claude_dir: &Path,
    home: &Path,
    own: &Value,
    own_writes: &[PathBuf],
) -> Vec<String> {
    let shown = private_names::path(file);
    let mut found = vec![];
    let own_commands = entries(&own["sandbox"]["excludedCommands"]);
    for command in entries(&user["sandbox"]["excludedCommands"]) {
        if !own_commands.contains(&command) {
            let command = private_names::quoted(&command);
            found.push(format!(
                "{shown}: sandbox.excludedCommands runs {command:?} outside it"
            ));
        }
    }
    for path in entries(&user["sandbox"]["filesystem"]["allowWrite"]) {
        if opens_writes(absolute(&path, home), own_writes) {
            let path = private_names::quoted(&path);
            found.push(format!(
                "{shown}: sandbox.filesystem.allowWrite opens {path} to writes"
            ));
        }
    }
    // allowRead carves into denyRead. Credentials to hide make any of it suspect;
    // otherwise only a carve at or beneath a denied path, or a glob that could match
    // one, counts: over an ancestor Claude keeps the narrower deny. A relative entry
    // resolves against the settings' dir.
    let credentials = !own["sandbox"]["filesystem"]["allowRead"].is_null();
    let own_reads = entries(&own["sandbox"]["filesystem"]["allowRead"]);
    let denied: Vec<PathBuf> = entries(&own["sandbox"]["filesystem"]["denyRead"])
        .iter()
        .filter_map(|path| absolute(path, home))
        .collect();
    for path in entries(&user["sandbox"]["filesystem"]["allowRead"]) {
        let relative = !path.starts_with('/') && !path.starts_with('~');
        let resolved = if relative {
            absolute(&claude_dir.join(&path).to_string_lossy(), home)
        } else {
            absolute(&path, home)
        };
        let opens = match resolved {
            Some(resolved) => {
                let glob = |part: &str| part.contains(['*', '?', '[']);
                let globbed = resolved.iter().any(|part| glob(&part.to_string_lossy()));
                let literal: PathBuf = resolved
                    .iter()
                    .take_while(|part| !glob(&part.to_string_lossy()))
                    .collect();
                denied
                    .iter()
                    .any(|deny| literal.starts_with(deny) || globbed && deny.starts_with(&literal))
            }
            // A `..` or a `~user` could land anywhere.
            None => true,
        };
        if !own_reads.contains(&path) && (credentials || opens) {
            let path = private_names::quoted(&path);
            found.push(format!(
                "{shown}: sandbox.filesystem.allowRead opens {path} to reads"
            ));
        }
    }
    for (pointer, what) in LOOSENING_SWITCHES {
        let set = user.pointer(pointer).is_some_and(|v| {
            v != &Value::Bool(false) && v.as_array().is_none_or(|v| !v.is_empty())
        });
        if set && own.pointer(pointer).is_none() {
            let key = pointer.trim_start_matches('/').replace('/', ".");
            found.push(format!("{shown}: {key} {what}"));
        }
    }
    found
}

/// What a settings file's permissions open to the file tools, which run
/// outside the sandbox. `rules_root` is where its `/path` rules start.
fn permission_loosenings(
    settings: &Value,
    file: &Path,
    rules_root: &Path,
    worktree: &Path,
    home: &Path,
    own_writes: &[PathBuf],
) -> Vec<String> {
    let shown = private_names::path(file);
    let mut found = vec![];
    for path in entries(&settings["permissions"]["additionalDirectories"]) {
        if opens_writes(absolute(&path, home), own_writes) {
            let path = private_names::quoted(&path);
            found.push(format!(
                "{shown}: permissions.additionalDirectories opens {path} to writes"
            ));
        }
    }
    for rule in entries(&settings["permissions"]["allow"]) {
        let (tool, spec) = match rule.split_once('(') {
            Some((tool, rest)) => match rest.strip_suffix(')') {
                Some(spec) => (tool, spec),
                None => continue,
            },
            None => (rule.as_str(), "*"),
        };
        if !WRITING_TOOLS.contains(&tool) {
            continue;
        }
        let everywhere = matches!(spec, "*" | "**");
        // Only Edit's rules take paths; another tool's rule with one matches nothing.
        if !everywhere && tool != "Edit" {
            continue;
        }
        let confined = !everywhere
            && rule_dir(spec, rules_root, worktree, home)
                .is_some_and(|dir| own_writes.iter().any(|own| dir.starts_with(own)));
        if !confined {
            let rule = private_names::quoted(&rule);
            found.push(format!("{shown}: permissions.allow opens {rule} to writes"));
        }
    }
    if settings["permissions"]["defaultMode"] == "bypassPermissions" {
        found.push(format!(
            "{shown}: permissions.defaultMode bypassPermissions lets its file tools write \
             anywhere"
        ));
    }
    found
}

/// The directory an `Edit(…)` rule's matches all lie beneath: its path up to
/// the first wildcard. `//` starts at `/`, `~/` at home, `/` at `rules_root`,
/// and a bare path at the lead's working directory, its worktree. `None` when
/// any segment is `..`, even past a wildcard.
fn rule_dir(spec: &str, rules_root: &Path, worktree: &Path, home: &Path) -> Option<PathBuf> {
    let (base, rest) = if let Some(rest) = spec.strip_prefix("//") {
        (Path::new("/"), rest)
    } else if let Some(rest) = spec.strip_prefix("~/") {
        (home, rest)
    } else if let Some(rest) = spec.strip_prefix('/') {
        (rules_root, rest)
    } else {
        (worktree, spec)
    };
    if rest.split('/').any(|part| part == "..") {
        return None;
    }
    let literal: PathBuf = rest
        .split('/')
        .take_while(|part| !part.contains(['*', '?', '[']))
        .collect();
    Some(base.join(literal))
}

/// A settings list's entries; anything else that's set is one entry, as written.
fn entries(value: &Value) -> Vec<String> {
    match value {
        Value::Null => vec![],
        Value::Array(items) => items
            .iter()
            .map(|item| item.as_str().map_or_else(|| item.to_string(), String::from))
            .collect(),
        other => vec![other.to_string()],
    }
}

/// A sandbox path as an absolute one, or `None` when it's relative or climbs with `..`.
fn absolute(path: &str, home: &Path) -> Option<PathBuf> {
    let path = match path.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            home.join(rest.trim_start_matches('/'))
        }
        _ => PathBuf::from(
            path.strip_prefix('/')
                .filter(|p| p.starts_with('/'))
                .unwrap_or(path),
        ),
    };
    let climbs = path
        .components()
        .any(|c| c == std::path::Component::ParentDir);
    (path.is_absolute() && !climbs).then_some(path)
}

/// A credentials lead's settings hold its token, so only the human reads them.
pub fn write_private(file: &Path, text: &str) -> std::io::Result<()> {
    let mut open = std::fs::OpenOptions::new();
    open.write(true).truncate(true);
    let create = crate::platform::Create::IfMissing;
    let created = crate::platform::open_with_mode(&mut open, file, 0o600, create)?;
    crate::platform::set_mode(file, 0o600)?;
    std::io::Write::write_all(&mut &created, text.as_bytes())
}

fn credentials_refusal(name: &str, why: &str) -> anyhow::Error {
    anyhow::anyhow!("{name} can't start with merge_guard = \"credentials\": {why}")
}

/// How a running lead stands against its sandbox.
#[derive(Debug, PartialEq, Eq)]
pub enum Running {
    /// With warnings: what loosens its sandbox under `prefer`, and whether its
    /// herd's switches have changed since its settings were written.
    Sandboxed(Vec<String>),
    /// Started without its settings, under `prefer`: why, and other warnings.
    HookOnly(String, Vec<String>),
}

/// Whether `claude_args`, as the ledger records a lead's launch, pass lead
/// `name` its sandbox's settings file.
pub fn launched_with_settings(paths: &Paths, name: &str, claude_args: &[String]) -> bool {
    let file = settings_file(paths, name);
    claude_args
        .windows(2)
        .any(|pair| pair[0] == "--settings" && names_file(paths, &pair[1], &file))
}

/// Whether `passed`, a launch flag's value, is `file`. Windows takes a path in
/// any case and with either separator, so a config dir spelled another way
/// since the launch still names the same file there.
fn names_file(paths: &Paths, passed: &str, file: &Path) -> bool {
    let file = file.display().to_string();
    let folded = |path: &str| path.replace('/', "\\").to_lowercase();
    passed == file || (paths.native_windows && folded(passed) == folded(&file))
}

/// The flags loopherd's launch passes lead `name` that `args`, a command line,
/// lack or pass with another file.
pub fn missing_launch_flags(paths: &Paths, name: &str, args: &[String]) -> Vec<String> {
    let mcp = mcp_file(paths, name);
    let mut missing = vec![];
    if !launched_with_settings(paths, name, args) {
        missing.push(format!(
            "--settings {}",
            settings_file(paths, name).display()
        ));
    }
    if !args.iter().any(|a| a == "--strict-mcp-config") {
        missing.push("--strict-mcp-config".into());
    }
    // It takes every value up to the next flag.
    let mut mcp_values = args
        .iter()
        .enumerate()
        .filter(|(_, a)| *a == "--mcp-config")
        .flat_map(|(at, _)| args[at + 1..].iter().take_while(|a| !a.starts_with('-')));
    if !mcp_values.any(|value| names_file(paths, value, &mcp)) {
        missing.push(format!("--mcp-config {}", mcp.display()));
    }
    missing
}

/// `args` without `--settings` and the MCP flags, which loopherd adds to each lead's launch.
pub fn without_launch_flags(args: &[String]) -> Vec<String> {
    let mut kept = vec![];
    let mut args = args.iter().peekable();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--settings" => {
                args.next();
            }
            // It takes every value up to the next flag.
            "--mcp-config" => while args.next_if(|a| !a.starts_with('-')).is_some() {},
            "--strict-mcp-config" => {}
            _ if arg.starts_with("--settings=") || arg.starts_with("--mcp-config=") => {}
            _ => kept.push(arg.clone()),
        }
    }
    kept
}

/// The args a lead had before its launch added loopherd's, from the
/// `claude_args` its ledger entry records. Only a launch without `--settings`
/// ends in [`disallow_flag`]'s; the same arg anywhere else, a worker's
/// included, is the human's own.
pub fn lead_args_before_launch(claude_args: &[String]) -> Vec<String> {
    let ours = [BUILT_IN_MCP_DENIES, BUILT_IN_MCP_DENIES_BESIDE_NAMED]
        .map(|denied| disallow_flag(&denied));
    let args = match claude_args {
        [before @ .., last]
            if ours.contains(last)
                && launch_flags_in(before) == ["--mcp-config", "--strict-mcp-config"] =>
        {
            before
        }
        all => all,
    };
    without_launch_flags(args)
}

/// Checks running lead `lead` of `herd` was launched with its settings, as
/// its live Claude's command line shows, else as its `claude_args` record,
/// that they match its herd's current switches, and what the human's own
/// settings loosen, and that its args are allowlisted. Under `require` one
/// launched without them, loosened, with other args, or with Unix sockets
/// open, as its `sockets_unblocked` records, is refused.
pub fn check_running(
    paths: &Paths,
    procs: &dyn Procs,
    lead: &AgentRecord,
    herd: &str,
) -> Result<Running> {
    let name = lead.name.as_str();
    let sockets_unblocked = lead.sockets_unblocked.as_deref();
    let live = crate::process::live(procs, lead.process).and_then(|p| procs.cmdline(p.pid));
    // The live line judges only the launch flags: it starts with the program, not args.
    let launched = live.as_deref().unwrap_or(&lead.claude_args);
    refuse_on_windows(paths, name, herd)?;
    let file = settings_file(paths, name);
    let resume = format!("quit its Claude and run loopherd revive --name {name}");
    let args = match Lead::kept(paths, name)? {
        Some(kept) => without_launch_flags(&kept.args),
        None => lead_args_before_launch(&lead.claude_args),
    };
    let disallowed = disallowed_args(herd, &args, None);
    if let Some(refusal) = disallowed_refusal(paths, name, herd, &disallowed, ArgsFrom::Kept)? {
        return Err(refusal);
    }
    let mut warnings: Vec<String> = disallowed
        .iter()
        .map(|arg| disallowed_warning(name, &arg.line))
        .collect();
    if !launched.iter().any(|a| a == "--strict-mcp-config") {
        warnings.push(format!(
            "{name} was started with every MCP server you configure, not only its herd's \
             [lead] mcp_servers; {resume}"
        ));
    }
    // Only install = true, which Windows refuses, changes a herd's switches there; settings an
    // older loopherd wrote go unreported.
    if paths.native_windows {
        if !launched_with_settings(paths, name, launched) {
            warnings.push(format!("{}; {resume}", without_settings_warning(name)));
        }
        return Ok(Running::HookOnly(no_windows_sandbox().why, warnings));
    }
    if !launched_with_settings(paths, name, launched) {
        return match unsandboxed_refusal(paths, name, herd)? {
            Some(refusal) => Err(refusal),
            None => Ok(Running::HookOnly(WITHOUT_SANDBOX.into(), warnings)),
        };
    }
    if let Some(why) = sockets_unblocked
        && !sockets_open(paths, herd)?
    {
        let started =
            format!("it was started with a sandbox that can't block Unix sockets ({why})");
        let revive = format!("{resume} to resume it with them blocked");
        match when_loosened(paths, herd)? {
            WhenLoosened::Warn => warnings.push(format!(
                "{}; fix the sandbox check's cause, then {revive}",
                sockets_unblocked_warning(name, why)
            )),
            WhenLoosened::Refuse => bail!(
                "{name} can't run sandboxed: {started}; {revive}, or set [lead] sandbox = \
                 \"prefer\" in herd {herd} to run it with them open"
            ),
            WhenLoosened::RefuseForCredentials => {
                return Err(credentials_refusal(
                    name,
                    &format!(
                        "{started}, so it could use your ssh agent; {revive}, or set [lead] \
                         merge_guard = \"hook\" in herd {herd}"
                    ),
                ));
            }
        }
    }
    let current = settings(paths, name, herd)?;
    let on_disk = std::fs::read_to_string(&file)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok());
    // Judged against what the running Claude started with, which may predate the switches.
    let repo = herd::repo(paths, herd)?;
    let worktree = worktree_path(&repo, name);
    let loosened = loosenings(
        &paths.user_claude_dirs(),
        &paths.home,
        &worktree,
        linked_from(&worktree, &repo),
        on_disk.as_ref().unwrap_or(&current),
    );
    if let Some(refusal) = loosened_refusal(paths, name, herd, &loosened)? {
        return Err(refusal);
    }
    warnings.extend(loosened.iter().map(|line| loosened_warning(name, line)));
    let switched = on_disk.as_ref().map(|s| switch_settings(s, paths));
    let current = switch_settings(&current, paths);
    if switched.as_ref() != Some(&current) {
        let cause = match switched.and_then(|s| older_loopherds_lack(&s, &current, paths)) {
            Some(lack) => {
                format!("{name}'s settings were written by an older loopherd, without {lack}")
            }
            None => format!("{name}'s sandbox was set before herd {herd}'s current switches"),
        };
        warnings.push(format!(
            "{cause}, which reach it only when its Claude starts again; {resume}"
        ));
    }
    Ok(Running::Sandboxed(warnings))
}

const WITHOUT_SANDBOX: &str = "it was started without its sandbox";

/// Why lead `name` of `herd`, running without its sandbox, mustn't go on;
/// `None` where its herd lets it run so.
fn unsandboxed_refusal(paths: &Paths, name: &str, herd: &str) -> Result<Option<anyhow::Error>> {
    let (_, mode) = herd::lead_sandbox(paths, herd)?;
    let resume =
        format!("quit its Claude and run loopherd revive --name {name} to resume it sandboxed");
    if herd::merge_guard(paths, herd)? == Some(MergeGuard::Credentials) {
        return Ok(Some(credentials_refusal(
            name,
            &format!("{WITHOUT_SANDBOX}, so it can read your GitHub credentials; {resume}"),
        )));
    }
    Ok(match mode {
        SandboxMode::Prefer => None,
        SandboxMode::Require => Some(refusal(name, herd, &format!("{WITHOUT_SANDBOX}; {resume}"))),
    })
}

/// How a live lead's Claude was launched, by its own command line.
#[derive(Debug, PartialEq, Eq)]
pub enum LiveLaunch {
    WithSettings,
    /// Without its settings file, or in a herd that can't run a lead here.
    Unsandboxed {
        /// What is wrong, and the fix.
        why: String,
        /// Whether [`check_running`] refuses the lead for it.
        refused: bool,
    },
    /// Why its command line can't be judged.
    Unread(String),
}

/// Judges `lead`'s live claimed Claude by its command line alone, never by
/// the `claude_args` its ledger entry records, which herdr's resume drops.
pub fn live_launch(paths: &Paths, procs: &dyn Procs, lead: &AgentRecord) -> LiveLaunch {
    let name = lead.name.as_str();
    let Some(process) = crate::process::live(procs, lead.process) else {
        return LiveLaunch::Unread(match lead.process {
            Some(ended) => format!("its claimed Claude, pid {}, has ended", ended.pid),
            None => "no Claude process is claimed for it".into(),
        });
    };
    let pid = process.pid;
    // An exited process not yet reaped has an empty one.
    let Some(args) = procs.cmdline(pid).filter(|args| !args.is_empty()) else {
        return LiveLaunch::Unread(format!(
            "can't read the command line of its Claude, pid {pid}"
        ));
    };
    // The record kept where the lead can't write wins over the ledger.
    let herd = match Lead::kept(paths, name) {
        Ok(Some(kept)) => Some(kept.herd),
        _ => lead.herd.clone(),
    };
    if paths.native_windows
        && let Some(herd) = &herd
        && let Err(refused) = refuse_on_windows(paths, name, herd)
    {
        return LiveLaunch::Unsandboxed {
            why: format!("{refused:#}"),
            refused: true,
        };
    }
    if launched_with_settings(paths, name, &args) {
        return LiveLaunch::WithSettings;
    }
    let what = match paths.native_windows {
        true => "running without its settings",
        false => "running outside its sandbox",
    };
    // A herd whose switches can't be read lets nothing run unsandboxed.
    let allowed = paths.native_windows
        || herd.is_some_and(|herd| matches!(unsandboxed_refusal(paths, name, &herd), Ok(None)));
    LiveLaunch::Unsandboxed {
        why: format!(
            "{what}: its Claude, pid {pid}, was started without --settings {}; quit its \
             Claude, then run loopherd revive --name {name}",
            settings_file(paths, name).display()
        ),
        refused: !allowed,
    }
}

/// Refuses lead `name` of `herd` on native Windows when `install = true`,
/// which needs a source install Windows doesn't have, or under `require` or
/// `merge_guard = "credentials"`, since Claude Code has a sandbox there only in WSL2.
pub fn refuse_on_windows(paths: &Paths, name: &str, herd: &str) -> Result<()> {
    if !paths.native_windows {
        return Ok(());
    }
    let (switches, mode) = herd::lead_sandbox(paths, herd)?;
    if switches.install {
        let (why, fix) = windows_install_refusal(name, herd);
        bail!("{why}; run {fix}");
    }
    if mode == SandboxMode::Require {
        let Unavailable { why, .. } = no_windows_sandbox();
        bail!(
            "{name} can't run sandboxed: {why}; run the herd in WSL2 to sandbox it, or run \
             loopherd herd set {herd} lead.sandbox '\"prefer\"' to run it guarded by its tool \
             hook alone"
        );
    }
    if herd::merge_guard(paths, herd)? == Some(MergeGuard::Credentials) {
        let (why, fix) = windows_credentials_refusal(name, herd);
        bail!("{why}; run {fix}");
    }
    Ok(())
}

/// Why lead `name` can't guard merges by credentials on native Windows, and the
/// command that guards them by its hook instead.
pub fn windows_credentials_refusal(name: &str, herd: &str) -> (String, String) {
    let Unavailable { why, .. } = no_windows_sandbox();
    let why = format!("{why}, and without its sandbox the lead could read your GitHub credentials");
    (
        credentials_refusal(name, &why).to_string(),
        format!("loopherd herd set {herd} lead.merge_guard '\"hook\"', or run the herd in WSL2"),
    )
}

/// Why lead `name` can't install on native Windows, and the command that turns it off.
pub fn windows_install_refusal(name: &str, herd: &str) -> (String, String) {
    (
        format!(
            "{name} can't start on native Windows with install = true, which runs a source \
             install of loopherd that Windows doesn't have yet"
        ),
        format!("loopherd herd set {herd} lead.install false"),
    )
}

fn refusal(name: &str, herd: &str, why: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "{name} can't run sandboxed: {why}, or set [lead] sandbox = \"prefer\" in herd {herd} \
         to run it guarded by its tool hook alone"
    )
}

/// The settings file a lead's Claude is started with.
pub fn settings_file(paths: &Paths, name: &str) -> PathBuf {
    paths
        .config_dir()
        .join("sandbox")
        .join(format!("{name}.json"))
}

/// A lead's kept launch record.
pub fn lead_file(paths: &Paths, name: &str) -> PathBuf {
    paths
        .config_dir()
        .join("sandbox")
        .join(format!("{name}.lead.json"))
}

/// What in a worktree's `.claude` the sandbox mounts read-only, denied to the
/// file tools too. Not all of it: an `Edit` deny also binds Bash, and a checkout
/// that can't update a tracked file there still exits 0. `true` marks a directory.
const PROTECTED_IN_CLAUDE: [(&str, bool); 12] = [
    ("settings.json", false),
    ("settings.local.json", false),
    ("agents", true),
    ("skills", true),
    ("commands", true),
    ("hooks", true),
    ("workflows", true),
    ("scheduled_tasks.json", false),
    ("launch.json", false),
    ("loop.md", false),
    ("output-styles", true),
    ("routines", true),
];

/// What in the state dir is the human's or the shepherd's, denied by name
/// to the file tools, which the sandbox doesn't cover. `true` marks a
/// directory. Every mailbox and watch file is in `reports/`, which the
/// lead's report and watch write from outside its sandbox. `authority/` holds
/// the outbox `loopherd host` sends with the machine's token, and the herds as
/// last synced. The globs are named shepherds' records.
const KEPT_FROM_FILE_TOOLS: [(&str, bool); 9] = [
    ("reports", true),
    ("authority", true),
    ("paused", true),
    ("shepherd.json", false),
    ("shepherd.json.lock", false),
    ("shepherd-*.json", false),
    ("shepherd-*.json.lock", false),
    ("ledger.json", false),
    ("ledger.lock", false),
];

/// Makes what lead `name`'s sandbox names in the state dir. An `allowWrite`
/// entry for a missing path has no effect on Linux, and a deny on a missing
/// path gets a placeholder that would sit in the way of the first real write.
pub fn create_state(paths: &Paths, name: &str) -> Result<()> {
    let state = paths.state.as_path();
    let requests = crate::broker::requests_dir(paths, name);
    // Every herd's lead and every shepherd a herd names, so one started later
    // sits in a folder a literal deny names.
    let leads: Vec<String> = (paths.definitions.names()?.into_iter())
        .filter_map(|herd| crate::lead::lead_name(&herd).ok())
        .collect();
    let (herds, _) = herd::shepherds(paths)?;
    let shepherds = herds.into_iter().map(|h| h.shepherd);
    let mut agents: Vec<String> = leads.iter().cloned().chain(shepherds).collect();
    agents.extend([name.to_string(), crate::context::SHEPHERD.to_string()]);
    agents.sort();
    agents.dedup();
    let broker = state.join("broker");
    let handoffs = agents.iter().map(|agent| handoff::dir(state, agent));
    for dir in [state.to_path_buf(), paths.locks_dir()]
        .into_iter()
        .chain(handoffs)
    {
        std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    }
    let own = [broker.clone(), broker.join(name), requests];
    for dir in own
        .into_iter()
        .chain(leads.iter().map(|lead| broker.join(lead)))
    {
        crate::platform::create_private_dir(&dir)
            .with_context(|| format!("create {}", dir.display()))?;
    }
    Ok(())
}

/// Lead `name`'s settings, from its herd file alone: its worktree is where
/// `lead` puts it in the herd's repo, whatever the ledger says.
fn settings(paths: &Paths, name: &str, herd: &str) -> Result<Value> {
    settings_on(paths, name, herd, &this_machine(paths))
}

/// The machine a credentials member is confined on, its environment and git
/// credential helpers read through `paths`.
pub fn this_machine(paths: &Paths) -> crate::credentials::Machine<'_> {
    crate::credentials::Machine {
        env: &paths.env,
        mounts: &|| std::fs::read("/proc/mounts"),
        credential_helpers: &paths.credential_helpers,
    }
}

/// The loopherd commands a lead runs routinely, allowed in its settings so auto mode
/// doesn't deny them (D274). `watch` is allowed beside them as an excluded command.
/// tool-hook's denies (D17) still outrank these for the human's forms.
pub(crate) const LEAD_ROUTINE_COMMANDS: [&str; 16] = [
    "herds", "feed", "add", "tell", "report", "reports", "status", "read", "retire", "revive",
    "restart", "release", "gate", "handoff", "herd get", "--skill",
];

fn settings_on(
    paths: &Paths,
    name: &str,
    herd: &str,
    machine: &crate::credentials::Machine,
) -> Result<Value> {
    let (switches, _) = herd::lead_sandbox(paths, herd)?;
    let repo = herd::repo(paths, herd)?;
    let config = paths.config_dir();
    let claude = paths.home.join(".claude");
    let worktree = worktree_path(&repo, name);
    let state = paths.state.as_path();
    // Only its own: a broker takes every request in its folder as its lead's.
    let mut allow_write = vec![
        worktree.clone(),
        handoff::dir(state, name),
        crate::broker::requests_dir(paths, name),
    ];
    if switches.install {
        allow_write.push(paths.home.join(".local/bin"));
    }
    let claude_dirs: Vec<&Path> = std::iter::once(claude.as_path())
        .chain(paths.claude_config_dir.as_deref())
        .collect();
    let mut deny_write = vec![config.to_path_buf()];
    deny_write.extend(claude_dirs.iter().map(|dir| dir.to_path_buf()));
    let own_claude = worktree.join(".claude");
    let mut deny = vec![edit_rule(config)];
    deny.extend(claude_dirs.iter().map(|dir| edit_rule(dir)));
    deny.extend(PROTECTED_IN_CLAUDE.map(|(path, dir)| match dir {
        true => edit_rule(&own_claude.join(path)),
        false => file_rule(&own_claude.join(path)),
    }));
    let own_git = worktree.join(".git");
    if own_git.is_file() {
        // Claude Code reads a worktree's local settings from its main checkout, outside
        // the sandbox's protection; the herd repo stands in when that can't be found.
        let main = main_checkout(&worktree, &repo).unwrap_or_else(|| repo.clone());
        deny.push(file_rule(&main.join(".claude/settings.local.json")));
    } else {
        // A clone's git dir sits in its writable worktree; loopherd reads it from outside.
        deny_write.extend([own_git.join("hooks"), own_git.join("config")]);
        deny.extend([
            edit_rule(&own_git.join("hooks")),
            file_rule(&own_git.join("config")),
        ]);
    }
    deny.extend(KEPT_FROM_FILE_TOOLS.map(|(path, dir)| match dir {
        true => edit_rule(&state.join(path)),
        false => file_rule(&state.join(path)),
    }));
    deny.push(read_rule(&hidden_authority(config)));
    if cfg!(target_os = "linux") {
        // The Linux sandbox skips glob write denies (it expands only Read globs),
        // so these reach only the file tools.
        deny.push(file_rule(&state.join("broker/*")));
        deny.push(file_rule(&state.join("handoffs/*")));
    } else {
        // Each shepherd's resume still reads these, which may not exist to be listed below.
        deny.push(file_rule(&handoff::flat(state, crate::context::SHEPHERD)));
        deny.push(file_rule(&handoff::flat(state, "shepherd-*")));
        // A shepherd a herd names after this lead starts has no dir to list below.
        deny.push(edit_rule(&handoff::dir(state, "shepherd-*")));
    }
    // On Linux the globs cover the file tools, and a named path that later goes
    // missing would get the sandbox's empty placeholder, which may read as a handoff.
    let others = match cfg!(target_os = "linux") {
        true => vec![],
        false => [
            others_in_broker(paths, name)?,
            others_in_handoffs(paths, name)?,
        ]
        .concat(),
    };
    deny.extend(others.into_iter().map(|(path, dir)| match dir {
        true => edit_rule(&path),
        false => file_rule(&path),
    }));
    let mut sandbox = json!({
        "enabled": true,
        "failIfUnavailable": true,
        "allowUnsandboxedCommands": false,
        // Set either way, so the human's own settings can't open them.
        "network": {"allowAllUnixSockets": sockets_open(paths, herd)?},
        "filesystem": {
            "allowWrite": allow_write.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
            "denyWrite": deny_write.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
            // On Linux a file it can only read is still one it can flock.
            "denyRead": unreadable(paths).iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
        },
    });
    // Written only when on, so the human's own is still judged when off (D100).
    if herd::lead_weaker_network_isolation(paths, herd)? {
        sandbox["enableWeakerNetworkIsolation"] = json!(true);
    }
    // loopherd's own commands that write past the sandbox run in the lead's broker (D98).
    // A sandboxed watch would hold the sandbox's .git/config.lock placeholder for its whole run (D104).
    let mut excluded: Vec<&str> = vec!["loopherd watch", "loopherd watch *"];
    if switches.install {
        // ~/.claude is a protected path no allowWrite opens, and the installer writes there.
        excluded.extend([
            "scripts/install",
            "scripts/install *",
            "./scripts/install",
            "./scripts/install *",
            "loopherd update",
        ]);
    }
    sandbox["excludedCommands"] = json!(excluded);
    let mut allow = vec!["WebFetch(domain:*)".to_string()];
    allow.extend(excluded.iter().map(|command| format!("Bash({command})")));
    allow.extend(routine_allows());
    if herd::merge_guard(paths, herd)? == Some(MergeGuard::Credentials) {
        if switches.install {
            return Err(credentials_refusal(
                name,
                &format!(
                    "install = true runs scripts/install outside the sandbox, from a worktree \
                     the lead can edit; set [lead] install = false, or merge_guard = \"hook\", \
                     in herd {herd}"
                ),
            ));
        }
        if sockets_open(paths, herd)? {
            return Err(credentials_refusal(
                name,
                &herd::credentials_with_sockets(herd, "lead"),
            ));
        }
        let workers = herd::worker(paths, herd)?.sandbox;
        if workers != WorkerSandbox::Require {
            return Err(credentials_refusal(
                name,
                &herd::credentials_with_workers_unrequired(herd, workers),
            ));
        }
    }
    deny.extend(built_in_mcp_denies(paths, herd)?.map(String::from));
    if paths.native_windows {
        // The hook matches Bash only.
        deny.push("PowerShell".into());
    }
    let mut settings = json!({
        "permissions": {
            "denyInsteadOfPrompting": true,
            "allow": allow,
            "deny": deny,
        },
    });
    // Claude Code exits at start on native Windows when its sandbox must run.
    if !paths.native_windows {
        settings["sandbox"] = sandbox;
    }
    if herd::merge_guard(paths, herd)? == Some(MergeGuard::Credentials) {
        // Its broker's lock, stop file and replies, which its own loopherd reads.
        confine_credentials(
            paths,
            name,
            herd,
            &mut settings,
            [crate::broker::dir(paths)],
            machine,
        )?;
    }
    // The pins keep the sandbox's open temp dirs where it was checked.
    if !paths.native_windows {
        pin_temp_dirs(paths, &mut settings);
    }
    Ok(settings)
}

/// Gives credentials member `name`'s `settings` the environment and read denies
/// of [`crate::credentials::confined`], ahead of the reads it already denies,
/// and opens `readable` back to its sandbox.
pub fn confine_credentials(
    paths: &Paths,
    name: &str,
    herd: &str,
    settings: &mut Value,
    readable: impl IntoIterator<Item = PathBuf>,
    machine: &crate::credentials::Machine,
) -> Result<()> {
    let confined = crate::credentials::confined(paths, herd, machine)
        .map_err(|e| credentials_refusal(name, &format!("{e:#}")))?;
    let filesystem = &mut settings["sandbox"]["filesystem"];
    // The file tools run outside the sandbox, so each path is denied to both.
    let mut deny_read: Vec<Value> = confined
        .deny_read
        .iter()
        .map(|(path, _)| json!(path.display().to_string()))
        .collect();
    deny_read.extend(
        filesystem["denyRead"]
            .as_array()
            .into_iter()
            .flatten()
            .cloned(),
    );
    let mut allow_read = confined.allow_read;
    allow_read.extend(readable);
    filesystem["denyRead"] = json!(deny_read);
    filesystem["allowRead"] = json!(allow_read);
    let deny = settings["permissions"]["deny"]
        .as_array_mut()
        .context("settings without permissions.deny")?;
    deny.extend(confined.deny_read.iter().map(|(path, is_dir)| {
        let under = if *is_dir { "/**" } else { "" };
        json!(format!("Read(/{}{under})", path.display()))
    }));
    settings["env"] = Value::Object(confined.env);
    settings["hooks"] = proc_guard()?;
    // Above the user's and the project's settings, so neither can turn the guard off.
    settings["disableAllHooks"] = json!(false);
    Ok(())
}

/// The PreToolUse hook keeping the file tools out of `/proc`, which no `Read`
/// deny can do without also hiding it from the sandbox. It refuses the call
/// when loopherd can't run, unlike the hooks install-hook adds.
fn proc_guard() -> Result<Value> {
    let exe = crate::broker::runnable_exe()?;
    let exe = exe
        .to_str()
        .with_context(|| format!("{} is not UTF-8", exe.display()))?;
    let command = format!(
        "'{}' file-hook || {{ echo 'loopherd file-hook failed, so the call is refused' >&2; \
         exit 2; }}",
        exe.replace('\'', r"'\''")
    );
    Ok(json!({"PreToolUse": [{
        "matcher": "Read|Grep",
        // Without onFailure, a hook that times out lets the call run.
        "hooks": [{"type": "command", "command": command, "timeout": 10, "onFailure": "block"}],
    }]}))
}

/// What in `<state>/broker/` isn't lead `name`'s `requests/`, each named, as
/// the file tools' denies. An `Edit` deny is also a sandbox write deny, which
/// beats `allowWrite`, so one on all of `broker/` would close `requests/`.
/// Not on Linux, where a glob deny covers the rest.
fn others_in_broker(paths: &Paths, name: &str) -> Result<Vec<(PathBuf, bool)>> {
    let broker = paths.state.as_path().join("broker");
    let mut found = entries_but(&broker, name)?;
    found.extend(entries_but(&broker.join(name), "requests")?);
    found.sort();
    Ok(found)
}

/// What in `<state>/handoffs/` isn't lead `name`'s own directory, each
/// named, as [`others_in_broker`] does for `broker/`.
fn others_in_handoffs(paths: &Paths, name: &str) -> Result<Vec<(PathBuf, bool)>> {
    entries_but(&paths.state.as_path().join("handoffs"), name)
}

/// The entries of `dir` but `skip`, sorted, each marked `true` when a directory.
pub fn entries_but(dir: &Path, skip: &str) -> Result<Vec<(PathBuf, bool)>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(vec![]);
        }
        Err(e) => return Err(e).with_context(|| format!("list {}", dir.display())),
    };
    let mut found = vec![];
    for entry in entries {
        let entry = entry.with_context(|| format!("list {}", dir.display()))?;
        if entry.file_name() != skip {
            let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
            found.push((entry.path(), is_dir));
        }
    }
    found.sort();
    Ok(found)
}

fn routine_allows() -> Vec<String> {
    LEAD_ROUTINE_COMMANDS
        .iter()
        .flat_map(|command| {
            [
                format!("Bash(loopherd {command})"),
                format!("Bash(loopherd {command} *)"),
            ]
        })
        .collect()
}

/// What an older loopherd left out of `written`, a lead's settings, when that is
/// all that sets them apart from `current`.
fn older_loopherds_lack(written: &Value, current: &Value, paths: &Paths) -> Option<String> {
    let config = paths.config_dir();
    let denies_built_ins = |settings: &Value| {
        settings["permissions"]["deny"]
            .as_array()
            .is_some_and(|deny| deny.iter().any(|rule| rule == "Artifact"))
    };
    let (old, mut new) = (
        without_routine_allows(written),
        without_routine_allows(current),
    );
    let mut lack = vec![];
    if written["permissions"]["allow"] != current["permissions"]["allow"] {
        lack.push("the allows its routine loopherd commands now get");
    }
    if !denies_built_ins(written) {
        // Whichever this herd gets: such settings say nothing of the servers it named.
        if let Some(deny) = new["permissions"]["deny"].as_array_mut() {
            deny.retain(|rule| {
                !rule.as_str().is_some_and(|rule| {
                    [BUILT_IN_MCP_DENIES, BUILT_IN_MCP_DENIES_BESIDE_NAMED]
                        .concat()
                        .contains(&rule)
                })
            });
        }
        lack.push("the denies that keep Claude Code's built-in MCP tools from it");
    }
    if reads_token(written, config) {
        let dir = crate::serve::token_dir(config);
        let (rule, path) = (json!(read_rule(&dir)), json!(dir.display().to_string()));
        if let Some(deny) = new["permissions"]["deny"].as_array_mut() {
            deny.retain(|denied| *denied != rule);
        }
        if let Some(deny) = new["sandbox"]["filesystem"]["denyRead"].as_array_mut() {
            deny.retain(|denied| *denied != path);
        }
        lack.push("the denies that keep the authority's token from it");
    }
    let outbox = json!(edit_rule(&paths.state.join("authority")));
    if let Some(deny) = new["permissions"]["deny"].as_array_mut()
        && !(written["permissions"]["deny"].as_array()).is_some_and(|deny| deny.contains(&outbox))
    {
        deny.retain(|denied| *denied != outbox);
        lack.push("the deny that keeps its file tools from what loopherd host sends");
    }
    (old == new).then(|| lack.join(" or "))
}

/// Whether a member running on `settings`, written before the authority's
/// token had a file of its own, can read it on the paired machine configured
/// in `config`. False on a machine that isn't paired.
pub(crate) fn reads_token(settings: &Value, config: &Path) -> bool {
    let hides = |path: &String| {
        [config.join("authority"), crate::serve::token_dir(config)].contains(&PathBuf::from(path))
    };
    crate::config::paired(config)
        && !entries(&settings["sandbox"]["filesystem"]["denyRead"])
            .iter()
            .any(hides)
}

fn without_routine_allows(settings: &Value) -> Value {
    let routine = routine_allows();
    let mut settings = settings.clone();
    if let Some(allow) = settings["permissions"]["allow"].as_array_mut() {
        allow.retain(|rule| {
            !rule
                .as_str()
                .is_some_and(|rule| routine.iter().any(|r| r == rule))
        });
    }
    settings
}

/// `settings` without the denies naming paths in `<state>/broker/` and
/// `<state>/handoffs/` one by one, which change as agents and herds come and
/// go, nor the copies Claude Code leaves beside `.claude.json`, which come as
/// it runs; neither changes with the switches.
fn switch_settings(settings: &Value, paths: &Paths) -> Value {
    let dirs =
        ["broker", "handoffs"].map(|dir| format!("Edit(/{}/", rule_path(&paths.state.join(dir))));
    let named = |rule: &str| {
        dirs.iter().any(|dir| {
            rule.strip_prefix(dir.as_str())
                .is_some_and(|rest| !rest.trim_end_matches("/**)").contains('*'))
        })
    };
    let copy = |path: &str| {
        Path::new(path.trim_end_matches(')'))
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with(".claude.json."))
    };
    let mut settings = settings.clone();
    if let Some(deny) = settings["permissions"]["deny"].as_array_mut() {
        deny.retain(|rule| !rule.as_str().is_some_and(|rule| named(rule) || copy(rule)));
    }
    // Which shell's temp dirs were pinned isn't a switch.
    if let Some(settings) = settings.as_object_mut()
        && let Some(Value::Object(env)) = settings.get_mut("env")
    {
        env.remove("CLAUDE_CODE_TMPDIR");
        env.remove("TMPDIR");
        if env.is_empty() {
            settings.remove("env");
        }
    }
    if let Some(deny_read) = settings["sandbox"]["filesystem"]["denyRead"].as_array_mut() {
        deny_read.retain(|path| !path.as_str().is_some_and(copy));
    }
    // Which loopherd wrote the hook's command isn't a switch.
    for group in settings["hooks"]["PreToolUse"]
        .as_array_mut()
        .into_iter()
        .flatten()
    {
        for hook in group["hooks"].as_array_mut().into_iter().flatten() {
            if let Some(command) = hook["command"].as_str()
                && let Some(at) = command.find("' file-hook ")
            {
                hook["command"] = json!(command[at + 2..].to_string());
            }
        }
    }
    settings
}

/// A deny for the file tools; `//` marks the path absolute, not relative to the settings file.
pub fn edit_rule(dir: &Path) -> String {
    format!("Edit(/{}/**)", rule_path(dir))
}

pub fn file_rule(file: &Path) -> String {
    format!("Edit(/{})", rule_path(file))
}

pub fn read_rule(dir: &Path) -> String {
    format!("Read(/{}/**)", rule_path(dir))
}

/// What of `<config>/authority` is kept from this machine's members: all of
/// it, with the certificate's key, the trust files and the CLI's owner token
/// `serve` keeps there, unless `config.toml` pairs this machine with an
/// authority. Then it is the directory of its token alone (D452), since its
/// members' own commands read the rest of the pairing.
pub(crate) fn hidden_authority(config: &Path) -> PathBuf {
    let dir = match crate::config::paired(config) {
        true => crate::serve::token_dir(config),
        false => config.join("authority"),
    };
    // Made now, so the deny holds over a token `serve` or `join` writes there later.
    if let Err(e) = crate::platform::create_private_dir_all(&dir) {
        eprintln!("loopherd: warning: create {}: {e}", dir.display());
    }
    dir
}

/// What a sandboxed lead or worker may not read at all: the locks it would
/// flock, and [`hidden_authority`].
pub(crate) fn unreadable(paths: &Paths) -> Vec<PathBuf> {
    vec![paths.locks_dir(), hidden_authority(paths.config_dir())]
}

/// `path` as Claude Code matches it: a Windows drive path in POSIX form,
/// `C:\Users` or `C:/Users` as `/c/Users`.
fn rule_path(path: &Path) -> String {
    let text = path.display().to_string();
    let text = text.strip_prefix(r"\\?\").unwrap_or(&text);
    let mut chars = text.chars();
    match (chars.next(), chars.next(), chars.next()) {
        (Some(drive), Some(':'), Some('\\' | '/')) if drive.is_ascii_alphabetic() => format!(
            "/{}{}",
            drive.to_ascii_lowercase(),
            text[2..].replace('\\', "/")
        ),
        _ => text.to_string(),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::ledger::Role;

    #[test]
    fn a_windows_path_in_a_rule_takes_the_posix_form_claude_code_matches() {
        assert_eq!(
            edit_rule(Path::new(r"C:\Users\me\AppData\Roaming\loopherd")),
            "Edit(//c/Users/me/AppData/Roaming/loopherd/**)"
        );
        assert_eq!(
            file_rule(Path::new(r"\\?\D:\repo\.git\config")),
            "Edit(//d/repo/.git/config)"
        );
        assert_eq!(
            edit_rule(Path::new(r"C:/Users/me/cfg\sandbox")),
            "Edit(//c/Users/me/cfg/sandbox/**)"
        );
        assert_eq!(
            edit_rule(Path::new("/home/me/.claude")),
            "Edit(//home/me/.claude/**)"
        );
    }

    #[test]
    fn a_launch_flag_only_on_the_command_line_is_dropped_there_beside_one_in_the_herds_args() {
        let shared = ["--settings", "a"].map(String::from);
        let args = ["--settings", "a", "--mcp-config", "b"].map(String::from);

        let refusals = launch_flag_refusals("lead-h", &args, Some(Prefix::HerdArgs("h", &shared)));

        assert_eq!(
            refusals[1],
            "lead-h's args pass --mcp-config, which its launch takes; drop it from the \
             command line, and name the servers it may use in [lead] mcp_servers"
        );
    }

    #[test]
    fn a_launch_flag_only_on_the_command_line_beside_lead_args_is_dropped_there_alone() {
        let own = ["--model", "opus"].map(String::from);
        let args = ["--model", "opus", "--mcp-config", "x"].map(String::from);

        let refusals = launch_flag_refusals("lead-h", &args, Some(Prefix::LeadArgs(&own)));

        assert_eq!(
            refusals,
            [
                "lead-h's args pass --mcp-config, which its launch takes; drop it from the \
              command line, and name the servers it may use in [lead] mcp_servers"
            ]
        );
    }

    #[test]
    fn a_launch_flag_only_in_lead_args_is_dropped_from_lead_args_alone() {
        let own = ["--mcp-config", "x"].map(String::from);
        let args = ["--mcp-config", "x", "--model", "opus"].map(String::from);

        let refusals = launch_flag_refusals("lead-h", &args, Some(Prefix::LeadArgs(&own)));

        assert_eq!(
            refusals,
            [
                "lead-h's args pass --mcp-config, which its launch takes; drop it from \
              [lead].args, and name the servers it may use in [lead] mcp_servers"
            ]
        );
    }

    #[test]
    fn a_launch_flag_in_lead_args_and_on_the_command_line_is_dropped_from_both() {
        let own = ["--settings", "a"].map(String::from);
        let args = ["--settings", "a", "--settings", "b"].map(String::from);

        let refusals = launch_flag_refusals("lead-h", &args, Some(Prefix::LeadArgs(&own)));

        assert!(
            refusals[0].contains("; drop it from [lead].args and the command line, and put"),
            "{refusals:?}"
        );
    }

    #[test]
    fn a_launch_flag_in_kept_args_names_every_source() {
        let args = ["--mcp-config", "x"].map(String::from);

        let refusals = launch_flag_refusals("lead-h", &args, None);

        assert!(
            refusals[0]
                .contains("; drop it from [lead].args, the herd's args and the command line,"),
            "{refusals:?}"
        );
    }

    fn entry(name: &str, role: Option<Role>) -> AgentRecord {
        AgentRecord {
            started_by: None,
            host: None,
            name: name.into(),
            pane_id: "p1".into(),
            env_pane_id: None,
            env_pane_shell: None,
            tab_id: None,
            session_id: None,
            repo: "/src/repo".into(),
            worktree: None,
            branch: None,
            workspace: "w1".into(),
            workspace_label: None,
            claude_args: vec![],
            prompt: None,
            prompt_sent: true,
            created: "2026-11-01T00:00:00Z".into(),
            retired: true,
            retired_at: None,
            outcome: None,
            released_at: None,
            herd: None,
            shepherd: None,
            template: None,
            params: None,
            socket: None,
            process: None,
            role,
            attended: None,
            restarted_at: None,
            no_slot: false,
            fold: false,
            after_merge: None,
            merged_prs: Default::default(),
            unsandboxed: None,
            sockets_unblocked: None,
            claude_config_dir: None,
            earlier: vec![],
            unknown: Default::default(),
        }
    }

    #[test]
    fn every_allowed_permission_mode_passes_in_both_forms_and_no_other_does() {
        let args = |line: &str| line.split(' ').map(String::from).collect::<Vec<_>>();
        for mode in ["default", "manual", "auto", "plan"] {
            let spaced = args(&format!("--permission-mode {mode}"));
            let inline = args(&format!("--permission-mode={mode}"));
            assert_eq!(allowed_len(&spaced), Some(2), "{mode}");
            assert_eq!(allowed_len(&inline), Some(1), "{mode}");
            assert!(outside_allowlist(&spaced).is_empty(), "{mode}");
            assert!(outside_allowlist(&inline).is_empty(), "{mode}");
        }
        for mode in ["acceptEdits", "dontAsk", "bypassPermissions", ""] {
            let spaced = args(&format!("--permission-mode {mode}"));
            let inline = args(&format!("--permission-mode={mode}"));
            assert_eq!(allowed_len(&spaced), None, "{mode}");
            assert_eq!(allowed_len(&inline), None, "{mode}");
        }
    }

    #[test]
    fn creating_the_state_names_the_broker_folder_it_could_not_make() {
        for blocker in ["broker", "broker/lead-h"] {
            let root = tempfile::tempdir().unwrap();
            let paths = Paths::under(root.path());
            let path = paths.state_dir().join(blocker);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "").unwrap();

            let err = create_state(&paths, "lead-h").unwrap_err();

            assert_eq!(err.to_string(), format!("create {}", path.display()));
        }
    }

    #[test]
    fn a_retire_removes_only_a_launched_leads_files_never_another_leads_by_a_dotted_name() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::under(root.path());
        let dir = paths.config_dir().join("sandbox");
        std::fs::create_dir_all(&dir).unwrap();
        let files = ["lead-x.json", "lead-x.mcp.json", "lead-x.lead.json"];
        let guard = Guard::new(paths.clone(), None);

        for name in ["lead-x.lead", "lead-x.mcp", "lh-1"] {
            for file in files {
                std::fs::write(dir.join(file), "{}").unwrap();
            }

            assert_eq!(
                guard.forget_launch(&entry(name, Some(Role::Lead)), true),
                Vec::<String>::new(),
                "{name}"
            );
            for file in files {
                assert!(dir.join(file).exists(), "{name} removed {file}");
            }
        }

        let removed = guard.forget_launch(&entry("lead-x", Some(Role::Lead)), true);

        assert_eq!(
            removed,
            [
                format!("removed {}", dir.join("lead-x.mcp.json").display()),
                format!("removed {}", dir.join("lead-x.json").display()),
            ]
        );
        assert!(dir.join("lead-x.lead.json").exists());
    }

    #[test]
    fn retiring_a_plain_spawn_that_reuses_a_retired_leads_name_leaves_the_leads_files() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::under(root.path());
        let dir = paths.config_dir().join("sandbox");
        std::fs::create_dir_all(&dir).unwrap();
        let files = ["lead-h.json", "lead-h.mcp.json", "lead-h.lead.json"];
        for file in files {
            std::fs::write(dir.join(file), "{}").unwrap();
        }
        let guard = Guard::new(paths, None);

        let removed = guard.forget_launch(&entry("lead-h", None), true);

        assert_eq!(removed, Vec::<String>::new());
        for file in files {
            assert!(dir.join(file).exists(), "{file}");
        }
    }

    #[test]
    fn a_retire_by_anyone_removes_a_sandboxed_workers_settings_mcp_config_and_record_once_its_claude_has_ended()
     {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::under(root.path());
        let dir = paths.config_dir().join("sandbox");
        std::fs::create_dir_all(&dir).unwrap();
        let files = ["w1.json", "w1.mcp.json", "w1.member.json"];
        for file in files {
            std::fs::write(dir.join(file), "{}").unwrap();
        }

        let guard = Guard::new(paths.clone(), Some("lead-h".into()));
        assert_eq!(
            guard.forget_launch(&entry("w1", None), false),
            Vec::<String>::new()
        );
        for file in files {
            assert!(dir.join(file).exists(), "{file}");
        }

        let removed = guard.forget_launch(&entry("w1", None), true);

        assert_eq!(
            removed,
            files.map(|file| format!("removed {}", dir.join(file).display()))
        );
    }

    #[test]
    fn an_edit_rule_is_confined_only_when_no_segment_climbs_and_it_lies_beneath_an_own_write() {
        let home = Path::new("/home/me");
        let worktree = Path::new("/a/wt");
        let own_writes = [worktree.to_path_buf(), home.join("own")];
        let cases = [
            ("Edit(//a/wt2/**)", false),
            ("Edit(/src/../../**)", false),
            ("Edit(src/*/../../../**)", false),
            ("Edit(src/**/..)", false),
            ("Edit(src/**)", true),
            ("Edit(~/own/**)", true),
        ];
        for (rule, confined) in cases {
            let settings = serde_json::json!({"permissions": {"allow": [rule]}});
            let found = permission_loosenings(
                &settings,
                Path::new("settings.json"),
                worktree,
                worktree,
                home,
                &own_writes,
            );
            assert_eq!(found.is_empty(), confined, "{rule}: {found:?}");
        }
    }

    #[test]
    fn an_answer_cuts_a_private_name_from_each_setting_that_loosens_a_sandbox() {
        let root = tempfile::tempdir().unwrap();
        let answer = private_names::tests::answer(root.path(), "topsecret", "bobby", "");
        let claude_dir = root.path().join("topsecret/.claude");
        std::fs::create_dir_all(&claude_dir).unwrap();
        let settings = serde_json::json!({
            "sandbox": {
                "excludedCommands": ["/srv/topsecret/run"],
                "filesystem": {"allowWrite": ["/srv/topsecret/w"], "allowRead": ["/srv/bobby/r"]},
            },
            "permissions": {
                "additionalDirectories": ["/srv/topsecret/d"],
                "allow": ["Edit(//srv/topsecret/**)"],
            },
        });
        std::fs::write(claude_dir.join("settings.json"), settings.to_string()).unwrap();
        let broken = root.path().join("bobby");
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::write(broken.join("settings.json"), "{").unwrap();
        let own = serde_json::json!({"sandbox": {"filesystem": {"allowRead": ["/x"]}}});
        let worktree = root.path().join("wt");

        let found = private_names::answering(&answer, || {
            loosenings(
                &[claude_dir, broken],
                root.path(),
                &worktree,
                &worktree,
                &own,
            )
        });
        let (unread, found) = found.split_last().unwrap();
        assert!(
            unread.contains("/[private]/settings.json: can't parse it"),
            "{unread}"
        );

        let shown: Vec<&str> = (found.iter())
            .map(|line| line.split_once("settings.json: ").unwrap().1)
            .collect();
        assert_eq!(
            shown,
            [
                "sandbox.excludedCommands runs \"/srv/[private]/run\" outside it",
                "sandbox.filesystem.allowWrite opens /srv/[private]/w to writes",
                "sandbox.filesystem.allowRead opens /srv/[private]/r to reads",
                "permissions.additionalDirectories opens /srv/[private]/d to writes",
                "permissions.allow opens Edit(//srv/[private]/**) to writes",
            ]
        );
        assert!(!found.concat().contains("topsecret"), "{found:#?}");
    }

    #[test]
    fn an_answer_cuts_a_private_name_from_a_claude_version_and_a_temp_dir() {
        let root = tempfile::tempdir().unwrap();
        let answer = private_names::tests::answer(root.path(), "machine", "name", "");
        let temp = root.path().join("machine");
        let worktree = temp.join("wt");
        std::fs::create_dir_all(&worktree).unwrap();

        let (old, exposed) = private_names::answering(&answer, || {
            let old = claude_new_enough("machine: no such").unwrap_err();
            (old.why, temp_dir_exposure(&worktree, Some(&temp)).unwrap())
        });

        assert!(
            old.starts_with("Claude Code \"[private]:\" is older"),
            "{old}"
        );
        assert!(
            exposed.contains("[private], which Claude Code's"),
            "{exposed}"
        );
    }

    #[test]
    fn an_allow_read_counts_when_it_or_a_glob_it_holds_could_match_a_denied_path() {
        let home = Path::new("/home/me");
        let own = serde_json::json!({"sandbox": {"filesystem": {"denyRead": [
            "/home/me/.local/state/loopherd/locks",
            "/home/me/.claude/secret",
        ]}}});
        let cases = [
            ("~/.local/state/loopherd/*", true),
            ("~/.local/state/loopherd/lock?", true),
            ("~/.local/state/loopherd/[l]ocks", true),
            ("~/.local/state/*/locks", true),
            ("~/.local/state/loopherd/locks/*.lock", true),
            ("~/.local/state/loopherd/other/*", false),
            ("/srv/*", false),
            // Relative entries resolve against ~/.claude, not the worktree.
            ("secret", true),
            ("notes", false),
        ];
        for (entry, counts) in cases {
            let user = serde_json::json!({"sandbox": {"filesystem": {"allowRead": [entry]}}});
            let claude_dir = home.join(".claude");
            let found = sandbox_loosenings(
                &user,
                Path::new("settings.json"),
                &claude_dir,
                home,
                &own,
                &[],
            );
            assert_eq!(!found.is_empty(), counts, "{entry}: {found:?}");
        }
    }

    #[test]
    fn a_workers_settings_dont_make_it_a_calling_lead() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::under(root.path());
        let dir = paths.config_dir().join("sandbox");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("w1.member.json"), "{}").unwrap();
        let settings = settings_file(&paths, "w1").display().to_string();
        let mut procs = crate::process::FakeProcs::pane();
        procs.set_cmdline(30, &["claude", "--settings", &settings]);
        procs.add(40, "/usr/bin/loopherd", 30, 400);

        assert_eq!(
            calling_lead(&paths, &crate::ledger::MemLedger::default(), &procs, 40).unwrap(),
            None
        );
    }

    #[test]
    fn an_install_leads_own_settings_confine_an_edit_rule_beneath_local_bin() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths {
            home: root.path().join("home"),
            ..Paths::under(root.path())
        };
        std::fs::create_dir_all(paths.herds_dir()).unwrap();
        std::fs::write(
            paths.herds_dir().join("h.toml"),
            "repo = \"/src/repo\"\nworkspace = \"w1\"\n[lead]\nprompt = \"go\"\ninstall = true\n",
        )
        .unwrap();
        std::fs::create_dir_all(paths.home.join(".claude")).unwrap();
        std::fs::write(
            paths.home.join(".claude/settings.json"),
            r#"{"permissions": {"allow": ["Edit(~/.local/bin/**)"]}}"#,
        )
        .unwrap();

        assert_eq!(
            loosened(&paths, "lead-h", "h").unwrap(),
            Vec::<String>::new()
        );
    }

    #[test]
    fn loosenings_come_from_both_the_homes_claude_dir_and_the_claude_config_dir() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let config_dir = root.path().join("cfg");
        let worktree = root.path().join("wt");
        let paths = Paths {
            home: home.clone(),
            claude_config_dir: Some(config_dir.clone()),
            ..Paths::under(root.path())
        };
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        let home_file = home.join(".claude/settings.json");
        std::fs::write(
            &home_file,
            r#"{"sandbox": {"excludedCommands": ["home-only"]}}"#,
        )
        .unwrap();
        std::fs::create_dir_all(&config_dir).unwrap();
        let config_file = config_dir.join("settings.json");
        std::fs::write(
            &config_file,
            r#"{"sandbox": {"excludedCommands": ["rm"]},
                "permissions": {"allow": ["Edit(/notes/**)"]}}"#,
        )
        .unwrap();
        let own = json!({"sandbox": {"filesystem": {"allowWrite": [
            config_dir.join("notes").display().to_string()
        ]}}});

        assert_eq!(
            loosenings(&paths.user_claude_dirs(), &home, &worktree, &worktree, &own),
            vec![
                format!(
                    "{}: sandbox.excludedCommands runs \"home-only\" outside it",
                    home_file.display()
                ),
                format!(
                    "{}: sandbox.excludedCommands runs \"rm\" outside it",
                    config_file.display()
                ),
            ]
        );
    }

    #[test]
    fn a_relative_allow_read_in_the_claude_config_dir_resolves_against_that_dir() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let config_dir = root.path().join("cfg");
        let worktree = root.path().join("wt");
        let paths = Paths {
            home: home.clone(),
            claude_config_dir: Some(config_dir.clone()),
            ..Paths::under(root.path())
        };
        std::fs::create_dir_all(&config_dir).unwrap();
        let file = config_dir.join("settings.json");
        std::fs::write(
            &file,
            r#"{"sandbox": {"filesystem": {"allowRead":
                ["denied-in-config-dir", "denied-in-home"]}}}"#,
        )
        .unwrap();
        let own = json!({"sandbox": {"filesystem": {"denyRead": [
            config_dir.join("denied-in-config-dir"),
            home.join(".claude/denied-in-home"),
        ]}}});

        assert_eq!(
            loosenings(&paths.user_claude_dirs(), &home, &worktree, &worktree, &own),
            [format!(
                "{}: sandbox.filesystem.allowRead opens denied-in-config-dir to reads",
                file.display()
            )]
        );
    }

    #[test]
    fn loosenings_come_from_the_homes_claude_dir_without_a_config_dir() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let worktree = root.path().join("wt");
        let file = home.join(".claude/settings.json");
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::fs::write(&file, r#"{"sandbox": {"excludedCommands": ["rm"]}}"#).unwrap();
        let expected = vec![format!(
            "{}: sandbox.excludedCommands runs \"rm\" outside it",
            file.display()
        )];

        for claude_config_dir in [None, Some(home.join(".claude"))] {
            let paths = Paths {
                home: home.clone(),
                claude_config_dir,
                ..Paths::under(root.path())
            };
            assert_eq!(
                loosenings(
                    &paths.user_claude_dirs(),
                    &home,
                    &worktree,
                    &worktree,
                    &json!({})
                ),
                expected
            );
        }
    }

    #[test]
    fn the_calling_lead_is_the_one_whose_settings_an_ancestor_claude_was_started_with() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::under(root.path());
        let settings = settings_file(&paths, "lead-h").display().to_string();
        let mut procs = crate::process::FakeProcs::pane();
        procs.set_cmdline(30, &["claude", "--settings", &settings]);
        procs.add(40, "/bin/bash", 30, 400);
        procs.add(50, "/usr/bin/loopherd", 40, 500);

        assert_eq!(
            calling_lead(&paths, &crate::ledger::MemLedger::default(), &procs, 50).unwrap(),
            Some("lead-h".into())
        );

        let elsewhere = root.path().join("lead-h.json").display().to_string();
        procs.set_cmdline(30, &["claude", "--settings", &elsewhere]);
        assert_eq!(
            calling_lead(&paths, &crate::ledger::MemLedger::default(), &procs, 50).unwrap(),
            None
        );
    }

    /// A ledger holding lead `name`, kept in `paths`' config dir, whose claimed Claude is `process`.
    fn ledger_with_lead(paths: &Paths, name: &str, process: Process) -> crate::ledger::MemLedger {
        let kept = lead_file(paths, name);
        std::fs::create_dir_all(kept.parent().unwrap()).unwrap();
        std::fs::write(&kept, r#"{"herd": "h", "args": []}"#).unwrap();
        let lead = AgentRecord {
            process: Some(process),
            retired: false,
            ..entry(name, Some(Role::Lead))
        };
        crate::ledger::MemLedger([(name.to_string(), lead)].into(), vec![])
    }

    #[test]
    fn a_lead_relaunched_without_its_settings_is_still_the_calling_lead_by_its_claimed_process() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::under(root.path());
        let ledger = ledger_with_lead(
            &paths,
            "lead-h",
            Process {
                pid: 30,
                start: 300,
            },
        );
        let mut procs = crate::process::FakeProcs::pane();
        procs.set_cmdline(
            30,
            &[r"C:\Users\u\.local\bin\claude.exe", "--resume", "abc"],
        );
        procs.add(40, r"C:\Program Files\Git\bin\bash.exe", 30, 400);
        procs.add(50, r"C:\Users\u\.local\bin\loopherd.exe", 40, 500);

        assert_eq!(
            calling_lead(&paths, &ledger, &procs, 50).unwrap(),
            Some("lead-h".into())
        );

        procs.add(30, crate::process::CLAUDE, 20, 999);
        assert_eq!(
            calling_lead(&paths, &ledger, &procs, 50).unwrap(),
            None,
            "a reused pid is not the lead's Claude"
        );
    }

    #[test]
    fn another_hosts_lead_is_not_the_calling_lead_by_a_process_here_with_its_pid_and_start() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::under(root.path());
        let process = Process {
            pid: 30,
            start: 300,
        };
        let mut ledger = ledger_with_lead(&paths, "lead-h", process);
        let mut procs = crate::process::FakeProcs::pane();
        procs.add(40, "/usr/bin/loopherd", 30, 400);
        assert_eq!(
            calling_lead(&paths, &ledger, &procs, 40).unwrap(),
            Some("lead-h".into())
        );

        ledger.0.get_mut("lead-h").unwrap().host = Some("laptop".into());

        assert_eq!(calling_lead(&paths, &ledger, &procs, 40).unwrap(), None);
    }

    #[test]
    fn launch_flags_naming_a_file_in_another_case_or_separator_match_only_on_windows() {
        let mut paths = Paths::under(Path::new("/Users/U/loopherd"));
        let respelled = |file: PathBuf| {
            let file = file.display().to_string();
            file.replace('/', "\\").to_uppercase()
        };
        let args = [
            "--settings".into(),
            respelled(settings_file(&paths, "lead-h")),
            "--strict-mcp-config".into(),
            "--mcp-config".into(),
            respelled(mcp_file(&paths, "lead-h")),
        ];

        paths.native_windows = true;
        assert_eq!(
            missing_launch_flags(&paths, "lead-h", &args),
            Vec::<String>::new()
        );
        assert!(!launched_with_settings(&paths, "lead-g", &args));

        paths.native_windows = false;
        assert_eq!(missing_launch_flags(&paths, "lead-h", &args).len(), 2);
    }

    #[test]
    fn a_claimed_process_names_only_a_lead_loopherd_keeps() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::under(root.path());
        let mut ledger = ledger_with_lead(
            &paths,
            "lead-h",
            Process {
                pid: 30,
                start: 300,
            },
        );
        let mut procs = crate::process::FakeProcs::pane();
        procs.add(40, "/usr/bin/loopherd", 30, 400);
        std::fs::remove_file(lead_file(&paths, "lead-h")).unwrap();
        assert_eq!(calling_lead(&paths, &ledger, &procs, 40).unwrap(), None);

        ledger_with_lead(
            &paths,
            "lead-h",
            Process {
                pid: 30,
                start: 300,
            },
        );
        ledger.0.get_mut("lead-h").unwrap().role = None;
        assert_eq!(
            calling_lead(&paths, &ledger, &procs, 40).unwrap(),
            None,
            "a worker's claimed process is no lead's"
        );
    }

    #[test]
    fn the_kept_path_drops_every_entry_a_lead_could_plant_in() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::under(root.path());
        std::fs::create_dir_all(paths.herds_dir()).unwrap();
        let repo = root.path().join("repo");
        std::fs::write(
            paths.herds_dir().join("h.toml"),
            format!(
                "repo = {repo:?}\nworkspace = \"w1\"\n[lead]\nprompt = \"go\"\nsandbox = \"prefer\"\n"
            ),
        )
        .unwrap();
        let lead = Lead {
            herd: "h".into(),
            args: vec![],
            path: Some("/planted".into()),
        };
        let worktree = worktree_path(&repo, "lead-h");
        let temp = std::env::temp_dir().join("x");
        let given = [
            "/usr/bin",
            "",
            "bin",
            "/dev/shm/bin",
            temp.to_str().unwrap(),
            worktree.join("bin").to_str().unwrap(),
            paths.state_dir().join("bin").to_str().unwrap(),
            "/bin",
        ]
        .join(":");

        // `prefer` with no sandbox keeps the record before refusing any entry.
        start(
            &paths,
            "lead-h",
            &lead,
            &|| {
                Err(Unavailable {
                    why: "none".into(),
                    fix: "none".into(),
                })
            },
            ArgsFrom::Fresh,
            Some(given.as_ref()),
        )
        .unwrap();

        let kept = Lead::kept(&paths, "lead-h").unwrap().unwrap();
        assert_eq!(kept.path.as_deref(), Some("/usr/bin:/bin"));
    }

    #[test]
    fn a_corrupt_kept_record_is_replaced_and_owes_its_broker_a_restart() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::under(root.path());
        std::fs::create_dir_all(paths.herds_dir()).unwrap();
        let repo = root.path().join("repo");
        std::fs::write(
            paths.herds_dir().join("h.toml"),
            format!(
                "repo = {repo:?}\nworkspace = \"w1\"\n[lead]\nprompt = \"go\"\nsandbox = \"prefer\"\n"
            ),
        )
        .unwrap();
        std::fs::create_dir_all(paths.config_dir().join("sandbox")).unwrap();
        std::fs::write(lead_file(&paths, "lead-h"), "{\"herd\": \"h\", \"ar").unwrap();
        let lead = Lead {
            herd: "h".into(),
            args: vec![],
            path: None,
        };

        start(
            &paths,
            "lead-h",
            &lead,
            &|| {
                Err(Unavailable {
                    why: "none".into(),
                    fix: "none".into(),
                })
            },
            ArgsFrom::Fresh,
            Some("/usr/bin".as_ref()),
        )
        .unwrap();

        let kept = Lead::kept(&paths, "lead-h").unwrap().unwrap();
        assert_eq!(kept.path.as_deref(), Some("/usr/bin"));
        assert!(crate::broker::restart_owed(&paths, "lead-h"));
    }

    #[test]
    fn a_path_a_lead_could_plant_in_throughout_is_kept_as_none_not_empty() {
        let temp = std::env::temp_dir().join("bin");
        let given = ["", "bin", "/dev/shm/bin", temp.to_str().unwrap()].join(":");

        assert_eq!(recorded_path(Some(given.as_ref()), &[]), None);
        assert_eq!(recorded_path(None, &[]), None);
    }

    #[test]
    fn a_path_entry_that_isnt_utf8_is_dropped_alone() {
        use std::os::unix::ffi::OsStrExt;
        let given = std::ffi::OsStr::from_bytes(b"/usr/bin:/opt/\xff/bin:/bin");

        assert_eq!(
            recorded_path(Some(given), &[]).as_deref(),
            Some("/usr/bin:/bin")
        );
    }

    #[test]
    fn a_private_dir_falls_back_to_the_running_tests_target_dir_then_the_packages() {
        let package_target = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target");
        let exe = Path::new("/elsewhere/target/debug/deps/loopherd-0123");
        let runtime_and_home = |var: &str| match var {
            "XDG_RUNTIME_DIR" => Some("/run/user/1".into()),
            "HOME" => Some("/home/u".into()),
            _ => None,
        };

        assert_eq!(
            private_dir_parents(|_| None, Some(exe)),
            [
                PathBuf::from("/elsewhere/target/debug/deps"),
                package_target.clone()
            ]
        );
        assert_eq!(
            private_dir_parents(|_| None, None),
            std::slice::from_ref(&package_target)
        );
        assert_eq!(
            private_dir_parents(runtime_and_home, Some(exe)),
            [
                PathBuf::from("/run/user/1"),
                PathBuf::from("/home/u"),
                PathBuf::from("/elsewhere/target/debug/deps"),
                package_target,
            ]
        );
    }

    /// Where to look for a private dir. The running test sits in
    /// `<target>/<profile>/deps/`, so its dir is the target dir however cargo
    /// was told it.
    fn private_dir_parents(
        var: impl Fn(&str) -> Option<OsString>,
        exe: Option<&Path>,
    ) -> Vec<PathBuf> {
        ["XDG_RUNTIME_DIR", "HOME"]
            .into_iter()
            .filter_map(&var)
            .map(PathBuf::from)
            .chain(exe.and_then(Path::parent).map(Path::to_path_buf))
            .chain([PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target")])
            .collect()
    }

    /// A dir no world-writable dir holds, unlike the temp dir.
    fn private_dir() -> tempfile::TempDir {
        let exe = std::env::current_exe().ok();
        for parent in private_dir_parents(|var| std::env::var_os(var), exe.as_deref()) {
            let Ok(dir) = tempfile::tempdir_in(&parent) else {
                continue;
            };
            let real = dir.path().canonicalize().unwrap();
            if !under_world_writable(dir.path()) && !under_world_writable(&real) {
                return dir;
            }
        }
        panic!("needs $XDG_RUNTIME_DIR, $HOME or the target dir outside any world-writable dir");
    }

    #[test]
    fn symlinked_and_missing_path_entries_are_judged_where_they_resolve() {
        use std::os::unix::fs::symlink;
        let root = private_dir();
        let root = root.path();
        let worktree = root.join("worktree");
        let state = root.join("state");
        for dir in [
            &worktree,
            &state,
            &root.join("real/bin"),
            &worktree.join("sub"),
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        symlink(&worktree, root.join("to-worktree")).unwrap();
        symlink(&state, root.join("to-state")).unwrap();
        symlink(std::env::temp_dir(), root.join("to-temp")).unwrap();
        let gone = std::env::temp_dir().join(format!("gone-{}", std::process::id()));
        symlink(&gone, root.join("dangling")).unwrap();
        symlink(root.join("real"), root.join("to-real")).unwrap();
        symlink(root.join("real"), worktree.join("link")).unwrap();
        symlink(worktree.join("link"), root.join("via-worktree")).unwrap();
        symlink(worktree.join("sub/../../real/bin"), root.join("climbs-out")).unwrap();
        let entry = |rel: &str| root.join(rel).display().to_string();
        let given = [
            entry("to-worktree/bin"),
            entry("to-state"),
            entry("to-temp/not-yet/bin"),
            entry("dangling/bin"),
            entry("missing/../to-worktree"),
            entry("via-worktree/bin"),
            entry("via-worktree/bin/"),
            entry("climbs-out"),
            entry("real/bin/../bin"),
            entry("real/bin"),
            entry("to-real/bin"),
            entry("not-yet/bin"),
        ]
        .join(":");

        let kept = recorded_path(Some(given.as_ref()), &[&worktree, &state]);

        let expected = [
            entry("real/bin/../bin"),
            entry("real/bin"),
            entry("to-real/bin"),
            entry("not-yet/bin"),
        ];
        assert_eq!(kept, Some(expected.join(":")));
    }

    #[test]
    fn a_plantable_path_refuses_the_start_before_any_launch_file_is_written() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::under(root.path());
        std::fs::create_dir_all(paths.herds_dir()).unwrap();
        let repo = root.path().join("repo");
        std::fs::write(
            paths.herds_dir().join("h.toml"),
            format!("repo = {repo:?}\nworkspace = \"w1\"\n[lead]\nprompt = \"go\"\n"),
        )
        .unwrap();
        let lead = Lead {
            herd: "h".into(),
            args: vec![],
            path: None,
        };

        let err = start(
            &paths,
            "lead-h",
            &lead,
            &|| Ok(Sockets::Blocked),
            ArgsFrom::Fresh,
            Some("/usr/bin::/bin".as_ref()),
        )
        .err()
        .unwrap();

        assert!(
            format!("{err:#}").contains("PATH has an empty entry"),
            "{err:#}"
        );
        for file in ["lead-h.lead.json", "lead-h.mcp.json", "lead-h.json"] {
            let file = paths.config_dir().join("sandbox").join(file);
            assert!(!file.exists(), "{} was written", file.display());
        }
    }

    #[test]
    fn a_credentials_refusal_from_its_settings_leaves_no_launch_file() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::under(root.path());
        std::fs::create_dir_all(paths.herds_dir()).unwrap();
        let repo = root.path().join("repo");
        std::fs::write(
            paths.herds_dir().join("h.toml"),
            format!(
                "repo = {repo:?}\nworkspace = \"w1\"\n[lead]\nprompt = \"go\"\n\
                 merge_guard = \"credentials\"\ninstall = true\n"
            ),
        )
        .unwrap();
        let lead = Lead {
            herd: "h".into(),
            args: vec![],
            path: None,
        };

        let err = start(
            &paths,
            "lead-h",
            &lead,
            &|| Ok(Sockets::Blocked),
            ArgsFrom::Fresh,
            Some("/usr/bin:/bin".as_ref()),
        )
        .err()
        .unwrap();

        assert!(format!("{err:#}").contains("install = true"), "{err:#}");
        for file in ["lead-h.lead.json", "lead-h.mcp.json", "lead-h.json"] {
            let file = paths.config_dir().join("sandbox").join(file);
            assert!(!file.exists(), "{} was written", file.display());
        }
    }

    /// Lead `lead-h` of credentials herd `h`, with its key and token, its home under `root`.
    fn credentials_lead(root: &Path) -> Paths {
        let mut paths = Paths::under(root);
        paths.home = root.join("home");
        std::fs::create_dir_all(&paths.home).unwrap();
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        crate::worktree::testing::git(&repo, &["init", "--quiet"]).unwrap();
        let url = "https://github.com/acme/widgets.git";
        crate::worktree::testing::git(&repo, &["remote", "add", "origin", url]).unwrap();
        std::fs::create_dir_all(paths.herds_dir()).unwrap();
        std::fs::write(
            paths.herds_dir().join("h.toml"),
            format!(
                "repo = {repo:?}\nworkspace = \"w1\"\n[lead]\nprompt = \"go\"\n\
                 merge_guard = \"credentials\"\n[worker]\nsandbox = \"require\"\n"
            ),
        )
        .unwrap();
        let credentials = paths.config_dir().join("credentials");
        std::fs::create_dir_all(&credentials).unwrap();
        std::fs::write(credentials.join("h.key"), "a private key\n").unwrap();
        std::fs::write(credentials.join("h.token"), "github_pat_1\n").unwrap();
        paths
    }

    /// Paths for herd `h`, whose repo is `repo`, a checkout whose `.git` file says `gitdir`,
    /// as does that of `lead-h`'s linked worktree.
    fn lead_in_checkout(root: &Path, repo: &Path, gitdir: &str) -> Paths {
        let mut paths = Paths::under(root);
        paths.home = root.join("home");
        std::fs::create_dir_all(&paths.home).unwrap();
        let worktree = worktree_path(repo, "lead-h");
        for (checkout, gitdir) in [
            (repo, PathBuf::from(gitdir)),
            (&worktree, repo.join(gitdir)),
        ] {
            std::fs::create_dir_all(checkout).unwrap();
            let text = format!("gitdir: {}\n", gitdir.display());
            std::fs::write(checkout.join(".git"), text).unwrap();
        }
        std::fs::create_dir_all(paths.herds_dir()).unwrap();
        std::fs::write(
            paths.herds_dir().join("h.toml"),
            format!("repo = {repo:?}\nworkspace = \"w1\"\n[lead]\nprompt = \"go\"\n"),
        )
        .unwrap();
        paths
    }

    #[test]
    fn a_lead_whose_main_checkout_cant_be_found_is_denied_its_repos_local_settings() {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("sub");
        let modules = root.path().join("super/.git/modules/sub");
        std::fs::create_dir_all(&modules).unwrap();
        let paths = lead_in_checkout(root.path(), &repo, modules.to_str().unwrap());

        let settings = settings(&paths, "lead-h", "h").unwrap();

        let deny = settings["permissions"]["deny"].as_array().unwrap();
        let local = format!("Edit(/{}/.claude/settings.local.json)", repo.display());
        assert!(deny.contains(&json!(local)), "{deny:?}");
    }

    #[test]
    fn a_lead_on_the_serving_machine_cant_read_its_authority_dir_but_one_joined_still_can() {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("app");
        std::fs::create_dir_all(root.path().join("main/.git/worktrees/app")).unwrap();
        let paths = lead_in_checkout(root.path(), &repo, "../main/.git/worktrees/app");
        let authority = paths.config_dir().join("authority");
        std::fs::create_dir_all(&authority).unwrap();
        std::fs::write(authority.join("local.json"), "{}").unwrap();
        let hidden = |settings: &Value| {
            let read = json!(format!("Read(/{}/**)", authority.display()));
            let fs = &settings["sandbox"]["filesystem"]["denyRead"];
            let denied = fs
                .as_array()
                .unwrap()
                .contains(&json!(authority.display().to_string()));
            let denied_to_tools = settings["permissions"]["deny"]
                .as_array()
                .unwrap()
                .contains(&read);
            (denied, denied_to_tools)
        };

        let serving = settings(&paths, "lead-h", "h").unwrap();
        std::fs::write(authority.join("client.json"), "{}").unwrap();
        let joined = settings(&paths, "lead-h", "h").unwrap();

        assert_eq!(hidden(&serving), (true, true));
        assert_eq!(hidden(&joined), (true, true));

        std::fs::write(
            paths.config_dir().join("config.toml"),
            "authority = \"https://desk:7443\"\n",
        )
        .unwrap();
        let joined = settings(&paths, "lead-h", "h").unwrap();
        assert_eq!(hidden(&joined), (false, false));
    }

    #[test]
    fn a_lead_on_a_paired_machine_cant_read_its_token_even_one_written_before_the_file_exists() {
        for config in [
            "authority = \"https://desk:7443\"\n",
            "[authority]\nurl = \"https://desk:7443\"\n",
        ] {
            let root = tempfile::tempdir().unwrap();
            let repo = root.path().join("app");
            std::fs::create_dir_all(root.path().join("main/.git/worktrees/app")).unwrap();
            let paths = lead_in_checkout(root.path(), &repo, "../main/.git/worktrees/app");
            std::fs::write(paths.config_dir().join("config.toml"), config).unwrap();
            let private = paths.config_dir().join("authority/private");
            assert!(!private.exists());

            let settings = settings(&paths, "lead-h", "h").unwrap();

            // The sandbox can cover only a dir that exists, so it is made now.
            let mode = crate::platform::mode_of(&private).unwrap();
            assert_eq!(mode & 0o777, 0o700, "{config}");
            let denied =
                |list: &Value, entry: String| list.as_array().unwrap().contains(&json!(entry));
            let fs = &settings["sandbox"]["filesystem"];
            assert!(
                denied(&fs["denyRead"], private.display().to_string()),
                "{fs}"
            );
            let deny = &settings["permissions"]["deny"];
            assert!(
                denied(deny, format!("Read(/{}/**)", private.display())),
                "{deny}"
            );
            let authority = paths.config_dir().join("authority").display().to_string();
            assert!(!denied(&fs["denyRead"], authority), "{fs}");
        }
    }

    #[test]
    fn an_unreadable_config_toml_leaves_a_pairing_readable_but_not_a_serving_machines_token() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::under(root.path());
        let authority = paths.config_dir().join("authority");
        std::fs::create_dir_all(&authority).unwrap();
        std::fs::write(paths.config_dir().join("config.toml"), "authority = \n").unwrap();
        let denied = || hidden_authority(paths.config_dir());

        let unpaired = denied();
        let client = r#"{"url": "https://desk:7443", "device": "laptop", "token": "t"}"#;
        std::fs::write(authority.join("client.json"), client).unwrap();
        let joined = denied();
        std::fs::write(authority.join("local.json"), "{}").unwrap();
        let served_here = denied();

        assert_eq!(unpaired, authority);
        assert_eq!(joined, authority.join("private"));
        assert_eq!(served_here, authority);
    }

    #[test]
    fn a_lead_written_before_serve_first_runs_cant_read_the_authority_dir_it_makes() {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("app");
        std::fs::create_dir_all(root.path().join("main/.git/worktrees/app")).unwrap();
        let paths = lead_in_checkout(root.path(), &repo, "../main/.git/worktrees/app");
        let authority = paths.config_dir().join("authority");
        assert!(!authority.exists());

        let settings = settings(&paths, "lead-h", "h").unwrap();

        assert!(authority.is_dir());
        let read = json!(format!("Read(/{}/**)", authority.display()));
        assert!(
            settings["permissions"]["deny"]
                .as_array()
                .unwrap()
                .contains(&read)
        );
        let fs = settings["sandbox"]["filesystem"]["denyRead"]
            .as_array()
            .unwrap();
        assert!(
            fs.contains(&json!(authority.display().to_string())),
            "{fs:?}"
        );
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&authority).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[test]
    fn a_main_checkout_found_through_a_relative_gitdir_is_denied_by_its_plain_path() {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("linked");
        std::fs::create_dir_all(root.path().join("main/.git/worktrees/linked")).unwrap();
        let paths = lead_in_checkout(root.path(), &repo, "../main/.git/worktrees/linked");

        let settings = settings(&paths, "lead-h", "h").unwrap();

        let deny = settings["permissions"]["deny"].as_array().unwrap();
        let main = root.path().join("main/.claude/settings.local.json");
        assert!(
            deny.contains(&json!(format!("Edit(/{})", main.display()))),
            "{deny:?}"
        );
        assert!(
            !deny
                .iter()
                .any(|rule| rule.as_str().unwrap().contains("..")),
            "{deny:?}"
        );
    }

    #[test]
    fn a_credentials_leads_settings_hide_the_gh_dir_its_env_moves() {
        let root = tempfile::tempdir().unwrap();
        let mut paths = credentials_lead(root.path());
        paths.env = |name| (name == "XDG_CONFIG_HOME").then(|| "/home/me/.xdg".into());

        let settings = settings(&paths, "lead-h", "h").unwrap();

        let deny_read = settings["sandbox"]["filesystem"]["denyRead"]
            .as_array()
            .unwrap();
        assert!(
            deny_read.contains(&json!("/home/me/.xdg/gh")),
            "{deny_read:?}"
        );
    }

    #[test]
    fn a_credentials_leads_settings_hide_the_windows_drives_its_machine_mounts() {
        let root = tempfile::tempdir().unwrap();
        let paths = credentials_lead(root.path());
        let machine = crate::credentials::Machine {
            env: &|_| None,
            mounts: &|| Ok(b"Z: /mnt/zz drvfs rw 0 0\n".to_vec()),
            credential_helpers: &|_| String::new(),
        };

        let settings = settings_on(&paths, "lead-h", "h", &machine).unwrap();

        let deny_read = settings["sandbox"]["filesystem"]["denyRead"]
            .as_array()
            .unwrap();
        assert!(deny_read.contains(&json!("/mnt/zz")), "{deny_read:?}");
        let deny = settings["permissions"]["deny"].as_array().unwrap();
        assert!(deny.contains(&json!("Read(//mnt/zz/**)")), "{deny:?}");
    }

    #[test]
    fn a_credentials_leads_file_tools_go_through_the_proc_guard_it_cant_turn_off() {
        let root = tempfile::tempdir().unwrap();
        let paths = credentials_lead(root.path());

        let settings = settings(&paths, "lead-h", "h").unwrap();

        let groups = settings["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(groups.len(), 1, "{groups:?}");
        assert_eq!(groups[0]["matcher"], "Read|Grep");
        let command = groups[0]["hooks"][0]["command"].as_str().unwrap();
        let exe = std::env::current_exe().unwrap();
        assert!(
            command.starts_with(&format!("'{}' file-hook || ", exe.display())),
            "{command}"
        );
        assert!(command.ends_with("exit 2; }"), "{command}");
        assert_eq!(settings["disableAllHooks"], false);
    }

    #[test]
    fn the_loopherd_that_wrote_the_proc_guard_isnt_a_switch_change() {
        let root = tempfile::tempdir().unwrap();
        let paths = credentials_lead(root.path());
        let built = settings(&paths, "lead-h", "h").unwrap();
        let mut elsewhere = built.clone();
        let hook = &mut elsewhere["hooks"]["PreToolUse"][0]["hooks"][0]["command"];
        let command = hook.as_str().unwrap().to_string();
        let (_, run) = command.split_once("' ").unwrap();
        *hook = json!(format!("'/other/bin/loopherd' {run}"));

        assert_eq!(
            switch_settings(&built, &paths),
            switch_settings(&elsewhere, &paths)
        );
    }

    #[test]
    fn only_the_deny_a_launch_without_settings_ends_in_is_dropped_from_a_leads_recorded_args() {
        let own = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            lead_args_before_launch(&args)
        };
        let ours = "--disallowedTools=Artifact,mcp__*";
        let mcp = ["--strict-mcp-config", "--mcp-config", "x.json"];

        assert_eq!(
            own(&[&["--verbose"], &mcp[..], &[ours]].concat()),
            ["--verbose"]
        );
        assert_eq!(own(&[&[ours], &mcp[..], &[ours]].concat()), [ours]);
        assert_eq!(
            own(&[&[ours, "--settings", "s.json"], &mcp[..]].concat()),
            [ours]
        );
        assert_eq!(own(&[ours]), [ours], "no launch flags beside it");
    }

    #[test]
    fn a_hook_guarded_leads_settings_carry_no_proc_guard() {
        let root = tempfile::tempdir().unwrap();
        let paths = credentials_lead(root.path());
        let herd = paths.herds_dir().join("h.toml");
        let text = std::fs::read_to_string(&herd).unwrap();
        std::fs::write(&herd, text.replace("\"credentials\"", "\"hook\"")).unwrap();

        let settings = settings(&paths, "lead-h", "h").unwrap();

        assert!(settings.get("hooks").is_none(), "{settings}");
    }

    #[test]
    fn a_claude_json_copy_made_after_the_settings_isnt_a_switch_change() {
        let root = tempfile::tempdir().unwrap();
        let paths = credentials_lead(root.path());
        std::fs::write(paths.home.join(".claude.json.tmp.1.ab"), "{}").unwrap();
        let machine = crate::credentials::Machine {
            env: &|_| None,
            mounts: &|| Ok(vec![]),
            credential_helpers: &|_| String::new(),
        };
        let built = settings_on(&paths, "lead-h", "h", &machine).unwrap();

        std::fs::write(paths.home.join(".claude.json.tmp.2.cd"), "{}").unwrap();
        let current = settings_on(&paths, "lead-h", "h", &machine).unwrap();

        assert_ne!(built, current, "the new copy is denied");
        assert_eq!(
            switch_settings(&built, &paths),
            switch_settings(&current, &paths)
        );
    }

    #[test]
    fn a_credentials_leads_settings_deny_the_store_files_its_paths_git_helpers_name() {
        let root = tempfile::tempdir().unwrap();
        let mut paths = credentials_lead(root.path());
        paths.credential_helpers = |_| "store --file=/srv/git-store".to_string();

        let settings = settings(&paths, "lead-h", "h").unwrap();

        let deny_read = settings["sandbox"]["filesystem"]["denyRead"]
            .as_array()
            .unwrap();
        assert!(
            deny_read.contains(&json!("/srv/git-store")),
            "{deny_read:?}"
        );
    }

    #[test]
    fn this_machines_mounts_are_read_from_proc() {
        let direct = || std::fs::read("/proc/mounts").map_err(|e| e.kind());
        let paths = Paths::under(Path::new("/"));

        let before = direct();
        let read = (this_machine(&paths).mounts)().map_err(|e| e.kind());
        let after = direct();

        // A mount made between reads changes the file, so either side matching is enough.
        assert!(read == before || read == after, "{read:?}");
    }

    #[test]
    fn a_path_entry_a_lead_could_plant_loopherd_in_is_named() {
        let worktree = Path::new("/repo-worktrees/lead-h");
        let state = Path::new("/state/loopherd");
        let named = |path: &str| plantable_path_entry(Some(path.as_ref()), &[worktree, state]);

        assert_eq!(named("/usr/bin:/home/h/.local/bin"), None);
        assert_eq!(named("/usr/bin::/bin").as_deref(), Some("an empty entry"));
        assert_eq!(
            named("/usr/bin:node_modules/.bin").as_deref(),
            Some("the relative entry node_modules/.bin")
        );
        assert_eq!(
            named("/repo-worktrees/lead-h/bin:/usr/bin").as_deref(),
            Some("/repo-worktrees/lead-h/bin, inside /repo-worktrees/lead-h")
        );
        assert_eq!(named("/repo-worktrees/lead-hx/bin"), None);
    }

    #[test]
    fn a_lead_run_from_another_config_dir_is_refused_not_missed() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::under(&root.path().join("ours"));
        let theirs = root.path().join("theirs/sandbox");
        std::fs::create_dir_all(&theirs).unwrap();
        std::fs::write(theirs.join("lead-h.lead.json"), "{}").unwrap();
        let settings = theirs.join("lead-h.json").display().to_string();
        let mut procs = crate::process::FakeProcs::pane();
        procs.set_cmdline(30, &["claude", "--settings", &settings]);
        procs.add(50, "/usr/bin/loopherd", 30, 500);

        let err =
            calling_lead(&paths, &crate::ledger::MemLedger::default(), &procs, 50).unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            format!(
                "refused: an ancestor Claude runs lead lead-h from {}, not from this \
                 loopherd's config dir {}",
                theirs.display(),
                paths.config_dir().display()
            )
        );
    }

    #[test]
    fn only_socats_own_denial_counts_as_a_blocked_socket() {
        let denied = "2026/11/20 09:40:00 socat[7] E socket(1, 1, 0): Operation not permitted\n";
        assert_eq!(tried(false, denied), Tried::Blocked);
        assert_eq!(
            tried(
                false,
                "apply-seccomp: unshare(CLONE_NEWUSER): Operation not permitted\n"
            ),
            Tried::FailedSetup(
                "apply-seccomp: unshare(CLONE_NEWUSER): Operation not permitted".into()
            )
        );
        let connected = "2026/11/20 09:40:00 socat[7] N successfully connected from local \
                         address AF=1\n";
        assert_eq!(tried(true, connected), Tried::ConnectedThrough);
        assert_eq!(tried(true, "2.1.329 (Claude Code)\n"), Tried::NotAFilter);
        assert_eq!(
            tried(false, "error: unknown option '-u'\n"),
            Tried::NotAFilter
        );
        assert_eq!(
            tried(false, "mise ERROR no tasks defined\n"),
            Tried::NotAFilter
        );
    }

    /// A filter `program` whose run under the probe prints `stderr` and exits `code`.
    fn fake_filter(program: &'static str, stderr: &str, code: u8) -> Filter {
        let mut command = std::process::Command::new("sh");
        command.args([
            "-c",
            &format!("printf '%s' '{stderr}' >&2; exit {code}"),
            "sh",
        ]);
        Filter { program, command }
    }

    /// [`socket_filter`] with its socket under `/tmp`: under a long TMPDIR its
    /// path wouldn't fit in `sun_path`.
    fn probe(filters: impl Iterator<Item = Filter>) -> Sockets {
        socket_filter(filters, Path::new("/"), Path::new("/tmp"))
    }

    #[cfg(unix)]
    #[test]
    fn a_temp_dir_too_long_for_a_socket_is_told_to_be_shorter() {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let pad = 160 - root.path().as_os_str().len() - 1;
        let long = root.path().join("x".repeat(pad));
        std::fs::create_dir(&long).unwrap();

        assert_eq!(
            socket_filter(std::iter::empty(), Path::new("/"), &long),
            Sockets::Open(Unavailable {
                why: "no Unix socket to try its seccomp filter on".into(),
                fix: "set TMPDIR to a shorter path: a Unix socket's path under it is too long"
                    .into(),
            })
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_socket_that_fails_to_bind_for_another_reason_wants_a_writable_local_dir() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let missing = dir.path().join("missing/probe.sock");
        let unbound = std::os::unix::net::UnixListener::bind(missing).unwrap_err();
        // What bind(2) answers where the filesystem takes no socket.
        let einval = std::io::Error::from_raw_os_error(libc::EINVAL);

        for e in [unbound, einval] {
            assert_eq!(
                bind_fix(&e),
                "set TMPDIR to a writable dir on a local filesystem",
                "{e}"
            );
        }
    }

    #[test]
    fn a_filter_that_blocks_ends_the_probe_before_the_next_is_looked_up() {
        let blocks = fake_filter(
            "claude",
            "socat[7] E connect(5, AF=1): Operation not permitted\n",
            1,
        );
        let filters = std::iter::once(blocks).chain(std::iter::once_with(|| -> Filter {
            panic!("looked up the next filter after one blocked")
        }));

        assert_eq!(probe(filters), Sockets::Blocked);
    }

    #[test]
    fn a_filter_that_fails_its_setup_is_named_in_the_fix() {
        let failed = fake_filter(
            "apply-seccomp",
            "apply-seccomp: unshare(CLONE_NEWUSER): Operation not permitted\n",
            1,
        );

        let Sockets::Open(open) = probe(std::iter::once(failed)) else {
            panic!("a filter that failed its setup blocked");
        };
        assert_eq!(
            open.fix,
            "let it make user namespaces, as bubblewrap does \
             (kernel.unprivileged_userns_clone, or an AppArmor profile for apply-seccomp)"
        );
    }

    #[test]
    fn a_probe_command_still_running_at_its_deadline_is_killed() {
        let started = std::time::Instant::now();

        let err = output_within(
            std::process::Command::new("sleep").arg("30"),
            Path::new("/"),
            1,
        )
        .unwrap_err();

        assert_eq!(err.kind(), ErrorKind::TimedOut);
        assert_eq!(err.to_string(), "still running after 1s");
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn a_probe_command_whose_descendant_holds_its_output_returns_by_its_deadline() {
        let started = std::time::Instant::now();

        let out = output_within(
            std::process::Command::new("sh").args(["-c", "sleep 30 & echo forked"]),
            Path::new("/"),
            1,
        )
        .unwrap();

        assert_eq!(String::from_utf8_lossy(&out.stdout), "forked\n");
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn claude_at_or_past_the_floor_passes_and_older_says_to_update() {
        assert_eq!(claude_new_enough("2.1.319 (Claude Code)\n"), Ok(()));
        assert_eq!(claude_new_enough("2.2.0 (Claude Code)\n"), Ok(()));
        assert_eq!(
            claude_new_enough("2.1.318 (Claude Code)\n"),
            Err(Unavailable {
                why: "Claude Code \"2.1.318\" is older than 2.1.319, or not a version".into(),
                fix: "update Claude Code to 2.1.319 or later".into(),
            })
        );
        assert!(claude_new_enough("").is_err());
    }
    #[test]
    fn claudes_temp_root_is_claude_uid_in_its_base_unless_the_base_already_is_it() {
        assert_eq!(
            temp_root_in(PathBuf::from("/tmp"), 1000),
            Path::new("/tmp/claude-1000")
        );
        // What a sandboxed Claude Code command gets as CLAUDE_CODE_TMPDIR and TMPDIR.
        assert_eq!(
            temp_root_in(PathBuf::from("/tmp/claude-1000"), 1000),
            Path::new("/tmp/claude-1000")
        );
        assert_eq!(
            temp_root_in(PathBuf::from("/srv/claude-1001"), 1000),
            Path::new("/srv/claude-1001/claude-1000")
        );
    }

    #[test]
    fn claudes_temp_base_is_its_own_variable_else_tmp_on_macos_and_tmpdir_elsewhere() {
        fn both(name: &str) -> Option<OsString> {
            match name {
                "CLAUDE_CODE_TMPDIR" => Some("/srv/cc".into()),
                "TMPDIR" => Some("/var/folders/x/T".into()),
                _ => None,
            }
        }
        fn tmpdir(name: &str) -> Option<OsString> {
            (name == "TMPDIR").then(|| "/var/folders/x/T".into())
        }
        fn empty(_: &str) -> Option<OsString> {
            Some("".into())
        }

        assert_eq!(temp_base_in(both, true), Path::new("/srv/cc"));
        assert_eq!(temp_base_in(both, false), Path::new("/srv/cc"));
        assert_eq!(temp_base_in(tmpdir, true), Path::new("/tmp"));
        assert_eq!(temp_base_in(tmpdir, false), Path::new("/var/folders/x/T"));
        assert_eq!(temp_base_in(|_| None, false), Path::new("/tmp"));
        assert_eq!(temp_base_in(empty, false), Path::new("/tmp"));
    }

    #[test]
    fn the_os_temp_dir_is_tmpdir_then_tmp_then_temp_each_unset_when_empty() {
        fn all(name: &str) -> Option<OsString> {
            match name {
                "TMPDIR" => Some("".into()),
                "TMP" => Some("/srv/tmp".into()),
                "TEMP" => Some("/srv/temp".into()),
                _ => None,
            }
        }
        fn temp(name: &str) -> Option<OsString> {
            (name == "TEMP").then(|| "/srv/temp".into())
        }

        assert_eq!(os_temp_base(all), Path::new("/srv/tmp"));
        assert_eq!(os_temp_base(temp), Path::new("/srv/temp"));
        assert_eq!(temp_base_in(all, false), Path::new("/srv/tmp"));
        assert_eq!(os_temp_base(|_| None), Path::new("/tmp"));
    }

    #[test]
    fn a_long_claude_temp_dir_opens_the_os_ones_too_and_pins_tmpdir() {
        let uid = crate::test_fakes::claude_uid_dir();
        let short = TempBases {
            claude: PathBuf::from("/tmp"),
            os: PathBuf::from("/var/os"),
        };
        // 44 bytes is still short; one more and sandboxed commands use the OS dir.
        let at_limit = "/".to_string() + &"x".repeat(MAX_COMMAND_TEMP_DIR - uid.len() - 2);
        let limit = TempBases {
            claude: PathBuf::from(&at_limit),
            os: PathBuf::from("/var/os"),
        };
        let long = TempBases {
            claude: PathBuf::from(at_limit.clone() + "x"),
            os: PathBuf::from("/var/os"),
        };

        assert_eq!(short.open_roots(), [Path::new("/tmp").join(&uid)]);
        assert_eq!(limit.open_roots().len(), 1);
        // Measured once `.` and doubled slashes are collapsed, as `/a/./b` is `/a/b`.
        let split = format!("{}/b", &at_limit[..at_limit.len() - 2]);
        for spelled in [split.replace("/b", "/./b"), split.replace("/b", "//b")] {
            let bases = TempBases {
                claude: PathBuf::from(&spelled),
                os: PathBuf::from("/var/os"),
            };
            assert_eq!(bases.open_roots().len(), 1, "{spelled}");
        }
        assert_eq!(
            long.open_roots(),
            [long.claude.join(&uid), Path::new("/var/os").join(&uid)]
        );
        assert_eq!(short.pins(), [("CLAUDE_CODE_TMPDIR", Path::new("/tmp"))]);
        assert_eq!(
            long.pins(),
            [
                ("CLAUDE_CODE_TMPDIR", long.claude.as_path()),
                ("TMPDIR", Path::new("/var/os"))
            ]
        );
    }

    #[test]
    fn the_pinned_temp_bases_are_the_dirs_parents_even_when_the_env_names_the_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(crate::test_fakes::claude_uid_dir());
        let paths = |base: &Path| Paths {
            env: crate::test_fakes::fake_env(&[("CLAUDE_CODE_TMPDIR", base), ("TMPDIR", base)]),
            home: dir.path().join("home"),
            ..Paths::configured(&dir.path().join("config"), &dir.path().join("state"))
        };

        for base in [dir.path(), &root] {
            let bases = claude_temp_bases(&paths(base)).unwrap();
            assert_eq!(
                (bases.claude.as_path(), bases.os.as_path()),
                (dir.path(), dir.path())
            );
        }
    }

    #[test]
    fn a_pinned_temp_dir_is_no_switch() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths {
            home: dir.path().join("home"),
            ..Paths::configured(&dir.path().join("config"), &dir.path().join("state"))
        };
        let pinned = serde_json::json!({"env": {"CLAUDE_CODE_TMPDIR": "/tmp", "GH_TOKEN": "t"}});
        let elsewhere = serde_json::json!({"env": {"CLAUDE_CODE_TMPDIR": "/srv", "GH_TOKEN": "t"}});
        let unpinned = serde_json::json!({"env": {"GH_TOKEN": "t"}});
        let with_tmpdir = serde_json::json!({"env": {"CLAUDE_CODE_TMPDIR": "/l", "TMPDIR": "/o", "GH_TOKEN": "t"}});
        assert_eq!(
            switch_settings(&with_tmpdir, &paths),
            switch_settings(&unpinned, &paths)
        );

        assert_eq!(
            switch_settings(&pinned, &paths),
            switch_settings(&unpinned, &paths)
        );
        assert_eq!(
            switch_settings(&elsewhere, &paths),
            switch_settings(&unpinned, &paths)
        );
        assert_eq!(
            switch_settings(
                &serde_json::json!({"env": {"CLAUDE_CODE_TMPDIR": "/tmp"}}),
                &paths
            ),
            switch_settings(&serde_json::json!({}), &paths)
        );
        assert_ne!(
            switch_settings(&pinned, &paths),
            switch_settings(&serde_json::json!({}), &paths)
        );
    }

    #[test]
    fn a_worktree_reached_through_a_symlink_into_claudes_temp_dir_is_exposed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("tmp/claude-1000");
        std::fs::create_dir_all(root.join("s/proj")).unwrap();
        std::os::unix::fs::symlink(root.join("s"), dir.path().join("linked")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("tmp"), dir.path().join("private")).unwrap();
        let elsewhere = dir.path().join("home/proj");
        std::fs::create_dir_all(&elsewhere).unwrap();

        let made = dir.path().join("linked/proj");
        let unmade = dir.path().join("linked/proj-worktrees/lead-h");
        let via_linked_root = dir.path().join("private/claude-1000");
        assert!(temp_dir_exposure(&made, Some(&root)).is_some());
        assert!(temp_dir_exposure(&unmade, Some(&root)).is_some());
        assert!(temp_dir_exposure(&root.join("s/proj"), Some(&via_linked_root)).is_some());
        assert_eq!(temp_dir_exposure(&elsewhere, Some(&root)), None);
    }

    #[test]
    fn a_worktree_inside_claudes_temp_dir_is_exposed_to_its_siblings() {
        let root = Path::new("/tmp/claude-1000");

        assert_eq!(
            temp_dir_exposure(
                Path::new("/tmp/claude-1000/s/wt-worktrees/lead-h"),
                Some(root)
            ),
            Some(
                "its worktree /tmp/claude-1000/s/wt-worktrees/lead-h is inside /tmp/claude-1000, \
                 which Claude Code's sandbox opens to writes, so the herd's other worktrees and \
                 main checkout there are writable"
                    .to_string()
            )
        );
        assert_eq!(
            temp_dir_exposure(
                Path::new("/tmp/claude-10000/wt-worktrees/lead-h"),
                Some(root)
            ),
            None
        );
        assert_eq!(
            temp_dir_exposure(Path::new("/home/me/p/worktrees/lead-h"), Some(root)),
            None
        );
        assert_eq!(
            temp_dir_exposure(Path::new("/tmp/claude-1000/w"), None),
            None
        );
    }

    #[test]
    fn a_unix_socket_allow_list_loosens_the_sandbox_unless_it_is_empty() {
        let home = Path::new("/home/me");
        let file = Path::new("settings.json");
        let own = serde_json::json!({});
        let opened = serde_json::json!(
            {"sandbox": {"network": {"allowUnixSockets": ["/var/run/docker.sock"]}}}
        );
        let empty = serde_json::json!({"sandbox": {"network": {"allowUnixSockets": []}}});

        assert_eq!(
            sandbox_loosenings(&opened, file, &home.join(".claude"), home, &own, &[]),
            ["settings.json: sandbox.network.allowUnixSockets reopens those socket paths on macOS"]
        );
        assert_eq!(
            sandbox_loosenings(&empty, file, &home.join(".claude"), home, &own, &[]),
            Vec::<String>::new()
        );
    }

    #[test]
    fn any_enabled_wsl_interop_entry_counts_whatever_its_suffix() {
        let binfmt = tempfile::tempdir().unwrap();
        assert!(!wsl_interop_in(binfmt.path()));

        std::fs::write(
            binfmt.path().join("WSLInterop"),
            "disabled\ninterpreter /init\n",
        )
        .unwrap();
        std::fs::write(binfmt.path().join("status"), "enabled\n").unwrap();
        assert!(!wsl_interop_in(binfmt.path()));

        std::fs::write(
            binfmt.path().join("WSLInterop-late"),
            "enabled\ninterpreter /init\n",
        )
        .unwrap();
        assert!(wsl_interop_in(binfmt.path()));
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    #[test]
    fn the_probe_on_windows_says_there_is_no_sandbox_without_running_claude() {
        assert_eq!(
            super::probe(Path::new("/")),
            Err(super::no_windows_sandbox())
        );
    }

    #[test]
    fn a_lead_path_drops_what_it_could_plant_in_and_joins_the_rest_with_semicolons() {
        let root = tempfile::tempdir().unwrap();
        let (worktree, state) = (root.path().join("wt"), root.path().join("state"));
        let temp = std::env::temp_dir().join("bin");
        let shouty_temp = PathBuf::from(temp.display().to_string().to_uppercase());
        let kept = [r"C:\Windows\System32", r"C:\Program Files\Git\cmd"];
        let entries: Vec<PathBuf> = [
            PathBuf::from(kept[0]),
            PathBuf::from("bin"),
            worktree.join("bin"),
            state.join("bin"),
            temp,
            shouty_temp,
            PathBuf::from(kept[1]),
        ]
        .into();
        let path = std::env::join_paths(&entries).unwrap();
        // An empty entry, which join_paths won't write.
        let path = format!(";{}", path.to_str().unwrap());

        let recorded = super::recorded_path(Some(path.as_ref()), &[&worktree, &state]);

        assert_eq!(recorded, Some(kept.join(";")));
    }

    /// The real process table, with `me` started by `parent`.
    struct Under {
        me: u32,
        parent: u32,
    }

    impl crate::process::Procs for Under {
        fn exe(&self, pid: u32) -> Option<PathBuf> {
            crate::process::ProcFs.exe(pid)
        }
        fn parent(&self, pid: u32) -> Option<u32> {
            match pid == self.me {
                true => Some(self.parent),
                false => crate::process::ProcFs.parent(pid),
            }
        }
        fn start(&self, pid: u32) -> Option<u64> {
            crate::process::ProcFs.start(pid)
        }
        fn cmdline(&self, pid: u32) -> Option<Vec<String>> {
            crate::process::ProcFs.cmdline(pid)
        }
        fn resolve(&self, pid: u32, path: &str) -> Option<PathBuf> {
            crate::process::ProcFs.resolve(pid, path)
        }
    }

    #[test]
    fn a_real_ancestor_started_with_a_leads_settings_names_that_lead() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::under(root.path());
        let settings = settings_file(&paths, "lead-h").display().to_string();
        let mut claude = crate::process::suspended_child(&["--settings", &settings]);
        let procs = Under {
            me: u32::MAX,
            parent: claude.id(),
        };

        let found = calling_lead(
            &paths,
            &crate::ledger::MemLedger::default(),
            &procs,
            u32::MAX,
        );

        claude.kill().unwrap();
        claude.wait().unwrap();
        assert_eq!(found.unwrap(), Some("lead-h".into()));
    }
}
