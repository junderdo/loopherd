//! `loopherd update` against a fake release directory served over `file://`
//! through `LOOPHERD_RELEASE_BASE`, with a `curl` or `wget` on PATH that
//! answers the `releases/latest` redirect.

#![cfg(unix)]

mod fakes;
mod no_herdr;

use fakes::executable;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const RESTART_LINE: &str = "restart any open `loopherd view`: a running view keeps the old binary";
const GITHUB: &str = "https://github.com/junderdo/loopherd/releases";
const PLUGIN_CURRENT: &str =
    r#"{"checks":[{"name":"herdr plugin","status":"ok","detail":"0.2.0, enabled","fix":null}]}"#;

/// A temp HOME and config dir, and a release directory laid out like
/// GitHub's `download/<tag>/install.sh`, each installer logging how it ran
/// and installing a `loopherd` whose `doctor --json` prints `doctor.json`.
struct Releases {
    dir: tempfile::TempDir,
}

impl Releases {
    fn new() -> Releases {
        let releases = Releases {
            dir: tempfile::tempdir().unwrap(),
        };
        fs::create_dir_all(releases.home()).unwrap();
        fs::create_dir_all(releases.fake_bin()).unwrap();
        executable(
            &releases.fake_loopherd(),
            format!(
                "#!/bin/sh\ncase \"$1 $2\" in\n\
                 'doctor --json') echo \"$LOOPHERD_DOCTOR_OFFLINE\" > '{dir}/doctor-offline'; /bin/cat '{dir}/doctor.json' ;;\n\
                 'herd upgrade') echo \"herd upgrade$3\" >> '{dir}/upgrades'; \
                 /bin/cat '{dir}/upgrade-says' 2>/dev/null; exit $(/bin/cat '{dir}/upgrade-exit' 2>/dev/null || echo 0) ;;\n\
                 esac\n",
                dir = releases.dir.path().display(),
            ),
        );
        fs::create_dir_all(releases.installed().parent().unwrap()).unwrap();
        fakes::copied(releases.fake_loopherd(), releases.installed());
        executable(
            &releases.fake_bin().join("curl"),
            format!(
                "#!/bin/sh\ncase \"$*\" in\n*redirect_url*) [ -f '{latest}' ] || exit 6; printf '{GITHUB}/tag/%s' \"$(cat '{latest}')\" ;;\n*) exec /usr/bin/curl \"$@\" ;;\nesac\n",
                latest = releases.latest_file().display(),
            ),
        );
        releases
    }

    fn home(&self) -> PathBuf {
        self.dir.path().join("home")
    }

    fn config(&self) -> PathBuf {
        self.dir.path().join("config")
    }

    fn fake_bin(&self) -> PathBuf {
        self.dir.path().join("fake-bin")
    }

    fn base(&self) -> PathBuf {
        self.dir.path().join("releases")
    }

    fn log_file(&self) -> PathBuf {
        self.dir.path().join("log")
    }

    fn latest_file(&self) -> PathBuf {
        self.dir.path().join("latest")
    }

    /// A `loopherd` whose `doctor --json` prints `doctor.json` and whose
    /// `herd upgrade` logs to `upgrades`, prints `upgrade-says` and exits
    /// `upgrade-exit`.
    fn fake_loopherd(&self) -> PathBuf {
        self.dir.path().join("fake-loopherd")
    }

    fn upgrades(&self) -> String {
        fs::read_to_string(self.dir.path().join("upgrades")).unwrap_or_default()
    }

    fn upgrade_says(&self, text: &str) {
        fs::write(self.dir.path().join("upgrade-says"), text).unwrap();
    }

    fn upgrade_exits(&self, code: i32) {
        fs::write(self.dir.path().join("upgrade-exit"), code.to_string()).unwrap();
    }

    /// A herd file `name` whose repo exists, with `extra` appended.
    fn herd(&self, name: &str, extra: &str) {
        let repo = self.dir.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(self.config().join("herds")).unwrap();
        fs::write(
            self.config().join(format!("herds/{name}.toml")),
            format!("repo = {:?}\n{extra}", repo),
        )
        .unwrap();
    }

    fn installed(&self) -> PathBuf {
        self.home().join(".local/bin/loopherd")
    }

    fn log(&self) -> String {
        fs::read_to_string(self.log_file()).unwrap_or_default()
    }

    fn latest(&self, tag: &str) {
        fs::write(self.latest_file(), tag).unwrap();
    }

    fn doctor_says(&self, json: &str) {
        fs::write(self.dir.path().join("doctor.json"), json).unwrap();
    }

    fn record(&self, text: &str) {
        fs::create_dir_all(self.config()).unwrap();
        fs::write(self.config().join("install.toml"), text).unwrap();
    }

    fn installed_at(&self, tag: &str) {
        self.record(&format!("kind = \"release\"\ntag = \"{tag}\"\n"));
    }

    fn publish(&self, tag: &str) {
        self.publish_exiting(tag, 0);
    }

