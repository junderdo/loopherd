//! Claude processes, read from `/proc`, `proc_pidinfo` and `sysctl` on
//! macOS, or process handles on Windows. A hook's nearest Claude ancestor is
//! the Claude that fired it; the ledger remembers which one is the member's.

#[cfg(any(windows, test))]
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
#[cfg(any(windows, test))]
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::ledger::{AgentRecord, Ledger, Process};

pub trait Procs {
    fn exe(&self, pid: u32) -> Option<PathBuf>;
    fn parent(&self, pid: u32) -> Option<u32>;
    /// When `pid` started: clock ticks since boot on Linux, microseconds since
    /// the epoch on macOS, 100ns ticks since 1601 on Windows, so only
    /// comparable with another start on this machine. `None` once it has ended.
    fn start(&self, pid: u32) -> Option<u64>;
    fn cmdline(&self, pid: u32) -> Option<Vec<String>>;
    /// `path` as `pid` would open it: relative to its cwd, symlinks followed.
    fn resolve(&self, pid: u32, path: &str) -> Option<PathBuf>;
}

pub struct ProcFs;

impl Procs for ProcFs {
    fn exe(&self, pid: u32) -> Option<PathBuf> {
        os::exe(pid)
    }

    fn parent(&self, pid: u32) -> Option<u32> {
        os::parent(pid)
    }

    fn start(&self, pid: u32) -> Option<u64> {
        os::start(pid)
    }

    fn cmdline(&self, pid: u32) -> Option<Vec<String>> {
        os::cmdline(pid)
    }

    fn resolve(&self, pid: u32, path: &str) -> Option<PathBuf> {
        std::fs::canonicalize(os::cwd(pid)?.join(path)).ok()
    }
}

/// Win32 process handles. An exited process still opens, and still reports
/// its times, while any handle to it is open, so each lookup first waits on
/// the handle and reads nothing from a process that has ended.
#[cfg(windows)]
mod os {
    use std::ffi::{OsString, c_void};
    use std::os::windows::ffi::OsStringExt;
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, PoisonError};
    use std::time::Instant;

    use windows_sys::Wdk::System::SystemInformation::{
        NtQuerySystemInformation, SystemProcessInformation,
    };
    use windows_sys::Wdk::System::Threading::{
        NtQueryInformationProcess, ProcessBasicInformation, ProcessCommandLineInformation,
    };
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, FILETIME, HANDLE, INVALID_HANDLE_VALUE, LocalFree,
        NTSTATUS, UNICODE_STRING, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::Storage::FileSystem::QueryDosDeviceW;
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    use windows_sys::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, IsWow64Process, OpenProcess, PROCESS_ACCESS_RIGHTS,
        PROCESS_BASIC_INFORMATION, PROCESS_NAME_WIN32, PROCESS_QUERY_INFORMATION,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, PROCESS_VM_READ,
        QueryFullProcessImageNameW, TerminateProcess, WaitForSingleObject,
    };
    use windows_sys::Win32::System::WindowsProgramming::SYSTEM_PROCESS_INFORMATION;
    use windows_sys::Win32::UI::Shell::CommandLineToArgvW;

    use super::{Unqueried, WorkingIn};

    struct Handle(HANDLE);

    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: the handle was opened by this module and is closed once.
            unsafe { CloseHandle(self.0) };
        }
    }

    /// `pid`'s process while it runs, with `access` besides querying and waiting.
    fn running(pid: u32, access: PROCESS_ACCESS_RIGHTS) -> Option<Handle> {
        open(pid, access).ok().flatten()
    }

    /// `pid`'s process, `None` once it has ended, or why it can't be opened.
    fn open(pid: u32, access: PROCESS_ACCESS_RIGHTS) -> std::io::Result<Option<Handle>> {
        let rights = access | PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE;
        // SAFETY: OpenProcess takes no pointers; a null return is a failure.
        let handle = unsafe { OpenProcess(rights, 0, pid) };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let handle = Handle(handle);
        // SAFETY: a zero wait on a handle this function holds open.
        let runs = unsafe { WaitForSingleObject(handle.0, 0) } == WAIT_TIMEOUT;
        Ok(runs.then_some(handle))
    }

    pub fn exe(pid: u32) -> Option<PathBuf> {
        let handle = running(pid, 0)?;
        let mut buf = vec![0u16; 32 * 1024];
        let mut len = buf.len() as u32;
        // SAFETY: `buf` holds `len` UTF-16 units, and the call writes back how many it used.
        let ok = unsafe {
            QueryFullProcessImageNameW(handle.0, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len)
        };
        (ok != 0).then(|| OsString::from_wide(&buf[..len as usize]).into())
    }

    /// `pid`'s parent, unless the parent's pid was reused by a process
    /// started after `pid`, as Windows doesn't keep a dead parent's pid.
    pub fn parent(pid: u32) -> Option<u32> {
        let parent = listed_parent(pid)?;
        (start(parent)? <= start(pid)?).then_some(parent)
    }

    fn listed_parent(pid: u32) -> Option<u32> {
        listed()
            .into_iter()
            .find(|&(listed, _)| listed == pid)
            .map(|(_, parent)| parent)
    }

    /// Every process running now, with the parent it was started by.
    pub fn listed() -> Vec<(u32, u32)> {
        snapshot()
            .into_iter()
            .flatten()
            .map(|listed| (listed.pid, listed.parent))
            .collect()
    }

    struct Listed {
        pid: u32,
        parent: u32,
        image: String,
    }

    /// Every process running now, with its parent and image name; `None` where
    /// Windows couldn't list them, which is never an empty list.
    fn snapshot() -> Option<Vec<Listed>> {
        // SAFETY: CreateToolhelp32Snapshot takes no pointers.
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if snapshot == INVALID_HANDLE_VALUE {
            return None;
        }
        let snapshot = Handle(snapshot);
        // SAFETY: PROCESSENTRY32W is plain data, valid all zeroes.
        let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut listed = vec![];
        // SAFETY: `entry` is sized as the walk requires, and `snapshot` is open.
        let mut more = unsafe { Process32FirstW(snapshot.0, &mut entry) } != 0;
        while more {
            let name = &entry.szExeFile;
            let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
            let image = String::from_utf16_lossy(&name[..len]);
            listed.push(Listed {
                pid: entry.th32ProcessID,
                parent: entry.th32ParentProcessID,
                image,
            });
            // SAFETY: as for Process32FirstW.
            more = unsafe { Process32NextW(snapshot.0, &mut entry) } != 0;
        }
        // This process at least is running, so an empty walk is a failed one.
        (!listed.is_empty()).then_some(listed)
    }

    /// Whether `pid` runs; one this process may not open runs too while it holds
    /// handles, as EPERM says on Unix, though a pid another user reused still counts.
    /// Where its handles can't be read it counts too, as a caller may stop on a false "ended",
    /// but only until they have kept failing to be read for [`super::UNQUERIED_BOUND`].
    pub fn alive(pid: u32) -> bool {
        static UNQUERIED: Mutex<Unqueried> = Mutex::new(Unqueried::new());
        alive_by(pid, query_processes, &UNQUERIED, Instant::now())
    }

    /// `alive` at `now`, listing processes with `query` where `pid` refuses access,
    /// and keeping in `unqueried` the pids whose listing fails.
    pub(super) fn alive_by(
        pid: u32,
        query: impl FnMut(&mut [u64], &mut u32) -> NTSTATUS,
        unqueried: &Mutex<Unqueried>,
        now: Instant,
    ) -> bool {
        let answered = match open(pid, 0) {
            Ok(handle) => Some(handle.is_some()),
            Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) => {
                open_handles(pid, query).map(|handles| handles > 0)
            }
            Err(_) => Some(false),
        };
        let mut unqueried = unqueried.lock().unwrap_or_else(PoisonError::into_inner);
        match answered {
            Some(alive) => {
                unqueried.answered(pid);
                alive
            }
            None => unqueried.failed(pid, now),
        }
    }

    /// Fills `buf` with a `SYSTEM_PROCESS_INFORMATION` chain, and `needed` with its size in bytes.
    fn query_processes(buf: &mut [u64], needed: &mut u32) -> NTSTATUS {
        // SAFETY: `buf` holds the bytes the call is told it may fill.
        unsafe {
            NtQuerySystemInformation(
                SystemProcessInformation,
                buf.as_mut_ptr().cast(),
                size_of_val(buf) as u32,
                needed,
            )
        }
    }

    /// How many handles `pid` holds, read without opening it: 0 once it is no
    /// longer listed, `None` where the listing fails. An exiting process
    /// closes them all before its exit is signalled, but stays listed with its
    /// last thread for a while after, so a thread count can't say it has ended.
    fn open_handles(
        pid: u32,
        mut query: impl FnMut(&mut [u64], &mut u32) -> NTSTATUS,
    ) -> Option<u32> {
        // u64s, so each entry in the buffer is aligned.
        let mut buf = vec![0u64; 64 * 1024];
        loop {
            let size = (buf.len() * 8) as u32;
            let mut needed = 0;
            let status = query(&mut buf, &mut needed);
            if status < 0 && needed > size {
                // Twice what was needed, as processes may start before the next call.
                buf.resize((needed as usize).div_ceil(8) * 2, 0);
                continue;
            }
            if status < 0 {
                return None;
            }
            break;
        }
        let mut entry = buf.as_ptr().cast::<SYSTEM_PROCESS_INFORMATION>();
        loop {
            // SAFETY: the call wrote a chain of entries, each inside `buf`.
            let listed = unsafe { &*entry };
            if listed.UniqueProcessId as usize == pid as usize {
                return Some(listed.HandleCount);
            }
            if listed.NextEntryOffset == 0 {
                return Some(0);
            }
            // SAFETY: a nonzero offset leads to the next entry in the chain.
            entry = unsafe { entry.byte_add(listed.NextEntryOffset as usize) };
        }
    }

    /// When `pid` started, in 100ns ticks since 1601.
    pub fn start(pid: u32) -> Option<u64> {
        let handle = running(pid, 0)?;
        let zero = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
        // SAFETY: four FILETIMEs for the call to fill, and an open handle.
        let ok =
            unsafe { GetProcessTimes(handle.0, &mut created, &mut exited, &mut kernel, &mut user) };
        (ok != 0)
            .then(|| u64::from(created.dwHighDateTime) << 32 | u64::from(created.dwLowDateTime))
    }

    /// Now, as the coarse system clock that stamps a process's start reads it.
    pub fn now() -> u64 {
        let mut now = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        // SAFETY: GetSystemTimeAsFileTime only writes the FILETIME it is given.
        unsafe { GetSystemTimeAsFileTime(&mut now) };
        u64::from(now.dwHighDateTime) << 32 | u64::from(now.dwLowDateTime)
    }

    /// `pid`'s argv, split from its command line by `CommandLineToArgvW`.
    pub fn cmdline(pid: u32) -> Option<Vec<String>> {
        let line = command_line(pid)?;
        // CommandLineToArgvW reads an empty line as this process's own exe.
        if line.is_empty() {
            return Some(vec![]);
        }
        let line: Vec<u16> = line.into_iter().chain([0]).collect();
        let mut argc = 0;
        // SAFETY: `line` is NUL-terminated; the returned block is freed below.
        let argv = unsafe { CommandLineToArgvW(line.as_ptr(), &mut argc) };
        if argv.is_null() {
            return None;
        }
        // SAFETY: CommandLineToArgvW returned `argc` NUL-terminated strings.
        let args = unsafe { std::slice::from_raw_parts(argv, argc as usize) }
            .iter()
            .map(|&arg| {
                // SAFETY: each `arg` is NUL-terminated, inside the block.
                let arg = unsafe {
                    let len = (0..).take_while(|&i| *arg.add(i) != 0).count();
                    std::slice::from_raw_parts(arg, len)
                };
                String::from_utf16_lossy(arg)
            })
            .collect();
        // SAFETY: the block came from CommandLineToArgvW and is freed once.
        unsafe { LocalFree(argv.cast()) };
        Some(args)
    }

    /// `pid`'s command line, as the kernel copies it out of the process's
    /// memory; querying needs no more access than its start does.
    fn command_line(pid: u32) -> Option<Vec<u16>> {
        let handle = running(pid, 0)?;
        // u64s, so the UNICODE_STRING heading the buffer is aligned.
        let mut buf = vec![0u64; 512];
        loop {
            let size = (buf.len() * 8) as u32;
            let mut needed = 0;
            // SAFETY: `buf` holds `size` bytes for the call to fill.
            let status = unsafe {
                NtQueryInformationProcess(
                    handle.0,
                    ProcessCommandLineInformation,
                    buf.as_mut_ptr().cast(),
                    size,
                    &mut needed,
                )
            };
            if status < 0 && needed > size {
                buf.resize((needed as usize).div_ceil(8), 0);
                continue;
            }
            if status < 0 {
                return None;
            }
            // SAFETY: on success the buffer starts with a UNICODE_STRING
            // whose characters lie further on in the same buffer.
            let line = unsafe { &*buf.as_ptr().cast::<UNICODE_STRING>() };
            if line.Length == 0 {
                return Some(vec![]);
            }
            // SAFETY: as above; a non-empty line has a non-null Buffer.
            let chars =
                unsafe { std::slice::from_raw_parts(line.Buffer, usize::from(line.Length) / 2) };
            return Some(chars.to_vec());
        }
    }

    /// Where a 64-bit process's parameters, and its cwd's `UNICODE_STRING`
    /// in them, sit: undocumented, but unchanged since Windows XP x64.
    #[cfg(target_pointer_width = "64")]
    pub(super) const PEB_PROCESS_PARAMETERS: usize = 0x20;
    #[cfg(target_pointer_width = "64")]
    const PARAMETERS_CURRENT_DIRECTORY: usize = 0x38;

    /// `pid`'s cwd, read from its memory; `None` where it can't be opened to
    /// read, or is a 32-bit process, whose 64-bit copy of its cwd goes stale.
    #[cfg(target_pointer_width = "64")]
    pub fn cwd(pid: u32) -> Option<PathBuf> {
        let handle = running(pid, PROCESS_QUERY_INFORMATION | PROCESS_VM_READ)?;
        let mut wow64 = 0;
        // SAFETY: an open handle and a BOOL for the call to fill.
        if unsafe { IsWow64Process(handle.0, &mut wow64) } == 0 || wow64 != 0 {
            return None;
        }
        // SAFETY: PROCESS_BASIC_INFORMATION is plain data, valid all zeroes.
        let mut basic: PROCESS_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `basic` is the size the call is told it is.
        let status = unsafe {
            NtQueryInformationProcess(
                handle.0,
                ProcessBasicInformation,
                (&raw mut basic).cast(),
                std::mem::size_of::<PROCESS_BASIC_INFORMATION>() as u32,
                std::ptr::null_mut(),
            )
        };
        if status < 0 {
            return None;
        }
        let parameters = read_word(
            &handle,
            basic.PebBaseAddress as usize + PEB_PROCESS_PARAMETERS,
        )?;
        let dir = parameters + PARAMETERS_CURRENT_DIRECTORY;
        // The string's byte length is its first u16, the low bits of the word.
        let units = (read_word(&handle, dir)? & 0xffff) / 2;
        let buffer = read_word(&handle, dir + 8)?;
        let mut wide = vec![0u16; units];
        let size = std::mem::size_of_val(wide.as_slice());
        let mut done = 0;
        // SAFETY: `wide` holds the `size` bytes asked for.
        let ok = unsafe {
            ReadProcessMemory(
                handle.0,
                buffer as *const c_void,
                wide.as_mut_ptr().cast(),
                size,
                &mut done,
            )
        };
        (ok != 0 && done == size).then(|| OsString::from_wide(&wide).into())
    }

    #[cfg(not(target_pointer_width = "64"))]
    pub fn cwd(_: u32) -> Option<PathBuf> {
        None
    }

    /// The pointer-sized word at `address` in the process `handle` opened for reading.
    #[cfg(target_pointer_width = "64")]
    fn read_word(handle: &Handle, address: usize) -> Option<usize> {
        let mut word = 0usize;
        let mut done = 0;
        // SAFETY: `word` holds the bytes asked for.
        let ok = unsafe {
            ReadProcessMemory(
                handle.0,
                address as *const c_void,
                (&raw mut word).cast(),
                std::mem::size_of::<usize>(),
                &mut done,
            )
        };
        (ok != 0 && done == std::mem::size_of::<usize>()).then_some(word)
    }

    /// Only this session's processes are asked: services run in session 0,
    /// and asking them, lsass among them, to be read is what EDR flags.
    pub fn working_in(dir: &Path) -> WorkingIn {
        let given = dir;
        let dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        let roots = super::CloneRoots::of(given, &dir, drive_target);
        let mine = session(std::process::id());
        let listed = snapshot().map(|listed| listed.into_iter().map(|l| (l.pid, l.image)));
        super::working_among(listed, mine, session, |pid| {
            Some(within(&cwd(pid)?, &dir, &roots))
        })
    }

    /// The device `letter` stands for in this logon session, read from
    /// Windows' own table, so a disconnected drive answers at once.
    fn drive_target(letter: u8) -> Option<String> {
        let drive = [u16::from(letter), u16::from(b':'), 0];
        let mut target = [0u16; 1024];
        // SAFETY: `drive` is NUL-terminated and `target` is as long as the call is told.
        let len =
            unsafe { QueryDosDeviceW(drive.as_ptr(), target.as_mut_ptr(), target.len() as u32) };
        let filled = &target[..len as usize];
        let first = filled.split(|unit| *unit == 0).next()?;
        (!first.is_empty()).then(|| String::from_utf16_lossy(first))
    }

    fn session(pid: u32) -> Option<u32> {
        let mut session = 0;
        // SAFETY: a u32 for the call to fill.
        (unsafe { ProcessIdToSessionId(pid, &mut session) } != 0).then_some(session)
    }

    /// Whether `cwd` is `dir` or under it, both as their final paths, since
    /// a cwd keeps the spelling it was set with: short names, any case.
    fn within(cwd: &Path, dir: &Path, roots: &super::CloneRoots) -> bool {
        roots.may_hold(cwd) && std::fs::canonicalize(cwd).is_ok_and(|cwd| cwd.starts_with(dir))
    }

    /// Ends `pid` at once: Windows has no signal to ask it to stop.
    pub fn terminate(pid: u32) -> std::io::Result<()> {
        let handle = open(pid, PROCESS_TERMINATE)?.ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("no process {pid} runs"),
            )
        })?;
        // SAFETY: TerminateProcess on a handle opened with PROCESS_TERMINATE.
        if unsafe { TerminateProcess(handle.0, 1) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
mod os {
    use std::path::PathBuf;

    pub fn exe(pid: u32) -> Option<PathBuf> {
        std::fs::read_link(format!("/proc/{pid}/exe")).ok()
    }

    pub fn parent(pid: u32) -> Option<u32> {
        stat_field(pid, 1)?.parse().ok()
    }

    pub fn start(pid: u32) -> Option<u64> {
        stat_field(pid, 19)?.parse().ok()
    }

    pub fn cmdline(pid: u32) -> Option<Vec<String>> {
        let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
        let args = raw.split_inclusive(|b| *b == 0);
        Some(
            args.map(|a| a.strip_suffix(&[0]).unwrap_or(a))
                .map(|a| String::from_utf8_lossy(a).into_owned())
                .collect(),
        )
    }

    pub fn cwd(pid: u32) -> Option<PathBuf> {
        Some(PathBuf::from(format!("/proc/{pid}/cwd")))
    }

    /// Field `index` of `/proc/<pid>/stat` counted from the state (0); the command name
    /// before it may hold spaces and parentheses.
    fn stat_field(pid: u32, index: usize) -> Option<String> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let after_comm = &stat[stat.rfind(')')? + 1..];
        after_comm.split_whitespace().nth(index).map(str::to_string)
    }
}

