//! `scripts/install`'s optional herdr plugin: `--with-herdr-plugin`, the
//! question on a terminal, and when it isn't asked, driven against a stub
//! `herdr` so no test touches the human's herdr.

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
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const REPO: &str = env!("CARGO_MANIFEST_DIR");
const INSTALL: &str = "herdr plugin install junderdo/loopherd/herdr-plugin";
const UPDATE: &str = "herdr plugin update loopherd";

/// A dir of links to everything on the test's PATH except `herdr`.
fn path_without_herdr(dir: &Path) -> String {
    let path = std::env::var_os("PATH").unwrap();
    programs::link_all_but(
        dir,
        "herdr",
        &programs::search_dirs(&path),
        programs::INSTALL_NEEDS,
    )
}

fn entry(version: &str, kind: &str) -> String {
    let source = if kind == "github" {
        github_source("junderdo/loopherd/herdr-plugin")
    } else {
        format!(r#"{{"kind":"{kind}"}}"#)
    };
    entry_from(version, &source)
}

fn entry_from(version: &str, source: &str) -> String {
    format!(
        r#"{{"plugin_id":"loopherd","enabled":true,"version":"{version}","plugin_root":"/plugins/loopherd","source":{source}}}"#
    )
}

/// herdr's `source` JSON for a plugin installed from `owner/repo[/subdir]`.
fn github_source(from: &str) -> String {
    let mut parts = from.splitn(3, '/');
    let (owner, repo) = (parts.next().unwrap(), parts.next().unwrap());
    let subdir = parts
        .next()
        .map_or("null".to_string(), |subdir| format!(r#""{subdir}""#));
    format!(r#"{{"kind":"github","owner":"{owner}","repo":"{repo}","subdir":{subdir}}}"#)
}

fn github_entry(version: &str) -> String {
    entry(version, "github")
}

fn plugin_list(entry: &str) -> String {
    format!(r#"{{"id":"cli:plugin","result":{{"plugins":[{entry}],"type":"plugin_list"}}}}"#)
}

/// The installer under a temp root shipping a plugin at 0.3.0, with a temp
/// HOME and state dir, a fake cargo, a `claude` reporting the skills plugin
/// installed, a `herdr` stub that logs its arguments, and a `timeout` that
/// logs what it wraps.
struct Sandbox {
    dir: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
    stub: PathBuf,
    fake_bin: PathBuf,
}

impl Sandbox {
    fn new() -> Sandbox {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        for d in ["scripts", "agents", "herdr-plugin"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        executable(
            &root.join("scripts/install"),
            fs::read_to_string(format!("{REPO}/scripts/install")).unwrap(),
        );
        fakes::copied(
            format!("{REPO}/scripts/install-extras"),
            root.join("scripts/install-extras"),
        );
        for file in [
            "install-agents.bash",
            "install-skills.bash",
            "install-herdr-plugin.bash",
            "install-herdr-keys.bash",
            "install-look.bash",
        ] {
            fs::copy(
                format!("{REPO}/scripts/{file}"),
                root.join(format!("scripts/{file}")),
            )
            .unwrap();
        }
        for name in ["builder", "reviewer", "researcher", "scout"] {
            fs::copy(
                format!("{REPO}/agents/{name}.md"),
                root.join(format!("agents/{name}.md")),
            )
            .unwrap();
        }
        fs::write(
            root.join("herdr-plugin/herdr-plugin.toml"),
            "id = \"loopherd\"\nname = \"loopherd\"\nversion = \"0.3.0\"\nmin_herdr_version = \"0.7.5\"\n",
        )
        .unwrap();
        let home = dir.path().join("home");
        let stub = dir.path().join("stub");
        let fake_bin = dir.path().join("fake-bin");
        for d in [&home, &stub, &fake_bin] {
            fs::create_dir_all(d).unwrap();
        }
        let built = dir.path().join("built-loopherd");
        executable(
            &built,
            format!(
                "#!/bin/sh\n[ \"$1\" != min-herdr ] || {{ cat '{stub}/min-herdr' 2>/dev/null || exit 2; exit 0; }}\necho \"loopherd $*\" >> '{stub}/loopherd-log'\n[ \"$1\" != install-herdr-keys ] || [ ! -e '{stub}/keys-fail' ] || {{ echo 'loopherd install-herdr-keys: bad toml' >&2; exit 1; }}\n",
                stub = stub.display(),
            ),
        );
        executable(
            &fake_bin.join("cargo"),
            format!(
                "#!/bin/sh\necho '{{\"reason\":\"compiler-artifact\",\"target\":{{\"name\":\"loopherd\"}},\"executable\":\"{}\"}}'\n",
                built.display()
            ),
        );
        executable(
            &fake_bin.join("claude"),
            "#!/bin/sh\n[ \"$*\" != 'plugin list --json' ] || echo '[{\"id\":\"mattpocock-skills@claude-plugins-official\",\"scope\":\"user\"}]'\n",
        );
        let stub_dir = stub.display();
        executable(
            &fake_bin.join("herdr"),
            format!(
                r#"#!/bin/sh
echo "herdr $*" >> '{stub_dir}/log'
[ ! -t 0 ] || echo "herdr $*" >> '{stub_dir}/read-the-terminal'
case "$*" in
  "--version")
    [ ! -e '{stub_dir}/version-fails' ] || exit 1
    cat '{stub_dir}/version' 2>/dev/null || echo 'herdr 0.9.5'
    [ ! -e '{stub_dir}/says-more' ] || {{ sleep 0.3; echo 'more about herdr'; }} ;;
  "plugin list --plugin loopherd --json")
    [ ! -t 0 ] || echo "listed reading the terminal" >> '{stub_dir}/list-stdin'
    ! (: </dev/tty) 2>/dev/null || echo "listed with a terminal" >> '{stub_dir}/list-tty'
    [ ! -e '{stub_dir}/list-fails' ] || exit 1
    cat '{stub_dir}/list.json' 2>/dev/null || echo '{{"id":"cli:plugin","result":{{"plugins":[],"type":"plugin_list"}}}}' ;;
  "plugin install --help")
    cat '{stub_dir}/install-help' 2>/dev/null || echo 'Usage: herdr plugin install <source>' ;;
  "plugin install"* | "plugin update"*)
    [ ! -e '{stub_dir}/fails' ] || {{ echo "herdr: no network" >&2; exit 1; }}
    [ ! -e '{stub_dir}/updated.json' ] || mv '{stub_dir}/updated.json' '{stub_dir}/list.json'
    case "$*" in
      "plugin install"*) [ -e '{stub_dir}/list.json' ] || [ -e '{stub_dir}/preview-declined' ] || cp '{stub_dir}/fresh.json' '{stub_dir}/list.json' ;;
    esac
    echo "herdr says: done" ;;
esac
"#
            ),
        );
        // Logs what it wraps, then runs it, or with `expires` stands in for a
        // timed-out install or update.
        executable(
            &fake_bin.join("timeout"),
            format!(
                r#"#!/bin/sh
echo "timeout $*" >> '{stub_dir}/timeouts'
case "$*" in
  *"plugin install"* | *"plugin update"*) [ ! -e '{stub_dir}/expires' ] || exit 124 ;;
esac
while [ "${{1#-}}" != "$1" ]; do [ "$1" != -k ] || shift; shift; done
shift
exec "$@"
"#
            ),
        );
        fs::write(stub.join("fresh.json"), plugin_list(&github_entry("0.3.0"))).unwrap();
        Sandbox {
            dir,
            root,
            home,
            stub,
            fake_bin,
        }
    }

    /// Makes the stub list loopherd's plugin at `version`, from GitHub or,
    /// with `kind` "local", linked.
    fn installed(&self, version: &str, kind: &str) {
        self.listed(&entry(version, kind));
    }

    /// Makes the stub list `entry` as herdr's one plugin.
    fn listed(&self, entry: &str) {
        fs::write(self.stub.join("list.json"), plugin_list(entry)).unwrap();
    }

    /// Makes the stub's `plugin update` leave the plugin at `version`.
    fn updates_to(&self, version: &str) {
        fs::write(
            self.stub.join("updated.json"),
            plugin_list(&github_entry(version)),
        )
        .unwrap();
    }

    /// Makes the installed loopherd name `min` as the oldest herdr it
    /// supports; without it, loopherd is a release too old to say.
    fn supports_herdr_from(&self, min: &str) {
        fs::write(self.stub.join("min-herdr"), format!("{min}\n")).unwrap();
    }

    /// Makes the stub's `plugin install --help` name `--ref`, as herdr 0.9.4 and later do.
    fn installs_at_a_ref(&self) {
        fs::write(
            self.stub.join("install-help"),
            "Usage: herdr plugin install <source> [--ref <REF>]\n",
        )
        .unwrap();
    }

    fn herdr_version(&self, version: &str) {
        fs::write(self.stub.join("version"), format!("herdr {version}\n")).unwrap();
    }

    /// Makes the stub's `--version` print a second line a moment after its
    /// first, so a reader that leaves after one line breaks its pipe.
    fn herdr_version_says_more(&self) {
        fs::write(self.stub.join("says-more"), "").unwrap();
    }

    fn timed_out_runs(&self) -> Vec<String> {
        fs::read_to_string(self.stub.join("timeouts"))
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    }

    fn herdr_calls(&self) -> Vec<String> {
        fs::read_to_string(self.stub.join("log"))
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    }

    fn key_installs(&self) -> Vec<String> {
        fs::read_to_string(self.stub.join("loopherd-log"))
            .unwrap_or_default()
            .lines()
            .filter(|l| l.starts_with("loopherd install-herdr-keys"))
            .map(String::from)
            .collect()
    }

    fn changes(&self) -> Vec<String> {
        self.herdr_calls()
            .into_iter()
            .filter(|c| !c.starts_with("herdr plugin list") && c != "herdr --version")
            .collect()
    }

    fn path(&self) -> String {
        format!(
            "{}:{}",
            self.fake_bin.display(),
            std::env::var("PATH").unwrap()
        )
    }

    fn command(&self, program: &Path, path: &str) -> Command {
        let mut cmd = Command::new(program);
        cmd.env("HOME", &self.home)
            .env("XDG_STATE_HOME", self.dir.path().join("state"))
            .env("LOOPHERD_CONFIG_DIR", self.dir.path().join("config"))
            .env("PATH", path)
            .env("LOOPHERD_NO_SPLASH", "1")
            .env("NO_COLOR", "1")
            .env("LC_ALL", "C")
            .env_remove("CLAUDE_CONFIG_DIR");
        cmd
    }

    /// Runs the installer with no terminal: stdin isn't one, and in a new
    /// session there's no /dev/tty either.
    fn run(&self, args: &[&str]) -> Output {
        self.run_on(&self.path(), args, &[])
    }

    fn run_on(&self, path: &str, args: &[&str], envs: &[(&str, &Path)]) -> Output {
        let mut cmd = self.command(&self.root.join("scripts/install"), path);
        cmd.args(args)
            .envs(envs.iter().copied())
            .stdin(Stdio::null());
        // SAFETY: setsid is async-signal-safe and touches no memory.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        cmd.output().unwrap()
    }

    fn install(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(out.status.success(), "{out:?}");
        flat(&out.stdout)
    }

    /// Runs the installer on a pty under `path`, typing `answers`, and returns
    /// what it printed; None where util-linux `script` isn't available.
    fn on_terminal_with_path(&self, path: &str, args: &[&str], answers: &str) -> Option<String> {
        let shell = format!(
            "exec '{}' {}",
            self.root.join("scripts/install").display(),
            args.join(" ")
        );
        self.shell_on_terminal(path, &shell, answers)
    }

    /// Runs `shell` on a pty under `path`, typing `answers` then an Enter, and returns what it printed; None where
    /// util-linux `script` isn't available.
    fn shell_on_terminal(&self, path: &str, shell: &str, answers: &str) -> Option<String> {
        let util_linux = Command::new("script")
            .arg("--version")
            .output()
            .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).contains("util-linux"));
        if !util_linux {
            eprintln!("skipped: needs util-linux script");
            return None;
        }
        let mut cmd = self.command(Path::new("script"), path);
        cmd.args(["-qec", shell, "/dev/null"]);
        // The install reads the inherited SIGINT disposition, and a backgrounded
        // `cargo test` starts with it ignored. SAFETY: signal is async-signal-safe.
        unsafe {
            cmd.pre_exec(|| {
                libc::signal(libc::SIGINT, libc::SIG_DFL);
                Ok(())
            });
        }
        let out = terminal::output_typing(&mut cmd, &format!("{answers}\n"));
        assert!(out.status.success(), "{out:?}");
        Some(flat(&out.stdout))
    }

    /// On a terminal, declines the agent types and the allow rules, then types
    /// `answer` to the plugin question.
    fn on_terminal(&self, answer: &str) -> Option<String> {
        self.on_terminal_with_path(&self.path(), &[], &format!("n\nn\n{answer}\n"))
    }
}