    /// Publishes `tag` with an installer that exits `code`.
    fn publish_exiting(&self, tag: &str, code: i32) {
        let dir = self.base().join("download").join(tag);
        fs::create_dir_all(&dir).unwrap();
        let bin = self.installed();
        fs::write(
            dir.join("install.sh"),
            format!(
                "echo \"install.sh {tag} LOOPHERD_VERSION=$LOOPHERD_VERSION LOOPHERD_NO_SPLASH=$LOOPHERD_NO_SPLASH LOOPHERD_UPDATE=${{LOOPHERD_UPDATE:-}} $*\" >> '{log}'\n\
                 echo 'install: installed {bin}'\n\
                 /bin/cp '{fake}' '{bin}.tmp'\n\
                 /bin/mv -f '{bin}.tmp' '{bin}'\n\
                 exit {code}\n",
                log = self.log_file().display(),
                bin = bin.display(),
                fake = self.fake_loopherd().display(),
            ),
        )
        .unwrap();
    }

    /// Publishes `tag` with an installer that, like a real one, records
    /// `tag` right after the binary swap, then exits 1 as a later step fails.
    fn publish_failing_after_its_record(&self, tag: &str) {
        self.publish_exiting(tag, 1);
        let script = self.base().join("download").join(tag).join("install.sh");
        let text = fs::read_to_string(&script).unwrap().replace(
            "exit 1\n",
            &format!(
                "printf 'kind = \"release\"\\ntag = \"{tag}\"\\n' > '{record}'\nexit 1\n",
                record = self.config().join("install.toml").display(),
            ),
        );
        fs::write(script, text).unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_as(
            Path::new(env!("CARGO_BIN_EXE_loopherd")),
            args,
            &self.path(),
        )
    }

    fn path(&self) -> String {
        format!("{}:/usr/bin:/bin", self.fake_bin().display())
    }

    fn run_as(&self, binary: &Path, args: &[&str], path: &str) -> Output {
        Command::new(binary)
            .arg("update")
            .args(args)
            .env_clear()
            .env("HOME", self.home())
            .env("PATH", path)
            .env("LOOPHERD_CONFIG_DIR", self.config())
            .env("XDG_STATE_HOME", self.dir.path().join("state"))
            .env(
                "LOOPHERD_RELEASE_BASE",
                format!("file://{}", self.base().display()),
            )
            .output()
            .unwrap()
    }

    /// A PATH with a `wget` that answers like GitHub and copies `file://`
    /// URLs, and `sh`, but no `curl`.
    fn wget_only_path(&self) -> String {
        let bin = self.dir.path().join("wget-bin");
        fs::create_dir_all(&bin).unwrap();
        symlink("/bin/sh", bin.join("sh")).unwrap();
        executable(
            &bin.join("wget"),
            format!(
                "#!/bin/sh\necho \"wget $*\" >> '{log}'\ncase \"$*\" in\n\
                 *--max-redirect=0*) [ -f '{latest}' ] || exit 4; tag=$(/bin/cat '{latest}'); \
                 echo \"  Location: {GITHUB}/tag/$tag\" >&2; echo \"Location: {GITHUB}/tag/$tag [following]\" >&2; exit 8 ;;\n\
                 esac\nout=\nwhile [ $# -gt 0 ]; do case \"$1\" in -O) out=$2; shift ;; file://*) url=${{1#file://}} ;; esac; shift; done\n\
                 /bin/cp \"$url\" \"$out\"\n",
                log = self.log_file().display(),
                latest = self.latest_file().display(),
            ),
        );
        bin.display().to_string()
    }
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn behind_it_names_both_tags_then_runs_the_latest_release_s_installer_pinned_to_it() {
    let releases = Releases::new();
    releases.installed_at("v0.1.0");
    releases.latest("v0.2.0");
    releases.publish("v0.2.0");

    let out = releases.run(&[]);

    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(
        releases.log(),
        "install.sh v0.2.0 LOOPHERD_VERSION=v0.2.0 LOOPHERD_NO_SPLASH=1 LOOPHERD_UPDATE=1 \n"
    );
    let said = stdout(&out);
    assert!(said.starts_with("v0.1.0 → v0.2.0\n"), "{said}");
    assert!(said.contains("install: installed"), "{said}");
}

#[test]
fn after_installing_it_records_the_new_tag_whatever_the_installer_wrote() {
    let releases = Releases::new();
    releases.installed_at("v0.2.0");
    releases.publish("v0.1.0");

    let out = releases.run(&["--version", "v0.1.0"]);

    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(
        fs::read_to_string(releases.config().join("install.toml")).unwrap(),
        "kind = \"release\"\ntag = \"v0.1.0\"\n"
    );
}

#[test]
fn a_failing_installer_leaves_the_record() {
    let releases = Releases::new();
    releases.installed_at("v0.1.0");
    releases.latest("v0.2.0");
    releases.publish_exiting("v0.2.0", 1);

    releases.run(&[]);

    assert_eq!(
        fs::read_to_string(releases.config().join("install.toml")).unwrap(),
        "kind = \"release\"\ntag = \"v0.1.0\"\n"
    );
}

#[test]
fn after_installing_it_says_to_restart_any_open_view() {
    let releases = Releases::new();
    releases.installed_at("v0.1.0");
    releases.latest("v0.2.0");
    releases.publish("v0.2.0");

    let said = stdout(&releases.run(&[]));

    assert!(
        said.lines()
            .last()
            .unwrap()
            .contains("restart any open `loopherd view`"),
        "{said}"
    );
}

#[test]
fn up_to_date_it_says_so_and_runs_no_installer() {
    let releases = Releases::new();
    releases.installed_at("v0.2.0");
    releases.latest("v0.2.0");
    releases.publish("v0.2.0");

    let out = releases.run(&[]);

    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out), "loopherd is up to date (v0.2.0)\n");
    assert_eq!(releases.log(), "");
}