#[cfg(target_os = "macos")]
mod os {
    use std::ffi::{OsStr, c_int, c_void};
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;

    pub fn exe(pid: u32) -> Option<PathBuf> {
        let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        let len = unsafe {
            libc::proc_pidpath(
                pid as c_int,
                buf.as_mut_ptr().cast::<c_void>(),
                buf.len() as u32,
            )
        };
        let len = usize::try_from(len).ok().filter(|n| *n > 0)?;
        Some(OsStr::from_bytes(&buf[..len]).into())
    }

    pub fn parent(pid: u32) -> Option<u32> {
        bsd_info(pid).map(|info| info.pbi_ppid)
    }

    pub fn start(pid: u32) -> Option<u64> {
        bsd_info(pid).map(|info| info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
    }

    pub fn cmdline(pid: u32) -> Option<Vec<String>> {
        let mut max: c_int = 0;
        let mut len = std::mem::size_of::<c_int>();
        sysctl(
            &mut [libc::CTL_KERN, libc::KERN_ARGMAX],
            (&raw mut max).cast(),
            &mut len,
        )?;
        let mut buf = vec![0u8; usize::try_from(max).ok()?];
        let mut len = buf.len();
        sysctl(
            &mut [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as c_int],
            buf.as_mut_ptr().cast(),
            &mut len,
        )?;
        super::parse_procargs2(&buf[..len])
    }

    pub fn cwd(pid: u32) -> Option<PathBuf> {
        let info: libc::proc_vnodepathinfo = pid_info(pid)?;
        let path = info.pvi_cdir.vip_path.as_flattened();
        // SAFETY: c_char and u8 have the same size and alignment.
        let path: &[u8] = unsafe { &*(std::ptr::from_ref(path) as *const [u8]) };
        let end = path.iter().position(|b| *b == 0)?;
        (end > 0).then(|| OsStr::from_bytes(&path[..end]).into())
    }

    fn bsd_info(pid: u32) -> Option<libc::proc_bsdinfo> {
        pid_info(pid)
    }

    /// A plain C struct that `proc_pidinfo` fills for `FLAVOR`, valid when all zero.
    trait PidInfo {
        const FLAVOR: c_int;
    }

    impl PidInfo for libc::proc_bsdinfo {
        const FLAVOR: c_int = libc::PROC_PIDTBSDINFO;
    }

    impl PidInfo for libc::proc_vnodepathinfo {
        const FLAVOR: c_int = libc::PROC_PIDVNODEPATHINFO;
    }

    fn pid_info<T: PidInfo>(pid: u32) -> Option<T> {
        // SAFETY: every `PidInfo` is a C struct of integers and arrays.
        let mut info: T = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<T>() as c_int;
        let read = unsafe {
            libc::proc_pidinfo(
                pid as c_int,
                T::FLAVOR,
                0,
                (&raw mut info).cast::<c_void>(),
                size,
            )
        };
        (read == size).then_some(info)
    }

    fn sysctl(mib: &mut [c_int], out: *mut c_void, len: &mut usize) -> Option<()> {
        let status = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as u32,
                out,
                len,
                std::ptr::null_mut(),
                0,
            )
        };
        (status == 0).then_some(())
    }
}

/// argv from a `KERN_PROCARGS2` buffer: `argc` as a native `int`, the exec
/// path, NUL padding, then `argc` NUL-terminated arguments and the environment.
/// XNU's `exec_extract_strings` pads a 64-bit process's path, with its NUL, to
/// a multiple of 8 bytes, so a NUL past that is an empty argument.
#[cfg(any(target_os = "macos", test))]
fn parse_procargs2(buf: &[u8]) -> Option<Vec<String>> {
    let (argc, rest) = buf.split_first_chunk::<4>()?;
    let argc = usize::try_from(i32::from_ne_bytes(*argc)).ok()?;
    let exec_len = rest.iter().position(|b| *b == 0)?;
    let args = rest.get((exec_len + 1).next_multiple_of(8)..)?;
    let args: Vec<String> = args
        .split_inclusive(|b| *b == 0)
        .map_while(|a| a.strip_suffix(&[0]))
        .take(argc)
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect();
    (args.len() == argc).then_some(args)
}

/// The Claude that fired this hook, by [`claude_pid`].
pub fn claude_pid_from_env(procs: &dyn Procs) -> Option<u32> {
    claude_pid(
        procs,
        std::env::var("CLAUDE_PID").ok().as_deref(),
        std::process::id(),
    )
}

/// The Claude that fired the hook `me`: its nearest ancestor that is a Claude,
/// or is the process `env` (`$CLAUDE_PID`) names, up to 64 steps (D398, D401).
/// `None` when the walk ends first (init, a vanished or unreadable process).
pub fn claude_pid(procs: &dyn Procs, env: Option<&str>, me: u32) -> Option<u32> {
    let named = env.and_then(|e| e.parse::<u32>().ok());
    let mut at = procs.parent(me);
    for _ in 0..64 {
        let current = at.filter(|p| *p > 1)?;
        if named == Some(current) || is_claude(procs, current, &procs.exe(current)?) {
            return Some(current);
        }
        at = procs.parent(current);
    }
    None
}

/// `pid` is a parent of `me`, or a parent of one, up to 64 steps.
pub fn is_ancestor(procs: &dyn Procs, pid: u32, me: u32) -> bool {
    let mut at = procs.parent(me);
    for _ in 0..64 {
        let Some(current) = at.filter(|p| *p > 1) else {
            return false;
        };
        if current == pid {
            return true;
        }
        at = procs.parent(current);
    }
    false
}

/// `me` and each of its ancestors, nearest first, up to 64 steps.
pub fn lineage(procs: &dyn Procs, me: u32) -> Vec<Process> {
    let mut lineage = vec![];
    let mut at = Some(me);
    while let Some(pid) = at.filter(|p| *p > 1 && lineage.len() < 64) {
        let Some(start) = procs.start(pid) else { break };
        lineage.push(Process { pid, start });
        at = procs.parent(pid);
    }
    lineage
}

/// The first Claude above `lineage`'s first process, which [`lineage`] gives nearest first.
pub fn nearest_claude(procs: &dyn Procs, lineage: &[Process]) -> Option<Process> {
    lineage
        .iter()
        .skip(1)
        .copied()
        .find(|p| runs_claude(procs, p.pid))
}

/// Whether `pid` is a Claude, nested or not.
pub fn runs_claude(procs: &dyn Procs, pid: u32) -> bool {
    procs
        .exe(pid)
        .is_some_and(|exe| is_claude(procs, pid, &exe))
}