#[test]
fn yes_on_a_terminal_installs_the_plugin_and_prints_herdrs_result() {
    let sandbox = Sandbox::new();

    let Some(out) = sandbox.on_terminal("y") else {
        return;
    };

    assert!(
        out.contains(
            "herdr plugin (recommended) Opens the herd view in herdr and tells loopherd when a \
             pane changes or herdr restarts. Your herdr config stays as it is. Installs it from \
             junderdo/loopherd/herdr-plugin on GitHub. Install it? [Y/n]"
        ),
        "{out}"
    );
    assert_eq!(sandbox.changes(), [INSTALL]);
    assert!(out.contains("herdr says: done"), "{out}");
}

#[test]
fn the_plugin_question_comes_after_the_agent_types_and_skills() {
    let sandbox = Sandbox::new();

    let Some(out) = sandbox.on_terminal("n") else {
        return;
    };

    let agents = out.find("Agent types (optional)").unwrap();
    let skills = out
        .find("mattpocock-skills plugin is already installed")
        .unwrap();
    let plugin = out.find(PLUGIN_QUESTION).unwrap();
    assert!(agents < skills && skills < plugin, "{out}");
}

#[test]
fn enter_on_a_terminal_installs_the_plugin() {
    let sandbox = Sandbox::new();

    let Some(_) = sandbox.on_terminal("") else {
        return;
    };

    assert_eq!(sandbox.changes(), [INSTALL]);
}

