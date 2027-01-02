//! `scripts/install.sh`, the one-line installer, run against a fake release
//! directory through `LOOPHERD_RELEASE_BASE`.

#![cfg(unix)]

mod fakes;
#[path = "common/flat.rs"]
mod flat;
mod no_herdr;
#[path = "common/programs.rs"]
mod programs;
#[path = "common/terminal.rs"]
mod terminal;

use fakes::executable;
use flat::flat;
use std::fs;
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

const INSTALL_SH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/install.sh");
const DOCTOR_FAILS: &str = "doctor: 8 ok, 0 warnings, 1 failures";
const REPO: &str = env!("CARGO_MANIFEST_DIR");
const GITHUB: &str = "https://github.com/junderdo/loopherd/releases";
const TARGETS: [&str; 4] = [
    "x86_64-unknown-linux-musl",
    "aarch64-unknown-linux-musl",
    "x86_64-apple-darwin",
    "aarch64-apple-darwin",
];
/// What `scripts/install.sh` and its extras run from `PATH`, and the `cat` the
/// fake `loopherd` runs. The fake `uname`, a checksum tool and what the scripts
/// do without (`cmp`, `jq`, `timeout`, `setsid`, `ps`) aren't here.
const NEEDS: &[&str] = &[
    "awk", "bash", "cat", "chmod", "cp", "curl", "cut", "date", "dirname", "find", "gzip", "head",
    "mkdir", "mktemp", "mv", "rm", "sed", "sh", "sort", "tail", "tar", "tr", "true",
];
const AGENTS: [&str; 4] = ["builder", "researcher", "reviewer", "scout"];

/// The files beside `loopherd` in a release tarball that carries the extras.
fn stage_extras(stage: &Path) {
    fs::create_dir_all(stage.join("scripts")).unwrap();
    fs::create_dir_all(stage.join("agents")).unwrap();
    fs::create_dir_all(stage.join("herdr-plugin")).unwrap();
    for script in [
        "install-extras",
        "install-splash.bash",
        "install-agents.bash",
        "install-skills.bash",
        "install-herdr-plugin.bash",
        "install-herdr-keys.bash",
        "install-look.bash",
    ] {
        executable(
            &stage.join("scripts").join(script),
            fs::read(format!("{REPO}/scripts/{script}")).unwrap(),
        );
    }
    for name in AGENTS {
        fs::copy(
            format!("{REPO}/agents/{name}.md"),
            stage.join(format!("agents/{name}.md")),
        )
        .unwrap();
    }
    fs::copy(
        format!("{REPO}/herdr-plugin/herdr-plugin.toml"),
        stage.join("herdr-plugin/herdr-plugin.toml"),
    )
    .unwrap();
}

/// A temp HOME, a fake `uname`, and a release directory laid out like
/// GitHub's: `latest/download/<file>` and `download/<tag>/<file>`.
struct Release {
    dir: tempfile::TempDir,
    home: PathBuf,
    fake_bin: PathBuf,
    log: PathBuf,
}

impl Release {
    fn new(os: &str, arch: &str) -> Release {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let fake_bin = dir.path().join("fake-bin");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&fake_bin).unwrap();
        executable(
            &fake_bin.join("uname"),
            format!(
                "#!/bin/sh\ncase \"$1\" in -s) echo {os} ;; -m) echo {arch} ;; *) exit 1 ;; esac\n"
            ),
        );
        let log = dir.path().join("log");
        let release = Release {
            dir,
            home,
            fake_bin,
            log,
        };
        fs::create_dir_all(release.exits_dir()).unwrap();
        release.exits("doctor", 1);
        release.publish("latest/download", "v0.2.0", true);
        release.publish("download/v0.2.0", "v0.2.0", true);
        release.publish("download/v0.1.0", "v0.1.0", false);
        release
    }

    fn exits_dir(&self) -> PathBuf {
        self.dir.path().join("exits")
    }

    /// Sets the exit code of the fake `loopherd`'s `subcommand`.
    /// `subcommand` is the first argument, or the first two joined by a space.
    fn exits(&self, subcommand: &str, code: i32) {
        fs::write(self.exits_dir().join(subcommand), code.to_string()).unwrap();
    }

    fn base(&self) -> PathBuf {
        self.dir.path().join("releases")
    }

    fn stage(&self, tag: &str, target: &str) -> PathBuf {
        self.dir.path().join("stage").join(tag).join(target)
    }

    /// Republishes v0.1.0, which carries no extras, with `loopherd` as its
    /// binary, or without one.
    fn republish(&self, loopherd: Option<&str>) {
        for target in TARGETS {
            let binary = self.stage("v0.1.0", target).join("loopherd");
            match loopherd {
                Some(script) => executable(&binary, script),
                None => fs::remove_file(&binary).unwrap(),
            }
        }
        self.pack("download/v0.1.0", "v0.1.0");
    }

    /// One tarball per target, each holding a `loopherd` that logs `<tag> <args>`,
    /// whose `doctor` reports a failure, whose `setup` finds no terminal and whose
    /// `install-summary` is the real one unless `exits` refuses it, and with
    /// `extras` the files beside it.
    fn publish(&self, path: &str, tag: &str, extras: bool) {
        let out = self.base().join(path);
        fs::create_dir_all(&out).unwrap();
        for target in TARGETS {
            let stage = self.stage(tag, target);
            fs::create_dir_all(&stage).unwrap();
            executable(
                &stage.join("loopherd"),
                format!(
                    "#!/bin/sh\n[ \"$1\" != --version ] || {{ echo 'loopherd {version}'; exit; }}\n[ \"$1\" != min-herdr ] || {{ echo 0.9.5; exit; }}\nif [ \"$1\" = install-summary ]; then [ ! -f \"{exits}/$1\" ] || {{ echo \"error: unrecognized subcommand '$1'\" >&2; exit \"$(cat \"{exits}/$1\")\"; }}; exec '{real}' \"$@\"; fi\nif [ \"$3\" = --help ]; then [ ! -f \"{exits}/$1 $2\" ] || {{ echo \"error: unexpected argument '$2' found\" >&2; exit \"$(cat \"{exits}/$1 $2\")\"; }}; exit; fi\necho \"{tag} $*\" >> '{}'\n[ \"$1\" != doctor ] || echo '{DOCTOR_FAILS}'\n[ \"$1\" != setup ] || echo \"setup asked nothing (no terminal) sections=[$LOOPHERD_INSTALL_SECTIONS]\"\nfor key in \"$1 $2\" \"$1\"; do [ ! -f \"{exits}/$key\" ] || {{ echo \"error: fake $1 exits early\" >&2; exit \"$(cat \"{exits}/$key\")\"; }}; done\n",
                    self.log.display(),
                    exits = self.exits_dir().display(),
                    version = tag.trim_start_matches('v'),
                    real = env!("CARGO_BIN_EXE_loopherd"),
                ),
            );
            if extras {
                stage_extras(&stage);
            }
        }
        self.pack(path, tag);
    }

    /// Tars each target's staged files for `tag` into `path`, with their checksums.
    fn pack(&self, path: &str, tag: &str) {
        let out = self.base().join(path);
        for target in TARGETS {
            let stage = self.stage(tag, target);
            let tarball = out.join(format!("loopherd-{target}.tar.gz"));
            run_ok(
                Command::new("tar")
                    .arg("-czf")
                    .arg(&tarball)
                    .arg("-C")
                    .arg(&stage)
                    .arg("."),
            );
        }
        let sums = run_ok(
            Command::new("sh")
                .arg("-c")
                .arg("sha256sum loopherd-*.tar.gz")
                .current_dir(&out),
        );
        fs::write(out.join("SHA256SUMS"), sums).unwrap();
    }

    fn installed(&self) -> PathBuf {
        self.home.join(".local/bin/loopherd")
    }

    fn record(&self) -> PathBuf {
        self.home.join(".config/loopherd/install.toml")
    }

    /// A `curl` that fetches GitHub's release URLs from the fake release, for
    /// a run with `LOOPHERD_RELEASE_BASE` empty.
    fn serve_github(&self) {
        executable(
            &self.fake_bin.join("curl"),
            format!(
                "#!/bin/sh\nfor a; do shift; set -- \"$@\" \"$(echo \"$a\" | sed 's|^{GITHUB}|file://{}|')\"; done\nexec /usr/bin/curl \"$@\"\n",
                self.base().display()
            ),
        );
    }

    fn log(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    /// PATH is the system dirs, so herdr, claude and ~/.local/bin are all missing.
    fn path(&self) -> String {
        format!("{}:/usr/bin:/bin", self.fake_bin.display())
    }

    fn install(&self, envs: &[(&str, &str)]) -> Output {
        self.run(INSTALL_SH, &self.path(), envs)
    }

    fn install_with(&self, args: &[&str], envs: &[(&str, &str)]) -> Output {
        self.run_args(INSTALL_SH, &self.path(), args, envs)
    }

    fn run(&self, script: &str, path: &str, envs: &[(&str, &str)]) -> Output {
        self.run_args(script, path, &[], envs)
    }

    /// Like `curl | sh -s -- <args>`, in a new session so there's no /dev/tty
    /// for the installer to ask on.
    fn run_args(&self, script: &str, path: &str, args: &[&str], envs: &[(&str, &str)]) -> Output {
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(format!("sh -s -- \"$@\" < '{script}'"))
            .arg("sh")
            .args(args)
            .env_clear()
            .env("HOME", &self.home)
            .env("PATH", path)
            .env(
                "LOOPHERD_RELEASE_BASE",
                format!("file://{}", self.base().display()),
            )
            .stdin(Stdio::null());
        for (key, value) in envs {
            cmd.env(key, value);
        }
        // SAFETY: setsid is async-signal-safe and touches no memory.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        cmd.output().unwrap()
    }
}