/// The member's recorded process, if it is still that process.
pub fn live(procs: &dyn Procs, recorded: Option<Process>) -> Option<Process> {
    let recorded = recorded?;
    (procs.start(recorded.pid) == Some(recorded.start)).then_some(recorded)
}

/// `pid` is the Claude of a pane, not one nested under it: walking up from its
/// parent reaches the herdr server without meeting another Claude. A walk
/// that ends any other way (init, a vanished process, too many steps) is not.
pub fn is_top_level(procs: &dyn Procs, pid: u32) -> bool {
    let mut at = procs.parent(pid);
    for _ in 0..64 {
        let Some(current) = at.filter(|p| *p > 1) else {
            return false;
        };
        match procs.exe(current) {
            Some(exe) if is_herdr(&exe) => return true,
            Some(exe) if is_claude(procs, current, &exe) => return false,
            Some(_) => {}
            None => return false,
        }
        at = procs.parent(current);
    }
    false
}

#[derive(Debug, PartialEq, Eq)]
pub enum Claim {
    Claimed,
    /// `pid` is a Claude nested under another, or not under the herdr server.
    Nested,
    Declined,
}

/// Records `pid` as `member`'s Claude when it is the pane's top-level Claude
/// in the member's own session (or the member has none yet), and the member has
/// no live process; a `pid` that isn't top-level is `Nested`. `socket_exact` is whether the pane matched on its socket.
/// Writes only the process (and the session, if the member had none).
pub fn claim(
    ledger: &mut dyn Ledger,
    procs: &dyn Procs,
    member: &AgentRecord,
    socket_exact: bool,
    pid: u32,
    session: Option<&str>,
) -> Result<Claim> {
    let session_agrees = match (&member.session_id, session) {
        (Some(ours), Some(theirs)) => ours == theirs,
        (Some(_), None) => false,
        (None, _) => true,
    };
    if live(procs, member.process).is_some() {
        return Ok(Claim::Declined);
    }
    if !is_top_level(procs, pid) {
        return Ok(Claim::Nested);
    }
    let Some(start) = procs.start(pid).filter(|_| socket_exact && session_agrees) else {
        return Ok(Claim::Declined);
    };
    let mut claimed = false;
    ledger.update(&member.name, &mut |record| {
        claimed = false;
        if live(procs, record.process).is_some() {
            return Ok(());
        }
        record.process = Some(Process { pid, start });
        if record.session_id.is_none() {
            record.session_id = session.map(str::to_string);
        }
        claimed = true;
        Ok(())
    })?;
    Ok(if claimed {
        Claim::Claimed
    } else {
        Claim::Declined
    })
}

/// Sends SIGTERM to `pid`, or on Windows ends it at once, refusing where
/// [`signalable`] does.
pub fn terminate(pid: u32) -> Result<()> {
    signalable()?;
    kill(pid)
}

/// Fails where `/proc`'s pids, which name what revive would signal, aren't
/// the ones `kill` takes.
pub fn signalable() -> Result<()> {
    #[cfg(target_os = "linux")]
    return signalable_with(Path::new("/proc"));
    #[cfg(not(target_os = "linux"))]
    return Ok(());
}

/// `proc` mounted from another pid namespace, as a sandbox may bind the
/// host's, numbers its pids differently from `kill`.
#[cfg(target_os = "linux")]
fn signalable_with(proc: &Path) -> Result<()> {
    use anyhow::Context;
    let link = proc.join("self");
    let seen = std::fs::read_link(&link)
        .with_context(|| format!("refusing to signal: can't read {}", link.display()))?;
    let me = std::process::id();
    if seen.to_str().and_then(|s| s.parse::<u32>().ok()) != Some(me) {
        anyhow::bail!(
            "refusing to signal: {} is pid {}, not this process's {me}, \
             so its pids are another pid namespace's",
            link.display(),
            seen.display()
        );
    }
    Ok(())
}

/// The processes whose cwd is in a folder, as `<image> (pid <n>)`, and how
/// many processes' cwds couldn't be read, such as ones run elevated.
#[cfg(any(windows, test))]
#[derive(Debug, Default)]
pub struct WorkingIn {
    pub named: Vec<String>,
    pub unread: usize,
}

#[cfg(windows)]
pub use os::{alive, working_in};

/// How long a pid counts as alive while every query of its handles fails. Long, as a
/// broker stops serving a lead it takes for ended, and only a leash is held up meanwhile.
#[cfg(any(windows, test))]
const UNQUERIED_BOUND: Duration = Duration::from_secs(5 * 60);

/// Pids whose handles couldn't be queried when last asked for, with when that was
/// first and last so. Failures further apart than [`UNQUERIED_BOUND`] don't add up:
/// nothing says the query kept failing between them, or that the pid wasn't reused.
#[cfg(any(windows, test))]
struct Unqueried(BTreeMap<u32, (Instant, Instant)>);

#[cfg(any(windows, test))]
impl Unqueried {
    const fn new() -> Self {
        Self(BTreeMap::new())
    }

    /// Notes that `pid`'s query failed at `now`; whether `pid` still counts as alive.
    fn failed(&mut self, pid: u32, now: Instant) -> bool {
        self.0
            .retain(|_, (_, last)| now.duration_since(*last) <= UNQUERIED_BOUND);
        let (first, last) = self.0.entry(pid).or_insert((now, now));
        *last = now;
        now.duration_since(*first) < UNQUERIED_BOUND
    }

    fn answered(&mut self, pid: u32) {
        self.0.remove(&pid);
    }
}

/// What the clone-holder scan does with one process, given loopherd's
/// session and the process's (`None` where it can't be read).
#[cfg(any(windows, test))]
#[derive(Debug, PartialEq)]
enum Scan {
    Skip,
    Walk,
    Unread,
}

/// Unreadable sessions count as unread, never as nothing working there. In
/// session 0 (a service, an SSH login, a CI runner) no process is walked,
/// since every service shares it.
#[cfg(any(windows, test))]
fn classify(mine: Option<u32>, theirs: Option<u32>) -> Scan {
    match (mine, theirs) {
        (None | Some(0), _) | (_, None) => Scan::Unread,
        (Some(mine), Some(theirs)) if mine != theirs => Scan::Skip,
        _ => Scan::Walk,
    }
}

/// Sorts `listed`, as (pid, image) pairs, by `session` and by whether `inside`
/// says a pid works in the folder (`None` where its cwd can't be read). At
/// least one counts as unread where `listed` is `None`, as it couldn't be taken.
#[cfg(any(windows, test))]
fn working_among(
    listed: Option<impl IntoIterator<Item = (u32, String)>>,
    mine: Option<u32>,
    session: impl Fn(u32) -> Option<u32>,
    inside: impl Fn(u32) -> Option<bool>,
) -> WorkingIn {
    let mut working = WorkingIn::default();
    let listing_failed = listed.is_none();
    for (pid, image) in listed.into_iter().flatten() {
        match classify(mine, session(pid)) {
            Scan::Skip => {}
            Scan::Unread => working.unread += 1,
            Scan::Walk => match inside(pid) {
                Some(true) => {
                    let image = crate::private_names::quoted(&image);
                    working.named.push(format!("{image} (pid {pid})"))
                }
                Some(false) => {}
                None => working.unread += 1,
            },
        }
    }
    if listing_failed || !matches!(mine, Some(1..)) {
        // Having looked at nothing must not read as nothing working there.
        working.unread = working.unread.max(1);
    }
    working
}

/// The drive or share a Windows path starts with, case folded, parsed from
/// its spelling so it reads the same on every OS. `Other` is any other start.
#[cfg(any(windows, test))]
#[derive(Debug, PartialEq)]
enum Root {
    Disk(u8),
    Share(String),
    Other,
}

#[cfg(any(windows, test))]
impl Root {
    fn of(path: &Path) -> Self {
        let path = path.to_string_lossy();
        let verbatim = ["\\\\?\\", "\\\\.\\"]
            .iter()
            .find_map(|start| path.strip_prefix(start));
        match verbatim {
            Some(rest) => match rest.get(..4) {
                Some(unc) if unc.eq_ignore_ascii_case("UNC\\") => Self::share(&rest[4..], &['\\']),
                _ => Self::disk(rest),
            },
            None => match path.strip_prefix(['\\', '/']) {
                Some(rest) => rest
                    .strip_prefix(['\\', '/'])
                    .map_or(Self::Other, |rest| Self::share(rest, &['\\', '/'])),
                None => Self::disk(&path),
            },
        }
    }

    fn disk(path: &str) -> Self {
        match path.as_bytes() {
            [letter, b':', ..] if letter.is_ascii_alphabetic() => {
                Self::Disk(letter.to_ascii_uppercase())
            }
            _ => Self::Other,
        }
    }

    fn share(path: &str, separators: &[char]) -> Self {
        let mut parts = path.split(separators);
        match (parts.next(), parts.next()) {
            (Some(server), Some(share)) if !server.is_empty() && !share.is_empty() => {
                Self::Share(format!("{server}\\{share}").to_lowercase())
            }
            _ => Self::Other,
        }
    }

    /// What a drive letter's device `target` stands for: a `subst` letter's
    /// folder (`\??\C:\wt`, `\??\UNC\server\share`) or a mapped letter's
    /// share (`\Device\LanmanRedirector\;Z:<logon>\server\share`).
    fn of_target(target: &str) -> Self {
        if let Some(path) = target.strip_prefix("\\??\\") {
            return Self::of(Path::new(&format!("\\\\?\\{path}")));
        }
        target
            .rsplit_once("\\;")
            .and_then(|(_, mapped)| mapped.split_once('\\'))
            .map_or(Self::Other, |(_, share)| Self::share(share, &['\\']))
    }
}

/// The drives or shares a clone is reached by: as given, as canonicalized,
/// and every drive letter `subst` or mapped onto either.
#[cfg(any(windows, test))]
struct CloneRoots(Vec<Root>);

#[cfg(any(windows, test))]
impl CloneRoots {
    /// `target` gives the device a drive letter stands for, without touching the drive.
    fn of(given: &Path, canonical: &Path, target: impl Fn(u8) -> Option<String>) -> Self {
        let mut roots = vec![Root::of(given), Root::of(canonical)];
        let mut letters: Vec<(Root, Root)> = (b'A'..=b'Z')
            .filter_map(|letter| Some((Root::Disk(letter), Root::of_target(&target(letter)?))))
            .filter(|(_, onto)| *onto != Root::Other)
            .collect();
        while let Some(at) = letters.iter().position(|(_, onto)| roots.contains(onto)) {
            roots.push(letters.swap_remove(at).0);
        }
        Self(roots)
    }

    /// Whether `cwd` may be inside the clone, judged from its spelling alone:
    /// canonicalizing a cwd on a disconnected drive or slow share stalls.
    fn may_hold(&self, cwd: &Path) -> bool {
        let cwd = Root::of(cwd);
        cwd == Root::Other
            || self
                .0
                .iter()
                .any(|root| *root == Root::Other || *root == cwd)
    }
}

/// `pid` and every process started under it, each with its start, so
/// [`stop_tree`] later ends none whose pid was reused.
#[cfg(windows)]
pub fn tree(pid: u32) -> Vec<Process> {
    // Read before the snapshot: a pid reused after it belongs to a process
    // started at or after this, on the clock process starts are stamped by.
    let listed_from = os::now();
    tree_of(pid, &os::listed(), os::start, listed_from)
}

/// `root` and its descendants in `listed`, as (pid, parent pid) pairs, each
/// with its `start`. A process started at or after `listed_from` is left
/// out with all below it: its pid was reused after `listed` was taken.
#[cfg(any(windows, test))]
fn tree_of(
    root: u32,
    listed: &[(u32, u32)],
    start: impl Fn(u32) -> Option<u64>,
    listed_from: u64,
) -> Vec<Process> {
    let as_listed = |pid| {
        let start = start(pid).filter(|&start| start < listed_from)?;
        Some(Process { pid, start })
    };
    let Some(root) = as_listed(root) else {
        return vec![];
    };
    let mut tree = vec![root];
    let mut next = 0;
    while let Some(&parent) = tree.get(next) {
        next += 1;
        // Windows keeps a dead parent's pid in its children, so a child
        // started before its listed parent belongs to an earlier process.
        let children = listed
            .iter()
            .filter(|&&(child, of)| of == parent.pid && child != parent.pid)
            .filter_map(|&(child, _)| as_listed(child))
            .filter(|child| child.start >= parent.start && !tree.contains(child));
        tree.extend(children.collect::<Vec<_>>());
    }
    tree
}

/// Ends each process of `tree` that still runs as itself.
#[cfg(windows)]
pub fn stop_tree(tree: &[Process]) {
    for process in tree {
        if os::start(process.pid) == Some(process.start) {
            let _ = os::terminate(process.pid);
        }
    }
}

/// A process [`spawn_detached_inheriting`] started.
#[cfg(windows)]
pub struct Detached(std::os::windows::io::OwnedHandle);

#[cfg(windows)]
impl Detached {
    pub fn running(&self) -> bool {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::WAIT_TIMEOUT;
        use windows_sys::Win32::System::Threading::WaitForSingleObject;
        // SAFETY: `self` keeps the process handle open for the call.
        unsafe { WaitForSingleObject(self.0.as_raw_handle(), 0) == WAIT_TIMEOUT }
    }

