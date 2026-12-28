//! `loopherd update`: brings an install up to date by the path recorded in
//! `install.toml` (D122): a release runs the target release's own
//! `install.sh`, or `install.ps1` on Windows; a source checkout fast-forwards and runs `scripts/install --update`.

use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;

use crate::herd::Paths;

const RELEASES: &str = "https://github.com/junderdo/loopherd/releases";
const RESTART_VIEW: &str = "restart any open `loopherd view`: a running view keeps the old binary";
/// Set, `doctor` makes no release lookup; `update` sets it on the doctor it runs.
pub const DOCTOR_OFFLINE: &str = "LOOPHERD_DOCTOR_OFFLINE";
/// How long doctor waits for the latest release before giving up silently.
pub const DOCTOR_LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);
/// The first release whose binary has `herd upgrade`.
const FIRST_HERD_UPGRADE: [u64; 3] = [0, 2, 1];

/// What `loopherd update` was asked for.
pub enum Want {
    Latest,
    Check,
    Version(String),
}

/// Where an update reads and writes, gathered by the caller.
pub struct Places {
    /// The config dir and the herds whose upgrades `--check` counts.
    pub paths: Paths,
    /// `~/.local/bin/loopherd`, or on Windows the `loopherd.exe` that
    /// `install.ps1` puts on `Path`, which every install replaces.
    pub installed: PathBuf,
    pub running: PathBuf,
    /// `$LOOPHERD_RELEASE_BASE`, when set, in place of GitHub's releases.
    pub base: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Record {
    Release {
        tag: String,
    },
    Source {
        checkout: PathBuf,
        /// The commit `scripts/install` last installed, which a record
        /// written before it was recorded lacks.
        commit: Option<String>,
    },
}

/// Why a missing `install.toml` stops `update`, and its fix, as doctor
/// warns about it too.
pub fn no_record(path: &Path) -> (String, String) {
    (
        format!(
            "no install record at {}, so loopherd update can't tell how loopherd was installed",
            path.display()
        ),
        match cfg!(windows) {
            true => "install it again with \
                     `irm https://github.com/junderdo/loopherd/releases/latest/download/install.ps1 | iex`",
            false => {
                "install it again with `curl -fsSL https://junderdo.dev/loopherd/install.sh | sh`, \
                 or `scripts/install` from a checkout"
            }
        }
        .to_string(),
    )
}

pub fn record_path(config_dir: &Path) -> PathBuf {
    config_dir.join("install.toml")
}

/// Runs the update, returning the exit code: with [`Want::Check`], 0 up to
/// date, 1 behind and 2 when it couldn't check, then the herds' pending
/// upgrades; otherwise 0 once installed or up to date, then the installed
/// binary's `herd upgrade` unless `--version` named a release without it. `on_path` says whether a program is on PATH.
pub fn update(
    places: &Places,
    want: Want,
    on_path: &dyn Fn(&str) -> bool,
    out: &mut dyn Write,
) -> Result<i32> {
    if !matches!(want, Want::Check) {
        let lacks_upgrade = match &want {
            Want::Version(version) => parse_tag(version)
                .filter(|v| *v < FIRST_HERD_UPGRADE)
                .map(|[a, b, c]| format!("v{a}.{b}.{c}")),
            _ => None,
        };
        let code = run(places, want, on_path, out)?;
        match lacks_upgrade {
            Some(tag) => writeln!(
                out,
                "{tag} has no herd upgrade, so herds weren't offered new features"
            )?,
            None => upgrade_herds(&places.installed, out)?,
        }
        return Ok(code);
    }
    let code = run(places, want, on_path, out).unwrap_or_else(|e| {
        eprintln!("loopherd update: {e:#}");
        2
    });
    match crate::herd::pending(&places.paths, &crate::init::tracker_is_local, &|herd| {
        crate::init::lacks_wayfinding_docs(&places.paths, herd)
    }) {
        Ok(pending) if pending.is_empty() => {}
        Ok(pending) => {
            let features = pending.iter().map(|(_, ids)| ids.len()).sum();
            let herds = match pending.len() {
                1 => "1 herd has".to_string(),
                n => format!("{n} herds have"),
            };
            writeln!(
                out,
                "{herds} {}; run loopherd herd upgrade",
                crate::herd::new_features(features)
            )?;
        }
        Err(e) => eprintln!("loopherd update: can't count herd upgrades: {e:#}"),
    }
    Ok(code)
}

/// Runs `installed`'s own `herd upgrade`, which alone knows the migrations
/// it ships; it offers them on a terminal and lists them otherwise.
fn upgrade_herds(installed: &Path, out: &mut dyn Write) -> Result<()> {
    out.flush()?;
    let failed = match Command::new(installed).args(["herd", "upgrade"]).status() {
        Ok(status) if status.success() => return Ok(()),
        Ok(status) => status.to_string(),
        Err(e) => e.to_string(),
    };
    writeln!(
        out,
        "herd upgrade failed ({failed}); run loopherd herd upgrade to try again"
    )?;
    Ok(())
}

fn run(
    places: &Places,
    want: Want,
    on_path: &dyn Fn(&str) -> bool,
    out: &mut dyn Write,
) -> Result<i32> {
    match read_record(places.paths.config_dir())? {
        Record::Release { tag } => update_release(places, tag, want, on_path, out),
        Record::Source { checkout, commit } => update_source(places, &checkout, commit, want, out),
    }
}

fn update_release(
    places: &Places,
    current: String,
    want: Want,
    on_path: &dyn Fn(&str) -> bool,
    out: &mut dyn Write,
) -> Result<i32> {
    let base = places.base.as_deref().unwrap_or(RELEASES);
    let fetch = Fetch::find(on_path)?;
    let target = match want {
        Want::Version(version) => {
            let tag = parse_tag(&version)
                .map(|_| format!("v{}", version.trim_start_matches('v')))
                .ok_or_else(|| anyhow!("--version takes a release tag vX.Y.Z, not {version:?}"))?;
            match tag == current {
                true => writeln!(out, "{current} → {tag} (reinstall)")?,
                false => writeln!(out, "{current} → {tag}")?,
            }
            tag
        }
        want => {
            let latest = fetch.latest_tag(base, None)?;
            if !newer(&latest, &current)? {
                writeln!(out, "loopherd is up to date ({current})")?;
                return Ok(0);
            }
            if matches!(want, Want::Check) {
                writeln!(out, "{current} → {latest} available; run loopherd update")?;
                return Ok(1);
            }
            writeln!(out, "{current} → {latest}")?;
            latest
        }
    };
    say_which_loopherd(places, out)?;
    install(&fetch, base, &target)?;
    // A release whose installer predates the record wouldn't write it.
    record_release(places.paths.config_dir(), &target)?;
    after_install(places, out)?;
    Ok(0)
}

fn update_source(
    places: &Places,
    checkout: &Path,
    installed: Option<String>,
    want: Want,
    out: &mut dyn Write,
) -> Result<i32> {
    let refuse = |why: String| {
        anyhow!(
            "refused: {why}; update by hand with `git pull && scripts/install` in {}",
            checkout.display()
        )
    };
    if matches!(want, Want::Version(_)) {
        return Err(refuse(
            "--version picks a release, and this is a source install".to_string(),
        ));
    }
    if !checkout.is_dir() {
        return Err(refuse(format!(
            "the recorded checkout {} doesn't exist",
            checkout.display()
        )));
    }
    if !checkout.join(".git").exists() {
        return Err(refuse(format!(
            "the recorded checkout {} isn't a git repository",
            checkout.display()
        )));
    }
    let git = Git(checkout);
    let default = default_branch(&git).map_err(|e| refuse(format!("{e:#}")))?;
    let local = format!("refs/heads/{default}");
    let upstream = format!("refs/remotes/origin/{default}");
    git.output(&["fetch", "-q", "origin"])?;
    let target = git.output(&["rev-parse", "--verify", &format!("{upstream}^{{commit}}")])?;
    // A failed install leaves the record on the commit before the pull; with
    // none, the binary is the build of whatever was checked out.
    let installed = match installed {
        Some(commit) if git.succeeds(&["cat-file", "-e", &format!("{commit}^{{commit}}")])? => {
            commit
        }
        _ => git.output(&["rev-parse", "--verify", "HEAD^{commit}"])?,
    };
    let short = |sha: &str| git.output(&["rev-parse", "--short", sha]);
    let behind: usize = git
        .output(&["rev-list", "--count", &format!("{installed}..{target}")])?
        .parse()
        .context("count the commits behind")?;
    // Before the refusals: with nothing to pull, a dirty tree or another branch doesn't matter.
    if behind == 0 {
        writeln!(out, "loopherd is up to date ({})", short(&installed)?)?;
        return Ok(0);
    }
    let blocker = {
        let branch = git
            .output(&["symbolic-ref", "-q", "HEAD"])
            .unwrap_or_default();
        if branch != local {
            let what = branch
                .strip_prefix("refs/heads/")
                .unwrap_or("a detached HEAD");
            Some(format!("{what} is checked out, not {default}"))
        } else if !git
            .output(&["status", "--porcelain", "--untracked-files=no"])?
            .is_empty()
        {
            Some("the checkout has uncommitted changes".to_string())
        } else if !git.succeeds(&["merge-base", "--is-ancestor", &local, &target])? {
            Some(format!(
                "{default} has commits origin/{default} doesn't, so the pull isn't a fast-forward"
            ))
        } else {
            None
        }
    };
    let commits = match behind {
        1 => "1 commit".to_string(),
        n => format!("{n} commits"),
    };
    let (old, new) = (short(&installed)?, short(&target)?);
    if matches!(want, Want::Check) {
        let next = match &blocker {
            Some(why) => format!("loopherd update would refuse: {why}"),
            None => "run loopherd update".to_string(),
        };
        writeln!(out, "{old} → {new}: {commits} behind; {next}")?;
        return Ok(1);
    }
    if let Some(why) = blocker {
        return Err(refuse(why));
    }
    writeln!(out, "{old} → {new}, {commits}")?;
    say_which_loopherd(places, out)?;
    // Not a refusal: a pull can fail partway, after rewriting some files.
    git.output(&["pull", "-q", "--ff-only", "origin", &default])
        .map_err(|e| {
            anyhow!(
                "{e:#}; the checkout {} may be partly updated: check `git status` there, \
                 and `git checkout -- .` restores it",
                checkout.display()
            )
        })?;
    let status = Command::new(checkout.join("scripts/install"))
        .arg("--update")
        .current_dir(checkout)
        .status()
        .context("run scripts/install --update")?;
    if !status.success() {
        bail!(
            "scripts/install --update failed ({status}) in {}; fix it and run loopherd update again",
            checkout.display()
        );
    }
    after_install(places, out)?;
    Ok(0)
}

/// origin's default branch: from `origin/HEAD`, else by asking origin.
fn default_branch(git: &Git) -> Result<String> {
    if let Ok(head) = git.output(&["symbolic-ref", "-q", "refs/remotes/origin/HEAD"])
        && let Some(branch) = head.strip_prefix("refs/remotes/origin/")
    {
        return Ok(branch.to_string());
    }
    git.output(&["ls-remote", "--symref", "origin", "HEAD"])?
        .lines()
        .find_map(|line| {
            line.strip_prefix("ref: refs/heads/")?
                .strip_suffix("\tHEAD")
        })
        .map(str::to_string)
        .ok_or_else(|| anyhow!("can't tell origin's default branch"))
}

/// Runs git in one checkout.
struct Git<'a>(&'a Path);

