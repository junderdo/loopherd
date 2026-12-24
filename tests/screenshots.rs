//! `scripts/screenshots`, run against stubs of what it drives, so no test
//! reaches a real herdr, tmux or Chromium, and the fixtures it stages.

#![cfg(unix)]

mod fakes;

use fakes::executable;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const REPO: &str = env!("CARGO_MANIFEST_DIR");

/// A herdr whose server never opens a workspace, logging its calls.
const HERDR: &str = r#"#!/bin/sh
echo "herdr $*" >>"$CALLS"
socket=$XDG_CONFIG_HOME/herdr/sessions/loopherd-screenshots/herdr.sock
case "$*" in
  *" server") touch "$CALLS.up"; while [ -e "$CALLS.up" ]; do sleep 0.05; done ;;
  "server stop") rm "$CALLS.up" ;;
  *status) [ -e "$CALLS.up" ] && state=running || state='not running'
    printf '  status: %s\n  socket: %s\n' "$state" "$socket" ;;
  *) echo "no workspace today" >&2; exit 1 ;;
esac
"#;

/// `scripts/screenshots <args>` with only `stubs`, Python and the shell's
/// basics on `PATH`, under a home of its own.
fn command(home: &Path, stubs: &[(&str, String)], args: &[&str]) -> Command {
    let bin = home.join("bin");
    fs::create_dir(&bin).unwrap();
    for tool in ["env", "python3", "sh", "sleep", "touch", "rm"] {
        let found = std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|dir| dir.join(tool))
            .find(|path| path.is_file())
            .unwrap_or_else(|| panic!("no {tool} on PATH"));
        std::os::unix::fs::symlink(found, bin.join(tool)).unwrap();
    }
    for (name, script) in stubs {
        executable(&bin.join(name), script);
    }
    let mut command = Command::new(format!("{REPO}/scripts/screenshots"));
    command
        .args(args)
        .env_clear()
        .env("PATH", &bin)
        .env("HOME", home);
    command
}

fn screenshots(home: &Path, stubs: &[(&str, String)], args: &[&str]) -> Output {
    command(home, stubs, args).output().unwrap()
}

