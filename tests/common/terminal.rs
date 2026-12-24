//! Types into a program run on a terminal by util-linux `script`.

use std::io::{ErrorKind, Write};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::time::Duration;

/// How long until `script` is left to send the end of input itself, should a
/// program throw away what was typed ahead, the Ctrl+D included.
const HELD_OPEN: Duration = Duration::from_secs(10);

/// Runs `script`, a util-linux `script` command, typing `typed` then Ctrl+D,
/// so a program that reads past `typed` finds the end of input. `script`'s own
/// stdin stays open until it exits: at its end `script` sleeps up to 2s for
/// the program to read everything typed, even one that has already exited.
pub fn output_typing(script: &mut Command, typed: &str) -> Output {
    let mut child = script
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    match stdin.write_all(format!("{typed}\x04").as_bytes()) {
        // The program exited before it read anything.
        Err(e) if e.kind() == ErrorKind::BrokenPipe => {}
        result => result.unwrap(),
    }
    let (exited, exit) = mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let _ = exit.recv_timeout(HELD_OPEN);
        drop(stdin);
    });
    let out = child.wait_with_output().unwrap();
    drop(exited);
    holder.join().unwrap();
    out
}
