//! Running a child process with a time limit, and herd commands through a
//! POSIX shell: `sh`, or Git Bash on Windows (D248).

use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

/// `script` run by `sh -c`, or on Windows by Git Bash's `bash.exe -c`.
pub fn posix(script: &str) -> Result<Command> {
    posix_under(script, std::env::var_os("MSYS"))
}

/// [`posix`] for a user whose `MSYS` setting is `msys`.
#[cfg_attr(unix, allow(unused_variables))]
fn posix_under(script: &str, msys: Option<std::ffi::OsString>) -> Result<Command> {
    #[cfg(unix)]
    {
        let mut shell = Command::new("sh");
        shell.arg("-c").arg(script);
        Ok(shell)
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut shell = Command::new(git_bash()?);
        // MSYS unescapes \\ and \" inside quotes, where std's MSVC quoting leaves \\ as is.
        let escaped = script.replace('\\', r"\\").replace('"', r#"\""#);
        shell.arg("-c").raw_arg(format!("\"{escaped}\""));
        // MSYS unescapes only with globbing on; a later option overrides the user's noglob.
        let mut msys = msys.unwrap_or_default();
        msys.push(" glob");
        shell.env("MSYS", msys);
        Ok(shell)
    }
}

/// A tracker snippet as [`posix`] runs it, with MSYS argument conversion off
/// on Windows so `git show origin/main:<path>` reaches git unchanged (D283).
pub fn snippet(script: &str) -> Result<Command> {
    #[allow(unused_mut)]
    let mut shell = posix(script)?;
    #[cfg(windows)]
    shell
        .env("MSYS_NO_PATHCONV", "1")
        .env("MSYS2_ARG_CONV_EXCL", "*");
    Ok(shell)
}

/// `path` as a [`posix`] shell takes it: forward slashes on Windows, where a
/// backslash is bash's escape; unchanged elsewhere.
pub fn posix_path(path: &std::path::Path) -> std::ffi::OsString {
    #[cfg(unix)]
    return path.as_os_str().to_owned();
    #[cfg(windows)]
    {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        let slash = u16::from(b'/');
        let wide: Vec<u16> = (path.as_os_str().encode_wide())
            .map(|c| if c == u16::from(b'\\') { slash } else { c })
            .collect();
        std::ffi::OsString::from_wide(&wide)
    }
}

/// Git for Windows's `bash.exe`, by absolute path.
#[cfg(windows)]
pub fn git_bash() -> Result<PathBuf, NoGitBash> {
    find_git_bash(&BashSources::of_this_machine())
}

/// Why no Git Bash was found, and the remedy for that case.
#[derive(Debug, PartialEq)]
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub struct NoGitBash {
    pub why: String,
    pub remedy: &'static str,
}

impl std::fmt::Display for NoGitBash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}: herd commands run through Git for Windows's bash.exe; {}",
            self.why, self.remedy
        )
    }
}

impl std::error::Error for NoGitBash {}

#[cfg(any(windows, test))]
const INSTALL_GIT: &str = "install Git for Windows (https://gitforwindows.org), or set \
    CLAUDE_CODE_GIT_BASH_PATH to its bin\\bash.exe in loopherd's own environment: Claude \
    Code's settings.json \"env\" reaches only what Claude Code starts";

/// The fix for a `CLAUDE_CODE_GIT_BASH_PATH` that can't be used as it is.
pub(crate) const FIX_SETTING: &str = "correct CLAUDE_CODE_GIT_BASH_PATH to Git for Windows's \
    bin\\bash.exe, or unset it so loopherd finds Git Bash itself, where it is set: in \
    loopherd's own environment, or in Claude Code's settings.json \"env\" when Claude Code \
    started loopherd";

/// Where Git Bash may be, in the order [`find_git_bash`] tries them.
#[cfg(any(windows, test))]
pub(crate) struct BashSources {
    /// `CLAUDE_CODE_GIT_BASH_PATH`.
    pub explicit: Option<PathBuf>,
    /// The `GitForWindows\InstallPath` values, HKCU's then HKLM's.
    pub installs: Vec<PathBuf>,
    /// `PATH`, searched for `git.exe`.
    pub path: Option<std::ffi::OsString>,
    pub default: PathBuf,
}

#[cfg(windows)]
impl BashSources {
    fn of_this_machine() -> Self {
        use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
        Self {
            explicit: std::env::var_os("CLAUDE_CODE_GIT_BASH_PATH")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
            installs: [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE]
                .into_iter()
                .filter_map(registry::git_install_path)
                .collect(),
            path: std::env::var_os("PATH"),
            default: PathBuf::from(r"C:\Program Files\Git\bin\bash.exe"),
        }
    }
}

