//! `loopherd view --beside-shepherd` against a `herdr` stub on PATH that logs
//! each call and answers it, with a socket standing in for herdr's.

mod fakes;
mod no_herdr;

use fakes::executable;
use interprocess::local_socket::{GenericFilePath, ListenerOptions, ToFsName, prelude::*};
use std::ffi::OsString;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;

/// How the stub `herdr` answers for a stacked view split off `w1:p1`, in
/// tab `w1:t1`, where the human had `w1:p3` focused.
struct Answers {
    /// The tab the human sees.
    visible_tab: &'static str,
    /// `plugin pane open`'s `.result`.
    opened: &'static str,
    swap_changed: bool,
    /// The pane the human's client has focused, as `pane list` marks it.
    human: &'static str,
}

impl Default for Answers {
    fn default() -> Answers {
        Answers {
            visible_tab: "w1:t1",
            opened: r#"{"plugin_pane":{"pane":{"pane_id":"w1:p2"}}}"#,
            swap_changed: true,
            human: "w1:p3",
        }
    }
}

fn stub(bin: &Path, answers: &Answers) {
    let Answers {
        visible_tab,
        opened,
        swap_changed,
        human,
    } = answers;
    let human_tab = human.replace(":p", ":t");
    let human_ws = human.split(':').next().unwrap();
    let script = format!(
        r#"#!/bin/sh
echo "$*" >> "$HOME/calls"
case "$1 $2" in
  "pane get") echo '{{"result":{{"pane":{{"pane_id":"w1:p1","tab_id":"w1:t1","workspace_id":"w1"}}}}}}' ;;
  "pane list") echo '{{"result":{{"panes":[{{"pane_id":"{human}","tab_id":"{human_tab}","workspace_id":"{human_ws}","focused":true}}]}}}}' ;;
  "workspace list") echo '{{"result":{{"workspaces":[{{"focused":true,"active_tab_id":"{visible_tab}"}}]}}}}' ;;
  "plugin pane") echo '{{"result":{opened}}}' ;;
  "pane layout") echo '{{"result":{{"layout":{{"focused_pane_id":"w1:p3"}}}}}}' ;;
  "pane swap") echo '{{"result":{{"swap":{{"changed":{swap_changed},"reason":"not_found"}}}}}}' ;;
  *) echo '{{"result":{{}}}}' ;;
esac
"#
    );
    executable(&bin.join("herdr"), script);
}

/// Answers every request on `socket` with an empty success, sending each
/// request line to the returned channel.
fn herdr_socket(socket: &Path) -> mpsc::Receiver<String> {
    // herdr serves a named pipe on Windows, where `socket` only names it.
    let name = if cfg!(windows) {
        let mut pipe = OsString::from(r"\\.\pipe\");
        pipe.push(socket);
        pipe
    } else {
        socket.into()
    };
    let name = name.to_fs_name::<GenericFilePath>().unwrap();
    let listener = ListenerOptions::new().name(name).create_sync().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { break };
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            // Record before replying: the reply lets loopherd exit, and the
            // test drains the channel as soon as it does.
            let _ = tx.send(line);
            let _ = writeln!(&stream, r#"{{"id":"x","result":{{}}}}"#);
        }
    });
    rx
}

/// Where the fake herdr listens in `dir`, and what must stay open while the
/// path is used. On Linux the path goes through an open descriptor of `dir`, so
/// a long `TMPDIR` doesn't push it past the 108 bytes of `sun_path`; it names
/// this process by pid, since the loopherd under test opens it too.
fn socket_in(dir: &Path) -> (PathBuf, Option<File>) {
    #[cfg(target_os = "linux")]
    let (dir, open) = {
        use std::os::fd::AsRawFd;
        let open = File::open(dir).unwrap();
        let fd = open.as_raw_fd();
        let dir = PathBuf::from(format!("/proc/{}/fd/{fd}", std::process::id()));
        (dir, Some(open))
    };
    #[cfg(not(target_os = "linux"))]
    let open = None;
    (dir.join("herdr.sock"), open)
}

struct Run {
    stdout: String,
    calls: Vec<String>,
    socket: Vec<String>,
}

fn view_beside_shepherd(answers: Answers) -> Run {
    view_beside_shepherd_under(&std::env::temp_dir(), answers)
}

/// [`view_beside_shepherd`] with its home made under `tmp`.
fn view_beside_shepherd_under(tmp: &Path, answers: Answers) -> Run {
    let home = tempfile::tempdir_in(tmp).unwrap();
    let bin = home.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    stub(&bin, &answers);
    let config = home.path().join("config");
    std::fs::create_dir(&config).unwrap();
    std::fs::write(config.join("config.toml"), "[view]\nlayout = \"stacked\"\n").unwrap();
    let (socket, _open) = socket_in(home.path());
    let requests = herdr_socket(&socket);

    let out = Command::new(env!("CARGO_BIN_EXE_loopherd"))
        .args(["view", "--beside-shepherd"])
        .env_clear()
        .envs(fakes::base_env())
        .env("PATH", fakes::path_with([bin]))
        .env("HOME", home.path())
        .env("XDG_STATE_HOME", home.path().join("state"))
        .env("LOOPHERD_CONFIG_DIR", &config)
        .env("HERDR_SOCKET_PATH", &socket)
        .env("HERDR_PANE_ID", "w1:p1")
        .output()
        .unwrap();

    assert!(out.status.success(), "{out:?}");
    let calls = std::fs::read_to_string(home.path().join("calls")).unwrap();
    Run {
        stdout: String::from_utf8(out.stdout).unwrap(),
        calls: calls.lines().map(String::from).collect(),
        socket: requests.try_iter().collect(),
    }
}