#[test]
fn plain_update_never_moves_to_an_older_release() {
    let releases = Releases::new();
    releases.installed_at("v0.10.0");
    releases.latest("v0.9.0");
    releases.publish("v0.9.0");

    let out = releases.run(&[]);

    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out), "loopherd is up to date (v0.10.0)\n");
    assert_eq!(releases.log(), "");
}

#[test]
fn version_installs_an_older_release_without_asking_for_the_latest() {
    let releases = Releases::new();
    releases.installed_at("v0.2.0");
    releases.publish("v0.1.0");

    let out = releases.run(&["--version", "0.1.0"]);

    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(
        stdout(&out).starts_with("v0.2.0 → v0.1.0\n"),
        "{}",
        stdout(&out)
    );
    assert_eq!(
        releases.log(),
        "install.sh v0.1.0 LOOPHERD_VERSION=v0.1.0 LOOPHERD_NO_SPLASH=1 LOOPHERD_UPDATE=1 \n"
    );
}

#[test]
fn version_naming_the_current_tag_reinstalls_it() {
    let releases = Releases::new();
    releases.installed_at("v0.2.0");
    releases.publish("v0.2.0");

    let out = releases.run(&["--version", "v0.2.0"]);

    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(
        stdout(&out).starts_with("v0.2.0 → v0.2.0 (reinstall)\n"),
        "{}",
        stdout(&out)
    );
    assert_eq!(
        releases.log(),
        "install.sh v0.2.0 LOOPHERD_VERSION=v0.2.0 LOOPHERD_NO_SPLASH=1 LOOPHERD_UPDATE=1 \n"
    );
}

#[test]
fn a_version_that_isnt_a_release_tag_is_refused() {
    let releases = Releases::new();
    releases.installed_at("v0.2.0");

    let out = releases.run(&["--version", "latest"]);

    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("vX.Y.Z"), "{}", stderr(&out));
    assert_eq!(releases.log(), "");
}

#[test]
fn a_release_that_cant_be_downloaded_fails_naming_its_url() {
    let releases = Releases::new();
    releases.installed_at("v0.2.0");

    let out = releases.run(&["--version", "v0.9.9"]);

    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("download/v0.9.9/install.sh"),
        "{}",
        stderr(&out)
    );
    assert!(
        !stdout(&out).contains("restart any open"),
        "{}",
        stdout(&out)
    );
}

#[test]
fn a_failing_installer_fails_the_update_without_the_restart_line() {
    let releases = Releases::new();
    releases.installed_at("v0.1.0");
    releases.latest("v0.2.0");
    releases.publish_exiting("v0.2.0", 1);

    let out = releases.run(&[]);

    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("v0.2.0"), "{}", stderr(&out));
    assert!(
        !stdout(&out).contains("restart any open"),
        "{}",
        stdout(&out)
    );
}

#[test]
fn an_installer_failing_after_its_own_record_names_the_reinstall_command() {
    let releases = Releases::new();
    releases.installed_at("v0.1.0");
    releases.latest("v0.2.0");
    releases.publish_failing_after_its_record("v0.2.0");

    let out = releases.run(&[]);

    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        fs::read_to_string(releases.config().join("install.toml")).unwrap(),
        "kind = \"release\"\ntag = \"v0.2.0\"\n"
    );
    assert!(
        stderr(&out).contains("loopherd update --version v0.2.0"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn with_only_wget_it_reads_the_redirect_and_downloads_with_wget() {
    let releases = Releases::new();
    releases.installed_at("v0.1.0");
    releases.latest("v0.2.0");
    releases.publish("v0.2.0");
    let path = releases.wget_only_path();

    let out = releases.run_as(Path::new(env!("CARGO_BIN_EXE_loopherd")), &[], &path);

    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let log = releases.log();
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(lines.len(), 3, "{log}");
    assert!(lines[0].contains("--max-redirect=0"), "{log}");
    assert!(lines[1].contains("download/v0.2.0/install.sh"), "{log}");
    assert_eq!(
        lines[2],
        "install.sh v0.2.0 LOOPHERD_VERSION=v0.2.0 LOOPHERD_NO_SPLASH=1 LOOPHERD_UPDATE=1 "
    );
}

#[test]
fn check_behind_exits_1_and_changes_nothing() {
    let releases = Releases::new();
    releases.installed_at("v0.1.0");
    releases.latest("v0.2.0");
    releases.publish("v0.2.0");

    let out = releases.run(&["--check"]);

    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert_eq!(
        stdout(&out),
        "v0.1.0 → v0.2.0 available; run loopherd update\n"
    );
    assert_eq!(releases.log(), "");
}

#[test]
fn check_up_to_date_exits_0() {
    let releases = Releases::new();
    releases.installed_at("v0.2.0");
    releases.latest("v0.2.0");

    let out = releases.run(&["--check"]);

    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out), "loopherd is up to date (v0.2.0)\n");
}

#[test]
fn check_exits_2_when_it_cant_read_the_latest_release() {
    let releases = Releases::new();
    releases.installed_at("v0.2.0");

    let out = releases.run(&["--check"]);

    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(stderr(&out).contains("latest"), "{}", stderr(&out));
}

#[test]
fn check_exits_2_without_a_record() {
    let releases = Releases::new();
    releases.latest("v0.2.0");

    let out = releases.run(&["--check"]);

    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
}

