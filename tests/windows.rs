//! Native Windows runs leads hook-only (D276), and install-hook, setup and
//! doctor run with their files in Windows's own places.

#![cfg(windows)]

mod fakes;
#[path = "common/flat.rs"]
mod flat;
mod no_herdr;
#[path = "common/pseudoconsole.rs"]
mod pseudoconsole;

use flat::flat;
use std::io::BufRead;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

#[test]
fn lead_under_require_refuses_naming_wsl2_and_prefer() {
    let dir = tempfile::tempdir().unwrap();
    let herds = dir.path().join("config/herds");
    std::fs::create_dir_all(&herds).unwrap();
    let repo = dir.path().join("repo").display().to_string();
    std::fs::write(
        herds.join("h.toml"),
        format!("repo = {repo:?}\n[lead]\nprompt = \"go\"\n"),
    )
    .unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_loopherd"))
        .args(["lead", "h"])
        .env("LOOPHERD_CONFIG_DIR", dir.path().join("config"))
        .env("XDG_STATE_HOME", dir.path().join("state"))
        .env_remove("HERDR_PANE_ID")
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(
        stderr.contains("WSL2") && stderr.contains("loopherd herd set h lead.sandbox '\"prefer\"'"),
        "{stderr}"
    );
    assert!(!dir.path().join("config/sandbox").exists());
}

/// loopherd with only Windows's own dirs set, under `profile`, and no
/// console, so nothing waits on a question.
fn on_windows(profile: &Path, args: &[&str]) -> Output {
    windows_command(profile).args(args).output().unwrap()
}

fn windows_command(profile: &Path) -> Command {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x8;
    let mut command = Command::new(env!("CARGO_BIN_EXE_loopherd"));
    command
        .creation_flags(DETACHED_PROCESS)
        .env("USERPROFILE", profile)
        .env("APPDATA", profile.join("AppData/Roaming"))
        .env("LOCALAPPDATA", profile.join("AppData/Local"))
        .env("PATH", path_with_loopherd())
        .env_remove("HOME")
        .env_remove("LOOPHERD_CONFIG_DIR")
        .env_remove("LOOPHERD_RELEASE_BASE")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_STATE_HOME")
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("HERDR_PANE_ID")
        .env_remove("LOOPHERD_BROKER_OF")
        .env("LOOPHERD_DOCTOR_OFFLINE", "1")
        .stdin(Stdio::null());
    command
}

/// PATH with the binary under test's folder first, as an install leaves it.
fn path_with_loopherd() -> std::ffi::OsString {
    let exe = Path::new(env!("CARGO_BIN_EXE_loopherd"));
    let rest = std::env::var_os("PATH").unwrap_or_default();
    let dirs =
        std::iter::once(exe.parent().unwrap().to_path_buf()).chain(std::env::split_paths(&rest));
    std::env::join_paths(dirs).unwrap()
}

fn succeeded(out: &Output) -> bool {
    out.status.success()
}

#[test]
fn herdr_off_path_is_reached_through_herdr_bin_path() {
    let profile = tempfile::tempdir().unwrap();
    let stub = profile.path().join("stub");
    std::fs::create_dir_all(&stub).unwrap();
    let log = stub.join("log");
    std::fs::write(
        stub.join("herdr.cmd"),
        format!(
            "@echo off\r\necho herdr %*>>\"{}\"\r\nexit /b 1\r\n",
            log.display()
        ),
    )
    .unwrap();
    let without_herdr = std::env::split_paths(&path_with_loopherd())
        .filter(|dir| !dir.join("herdr.exe").is_file())
        .collect::<Vec<_>>();

    let out = windows_command(profile.path())
        .arg("install-herdr-keys")
        .env("PATH", std::env::join_paths(without_herdr).unwrap())
        .env("HERDR_BIN_PATH", stub.join("herdr.cmd"))
        .env_remove("HERDR_CONFIG_PATH")
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("herdr --default-config failed"), "{stderr}");
    assert_eq!(
        std::fs::read_to_string(&log).unwrap().trim(),
        "herdr --default-config",
        "{stderr}"
    );
}

#[test]
fn install_hook_writes_bash_hooks_and_the_skill_junction_in_the_profile() {
    let profile = tempfile::tempdir().unwrap();

    let out = on_windows(profile.path(), &["install-hook"]);

    assert!(succeeded(&out), "{}", String::from_utf8_lossy(&out.stderr));
    let settings = std::fs::read_to_string(profile.path().join(".claude/settings.json")).unwrap();
    let settings: serde_json::Value = serde_json::from_str(&settings).unwrap();
    let stop = &settings["hooks"]["Stop"][0]["hooks"][0];
    assert_eq!(stop["shell"], "bash");
    let command = stop["command"].as_str().unwrap();
    assert!(
        command.ends_with("/loopherd.exe' stop-hook || true") && !command.contains('\\'),
        "{command}"
    );
    let skill = profile.path().join(".claude/skills/loopherd");
    assert!(std::fs::symlink_metadata(&skill).unwrap().is_symlink());
    assert!(skill.join("SKILL.md").is_file());
}

#[test]
fn setup_writes_its_config_under_appdata() {
    let profile = tempfile::tempdir().unwrap();

    let out = on_windows(profile.path(), &["setup", "--context", "window=1000000"]);

    assert!(succeeded(&out), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(
        profile
            .path()
            .join("AppData/Roaming/loopherd/config.toml")
            .is_file()
    );
}

fn config_of(profile: &Path) -> Option<String> {
    std::fs::read_to_string(profile.join("AppData/Roaming/loopherd/config.toml")).ok()
}

#[test]
fn setup_asks_nothing_when_stdin_isnt_a_console_though_a_hidden_one_is_attached() {
    use std::os::windows::process::CommandExt;
    let profile = tempfile::tempdir().unwrap();
    let mut command = windows_command(profile.path());
    command.creation_flags(CREATE_NO_WINDOW).arg("setup");

    let out = output_within(command, Duration::from_secs(30));

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(succeeded(&out), "{stdout}");
    assert!(
        stdout.contains("setup asked nothing (no terminal)"),
        "{stdout}"
    );
    assert_eq!(config_of(profile.path()), None);
}

#[test]
fn the_installers_setup_asks_its_questions_in_a_normal_console() {
    let profile = tempfile::tempdir().unwrap();
    let mut command = windows_command(profile.path());
    command.args(["setup", "--skip-lead-defaults"]);

    let ran = pseudoconsole::run(&command, "\r\r\r", Duration::from_secs(30));

    assert_eq!(ran.exit_code, Some(0), "{}", ran.shown);
    assert!(
        ran.shown.contains("Handoff limit") && !ran.shown.contains("setup asked nothing"),
        "{}",
        ran.shown
    );
    let config = config_of(profile.path()).unwrap();
    assert!(config.contains("default_context_limit"), "{config}");
}

#[test]
fn doctor_runs_and_states_there_is_no_sandbox() {
    let profile = tempfile::tempdir().unwrap();
    on_windows(profile.path(), &["install-hook"]);

    let out = on_windows(profile.path(), &["doctor", "--verbose"]);

    let stdout = String::from_utf8_lossy(&out.stdout);
    // 1 is a failing check, such as herdr missing; 2 is doctor itself failing.
    assert_ne!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.contains("ok hook binary: hooks call "), "{stdout}");
    assert!(
        stdout.contains(
            "info sandbox: no Claude Code sandbox on native Windows; members run with your \
             credentials"
        ),
        "{stdout}"
    );
}