fn run_ok(cmd: &mut Command) -> Vec<u8> {
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

/// All an install printed, unwrapped.
fn text(out: &Output) -> String {
    flat(raw(out))
}

fn raw(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn installs_the_latest_release_then_its_hooks_and_setup() {
    let release = Release::new("Linux", "x86_64");
    let out = release.install(&[]);
    assert!(out.status.success(), "{}", text(&out));
    let mode = fs::metadata(release.installed())
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o755);
    assert_eq!(
        release.log(),
        "v0.2.0 install-hook\nv0.2.0 setup --skip-lead-defaults\nv0.2.0 doctor\n"
    );
    assert!(
        text(&out).contains("Next: loopherd start"),
        "{}",
        text(&out)
    );
    assert!(
        !release.record().exists(),
        "a fake release base writes no install record"
    );
}

#[test]
fn an_install_from_github_records_the_installed_tag_in_the_config_dir() {
    let release = Release::new("Linux", "x86_64");
    release.serve_github();
    let out = release.install(&[("LOOPHERD_RELEASE_BASE", "")]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(
        fs::read_to_string(release.record()).unwrap(),
        "kind = \"release\"\ntag = \"v0.2.0\"\n"
    );
}

#[test]
fn a_pinned_install_from_github_records_the_pinned_tag_under_loopherd_config_dir() {
    let release = Release::new("Linux", "x86_64");
    release.serve_github();
    let config = release.dir.path().join("config");
    let out = release.install(&[
        ("LOOPHERD_RELEASE_BASE", ""),
        ("LOOPHERD_VERSION", "0.1.0"),
        ("LOOPHERD_CONFIG_DIR", config.to_str().unwrap()),
    ]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(
        fs::read_to_string(config.join("install.toml")).unwrap(),
        "kind = \"release\"\ntag = \"v0.1.0\"\n"
    );
    assert!(!release.record().exists());
}

#[test]
fn a_failed_install_from_github_records_nothing() {
    let release = Release::new("Linux", "x86_64");
    release.serve_github();
    fs::remove_file(release.base().join("latest/download/SHA256SUMS")).unwrap();
    let out = release.install(&[("LOOPHERD_RELEASE_BASE", "")]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(!release.record().exists());
}

#[test]
fn a_failed_install_hook_from_github_records_nothing() {
    let release = Release::new("Linux", "x86_64");
    release.serve_github();
    release.exits("install-hook", 1);
    let out = release.install(&[("LOOPHERD_RELEASE_BASE", "")]);
    assert_ne!(out.status.code(), Some(0), "{}", text(&out));
    assert!(!release.record().exists());
}

#[test]
fn a_record_it_cant_write_is_warned_about_and_the_install_finishes() {
    let release = Release::new("Linux", "x86_64");
    release.serve_github();
    let config = release.dir.path().join("config");
    fs::write(&config, "a file where the config dir should be").unwrap();
    let out = release.install(&[
        ("LOOPHERD_RELEASE_BASE", ""),
        ("LOOPHERD_CONFIG_DIR", config.to_str().unwrap()),
    ]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(
        text(&out).contains(&format!(
            "couldn't record the install in {}/install.toml; loopherd update will refuse",
            config.display()
        )),
        "{}",
        text(&out)
    );
    assert_eq!(
        release.log(),
        "v0.2.0 install-hook\nv0.2.0 setup --skip-lead-defaults\nv0.2.0 doctor\n"
    );
}

#[test]
fn a_read_only_config_dir_keeps_its_old_record_and_the_warning_says_update_would_act_on_it() {
    // Root writes past file modes, so the config dir can't be made read-only to it.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let release = Release::new("Linux", "x86_64");
    release.serve_github();
    let config = release.dir.path().join("config");
    fs::create_dir_all(&config).unwrap();
    let old = "kind = \"source\"\ncheckout = \"/src/loopherd\"\n";
    fs::write(config.join("install.toml"), old).unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o555)).unwrap();
    let out = release.install(&[
        ("LOOPHERD_RELEASE_BASE", ""),
        ("LOOPHERD_CONFIG_DIR", config.to_str().unwrap()),
    ]);
    fs::set_permissions(&config, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert_eq!(
        fs::read_to_string(config.join("install.toml")).unwrap(),
        old
    );
    let said = text(&out);
    assert!(
        said.contains(&format!(
            "couldn't record the install in {}/install.toml, which still names an earlier install \
             that loopherd update would act on; fix the permissions on {} and run this installer again",
            config.display(),
            config.display()
        )),
        "{said}"
    );
    assert!(!said.contains("loopherd update will refuse"), "{said}");
}

#[test]
fn a_record_it_cant_write_over_is_removed_so_update_refuses() {
    let release = Release::new("Linux", "x86_64");
    release.serve_github();
    let config = release.dir.path().join("config");
    fs::create_dir_all(config.join("install.toml.tmp")).unwrap();
    fs::write(
        config.join("install.toml"),
        "kind = \"release\"\ntag = \"v0.3.0\"\n",
    )
    .unwrap();
    let out = release.install(&[
        ("LOOPHERD_RELEASE_BASE", ""),
        ("LOOPHERD_CONFIG_DIR", config.to_str().unwrap()),
    ]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(!config.join("install.toml").exists());
    assert!(
        text(&out).contains("loopherd update will refuse"),
        "{}",
        text(&out)
    );
}

#[test]
fn ends_on_the_next_step_after_a_failing_doctor_and_still_succeeds() {
    let release = Release::new("Linux", "x86_64");
    let out = release.install(&[]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.ends_with(&format!("\n{DOCTOR_FAILS}\n\nNext: loopherd start\n")),
        "{stdout}"
    );
    assert!(stdout.contains("sections=[]"), "{stdout}");
}

#[test]
fn succeeds_when_doctor_cannot_run() {
    let release = Release::new("Linux", "x86_64");
    release.exits("doctor", 2);
    let out = release.install(&[]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
}

#[test]
fn a_failed_install_hook_fails_the_install_before_doctor() {
    let release = Release::new("Linux", "x86_64");
    release.exits("install-hook", 1);
    let out = release.install(&[]);
    assert_ne!(out.status.code(), Some(0), "{}", text(&out));
    assert_eq!(release.log(), "v0.2.0 install-hook\n");
}

#[test]
fn picks_the_tarball_for_a_mac() {
    let release = Release::new("Darwin", "arm64");
    let out = release.install(&[]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(
        text(&out).contains("aarch64-apple-darwin"),
        "{}",
        text(&out)
    );
}

#[test]
fn rerunning_installs_again() {
    let release = Release::new("Linux", "aarch64");
    assert!(release.install(&[]).status.success());
    let out = release.install(&[]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(release.log().lines().count(), 6);
}

fn dev_ino(path: &Path) -> (u64, u64) {
    let meta = fs::metadata(path).unwrap();
    (meta.dev(), meta.ino())
}

#[test]
fn rerunning_the_installed_release_leaves_the_binary_untouched() {
    let release = Release::new("Linux", "x86_64");
    assert!(release.install(&[]).status.success());
    let before = dev_ino(&release.installed());

    let out = release.install(&[]);

    let said = text(&out);
    assert!(out.status.success(), "{said}");
    assert_eq!(dev_ino(&release.installed()), before);
    assert!(said.contains("loopherd is unchanged"), "{said}");
    assert!(!said.contains("installed /"), "{said}");
    let once = "v0.2.0 install-hook\nv0.2.0 setup --skip-lead-defaults\nv0.2.0 doctor\n";
    assert_eq!(release.log(), once.repeat(2));
}

#[test]
fn rerunning_with_a_different_release_replaces_the_binary() {
    let release = Release::new("Linux", "x86_64");
    assert!(
        release
            .install(&[("LOOPHERD_VERSION", "v0.1.0")])
            .status
            .success()
    );
    let before = dev_ino(&release.installed());

    let out = release.install(&[]);

    let said = text(&out);
    assert!(out.status.success(), "{said}");
    assert_ne!(dev_ino(&release.installed()), before);
    assert!(
        fs::read_to_string(release.installed())
            .unwrap()
            .contains("v0.2.0"),
        "{said}"
    );
    assert!(said.contains("installed /"), "{said}");
}

#[test]
fn without_cmp_rerunning_installs_again() {
    let release = Release::new("Linux", "x86_64");
    let path = release.path_without("cmp");
    assert!(release.run(INSTALL_SH, &path, &[]).status.success());
    let before = dev_ino(&release.installed());

    let out = release.run(INSTALL_SH, &path, &[]);

    let said = text(&out);
    assert!(out.status.success(), "{said}");
    assert_ne!(dev_ino(&release.installed()), before);
    assert!(said.contains("installed /"), "{said}");
    // Only the `command -v cmp` guard keeps the shell from complaining here.
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("not found"), "{stderr}");
}

#[test]
fn a_checksum_mismatch_refuses_and_leaves_the_old_binary() {
    let release = Release::new("Linux", "x86_64");
    fs::create_dir_all(release.installed().parent().unwrap()).unwrap();
    executable(&release.installed(), "#!/bin/sh\necho old\n");
    let sums = release.base().join("latest/download/SHA256SUMS");
    let tampered: String = fs::read_to_string(&sums)
        .unwrap()
        .lines()
        .map(|line| match line.split_once("  ") {
            Some((_, file)) if file == "loopherd-x86_64-unknown-linux-musl.tar.gz" => {
                format!("{}  {file}\n", "0".repeat(64))
            }
            _ => format!("{line}\n"),
        })
        .collect();
    fs::write(&sums, tampered).unwrap();
    let out = release.install(&[]);
    assert!(!out.status.success());
    assert!(text(&out).contains("checksum"), "{}", text(&out));
    assert_eq!(
        fs::read_to_string(release.installed()).unwrap(),
        "#!/bin/sh\necho old\n"
    );
    assert_eq!(release.log(), "");
}

#[test]
fn an_unsupported_arch_names_the_supported_targets() {
    let release = Release::new("Linux", "riscv64");
    let out = release.install(&[]);
    assert!(!out.status.success());
    let said = text(&out);
    assert!(said.contains("riscv64"), "{said}");
    for target in TARGETS {
        assert!(said.contains(target), "{said}");
    }
    assert!(!release.installed().exists());
}

#[test]
fn loopherd_version_pins_a_release() {
    let release = Release::new("Linux", "x86_64");
    let out = release.install(&[("LOOPHERD_VERSION", "v0.1.0")]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(
        release.log(),
        "v0.1.0 install-hook\nv0.1.0 setup --skip-lead-defaults\nv0.1.0 doctor\n"
    );
    assert!(!release.record().exists());
}

#[test]
fn a_pinned_release_that_refuses_skip_lead_defaults_runs_plain_setup() {
    let release = Release::new("Linux", "x86_64");
    release.exits("setup --skip-lead-defaults", 2);

    let out = release.install(&[("LOOPHERD_VERSION", "v0.1.0")]);

    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(
        release.log(),
        "v0.1.0 install-hook\nv0.1.0 setup\nv0.1.0 doctor\n"
    );
    assert!(
        !text(&out).contains("unexpected argument"),
        "{}",
        text(&out)
    );
    assert!(!text(&out).contains("setup failed"), "{}", text(&out));
}

#[test]
fn a_pinned_release_without_install_summary_skips_the_summary_quietly() {
    let release = Release::new("Linux", "x86_64");
    release.exits("install-summary", 2);

    let out = release.install(&[("LOOPHERD_VERSION", "v0.1.0")]);

    let said = text(&out);
    assert!(out.status.success(), "{said}");
    assert!(!said.contains("unrecognized subcommand"), "{said}");
    assert!(!said.to_lowercase().contains("summary"), "{said}");
    assert!(said.contains("Next: loopherd start"), "{said}");
    assert!(said.contains(DOCTOR_FAILS), "{said}");
}

#[test]
fn a_summary_that_fails_otherwise_is_said() {
    let release = Release::new("Linux", "x86_64");
    release.exits("install-summary", 1);

    let out = release.install(&[]);

    let said = text(&out);
    assert!(out.status.success(), "{said}");
    assert!(said.contains("couldn't print the summary"), "{said}");
}

#[test]
fn a_setup_that_fails_otherwise_is_not_run_again() {
    let release = Release::new("Linux", "x86_64");
    release.exits("setup", 1);

    let out = release.install(&[]);

    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(
        release.log(),
        "v0.2.0 install-hook\nv0.2.0 setup --skip-lead-defaults\nv0.2.0 doctor\n"
    );
    assert!(text(&out).contains("setup failed"), "{}", text(&out));
}

/// Exit 2 is also how a release without the flag refuses it; this one takes
/// the flag, so its setup's own exit 2 is a failure to show.
#[test]
fn a_setup_that_takes_the_flag_and_exits_2_shows_its_error_and_is_not_run_again() {
    let release = Release::new("Linux", "x86_64");
    release.exits("setup", 2);

    let out = release.install(&[]);

    let said = text(&out);
    assert!(out.status.success(), "{said}");
    assert_eq!(
        release.log(),
        "v0.2.0 install-hook\nv0.2.0 setup --skip-lead-defaults\nv0.2.0 doctor\n"
    );
    assert_eq!(
        said.matches("error: fake setup exits early").count(),
        1,
        "{said}"
    );
    assert!(
        said.contains("install: setup failed; run loopherd setup"),
        "{said}"
    );
}

#[test]
fn a_release_without_a_binary_is_named_and_installs_nothing() {
    let release = Release::new("Linux", "x86_64");
    release.republish(None);

    let out = release.install(&[("LOOPHERD_VERSION", "v0.1.0")]);

    let said = text(&out);
    assert!(!out.status.success(), "{said}");
    assert!(
        said.contains("install: loopherd-x86_64-unknown-linux-musl.tar.gz holds no loopherd"),
        "{said}"
    );
    assert!(!release.installed().exists());
}

#[test]
fn a_binary_that_cannot_start_stops_the_install_with_the_shell_s_error() {
    let release = Release::new("Linux", "x86_64");
    release.republish(Some("#!/nonexistent/interpreter\n"));

    let out = release.install(&[("LOOPHERD_VERSION", "v0.1.0")]);

    let said = text(&out);
    assert!(!out.status.success(), "{said}");
    // The shell's own words differ, but each names the binary.
    let stderr = String::from_utf8_lossy(&out.stderr);
    let installed = release.installed().display().to_string();
    assert!(stderr.contains(&installed), "{said}");
    assert!(!said.contains("setup failed"), "{said}");
    assert!(!said.contains("Next: loopherd start"), "{said}");
}

#[test]
fn a_binary_gone_by_setup_shows_the_shell_s_error_and_says_setup_failed() {
    let release = Release::new("Linux", "x86_64");
    release.republish(Some("#!/bin/sh\n[ \"$1\" != install-hook ] || rm \"$0\"\n"));

    let out = release.install(&[("LOOPHERD_VERSION", "v0.1.0")]);

    let said = text(&out);
    assert!(out.status.success(), "{said}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    let installed = release.installed().display().to_string();
    // One each from setup, the summary and doctor: none hidden, setup not retried.
    assert_eq!(stderr.matches(&installed).count(), 3, "{said}");
    assert!(
        said.contains("install: setup failed; run loopherd setup"),
        "{said}"
    );
}

#[test]
fn a_script_stamped_by_a_release_installs_that_release() {
    let release = Release::new("Linux", "x86_64");
    let stamped = release.dir.path().join("install.sh");
    let script = fs::read_to_string(INSTALL_SH).unwrap();
    assert!(script.contains("\nrelease_tag=\n"));
    fs::write(
        &stamped,
        script.replace("\nrelease_tag=\n", "\nrelease_tag=v0.1.0\n"),
    )
    .unwrap();
    release.serve_github();
    let out = release.run(
        stamped.to_str().unwrap(),
        &release.path(),
        &[("LOOPHERD_RELEASE_BASE", "")],
    );
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(
        release.log(),
        "v0.1.0 install-hook\nv0.1.0 setup --skip-lead-defaults\nv0.1.0 doctor\n"
    );
    assert_eq!(
        fs::read_to_string(release.record()).unwrap(),
        "kind = \"release\"\ntag = \"v0.1.0\"\n"
    );
}

#[test]
fn warns_about_what_isnt_on_path() {
    let release = Release::new("Linux", "x86_64");
    let out = release.install(&[]);
    let said = text(&out);
    assert!(out.status.success(), "{said}");
    assert!(said.contains("herdr"), "{said}");
    assert!(said.contains("claude"), "{said}");
    assert!(said.contains(".local/bin"), "{said}");
}

#[test]
fn a_missing_checksum_tool_is_named() {
    let release = Release::new("Linux", "x86_64");
    let bin = release.dir.path().join("bare-bin");
    fs::create_dir_all(&bin).unwrap();
    symlink(release.fake_bin.join("uname"), bin.join("uname")).unwrap();
    let dirs = programs::search_dirs(&std::env::var_os("PATH").unwrap());
    for tool in NEEDS {
        symlink(programs::program_in(&dirs, tool), bin.join(tool)).unwrap();
    }
    let out = release.run(INSTALL_SH, bin.to_str().unwrap(), &[]);
    assert!(!out.status.success());
    assert!(text(&out).contains("sha256sum or shasum"), "{}", text(&out));
    assert!(!release.installed().exists());
}

#[test]
fn without_a_terminal_each_offer_is_skipped_saying_how_to_be_asked() {
    let release = Release::new("Linux", "x86_64");
    let out = release.install(&[]);
    let said = text(&out);
    assert!(out.status.success(), "{said}");
    for line in [
        "skipped loopherd's agent types (no terminal); run this installer again in a terminal to be asked",
        "skipped the mattpocock-skills plugin (no terminal); run this installer again in a terminal to be asked",
        "skipped loopherd's herdr plugin (no terminal); run this installer again in a terminal to be asked",
        "skipped herdr key bindings (no terminal); run this installer again in a terminal to be asked",
    ] {
        assert!(said.contains(line), "{line}\n---\n{said}");
    }
    assert!(!said.contains("--with-"), "{said}");
    assert!(!release.home.join(".claude/agents").exists());
    assert_eq!(
        release.log(),
        "v0.2.0 install-hook\nv0.2.0 setup --skip-lead-defaults\nv0.2.0 doctor\n"
    );
}

impl Release {
    /// The installer as `curl | sh` on a pty fed `typed` then an Enter, or None where util-linux `script` isn't
    /// available.
    fn install_on_terminal(&self, envs: &[(&str, &str)], typed: &str) -> Option<String> {
        self.install_on_terminal_with_path(&self.path(), envs, typed)
    }

    fn install_on_terminal_with_path(
        &self,
        path: &str,
        envs: &[(&str, &str)],
        typed: &str,
    ) -> Option<String> {
        let util_linux = Command::new("script")
            .arg("--version")
            .output()
            .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).contains("util-linux"));
        if !util_linux {
            return None;
        }
        let shell = format!("stty cols 100 rows 30; sh -s < '{INSTALL_SH}'");
        let mut cmd = Command::new("script");
        cmd.args(["-qec", &shell, "/dev/null"])
            .env_clear()
            .env("HOME", &self.home)
            .env("PATH", path)
            .env("TERM", "xterm-256color")
            .env("NO_COLOR", "1")
            .env(
                "LOOPHERD_RELEASE_BASE",
                format!("file://{}", self.base().display()),
            );
        for (key, value) in envs {
            cmd.env(key, value);
        }
        let out = terminal::output_typing(&mut cmd, &format!("{typed}\n"));
        assert!(out.status.success(), "{}", text(&out));
        Some(text(&out))
    }

    fn agents_dir(&self) -> PathBuf {
        self.home.join(".claude/agents")
    }
}

const ALT_SCREEN: &str = "\x1b[?1049h";
const NO_SPLASH: (&str, &str) = ("LOOPHERD_NO_SPLASH", "1");

#[test]
fn on_a_terminal_the_offers_are_asked_there_and_yes_installs() {
    let release = Release::new("Linux", "x86_64");
    release.claude_without_skills();
    release.herdr_lists_plugin("0.1.1", "github");
    let Some(said) = release.install_on_terminal(&[NO_SPLASH], "y\nn\nn\nn\nn\n") else {
        eprintln!("skipped: needs util-linux script");
        return;
    };
    let mut at = 0;
    for offer in [
        "1 of 4: Claude Code",
        "Agent types (optional)",
        "Skills plugin (recommended)",
        "Allow rules (optional)",
        "2 of 4: herdr",
        "herdr plugin (recommended)",
        "Installs it again at v0.2.0: you have 0.1.1",
        "Key bindings (optional)",
        "sections=[asked]",
    ] {
        let found = said[at..].find(offer);
        at += found.unwrap_or_else(|| panic!("{offer}\n---\n{said}"));
    }
    for name in AGENTS {
        assert!(
            release.agents_dir().join(format!("{name}.md")).exists(),
            "{said}"
        );
    }
}

#[test]
fn without_bash_setup_is_told_to_say_what_the_first_two_sections_lack() {
    let release = Release::new("Linux", "x86_64");
    let Some(said) =
        release.install_on_terminal_with_path(&release.path_without("bash"), &[NO_SPLASH], "")
    else {
        eprintln!("skipped: needs util-linux script");
        return;
    };

    assert!(said.contains("sections=[bash]"), "{said}");
}

#[test]
fn on_a_terminal_the_splash_plays_unless_turned_off() {
    let release = Release::new("Linux", "x86_64");
    let Some(said) = release.install_on_terminal(&[], "\n") else {
        eprintln!("skipped: needs util-linux script");
        return;
    };
    assert!(said.contains(ALT_SCREEN), "{said}");
    let said = release.install_on_terminal(&[NO_SPLASH], "\n").unwrap();
    assert!(!said.contains(ALT_SCREEN), "{said}");
}

#[test]
fn any_argument_is_refused_before_installing_anything() {
    for arg in [
        "--no-splash",
        "--with-agents",
        "--with-skills",
        "--with-herdr-plugin",
        "--with-herdr-keys",
        "--no-extras",
        "anything",
    ] {
        let release = Release::new("Linux", "x86_64");
        let out = release.install_with(&[arg], &[]);
        assert!(!out.status.success(), "{arg}");
        assert_eq!(
            text(&out),
            "install: takes no options; it asks about each extra as it installs",
            "{arg}"
        );
        assert!(!release.installed().exists(), "{arg}");
    }
}

#[test]
fn a_release_without_extras_still_installs_and_says_so() {
    let release = Release::new("Linux", "x86_64");
    let out = release.install(&[("LOOPHERD_VERSION", "v0.1.0")]);
    let said = text(&out);
    assert!(out.status.success(), "{said}");
    assert!(said.contains("this release ships no extras"), "{said}");
}

#[test]
fn without_a_terminal_installed_extras_are_shown_as_installed() {
    let release = Release::new("Linux", "x86_64");
    release.agents_and_skills_installed();
    let version = shipped_plugin_version();
    release.herdr_lists_plugin(&version, "github");

    let out = release.install(&[]);
    let said = text(&out);
    assert!(out.status.success(), "{said}");
    for line in [
        format!(
            "loopherd's agent types are already installed in {}; left as is",
            release.agents_dir().display()
        ),
        "the mattpocock-skills plugin is already installed; left as is".to_string(),
        format!("loopherd's herdr plugin {version} is already installed; left as is"),
    ] {
        assert!(said.contains(&line), "{line}\n---\n{said}");
    }
}

/// The herdr plugin version a release ships, which is loopherd's own.
fn shipped_plugin_version() -> String {
    let manifest = fs::read_to_string(format!("{REPO}/herdr-plugin/herdr-plugin.toml")).unwrap();
    manifest
        .lines()
        .find_map(|line| line.strip_prefix("version = \""))
        .unwrap()
        .trim_end_matches('"')
        .to_string()
}

impl Release {
    /// The fake bin, then links to everything in the system dirs but `tool`.
    fn path_without(&self, tool: &str) -> String {
        let bin = self.dir.path().join(format!("no-{tool}-bin"));
        let dirs = ["/usr/bin".into(), "/bin".into()];
        let linked = programs::link_all_but(&bin, tool, &dirs, NEEDS);
        format!("{}:{linked}", self.fake_bin.display())
    }
}

const NEEDS_JQ: &str = "skipped the mattpocock-skills plugin: jq isn't on PATH; install it, then run this installer again";
const HERDR_NEEDS_JQ: &str = "skipped loopherd's herdr plugin and key bindings: jq isn't on PATH; install it, then run this installer again";

#[test]
fn without_jq_the_agent_types_are_still_offered_and_the_rest_skipped_naming_it() {
    let release = Release::new("Linux", "x86_64");

    let out = release.run(INSTALL_SH, &release.path_without("jq"), &[]);

    let said = text(&out);
    assert!(out.status.success(), "{said}");
    assert!(
        said.contains("skipped loopherd's agent types (no terminal); run this installer again in a terminal to be asked"),
        "{said}"
    );
    assert!(said.contains(NEEDS_JQ), "{said}");
    assert!(release.installed().exists());
}

#[test]
fn without_jq_on_a_terminal_yes_installs_the_agent_types() {
    let release = Release::new("Linux", "x86_64");
    let Some(said) =
        release.install_on_terminal_with_path(&release.path_without("jq"), &[NO_SPLASH], "y\n")
    else {
        eprintln!("skipped: needs util-linux script");
        return;
    };
    assert!(said.contains(NEEDS_JQ), "{said}");
    for name in AGENTS {
        assert!(
            release.agents_dir().join(format!("{name}.md")).exists(),
            "{said}"
        );
    }
}

impl Release {
    /// The agent types and the skills plugin already installed, so neither is asked about.
    fn agents_and_skills_installed(&self) {
        fs::create_dir_all(self.agents_dir()).unwrap();
        for name in AGENTS {
            fs::copy(
                format!("{REPO}/agents/{name}.md"),
                self.agents_dir().join(format!("{name}.md")),
            )
            .unwrap();
        }
        executable(
            &self.fake_bin.join("claude"),
            "#!/bin/sh\n[ \"$*\" != 'plugin list --json' ] || echo '[{\"id\":\"mattpocock-skills@claude-plugins-official\",\"scope\":\"user\"}]'\n",
        );
    }

    /// A `claude` on PATH that logs its arguments and has no plugins
    /// installed, so the skills plugin is offered.
    fn claude_without_skills(&self) {
        executable(
            &self.fake_bin.join("claude"),
            format!(
                "#!/bin/sh\necho \"claude $*\" >> '{}'\ncase \"$*\" in *--json) echo '[]' ;; esac\n",
                self.claude_log().display()
            ),
        );
    }

    fn claude_log(&self) -> PathBuf {
        self.dir.path().join("claude-log")
    }

    /// The `claude plugin install` and `marketplace add` calls.
    fn claude_changes(&self) -> Vec<String> {
        fs::read_to_string(self.claude_log())
            .unwrap_or_default()
            .lines()
            .filter(|call| !call.ends_with("--json"))
            .map(String::from)
            .collect()
    }

    /// A `herdr` on PATH that logs its arguments and lists loopherd's plugin
    /// at `version` from `kind` ("github" or "local").
    fn herdr_lists_plugin(&self, version: &str, kind: &str) {
        let source = if kind == "github" {
            format!(r#"{{"kind":"github",{OURS_ON_GITHUB}}}"#)
        } else {
            format!(r#"{{"kind":"{kind}"}}"#)
        };
        self.herdr_lists_plugin_from(version, &source, true);
    }

    /// A `herdr` on PATH that logs its arguments and lists loopherd's plugin
    /// at `version` with herdr's `source` JSON; its `plugin install --help`
    /// names `--ref` when `takes_ref`. Its `plugin install` over the plugin
    /// relists it at the shipped version and ref, unless `herdr_install_ends`
    /// says otherwise.
    fn herdr_lists_plugin_from(&self, version: &str, source: &str, takes_ref: bool) {
        let help = if takes_ref {
            "      --ref <REF>"
        } else {
            "  -y, --yes"
        };
        let listed = |version: &str, source: &str| {
            format!(
                r#"{{"result":{{"plugins":[{{"plugin_id":"loopherd","version":"{version}","source":{source},"plugin_root":"/plugins/loopherd"}}]}}}}"#
            )
        };
        fs::write(self.herdr_listing(), listed(version, source)).unwrap();
        let installed = listed(
            &shipped_plugin_version(),
            &format!(r#"{{"kind":"github",{OURS_ON_GITHUB},"requested_ref":"'"$5"'"}}"#),
        );
        let ends = self.dir.path().join("herdr-install-ends");
        executable(
            &self.fake_bin.join("herdr"),
            format!(
                r#"#!/bin/sh
echo "herdr $*" >> '{log}'
case "$*" in
  --version) cat '{version}' 2>/dev/null || echo 'herdr 0.9.5' ;;
  'plugin install --help') echo '{help}' ;;
  'plugin list'*) cat '{listing}' ;;
  'plugin uninstall loopherd') echo '{{"result":{{"plugins":[]}}}}' > '{listing}' ;;
  'plugin install '*)
    case "$(cat '{ends}' 2>/dev/null)" in
      failed) echo 'herdr: no network' >&2; exit 1 ;;
      declined) echo 'plugin install cancelled' ;;
      *) echo '{installed}' > '{listing}' ;;
    esac ;;
esac
"#,
                log = self.herdr_log().display(),
                listing = self.herdr_listing().display(),
                ends = ends.display(),
                version = self.herdr_version_file().display(),
            ),
        );
    }

    fn herdr_version_file(&self) -> PathBuf {
        self.dir.path().join("herdr-version")
    }

    /// Makes the fake herdr report `version`; it reports 0.9.5 otherwise.
    fn herdr_version(&self, version: &str) {
        fs::write(self.herdr_version_file(), format!("herdr {version}\n")).unwrap();
    }

    /// Makes the fake herdr's `plugin install` end `failed` (exit 1) or
    /// `declined` (its preview answered no: exit 0, nothing changed).
    fn herdr_install_ends(&self, how: &str) {
        fs::write(self.dir.path().join("herdr-install-ends"), how).unwrap();
    }

    fn herdr_listing(&self) -> PathBuf {
        self.dir.path().join("herdr-listing.json")
    }

    /// The version and requested ref of the plugin herdr lists at the end.
    fn listed_plugin(&self) -> (String, String) {
        let listing: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(self.herdr_listing()).unwrap()).unwrap();
        let plugin = &listing["result"]["plugins"][0];
        let field = |v: &serde_json::Value| v.as_str().unwrap_or_default().to_string();
        (
            field(&plugin["version"]),
            field(&plugin["source"]["requested_ref"]),
        )
    }

    /// A `herdr` on PATH that logs its arguments and lists no loopherd plugin;
    /// its `plugin install --help` names `--ref` when `takes_ref`. Its
    /// `--version` prints a second line a moment after its first, so a reader
    /// that leaves after one line breaks its pipe.
    fn herdr_without_plugin(&self, takes_ref: bool) {
        let help = if takes_ref {
            "      --ref <REF>"
        } else {
            "  -y, --yes"
        };
        executable(
            &self.fake_bin.join("herdr"),
            format!(
                "#!/bin/sh\necho \"herdr $*\" >> '{log}'\ncase \"$*\" in\n  --version) echo 'herdr 0.9.5'; sleep 0.3; echo 'more about herdr' ;;\n  'plugin install --help') echo '{help}' ;;\n  'plugin list'*) echo '{{\"result\":{{\"plugins\":[]}}}}' ;;\nesac\n",
                log = self.herdr_log().display(),
            ),
        );
    }

    fn herdr_log(&self) -> PathBuf {
        self.dir.path().join("herdr-log")
    }

    fn herdr_changes(&self) -> Vec<String> {
        fs::read_to_string(self.herdr_log())
            .unwrap_or_default()
            .lines()
            .filter(|call| {
                !call.starts_with("herdr plugin list")
                    && *call != "herdr --version"
                    && *call != "herdr plugin install --help"
            })
            .map(String::from)
            .collect()
    }
}

#[test]
fn without_a_terminal_an_older_herdr_plugin_is_skipped_saying_how_to_be_asked() {
    let release = Release::new("Linux", "x86_64");
    release.herdr_lists_plugin("0.1.1", "github");

    let out = release.install(&[]);

    let said = text(&out);
    assert!(out.status.success(), "{said}");
    assert!(
        said.contains(
            "skipped loopherd's herdr plugin 0.1.1 (no terminal); run this installer again in a terminal to be asked"
        ),
        "{said}"
    );
    assert_eq!(release.herdr_changes(), Vec::<String>::new());
}

/// herdr's `source` fields for a plugin installed from junderdo/loopherd/herdr-plugin.
const OURS_ON_GITHUB: &str = r#""owner":"junderdo","repo":"loopherd","subdir":"herdr-plugin""#;

const INSTALL_AT_RELEASE: &str = "herdr plugin install junderdo/loopherd/herdr-plugin --ref v0.2.0";

#[test]
fn on_a_terminal_yes_moves_a_plugin_pinned_to_an_older_tag_to_the_release() {
    let release = Release::new("Linux", "x86_64");
    release.agents_and_skills_installed();
    release.herdr_lists_plugin_from(
        "0.1.1",
        &format!(r#"{{"kind":"github",{OURS_ON_GITHUB},"requested_ref":"v0.1.1"}}"#),
        true,
    );

    let Some(said) = release.install_on_terminal(&[NO_SPLASH], "n\ny\n") else {
        eprintln!("skipped: needs util-linux script");
        return;
    };

    let ours = shipped_plugin_version();
    assert!(
        said.contains(&format!(
            "Installs it again at v0.2.0: you have 0.1.1, this release has {ours}. Reinstall it? [Y/n]"
        )),
        "{said}"
    );
    assert!(
        said.contains(&format!("loopherd's herdr plugin is now {ours}")),
        "{said}"
    );
    assert_eq!(release.herdr_changes(), [INSTALL_AT_RELEASE], "{said}");
    assert_eq!(release.listed_plugin(), (ours, "v0.2.0".to_string()));
}

#[test]
fn on_a_terminal_yes_moves_a_plugin_from_the_default_branch_to_the_release() {
    let release = Release::new("Linux", "x86_64");
    release.agents_and_skills_installed();
    release.herdr_lists_plugin_from(
        "0.1.1",
        &format!(r#"{{"kind":"github",{OURS_ON_GITHUB}}}"#),
        true,
    );

    let Some(said) = release.install_on_terminal(&[NO_SPLASH], "n\ny\n") else {
        eprintln!("skipped: needs util-linux script");
        return;
    };

    assert_eq!(release.herdr_changes(), [INSTALL_AT_RELEASE], "{said}");
    assert_eq!(
        release.listed_plugin(),
        (shipped_plugin_version(), "v0.2.0".to_string())
    );
}

#[test]
fn a_failed_move_to_the_release_leaves_the_old_plugin_and_says_how_to_move_it() {
    let release = Release::new("Linux", "x86_64");
    release.agents_and_skills_installed();
    release.herdr_lists_plugin("0.1.1", "github");
    release.herdr_install_ends("failed");

    let Some(said) = release.install_on_terminal(&[NO_SPLASH], "n\ny\n") else {
        eprintln!("skipped: needs util-linux script");
        return;
    };

    assert!(
        said.contains("x herdr plugin reinstall failed; the rest of the install is unaffected"),
        "{said}"
    );
    assert!(
        said.contains("loopherd's herdr plugin is left at 0.1.1; to move it to v0.2.0: herdr plugin install junderdo/loopherd/herdr-plugin --ref v0.2.0"),
        "{said}"
    );
    assert_eq!(release.herdr_changes(), [INSTALL_AT_RELEASE], "{said}");
    assert_eq!(
        release.listed_plugin(),
        ("0.1.1".to_string(), String::new())
    );
}

#[test]
fn a_declined_herdr_preview_leaves_the_old_plugin_and_says_so() {
    let release = Release::new("Linux", "x86_64");
    release.agents_and_skills_installed();
    release.herdr_lists_plugin("0.1.1", "github");
    release.herdr_install_ends("declined");

    let Some(said) = release.install_on_terminal(&[NO_SPLASH], "n\ny\n") else {
        eprintln!("skipped: needs util-linux script");
        return;
    };

    assert!(
        said.contains("loopherd's herdr plugin is still 0.1.1; to move it to v0.2.0: herdr plugin install junderdo/loopherd/herdr-plugin --ref v0.2.0"),
        "{said}"
    );
    assert!(!said.contains("is now"), "{said}");
    assert_eq!(
        release.listed_plugin(),
        ("0.1.1".to_string(), String::new())
    );
}

#[test]
fn a_herdr_that_cant_install_at_a_ref_updates_an_older_plugin() {
    let release = Release::new("Linux", "x86_64");
    release.agents_and_skills_installed();
    release.herdr_lists_plugin_from(
        "0.1.1",
        &format!(r#"{{"kind":"github",{OURS_ON_GITHUB}}}"#),
        false,
    );

    let Some(said) = release.install_on_terminal(&[NO_SPLASH], "n\ny\n") else {
        eprintln!("skipped: needs util-linux script");
        return;
    };

    let ours = shipped_plugin_version();
    assert!(
        said.contains(&format!(
            "Updates it: you have 0.1.1, this release has {ours}. Update it? [Y/n]"
        )),
        "{said}"
    );
    assert_eq!(
        release.herdr_changes(),
        vec!["herdr plugin update loopherd".to_string()],
        "{said}"
    );
}

#[test]
fn on_a_terminal_no_leaves_an_older_herdr_plugin() {
    let release = Release::new("Linux", "x86_64");
    release.agents_and_skills_installed();
    release.herdr_lists_plugin("0.1.1", "github");

    let Some(said) = release.install_on_terminal(&[NO_SPLASH], "n\nn\n") else {
        eprintln!("skipped: needs util-linux script");
        return;
    };

    assert!(said.contains("Reinstall it? [Y/n] - skipped"), "{said}");
    assert_eq!(release.herdr_changes(), Vec::<String>::new(), "{said}");
}

#[test]
fn on_a_terminal_a_current_newer_or_linked_herdr_plugin_is_left_as_is() {
    let ours = shipped_plugin_version();
    for (version, kind, line) in [
        (
            ours.as_str(),
            "github",
            format!("loopherd's herdr plugin {ours} is already installed; left as is"),
        ),
        (
            "999.0.0",
            "github",
            format!(
                "loopherd's herdr plugin 999.0.0 is newer than this release's {ours}; left as is"
            ),
        ),
        (
            "0.1.1",
            "local",
            "loopherd's herdr plugin is linked from /plugins/loopherd; left as is".to_string(),
        ),
    ] {
        let release = Release::new("Linux", "x86_64");
        release.agents_and_skills_installed();
        release.herdr_lists_plugin(version, kind);

        let Some(said) = release.install_on_terminal(&[NO_SPLASH], "n\ny\n") else {
            eprintln!("skipped: needs util-linux script");
            return;
        };

        assert!(said.contains(&line), "{line}\n---\n{said}");
        assert!(!said.contains("Update it?"), "{said}");
        assert_eq!(release.herdr_changes(), Vec::<String>::new(), "{said}");
    }
}

#[test]
fn on_a_terminal_a_plugin_from_a_fork_is_not_moved_to_the_release() {
    let release = Release::new("Linux", "x86_64");
    release.agents_and_skills_installed();
    release.herdr_lists_plugin_from(
        "0.1.1",
        r#"{"kind":"github","owner":"someone","repo":"loopherd","subdir":"herdr-plugin","requested_ref":"v0.1.1"}"#,
        true,
    );

    let Some(said) = release.install_on_terminal(&[NO_SPLASH], "n\ny\n") else {
        eprintln!("skipped: needs util-linux script");
        return;
    };

    assert!(
        said.contains(
            "loopherd's herdr plugin is installed from someone/loopherd/herdr-plugin; left as is"
        ),
        "{said}"
    );
    assert!(!said.contains("Reinstall it?"), "{said}");
    assert_eq!(release.herdr_changes(), Vec::<String>::new(), "{said}");
}

const UPDATING: (&str, &str) = ("LOOPHERD_UPDATE", "1");

#[test]
fn on_a_terminal_an_update_offers_nothing_and_plays_no_splash() {
    let release = Release::new("Linux", "x86_64");
    release.herdr_lists_plugin("0.1.1", "github");

    let Some(said) = release.install_on_terminal(&[UPDATING], "y\ny\ny\ny\n") else {
        eprintln!("skipped: needs util-linux script");
        return;
    };

    assert!(!said.contains(ALT_SCREEN), "{said}");
    assert!(!said.contains("[y/N]"), "{said}");
    assert!(!said.contains(" of 4"), "{said}");
    assert!(said.contains("sections=[]"), "{said}");
    assert!(!said.contains("skipped"), "{said}");
    assert!(!release.agents_dir().exists(), "{said}");
    assert_eq!(release.herdr_changes(), Vec::<String>::new(), "{said}");
    assert_eq!(
        release.log(),
        "v0.2.0 install-hook\nv0.2.0 install-allows --update\nv0.2.0 setup --skip-lead-defaults\nv0.2.0 doctor\n"
    );
}

#[test]
fn an_update_says_once_that_it_offers_nothing() {
    let release = Release::new("Linux", "x86_64");

    let out = release.install(&[UPDATING]);

    assert!(out.status.success(), "{out:?}");
    let said = flat(&out.stdout);
    let line = "install: updating without offering the extras (LOOPHERD_UPDATE=1); for a fresh install's offers, run without it";
    assert_eq!(said.matches(line).count(), 1, "{said}");
}

#[test]
fn a_fresh_install_says_nothing_about_updating() {
    let release = Release::new("Linux", "x86_64");

    let out = release.install(&[NO_SPLASH]);

    assert!(out.status.success(), "{out:?}");
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("LOOPHERD_UPDATE"),
        "{out:?}"
    );
}

#[test]
fn an_update_refreshes_the_agent_types_loopherd_installed_and_names_the_skills_update() {
    let release = Release::new("Linux", "x86_64");
    release.agents_and_skills_installed();
    let builder = release.agents_dir().join("builder.md");
    fs::write(&builder, "an older builder\n").unwrap();
    let sha = run_ok(Command::new("sha256sum").arg(&builder));
    let sha = String::from_utf8(sha).unwrap();
    let ledger = release.home.join(".local/state/loopherd/agents.sha256");
    fs::create_dir_all(ledger.parent().unwrap()).unwrap();
    fs::write(
        &ledger,
        format!("{} {}\n", sha.split(' ').next().unwrap(), builder.display()),
    )
    .unwrap();

    let Some(said) = release.install_on_terminal(&[UPDATING], "y\ny\ny\ny\n") else {
        eprintln!("skipped: needs util-linux script");
        return;
    };

    assert_eq!(
        fs::read_to_string(&builder).unwrap(),
        fs::read_to_string(format!("{REPO}/agents/builder.md")).unwrap(),
        "{said}"
    );
    assert!(
        said.contains("claude plugin update mattpocock-skills@claude-plugins-official"),
        "{said}"
    );
    assert!(!said.contains("[y/N]"), "{said}");
}

#[test]
fn on_a_terminal_yes_installs_the_herdr_plugin_at_the_installed_release() {
    let release = Release::new("Linux", "x86_64");
    release.herdr_without_plugin(true);

    let Some(said) = release.install_on_terminal(&[NO_SPLASH], "n\nn\ny\nn\n") else {
        eprintln!("skipped: needs util-linux script");
        return;
    };

    assert_eq!(
        release.herdr_changes(),
        vec!["herdr plugin install junderdo/loopherd/herdr-plugin --ref v0.2.0".to_string()],
        "{said}"
    );
}

#[test]
fn a_herdr_that_cant_install_at_a_ref_installs_the_default_branch_and_says_so() {
    let release = Release::new("Linux", "x86_64");
    release.herdr_without_plugin(false);

    let Some(said) = release.install_on_terminal(&[NO_SPLASH], "n\nn\ny\nn\n") else {
        eprintln!("skipped: needs util-linux script");
        return;
    };

    assert!(
        said.contains("herdr 0.9.5 can't install a plugin at a ref, so loopherd's herdr plugin comes from GitHub's default branch, not v0.2.0"),
        "{said}"
    );
    assert_eq!(
        release.herdr_changes(),
        vec!["herdr plugin install junderdo/loopherd/herdr-plugin".to_string()],
        "{said}"
    );
}

const HERDR_TOO_OLD: &str = "warning: herdr 0.8.2 is older than 0.9.5, the oldest loopherd supports; fix: upgrade herdr to 0.9.5 or later and restart its server";

#[test]
fn a_release_install_on_a_too_old_herdr_warns_skips_the_herdr_offers_and_installs_the_rest() {
    let release = Release::new("Linux", "x86_64");
    release.herdr_lists_plugin("0.1.1", "github");
    release.herdr_version("0.8.2");
    let Some(said) = release.install_on_terminal(&[NO_SPLASH], "y\nn\ny\ny\n") else {
        eprintln!("skipped: needs util-linux script");
        return;
    };

    assert!(
        said.contains(
            "herdr ---- - skipped: herdr 0.8.2 is older than 0.9.5, the oldest loopherd supports \
             Upgrade herdr and restart its server; then run this installer again"
        ),
        "{said}"
    );
    assert!(!said.contains(HERDR_OFFERS_SKIPPED_NO_TERMINAL), "{said}");
    assert!(!said.contains("herdr plugin ("), "{said}");
    assert!(!said.contains("Key bindings ("), "{said}");
    assert_eq!(release.herdr_changes(), Vec::<String>::new(), "{said}");
    for name in AGENTS {
        assert!(
            release.agents_dir().join(format!("{name}.md")).exists(),
            "{said}"
        );
    }
    assert!(said.contains(DOCTOR_FAILS), "{said}");
}

const UNTIL_HERDR_IS_UPGRADED: &str = "until herdr is upgraded";
const HERDR_OFFERS_SKIPPED_NO_TERMINAL: &str = "skipped loopherd's herdr plugin and herdr key bindings until herdr is upgraded; then run this installer again in a terminal to be asked";

/// A pty's master, to keep open while its tty is in use, and that tty. Neither
/// is inherited: a child holding the master would keep the tty from hanging up.
fn open_pty() -> (OwnedFd, OwnedFd) {
    let (mut master, mut tty) = (-1, -1);
    // SAFETY: openpty fills in both fds, and takes null for the rest.
    let opened = unsafe {
        libc::openpty(
            &mut master,
            &mut tty,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(opened, 0, "{}", std::io::Error::last_os_error());
    for fd in [master, tty] {
        // SAFETY: openpty succeeded, so fd is open.
        let set = unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        assert_eq!(set, 0, "{}", std::io::Error::last_os_error());
    }
    // SAFETY: both fds are open and nothing else owns them.
    unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(tty)) }
}

/// How long a program that should never read its terminal may run on one. Longer
/// than the 15s install-extras gives a herdr that hangs.
const HANGS_UP_AFTER: Duration = Duration::from_secs(30);

/// Runs `cmd` with a terminal nobody types on for stdin. One still running after
/// `HANGS_UP_AFTER`, say at a prompt, has its terminal hung up, which ends its
/// read, and fails the test. The master stays open until then: a tty without
/// one no longer passes for a terminal.
fn output_on_a_silent_terminal(cmd: &mut Command) -> Output {
    let (master, tty) = open_pty();
    let (exited, exit) = mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let hung_up = exit.recv_timeout(HANGS_UP_AFTER) == Err(RecvTimeoutError::Timeout);
        drop(master);
        hung_up
    });
    let out = cmd.stdin(tty).output().unwrap();
    drop(exited);
    assert!(
        !holder.join().unwrap(),
        "still running after {HANGS_UP_AFTER:?}, as if waiting on the terminal: {}",
        text(&out)
    );
    out
}

#[test]
fn with_a_terminal_for_stdin_the_too_old_herdr_skip_doesnt_ask_for_one() {
    let release = Release::new("Linux", "x86_64");
    release.herdr_lists_plugin("0.1.1", "github");
    release.herdr_version("0.8.2");
    let shipped = release
        .dir
        .path()
        .join("stage/v0.2.0/x86_64-unknown-linux-musl");
    let mut cmd = Command::new("bash");
    cmd.arg(shipped.join("scripts/install-extras"))
        .args(["offers", "no", "no", "ask", "ask", "no"])
        .arg(shipped.join("loopherd"))
        .env_clear()
        .env("HOME", &release.home)
        .env("PATH", release.path())
        .env("LOOPHERD_EXTRAS_RELEASE", "v0.2.0")
        .env(
            "LOOPHERD_EXTRAS_NO_TERMINAL",
            "run this installer again in a terminal to be asked",
        );

    let out = output_on_a_silent_terminal(&mut cmd);

    let said = text(&out);
    assert!(out.status.success(), "{said}");
    assert!(
        said.ends_with("skipped loopherd's herdr plugin and herdr key bindings until herdr is upgraded; then run this installer again"),
        "{said}"
    );
}

#[test]
fn a_release_install_with_no_terminal_on_a_too_old_herdr_says_to_rerun_in_a_terminal() {
    let release = Release::new("Linux", "x86_64");
    release.herdr_lists_plugin("0.1.1", "github");
    release.herdr_version("0.8.2");

    let out = release.install(&[]);

    let said = text(&out);
    assert!(out.status.success(), "{said}");
    assert!(said.contains(HERDR_TOO_OLD), "{said}");
    assert!(said.contains(HERDR_OFFERS_SKIPPED_NO_TERMINAL), "{said}");
    assert_eq!(release.herdr_changes(), Vec::<String>::new(), "{said}");
}

#[test]
fn without_jq_a_fresh_install_on_a_too_old_herdr_names_the_herdr_upgrade() {
    let release = Release::new("Linux", "x86_64");
    release.herdr_lists_plugin("0.1.1", "github");
    release.herdr_version("0.8.2");

    let out = release.run(INSTALL_SH, &release.path_without("jq"), &[]);

    let said = text(&out);
    assert!(out.status.success(), "{said}");
    assert!(said.contains(HERDR_TOO_OLD), "{said}");
    assert_eq!(
        said.matches(HERDR_OFFERS_SKIPPED_NO_TERMINAL).count(),
        1,
        "{said}"
    );
    assert!(said.contains(NEEDS_JQ), "{said}");
    assert_eq!(release.herdr_changes(), Vec::<String>::new(), "{said}");
}

#[test]
fn without_jq_a_fresh_install_on_a_supported_herdr_says_nothing_of_upgrading_it() {
    let release = Release::new("Linux", "x86_64");
    release.herdr_lists_plugin("0.1.1", "github");

    let out = release.run(INSTALL_SH, &release.path_without("jq"), &[]);

    let said = text(&out);
    assert!(out.status.success(), "{said}");
    assert!(said.contains(NEEDS_JQ), "{said}");
    assert!(said.contains(HERDR_NEEDS_JQ), "{said}");
    assert!(!said.contains(UNTIL_HERDR_IS_UPGRADED), "{said}");
    assert_eq!(release.herdr_changes(), Vec::<String>::new(), "{said}");
}

#[test]
fn a_release_update_on_a_too_old_herdr_warns_and_changes_nothing_in_herdr() {
    let release = Release::new("Linux", "x86_64");
    release.herdr_lists_plugin("0.1.1", "github");
    release.herdr_version("0.8.2");

    let out = release.install(&[UPDATING]);

    let said = text(&out);
    assert!(out.status.success(), "{said}");
    assert!(said.contains(HERDR_TOO_OLD), "{said}");
    assert!(!said.contains("skipped loopherd's herdr plugin"), "{said}");
    assert_eq!(release.herdr_changes(), Vec::<String>::new(), "{said}");
}

#[test]
fn without_jq_an_update_on_a_too_old_herdr_still_warns() {
    let release = Release::new("Linux", "x86_64");
    release.herdr_lists_plugin("0.1.1", "github");
    release.herdr_version("0.8.2");

    let out = release.run(INSTALL_SH, &release.path_without("jq"), &[UPDATING]);

    let said = text(&out);
    assert!(out.status.success(), "{said}");
    assert!(said.contains(HERDR_TOO_OLD), "{said}");
    assert!(!said.contains(UNTIL_HERDR_IS_UPGRADED), "{said}");
    assert_eq!(release.herdr_changes(), Vec::<String>::new(), "{said}");
}

/// The block install.sh prints for v0.2.0 with the extras come out as
/// `agents` (agent types and skills plugin), `plugin`, `keys` and `allows`.
fn release_summary(
    release: &Release,
    agents: &str,
    plugin: &str,
    keys: &str,
    allows: &str,
) -> String {
    let home = release.home.display();
    let extra = |label: &str, said: &str, add: &str, remove: &str| match said {
        "yes" => format!("{label} yes remove: {remove}"),
        _ => format!("{label} {said} add: {add}"),
    };
    [
        "---- Summary ----".to_string(),
        format!("binary installed update: loopherd update {home}/.local/bin/loopherd"),
        format!("hooks no add: loopherd install-hook in {home}/.claude/settings.json"),
        extra(
            "agent types",
            agents,
            match agents {
                "no" => "run the installer again",
                _ => "run the installer again it asks on a terminal",
            },
            "see loopherd docs install",
        ),
        extra(
            "mattpocock-skills plugin",
            agents,
            "claude plugin install mattpocock-skills@claude-plugins-official",
            "claude plugin uninstall mattpocock-skills@claude-plugins-official",
        ),
        extra(
            "herdr plugin",
            plugin,
            "herdr plugin install junderdo/loopherd/herdr-plugin --ref v0.2.0",
            "herdr plugin uninstall loopherd",
        ),
        extra(
            "herdr key bindings",
            keys,
            "loopherd install-herdr-keys",
            "loopherd install-herdr-keys --remove",
        ),
        extra(
            "allow rules",
            allows,
            "loopherd install-allows",
            "loopherd install-allows --remove",
        ),
        "handoff limits limit default change: loopherd setup --context \
         shepherd default window from each model"
            .to_string(),
        "startup revive off change: loopherd setup --revive-on-startup".to_string(),
        DOCTOR_FAILS.to_string(),
    ]
    .join(" ")
}

#[test]
fn piped_install_prints_a_summary_of_each_choice_before_next_and_doctor() {
    let release = Release::new("Linux", "x86_64");

    let out = release.install(&[NO_SPLASH]);

    let said = text(&out);
    assert!(out.status.success(), "{said}");
    let block = release_summary(&release, "skipped", "skipped", "skipped", "skipped");
    assert!(said.contains(&block), "{block}\n---\n{said}");
}

#[test]
fn enter_through_install_on_a_terminal_installs_the_herdr_plugin_and_summarises_the_defaults() {
    let release = Release::new("Linux", "x86_64");
    release.agents_and_skills_installed();
    release.herdr_lists_plugin("0.1.1", "github");
    fs::write(release.herdr_listing(), r#"{"result":{"plugins":[]}}"#).unwrap();

    let Some(said) = release.install_on_terminal(&[NO_SPLASH], "\n\n\n") else {
        eprintln!("skipped: needs util-linux script");
        return;
    };

    assert_eq!(release.herdr_changes(), [INSTALL_AT_RELEASE], "{said}");
    let block = release_summary(&release, "yes", "yes", "no", "no");
    assert!(said.contains(&block), "{block}\n---\n{said}");
}

#[test]
fn enter_through_install_on_a_terminal_installs_the_skills_plugin() {
    let release = Release::new("Linux", "x86_64");
    release.claude_without_skills();

    // No herdr, so the agent types, the skills and the allow rules are asked.
    let Some(said) = release.install_on_terminal(&[NO_SPLASH], "\n\n\n") else {
        eprintln!("skipped: needs util-linux script");
        return;
    };

    assert!(
        said.contains("Adds the mattpocock-skills plugin to Claude Code. Install it? [Y/n]"),
        "{said}"
    );
    assert_eq!(
        release.claude_changes(),
        [
            "claude plugin marketplace add anthropics/claude-plugins-official",
            "claude plugin install mattpocock-skills@claude-plugins-official",
        ],
        "{said}"
    );
    assert!(!release.agents_dir().exists(), "{said}");
    assert!(said.contains(" agent types no add: "), "{said}");
    assert!(
        said.contains(" mattpocock-skills plugin yes remove: "),
        "{said}"
    );
}

#[test]
fn an_update_summarises_the_extras_as_not_offered() {
    let release = Release::new("Linux", "x86_64");

    let out = release.install(&[NO_SPLASH, ("LOOPHERD_UPDATE", "1")]);

    let said = text(&out);
    assert!(
        said.contains(
            " agent types not offered add: run the installer again it asks on a terminal "
        ),
        "{said}"
    );
}

#[test]
fn a_herdr_plugin_install_that_fails_is_summarised_as_failed() {
    let release = Release::new("Linux", "x86_64");
    release.agents_and_skills_installed();
    release.herdr_lists_plugin("0.1.1", "github");
    fs::write(release.herdr_listing(), r#"{"result":{"plugins":[]}}"#).unwrap();
    release.herdr_install_ends("failed");

    let Some(said) = release.install_on_terminal(&[NO_SPLASH], "\n\n\n") else {
        eprintln!("skipped: needs util-linux script");
        return;
    };

    assert!(
        said.contains(" herdr plugin failed add: herdr plugin install"),
        "{said}"
    );
}

/// Runs `scripts/install-test piped` on a release whose installer leaves
/// everything the gate checks, so only what a test breaks can fail it.
fn run_release_gate(release: &Release) -> Output {
    run_release_gate_on(release, &fs::read_to_string(INSTALL_SH).unwrap())
}

/// [`run_release_gate`] with `script` as the release's `install.sh`.
fn run_release_gate_on(release: &Release, script: &str) -> Output {
    fs::write(
        release.base().join("download/v0.2.0/install.sh"),
        script.replace("\nrelease_tag=\n", "\nrelease_tag=v0.2.0\n"),
    )
    .unwrap();
    let claude = release.home.join(".claude");
    fs::create_dir_all(&claude).unwrap();
    fs::write(
        claude.join("settings.json"),
        r#"{"hooks":{
            "Stop":[{"hooks":[{"command":"loopherd stop-hook"}]}],
            "SessionStart":[{"hooks":[{"command":"loopherd session-hook"}]}]}}"#,
    )
    .unwrap();
    let gate = release.dir.path().join("gate");
    let base = format!("file://{}", release.base().display());
    fs::write(
        &gate,
        format!("exec bash '{REPO}/scripts/install-test' piped '{base}' v0.2.0\n"),
    )
    .unwrap();
    release.run(gate.to_str().unwrap(), &release.path(), &[])
}

#[test]
fn the_release_gate_passes_an_install_whose_setup_succeeds() {
    let release = Release::new("Linux", "x86_64");
    let out = run_release_gate(&release);
    assert!(out.status.success(), "{}", text(&out));
}

#[test]
fn the_release_gate_fails_an_install_whose_setup_fails() {
    let release = Release::new("Linux", "x86_64");
    release.exits("setup", 1);

    let out = run_release_gate(&release);

    let said = text(&out);
    assert_eq!(out.status.code(), Some(1), "{said}");
    let gate = raw(&out);
    let failures: Vec<&str> = gate.lines().filter(|l| l.contains("FAILED:")).collect();
    assert_eq!(
        failures,
        [
            "install-test: FAILED: loopherd setup exits 0 (it gave: 1)",
            "install-test: FAILED: the installer doesn't say setup failed",
        ],
        "{said}"
    );
}

#[test]
fn the_release_gate_fails_an_install_that_records_no_setup_code() {
    let script = fs::read_to_string(INSTALL_SH).unwrap();
    let line = "  run_setup || setup_rc=$?\n";
    assert_eq!(script.matches(line).count(), 1);
    let release = Release::new("Linux", "x86_64");

    let out = run_release_gate_on(
        &release,
        &script.replace(line, "  unset LOOPHERD_SETUP_RC\n"),
    );

    let said = text(&out);
    assert_eq!(out.status.code(), Some(1), "{said}");
    assert!(
        said.contains("install-test: FAILED: loopherd setup exits 0 (it gave: nothing)"),
        "{said}"
    );
}

/// A pty's redraws can split the line that says setup failed, and an edit can
/// reword it; neither may let the failure through.
#[test]
fn the_release_gate_fails_a_failed_setup_whose_failure_line_is_split_or_reworded() {
    let script = fs::read_to_string(INSTALL_SH).unwrap();
    let line = r#"say "setup failed;"#;
    assert_eq!(script.matches(line).count(), 1);
    for instead in [
        r#"say "setup fai"; echo "led;"#,
        r#"say "setup did not finish;"#,
    ] {
        let release = Release::new("Linux", "x86_64");
        release.exits("setup", 1);

        let out = run_release_gate_on(&release, &script.replace(line, instead));

        let said = text(&out);
        assert!(!said.contains("install: setup failed;"), "{said}");
        assert_eq!(out.status.code(), Some(1), "{said}");
        let gate = raw(&out);
        let failures: Vec<&str> = gate.lines().filter(|l| l.contains("FAILED:")).collect();
        assert_eq!(
            failures,
            ["install-test: FAILED: loopherd setup exits 0 (it gave: 1)"],
            "{said}"
        );
    }
}

#[test]
fn both_installers_print_and_record_the_setup_failure_the_release_gate_looks_for() {
    let gate = fs::read_to_string(format!("{REPO}/scripts/install-test")).unwrap();
    assert!(gate.contains(r#"not_printed "install: setup failed;""#));
    assert!(gate.contains("LOOPHERD_SETUP_RC=$setup_rc"));
    let sh = fs::read_to_string(INSTALL_SH).unwrap();
    assert!(sh.contains(r#"say "setup failed;"#));
    assert!(sh.contains(r#">"$LOOPHERD_SETUP_RC""#));
    let ps1 = fs::read_to_string(format!("{REPO}/scripts/install.ps1")).unwrap();
    assert!(ps1.contains(r#"Say "setup failed;"#));
    assert!(ps1.contains("WriteAllText($env:LOOPHERD_SETUP_RC,"));
}