#[test]
fn check_exits_2_when_home_is_unset() {
    let releases = Releases::new();
    releases.installed_at("v0.2.0");
    releases.latest("v0.2.0");

    let out = Command::new(env!("CARGO_BIN_EXE_loopherd"))
        .args(["update", "--check"])
        .env_clear()
        .env("PATH", releases.path())
        .env("LOOPHERD_CONFIG_DIR", releases.config())
        .output()
        .unwrap();

    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(stderr(&out).contains("HOME is not set"), "{}", stderr(&out));
}

#[test]
fn without_a_record_it_refuses_naming_both_installers() {
    let releases = Releases::new();
    releases.latest("v0.2.0");
    releases.publish("v0.2.0");

    let out = releases.run(&[]);

    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(err.contains("install.toml"), "{err}");
    assert!(
        err.contains("junderdo.dev/loopherd/install.sh | sh"),
        "{err}"
    );
    assert!(err.contains("scripts/install"), "{err}");
    assert_eq!(releases.log(), "");
}

#[test]
fn run_from_elsewhere_it_says_which_loopherd_it_updates() {
    let releases = Releases::new();
    releases.installed_at("v0.1.0");
    releases.latest("v0.2.0");
    releases.publish("v0.2.0");

    let said = stdout(&releases.run(&[]));

    assert!(
        said.lines()
            .nth(1)
            .unwrap()
            .contains(&format!("updates {}", releases.installed().display())),
        "{said}"
    );
}

#[test]
fn run_from_the_installed_binary_it_doesnt_say_which() {
    let releases = Releases::new();
    releases.installed_at("v0.1.0");
    releases.latest("v0.2.0");
    releases.publish("v0.2.0");
    fs::create_dir_all(releases.installed().parent().unwrap()).unwrap();
    // Copied by a child, so no test's fork inherits it open for writing (ETXTBSY).
    let copied = Command::new("cp")
        .arg(env!("CARGO_BIN_EXE_loopherd"))
        .arg(releases.installed())
        .status()
        .unwrap();
    assert!(copied.success());

    let out = releases.run_as(&releases.installed(), &[], &releases.path());

    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(!stdout(&out).contains("updates "), "{}", stdout(&out));
}

#[test]
fn an_older_herdr_plugin_is_named_with_doctors_command_not_run() {
    for fix in [
        "herdr plugin install junderdo/loopherd/herdr-plugin --ref v0.2.0",
        "herdr plugin update loopherd",
    ] {
        let said = said_with_the_plugin("plugin 0.1.0 differs from loopherd 0.2.0", fix);

        assert_eq!(
            said.matches("herdr plugin ").count(),
            1,
            "only doctor's command: {said}"
        );
        assert!(
            said.contains(&format!(
                "herdr's loopherd plugin is older than loopherd; update it with: {fix}\n"
            )),
            "{said}"
        );
    }
}

#[test]
fn a_herdr_plugin_no_herdr_command_moves_isnt_mentioned() {
    let differs = "plugin 0.1.0 differs from loopherd 0.2.0";
    for (detail, fix) in [
        (
            differs,
            "bring the linked plugin at /src/herdr-plugin to loopherd 0.2.0",
        ),
        (
            "plugin 0.3.0 differs from loopherd 0.2.0",
            "update loopherd to 0.3.0",
        ),
        (
            "loopherd's herdr plugin isn't installed, so its actions, popups and event hooks are unavailable",
            "herdr plugin install junderdo/loopherd/herdr-plugin",
        ),
        (
            "loopherd's herdr plugin is disabled, so its actions, popups and event hooks are unavailable",
            "herdr plugin enable loopherd",
        ),
    ] {
        let said = said_with_the_plugin(detail, fix);

        assert!(!said.contains("plugin"), "{fix}: {said}");
    }
}

/// What an update to v0.2.0 prints when the new doctor warns of the plugin so.
fn said_with_the_plugin(detail: &str, fix: &str) -> String {
    let releases = Releases::new();
    releases.installed_at("v0.1.0");
    releases.latest("v0.2.0");
    releases.publish("v0.2.0");
    let check = serde_json::json!({
        "name": "herdr plugin", "status": "warning", "detail": detail, "fix": fix,
    });
    releases.doctor_says(&serde_json::json!({"checks": [check]}).to_string());
    stdout(&releases.run(&[]))
}

#[test]
fn the_installed_doctor_runs_offline() {
    let releases = Releases::new();
    releases.installed_at("v0.1.0");
    releases.latest("v0.2.0");
    releases.publish("v0.2.0");
    releases.doctor_says(PLUGIN_CURRENT);

    releases.run(&[]);

    let offline = fs::read_to_string(releases.dir.path().join("doctor-offline")).unwrap();
    assert_eq!(offline, "1\n");
}

#[test]
fn a_current_herdr_plugin_isnt_mentioned() {
    let releases = Releases::new();
    releases.installed_at("v0.1.0");
    releases.latest("v0.2.0");
    releases.publish("v0.2.0");
    releases.doctor_says(PLUGIN_CURRENT);

    let said = stdout(&releases.run(&[]));

    assert!(!said.contains("plugin"), "{said}");
}

/// A source install: a temp origin, the human's clone of it recorded in
/// `install.toml`, and an upstream clone that pushes new commits. The
/// clone's `scripts/install` logs how it ran and exits with `install-exit`.
struct Source {
    releases: Releases,
}