#[test]
fn update_runs_the_release_s_install_ps1_pinned_to_the_tag_and_records_it() {
    let profile = tempfile::tempdir().unwrap();
    let config = profile.path().join("AppData/Roaming/loopherd");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("install.toml"),
        "kind = \"release\"\ntag = \"v0.0.1\"\n",
    )
    .unwrap();
    let releases = profile.path().join("releases");
    let ran = profile.path().join("ran");
    std::fs::create_dir_all(releases.join("download/v9.9.9")).unwrap();
    std::fs::write(
        releases.join("download/v9.9.9/install.ps1"),
        format!(
            "Set-Content -LiteralPath '{}' -Value \"$env:LOOPHERD_VERSION update=$env:LOOPHERD_UPDATE\"\n",
            ran.display()
        ),
    )
    .unwrap();

    let out = windows_command(profile.path())
        .args(["update", "--version", "v9.9.9"])
        .env("LOOPHERD_RELEASE_BASE", file_url(&releases))
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(succeeded(&out), "{stderr}");
    assert_eq!(
        std::fs::read_to_string(&ran).unwrap().trim(),
        "v9.9.9 update=1"
    );
    assert_eq!(
        std::fs::read_to_string(config.join("install.toml")).unwrap(),
        "kind = \"release\"\ntag = \"v9.9.9\"\n"
    );
}

#[test]
fn update_refused_by_execution_policy_says_why_and_how_to_install_by_hand() {
    let profile = tempfile::tempdir().unwrap();
    let config = profile.path().join("AppData/Roaming/loopherd");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("install.toml"),
        "kind = \"release\"\ntag = \"v0.0.1\"\n",
    )
    .unwrap();
    let releases = profile.path().join("releases");
    std::fs::create_dir_all(releases.join("download/v9.9.9")).unwrap();
    // PowerShell's own refusal, as Group Policy's AllSigned gives it for -File.
    std::fs::write(
        releases.join("download/v9.9.9/install.ps1"),
        "[Console]::Error.WriteLine('File C:\\t\\install.ps1 cannot be loaded. The file C:\\t\\install.ps1 is not digitally signed. You cannot run this script on the current system. For more information about running scripts and setting execution policy, see about_Execution_Policies at https:/go.microsoft.com/fwlink/?LinkID=135170.')\n\
         [Console]::Error.WriteLine('    + FullyQualifiedErrorId : UnauthorizedAccess')\n\
         exit 1\n",
    )
    .unwrap();

    let out = windows_command(profile.path())
        .args(["update", "--version", "v9.9.9"])
        .env("LOOPHERD_RELEASE_BASE", file_url(&releases))
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!succeeded(&out), "{stderr}");
    let base = file_url(&releases);
    for said in [
        "not digitally signed".to_string(),
        "execution policy set by Group Policy blocks this script".to_string(),
        format!("$env:LOOPHERD_VERSION = 'v9.9.9'; irm {base}/download/v9.9.9/install.ps1 | iex"),
        format!("{base}/download/v9.9.9/loopherd-x86_64-pc-windows-msvc.zip"),
        "SHA256SUMS".to_string(),
        "Get-FileHash".to_string(),
        "unpack".to_string(),
        "loopherd install-hook".to_string(),
        "The by-hand route also skips the refresh of agent types and skills and `loopherd setup`"
            .to_string(),
        "the one-line install is the route that keeps loopherd update working".to_string(),
    ] {
        assert!(stderr.contains(&said), "no {said:?} in:\n{stderr}");
    }
    assert_eq!(
        std::fs::read_to_string(config.join("install.toml")).unwrap(),
        "kind = \"release\"\ntag = \"v0.0.1\"\n"
    );
}

#[test]
fn update_with_an_installer_failing_otherwise_says_to_fix_what_it_said() {
    let profile = tempfile::tempdir().unwrap();
    let config = profile.path().join("AppData/Roaming/loopherd");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("install.toml"),
        "kind = \"release\"\ntag = \"v0.0.1\"\n",
    )
    .unwrap();
    let releases = profile.path().join("releases");
    std::fs::create_dir_all(releases.join("download/v9.9.9")).unwrap();
    std::fs::write(
        releases.join("download/v9.9.9/install.ps1"),
        "[Console]::Error.WriteLine('install: could not download the zip')\nexit 1\n",
    )
    .unwrap();

    let out = windows_command(profile.path())
        .args(["update", "--version", "v9.9.9"])
        .env("LOOPHERD_RELEASE_BASE", file_url(&releases))
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!succeeded(&out), "{stderr}");
    assert!(
        stderr.contains("install: could not download the zip"),
        "{stderr}"
    );
    assert!(
        stderr.contains("the installer for v9.9.9 failed"),
        "{stderr}"
    );
    assert!(!stderr.contains("Group Policy"), "{stderr}");
}

fn file_url(dir: &Path) -> String {
    format!("file:///{}", dir.display().to_string().replace('\\', "/"))
}

/// A release folder laid out like GitHub's `download/<tag>/`: the Windows
/// zip, holding the binary under test, and its `SHA256SUMS`. A zip
/// `packaged_by` a shell comes from release.yml's own packaging script.
fn release(base: &Path, tag: &str, packaged_by: Option<&str>) {
    release_of(
        Path::new(env!("CARGO_BIN_EXE_loopherd")),
        base,
        tag,
        packaged_by,
    );
}

/// `release`, holding `exe` as its `loopherd.exe`.
fn release_of(exe: &Path, base: &Path, tag: &str, packaged_by: Option<&str>) {
    if let Some(shell) = packaged_by {
        let dir = base.join("download").join(tag);
        std::fs::create_dir_all(&dir).unwrap();
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/package-windows.ps1");
        powershell_in(
            shell,
            &format!(
                "& '{}' -Exe '{}' -Out '{}'",
                script.display(),
                exe.display(),
                dir.display()
            ),
        );
        write_checksums(&dir);
    } else {
        release_as(exe, "loopherd.exe", base, tag);
    }
}

/// `release`, its zip holding only `file`, named `name`.
fn release_as(file: &Path, name: &str, base: &Path, tag: &str) {
    let dir = base.join("download").join(tag);
    std::fs::create_dir_all(&dir).unwrap();
    let stage = base.join(format!("stage-{tag}"));
    std::fs::create_dir_all(&stage).unwrap();
    std::fs::copy(file, stage.join(name)).unwrap();
    powershell(&format!(
        "Compress-Archive -Path '{}\\*' -DestinationPath '{}\\loopherd-x86_64-pc-windows-msvc.zip'",
        stage.display(),
        dir.display(),
    ));
    write_checksums(&dir);
}

fn write_checksums(dir: &Path) {
    powershell(&format!(
        "$hash = (Get-FileHash '{dir}\\loopherd-x86_64-pc-windows-msvc.zip' -Algorithm SHA256).Hash.ToLower(); \
         Set-Content -LiteralPath '{dir}\\SHA256SUMS' -Value \"$hash  loopherd-x86_64-pc-windows-msvc.zip\"",
        dir = dir.display(),
    ));
}

/// `shell` on a console of its own that no window shows.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn hidden_powershell(shell: &str) -> Command {
    use std::os::windows::process::CommandExt;
    let mut command = Command::new(shell);
    command.creation_flags(CREATE_NO_WINDOW);
    command
}

fn powershell(script: &str) -> String {
    powershell_in("powershell.exe", script)
}

