//! No test reaches the human's live herdr, however its binary was started
//! (docs/decisions/D286.md).

use std::path::Path;
use std::process::Command;

mod no_herdr;

#[test]
fn every_test_binary_hides_the_live_herdr() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut roots = vec![root.join("src/main.rs")];
    for entry in root.join("tests").read_dir().unwrap() {
        let path = entry.unwrap().path();
        match path.is_dir() {
            true => roots.push(path.join("main.rs")),
            false => roots.push(path),
        }
    }
    roots.retain(|path| path.extension().is_some_and(|ext| ext == "rs") && path.is_file());
    assert!(roots.len() > 50, "{roots:?}");
    let missing: Vec<_> = roots
        .iter()
        .filter(|path| {
            let text = std::fs::read_to_string(path).unwrap();
            !text.lines().any(|line| line == "mod no_herdr;")
        })
        .collect();
    assert!(
        missing.is_empty(),
        "add `mod no_herdr;` to these, or their tests can reach the human's live herdr: {missing:?}"
    );
}

const PROBE: &str = "LOOPHERD_TEST_HERDR_PROBE";

/// Starts this binary again as a pane would, its herdr a stand-in.
fn probe(bin_path: &Path, path: &std::ffi::OsStr, socket: &Path, hidden: bool) -> String {
    let home = tempfile::tempdir().unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap());
    child
        .args(["--exact", "--nocapture", "reach_for_herdr_in_child"])
        .env(PROBE, "1")
        .env("HERDR_BIN_PATH", bin_path)
        .env("PATH", path)
        .env("HERDR_SOCKET_PATH", socket)
        .env("HERDR_SESSION", "live")
        .env("HOME", home.path())
        .env("APPDATA", home.path())
        .env("XDG_STATE_HOME", home.path().join("state"))
        .env("LOOPHERD_CONFIG_DIR", home.path().join("config"))
        .env_remove(no_herdr::HIDDEN);
    if hidden {
        child.env(no_herdr::HIDDEN, "1");
    }
    let out = child.output().unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn reach_for_herdr_in_child() {
    if std::env::var_os(PROBE).is_none() {
        return;
    }
    for var in ["HERDR_BIN_PATH", "HERDR_SOCKET_PATH", "HERDR_SESSION"] {
        println!("{var}={:?}", std::env::var_os(var).unwrap_or_default());
    }
    let out = Command::new(env!("CARGO_BIN_EXE_loopherd"))
        .arg("status")
        .output()
        .unwrap();
    println!("status: {out:?}");
    let path = std::env::var_os("PATH").unwrap();
    for dir in std::env::split_paths(&path) {
        println!("on PATH: {}", dir.display());
    }
    if cfg!(unix) {
        println!("herdr ran: {}", Command::new("herdr").output().is_ok());
        println!(
            "neighbour ran: {}",
            Command::new("neighbour").output().is_ok()
        );
    }
}

/// A directory holding a `herdr` that records each call, and a `neighbour`.
#[cfg(unix)]
fn stand_in(dir: &Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let bin = dir.join("bin");
    std::fs::create_dir(&bin).unwrap();
    let calls = dir.join("calls");
    for (name, script) in [
        (
            "herdr",
            format!("#!/bin/sh\necho \"$*\" >> '{}'\nexit 1\n", calls.display()),
        ),
        ("neighbour", "#!/bin/sh\n".to_string()),
    ] {
        std::fs::write(bin.join(name), script).unwrap();
        std::fs::set_permissions(bin.join(name), std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}

#[cfg(unix)]
#[test]
fn a_binary_started_in_a_pane_never_reaches_its_herdr() {
    let dir = tempfile::tempdir().unwrap();
    let bin = stand_in(dir.path());
    let calls = dir.path().join("calls");
    let socket = dir.path().join("herdr.sock");
    let server = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    server.set_nonblocking(true).unwrap();
    // Fixed, not inherited: were the hook broken, that would find the live herdr.
    let bare = std::ffi::OsString::from("/usr/bin:/bin");
    let with_herdr =
        std::env::join_paths(std::iter::once(bin.clone()).chain(std::env::split_paths(&bare)))
            .unwrap();
    let herdr = bin.join("herdr");

    for (bin_path, path) in [
        (herdr.as_path(), &bare),
        (Path::new(""), &with_herdr),
        (herdr.as_path(), &with_herdr),
    ] {
        // Unhidden, the same child does reach it, so the check below can fail.
        probe(bin_path, path, &socket, true);
        assert!(calls.exists(), "the stand-in was never in reach");
        std::fs::remove_file(&calls).unwrap();

        let said = probe(bin_path, path, &socket, false);
        let called = std::fs::read_to_string(&calls).unwrap_or_default();
        assert_eq!(called, "", "{said}");
        assert!(said.contains("herdr ran: false"), "{said}");
        for var in ["HERDR_BIN_PATH", "HERDR_SOCKET_PATH", "HERDR_SESSION"] {
            assert!(said.contains(&format!("{var}=\"\"\n")), "{said}");
        }
        if path == &with_herdr {
            assert!(said.contains("neighbour ran: true"), "{said}");
            no_herdr::remove_links(said.lines().filter_map(|l| l.strip_prefix("on PATH: ")));
        }
        let connected = server.accept().map(|_| ());
        assert!(connected.is_err(), "connected to the live socket: {said}");
    }
}

#[cfg(windows)]
#[test]
fn a_binary_started_in_a_pane_never_reaches_its_herdr() {
    let dir = tempfile::tempdir().unwrap();
    let herdr = dir.path().join("herdr.cmd");
    let calls = dir.path().join("calls");
    std::fs::write(
        &herdr,
        format!("@echo %* >> \"{}\"\r\n@exit /b 1\r\n", calls.display()),
    )
    .unwrap();
    // Fixed, not inherited: were the hook broken, that would find the live herdr.
    let root = std::env::var("SystemRoot").unwrap();
    let bare = std::ffi::OsString::from(format!("{root}\\System32;{root}"));
    let with_herdr = std::env::join_paths(
        std::iter::once(dir.path().to_path_buf()).chain(std::env::split_paths(&bare)),
    )
    .unwrap();
    for path in [&bare, &with_herdr] {
        let said = probe(&herdr, path, &dir.path().join("herdr.sock"), false);
        assert!(!calls.exists(), "{said}");
        for var in ["HERDR_BIN_PATH", "HERDR_SOCKET_PATH", "HERDR_SESSION"] {
            assert!(said.contains(&format!("{var}=\"\"\n")), "{said}");
        }
    }
}