impl Source {
    fn new() -> Source {
        let source = Source {
            releases: Releases::new(),
        };
        let upstream = source.upstream();
        fs::create_dir_all(upstream.join("scripts")).unwrap();
        executable(
            &upstream.join("scripts/install"),
            format!(
                "#!/bin/sh\n\
                 echo \"scripts/install $* in $(pwd) at $(git rev-parse HEAD)\" >> '{log}'\n\
                 code=$(cat '{exit}' 2>/dev/null || echo 0)\n\
                 [ \"$code\" != 0 ] || printf 'kind = \"source\"\\ncheckout = \"%s\"\\ncommit = \"%s\"\\n' \"$(pwd)\" \"$(git rev-parse HEAD)\" > '{record}'\n\
                 exit \"$code\"\n",
                log = source.releases.log_file().display(),
                exit = source.dir().join("install-exit").display(),
                record = source.releases.config().join("install.toml").display(),
            ),
        );
        source.git(&upstream, &["init", "-q", "-b", "main"]);
        source.git(&upstream, &["add", "."]);
        source.git(&upstream, &["commit", "-q", "-m", "first"]);
        source.git(
            source.dir(),
            &["clone", "-q", "--bare", "upstream", "origin.git"],
        );
        source.git(&upstream, &["remote", "add", "origin", "../origin.git"]);
        source.git(source.dir(), &["clone", "-q", "origin.git", "checkout"]);
        source.releases.record(&format!(
            "kind = \"source\"\ncheckout = \"{}\"\ncommit = \"{}\"\n",
            source.checkout().display(),
            source.head(&source.checkout())
        ));
        source
    }

    /// What the fake `scripts/install --update` logs when run at `sha`.
    fn installed_at(&self, sha: &str) -> String {
        format!(
            "scripts/install --update in {} at {sha}\n",
            self.checkout().display()
        )
    }

    fn dir(&self) -> &Path {
        self.releases.dir.path()
    }

    fn upstream(&self) -> PathBuf {
        self.dir().join("upstream")
    }

    fn checkout(&self) -> PathBuf {
        self.dir().join("checkout")
    }

    fn git(&self, dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .env_clear()
            .env("HOME", self.releases.home())
            .env("PATH", "/usr/bin:/bin")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn head(&self, dir: &Path) -> String {
        self.git(dir, &["rev-parse", "HEAD"])
    }

    fn short(&self, sha: &str) -> String {
        self.git(&self.checkout(), &["rev-parse", "--short", sha])
    }

    /// Pushes `n` new commits to origin's main.
    fn upstream_moves(&self, n: usize) {
        for i in 0..n {
            let upstream = self.upstream();
            self.git(
                &upstream,
                &["commit", "-q", "--allow-empty", "-m", &format!("new {i}")],
            );
        }
        self.git(&self.upstream(), &["push", "-q", "origin", "main"]);
    }

    fn install_exits(&self, code: i32) {
        fs::write(self.dir().join("install-exit"), code.to_string()).unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        self.releases.run(args)
    }

    fn log(&self) -> String {
        self.releases.log()
    }
}

fn refused_naming_the_manual_way(out: &Output, why: &str) {
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let stderr = stderr(out);
    assert!(stderr.contains(why), "{stderr}");
    assert!(stderr.contains("git pull && scripts/install"), "{stderr}");
}

#[test]
fn a_source_install_behind_names_both_shas_then_pulls_and_runs_scripts_install_update() {
    let source = Source::new();
    let old = source.head(&source.checkout());
    source.upstream_moves(2);
    let new = source.head(&source.upstream());

    let out = source.run(&[]);

    assert!(out.status.success(), "{out:?}");
    assert!(
        stdout(&out).starts_with(&format!(
            "{} → {}, 2 commits\n",
            source.short(&old),
            source.short(&new)
        )),
        "{}",
        stdout(&out)
    );
    assert_eq!(source.head(&source.checkout()), new);
    assert_eq!(source.log(), source.installed_at(&new));
}

#[test]
fn after_a_source_install_it_says_to_restart_any_open_view() {
    let source = Source::new();
    source.upstream_moves(1);

    let out = source.run(&[]);

    assert!(out.status.success(), "{out:?}");
    assert!(
        stdout(&out).trim_end().ends_with(RESTART_LINE),
        "{}",
        stdout(&out)
    );
}

#[test]
fn a_source_install_up_to_date_says_so_and_runs_nothing() {
    let source = Source::new();
    let head = source.head(&source.checkout());

    let out = source.run(&[]);

    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        stdout(&out),
        format!("loopherd is up to date ({})\n", source.short(&head))
    );
    assert_eq!(source.log(), "");
}

#[test]
fn a_source_install_with_a_dirty_tracked_tree_is_refused_and_left_alone() {
    let source = Source::new();
    let old = source.head(&source.checkout());
    source.upstream_moves(1);
    fs::write(source.checkout().join("scripts/install"), "#!/bin/sh\n").unwrap();

    let out = source.run(&[]);

    refused_naming_the_manual_way(&out, "uncommitted changes");
    assert_eq!(source.head(&source.checkout()), old);
    assert_eq!(source.log(), "");
}

#[test]
fn untracked_files_dont_stop_a_source_update() {
    let source = Source::new();
    source.upstream_moves(1);
    fs::write(source.checkout().join("notes.txt"), "mine").unwrap();

    let out = source.run(&[]);

    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        source.log(),
        source.installed_at(&source.head(&source.upstream()))
    );
}