fn powershell_in(shell: &str, script: &str) -> String {
    let out = hidden_powershell(shell)
        .args([
            "-NoProfile",
            "-Command",
            &format!("$ErrorActionPreference = 'Stop'; {script}"),
        ])
        .env_remove("PSModulePath")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A throwaway HKCU key whose `Path` install.ps1 edits in place of the
/// user's own, deleted when dropped.
struct PathKey(String);

impl PathKey {
    fn new() -> PathKey {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        PathKey(format!(
            "Software\\loopherd-tests\\{}-{n}",
            std::process::id()
        ))
    }

    /// The key's `Path`, empty while install.ps1 hasn't made the key.
    fn path(&self) -> String {
        powershell(&format!(
            "$key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('{}'); \
             if ($key) {{ $key.GetValue('Path', '', 'DoNotExpandEnvironmentNames') }}",
            self.0
        ))
    }
}

impl Drop for PathKey {
    fn drop(&mut self) {
        let _ = hidden_powershell("powershell.exe")
            .args([
                "-NoProfile",
                "-Command",
                &format!(
                    "[Microsoft.Win32.Registry]::CurrentUser.DeleteSubKeyTree('{}', $false)",
                    self.0
                ),
            ])
            .env_remove("PSModulePath")
            .output();
    }
}

fn install_ps1(profile: &Path, releases: &Path, key: &PathKey, envs: &[(&str, &str)]) -> Output {
    install_ps1_in("powershell.exe", profile, releases, key, envs)
}

fn install_ps1_in(
    shell: &str,
    profile: &Path,
    releases: &Path,
    key: &PathKey,
    envs: &[(&str, &str)],
) -> Output {
    let mut command = hidden_powershell(shell);
    command
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(install_ps1_path());
    run_installer(command, profile, releases, key, envs)
}

fn install_ps1_path() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/install.ps1")
}

/// Runs `command`, some way of running install.ps1, against `releases`,
/// with only Windows's own dirs set, under `profile`.
fn run_installer(
    mut command: Command,
    profile: &Path,
    releases: &Path,
    key: &PathKey,
    envs: &[(&str, &str)],
) -> Output {
    // A command that removes the base downloads from GitHub's own URL.
    if !command
        .get_envs()
        .any(|(name, _)| name == "LOOPHERD_RELEASE_BASE")
    {
        command.env("LOOPHERD_RELEASE_BASE", file_url(releases));
    }
    command
        .env("USERPROFILE", profile)
        .env("APPDATA", profile.join("AppData/Roaming"))
        .env("LOCALAPPDATA", profile.join("AppData/Local"))
        .env("LOOPHERD_NO_SPLASH", "1")
        .env("LOOPHERD_DOCTOR_OFFLINE", "1")
        .env("LOOPHERD_PATH_KEY", &key.0)
        .env_remove("HOME")
        .env_remove("LOOPHERD_CONFIG_DIR")
        .env_remove("LOOPHERD_VERSION")
        .env_remove("LOOPHERD_UPDATE")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_STATE_HOME")
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("HERDR_PANE_ID")
        .stdin(Stdio::null());
    for (name, value) in envs {
        command.env(name, value);
    }
    output_within(command, Duration::from_secs(240))
}

