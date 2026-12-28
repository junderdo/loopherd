use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// A herdr that starts any agent it is asked to, in workspace `ws`, and lists none.
#[allow(dead_code)]
pub const HERDR: &str = r#"#!/bin/sh
case "$1 $2" in
  "status server") echo '{"status": "running", "socket": "/run/desk/herdr.sock"}' ;;
  "agent list") echo '{"result": {"agents": []}}' ;;
  "pane list") echo '{"result": {"panes": []}}' ;;
  "tab list") echo '{"result": {"tabs": [{"tab_id": "w1:t1", "workspace_id": "w1", "label": "ws"}]}}' ;;
  "workspace list") echo '{"result": {"workspaces": [{"workspace_id": "w1", "label": "ws"}]}}' ;;
  "tab create") echo '{"result": {"tab": {"tab_id": "w1:t1"}, "root_pane": {"pane_id": "w1:p1"}}}' ;;
  "pane process-info") echo '{"result": {"process_info": {"shell_pid": 7, "foreground_process_group_id": 7, "foreground_processes": [{"pid": 7}]}}}' ;;
  "pane read") echo '$' ;;
  "agent start") echo '{"result": {"agent": {"name": "a", "pane_id": "w1:p1", "tab_id": "w1:t1", "agent_status": "idle", "agent_session": null}}}' ;;
  "agent get") echo '{"result": {"agent": {"name": "a", "pane_id": "w1:p1", "tab_id": "w1:t1", "agent_status": "idle", "agent_session": {"value": "s1"}}}}' ;;
  *) echo '{"result": {}}' ;;
esac
"#;

/// Writes `contents`, a `#!/bin/sh` script, as a fake binary at `path`. On
/// Windows the script goes to `path` and a launcher beside it, `path` plus
/// `.exe`, runs it through Git Bash, so `Command::new("<name>")` finds it
/// when the command sets `PATH`; otherwise Windows looks in System32 first.
/// Killing the launcher leaves its Git Bash running.
#[allow(dead_code)] // Not every test file that reads fakes' helpers writes a fake.
pub fn executable(path: &Path, contents: impl AsRef<[u8]>) {
    #[cfg(unix)]
    unix::executable(path, contents.as_ref());
    #[cfg(windows)]
    windows::executable(path, contents.as_ref());
}

/// Copies `source` to `dest`, for the same reason as [`executable`].
#[allow(dead_code)] // Not every test file that writes a fake copies one.
pub fn copied(source: impl AsRef<Path>, dest: impl AsRef<Path>) {
    #[cfg(unix)]
    unix::copied(source.as_ref(), dest.as_ref());
    #[cfg(windows)]
    std::fs::copy(source.as_ref(), dest.as_ref()).unwrap();
}

/// A `PATH` of `dirs` followed by the system's own: `/usr/bin` and `/bin` on
/// Unix, Windows' and Git Bash's on Windows.
#[allow(dead_code)]
pub fn path_with<P: AsRef<Path>>(dirs: impl IntoIterator<Item = P>) -> OsString {
    let mut all: Vec<PathBuf> = dirs.into_iter().map(|d| d.as_ref().to_path_buf()).collect();
    all.extend(system_dirs());
    std::env::join_paths(all).unwrap()
}

/// A `PATH` of `dirs` ahead of this process's own, then the system's.
#[allow(dead_code)]
pub fn path_before<P: AsRef<Path>>(dirs: impl IntoIterator<Item = P>) -> OsString {
    let mut all: Vec<PathBuf> = dirs.into_iter().map(|d| d.as_ref().to_path_buf()).collect();
    all.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    all.extend(system_dirs());
    let path = std::env::join_paths(all).unwrap();
    #[cfg(windows)]
    let path = windows::git_bash_first(&path);
    path
}

/// The environment a test's `env_clear()`ed child keeps besides `PATH`:
/// nothing on Unix; on Windows the variables a process can't start without.
#[allow(dead_code)]
pub fn base_env() -> Vec<(&'static str, OsString)> {
    #[cfg(unix)]
    return Vec::new();
    #[cfg(windows)]
    return ["SystemRoot", "SystemDrive", "TEMP", "TMP", "USERPROFILE"]
        .into_iter()
        .filter_map(|k| std::env::var_os(k).map(|v| (k, v)))
        .collect();
}

/// `path` as a fake's script should spell it: Git Bash reads a Windows path
/// with forward slashes, where a backslash would escape the next character.
#[allow(dead_code)]
pub fn sh_path(path: &Path) -> String {
    path.display().to_string().replace('\\', "/")
}