    /// Ends it, if it still runs, and waits until it has.
    pub fn end(&self) {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::Threading::{
            INFINITE, TerminateProcess, WaitForSingleObject,
        };
        // SAFETY: `self` keeps the process handle open for both calls.
        unsafe {
            TerminateProcess(self.0.as_raw_handle(), 1);
            WaitForSingleObject(self.0.as_raw_handle(), INFINITE);
        }
    }
}

/// Starts `command`'s program, arguments and environment without stdio, on a
/// console no window shows, in a process group of its own and out of this
/// process's job where the job lets it break away, as a broker starts.
/// `inherited` is the one handle it inherits, under the same value.
#[cfg(windows)]
pub fn spawn_detached_inheriting(
    command: &std::process::Command,
    inherited: std::os::windows::io::BorrowedHandle,
) -> std::io::Result<Detached> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, HANDLE_FLAG_INHERIT, SetHandleInformation,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW,
        CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
        EXTENDED_STARTUPINFO_PRESENT, InitializeProcThreadAttributeList,
        LPPROC_THREAD_ATTRIBUTE_LIST, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION,
        STARTF_USESTDHANDLES, STARTUPINFOEXW, UpdateProcThreadAttribute,
    };
    let handle = inherited.as_raw_handle();
    let program = wide(command.get_program());
    let mut line = wide(&command_line(command));
    let environment = environment_block(command);
    let mut size = 0;
    // SAFETY: a null list only asks for the size it needs.
    unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size) };
    let mut buffer = vec![0u64; size.div_ceil(8)];
    let list: LPPROC_THREAD_ATTRIBUTE_LIST = buffer.as_mut_ptr().cast();
    // SAFETY: `buffer` holds `size` bytes, aligned for the list.
    if unsafe { InitializeProcThreadAttributeList(list, 1, 0, &mut size) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    struct Attributes(LPPROC_THREAD_ATTRIBUTE_LIST);
    impl Drop for Attributes {
        fn drop(&mut self) {
            // SAFETY: initialized above, and deleted only here.
            unsafe { DeleteProcThreadAttributeList(self.0) };
        }
    }
    // Declared before the list's guard: the list must be deleted while it lives.
    let handles = [handle];
    let _attributes = Attributes(list);
    // SAFETY: `handles` outlives the list.
    if unsafe {
        UpdateProcThreadAttribute(
            list,
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            handles.as_ptr().cast(),
            std::mem::size_of_val(&handles),
            std::ptr::null_mut(),
            std::ptr::null(),
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: plain data, valid all zeroes; null std handles leave it no stdio.
    let mut startup: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    startup.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.lpAttributeList = list;
    // A handle in the list must be inheritable; any other process this one
    // starts meanwhile may copy it, which holds the file but not its lock.
    // SAFETY: `inherited` keeps the handle open for both calls.
    if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let detached = CREATE_NO_WINDOW
        | CREATE_NEW_PROCESS_GROUP
        | CREATE_UNICODE_ENVIRONMENT
        | EXTENDED_STARTUPINFO_PRESENT;
    let mut create = |flags| {
        // SAFETY: plain data, valid all zeroes.
        let mut info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: every pointer is to a live, nul-terminated buffer or struct above.
        let created = unsafe {
            CreateProcessW(
                program.as_ptr(),
                line.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                1,
                flags,
                environment.as_ptr().cast(),
                std::ptr::null(),
                &startup.StartupInfo,
                &mut info,
            )
        };
        match created {
            0 => Err(std::io::Error::last_os_error()),
            _ => Ok(info),
        }
    };
    let created = match create(detached | CREATE_BREAKAWAY_FROM_JOB) {
        // A job without JOB_OBJECT_LIMIT_BREAKAWAY_OK refuses the breakaway itself.
        Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) => create(detached),
        created => created,
    };
    // SAFETY: as above.
    unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
    let info = created?;
    // SAFETY: CreateProcessW returned both handles for this process to close.
    unsafe { CloseHandle(info.hThread) };
    // SAFETY: as above; `Detached` owns it from here.
    Ok(Detached(unsafe {
        OwnedHandle::from_raw_handle(info.hProcess)
    }))
}

#[cfg(windows)]
fn wide(text: &std::ffi::OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    text.encode_wide().chain([0]).collect()
}

/// `command`'s program and arguments as one line, quoted as the C runtime splits it.
#[cfg(windows)]
fn command_line(command: &std::process::Command) -> std::ffi::OsString {
    let mut line = std::ffi::OsString::new();
    for (n, arg) in std::iter::once(command.get_program())
        .chain(command.get_args())
        .enumerate()
    {
        if n > 0 {
            line.push(" ");
        }
        line.push(quoted(&arg.to_string_lossy()));
    }
    line
}

#[cfg(windows)]
fn quoted(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '"']) {
        return arg.to_string();
    }
    let mut out = String::from('"');
    let mut backslashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            // Backslashes before a quote are escaped, and so is the quote.
            '"' => {
                out.extend(std::iter::repeat_n('\\', backslashes + 1));
                backslashes = 0;
            }
            _ => backslashes = 0,
        }
        out.push(c);
    }
    // And before the closing quote.
    out.extend(std::iter::repeat_n('\\', backslashes));
    out.push('"');
    out
}

/// This process's environment with `command`'s changes, as a sorted UTF-16 block.
#[cfg(windows)]
fn environment_block(command: &std::process::Command) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    let key = |name: &std::ffi::OsStr| name.to_string_lossy().to_uppercase();
    let mut vars: std::collections::BTreeMap<String, (std::ffi::OsString, std::ffi::OsString)> =
        std::env::vars_os()
            .map(|(name, value)| (key(&name), (name, value)))
            .collect();
    for (name, value) in command.get_envs() {
        match value {
            Some(value) => vars.insert(key(name), (name.into(), value.into())),
            None => vars.remove(&key(name)),
        };
    }
    let mut block = vec![];
    for (name, value) in vars.into_values() {
        block.extend(name.encode_wide());
        block.push(u16::from(b'='));
        block.extend(value.encode_wide());
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    block
}

#[cfg(windows)]
fn kill(pid: u32) -> Result<()> {
    Ok(os::terminate(pid)?)
}

#[cfg(unix)]
fn kill(pid: u32) -> Result<()> {
    let pid = libc::pid_t::try_from(pid)?;
    // SAFETY: kill takes no pointers.
    if unsafe { libc::kill(pid, libc::SIGTERM) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

pub fn is_herdr(exe: &Path) -> bool {
    let name = exe.file_name().and_then(|n| n.to_str());
    name.is_some_and(|n| {
        let n = n.strip_suffix(" (deleted)").unwrap_or(n);
        n == "herdr" || (cfg!(windows) && n.eq_ignore_ascii_case("herdr.exe"))
    })
}

/// A native install runs from `…/claude/versions/`; an npm install runs the
/// package's own `bin/claude.exe` or its platform package's `claude`, or in
/// versions before 2.1.113 is `node` running its `cli.js`, often through npm's
/// `bin/claude` symlink. `node …/cli-wrapper.cjs`, the fallback invoked by hand
/// when postinstall didn't run or couldn't place the binary, only launches the
/// platform package's `claude`.
fn is_claude(procs: &dyn Procs, pid: u32, exe: &Path) -> bool {
    let dirs: Vec<_> = exe
        .parent()
        .into_iter()
        .flat_map(Path::components)
        .collect();
    if dirs
        .windows(2)
        .any(|w| w[0].as_os_str() == "claude" && w[1].as_os_str() == "versions")
    {
        return true;
    }
    if names_claude_code(&exe.to_string_lossy()) || is_platform_package_claude(exe) {
        return true;
    }
    let is_node = exe
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with("node"));
    if !is_node {
        return false;
    }
    let Some(args) = procs.cmdline(pid) else {
        return false;
    };
    let script = args
        .iter()
        .skip(1)
        .find(|a| !a.is_empty() && !a.starts_with('-'));
    // A shebang launch puts the invoked path, not the symlink's target, in argv.
    let resolved = script.and_then(|s| procs.resolve(pid, s));
    let names_wrapper = |path: &str| in_claude_code(path).as_deref() == Some("cli-wrapper.cjs");
    if script.is_some_and(|s| names_wrapper(s))
        || resolved
            .as_ref()
            .is_some_and(|r| names_wrapper(&r.to_string_lossy()))
    {
        return false;
    }
    args.iter().any(|a| names_claude_code(a))
        || resolved.is_some_and(|r| names_claude_code(&r.to_string_lossy()))
}

fn names_claude_code(path: &str) -> bool {
    in_claude_code(path).is_some()
}

/// The part of `path` after its last `@anthropic-ai/claude-code/` folder.
fn in_claude_code(path: &str) -> Option<String> {
    let path = package_path(path);
    let parts: Vec<_> = path.split('/').collect();
    let at = parts
        .windows(3)
        .rposition(|w| w[0] == "@anthropic-ai" && unretired(w[1]) == "claude-code")?;
    Some(parts[at + 2..].join("/"))
}

/// npm's update moves a package folder it replaces to `.<name>-<hash>`
/// before deleting it, under any process still running from it.
fn unretired(folder: &str) -> &str {
    folder
        .strip_prefix('.')
        .and_then(|f| f.rsplit_once('-'))
        .filter(|(_, hash)| hash.len() == 8 && hash.chars().all(|c| c.is_ascii_alphanumeric()))
        .map_or(folder, |(name, _)| name)
}

fn package_path(path: &str) -> std::borrow::Cow<'_, str> {
    if cfg!(windows) {
        path.replace('\\', "/").into()
    } else {
        path.into()
    }
}

/// `…/@anthropic-ai/claude-code-<platform>/claude[.exe]`, the native binary
/// npm's `bin/claude.exe` is a hard link to or copy of.
fn is_platform_package_claude(exe: &Path) -> bool {
    fn named(p: Option<&Path>) -> Option<&str> {
        p.and_then(Path::file_name).and_then(|n| n.to_str())
    }
    let package = exe.parent();
    let file = named(Some(exe)).map(|n| n.strip_suffix(" (deleted)").unwrap_or(n));
    matches!(file, Some("claude" | "claude.exe"))
        && named(package).is_some_and(|n| unretired(n).starts_with("claude-code-"))
        && named(package.and_then(Path::parent)) == Some("@anthropic-ai")
}

#[cfg(all(test, unix))]
pub use fake::claims_pane_claude;
#[cfg(test)]
pub use fake::{CLAUDE, FakeProcs, NODE, NPM_CLI, PANE_SHELL};

/// Whether no other process shares this process's console.
#[cfg(windows)]
pub fn alone_on_its_console() -> bool {
    use windows_sys::Win32::System::Console::GetConsoleProcessList;
    let mut pids = [0u32; 1];
    // SAFETY: `pids` holds the one entry the call is told it holds; a
    // longer list only makes it return the count.
    unsafe { GetConsoleProcessList(pids.as_mut_ptr(), 1) == 1 }
}

/// Whether this process is alone on a console no window shows, and a console
/// program it starts joins it there rather than getting a console of its own.
#[cfg(all(test, windows))]
pub fn alone_on_a_hidden_console_its_children_share() -> bool {
    use windows_sys::Win32::System::Console::GetConsoleWindow;
    use windows_sys::Win32::UI::WindowsAndMessaging::IsWindowVisible;
    let alone = alone_on_its_console();
    let shared = a_console_child_joins_this_console();
    // SAFETY: neither call takes a pointer, and a null window is never visible.
    let shown = unsafe { IsWindowVisible(GetConsoleWindow()) } != 0;
    alone && shared && !shown
}

/// Starts a console program with no creation flags, as a broker starts git.
#[cfg(all(test, windows))]
fn a_console_child_joins_this_console() -> bool {
    use std::time::{Duration, Instant};
    let mut waits_for_input = std::process::Command::new("cmd.exe")
        .args(["/d", "/c", "set /p line="])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let given_up = Instant::now() + Duration::from_secs(10);
    let mut joined = false;
    while !joined && Instant::now() < given_up {
        std::thread::sleep(Duration::from_millis(10));
        joined = on_this_console().contains(&waits_for_input.id());
    }
    let _ = waits_for_input.kill();
    let _ = waits_for_input.wait();
    joined
}

/// The processes on this process's console; none without one.
#[cfg(all(test, windows))]
fn on_this_console() -> Vec<u32> {
    use windows_sys::Win32::System::Console::GetConsoleProcessList;
    let mut pids = [0u32; 64];
    // SAFETY: `pids` holds as many entries as the call is told.
    let count = unsafe { GetConsoleProcessList(pids.as_mut_ptr(), pids.len() as u32) } as usize;
    assert!(count <= pids.len(), "{count} processes share this console");
    pids[..count].to_vec()
}

/// This test binary started suspended with `args`, so it runs nothing and
/// stays until killed.
#[cfg(all(test, windows))]
pub fn suspended_child(args: &[&str]) -> std::process::Child {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Threading::CREATE_SUSPENDED;

    std::process::Command::new(std::env::current_exe().unwrap())
        .args(args)
        .creation_flags(CREATE_SUSPENDED)
        .spawn()
        .unwrap()
}

