//! loopherd starts with its full command set whatever stack the platform gives
//! the main thread (D440).

use std::process::{Command, Output};

mod no_herdr;

fn assert_lists_the_commands(out: &Output) {
    assert!(out.status.success(), "{out:?}");
    let help = String::from_utf8_lossy(&out.stdout);
    assert!(help.contains("Usage: loopherd"), "{help}");
    assert!(help.contains("\n  spawn "), "{help}");
}

#[test]
fn starts_on_the_platforms_own_main_stack() {
    let out = Command::new(env!("CARGO_BIN_EXE_loopherd"))
        .arg("--help")
        .output()
        .unwrap();
    assert_lists_the_commands(&out);
}

#[cfg(unix)]
#[test]
fn starts_on_a_main_stack_as_small_as_windows_gives() {
    let out = Command::new("sh")
        .args(["-c", "ulimit -S -s 1024 && exec \"$0\" --help"])
        .arg(env!("CARGO_BIN_EXE_loopherd"))
        .output()
        .unwrap();
    assert_lists_the_commands(&out);
}