/// A command running `sh`; on Windows, Git Bash, which is not on `PATH`.
#[allow(dead_code)]
pub fn sh() -> std::process::Command {
    #[cfg(unix)]
    return std::process::Command::new("sh");
    #[cfg(windows)]
    return windows::bash();
}

/// A shell as loopherd runs a herd snippet: [`sh`], with MSYS argument
/// conversion off on Windows as loopherd turns it off.
#[allow(dead_code)]
pub fn snippet_sh() -> std::process::Command {
    #[allow(unused_mut)]
    let mut sh = sh();
    #[cfg(windows)]
    sh.env("MSYS_NO_PATHCONV", "1")
        .env("MSYS2_ARG_CONV_EXCL", "*");
    sh
}

/// A `bash` to run a repo script with: Git Bash on Windows, by its full path.
#[allow(dead_code)]
pub fn bash() -> std::process::Command {
    #[cfg(unix)]
    return std::process::Command::new("bash");
    #[cfg(windows)]
    return windows::bash();
}

/// Takes `file`'s lock as loopherd takes it, without waiting; whether it got
/// it. The lock lasts until `file` closes.
#[allow(dead_code)]
pub fn try_lock(file: &std::fs::File) -> bool {
    #[cfg(unix)]
    return file.try_lock().is_ok();
    #[cfg(windows)]
    return windows::try_lock(file);
}

fn system_dirs() -> Vec<PathBuf> {
    #[cfg(unix)]
    return vec!["/usr/bin".into(), "/bin".into()];
    #[cfg(windows)]
    return windows::system_dirs();
}

/// This process's start, as loopherd reads a process's.
#[allow(dead_code)]
pub fn own_start() -> String {
    start_of(std::process::id())
}

/// Process `pid`'s start, as loopherd reads a process's.
#[cfg(unix)]
#[allow(dead_code)]
pub fn start_of(pid: u32) -> String {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    stat[stat.rfind(')').unwrap() + 1..]
        .split_whitespace()
        .nth(19)
        .unwrap()
        .to_string()
}

#[cfg(windows)]
#[allow(dead_code)]
pub fn start_of(pid: u32) -> String {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
    // SAFETY: OpenProcess takes no pointers; the handle is closed below.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    assert!(!process.is_null(), "{}", std::io::Error::last_os_error());
    // SAFETY: four FILETIMEs for the call to fill, and `process` is open.
    let ok = unsafe { GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user) };
    let error = std::io::Error::last_os_error();
    // SAFETY: opened above, and closed only here.
    unsafe { CloseHandle(process) };
    assert_ne!(ok, 0, "{error}");
    (u64::from(created.dwHighDateTime) << 32 | u64::from(created.dwLowDateTime)).to_string()
}

#[cfg(unix)]
mod unix {
    use std::io::Write;
    use std::path::Path;
    use std::process::{Command, Stdio};

    /// Writes from a child process: a file this process held open for
    /// writing can leak into a sibling test's fork and make running `path`
    /// fail with ETXTBSY.
    #[allow(dead_code)]
    pub fn executable(path: &Path, contents: &[u8]) {
        let mut child = Command::new("/bin/sh")
            .args(["-c", r#"cat > "$1" && chmod 755 "$1""#, "sh"])
            .arg(path)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(contents).unwrap();
        drop(stdin);
        assert!(
            child.wait().unwrap().success(),
            "writing {}",
            path.display()
        );
    }

    #[allow(dead_code)]
    pub fn copied(source: &Path, dest: &Path) {
        let status = Command::new("cp").arg(source).arg(dest).status().unwrap();
        assert!(status.success(), "copying to {}", dest.display());
    }
}

#[cfg(windows)]
mod windows {
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::OnceLock;

    const GIT_BASH_PATH: &str = include_str!("git_bash_path.rs");
    include!("git_bash_path.rs");

    #[allow(dead_code)]
    pub fn executable(path: &Path, contents: &[u8]) {
        std::fs::write(path, contents).unwrap();
        let mut exe = path.as_os_str().to_owned();
        exe.push(".exe");
        std::fs::copy(launcher(), exe).unwrap();
    }

    pub fn system_dirs() -> Vec<PathBuf> {
        let root = PathBuf::from(std::env::var_os("SystemRoot").unwrap());
        let git = git_root();
        vec![
            git.join("usr/bin"),
            git.join("cmd"),
            root.join("System32"),
            root,
        ]
    }

    /// loopherd's lock: one byte past any end a file reaches, since Windows
    /// locks are mandatory (src/lock.rs).
    #[allow(dead_code)]
    pub fn try_lock(file: &std::fs::File) -> bool {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
        };
        const LOCKED_BYTE: u64 = i64::MAX as u64 - 1;
        // SAFETY: OVERLAPPED is plain data, valid all zeroes.
        let mut at: windows_sys::Win32::System::IO::OVERLAPPED = unsafe { std::mem::zeroed() };
        at.Anonymous.Anonymous.Offset = LOCKED_BYTE as u32;
        at.Anonymous.Anonymous.OffsetHigh = (LOCKED_BYTE >> 32) as u32;
        let flags = LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY;
        // SAFETY: `file` keeps its handle open for the call, which is synchronous.
        unsafe { LockFileEx(file.as_raw_handle(), flags, 0, 1, 0, &mut at) != 0 }
    }

    /// Git for Windows' install dir, found as loopherd finds Git Bash.
    fn git_root() -> &'static Path {
        static ROOT: OnceLock<PathBuf> = OnceLock::new();
        ROOT.get_or_init(|| {
            let bash = std::env::var_os("CLAUDE_CODE_GIT_BASH_PATH").map(PathBuf::from);
            let git = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                .map(|dir| dir.join("git.exe"))
                .find(|git| git.is_file());
            bash.into_iter()
                .chain(git)
                .flat_map(|exe| exe.ancestors().map(Path::to_path_buf).collect::<Vec<_>>())
                .find(|dir| dir.join("usr/bin/bash.exe").is_file())
                .unwrap_or_else(|| r"C:\Program Files\Git".into())
        })
    }