/// Like `output`, but into files, so a process install.ps1 leaves running
/// can't hold the pipes open, and failing with what was said so far once
/// `limit` passes.
fn output_within(mut command: Command, limit: Duration) -> Output {
    let logs = tempfile::tempdir().unwrap();
    let (out, err) = (logs.path().join("out"), logs.path().join("err"));
    let mut child = command
        .stdout(std::fs::File::create(&out).unwrap())
        .stderr(std::fs::File::create(&err).unwrap())
        .spawn()
        .unwrap();
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() > limit {
            let _ = Command::new("taskkill")
                .args(["/F", "/T", "/PID", &child.id().to_string()])
                .output();
            panic!(
                "still running after {limit:?}\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&std::fs::read(&out).unwrap()),
                String::from_utf8_lossy(&std::fs::read(&err).unwrap()),
            );
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    Output {
        status,
        stdout: std::fs::read(&out).unwrap(),
        stderr: std::fs::read(&err).unwrap(),
    }
}

const RESTART_HERDR: &str = "restart herdr's server from a terminal opened after the install";

fn programs(profile: &Path) -> std::path::PathBuf {
    profile.join("AppData/Local/Programs/loopherd")
}

#[test]
fn install_ps1_unpacks_the_release_into_its_own_folder_and_puts_bin_on_the_user_path() {
    let profile = tempfile::tempdir().unwrap();
    let releases = profile.path().join("releases");
    release(&releases, "v0.0.7", None);
    let setup_rc = profile.path().join("setup-rc");
    let key = PathKey::new();

    let out = install_ps1(
        profile.path(),
        &releases,
        &key,
        &[
            ("LOOPHERD_VERSION", "v0.0.7"),
            ("LOOPHERD_SETUP_RC", setup_rc.to_str().unwrap()),
        ],
    );

    let stdout = flat(&out.stdout);
    assert!(
        succeeded(&out),
        "{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let root = programs(profile.path());
    assert!(root.join("v0.0.7/loopherd.exe").is_file());
    let bin = root.join("bin");
    assert_eq!(
        std::fs::canonicalize(&bin).unwrap(),
        std::fs::canonicalize(root.join("v0.0.7")).unwrap()
    );
    // Compared resolved: the temp dir may come back as an 8.3 short name.
    let listed = key
        .path()
        .split(';')
        .next()
        .map(std::path::PathBuf::from)
        .unwrap();
    assert_eq!(listed.file_name(), Some("bin".as_ref()));
    assert_eq!(
        std::fs::canonicalize(listed.parent().unwrap()).unwrap(),
        std::fs::canonicalize(&root).unwrap()
    );
    let settings = std::fs::read_to_string(profile.path().join(".claude/settings.json")).unwrap();
    assert!(
        settings.contains("/Programs/loopherd/bin/loopherd.exe' stop-hook || true"),
        "{settings}"
    );
    assert!(
        stdout.contains("Next: loopherd start") && !stdout.contains("setup failed"),
        "{stdout}"
    );
    assert_eq!(std::fs::read_to_string(&setup_rc).unwrap(), "0");
    assert!(!stdout.contains(RESTART_HERDR), "{stdout}");
    assert!(
        stdout.contains("setup asked nothing (no terminal)") && !stdout.contains("--lead-defaults"),
        "{stdout}"
    );
}

/// An `exe` that appends its arguments to `LOOPHERD_STUB_LOG`, then runs
/// `main`, C# that returns the exit code for `args`.
fn stub_loopherd(exe: &Path, main: &str) {
    powershell(&format!(
        "Add-Type -OutputType ConsoleApplication -OutputAssembly '{}' -TypeDefinition @'
using System;
using System.IO;
static class Stub {{
    static int Main(string[] args) {{
        File.AppendAllText(Environment.GetEnvironmentVariable(\"LOOPHERD_STUB_LOG\"), string.Join(\" \", args) + \"\\n\");
{main}
    }}
}}
'@",
        exe.display()
    ));
}

/// The setup runs a stub's log holds, without those that only ask for `--help`.
fn setups(log: &str) -> Vec<&str> {
    log.lines()
        .filter(|line| line.starts_with("setup") && !line.ends_with("--help"))
        .collect()
}

/// A stub for a release from before `--skip-lead-defaults` and
/// `install-summary`, which refuses both as clap does.
fn older_loopherd(exe: &Path) {
    stub_loopherd(
        exe,
        r#"
        if (args.Length > 0 && args[0] == "install-summary") {
            Console.Error.WriteLine("error: unrecognized subcommand 'install-summary'");
            return 2;
        }
        if (Array.IndexOf(args, "--skip-lead-defaults") < 0) return 0;
        Console.Error.WriteLine("error: unexpected argument '--skip-lead-defaults' found");
        return 2;"#,
    );
}

#[test]
fn install_ps1_runs_plain_setup_once_and_skips_the_summary_for_a_release_without_either() {
    let profile = tempfile::tempdir().unwrap();
    let stub = profile.path().join("older.exe");
    older_loopherd(&stub);
    let releases = profile.path().join("releases");
    release_of(&stub, &releases, "v0.0.6", None);
    let log = profile.path().join("stub.log");
    let key = PathKey::new();

    let out = install_ps1(
        profile.path(),
        &releases,
        &key,
        &[
            ("LOOPHERD_VERSION", "v0.0.6"),
            ("LOOPHERD_STUB_LOG", log.to_str().unwrap()),
        ],
    );

    let said = format!("{} {}", flat(&out.stdout), flat(&out.stderr));
    assert!(succeeded(&out), "{said}");
    let ran = std::fs::read_to_string(&log).unwrap();
    assert_eq!(setups(&ran), ["setup"], "{ran}");
    assert!(
        said.contains("Next: loopherd start")
            && !said.contains("unexpected argument")
            && !said.contains("setup failed")
            && !said.contains("unrecognized subcommand")
            && !said.contains("Summary"),
        "{said}"
    );
}

/// Exit 2 is also how a release without the flag refuses it; this one takes
/// the flag, so its setup's own exit 2 is a failure to show.
#[test]
fn install_ps1_shows_a_setup_that_takes_the_flag_and_exits_2_and_runs_it_once() {
    let profile = tempfile::tempdir().unwrap();
    let stub = profile.path().join("newer.exe");
    stub_loopherd(
        &stub,
        r#"
        if (args.Length == 0 || args[0] != "setup" || Array.IndexOf(args, "--help") >= 0) return 0;
        Console.Error.WriteLine("error: stub setup exits early");
        return 2;"#,
    );
    let releases = profile.path().join("releases");
    release_of(&stub, &releases, "v0.0.7", None);
    let log = profile.path().join("stub.log");
    let setup_rc = profile.path().join("setup-rc");
    let key = PathKey::new();

    let out = install_ps1(
        profile.path(),
        &releases,
        &key,
        &[
            ("LOOPHERD_VERSION", "v0.0.7"),
            ("LOOPHERD_STUB_LOG", log.to_str().unwrap()),
            ("LOOPHERD_SETUP_RC", setup_rc.to_str().unwrap()),
        ],
    );

    let said = format!("{} {}", flat(&out.stdout), flat(&out.stderr));
    assert!(succeeded(&out), "{said}");
    let ran = std::fs::read_to_string(&log).unwrap();
    assert_eq!(setups(&ran), ["setup --skip-lead-defaults"], "{ran}");
    assert_eq!(std::fs::read_to_string(&setup_rc).unwrap(), "2");
    assert_eq!(
        said.matches("error: stub setup exits early").count(),
        1,
        "{said}"
    );
    assert!(
        said.contains("install: setup failed; run loopherd setup")
            && said.contains("Next: loopherd start"),
        "{said}"
    );
}

#[test]
fn install_ps1_names_a_release_without_a_binary_and_installs_nothing() {
    let profile = tempfile::tempdir().unwrap();
    let readme = profile.path().join("README.md");
    std::fs::write(&readme, "no binary here\n").unwrap();
    let releases = profile.path().join("releases");
    release_as(&readme, "README.md", &releases, "v0.0.7");
    let key = PathKey::new();

    let out = install_ps1(
        profile.path(),
        &releases,
        &key,
        &[("LOOPHERD_VERSION", "v0.0.7")],
    );

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!succeeded(&out), "{stderr}");
    assert!(stderr.contains("holds no loopherd.exe"), "{stderr}");
    let root = programs(profile.path());
    assert!(!root.join("v0.0.7").exists());
    assert!(std::fs::symlink_metadata(root.join("bin")).is_err());
    assert_eq!(key.path(), "");
}

/// A `loopherd.exe` started through `root`'s bin, as an update's own loopherd and a herd's
/// hooks are. The Stop hook inside a pane reads its input to the end, so it runs until stdin closes.
fn running_loopherd(root: &Path) -> std::process::Child {
    let mut running = Command::new(root.join("bin/loopherd.exe"))
        .arg("stop-hook")
        .env("HERDR_PANE_ID", "w1:p1")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_secs(1));
    assert!(
        running.try_wait().unwrap().is_none(),
        "stop-hook exited early"
    );
    running
}

#[test]
fn install_ps1_never_touches_a_release_whose_loopherd_exe_is_running() {
    for shell in powershells() {
        never_touches_a_running_release(shell);
    }
}

fn never_touches_a_running_release(shell: &str) {
    let dir = tempfile::tempdir().unwrap();
    // Spelled in 8.3 short names, as a runner's %TEMP% is, while Windows names a process's image in full.
    let profile = std::path::PathBuf::from(powershell(&format!(
        "(New-Object -ComObject Scripting.FileSystemObject).GetFolder('{}').ShortPath",
        dir.path().display()
    )));
    assert_ne!(profile, dir.path());
    let releases = profile.join("releases");
    release(&releases, "v0.0.7", None);
    release(&releases, "v0.0.8", None);
    let key = PathKey::new();
    let first = install_ps1_in(
        shell,
        &profile,
        &releases,
        &key,
        &[("LOOPHERD_VERSION", "v0.0.7")],
    );
    assert!(
        succeeded(&first),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let root = programs(&profile);
    let mut running = running_loopherd(&root);

    let again = install_ps1_in(
        shell,
        &profile,
        &releases,
        &key,
        &[("LOOPHERD_VERSION", "v0.0.7")],
    );
    let next = install_ps1_in(
        shell,
        &profile,
        &releases,
        &key,
        &[("LOOPHERD_VERSION", "v0.0.8")],
    );

    drop(running.stdin.take());
    running.wait().unwrap();
    let said = String::from_utf8_lossy(&again.stdout);
    assert!(
        succeeded(&again),
        "{said}\n{}",
        String::from_utf8_lossy(&again.stderr)
    );
    assert!(said.contains("a loopherd.exe in it is running"), "{said}");
    assert!(
        succeeded(&next),
        "{}",
        String::from_utf8_lossy(&next.stderr)
    );
    assert!(root.join("v0.0.7/loopherd.exe").is_file());
    assert_eq!(
        std::fs::canonicalize(root.join("bin")).unwrap(),
        std::fs::canonicalize(root.join("v0.0.8")).unwrap()
    );
}

#[test]
fn install_ps1_removes_an_older_release_nothing_runs() {
    let profile = tempfile::tempdir().unwrap();
    let releases = profile.path().join("releases");
    release(&releases, "v0.0.7", None);
    release(&releases, "v0.0.8", None);
    let key = PathKey::new();
    install_ps1(
        profile.path(),
        &releases,
        &key,
        &[("LOOPHERD_VERSION", "v0.0.7")],
    );

    let out = install_ps1(
        profile.path(),
        &releases,
        &key,
        &[("LOOPHERD_VERSION", "v0.0.8")],
    );

    assert!(succeeded(&out), "{}", String::from_utf8_lossy(&out.stderr));
    let root = programs(profile.path());
    assert!(!root.join("v0.0.7").exists());
    assert!(root.join("v0.0.8/loopherd.exe").is_file());
}

#[test]
fn install_ps1_refuses_a_zip_whose_checksum_doesnt_match_and_installs_nothing() {
    let profile = tempfile::tempdir().unwrap();
    let releases = profile.path().join("releases");
    release(&releases, "v0.0.7", None);
    std::fs::write(
        releases.join("download/v0.0.7/SHA256SUMS"),
        format!("{}  loopherd-x86_64-pc-windows-msvc.zip\n", "0".repeat(64)),
    )
    .unwrap();
    let key = PathKey::new();

    let out = install_ps1(
        profile.path(),
        &releases,
        &key,
        &[("LOOPHERD_VERSION", "v0.0.7")],
    );

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!succeeded(&out), "{stderr}");
    assert!(stderr.contains("checksum mismatch"), "{stderr}");
    assert!(!programs(profile.path()).exists());
}

#[test]
fn install_ps1_refuses_a_version_that_isnt_a_tag_and_moves_nothing() {
    let profile = tempfile::tempdir().unwrap();
    let releases = profile.path().join("releases");
    release(&releases, "v0.0.7", None);
    let key = PathKey::new();
    let first = install_ps1(
        profile.path(),
        &releases,
        &key,
        &[("LOOPHERD_VERSION", "v0.0.7")],
    );
    assert!(
        succeeded(&first),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let root = programs(profile.path());
    let outside = root.parent().unwrap().join("elsewhere");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("keep"), "").unwrap();

    for version in ["0.0.7/../v0.0.7", "0.0.7/../../elsewhere"] {
        let out = install_ps1(
            profile.path(),
            &releases,
            &key,
            &[("LOOPHERD_VERSION", version)],
        );

        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!succeeded(&out), "{version}: {stderr}");
        assert!(stderr.contains("not a release tag"), "{version}: {stderr}");
    }
    assert!(root.join("v0.0.7/loopherd.exe").is_file());
    assert!(outside.join("keep").is_file());
}

#[test]
fn install_ps1_runs_the_bash_offers_under_git_bash() {
    let profile = tempfile::tempdir().unwrap();
    let releases = profile.path().join("releases");
    release(&releases, "v0.0.7", Some("powershell.exe"));
    let key = PathKey::new();

    let out = install_ps1(
        profile.path(),
        &releases,
        &key,
        &[("LOOPHERD_VERSION", "v0.0.7")],
    );

    let stdout = flat(&out.stdout);
    assert!(
        succeeded(&out),
        "{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout.contains(
            "skipped loopherd's agent types (no terminal); run this installer again in a terminal to be asked"
        ),
        "{stdout}"
    );
    let installed = programs(profile.path()).join("v0.0.7");
    assert!(
        installed
            .join("herdr-plugin-windows/herdr-plugin.toml")
            .is_file()
    );
    assert!(installed.join("agents/builder.md").is_file());
    let summary = stdout
        .find("---- Summary ----")
        .unwrap_or_else(|| panic!("{stdout}"));
    let next = stdout.find("Next: loopherd start").unwrap();
    assert!(summary < next, "{stdout}");
    for line in [
        " agent types skipped add: run the installer again it asks on a terminal",
        " herdr plugin skipped add: herdr plugin install junderdo/loopherd/herdr-plugin-windows --ref v0.0.7",
        " allow rules skipped add: loopherd install-allows",
    ] {
        assert!(stdout.contains(line), "{line}\n---\n{stdout}");
    }
}