/// The first of `sources` that is a bash or sh file, with or without `.exe`,
/// by absolute path, never one in `System32`, whose `bash.exe` is WSL's
/// launcher. A setting that names no such file is an error, not skipped, so a
/// typo can't pass unnoticed.
#[cfg(any(windows, test))]
pub(crate) fn find_git_bash(sources: &BashSources) -> Result<PathBuf, NoGitBash> {
    if let Some(bash) = &sources.explicit {
        return match unusable(bash) {
            Some(why) => Err(NoGitBash {
                why: format!(
                    "CLAUDE_CODE_GIT_BASH_PATH is {}, which {why}",
                    bash.display()
                ),
                remedy: FIX_SETTING,
            }),
            None => Ok(bash.clone()),
        };
    }
    let installs = sources.installs.iter().map(|dir| bin_bash(dir));
    let beside_git = sources
        .path
        .iter()
        .flat_map(std::env::split_paths)
        .find(|dir| dir.join("git.exe").is_file())
        .into_iter()
        // git.exe sits in Git\cmd, Git\bin or Git\mingw64\bin.
        .flat_map(|dir| {
            dir.ancestors()
                .skip(1)
                .take(2)
                .map(bin_bash)
                .collect::<Vec<_>>()
        });
    installs
        .chain(beside_git)
        .chain([sources.default.clone()])
        .find(|bash| unusable(bash).is_none())
        .ok_or_else(|| NoGitBash {
            why: "no Git Bash found".into(),
            remedy: INSTALL_GIT,
        })
}

#[cfg(any(windows, test))]
fn unusable(bash: &std::path::Path) -> Option<&'static str> {
    if !bash.is_absolute() {
        Some("is not an absolute path")
    } else if !bash.is_file() {
        Some("is not a file")
    } else if in_system32(bash) {
        Some("is WSL's bash, not Git Bash")
    } else if !is_bash_or_sh(bash) {
        Some("is not bash.exe, sh.exe, bash or sh")
    } else if bash.extension().is_none()
        && run_instead_of(bash).is_none()
        && !is_windows_program(bash)
    {
        Some("is not a program Windows can run")
    } else {
        None
    }
}

/// The `<name>.exe` beside `bash` that runs in its place when `bash` has no
/// extension: std's spawn on Windows tries that first.
pub(crate) fn run_instead_of(bash: &std::path::Path) -> Option<PathBuf> {
    if bash.extension().is_some() {
        return None;
    }
    let exe = bash.with_extension("exe");
    // std takes whatever has the name, even a folder or a dangling link.
    exe.symlink_metadata().is_ok().then_some(exe)
}

/// Whether `path` starts as every Windows program does. A script doesn't:
/// Windows ignores its `#!` line.
#[cfg(any(windows, test))]
fn is_windows_program(path: &std::path::Path) -> bool {
    let mut magic = [0; 2];
    std::fs::File::open(path)
        .and_then(|mut file| file.read_exact(&mut magic))
        .is_ok_and(|()| &magic == b"MZ")
}

#[cfg(any(windows, test))]
fn is_bash_or_sh(path: &std::path::Path) -> bool {
    path.file_name().is_some_and(|name| {
        ["bash.exe", "sh.exe", "bash", "sh"]
            .iter()
            .any(|shell| name.eq_ignore_ascii_case(shell))
    })
}

#[cfg(any(windows, test))]
fn bin_bash(git_dir: &std::path::Path) -> PathBuf {
    git_dir.join("bin").join("bash.exe")
}

#[cfg(any(windows, test))]
fn in_system32(path: &std::path::Path) -> bool {
    path.parent()
        .and_then(|dir| dir.file_name())
        .is_some_and(|name| name.eq_ignore_ascii_case("system32"))
}

#[cfg(windows)]
mod registry {
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;

    use windows_sys::Win32::System::Registry::{HKEY, RRF_RT_REG_SZ, RegGetValueW};