#[test]
fn ctrl_d_on_a_terminal_installs_nothing() {
    let sandbox = Sandbox::new();

    let Some(out) = sandbox.on_terminal_with_path(&sandbox.path(), &[], "n\nn\n\x04") else {
        return;
    };

    assert!(out.contains("[Y/n]"), "{out}");
    assert!(sandbox.changes().is_empty(), "{:?}", sandbox.changes());
    let (_, answered) = out.split_once(PLUGIN_QUESTION).unwrap();
    assert!(answered.contains("- skipped"), "{out}");
}

#[test]
fn no_on_a_terminal_installs_nothing() {
    let sandbox = Sandbox::new();

    let Some(out) = sandbox.on_terminal("n") else {
        return;
    };

    assert!(sandbox.changes().is_empty(), "{:?}", sandbox.changes());
    let (_, answered) = out.split_once(PLUGIN_QUESTION).unwrap();
    assert!(answered.contains("- skipped"), "{out}");
}

#[test]
fn an_older_plugin_is_offered_an_update() {
    let sandbox = Sandbox::new();
    sandbox.installed("0.2.9", "github");

    let Some(out) = sandbox.on_terminal("y") else {
        return;
    };

    assert!(
        out.contains("Updates it: you have 0.2.9, this checkout has 0.3.0. Update it? [Y/n]"),
        "{out}"
    );
    assert_eq!(sandbox.changes(), [UPDATE]);
}

#[test]
fn a_plugin_at_this_checkouts_version_is_left_without_asking() {
    let sandbox = Sandbox::new();
    sandbox.installed("0.3.0", "github");

    let Some(out) = sandbox.on_terminal("y") else {
        return;
    };

    assert!(!out.contains(PLUGIN_QUESTION), "{out}");
    assert!(
        out.contains("loopherd's herdr plugin 0.3.0 is already installed; left as is"),
        "{out}"
    );
    assert!(sandbox.changes().is_empty(), "{:?}", sandbox.changes());
}

#[test]
fn a_linked_or_newer_plugin_is_left_without_asking() {
    for (version, kind, says) in [
        (
            "0.2.0",
            "local",
            "linked from /plugins/loopherd; left as is",
        ),
        (
            "0.4.0",
            "github",
            "0.4.0 is newer than this checkout's 0.3.0; left as is",
        ),
    ] {
        let sandbox = Sandbox::new();
        sandbox.installed(version, kind);

        let out = sandbox.install(&["--with-herdr-plugin"]);

        assert!(out.contains(says), "{kind} {version}: {out}");
        assert!(sandbox.changes().is_empty(), "{:?}", sandbox.changes());
    }
}

#[test]
fn a_plugin_from_another_github_source_is_left_without_asking() {
    for from in [
        "someone/loopherd/herdr-plugin",
        "junderdo/other/herdr-plugin",
        "junderdo/loopherd",
        "junderdo/loopherd/elsewhere",
        "junderdo/loopherd/Herdr-Plugin",
    ] {
        let sandbox = Sandbox::new();
        sandbox.listed(&entry_from("0.2.9", &github_source(from)));

        let out = sandbox.install(&["--with-herdr-plugin"]);

        assert!(
            out.contains(&format!(
                "loopherd's herdr plugin is installed from {from}; left as is"
            )),
            "{from}: {out}"
        );
        assert!(
            sandbox.changes().is_empty(),
            "{from}: {:?}",
            sandbox.changes()
        );
    }
}

/// Whether the installer, run under `path`, leaves the file
/// `LOOPHERD_EXTRAS_PLUGIN_MARK` names, as install.ps1 asks it to.
fn marks_the_plugin(sandbox: &Sandbox, path: &str, args: &[&str]) -> bool {
    let mark = sandbox.dir.path().join("plugin-mark");
    let out = sandbox.run_on(path, args, &[("LOOPHERD_EXTRAS_PLUGIN_MARK", &mark)]);
    assert!(out.status.success(), "{out:?}");
    mark.exists()
}

#[test]
fn an_installed_plugin_is_marked() {
    let sandbox = Sandbox::new();

    assert!(marks_the_plugin(
        &sandbox,
        &sandbox.path(),
        &["--with-herdr-plugin"]
    ));
    assert_eq!(sandbox.changes(), [format!("{INSTALL} --yes")]);
}

#[test]
fn a_plugin_already_installed_and_left_as_is_is_marked() {
    let sandbox = Sandbox::new();
    sandbox.installed("0.3.0", "github");

    assert!(marks_the_plugin(
        &sandbox,
        &sandbox.path(),
        &["--with-herdr-plugin"]
    ));
    assert!(sandbox.changes().is_empty(), "{:?}", sandbox.changes());
}

/// herdr exits 0 when its own install preview is declined, installing nothing.
#[test]
fn an_install_that_leaves_no_plugin_is_not_marked() {
    let sandbox = Sandbox::new();
    fs::write(sandbox.stub.join("preview-declined"), "").unwrap();

    assert!(!marks_the_plugin(
        &sandbox,
        &sandbox.path(),
        &["--with-herdr-plugin"]
    ));
    assert_eq!(sandbox.changes(), [format!("{INSTALL} --yes")]);
}

#[test]
fn a_failed_plugin_install_is_not_marked() {
    let sandbox = Sandbox::new();
    fs::write(sandbox.stub.join("fails"), "").unwrap();

    assert!(!marks_the_plugin(
        &sandbox,
        &sandbox.path(),
        &["--with-herdr-plugin"]
    ));
}

#[test]
fn without_herdr_on_path_the_plugin_is_not_marked() {
    let sandbox = Sandbox::new();
    let bare = path_without_herdr(&sandbox.dir.path().join("bare-bin"));
    fs::remove_file(sandbox.fake_bin.join("herdr")).unwrap();
    let path = format!("{}:{bare}", sandbox.fake_bin.display());

    assert!(!marks_the_plugin(&sandbox, &path, &["--with-herdr-plugin"]));
}

