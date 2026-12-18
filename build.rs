use std::path::Path;
use std::process::Command;

#[path = "src/version.rs"]
mod version;

fn main() {
    let version = env!("CARGO_PKG_VERSION");
    let git = git(&["rev-parse", "--git-dir"]).and_then(|dir| {
        watch(&dir);
        Some(version::Git {
            commit: git(&["rev-parse", "--short", "HEAD"])?,
            dirty: !git(&["status", "--porcelain", "--untracked-files=no"])?.is_empty(),
            tagged: git(&["tag", "--points-at", "HEAD"])?
                .lines()
                .any(|tag| tag == format!("v{version}")),
        })
    });
    println!(
        "cargo:rustc-env=LOOPHERD_VERSION={}",
        version::describe(version, git)
    );
    windows_main_stack();
}

/// clap builds every subcommand in one debug frame, which outgrows the 1 MB
/// main-thread stack Windows gives by default; 8 MB matches Linux's.
fn windows_main_stack() {
    const STACK: u32 = 8 * 1024 * 1024;
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    match std::env::var("CARGO_CFG_TARGET_ENV").as_deref() {
        Ok("msvc") => println!("cargo:rustc-link-arg-bins=/STACK:{STACK}"),
        _ => println!("cargo:rustc-link-arg-bins=-Wl,--stack,{STACK}"),
    }
}

// --no-optional-locks: status otherwise refreshes the index, taking its lock
// and making the next build rerun this script.
fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("--no-optional-locks")
        .args(args)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Reruns this script when a tracked file, HEAD, this branch, or a tag changes.
fn watch(git_dir: &str) {
    let common = git(&["rev-parse", "--git-common-dir"]).unwrap_or_else(|| git_dir.into());
    let mut paths = vec![
        format!("{git_dir}/HEAD"),
        format!("{git_dir}/index"),
        format!("{common}/refs/tags"),
    ];
    if let Some(branch) = git(&["symbolic-ref", "-q", "HEAD"]) {
        paths.push(format!("{common}/{branch}"));
    }
    // Cargo counts a missing watched file as changed, so these go in only when present.
    paths.push(format!("{common}/packed-refs"));
    paths.retain(|path| Path::new(path).exists());
    paths.extend(
        git(&["ls-files"])
            .unwrap_or_default()
            .lines()
            .map(String::from),
    );
    for path in paths {
        println!("cargo:rerun-if-changed={path}");
    }
}