impl Git<'_> {
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new("git");
        command.arg("-C").arg(self.0).args(args);
        command
    }

    /// Trimmed stdout, or an error naming the command and git's stderr.
    fn output(&self, args: &[&str]) -> Result<String> {
        let output = self
            .command(args)
            .output()
            .with_context(|| format!("run git {}", args.join(" ")))?;
        if !output.status.success() {
            bail!(
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    fn succeeds(&self, args: &[&str]) -> Result<bool> {
        let status = self
            .command(args)
            .status()
            .with_context(|| format!("run git {}", args.join(" ")))?;
        Ok(status.success())
    }
}

fn say_which_loopherd(places: &Places, out: &mut dyn Write) -> Result<()> {
    if !same_file(&places.running, &places.installed) {
        writeln!(
            out,
            "this updates {}, not the loopherd running ({})",
            places.installed.display(),
            places.running.display()
        )?;
    }
    out.flush()?;
    Ok(())
}

fn after_install(places: &Places, out: &mut dyn Write) -> Result<()> {
    if let Some(command) = moves_herdr_plugin(&places.installed) {
        writeln!(
            out,
            "herdr's loopherd plugin is older than loopherd; update it with: {command}"
        )?;
    }
    writeln!(out, "{RESTART_VIEW}")?;
    Ok(())
}

pub fn read_record(config_dir: &Path) -> Result<Record> {
    let path = record_path(config_dir);
    let text = match std::fs::read_to_string(&path) {
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let (why, fix) = no_record(&path);
            bail!("refused: {why}; {fix}")
        }
        text => text.with_context(|| format!("read {}", path.display()))?,
    };
    toml::from_str(&text).with_context(|| format!("read {}", path.display()))
}

fn record_release(config_dir: &Path, tag: &str) -> Result<()> {
    let path = record_path(config_dir);
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, format!("kind = \"release\"\ntag = \"{tag}\"\n"))
        .and_then(|()| std::fs::rename(&tmp, &path))
        .with_context(|| format!("record {tag} in {}", path.display()))
}