/// PATH led by a Git Bash `herdr` at 0.9.5 that lists `plugins` as its
/// plugin list's JSON array, so the offers never ask the machine's herdr.
fn path_with_herdr_listing(dir: &Path, plugins: &str) -> String {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join("herdr"),
        format!(
            "#!/bin/sh
case \"$*\" in
  --version) echo 'herdr 0.9.5' ;;
  \"plugin list --plugin loopherd --json\") \
             echo '{{\"id\":\"cli:plugin\",\"result\":{{\"plugins\":{plugins},\"type\":\"plugin_list\"}}}}' ;;
esac
"
        ),
    )
    .unwrap();
    format!("{};{}", dir.display(), std::env::var("PATH").unwrap())
}

#[test]
fn install_ps1_says_to_restart_herdr_s_server_once_the_plugin_is_installed() {
    let profile = tempfile::tempdir().unwrap();
    let releases = profile.path().join("releases");
    release(&releases, "v0.0.7", Some("powershell.exe"));
    let key = PathKey::new();
    let path = path_with_herdr_listing(
        &profile.path().join("stub"),
        r#"[{"plugin_id":"loopherd","version":"0.0.1","plugin_root":"C:/plugins/loopherd","source":{"kind":"local"}}]"#,
    );

    let out = install_ps1(
        profile.path(),
        &releases,
        &key,
        &[("LOOPHERD_VERSION", "v0.0.7"), ("PATH", &path)],
    );

    let stdout = flat(&out.stdout);
    assert!(
        succeeded(&out),
        "{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout.contains("loopherd's herdr plugin is linked from C:/plugins/loopherd; left as is"),
        "{stdout}"
    );
    assert!(stdout.contains(RESTART_HERDR), "{stdout}");
}

#[test]
fn install_ps1_says_nothing_of_herdr_s_server_when_the_plugin_was_skipped() {
    let profile = tempfile::tempdir().unwrap();
    let releases = profile.path().join("releases");
    release(&releases, "v0.0.7", Some("powershell.exe"));
    let key = PathKey::new();
    let path = path_with_herdr_listing(&profile.path().join("stub"), "[]");

    let out = install_ps1(
        profile.path(),
        &releases,
        &key,
        &[("LOOPHERD_VERSION", "v0.0.7"), ("PATH", &path)],
    );

    let stdout = flat(&out.stdout);
    assert!(
        succeeded(&out),
        "{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout.contains("skipped loopherd's herdr plugin (no terminal)"),
        "{stdout}"
    );
    assert!(!stdout.contains(RESTART_HERDR), "{stdout}");
}

#[test]
fn install_ps1_says_nothing_of_herdr_s_server_when_bin_was_already_on_the_path() {
    let profile = tempfile::tempdir().unwrap();
    let releases = profile.path().join("releases");
    release(&releases, "v0.0.7", Some("powershell.exe"));
    let key = PathKey::new();
    let path = path_with_herdr_listing(
        &profile.path().join("stub"),
        r#"[{"plugin_id":"loopherd","version":"0.0.1","plugin_root":"C:/plugins/loopherd","source":{"kind":"local"}}]"#,
    );
    let envs = [("LOOPHERD_VERSION", "v0.0.7"), ("PATH", path.as_str())];
    install_ps1(profile.path(), &releases, &key, &envs);

    let out = install_ps1(profile.path(), &releases, &key, &envs);

    let stdout = flat(&out.stdout);
    assert!(
        succeeded(&out),
        "{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!stdout.contains(RESTART_HERDR), "{stdout}");
}

#[test]
fn install_ps1_under_update_refreshes_the_extras_without_asking() {
    let profile = tempfile::tempdir().unwrap();
    let releases = profile.path().join("releases");
    release(&releases, "v0.0.7", Some("powershell.exe"));
    let key = PathKey::new();

    let out = install_ps1(
        profile.path(),
        &releases,
        &key,
        &[("LOOPHERD_VERSION", "v0.0.7"), ("LOOPHERD_UPDATE", "1")],
    );

    let stdout = flat(&out.stdout);
    assert!(
        succeeded(&out),
        "{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout.contains("updating without offering the extras"),
        "{stdout}"
    );
    assert!(!stdout.contains("skipped"), "{stdout}");
    assert!(!stdout.contains(RESTART_HERDR), "{stdout}");
    assert!(
        stdout.contains(
            " agent types not offered add: run the installer again it asks on a terminal"
        ),
        "{stdout}"
    );
}

#[test]
fn install_ps1_reinstalls_a_release_nothing_runs_in_place() {
    let profile = tempfile::tempdir().unwrap();
    let releases = profile.path().join("releases");
    release(&releases, "v0.0.7", None);
    let key = PathKey::new();
    install_ps1(
        profile.path(),
        &releases,
        &key,
        &[("LOOPHERD_VERSION", "v0.0.7")],
    );
    let root = programs(profile.path());
    std::fs::write(root.join("v0.0.7/stray"), "").unwrap();

    let out = install_ps1(
        profile.path(),
        &releases,
        &key,
        &[("LOOPHERD_VERSION", "v0.0.7")],
    );

    assert!(succeeded(&out), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(!root.join("v0.0.7/stray").exists());
    assert!(root.join("bin/loopherd.exe").is_file());
}

#[test]
fn install_ps1_refuses_an_argument_and_installs_nothing() {
    let profile = tempfile::tempdir().unwrap();
    let releases = profile.path().join("releases");
    release(&releases, "v0.0.7", None);
    let key = PathKey::new();
    let mut command = hidden_powershell("powershell.exe");
    command
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(install_ps1_path())
        .args(["-Version", "v0.0.7"]);

    let out = run_installer(command, profile.path(), &releases, &key, &[]);

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!succeeded(&out), "{stderr}");
    assert!(
        stderr.contains("takes no arguments (given: -Version v0.0.7)")
            && stderr.contains("LOOPHERD_VERSION"),
        "{stderr}"
    );
    assert!(!programs(profile.path()).exists());
}

/// A settings.json that is a folder, which install-hook can't read.
fn break_claude_settings(profile: &Path) {
    let settings = profile.join(".claude/settings.json");
    let _ = std::fs::remove_file(&settings);
    std::fs::create_dir_all(settings).unwrap();
}

#[test]
fn install_ps1_whose_hooks_fail_on_a_first_install_leaves_no_bin_and_no_path_entry() {
    let profile = tempfile::tempdir().unwrap();
    let releases = profile.path().join("releases");
    release(&releases, "v0.0.7", None);
    let key = PathKey::new();
    break_claude_settings(profile.path());

    let out = install_ps1(
        profile.path(),
        &releases,
        &key,
        &[("LOOPHERD_VERSION", "v0.0.7")],
    );

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!succeeded(&out), "{stderr}");
    assert!(stderr.contains("loopherd install-hook failed"), "{stderr}");
    let root = programs(profile.path());
    assert!(std::fs::symlink_metadata(root.join("bin")).is_err());
    assert_eq!(key.path(), "");
}