#[cfg(test)]
mod fake {
    use std::collections::BTreeMap;

    use super::*;

    /// pid → (exe, parent, start), pid → cmdline, and path → resolved path.
    #[derive(Default)]
    pub struct FakeProcs(
        pub BTreeMap<u32, (PathBuf, u32, u64)>,
        pub BTreeMap<u32, Vec<String>>,
        pub BTreeMap<String, PathBuf>,
    );

    /// The shell of [`FakeProcs::pane`].
    pub const PANE_SHELL: Process = Process {
        pid: 20,
        start: 200,
    };

    pub const CLAUDE: &str = "/home/u/.local/share/claude/versions/2.1.316";
    pub const NODE: &str = "/usr/bin/node";
    pub const NPM_CLI: &str = "/usr/lib/node_modules/@anthropic-ai/claude-code/cli.js";

    impl FakeProcs {
        pub fn add(&mut self, pid: u32, exe: &str, parent: u32, start: u64) {
            self.0.insert(pid, (exe.into(), parent, start));
        }

        pub fn set_cmdline(&mut self, pid: u32, args: &[&str]) {
            self.1
                .insert(pid, args.iter().map(|a| a.to_string()).collect());
        }

        pub fn link(&mut self, path: &str, target: &str) {
            self.2.insert(path.into(), target.into());
        }

        pub fn add_npm_claude(&mut self, pid: u32, parent: u32, start: u64) {
            self.add(pid, NODE, parent, start);
            self.set_cmdline(pid, &["node", NPM_CLI, "--permission-mode", "auto"]);
        }

        /// herdr server 10 → pane shell 20 → claude 30.
        pub fn pane() -> Self {
            let mut p = FakeProcs::default();
            p.add(10, "/usr/bin/herdr", 1, 100);
            p.add(20, "/bin/bash", 10, 200);
            p.add(30, CLAUDE, 20, 300);
            p
        }

        /// [`FakeProcs::pane`] with a daemon Claude 40 under the member's
        /// Claude 30, hosting session Claude 50, whose hook is `sh` 55 → 56.
        pub fn daemon_hosted() -> Self {
            let mut p = FakeProcs::pane();
            p.add(40, CLAUDE, 30, 400);
            p.add(50, CLAUDE, 40, 500);
            p.add(55, "/bin/sh", 50, 550);
            p.add(56, "/usr/bin/loopherd", 55, 560);
            p
        }

        /// [`FakeProcs::pane`] after a herdr restart: the same pids, started anew.
        pub fn restarted_pane() -> Self {
            let mut p = FakeProcs::default();
            p.add(10, "/usr/bin/herdr", 1, 900);
            p.add(20, "/bin/bash", 10, 910);
            p.add(30, CLAUDE, 20, 920);
            p
        }
    }

    /// Claims the Claude of [`FakeProcs::pane`] for `name`, as its SessionStart
    /// hook does, when called: for `FakeHerdr::on_start`.
    #[cfg(unix)]
    pub fn claims_pane_claude(
        ledger: &crate::ledger::FileLedger,
        name: &'static str,
    ) -> Box<dyn Fn() + Send + Sync> {
        let ledger = ledger.clone();
        Box::new(move || {
            let mut ledger = ledger.clone();
            let member = ledger.entries().unwrap().remove(name).unwrap();
            let session = member.session_id.as_deref();
            let claimed = claim(&mut ledger, &FakeProcs::pane(), &member, true, 30, session);
            assert_eq!(claimed.unwrap(), Claim::Claimed);
        })
    }