/// Gives `command` a hidden console when this process has none, where Windows
/// would otherwise open a window for it; with a console it inherits ours.
#[cfg(windows)]
fn hide_window_without_console(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Console::GetConsoleWindow;
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
    // SAFETY: GetConsoleWindow takes no arguments.
    if unsafe { GetConsoleWindow() }.is_null() {
        command.creation_flags(CREATE_NO_WINDOW);
    }
}

/// Downloads `tag`'s own installer and runs it pinned to `tag`.
fn install(fetch: &Fetch, base: &str, tag: &str) -> Result<()> {
    let (name, shell, shell_args): (_, _, &[&str]) = match cfg!(windows) {
        true => (
            "install.ps1",
            "powershell.exe",
            &["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"],
        ),
        false => ("install.sh", "sh", &[]),
    };
    let dir = tempfile::tempdir().context("make a temp dir for the installer")?;
    let script = dir.path().join(name);
    fetch.download(&format!("{base}/download/{tag}/{name}"), &script)?;
    let mut command = Command::new(shell);
    command
        .args(shell_args)
        // PowerShell 7's module path, inherited, hides cmdlets from Windows PowerShell 5.1.
        .env_remove("PSModulePath")
        .arg(&script)
        .env("LOOPHERD_VERSION", tag)
        // An env var, not a flag: current installers refuse any argument.
        .env("LOOPHERD_UPDATE", "1")
        // For an older installer, which still plays the splash under LOOPHERD_UPDATE.
        .env("LOOPHERD_NO_SPLASH", "1");
    if cfg!(windows) {
        command.stderr(Stdio::piped());
    }
    #[cfg(windows)]
    hide_window_without_console(&mut command);
    let mut child = command
        .spawn()
        .with_context(|| format!("run the installer with {shell}"))?;
    let (status, said) = wait_teeing_stderr(&mut child, std::io::stderr())
        .with_context(|| format!("run the installer with {shell}"))?;
    if !status.success() {
        if refused_by_execution_policy(&said) {
            let url = format!("{base}/download/{tag}");
            let root = r"$env:LOCALAPPDATA\Programs\loopherd";
            bail!(
                "PowerShell refused to run install.ps1 for {tag}: an execution policy set by \
                 Group Policy blocks this script, and -ExecutionPolicy Bypass can't override it.\n\
                 Install {tag} one of two ways:\n\
                 - the one-line install, which execution policy doesn't cover:\n    \
                 $env:LOOPHERD_VERSION = '{tag}'; irm {url}/install.ps1 | iex\n\
                 - by hand: download {url}/{WINDOWS_ZIP} and {url}/SHA256SUMS, check that \
                 `Get-FileHash -Algorithm SHA256 {WINDOWS_ZIP}` matches its line in SHA256SUMS, \
                 unpack it into {root}\\{tag}, run `cmd /c rmdir bin` then \
                 `cmd /c mklink /J bin {tag}` in {root}, then `loopherd install-hook`. \
                 This leaves the install record on the earlier release, so loopherd update \
                 will offer {tag} again. The by-hand route also skips the refresh of agent \
                 types and skills and `loopherd setup`; the one-line install is the route \
                 that keeps loopherd update working"
            );
        }
        // The installer may have recorded the tag before failing, so a plain update would call it current.
        bail!(
            "the installer for {tag} failed ({status}); fix what it said and reinstall with \
             loopherd update --version {tag}"
        );
    }
    Ok(())
}