/// Stubs of every dependency, their calls logged to `calls`, with `herdr` as given.
fn stubs(calls: &Path, herdr: &str) -> Vec<(&'static str, String)> {
    let logged = |script: &str| {
        let set = format!("#!/bin/sh\nCALLS='{}'\n", calls.display());
        script.replacen("#!/bin/sh\n", &set, 1)
    };
    let built = r#"{"executable": "/nonexistent/loopherd", "target": {"name": "loopherd"}}"#;
    vec![
        ("herdr", logged(herdr)),
        ("tmux", logged("#!/bin/sh\necho \"tmux $*\" >>\"$CALLS\"\n")),
        ("cargo", format!("#!/bin/sh\necho '{built}'\n")),
        ("chromium", "#!/bin/sh\nexit 1\n".into()),
        ("git", "#!/bin/sh\nexit 1\n".into()),
    ]
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn each_missing_dependency_is_named_with_its_install_before_anything_starts() {
    let home = tempfile::tempdir().unwrap();
    let calls = home.path().join("calls");
    let herdr = stubs(&calls, HERDR).remove(0);
    let out = screenshots(home.path(), &[herdr], &["--out", "shots"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let err = stderr(&out);
    for named in ["tmux: sudo apt install", "Chromium: npx playwright install"] {
        assert!(err.contains(named), "{err}");
    }
    assert!(!err.contains("herdr:"), "{err}");
    assert!(!calls.exists(), "{}", fs::read_to_string(&calls).unwrap());
}

#[test]
fn it_refuses_a_herdr_that_targets_the_live_socket() {
    let home = tempfile::tempdir().unwrap();
    let calls = home.path().join("calls");
    let live = home.path().join(".config/herdr/herdr.sock");
    let herdr = format!(
        "#!/bin/sh\necho \"herdr $*\" >>\"$CALLS\"\nprintf '  status: running\\n  socket: {}\\n'\n",
        live.display()
    );
    let out = screenshots(home.path(), &stubs(&calls, &herdr), &["--out", "shots"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(stderr(&out).contains("live session's socket"), "{out:?}");
    assert_eq!(
        fs::read_to_string(&calls).unwrap(),
        "herdr --session loopherd-screenshots status\n"
    );
}

#[test]
fn a_failed_run_stops_its_own_herdr_session_and_tmux_server() {
    let home = tempfile::tempdir().unwrap();
    let calls = home.path().join("calls");
    let out = screenshots(home.path(), &stubs(&calls, HERDR), &["--out", "shots"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(stderr(&out).contains("no workspace today"), "{out:?}");
    let calls = fs::read_to_string(&calls).unwrap();
    assert!(calls.contains("herdr server stop\n"), "{calls}");
    let tmux: Vec<_> = calls.lines().filter(|l| l.starts_with("tmux")).collect();
    assert!(tmux.iter().any(|l| l.ends_with("kill-server")), "{calls}");
    for call in tmux {
        let socket = call.split(' ').skip_while(|a| *a != "-S").nth(1).unwrap();
        let root = Path::new(socket).parent().unwrap();
        assert!(!root.exists(), "{} was left behind", root.display());
    }
}

/// Waits for the script to have made a call containing `call`.
fn called(calls: &Path, call: &str) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !fs::read_to_string(calls).is_ok_and(|made| made.contains(call)) {
        assert!(Instant::now() < deadline, "no `{call}` in {calls:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_signal_during_the_cleanup_does_not_cut_it_short() {
    use libc::{SIGHUP, SIGINT, SIGTERM};
    // The signal that ends the run, if the run doesn't fail by itself, and
    // the one that arrives while tmux's kill-server is still running.
    for (first, second) in [
        (Some(SIGHUP), SIGHUP),
        (Some(SIGTERM), SIGTERM),
        (Some(SIGINT), SIGINT),
        (Some(SIGHUP), SIGTERM),
        (None, SIGINT),
        (None, SIGHUP),
    ] {
        let home = tempfile::tempdir().unwrap();
        let calls = home.path().join("calls");
        let herdr = match first {
            Some(_) => HERDR.replace("*) echo", "*) exec sleep 30; echo"),
            None => HERDR.into(),
        };
        let mut stubs = stubs(&calls, &herdr);
        let tmux = &mut stubs
            .iter_mut()
            .find(|(name, _)| *name == "tmux")
            .unwrap()
            .1;
        tmux.push_str("sleep 0.5\n");
        let script = command(home.path(), &stubs, &["--out", "shots"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let send = |signal| unsafe { libc::kill(script.id() as i32, signal) };
        if let Some(first) = first {
            called(&calls, "herdr workspace create");
            send(first);
        }
        called(&calls, "kill-server");
        send(second);
        let out = script.wait_with_output().unwrap();
        let case = format!("{first:?} then {second}: {out:?}");
        assert_eq!(
            out.status.code(),
            Some(first.map_or(1, |n| 128 + n)),
            "{case}"
        );
        let made = fs::read_to_string(&calls).unwrap();
        assert!(made.contains("herdr server stop\n"), "{case}\n{made}");
        assert!(!home.path().join("calls.up").exists(), "{case}\n{made}");
        let socket = made.split(' ').skip_while(|a| *a != "-S").nth(1).unwrap();
        let root = Path::new(socket).parent().unwrap();
        assert!(!root.exists(), "{case}: {} was left", root.display());
    }
}

#[test]
fn it_renders_every_theme_the_view_has() {
    let script = fs::read_to_string(format!("{REPO}/scripts/screenshots")).unwrap();
    let source = fs::read_to_string(format!("{REPO}/src/tui/theme.rs")).unwrap();
    let names = source.split_once("fn name(self)").unwrap().1;
    let names = names.split_once("/// ").unwrap().0;
    let names: Vec<_> = names
        .lines()
        .filter_map(|l| l.trim().strip_prefix("Palette::")?.split('"').nth(1))
        .collect();
    assert!(names.len() >= 3, "{names:?}");
    let themes = format!("THEMES = {names:?}");
    assert!(
        script.contains(&themes),
        "scripts/screenshots lacks {themes}"
    );
}

fn files(dir: &Path) -> Vec<PathBuf> {
    let entries = fs::read_dir(dir).unwrap().map(|e| e.unwrap().path());
    entries
        .flat_map(|path| match path.is_dir() {
            true => files(&path),
            false => vec![path],
        })
        .collect()
}

#[test]
fn the_fixtures_hold_no_private_path_address_token_or_foreign_url() {
    let fixtures = files(&Path::new(REPO).join("tests/fixtures/screenshots"));
    assert!(fixtures.len() > 5, "{fixtures:?}");
    for path in fixtures {
        let text = fs::read_to_string(&path).unwrap();
        for private in [
            "/home/",
            "/Users/",
            "/root/",
            "@",
            "ghp_",
            "gho_",
            "github_pat_",
            "sk-",
            "trello",
        ] {
            assert!(
                !text.to_lowercase().contains(private),
                "{private} in {path:?}"
            );
        }
        for host in ["github.com/", "https://", "http://"] {
            for (at, _) in text.match_indices(host) {
                let rest = text[at + host.len()..].trim_start_matches("github.com/");
                assert!(
                    rest.starts_with("junderdo/loopherd/"),
                    "{path:?}: {host}{rest:.40}"
                );
            }
        }
    }
}
