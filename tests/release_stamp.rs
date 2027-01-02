//! `scripts/stamp-release`: the release files `publish` uploads and
//! `install-test` installs from, so both test and ship the same bytes.

mod fakes;
mod no_herdr;

use std::fs;
use std::path::Path;
use std::process::Output;

const REPO: &str = env!("CARGO_MANIFEST_DIR");
const STAMP: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/stamp-release");
const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// The tag reaches the script from bash, as release.yml's `"$TAG"` does: on a
/// Windows command line, Git Bash would read a quote in it as its own.
fn stamp(dist: &Path, tag: &str) -> Output {
    fakes::bash()
        .args([
            "-c",
            r#"exec "$BASH" "$1" "$2" "$STAMP_TAG""#,
            "bash",
            STAMP,
        ])
        .arg(dist)
        .env("STAMP_TAG", tag)
        .output()
        .unwrap()
}

fn dist_with_archives() -> tempfile::TempDir {
    let dist = tempfile::tempdir().unwrap();
    fs::write(
        dist.path()
            .join("loopherd-x86_64-unknown-linux-musl.tar.gz"),
        "",
    )
    .unwrap();
    fs::write(dist.path().join("loopherd-x86_64-pc-windows-msvc.zip"), "").unwrap();
    dist
}

#[test]
fn stamps_both_installers_with_the_tag() {
    let dist = dist_with_archives();
    let out = stamp(dist.path(), "v1.2.3");
    assert!(out.status.success(), "{out:?}");
    let sh = fs::read_to_string(dist.path().join("install.sh")).unwrap();
    assert!(sh.lines().any(|l| l == "release_tag=v1.2.3"), "{sh}");
    let ps1 = fs::read_to_string(dist.path().join("install.ps1")).unwrap();
    assert!(ps1.lines().any(|l| l == "$releaseTag = 'v1.2.3'"), "{ps1}");
}

#[test]
fn lists_every_archive_in_sha256sums() {
    let dist = dist_with_archives();
    let out = stamp(dist.path(), "v1.2.3");
    assert!(out.status.success(), "{out:?}");
    let sums = fs::read_to_string(dist.path().join("SHA256SUMS")).unwrap();
    let mut listed: Vec<(&str, &str)> = sums
        .lines()
        .map(|l| {
            let (hash, file) = l.split_once(' ').unwrap();
            (hash, file.trim_start_matches([' ', '*']))
        })
        .collect();
    listed.sort();
    assert_eq!(
        listed,
        [
            (EMPTY_SHA256, "loopherd-x86_64-pc-windows-msvc.zip"),
            (EMPTY_SHA256, "loopherd-x86_64-unknown-linux-musl.tar.gz"),
        ],
        "{sums}"
    );
}

#[test]
fn refuses_a_tag_that_isnt_a_release_tag_and_writes_nothing() {
    for tag in [
        "1.2.3",
        "v1x.2.3",
        "v1.2.3.4",
        "v1.2.3/x",
        "v1.2.3'",
        "v1.2.3\nv1.2.4",
        "",
    ] {
        let dist = dist_with_archives();
        let out = stamp(dist.path(), tag);
        assert!(!out.status.success(), "{tag}: {out:?}");
        assert!(!dist.path().join("install.sh").exists(), "{tag}");
        assert!(!dist.path().join("SHA256SUMS").exists(), "{tag}");
    }
}

#[test]
fn publish_and_install_test_both_stamp_with_the_script() {
    let workflow = fs::read_to_string(format!("{REPO}/.github/workflows/release.yml")).unwrap();
    assert_eq!(
        workflow.matches("scripts/stamp-release dist").count(),
        2,
        "{workflow}"
    );
    assert!(!workflow.contains("release_tag="), "{workflow}");
}