#[test]
fn without_herdr_on_path_nothing_is_asked() {
    let sandbox = Sandbox::new();
    let bare = path_without_herdr(&sandbox.dir.path().join("bare-bin"));
    fs::remove_file(sandbox.fake_bin.join("herdr")).unwrap();
    let path = format!("{}:{bare}", sandbox.fake_bin.display());

    let Some(out) = sandbox.on_terminal_with_path(&path, &[], "n\nn\ny\n") else {
        return;
    };

    assert!(!out.contains(PLUGIN_QUESTION), "{out}");
    assert!(
        out.contains("herdr ---- - skipped: no herdr on PATH Next:"),
        "{out}"
    );
}

#[test]
fn with_herdr_plugin_installs_asking_nothing_else() {
    let sandbox = Sandbox::new();

    let out = sandbox.install(&["--with-herdr-plugin"]);

    assert_eq!(sandbox.changes(), [format!("{INSTALL} --yes")]);
    assert!(!out.contains("agent types"), "{out}");
    assert!(!out.contains("mattpocock-skills"), "{out}");
}

/// Git Bash, as install.ps1 runs the offers, with only the Windows manifest.
#[test]
fn under_git_bash_the_windows_plugin_is_installed_from_its_own_manifest() {
    let sandbox = Sandbox::new();
    fs::remove_dir_all(sandbox.root.join("herdr-plugin")).unwrap();
    fs::create_dir(sandbox.root.join("herdr-plugin-windows")).unwrap();
    fs::write(
        sandbox.root.join("herdr-plugin-windows/herdr-plugin.toml"),
        "id = \"loopherd\"\nversion = \"0.3.0\"\n",
    )
    .unwrap();
    executable(
        &sandbox.fake_bin.join("uname"),
        "#!/bin/sh\necho MINGW64_NT-10.0-26100\n",
    );

    sandbox.install(&["--with-herdr-plugin"]);

    assert_eq!(
        sandbox.changes(),
        ["herdr plugin install junderdo/loopherd/herdr-plugin-windows --yes"]
    );
}

#[test]
fn with_herdr_plugin_updates_an_older_one() {
    let sandbox = Sandbox::new();
    sandbox.installed("0.2.9", "github");

    sandbox.install(&["--with-herdr-plugin"]);

    assert_eq!(sandbox.changes(), [format!("{UPDATE} --yes")]);
}

#[test]
fn its_own_source_typed_in_another_case_is_updated() {
    for from in [
        "Junderdo/loopherd/herdr-plugin",
        "junderdo/LoopHerd/herdr-plugin",
    ] {
        let sandbox = Sandbox::new();
        sandbox.listed(&entry_from("0.2.9", &github_source(from)));

        sandbox.install(&["--with-herdr-plugin"]);

        assert_eq!(sandbox.changes(), [format!("{UPDATE} --yes")], "{from}");
    }
}

#[test]
fn a_failed_plugin_install_is_reported_and_the_install_goes_on() {
    let sandbox = Sandbox::new();
    fs::write(sandbox.stub.join("fails"), "").unwrap();

    let out = sandbox.run(&["--with-herdr-plugin"]);

    assert!(out.status.success(), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("herdr: no network"), "{stderr}");
    assert!(
        stderr.contains("install: herdr plugin install failed"),
        "{stderr}"
    );
    assert!(sandbox.home.join(".local/bin/loopherd").exists());
}

#[test]
fn a_plugin_list_herdr_cant_answer_skips_the_plugin() {
    let sandbox = Sandbox::new();
    fs::write(sandbox.stub.join("list-fails"), "").unwrap();

    let out = sandbox.install(&["--with-herdr-plugin"]);

    assert!(
        out.contains("skipped loopherd's herdr plugin: herdr couldn't list its plugins"),
        "{out}"
    );
    assert!(sandbox.changes().is_empty(), "{:?}", sandbox.changes());
}

#[test]
fn without_a_terminal_or_the_flag_nothing_is_asked_or_installed() {
    let sandbox = Sandbox::new();

    let out = sandbox.install(&[]);

    assert!(
        sandbox
            .herdr_calls()
            .iter()
            .all(|call| call.starts_with("herdr plugin list")),
        "{:?}",
        sandbox.herdr_calls()
    );
    assert!(
        out.contains(
            "skipped loopherd's herdr plugin (no terminal); add --with-herdr-plugin to install it"
        ),
        "{out}"
    );
}

#[test]
fn without_a_terminal_or_the_flag_an_older_plugin_is_not_updated() {
    let sandbox = Sandbox::new();
    sandbox.installed("0.2.9", "github");

    let out = sandbox.install(&[]);

    assert!(sandbox.changes().is_empty(), "{:?}", sandbox.changes());
    assert!(
        out.contains(
            "skipped loopherd's herdr plugin 0.2.9 (no terminal); add --with-herdr-plugin to update it"
        ),
        "{out}"
    );
}

#[test]
fn no_extras_skips_the_plugin_question() {
    let sandbox = Sandbox::new();

    let Some(out) = sandbox.on_terminal_with_path(&sandbox.path(), &["--no-extras"], "y\ny\n")
    else {
        return;
    };

    assert!(!out.contains("herdr plugin"), "{out}");
    assert!(
        sandbox.herdr_calls().is_empty(),
        "{:?}",
        sandbox.herdr_calls()
    );
}

#[test]
fn no_extras_refuses_with_herdr_plugin() {
    let sandbox = Sandbox::new();

    let out = sandbox.run(&["--no-extras", "--with-herdr-plugin"]);

    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("--with-herdr-plugin"),
        "{out:?}"
    );
    assert!(sandbox.herdr_calls().is_empty());
}

#[test]
fn a_settings_run_never_installs_into_the_humans_herdr() {
    let sandbox = Sandbox::new();
    let settings = sandbox.dir.path().join("claude/settings.json");

    let out = sandbox.install(&[
        "--with-herdr-plugin",
        "--settings",
        settings.to_str().unwrap(),
    ]);

    assert!(
        sandbox.herdr_calls().is_empty(),
        "{:?}",
        sandbox.herdr_calls()
    );
    assert!(
        out.contains("skipped loopherd's herdr plugin: a --settings run never installs it"),
        "{out}"
    );
}

#[test]
fn help_names_the_question_and_the_flag() {
    let sandbox = Sandbox::new();

    let out = sandbox.install(&["--help"]);

    assert!(out.contains("--with-herdr-plugin"), "{out}");
    assert!(out.contains("loopherd's herdr plugin"), "{out}");
}