#[test]
fn install_ps1_whose_hooks_fail_on_an_update_keeps_bin_on_the_release_before() {
    let profile = tempfile::tempdir().unwrap();
    let releases = profile.path().join("releases");
    release(&releases, "v0.0.7", None);
    release(&releases, "v0.0.8", None);
    let key = PathKey::new();
    let first = install_ps1(
        profile.path(),
        &releases,
        &key,
        &[("LOOPHERD_VERSION", "v0.0.7")],
    );
    assert!(
        succeeded(&first),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    break_claude_settings(profile.path());

    let out = install_ps1(
        profile.path(),
        &releases,
        &key,
        &[("LOOPHERD_VERSION", "v0.0.8")],
    );

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!succeeded(&out), "{stderr}");
    assert!(stderr.contains("loopherd install-hook failed"), "{stderr}");
    let root = programs(profile.path());
    assert!(root.join("v0.0.7/loopherd.exe").is_file());
    assert_eq!(
        std::fs::canonicalize(root.join("bin")).unwrap(),
        std::fs::canonicalize(root.join("v0.0.7")).unwrap()
    );
}

/// A release whose `loopherd.exe` is no program, so Windows refuses to start it.
fn unstartable_release(base: &Path, tag: &str) {
    std::fs::create_dir_all(base).unwrap();
    let exe = base.join("not-a-program.exe");
    std::fs::write(&exe, "not a program\n").unwrap();
    release_of(&exe, base, tag, None);
}

#[test]
fn install_ps1_whose_loopherd_exe_cant_start_on_a_first_install_leaves_no_bin_and_no_path_entry() {
    for shell in powershells() {
        let profile = tempfile::tempdir().unwrap();
        let releases = profile.path().join("releases");
        unstartable_release(&releases, "v0.0.7");
        let key = PathKey::new();

        let out = install_ps1_in(
            shell,
            profile.path(),
            &releases,
            &key,
            &[("LOOPHERD_VERSION", "v0.0.7")],
        );

        let stderr = flat(&out.stderr);
        assert!(!succeeded(&out), "{shell}: {stderr}");
        let root = programs(profile.path());
        assert!(
            std::fs::symlink_metadata(root.join("bin")).is_err(),
            "{shell}: {stderr}"
        );
        assert_eq!(key.path(), "", "{shell}");
        assert!(
            stderr.contains("loopherd.exe couldn't start"),
            "{shell}: {stderr}"
        );
    }
}

#[test]
fn install_ps1_whose_loopherd_exe_cant_start_on_an_update_keeps_bin_on_the_release_before() {
    for shell in powershells() {
        let profile = tempfile::tempdir().unwrap();
        let releases = profile.path().join("releases");
        release(&releases, "v0.0.7", None);
        unstartable_release(&releases, "v0.0.8");
        let key = PathKey::new();
        let first = install_ps1_in(
            shell,
            profile.path(),
            &releases,
            &key,
            &[("LOOPHERD_VERSION", "v0.0.7")],
        );
        assert!(
            succeeded(&first),
            "{shell}: {}",
            String::from_utf8_lossy(&first.stderr)
        );

        let out = install_ps1_in(
            shell,
            profile.path(),
            &releases,
            &key,
            &[("LOOPHERD_VERSION", "v0.0.8")],
        );

        let stderr = flat(&out.stderr);
        assert!(!succeeded(&out), "{shell}: {stderr}");
        let root = programs(profile.path());
        assert!(root.join("v0.0.7/loopherd.exe").is_file(), "{shell}");
        assert_eq!(
            std::fs::canonicalize(root.join("bin")).unwrap(),
            std::fs::canonicalize(root.join("v0.0.7")).unwrap(),
            "{shell}: {stderr}"
        );
        assert!(
            stderr.contains("loopherd.exe couldn't start"),
            "{shell}: {stderr}"
        );
    }
}

#[test]
fn install_ps1_reinstalls_a_release_whose_loopherd_exe_is_only_read_only() {
    let profile = tempfile::tempdir().unwrap();
    let releases = profile.path().join("releases");
    release(&releases, "v0.0.7", None);
    let key = PathKey::new();
    install_ps1(
        profile.path(),
        &releases,
        &key,
        &[("LOOPHERD_VERSION", "v0.0.7")],
    );
    let root = programs(profile.path());
    std::fs::write(root.join("v0.0.7/stray"), "").unwrap();
    let exe = root.join("v0.0.7/loopherd.exe");
    let mut permissions = std::fs::metadata(&exe).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&exe, permissions).unwrap();

    let out = install_ps1(
        profile.path(),
        &releases,
        &key,
        &[("LOOPHERD_VERSION", "v0.0.7")],
    );

    let stdout = flat(&out.stdout);
    assert!(
        succeeded(&out),
        "{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!stdout.contains("is running"), "{stdout}");
    assert!(!root.join("v0.0.7/stray").exists());
}

/// install.ps1 downloading from GitHub's own URL, served from `releases` by
/// a fake `curl.exe`, so it writes the install record as a real install does.
fn install_ps1_from_github(
    profile: &Path,
    releases: &Path,
    key: &PathKey,
    envs: &[(&str, &str)],
) -> Output {
    let fake = profile.join("fake-bin");
    std::fs::create_dir_all(&fake).unwrap();
    // install.ps1 runs `curl.exe -fsSL -o <file> <url>`.
    fakes::executable(
        &fake.join("curl"),
        format!(
            "#!/bin/sh\ncp \"{}/${{4#https://github.com/junderdo/loopherd/releases/}}\" \"$3\"\n",
            fakes::sh_path(releases)
        ),
    );
    let inherited = std::env::var_os("PATH").unwrap_or_default();
    let path = std::iter::once(fake).chain(std::env::split_paths(&inherited));
    let mut command = hidden_powershell("powershell.exe");
    command
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(install_ps1_path())
        .env_remove("LOOPHERD_RELEASE_BASE")
        .env("PATH", std::env::join_paths(path).unwrap());
    run_installer(command, profile, releases, key, envs)
}