#[test]
fn a_source_install_on_another_branch_is_refused_and_left_alone() {
    let source = Source::new();
    source.upstream_moves(1);
    source.git(&source.checkout(), &["switch", "-q", "-c", "mine"]);
    let old = source.head(&source.checkout());

    let out = source.run(&[]);

    refused_naming_the_manual_way(&out, "mine is checked out, not main");
    assert_eq!(source.head(&source.checkout()), old);
    assert_eq!(source.log(), "");
}

#[test]
fn a_source_install_that_cant_fast_forward_is_refused_and_left_alone() {
    let source = Source::new();
    source.upstream_moves(1);
    source.git(
        &source.checkout(),
        &["commit", "-q", "--allow-empty", "-m", "local"],
    );
    let old = source.head(&source.checkout());

    let out = source.run(&[]);

    refused_naming_the_manual_way(&out, "fast-forward");
    assert_eq!(source.head(&source.checkout()), old);
    assert_eq!(source.log(), "");
}

#[test]
fn a_missing_recorded_checkout_is_refused() {
    let source = Source::new();
    fs::remove_dir_all(source.checkout()).unwrap();

    let out = source.run(&[]);

    refused_naming_the_manual_way(&out, "doesn't exist");
}

#[test]
fn a_recorded_checkout_that_isnt_a_git_repo_is_refused() {
    let source = Source::new();
    fs::remove_dir_all(source.checkout().join(".git")).unwrap();

    let out = source.run(&[]);

    refused_naming_the_manual_way(&out, "isn't a git repository");
}

#[test]
fn a_failing_scripts_install_fails_the_source_update_without_the_restart_line() {
    let source = Source::new();
    source.upstream_moves(1);
    source.install_exits(3);

    let out = source.run(&[]);

    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(stderr(&out).contains("scripts/install --update"), "{out:?}");
    assert!(!stdout(&out).contains(RESTART_LINE), "{}", stdout(&out));
}

#[test]
fn version_is_refused_for_a_source_install() {
    let source = Source::new();
    source.upstream_moves(1);
    let old = source.head(&source.checkout());

    let out = source.run(&["--version", "v0.2.0"]);

    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(stderr(&out).contains("--version"), "{}", stderr(&out));
    assert_eq!(source.head(&source.checkout()), old);
    assert_eq!(source.log(), "");
}

#[test]
fn check_on_a_source_install_behind_reports_the_commits_and_exits_1() {
    let source = Source::new();
    let old = source.head(&source.checkout());
    source.upstream_moves(3);

    let out = source.run(&["--check"]);

    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(
        stdout(&out).contains("3 commits behind"),
        "{}",
        stdout(&out)
    );
    assert!(!stdout(&out).contains(RESTART_LINE), "{}", stdout(&out));
    assert_eq!(source.head(&source.checkout()), old);
    assert_eq!(source.log(), "");
}

#[test]
fn check_on_a_source_install_up_to_date_exits_0() {
    let source = Source::new();

    let out = source.run(&["--check"]);

    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(stdout(&out).contains("up to date"), "{}", stdout(&out));
}

#[test]
fn check_exits_2_when_the_recorded_checkout_is_missing() {
    let source = Source::new();
    fs::remove_dir_all(source.checkout()).unwrap();

    let out = source.run(&["--check"]);

    assert_eq!(out.status.code(), Some(2), "{out:?}");
}

#[test]
fn after_a_failed_install_the_next_update_installs_the_pulled_commits() {
    let source = Source::new();
    let old = source.head(&source.checkout());
    source.upstream_moves(2);
    let new = source.head(&source.upstream());
    source.install_exits(3);
    source.run(&[]);
    source.install_exits(0);

    let out = source.run(&[]);

    assert!(out.status.success(), "{out:?}");
    assert!(
        stdout(&out).starts_with(&format!(
            "{} → {}, 2 commits\n",
            source.short(&old),
            source.short(&new)
        )),
        "{}",
        stdout(&out)
    );
    assert_eq!(
        source.log(),
        format!("{}{}", source.installed_at(&new), source.installed_at(&new))
    );
}

#[test]
fn check_after_a_failed_install_reports_the_commits_not_installed() {
    let source = Source::new();
    source.upstream_moves(2);
    source.install_exits(3);
    source.run(&[]);

    let out = source.run(&["--check"]);

    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(
        stdout(&out).contains("2 commits behind"),
        "{}",
        stdout(&out)
    );
}

#[test]
fn a_record_without_a_commit_counts_the_checkout_as_installed() {
    let source = Source::new();
    source.releases.record(&format!(
        "kind = \"source\"\ncheckout = \"{}\"\n",
        source.checkout().display()
    ));
    source.upstream_moves(1);
    let new = source.head(&source.upstream());

    let out = source.run(&[]);

    assert!(out.status.success(), "{out:?}");
    assert_eq!(source.log(), source.installed_at(&new));
}

#[test]
fn a_record_without_a_commit_counts_the_checked_out_head_not_the_default_branch() {
    let source = Source::new();
    let checkout = source.checkout();
    source.git(&checkout, &["switch", "-q", "-c", "mine"]);
    for i in 0..3 {
        source.git(
            &checkout,
            &["commit", "-q", "--allow-empty", "-m", &format!("mine {i}")],
        );
    }
    let mine = source.head(&checkout);
    source.releases.record(&format!(
        "kind = \"source\"\ncheckout = \"{}\"\n",
        checkout.display()
    ));

    let out = source.run(&[]);

    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        stdout(&out),
        format!("loopherd is up to date ({})\n", source.short(&mine))
    );
}