    /// The folder Git for Windows's installer recorded under `root`.
    pub fn git_install_path(root: HKEY) -> Option<PathBuf> {
        let key = wide(r"Software\GitForWindows");
        let value = wide("InstallPath");
        let get = |buf: *mut u16, bytes: &mut u32| {
            // SAFETY: both names are NUL-terminated, and `buf` holds `bytes` bytes or is null.
            unsafe {
                RegGetValueW(
                    root,
                    key.as_ptr(),
                    value.as_ptr(),
                    RRF_RT_REG_SZ,
                    std::ptr::null_mut(),
                    buf.cast(),
                    bytes,
                )
            }
        };
        let mut bytes = 0;
        if get(std::ptr::null_mut(), &mut bytes) != 0 {
            return None;
        }
        let mut buf = vec![0u16; (bytes as usize).div_ceil(2)];
        if get(buf.as_mut_ptr(), &mut bytes) != 0 {
            return None;
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        (len > 0).then(|| std::ffi::OsString::from_wide(&buf[..len]).into())
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }
}

/// Runs `command` with no stdin, capturing its output; `None` if it outlives
/// `timeout`. On Unix this is [`run_tree_within`], which also gives `None`
/// when anything else holds the output open past `timeout`. On Windows only
/// the command is killed at the timeout: a Job Object would also kill the
/// daemons these callers' programs start, such as an autostarted herdr server
/// or git's fsmonitor. Those daemons inherit the pipes, so the output is what
/// was read by `READER_GRACE` after the command exits.
#[cfg(unix)]
pub fn run_within(command: &mut Command, timeout: Duration) -> Result<Option<Output>> {
    run_tree_within(command, timeout)
}

#[cfg(windows)]
pub fn run_within(command: &mut Command, timeout: Duration) -> Result<Option<Output>> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = read_in_background(child.stdout.take());
    let stderr = read_in_background(child.stderr.take());
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait().context("wait")? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(None);
        }
        std::thread::sleep(POLL);
    };
    finished_by(Instant::now() + READER_GRACE, [&stdout, &stderr]);
    Ok(Some(output(status, stdout, stderr)))
}

/// How long the Windows [`run_within`] waits for output after the command exits.
#[cfg(windows)]
const READER_GRACE: Duration = Duration::from_millis(500);

thread_local! {
    /// Set by [`stop_commands_on`].
    static STOP: std::cell::RefCell<Option<Arc<AtomicBool>>> = const { std::cell::RefCell::new(None) };
}

/// From now on this thread's [`run_tree_within`] ends as at its timeout once
/// `stop` is set, so no command outlives a process that is told to stop.
pub fn stop_commands_on(stop: Arc<AtomicBool>) {
    STOP.with(|set| set.replace(Some(stop)));
}

fn told_to_stop() -> bool {
    STOP.with(|set| (set.borrow().as_ref()).is_some_and(|stop| stop.load(Ordering::SeqCst)))
}