fn layout_calls(calls: &[String]) -> Vec<&str> {
    calls
        .iter()
        .map(String::as_str)
        .filter(|c| {
            ["plugin pane open", "pane swap", "pane resize", "pane close"]
                .iter()
                .any(|p| c.starts_with(p))
        })
        .collect()
}

#[test]
fn a_stacked_view_splits_down_swaps_up_shrinks_toward_itself_and_refocuses_by_id() {
    let run = view_beside_shepherd(Answers::default());

    let calls = layout_calls(&run.calls);
    assert_eq!(calls.len(), 3, "{calls:#?}");
    assert!(
        calls[0].contains("--target-pane w1:p1 --direction down --no-focus"),
        "{}",
        calls[0]
    );
    assert_eq!(
        calls[1],
        "pane swap --source-pane w1:p1 --target-pane w1:p2"
    );
    assert_eq!(
        calls[2],
        "pane resize --pane w1:p1 --direction up --amount 0.09999999999999998"
    );
    assert_eq!(run.socket.len(), 1, "{:?}", run.socket);
    let focus: serde_json::Value = serde_json::from_str(&run.socket[0]).unwrap();
    assert_eq!(focus["method"], "pane.focus");
    assert_eq!(focus["params"]["pane_id"], "w1:p3");
    assert!(
        run.stdout.starts_with("opened the view beside pane w1:p1"),
        "{}",
        run.stdout
    );
}

#[cfg(target_os = "linux")]
#[test]
fn the_view_reaches_a_fake_herdr_under_a_temp_dir_longer_than_sun_path() {
    let root = tempfile::tempdir().unwrap();
    let tmp = root.path().join("x".repeat(160));
    std::fs::create_dir(&tmp).unwrap();

    let run = view_beside_shepherd_under(&tmp, Answers::default());

    assert_eq!(run.socket.len(), 1, "{:?}", run.socket);
}

#[test]
fn a_stacked_view_split_unfocused_hands_focus_back_to_the_humans_pane_last() {
    let run = view_beside_shepherd(Answers {
        human: "w9:p9",
        ..Answers::default()
    });

    let focused: Vec<String> = run
        .socket
        .iter()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|req| req["method"] == "pane.focus")
        .map(|req| req["params"]["pane_id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(focused, ["w1:p3", "w9:p9"]);
}

#[test]
fn a_swap_herdr_answers_unchanged_closes_the_split_and_says_so_in_the_popup() {
    let run = view_beside_shepherd(Answers {
        swap_changed: false,
        ..Answers::default()
    });

    let calls = layout_calls(&run.calls);
    assert_eq!(calls.len(), 4, "{calls:#?}");
    assert_eq!(calls[2], "pane close w1:p2");
    assert!(
        !calls[3].contains("--placement"),
        "a popup takes no placement: {}",
        calls[3]
    );
    assert!(calls[3].contains("not_found"), "{}", calls[3]);
    assert!(
        run.stdout.starts_with("opened the view in the popup:") && run.stdout.contains("not_found"),
        "{}",
        run.stdout
    );
}

#[test]
fn a_stacked_view_off_screen_swaps_itself_up_so_herdr_focuses_it() {
    let run = view_beside_shepherd(Answers {
        visible_tab: "w1:t9",
        ..Answers::default()
    });

    let calls = layout_calls(&run.calls);
    assert_eq!(calls.len(), 3, "{calls:#?}");
    assert!(
        calls[0].contains("--direction down --focus"),
        "{}",
        calls[0]
    );
    assert_eq!(
        calls[1],
        "pane swap --source-pane w1:p2 --target-pane w1:p1"
    );
    assert_eq!(run.socket, Vec::<String>::new());
    assert!(
        run.stdout
            .starts_with("opened and focused the view beside pane w1:p1"),
        "{}",
        run.stdout
    );
}

#[test]
fn a_view_herdr_names_no_pane_for_stays_unswapped_takes_its_share_and_says_why() {
    let run = view_beside_shepherd(Answers {
        opened: "{}",
        ..Answers::default()
    });

    let calls = layout_calls(&run.calls);
    assert_eq!(calls.len(), 2, "{calls:#?}");
    assert_eq!(
        calls[1],
        "pane resize --pane w1:p1 --direction down --amount 0.09999999999999998"
    );
    assert_eq!(
        run.stdout,
        "opened the view on herdr's side, not the layout's \
         (parse herdr plugin pane open output: invalid type: null, expected a string), \
         beside pane w1:p1: no shepherd recorded yet; its first handoff records its pane\n"
    );
}

#[test]
fn an_unswapped_view_off_screen_says_it_was_focused() {
    let run = view_beside_shepherd(Answers {
        visible_tab: "w1:t9",
        opened: "{}",
        ..Answers::default()
    });

    assert!(
        run.stdout
            .starts_with("opened and focused the view on herdr's side, not the layout's ("),
        "{}",
        run.stdout
    );
}
