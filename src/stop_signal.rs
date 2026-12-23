//! Turns a request to stop (SIGINT or SIGTERM, or Ctrl+C or Ctrl+Break on a
//! Windows console) into a flag a loop checks, so it can stop between steps;
//! or, for a broker or a restart waiter on a console of its own, into nothing.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use anyhow::Result;

static STOP: OnceLock<Arc<AtomicBool>> = OnceLock::new();

/// Sets `stop` instead of ending the process on the next request to stop; once per process.
pub fn catch(stop: Arc<AtomicBool>) -> Result<()> {
    if STOP.set(stop).is_err() {
        anyhow::bail!("stop signals are already caught");
    }
    install()
}

fn raise() {
    if let Some(stop) = STOP.get() {
        stop.store(true, Ordering::SeqCst);
    }
}

#[cfg(unix)]
extern "C" fn on_signal(_: libc::c_int) {
    raise();
}

#[cfg(unix)]
fn install() -> Result<()> {
    for signal in [libc::SIGINT, libc::SIGTERM] {
        // SAFETY: a zeroed sigaction is valid, and the handler only stores an atomic.
        let failed = unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_signal as *const () as libc::sighandler_t;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(signal, &action, std::ptr::null_mut()) != 0
        };
        if failed {
            anyhow::bail!("catch signal {signal}: {}", std::io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(windows)]
unsafe extern "system" fn on_console(event: u32) -> windows_sys::core::BOOL {
    use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT};
    match event {
        CTRL_C_EVENT | CTRL_BREAK_EVENT => {
            raise();
            1
        }
        _ => 0,
    }
}

#[cfg(windows)]
fn install() -> Result<()> {
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
    // SAFETY: the handler only stores an atomic.
    if unsafe { SetConsoleCtrlHandler(Some(on_console), 1) } == 0 {
        anyhow::bail!("catch Ctrl+C: {}", std::io::Error::last_os_error());
    }
    Ok(())
}

/// Keeps Ctrl+C and Ctrl+Break from ending this process when it starts alone
/// on its console, as a detached broker or restart waiter does: only a console
/// program it runs could send them. On a console it shares, as a terminal's,
/// they still end it.
#[cfg(windows)]
pub fn ignore_on_a_console_of_its_own() -> Result<()> {
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
    if !crate::process::alone_on_its_console() {
        return Ok(());
    }
    // SAFETY: the handler touches no memory.
    if unsafe { SetConsoleCtrlHandler(Some(swallow), 1) } == 0 {
        anyhow::bail!("ignore Ctrl+Break: {}", std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(windows)]
unsafe extern "system" fn swallow(event: u32) -> windows_sys::core::BOOL {
    use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT};
    matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT).into()
}