#[test]
fn a_checkout_without_the_plugin_manifest_skips_the_plugin() {
    let sandbox = Sandbox::new();
    fs::remove_file(sandbox.root.join("herdr-plugin/herdr-plugin.toml")).unwrap();

    let out = sandbox.install(&["--with-herdr-plugin"]);

    assert!(
        out.contains("skipped loopherd's herdr plugin: no version in"),
        "{out}"
    );
    assert!(
        sandbox.herdr_calls().is_empty(),
        "{:?}",
        sandbox.herdr_calls()
    );
}

#[test]
fn a_linked_plugin_without_a_version_is_still_left_as_is() {
    let sandbox = Sandbox::new();
    sandbox.listed(
        r#"{"plugin_id":"loopherd","enabled":true,"plugin_root":"/plugins/loopherd","source":{"kind":"local"}}"#,
    );

    let out = sandbox.install(&["--with-herdr-plugin"]);

    assert!(
        out.contains("linked from /plugins/loopherd; left as is"),
        "{out}"
    );
    assert!(sandbox.changes().is_empty(), "{:?}", sandbox.changes());
}

const PLUGIN_QUESTION: &str = "herdr plugin (recommended)";
const KEYS_QUESTION: &str = "Key bindings (optional) prefix+m opens the herd view, prefix+shift+m the view beside the shepherd. Off by default: it adds them to herdr's config.toml, apart from any key or action already bound. Add them? [y/N]";

#[test]
fn yes_to_the_keys_after_installing_the_plugin_binds_them() {
    let sandbox = Sandbox::new();

    let Some(out) = sandbox.on_terminal_with_path(&sandbox.path(), &[], "n\nn\ny\ny\n") else {
        return;
    };

    let plugin = out.find("herdr says: done").unwrap();
    let keys = out.find(KEYS_QUESTION).expect(&out);
    assert!(plugin < keys, "{out}");
    assert_eq!(sandbox.key_installs(), ["loopherd install-herdr-keys"]);
}

#[test]
fn the_keys_are_offered_when_the_plugin_is_already_installed() {
    let sandbox = Sandbox::new();
    sandbox.installed("0.3.0", "github");

    let Some(out) = sandbox.on_terminal_with_path(&sandbox.path(), &[], "n\nn\ny\n") else {
        return;
    };

    assert!(out.contains(KEYS_QUESTION), "{out}");
    assert_eq!(sandbox.key_installs(), ["loopherd install-herdr-keys"]);
}

#[test]
fn no_to_the_keys_binds_nothing() {
    let sandbox = Sandbox::new();
    sandbox.installed("0.3.0", "github");

    let Some(out) = sandbox.on_terminal_with_path(&sandbox.path(), &[], "n\nn\n\n") else {
        return;
    };

    let (_, answered) = out.split_once(KEYS_QUESTION).unwrap();
    assert!(answered.contains("- skipped"), "{out}");
    assert!(sandbox.key_installs().is_empty());
}

#[test]
fn without_the_plugin_the_keys_are_not_asked() {
    let sandbox = Sandbox::new();

    let Some(out) = sandbox.on_terminal_with_path(&sandbox.path(), &[], "n\nn\nn\ny\n") else {
        return;
    };

    assert!(!out.contains(KEYS_QUESTION), "{out}");
    assert!(
        out.contains("skipped herdr key bindings: loopherd's herdr plugin isn't installed"),
        "{out}"
    );
    assert!(sandbox.key_installs().is_empty());
}

#[test]
fn without_a_terminal_the_keys_are_not_asked() {
    let sandbox = Sandbox::new();
    sandbox.installed("0.3.0", "github");

    let out = sandbox.install(&[]);

    assert!(
        out.contains("skipped herdr key bindings (no terminal); add --with-herdr-keys to add them"),
        "{out}"
    );
    assert!(sandbox.key_installs().is_empty());
}

#[test]
fn without_herdr_on_path_the_keys_are_not_asked() {
    let sandbox = Sandbox::new();
    let bare = path_without_herdr(&sandbox.dir.path().join("bare-bin"));
    fs::remove_file(sandbox.fake_bin.join("herdr")).unwrap();
    let path = format!("{}:{bare}", sandbox.fake_bin.display());

    let Some(out) = sandbox.on_terminal_with_path(&path, &[], "n\nn\ny\n") else {
        return;
    };

    // Said once, for the plugin and the keys.
    assert_eq!(out.matches("no herdr on PATH").count(), 1, "{out}");
    assert!(!out.contains(KEYS_QUESTION), "{out}");
    assert!(sandbox.key_installs().is_empty());
}

#[test]
fn with_herdr_keys_binds_asking_nothing_else() {
    let sandbox = Sandbox::new();
    sandbox.installed("0.3.0", "github");

    let out = sandbox.install(&["--with-herdr-keys"]);

    assert_eq!(sandbox.key_installs(), ["loopherd install-herdr-keys"]);
    assert!(sandbox.changes().is_empty(), "{:?}", sandbox.changes());
    assert!(!out.contains("agent types"), "{out}");
}

#[test]
fn with_herdr_keys_and_the_plugin_flag_installs_then_binds() {
    let sandbox = Sandbox::new();

    sandbox.install(&["--with-herdr-plugin", "--with-herdr-keys"]);

    assert_eq!(sandbox.changes(), [format!("{INSTALL} --yes")]);
    assert_eq!(sandbox.key_installs(), ["loopherd install-herdr-keys"]);
}

#[test]
fn with_herdr_keys_skips_them_without_the_plugin() {
    let sandbox = Sandbox::new();

    let out = sandbox.install(&["--with-herdr-keys"]);

    assert!(
        out.contains("skipped herdr key bindings: loopherd's herdr plugin isn't installed"),
        "{out}"
    );
    assert!(sandbox.key_installs().is_empty());
}

#[test]
fn a_failed_key_binding_is_reported_and_the_install_goes_on() {
    let sandbox = Sandbox::new();
    sandbox.installed("0.3.0", "github");
    fs::write(sandbox.stub.join("keys-fail"), "").unwrap();

    let out = sandbox.run(&["--with-herdr-keys"]);

    assert!(out.status.success(), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("bad toml"), "{stderr}");
    assert!(
        stderr
            .contains("install: herdr key bindings failed; the rest of the install is unaffected"),
        "{stderr}"
    );
}

#[test]
fn no_extras_refuses_with_herdr_keys() {
    let sandbox = Sandbox::new();

    let out = sandbox.run(&["--no-extras", "--with-herdr-keys"]);

    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("--with-herdr-keys"),
        "{out:?}"
    );
}

#[test]
fn remove_skips_the_keys() {
    let sandbox = Sandbox::new();
    sandbox.installed("0.3.0", "github");

    sandbox.install(&["--remove", "--with-herdr-keys"]);

    assert!(sandbox.key_installs().is_empty());
}