    impl Procs for FakeProcs {
        fn exe(&self, pid: u32) -> Option<PathBuf> {
            self.0.get(&pid).map(|p| p.0.clone())
        }
        fn parent(&self, pid: u32) -> Option<u32> {
            self.0.get(&pid).map(|p| p.1)
        }
        fn start(&self, pid: u32) -> Option<u64> {
            self.0.get(&pid).map(|p| p.2)
        }
        fn cmdline(&self, pid: u32) -> Option<Vec<String>> {
            self.1.get(&pid).cloned()
        }
        fn resolve(&self, _pid: u32, path: &str) -> Option<PathBuf> {
            self.2.get(path).cloned()
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    use std::sync::Mutex;

    use super::*;

    /// (pid, parent pid) pairs for [`tree_of`]: 10 started 20 and 30, and 20 started 40.
    const LISTED: [(u32, u32); 4] = [(10, 1), (20, 10), (30, 10), (40, 20)];

    fn pids(tree: &[Process]) -> Vec<u32> {
        tree.iter().map(|p| p.pid).collect()
    }

    #[test]
    fn a_tree_holds_the_root_and_everything_started_under_it() {
        let started = |pid| Some(u64::from(pid));

        assert_eq!(pids(&tree_of(10, &LISTED, started, 100)), [10, 20, 30, 40]);
    }

    #[test]
    fn a_pid_reused_after_the_listing_is_left_out_with_what_it_started() {
        // 20 ended after the listing, and a process started at 100 took its pid.
        let started = |pid| Some(if pid == 20 { 100 } else { u64::from(pid) });

        assert_eq!(pids(&tree_of(10, &LISTED, started, 100)), [10, 30]);
    }

    #[test]
    fn when_loopherds_own_session_is_unreadable_every_process_is_unread() {
        assert_eq!(classify(None, Some(1)), Scan::Unread);
        assert_eq!(classify(None, None), Scan::Unread);
    }

    #[test]
    fn when_loopherd_runs_in_session_0_every_process_is_unread() {
        assert_eq!(classify(Some(0), Some(0)), Scan::Unread);
        assert_eq!(classify(Some(0), Some(1)), Scan::Unread);
    }

    #[test]
    fn a_process_whose_session_is_unreadable_is_counted_as_unread() {
        assert_eq!(classify(Some(1), None), Scan::Unread);
    }

    #[test]
    fn a_process_in_another_session_is_skipped() {
        assert_eq!(classify(Some(1), Some(0)), Scan::Skip);
        assert_eq!(classify(Some(1), Some(2)), Scan::Skip);
    }

    #[test]
    fn a_process_in_loopherds_own_session_is_walked() {
        assert_eq!(classify(Some(1), Some(1)), Scan::Walk);
    }

    /// [`working_among`] in session 1, where every process is in session 1
    /// too and works inside the folder only as 20.
    fn working_in_session_1(listed: Option<Vec<(u32, String)>>) -> WorkingIn {
        working_among(listed, Some(1), |_| Some(1), |pid| Some(pid == 20))
    }

    #[test]
    fn a_failed_snapshot_counts_as_unread_in_a_normal_session() {
        let working = working_in_session_1(None);

        assert_eq!(working.unread, 1);
        assert!(working.named.is_empty(), "{:?}", working.named);
    }

    #[test]
    fn a_snapshot_read_in_full_names_who_works_inside_and_leaves_none_unread() {
        let listed = [10, 20].map(|pid| (pid, format!("p{pid}.exe")));

        let working = working_in_session_1(Some(listed.to_vec()));

        assert_eq!(working.unread, 0);
        assert_eq!(working.named.len(), 1, "{:?}", working.named);
        assert!(working.named[0].contains("(pid 20)"), "{:?}", working.named);
    }

    fn may_hold(clone: &str, canonical: &str, cwd: &str) -> bool {
        may_hold_with(&[], clone, canonical, cwd)
    }

    fn may_hold_with(drives: &[(u8, &str)], clone: &str, canonical: &str, cwd: &str) -> bool {
        let target = |letter| {
            let drive = drives.iter().find(|(drive, _)| *drive == letter)?;
            Some(drive.1.to_string())
        };
        CloneRoots::of(Path::new(clone), Path::new(canonical), target).may_hold(Path::new(cwd))
    }

    #[test]
    fn a_cwd_on_the_clones_drive_is_a_candidate_in_any_case() {
        assert!(may_hold(r"C:\", r"C:\", r"C:\x"));
        assert!(may_hold(r"C:\", r"C:\", r"c:\x"));
        assert!(may_hold(r"C:\wt\m", r"\\?\C:\wt\m", r"C:\wt\m\src"));
    }

    #[test]
    fn a_cwd_on_another_drive_or_a_share_is_skipped() {
        assert!(!may_hold(r"C:\", r"C:\", r"D:\y"));
        assert!(!may_hold(r"C:\", r"C:\", r"\\server\share\z"));
        assert!(!may_hold(r"C:\wt\m", r"\\?\C:\wt\m", r"\\?\D:\y"));
    }

    #[test]
    fn a_cwd_on_the_clones_share_is_a_candidate_in_any_case() {
        assert!(may_hold(
            r"\\SERVER\share\b",
            r"\\SERVER\share\b",
            r"\\server\share\a"
        ));
        assert!(may_hold(
            r"\\server\share\b",
            r"\\?\UNC\server\share\b",
            r"//Server/Share/a"
        ));
    }

    #[test]
    fn a_cwd_on_another_share_of_the_clones_server_is_skipped() {
        assert!(!may_hold(
            r"\\server\share\b",
            r"\\server\share\b",
            r"\\server\other\a"
        ));
    }

    #[test]
    fn a_cwd_spelled_by_the_clones_mapped_drive_or_its_share_is_a_candidate() {
        let (clone, canonical) = (r"Z:\wt\m", r"\\?\UNC\server\share\wt\m");

        assert!(may_hold(clone, canonical, r"Z:\wt\m\src"));
        assert!(may_hold(clone, canonical, r"\\server\share\wt\m"));
        assert!(!may_hold(clone, canonical, r"C:\x"));
    }

    #[test]
    fn a_cwd_on_a_subst_letter_of_the_clones_drive_is_a_candidate() {
        let drives = [
            (b'C', r"\Device\HarddiskVolume3"),
            (b'V', r"\??\W:\deeper"),
            (b'W', r"\??\C:\wt"),
            (b'X', r"\??\D:\wt"),
        ];
        let held = |cwd| may_hold_with(&drives, r"C:\wt\m", r"\\?\C:\wt\m", cwd);
        assert!(held(r"W:\m"));
        assert!(held(r"w:\m"));
        assert!(held(r"V:\m"));
        assert!(!held(r"X:\m"));
        assert!(!held(r"Y:\m"));
    }

    #[test]
    fn a_cwd_on_another_letter_of_the_clones_share_is_a_candidate() {
        let drives = [
            (
                b'S',
                r"\Device\LanmanRedirector\;S:000000000001a2b3\other\share",
            ),
            (b'T', r"\??\UNC\Server\Share\wt"),
            (
                b'Y',
                r"\Device\LanmanRedirector\;Y:000000000001a2b3\Server\Share",
            ),
            (
                b'Z',
                r"\Device\Mup\;LanmanRedirector\;Z:000000000001a2b3\server\share",
            ),
        ];
        let held =
            |cwd| may_hold_with(&drives, r"\\server\share\m", r"\\?\UNC\server\share\m", cwd);
        assert!(held(r"T:\m"));
        assert!(held(r"Y:\m"));
        assert!(held(r"Z:\m"));
        assert!(!held(r"S:\m"));
    }

    #[test]
    fn subst_letters_that_name_each_other_end_the_lookup() {
        let drives = [(b'V', r"\??\W:\"), (b'W', r"\??\V:\")];
        assert!(!may_hold_with(&drives, r"C:\m", r"\\?\C:\m", r"V:\m"));
    }

    #[test]
    fn a_cwd_or_clone_with_no_drive_or_share_is_always_a_candidate() {
        assert!(may_hold(r"C:\", r"C:\", r"\\?\Volume{1}\x"));
        assert!(may_hold(r"C:\", r"C:\", r"relative\x"));
        assert!(may_hold(r"\\?\Volume{1}\m", r"\\?\Volume{1}\m", r"D:\y"));
    }

    #[test]
    fn a_root_whose_pid_was_reused_after_the_listing_has_no_tree() {
        let started = |pid| Some(if pid == 10 { 150 } else { u64::from(pid) });

        assert!(tree_of(10, &LISTED, started, 100).is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn signalling_is_refused_when_proc_belongs_to_another_pid_namespace() {
        let proc = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("4242", proc.path().join("self")).unwrap();
        let error = signalable_with(proc.path()).unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            format!(
                "refusing to signal: {}/self is pid 4242, not this process's {}, \
                 so its pids are another pid namespace's",
                proc.path().display(),
                std::process::id()
            )
        );
    }

    #[test]
    #[cfg(unix)]
    fn terminate_sends_sigterm() {
        use std::os::unix::process::ExitStatusExt;
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        terminate(child.id()).unwrap();
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGTERM));
    }

    /// `cmd /c pause`, waiting on a pipe until it is closed or the child ended.
    #[cfg(windows)]
    fn paused_child() -> std::process::Child {
        std::process::Command::new("cmd")
            .args(["/c", "pause"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap()
    }

    #[test]
    #[cfg(windows)]
    fn a_running_child_is_read_with_its_parent_exe_and_start() {
        let mut child = paused_child();
        let me = std::process::id();

        let (parent, exe, start) = (
            ProcFs.parent(child.id()),
            ProcFs.exe(child.id()),
            ProcFs.start(child.id()),
        );

        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(parent, Some(me));
        let exe = exe.unwrap();
        assert!(exe.ends_with("cmd.exe"), "{}", exe.display());
        assert!(start.unwrap() >= ProcFs.start(me).unwrap());
    }

    #[test]
    #[cfg(windows)]
    fn a_childs_working_folder_is_read_and_named_by_what_works_in_it() {
        let dir = tempfile::tempdir().unwrap();
        let inside = dir.path().join("inside");
        std::fs::create_dir(&inside).unwrap();
        let mut child = std::process::Command::new("cmd")
            .args(["/c", "pause"])
            .current_dir(&inside)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();

        let (resolved, working) = (ProcFs.resolve(child.id(), "."), working_in(dir.path()));
        let machine = tempfile::tempdir().unwrap();
        let answer = crate::private_names::tests::answer(machine.path(), "cmd", "bobby", "");
        let answered = crate::private_names::answering(&answer, || working_in(dir.path()));

        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(resolved, Some(inside.canonicalize().unwrap()));
        let named = format!("cmd.exe (pid {})", child.id());
        assert!(working.named.contains(&named), "{:?}", working.named);
        let cut = format!("[private].exe (pid {})", child.id());
        assert!(answered.named.contains(&cut), "{:?}", answered.named);
    }

    #[cfg(windows)]
    struct Subst(String);

    #[cfg(windows)]
    impl Subst {
        fn of(dir: &Path) -> Self {
            ('E'..='Z')
                .rev()
                .map(|letter| format!("{letter}:"))
                .filter(|drive| !Path::new(&format!("{drive}\\")).exists())
                .find(|drive| {
                    std::process::Command::new("subst")
                        .arg(drive)
                        .arg(dir)
                        .status()
                        .unwrap()
                        .success()
                })
                .map(Self)
                .expect("a free drive letter")
        }
    }

    #[cfg(windows)]
    impl Drop for Subst {
        fn drop(&mut self) {
            let _ = std::process::Command::new("subst")
                .args([&self.0, "/D"])
                .status();
        }
    }

    #[test]
    #[cfg(windows)]
    fn a_child_working_in_a_folder_through_a_subst_drive_is_named() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("inside")).unwrap();
        let drive = Subst::of(dir.path());
        let mut child = std::process::Command::new("cmd")
            .args(["/c", "pause"])
            .current_dir(format!("{}\\inside", drive.0))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();

        let working = working_in(dir.path());

        child.kill().unwrap();
        child.wait().unwrap();
        let named = format!("cmd.exe (pid {})", child.id());
        assert!(working.named.contains(&named), "{:?}", working.named);
    }

    #[test]
    #[cfg(windows)]
    fn an_ended_child_reads_as_gone_while_its_handle_is_still_open() {
        let mut child = paused_child();

        terminate(child.id()).unwrap();
        child.wait().unwrap();

        assert_eq!(ProcFs.start(child.id()), None);
        assert_eq!(ProcFs.exe(child.id()), None);
        assert!(!alive(child.id()));
        assert!(terminate(child.id()).is_err());
    }

    #[test]
    #[cfg(windows)]
    fn stopping_a_tree_ends_the_process_and_what_it_started() {
        let mut child = std::process::Command::new("cmd")
            .args(["/c", "ping -n 60 127.0.0.1 >NUL"])
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut found = tree(child.id());
        while found.len() < 2 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
            found = tree(child.id());
        }

        stop_tree(&found);

        child.wait().unwrap();
        let pids: Vec<_> = found.iter().map(|p| p.pid).collect();
        assert!(found.len() >= 2, "{pids:?}");
        // TerminateProcess returns before the process has ended.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while found.iter().any(|p| ProcFs.start(p.pid).is_some())
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        for process in &found {
            assert_eq!(
                ProcFs.start(process.pid),
                None,
                "{} still runs",
                process.pid
            );
        }
    }

    #[test]
    #[cfg(windows)]
    fn this_process_reads_its_own_start_exe_and_parent() {
        let me = std::process::id();

        assert!(ProcFs.start(me).is_some());
        assert!(ProcFs.exe(me).is_some());
        assert!(crate::platform::parent_id().is_some());
    }

    #[test]
    #[cfg(windows)]
    fn this_process_reads_its_own_command_line() {
        let args: Vec<String> = std::env::args().collect();

        assert_eq!(ProcFs.cmdline(std::process::id()), Some(args));
    }

    #[test]
    #[cfg(windows)]
    fn a_childs_args_with_spaces_and_quotes_come_back_split_as_passed() {
        let args = [
            "a b",
            r#"say "hi""#,
            r"C:\dir with space\",
            r#"\"#,
            "",
            "plain",
        ];
        let mut child = suspended_child(&args);

        let read = ProcFs.cmdline(child.id());

        child.kill().unwrap();
        child.wait().unwrap();
        let read = read.expect("the child's command line");
        assert_eq!(read[1..], args, "{read:?}");
    }

    #[test]
    #[cfg(windows)]
    fn a_process_that_has_ended_reads_no_command_line() {
        let mut child = suspended_child(&["x"]);
        child.kill().unwrap();
        child.wait().unwrap();

        assert_eq!(ProcFs.cmdline(child.id()), None);
    }

    #[cfg(windows)]
    struct Killed(std::process::Child);

    #[cfg(windows)]
    impl Drop for Killed {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[cfg(windows)]
    struct Token(windows_sys::Win32::Foundation::HANDLE);

    #[cfg(windows)]
    impl Drop for Token {
        fn drop(&mut self) {
            // SAFETY: the token was opened by the test that holds it and is closed once.
            unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
        }
    }

    /// This thread impersonating a token; dropping it reverts, then closes the token.
    #[cfg(windows)]
    struct Impersonating {
        _token: Token,
    }

    #[cfg(windows)]
    impl Drop for Impersonating {
        fn drop(&mut self) {
            // SAFETY: undoes this thread's impersonation.
            unsafe { windows_sys::Win32::Security::RevertToSelf() };
        }
    }

    /// Why opening `pid` as `ProcFs` does fails, or `None` where it opens.
    #[cfg(windows)]
    fn refused_opening(pid: u32) -> Option<std::io::Error> {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        };
        // SAFETY: OpenProcess takes no pointers; a non-null handle is closed at once.
        unsafe {
            let handle = OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                pid,
            );
            if !handle.is_null() {
                CloseHandle(handle);
            }
            handle.is_null().then(std::io::Error::last_os_error)
        }
    }

    /// A suspended child whose empty DACL refuses this thread opening it, while
    /// this thread impersonates a token without SeDebugPrivilege until the second drops.
    #[cfg(windows)]
    fn refusing_child() -> (Killed, Impersonating) {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::{ERROR_SUCCESS, HANDLE, LUID};
        use windows_sys::Win32::Security::Authorization::{SE_KERNEL_OBJECT, SetSecurityInfo};
        use windows_sys::Win32::Security::{
            ACL, ACL_REVISION, AdjustTokenPrivileges, DACL_SECURITY_INFORMATION, DuplicateTokenEx,
            InitializeAcl, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW,
            PROTECTED_DACL_SECURITY_INFORMATION, SE_DEBUG_NAME, SE_PRIVILEGE_REMOVED,
            SecurityImpersonation, TOKEN_ADJUST_PRIVILEGES, TOKEN_DUPLICATE, TOKEN_IMPERSONATE,
            TOKEN_PRIVILEGES, TOKEN_QUERY, TokenImpersonation,
        };
        use windows_sys::Win32::System::Threading::{
            GetCurrentProcess, OpenProcessToken, SetThreadToken,
        };

        let child = Killed(suspended_child(&["x"]));
        // An empty DACL grants no one anything; std's own handle keeps full access to kill it.
        // SAFETY: ACL is plain data, valid all zeroes.
        let mut empty: ACL = unsafe { std::mem::zeroed() };
        // SAFETY: `empty` is an ACL-sized buffer for the call to initialize.
        let ok = unsafe { InitializeAcl(&mut empty, size_of::<ACL>() as u32, ACL_REVISION) };
        assert_ne!(ok, 0, "{}", std::io::Error::last_os_error());
        // SAFETY: the child's handle is open, and `empty` outlives the call.
        let set = unsafe {
            SetSecurityInfo(
                child.0.as_raw_handle(),
                SE_KERNEL_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &empty,
                std::ptr::null(),
            )
        };
        assert_eq!(set, ERROR_SUCCESS);

        // SeDebugPrivilege opens any process whatever its DACL, and an elevated
        // runner holds it, so this thread drops it by impersonating a copy without it.
        let (mut token, mut copy): (HANDLE, HANDLE) = (std::ptr::null_mut(), std::ptr::null_mut());
        // SAFETY: OpenProcessToken writes only the out-pointer it is given.
        let opened = unsafe {
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_DUPLICATE | TOKEN_QUERY,
                &mut token,
            )
        };
        assert_ne!(opened, 0, "{}", std::io::Error::last_os_error());
        let token = Token(token);
        // SAFETY: as above, for DuplicateTokenEx; `token` is open.
        let duplicated = unsafe {
            DuplicateTokenEx(
                token.0,
                TOKEN_ADJUST_PRIVILEGES | TOKEN_IMPERSONATE | TOKEN_QUERY,
                std::ptr::null(),
                SecurityImpersonation,
                TokenImpersonation,
                &mut copy,
            )
        };
        assert_ne!(duplicated, 0, "{}", std::io::Error::last_os_error());
        let copy = Token(copy);
        let mut debug = LUID {
            LowPart: 0,
            HighPart: 0,
        };
        // SAFETY: LookupPrivilegeValueW writes only the LUID it is given.
        let found = unsafe { LookupPrivilegeValueW(std::ptr::null(), SE_DEBUG_NAME, &mut debug) };
        assert_ne!(found, 0, "{}", std::io::Error::last_os_error());
        let removed = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: debug,
                Attributes: SE_PRIVILEGE_REMOVED,
            }],
        };
        // SAFETY: `removed` holds the one privilege it counts; `copy` is open.
        // A token without the privilege succeeds with ERROR_NOT_ALL_ASSIGNED, which is fine.
        let ok = unsafe {
            AdjustTokenPrivileges(
                copy.0,
                0,
                &removed,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_ne!(ok, 0, "{}", std::io::Error::last_os_error());
        // SAFETY: a null thread means this one; `copy` is an impersonation token.
        let ok = unsafe { SetThreadToken(std::ptr::null(), copy.0) };
        assert_ne!(ok, 0, "{}", std::io::Error::last_os_error());
        (child, Impersonating { _token: copy })
    }

    #[test]
    #[cfg(windows)]
    fn a_process_that_refuses_access_reads_no_command_line() {
        use windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED;
        let (child, impersonating) = refusing_child();

        let refused = refused_opening(child.0.id());
        let read = ProcFs.cmdline(child.0.id());
        drop(impersonating);

        let refused = refused.expect("the child's empty DACL refuses opening it");
        assert_eq!(refused.raw_os_error(), Some(ERROR_ACCESS_DENIED as i32));
        assert_eq!(read, None);
    }

    #[test]
    #[cfg(windows)]
    fn every_listed_process_it_cannot_open_reads_no_command_line() {
        let listed = os::listed();

        assert!(!listed.is_empty());
        for (pid, _) in listed {
            let before = refused_opening(pid).and_then(|e| e.raw_os_error());
            let read = ProcFs.cmdline(pid);
            let after = refused_opening(pid).and_then(|e| e.raw_os_error());
            // A pid reused around the read may open only then, so both opens must be refused alike.
            if let Some(refused) = before
                && after == before
            {
                assert_eq!(read, None, "pid {pid}, refused with os error {refused}");
            }
        }
    }

    /// Points `child`'s process parameters, which hold its command line, at an
    /// unmapped address, so it still opens but the kernel can't read the line.
    #[cfg(all(windows, target_pointer_width = "64"))]
    fn unmap_parameters(child: &std::process::Child) {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Wdk::System::Threading::{
            NtQueryInformationProcess, ProcessBasicInformation,
        };
        use windows_sys::Win32::System::Diagnostics::Debug::WriteProcessMemory;
        use windows_sys::Win32::System::Threading::PROCESS_BASIC_INFORMATION;

        // SAFETY: PROCESS_BASIC_INFORMATION is plain data, valid all zeroes.
        let mut basic: PROCESS_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `basic` is the size the call is told it is; the child's handle is open.
        let status = unsafe {
            NtQueryInformationProcess(
                child.as_raw_handle(),
                ProcessBasicInformation,
                (&raw mut basic).cast(),
                std::mem::size_of::<PROCESS_BASIC_INFORMATION>() as u32,
                std::ptr::null_mut(),
            )
        };
        assert!(status >= 0, "{status:#x}");
        let unmapped = 0usize;
        // SAFETY: `unmapped` holds the bytes written, into the child's memory alone.
        let ok = unsafe {
            WriteProcessMemory(
                child.as_raw_handle(),
                (basic.PebBaseAddress as usize + os::PEB_PROCESS_PARAMETERS) as *const _,
                (&raw const unmapped).cast(),
                std::mem::size_of::<usize>(),
                std::ptr::null_mut(),
            )
        };
        assert_ne!(ok, 0, "{}", std::io::Error::last_os_error());
    }

    #[test]
    #[cfg(all(windows, target_pointer_width = "64"))]
    fn a_process_that_opens_but_cannot_be_queried_reads_no_command_line() {
        let child = Killed(suspended_child(&["x"]));
        assert!(ProcFs.cmdline(child.0.id()).is_some());

        unmap_parameters(&child.0);

        let refused = refused_opening(child.0.id());
        assert!(refused.is_none(), "{refused:?}");
        assert!(ProcFs.start(child.0.id()).is_some());
        assert_eq!(ProcFs.cmdline(child.0.id()), None);
    }

    #[test]
    #[cfg(windows)]
    fn a_process_that_refuses_access_is_dead_once_it_has_exited_though_a_handle_keeps_it() {
        let (mut child, impersonating) = refusing_child();
        child.0.kill().unwrap();
        child.0.wait().unwrap();

        let exited_alive = alive(child.0.id());
        drop(impersonating);

        assert!(!exited_alive);
    }

    #[test]
    #[cfg(windows)]
    fn a_process_that_refuses_access_counts_as_alive() {
        let (child, impersonating) = refusing_child();

        let refused_alive = alive(child.0.id());
        drop(impersonating);

        assert!(refused_alive);
    }

    #[test]
    #[cfg(windows)]
    fn a_process_that_refuses_access_counts_as_alive_when_its_handles_cannot_be_queried() {
        use windows_sys::Win32::Foundation::STATUS_INSUFFICIENT_RESOURCES;
        let (child, impersonating) = refusing_child();

        let mut queries = 0;
        let unqueried_alive = os::alive_by(
            child.0.id(),
            |_, _| {
                queries += 1;
                STATUS_INSUFFICIENT_RESOURCES
            },
            &Mutex::new(Unqueried::new()),
            Instant::now(),
        );
        drop(impersonating);

        assert!(unqueried_alive);
        assert_eq!(queries, 1);
    }

    #[test]
    #[cfg(windows)]
    fn a_process_that_refuses_access_is_dead_once_its_handle_query_has_failed_for_the_bound() {
        use windows_sys::Win32::Foundation::STATUS_INSUFFICIENT_RESOURCES;
        let (child, impersonating) = refusing_child();
        let unqueried = Mutex::new(Unqueried::new());
        let start = Instant::now();
        let mut queries = 0;

        let alive = [0, 1, 2].map(|halves| {
            os::alive_by(
                child.0.id(),
                |_, _| {
                    queries += 1;
                    STATUS_INSUFFICIENT_RESOURCES
                },
                &unqueried,
                start + UNQUERIED_BOUND / 2 * halves,
            )
        });
        drop(impersonating);

        assert_eq!(alive, [true, true, false]);
        assert_eq!(queries, 3);
    }

    #[test]
    fn a_pid_whose_query_keeps_failing_stops_counting_as_alive_at_the_bound() {
        let mut unqueried = Unqueried::new();
        let start = Instant::now();
        let half = UNQUERIED_BOUND / 2;
        let just = Duration::from_millis(1);

        assert!(unqueried.failed(7, start));
        assert!(unqueried.failed(7, start + half));
        assert!(unqueried.failed(8, start + half));
        assert!(unqueried.failed(7, start + UNQUERIED_BOUND - just));
        assert!(!unqueried.failed(7, start + UNQUERIED_BOUND));
        assert!(!unqueried.failed(7, start + UNQUERIED_BOUND + half));
        assert!(unqueried.failed(8, start + UNQUERIED_BOUND));
    }

    #[test]
    fn an_answered_query_starts_a_pids_bound_over() {
        let mut unqueried = Unqueried::new();
        let start = Instant::now();
        let half = UNQUERIED_BOUND / 2;

        assert!(unqueried.failed(7, start));
        unqueried.answered(7);
        assert!(unqueried.failed(7, start + half));
        assert!(unqueried.failed(7, start + UNQUERIED_BOUND));
        assert!(!unqueried.failed(7, start + UNQUERIED_BOUND + half));
    }

    #[test]
    fn failed_queries_further_apart_than_the_bound_do_not_add_up() {
        let mut unqueried = Unqueried::new();
        let start = Instant::now();
        let apart = UNQUERIED_BOUND + Duration::from_millis(1);

        assert!(unqueried.failed(7, start));
        assert!(unqueried.failed(7, start + apart));
        assert!(unqueried.failed(8, start + apart * 2));
        assert_eq!(unqueried.0.keys().collect::<Vec<_>>(), [&8]);
    }

    #[test]
    #[cfg(windows)]
    fn a_process_that_refuses_access_is_dead_without_handles_though_a_thread_is_still_listed() {
        use windows_sys::Win32::Foundation::STATUS_SUCCESS;
        use windows_sys::Win32::System::WindowsProgramming::SYSTEM_PROCESS_INFORMATION;
        let (child, impersonating) = refusing_child();
        let pid = child.0.id();

        let list_exiting = |buf: &mut [u64], _: &mut u32| {
            // SAFETY: SYSTEM_PROCESS_INFORMATION is plain data, valid all zeroes.
            let mut exiting: SYSTEM_PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
            exiting.UniqueProcessId = pid as usize as _;
            exiting.NumberOfThreads = 1;
            exiting.HandleCount = 0;
            assert!(size_of_val(buf) >= size_of_val(&exiting));
            // SAFETY: `buf` is aligned for the entry and, as just checked, holds it.
            unsafe {
                buf.as_mut_ptr()
                    .cast::<SYSTEM_PROCESS_INFORMATION>()
                    .write(exiting)
            };
            STATUS_SUCCESS
        };
        let exiting_alive = os::alive_by(
            pid,
            list_exiting,
            &Mutex::new(Unqueried::new()),
            Instant::now(),
        );
        drop(impersonating);

        assert!(!exiting_alive);
    }

    #[test]
    #[cfg(windows)]
    fn a_running_childs_argv_is_read_as_it_was_given() {
        let mut child = std::process::Command::new("ping")
            .args(["-n", "60", "-w", "1000", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();

        let args = ProcFs.cmdline(child.id());

        child.kill().unwrap();
        child.wait().unwrap();
        let args = args.unwrap();
        assert_eq!(
            args[1..],
            ["-n", "60", "-w", "1000", "127.0.0.1"],
            "{args:?}"
        );
        assert_eq!(ProcFs.cmdline(child.id()), None);
    }

    #[test]
    #[cfg(windows)]
    fn an_npm_claude_is_recognised_by_its_windows_paths() {
        let node = r"C:\Program Files\nodejs\node.exe";
        let cli = r"C:\Users\u\AppData\Roaming\npm\\node_modules\@anthropic-ai\claude-code\cli.js";
        let mut procs = FakeProcs::default();
        procs.add(1, node, 0, 10);
        procs.set_cmdline(1, &[node, cli, "--resume"]);
        procs.add(2, node, 0, 20);
        procs.set_cmdline(2, &[node, r"C:\Users\u\tools\watcher.js"]);

        assert!(is_claude(&procs, 1, Path::new(node)));
        assert!(!is_claude(&procs, 2, Path::new(node)));
    }

    #[test]
    #[cfg(windows)]
    fn an_npm_claudes_native_binary_is_recognised_by_its_windows_path() {
        let exe =
            r"C:\Users\u\AppData\Roaming\npm\node_modules\@anthropic-ai\claude-code\bin\claude.exe";

        assert!(is_claude(&FakeProcs::default(), 1, Path::new(exe)));
    }

    #[test]
    #[cfg(windows)]
    fn a_claude_run_from_its_platform_package_is_recognised_by_its_windows_path() {
        let exe = r"C:\Users\u\AppData\Roaming\npm\node_modules\@anthropic-ai\claude-code-win32-x64\claude.exe";

        assert!(is_claude(&FakeProcs::default(), 1, Path::new(exe)));
    }

    #[test]
    #[cfg(windows)]
    fn a_native_claude_and_herdr_are_recognised_by_their_windows_paths() {
        let procs = FakeProcs::default();
        let claude = Path::new(r"C:\Users\u\.local\share\claude\versions\2.1.316.exe");

        assert!(is_claude(&procs, 1, claude));
        assert!(is_herdr(Path::new(r"C:\Program Files\herdr\herdr.exe")));
        assert!(!is_herdr(Path::new(r"C:\tools\herdr-dev.exe")));
    }

    #[test]
    #[cfg(unix)]
    fn the_real_proc_reads_this_process() {
        let me = std::process::id();
        assert!(ProcFs.start(me).is_some());
        assert_eq!(ProcFs.parent(me), Some(std::os::unix::process::parent_id()));
        assert!(ProcFs.exe(me).is_some());
        assert!(ProcFs.cmdline(me).is_some_and(|args| !args.is_empty()));
        let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
        assert_eq!(ProcFs.resolve(me, "."), Some(cwd));
        assert_eq!(ProcFs.resolve(me, "/no/such/path"), None);
    }

    fn procargs2(argc: i32, exec: &str, rest: &[&str]) -> Vec<u8> {
        let mut buf = argc.to_ne_bytes().to_vec();
        buf.extend_from_slice(exec.as_bytes());
        buf.resize(4 + (exec.len() + 1).next_multiple_of(8), 0);
        for arg in rest {
            buf.extend_from_slice(arg.as_bytes());
            buf.push(0);
        }
        buf
    }

    #[test]
    fn procargs2_gives_argv_without_the_exec_path_or_environment() {
        let buf = procargs2(
            3,
            NODE,
            &["node", NPM_CLI, "--resume", "HOME=/Users/u", "TERM=xterm"],
        );
        assert_eq!(
            parse_procargs2(&buf),
            Some(vec!["node".into(), NPM_CLI.into(), "--resume".into()])
        );
    }

    #[test]
    fn procargs2_keeps_empty_args() {
        let args = ["foo", "", "broker", "lead-h", ""];
        assert_eq!(
            parse_procargs2(&procargs2(5, "/bin/foo", &args)),
            Some(args.map(String::from).to_vec())
        );
    }

    #[test]
    fn procargs2_keeps_an_empty_argv0_after_any_padding() {
        let rest = ["", "/bin/x", "broker", "lead-h"];
        for exec in (1..=16).map(|n| "x".repeat(n)) {
            assert_eq!(
                parse_procargs2(&procargs2(3, &exec, &rest)),
                Some(rest[..3].iter().map(|a| a.to_string()).collect()),
                "exec path of {} bytes",
                exec.len()
            );
        }
        assert_eq!(
            parse_procargs2(&procargs2(2, "/bin/x", &["", "", "HOME=/"])),
            Some(vec![String::new(); 2])
        );
    }

    #[test]
    #[cfg(unix)]
    fn a_childs_empty_args_are_read_as_it_was_given_them() {
        use std::os::unix::process::CommandExt;
        let args = ["", "-c", "echo up; read line", "", "broker", "lead-h", ""];
        let mut child = std::process::Command::new("sh")
            .arg0(args[0])
            .args(&args[1..])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        // spawn() can return before the kernel has recorded the child's argv.
        let mut up = [0; 3];
        std::io::Read::read_exact(child.stdout.as_mut().unwrap(), &mut up).unwrap();

        let read = ProcFs.cmdline(child.id());

        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(read.unwrap(), args);
    }

    #[test]
    fn a_node_whose_empty_arg_resolves_into_claude_code_is_not_claude() {
        let mut p = FakeProcs::pane();
        p.add(25, NODE, 20, 250);
        p.set_cmdline(25, &[NODE, "", ""]);
        p.link("", NPM_CLI);
        p.add(30, CLAUDE, 25, 300);
        assert!(is_top_level(&p, 30));
    }

    #[test]
    fn a_truncated_procargs2_is_unreadable() {
        assert_eq!(
            parse_procargs2(&procargs2(3, NODE, &["node", NPM_CLI])),
            None
        );
        assert_eq!(parse_procargs2(&procargs2(1, NODE, &[])), None);
        assert_eq!(parse_procargs2(&[1, 0]), None);
        assert_eq!(parse_procargs2(&procargs2(-1, NODE, &["node"])), None);
    }

    #[test]
    fn a_claude_under_the_pane_shell_is_top_level() {
        assert!(is_top_level(&FakeProcs::pane(), 30));
    }

    #[test]
    fn a_claude_nested_in_another_claude_is_not() {
        let mut p = FakeProcs::pane();
        p.add(40, "/bin/sh", 30, 400);
        p.add(50, CLAUDE, 40, 500);
        assert!(!is_top_level(&p, 50));
    }

    #[test]
    fn an_npm_claude_under_the_pane_shell_is_top_level() {
        let mut p = FakeProcs::pane();
        p.add_npm_claude(30, 20, 300);
        assert!(is_top_level(&p, 30));
    }

    #[test]
    fn an_npm_claude_nested_in_an_npm_claude_is_not() {
        let mut p = FakeProcs::pane();
        p.add_npm_claude(30, 20, 300);
        p.add(40, "/bin/sh", 30, 400);
        p.add_npm_claude(50, 40, 500);
        assert!(!is_top_level(&p, 50));
    }

    #[test]
    fn claudes_nested_across_install_kinds_are_not_top_level() {
        let mut native_in_npm = FakeProcs::pane();
        native_in_npm.add_npm_claude(30, 20, 300);
        native_in_npm.add(40, "/bin/sh", 30, 400);
        native_in_npm.add(50, CLAUDE, 40, 500);
        assert!(!is_top_level(&native_in_npm, 50));

        let mut npm_in_native = FakeProcs::pane();
        npm_in_native.add(40, "/bin/sh", 30, 400);
        npm_in_native.add_npm_claude(50, 40, 500);
        assert!(!is_top_level(&npm_in_native, 50));
    }

    #[test]
    fn a_plain_node_process_above_the_claude_does_not_nest_it() {
        let mut p = FakeProcs::pane();
        p.add(25, NODE, 20, 250);
        p.set_cmdline(25, &[NODE, "/home/u/tools/watcher.js"]);
        p.add(30, CLAUDE, 25, 300);
        assert!(is_top_level(&p, 30));

        p.0.remove(&25);
        p.add(25, "/usr/bin/nodejs", 20, 250);
        assert!(is_top_level(&p, 30));
    }

    /// npm's `bin/claude` is a symlink to the package's `cli.js`; a shebang
    /// launch puts the invoked path in argv.
    fn with_npm_bin_claude(p: &mut FakeProcs, pid: u32, parent: u32) {
        p.add(pid, NODE, parent, pid as u64 * 10);
        p.set_cmdline(pid, &["node", "/usr/local/bin/claude", "--resume", "x"]);
        p.link("/usr/local/bin/claude", NPM_CLI);
    }

    #[test]
    fn an_npm_claude_running_the_packages_native_binary_is_recognised() {
        let exe = "/usr/lib/node_modules/@anthropic-ai/claude-code/bin/claude.exe";
        let mut p = FakeProcs::pane();
        p.add(30, exe, 20, 300);

        assert!(is_claude(&p, 30, Path::new(exe)));
        assert!(is_top_level(&p, 30));
    }

    /// `node …/claude-code/cli-wrapper.cjs`, run by hand when postinstall
    /// didn't run or couldn't place the binary, spawns the platform package's
    /// native binary and waits on it.
    #[test]
    fn a_claude_run_from_its_platform_package_is_the_claude_not_its_node_wrapper() {
        let wrapper = "/usr/lib/node_modules/@anthropic-ai/claude-code/cli-wrapper.cjs";
        let native = "/usr/lib/node_modules/@anthropic-ai/claude-code-linux-x64/claude";
        let mut p = FakeProcs::default();
        p.add(10, "/usr/bin/herdr", 1, 100);
        p.add(20, "/bin/bash", 10, 200);
        p.add(25, NODE, 20, 250);
        p.set_cmdline(25, &["node", wrapper]);
        p.add(30, native, 25, 300);
        p.add(40, "/bin/sh", 30, 400);

        assert!(is_top_level(&p, 30));
        assert_eq!(
            nearest_claude(&p, &lineage(&p, 40)),
            Some(Process {
                pid: 30,
                start: 300
            })
        );
    }

    /// An npm update moves the old package aside to `.<name>-<hash>`,
    /// then deletes it, under the running Claude.
    #[test]
    fn a_platform_package_claude_replaced_while_running_is_still_the_claude() {
        let wrapper = "/usr/lib/node_modules/@anthropic-ai/claude-code/cli-wrapper.cjs";
        let native = "/usr/lib/node_modules/@anthropic-ai/.claude-code-KQvZwdgF/node_modules/\
                      @anthropic-ai/claude-code-linux-x64/claude (deleted)";
        let mut p = FakeProcs::default();
        p.add(10, "/usr/bin/herdr", 1, 100);
        p.add(20, "/bin/bash", 10, 200);
        p.add(25, NODE, 20, 250);
        p.set_cmdline(25, &["node", wrapper]);
        p.add(30, native, 25, 300);
        p.add(40, "/bin/sh", 30, 400);

        assert_eq!(
            nearest_claude(&p, &lineage(&p, 40)),
            Some(Process {
                pid: 30,
                start: 300
            })
        );
    }

    #[test]
    fn a_wrapper_whose_package_an_update_moved_aside_is_still_not_a_claude() {
        let retired = "/usr/lib/node_modules/@anthropic-ai/.claude-code-KQvZwdgF";
        let native = format!("{retired}/node_modules/@anthropic-ai/claude-code-linux-x64/claude");
        let mut p = FakeProcs::default();
        p.add(10, "/usr/bin/herdr", 1, 100);
        p.add(20, "/bin/bash", 10, 200);
        p.add(25, NODE, 20, 250);
        p.set_cmdline(25, &["node", "cli-wrapper.cjs"]);
        p.link("cli-wrapper.cjs", &format!("{retired}/cli-wrapper.cjs"));
        p.add(30, &native, 25, 300);

        assert!(!is_claude(&p, 25, Path::new(NODE)));
        assert!(is_top_level(&p, 30));
    }

    #[test]
    fn an_npm_claude_whose_package_an_update_moved_aside_is_still_claude() {
        let p = FakeProcs::default();
        let replaced = [
            "/usr/lib/node_modules/@anthropic-ai/.claude-code-KQvZwdgF/bin/claude.exe (deleted)",
            "/srv/app/node_modules/@anthropic-ai/.claude-code-Z7KuAYIT/bin/claude.exe (deleted)",
            "/srv/app/node_modules/@anthropic-ai/.claude-code-linux-x64-YaAfIIvo/claude (deleted)",
        ];
        let other = "/srv/app/node_modules/@anthropic-ai/.sdk-Z7KuAYIT/bin/claude.exe (deleted)";

        for exe in replaced {
            assert!(is_claude(&p, 1, Path::new(exe)), "{exe}");
        }
        assert!(!is_claude(&p, 1, Path::new(other)));
    }

    /// npm's retired names end in a hash of 8 ASCII letters and digits; any
    /// other dotted folder is someone else's copy.
    #[test]
    fn a_dotted_claude_code_folder_without_an_npm_hash_is_not_claude() {
        let p = FakeProcs::default();
        let others = [
            ".claude-code-backup/bin/claude.exe",
            ".claude-code-KQvZwdg/bin/claude.exe",
            ".claude-code-KQvZwdgFx/bin/claude.exe",
            ".claude-code-KQvZ_dgF/bin/claude.exe",
            ".claude-code-linux-x64-backup/claude",
        ];

        for other in others {
            let exe = format!("/usr/lib/node_modules/@anthropic-ai/{other}");
            assert!(!is_claude(&p, 1, Path::new(&exe)), "{exe}");
        }
    }

    #[test]
    fn only_the_claude_binary_of_a_platform_package_is_claude() {
        let p = FakeProcs::default();
        let musl = "/usr/lib/node_modules/@anthropic-ai/claude-code-linux-x64-musl/claude";
        let other = "/usr/lib/node_modules/@anthropic-ai/claude-code-linux-x64/rg";
        let unrelated = "/usr/lib/node_modules/@other/claude-code-linux-x64/claude";

        assert!(is_claude(&p, 1, Path::new(musl)));
        assert!(!is_claude(&p, 1, Path::new(other)));
        assert!(!is_claude(&p, 1, Path::new(unrelated)));
    }

    #[test]
    fn an_npm_claude_launched_through_its_bin_link_is_recognised() {
        let mut p = FakeProcs::pane();
        with_npm_bin_claude(&mut p, 30, 20);
        assert!(is_top_level(&p, 30));
        p.add(40, "/bin/sh", 30, 400);
        p.add(50, CLAUDE, 40, 500);
        assert!(!is_top_level(&p, 50));
    }

    #[test]
    fn a_node_script_resolving_outside_claude_code_is_not_claude() {
        let mut p = FakeProcs::pane();
        p.add(25, NODE, 20, 250);
        p.set_cmdline(25, &[NODE, "--inspect", "/usr/local/bin/tool"]);
        p.link("/usr/local/bin/tool", "/opt/tool/index.js");
        p.add(30, CLAUDE, 25, 300);
        assert!(is_top_level(&p, 30));
    }

    #[test]
    fn a_node_script_that_does_not_resolve_is_not_claude() {
        let mut p = FakeProcs::pane();
        p.add(25, NODE, 20, 250);
        p.set_cmdline(25, &[NODE, "/usr/local/bin/claude"]);
        p.add(30, CLAUDE, 25, 300);
        assert!(is_top_level(&p, 30));
    }

    #[test]
    fn a_herdr_binary_replaced_while_running_is_still_herdr() {
        let mut p = FakeProcs::pane();
        p.add(10, "/usr/bin/herdr (deleted)", 5, 100);
        p.add(5, CLAUDE, 1, 50);
        assert!(is_top_level(&p, 30));
    }

    #[test]
    fn a_walk_that_never_reaches_herdr_is_not_top_level() {
        let mut orphan = FakeProcs::default();
        orphan.add(50, CLAUDE, 1, 500);
        assert!(!is_top_level(&orphan, 50));

        let mut vanished = FakeProcs::pane();
        vanished.add(30, CLAUDE, 25, 300);
        assert!(!is_top_level(&vanished, 30));

        let mut no_exe = FakeProcs::pane();
        no_exe.0.remove(&20);
        no_exe.add(30, CLAUDE, 20, 300);
        assert!(!is_top_level(&no_exe, 30));
    }

    #[test]
    fn the_firing_claude_is_the_hooks_nearest_claude_whatever_claude_pid_says() {
        let mut p = FakeProcs::pane();
        p.add(35, "/bin/sh", 30, 350);
        p.add(36, "/usr/bin/loopherd", 35, 360);
        p.add(99, CLAUDE, 1, 900);
        for env in [None, Some("30"), Some("99"), Some("x")] {
            assert_eq!(claude_pid(&p, env, 36), Some(30), "{env:?}");
        }
    }

    #[test]
    fn a_claude_pid_naming_a_claude_farther_up_loses_to_the_nearer_one() {
        let p = FakeProcs::daemon_hosted();
        for env in [None, Some("30"), Some("40"), Some("99")] {
            assert_eq!(claude_pid(&p, env, 56), Some(50), "{env:?}");
        }
    }

    #[test]
    fn a_hook_with_no_claude_above_it_has_no_firing_claude() {
        let mut p = FakeProcs::pane();
        p.add(25, "/bin/sh", 20, 250);
        p.add(26, "/usr/bin/loopherd", 25, 260);
        assert_eq!(claude_pid(&p, None, 26), None);
        assert_eq!(claude_pid(&p, Some("30"), 26), None);

        let mut vanished = FakeProcs::default();
        vanished.add(26, "/usr/bin/loopherd", 25, 260);
        assert_eq!(claude_pid(&vanished, None, 26), None);
    }

    #[test]
    fn a_claude_pid_naming_a_nearer_ancestor_stands_in_for_claude() {
        let mut p = FakeProcs::pane();
        p.add(35, "/usr/bin/test-runner", 30, 350);
        p.add(36, "/usr/bin/loopherd", 35, 360);
        assert_eq!(claude_pid(&p, Some("35"), 36), Some(35));
        assert_eq!(claude_pid(&p, Some("36"), 36), Some(30));
    }

    #[test]
    fn a_claude_above_the_herdr_server_does_not_count() {
        let mut p = FakeProcs::pane();
        p.add(10, "/usr/bin/herdr", 5, 100);
        p.add(5, CLAUDE, 1, 50);
        assert!(is_top_level(&p, 30));
    }

    #[test]
    fn a_recorded_process_is_live_only_with_its_start_time() {
        let p = FakeProcs::pane();
        let at = |pid, start| Some(Process { pid, start });
        assert!(live(&p, at(30, 300)).is_some());
        assert!(live(&p, at(30, 301)).is_none());
        assert!(live(&p, at(31, 300)).is_none());
        assert!(live(&p, None).is_none());
    }

    #[cfg(windows)]
    const CONSOLE_REPORT: &str = "LOOPHERD_TEST_CONSOLE_REPORT";

    #[test]
    #[cfg(windows)]
    fn a_detached_start_inheriting_a_handle_shares_its_hidden_console_with_its_children() {
        use std::os::windows::io::AsHandle;
        use std::time::{Duration, Instant};
        let dir = tempfile::tempdir().unwrap();
        let report = dir.path().join("report");
        let handed = std::fs::File::create(dir.path().join("handed")).unwrap();
        let mut inner = std::process::Command::new(std::env::current_exe().unwrap());
        inner
            .args(["--exact", "process::tests::console_of_a_detached_start"])
            .env(CONSOLE_REPORT, &report);

        let child = spawn_detached_inheriting(&inner, handed.as_handle()).unwrap();

        let given_up = Instant::now() + Duration::from_secs(30);
        while child.running() {
            assert!(Instant::now() < given_up, "the child never exited");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            std::fs::read_to_string(&report).unwrap(),
            "alone on a hidden console its children share true"
        );
    }

    /// Run by the test above; elsewhere it has nothing to check.
    #[test]
    #[cfg(windows)]
    fn console_of_a_detached_start() {
        let Some(report) = std::env::var_os(CONSOLE_REPORT) else {
            return;
        };
        let hidden = alone_on_a_hidden_console_its_children_share();
        std::fs::write(
            report,
            format!("alone on a hidden console its children share {hidden}"),
        )
        .unwrap();
    }
}