    /// Git's `usr\bin\bash.exe`, not the `bin\bash.exe` wrapper, which puts
    /// Git's own `curl` and `git` ahead of a test's fakes on PATH. Nor a bare
    /// `bash`, which may be WSL's.
    pub fn git_bash_first(path: &std::ffi::OsStr) -> std::ffi::OsString {
        git_bash_path(path, &git_root().join("usr/bin"))
    }

    pub fn bash() -> std::process::Command {
        let path = git_bash_first(&std::env::var_os("PATH").unwrap_or_default());
        let mut bash = Command::new(git_root().join("usr/bin/bash.exe"));
        bash.env("PATH", path);
        bash
    }

    /// An exe that runs the script beside it, its own path less `.exe`,
    /// through Git Bash, passing its arguments and exit code through. Built
    /// once per Git Bash and shared by every test binary.
    fn launcher() -> &'static Path {
        static LAUNCHER: OnceLock<PathBuf> = OnceLock::new();
        LAUNCHER.get_or_init(|| {
            let usr_bin = git_root().join("usr/bin");
            let bash = usr_bin.join("bash.exe");
            let source = format!(
                r#"fn main() {{
    let script = std::env::current_exe().unwrap().with_extension("");
    let script = script.to_string_lossy().replace('\\', "/");
    let path = std::env::var_os("PATH").unwrap_or_default();
    let path = git_bash_path(&path, std::path::Path::new({usr_bin:?}));
    let mut command = std::process::Command::new({bash:?});
    command.env("PATH", path);
    // MSYS reads \" and \\ only inside quotes, so every argument is quoted.
    let args = std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned());
    for arg in std::iter::once(script).chain(args) {{
        let arg = arg.replace('\\', "\\\\").replace('"', "\\\"");
        std::os::windows::process::CommandExt::raw_arg(&mut command, format!("\"{{arg}}\""));
    }}
    let status = command
        .status()
        .unwrap_or_else(|e| {{ eprintln!("fake launcher: {{e}}"); std::process::exit(127) }});
    std::process::exit(status.code().unwrap_or(1));
}}

{GIT_BASH_PATH}"#
            );
            let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("fakes");
            std::fs::create_dir_all(&dir).unwrap();
            let exe = dir.join(format!("launcher-{:016x}.exe", hash(&source)));
            if exe.is_file() {
                return exe;
            }
            let build = tempfile::tempdir_in(&dir).unwrap();
            let src = build.path().join("launcher.rs");
            std::fs::write(&src, &source).unwrap();
            let out = build.path().join("launcher.exe");
            let status = Command::new("rustc")
                .args(["--edition", "2021", "-O", "-o"])
                .arg(&out)
                .arg(&src)
                .status()
                .unwrap();
            assert!(status.success(), "building the fake launcher");
            // Another test binary may have won the race; its copy is as good.
            if std::fs::rename(&out, &exe).is_err() {
                assert!(exe.is_file(), "placing the fake launcher");
            }
            exe
        })
    }

    fn hash(text: &str) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        text.hash(&mut hasher);
        hasher.finish()
    }
}