#[test]
fn a_settings_run_never_writes_herdrs_config() {
    let sandbox = Sandbox::new();
    sandbox.installed("0.3.0", "github");
    let settings = sandbox.dir.path().join("claude/settings.json");

    let out = sandbox.install(&[
        "--with-herdr-keys",
        "--settings",
        settings.to_str().unwrap(),
    ]);

    assert!(sandbox.key_installs().is_empty());
    assert!(
        out.contains("skipped herdr key bindings: a --settings run never writes herdr's config"),
        "{out}"
    );
}

#[test]
fn a_plugin_list_herdr_cant_answer_skips_the_keys_saying_so() {
    let sandbox = Sandbox::new();
    fs::write(sandbox.stub.join("list-fails"), "").unwrap();

    let out = sandbox.install(&["--with-herdr-keys"]);

    assert!(
        out.contains("skipped herdr key bindings: herdr couldn't list its plugins"),
        "{out}"
    );
    assert!(sandbox.key_installs().is_empty());
}

#[test]
fn with_herdr_plugin_runs_herdr_under_a_timeout() {
    let sandbox = Sandbox::new();

    sandbox.install(&["--with-herdr-plugin"]);

    let runs = sandbox.timed_out_runs();
    assert!(
        runs.iter()
            .any(|r| r.starts_with("timeout ") && r.ends_with(&format!("{INSTALL} --yes"))),
        "{runs:?}"
    );
}

#[test]
fn herdrs_plugin_list_runs_under_a_timeout_that_kills_5s_after_its_term() {
    let sandbox = Sandbox::new();

    sandbox.install(&["--with-herdr-plugin"]);

    let runs = sandbox.timed_out_runs();
    assert!(
        runs.iter()
            .any(|r| r == "timeout -k 5 10 herdr plugin list --plugin loopherd --json"),
        "{runs:?}"
    );
}

#[test]
fn where_timeout_lacks_k_herdrs_plugin_list_runs_under_a_plain_timeout() {
    let sandbox = Sandbox::new();
    // Like BusyBox's timeout before 1.35.
    executable(
        &sandbox.fake_bin.join("timeout"),
        format!(
            "#!/bin/sh\necho \"timeout $*\" >> '{}/timeouts'\n[ \"$1\" != -k ] || {{ echo \"timeout: unrecognized option: k\" >&2; exit 1; }}\nshift\nexec \"$@\"\n",
            sandbox.stub.display()
        ),
    );

    sandbox.install(&["--with-herdr-plugin"]);

    let runs = sandbox.timed_out_runs();
    assert!(
        runs.iter()
            .any(|r| r == "timeout 10 herdr plugin list --plugin loopherd --json"),
        "{runs:?}"
    );
    assert_eq!(sandbox.changes(), [format!("{INSTALL} --yes")]);
}

#[test]
fn on_a_terminal_herdrs_plugin_list_has_no_terminal_to_stop_on() {
    let sandbox = Sandbox::new();

    let Some(out) = sandbox.on_terminal("y") else {
        return;
    };

    assert_eq!(
        fs::read_to_string(sandbox.stub.join("list-tty")).unwrap_or_default(),
        "",
        "{out}"
    );
    assert_eq!(sandbox.changes(), [INSTALL], "{out}");
}

#[test]
fn on_a_terminal_herdrs_plugin_list_never_reads_the_terminal() {
    let sandbox = Sandbox::new();

    let Some(_) = sandbox.on_terminal("y") else {
        return;
    };

    assert!(
        sandbox
            .herdr_calls()
            .iter()
            .any(|c| c.starts_with("herdr plugin list"))
    );
    assert_eq!(
        fs::read_to_string(sandbox.stub.join("list-stdin")).unwrap_or_default(),
        ""
    );
}

#[test]
fn on_a_terminal_the_install_runs_without_a_timeout_so_ctrl_c_reaches_it() {
    for (args, answers, run) in [
        (&[][..], "n\nn\ny\n", INSTALL.to_string()),
        (&["--with-herdr-plugin"][..], "", format!("{INSTALL} --yes")),
    ] {
        let sandbox = Sandbox::new();

        let Some(_) = sandbox.on_terminal_with_path(&sandbox.path(), args, answers) else {
            return;
        };

        assert_eq!(sandbox.changes(), [run], "{args:?}");
        let runs = sandbox.timed_out_runs();
        assert!(
            !runs.iter().any(|r| r.contains("plugin install")),
            "{args:?}: {runs:?}"
        );
    }
}

#[test]
fn on_a_terminal_with_stdin_redirected_the_install_still_runs_without_a_timeout() {
    let sandbox = Sandbox::new();

    let Some(_) =
        sandbox.on_terminal_with_path(&sandbox.path(), &["--with-herdr-plugin", "</dev/null"], "")
    else {
        return;
    };

    assert_eq!(sandbox.changes(), [format!("{INSTALL} --yes")]);
    let runs = sandbox.timed_out_runs();
    assert!(
        !runs.iter().any(|r| r.contains("plugin install")),
        "{runs:?}"
    );
}

#[test]
fn a_background_install_on_a_terminal_runs_herdr_under_a_timeout() {
    let sandbox = Sandbox::new();
    // set -m puts the job in its own process group, out of the terminal's foreground.
    let shell = format!(
        "exec bash -c \"set -m; '{}' --with-herdr-plugin </dev/null & wait \\$!\"",
        sandbox.root.join("scripts/install").display()
    );

    let Some(_) = sandbox.shell_on_terminal(&sandbox.path(), &shell, "") else {
        return;
    };

    assert_eq!(sandbox.changes(), [format!("{INSTALL} --yes")]);
    let runs = sandbox.timed_out_runs();
    assert!(
        runs.iter()
            .any(|r| r.starts_with("timeout ") && r.ends_with(&format!("{INSTALL} --yes"))),
        "{runs:?}"
    );
}

#[test]
fn an_install_backgrounded_by_a_script_runs_herdr_under_a_timeout() {
    let sandbox = Sandbox::new();
    // Without job control the job stays in the terminal's foreground group, but
    // bash starts it with SIGINT ignored, so Ctrl-C can't reach it.
    let shell = format!(
        "exec bash -c \"'{}' --with-herdr-plugin </dev/null & wait \\$!\"",
        sandbox.root.join("scripts/install").display()
    );

    let Some(_) = sandbox.shell_on_terminal(&sandbox.path(), &shell, "") else {
        return;
    };

    assert_eq!(sandbox.changes(), [format!("{INSTALL} --yes")]);
    let runs = sandbox.timed_out_runs();
    assert!(
        runs.iter()
            .any(|r| r.starts_with("timeout ") && r.ends_with(&format!("{INSTALL} --yes"))),
        "{runs:?}"
    );
}