const WINDOWS_ZIP: &str = "loopherd-x86_64-pc-windows-msvc.zip";

/// Waits for `child`, copying its stderr to `echo` as it arrives, and returns
/// what it said. A process the installer started, such as git's fsmonitor or an
/// autostarted herdr server, can hold the pipe open long after it exits.
fn wait_teeing_stderr(
    child: &mut Child,
    echo: impl Write + Send + 'static,
) -> std::io::Result<(ExitStatus, String)> {
    let Some(stderr) = child.stderr.take() else {
        return Ok((child.wait()?, String::new()));
    };
    let (chunks, received) = mpsc::channel();
    let (to_echo, echoing) = mpsc::channel();
    let (echo_open, echo_done) = mpsc::channel::<()>();
    std::thread::spawn(move || read_chunks(stderr, &chunks, &to_echo));
    // Its own thread, so a blocked `echo` can't hold up the reading.
    std::thread::spawn(move || {
        let _open = echo_open;
        echo_chunks(echo, &echoing);
    });
    let status = child.wait()?;
    let deadline = Instant::now() + STDERR_AFTER_EXIT;
    let left = || deadline.saturating_duration_since(Instant::now());
    let mut said = Vec::new();
    while let Ok(chunk) = received.recv_timeout(left()) {
        said.extend(chunk);
    }
    // Nothing is ever sent: this returns once the echo has caught up.
    let _ = echo_done.recv_timeout(left());
    Ok((status, String::from_utf8_lossy(&said).into_owned()))
}