fn install_record(profile: &Path) -> String {
    std::fs::read_to_string(profile.join("AppData/Roaming/loopherd/install.toml")).unwrap()
}

#[test]
fn install_ps1_finishes_then_fails_naming_an_older_release_it_cant_move() {
    let profile = tempfile::tempdir().unwrap();
    let releases = profile.path().join("releases");
    release(&releases, "v0.0.7", None);
    release(&releases, "v0.0.8", None);
    let key = PathKey::new();
    let first = install_ps1_from_github(
        profile.path(),
        &releases,
        &key,
        &[("LOOPHERD_VERSION", "v0.0.7")],
    );
    assert!(
        succeeded(&first),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert_eq!(
        install_record(profile.path()),
        "kind = \"release\"\ntag = \"v0.0.7\"\n"
    );
    let root = programs(profile.path());
    // A shell whose working folder is the release, which holds the folder in place.
    let mut shell = Command::new("cmd.exe")
        .arg("/k")
        .current_dir(root.join("v0.0.7"))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let out = install_ps1_from_github(
        profile.path(),
        &releases,
        &key,
        &[("LOOPHERD_VERSION", "v0.0.8")],
    );

    drop(shell.stdin.take());
    shell.wait().unwrap();
    let stdout = flat(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!succeeded(&out), "{stdout}\n{stderr}");
    assert!(
        stderr.contains("could not move") && stderr.contains("v0.0.7"),
        "{stderr}"
    );
    assert!(!stdout.contains("is running"), "{stdout}");
    assert!(stdout.contains("Next: loopherd start"), "{stdout}");
    assert_eq!(
        std::fs::canonicalize(root.join("bin")).unwrap(),
        std::fs::canonicalize(root.join("v0.0.8")).unwrap()
    );
    assert_eq!(
        install_record(profile.path()),
        "kind = \"release\"\ntag = \"v0.0.8\"\n"
    );
}

#[test]
fn install_ps1_counts_an_older_release_held_open_by_a_process_outside_it_as_stuck_not_running() {
    for shell in powershells() {
        counts_a_release_held_from_outside_as_stuck(shell);
    }
}

fn counts_a_release_held_from_outside_as_stuck(shell: &str) {
    let profile = tempfile::tempdir().unwrap();
    let releases = profile.path().join("releases");
    release(&releases, "v0.0.7", None);
    release(&releases, "v0.0.8", None);
    let key = PathKey::new();
    let first = install_ps1(
        profile.path(),
        &releases,
        &key,
        &[("LOOPHERD_VERSION", "v0.0.7")],
    );
    assert!(
        succeeded(&first),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let root = programs(profile.path());
    std::fs::create_dir(root.join("v0.0.6")).unwrap();
    std::fs::copy(
        root.join("v0.0.7/loopherd.exe"),
        root.join("v0.0.6/loopherd.exe"),
    )
    .unwrap();
    // As a scanner might: opened sharing nothing, by a process whose image is elsewhere.
    let mut holder = hidden_powershell("powershell.exe")
        .args(["-NoProfile", "-Command"])
        .arg(format!(
            "$f = [IO.File]::Open('{}', 'Open', 'Read', 'None'); 'held'; [Console]::In.ReadLine() | Out-Null; $f.Dispose()",
            root.join("v0.0.6/loopherd.exe").display()
        ))
        .env_remove("PSModulePath")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut said = String::new();
    std::io::BufReader::new(holder.stdout.take().unwrap())
        .read_line(&mut said)
        .unwrap();
    assert_eq!(said.trim(), "held");
    let mut running = running_loopherd(&root);

    // Through iex, as PowerShell 7 wraps the error a -File run ends in.
    let out = run_installer(
        install_ps1_piped_into_iex(shell, "", false),
        profile.path(),
        &releases,
        &key,
        &[("LOOPHERD_VERSION", "v0.0.8")],
    );

    drop(holder.stdin.take());
    holder.wait().unwrap();
    drop(running.stdin.take());
    running.wait().unwrap();
    let stdout = flat(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let said = format!("{shell}: {stdout}\n{stderr}");
    let failure = stdout
        .split_once("caught:")
        .and_then(|(_, after)| after.split_once("session still here"))
        .unwrap_or_else(|| panic!("{said}"))
        .0;
    assert!(
        failure.contains("could not move") && failure.contains("v0.0.6"),
        "{said}"
    );
    assert!(!failure.contains("v0.0.7"), "{said}");
    assert!(root.join("v0.0.7/loopherd.exe").is_file());
    assert_eq!(
        std::fs::canonicalize(root.join("bin")).unwrap(),
        std::fs::canonicalize(root.join("v0.0.8")).unwrap()
    );
}

#[test]
fn install_ps1_keeps_a_release_it_cant_scan_for_and_still_installs() {
    // What breaks the scan, and nothing else in install.ps1, and what the failure then says.
    let broken = [
        (
            "function Add-Type { if ($args -contains 'Native') { throw 'no compiler here' }; \
             Microsoft.PowerShell.Utility\\Add-Type @args }",
            "no compiler here",
        ),
        (
            "Add-Type -Namespace Loopherd -Name Native -MemberDefinition \
             'public static uint GetLongPathName(string a, System.Text.StringBuilder b, uint c) { return 0; }'",
            "OpenProcess",
        ),
    ];
    for shell in powershells() {
        let profile = tempfile::tempdir().unwrap();
        let releases = profile.path().join("releases");
        release(&releases, "v0.0.7", None);
        release(&releases, "v0.0.8", None);
        let key = PathKey::new();
        let first = install_ps1(
            profile.path(),
            &releases,
            &key,
            &[("LOOPHERD_VERSION", "v0.0.7")],
        );
        assert!(
            succeeded(&first),
            "{}",
            String::from_utf8_lossy(&first.stderr)
        );
        let root = programs(profile.path());
        std::fs::write(root.join("v0.0.7/stray"), "").unwrap();
        let mut running = running_loopherd(&root);

        for (before, why) in broken {
            // The running release itself, then the one after it, which would remove it.
            for tag in ["v0.0.7", "v0.0.8"] {
                let out = run_installer(
                    install_ps1_piped_into_iex(shell, before, false),
                    profile.path(),
                    &releases,
                    &key,
                    &[("LOOPHERD_VERSION", tag)],
                );

                let stdout = flat(&out.stdout);
                let said = format!(
                    "{shell}, {why}, {tag}: {stdout}\n{}",
                    String::from_utf8_lossy(&out.stderr)
                );
                assert!(!stdout.contains("caught:"), "{said}");
                assert!(!stdout.contains("could not move"), "{said}");
                let kept = stdout
                    .lines()
                    .find(|line| line.contains("couldn't tell whether"))
                    .unwrap_or_else(|| panic!("{said}"));
                assert!(kept.contains("v0.0.7") && kept.contains(why), "{said}");
                assert!(stdout.contains("Next: loopherd start"), "{said}");
                assert!(root.join("v0.0.7/stray").exists(), "{said}");
                assert_eq!(
                    std::fs::canonicalize(root.join("bin")).unwrap(),
                    std::fs::canonicalize(root.join(tag)).unwrap(),
                    "{said}"
                );
            }
        }

        drop(running.stdin.take());
        running.wait().unwrap();
    }
}

#[test]
fn install_ps1_installs_a_release_packaged_under_each_powershell() {
    for shell in powershells() {
        let profile = tempfile::tempdir().unwrap();
        let releases = profile.path().join("releases");
        release(&releases, "v0.0.7", Some(shell));
        let key = PathKey::new();

        let out = install_ps1(
            profile.path(),
            &releases,
            &key,
            &[("LOOPHERD_VERSION", "v0.0.7")],
        );

        assert!(
            succeeded(&out),
            "{shell}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let installed = programs(profile.path()).join("bin");
        assert!(installed.join("loopherd.exe").is_file(), "{shell}");
        assert!(
            installed.join("scripts/install-extras").is_file(),
            "{shell}"
        );
        assert!(
            installed
                .join("herdr-plugin-windows/herdr-plugin.toml")
                .is_file(),
            "{shell}"
        );
    }
}

/// Windows PowerShell, and PowerShell 7 where it is installed. Only CI must have it, which its runners come with.
fn powershells() -> Vec<&'static str> {
    let pwsh = hidden_powershell("pwsh.exe")
        .args(["-NoProfile", "-Command", "exit 0"])
        .stdin(Stdio::null())
        .output()
        .is_ok_and(|out| out.status.success());
    if !pwsh {
        assert!(
            std::env::var_os("CI").is_none(),
            "pwsh.exe doesn't run, and CI must test under PowerShell 7"
        );
        eprintln!("pwsh.exe isn't installed; running under Windows PowerShell alone");
    }
    std::iter::once("powershell.exe")
        .chain(pwsh.then_some("pwsh.exe"))
        .collect()
}

/// `shell` running install.ps1 as `irm … | iex` does, from a script read
/// whole, in a strict caller's session, then saying the session is still
/// there and unchanged. `before` runs first in that session.
/// In a script block's `.Invoke()`, `iex` sees a null
/// `$MyInvocation.MyCommand`.
fn install_ps1_piped_into_iex(shell: &str, before: &str, in_script_block: bool) -> Command {
    let pipe = format!(
        "Get-Content -Raw -LiteralPath '{}' | iex",
        install_ps1_path().display()
    );
    let pipe = if in_script_block {
        format!("{{ {pipe} }}.Invoke()")
    } else {
        pipe
    };
    let mut command = hidden_powershell(shell);
    command
        .args(["-NoProfile", "-Command"])
        .arg(format!(
            "Set-StrictMode -Version Latest; $ErrorActionPreference = 'Stop'; {before}; \
             try {{ {pipe} }} catch {{ Write-Output \"caught: $_\" }}; \
             Write-Output \"session still here, ErrorActionPreference=$ErrorActionPreference\""
        ))
        // A 5.1 under a PowerShell 7 parent can't load its own modules from 7's path.
        .env_remove("PSModulePath");
    command
}

#[test]
fn install_ps1_piped_into_iex_installs_under_each_powershell() {
    for shell in powershells() {
        let profile = tempfile::tempdir().unwrap();
        let releases = profile.path().join("releases");
        release(&releases, "v0.0.7", None);
        let key = PathKey::new();

        let out = run_installer(
            install_ps1_piped_into_iex(shell, "", false),
            profile.path(),
            &releases,
            &key,
            &[("LOOPHERD_VERSION", "v0.0.7")],
        );

        let stdout = flat(&out.stdout);
        assert!(
            succeeded(&out),
            "{shell}: {stdout}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!stdout.contains("caught:"), "{shell}: {stdout}");
        assert!(
            stdout.contains("session still here, ErrorActionPreference=Stop"),
            "{shell}: {stdout}"
        );
        let root = programs(profile.path());
        assert_eq!(
            std::fs::canonicalize(root.join("bin")).unwrap(),
            std::fs::canonicalize(root.join("v0.0.7")).unwrap(),
            "{shell}"
        );
    }
}

#[test]
fn install_ps1_piped_into_iex_throws_its_failure_to_the_caller_under_each_powershell() {
    for shell in powershells() {
        let profile = tempfile::tempdir().unwrap();
        let releases = profile.path().join("releases");
        release(&releases, "v0.0.7", None);
        std::fs::write(
            releases.join("download/v0.0.7/SHA256SUMS"),
            format!("{}  loopherd-x86_64-pc-windows-msvc.zip\n", "0".repeat(64)),
        )
        .unwrap();
        let key = PathKey::new();

        let out = run_installer(
            install_ps1_piped_into_iex(shell, "", false),
            profile.path(),
            &releases,
            &key,
            &[("LOOPHERD_VERSION", "v0.0.7")],
        );

        let stdout = flat(&out.stdout);
        assert!(
            stdout.contains("caught: install: checksum mismatch"),
            "{shell}: {stdout}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            stdout.contains("session still here, ErrorActionPreference=Stop"),
            "{shell}: {stdout}"
        );
        assert!(!programs(profile.path()).exists(), "{shell}");
    }
}

#[test]
fn install_ps1_reads_no_property_of_a_null_command_under_a_strict_caller() {
    for shell in powershells() {
        let profile = tempfile::tempdir().unwrap();
        let releases = profile.path().join("releases");
        release(&releases, "v0.0.7", None);
        std::fs::write(
            releases.join("download/v0.0.7/SHA256SUMS"),
            format!("{}  loopherd-x86_64-pc-windows-msvc.zip\n", "0".repeat(64)),
        )
        .unwrap();
        let key = PathKey::new();

        let out = run_installer(
            install_ps1_piped_into_iex(shell, "", true),
            profile.path(),
            &releases,
            &key,
            &[("LOOPHERD_VERSION", "v0.0.7")],
        );

        let stdout = flat(&out.stdout);
        assert!(
            stdout.contains("install: checksum mismatch"),
            "{shell}: {stdout}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// Whether `scripts/install`'s `trusted_clone` finds `tree`, as Git Bash spells it, in the
/// ledger under `profile`. Only its functions run: Windows has no source install yet (D248).
fn install_trusts(profile: &Path, tree: &Path) -> bool {
    let script = r#"
        set -euo pipefail
        eval "$(sed -n '/^state_dir() {/,/^}/p; /^trusted_clone() {/,/^}/p' "$1")"
        tree=$(cd "$2" && pwd -P)
        [[ "$tree" == /* ]] || { echo "not a Git Bash path: $tree" >&2; exit 2; }
        if trusted_clone "$tree"; then echo trusted; else echo untrusted; fi
    "#;
    let out = fakes::bash()
        .args(["-c", script, "bash"])
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/install"))
        .arg(tree)
        .env("LOCALAPPDATA", profile.join("AppData/Local"))
        .env_remove("XDG_STATE_HOME")
        .output()
        .unwrap();
    assert!(succeeded(&out), "{out:?}");
    String::from_utf8_lossy(&out.stdout).trim() == "trusted"
}

#[test]
fn scripts_install_finds_a_clone_in_the_trust_ledger_however_windows_spells_it() {
    let profile = tempfile::tempdir().unwrap();
    let (clone, other) = (profile.path().join("clone"), profile.path().join("other"));
    let state = profile.path().join("AppData/Local/loopherd");
    for dir in [&clone, &other, &state] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let backslashed = clone.display().to_string().replace('/', "\\");
    let slashed = backslashed.replace('\\', "/");

    for spelling in [backslashed, slashed] {
        for ledger in [
            serde_json::json!([spelling]),
            serde_json::json!(["C:/gone", { "dir": spelling, "config": "C:/x/.claude.json" }]),
        ] {
            std::fs::write(state.join("trusted.json"), ledger.to_string()).unwrap();

            assert!(install_trusts(profile.path(), &clone), "{ledger}");
            assert!(!install_trusts(profile.path(), &other), "{ledger}");
        }
    }
}