#[test]
fn a_herdr_whose_version_fails_is_told_to_reinstall_and_the_install_goes_on() {
    let sandbox = Sandbox::new();
    sandbox.installed("0.2.9", "github");
    fs::write(sandbox.stub.join("version-fails"), "").unwrap();

    let out = sandbox.install(&["--with-herdr-plugin", "--with-herdr-keys"]);

    assert!(out.contains("and this herdr has no plugin update"), "{out}");
    assert!(sandbox.changes().is_empty(), "{:?}", sandbox.changes());
    assert_eq!(sandbox.key_installs(), ["loopherd install-herdr-keys"]);
}

#[test]
fn a_timed_out_plugin_install_is_said_and_the_install_goes_on() {
    let sandbox = Sandbox::new();
    fs::write(sandbox.stub.join("expires"), "").unwrap();

    let out = sandbox.run(&["--with-herdr-plugin"]);

    assert!(out.status.success(), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("install: herdr plugin install timed out"),
        "{stderr}"
    );
}

#[test]
fn a_herdr_without_plugin_update_is_not_offered_one() {
    let sandbox = Sandbox::new();
    sandbox.installed("0.2.9", "github");
    sandbox.herdr_version("0.9.3");

    let Some(out) = sandbox.on_terminal("y") else {
        return;
    };

    assert!(!out.contains("Update it?"), "{out}");
    assert!(
        out.contains(
            "loopherd's herdr plugin 0.2.9 is older than this checkout's 0.3.0, and herdr 0.9.3 has no plugin update (0.9.4 or later); reinstall it by hand: herdr plugin install junderdo/loopherd/herdr-plugin"
        ),
        "{out}"
    );
    assert!(sandbox.changes().is_empty(), "{:?}", sandbox.changes());
}

#[test]
fn with_herdr_plugin_a_herdr_without_plugin_update_updates_nothing() {
    for version in ["0.9.3", "unknown"] {
        let sandbox = Sandbox::new();
        sandbox.installed("0.2.9", "github");
        sandbox.herdr_version(version);

        let out = sandbox.install(&["--with-herdr-plugin"]);

        assert!(out.contains("reinstall it by hand"), "{version}: {out}");
        assert!(sandbox.changes().is_empty(), "{:?}", sandbox.changes());
    }
}

#[test]
fn a_herdr_with_plugin_update_is_offered_one() {
    for version in ["0.9.4", "0.10.0", "1.0.0"] {
        let sandbox = Sandbox::new();
        sandbox.installed("0.2.9", "github");
        sandbox.herdr_version(version);

        sandbox.install(&["--with-herdr-plugin"]);

        assert_eq!(sandbox.changes(), [format!("{UPDATE} --yes")], "{version}");
    }
}

#[test]
fn an_update_that_leaves_the_version_is_said() {
    let sandbox = Sandbox::new();
    sandbox.installed("0.2.9", "github");

    let out = sandbox.install(&["--with-herdr-plugin"]);

    assert!(
        out.contains(
            "loopherd's herdr plugin is still 0.2.9 after the update, not this checkout's 0.3.0: herdr updates from the ref it installed, or GitHub main doesn't have 0.3.0 yet (a branch, or an unpushed main), which no reinstall fixes until it's on main. For a pinned ref, reinstall it by hand: herdr plugin install junderdo/loopherd/herdr-plugin"
        ),
        "{out}"
    );
}

#[test]
fn an_update_that_moves_the_version_says_the_new_one() {
    let sandbox = Sandbox::new();
    sandbox.installed("0.2.9", "github");
    sandbox.updates_to("0.3.0");

    let out = sandbox.install(&["--with-herdr-plugin"]);

    assert!(
        out.contains("loopherd's herdr plugin is now 0.3.0"),
        "{out}"
    );
    assert!(!out.contains("still"), "{out}");
}

const HERDR_TOO_OLD: &str = "warning: herdr 0.8.2 is older than 0.9.5, the oldest loopherd supports; fix: upgrade herdr to 0.9.5 or later and restart its server";
const HERDR_OFFERS_SKIPPED: &str = "skipped loopherd's herdr plugin and herdr key bindings until herdr is upgraded; then run scripts/install --with-herdr-plugin --with-herdr-keys";

#[test]
fn a_herdr_older_than_loopherds_minimum_is_warned_about_and_neither_offer_runs() {
    let sandbox = Sandbox::new();
    sandbox.supports_herdr_from("0.9.5");
    sandbox.herdr_version("0.8.2");
    sandbox.installed("0.2.9", "github");

    let out = sandbox.install(&["--with-herdr-plugin", "--with-herdr-keys"]);

    assert!(out.contains(HERDR_TOO_OLD), "{out}");
    assert!(out.contains(HERDR_OFFERS_SKIPPED), "{out}");
    assert!(sandbox.changes().is_empty(), "{:?}", sandbox.changes());
    assert!(sandbox.key_installs().is_empty(), "{out}");
}

#[test]
fn on_a_terminal_a_too_old_herdr_is_warned_about_before_the_offers_and_neither_is_asked() {
    let sandbox = Sandbox::new();
    sandbox.supports_herdr_from("0.9.5");
    sandbox.herdr_version("0.8.2");
    sandbox.installed("0.2.9", "github");

    let Some(out) = sandbox.on_terminal("y") else {
        return;
    };

    assert!(
        out.contains(
            "- skipped: herdr 0.8.2 is older than 0.9.5, the oldest loopherd supports Upgrade \
             herdr and restart its server; then run scripts/install --with-herdr-plugin \
             --with-herdr-keys"
        ),
        "{out}"
    );
    assert!(!out.contains(PLUGIN_QUESTION), "{out}");
    assert!(!out.contains("Key bindings ("), "{out}");
    assert!(sandbox.changes().is_empty(), "{:?}", sandbox.changes());
    assert!(sandbox.key_installs().is_empty(), "{out}");
}

#[test]
fn a_herdr_at_or_above_loopherds_minimum_gets_the_offers_as_before() {
    for version in ["0.9.5", "0.9.10", "0.10.0", "0.9.5-rc.1", "1.0.0-beta.1"] {
        let sandbox = Sandbox::new();
        sandbox.supports_herdr_from("0.9.5");
        sandbox.herdr_version(version);

        let out = sandbox.install(&["--with-herdr-plugin", "--with-herdr-keys"]);

        assert!(!out.contains("warning: "), "{version}: {out}");
        assert_eq!(
            sandbox.changes(),
            [format!("{INSTALL} --yes")],
            "{version}: {out}"
        );
        assert_eq!(
            sandbox.key_installs(),
            ["loopherd install-herdr-keys"],
            "{version}"
        );
    }
}