#[test]
fn without_origin_head_it_asks_origin_for_its_default_branch() {
    let source = Source::new();
    source.git(&source.checkout(), &["remote", "set-head", "origin", "-d"]);
    source.upstream_moves(1);
    let new = source.head(&source.upstream());

    let out = source.run(&[]);

    assert!(out.status.success(), "{out:?}");
    assert_eq!(source.log(), source.installed_at(&new));
}

#[test]
fn a_tag_named_like_the_default_branch_doesnt_confuse_it() {
    let source = Source::new();
    let old = source.head(&source.checkout());
    source.upstream_moves(1);
    let new = source.head(&source.upstream());
    source.git(&source.checkout(), &["tag", "main", &old]);

    let out = source.run(&[]);

    assert!(out.status.success(), "{out:?}");
    assert_eq!(source.log(), source.installed_at(&new));
}

#[test]
fn check_behind_on_another_branch_names_why_update_would_refuse() {
    let source = Source::new();
    source.upstream_moves(1);
    source.git(&source.checkout(), &["switch", "-q", "-c", "mine"]);

    let out = source.run(&["--check"]);

    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(
        stdout(&out).contains("mine is checked out, not main"),
        "{}",
        stdout(&out)
    );
    assert!(
        !stdout(&out).contains("run loopherd update"),
        "{}",
        stdout(&out)
    );
}

#[test]
fn a_pull_that_fails_is_a_failure_saying_the_tree_may_be_changed_not_a_refusal() {
    let source = Source::new();
    let upstream = source.upstream();
    fs::write(upstream.join("new.txt"), "theirs").unwrap();
    source.git(&upstream, &["add", "new.txt"]);
    source.git(&upstream, &["commit", "-q", "-m", "adds new.txt"]);
    source.git(&upstream, &["push", "-q", "origin", "main"]);
    fs::write(source.checkout().join("new.txt"), "mine").unwrap();

    let out = source.run(&[]);

    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let stderr = stderr(&out);
    assert!(!stderr.contains("refused"), "{stderr}");
    assert!(stderr.contains("git pull"), "{stderr}");
    assert!(stderr.contains("may be"), "{stderr}");
    assert!(stderr.contains("git status"), "{stderr}");
    assert_eq!(source.log(), "");
}

/// A led herd, with a grill, a groomer, wayfinding and a batch grill, lacking `follow_ups_ready`, and with `merged`, a
/// merged check not naming its repo: one pending migration, or two.
fn led(merged: &str) -> String {
    format!(
        "[queue]\ntemplate = \"issue\"\nsource = \"list\"\nmax = 2\n\
         [template.issue]\nparams = [\"number\"]\nprompt = \"work {{number}}\"\ndone = \"exit 0\"\n{merged}\
         [template.grill]\nparams = []\nattended = true\nprompt = \"grill\"\n\
         [template.wayfinding]\nparams = []\nprompt = \"answer\"\n\
         [template.grill-batch]\nparams = []\nprompt = \"batch\"\n\
         [template.groom]\nparams = []\nslot = false\nprompt = \"groom\"\n\
         [lead]\nprompt = \"lead {{herd}} to {{herd}} drained in {{review_rounds}} rounds\"\n"
    )
}

const MERGED_BY_HAND: &str = "merged = \"gh pr list --head {branch} --state merged --json number --jq '.[].number' | grep .\"\n";

#[test]
fn after_installing_it_runs_the_installed_binary_s_herd_upgrade() {
    let releases = Releases::new();
    releases.installed_at("v0.1.0");
    releases.latest("v0.2.0");
    releases.publish("v0.2.0");
    releases.upgrade_says("h: 1 new feature: merged-repo\n");

    let out = releases.run(&[]);

    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(releases.upgrades(), "herd upgrade\n");
    let said = stdout(&out);
    assert!(said.ends_with("h: 1 new feature: merged-repo\n"), "{said}");
}

#[test]
fn up_to_date_it_still_runs_herd_upgrade() {
    let releases = Releases::new();
    releases.installed_at("v0.2.0");
    releases.latest("v0.2.0");

    let out = releases.run(&[]);

    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(releases.upgrades(), "herd upgrade\n");
}

#[test]
fn a_source_install_runs_herd_upgrade_after_installing() {
    let source = Source::new();
    source.upstream_moves(1);

    let out = source.run(&[]);

    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(source.releases.upgrades(), "herd upgrade\n");
}

#[test]
fn a_failed_herd_upgrade_leaves_the_update_succeeded_naming_the_command() {
    let releases = Releases::new();
    releases.installed_at("v0.1.0");
    releases.latest("v0.2.0");
    releases.publish("v0.2.0");
    releases.upgrade_exits(1);

    let out = releases.run(&[]);

    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let said = stdout(&out);
    assert!(
        said.ends_with(
            "herd upgrade failed (exit status: 1); run loopherd herd upgrade to try again\n"
        ),
        "{said}"
    );
}

#[test]
fn a_version_older_than_herd_upgrade_skips_it_saying_why() {
    let releases = Releases::new();
    releases.installed_at("v0.2.1");
    releases.publish("v0.2.0");

    let out = releases.run(&["--version", "v0.2.0"]);

    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(releases.upgrades(), "");
    let said = stdout(&out);
    assert!(
        said.ends_with("v0.2.0 has no herd upgrade, so herds weren't offered new features\n"),
        "{said}"
    );
}

