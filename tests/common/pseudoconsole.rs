//! Runs a program in a console window of its own, as a person's terminal
//! would, through Windows's pseudoconsole.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::process::Command;
use std::time::Duration;

use windows_sys::Win32::Foundation::{INVALID_HANDLE_VALUE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Console::{COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, InitializeProcThreadAttributeList,
    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOEXW,
    TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
};

pub struct Ran {
    /// None when it was still running at the limit, and was stopped.
    pub exit_code: Option<u32>,
    pub shown: String,
}

/// Runs `command` with `typed` waiting in the console's input. Its arguments
/// are passed unquoted, so none may hold a space or a quote.
pub fn run(command: &Command, typed: &str, limit: Duration) -> Ran {
    let (console_reads, mut keyboard) = pipe();
    let (mut screen, console_writes) = pipe();
    let console = open_console(&console_reads, &console_writes);
    let process = spawn_on(console, command);
    drop((console_reads, console_writes));
    // Closing the console waits until its last output is read.
    let reader = std::thread::spawn(move || {
        let mut shown = vec![];
        let _ = screen.read_to_end(&mut shown);
        String::from_utf8_lossy(&shown).into_owned()
    });
    keyboard.write_all(typed.as_bytes()).unwrap();
    let exit_code = wait_or_stop(&process, limit);
    // SAFETY: made by open_console, and closed only here.
    unsafe { ClosePseudoConsole(console) };
    Ran {
        exit_code,
        shown: reader.join().unwrap(),
    }
}

fn pipe() -> (File, File) {
    let (mut read, mut write) = (std::ptr::null_mut(), std::ptr::null_mut());
    // SAFETY: both point at live handles to fill.
    let made = unsafe { CreatePipe(&mut read, &mut write, std::ptr::null(), 0) };
    assert_ne!(made, 0, "{}", std::io::Error::last_os_error());
    // SAFETY: CreatePipe returned both for this process to own.
    unsafe { (File::from_raw_handle(read), File::from_raw_handle(write)) }
}

fn open_console(input: &File, output: &File) -> HPCON {
    let wide_enough_not_to_wrap = COORD { X: 400, Y: 50 };
    let mut console: HPCON = 0;
    // SAFETY: both pipe ends are open for the call, which duplicates them.
    let result = unsafe {
        CreatePseudoConsole(
            wide_enough_not_to_wrap,
            input.as_raw_handle(),
            output.as_raw_handle(),
            0,
            &mut console,
        )
    };
    assert_eq!(result, 0, "CreatePseudoConsole failed: {result:#x}");
    console
}

fn spawn_on(console: HPCON, command: &Command) -> OwnedHandle {
    let program = wide(command.get_program());
    let mut line = wide(&command_line(command));
    let environment = environment_block(command);
    let mut size = 0;
    // SAFETY: a null list only asks for the size it needs.
    unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size) };
    let mut buffer = vec![0u64; size.div_ceil(8)];
    // SAFETY: plain data, valid all zeroes.
    let mut startup: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    startup.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
    // Without these the child takes this process's redirected stdio, not the console's.
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = INVALID_HANDLE_VALUE;
    startup.StartupInfo.hStdOutput = INVALID_HANDLE_VALUE;
    startup.StartupInfo.hStdError = INVALID_HANDLE_VALUE;
    startup.lpAttributeList = buffer.as_mut_ptr().cast();
    // SAFETY: plain data, valid all zeroes.
    let mut info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: `buffer` holds the `size` bytes asked for, and every pointer is to
    // a live, nul-terminated buffer or struct above. This attribute's value is
    // the console handle itself, not a pointer to it.
    let created = unsafe {
        InitializeProcThreadAttributeList(startup.lpAttributeList, 1, 0, &mut size) != 0
            && UpdateProcThreadAttribute(
                startup.lpAttributeList,
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                console as *const _,
                std::mem::size_of::<HPCON>(),
                std::ptr::null_mut(),
                std::ptr::null(),
            ) != 0
            && CreateProcessW(
                program.as_ptr(),
                line.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
                environment.as_ptr().cast(),
                std::ptr::null(),
                &startup.StartupInfo,
                &mut info,
            ) != 0
    };
    assert!(created, "{}", std::io::Error::last_os_error());
    // SAFETY: the list was initialized above; CreateProcessW returned both
    // handles for this process to own.
    unsafe {
        DeleteProcThreadAttributeList(startup.lpAttributeList);
        drop(OwnedHandle::from_raw_handle(info.hThread));
        OwnedHandle::from_raw_handle(info.hProcess)
    }
}

fn wait_or_stop(process: &OwnedHandle, limit: Duration) -> Option<u32> {
    let handle = process.as_raw_handle();
    let mut code = 0;
    // SAFETY: `process` keeps the handle open for every call.
    unsafe {
        if WaitForSingleObject(handle, limit.as_millis() as u32) != WAIT_OBJECT_0 {
            TerminateProcess(handle, 1);
            return None;
        }
        assert_ne!(GetExitCodeProcess(handle, &mut code), 0);
    }
    Some(code)
}

fn command_line(command: &Command) -> OsString {
    let mut line = OsString::from("\"");
    line.push(command.get_program());
    line.push("\"");
    for arg in command.get_args() {
        line.push(" ");
        line.push(arg);
    }
    line
}

fn environment_block(command: &Command) -> Vec<u16> {
    let changed: Vec<_> = command.get_envs().collect();
    let kept = std::env::vars_os().filter(|(name, _)| {
        !changed
            .iter()
            .any(|(other, _)| other.eq_ignore_ascii_case(name))
    });
    let set = changed
        .iter()
        .filter_map(|(name, value)| Some((name.to_os_string(), value.as_ref()?.to_os_string())));
    let mut block = vec![];
    for (name, value) in kept.chain(set) {
        block.extend(name.encode_wide());
        block.push(u16::from(b'='));
        block.extend(wide(&value));
    }
    block.push(0);
    block
}

fn wide(text: &OsStr) -> Vec<u16> {
    text.encode_wide().chain([0]).collect()
}