/// Runs a herd command from [`posix`] with no stdin in a group of its own, a
/// process group or on Windows a Job Object, capturing its output. Returns
/// `None` if it, or anything holding its output open, outlives `timeout`.
/// Whatever is left of the group is killed either way.
pub fn run_tree_within(command: &mut Command, timeout: Duration) -> Result<Option<Output>> {
    if told_to_stop() {
        return Ok(None);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let (mut child, group) = group::spawn(command)?;
    let stdout = read_in_background(child.stdout.take());
    let stderr = read_in_background(child.stderr.take());
    let deadline = Instant::now() + timeout;
    while !group::exited(&mut child)? {
        if Instant::now() >= deadline || told_to_stop() {
            group.kill();
            let _ = child.wait();
            return Ok(None);
        }
        std::thread::sleep(POLL);
    }
    // Background children would otherwise hold the pipes open past the exit.
    group.kill();
    let status = child.wait().context("wait")?;
    if !finished_by(deadline, [&stdout, &stderr]) {
        return Ok(None);
    }
    Ok(Some(output(status, stdout, stderr)))
}

/// Waits until every reader has stopped reading or `until` passes; true if
/// they all did.
fn finished_by(until: Instant, readers: [&Reader; 2]) -> bool {
    while !readers.iter().all(|reader| reader.thread.is_finished()) {
        if Instant::now() >= until || told_to_stop() {
            return false;
        }
        std::thread::sleep(POLL);
    }
    true
}

fn output(status: std::process::ExitStatus, stdout: Reader, stderr: Reader) -> Output {
    Output {
        status,
        stdout: stdout.read_so_far(),
        stderr: stderr.read_so_far(),
    }
}

/// `value` as one single-quoted shell word.
pub fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

const POLL: Duration = Duration::from_millis(20);

/// A pipe drained on a thread of its own, whose bytes can be taken while it
/// is still being read. The thread keeps draining the pipe once the reader is
/// gone, so a process still writing to it isn't blocked, but discards the bytes.
struct Reader {
    thread: JoinHandle<()>,
    read: Arc<Mutex<Vec<u8>>>,
}

impl Reader {
    fn read_so_far(self) -> Vec<u8> {
        // Joining orders the thread's last append before the take.
        if self.thread.is_finished() {
            let _ = self.thread.join();
        }
        std::mem::take(&mut self.read.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

fn read_in_background(pipe: Option<impl Read + Send + 'static>) -> Reader {
    let read = Arc::new(Mutex::new(Vec::new()));
    let into = Arc::downgrade(&read);
    let thread = std::thread::spawn(move || {
        let Some(mut pipe) = pipe else { return };
        let mut chunk = [0; 8192];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) => return,
                Ok(n) => {
                    if let Some(read) = into.upgrade() {
                        read.lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .extend_from_slice(&chunk[..n]);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => return,
            }
        }
    });
    Reader { thread, read }
}

#[cfg(unix)]
mod group {
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command};

    use anyhow::{Context, Result};

    /// A child's process group, whose id is the child's pid.
    pub struct Group(libc::pid_t);

    pub fn spawn(command: &mut Command) -> Result<(Child, Group)> {
        let child = command.process_group(0).spawn()?;
        let group = Group(child.id() as libc::pid_t);
        Ok((child, group))
    }

    /// Whether `child` has exited, leaving it unreaped so its pid, which is
    /// also its group's id, can't be reused before the group is killed.
    pub fn exited(child: &mut Child) -> Result<bool> {
        // SAFETY: waitid writes only into `info`; WNOWAIT leaves the child to be reaped by wait.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
        if unsafe { libc::waitid(libc::P_PID, child.id(), &mut info, flags) } != 0 {
            return Err(std::io::Error::last_os_error()).context("wait");
        }
        // SAFETY: si_pid is set (or left zeroed) for every waitid result.
        Ok(unsafe { info.si_pid() } != 0)
    }

    impl Group {
        pub fn kill(&self) {
            // SAFETY: killpg only sends a signal; the group is the child's own,
            // and the unreaped child keeps its id from being reused.
            unsafe { libc::killpg(self.0, libc::SIGKILL) };
        }
    }
}

#[cfg(windows)]
mod group {
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::CommandExt;
    use std::process::{Child, Command};

    use anyhow::{Context, Result};
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_SUSPENDED, OpenThread, ResumeThread, THREAD_SUSPEND_RESUME,
    };

    struct Owned(HANDLE);

    impl Drop for Owned {
        fn drop(&mut self) {
            // SAFETY: the handle was opened by this module and is closed once.
            unsafe { CloseHandle(self.0) };
        }
    }

    /// A Job Object holding the child and everything it starts; closing it
    /// kills whatever is left.
    pub struct Group(Owned);

    /// Starts `command` suspended, so it joins the job before it can start
    /// anything that would escape it.
    pub fn spawn(command: &mut Command) -> Result<(Child, Group)> {
        let group = Group::new()?;
        let mut child = command.creation_flags(CREATE_SUSPENDED).spawn()?;
        let joined = group.adopt(&child).and_then(|()| resume(child.id()));
        if let Err(e) = joined {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
        Ok((child, group))
    }

    pub fn exited(child: &mut Child) -> Result<bool> {
        Ok(child.try_wait().context("wait")?.is_some())
    }

    impl Group {
        fn new() -> Result<Self> {
            // SAFETY: no attributes and no name; a null return is a failure.
            let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if job.is_null() {
                return Err(std::io::Error::last_os_error()).context("create a job object");
            }
            let group = Group(Owned(job));
            // SAFETY: plain data, valid all zeroes.
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // SAFETY: `limits` is the struct this information class takes, sized to match.
            let set = unsafe {
                SetInformationJobObject(
                    group.0.0,
                    JobObjectExtendedLimitInformation,
                    (&raw const limits).cast(),
                    std::mem::size_of_val(&limits) as u32,
                )
            };
            if set == 0 {
                return Err(std::io::Error::last_os_error()).context("limit a job object");
            }
            Ok(group)
        }

        fn adopt(&self, child: &Child) -> Result<()> {
            // SAFETY: both handles are open for the call.
            if unsafe { AssignProcessToJobObject(self.0.0, child.as_raw_handle()) } == 0 {
                return Err(std::io::Error::last_os_error()).context("assign to a job object");
            }
            Ok(())
        }

        pub fn kill(&self) {
            // SAFETY: the job is open; terminating an empty job does nothing.
            unsafe { TerminateJobObject(self.0.0, 1) };
        }
    }

    /// Resumes the threads of `pid`, which std started suspended; it has only its first.
    fn resume(pid: u32) -> Result<()> {
        // SAFETY: CreateToolhelp32Snapshot takes no pointers.
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error()).context("list threads");
        }
        let snapshot = Owned(snapshot);
        // SAFETY: THREADENTRY32 is plain data, valid all zeroes.
        let mut entry: THREADENTRY32 = unsafe { std::mem::zeroed() };
        entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
        let mut resumed = false;
        // SAFETY: `entry` is sized as the walk requires, and `snapshot` is open.
        let mut more = unsafe { Thread32First(snapshot.0, &mut entry) } != 0;
        while more {
            if entry.th32OwnerProcessID == pid {
                // SAFETY: OpenThread takes no pointers; a null return is a failure.
                let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
                if thread.is_null() {
                    return Err(std::io::Error::last_os_error()).context("open a thread");
                }
                let thread = Owned(thread);
                // SAFETY: the thread is open with THREAD_SUSPEND_RESUME.
                if unsafe { ResumeThread(thread.0) } == u32::MAX {
                    return Err(std::io::Error::last_os_error()).context("resume a thread");
                }
                resumed = true;
            }
            // SAFETY: as for Thread32First.
            more = unsafe { Thread32Next(snapshot.0, &mut entry) } != 0;
        }
        anyhow::ensure!(resumed, "no thread of process {pid} to resume");
        Ok(())
    }
}

