//! Ctrl+Break on another process's console, as a program running there could raise it.

use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use windows_sys::Win32::System::Console::{
    AttachConsole, CTRL_BREAK_EVENT, FreeConsole, GenerateConsoleCtrlEvent, SetConsoleCtrlHandler,
};

const ON_THE_CONSOLE_OF: &str = "LOOPHERD_TEST_BREAK_ON_THE_CONSOLE_OF";
static ARRIVED: AtomicBool = AtomicBool::new(false);

/// From a process of its own, as a process has one console at a time.
pub fn break_on_the_console_of(pid: u32) {
    let sent = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "ctrl_break::sent_to_a_console", "--nocapture"])
        .env(ON_THE_CONSOLE_OF, pid.to_string())
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&sent.stdout);
    assert!(sent.status.success(), "{sent:?}");
    assert!(said.contains("1 passed"), "{said}");
}

/// Run by [`break_on_the_console_of`]; elsewhere it has nothing to send.
#[test]
fn sent_to_a_console() {
    let Ok(pid) = std::env::var(ON_THE_CONSOLE_OF) else {
        return;
    };
    let pid = pid.parse().unwrap();
    // SAFETY: none takes a pointer but the handler, which only stores an atomic.
    unsafe {
        FreeConsole();
        let attached = AttachConsole(pid);
        assert_ne!(attached, 0, "{}", std::io::Error::last_os_error());
        assert_ne!(SetConsoleCtrlHandler(Some(arrived), 1), 0);
        let sent = GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, 0);
        assert_ne!(sent, 0, "{}", std::io::Error::last_os_error());
    }
    let given_up = Instant::now() + Duration::from_secs(10);
    while !ARRIVED.load(Ordering::SeqCst) {
        assert!(Instant::now() < given_up, "the event never arrived");
        std::thread::sleep(Duration::from_millis(10));
    }
}

unsafe extern "system" fn arrived(_: u32) -> windows_sys::core::BOOL {
    ARRIVED.store(true, Ordering::SeqCst);
    1
}