#[test]
fn a_herdr_version_that_cant_be_read_is_warned_about_and_neither_offer_runs() {
    let failing = Sandbox::new();
    fs::write(failing.stub.join("version-fails"), "").unwrap();
    let garbled = Sandbox::new();
    fs::write(garbled.stub.join("version"), "herdr nightly\n").unwrap();
    for (sandbox, said) in [
        (&failing, " (exit status 1)"),
        (&garbled, " (\"herdr nightly\")"),
    ] {
        sandbox.supports_herdr_from("0.9.5");
        sandbox.installed("0.2.9", "github");

        let out = sandbox.install(&["--with-herdr-plugin", "--with-herdr-keys"]);

        let warning = format!(
            "warning: can't read herdr's version from herdr --version{said}; loopherd needs 0.9.5 or later; fix: upgrade herdr to 0.9.5 or later and restart its server"
        );
        assert!(out.contains(&warning), "{out}");
        assert!(out.contains(HERDR_OFFERS_SKIPPED), "{out}");
        assert!(sandbox.changes().is_empty(), "{:?}", sandbox.changes());
        assert!(sandbox.key_installs().is_empty(), "{out}");
    }
}

#[test]
fn herdrs_version_is_read_under_a_timeout() {
    let sandbox = Sandbox::new();
    sandbox.supports_herdr_from("0.9.5");

    sandbox.install(&["--with-herdr-plugin"]);

    assert!(
        sandbox
            .timed_out_runs()
            .iter()
            .any(|run| run.ends_with("herdr --version")),
        "{:?}",
        sandbox.timed_out_runs()
    );
}

#[test]
fn a_loopherd_too_old_to_name_its_minimum_gets_the_offers_as_before() {
    let sandbox = Sandbox::new();
    sandbox.herdr_version("0.8.2");

    let out = sandbox.install(&["--with-herdr-plugin"]);

    assert!(!out.contains("warning: herdr"), "{out}");
    assert_eq!(sandbox.changes(), [format!("{INSTALL} --yes")]);
}

#[test]
fn an_update_on_a_too_old_herdr_warns_and_leaves_the_plugin_and_bindings() {
    let sandbox = Sandbox::new();
    sandbox.supports_herdr_from("0.9.5");
    sandbox.herdr_version("0.8.2");
    sandbox.installed("0.2.9", "github");

    let out = sandbox.install(&["--update"]);

    assert!(out.contains(HERDR_TOO_OLD), "{out}");
    assert!(!out.contains(HERDR_OFFERS_SKIPPED), "{out}");
    assert!(sandbox.changes().is_empty(), "{:?}", sandbox.changes());
    assert!(sandbox.key_installs().is_empty(), "{out}");
}

#[test]
fn no_extras_checks_no_herdr_version() {
    let sandbox = Sandbox::new();
    sandbox.supports_herdr_from("0.9.5");
    sandbox.herdr_version("0.8.2");

    let out = sandbox.install(&["--no-extras"]);

    assert!(!out.contains("warning: herdr"), "{out}");
    assert!(
        !sandbox
            .herdr_calls()
            .contains(&"herdr --version".to_string())
    );
}

#[test]
fn a_herdr_that_says_more_after_its_version_still_has_it_read() {
    let sandbox = Sandbox::new();
    sandbox.supports_herdr_from("0.9.5");
    sandbox.herdr_version("0.8.2");
    sandbox.herdr_version_says_more();

    let out = sandbox.install(&["--with-herdr-plugin"]);

    assert!(out.contains(HERDR_TOO_OLD), "{out}");
}

#[test]
fn a_herdr_without_plugin_update_that_says_more_is_named_by_its_version_line() {
    let sandbox = Sandbox::new();
    sandbox.installed("0.2.9", "github");
    sandbox.herdr_version("0.9.3");
    sandbox.herdr_version_says_more();

    let out = sandbox.install(&["--with-herdr-plugin"]);

    assert!(
        out.contains("and herdr 0.9.3 has no plugin update"),
        "{out}"
    );
}

#[test]
fn a_herdr_just_below_the_minimum_is_too_old() {
    let sandbox = Sandbox::new();
    sandbox.supports_herdr_from("0.9.5");
    sandbox.herdr_version("0.9.4");

    let out = sandbox.install(&["--with-herdr-plugin"]);

    assert!(
        out.contains("warning: herdr 0.9.4 is older than 0.9.5, the oldest loopherd supports"),
        "{out}"
    );
    assert!(sandbox.changes().is_empty(), "{:?}", sandbox.changes());
}

#[test]
fn a_settings_run_checks_no_herdr_version() {
    let sandbox = Sandbox::new();
    sandbox.supports_herdr_from("0.9.5");
    sandbox.herdr_version("0.8.2");
    let settings = sandbox.dir.path().join("claude/settings.json");

    let out = sandbox.install(&[
        "--with-herdr-plugin",
        "--settings",
        settings.to_str().unwrap(),
    ]);

    assert!(!out.contains("warning: herdr"), "{out}");
    assert!(
        !sandbox
            .herdr_calls()
            .contains(&"herdr --version".to_string())
    );
}

#[test]
fn on_a_terminal_herdr_runs_that_ask_nothing_get_no_terminal_for_stdin() {
    for (installed, run) in [(None, INSTALL), (Some("0.2.9"), UPDATE)] {
        let sandbox = Sandbox::new();
        if let Some(version) = installed {
            sandbox.installed(version, "github");
        }

        let Some(_) = sandbox.on_terminal_with_path(&sandbox.path(), &["--with-herdr-plugin"], "")
        else {
            return;
        };

        assert_eq!(sandbox.changes(), [format!("{run} --yes")]);
        assert_eq!(
            fs::read_to_string(sandbox.stub.join("read-the-terminal")).unwrap_or_default(),
            "",
            "{run}"
        );
    }
}

#[test]
fn a_release_installs_herdr_calls_that_ask_nothing_get_no_terminal_for_stdin() {
    let fresh_at_a_ref = Sandbox::new();
    fresh_at_a_ref.installs_at_a_ref();
    let fresh_without_a_ref = Sandbox::new();
    let older_without_plugin_update = Sandbox::new();
    older_without_plugin_update.installed("0.2.9", "github");
    older_without_plugin_update.herdr_version("0.9.3");
    for (sandbox, versions_read) in [
        (fresh_at_a_ref, 0),
        (fresh_without_a_ref, 1),
        (older_without_plugin_update, 2),
    ] {
        let shell = format!(
            "LOOPHERD_EXTRAS_RELEASE=v0.3.0 exec '{}' --with-herdr-plugin",
            sandbox.root.join("scripts/install").display()
        );

        let Some(said) = sandbox.shell_on_terminal(&sandbox.path(), &shell, "") else {
            return;
        };

        let calls = sandbox.herdr_calls();
        assert!(
            calls.contains(&"herdr plugin install --help".to_string()),
            "{calls:?}"
        );
        assert_eq!(
            calls.iter().filter(|c| *c == "herdr --version").count(),
            versions_read,
            "{calls:?}"
        );
        assert_eq!(
            fs::read_to_string(sandbox.stub.join("read-the-terminal")).unwrap_or_default(),
            "",
            "{said}"
        );
    }
}