#[cfg(test)]
mod lookup_tests {
    use std::path::Path;

    use super::*;

    fn file(path: &Path) -> PathBuf {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "").unwrap();
        path.to_path_buf()
    }

    fn sources(root: &Path) -> BashSources {
        BashSources {
            explicit: None,
            installs: vec![],
            path: None,
            default: root.join("default").join("bash.exe"),
        }
    }

    fn path_of(dirs: &[PathBuf]) -> Option<std::ffi::OsString> {
        Some(std::env::join_paths(dirs).unwrap())
    }

    #[test]
    fn claude_codes_setting_comes_first() {
        let root = tempfile::tempdir().unwrap();
        let explicit = file(&root.path().join("custom").join("bash.exe"));
        let install = root.path().join("hkcu");
        file(&bin_bash(&install));
        file(&root.path().join("default").join("bash.exe"));

        let found = find_git_bash(&BashSources {
            explicit: Some(explicit.clone()),
            installs: vec![install],
            ..sources(root.path())
        });

        assert_eq!(found, Ok(explicit));
    }

    #[test]
    fn the_registrys_install_paths_come_next_in_their_order() {
        let root = tempfile::tempdir().unwrap();
        let (hkcu, hklm) = (root.path().join("hkcu"), root.path().join("hklm"));
        file(&bin_bash(&hklm));

        let found = find_git_bash(&BashSources {
            installs: vec![hkcu.clone(), hklm.clone()],
            ..sources(root.path())
        });
        assert_eq!(found, Ok(bin_bash(&hklm)));

        file(&bin_bash(&hkcu));
        let found = find_git_bash(&BashSources {
            installs: vec![hkcu.clone(), hklm],
            ..sources(root.path())
        });
        assert_eq!(found, Ok(bin_bash(&hkcu)));
    }

    #[test]
    fn then_the_git_for_windows_beside_the_first_git_on_path() {
        let root = tempfile::tempdir().unwrap();
        let elsewhere = root.path().join("elsewhere");
        file(&elsewhere.join("git.exe"));
        file(&bin_bash(&root.path().join("Other")));
        for git_dir in ["cmd", "bin", "mingw64/bin"] {
            let git = root.path().join("Git");
            let dir = git.join(git_dir);
            file(&dir.join("git.exe"));
            file(&bin_bash(&git));

            let found = find_git_bash(&BashSources {
                path: path_of(&[root.path().join("empty"), dir, elsewhere.clone()]),
                ..sources(root.path())
            });

            assert_eq!(found, Ok(bin_bash(&git)), "git in {git_dir}");
            std::fs::remove_dir_all(&git).unwrap();
        }
    }

    #[test]
    fn the_default_install_is_last() {
        let root = tempfile::tempdir().unwrap();
        let git = root.path().join("Git").join("cmd");
        file(&git.join("git.exe"));
        let default = file(&root.path().join("default").join("bash.exe"));

        let found = find_git_bash(&BashSources {
            path: path_of(&[git]),
            ..sources(root.path())
        });

        assert_eq!(found, Ok(default));
    }

    #[test]
    fn wsls_bash_in_system32_and_a_bare_bash_are_never_taken() {
        let root = tempfile::tempdir().unwrap();
        let wsl = file(
            &root
                .path()
                .join("Windows")
                .join("System32")
                .join("bash.exe"),
        );
        file(&root.path().join("Windows").join("git.exe"));

        let found = find_git_bash(&BashSources {
            explicit: None,
            installs: vec![root.path().join("Windows")],
            path: path_of(&[root.path().join("Windows").join("System32")]),
            default: PathBuf::from("bash.exe"),
        });
        assert_eq!(found.map_err(|e| e.why), Err("no Git Bash found".into()));

        let found = find_git_bash(&BashSources {
            explicit: Some(wsl.clone()),
            ..sources(root.path())
        });
        assert_eq!(
            found.map_err(|e| e.why),
            Err(format!(
                "CLAUDE_CODE_GIT_BASH_PATH is {}, which is WSL's bash, not Git Bash",
                wsl.display()
            ))
        );
    }

    #[test]
    fn a_setting_that_names_no_file_fails_rather_than_falling_through_to_another_bash() {
        let root = tempfile::tempdir().unwrap();
        file(&root.path().join("default").join("bash.exe"));
        let typo = root.path().join("Gti").join("bin").join("bash.exe");

        let found = find_git_bash(&BashSources {
            explicit: Some(typo.clone()),
            ..sources(root.path())
        });

        assert_eq!(
            found.map_err(|e| e.why),
            Err(format!(
                "CLAUDE_CODE_GIT_BASH_PATH is {}, which is not a file",
                typo.display()
            ))
        );
        let relative = find_git_bash(&BashSources {
            explicit: Some(PathBuf::from("bash.exe")),
            ..sources(root.path())
        });
        assert_eq!(
            relative.map_err(|e| e.why),
            Err("CLAUDE_CODE_GIT_BASH_PATH is bash.exe, which is not an absolute path".into())
        );
    }

    #[test]
    fn a_setting_naming_a_file_other_than_bash_or_sh_fails() {
        let root = tempfile::tempdir().unwrap();
        file(&root.path().join("default").join("bash.exe"));
        let git = root.path().join("Git");
        for name in ["git-bash.exe", "cmd/git.exe", "git-bash"] {
            let other = file(&git.join(name));

            let found = find_git_bash(&BashSources {
                explicit: Some(other.clone()),
                ..sources(root.path())
            });

            assert_eq!(
                found,
                Err(NoGitBash {
                    why: format!(
                        "CLAUDE_CODE_GIT_BASH_PATH is {}, which is not bash.exe, sh.exe, bash or sh",
                        other.display()
                    ),
                    remedy: FIX_SETTING,
                })
            );
        }
    }

    #[test]
    fn a_setting_may_name_any_shell_claude_code_accepts() {
        let root = tempfile::tempdir().unwrap();
        let git = root.path().join("Git");
        for name in [
            "usr/bin/sh.exe",
            "bin/BASH.EXE",
            "usr/bin/Sh.Exe",
            "usr/bin/bash",
            "usr/bin/sh",
            "extensionless/BASH",
            "extensionless/Sh",
        ] {
            let shell = file(&git.join(name));
            std::fs::write(&shell, "MZ").unwrap();

            let found = find_git_bash(&BashSources {
                explicit: Some(shell.clone()),
                ..sources(root.path())
            });

            assert_eq!(found, Ok(shell));
        }
    }

    #[test]
    fn a_setting_without_exe_naming_a_file_windows_cannot_run_fails() {
        let root = tempfile::tempdir().unwrap();
        for (name, content) in [("bash", "#!/bin/sh\n"), ("sh", ""), ("BASH", "M")] {
            let shell = file(&root.path().join(name));
            std::fs::write(&shell, content).unwrap();

            let found = find_git_bash(&BashSources {
                explicit: Some(shell.clone()),
                ..sources(root.path())
            });

            assert_eq!(
                found,
                Err(NoGitBash {
                    why: format!(
                        "CLAUDE_CODE_GIT_BASH_PATH is {}, which is not a program Windows can run",
                        shell.display()
                    ),
                    remedy: FIX_SETTING,
                })
            );
            std::fs::remove_file(&shell).unwrap();
        }
    }

    #[test]
    fn a_setting_without_exe_is_usable_when_the_exe_beside_it_runs_instead() {
        let root = tempfile::tempdir().unwrap();
        let shell = file(&root.path().join("bash"));
        let exe = file(&root.path().join("bash.exe"));

        let found = find_git_bash(&BashSources {
            explicit: Some(shell.clone()),
            ..sources(root.path())
        });

        assert_eq!(found, Ok(shell.clone()));
        assert_eq!(run_instead_of(&shell), Some(exe.clone()));
        assert_eq!(run_instead_of(&exe), None);
        std::fs::remove_file(&exe).unwrap();
        assert_eq!(run_instead_of(&shell), None);
    }

    /// Pins what Windows and std do, which [`run_instead_of`] and
    /// [`unusable`] predict.
    #[cfg(windows)]
    #[test]
    fn windows_runs_an_extensionless_program_unless_an_exe_is_beside_it() {
        let root = tempfile::tempdir().unwrap();
        let shell = root.path().join("bash");
        let runs = || {
            Command::new(&shell)
                .output()
                .is_ok_and(|o| o.status.success())
        };
        let usable = || {
            find_git_bash(&BashSources {
                explicit: Some(shell.clone()),
                ..sources(root.path())
            })
            .is_ok()
        };

        std::fs::write(&shell, "#!/bin/sh\n").unwrap();
        assert!(!runs());
        assert!(!usable());

        let system = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
        std::fs::copy(system.join("hostname.exe"), &shell).unwrap();
        assert!(runs());
        assert!(usable());
        assert_eq!(run_instead_of(&shell), None);

        let exe = root.path().join("bash.exe");
        std::fs::write(&exe, "not a program").unwrap();
        assert!(!runs(), "the named file ran, not the .exe beside it");
        assert_eq!(run_instead_of(&shell), Some(exe));
    }

    #[test]
    fn an_unusable_setting_says_to_correct_or_unset_it_and_no_setting_says_to_install_git() {
        let root = tempfile::tempdir().unwrap();
        let typo = root.path().join("Gti").join("bin").join("bash.exe");

        let set = find_git_bash(&BashSources {
            explicit: Some(typo.clone()),
            ..sources(root.path())
        })
        .unwrap_err();
        let unset = find_git_bash(&sources(root.path())).unwrap_err();

        assert_eq!(
            set.to_string(),
            format!(
                "CLAUDE_CODE_GIT_BASH_PATH is {}, which is not a file: herd commands run \
                 through Git for Windows's bash.exe; correct CLAUDE_CODE_GIT_BASH_PATH to \
                 Git for Windows's bin\\bash.exe, or unset it so loopherd finds Git Bash \
                 itself, where it is set: in loopherd's own environment, or in Claude Code's \
                 settings.json \"env\" when Claude Code started loopherd",
                typo.display()
            )
        );
        assert_eq!(
            unset.to_string(),
            "no Git Bash found: herd commands run through Git for Windows's bash.exe; \
             install Git for Windows (https://gitforwindows.org), or set \
             CLAUDE_CODE_GIT_BASH_PATH to its bin\\bash.exe in loopherd's own \
             environment: Claude Code's settings.json \"env\" reaches only what Claude \
             Code starts"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_path_a_posix_shell_takes_is_unchanged_on_unix_even_when_not_utf8() {
        use std::os::unix::ffi::OsStrExt;
        let path = Path::new(std::ffi::OsStr::from_bytes(b"/tmp/t\xff/log"));

        assert_eq!(posix_path(path), path.as_os_str());
    }

    #[test]
    fn a_path_a_posix_shell_takes_has_forward_slashes_on_windows() {
        let expected = if cfg!(windows) {
            "C:/dir/log"
        } else {
            r"C:\dir\log"
        };
        assert_eq!(posix_path(Path::new(r"C:\dir\log")), expected);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn posix_sh(script: &str, timeout: Duration) -> Option<Output> {
        run_tree_within(&mut posix(script).unwrap(), timeout).unwrap()
    }

    #[test]
    fn captures_the_status_and_output_of_a_command_that_finishes() {
        let out = posix_sh("echo out; echo err >&2; exit 3", Duration::from_secs(10)).unwrap();
        assert_eq!(out.status.code(), Some(3));
        assert_eq!(out.stdout, b"out\n");
        assert_eq!(out.stderr, b"err\n");
    }

    #[test]
    fn a_snippets_backslashes_and_quotes_reach_the_shell_as_written() {
        let snippet = r#"printf '%s\n' 'a\\b' 'x\"y' 'c\d' "q" 'e\'"#;

        let out = posix_sh(snippet, Duration::from_secs(10)).unwrap();

        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "a\\\\b\nx\\\"y\nc\\d\nq\ne\\\n"
        );
    }

    #[test]
    fn a_snippet_reaches_the_shell_as_written_whatever_msys_the_user_sets() {
        let snippet = r#"printf '%s\n' 'a b' c\d 'x\\y' "q\"""#;

        for msys in [None, Some("noglob"), Some("winsymlinks:nativestrict")] {
            let mut shell = posix_under(snippet, msys.map(Into::into)).unwrap();
            let out = run_tree_within(&mut shell, Duration::from_secs(10))
                .unwrap()
                .unwrap();

            assert!(out.status.success(), "MSYS={msys:?}: {out:?}");
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                "a b\ncd\nx\\\\y\nq\"\n",
                "MSYS={msys:?}"
            );
        }
    }

    #[test]
    fn a_child_left_running_after_the_command_exits_is_killed_and_does_not_hold_the_output() {
        let started = Instant::now();

        let out = posix_sh("echo out; sleep 30 & exit 1", Duration::from_secs(20)).unwrap();

        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(out.status.code(), Some(1));
        assert_eq!(out.stdout, b"out\n");
    }

    #[cfg(unix)]
    #[test]
    fn a_herd_command_redirects_to_a_log_whose_path_is_not_utf8() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join(std::ffi::OsStr::from_bytes(b"t\xff"));
        std::fs::create_dir(&folder).unwrap();
        let log = folder.join("log");
        let mut sh = posix("exec >\"$LOG\" 2>&1\necho out").unwrap();
        sh.env("LOG", posix_path(&log));

        let out = run_tree_within(&mut sh, Duration::from_secs(10))
            .unwrap()
            .unwrap();

        assert!(out.status.success(), "{out:?}");
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "out\n");
    }

    #[test]
    fn run_within_captures_a_command_and_gives_up_on_one_that_hangs() {
        let ran = run_within(
            &mut posix("echo out; exit 3").unwrap(),
            Duration::from_secs(10),
        )
        .unwrap()
        .unwrap();
        assert_eq!(ran.status.code(), Some(3));
        assert_eq!(ran.stdout, b"out\n");

        let started = Instant::now();
        let hung = run_within(&mut posix("sleep 30").unwrap(), Duration::from_secs(1)).unwrap();
        assert!(hung.is_none());
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[cfg(windows)]
    #[test]
    fn run_within_returns_soon_after_the_command_exits_when_a_process_it_started_holds_the_pipes() {
        let mut command = Command::new("cmd");
        command.args(["/c", "echo hi & start /b ping -n 6 127.0.0.1 >nul"]);
        let started = Instant::now();

        let out = run_within(&mut command, Duration::from_secs(10))
            .unwrap()
            .unwrap();

        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
        assert!(out.status.success(), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("hi"),
            "{out:?}"
        );
    }

    fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting until {what}");
            std::thread::sleep(POLL);
        }
    }

    fn assert_late_writes_are_drained_but_not_kept(abandon: impl FnOnce(Reader)) {
        use std::io::Write;
        let (pipe, mut lingering) = std::io::pipe().unwrap();
        let reader = read_in_background(Some(pipe));
        lingering.write_all(b"early").unwrap();
        wait_until("the early write is read", || {
            *reader.read.lock().unwrap() == b"early"
        });
        let buffer = Arc::downgrade(&reader.read);

        abandon(reader);
        let more_than_a_pipe_holds = vec![b'x'; 1 << 20];
        lingering.write_all(&more_than_a_pipe_holds).unwrap();

        wait_until("the buffer is freed while the pipe is open", || {
            buffer.strong_count() == 0
        });
        drop(lingering);
    }

    #[test]
    fn what_is_written_after_the_output_is_taken_is_drained_but_not_kept() {
        assert_late_writes_are_drained_but_not_kept(|reader| {
            assert_eq!(reader.read_so_far(), b"early");
        });
    }

    #[test]
    fn what_is_written_after_a_reader_is_dropped_untaken_is_drained_but_not_kept() {
        assert_late_writes_are_drained_but_not_kept(drop);
    }

    /// A pid the test process can check, which on Windows is the Windows pid
    /// behind the MSYS one `$!` gives.
    const LAST_BACKGROUND_PID: &str = if cfg!(windows) {
        "$(cat /proc/$!/winpid)"
    } else {
        "$!"
    };

    fn running(pid: u32) -> bool {
        use crate::process::Procs;
        crate::process::ProcFs.start(pid).is_some()
    }

    #[test]
    fn a_hung_command_and_the_shells_grandchild_are_killed_at_the_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = posix_path(&dir.path().join("pid"));
        let pid_file = pid_file.to_str().unwrap();
        // The subshell's sleep is a grandchild of the shell.
        let script = format!(
            "(sleep 30 & echo {LAST_BACKGROUND_PID} > {}; wait) & wait",
            quote(pid_file)
        );
        let started = Instant::now();

        // Long enough that the shell has written the pid file even on a loaded machine.
        assert!(posix_sh(&script, Duration::from_secs(5)).is_none());

        assert!(started.elapsed() < Duration::from_secs(15));
        let pid: u32 = std::fs::read_to_string(dir.path().join("pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // An orphan is reaped by init a moment after it dies.
        let gone_by = Instant::now() + Duration::from_secs(5);
        while running(pid) {
            assert!(Instant::now() < gone_by, "sleep {pid} outlived the timeout");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