#[test]
fn a_version_with_herd_upgrade_runs_it() {
    let releases = Releases::new();
    releases.installed_at("v0.2.0");
    releases.publish("v0.2.1");

    let out = releases.run(&["--version", "v0.2.1"]);

    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(releases.upgrades(), "herd upgrade\n");
}

#[test]
fn check_runs_no_herd_upgrade() {
    let releases = Releases::new();
    releases.installed_at("v0.1.0");
    releases.latest("v0.2.0");

    releases.run(&["--check"]);

    assert_eq!(releases.upgrades(), "");
}

#[test]
fn check_adds_the_herds_pending_count() {
    let releases = Releases::new();
    releases.installed_at("v0.2.0");
    releases.latest("v0.2.0");
    releases.herd("a", &led(MERGED_BY_HAND));
    releases.herd("b", &led(""));

    let out = releases.run(&["--check"]);

    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(
        stdout(&out),
        "loopherd is up to date (v0.2.0)\n\
         2 herds have 3 new features; run loopherd herd upgrade\n"
    );
}

#[test]
fn check_behind_adds_one_herd_s_one_feature() {
    let releases = Releases::new();
    releases.installed_at("v0.1.0");
    releases.latest("v0.2.0");
    releases.herd("a", &led(""));

    let out = releases.run(&["--check"]);

    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert_eq!(
        stdout(&out),
        "v0.1.0 → v0.2.0 available; run loopherd update\n\
         1 herd has 1 new feature; run loopherd herd upgrade\n"
    );
}

#[test]
fn check_adds_nothing_when_every_pending_feature_is_declined() {
    let releases = Releases::new();
    releases.installed_at("v0.2.0");
    releases.latest("v0.2.0");
    releases.herd(
        "a",
        &format!(
            "declined = [\"lead-follow-ups-ready\", \"merged-repo\"]\n{}",
            led(MERGED_BY_HAND)
        ),
    );

    let out = releases.run(&["--check"]);

    assert_eq!(stdout(&out), "loopherd is up to date (v0.2.0)\n");
}

#[test]
fn a_source_install_up_to_date_with_a_dirty_tracked_tree_says_so_and_runs_nothing() {
    let source = Source::new();
    let head = source.head(&source.checkout());
    fs::write(source.checkout().join("scripts/install"), "#!/bin/sh\n").unwrap();

    let out = source.run(&[]);

    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(
        stdout(&out),
        format!("loopherd is up to date ({})\n", source.short(&head))
    );
    assert_eq!(source.log(), "");
}

#[test]
fn a_source_install_up_to_date_on_another_branch_says_so() {
    let source = Source::new();
    source.git(&source.checkout(), &["switch", "-q", "-c", "mine"]);

    let out = source.run(&[]);

    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(stdout(&out).contains("up to date"), "{}", stdout(&out));
}

#[test]
fn check_behind_when_the_pull_cant_fast_forward_names_why_update_would_refuse() {
    let source = Source::new();
    source.upstream_moves(1);
    source.git(
        &source.checkout(),
        &["commit", "-q", "--allow-empty", "-m", "local"],
    );

    let out = source.run(&["--check"]);

    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let said = stdout(&out);
    assert!(said.contains("loopherd update would refuse"), "{said}");
    assert!(said.contains("fast-forward"), "{said}");
    assert!(!said.contains("run loopherd update"), "{said}");
}

fn running_as_root() -> bool {
    let id = Command::new("id").arg("-u").output().unwrap();
    String::from_utf8_lossy(&id.stdout).trim() == "0"
}

#[test]
fn a_pull_that_fails_after_rewriting_files_leaves_them_for_git_checkout_to_restore() {
    if running_as_root() {
        eprintln!("skipped: root writes into a read-only dir, so the pull can't fail partway");
        return;
    }
    let source = Source::new();
    let (upstream, checkout) = (source.upstream(), source.checkout());
    let write_both = |text: &str| {
        fs::create_dir_all(upstream.join("locked")).unwrap();
        fs::write(upstream.join("a.txt"), text).unwrap();
        fs::write(upstream.join("locked/b.txt"), text).unwrap();
        source.git(&upstream, &["add", "."]);
        source.git(&upstream, &["commit", "-q", "-m", text]);
        source.git(&upstream, &["push", "-q", "origin", "main"]);
    };
    write_both("old");
    source.git(&checkout, &["pull", "-q", "--ff-only"]);
    let before = source.head(&checkout);
    write_both("new");
    let mut locked = fs::metadata(checkout.join("locked")).unwrap().permissions();
    locked.set_readonly(true);
    fs::set_permissions(checkout.join("locked"), locked.clone()).unwrap();

    let out = source.run(&[]);

    #[allow(clippy::permissions_set_readonly_false)]
    locked.set_readonly(false);
    fs::set_permissions(checkout.join("locked"), locked).unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let stderr = stderr(&out);
    assert!(stderr.contains("may be partly updated"), "{stderr}");
    assert_eq!(source.head(&checkout), before);
    assert_eq!(fs::read_to_string(checkout.join("a.txt")).unwrap(), "new");
    assert_eq!(source.log(), "");
    source.git(&checkout, &["checkout", "--", "."]);
    assert_eq!(fs::read_to_string(checkout.join("a.txt")).unwrap(), "old");
    assert_eq!(source.git(&checkout, &["status", "--porcelain"]), "");
}