const STDERR_AFTER_EXIT: Duration = Duration::from_secs(1);

/// Sends each piece of `from` to `capture` and `echo` as it arrives. Once `capture`
/// hangs up, it echoes nothing more but reads on, as closing the pipe would fail
/// the writes of a process still holding it.
fn read_chunks(mut from: impl Read, capture: &mpsc::Sender<Vec<u8>>, echo: &mpsc::Sender<Vec<u8>>) {
    let mut buf = [0; 4096];
    loop {
        match from.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if capture.send(buf[..n].to_vec()).is_ok() {
                    let _ = echo.send(buf[..n].to_vec());
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
}

fn echo_chunks(mut echo: impl Write, chunks: &mpsc::Receiver<Vec<u8>>) {
    for chunk in chunks {
        let _ = echo.write_all(&chunk);
    }
}

/// PowerShell's refusal names the help topic and error id in every language.
fn refused_by_execution_policy(stderr: &str) -> bool {
    stderr.contains("about_Execution_Policies") && stderr.contains("UnauthorizedAccess")
}

/// The herdr command the new binary's doctor names to move a plugin at another
/// version, which depends on how herdr installed it; `None` when the plugin
/// matches, is missing or disabled, or no herdr command moves it.
fn moves_herdr_plugin(installed: &Path) -> Option<String> {
    let doctor = Command::new(installed)
        .args(["doctor", "--json"])
        .env(DOCTOR_OFFLINE, "1")
        .output();
    let doctor: serde_json::Value = serde_json::from_slice(&doctor.ok()?.stdout).ok()?;
    let check = (doctor["checks"].as_array()?.iter()).find(|c| c["name"] == "herdr plugin")?;
    let differs = check["detail"]
        .as_str()?
        .contains(" differs from loopherd ");
    let fix = check["fix"].as_str()?;
    (differs && fix.starts_with("herdr plugin ")).then(|| fix.to_string())
}

/// The latest release's tag from `base`, or GitHub's releases, giving up
/// after about `timeout`.
pub fn latest_release(
    base: Option<&str>,
    on_path: &dyn Fn(&str) -> bool,
    timeout: Duration,
) -> Result<String> {
    Fetch::find(on_path)?.latest_tag(base.unwrap_or(RELEASES), Some(timeout))
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn parse_tag(tag: &str) -> Option<[u64; 3]> {
    let mut parts = tag.strip_prefix('v').unwrap_or(tag).split('.');
    let mut numbers = [0; 3];
    for number in &mut numbers {
        *number = parts.next()?.parse().ok()?;
    }
    parts.next().is_none().then_some(numbers)
}

fn newer(latest: &str, current: &str) -> Result<bool> {
    let parse = |tag| parse_tag(tag).ok_or_else(|| anyhow!("{tag:?} isn't a release tag vX.Y.Z"));
    Ok(parse(latest)? > parse(current)?)
}

enum Fetch {
    Curl,
    Wget,
}

impl Fetch {
    fn find(on_path: &dyn Fn(&str) -> bool) -> Result<Fetch> {
        if on_path("curl") {
            Ok(Fetch::Curl)
        } else if on_path("wget") {
            Ok(Fetch::Wget)
        } else {
            bail!("needs curl or wget to reach the releases; install one first")
        }
    }

    /// The tag `<base>/latest` redirects to, without following it.
    fn latest_tag(&self, base: &str, timeout: Option<Duration>) -> Result<String> {
        let url = format!("{base}/latest");
        let mut command = match self {
            // -q, first, skips a ~/.curlrc whose `location` would follow the redirect.
            Fetch::Curl => {
                let mut curl = Command::new("curl");
                let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
                curl.args(["-q", "-fsS", "-o", null, "-w", "%{redirect_url}"]);
                if let Some(timeout) = timeout {
                    curl.args(["--max-time", &timeout.as_secs().max(1).to_string()]);
                }
                curl
            }
            // wget exits nonzero on the redirect it was told not to follow.
            Fetch::Wget => {
                let mut wget = Command::new("wget");
                wget.args(["-S", "--spider", "--max-redirect=0"]);
                // wget's timeout is per phase (DNS, connect, read), so a third each.
                if let Some(timeout) = timeout {
                    let phase = timeout.as_secs_f64() / 3.0;
                    wget.args([format!("--timeout={phase:.1}"), "--tries=1".into()]);
                }
                wget
            }
        };
        let output = command
            .arg(&url)
            .output()
            .with_context(|| format!("ask {url} for the latest release"))?;
        let location = match self {
            Fetch::Curl => String::from_utf8_lossy(&output.stdout).trim().to_string(),
            Fetch::Wget => String::from_utf8_lossy(&output.stderr)
                .lines()
                .find_map(|line| line.trim().strip_prefix("Location:"))
                .and_then(|rest| rest.split_whitespace().next())
                .unwrap_or_default()
                .to_string(),
        };
        location
            .rsplit_once("/tag/")
            .map(|(_, tag)| tag.to_string())
            .filter(|tag| parse_tag(tag).is_some())
            .ok_or_else(|| {
                anyhow!(
                    "couldn't read the latest release from {url}: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                )
            })
    }

    fn download(&self, url: &str, to: &Path) -> Result<()> {
        let output = match self {
            Fetch::Curl => Command::new("curl")
                .args(["-q", "-fsSL", "-o"])
                .arg(to)
                .arg(url)
                .output(),
            Fetch::Wget => Command::new("wget")
                .args(["-q", "-O"])
                .arg(to)
                .arg(url)
                .output(),
        }
        .with_context(|| format!("download {url}"))?;
        if !output.status.success() {
            bail!(
                "could not download {url}: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn waiting_on_the_installer_stops_reading_stderr_soon_after_it_exits() {
        let mut child = Command::new("sh")
            .args(["-c", "printf refused >&2; sleep 20 >/dev/null & exit 3"])
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();

        let started = Instant::now();
        let (status, said) = wait_teeing_stderr(&mut child, std::io::sink()).unwrap();

        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(status.code(), Some(3));
        assert_eq!(said, "refused");
    }

    /// A stderr that takes nothing, like a stopped pager's, until the sender drops.
    struct Blocked(mpsc::Receiver<()>);

    impl Write for Blocked {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let _ = self.0.recv();
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn waiting_on_the_installer_captures_all_it_said_while_our_stderr_is_blocked() {
        let mut child = Command::new("sh")
            .args(["-c", "printf 'refused ' >&2; sleep 0.3; printf twice >&2"])
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (_unblock, blocked) = mpsc::channel();

        let started = Instant::now();
        let (_, said) = wait_teeing_stderr(&mut child, Blocked(blocked)).unwrap();

        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(said, "refused twice");
    }

    /// A stderr that takes `delay` over each write, then sends on what it got.
    struct Slow {
        delay: Duration,
        echoed: mpsc::Sender<Vec<u8>>,
    }

    impl Write for Slow {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            std::thread::sleep(self.delay);
            let _ = self.echoed.send(buf.to_vec());
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn waiting_on_the_installer_echoes_all_it_said_before_returning() {
        let mut child = Command::new("sh")
            .args(["-c", "printf 'refused ' >&2; sleep 0.3; printf twice >&2"])
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (echoed, echoes) = mpsc::channel();
        // Slow enough that returning without waiting for the echo always misses the end.
        let delay = Duration::from_millis(200);

        wait_teeing_stderr(&mut child, Slow { delay, echoed }).unwrap();

        let echoed: Vec<u8> = echoes.try_iter().flatten().collect();
        assert_eq!(String::from_utf8_lossy(&echoed), "refused twice");
    }

    #[test]
    fn waiting_on_the_installer_echoes_nothing_a_process_it_left_says_after_returning() {
        let dir = tempfile::tempdir().unwrap();
        let returned = dir.path().join("returned");
        // The process left behind waits for `returned`, giving up after about 20 s.
        let script = "printf installed >&2
            { for _ in $(seq 400); do [ -e \"$0\" ] && break; sleep 0.05; done
              for n in 1 2 3; do printf $n >&2; sleep 0.1; done; } >/dev/null &";
        let mut child = Command::new("sh")
            .args(["-c", script])
            .arg(&returned)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (echoed, echoes) = mpsc::channel();
        let delay = Duration::ZERO;

        let (_, said) = wait_teeing_stderr(&mut child, Slow { delay, echoed }).unwrap();
        std::fs::write(&returned, "").unwrap();

        // Ends when the echo thread does, once the process left behind has exited.
        let echoed: Vec<u8> = echoes.iter().flatten().collect();
        assert_eq!(said, "installed");
        assert_eq!(String::from_utf8_lossy(&echoed), "installed");
    }

    #[test]
    fn waiting_on_an_installer_with_stderr_unpiped_returns_as_it_exits() {
        let mut child = Command::new("sh").args(["-c", "exit 0"]).spawn().unwrap();

        let started = Instant::now();
        let (status, said) = wait_teeing_stderr(&mut child, std::io::sink()).unwrap();

        assert!(started.elapsed() < STDERR_AFTER_EXIT);
        assert!(status.success());
        assert_eq!(said, "");
    }
}
