//! `loopherd init` through the binary, against a temp repo and a fake `gh`.

mod fakes;
mod no_herdr;
#[path = "common/terminal.rs"]
mod terminal;

use fakes::executable;
use std::ffi::OsStr;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;

use tempfile::TempDir;

/// Answers the gh calls init and the written herd make from JSON fixtures in
/// its own directory, applying `--jq` with jq, and logs each call with its
/// GH_TOKEN. An `auth-plain.out` or `.err` file makes it a gh without
/// `auth status --json`, printing that file on stdout or stderr instead, and
/// exiting with the code in `auth-plain.status`, if any. A `methods-fail` file
/// fails the repo's merge-methods read with its text, a `labels-fail` file
/// fails `label list` with its text, and a `token-fails` file fails
/// `auth token` with its text.
const FAKE_GH: &str = r#"#!/bin/sh
ulimit -S -f unlimited
dir=$(dirname "$0")
echo "GH_TOKEN=$GH_TOKEN $*" >> "$dir/calls"
filter=.
prev=
for arg in "$@"; do
  [ "$prev" = --jq ] && filter=$arg
  prev=$arg
done
case "$1 $2" in
  "auth token")
    if [ -f "$dir/token-fails" ]; then cat "$dir/token-fails" >&2; exit 1; fi
    echo "tok-$4"; exit 0 ;;
  "label create")
    jq --arg name "$3" '. + [{name: $name}]' < "$dir/labels.json" > "$dir/labels.new" || exit 1
    mv "$dir/labels.new" "$dir/labels.json"; exit 0 ;;
  "auth status")
    if [ -f "$dir/auth-fails" ]; then cat "$dir/auth-fails" >&2; exit 1; fi
    if [ -f "$dir/auth-plain.out" ] || [ -f "$dir/auth-plain.err" ]; then
      case " $* " in
        *" --json "*) printf 'unknown flag: --json\n\nUsage:  gh auth status [flags]\n' >&2; exit 1 ;;
      esac
      [ -f "$dir/auth-plain.out" ] && cat "$dir/auth-plain.out"
      [ -f "$dir/auth-plain.err" ] && cat "$dir/auth-plain.err" >&2
      exit "$(cat "$dir/auth-plain.status" 2>/dev/null || echo 0)"
    fi
    fixture=auth.json ;;
  "repo view")
    case " $* " in
      *squashMergeAllowed*) [ -f "$dir/methods-fail" ] && { cat "$dir/methods-fail" >&2; exit 1; } ;;
    esac
    fixture=repo.json ;;
  "label list")
    if [ -f "$dir/labels-fail" ]; then cat "$dir/labels-fail" >&2; exit 1; fi
    fixture=labels.json ;;
  "issue list") fixture=issues.json ;;
  "issue view") fixture=issue.json ;;
  *) echo "fake gh: unexpected $*" >&2; exit 1 ;;
esac
# As gh's own --jq: a null result is a blank line, any jq error exits 1, and
# lines end LF, which -b keeps a Windows jq to. -b needs jq 1.7 or later.
jq -b -r "($filter) | if . == null then \"\" else . end" < "$dir/$fixture" || exit 1
"#;

const TEMPLATE_REPO: &str = "widgets";

/// Names a template for a test binary this one starts to copy, instead of
/// building its own.
const TEMPLATE_VAR: &str = "LOOPHERD_TEST_INIT_TEMPLATE";

/// Starts the line on stderr that names a template this process built.
const TEMPLATE_BUILT: &str = "built the fixture template ";

static TEMPLATE: OnceLock<PathBuf> = OnceLock::new();

/// The root every fixture copies: the one [`TEMPLATE_VAR`] names, or one built
/// by [`Fixture::build_template`].
fn machine_template() -> &'static Path {
    TEMPLATE.get_or_init(|| {
        if let Some(given) = std::env::var_os(TEMPLATE_VAR).filter(|given| !given.is_empty()) {
            return given.into();
        }
        // Named at random, not by process id: runs in separate pid namespaces
        // can share an id and this directory.
        let template = Fixture {
            root: tempfile::Builder::new()
                .prefix("init-template-")
                .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
                .unwrap(),
            dir: TEMPLATE_REPO.into(),
        };
        template.build_template();
        // Rust drops no static, so the C runtime deletes it. On Windows a run
        // with a failed test may skip this: libtest ends it with ExitProcess.
        assert_eq!(unsafe { atexit(delete_built_template) }, 0);
        let built = template.root.keep();
        eprintln!("{TEMPLATE_BUILT}{}", built.display());
        built
    })
}

unsafe extern "C" {
    fn atexit(callback: extern "C" fn()) -> std::ffi::c_int;
}

/// Registered only by a process that built its template.
extern "C" fn delete_built_template() {
    if let Some(built) = TEMPLATE.get() {
        let _ = fs::remove_dir_all(built);
    }
}

/// The template a test binary run with `--nocapture` says it built.
fn template_built_by(out: &Output) -> Option<PathBuf> {
    text(&out.stderr)
        .lines()
        .find_map(|line| Some(line.split_once(TEMPLATE_BUILT)?.1.into()))
}

/// Copies the tree at `from` into `to`. On Unix a child process writes the
/// copies, for the reason [`executable`] gives.
#[cfg(unix)]
fn copy_tree(from: &Path, to: &Path) {
    let status = Command::new("cp")
        .arg("-a")
        .arg(from.join("."))
        .arg(to)
        .status()
        .unwrap();
    assert!(
        status.success(),
        "copying {} to {}",
        from.display(),
        to.display()
    );
}

/// As on Unix, with each junction remade to point into `to`.
#[cfg(windows)]
fn copy_tree(from: &Path, to: &Path) {
    let from_real = dunce::canonicalize(from).unwrap();
    let mut dirs = vec![PathBuf::new()];
    while let Some(dir) = dirs.pop() {
        fs::create_dir_all(to.join(&dir)).unwrap();
        for entry in fs::read_dir(from.join(&dir)).unwrap() {
            let entry = entry.unwrap();
            let relative = dir.join(entry.file_name());
            let kind = entry.file_type().unwrap();
            // A junction reads as a symlink.
            if kind.is_symlink() {
                let target = dunce::canonicalize(entry.path()).unwrap();
                let inside = target.strip_prefix(&from_real).unwrap();
                junction::create(to.join(inside), to.join(&relative)).unwrap();
            } else if kind.is_dir() {
                dirs.push(relative);
            } else {
                fs::copy(entry.path(), to.join(&relative)).unwrap();
            }
        }
    }
}

const ALL_LEAD_DEFAULTS_OFF: &str = "[lead_defaults]\nmerge = false\ninstall = false\n\
    rebase = false\nnew_tasks = false\ndesign_escalation = false\nblocked_dialogs = false\n\
    follow_ups_ready = false\n";

struct Fixture {
    root: TempDir,
    dir: String,
}

impl Fixture {
    /// A repo `widgets` whose origin is `acme/widgets` on GitHub, with gh
    /// logged in as `logins`, no labels and no issues.
    fn new(logins: &[&str]) -> Fixture {
        Fixture::in_dir("widgets", logins)
    }

    /// As [`Fixture::new`], with the repo in a directory named `dir`.
    fn in_dir(dir: &str, logins: &[&str]) -> Fixture {
        let fixture = Fixture {
            root: tempfile::tempdir().unwrap(),
            dir: dir.into(),
        };
        copy_tree(machine_template(), fixture.root.path());
        if dir != TEMPLATE_REPO {
            fs::rename(fixture.root.path().join(TEMPLATE_REPO), fixture.repo()).unwrap();
        }
        let hosts: Vec<String> = logins
            .iter()
            .map(|login| format!(r#"{{"login": "{login}", "state": "success"}}"#))
            .collect();
        fixture.gh_json(
            "auth.json",
            &format!(r#"{{"hosts": {{"github.com": [{}]}}}}"#, hosts.join(", ")),
        );
        fixture
    }

    /// Everything but gh's logins, made once per test binary and copied into
    /// each fixture, since starting git and loopherd per test is slow on Windows.
    fn build_template(&self) {
        let repo = self.repo();
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "trunk"]);
        git(
            &repo,
            &["remote", "add", "origin", "git@github.com:acme/widgets.git"],
        );
        fs::create_dir_all(self.gh_dir()).unwrap();
        executable(&self.gh_dir().join("gh"), FAKE_GH);
        self.gh_json("auth.json", r#"{"hosts": {"github.com": []}}"#);
        self.allow_merges(true, false);
        self.gh_json("labels.json", "[]");
        self.gh_json("issues.json", "[]");
        fs::create_dir_all(self.config()).unwrap();
        // Every lead switch set, so a lead on a terminal asks none of them.
        fs::write(self.config().join("config.toml"), ALL_LEAD_DEFAULTS_OFF).unwrap();
        fs::create_dir_all(self.state()).unwrap();
        self.set_up_machine();
        assert!(!self.gh_dir().join("calls").exists(), "setup called gh");
    }

    /// A herdr that answers on a stub socket with loopherd's plugin, and
    /// loopherd's hooks installed, so init's setup checks pass.
    fn set_up_machine(&self) {
        let plugins = serde_json::json!({
            "id": "cli:plugin",
            "result": {"type": "plugin_list", "plugins": [{
                "plugin_id": "loopherd", "name": "loopherd", "enabled": true,
                "version": env!("CARGO_PKG_VERSION"),
                "plugin_root": "/src/loopherd/herdr-plugin", "source": {"kind": "github"},
            }]},
        });
        fs::write(self.gh_dir().join("plugins.json"), plugins.to_string()).unwrap();
        executable(
            &self.gh_dir().join("herdr"),
            "#!/bin/sh\ncase \"$*\" in\n\
             'status server --json') echo '{\"running\":true,\"version\":\"9.9.9\",\"socket\":\"/run/stub/herdr.sock\"}' ;;\n\
             'plugin list --plugin loopherd --json') cat \"$(dirname \"$0\")/plugins.json\" ;;\n\
             *) exit 64 ;;\nesac\n",
        );
        fs::create_dir_all(self.home()).unwrap();
        assert_ok(&self.loopherd(&["install-hook"]));
    }

    fn home(&self) -> PathBuf {
        self.root.path().join("home")
    }

    fn repo(&self) -> PathBuf {
        self.root.path().join(&self.dir)
    }

    fn gh_dir(&self) -> PathBuf {
        self.root.path().join("fake-gh")
    }

    fn config(&self) -> PathBuf {
        self.root.path().join("config")
    }

    fn state(&self) -> PathBuf {
        self.root.path().join("state")
    }

    fn herds(&self) -> PathBuf {
        self.config().join("herds")
    }

    /// The repo's path as loopherd prints it: canonical, without Windows' `\\?\` prefix.
    fn shown_repo(&self) -> PathBuf {
        dunce::canonicalize(self.repo()).unwrap()
    }

    /// The merge methods the repo allows, with `main` its default branch.
    fn allow_merges(&self, squash: bool, merge_commit: bool) {
        self.gh_json(
            "repo.json",
            &format!(
                r#"{{"defaultBranchRef": {{"name": "main"}}, "squashMergeAllowed": {squash}, "mergeCommitAllowed": {merge_commit}}}"#
            ),
        );
    }

    fn gh_json(&self, name: &str, json: &str) {
        fs::write(self.gh_dir().join(name), json).unwrap();
    }

    fn gh_calls(&self) -> String {
        fs::read_to_string(self.gh_dir().join("calls")).unwrap_or_default()
    }

    fn loopherd(&self, args: &[&str]) -> Output {
        self.run(Command::new(env!("CARGO_BIN_EXE_loopherd")).args(args))
    }

    /// `loopherd init` under a file-size limit that `file` outgrows but every
    /// file init writes before it fits; the limit comes from what init writes here.
    #[cfg(unix)]
    fn init_failing_to_write(&self, file: &str) -> Output {
        self.init_failing_to_write_with(file, &[])
    }

    /// As [`Fixture::init_failing_to_write`], passing `extra` to init.
    #[cfg(unix)]
    fn init_failing_to_write_with(&self, file: &str, extra: &[&str]) -> Output {
        assert_ok(&self.init(extra));
        let order: Vec<&str> = [
            "widgets-lead.md",
            "widgets-grill.md",
            "widgets-grill-batch.md",
            "widgets.toml",
        ]
        .into_iter()
        .filter(|name| self.herds().join(name).exists())
        .collect();
        let sizes: Vec<u64> = order
            .iter()
            .map(|name| fs::metadata(self.herds().join(name)).unwrap().len())
            .collect();
        let at = order.iter().position(|name| *name == file).unwrap();
        fs::remove_dir_all(self.herds()).unwrap();
        // ulimit -f counts 512-byte blocks.
        let blocks = match sizes[..at].iter().max() {
            None => (sizes[at] - 1) / 512,
            Some(earlier) => earlier.div_ceil(512),
        };
        assert!(
            sizes[at] > blocks * 512,
            "{file} ({} bytes) fits in the {blocks} blocks the files before it need",
            sizes[at]
        );
        let mut command = fakes::sh();
        command
            .args([
                "-c",
                r#"ulimit -S -f "$1"; trap '' XFSZ; shift; exec "$@""#,
                "sh",
                &blocks.to_string(),
                env!("CARGO_BIN_EXE_loopherd"),
                "init",
            ])
            .args(Fixture::CHECKS)
            .args(extra);
        self.run(&mut command)
    }

    /// Runs `command` in the repo unless it names its own directory.
    fn run(&self, command: &mut Command) -> Output {
        self.isolated(command).output().unwrap()
    }

    fn isolated<'a>(&self, command: &'a mut Command) -> &'a mut Command {
        if command.get_current_dir().is_none() {
            command.current_dir(self.repo());
        }
        // A test that sets or removes HOME keeps its own.
        if !command.get_envs().any(|(key, _)| key == HOME) {
            command.env(HOME, self.home());
        }
        let built = Path::new(env!("CARGO_BIN_EXE_loopherd")).parent().unwrap();
        let path = fakes::path_before([self.gh_dir().as_path(), built]);
        isolate_git_config(command)
            .env("PATH", path)
            .env("LOOPHERD_CONFIG_DIR", self.config())
            .env("XDG_STATE_HOME", self.state())
            .env("CLAUDE_CONFIG_DIR", self.config().join("claude"))
            .env_remove("HERDR_SOCKET_PATH")
            .env_remove("HERDR_PANE_ID")
            .env_remove("LOOPHERD_BROKER_OF")
            .env_remove("HERDR_WORKSPACE_ID")
            .env_remove("GH_TOKEN")
    }

    const CHECKS: [&str; 4] = ["--check", "cargo test", "--check", "cargo fmt --check"];

    fn init(&self, extra: &[&str]) -> Output {
        let mut args = vec!["init"];
        args.extend(Fixture::CHECKS);
        args.extend(extra);
        self.loopherd(&args)
    }

    fn herd_file_names(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(self.herds())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// Everything under the config dir, so a refusal can be shown to change nothing.
    /// Claude's own dir, where the fixture installed loopherd's hooks, is left out.
    fn config_listing(&self) -> Vec<(PathBuf, String)> {
        let mut out = vec![];
        let mut dirs = vec![self.config()];
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path == self.config().join("claude") {
                    continue;
                }
                match path.is_dir() {
                    true => dirs.push(path),
                    false => out.push((path.clone(), fs::read_to_string(&path).unwrap())),
                }
            }
        }
        out.sort();
        out
    }
}

/// Hides the user's, system and caller's git config, whose `safe.directory = *`
/// (set on GitHub runners) would stop git refusing a repo it is told to distrust.
/// A test's own `GIT_CONFIG_COUNT`/`GIT_CONFIG_PARAMETERS` is kept.
fn isolate_git_config(command: &mut Command) -> &mut Command {
    for inherited in ["GIT_CONFIG_PARAMETERS", "GIT_CONFIG_COUNT"] {
        if !command.get_envs().any(|(key, _)| key == inherited) {
            command.env_remove(inherited);
        }
    }
    command
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
}

fn git_command(dir: &Path) -> Command {
    let mut command = Command::new("git");
    isolate_git_config(&mut command).current_dir(dir);
    command
}

fn git(dir: &Path, args: &[&str]) {
    let status = git_command(dir).args(args).status().unwrap();
    assert!(status.success(), "git {args:?}");
}

fn read_only(path: &Path) {
    let mut permissions = fs::metadata(path).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(path, permissions).unwrap();
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn assert_ok(out: &Output) {
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout:\n{}\nstderr:\n{}",
        text(&out.stdout),
        text(&out.stderr)
    );
}

const ISSUES: &str = r#"[
  {"number": 7, "title": "Add the frobnicator!", "labels": [{"name": "ready-for-agent"}]},
  {"number": 8, "title": "Crash on empty input", "labels": [{"name": "ready-for-agent"}, {"name": "bug"}, {"name": "skill:diagnosing-bugs"}]},
  {"number": 9, "title": "Waits on 7", "labels": [{"name": "ready-for-agent"}, {"name": "blocked"}]},
  {"number": 10, "title": "Which colour?", "labels": [{"name": "needs-info"}, {"name": "ready-for-agent"}]},
  {"number": 11, "title": "Pick a licence", "labels": [{"name": "ready-for-agent"}, {"name": "ready-for-human"}]},
  {"number": 12, "title": "Fix the setup guide's typos in four more places", "labels": [{"name": "documentation"}, {"name": "ready-for-agent"}]}
]"#;

#[test]
fn init_writes_a_herd_whose_feed_lists_the_repos_ready_issues() {
    let fixture = Fixture::new(&["acme"]);
    fixture.gh_json("issues.json", ISSUES);

    let out = fixture.init(&[]);

    assert_ok(&out);
    let herds = fixture.loopherd(&["herds"]);
    assert_ok(&herds);
    assert!(
        text(&herds.stdout).contains("loopherd feed widgets  (template issue, max 3, low_at 6)"),
        "{}",
        text(&herds.stdout)
    );
    let feed = fixture.loopherd(&["feed", "widgets", "--dry-run"]);
    assert_ok(&feed);
    assert_eq!(
        text(&feed.stdout),
        "would add wid-7 (template issue)\n\
         would add wid-8 (template issue)\n\
         would add wid-12 (template issue)\n\
         widgets: 0 would retire, 3 would add, 0 skipped, 0 errors\n"
    );
}

#[test]
fn the_herd_file_opens_by_naming_the_github_repo_its_issues_come_from() {
    let fixture = Fixture::new(&["acme"]);

    assert_ok(&fixture.init(&[]));

    let herd = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();
    assert!(
        herd.starts_with("# Herd widgets: one worker per ready GitHub issue in acme/widgets.\n"),
        "{herd}"
    );
}

#[test]
fn the_queue_names_each_issues_branch_type_skill_and_slug_from_its_labels_and_title() {
    let fixture = Fixture::new(&["acme"]);
    fixture.gh_json("issues.json", ISSUES);
    assert_ok(&fixture.init(&[]));
    let source = fixture.loopherd(&["herd", "get", "widgets", "queue.source"]);
    let source: String = toml::from_str::<toml::Table>(&format!("v = {}", text(&source.stdout)))
        .unwrap()["v"]
        .as_str()
        .unwrap()
        .into();

    let tasks = fakes::snippet_sh()
        .args(["-c", &source])
        .env("PATH", fakes::path_before([fixture.gh_dir()]))
        .output()
        .unwrap();

    assert_eq!(
        text(&tasks.stdout),
        "7 feat tdd add-the-frobnicator\n\
         8 fix diagnosing-bugs crash-on-empty-input\n\
         12 docs tdd fix-the-setup-guide-s\n"
    );
    assert!(
        fixture.gh_calls().contains(
            "GH_TOKEN=tok-acme issue list --repo acme/widgets --state open --label ready-for-agent"
        ),
        "{}",
        fixture.gh_calls()
    );
}

#[test]
fn the_worker_prompt_claims_builds_checks_opens_a_closing_pr_and_reports() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[]));

    let herd = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();

    for expected in [
        r#"branch = "{type}/{number}-{slug}""#,
        "GH_TOKEN=$(gh auth token --user {gh_account}) gh issue view {number} --repo acme/widgets \
         --comments",
        "GH_TOKEN=$(gh auth token --user {gh_account}) gh issue comment {number} --repo acme/widgets \
         --body \"claimed by {name}\"",
        "GH_TOKEN=$(gh auth token --user {gh_account}) gh issue edit {number} --repo acme/widgets \
         --add-assignee {gh_account}",
        "GH_TOKEN=$(gh auth token --user {gh_account}) gh pr create --repo acme/widgets",
        "GH_TOKEN=$(gh auth token --user {gh_account}) gh issue edit {number} --repo acme/widgets \
         --add-label needs-info",
        "the {skill} skill",
        "cargo test",
        "cargo fmt --check",
        "--base main",
        "Closes #{number}",
        "loopherd report --kind done",
        "\"bug\": \"fix\", \"documentation\": \"docs\"",
    ] {
        assert!(herd.contains(expected), "missing {expected:?} in\n{herd}");
    }
}

#[test]
fn the_herds_done_and_merged_checks_ask_github_as_the_hosts_account_and_it_records_its_own() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[]));

    let get = |key: &str| text(&fixture.loopherd(&["herd", "get", "widgets", key]).stdout);

    assert_eq!(herd_toml(&fixture)["gh_account"].as_str(), Some("acme"));
    assert_eq!(
        get("template.issue.done"),
        "\"GH_TOKEN=$(gh auth token --user {gh_account}) gh issue view {number} --repo acme/widgets \
         --json state --jq .state | grep -qx CLOSED\"\n"
    );
    assert_eq!(
        get("template.issue.merged"),
        "\"GH_TOKEN=$(gh auth token --user {gh_account}) gh pr list --repo acme/widgets --head {branch} \
         --state merged --json number --jq '.[].number' | grep .\"\n"
    );
}

#[test]
fn the_lead_takes_its_switches_from_lead_defaults_and_a_prompt_file_beside_the_herd() {
    let fixture = Fixture::new(&["acme"]);
    fs::write(
        fixture.config().join("config.toml"),
        "[lead_defaults]\nmerge = true\nrebase = true\n",
    )
    .unwrap();

    assert_ok(&fixture.init(&[]));

    let herds = text(&fixture.loopherd(&["herds"]).stdout);
    assert!(
        herds.contains(
            "switches: merge on (herd file), install off (herd file), rebase on (herd file), \
             new_tasks off (herd file), design_escalation off (herd file), \
             blocked_dialogs off (herd file), follow_ups_ready off (herd file)"
        ),
        "{herds}"
    );
    let lead = fs::read_to_string(fixture.herds().join("widgets-lead.md")).unwrap();
    assert!(lead.contains("{switches}"), "{lead}");
    assert!(
        lead.contains("Your review-round limit: {review_rounds}."),
        "{lead}"
    );
    assert!(
        lead.contains(
            "re-arm after every exit but `{herd} drained`: on that, report done and\n   \
             stop. On `<member> merged`, run `loopherd feed {herd}`,\n   \
             which retires it once its issue is closed. On `<name> claimable`, feed."
        ),
        "{lead}"
    );
}

#[test]
fn init_prints_the_files_it_wrote_and_the_next_steps() {
    let fixture = Fixture::new(&["acme"]);

    let out = fixture.init(&[]);

    assert_ok(&out);
    let stdout = text(&out.stdout);
    for expected in [
        format!("wrote {}", fixture.herds().join("widgets.toml").display()),
        format!(
            "wrote {}",
            fixture.herds().join("widgets-lead.md").display()
        ),
        format!(
            "wrote {}",
            fixture.herds().join("widgets-grill.md").display()
        ),
        "trust dialog".into(),
        "init never accepts it for you".into(),
        "\"Setting up a project\" in `loopherd --skill --section shepherd`".into(),
        "loopherd herds".into(),
        "loopherd feed widgets --dry-run".into(),
        "loopherd lead widgets".into(),
    ] {
        assert!(
            stdout.contains(&expected),
            "missing {expected:?} in\n{stdout}"
        );
    }
}

#[test]
fn herd_names_the_herd_file() {
    let fixture = Fixture::new(&["acme"]);

    assert_ok(&fixture.init(&["--herd", "gadgets"]));

    assert!(fixture.herds().join("gadgets.toml").is_file());
    assert!(fixture.herds().join("gadgets-lead.md").is_file());
}

#[test]
fn init_creates_only_the_missing_labels_as_the_account() {
    let fixture = Fixture::new(&["acme"]);
    fixture.gh_json(
        "labels.json",
        r#"[{"name": "bug"}, {"name": "ready-for-agent"}, {"name": "blocked"}]"#,
    );

    let out = fixture.init(&[]);

    assert_ok(&out);
    let creates: Vec<String> = fixture
        .gh_calls()
        .lines()
        .filter(|call| call.contains("label create"))
        .map(|call| call.split(" --description").next().unwrap().to_string())
        .collect();
    assert_eq!(
        creates,
        [
            "GH_TOKEN=tok-acme label create needs-info --repo acme/widgets",
            "GH_TOKEN=tok-acme label create ready-for-human --repo acme/widgets",
            "GH_TOKEN=tok-acme label create herd:widgets --repo acme/widgets",
        ]
    );
    let stdout = text(&out.stdout);
    assert!(stdout.contains("created label needs-info"), "{stdout}");
    assert!(stdout.contains("created label ready-for-human"), "{stdout}");
}

#[test]
fn the_account_is_the_logged_in_one_matching_the_remote_owner() {
    let fixture = Fixture::new(&["someone", "Acme"]);

    assert_ok(&fixture.init(&[]));

    let herd = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();
    assert!(herd.contains("gh auth token --user Acme)"), "{herd}");
    assert!(!herd.contains("--user someone"), "{herd}");
}

#[test]
fn without_a_matching_account_gh_account_is_required_and_its_absence_names_the_accounts() {
    let fixture = Fixture::new(&["someone", "other"]);

    let out = fixture.init(&[]);

    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        text(&out.stderr),
        "loopherd init: no logged-in gh account matches the remote owner acme \
         (found: someone, other); pass --gh-account <login>\n"
    );
    assert!(!fixture.herds().exists());
}

#[test]
fn gh_account_picks_the_account() {
    let fixture = Fixture::new(&["someone", "other"]);

    assert_ok(&fixture.init(&["--gh-account", "other"]));

    let herd = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();
    assert!(herd.contains("gh auth token --user other)"), "{herd}");
}

#[test]
fn a_gh_account_that_is_not_logged_in_is_an_error() {
    let fixture = Fixture::new(&["someone"]);

    let out = fixture.init(&["--gh-account", "nobody"]);

    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        text(&out.stderr),
        "loopherd init: gh has no logged-in account nobody (found: someone)\n"
    );
}

#[test]
fn a_remote_that_is_not_on_github_is_an_error() {
    let fixture = Fixture::new(&["acme"]);
    git(
        &fixture.repo(),
        &[
            "remote",
            "set-url",
            "origin",
            "https://gitlab.com/acme/widgets.git",
        ],
    );

    let out = fixture.init(&[]);

    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        text(&out.stderr),
        "loopherd init: origin https://gitlab.com/acme/widgets.git is not a GitHub repo; \
         pass --repo <owner>/<name>\n"
    );
}

#[test]
fn an_https_remote_names_the_repo_too() {
    let fixture = Fixture::new(&["acme"]);
    git(
        &fixture.repo(),
        &[
            "remote",
            "set-url",
            "origin",
            "https://github.com/acme/widgets",
        ],
    );

    assert_ok(&fixture.init(&[]));

    let herd = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();
    assert!(herd.contains("--repo acme/widgets"), "{herd}");
}

#[test]
fn a_rerun_without_a_terminal_or_flags_changes_nothing_and_says_the_herd_is_up_to_date() {
    for tracker in TRACKERS {
        let fixture = Fixture::with_herd(tracker);
        let before = fixture.config_listing();
        fs::remove_file(fixture.gh_dir().join("calls")).unwrap();

        let out = fixture.loopherd(&["init"]);

        assert_ok(&out);
        assert_eq!(
            text(&out.stdout),
            "herd widgets is up to date\n",
            "{tracker:?}"
        );
        assert_eq!(fixture.config_listing(), before, "{tracker:?}");
        assert_eq!(fixture.gh_calls(), "", "{tracker:?}");
    }
}

#[test]
fn a_rerun_without_a_terminal_changes_what_flags_set_and_lists_pending_migrations() {
    for tracker in TRACKERS {
        let fixture = Fixture::with_herd(tracker);
        let file = fixture.herds().join("widgets.toml");
        let behind = fs::read_to_string(&file)
            .unwrap()
            .replace("follow_ups_ready = false\n", "");
        fs::write(&file, &behind).unwrap();

        let out = fixture.loopherd(&["init", "--max", "5", "--context-limit", "100000"]);

        assert_ok(&out);
        let shown = text(&out.stdout);
        assert!(
            shown.contains("-max = 3\n+max = 5\n"),
            "{tracker:?}: {shown}"
        );
        assert!(
            shown.contains("+context_limit = 100000\n"),
            "{tracker:?}: {shown}"
        );
        assert!(
            shown.ends_with(
                "widgets: 1 new feature: lead-follow-ups-ready\n  run: loopherd herd upgrade widgets\n"
            ),
            "{tracker:?}: {shown}"
        );
        assert_eq!(fixture.herd_get_int("queue.max"), 5);
        assert_eq!(fixture.herd_get_int("template.issue.context_limit"), 100000);
        assert!(
            !fs::read_to_string(&file)
                .unwrap()
                .contains("follow_ups_ready"),
            "{tracker:?}"
        );
    }
}

#[test]
fn a_rerun_changes_max_in_a_crlf_herd_file_or_one_without_a_final_newline() {
    for (name, shape) in [
        (
            "crlf",
            (|text: &str| text.replace('\n', "\r\n")) as fn(&str) -> String,
        ),
        ("no final newline", |text: &str| text.trim_end().to_string()),
    ] {
        let fixture = Fixture::new(&["acme"]);
        assert_ok(&fixture.init(&["--with", "wayfinding", "--with", "grill-batch"]));
        let file = fixture.herds().join("widgets.toml");
        let was = shape(&fs::read_to_string(&file).unwrap());
        fs::write(&file, &was).unwrap();

        let out = fixture.loopherd(&["init", "--max", "5"]);

        assert_ok(&out);
        let ending = if name == "crlf" { "\r\n" } else { "\n" };
        let now = fs::read_to_string(&file).unwrap();
        // toml_edit ends the file with a newline.
        assert_eq!(
            now.replace(&format!("max = 5{ending}"), &format!("max = 3{ending}"))
                .trim_end(),
            was.trim_end(),
            "{name}"
        );
    }
}

#[test]
fn a_rerun_switches_a_leads_merge_guard_to_credentials_as_a_fresh_init_writes_it() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[
        "--merge-guard",
        "credentials",
        "--with",
        "wayfinding",
        "--with",
        "grill-batch",
    ]));
    let guarded = without_locks(fixture.config_listing());
    fs::remove_dir_all(fixture.herds()).unwrap();
    assert_ok(&fixture.init(&["--with", "wayfinding", "--with", "grill-batch"]));

    let out = fixture.loopherd(&["init", "--merge-guard", "credentials"]);

    assert_ok(&out);
    assert!(
        text(&out.stdout).contains("loopherd merge-guard widgets"),
        "{}",
        text(&out.stdout)
    );
    assert_eq!(without_locks(fixture.config_listing()), guarded);
}

#[test]
fn a_rerun_keeps_a_context_limit_a_later_config_put_over_the_cap() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[
        "--with",
        "groom",
        "--with",
        "wayfinding",
        "--with",
        "grill-batch",
    ]));
    let file = fixture.herds().join("widgets.toml");
    let over = fs::read_to_string(&file).unwrap().replace(
        "[template.issue]\n",
        "[template.issue]\ncontext_limit = 5000000\n",
    );
    fs::write(&file, &over).unwrap();

    let out = fixture.loopherd(&["init"]);

    assert_ok(&out);
    assert_eq!(text(&out.stdout), "herd widgets is up to date\n");
    assert_eq!(fs::read_to_string(&file).unwrap(), over);
}

#[test]
fn a_rerun_naming_a_herd_that_runs_another_repo_is_refused() {
    for tracker in TRACKERS {
        let fixture = Fixture::with_herd(tracker);
        fs::write(
            fixture.herds().join("gadgets.toml"),
            "repo = \"/elsewhere/gadgets\"\n",
        )
        .unwrap();
        let before = fixture.config_listing();

        let out = fixture.init(&["--herd", "gadgets"]);

        assert_eq!(out.status.code(), Some(1), "{tracker:?}");
        assert_eq!(
            text(&out.stderr),
            "loopherd init: herd gadgets already points at /elsewhere/gadgets; \
             pass --herd <name> to name this repo's herd\n",
            "{tracker:?}"
        );
        assert_eq!(fixture.config_listing(), before, "{tracker:?}");
    }
}

#[test]
fn init_recreates_a_herd_after_herd_remove() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[]));
    assert_ok(&fixture.loopherd(&["herd", "remove", "widgets"]));

    let out = fixture.init(&[]);

    assert_ok(&out);
    for file in ["widgets.toml", "widgets-lead.md", "widgets-grill.md"] {
        assert!(fixture.herds().join(file).is_file(), "{file}");
    }
}

#[test]
fn init_refuses_changing_nothing_when_the_lead_prompt_exists() {
    let fixture = Fixture::new(&["acme"]);
    fs::create_dir_all(fixture.herds()).unwrap();
    fs::write(fixture.herds().join("widgets-lead.md"), "mine").unwrap();
    let before = fixture.config_listing();

    let out = fixture.init(&[]);

    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        text(&out.stderr),
        format!(
            "loopherd init: {} already exists; init never replaces a lead prompt; pass --no-lead to write the herd without a lead\n",
            fixture.herds().join("widgets-lead.md").display()
        )
    );
    assert_eq!(fixture.config_listing(), before);
    assert_eq!(fixture.gh_calls(), "");
}

#[test]
fn init_refuses_a_herd_name_that_points_at_another_repo() {
    let fixture = Fixture::new(&["acme"]);
    fs::create_dir_all(fixture.herds()).unwrap();
    fs::write(
        fixture.herds().join("widgets.toml"),
        "repo = \"/elsewhere/widgets\"\n",
    )
    .unwrap();
    let before = fixture.config_listing();

    let out = fixture.init(&[]);

    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        text(&out.stderr),
        "loopherd init: herd widgets already points at /elsewhere/widgets; \
         pass --herd <name> to name this repo's herd\n"
    );
    assert_eq!(fixture.config_listing(), before);
    assert_eq!(fixture.gh_calls(), "");
}

#[test]
fn origins_over_ssh_or_with_credentials_name_the_repo_too() {
    for url in [
        "ssh://git@github.com/acme/widgets.git",
        "ssh://git@ssh.github.com:443/acme/widgets.git",
        "https://user@github.com/acme/widgets.git",
        "https://www.github.com/acme/widgets",
        "git@GitHub.com:acme/widgets.git",
    ] {
        let fixture = Fixture::new(&["acme"]);
        git(&fixture.repo(), &["remote", "set-url", "origin", url]);

        assert_ok(&fixture.init(&[]));

        let herd = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();
        assert!(herd.contains("--repo acme/widgets"), "{url}: {herd}");
    }
}

#[test]
fn existing_labels_match_whatever_their_case() {
    let fixture = Fixture::new(&["acme"]);
    fixture.gh_json(
        "labels.json",
        r#"[{"name": "Ready-For-Agent"}, {"name": "Blocked"}, {"name": "needs-info"}]"#,
    );

    assert_ok(&fixture.init(&[]));

    let calls = fixture.gh_calls();
    let creates: Vec<&str> = calls
        .lines()
        .filter_map(|call| call.split_once("label create "))
        .map(|(_, rest)| rest.split(' ').next().unwrap())
        .collect();
    assert_eq!(creates, ["ready-for-human", "herd:widgets"]);
}

#[test]
fn the_queue_reads_labels_whatever_their_case_and_skips_unusable_skill_labels() {
    let fixture = Fixture::new(&["acme"]);
    fixture.gh_json(
        "issues.json",
        r#"[
  {"number": 1, "title": "Held", "labels": [{"name": "Ready-For-Agent"}, {"name": "Blocked"}]},
  {"number": 2, "title": "Odd skill", "labels": [{"name": "ready-for-agent"}, {"name": "skill:two words"}, {"name": "Bug"}]},
  {"number": 3, "title": "Empty skill", "labels": [{"name": "ready-for-agent"}, {"name": "skill:"}]}
]"#,
    );
    assert_ok(&fixture.init(&[]));

    let feed = fixture.loopherd(&["feed", "widgets", "--dry-run"]);

    assert_ok(&feed);
    assert_eq!(
        text(&feed.stdout),
        "would add wid-2 (template issue)\n\
         would add wid-3 (template issue)\n\
         widgets: 0 would retire, 2 would add, 0 skipped, 0 errors\n"
    );
    let herd = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();
    assert!(herd.contains("ascii_downcase"), "{herd}");
}

#[test]
fn a_repo_without_a_default_branch_is_an_error_before_any_change() {
    let fixture = Fixture::new(&["acme"]);
    fixture.gh_json("repo.json", r#"{"defaultBranchRef": null}"#);

    let out = fixture.init(&[]);

    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        text(&out.stderr),
        "loopherd init: acme/widgets has no default branch yet; push a first commit\n"
    );
    assert!(!fixture.gh_calls().contains("label create"));
    assert!(!fixture.herds().join("widgets.toml").exists());
}

#[test]
fn a_check_naming_a_placeholder_of_init_stays_literal() {
    let fixture = Fixture::new(&["acme"]);

    assert_ok(&fixture.loopherd(&["init", "--check", "echo @SWITCHES@ {x}"]));

    let herd = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();
    assert!(herd.contains("`echo @SWITCHES@ {{x}}`"), "{herd}");
}

#[test]
fn a_herd_name_with_a_control_character_is_refused() {
    let fixture = Fixture::new(&["acme"]);

    let out = fixture.init(&["--herd", "x\ny"]);

    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        text(&out.stderr),
        "loopherd init: \"x\\ny\" can't name a herd: it needs a lowercase letter then at most \
         26 of a-z, 0-9, _ and -, to name its lead; pass --herd <name>\n"
    );
}

#[cfg(unix)]
#[test]
fn a_dangling_symlink_at_the_herd_file_is_refused_before_any_label_is_created() {
    let fixture = Fixture::new(&["acme"]);
    fs::create_dir_all(fixture.herds()).unwrap();
    std::os::unix::fs::symlink("/nonexistent", fixture.herds().join("widgets.toml")).unwrap();

    let out = fixture.init(&[]);

    assert_eq!(out.status.code(), Some(1));
    assert_eq!(fixture.gh_calls(), "");
}

#[cfg(unix)]
#[test]
fn a_dangling_herds_link_is_refused_before_any_label_is_created() {
    let fixture = Fixture::new(&["acme"]);
    fs::create_dir_all(fixture.config()).unwrap();
    std::os::unix::fs::symlink("/nonexistent", fixture.herds()).unwrap();

    let out = fixture.init(&[]);

    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        text(&out.stderr),
        format!(
            "loopherd init: {} is a dangling symlink; init won't write through it\n",
            fixture.herds().display()
        )
    );
    assert!(
        !fixture.gh_calls().contains("label "),
        "{}",
        fixture.gh_calls()
    );
}

fn assert_refused(fixture: &Fixture, out: &Output, stderr: &str) {
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stdout));
    assert_eq!(text(&out.stderr), stderr);
    assert!(!fixture.herds().exists());
}

fn herd_repo(fixture: &Fixture, herd: &str) -> String {
    let file = fs::read_to_string(fixture.herds().join(format!("{herd}.toml"))).unwrap();
    toml::from_str::<toml::Table>(&file).unwrap()["repo"]
        .as_str()
        .unwrap()
        .into()
}

#[test]
fn a_repo_dir_that_cant_name_a_lead_is_refused_before_any_gh_call() {
    for dir in ["MyApp", "foo.github.io", "2048", &"a".repeat(28)] {
        let fixture = Fixture::in_dir(dir, &["acme"]);

        let out = fixture.init(&[]);

        assert_refused(
            &fixture,
            &out,
            &format!(
                "loopherd init: {dir:?} can't name a herd: it needs a lowercase letter then at \
                 most 26 of a-z, 0-9, _ and -, to name its lead; pass --herd <name>\n"
            ),
        );
        assert_eq!(fixture.gh_calls(), "", "{dir}");
    }
}

#[test]
fn herd_names_a_herd_for_a_repo_dir_that_cant() {
    let fixture = Fixture::in_dir("MyApp", &["acme"]);

    assert_ok(&fixture.init(&["--herd", &"a".repeat(27)]));
}

#[test]
fn an_ssh_host_alias_origin_needs_repo() {
    let fixture = Fixture::new(&["acme"]);
    git(
        &fixture.repo(),
        &[
            "remote",
            "set-url",
            "origin",
            "git@github-personal:acme/widgets.git",
        ],
    );

    assert_refused(
        &fixture,
        &fixture.init(&[]),
        "loopherd init: origin git@github-personal:acme/widgets.git is not a GitHub repo; \
         pass --repo <owner>/<name>\n",
    );
    assert_ok(&fixture.init(&["--repo", "acme/widgets"]));

    let herd = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();
    assert!(herd.contains("--repo acme/widgets"), "{herd}");
}

#[test]
fn a_repo_without_an_origin_needs_repo() {
    let fixture = Fixture::new(&["acme"]);
    git(&fixture.repo(), &["remote", "remove", "origin"]);

    assert_refused(
        &fixture,
        &fixture.init(&[]),
        &format!(
            "loopherd init: {} has no origin remote; pass --repo <owner>/<name>\n",
            fixture.shown_repo().display()
        ),
    );
    assert_ok(&fixture.init(&["--repo", "acme/widgets"]));
}

#[test]
fn an_owner_repo_or_login_outside_githubs_characters_is_refused() {
    let fixture = Fixture::new(&["acme"]);
    git(
        &fixture.repo(),
        &[
            "remote",
            "set-url",
            "origin",
            "git@github.com:ac$me/widgets.git",
        ],
    );
    assert_refused(
        &fixture,
        &fixture.init(&[]),
        "loopherd init: origin git@github.com:ac$me/widgets.git is not a GitHub repo; \
         pass --repo <owner>/<name>\n",
    );
    assert_refused(
        &fixture,
        &fixture.init(&["--repo", "acme/wid gets"]),
        "loopherd init: --repo \"acme/wid gets\" is not <owner>/<name>\n",
    );

    let fixture = Fixture::new(&["ac me"]);
    assert_refused(
        &fixture,
        &fixture.init(&["--gh-account", "ac me"]),
        "loopherd init: gh has no logged-in account; run `gh auth login`\n",
    );
}

#[test]
fn gh_account_matches_whatever_its_case() {
    let fixture = Fixture::new(&["someone", "other"]);

    assert_ok(&fixture.init(&["--gh-account", "OTHER"]));

    let herd = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();
    assert!(herd.contains("gh auth token --user other)"), "{herd}");
}

#[test]
fn without_a_logged_in_gh_account_init_says_to_log_in() {
    let fixture = Fixture::new(&[]);

    assert_refused(
        &fixture,
        &fixture.init(&[]),
        "loopherd init: gh has no logged-in account; run `gh auth login`\n",
    );
}

#[test]
fn the_logins_come_from_auth_status_json_where_gh_has_it() {
    let fixture = Fixture::new(&["acme"]);

    assert_ok(&fixture.init(&[]));

    let calls = fixture.gh_calls();
    assert!(calls.contains("auth status --json hosts"), "{calls}");
    assert!(!calls.contains("--hostname"), "{calls}");
}

#[test]
fn on_a_gh_without_auth_status_json_the_logins_come_from_its_account_lines() {
    let fixture = Fixture::new(&[]);
    fixture.gh_json(
        "auth-plain.out",
        "github.com\n  \u{2713} Logged in to github.com account someone (keyring)\n  \
         - Active account: true\n  - Git operations protocol: ssh\n\n  \
         \u{2713} Logged in to github.com account Acme (keyring)\n  - Active account: false\n",
    );

    assert_ok(&fixture.init(&[]));

    let herd = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();
    assert!(herd.contains("gh auth token --user Acme)"), "{herd}");
    let calls = fixture.gh_calls();
    assert!(
        calls.contains("auth status --hostname github.com"),
        "{calls}"
    );
}

#[test]
fn on_an_older_gh_the_logins_come_from_its_logged_in_as_lines_on_stderr() {
    let fixture = Fixture::new(&[]);
    fixture.gh_json(
        "auth-plain.err",
        "github.com\n  \u{2713} Logged in to github.com as someone (oauth_token)\n  \
         \u{2713} Git operations for github.com configured to use https protocol.\n  \
         \u{2713} Token: gho_************************************\n",
    );

    assert_ok(&fixture.init(&["--gh-account", "someone"]));

    let herd = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();
    assert!(herd.contains("gh auth token --user someone)"), "{herd}");
}

#[test]
fn the_plain_auth_status_fallback_keeps_the_login_filter_and_errors() {
    let fixture = Fixture::new(&[]);
    fixture.gh_json(
        "auth-plain.out",
        "  \u{2713} Logged in to github.com account .hidden (keyring)\n  \
         \u{2713} Logged in to github.com account -flag (keyring)\n  \
         \u{2713} Logged in to github.com account someone (keyring)\n",
    );

    let out = fixture.init(&[]);

    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        text(&out.stderr),
        "loopherd init: no logged-in gh account matches the remote owner acme \
         (found: someone); pass --gh-account <login>\n"
    );
}

#[test]
fn a_failed_plain_auth_status_without_a_login_is_refused_with_ghs_own_error() {
    let fixture = Fixture::new(&[]);
    fixture.gh_json(
        "auth-plain.err",
        "github.com\n  X Timeout trying to log in to github.com account acme (keyring)\n",
    );
    fixture.gh_json("auth-plain.status", "1");

    assert_refused(
        &fixture,
        &fixture.init(&[]),
        "loopherd init: gh auth status --hostname github.com: github.com\n  \
         X Timeout trying to log in to github.com account acme (keyring)\n",
    );
}

#[test]
fn a_plain_auth_status_that_exits_0_without_a_login_is_refused_with_ghs_own_output() {
    let fixture = Fixture::new(&[]);
    fixture.gh_json(
        "auth-plain.out",
        "github.com\n  X Timeout trying to log in to github.com account acme (keyring)\n",
    );

    assert_refused(
        &fixture,
        &fixture.init(&[]),
        "loopherd init: gh auth status --hostname github.com: github.com\n  \
         X Timeout trying to log in to github.com account acme (keyring)\n",
    );
}

#[test]
fn a_plain_auth_status_naming_only_an_empty_login_is_refused_with_ghs_own_error() {
    let fixture = Fixture::new(&[]);
    fixture.gh_json(
        "auth-plain.err",
        "github.com\n  X github.com: api call failed: HTTP 401: Bad credentials\n  \
         \u{2713} Logged in to github.com as  (keyring)\n",
    );
    fixture.gh_json("auth-plain.status", "1");

    assert_refused(
        &fixture,
        &fixture.init(&[]),
        "loopherd init: gh auth status --hostname github.com: github.com\n  \
         X github.com: api call failed: HTTP 401: Bad credentials\n  \
         \u{2713} Logged in to github.com as  (keyring)\n",
    );
}

#[test]
fn the_plain_auth_status_fallback_without_a_login_passes_on_ghs_advice() {
    let fixture = Fixture::new(&[]);
    fixture.gh_json(
        "auth-plain.err",
        "You are not logged into any GitHub hosts. To log in, run: gh auth login\n",
    );
    fixture.gh_json("auth-plain.status", "1");

    assert_refused(
        &fixture,
        &fixture.init(&[]),
        "loopherd init: gh auth status --hostname github.com: You are not logged into \
         any GitHub hosts. To log in, run: gh auth login\n",
    );
}

#[test]
fn a_failed_plain_auth_status_with_a_login_still_offers_it() {
    let fixture = Fixture::new(&[]);
    fixture.gh_json(
        "auth-plain.err",
        "github.com\n  \u{2713} Logged in to github.com account acme (keyring)\n  \
         X Failed to log in to github.com account other (keyring)\n",
    );
    fixture.gh_json("auth-plain.status", "1");

    assert_ok(&fixture.init(&[]));
}

#[test]
fn a_gh_auth_status_failure_other_than_the_unknown_flag_is_its_own_error() {
    let fixture = Fixture::new(&["acme"]);
    fixture.gh_json("auth-fails", "error connecting to api.github.com\n");

    let out = fixture.init(&[]);

    assert_eq!(out.status.code(), Some(1));
    let stderr = text(&out.stderr);
    assert!(
        stderr.contains("error connecting to api.github.com"),
        "{stderr}"
    );
    assert!(!fixture.gh_calls().contains("--hostname"));
}

#[test]
fn init_without_herd_on_a_repo_with_two_herds_asks_which_one() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[]));
    assert_ok(&fixture.init(&["--herd", "gizmos"]));
    let before = fixture.config_listing();
    fs::remove_file(fixture.gh_dir().join("calls")).unwrap();

    let out = fixture.init(&[]);

    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        text(&out.stderr),
        format!(
            "loopherd init: herds gizmos and widgets run {}; pass --herd <name> to pick one\n",
            fixture.shown_repo().display()
        )
    );
    assert_eq!(fixture.config_listing(), before);
    assert_eq!(fixture.gh_calls(), "");
}

#[test]
fn init_refuses_a_second_herd_on_a_local_tracker_it_cant_split_by_label() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--tracker", "local"]));
    let before = fixture.config_listing();

    let out = fixture.init(&["--herd", "gizmos"]);

    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out.stderr).contains(
            "already has a herd, and init writes herd: label filters only for GitHub issues"
        ),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(fixture.config_listing(), before);
}

#[cfg(unix)]
#[test]
fn a_failed_herd_file_write_leaves_neither_file_and_a_rerun_succeeds() {
    let fixture = Fixture::new(&["acme"]);

    let out = fixture.init_failing_to_write("widgets.toml");

    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).starts_with(&format!(
            "loopherd init: write {}",
            fixture.herds().join("widgets.toml").display()
        )),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(fixture.herd_file_names(), [".herds.lock"]);
    assert_ok(&fixture.init(&[]));
}

#[cfg(unix)]
#[test]
fn a_failed_lead_prompt_write_leaves_no_file() {
    let fixture = Fixture::new(&["acme"]);

    let out = fixture.init_failing_to_write("widgets-lead.md");

    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out.stderr).starts_with(&format!(
            "loopherd init: write {}",
            fixture.herds().join("widgets-lead.md").display()
        )),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(fixture.herd_file_names(), [".herds.lock"]);
}

#[cfg(unix)]
#[test]
fn a_failed_grill_prompt_write_leaves_no_file() {
    let fixture = Fixture::new(&["acme"]);

    let out = fixture.init_failing_to_write("widgets-grill.md");

    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out.stderr).starts_with(&format!(
            "loopherd init: write {}",
            fixture.herds().join("widgets-grill.md").display()
        )),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(fixture.herd_file_names(), [".herds.lock"]);
}

#[test]
fn init_refuses_changing_nothing_when_the_grill_prompt_exists() {
    let fixture = Fixture::new(&["acme"]);
    fs::create_dir_all(fixture.herds()).unwrap();
    fs::write(fixture.herds().join("widgets-grill.md"), "mine").unwrap();
    let before = fixture.config_listing();

    let out = fixture.init(&[]);

    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        text(&out.stderr),
        format!(
            "loopherd init: {} already exists; init never replaces a grill prompt\n",
            fixture.herds().join("widgets-grill.md").display()
        )
    );
    assert_eq!(fixture.config_listing(), before);
    assert_eq!(fixture.gh_calls(), "");
}

// Windows forbids a quote in a file name.
#[cfg(unix)]
#[test]
fn a_repo_path_with_a_quote_is_written_as_a_toml_string() {
    let fixture = Fixture::in_dir("wid\"gets", &["acme"]);

    assert_ok(&fixture.init(&["--herd", "widgets"]));

    assert_eq!(
        herd_repo(&fixture, "widgets"),
        fixture.repo().to_string_lossy()
    );
}

#[test]
fn a_check_with_a_triple_quote_is_refused() {
    let fixture = Fixture::new(&["acme"]);

    let out = fixture.loopherd(&["init", "--check", "echo '''"]);

    assert_refused(
        &fixture,
        &out,
        "loopherd init: \"echo '''\" can't go in the worker prompt: it has ''' or a control \
         character\n",
    );
    assert_eq!(fixture.gh_calls(), "");
}

#[test]
fn init_from_a_subdirectory_points_the_herd_at_the_repo_root() {
    let fixture = Fixture::new(&["acme"]);
    let sub = fixture.repo().join("src/deep");
    fs::create_dir_all(&sub).unwrap();

    assert_ok(
        &fixture.run(
            Command::new(env!("CARGO_BIN_EXE_loopherd"))
                .args(["init", "--check", "cargo test"])
                .current_dir(&sub),
        ),
    );

    assert_eq!(
        herd_repo(&fixture, "widgets"),
        fixture.shown_repo().to_string_lossy()
    );
}

#[test]
fn a_herd_name_with_an_uppercase_letter_or_a_space_after_the_first_is_refused() {
    for herd in ["mYApp", "x y"] {
        let fixture = Fixture::new(&["acme"]);

        assert_refused(
            &fixture,
            &fixture.init(&["--herd", herd]),
            &format!(
                "loopherd init: {herd:?} can't name a herd: it needs a lowercase letter then at \
                 most 26 of a-z, 0-9, _ and -, to name its lead; pass --herd <name>\n"
            ),
        );
    }
}

#[test]
fn a_repo_name_starting_with_a_dot_is_accepted_from_repo() {
    let fixture = Fixture::new(&["acme"]);

    assert_ok(&fixture.init(&["--repo", "acme/.github"]));

    let herd = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();
    assert!(
        herd.contains("GitHub issue #{number} of acme/.github"),
        "{herd}"
    );
    assert!(herd.contains("--repo acme/.github"), "{herd}");
}

#[test]
fn a_repo_name_starting_with_a_dot_is_accepted_from_origin() {
    let fixture = Fixture::new(&["acme"]);
    git(
        &fixture.repo(),
        &[
            "remote",
            "set-url",
            "origin",
            "git@github.com:acme/.github.git",
        ],
    );

    assert_ok(&fixture.init(&[]));

    let herd = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();
    assert!(
        herd.contains("GitHub issue #{number} of acme/.github"),
        "{herd}"
    );
    assert!(herd.contains("--repo acme/.github"), "{herd}");
}

#[test]
fn an_owner_name_starting_with_a_dot_is_accepted() {
    let fixture = Fixture::new(&["acme"]);

    assert_ok(&fixture.init(&["--repo", ".acme/widgets", "--gh-account", "acme"]));

    let herd = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();
    assert!(herd.contains("--repo .acme/widgets"), "{herd}");
}

#[test]
fn an_origin_that_is_a_path_step_once_its_git_suffix_is_stripped_is_refused() {
    for url in ["git@github.com:acme/..git", "git@github.com:acme/...git"] {
        let fixture = Fixture::new(&["acme"]);
        git(&fixture.repo(), &["remote", "set-url", "origin", url]);

        assert_refused(
            &fixture,
            &fixture.init(&[]),
            &format!(
                "loopherd init: origin {url} is not a GitHub repo; pass --repo <owner>/<name>\n"
            ),
        );
        assert_eq!(fixture.gh_calls(), "", "{url}");
    }
}

#[test]
fn a_gh_login_starting_with_a_dot_is_not_offered() {
    let fixture = Fixture::new(&[".acme"]);

    assert_refused(
        &fixture,
        &fixture.init(&["--gh-account", ".acme"]),
        "loopherd init: gh has no logged-in account; run `gh auth login`\n",
    );
}

#[test]
fn repo_refuses_a_name_that_is_a_path_step_an_option_or_has_a_git_suffix() {
    for slug in [
        "acme/.",
        "acme/..",
        "acme/-widgets",
        "-acme/widgets",
        "./widgets",
        "../widgets",
        "acme/widgets.git",
    ] {
        let fixture = Fixture::new(&["acme"]);

        assert_refused(
            &fixture,
            &fixture.init(&[&format!("--repo={slug}")]),
            &format!("loopherd init: --repo {slug:?} is not <owner>/<name>\n"),
        );
        assert_eq!(fixture.gh_calls(), "", "{slug}");
    }
}

#[cfg(unix)]
#[test]
fn init_refuses_while_a_herd_file_it_cant_read_could_run_this_repo() {
    for (contents, mode) in [
        ("repo = [", 0o644),
        ("repo = \"/x\"\nunknown = 1\n", 0o644),
        ("repo = \"/x\"\n", 0o000),
    ] {
        let fixture = Fixture::new(&["acme"]);
        fs::create_dir_all(fixture.herds()).unwrap();
        let broken = fixture.herds().join("old.toml");
        fs::write(&broken, contents).unwrap();
        fs::set_permissions(&broken, fs::Permissions::from_mode(mode)).unwrap();

        let out = fixture.init(&[]);

        assert_eq!(out.status.code(), Some(1), "{contents}");
        assert!(
            text(&out.stderr).starts_with(&format!(
                "loopherd init: can't tell which repo {} runs; fix or remove it",
                broken.display()
            )),
            "{}",
            text(&out.stderr)
        );
        assert_eq!(fixture.gh_calls(), "");
        assert!(!fixture.herds().join("widgets.toml").exists());
    }
}

#[cfg(unix)]
#[test]
fn a_toml_directory_or_dangling_symlink_among_the_herds_doesnt_stop_init() {
    let fixture = Fixture::new(&["acme"]);
    fs::create_dir_all(fixture.herds().join("dir.toml")).unwrap();
    std::os::unix::fs::symlink("/nonexistent", fixture.herds().join("x.toml")).unwrap();

    assert_ok(&fixture.init(&[]));
}

fn repo_file(fixture: &Fixture, path: &str) -> String {
    fs::read_to_string(fixture.repo().join(path)).unwrap()
}

#[test]
fn without_a_tracker_doc_init_writes_githubs_and_the_default_labels_uncommitted() {
    let fixture = Fixture::new(&["acme"]);

    let out = fixture.init(&[]);

    assert_ok(&out);

    let tracker = repo_file(&fixture, "docs/agents/issue-tracker.md");
    assert!(
        tracker.starts_with("# Issue tracker: GitHub\n"),
        "{tracker}"
    );
    assert!(tracker.contains("`gh` CLI"), "{tracker}");
    let labels = repo_file(&fixture, "docs/agents/triage-labels.md");
    for role in [
        "needs-triage",
        "needs-info",
        "ready-for-agent",
        "ready-for-human",
        "wontfix",
    ] {
        assert!(
            labels.contains(&format!("| `{role}` | `{role}` |")),
            "missing {role} in\n{labels}"
        );
    }
    let log = git_command(&fixture.repo())
        .args(["rev-list", "--all", "--count"])
        .output()
        .unwrap();
    assert_eq!(text(&log.stdout), "0\n");
    let status = git_command(&fixture.repo())
        .args(["status", "--porcelain", "--untracked-files=all"])
        .output()
        .unwrap();
    assert_eq!(
        text(&status.stdout),
        "?? AGENTS.md\n?? docs/agents/issue-tracker.md\n?? docs/agents/loopherd.md\n\
         ?? docs/agents/shepherd.md\n?? docs/agents/triage-labels.md\n"
    );
    assert!(
        text(&out.stdout).contains(
            "wrote docs/agents/issue-tracker.md (uncommitted)\n\
             wrote docs/agents/triage-labels.md (uncommitted)\n"
        ),
        "{}",
        text(&out.stdout)
    );
}

#[test]
fn an_existing_doc_naming_another_tracker_gets_a_placeholder_source_herds_reports_invalid() {
    let fixture = Fixture::new(&["acme"]);
    let doc = "# Issue tracker: Jira\n\nIssues live in the WID project.\n";
    fs::create_dir_all(fixture.repo().join("docs/agents")).unwrap();
    fs::write(fixture.repo().join("docs/agents/issue-tracker.md"), doc).unwrap();

    let out = fixture.init(&[]);

    assert_ok(&out);
    assert!(
        text(&out.stdout).contains(&format!(
            "Fill in from docs/agents/issue-tracker.md, in {}: [queue] source",
            fixture.herds().join("widgets.toml").display()
        )),
        "{}",
        text(&out.stdout)
    );
    assert_eq!(repo_file(&fixture, "docs/agents/issue-tracker.md"), doc);
    assert!(!fixture.repo().join("docs/agents/triage-labels.md").exists());
    assert!(
        !fixture.gh_calls().contains("label "),
        "{}",
        fixture.gh_calls()
    );
    let herds = fixture.loopherd(&["herds"]);
    assert_eq!(herds.status.code(), Some(1));
    assert!(
        text(&herds.stdout).contains("invalid widgets.toml: queue: source is empty"),
        "{}",
        text(&herds.stdout)
    );
    let feed = fixture.loopherd(&["feed", "widgets", "--dry-run"]);
    assert_ne!(feed.status.code(), Some(0));
}

#[test]
fn an_existing_github_doc_gets_the_github_snippets_and_is_left_as_it_was() {
    let fixture = Fixture::new(&["acme"]);
    fixture.gh_json("issues.json", ISSUES);
    let doc = "# Issue tracker: GitHub\n\nOur own words.\n";
    fs::create_dir_all(fixture.repo().join("docs/agents")).unwrap();
    fs::write(fixture.repo().join("docs/agents/issue-tracker.md"), doc).unwrap();

    assert_ok(&fixture.init(&[]));

    assert_eq!(repo_file(&fixture, "docs/agents/issue-tracker.md"), doc);
    assert!(!fixture.repo().join("docs/agents/triage-labels.md").exists());
    let feed = fixture.loopherd(&["feed", "widgets", "--dry-run"]);
    assert_ok(&feed);
    assert!(
        text(&feed.stdout).ends_with("widgets: 0 would retire, 3 would add, 0 skipped, 0 errors\n"),
        "{}",
        text(&feed.stdout)
    );
}

#[test]
fn triage_labels_name_the_claimable_filter_the_question_label_and_the_created_labels() {
    let fixture = Fixture::new(&["acme"]);
    fixture.gh_json(
        "issues.json",
        r#"[
  {"number": 1, "title": "Go", "labels": [{"name": "AFK"}]},
  {"number": 2, "title": "Asked", "labels": [{"name": "AFK"}, {"name": "Q:Info"}]},
  {"number": 3, "title": "Mine", "labels": [{"name": "AFK"}, {"name": "hfk"}]},
  {"number": 4, "title": "Waits", "labels": [{"name": "AFK"}, {"name": "blocked"}]},
  {"number": 5, "title": "Default name means nothing here", "labels": [{"name": "AFK"}, {"name": "needs-info"}]}
]"#,
    );
    fs::create_dir_all(fixture.repo().join("docs/agents")).unwrap();
    fs::write(
        fixture.repo().join("docs/agents/triage-labels.md"),
        "# Triage Labels\n\n\
         | Label in mattpocock/skills | Label in our tracker | Meaning |\n\
         | --- | --- | --- |\n\
         | `needs-triage` | `triage` | x |\n\
         | `needs-info` | `Q:Info` | x |\n\
         | `ready-for-agent` | `AFK` | x |\n\
         | `ready-for-human` | `HFK` | x |\n",
    )
    .unwrap();

    assert_ok(&fixture.init(&[]));

    let calls = fixture.gh_calls();
    for label in ["AFK", "Q:Info", "HFK", "blocked"] {
        assert!(
            calls.contains(&format!("label create {label} --repo acme/widgets")),
            "{calls}"
        );
    }
    assert!(!calls.contains("label create ready-for-agent"), "{calls}");
    let herd = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();
    assert!(herd.contains("--add-label Q:Info"), "{herd}");
    assert!(herd.contains("--label AFK"), "{herd}");
    let feed = fixture.loopherd(&["feed", "widgets", "--dry-run"]);
    assert_ok(&feed);
    assert_eq!(
        text(&feed.stdout),
        "would add wid-1 (template issue)\n\
         would add wid-5 (template issue)\n\
         widgets: 0 would retire, 2 would add, 0 skipped, 0 errors\n"
    );
}

#[test]
fn a_triage_label_init_cant_put_in_a_shell_command_or_blocked_is_refused_before_any_gh_call() {
    for (role, label, message) in [
        (
            "needs-info",
            "needs info",
            "maps needs-info to \"needs info\"",
        ),
        ("needs-info", "-x", "maps needs-info to \"-x\""),
        (
            "ready-for-agent",
            "AFK ready",
            "maps ready-for-agent to \"AFK ready\"",
        ),
        (
            "ready-for-human",
            "$(x)",
            "maps ready-for-human to \"$(x)\"",
        ),
        (
            "needs-info",
            "Blocked",
            "maps needs-info to blocked, which is loopherd's own label",
        ),
    ] {
        let fixture = Fixture::new(&["acme"]);
        fs::create_dir_all(fixture.repo().join("docs/agents")).unwrap();
        fs::write(
            fixture.repo().join("docs/agents/triage-labels.md"),
            format!("| `{role}` | `{label}` | x |\n"),
        )
        .unwrap();

        let out = fixture.init(&[]);

        assert_eq!(out.status.code(), Some(1), "{role} {label}");
        assert!(text(&out.stderr).contains(message), "{}", text(&out.stderr));
        assert_eq!(fixture.gh_calls(), "");
        assert!(!fixture.herds().join("widgets.toml").exists());
    }
}

#[test]
fn tracker_names_the_doc_init_writes_when_there_is_none() {
    for (args, title, valid, github) in [
        (
            &["--tracker", "github"][..],
            "# Issue tracker: GitHub\n",
            true,
            true,
        ),
        (
            &["--tracker", "local"][..],
            "# Issue tracker: Local Markdown\n",
            true,
            false,
        ),
        (
            &[
                "--tracker",
                "other",
                "--tracker-desc",
                "Issues live in Linear, team WID.",
            ][..],
            "# Issue tracker\n\nIssues live in Linear, team WID.\n",
            false,
            false,
        ),
    ] {
        let fixture = Fixture::new(&["acme"]);

        assert_ok(&fixture.init(args));

        let doc = repo_file(&fixture, "docs/agents/issue-tracker.md");
        assert!(doc.starts_with(title), "{args:?}: {doc}");
        assert!(
            repo_file(&fixture, "docs/agents/triage-labels.md")
                .contains("| `ready-for-agent` | `ready-for-agent` |")
        );
        let herds = fixture.loopherd(&["herds"]);
        assert_eq!(
            herds.status.code(),
            Some(if valid { 0 } else { 1 }),
            "{args:?}"
        );
        assert_eq!(
            fixture.gh_calls().contains("label create"),
            github,
            "{args:?}: {}",
            fixture.gh_calls()
        );
    }
}

#[test]
fn the_github_and_local_tracker_docs_cover_wayfinding_blocking_and_sub_issues() {
    for (tracker, sub_issue) in [
        ("github", "**Make an issue a sub-issue of a parent**"),
        ("local", "- **Child ticket**: "),
    ] {
        let fixture = Fixture::new(&["acme"]);

        assert_ok(&fixture.init(&["--tracker", tracker]));

        let doc = repo_file(&fixture, "docs/agents/issue-tracker.md");
        assert!(
            doc.contains("\n## Wayfinding operations\n"),
            "{tracker}: {doc}"
        );
        assert!(doc.contains("\n- **Blocking**: "), "{tracker}: {doc}");
        assert!(doc.contains(sub_issue), "{tracker}: {doc}");
    }
}

#[test]
fn an_existing_triage_labels_doc_is_kept_when_init_writes_the_tracker_doc() {
    let fixture = Fixture::new(&["acme"]);
    let labels = "| `ready-for-agent` | `AFK` | x |\n";
    fs::create_dir_all(fixture.repo().join("docs/agents")).unwrap();
    fs::write(fixture.repo().join("docs/agents/triage-labels.md"), labels).unwrap();

    assert_ok(&fixture.init(&[]));

    assert_eq!(repo_file(&fixture, "docs/agents/triage-labels.md"), labels);
    assert!(fixture.repo().join("docs/agents/issue-tracker.md").exists());
}

#[test]
fn tracker_flags_that_cant_apply_are_refused_before_any_change() {
    for (args, stderr) in [
        (
            &["--tracker", "other"][..],
            "loopherd init: --tracker other needs --tracker-desc <text>\n",
        ),
        (
            &["--tracker", "other", "--tracker-desc", "  "][..],
            "loopherd init: the tracker description is empty\n",
        ),
        (
            &["--tracker-desc", "Linear"][..],
            "loopherd init: --tracker-desc goes with --tracker other\n",
        ),
    ] {
        let fixture = Fixture::new(&["acme"]);

        assert_refused(&fixture, &fixture.init(args), stderr);
        assert!(!fixture.repo().join("docs").exists(), "{args:?}");
    }
}

#[test]
fn tracker_is_refused_when_the_repo_already_has_a_tracker_doc() {
    let fixture = Fixture::new(&["acme"]);
    fs::create_dir_all(fixture.repo().join("docs/agents")).unwrap();
    fs::write(
        fixture.repo().join("docs/agents/issue-tracker.md"),
        "# Issue tracker: GitHub\n",
    )
    .unwrap();

    assert_refused(
        &fixture,
        &fixture.init(&["--tracker", "local"]),
        "loopherd init: docs/agents/issue-tracker.md already names the tracker; drop --tracker\n",
    );
}

#[cfg(unix)]
#[test]
fn a_tracker_doc_init_cant_write_leaves_no_herd_files_and_a_rerun_succeeds() {
    let fixture = Fixture::new(&["acme"]);
    let agents = fixture.repo().join("docs/agents");
    fs::create_dir_all(&agents).unwrap();
    fs::set_permissions(&agents, fs::Permissions::from_mode(0o555)).unwrap();

    let out = fixture.init(&[]);

    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out.stderr).contains(&format!(
            "write {}",
            agents.join("issue-tracker.md").display()
        )),
        "{}",
        text(&out.stderr)
    );
    assert!(!fixture.herds().exists());
    fs::set_permissions(&agents, fs::Permissions::from_mode(0o755)).unwrap();
    assert_ok(&fixture.init(&[]));
}

#[test]
fn a_placeholder_herd_for_one_repo_doesnt_stop_init_in_another() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--tracker", "local"]));
    let other = fixture.root.path().join("gadgets");
    fs::create_dir_all(&other).unwrap();
    git(&other, &["init", "-q"]);
    git(
        &other,
        &["remote", "add", "origin", "git@github.com:acme/gadgets.git"],
    );

    let mut command = Command::new(env!("CARGO_BIN_EXE_loopherd"));
    command
        .args(["init", "--check", "cargo test"])
        .current_dir(&other);

    assert_ok(&fixture.run(&mut command));
}

fn write_docs(fixture: &Fixture, tracker: Option<&str>, labels: &str) {
    let dir = fixture.repo().join("docs/agents");
    fs::create_dir_all(&dir).unwrap();
    if let Some(tracker) = tracker {
        fs::write(dir.join("issue-tracker.md"), tracker).unwrap();
    }
    fs::write(dir.join("triage-labels.md"), labels).unwrap();
}

#[test]
fn a_local_tracker_refuses_a_label_its_shell_snippets_cant_hold() {
    let fixture = Fixture::new(&["acme"]);
    write_docs(
        &fixture,
        Some("# Issue tracker: Local Markdown\n"),
        "| `ready-for-human` | `$(x)` | x |\n",
    );

    let out = fixture.init(&[]);

    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out.stderr).contains("maps ready-for-human to \"$(x)\""),
        "{}",
        text(&out.stderr)
    );
    assert!(!fixture.herds().join("widgets.toml").exists());
}

#[test]
fn a_local_tracker_reads_its_triage_labels_names() {
    let fixture = Fixture::new(&["acme"]);
    let env = fixture.push_local_issues(&[
        (".scratch/f/issues/01-a.md", "Status: AFK\n"),
        (".scratch/f/issues/02-b.md", "Status: AFK, Asked\n"),
        (".scratch/f/issues/03-c.md", "Status: ready-for-agent\n"),
    ]);
    write_docs(
        &fixture,
        Some("# Issue tracker: Local Markdown\n"),
        "| `ready-for-agent` | `AFK` | x |\n| `needs-info` | `asked` | x |\n",
    );

    assert_ok(&fixture.init(&[]));

    let feed = fixture.loopherd_with(&env, &["feed", "widgets", "--dry-run"]);
    assert_ok(&feed);
    assert!(
        text(&feed.stdout).starts_with(
            "would add wid-f-01 (template issue)\nwidgets: 0 would retire, 1 would add"
        ),
        "{}",
        text(&feed.stdout)
    );
    assert!(
        fixture
            .herd_get("template.issue.prompt")
            .contains("`Status:` line to `asked`")
    );
}

#[test]
fn a_tracker_other_than_github_takes_labels_no_shell_command_runs() {
    let fixture = Fixture::new(&["acme"]);
    write_docs(
        &fixture,
        Some("# Issue tracker: Jira\n"),
        "| `needs-info` | `Needs{more}info` | x |\n",
    );

    assert_ok(&fixture.init(&[]));

    let herd = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();
    assert!(
        herd.contains("mark\ntask {number} Needs{{more}}info (fill in)"),
        "{herd}"
    );
}

/// A Trello repo's triage labels, whose cells say how the board marks a role.
const PROSE_LABELS: &str = "| Role | On the board |\n|---|---|\n\
    | `needs-info` | A `QUESTION:` comment on the card |\n\
    | `ready-for-agent` | Ready list |\n";

const PROSE_NOTES: [&str; 2] = [
    "note: docs/agents/triage-labels.md maps needs-info to \"A `QUESTION:` comment on the \
     card\", which isn't one label, so init writes (fill in) where that label goes",
    "note: docs/agents/triage-labels.md maps ready-for-agent to \"Ready list\", which isn't \
     one label, so init writes (fill in) where that label goes",
];

/// `text` with no prose cell of [`PROSE_LABELS`] nor the label init would
/// default the role to, and with `(fill in)` in each of `slots`, the places
/// its label goes. The other tracker's templates print `(fill in)` elsewhere too.
fn assert_no_prose_label(what: &str, text: &str, slots: &[&str]) {
    for absent in ["QUESTION:", "Ready list", "needs-info"] {
        assert!(!text.contains(absent), "{absent:?} in {what}:\n{text}");
    }
    for slot in slots {
        assert!(text.contains(slot), "no {slot:?} in {what}:\n{text}");
    }
}

/// Where the needs-info label goes in each text init writes for another tracker.
const ISSUE_SLOT: &str = "task {number} (fill in) (fill in), comment the question";
const BATCH_TABLE_SLOTS: [&str; 2] = [
    "the shepherd drops (fill in) and",
    "# marked (fill in) while its batch waits",
];
const BATCH_PROMPT_SLOTS: [&str; 2] = [
    "mark task {number} (fill in). (fill in)",
    "the shepherd drops (fill in) and runs",
];
const LEAD_SLOTS: [&str; 2] = [
    "task (fill in) and stops",
    "the shepherd drops (fill in) and runs `loopherd release <member>`; your next",
];
const BATCH_SECTION_SLOTS: [&str; 2] = [
    "marks it `(fill in)` and stops",
    "drops `(fill in)` and runs",
];
const GROOM_SLOT: &str = "add or remove (fill in) or blocked.";

#[test]
fn another_tracker_writes_fill_in_for_a_prose_triage_label_from_init() {
    let fixture = Fixture::new(&["acme"]);
    write_docs(&fixture, Some("# Issue tracker: Trello\n"), PROSE_LABELS);

    let out = fixture.init(&["--with", "wayfinding", "--with", "grill-batch"]);

    assert_ok(&out);
    for note in PROSE_NOTES {
        assert!(text(&out.stderr).contains(note), "{}", text(&out.stderr));
    }
    let herd = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();
    assert_no_prose_label("widgets.toml", &herd, &BATCH_TABLE_SLOTS);
    // [template.issue]'s and [template.wayfinding]'s.
    assert_eq!(herd.matches(ISSUE_SLOT).count(), 2, "{herd}");
    assert_no_prose_label(
        "the grill-batch prompt",
        &grill_batch_prompt(&fixture),
        &BATCH_PROMPT_SLOTS,
    );
    assert_no_prose_label(
        "the lead prompt",
        &fs::read_to_string(fixture.herds().join("widgets-lead.md")).unwrap(),
        &LEAD_SLOTS,
    );
    let loopherd_doc = repo_file(&fixture, "docs/agents/loopherd.md");
    assert!(loopherd_doc.contains("## Batch grills"), "{loopherd_doc}");
    assert_no_prose_label("loopherd.md", &loopherd_doc, &BATCH_SECTION_SLOTS);
    assert!(
        loopherd_doc.contains("mark the task\n`(fill in)`, comment the question"),
        "{loopherd_doc}"
    );
}

#[test]
fn herd_upgrade_offers_fill_in_for_another_trackers_prose_triage_label() {
    let fixture = Fixture::new(&["acme"]);
    write_docs(&fixture, Some("# Issue tracker: Trello\n"), PROSE_LABELS);
    assert_ok(&fixture.init(&["--with", "groom"]));
    fill_in_the_source(&fixture);

    let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], &"\n".repeat(8))
    else {
        return;
    };

    assert_ok(&out);
    let shown = text(&out.stdout).replace('\r', "");
    for note in PROSE_NOTES {
        assert!(shown.contains(note), "{shown}");
    }
    for expected in [
        "grill-batch — Adds [template.grill-batch]",
        "wayfinding — ",
        "Init writes this in place of",
        "## Batch grills",
    ] {
        assert!(
            shown.contains(expected),
            "{expected:?} missing from:\n{shown}"
        );
    }
    let offers: String = shown
        .lines()
        .filter(|line| !line.starts_with("note: "))
        .map(|line| format!("{line}\n"))
        .collect();
    let offered = [
        &[ISSUE_SLOT][..],
        &BATCH_TABLE_SLOTS,
        &BATCH_PROMPT_SLOTS,
        &LEAD_SLOTS,
        &BATCH_SECTION_SLOTS,
    ]
    .concat();
    assert_no_prose_label("the offers", &offers, &offered);
    let herd = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();
    assert_no_prose_label("the herd file", &herd, &BATCH_TABLE_SLOTS);
    assert!(herd.contains(GROOM_SLOT), "{herd}");
    assert_eq!(herd.matches(ISSUE_SLOT).count(), 2, "{herd}");
    assert_no_prose_label(
        "the grill-batch prompt",
        &grill_batch_prompt(&fixture),
        &BATCH_PROMPT_SLOTS,
    );
}

#[test]
fn a_github_or_local_tracker_refuses_a_prose_triage_label_and_changes_nothing() {
    for (tracker, named) in [
        (None, "GitHub"),
        (Some("# Issue tracker: Local Markdown\n"), "local"),
    ] {
        let fixture = Fixture::new(&["acme"]);
        write_docs(&fixture, tracker, PROSE_LABELS);

        assert_refused(
            &fixture,
            &fixture.init(&[]),
            &format!(
                "loopherd init: docs/agents/triage-labels.md maps needs-info to \"A \
                 `QUESTION:` comment on the card\", which isn't one label, and a {named} \
                 tracker's commands need its label; name one label there\n"
            ),
        );
        assert_eq!(fixture.gh_calls(), "");
        assert_eq!(
            fixture.repo().join("docs/agents/issue-tracker.md").exists(),
            tracker.is_some()
        );
    }
}

#[cfg(unix)]
#[test]
fn herd_upgrade_on_a_github_tracker_refuses_a_prose_triage_label_and_changes_nothing() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--with", "groom"]));
    write_docs(&fixture, None, PROSE_LABELS);
    let before = fixture.config_listing();
    let docs = || repo_file(&fixture, "docs/agents/loopherd.md");
    let doc_before = docs();

    // A yes to any question it asked would decline the offer for good.
    let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], &"y\n".repeat(8))
    else {
        return;
    };

    let shown = text(&out.stdout).replace('\r', "");
    assert!(!shown.contains("Stop offering this?"), "{shown}");
    assert!(
        shown.contains("Run loopherd herd upgrade widgets again once that doc is fixed."),
        "{shown}"
    );
    assert!(
        shown.contains(
            "docs/agents/triage-labels.md maps needs-info to \"A `QUESTION:` comment on the \
             card\", which isn't one label, and a GitHub tracker's commands need its label; \
             name one label there"
        ),
        "{shown}"
    );
    assert_eq!(without_backups(fixture.config_listing()), before, "{shown}");
    assert_eq!(docs(), doc_before);
}

#[test]
fn triage_label_roles_match_whatever_their_case() {
    let fixture = Fixture::new(&["acme"]);
    write_docs(&fixture, None, "| `Needs-Info` | `asked` | x |\n");

    assert_ok(&fixture.init(&[]));

    let herd = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();
    assert!(herd.contains("--add-label asked"), "{herd}");
}

#[test]
fn two_roles_mapped_to_one_label_are_refused_before_any_gh_call() {
    let fixture = Fixture::new(&["acme"]);
    write_docs(
        &fixture,
        None,
        "| `ready-for-agent` | `todo` | x |\n| `needs-info` | `TODO` | x |\n",
    );

    let out = fixture.init(&[]);

    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out.stderr).contains(
            "docs/agents/triage-labels.md maps ready-for-agent and needs-info to one label, todo"
        ),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(fixture.gh_calls(), "");
}

#[test]
fn with_a_placeholder_source_the_next_steps_fill_it_before_feeding() {
    let fixture = Fixture::new(&["acme"]);

    let out = fixture.init(&["--tracker", "other", "--tracker-desc", "Linear"]);

    assert_ok(&out);
    let stdout = text(&out.stdout);
    let next = &stdout[stdout.find("Next:").unwrap()..];
    assert!(
        next.contains(&format!(
            "  2. Fill in from docs/agents/issue-tracker.md, in {}: [queue] source",
            fixture.herds().join("widgets.toml").display()
        )),
        "{next}"
    );
    assert!(
        next.contains(&format!(
            "  4. Fill in from docs/agents/issue-tracker.md, in {}: [template.grill] done, \
             and in {} each line marked (fill in).",
            fixture.herds().join("widgets.toml").display(),
            fixture.herds().join("widgets-grill.md").display()
        )),
        "{next}"
    );
    assert!(
        next.contains("  7. Tailor the herd to the repo per \"Setting up a project\""),
        "{next}"
    );
    assert!(
        next.contains("  8. Review and commit what init wrote in the repo"),
        "{next}"
    );
    assert!(next.contains("  11. loopherd lead widgets"), "{next}");
}

#[test]
fn a_github_title_in_any_case_after_other_text_or_a_bom_gets_the_github_snippets() {
    for doc in [
        "# Issue Tracker: GitHub\n",
        "# issue tracker: github\n",
        "\u{feff}# Issue tracker: GitHub\n",
        "<!-- set up by hand -->\n\n# Issue tracker: GitHub\n",
    ] {
        let fixture = Fixture::new(&["acme"]);
        fs::create_dir_all(fixture.repo().join("docs/agents")).unwrap();
        fs::write(fixture.repo().join("docs/agents/issue-tracker.md"), doc).unwrap();

        assert_ok(&fixture.init(&[]));

        assert_ok(&fixture.loopherd(&["herds"]));
        assert!(fixture.gh_calls().contains("label create"), "{doc:?}");
    }
}

impl Fixture {
    /// `loopherd init --check 'cargo test'` on a terminal, typing Enter for the
    /// repo, herd name and member prefix, then `input`, then Enter for the rest. `input`
    /// answers the tracker question, or the GitHub one when a flag skips it.
    #[cfg(unix)]
    fn init_on_terminal(&self, extra: &[&str], input: &str) -> Output {
        let mut args = vec!["--check", "cargo test"];
        args.extend(extra);
        self.on_terminal(&args, &format!("\n\n\n{input}\n\n\n\n\n\n\n\n\n\n\n"))
    }

    /// `loopherd init <args>` with stdin and stderr on a terminal, typing `input`.
    #[cfg(unix)]
    fn on_terminal(&self, args: &[&str], input: &str) -> Output {
        self.on_terminal_with(&[], args, input)
    }

    /// As [`Fixture::on_terminal`], with `envs` set.
    #[cfg(unix)]
    fn on_terminal_with(&self, envs: &[(&str, &str)], args: &[&str], input: &str) -> Output {
        let mut line = format!("'{}' init", env!("CARGO_BIN_EXE_loopherd"));
        for arg in args {
            line.push_str(&format!(" '{arg}'"));
        }
        let mut command = Command::new("script");
        command
            .args(["-qec", &line, "/dev/null"])
            .env("SHELL", "/bin/sh")
            .envs(envs.iter().copied());
        terminal::output_typing(self.isolated(&mut command), input)
    }
}

#[cfg(unix)]
#[test]
fn on_a_terminal_init_asks_for_the_tracker_until_answered_then_for_an_others_description() {
    let fixture = Fixture::new(&["acme"]);

    let out = fixture.init_on_terminal(&[], "bogus\nother\n\nIssues live in Linear.\n");

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert_eq!(
        shown
            .matches("Where does this repo track issues? [github/local/other] (github): ")
            .count(),
        2,
        "{shown}"
    );
    assert!(shown.contains("answer github, local or other"), "{shown}");
    assert_eq!(
        shown
            .matches("Describe how this repo tracks issues, in one paragraph: ")
            .count(),
        2,
        "{shown}"
    );
    let tracker_doc = repo_file(&fixture, "docs/agents/issue-tracker.md");
    assert!(
        tracker_doc
            .starts_with("# Issue tracker\n\nIssues live in Linear.\n\n## Wayfinding tasks\n"),
        "{tracker_doc}"
    );
    assert_eq!(fixture.loopherd(&["herds"]).status.code(), Some(1));
}

#[cfg(unix)]
#[test]
fn on_a_terminal_an_empty_answer_takes_github() {
    let fixture = Fixture::new(&["acme"]);

    let out = fixture.init_on_terminal(&[], "\n");

    assert_ok(&out);
    assert!(
        text(&out.stdout).contains("(github): "),
        "{}",
        text(&out.stdout)
    );
    assert!(
        repo_file(&fixture, "docs/agents/issue-tracker.md")
            .starts_with("# Issue tracker: GitHub\n")
    );
}

#[cfg(unix)]
#[test]
fn on_a_terminal_tracker_answers_the_question() {
    let fixture = Fixture::new(&["acme"]);

    let out = fixture.init_on_terminal(&["--tracker", "local"], "acme/widgets");

    assert_ok(&out);
    assert!(
        fixture
            .herd_get("template.issue.merged")
            .contains("--repo acme/widgets")
    );
    assert!(
        !text(&out.stdout).contains("Where does"),
        "{}",
        text(&out.stdout)
    );
    assert!(
        repo_file(&fixture, "docs/agents/issue-tracker.md")
            .starts_with("# Issue tracker: Local Markdown\n")
    );
}

fn herd_toml(fixture: &Fixture) -> toml::Table {
    toml::from_str(&fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap()).unwrap()
}

#[test]
fn without_check_init_takes_cargos_checks_from_cargo_toml() {
    let fixture = Fixture::new(&["acme"]);
    fs::write(
        fixture.repo().join("Cargo.toml"),
        "[package]\nname = \"w\"\n",
    )
    .unwrap();

    assert_ok(&fixture.loopherd(&["init"]));

    let herd = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();
    assert!(
        herd.contains(
            "   - `cargo fmt --check`\n   - `cargo clippy --all-targets -- -D warnings`\n   - `cargo test`\n"
        ),
        "{herd}"
    );
}

#[test]
fn without_check_init_takes_package_jsons_lint_and_test_scripts() {
    let fixture = Fixture::new(&["acme"]);
    fs::write(
        fixture.repo().join("package.json"),
        r#"{"scripts": {"build": "tsc", "test": "vitest", "lint": "eslint ."}}"#,
    )
    .unwrap();

    assert_ok(&fixture.loopherd(&["init"]));

    let herd = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();
    assert!(
        herd.contains("   - `npm run lint`\n   - `npm test`\n"),
        "{herd}"
    );
}

#[test]
fn without_check_or_a_build_file_init_names_the_flag() {
    let fixture = Fixture::new(&["acme"]);
    fs::write(
        fixture.repo().join("package.json"),
        r#"{"scripts": {"build": "tsc"}}"#,
    )
    .unwrap();

    let out = fixture.loopherd(&["init"]);

    assert_refused(
        &fixture,
        &out,
        "loopherd init: no checks found in Cargo.toml or package.json; pass --check <cmd>\n",
    );
}

#[test]
fn max_sets_how_many_workers_run_at_once() {
    let fixture = Fixture::new(&["acme"]);

    assert_ok(&fixture.init(&["--max", "5"]));

    assert_eq!(herd_toml(&fixture)["queue"]["max"].as_integer(), Some(5));
    assert!(text(&fixture.loopherd(&["herds"]).stdout).contains("max 5"),);
}

#[test]
fn a_max_that_isnt_a_positive_integer_is_refused() {
    for max in ["0", "-1", "three"] {
        let fixture = Fixture::new(&["acme"]);

        let out = fixture.init(&[&format!("--max={max}")]);

        assert_eq!(out.status.code(), Some(2), "{max}");
        assert!(text(&out.stderr).contains("--max"), "{}", text(&out.stderr));
        assert!(!fixture.herds().exists());
    }
}

#[test]
fn no_lead_writes_no_lead_table_or_prompt_and_no_lead_step() {
    let fixture = Fixture::new(&["acme"]);

    let out = fixture.init(&["--no-lead"]);

    assert_ok(&out);
    assert!(!herd_toml(&fixture).contains_key("lead"));
    assert!(!fixture.herds().join("widgets-lead.md").exists());
    assert!(!text(&out.stdout).contains("lead"), "{}", text(&out.stdout));
    assert_ok(&fixture.loopherd(&["herds"]));
}

#[test]
fn no_lead_ignores_an_existing_lead_prompt() {
    let fixture = Fixture::new(&["acme"]);
    fs::create_dir_all(fixture.herds()).unwrap();
    fs::write(fixture.herds().join("widgets-lead.md"), "mine\n").unwrap();

    assert_ok(&fixture.init(&["--no-lead"]));

    assert_eq!(
        fs::read_to_string(fixture.herds().join("widgets-lead.md")).unwrap(),
        "mine\n"
    );
}

#[test]
fn context_limit_sets_the_workers_handoff_limit() {
    let fixture = Fixture::new(&["acme"]);

    assert_ok(&fixture.init(&["--context-limit", "120000"]));

    assert_eq!(
        herd_toml(&fixture)["template"]["issue"]["context_limit"].as_integer(),
        Some(120000)
    );
    assert_ok(&fixture.loopherd(&["herds"]));
}

#[test]
fn a_percentage_context_limit_is_written_and_read_back_by_diff() {
    let fixture = Fixture::new(&["acme"]);

    assert_ok(&fixture.init(&["--context-limit", "50%"]));

    assert_eq!(
        herd_toml(&fixture)["template"]["issue"]["context_limit"].as_str(),
        Some("50%")
    );
    assert_ok(&fixture.loopherd(&["herds"]));
    let out = fixture.init(&["--diff"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stdout));
}

#[test]
fn a_context_limit_in_k_is_written_as_tokens() {
    let fixture = Fixture::new(&["acme"]);

    assert_ok(&fixture.init(&["--context-limit", "120k"]));

    assert_eq!(
        herd_toml(&fixture)["template"]["issue"]["context_limit"].as_integer(),
        Some(120000)
    );
}

#[test]
fn without_context_limit_the_template_leaves_it_unset() {
    let fixture = Fixture::new(&["acme"]);

    assert_ok(&fixture.init(&[]));

    assert!(
        !herd_toml(&fixture)["template"]["issue"]
            .as_table()
            .unwrap()
            .contains_key("context_limit")
    );
}

#[test]
fn a_context_limit_over_80_percent_of_the_window_names_the_cap() {
    let fixture = Fixture::new(&["acme"]);
    fs::write(
        fixture.config().join("config.toml"),
        "context_window = 100000\n",
    )
    .unwrap();

    let out = fixture.init(&["--context-limit", "80001"]);

    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        text(&out.stderr),
        "loopherd init: context_limit 80001 is over 80000, 80% of the 100000-token \
         context window\n"
    );
    assert!(!fixture.herds().exists());
}

#[test]
fn at_a_window_whose_cap_is_under_the_floor_init_takes_a_percentage_up_to_80() {
    let fixture = Fixture::new(&["acme"]);
    let config = fixture.config().join("config.toml");
    fs::write(&config, "context_window = 12499\n").unwrap();

    for limit in ["81%", "10000"] {
        let out = fixture.init(&["--context-limit", limit]);
        assert_eq!(out.status.code(), Some(1), "{limit}");
        assert_eq!(
            text(&out.stderr),
            format!(
                "loopherd init: context_limit {limit} is over 9996, 80% of the 12499-token \
                 context window\n"
            )
        );
        assert!(!fixture.herds().exists());
    }

    assert_ok(&fixture.init(&["--context-limit", "80%"]));
    assert_eq!(
        herd_toml(&fixture)["template"]["issue"]["context_limit"].as_str(),
        Some("80%")
    );
}

#[test]
fn a_context_limit_under_the_minimum_is_refused() {
    let fixture = Fixture::new(&["acme"]);

    let out = fixture.init(&["--context-limit", "9999"]);

    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out.stderr).contains("context_limit must be at least 10000"),
        "{}",
        text(&out.stderr)
    );
    assert!(!fixture.herds().exists());
}

#[cfg(unix)]
#[test]
fn on_a_terminal_init_shows_each_inferred_value_takes_edits_and_re_asks_bad_ones() {
    let fixture = Fixture::new(&["acme", "bot"]);
    fs::write(
        fixture.repo().join("Cargo.toml"),
        "[package]\nname = \"w\"\n",
    )
    .unwrap();
    let typed = [
        "",        // repo
        "gadgets", // herd name
        "Gad", "gad", // member prefix
        "",    // tracker
        "",    // owner/name
        "",    // use the suggested checks
        "0", "4", // max
        "n", // lead
        "900000", "100000", // context_limit
        "bot",    // gh account
        "trunk",  // default branch
        "",       // groom
        "",       // wayfinding
        "",       // grill-batch
        "",       // confirm
    ];

    let out = fixture.on_terminal(&[], &(typed.join("\n") + "\n"));

    assert_ok(&out);
    let shown = text(&out.stdout);
    for expected in [
        format!("Repo ({}): ", fixture.repo().display()),
        "Herd name (widgets): ".into(),
        "GitHub repo (owner/name) (acme/widgets): ".into(),
        "  cargo fmt --check\r\n  cargo clippy --all-targets -- -D warnings\r\n  cargo test\r\n"
            .into(),
        "Use these checks? [Y/n]: ".into(),
        "max, how many workers run at once (3): ".into(),
        "max must be a positive integer, got \"0\"".into(),
        "Give the herd a lead, a member that feeds, watches and verifies its workers? [Y/n]: "
            .into(),
        "Workers' handoff limit in tokens or a percentage of the window (context_limit); \
         Enter leaves it unset, so the default 250000 applies: "
            .into(),
        "context_limit 900000 is over 800000, 80% of the 1000000-token context window".into(),
        "gh account (logged in: acme, bot) (acme): ".into(),
        "Default branch (main): ".into(),
        "Herd gadgets:".into(),
        "Member prefix (gad): ".into(),
        "\"Gad\" can't be a member prefix: it needs a lowercase letter".into(),
        "  members gad-<n>".into(),
        "  max     4 workers at once".into(),
        "  lead    no".into(),
        "  limit   100000".into(),
        "  checks  cargo fmt --check; cargo clippy --all-targets -- -D warnings; cargo test".into(),
        "Write this herd? [Y/n]: ".into(),
    ] {
        assert!(
            shown.contains(&expected),
            "missing {expected:?} in\n{shown}"
        );
    }
    assert!(!shown.contains("The remote owner is"), "{shown}");
    let herd = fs::read_to_string(fixture.herds().join("gadgets.toml")).unwrap();
    let table: toml::Table = toml::from_str(&herd).unwrap();
    assert_eq!(table["queue"]["max"].as_integer(), Some(4));
    assert_eq!(
        table["template"]["issue"]["context_limit"].as_integer(),
        Some(100000)
    );
    assert!(!table.contains_key("lead"));
    assert!(herd.contains("--base trunk"), "{herd}");
    assert!(herd.contains("gh auth token --user bot"), "{herd}");
    assert!(!fixture.herds().join("gadgets-lead.md").exists());
}

#[cfg(unix)]
#[test]
fn on_a_terminal_declining_the_summary_writes_nothing() {
    let fixture = Fixture::new(&["acme"]);

    let out = fixture.init_on_terminal(&[], "\n\n\n\n\n\n\n\n\n\n\nn\n");

    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stdout).contains("nothing written"));
    assert!(!fixture.herds().exists());
    assert!(!fixture.gh_calls().contains("label create"));
    assert!(!fixture.repo().join("AGENTS.md").exists());
    assert!(!fixture.repo().join("docs").exists());
}

#[cfg(unix)]
#[test]
fn on_a_terminal_without_a_build_file_init_asks_for_checks_until_one_is_given() {
    let fixture = Fixture::new(&["acme"]);
    let typed = "\n\n\n\n\n\nmake lint\nmake test\n\n\n\n\n\n\n\n\n\n\n\n";

    let out = fixture.on_terminal(&[], typed);

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert_eq!(
        shown
            .matches("A check workers run before calling work done: ")
            .count(),
        2,
        "{shown}"
    );
    assert!(!shown.contains("Use these checks?"), "{shown}");
    let herd = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();
    assert!(
        herd.contains("   - `make lint`\n   - `make test`\n"),
        "{herd}"
    );
}

#[cfg(unix)]
#[test]
fn on_a_terminal_declining_the_suggested_checks_edits_each_then_adds_more() {
    let fixture = Fixture::new(&["acme"]);
    fs::write(
        fixture.repo().join("Cargo.toml"),
        "[package]\nname = \"w\"\n",
    )
    .unwrap();
    let typed = [
        "",
        "",
        "",
        "",
        "",  // repo, herd name, member prefix, owner/name, tracker
        "n", // use the suggested checks
        "",  // keep cargo fmt --check
        "-", // drop clippy
        "cargo nextest run",
        "just check",
        "", // no more checks
        "",
        "",
        "",
        "",
        "",
        "",
        "",
        "",
        "",
        "",
    ];

    let out = fixture.on_terminal(&[], &(typed.join("\n") + "\n"));

    assert_ok(&out);
    assert!(
        text(&out.stdout).contains("Check (cargo clippy --all-targets -- -D warnings): "),
        "{}",
        text(&out.stdout)
    );
    let herd = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();
    assert!(
        herd.contains("   - `cargo fmt --check`\n   - `cargo nextest run`\n   - `just check`\n5."),
        "{herd}"
    );
}

#[test]
fn a_max_over_what_a_herd_file_holds_is_refused() {
    let fixture = Fixture::new(&["acme"]);

    let out = fixture.init(&["--max", "9223372036854775808"]);

    assert_eq!(out.status.code(), Some(2));
    assert!(!fixture.herds().exists());
}

#[test]
fn npm_inits_placeholder_test_script_is_not_suggested() {
    let fixture = Fixture::new(&["acme"]);
    fs::write(
        fixture.repo().join("package.json"),
        r#"{"scripts": {"lint": "eslint .", "test": "echo \"Error: no test specified\" && exit 1"}}"#,
    )
    .unwrap();

    assert_ok(&fixture.loopherd(&["init"]));

    let herd = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();
    assert!(herd.contains("   - `npm run lint`\n5."), "{herd}");
}

#[cfg(unix)]
#[test]
fn on_a_terminal_a_taken_herd_name_or_lead_prompt_is_asked_again() {
    let fixture = Fixture::new(&["acme"]);
    fs::create_dir_all(fixture.herds()).unwrap();
    fs::write(
        fixture.herds().join("widgets.toml"),
        "repo = \"/elsewhere\"\n",
    )
    .unwrap();
    fs::write(fixture.herds().join("gadgets-lead.md"), "mine\n").unwrap();
    let typed = [
        "", "", "gadgets", "", "", "", "", "y", "n", "", "", "", "", "", "", "",
    ];

    let out = fixture.on_terminal(&["--check", "cargo test"], &(typed.join("\n") + "\n"));

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert!(
        shown.contains("herd widgets already points at /elsewhere"),
        "{shown}"
    );
    assert!(
        shown.contains(
            "gadgets-lead.md already exists; init never replaces a lead prompt; answer n"
        ),
        "{shown}"
    );
    assert!(fixture.herds().join("gadgets.toml").exists());
    assert_eq!(
        fs::read_to_string(fixture.herds().join("gadgets-lead.md")).unwrap(),
        "mine\n"
    );
}

#[cfg(unix)]
#[test]
fn on_a_terminal_a_branch_that_cant_go_in_the_prompt_is_asked_again() {
    let fixture = Fixture::new(&["acme"]);

    let out = fixture.init_on_terminal(&[], "\n\n\n\n\n\n\nma\x27\x27\x27in\ntrunk\n\n");

    assert_ok(&out);
    assert!(text(&out.stdout).contains("can't go in the worker prompt"));
    let herd = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();
    assert!(herd.contains("--base trunk"), "{herd}");
}

#[cfg(unix)]
#[test]
fn on_a_terminal_an_unmatched_account_is_asked_from_the_logged_in_ones() {
    let fixture = Fixture::new(&["bot", "other"]);

    let out = fixture.init_on_terminal(&[], "\n\n\n\n\n\nnobody\nother\n");

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert!(
        shown.contains("gh account (logged in: bot, other): "),
        "{shown}"
    );
    assert!(
        shown.contains("gh has no logged-in account nobody (found: bot, other)"),
        "{shown}"
    );
    assert!(!shown.contains("gh is logged in only as"), "{shown}");
    assert!(fixture.gh_calls().contains("auth token --user other"));
}

#[cfg(unix)]
#[test]
fn on_a_terminal_an_unmatched_account_says_a_login_can_be_typed_and_enter_says_what_to_type() {
    let fixture = Fixture::new(&["bot", "other"]);

    let out = fixture.init_on_terminal(&[], "\n\n\n\n\n\n\nother\n");

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert!(
        shown.contains(
            "no logged-in gh account matches the remote owner acme (found: bot, other); \
             type one of those logins at the prompt, or pass --gh-account <login>"
        ),
        "{shown}"
    );
    assert!(
        shown.contains("type one of the logged-in logins: bot, other"),
        "{shown}"
    );
    assert!(!shown.contains("gh is logged in only as"), "{shown}");
    assert!(fixture.gh_calls().contains("auth token --user other"));
}

#[cfg(unix)]
#[test]
fn on_a_terminal_the_one_logged_in_account_is_the_default_when_none_matches_the_owner() {
    let fixture = Fixture::new(&["snuedev"]);

    let out = fixture.init_on_terminal(&[], "\n");

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert!(
        shown.contains(
            "The remote owner is acme, but gh is logged in only as snuedev, the default here.\r\n\
             gh account (logged in: snuedev) (snuedev): "
        ),
        "{shown}"
    );
    let herd = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();
    assert!(herd.contains("gh auth token --user snuedev)"), "{herd}");
}

#[cfg(unix)]
#[test]
fn on_a_terminal_flags_answer_their_questions() {
    let fixture = Fixture::new(&["acme"]);

    let out =
        fixture.init_on_terminal(&["--max", "2", "--no-lead", "--context-limit", "50000"], "");

    assert_ok(&out);
    assert!(fixture.herds().join("widgets.toml").exists());
    let shown = text(&out.stdout);
    for question in ["max,", "Give the herd a lead", "handoff limit"] {
        assert!(!shown.contains(question), "{question} in\n{shown}");
    }
    assert!(shown.contains("  max     2 workers at once"), "{shown}");
}

#[cfg(unix)]
#[test]
fn on_a_terminal_a_rerun_entered_through_asks_each_setting_and_changes_nothing() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[
        "--with",
        "groom",
        "--with",
        "wayfinding",
        "--with",
        "grill-batch",
    ]));
    let before = fixture.config_listing();

    let out = fixture.on_terminal(&[], &"\n".repeat(12));

    assert_ok(&out);
    let shown = text(&out.stdout);
    for asked in [
        format!("Repo ({}): ", fixture.repo().display()),
        "  cargo test\r\n  cargo fmt --check\r\n".into(),
        "Use these checks? [Y/n]: ".into(),
        "max, how many workers run at once (3): ".into(),
        "merge_guard (hook): ".into(),
        "Enter leaves it unset, so the default 250000 applies: ".into(),
        "gh account (acme): ".into(),
        "Default branch (main): ".into(),
        "herd widgets is up to date".into(),
    ] {
        assert!(shown.contains(&asked), "missing {asked:?} in\n{shown}");
    }
    for unasked in [
        "Herd name",
        "track issues",
        "Give the herd a lead",
        "Apply?",
    ] {
        assert!(!shown.contains(unasked), "{unasked} in\n{shown}");
    }
    assert_eq!(fixture.config_listing(), before);
}

fn without_locks(mut listing: Vec<(PathBuf, String)>) -> Vec<(PathBuf, String)> {
    listing.retain(|(path, _)| !path.to_string_lossy().ends_with(".lock"));
    listing
}

/// `listing` without the `<file>.bak-<timestamp>` copies an upgrade makes.
#[cfg(unix)]
fn without_backups(mut listing: Vec<(PathBuf, String)>) -> Vec<(PathBuf, String)> {
    listing.retain(|(path, _)| !path.to_string_lossy().contains(".bak-"));
    listing
}

/// The init flags for each tracker a re-run is tested on.
const TRACKERS: [&[&str]; 3] = [
    &["--tracker", "github"],
    &["--tracker", "local"],
    &[
        "--tracker",
        "other",
        "--tracker-desc",
        "Issues live in Linear.",
    ],
];

impl Fixture {
    /// A fixture whose herd init wrote with `tracker` and wayfinding routing,
    /// an other tracker's queue source filled in as its human would.
    fn with_herd(tracker: &[&str]) -> Fixture {
        let fixture = Fixture::new(&["acme"]);
        // With every template init offers, so no migration is pending.
        assert_ok(
            &fixture.init(
                &[
                    tracker,
                    &[
                        "--with",
                        "groom",
                        "--with",
                        "wayfinding",
                        "--with",
                        "grill-batch",
                    ],
                ]
                .concat(),
            ),
        );
        fill_in_the_source(&fixture);
        fixture
    }
}

/// Fills an other tracker's empty queue source, as its human would.
fn fill_in_the_source(fixture: &Fixture) {
    let file = fixture.herds().join("widgets.toml");
    let herd = fs::read_to_string(&file).unwrap();
    fs::write(
        &file,
        herd.replace("source = \"\"\n", "source = \"true\"\n"),
    )
    .unwrap();
}

#[cfg(unix)]
#[test]
fn on_a_terminal_a_rerun_entered_through_changes_nothing_for_each_tracker() {
    for tracker in TRACKERS {
        let fixture = Fixture::with_herd(tracker);
        let before = fixture.config_listing();

        let out = fixture.on_terminal(&[], &"\n".repeat(12));

        assert_ok(&out);
        assert!(
            text(&out.stdout).contains("max, how many workers run at once (3): "),
            "{tracker:?}: {}",
            text(&out.stdout)
        );
        assert_eq!(fixture.config_listing(), before, "{tracker:?}");
    }
}

#[cfg(unix)]
#[test]
fn on_a_terminal_a_rerun_changes_max_for_each_tracker() {
    for tracker in TRACKERS {
        let fixture = Fixture::with_herd(tracker);
        let typed = ["", "", "7", "y", "", "", "", "", ""];

        let out = fixture.on_terminal(&[], &(typed.join("\n") + "\n"));

        assert_ok(&out);
        let herd = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();
        assert!(herd.contains("\nmax = 7\n"), "{tracker:?}: {herd}");
    }
}

#[cfg(unix)]
#[test]
fn on_a_terminal_a_rerun_adds_a_lead_guarded_by_credentials_as_init_writes_one() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[
        "--merge-guard",
        "credentials",
        "--with",
        "groom",
        "--with",
        "wayfinding",
        "--with",
        "grill-batch",
    ]));
    let guarded = without_locks(fixture.config_listing());
    fs::remove_dir_all(fixture.herds()).unwrap();
    assert_ok(&fixture.init(&["--no-lead", "--with", "wayfinding", "--with", "grill-batch"]));
    let typed = [
        "",            // repo
        "",            // checks
        "",            // max
        "y",           // lead
        "credentials", // merge_guard
        "y",           // apply the lead
        "y",           // apply credentials
        "",            // groom
        "",
        "",
        "",
    ];

    let out = fixture.on_terminal(&[], &(typed.join("\n") + "\n"));

    assert_ok(&out);
    assert_eq!(
        without_backups(without_locks(fixture.config_listing())),
        guarded
    );
}

#[cfg(unix)]
#[test]
fn on_a_terminal_enter_keeps_a_gh_account_gh_has_since_logged_out_of() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--with", "wayfinding", "--with", "grill-batch"]));
    fixture.gh_json(
        "auth.json",
        r#"{"hosts": {"github.com": [{"login": "other", "state": "success"}]}}"#,
    );
    let before = fixture.config_listing();

    let out = fixture.on_terminal(&[], &"\n".repeat(12));

    assert_ok(&out);
    assert!(
        text(&out.stdout).contains("gh account (acme): "),
        "{}",
        text(&out.stdout)
    );
    assert_eq!(fixture.config_listing(), before);
}

#[cfg(unix)]
#[test]
fn on_a_terminal_a_rerun_of_a_herd_from_before_the_grill_still_carries_a_branch() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--with", "wayfinding", "--with", "grill-batch"]));
    let file = fixture.herds().join("widgets.toml");
    let herd = fs::read_to_string(&file).unwrap();
    let start = herd.find("\n[template.grill]").unwrap();
    let end = start + 1 + herd[start + 1..].find("\n[").unwrap();
    fs::write(&file, format!("{}{}", &herd[..start], &herd[end..])).unwrap();
    fs::remove_file(fixture.herds().join("widgets-grill.md")).unwrap();
    let typed = ["", "", "", "", "", "", "trunk", "y", "n", "", ""];

    let out = fixture.on_terminal(&[], &(typed.join("\n") + "\n"));

    assert_ok(&out);
    let herd = fs::read_to_string(&file).unwrap();
    assert!(herd.contains("--base trunk"), "{}", text(&out.stdout));
    assert!(!fixture.herds().join("widgets-grill.md").exists());
}

#[cfg(unix)]
#[test]
fn on_a_terminal_a_rerun_then_offers_the_herds_pending_migrations() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--with", "wayfinding", "--with", "grill-batch"]));
    let file = fixture.herds().join("widgets.toml");
    let behind = fs::read_to_string(&file)
        .unwrap()
        .replace("follow_ups_ready = false\n", "");
    fs::write(&file, &behind).unwrap();
    let typed = ["", "", "", "", "", "", "", "y", ""];

    let out = fixture.on_terminal(&[], &(typed.join("\n") + "\n"));

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert!(
        shown.contains("lead-follow-ups-ready — Writes the lead's follow_ups_ready switch"),
        "{shown}"
    );
    assert!(
        fs::read_to_string(&file)
            .unwrap()
            .contains("follow_ups_ready = false\n")
    );
}

#[test]
fn a_rerun_of_an_invalid_herd_says_to_fix_it_first() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--tracker", "other", "--tracker-desc", "Linear."]));
    let before = fixture.config_listing();

    let out = fixture.loopherd(&["init", "--max", "5"]);

    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out.stderr).contains("queue: source is empty")
            && text(&out.stderr).ends_with("; fix it, then run init again\n"),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(fixture.config_listing(), before);
}

#[cfg(unix)]
#[test]
fn on_a_terminal_a_rerun_shows_a_changed_max_as_its_own_diff_and_applies_it_on_yes() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[
        "--with",
        "groom",
        "--with",
        "wayfinding",
        "--with",
        "grill-batch",
    ]));
    let was = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();
    let typed = [
        "",  // repo
        "",  // checks
        "5", // max
        "y", // apply
        "", "", "", "", "",
    ];

    let out = fixture.on_terminal(&[], &(typed.join("\n") + "\n"));

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert!(shown.contains("-max = 3\r\n+max = 5\r\n"), "{shown}");
    assert_eq!(shown.matches("Apply? [Y/n]: ").count(), 1, "{shown}");
    assert_eq!(
        fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap(),
        was.replace("\nmax = 3\n", "\nmax = 5\n")
    );
}

#[cfg(unix)]
#[test]
fn on_a_terminal_a_rerun_carries_a_changed_branch_into_the_herd_files_text() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[
        "--with",
        "groom",
        "--with",
        "wayfinding",
        "--with",
        "grill-batch",
    ]));
    let herd_file = fixture.herds().join("widgets.toml");
    let lead_file = fixture.herds().join("widgets-lead.md");
    let (herd_was, lead_was) = (
        fs::read_to_string(&herd_file).unwrap(),
        fs::read_to_string(&lead_file).unwrap(),
    );
    let typed = [
        "", "", "", "", "", "",      // repo, checks, max, merge_guard, limit, account
        "trunk", // default branch
        "y",     // apply
        "",
    ];

    let out = fixture.on_terminal(&[], &(typed.join("\n") + "\n"));

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert_eq!(shown.matches("Apply? [Y/n]: ").count(), 1, "{shown}");
    let herd = fs::read_to_string(&herd_file).unwrap();
    assert!(
        herd.contains("--base trunk") && !herd.contains("--base main"),
        "{herd}"
    );
    assert!(herd.contains("If trunk moves under you"), "{herd}");
    assert_eq!(herd.lines().count(), herd_was.lines().count());
    assert_eq!(fs::read_to_string(&lead_file).unwrap(), lead_was);
}

#[cfg(unix)]
#[test]
fn on_a_terminal_a_rerun_carries_a_changed_branch_into_a_routed_wayfinding_herd() {
    for tracker in TRACKERS {
        let fixture = Fixture::with_herd(tracker);
        let file = fixture.herds().join("widgets.toml");
        let was = fs::read_to_string(&file).unwrap();
        assert!(was.contains("[template.wayfinding]"), "{tracker:?}: {was}");
        let typed = [
            "", "", "", "", "", "",      // repo, checks, max, merge_guard, limit, account
            "trunk", // default branch
            "y",     // apply
            "", "", "",
        ];

        let out = fixture.on_terminal(&[], &(typed.join("\n") + "\n"));

        assert_ok(&out);
        let shown = text(&out.stdout);
        assert!(!shown.contains("not asked"), "{tracker:?}: {shown}");
        assert!(
            shown.contains("Default branch (main): "),
            "{tracker:?}: {shown}"
        );
        let now = fs::read_to_string(&file).unwrap();
        let section = |herd: &str| {
            let start = herd.find("[template.wayfinding]").unwrap();
            let end = herd[start + 1..]
                .find("\n[")
                .map_or(herd.len(), |e| start + 1 + e);
            herd[start..end].to_string()
        };
        let main_words = |text: &str| {
            text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
                .filter(|word| *word == "main")
                .count()
        };
        assert!(
            main_words(&section(&was)) > 0,
            "{tracker:?}: {}",
            section(&was)
        );
        assert_eq!(
            main_words(&section(&now)),
            0,
            "{tracker:?}: {}",
            section(&now)
        );
        assert_eq!(main_words(&now), 0, "{tracker:?}: {now}");
    }
}

#[cfg(unix)]
#[test]
fn on_a_terminal_a_rerun_skips_tailored_checks_naming_where_to_edit_them() {
    for tracker in TRACKERS {
        let fixture = Fixture::with_herd(tracker);
        let file = fixture.herds().join("widgets.toml");
        let tailored = fs::read_to_string(&file)
            .unwrap()
            .replace("   - `cargo test`", "   - run `cargo test` twice");
        fs::write(&file, &tailored).unwrap();

        let out = fixture.on_terminal(&[], &"\n".repeat(12));

        assert_ok(&out);
        let shown = text(&out.stdout);
        assert!(
            shown.contains(&format!(
                "checks: not asked, as the herd's text isn't init's own; \
                 edit it in [template.issue]'s prompt in {}",
                file.display()
            )),
            "{tracker:?}: {shown}"
        );
        assert!(!shown.contains("Use these checks?"), "{tracker:?}: {shown}");
        assert_eq!(fs::read_to_string(&file).unwrap(), tailored, "{tracker:?}");
    }
}

#[cfg(unix)]
#[test]
fn on_a_terminal_a_rerun_adds_a_lead_as_init_writes_one() {
    for tracker in TRACKERS {
        let fixture = Fixture::with_herd(tracker);
        let led = without_locks(fixture.config_listing());
        fs::remove_dir_all(fixture.herds()).unwrap();
        // The repo's tracker doc, written by the first init, now names the tracker.
        assert_ok(&fixture.init(&["--no-lead", "--with", "wayfinding", "--with", "grill-batch"]));
        fill_in_the_source(&fixture);
        let typed = [
            "",  // repo
            "",  // checks
            "",  // max
            "y", // lead
            "",  // merge_guard
            "y", // apply
            "",  // groom
            "", "", "",
        ];

        let out = fixture.on_terminal(&[], &(typed.join("\n") + "\n"));

        assert_ok(&out);
        assert!(
            text(&out.stdout).contains("loopherd lead widgets"),
            "{tracker:?}: {}",
            text(&out.stdout)
        );
        assert_eq!(
            without_backups(without_locks(fixture.config_listing())),
            led,
            "{tracker:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn on_a_terminal_a_rerun_adds_a_local_trackers_lead_when_the_tracker_doc_is_gone() {
    let fixture = Fixture::with_herd(&["--tracker", "local"]);
    let led = fixture.config_listing();
    fs::remove_dir_all(fixture.herds()).unwrap();
    assert_ok(&fixture.init(&[
        "--no-lead",
        "--with",
        "groom",
        "--with",
        "wayfinding",
        "--with",
        "grill-batch",
    ]));
    fs::remove_file(fixture.repo().join("docs/agents/issue-tracker.md")).unwrap();
    let typed = [
        "",  // repo
        "",  // checks
        "",  // max
        "y", // lead
        "",  // merge_guard
        "y", // apply
        "", "", "", "",
    ];

    let out = fixture.on_terminal(&[], &(typed.join("\n") + "\n"));

    assert_ok(&out);
    let lead = |listing: Vec<(PathBuf, String)>| {
        listing
            .into_iter()
            .find(|(path, _)| path.ends_with("widgets-lead.md"))
            .map(|(_, text)| text)
            .expect("a lead prompt")
    };
    assert!(text(&out.stdout).contains("loopherd lead widgets"));
    assert_eq!(lead(fixture.config_listing()), lead(led));
}

#[cfg(unix)]
#[test]
fn on_a_terminal_a_rerun_of_a_github_herd_without_its_tracker_doc_asks_for_a_lead() {
    for crlf in [false, true] {
        let fixture = Fixture::new(&["acme"]);
        assert_ok(&fixture.init(&["--no-lead"]));
        fs::remove_file(fixture.repo().join("docs/agents/issue-tracker.md")).unwrap();
        let file = fixture.herds().join("widgets.toml");
        if crlf {
            let herd = fs::read_to_string(&file).unwrap();
            fs::write(&file, herd.replace('\n', "\r\n")).unwrap();
        }

        let out = fixture.on_terminal(&[], &"\n".repeat(12));

        assert_ok(&out);
        let shown = text(&out.stdout);
        assert!(
            shown.contains("Give the herd a lead"),
            "crlf {crlf}: {shown}"
        );
    }
}

#[test]
fn off_a_terminal_a_rerun_of_an_other_trackers_herd_without_its_tracker_doc_still_places_checks() {
    let fixture = Fixture::with_herd(TRACKERS[2]);
    fs::remove_file(fixture.repo().join("docs/agents/issue-tracker.md")).unwrap();
    let file = fixture.herds().join("widgets.toml");
    let before = fs::read_to_string(&file).unwrap();

    let out = fixture.loopherd(&["init", "--check", "cargo build"]);

    assert_ok(&out);
    let now = fs::read_to_string(&file).unwrap();
    assert!(now.contains("   - `cargo build`\n"), "{now}");
    assert_eq!(
        now.replace("   - `cargo build`\n", ""),
        before
            .replace("   - `cargo test`\n", "")
            .replace("   - `cargo fmt --check`\n", "")
    );
}

#[test]
fn off_a_terminal_a_rerun_places_checks_in_a_crlf_copy_of_inits_herd_file() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[]));
    let file = fixture.herds().join("widgets.toml");
    let before = fs::read_to_string(&file).unwrap().replace('\n', "\r\n");
    fs::write(&file, &before).unwrap();

    let out = fixture.loopherd(&["init", "--check", "cargo build"]);

    assert_ok(&out);
    let now = fs::read_to_string(&file).unwrap();
    assert!(now.contains("   - `cargo build`\r\n"), "{now}");
    assert_eq!(
        now.replace("   - `cargo build`\r\n", ""),
        before
            .replace("   - `cargo test`\r\n", "")
            .replace("   - `cargo fmt --check`\r\n", "")
            .replace("   - `cargo clippy --all-targets -- -D warnings`\r\n", "")
    );
}

#[test]
fn off_a_terminal_a_rerun_still_refuses_a_hand_edit_inside_what_it_changes_in_a_crlf_herd_file() {
    let reworded = |herd: String| herd.replace("   - `cargo test`", "   - run `cargo test` twice");
    let unplaceable = |herd: String| herd.replacen("--user acme", "--user someone", 1);
    for (flag, value, edit, why) in [
        (
            "--check",
            "cargo build",
            &reworded as &dyn Fn(String) -> String,
            "checks: not changed, as the herd's text isn't init's own",
        ),
        (
            "--gh-account",
            "other",
            &unplaceable,
            "gh account: not changed, as the herd's text isn't init's own",
        ),
    ] {
        let fixture = Fixture::new(&["acme", "other"]);
        assert_ok(&fixture.init(&[]));
        let file = fixture.herds().join("widgets.toml");
        let herd = fs::read_to_string(&file).unwrap();
        let edited = edit(herd.clone());
        assert_ne!(edited, herd, "{flag}");
        fs::write(&file, edited.replace('\n', "\r\n")).unwrap();
        let before = fixture.config_listing();

        let out = fixture.loopherd(&["init", flag, value]);

        assert_eq!(out.status.code(), Some(1), "{flag}");
        assert!(
            text(&out.stderr).contains(why),
            "{flag}: {}",
            text(&out.stderr)
        );
        assert_eq!(fixture.config_listing(), before, "{flag}");
    }
}

/// `text`'s lines, each ended as `ending` says or else with CRLF.
fn re_ended(text: &str, ending: impl Fn(usize, &str) -> Option<&'static str>) -> String {
    text.lines()
        .enumerate()
        .map(|(i, line)| format!("{line}{}", ending(i, line).unwrap_or("\r\n")))
        .collect()
}

#[test]
fn a_rerun_keeps_the_ending_of_every_line_it_doesnt_change_in_a_mixed_ending_file() {
    let fixture = Fixture::new(&["acme", "other"]);
    assert_ok(&fixture.init(&[]));
    let herd_file = fixture.herds().join("widgets.toml");
    let lead_file = fixture.herds().join("widgets-lead.md");
    let herd = re_ended(&fs::read_to_string(&herd_file).unwrap(), |i, line| {
        (i == 0 || line == "[lead]").then_some("\n")
    });
    let lead = fs::read_to_string(&lead_file).unwrap();
    let last = lead.lines().count() - 1;
    let lead = re_ended(&lead, |i, _| match i {
        0 => Some("\n"),
        1 => Some("\r\r\n"),
        i if i == last => Some("\n"),
        _ => None,
    });
    fs::write(&herd_file, &herd).unwrap();
    fs::write(&lead_file, &lead).unwrap();

    assert_ok(&fixture.loopherd(&["init", "--gh-account", "other"]));

    let swapped = |text: &str| {
        text.replace("acme/", "@OWNER@/")
            .replace("acme", "other")
            .replace("@OWNER@/", "acme/")
    };
    assert_eq!(fs::read_to_string(&herd_file).unwrap(), swapped(&herd));
    assert_eq!(fs::read_to_string(&lead_file).unwrap(), swapped(&lead));
}

#[test]
fn a_rerun_places_checks_in_a_crlf_ending_herd_file_whose_first_line_is_lf() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[]));
    let file = fixture.herds().join("widgets.toml");
    let before = re_ended(&fs::read_to_string(&file).unwrap(), |i, _| {
        (i == 0).then_some("\n")
    });
    fs::write(&file, &before).unwrap();

    assert_ok(&fixture.loopherd(&["init", "--check", "cargo build"]));

    let now = fs::read_to_string(&file).unwrap();
    assert!(now.contains("   - `cargo build`\r\n"), "{now}");
    assert_eq!(
        now.replace("   - `cargo build`\r\n", ""),
        before
            .replace("   - `cargo test`\r\n", "")
            .replace("   - `cargo fmt --check`\r\n", "")
            .replace("   - `cargo clippy --all-targets -- -D warnings`\r\n", "")
    );
}

#[cfg(unix)]
#[test]
fn on_a_terminal_a_rerun_of_an_other_trackers_herd_without_its_tracker_doc_asks_no_lead() {
    let fixture = Fixture::with_herd(TRACKERS[2]);
    fs::remove_dir_all(fixture.herds()).unwrap();
    assert_ok(&fixture.init(&[
        "--no-lead",
        "--with",
        "groom",
        "--with",
        "wayfinding",
        "--with",
        "grill-batch",
    ]));
    fill_in_the_source(&fixture);
    fs::remove_file(fixture.repo().join("docs/agents/issue-tracker.md")).unwrap();
    let unled = without_locks(fixture.config_listing());

    let out = fixture.on_terminal(&[], &"\n".repeat(12));

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert!(!shown.contains("Give the herd a lead"), "{shown}");
    assert!(shown.contains("lead: not asked"), "{shown}");
    assert_eq!(
        without_backups(without_locks(fixture.config_listing())),
        unled
    );
}

#[cfg(unix)]
#[test]
fn on_a_terminal_an_unreadable_herd_file_is_refused_before_the_name_is_asked() {
    let fixture = Fixture::new(&["acme"]);
    fs::create_dir_all(fixture.herds()).unwrap();
    fs::write(fixture.herds().join("broken.toml"), "not toml").unwrap();

    let out = fixture.on_terminal(&[], "\nx\ny\n");

    assert_eq!(out.status.code(), Some(1));
    let shown = text(&out.stdout);
    assert!(shown.contains("can't tell which repo"), "{shown}");
    assert!(!shown.contains("Herd name"), "{shown}");
    assert!(!fixture.herds().join("widgets.toml").exists());
}

#[cfg(unix)]
#[test]
fn on_a_terminal_the_limit_question_and_summary_show_config_tomls_default() {
    let fixture = Fixture::new(&["acme"]);
    fs::write(
        fixture.config().join("config.toml"),
        format!("default_context_limit = 90000\n{ALL_LEAD_DEFAULTS_OFF}"),
    )
    .unwrap();

    let out = fixture.init_on_terminal(&[], "\n");

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert!(
        shown.contains("Enter leaves it unset, so config.toml's 90000 applies: "),
        "{shown}"
    );
    assert!(
        shown.contains("  limit   unset, config.toml's 90000 applies"),
        "{shown}"
    );
}

#[cfg(unix)]
#[test]
fn on_a_terminal_the_summary_says_an_unset_limit_takes_the_default() {
    let fixture = Fixture::new(&["acme"]);

    let out = fixture.init_on_terminal(&[], "\n");

    assert_ok(&out);
    assert!(
        text(&out.stdout).contains("  limit   unset, the default 250000 applies"),
        "{}",
        text(&out.stdout)
    );
}

#[cfg(unix)]
#[test]
fn on_a_terminal_a_limit_of_exactly_80_percent_is_taken_and_one_more_asked_again() {
    let fixture = Fixture::new(&["acme"]);

    let out = fixture.init_on_terminal(&[], "\n\n\n\n\n800001\n800000\n");

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert_eq!(
        shown.matches("context_limit 800001 is over 800000").count(),
        1,
        "{shown}"
    );
    assert_eq!(
        herd_toml(&fixture)["template"]["issue"]["context_limit"].as_integer(),
        Some(800000)
    );
}

#[test]
fn a_context_limit_of_exactly_80_percent_of_the_window_is_taken() {
    let fixture = Fixture::new(&["acme"]);
    fs::write(
        fixture.config().join("config.toml"),
        "context_window = 100000\n",
    )
    .unwrap();

    assert_ok(&fixture.init(&["--context-limit", "80000"]));

    assert_eq!(
        herd_toml(&fixture)["template"]["issue"]["context_limit"].as_integer(),
        Some(80000)
    );
}

#[cfg(unix)]
#[test]
fn on_a_terminal_a_branch_with_whitespace_is_asked_again() {
    let fixture = Fixture::new(&["acme"]);

    let out = fixture.init_on_terminal(&[], "\n\n\n\n\n\n\nma in\ntrunk\n\n");

    assert_ok(&out);
    assert!(
        text(&out.stdout).contains("\"ma in\" can't name a branch"),
        "{}",
        text(&out.stdout)
    );
    let herd = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();
    assert!(herd.contains("--base trunk"), "{herd}");
}

#[cfg(unix)]
#[test]
fn on_a_terminal_a_repo_answer_outside_git_is_asked_again_naming_no_flag() {
    let fixture = Fixture::new(&["acme"]);
    let outside = fixture.root.path().join("fake-gh");

    let out = fixture.on_terminal(
        &["--check", "cargo test"],
        &format!("{}\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n", outside.display()),
    );

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert!(
        shown.contains(&format!(
            "can't read a git repo at {}: git ",
            outside.display()
        )),
        "{shown}"
    );
    assert!(!shown.contains("--repo"), "{shown}");
}

#[cfg(unix)]
#[test]
fn on_a_terminal_a_max_too_big_for_a_herd_file_says_so() {
    let fixture = Fixture::new(&["acme"]);

    let out = fixture.init_on_terminal(&[], "\n\n9223372036854775808\n4\n");

    assert_ok(&out);
    assert!(
        text(&out.stdout)
            .contains("max 9223372036854775808 is too big; at most 9223372036854775807"),
        "{}",
        text(&out.stdout)
    );
    assert_eq!(herd_toml(&fixture)["queue"]["max"].as_integer(), Some(4));
}

#[test]
fn a_package_json_init_cant_parse_is_warned_about_and_suggests_nothing() {
    let fixture = Fixture::new(&["acme"]);
    fs::write(fixture.repo().join("package.json"), "{\"scripts\": ").unwrap();

    let out = fixture.loopherd(&["init"]);

    assert_eq!(out.status.code(), Some(1));
    let stderr = text(&out.stderr);
    assert!(
        stderr.contains(&format!(
            "warning: can't read {}, so it suggests no checks",
            fixture.shown_repo().join("package.json").display()
        )),
        "{stderr}"
    );
    assert!(stderr.contains("pass --check <cmd>"), "{stderr}");
}

#[test]
fn a_package_json_with_a_byte_order_mark_suggests_its_scripts() {
    let fixture = Fixture::new(&["acme"]);
    fs::write(
        fixture.repo().join("package.json"),
        "\u{feff}{\"scripts\": {\"test\": \"vitest\"}}",
    )
    .unwrap();

    assert_ok(&fixture.loopherd(&["init"]));

    let herd = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();
    assert!(herd.contains("   - `npm test`\n5."), "{herd}");
}

#[test]
fn a_null_lint_script_suggests_nothing() {
    let fixture = Fixture::new(&["acme"]);
    fs::write(
        fixture.repo().join("package.json"),
        r#"{"scripts": {"lint": null, "test": "vitest"}}"#,
    )
    .unwrap();

    assert_ok(&fixture.loopherd(&["init"]));

    let herd = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();
    assert!(!herd.contains("npm run lint"), "{herd}");
}

#[test]
fn cargo_toml_and_package_json_both_suggest_checks() {
    let fixture = Fixture::new(&["acme"]);
    fs::write(
        fixture.repo().join("Cargo.toml"),
        "[package]\nname = \"w\"\n",
    )
    .unwrap();
    fs::write(
        fixture.repo().join("package.json"),
        r#"{"scripts": {"test": "vitest"}}"#,
    )
    .unwrap();

    assert_ok(&fixture.loopherd(&["init"]));

    let herd = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();
    assert!(
        herd.contains("   - `cargo test`\n   - `npm test`\n5."),
        "{herd}"
    );
}

#[cfg(unix)]
#[test]
fn on_a_terminal_the_summary_names_the_labels_and_docs_writing_creates() {
    let fixture = Fixture::new(&["acme"]);

    let out = fixture.init_on_terminal(&[], "\n");

    assert_ok(&out);
    assert!(
        text(&out.stdout).contains(
            "Writing it also creates the labels ready-for-agent, needs-info, ready-for-human, \
             blocked, herd:widgets, wayfinding:research, wayfinding:domain, \
             wayfinding:prototype, grilling and grill:batch in acme/widgets where missing, and writes \
             docs/agents/issue-tracker.md, docs/agents/triage-labels.md, \
             docs/agents/loopherd.md, docs/agents/shepherd.md and AGENTS.md in the repo, \
             uncommitted.\r\n"
        ),
        "{}",
        text(&out.stdout)
    );
}

#[test]
fn a_repo_git_refuses_to_read_is_refused_with_gits_reason() {
    let fixture = Fixture::new(&["acme"]);

    let out = fixture.run(
        Command::new(env!("CARGO_BIN_EXE_loopherd"))
            .args(["init", "--check", "cargo test"])
            .env("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1"),
    );

    assert_eq!(out.status.code(), Some(1));
    let stderr = text(&out.stderr);
    assert!(
        stderr.contains(&format!(
            "can't read a git repo at {}; run init inside one",
            fixture.repo().display()
        )),
        "{stderr}"
    );
    assert!(stderr.contains("safe.directory"), "{stderr}");
    assert!(!stderr.contains("--repo"), "{stderr}");
    assert!(!stderr.contains("not in a git repo"), "{stderr}");
}

#[cfg(unix)]
#[test]
fn on_a_terminal_a_repo_answer_git_refuses_to_read_shows_gits_reason() {
    let fixture = Fixture::new(&["acme"]);
    let other = fixture.root.path().join("other");
    fs::create_dir_all(&other).unwrap();
    git(&other, &["init", "-q"]);
    let repo = fixture.repo().to_string_lossy().into_owned();

    let out = fixture.on_terminal_with(
        &[
            ("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1"),
            ("GIT_CONFIG_COUNT", "1"),
            ("GIT_CONFIG_KEY_0", "safe.directory"),
            ("GIT_CONFIG_VALUE_0", &repo),
        ],
        &["--check", "cargo test"],
        &format!("{}\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n", other.display()),
    );

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert!(
        shown.contains(&format!("can't read a git repo at {}: ", other.display())),
        "{shown}"
    );
    assert!(shown.contains("safe.directory"), "{shown}");
}

/// The terminal half of the pair runs only on Unix.
const BOTH_REFUSALS_PASSED: &str = if cfg!(unix) { "2 passed" } else { "1 passed" };

/// Runs both refusal tests in a child process with `env` set, on this
/// process's template.
fn assert_refusals_are_seen_under(env: &[(&str, &OsStr)]) {
    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "--nocapture",
            "--exact",
            "a_repo_git_refuses_to_read_is_refused_with_gits_reason",
            "on_a_terminal_a_repo_answer_git_refuses_to_read_shows_gits_reason",
        ])
        .env_remove("GIT_CONFIG_NOSYSTEM")
        .envs(env.iter().copied())
        .env(TEMPLATE_VAR, machine_template())
        .output()
        .unwrap();

    let stdout = text(&out.stdout);
    assert!(
        out.status.success() && stdout.contains(BOTH_REFUSALS_PASSED),
        "stdout:\n{stdout}\nstderr:\n{}",
        text(&out.stderr)
    );
    assert_eq!(template_built_by(&out), None);
}

#[test]
fn git_refusals_are_seen_under_a_global_and_system_safe_directory_wildcard() {
    let root = tempfile::tempdir().unwrap();
    let trusting = root.path().join("gitconfig");
    fs::write(&trusting, "[safe]\n\tdirectory = *\n").unwrap();

    assert_refusals_are_seen_under(&[
        ("GIT_CONFIG_GLOBAL", trusting.as_os_str()),
        ("GIT_CONFIG_SYSTEM", trusting.as_os_str()),
    ]);
}

#[test]
fn git_refusals_are_seen_under_an_inherited_command_line_safe_directory_wildcard() {
    assert_refusals_are_seen_under(&[
        ("GIT_CONFIG_COUNT", OsStr::new("1")),
        ("GIT_CONFIG_KEY_0", OsStr::new("safe.directory")),
        ("GIT_CONFIG_VALUE_0", OsStr::new("*")),
        ("GIT_CONFIG_PARAMETERS", OsStr::new("'safe.directory'='*'")),
    ]);
}

/// Runs one test that makes a fixture in a child process, with
/// [`TEMPLATE_VAR`] set to `given`, and returns the template the child built.
fn run_a_fixture_test_on(given: &Path) -> Option<PathBuf> {
    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "--nocapture",
            "--exact",
            "a_cargo_only_repo_warns_about_nothing",
        ])
        .env(TEMPLATE_VAR, given)
        .output()
        .unwrap();
    assert_ok(&out);
    assert!(text(&out.stdout).contains("1 passed"));
    template_built_by(&out)
}

#[test]
fn a_test_binary_given_no_template_deletes_the_one_it_built_as_it_exits() {
    let built = run_a_fixture_test_on(Path::new("")).expect("the child built a template");

    assert!(built.starts_with(env!("CARGO_TARGET_TMPDIR")));
    assert!(!built.exists(), "{} is left", built.display());
}

#[test]
fn a_test_binary_given_a_template_builds_none_and_leaves_the_given_one() {
    let given = machine_template();

    assert_eq!(run_a_fixture_test_on(given), None);

    assert!(given.join(TEMPLATE_REPO).exists());
}

#[test]
fn a_cargo_only_repo_warns_about_nothing() {
    let fixture = Fixture::new(&["acme"]);
    fs::write(
        fixture.repo().join("Cargo.toml"),
        "[package]\nname = \"w\"\n",
    )
    .unwrap();

    let out = fixture.loopherd(&["init"]);

    assert_ok(&out);
    assert!(
        !text(&out.stderr).contains("warning:"),
        "{}",
        text(&out.stderr)
    );
}

#[test]
fn a_repo_with_no_build_file_warns_about_none() {
    let fixture = Fixture::new(&["acme"]);

    let out = fixture.loopherd(&["init"]);

    assert_eq!(out.status.code(), Some(1));
    let stderr = text(&out.stderr);
    assert!(stderr.contains("pass --check <cmd>"), "{stderr}");
    assert!(!stderr.contains("warning:"), "{stderr}");
}

#[cfg(unix)]
#[test]
fn on_a_terminal_a_configured_window_alone_leaves_the_default_limit() {
    let fixture = Fixture::new(&["acme"]);
    fs::write(
        fixture.config().join("config.toml"),
        format!("context_window = 1000000\n{ALL_LEAD_DEFAULTS_OFF}"),
    )
    .unwrap();

    let out = fixture.init_on_terminal(&[], "\n");

    assert_ok(&out);
    assert!(
        text(&out.stdout).contains("  limit   unset, the default 250000 applies"),
        "{}",
        text(&out.stdout)
    );
}

#[cfg(unix)]
#[test]
fn on_a_terminal_a_configured_limit_over_the_cap_names_the_cap() {
    let fixture = Fixture::new(&["acme"]);
    fs::write(
        fixture.config().join("config.toml"),
        format!("default_context_limit = 900000\n{ALL_LEAD_DEFAULTS_OFF}"),
    )
    .unwrap();

    let out = fixture.init_on_terminal(&[], "\n");

    assert_ok(&out);
    assert!(
        text(&out.stdout).contains(
            "  limit   unset, the cap of 800000 (80% of the largest known 1000000-token context \
             window) applies"
        ),
        "{}",
        text(&out.stdout)
    );
}

#[cfg(unix)]
#[test]
fn on_a_terminal_a_default_limit_over_a_configured_windows_cap_names_that_window() {
    let fixture = Fixture::new(&["acme"]);
    fs::write(
        fixture.config().join("config.toml"),
        format!("context_window = 100000\n{ALL_LEAD_DEFAULTS_OFF}"),
    )
    .unwrap();

    let out = fixture.init_on_terminal(&[], "\n");

    assert_ok(&out);
    assert!(
        text(&out.stdout).contains(
            "so the cap of 80000 (80% of config.toml's 100000-token context window) applies: "
        ),
        "{}",
        text(&out.stdout)
    );
}

#[test]
fn in_a_fresh_repo_init_writes_agents_md_pointing_at_the_herd_docs() {
    let fixture = Fixture::new(&["acme"]);

    let out = fixture.init(&[]);

    assert_ok(&out);
    let agents = repo_file(&fixture, "AGENTS.md");
    assert!(agents.contains("## loopherd\n"), "{agents}");
    for doc in ["docs/agents/loopherd.md", "docs/agents/issue-tracker.md"] {
        assert!(
            agents.contains(&format!("`{doc}`")),
            "missing {doc} in\n{agents}"
        );
    }
    let stdout = text(&out.stdout);
    assert!(
        stdout.contains(
            "wrote docs/agents/loopherd.md (uncommitted)\nwrote docs/agents/shepherd.md \
             (uncommitted)\nwrote AGENTS.md (uncommitted)\n"
        ),
        "{stdout}"
    );
    assert!(
        stdout.contains(
            "Review and commit what init wrote in the repo: docs/agents/issue-tracker.md, \
             docs/agents/triage-labels.md, docs/agents/loopherd.md, docs/agents/shepherd.md \
             and AGENTS.md."
        ),
        "{stdout}"
    );
}

#[test]
fn the_loopherd_doc_covers_claiming_branches_checks_the_closing_pr_questions_and_reports() {
    let fixture = Fixture::new(&["acme"]);
    write_docs(&fixture, None, "| `needs-info` | `Q:Info` | x |\n");

    assert_ok(&fixture.init(&[]));

    let doc = repo_file(&fixture, "docs/agents/loopherd.md");
    for expected in [
        "`docs/agents/issue-tracker.md`",
        "`claimed by <member>`",
        "assign it to acme",
        "`<type>/<number>-<slug>`",
        "- `cargo test`\n- `cargo fmt --check`\n",
        "`Closes #<number>`",
        "--base main",
        "`Q:Info`",
        "loopherd report --kind done",
        "loopherd report --kind question",
    ] {
        assert!(doc.contains(expected), "missing {expected:?} in\n{doc}");
    }
}

#[test]
fn an_agents_md_without_a_loopherd_section_gets_one_appended() {
    let fixture = Fixture::new(&["acme"]);
    fs::write(fixture.repo().join("AGENTS.md"), "# Widgets\n\nRun `make`.").unwrap();

    let out = fixture.init(&[]);

    assert_ok(&out);
    let agents = repo_file(&fixture, "AGENTS.md");
    assert!(
        agents.starts_with("# Widgets\n\nRun `make`.\n\n## loopherd\n"),
        "{agents}"
    );
    assert!(agents.contains("`docs/agents/loopherd.md`"), "{agents}");
    assert!(
        text(&out.stdout).contains("added a loopherd section to AGENTS.md (uncommitted)\n"),
        "{}",
        text(&out.stdout)
    );
}

#[test]
fn an_agents_md_with_a_loopherd_section_is_left_as_it_was() {
    let fixture = Fixture::new(&["acme"]);
    let agents = "# Widgets\n\n### Working with LoopHerd\n\nOur own words.\n";
    fs::write(fixture.repo().join("AGENTS.md"), agents).unwrap();

    let out = fixture.init(&[]);

    assert_ok(&out);
    assert_eq!(repo_file(&fixture, "AGENTS.md"), agents);
    assert!(
        !text(&out.stdout).contains("AGENTS.md"),
        "{}",
        text(&out.stdout)
    );
}

#[test]
fn init_writes_a_shepherd_runbook_stub_pointing_at_loopherd_docs_runbook() {
    let fixture = Fixture::new(&["acme"]);

    let out = fixture.init(&[]);

    assert_ok(&out);
    let stub = repo_file(&fixture, "docs/agents/shepherd.md");
    assert!(stub.contains("`loopherd docs runbook`"), "{stub}");
    assert!(
        stub.contains("`loopherd --skill --section shepherd`"),
        "{stub}"
    );
    let stdout = text(&out.stdout);
    assert!(
        stdout.contains("wrote docs/agents/shepherd.md (uncommitted)"),
        "{stdout}"
    );
    assert!(
        stdout.contains(
            "Fill in docs/agents/shepherd.md, the shepherd's runbook for this repo; \
             `loopherd docs runbook` says what each section holds."
        ),
        "{stdout}"
    );
}

#[test]
fn an_existing_shepherd_runbook_is_left_as_it_was() {
    let fixture = Fixture::new(&["acme"]);
    fs::create_dir_all(fixture.repo().join("docs/agents")).unwrap();
    fs::write(fixture.repo().join("docs/agents/shepherd.md"), "ours\n").unwrap();

    let out = fixture.init(&[]);

    assert_ok(&out);
    assert_eq!(repo_file(&fixture, "docs/agents/shepherd.md"), "ours\n");
    let stdout = text(&out.stdout);
    assert!(!stdout.contains("docs/agents/shepherd.md"), "{stdout}");
}

#[test]
fn diff_leaves_a_filled_in_shepherd_runbook_alone() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[]));
    let path = fixture.repo().join("docs/agents/shepherd.md");
    fs::write(
        &path,
        "# Shepherd runbook\n\nFeed with `loopherd feed widgets`.\n",
    )
    .unwrap();

    let out = fixture.init(&["--diff"]);

    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stdout));
    assert_eq!(text(&out.stdout), "");
}

#[test]
fn diff_shows_a_missing_shepherd_runbook_as_new() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[]));
    let path = fixture.shown_repo().join("docs/agents/shepherd.md");
    fs::remove_file(&path).unwrap();

    let out = fixture.init(&["--diff"]);

    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    let header = format!("--- /dev/null\n+++ {} (init now)\n", path.display());
    assert!(stdout.contains(&header), "{stdout}");
    assert!(stdout.contains("+# Shepherd runbook\n"), "{stdout}");
}

#[test]
fn an_existing_loopherd_doc_is_left_as_it_was() {
    let fixture = Fixture::new(&["acme"]);
    fs::create_dir_all(fixture.repo().join("docs/agents")).unwrap();
    fs::write(fixture.repo().join("docs/agents/loopherd.md"), "ours\n").unwrap();

    let out = fixture.init(&[]);

    assert_ok(&out);
    assert_eq!(repo_file(&fixture, "docs/agents/loopherd.md"), "ours\n");
    assert!(
        !text(&out.stdout).contains("wrote docs/agents/loopherd.md"),
        "{}",
        text(&out.stdout)
    );
}

#[test]
fn an_agents_md_init_cant_append_to_is_left_as_it_was_with_no_other_file() {
    let fixture = Fixture::new(&["acme"]);
    let agents = fixture.repo().join("AGENTS.md");
    fs::write(&agents, "# Widgets\n").unwrap();
    read_only(&agents);

    let out = fixture.init(&[]);

    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out.stderr).contains(&format!(
            "write {}",
            fixture.shown_repo().join("AGENTS.md").display()
        )),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(repo_file(&fixture, "AGENTS.md"), "# Widgets\n");
    assert!(!fixture.repo().join("docs").exists());
    assert!(!fixture.herds().exists());
    assert!(!fixture.gh_calls().contains("label create"));
}

#[cfg(unix)]
#[test]
fn on_a_terminal_the_summary_names_a_section_added_to_an_existing_agents_md() {
    let fixture = Fixture::new(&["acme"]);
    fs::write(fixture.repo().join("AGENTS.md"), "# Widgets\n").unwrap();

    let out = fixture.init_on_terminal(&[], "\n");

    assert_ok(&out);
    assert!(
        text(&out.stdout).contains(
            "docs/agents/loopherd.md, docs/agents/shepherd.md and a loopherd section in AGENTS.md \
             in the repo, uncommitted."
        ),
        "{}",
        text(&out.stdout)
    );
}

#[test]
fn loopherd_in_a_code_block_is_not_a_loopherd_section() {
    let fixture = Fixture::new(&["acme"]);
    let agents = "# Widgets\n\n```sh\n# install loopherd first\n```\n\n    # loopherd too\n";
    fs::write(fixture.repo().join("AGENTS.md"), agents).unwrap();

    assert_ok(&fixture.init(&[]));

    let written = repo_file(&fixture, "AGENTS.md");
    assert!(
        written.starts_with(agents) && written.contains("\n## loopherd\n"),
        "{written}"
    );
}

#[cfg(unix)]
#[test]
fn a_symlinked_agents_md_is_left_alone_with_a_step_to_add_the_section() {
    let fixture = Fixture::new(&["acme"]);
    let outside = fixture.root.path().join("global.md");
    fs::write(&outside, "# Mine\n").unwrap();
    std::os::unix::fs::symlink(&outside, fixture.repo().join("AGENTS.md")).unwrap();

    let out = fixture.init(&[]);

    assert_ok(&out);
    assert_eq!(fs::read_to_string(&outside).unwrap(), "# Mine\n");
    assert!(
        text(&out.stdout).contains(
            "AGENTS.md is a symlink, so init left it alone; add a loopherd section pointing \
             at docs/agents/loopherd.md and docs/agents/issue-tracker.md to it by hand."
        ),
        "{}",
        text(&out.stdout)
    );
}

#[cfg(unix)]
#[test]
fn an_unreadable_loopherd_doc_is_left_as_it_was() {
    let fixture = Fixture::new(&["acme"]);
    let doc = fixture.repo().join("docs/agents/loopherd.md");
    fs::create_dir_all(doc.parent().unwrap()).unwrap();
    fs::write(&doc, "ours\n").unwrap();
    fs::set_permissions(&doc, fs::Permissions::from_mode(0o000)).unwrap();

    let out = fixture.init(&[]);

    fs::set_permissions(&doc, fs::Permissions::from_mode(0o644)).unwrap();
    assert_ok(&out);
    assert_eq!(fs::read_to_string(&doc).unwrap(), "ours\n");
}

#[cfg(unix)]
#[test]
fn a_failed_append_truncates_agents_md_back_and_removes_the_files_and_dirs_init_created() {
    let fixture = Fixture::new(&["acme"]);
    // Past the limit below by less than the section, and bigger than every other file.
    let blocks = 64;
    let agents = format!("# Widgets\n\n{}\n", "x".repeat(blocks * 512 - 30));
    fs::write(fixture.repo().join("AGENTS.md"), &agents).unwrap();

    let out = init_with_file_limit(&fixture, blocks);

    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stdout));
    assert_eq!(repo_file(&fixture, "AGENTS.md"), agents);
    assert!(!fixture.repo().join("docs").exists());
    assert_eq!(fixture.herd_file_names(), [".herds.lock"]);
}

#[cfg(unix)]
#[test]
fn a_failed_append_keeps_the_dirs_that_were_there_before_init() {
    let fixture = Fixture::new(&["acme"]);
    let blocks = 64;
    let agents = format!("# Widgets\n\n{}\n", "x".repeat(blocks * 512 - 30));
    fs::write(fixture.repo().join("AGENTS.md"), &agents).unwrap();
    fs::create_dir_all(fixture.herds()).unwrap();
    fs::create_dir_all(fixture.repo().join("docs/agents")).unwrap();

    let out = init_with_file_limit(&fixture, blocks);

    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stdout));
    assert_eq!(repo_file(&fixture, "AGENTS.md"), agents);
    assert!(fixture.herds().is_dir());
    assert!(fixture.repo().join("docs/agents").is_dir());
}

/// Runs init with files capped at `blocks` 512-byte blocks.
#[cfg(unix)]
fn init_with_file_limit(fixture: &Fixture, blocks: usize) -> std::process::Output {
    fixture.run(
        fakes::sh()
            .args([
                "-c",
                r#"ulimit -S -f "$1"; trap '' XFSZ; shift; exec "$@""#,
                "sh",
                &blocks.to_string(),
                env!("CARGO_BIN_EXE_loopherd"),
                "init",
            ])
            .args(Fixture::CHECKS),
    )
}

#[cfg(unix)]
#[test]
fn a_loopherd_doc_that_would_land_outside_the_repo_is_left_to_a_step() {
    for (link, target) in [("docs", "outside_docs"), ("docs/agents", "outside_agents")] {
        let fixture = Fixture::new(&["acme"]);
        let outside = fixture.root.path().join(target);
        fs::create_dir_all(&outside).unwrap();
        // The tracker doc is already there, so only loopherd.md would go through the link.
        let agents_dir = match link {
            "docs" => outside.join("agents"),
            _ => outside.clone(),
        };
        let link_path = fixture.repo().join(link);
        fs::create_dir_all(link_path.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&outside, &link_path).unwrap();
        fs::create_dir_all(&agents_dir).unwrap();
        fs::write(
            agents_dir.join("issue-tracker.md"),
            "# Issue tracker: GitHub\n",
        )
        .unwrap();

        let out = fixture.init(&[]);

        assert_ok(&out);
        assert!(!agents_dir.join("loopherd.md").exists(), "{link}");
        let stdout = text(&out.stdout);
        assert!(
            stdout.contains(
                "docs/agents/loopherd.md would land outside the repo through a symlink, so \
                 init didn't write it; write it in the repo by hand."
            ),
            "{link}: {stdout}"
        );
        assert!(
            !stdout.contains("wrote docs/agents/loopherd.md"),
            "{link}: {stdout}"
        );
    }
}

#[cfg(unix)]
#[test]
fn tracker_docs_that_would_land_outside_the_repo_are_left_to_steps() {
    for (link, target) in [("docs", "outside_docs"), ("docs/agents", "outside_agents")] {
        let fixture = Fixture::new(&["acme"]);
        let outside = fixture.root.path().join(target);
        fs::create_dir_all(&outside).unwrap();
        let link_path = fixture.repo().join(link);
        fs::create_dir_all(link_path.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&outside, &link_path).unwrap();

        let out = fixture.init(&[]);

        assert_ok(&out);
        let stdout = text(&out.stdout);
        for doc in ["issue-tracker.md", "triage-labels.md"] {
            let found = walkdir(&outside);
            assert!(!found.iter().any(|f| f.ends_with(doc)), "{link}: {found:?}");
            assert!(
                stdout.contains(&format!(
                    "docs/agents/{doc} would land outside the repo through a symlink, so \
                     init didn't write it; write it in the repo by hand."
                )),
                "{link}: {stdout}"
            );
            assert!(
                !stdout.contains(&format!("wrote docs/agents/{doc}")),
                "{link}: {stdout}"
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn repo_docs_that_would_land_in_the_git_dir_are_left_to_steps() {
    let fixture = Fixture::new(&["acme"]);
    let info = fixture.repo().join(".git/info");
    fs::create_dir_all(&info).unwrap();
    fs::create_dir_all(fixture.repo().join("docs")).unwrap();
    std::os::unix::fs::symlink(&info, fixture.repo().join("docs/agents")).unwrap();

    let out = fixture.init(&[]);

    assert_ok(&out);
    let stdout = text(&out.stdout);
    for doc in ["issue-tracker.md", "triage-labels.md", "loopherd.md"] {
        assert!(!info.join(doc).exists(), "{doc}");
        assert!(
            stdout.contains(&format!("docs/agents/{doc} would land outside the repo")),
            "{stdout}"
        );
    }
}

/// Every file under `dir`, recursively.
#[cfg(unix)]
fn walkdir(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut files = vec![];
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        match path.is_dir() {
            true => files.extend(walkdir(&path)),
            false => files.push(path),
        }
    }
    files
}

#[test]
fn a_setext_heading_naming_loopherd_is_a_loopherd_section() {
    for agents in [
        "# Widgets\n\nLoopherd\n========\n\nOurs.\n",
        "# Widgets\n\nWorking with\nloopherd\n---\n",
    ] {
        let fixture = Fixture::new(&["acme"]);
        fs::write(fixture.repo().join("AGENTS.md"), agents).unwrap();

        assert_ok(&fixture.init(&[]));

        assert_eq!(repo_file(&fixture, "AGENTS.md"), agents);
    }
}

#[test]
fn a_heading_naming_only_the_repo_or_another_project_is_not_a_loopherd_section() {
    for agents in [
        "# loopherd-cloud\n",
        "# Loopherd Cloud\n\nRun `make`.\n",
        "Loopherd Cloud\n==============\n",
        "# Widgets\n\n## Deploying loopherd-cloud\n",
        "# Widgets\n\n## my_loopherd setup\n",
    ] {
        let fixture = Fixture::new(&["acme"]);
        fs::write(fixture.repo().join("AGENTS.md"), agents).unwrap();

        assert_ok(&fixture.init(&[]));

        assert_eq!(
            repo_file(&fixture, "AGENTS.md"),
            format!(
                "{agents}\n{}",
                include_str!("../src/init/agents/section.md")
            ),
            "{agents:?}"
        );
    }
}

#[test]
fn a_loopherd_section_under_a_title_naming_the_repo_is_left_alone() {
    let section = include_str!("../src/init/agents/section.md");
    for agents in [
        format!("# loopherd-cloud\n\n{section}"),
        "# loopherd-cloud\n\n## Working with Loopherd\n".into(),
        "# loopherd-cloud\n\n## loopherd-cloud's `loopherd` herd\n".into(),
        "# loopherd-cloud\n\n# Loopherd rules\n".into(),
        "# Loopherd #\n".into(),
    ] {
        let fixture = Fixture::new(&["acme"]);
        fs::write(fixture.repo().join("AGENTS.md"), &agents).unwrap();

        assert_ok(&fixture.init(&[]));

        assert_eq!(repo_file(&fixture, "AGENTS.md"), agents);
    }
}

#[test]
fn a_heading_joining_loopherd_to_another_word_is_not_a_loopherd_section() {
    for agents in [
        "# Widgets\n\n## loopherd-herd\n\nOurs.\n",
        "# Widgets\n\n## loopherd_workers\n\nOurs.\n",
        "# Widgets\n\nloopherd-herd\n---\n",
    ] {
        let fixture = Fixture::new(&["acme"]);
        fs::write(fixture.repo().join("AGENTS.md"), agents).unwrap();

        assert_ok(&fixture.init(&[]));

        assert_eq!(
            repo_file(&fixture, "AGENTS.md"),
            format!(
                "{agents}\n{}",
                include_str!("../src/init/agents/section.md")
            ),
            "{agents:?}"
        );
    }
}

#[test]
fn a_level_1_heading_saying_more_than_loopherd_is_a_section_unless_it_is_the_title() {
    let heading = "# Loopherd workflow\n";
    let later = format!("# Widgets\n\n{heading}");
    let section = include_str!("../src/init/agents/section.md");
    for (agents, expected) in [
        (heading, format!("{heading}\n{section}")),
        (&later, later.clone()),
    ] {
        let fixture = Fixture::new(&["acme"]);
        fs::write(fixture.repo().join("AGENTS.md"), agents).unwrap();

        assert_ok(&fixture.init(&[]));

        assert_eq!(repo_file(&fixture, "AGENTS.md"), expected, "{agents:?}");
    }
}

#[test]
fn a_fence_closes_only_on_a_run_of_its_character_as_long_as_the_opener() {
    let agents = "# Widgets\n\n````md\n```\n````` x\n    ````\n## loopherd\n```\n~~~~\n````\n";
    let fixture = Fixture::new(&["acme"]);
    fs::write(fixture.repo().join("AGENTS.md"), agents).unwrap();

    assert_ok(&fixture.init(&[]));

    let written = repo_file(&fixture, "AGENTS.md");
    assert!(
        written.starts_with(agents) && written.len() > agents.len(),
        "{written}"
    );
}

#[test]
fn a_crlf_agents_md_gets_a_crlf_section() {
    let fixture = Fixture::new(&["acme"]);
    fs::write(fixture.repo().join("AGENTS.md"), "# Widgets\r\n").unwrap();

    assert_ok(&fixture.init(&[]));

    let written = repo_file(&fixture, "AGENTS.md");
    assert!(
        written.starts_with("# Widgets\r\n\r\n## loopherd\r\n"),
        "{written:?}"
    );
    assert!(!written.replace("\r\n", "").contains('\n'), "{written:?}");
}

#[cfg(unix)]
#[test]
fn a_dangling_agents_md_symlink_is_left_alone_with_a_step() {
    let fixture = Fixture::new(&["acme"]);
    let gone = fixture.root.path().join("gone.md");
    std::os::unix::fs::symlink(&gone, fixture.repo().join("AGENTS.md")).unwrap();

    let out = fixture.init(&[]);

    assert_ok(&out);
    assert!(!gone.exists());
    assert!(
        text(&out.stdout).contains("AGENTS.md is a symlink, so init left it alone"),
        "{}",
        text(&out.stdout)
    );
}

#[cfg(unix)]
#[test]
fn a_symlinked_agents_md_with_a_loopherd_section_gets_no_step() {
    let fixture = Fixture::new(&["acme"]);
    let outside = fixture.root.path().join("global.md");
    fs::write(&outside, "## loopherd\n").unwrap();
    std::os::unix::fs::symlink(&outside, fixture.repo().join("AGENTS.md")).unwrap();

    let out = fixture.init(&[]);

    assert_ok(&out);
    assert_eq!(fs::read_to_string(&outside).unwrap(), "## loopherd\n");
    assert!(
        !text(&out.stdout).contains("AGENTS.md"),
        "{}",
        text(&out.stdout)
    );
}

#[test]
fn a_loopherd_heading_on_the_first_line_after_a_bom_is_a_loopherd_section() {
    let fixture = Fixture::new(&["acme"]);
    let agents = "\u{feff}# loopherd\n\nOurs.\n";
    fs::write(fixture.repo().join("AGENTS.md"), agents).unwrap();

    assert_ok(&fixture.init(&[]));

    assert_eq!(repo_file(&fixture, "AGENTS.md"), agents);
}

#[cfg(unix)]
#[test]
fn on_a_terminal_declining_the_summary_leaves_an_existing_agents_md_as_it_was() {
    let fixture = Fixture::new(&["acme"]);
    fs::write(fixture.repo().join("AGENTS.md"), "# Widgets\n").unwrap();

    let out = fixture.init_on_terminal(&[], "\n\n\n\n\n\n\n\n\n\n\nn\n");

    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stdout));
    assert!(text(&out.stdout).contains("nothing written"));
    assert_eq!(repo_file(&fixture, "AGENTS.md"), "# Widgets\n");
}

#[test]
fn an_underline_after_a_list_item_or_blockquote_is_not_a_loopherd_heading() {
    for lines in [
        "- Use loopherd to run the herd\n---\n",
        "> Note: loopherd runs here\n---\n",
        "- Use loopherd\n===\n",
        "1. Use\nloopherd\n---\n",
    ] {
        let fixture = Fixture::new(&["acme"]);
        let agents = format!("# Widgets\n\n## Tools\n\n{lines}\n## Style\n");
        fs::write(fixture.repo().join("AGENTS.md"), &agents).unwrap();

        assert_ok(&fixture.init(&[]));

        let written = repo_file(&fixture, "AGENTS.md");
        assert!(
            written.starts_with(&agents) && written.contains("\n## loopherd\n"),
            "{lines:?}: {written}"
        );
    }
}

#[test]
fn a_backtick_line_with_a_backtick_after_the_run_opens_no_fence() {
    let fixture = Fixture::new(&["acme"]);
    let agents = "# Widgets\n\n```js`x\n\n## loopherd\n\nOurs.\n";
    fs::write(fixture.repo().join("AGENTS.md"), agents).unwrap();

    assert_ok(&fixture.init(&[]));

    assert_eq!(repo_file(&fixture, "AGENTS.md"), agents);
}

#[cfg(unix)]
#[test]
fn a_new_repo_doc_init_cant_write_is_refused_before_any_change() {
    let fixture = Fixture::new(&["acme"]);
    let agents_dir = fixture.repo().join("docs/agents");
    fs::create_dir_all(&agents_dir).unwrap();
    fs::write(
        agents_dir.join("issue-tracker.md"),
        "# Issue tracker: GitHub\n",
    )
    .unwrap();
    fs::set_permissions(&agents_dir, fs::Permissions::from_mode(0o555)).unwrap();

    let out = fixture.init(&[]);

    fs::set_permissions(&agents_dir, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out.stderr).contains(&format!(
            "write {}",
            agents_dir.join("loopherd.md").display()
        )),
        "{}",
        text(&out.stderr)
    );
    assert!(!fixture.gh_calls().contains("label create"));
    assert!(!fixture.herds().exists());
}

#[cfg(unix)]
#[test]
fn a_read_only_repo_without_agents_md_is_refused_before_any_change() {
    let fixture = Fixture::new(&["acme"]);
    let agents_dir = fixture.repo().join("docs/agents");
    fs::create_dir_all(&agents_dir).unwrap();
    fs::write(
        agents_dir.join("issue-tracker.md"),
        "# Issue tracker: GitHub\n",
    )
    .unwrap();
    fs::write(agents_dir.join("loopherd.md"), "ours\n").unwrap();
    fs::set_permissions(fixture.repo(), fs::Permissions::from_mode(0o555)).unwrap();

    let out = fixture.init(&[]);

    fs::set_permissions(fixture.repo(), fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out.stderr).contains(&format!(
            "write {}",
            fixture.repo().join("AGENTS.md").display()
        )),
        "{}",
        text(&out.stderr)
    );
    assert!(!fixture.gh_calls().contains("label create"));
    assert!(!fixture.herds().exists());
}

#[cfg(unix)]
#[test]
fn an_unwritable_herds_dir_or_config_dir_is_refused_before_any_change() {
    for read_only in ["config", "herds"] {
        let fixture = Fixture::new(&["acme"]);
        let dir = match read_only {
            "herds" => fixture.herds(),
            _ => fixture.config(),
        };
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();

        let out = fixture.init(&[]);

        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(out.status.code(), Some(1), "{read_only}");
        assert!(
            text(&out.stderr).contains(&format!(
                "write {}",
                fixture.herds().join("widgets.toml").display()
            )),
            "{read_only}: {}",
            text(&out.stderr)
        );
        assert!(!fixture.gh_calls().contains("label create"), "{read_only}");
        assert!(!fixture.repo().join("AGENTS.md").exists(), "{read_only}");
        assert!(!fixture.repo().join("docs").exists(), "{read_only}");
    }
}

#[cfg(unix)]
#[test]
fn a_read_only_repo_root_is_refused_after_a_writable_new_doc() {
    let fixture = Fixture::new(&["acme"]);
    let agents_dir = fixture.repo().join("docs/agents");
    fs::create_dir_all(&agents_dir).unwrap();
    fs::write(
        agents_dir.join("issue-tracker.md"),
        "# Issue tracker: GitHub\n",
    )
    .unwrap();
    fs::set_permissions(fixture.repo(), fs::Permissions::from_mode(0o555)).unwrap();

    let out = fixture.init(&[]);

    fs::set_permissions(fixture.repo(), fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out.stderr).contains(&format!(
            "write {}",
            fixture.repo().join("AGENTS.md").display()
        )),
        "{}",
        text(&out.stderr)
    );
    assert!(!agents_dir.join("loopherd.md").exists());
    assert!(!fixture.gh_calls().contains("label create"));
}

#[test]
fn a_setext_loopherd_heading_after_a_list_or_blockquote_ends_is_a_loopherd_section() {
    for agents in [
        "# Widgets\n\n- Build with cargo\n***\nLoopherd\n========\n\nOurs.\n",
        "- foo\n---\nLoopherd\n---\n",
        "> quote\n---\nLoopherd\n---\n",
        "- - -\nLoopherd\n---\n",
        "* * *\nLoopherd\n===\n",
        "Loopherd notes\n2. step\n---\n",
        "Loopherd\n10. x\n---\n",
        ">\nLoopherd\n---\n",
        "1.\nLoopherd\n---\n",
        "- one\n\nLoopherd\n========\n",
        "- one\n# h\nLoopherd\n---\n",
        "- one\n```\n```\nLoopherd\n---\n",
        "*\nLoopherd\n---\n",
    ] {
        let fixture = Fixture::new(&["acme"]);
        fs::write(fixture.repo().join("AGENTS.md"), agents).unwrap();

        assert_ok(&fixture.init(&[]));

        assert_eq!(repo_file(&fixture, "AGENTS.md"), agents, "{agents:?}");
    }
}

#[test]
fn a_tilde_line_with_a_backtick_after_the_run_opens_a_fence() {
    let fixture = Fixture::new(&["acme"]);
    let agents = "# Widgets\n\n~~~js`x\n## loopherd\n~~~\n";
    fs::write(fixture.repo().join("AGENTS.md"), agents).unwrap();

    assert_ok(&fixture.init(&[]));

    let written = repo_file(&fixture, "AGENTS.md");
    assert!(
        written.starts_with(agents) && written.contains("~~~\n\n## loopherd\n"),
        "{written}"
    );
}

#[cfg(unix)]
#[test]
fn a_relative_config_dir_in_a_cwd_init_cant_write_is_refused_before_any_change() {
    let fixture = Fixture::new(&["acme"]);
    let agents_dir = fixture.repo().join("docs/agents");
    fs::create_dir_all(&agents_dir).unwrap();
    fs::write(
        agents_dir.join("issue-tracker.md"),
        "# Issue tracker: GitHub\n",
    )
    .unwrap();
    fs::write(fixture.repo().join("AGENTS.md"), "# W\n\n## loopherd\n").unwrap();
    fs::set_permissions(fixture.repo(), fs::Permissions::from_mode(0o555)).unwrap();

    let out = fixture.run(
        fakes::sh()
            .args([
                "-c",
                r#"LOOPHERD_CONFIG_DIR=cfg exec "$@""#,
                "sh",
                env!("CARGO_BIN_EXE_loopherd"),
                "init",
            ])
            .args(Fixture::CHECKS),
    );

    fs::set_permissions(fixture.repo(), fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stdout));
    assert!(
        text(&out.stderr).contains("write cfg/herds/widgets.toml"),
        "{}",
        text(&out.stderr)
    );
    assert!(!fixture.gh_calls().contains("label create"));
    assert!(!agents_dir.join("loopherd.md").exists());
}

/// Issue files in mattpocock-skills' local-markdown layout, as `(path, text)`.
const LOCAL_ISSUES: &[(&str, &str)] = &[
    (
        ".scratch/auth/spec.md",
        "# Auth\n\nStatus: ready-for-agent\n",
    ),
    (
        ".scratch/auth/issues/01-login-form.md",
        "# 01: Login form\n\nStatus: ready-for-agent\n",
    ),
    (
        ".scratch/auth/issues/02-logout.md",
        "# 02: Logout\n\n**Blocked by:** 01\n\n**Status:** ready-for-agent\n",
    ),
    (
        ".scratch/auth/issues/03-session-expiry.md",
        "# 03: Session expiry\n\nStatus: needs-info\n",
    ),
    (
        ".scratch/auth/issues/04-reset-password.md",
        "# 04: Reset password\n\nStatus: resolved\n\n## Comments\n\nStatus: ready-for-agent\n",
    ),
    (
        ".scratch/auth/issues/05-remember-me.md",
        "# 05: Remember me\n\nBlocked by: 04\nStatus: ready-for-agent\n",
    ),
    (
        ".scratch/auth/issues/06-oauth.md",
        "# 06: OAuth\n\nStatus: ready-for-agent, blocked\n",
    ),
    (
        ".scratch/auth/issues/07-two-factor.md",
        "# 07: Two factor\n\n**Blocked by:** None (can start immediately)\n\n\
         **Status:** Ready-for-agent, bug, skill:diagnosing-bugs\n",
    ),
    (
        ".scratch/auth/issues/08-pick-a-provider.md",
        "# 08: Pick a provider\n\nStatus: ready-for-agent ready-for-human\n",
    ),
    (
        ".scratch/auth/issues/09-audit-log.md",
        "# 09: Audit log\n\nBlocked by: the login form\nStatus: ready-for-agent\n",
    ),
    (
        ".scratch/billing/issues/01-invoices.md",
        "# 01: Invoices\n\nStatus: ready-for-agent, documentation\n",
    ),
];

impl Fixture {
    /// Commits `issues` and pushes them as `main` of a bare repo that stands
    /// in for origin, returning the env that sends origin's URL there.
    fn push_local_issues(&self, issues: &[(&str, &str)]) -> Vec<(String, String)> {
        let origin = self.root.path().join("origin.git");
        git(
            self.root.path(),
            &["init", "-q", "--bare", origin.to_str().unwrap()],
        );
        for (path, text) in issues {
            let path = self.repo().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        git(&self.repo(), &["add", ".scratch"]);
        git(
            &self.repo(),
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "-m",
                "issues",
            ],
        );
        git(
            &self.repo(),
            &["push", "-q", origin.to_str().unwrap(), "HEAD:main"],
        );
        vec![
            ("GIT_CONFIG_COUNT".into(), "1".into()),
            (
                "GIT_CONFIG_KEY_0".into(),
                format!("url.{}.insteadOf", origin.display()),
            ),
            (
                "GIT_CONFIG_VALUE_0".into(),
                "git@github.com:acme/widgets.git".into(),
            ),
        ]
    }

    fn loopherd_with(&self, env: &[(String, String)], args: &[&str]) -> Output {
        self.run(
            Command::new(env!("CARGO_BIN_EXE_loopherd"))
                .args(args)
                .envs(env.iter().map(|(k, v)| (k, v))),
        )
    }

    fn herd_get_int(&self, key: &str) -> i64 {
        let out = self.loopherd(&["herd", "get", "widgets", key]);
        assert_ok(&out);
        text(&out.stdout).trim().parse().unwrap()
    }

    fn herd_get(&self, key: &str) -> String {
        let out = self.loopherd(&["herd", "get", "widgets", key]);
        assert_ok(&out);
        toml::from_str::<toml::Table>(&format!("v = {}", text(&out.stdout))).unwrap()["v"]
            .as_str()
            .unwrap()
            .into()
    }
}

#[test]
fn a_local_tracker_herd_feeds_the_ready_unblocked_issues_pushed_to_the_default_branch() {
    let fixture = Fixture::new(&["acme"]);
    let env = fixture.push_local_issues(LOCAL_ISSUES);
    let draft = fixture.repo().join(".scratch/billing/issues/02-draft.md");
    fs::write(draft, "# 02: Draft\n\nStatus: ready-for-agent\n").unwrap();

    assert_ok(&fixture.init(&["--tracker", "local", "--max", "4"]));

    assert_ok(&fixture.loopherd(&["herds"]));
    let feed = fixture.loopherd_with(&env, &["feed", "widgets", "--dry-run"]);
    assert_ok(&feed);
    assert_eq!(
        text(&feed.stdout),
        "source: skipped .scratch/auth/issues/09-audit-log.md: its Blocked by item \
         \"the login form\" names no issue number\n\
         would add wid-auth-01 (template issue)\n\
         would add wid-auth-05 (template issue)\n\
         would add wid-auth-07 (template issue)\n\
         would add wid-billing-01 (template issue)\n\
         widgets: 0 would retire, 4 would add, 0 skipped, 0 errors\n"
    );
}

#[test]
fn the_local_queue_names_each_issues_id_type_skill_slug_and_path() {
    let fixture = Fixture::new(&["acme"]);
    let env = fixture.push_local_issues(LOCAL_ISSUES);
    assert_ok(&fixture.init(&["--tracker", "local"]));

    let tasks = fixture.run(
        fakes::snippet_sh()
            .args(["-c", &fixture.herd_get("queue.source")])
            .envs(env.iter().map(|(k, v)| (k, v))),
    );

    assert_ok(&tasks);
    assert_eq!(
        text(&tasks.stdout),
        "auth-01 feat tdd login-form .scratch/auth/issues/01-login-form.md\n\
         auth-05 feat tdd remember-me .scratch/auth/issues/05-remember-me.md\n\
         auth-07 fix diagnosing-bugs two-factor .scratch/auth/issues/07-two-factor.md\n\
         billing-01 docs tdd invoices .scratch/billing/issues/01-invoices.md\n"
    );
    assert_eq!(fixture.herd_get("template.issue.name"), "wid-{id}");
    assert_eq!(
        fixture.herd_get("template.issue.branch"),
        "{type}/{id}-{slug}"
    );
}

#[test]
fn a_long_feature_name_is_cut_and_hashed_so_the_member_name_fits() {
    let fixture = Fixture::new(&["acme"]);
    let env = fixture.push_local_issues(&[(
        ".scratch/a-very-long-feature-name-indeed/issues/03-first.md",
        "Status: ready-for-agent\n",
    )]);
    assert_ok(&fixture.init(&["--tracker", "local", "--member-prefix", "widgets"]));

    let feed = fixture.loopherd_with(&env, &["feed", "widgets", "--dry-run"]);

    assert_ok(&feed);
    let name = "widgets-a-very-long-featu_ha2-03";
    assert_eq!(name.len(), 32);
    assert!(
        text(&feed.stdout).starts_with(&format!("would add {name} (template issue)\n")),
        "{}",
        text(&feed.stdout)
    );
}

#[test]
fn two_cut_features_whose_names_hash_alike_still_get_different_ids() {
    let fixture = Fixture::new(&["acme"]);

    let tasks = fixture.local_tasks(&[
        (
            ".scratch/a-very-long-feature-name-000/issues/01-first.md",
            "Status: ready-for-agent\n",
        ),
        (
            ".scratch/a-very-long-feature-name-aqo/issues/01-second.md",
            "Status: ready-for-agent\n",
        ),
    ]);

    let ids: Vec<&str> = tasks
        .lines()
        .map(|l| l.split(' ').next().unwrap())
        .collect();
    assert_eq!(ids.len(), 2, "{tasks}");
    assert_eq!(ids[0], "a-very-long-featu_eno-01", "{tasks}");
    assert!(
        ids[1].starts_with("a-very-long-featu_") && ids[1] != ids[0],
        "{tasks}"
    );
}

#[test]
fn the_local_done_check_passes_once_the_default_branch_marks_the_issue_resolved() {
    let fixture = Fixture::new(&["acme"]);
    let env = fixture.push_local_issues(LOCAL_ISSUES);
    assert_ok(&fixture.init(&["--tracker", "local"]));
    let done = fixture.herd_get("template.issue.done");

    let check = |path: &str| {
        fixture
            .run(
                fakes::snippet_sh()
                    .args([
                        "-c",
                        &done
                            .replace("{path}", path)
                            .replace("{{", "{")
                            .replace("}}", "}"),
                    ])
                    .envs(env.iter().map(|(k, v)| (k, v))),
            )
            .status
            .code()
    };

    assert_eq!(check(".scratch/auth/issues/04-reset-password.md"), Some(0));
    assert_eq!(check(".scratch/auth/issues/01-login-form.md"), Some(1));
    assert_eq!(check(".scratch/auth/issues/03-session-expiry.md"), Some(1));
}

#[test]
fn a_local_tracker_with_a_github_origin_keeps_the_pr_merged_check_and_creates_no_labels() {
    let fixture = Fixture::new(&["acme"]);

    let out = fixture.init(&["--tracker", "local"]);

    assert_ok(&out);
    assert_eq!(
        fixture.herd_get("template.issue.merged"),
        "GH_TOKEN=$(gh auth token --user {gh_account}) gh pr list --repo acme/widgets --head {branch} \
         --state merged --json number --jq '.[].number' | grep ."
    );
    assert!(
        !fixture.gh_calls().contains("label"),
        "{}",
        fixture.gh_calls()
    );
    assert!(
        !text(&out.stdout).contains("placeholder") && !text(&out.stdout).contains("Fill [queue]"),
        "{}",
        text(&out.stdout)
    );
}

#[test]
fn the_local_worker_prompt_claims_and_resolves_by_editing_the_issue_file() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--tracker", "local"]));

    let prompt = fixture.herd_get("template.issue.prompt");

    for expected in [
        "{path}",
        "`Status:` line to `claimed`",
        "claimed by {name}",
        "## Comments",
        "`Status:` line to `resolved`",
        "`Status:` line to `needs-info`",
        "the {skill} skill",
        "cargo test",
        "GH_TOKEN=$(gh auth token --user {gh_account}) gh pr create --repo acme/widgets --base main",
        "loopherd report --kind done",
    ] {
        assert!(
            prompt.contains(expected),
            "missing {expected:?} in\n{prompt}"
        );
    }
    for unexpected in ["gh issue", "Closes #"] {
        assert!(!prompt.contains(unexpected), "{unexpected:?} in\n{prompt}");
    }
    let doc = repo_file(&fixture, "docs/agents/loopherd.md");
    assert!(
        doc.contains("`Status:`") && !doc.contains("Closes #"),
        "{doc}"
    );
    let lead = fs::read_to_string(fixture.herds().join("widgets-lead.md")).unwrap();
    assert!(
        lead.contains(".scratch/") && !lead.contains("Closes #"),
        "{lead}"
    );
}

#[test]
fn an_existing_local_markdown_tracker_doc_gets_the_local_snippets() {
    let fixture = Fixture::new(&["acme"]);
    let env = fixture.push_local_issues(LOCAL_ISSUES);
    fs::create_dir_all(fixture.repo().join("docs/agents")).unwrap();
    fs::write(
        fixture.repo().join("docs/agents/issue-tracker.md"),
        "# Issue Tracker: local markdown\n\nOur words.\n",
    )
    .unwrap();

    assert_ok(&fixture.init(&["--max", "4"]));

    let feed = fixture.loopherd_with(&env, &["feed", "widgets", "--dry-run"]);
    assert_ok(&feed);
    assert!(
        text(&feed.stdout).contains("4 would add"),
        "{}",
        text(&feed.stdout)
    );
}

impl Fixture {
    /// Swaps the fake gh for one that fails on any call, logging it.
    fn fail_gh(&self) {
        executable(
            &self.gh_dir().join("gh"),
            "#!/bin/sh\necho \"$*\" >> \"$(dirname \"$0\")/calls\"\nexit 1\n",
        );
    }

    /// Pushes `issues` to a bare repo and makes it origin, with origin/HEAD at main.
    fn push_local_issues_to_plain_origin(&self, issues: &[(&str, &str)]) {
        self.push_local_issues(issues);
        let origin = self.root.path().join("origin.git");
        git(
            &self.repo(),
            &["remote", "set-url", "origin", origin.to_str().unwrap()],
        );
        git(&origin, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        git(&self.repo(), &["fetch", "-q", "origin"]);
        git(&self.repo(), &["remote", "set-head", "origin", "main"]);
    }
}

#[test]
fn a_local_tracker_without_github_makes_no_gh_call_and_feeds_from_origin() {
    let fixture = Fixture::new(&["acme"]);
    fixture.push_local_issues_to_plain_origin(LOCAL_ISSUES);
    fixture.fail_gh();

    let out = fixture.init(&["--tracker", "local", "--max", "4"]);

    assert_ok(&out);
    assert_eq!(fixture.gh_calls(), "");
    assert!(
        text(&out.stderr).contains("warning: without GitHub the herd has no merged check"),
        "{}",
        text(&out.stderr)
    );
    assert!(
        !herd_toml(&fixture)["template"]["issue"]
            .as_table()
            .unwrap()
            .contains_key("merged")
    );
    let feed = fixture.loopherd(&["feed", "widgets", "--dry-run"]);
    assert_ok(&feed);
    assert!(
        text(&feed.stdout).contains("4 would add"),
        "{}",
        text(&feed.stdout)
    );
    assert_eq!(fixture.gh_calls(), "");
}

#[test]
fn a_local_tracker_without_github_hands_in_a_pushed_branch_and_never_mentions_gh() {
    let fixture = Fixture::new(&["acme"]);
    fixture.push_local_issues_to_plain_origin(LOCAL_ISSUES);
    fixture.fail_gh();

    assert_ok(&fixture.init(&["--tracker", "local"]));

    let prompt = fixture.herd_get("template.issue.prompt");
    assert!(prompt.contains("`git push -u origin HEAD`"), "{prompt}");
    assert!(
        prompt.contains("the human merges the branch into main"),
        "{prompt}"
    );
    assert!(
        prompt.contains("\"<branch and one-line summary>\""),
        "{prompt}"
    );
    let lead = fs::read_to_string(fixture.herds().join("widgets-lead.md")).unwrap();
    let doc = repo_file(&fixture, "docs/agents/loopherd.md");
    for (what, text) in [("prompt", &prompt), ("lead", &lead), ("doc", &doc)] {
        for unexpected in [" gh ", "`gh ", "GH_TOKEN", "acme", "PR"] {
            assert!(
                !text.contains(unexpected),
                "{unexpected:?} in the {what}:\n{text}"
            );
        }
    }
    assert!(doc.contains("open no pull request"), "{doc}");
    assert!(!lead.contains("On `<member> merged`"), "{lead}");
    assert!(
        lead.contains("No `<member> merged` line comes, as the herd\n   has no merged check"),
        "{lead}"
    );
}

impl Fixture {
    /// Commits `issues` and sets origin/main to them under a GitHub origin,
    /// returning env under which origin can't be reached, so init falls back
    /// to the local origin/HEAD.
    fn commit_local_issues_under_github_origin(
        &self,
        issues: &[(&str, &str)],
    ) -> Vec<(String, String)> {
        self.push_local_issues(issues);
        git(
            &self.repo(),
            &["update-ref", "refs/remotes/origin/main", "HEAD"],
        );
        git(
            &self.repo(),
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
        );
        vec![("GIT_SSH_COMMAND".into(), "false".into())]
    }

    /// Asserts init made no gh call, warned that `shown` has no merged
    /// check, and wrote a herd with no merged check and no PR hand-in.
    fn assert_herd_without_github(&self, out: &Output, shown: &[u8], warning: &str) {
        assert_ok(out);
        assert_eq!(self.gh_calls(), "");
        assert!(text(shown).contains(warning), "{}", text(shown));
        assert!(
            !herd_toml(self)["template"]["issue"]
                .as_table()
                .unwrap()
                .contains_key("merged")
        );
        let prompt = self.herd_get("template.issue.prompt");
        assert!(prompt.contains("`git push -u origin HEAD`"), "{prompt}");
        assert!(!prompt.contains("GH_TOKEN"), "{prompt}");
    }
}

#[test]
fn no_github_gives_a_github_origin_a_local_herd_without_gh() {
    let fixture = Fixture::new(&["acme"]);
    let env = fixture.commit_local_issues_under_github_origin(LOCAL_ISSUES);
    fixture.fail_gh();

    let mut args = vec!["init", "--tracker", "local", "--no-github"];
    args.extend(Fixture::CHECKS);
    let out = fixture.loopherd_with(&env, &args);

    fixture.assert_herd_without_github(
        &out,
        &out.stderr,
        "warning: without GitHub the herd has no merged check",
    );
    assert!(
        !text(&out.stderr).contains("--repo"),
        "{}",
        text(&out.stderr)
    );
}

#[test]
fn diff_reads_no_github_back_from_a_herd_init_wrote_without_it() {
    let fixture = Fixture::new(&["acme"]);
    let env = fixture.commit_local_issues_under_github_origin(LOCAL_ISSUES);
    fixture.fail_gh();
    let mut args = vec!["init", "--tracker", "local", "--no-github"];
    args.extend(Fixture::CHECKS);
    assert_ok(&fixture.loopherd_with(&env, &args));

    let out = fixture.loopherd_with(&env, &["init", "--diff"]);

    assert_ok(&out);
    assert_eq!(text(&out.stdout), "");
    assert_eq!(fixture.gh_calls(), "");
}

#[cfg(unix)]
#[test]
fn on_a_terminal_a_gh_account_keeps_a_github_origins_local_herd_on_github() {
    let fixture = Fixture::new(&["acme"]);

    let out = fixture.on_terminal(
        &[
            "--check",
            "cargo test",
            "--tracker",
            "local",
            "--gh-account",
            "acme",
        ],
        "\n\n\n\n\n\n\n\n\n\n\n\n\n",
    );

    assert_ok(&out);
    assert!(
        fixture
            .herd_get("template.issue.merged")
            .contains("--repo acme/widgets")
    );
}

#[cfg(unix)]
#[test]
fn on_a_terminal_a_github_origins_local_herd_takes_enter_for_no_github() {
    let fixture = Fixture::new(&["acme"]);
    let env = fixture.commit_local_issues_under_github_origin(LOCAL_ISSUES);
    fixture.fail_gh();
    let envs: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();

    let out = fixture.on_terminal_with(
        &envs,
        &["--check", "cargo test", "--tracker", "local"],
        "\n\n\n\n\n\n\n\n\n\n\n\n\n",
    );

    assert!(
        text(&out.stdout)
            .contains("GitHub repo (owner/name, origin is acme/widgets); Enter for none:"),
        "{}",
        text(&out.stdout)
    );
    fixture.assert_herd_without_github(&out, &out.stdout, "Without GitHub it has no merged check");
}

#[test]
fn no_github_refuses_another_tracker_a_repo_and_an_account() {
    let fixture = Fixture::new(&["acme"]);

    for (args, refusal) in [
        (
            &["--tracker", "github", "--no-github"][..],
            "--no-github goes with --tracker local",
        ),
        (
            &["--no-github"][..],
            "--no-github goes with --tracker local",
        ),
        (
            &[
                "--tracker",
                "local",
                "--no-github",
                "--repo",
                "acme/widgets",
            ][..],
            "cannot be used with",
        ),
        (
            &["--tracker", "local", "--no-github", "--gh-account", "acme"][..],
            "cannot be used with",
        ),
    ] {
        let out = fixture.init(args);
        assert!(!out.status.success(), "{args:?}");
        assert!(text(&out.stderr).contains(refusal), "{}", text(&out.stderr));
    }
    assert_eq!(fixture.gh_calls(), "");

    fs::create_dir_all(fixture.repo().join("docs/agents")).unwrap();
    fs::write(
        fixture.repo().join("docs/agents/issue-tracker.md"),
        "# Issue tracker: GitHub\n",
    )
    .unwrap();
    let out = fixture.init(&["--no-github"]);
    assert!(
        text(&out.stderr).contains(
            "--no-github needs a local tracker, and docs/agents/issue-tracker.md names another"
        ),
        "{}",
        text(&out.stderr)
    );
}

#[test]
fn a_local_tracker_without_github_takes_origins_default_branch_not_the_checked_out_one() {
    let fixture = Fixture::new(&["acme"]);
    fixture.push_local_issues(LOCAL_ISSUES);
    let origin = fixture.root.path().join("origin.git");
    git(
        &fixture.repo(),
        &["remote", "set-url", "origin", origin.to_str().unwrap()],
    );
    git(&origin, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    git(&fixture.repo(), &["checkout", "-q", "-b", "feat/x"]);
    git(&fixture.repo(), &["push", "-q", "origin", "HEAD"]);
    git(&fixture.repo(), &["fetch", "-q", "origin"]);
    fixture.fail_gh();

    assert_ok(&fixture.init(&["--tracker", "local"]));

    let source = fixture.herd_get("queue.source");
    assert!(source.contains("git fetch -q origin main"), "{source}");
    assert!(!source.contains("feat/x"), "{source}");
}

#[test]
fn a_local_tracker_without_an_origin_remote_is_refused_before_any_change() {
    let fixture = Fixture::new(&["acme"]);
    fixture.push_local_issues(LOCAL_ISSUES);
    git(&fixture.repo(), &["remote", "remove", "origin"]);
    fixture.fail_gh();

    assert_refused(
        &fixture,
        &fixture.init(&["--tracker", "local"]),
        &format!(
            "loopherd init: {} has no origin remote; a herd's members branch from origin \
             and push to it, so add one\n",
            fixture.shown_repo().display()
        ),
    );
    assert_eq!(fixture.gh_calls(), "");
}

#[test]
fn gh_account_without_a_github_repo_is_refused_before_any_change() {
    let fixture = Fixture::new(&["acme"]);
    fixture.push_local_issues_to_plain_origin(LOCAL_ISSUES);
    fixture.fail_gh();

    assert_refused(
        &fixture,
        &fixture.init(&["--tracker", "local", "--gh-account", "acme"]),
        "loopherd init: --gh-account needs a GitHub repo; pass --repo <owner>/<name> or drop it\n",
    );
    assert_eq!(fixture.gh_calls(), "");
}

#[test]
fn a_local_tracker_without_github_still_takes_repo() {
    let fixture = Fixture::new(&["acme"]);
    fixture.push_local_issues_to_plain_origin(LOCAL_ISSUES);

    assert_ok(&fixture.init(&["--tracker", "local", "--repo", "acme/widgets"]));

    assert!(
        fixture
            .herd_get("template.issue.prompt")
            .contains("gh pr create --repo acme/widgets --base main"),
    );
}

#[cfg(unix)]
#[test]
fn on_a_terminal_a_local_tracker_without_github_takes_enter_as_none() {
    let fixture = Fixture::new(&["acme"]);
    fixture.push_local_issues_to_plain_origin(LOCAL_ISSUES);
    fixture.fail_gh();

    let out = fixture.init_on_terminal(&[], "local\n");

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert!(
        shown.contains("GitHub repo (owner/name); Enter for none: "),
        "{shown}"
    );
    assert!(shown.contains("Default branch (main): "), "{shown}");
    assert!(shown.contains("\n  branch  main\r\n"), "{shown}");
    assert!(
        !shown.contains("gh account") && !shown.contains("GitHub  "),
        "{shown}"
    );
    let note = "Without GitHub it has no merged check, so after_merge never runs for its \
                members.\r\nWrite this herd?";
    assert!(shown.contains(note), "{shown}");
    assert!(!shown.contains("warning: without GitHub"), "{shown}");
    assert_eq!(fixture.gh_calls(), "");
}

#[test]
fn a_default_branch_the_herds_shell_commands_cant_hold_is_refused() {
    for branch in ["a{b}", "it's"] {
        let fixture = Fixture::new(&["acme"]);
        fixture.gh_json(
            "repo.json",
            &format!(r#"{{"defaultBranchRef": {{"name": "{branch}"}}}}"#),
        );

        let out = fixture.init(&[]);

        assert_eq!(out.status.code(), Some(1), "{branch}");
        assert!(
            text(&out.stderr).contains("init takes a branch of letters, digits and - _ . / only"),
            "{}",
            text(&out.stderr)
        );
        assert!(!fixture.herds().join("widgets.toml").exists(), "{branch}");
    }
}

impl Fixture {
    /// The tasks the herd's queue source prints for `issues` pushed to origin.
    fn local_tasks(&self, issues: &[(&str, &str)]) -> String {
        let tasks = self.local_source(issues);
        assert_ok(&tasks);
        text(&tasks.stdout)
    }

    /// Runs the herd's queue source over `issues` pushed to origin, its
    /// members named `widgets-<id>`.
    fn local_source(&self, issues: &[(&str, &str)]) -> Output {
        let env = self.push_local_issues(issues);
        assert_ok(&self.init(&["--tracker", "local", "--member-prefix", "widgets"]));
        self.run(
            fakes::snippet_sh()
                .args(["-c", &self.herd_get("queue.source")])
                .envs(env.iter().map(|(k, v)| (k, v))),
        )
    }
}

#[test]
fn an_issue_without_a_final_newline_or_with_crlf_lines_still_reads() {
    let fixture = Fixture::new(&["acme"]);

    let tasks = fixture.local_tasks(&[
        (".scratch/f/issues/01-a.md", "Status: ready-for-agent"),
        (".scratch/f/issues/02-b.md", "Status: ready-for-agent\n"),
        (
            ".scratch/f/issues/03-c.md",
            "# 03\r\n\r\nStatus: ready-for-agent\r\n",
        ),
    ]);

    assert_eq!(
        tasks,
        "f-01 feat tdd a .scratch/f/issues/01-a.md\n\
         f-02 feat tdd b .scratch/f/issues/02-b.md\n\
         f-03 feat tdd c .scratch/f/issues/03-c.md\n"
    );
}

#[test]
fn the_local_done_check_says_not_done_for_a_missing_file_and_reads_crlf() {
    let fixture = Fixture::new(&["acme"]);
    let env = fixture.push_local_issues(&[(".scratch/f/issues/01-a.md", "Status: resolved\r\n")]);
    assert_ok(&fixture.init(&["--tracker", "local"]));
    let done = fixture.herd_get("template.issue.done");
    let check = |path: &str| {
        let script = done
            .replace("{path}", path)
            .replace("{{", "{")
            .replace("}}", "}");
        fixture
            .run(
                fakes::snippet_sh()
                    .args(["-c", &script])
                    .envs(env.iter().map(|(k, v)| (k, v))),
            )
            .status
            .code()
    };

    assert_eq!(check(".scratch/f/issues/01-a.md"), Some(0));
    assert_eq!(check(".scratch/f/issues/09-gone.md"), Some(1));
}

#[test]
fn blocked_by_blocks_on_every_number_it_names_and_on_a_list_below_it_unless_none() {
    let fixture = Fixture::new(&["acme"]);
    let blocked_by = |n: &str, line: &str| {
        (
            format!(".scratch/f/issues/{n}-x.md"),
            format!("{line}\nStatus: ready-for-agent\n"),
        )
    };
    let issues = [
        (
            ".scratch/f/issues/01-done.md".to_string(),
            "Status: resolved\n".to_string(),
        ),
        (
            ".scratch/f/issues/02-open.md".to_string(),
            "Status: needs-info\n".to_string(),
        ),
        blocked_by("03", "Blocked by: 01 and 02"),
        blocked_by("04", "Blocked by: 01 02"),
        blocked_by("05", "Blocked by: #01 / #02"),
        blocked_by("06", "**Blocked by:**\n\n- 01\n- 02\n"),
        blocked_by("07", "Blocked by: 01: Login form; #01"),
        blocked_by("08", "**Blocked by:**\n- 01\n"),
        blocked_by("09", "Blocked by:\n- None\n"),
    ];
    let issues: Vec<(&str, &str)> = issues
        .iter()
        .map(|(p, t)| (p.as_str(), t.as_str()))
        .collect();

    let tasks = fixture.local_tasks(&issues);

    assert_eq!(
        tasks,
        "f-07 feat tdd x .scratch/f/issues/07-x.md\n\
         f-08 feat tdd x .scratch/f/issues/08-x.md\n\
         f-09 feat tdd x .scratch/f/issues/09-x.md\n"
    );
}

#[test]
fn only_a_word_starting_with_a_number_names_a_blocker_and_a_missing_one_is_noted() {
    let fixture = Fixture::new(&["acme"]);
    let blocked_by = |n: &str, line: &str| {
        (
            format!(".scratch/f/issues/{n}-x.md"),
            format!("{line}\nStatus: ready-for-agent\n"),
        )
    };
    let issues = [
        (
            ".scratch/f/issues/01-step-2-of-3.md".to_string(),
            "Status: resolved\n".to_string(),
        ),
        blocked_by("04", "**Blocked by:** 01 (Node 20 upgrade)"),
        blocked_by("05", "Blocked by: .scratch/f/issues/01-step-2-of-3.md"),
        blocked_by("06", "Blocked by: 01: Upgrade to Node 20"),
        blocked_by("07", "Blocked by: 01, 20"),
    ];
    let issues: Vec<(&str, &str)> = issues
        .iter()
        .map(|(p, t)| (p.as_str(), t.as_str()))
        .collect();

    let out = fixture.local_source(&issues);

    assert_ok(&out);
    assert_eq!(
        text(&out.stdout),
        "f-04 feat tdd x .scratch/f/issues/04-x.md\n\
         f-05 feat tdd x .scratch/f/issues/05-x.md\n\
         f-06 feat tdd x .scratch/f/issues/06-x.md\n"
    );
    assert_eq!(
        text(&out.stderr),
        "skipped .scratch/f/issues/07-x.md: its Blocked by names 20, which is no issue \
         of its feature\n"
    );
}

#[test]
fn a_blocker_names_its_first_numbers_and_a_path_names_its_own_feature() {
    let fixture = Fixture::new(&["acme"]);
    let blocked_by = |n: &str, line: &str| {
        (
            format!(".scratch/f/issues/{n}-x.md"),
            format!("{line}\nStatus: ready-for-agent\n"),
        )
    };
    let issues = [
        (
            ".scratch/f/issues/01-a.md".to_string(),
            "Status: resolved\n".to_string(),
        ),
        (
            ".scratch/f/issues/02-b.md".to_string(),
            "Status: needs-info\n".to_string(),
        ),
        (
            ".scratch/g/issues/02-c.md".to_string(),
            "Status: resolved\n".to_string(),
        ),
        blocked_by("10", "Blocked by: 01 - Node 20 upgrade"),
        blocked_by("11", "Blocked by: #01 Node 20 upgrade"),
        blocked_by("12", "Blocked by: see 01"),
        blocked_by("13", "Blocked by: .scratch/g/issues/02-c.md"),
        blocked_by("14", "Blocked by: Node upgrade (#01)"),
        blocked_by("15", "Blocked by: .scratch/h/issues/01-d.md"),
    ];
    let issues: Vec<(&str, &str)> = issues
        .iter()
        .map(|(p, t)| (p.as_str(), t.as_str()))
        .collect();

    let out = fixture.local_source(&issues);

    assert_ok(&out);
    assert_eq!(
        text(&out.stdout),
        "f-10 feat tdd x .scratch/f/issues/10-x.md\n\
         f-11 feat tdd x .scratch/f/issues/11-x.md\n\
         f-12 feat tdd x .scratch/f/issues/12-x.md\n\
         f-13 feat tdd x .scratch/f/issues/13-x.md\n"
    );
    assert_eq!(
        text(&out.stderr),
        "skipped .scratch/f/issues/14-x.md: its Blocked by item \"node upgrade (#01)\" \
         names no issue number\n\
         skipped .scratch/f/issues/15-x.md: its Blocked by names \
         .scratch/h/issues/01-d.md, which is no issue\n"
    );
}

#[test]
fn each_blocker_path_names_its_own_feature_and_a_relative_one_names_the_issues() {
    let fixture = Fixture::new(&["acme"]);
    let ready = |line: &str| format!("Blocked by: {line}\nStatus: ready-for-agent\n");
    let issues = [
        (
            ".scratch/auth/issues/03-a.md",
            "Status: resolved\n".to_string(),
        ),
        (
            ".scratch/auth/issues/04-node.md",
            "Status: resolved\n".to_string(),
        ),
        (
            ".scratch/billing/issues/03-x.md",
            "Status: needs-info\n".to_string(),
        ),
        (
            ".scratch/auth/issues/10-x.md",
            ready(".scratch/auth/issues/04-node.md and .scratch/billing/issues/03-x.md"),
        ),
        (
            ".scratch/auth/issues/11-x.md",
            ready("../issues/04-node.md"),
        ),
        (".scratch/auth/issues/12-x.md", ready("./issues/04-node.md")),
        (
            ".scratch/auth/issues/13-x.md",
            ready("../../issues/04-node.md"),
        ),
        (
            ".scratch/auth/issues/14-x.md",
            ready(".scratch/auth/../issues/04-node.md"),
        ),
    ];
    let issues: Vec<(&str, &str)> = issues.iter().map(|(p, t)| (*p, t.as_str())).collect();

    let out = fixture.local_source(&issues);

    assert_ok(&out);
    assert_eq!(
        text(&out.stdout),
        "auth-11 feat tdd x .scratch/auth/issues/11-x.md\n\
         auth-12 feat tdd x .scratch/auth/issues/12-x.md\n"
    );
    assert_eq!(
        text(&out.stderr),
        "skipped .scratch/auth/issues/13-x.md: its Blocked by names \
         ../../issues/04-node.md, which is no issue\n\
         skipped .scratch/auth/issues/14-x.md: its Blocked by names \
         .scratch/auth/../issues/04-node.md, which is no issue\n"
    );
}

#[test]
fn an_issue_file_whose_path_the_queue_cant_read_is_noted_on_stderr() {
    let fixture = Fixture::new(&["acme"]);
    let ready = "Status: ready-for-agent\n";

    let out = fixture.local_source(&[
        (".scratch/auth/issues/01-login.md", ready),
        (".scratch/My Feature/issues/01-x.md", ready),
        (".scratch/auth/issues/02_logout.md", ready),
        (".scratch/auth/spec.md", ready),
    ]);

    assert_ok(&out);
    assert_eq!(
        text(&out.stdout),
        "auth-01 feat tdd login .scratch/auth/issues/01-login.md\n"
    );
    let rule = "an issue path is .scratch/<feature>/issues/<NN>-<slug>.md of letters, \
                digits and . _ -";
    assert_eq!(
        text(&out.stderr),
        format!(
            "skipped .scratch/My Feature/issues/01-x.md: {rule}\n\
             skipped .scratch/auth/issues/02_logout.md: {rule}\n"
        )
    );
}

#[test]
fn the_local_source_and_done_retry_a_fetch_that_lost_a_race() {
    let fixture = Fixture::new(&["acme"]);
    let env = fixture.push_local_issues(&[(".scratch/f/issues/01-a.md", "Status: resolved\n")]);
    assert_ok(&fixture.init(&["--tracker", "local"]));
    let real_git = String::from_utf8(
        fakes::sh()
            .args(["-c", "command -v git"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let lost = fixture.root.path().join("lost");
    let script = fixture.gh_dir().join("git");
    executable(
        &script,
        format!(
            "#!/bin/sh\nif [ \"$1\" = fetch ] && [ ! -e '{lost}' ]; then\n  : > '{lost}'\n  \
             echo \"error: cannot lock ref 'refs/remotes/origin/main'\" >&2\n  exit 1\nfi\n\
             exec '{real_git}' \"$@\"\n",
            lost = fakes::sh_path(&lost),
            real_git = real_git.trim(),
        ),
    );
    let run = |snippet: String| {
        let _ = fs::remove_file(&lost);
        fixture.run(
            fakes::snippet_sh()
                .args(["-c", &snippet])
                .envs(env.iter().map(|(k, v)| (k, v))),
        )
    };

    let source = run(fixture.herd_get("queue.source"));
    let done = run(fixture
        .herd_get("template.issue.done")
        .replace("{path}", ".scratch/f/issues/01-a.md"));

    assert_ok(&source);
    assert_eq!(text(&source.stderr), "");
    assert_eq!(done.status.code(), Some(0), "{}", text(&done.stderr));
    assert_eq!(text(&done.stderr), "");
    assert!(lost.exists());
}

#[test]
fn features_that_cut_or_reshape_to_the_same_id_get_distinct_ids() {
    let fixture = Fixture::new(&["acme"]);

    let tasks = fixture.local_tasks(&[
        (
            ".scratch/Auth_v2/issues/01-a.md",
            "Status: ready-for-agent\n",
        ),
        (
            ".scratch/auth-v2/issues/01-b.md",
            "Status: ready-for-agent\n",
        ),
        (
            ".scratch/user-settings-page-redesign/issues/01-c.md",
            "Status: ready-for-agent\n",
        ),
        (
            ".scratch/user-settings-page-reorder/issues/01-d.md",
            "Status: ready-for-agent\n",
        ),
    ]);

    let ids: Vec<&str> = tasks
        .lines()
        .map(|l| l.split(' ').next().unwrap())
        .collect();
    assert_eq!(ids.len(), 4, "{tasks}");
    assert!(ids.contains(&"auth-v2-01"), "{tasks}");
    let mut unique = ids.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), 4, "{tasks}");
    assert!(
        ids.iter().all(|id| "widgets-".len() + id.len() <= 32),
        "{tasks}"
    );
}

/// The herd's files and the repo's, so `--diff` can be shown to write nothing.
fn everything(fixture: &Fixture) -> Vec<(PathBuf, String)> {
    let mut out = fixture.config_listing();
    let mut dirs = vec![fixture.repo()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            match path.is_dir() {
                true if path.ends_with(".git") => {}
                true => dirs.push(path),
                false => out.push((path.clone(), fs::read_to_string(&path).unwrap())),
            }
        }
    }
    out.sort();
    out
}

#[test]
fn diff_right_after_init_prints_nothing_writes_nothing_and_exits_0() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[]));
    let before = everything(&fixture);
    fs::remove_file(fixture.gh_dir().join("calls")).unwrap();

    let out = fixture.init(&["--diff"]);

    assert_ok(&out);
    assert_eq!(text(&out.stdout), "");
    assert_eq!(everything(&fixture), before);
    assert!(
        !fixture.gh_calls().contains("label create"),
        "{}",
        fixture.gh_calls()
    );
}

#[test]
fn diff_shows_an_edited_herd_file_against_todays_built_in_and_exits_1() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[]));
    let herd_file = fixture.herds().join("widgets.toml");
    let edited = fs::read_to_string(&herd_file)
        .unwrap()
        .replace("args = [\"--permission-mode\", \"auto\"]\n", "args = []\n");
    fs::write(&herd_file, &edited).unwrap();
    let before = everything(&fixture);

    let out = fixture.init(&["--diff"]);

    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    let shown = herd_file.display();
    assert!(
        text(&out.stdout).starts_with(&format!("--- {shown}\n+++ {shown} (init now)\n@@ ")),
        "{}",
        text(&out.stdout)
    );
    assert!(
        text(&out.stdout).contains("\n-args = []\n+args = [\"--permission-mode\", \"auto\"]\n"),
        "{}",
        text(&out.stdout)
    );
    assert_eq!(text(&out.stdout).matches("\n--- ").count(), 0);
    assert_eq!(everything(&fixture), before);
}

#[test]
fn diff_shows_a_missing_lead_prompt_and_repo_doc_as_whole_new_files() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[]));
    let lead_file = fixture.herds().join("widgets-lead.md");
    let lead = fs::read_to_string(&lead_file).unwrap();
    fs::remove_file(&lead_file).unwrap();
    let loopherd_doc = fixture.shown_repo().join("docs/agents/loopherd.md");
    fs::remove_file(&loopherd_doc).unwrap();
    let before = everything(&fixture);

    let out = fixture.init(&["--diff"]);

    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    let added: String = lead.lines().map(|line| format!("+{line}\n")).collect();
    assert!(
        stdout.contains(&format!(
            "--- /dev/null\n+++ {} (init now)\n@@ -0,0 +1,{} @@\n{added}",
            lead_file.display(),
            lead.lines().count()
        )),
        "{stdout}"
    );
    assert!(
        stdout.contains(&format!(
            "--- /dev/null\n+++ {} (init now)\n",
            loopherd_doc.display()
        )),
        "{stdout}"
    );
    assert_eq!(everything(&fixture), before);
}

#[test]
fn diff_shows_a_missing_grill_prompt_as_a_whole_new_file() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[]));
    let grill_file = fixture.herds().join("widgets-grill.md");
    let grill = fs::read_to_string(&grill_file).unwrap();
    fs::remove_file(&grill_file).unwrap();

    let out = fixture.init(&["--diff"]);

    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    let added: String = grill.lines().map(|line| format!("+{line}\n")).collect();
    assert_eq!(
        text(&out.stdout),
        format!(
            "--- /dev/null\n+++ {} (init now)\n@@ -0,0 +1,{} @@\n{added}",
            grill_file.display(),
            grill.lines().count()
        )
    );
}

#[test]
fn diff_shows_drift_in_a_repo_doc_init_wrote() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[]));
    let tracker = fixture.shown_repo().join("docs/agents/issue-tracker.md");
    let mine = format!("{}Ours too.\n", fs::read_to_string(&tracker).unwrap());
    fs::write(&tracker, mine).unwrap();

    let out = fixture.init(&["--diff"]);

    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    assert!(
        stdout.starts_with(&format!(
            "--- {shown}\n+++ {shown} (init now)\n",
            shown = tracker.display()
        )),
        "{stdout}"
    );
    assert!(stdout.ends_with("-Ours too.\n"), "{stdout}");
}

#[test]
fn diff_shows_a_missing_herd_file_as_init_would_write_it_now() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[]));
    let herd_file = fixture.herds().join("widgets.toml");
    let herd = fs::read_to_string(&herd_file).unwrap();
    fs::remove_file(&herd_file).unwrap();

    let out = fixture.init(&["--diff"]);

    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    let added: String = herd.lines().map(|line| format!("+{line}\n")).collect();
    assert_eq!(
        text(&out.stdout),
        format!(
            "--- /dev/null\n+++ {} (init now)\n@@ -0,0 +1,{} @@\n{added}",
            herd_file.display(),
            herd.lines().count()
        )
    );
    assert!(!herd_file.exists());
}

#[test]
fn diff_infers_no_lead_from_a_herd_file_without_one() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--no-lead"]));

    let out = fixture.init(&["--diff"]);

    assert_ok(&out);
    assert_eq!(text(&out.stdout), "");
}

#[test]
fn diff_names_the_herd_running_the_repo_whatever_its_name() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--herd", "gadgets"]));

    let out = fixture.init(&["--diff"]);

    assert_ok(&out);
    assert_eq!(text(&out.stdout), "");
}

#[test]
fn diff_refuses_a_herd_name_that_points_at_another_repo() {
    let fixture = Fixture::new(&["acme"]);
    fs::create_dir_all(fixture.herds()).unwrap();
    fs::write(
        fixture.herds().join("widgets.toml"),
        "repo = \"/elsewhere/widgets\"\n",
    )
    .unwrap();

    let out = fixture.init(&["--diff"]);

    assert_eq!(out.status.code(), Some(2));
    assert_eq!(
        text(&out.stderr),
        "loopherd init: herd widgets already points at /elsewhere/widgets; \
         pass --herd <name> to name this repo's herd\n"
    );
    assert_eq!(text(&out.stdout), "");
}

#[cfg(unix)]
#[test]
fn diff_exits_2_when_it_cant_read_a_herd_file() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[]));
    let herd_file = fixture.herds().join("widgets.toml");
    fs::set_permissions(&herd_file, fs::Permissions::from_mode(0o000)).unwrap();

    let out = fixture.init(&["--diff"]);

    fs::set_permissions(&herd_file, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(out.status.code(), Some(2), "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).starts_with("loopherd init: can't tell which repo"),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(text(&out.stdout), "");
}

#[test]
fn diff_shows_the_loopherd_section_init_would_append_to_a_read_only_agents_md() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[]));
    let agents_md = fixture.repo().join("AGENTS.md");
    fs::write(&agents_md, "# Mine\n").unwrap();
    read_only(&agents_md);

    let out = fixture.init(&["--diff"]);

    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    let hunk = format!(
        "--- {shown}\n+++ {shown} (init now)\n@@ -1 +1,",
        shown = fixture.shown_repo().join("AGENTS.md").display()
    );
    let at = stdout.find(&hunk).unwrap_or_else(|| panic!("{stdout}"));
    let body = &stdout[at + hunk.len()..];
    let body = &body[body.find(" @@\n").unwrap() + 4..];
    assert!(body.starts_with(" # Mine\n+\n+## "), "{stdout}");
    assert!(!body.contains("\n-"), "{stdout}");
    assert_eq!(fs::read_to_string(&agents_md).unwrap(), "# Mine\n");
}

#[test]
fn diff_reads_max_context_limit_and_checks_back_from_the_herd_file() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[
        "--max",
        "5",
        "--context-limit",
        "50000",
        "--check",
        "echo {x}",
    ]));

    let out = fixture.loopherd(&["init", "--diff"]);

    assert_ok(&out);
    assert_eq!(text(&out.stdout), "");
}

#[test]
fn diff_shows_drift_in_loopherd_md_and_triage_labels_md() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[]));
    let docs = ["docs/agents/loopherd.md", "docs/agents/triage-labels.md"];
    for doc in docs {
        let path = fixture.repo().join(doc);
        let mine = format!("{}Ours.\n", fs::read_to_string(&path).unwrap());
        fs::write(&path, mine).unwrap();
    }

    let out = fixture.init(&["--diff"]);

    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    for doc in docs {
        let shown = fixture.shown_repo().join(doc).display().to_string();
        let header = format!("--- {shown}\n+++ {shown} (init now)\n");
        let at = stdout
            .find(&header)
            .unwrap_or_else(|| panic!("{doc}: {stdout}"));
        let rest = &stdout[at + header.len()..];
        let end = rest.find("\n--- ").map_or(rest.len(), |end| end + 1);
        assert!(rest[..end].ends_with("-Ours.\n"), "{doc}: {stdout}");
    }
}

#[test]
fn diff_exits_2_on_a_tracker_desc_without_tracker_other() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[]));

    let out = fixture.init(&["--diff", "--tracker-desc", "x"]);

    assert_eq!(out.status.code(), Some(2), "{}", text(&out.stderr));
    assert_eq!(
        text(&out.stderr),
        "loopherd init: --tracker-desc goes with --tracker other\n"
    );
    assert_eq!(text(&out.stdout), "");
}

const HOME: &str = if cfg!(windows) { "USERPROFILE" } else { "HOME" };

#[test]
fn diff_exits_2_without_home() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[]));

    let out = fixture.run(
        Command::new(env!("CARGO_BIN_EXE_loopherd"))
            .args(["init", "--diff"])
            .env_remove(HOME),
    );

    assert_eq!(out.status.code(), Some(2), "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains(&format!("{HOME} is not set")),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(text(&out.stdout), "");
}

#[test]
fn diff_keeps_the_recorded_checks_around_a_reworded_one() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--check", "make lint"]));
    let herd_file = fixture.herds().join("widgets.toml");
    let reworded = fs::read_to_string(&herd_file).unwrap().replace(
        "   - `cargo fmt --check`\n",
        "   - `cargo fmt --check` (strict)\n",
    );
    fs::write(&herd_file, reworded).unwrap();

    let out = fixture.loopherd(&["init", "--diff"]);

    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    let shown = herd_file.display();
    assert!(
        stdout.starts_with(&format!("--- {shown}\n+++ {shown} (init now)\n")),
        "{stdout}"
    );
    let changed: Vec<&str> = stdout
        .lines()
        .filter(|line| line.starts_with(['-', '+']) && !line.starts_with("--- "))
        .filter(|line| !line.starts_with("+++ "))
        .collect();
    assert_eq!(
        changed,
        [
            "-   - `cargo fmt --check` (strict)",
            "-- `cargo fmt --check`"
        ],
        "{stdout}"
    );
}

#[test]
fn diff_right_after_a_local_init_without_github_prints_nothing_and_makes_no_gh_call() {
    let fixture = Fixture::new(&["acme"]);
    fixture.push_local_issues_to_plain_origin(LOCAL_ISSUES);
    fixture.fail_gh();
    assert_ok(&fixture.init(&["--tracker", "local"]));
    let before = everything(&fixture);

    let out = fixture.init(&["--diff"]);

    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "");
    assert_eq!(text(&out.stderr), "");
    assert_eq!(everything(&fixture), before);
    assert_eq!(fixture.gh_calls(), "");
}

#[test]
fn diff_reads_back_the_repo_passed_to_init_over_an_origin_that_isnt_github() {
    for (tracker, guard) in [
        ("local", "hook"),
        ("github", "hook"),
        ("github", "credentials"),
    ] {
        let fixture = Fixture::new(&["acme"]);
        fixture.push_local_issues_to_plain_origin(LOCAL_ISSUES);
        let init = fixture.init(&[
            "--tracker",
            tracker,
            "--repo",
            "acme/widgets",
            "--merge-guard",
            guard,
        ]);
        assert_ok(&init);
        let before = everything(&fixture);

        let out = fixture.init(&["--diff"]);

        assert_eq!(
            out.status.code(),
            Some(0),
            "{tracker}: {}",
            text(&out.stderr)
        );
        assert_eq!(text(&out.stdout), "", "{tracker}");
        assert_eq!(everything(&fixture), before, "{tracker}");
    }
}

#[test]
fn diff_reads_back_the_repo_from_a_merged_that_starts_with_gh() {
    let fixture = Fixture::new(&["acme"]);
    fixture.push_local_issues_to_plain_origin(LOCAL_ISSUES);
    let init = fixture.init(&["--repo", "acme/widgets", "--merge-guard", "credentials"]);
    assert_ok(&init);
    let herd_file = fixture.herds().join("widgets.toml");
    let bare = fs::read_to_string(&herd_file).unwrap().replacen(
        "merged = \"GH_TOKEN=${{GH_TOKEN:-$(gh auth token --user {gh_account})}} gh pr list",
        "merged = \"gh pr list",
        1,
    );
    fs::write(&herd_file, &bare).unwrap();

    let out = fixture.init(&["--diff"]);

    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    assert!(
        stdout.contains("\n-merged = \"gh pr list --repo acme/widgets "),
        "{stdout}"
    );
    assert_eq!(stdout.matches("\n-").count(), 1, "{stdout}");
}

#[test]
fn diff_reads_no_repo_back_from_a_merged_that_isnt_the_gh_check() {
    let fixture = Fixture::new(&["acme"]);
    fixture.push_local_issues_to_plain_origin(LOCAL_ISSUES);
    fixture.fail_gh();
    assert_ok(&fixture.init(&["--tracker", "local"]));
    let herd_file = fixture.herds().join("widgets.toml");
    let merged = "merged = \"glab mr list --repo group/widgets --source-branch {branch} --merged | grep -q .\"";
    let tailored = fs::read_to_string(&herd_file)
        .unwrap()
        .replace("\nprompt = ", &format!("\n{merged}\nprompt = "));
    fs::write(&herd_file, tailored).unwrap();

    let out = fixture.init(&["--diff"]);

    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert!(
        text(&out.stdout).contains(&format!("-{merged}\n")),
        "{}",
        text(&out.stdout)
    );
    assert_eq!(fixture.gh_calls(), "");
}

#[test]
fn diff_shows_drift_in_each_file_a_local_init_wrote() {
    let fixture = Fixture::new(&["acme"]);
    fixture.push_local_issues_to_plain_origin(LOCAL_ISSUES);
    fixture.fail_gh();
    assert_ok(&fixture.init(&["--tracker", "local"]));
    let files = [
        fixture.herds().join("widgets.toml"),
        fixture.herds().join("widgets-lead.md"),
        fixture.shown_repo().join("docs/agents/issue-tracker.md"),
        fixture.shown_repo().join("docs/agents/loopherd.md"),
        fixture.shown_repo().join("docs/agents/triage-labels.md"),
    ];
    for path in &files {
        let mine = format!("{}# Ours.\n", fs::read_to_string(path).unwrap());
        fs::write(path, mine).unwrap();
    }

    let out = fixture.init(&["--diff"]);

    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    for path in &files {
        let shown = path.display();
        let header = format!("--- {shown}\n+++ {shown} (init now)\n");
        let at = stdout
            .find(&header)
            .unwrap_or_else(|| panic!("{shown}: {stdout}"));
        let rest = &stdout[at + header.len()..];
        let end = rest.find("\n--- ").map_or(rest.len(), |end| end + 1);
        assert!(rest[..end].ends_with("-# Ours.\n"), "{shown}: {stdout}");
    }
    assert_eq!(
        stdout.matches("\n--- ").count() + 1,
        files.len(),
        "{stdout}"
    );
    assert_eq!(fixture.gh_calls(), "");
}

impl Fixture {
    /// A commit on `main`, checked out, so the repo has a current branch.
    fn commit_on(&self, branch: &str) {
        git(&self.repo(), &["checkout", "-q", "-b", branch]);
        git(
            &self.repo(),
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "first",
            ],
        );
    }

    fn set_origin(&self, url: &str) {
        git(&self.repo(), &["remote", "set-url", "origin", url]);
    }
}

const OTHER: [&str; 4] = [
    "--tracker",
    "other",
    "--tracker-desc",
    "Issues live in Linear.",
];

#[test]
fn an_other_tracker_without_an_origin_makes_no_gh_call_and_takes_the_current_branch() {
    let fixture = Fixture::new(&["acme"]);
    git(&fixture.repo(), &["remote", "remove", "origin"]);
    fixture.commit_on("develop");
    fixture.fail_gh();

    let out = fixture.init(&OTHER);

    assert_ok(&out);
    assert_eq!(fixture.gh_calls(), "");
    assert!(
        fixture
            .herd_get("template.issue.prompt")
            .contains("merges it into develop"),
        "{}",
        fixture.herd_get("template.issue.prompt")
    );
}

#[test]
fn an_other_tracker_with_a_gitlab_origin_takes_origin_head_and_omits_merged_with_a_warning() {
    let fixture = Fixture::new(&["acme"]);
    fixture.commit_on("feat/x");
    fixture.set_origin("git@gitlab.com:acme/widgets.git");
    git(
        &fixture.repo(),
        &["update-ref", "refs/remotes/origin/trunk", "HEAD"],
    );
    git(
        &fixture.repo(),
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/trunk",
        ],
    );
    fixture.fail_gh();

    let out = fixture.init(&OTHER);

    assert_ok(&out);
    assert_eq!(fixture.gh_calls(), "");
    assert!(
        text(&out.stderr).contains("warning: without GitHub the herd has no merged check"),
        "{}",
        text(&out.stderr)
    );
    let issue = herd_toml(&fixture)["template"]["issue"].clone();
    assert!(!issue.as_table().unwrap().contains_key("merged"), "{issue}");
    let prompt = fixture.herd_get("template.issue.prompt");
    assert!(prompt.contains("merges it into trunk"), "{prompt}");
    assert!(!prompt.contains("feat/x"), "{prompt}");
}

#[test]
fn an_other_tracker_with_a_github_origin_keeps_the_github_merged_check() {
    let fixture = Fixture::new(&["acme"]);

    assert_ok(&fixture.init(&OTHER));

    assert!(
        fixture
            .herd_get("template.issue.merged")
            .contains("gh pr list --repo acme/widgets --head {branch} --state merged"),
    );
}

#[test]
fn an_other_tracker_names_no_github_issue_and_marks_what_to_fill() {
    for github in [true, false] {
        let fixture = Fixture::new(&["acme"]);
        if !github {
            git(&fixture.repo(), &["remote", "remove", "origin"]);
            fixture.commit_on("main");
            fixture.fail_gh();
        }

        let out = fixture.init(&OTHER);

        assert_ok(&out);
        let herd = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();
        let header: String = herd.lines().take_while(|l| l.starts_with('#')).collect();
        let issue = herd_toml(&fixture)["template"]["issue"].clone();
        let done_comment =
            &herd[herd.find("[template.issue]").unwrap()..herd.find("prompt =").unwrap()];
        let prompt = issue["prompt"].as_str().unwrap().to_string();
        let lead = fs::read_to_string(fixture.herds().join("widgets-lead.md")).unwrap();
        assert!(!issue.as_table().unwrap().contains_key("done"), "{issue}");
        for (what, text) in [
            ("header", &header),
            (
                "done",
                &done_comment.replace(
                    issue
                        .get("merged")
                        .and_then(|m| m.as_str())
                        .unwrap_or("\u{0}"),
                    "",
                ),
            ),
            ("prompt", &prompt),
            ("lead", &lead),
        ] {
            // A GitHub origin's prompts name the gh account for PR commands.
            let names_gh = github && (what == "prompt" || what == "lead");
            let unexpected: &[&str] = match names_gh {
                true => &["GitHub", "Closes #", "gh issue"],
                false => &["GitHub", "Closes #", " gh ", "`gh ", "GH_TOKEN", "acme"],
            };
            for unexpected in unexpected {
                assert!(
                    !text.contains(unexpected),
                    "{unexpected:?} in the {what} (github origin: {github}):\n{text}"
                );
            }
        }
        for (what, text) in [("done", done_comment), ("prompt", &prompt), ("lead", &lead)] {
            assert!(
                text.contains("Fill in from docs/agents/issue-tracker.md"),
                "no placeholder in the {what}:\n{text}"
            );
        }
        let herds = fixture.loopherd(&["herds"]);
        assert!(
            text(&herds.stdout).contains("source is empty"),
            "{}",
            text(&herds.stdout)
        );
        let stdout = text(&out.stdout);
        let next = &stdout[stdout.find("Next:").unwrap()..];
        let herd_file = fixture.herds().join("widgets.toml");
        let lead_file = fixture.herds().join("widgets-lead.md");
        for step in [
            format!(
                "  2. Fill in from docs/agents/issue-tracker.md, in {}: [queue] source, \
                 [queue] backlog, [template.issue] done, and each prompt step marked (fill in).",
                herd_file.display()
            ),
            format!(
                "  3. Fill in from docs/agents/issue-tracker.md, in {}: the line marked (fill in).",
                lead_file.display()
            ),
            format!(
                "  4. Fill in from docs/agents/issue-tracker.md, in {}: [template.grill] done, \
                 and in {} each line marked (fill in).",
                herd_file.display(),
                fixture.herds().join("widgets-grill.md").display()
            ),
            "  5. Fill in each section of docs/agents/loopherd.md marked (fill in), or adapt the \
                 doc to the same tracker if it was already there."
                .to_string(),
        ] {
            assert!(next.contains(&step), "{step:?} missing from:\n{next}");
        }
    }
}

#[test]
fn a_ready_for_agent_label_the_queue_reads_as_a_type_or_skill_is_refused_before_any_gh_call() {
    for (label, clash) in [
        ("bug", "the queue reads bug as the branch type fix"),
        (
            "Documentation",
            "the queue reads documentation as the branch type docs",
        ),
        (
            "skill:tdd",
            "the queue reads a skill: label as the worker's skill",
        ),
    ] {
        for tracker in [
            None,
            Some("# Issue tracker: Local Markdown\n"),
            Some("# Issue tracker: Linear\n"),
        ] {
            let fixture = Fixture::new(&["acme"]);
            write_docs(
                &fixture,
                tracker,
                &format!("| `ready-for-agent` | `{label}` | x |\n"),
            );

            let before = fs::read_dir(fixture.repo().join("docs/agents"))
                .unwrap()
                .count();
            assert_refused(
                &fixture,
                &fixture.init(&[]),
                &format!(
                    "loopherd init: docs/agents/triage-labels.md maps ready-for-agent to \
                     {label}, but {clash}; pick another label\n"
                ),
            );
            assert_eq!(fixture.gh_calls(), "");
            let after = fs::read_dir(fixture.repo().join("docs/agents"))
                .unwrap()
                .count();
            assert_eq!(before, after);
        }
    }
}

#[test]
fn diff_on_another_branch_reads_the_default_branch_back_when_origin_head_is_unset() {
    let fixture = Fixture::new(&["acme"]);
    git(&fixture.repo(), &["remote", "remove", "origin"]);
    fixture.commit_on("main");
    fixture.fail_gh();
    let out = fixture.init(&OTHER);
    assert_ok(&out);
    assert!(
        text(&out.stderr)
            .contains("origin/HEAD isn't set, so the default branch is the checked-out main"),
        "{}",
        text(&out.stderr)
    );
    git(&fixture.repo(), &["checkout", "-q", "-b", "feature"]);

    let out = fixture.init(&["--diff"]);

    assert_ok(&out);
    assert_eq!(text(&out.stdout), "");
    assert_eq!(fixture.gh_calls(), "");
}

#[test]
fn an_other_tracker_on_a_detached_head_without_origin_head_names_how_to_set_the_branch() {
    let fixture = Fixture::new(&["acme"]);
    git(&fixture.repo(), &["remote", "remove", "origin"]);
    fixture.commit_on("main");
    git(&fixture.repo(), &["checkout", "-q", "--detach"]);
    fixture.fail_gh();

    let out = fixture.init(&OTHER);

    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stdout));
    assert!(
        text(&out.stderr).contains(
            "origin/HEAD isn't set and HEAD is detached; check out the default branch \
             or run `git remote set-head origin <branch>`"
        ),
        "{}",
        text(&out.stderr)
    );
    assert!(!fixture.herds().exists());
}

#[test]
fn an_other_tracker_names_the_gh_account_for_pr_commands_only_with_a_github_origin() {
    for github in [true, false] {
        let fixture = Fixture::new(&["acme"]);
        if !github {
            git(&fixture.repo(), &["remote", "remove", "origin"]);
            fixture.commit_on("main");
            fixture.fail_gh();
        }

        assert_ok(&fixture.init(&OTHER));

        let prompt = fixture.herd_get("template.issue.prompt");
        let lead = fs::read_to_string(fixture.herds().join("widgets-lead.md")).unwrap();
        let note = "Run every gh command as {gh_account}, prefixed with\n\
                    `GH_TOKEN=$(gh auth token --user {gh_account})`";
        let fill_in = "Link it on task {number}, so the task closes when the PR merges. \
                       (fill in)\n6. Finish";
        for (what, text, expected) in [
            ("prompt", &prompt, note),
            (
                "prompt",
                &prompt,
                "`GH_TOKEN=$(gh auth token --user {gh_account}) git -c credential.helper= \
                 -c credential.helper='!gh auth git-credential' push -u origin HEAD`",
            ),
            (
                "prompt",
                &prompt,
                "`GH_TOKEN=$(gh auth token --user {gh_account}) gh pr create --repo acme/widgets \
                 --base main --head {branch} --assignee {gh_account}",
            ),
            (
                "prompt",
                &prompt,
                &format!("tracker's own commands.\n\n{note}"),
            ),
            ("prompt", &prompt, fill_in),
            (
                "prompt",
                &prompt,
                "5. Push the branch as {gh_account}:\n   `GH_TOKEN",
            ),
            ("lead", &lead, note),
            (
                "lead",
                &lead,
                "`! GH_TOKEN=$(gh auth token --user {gh_account}) gh pr merge <n> --repo acme/widgets",
            ),
        ] {
            assert_eq!(
                text.contains(expected),
                github,
                "{expected:?} in the {what} (github origin: {github}):\n{text}"
            );
        }
        assert!(
            prompt.contains("each line marked (fill in), with this\ntracker's own commands"),
            "{prompt}"
        );
        if !github {
            for (what, text) in [("prompt", &prompt), ("lead", &lead)] {
                for unexpected in [" gh ", "`gh ", "GH_TOKEN", "acme"] {
                    assert!(
                        !text.contains(unexpected),
                        "{unexpected:?} in the {what}:\n{text}"
                    );
                }
            }
        }
    }
}

#[test]
fn an_other_tracker_asks_for_a_pull_request_only_with_a_github_origin() {
    for github in [true, false] {
        let fixture = Fixture::new(&["acme"]);
        if !github {
            git(&fixture.repo(), &["remote", "remove", "origin"]);
            fixture.commit_on("main");
            fixture.fail_gh();
        }

        let out = fixture.init(&OTHER);

        assert_ok(&out);
        let prompt = fixture.herd_get("template.issue.prompt");
        let doc = fs::read_to_string(fixture.repo().join("docs/agents/loopherd.md")).unwrap();
        let (step, hand_in, report) = match github {
            true => (
                "open a pull request into main",
                "open a PR with `--base main`",
                "<PR link and one-line summary>",
            ),
            false => (
                "open no pull request",
                "open no pull request; the human merges it into main",
                "<branch and one-line summary>",
            ),
        };
        assert!(prompt.contains(step), "{prompt}");
        assert!(prompt.contains(report), "{prompt}");
        assert!(doc.contains(hand_in), "{doc}");
        assert!(
            doc.contains("Fill in from docs/agents/issue-tracker.md"),
            "{doc}"
        );
        for unexpected in ["GitHub", " gh ", "`gh ", "acme", "Closes #"] {
            assert!(!doc.contains(unexpected), "{unexpected:?} in:\n{doc}");
        }
        let add_origin = text(&out.stdout).contains("Add an origin remote");
        assert_eq!(add_origin, !github, "{}", text(&out.stdout));
    }
}

#[cfg(unix)]
#[test]
fn on_a_terminal_a_detached_head_without_origin_head_asks_for_the_default_branch() {
    let fixture = Fixture::new(&["acme"]);
    git(&fixture.repo(), &["remote", "remove", "origin"]);
    fixture.commit_on("main");
    git(&fixture.repo(), &["checkout", "-q", "--detach"]);
    fixture.fail_gh();
    let mut args = vec!["--check", "cargo test"];
    args.extend(OTHER);

    let out = fixture.on_terminal(&args, "\n\n\n\n\n\n\n\nmain\n\n\n\n\n");

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert!(
        shown.contains(
            "origin/HEAD isn't set and HEAD is detached; check out the default branch \
             or run `git remote set-head origin <branch>`\r\nDefault branch: "
        ),
        "{shown}"
    );
    let prompt = fixture.herd_get("template.issue.prompt");
    assert!(prompt.contains("merges it into main"), "{prompt}");
    assert_eq!(fixture.gh_calls(), "");
}

#[test]
fn an_other_tracker_behind_an_ssh_host_alias_warns_to_pass_repo_and_without_an_origin_does_not() {
    for origin in [Some("git@github-work:acme/widgets.git"), None] {
        let fixture = Fixture::new(&["acme"]);
        match origin {
            Some(url) => fixture.set_origin(url),
            None => git(&fixture.repo(), &["remote", "remove", "origin"]),
        }
        fixture.commit_on("main");
        fixture.fail_gh();

        let out = fixture.init(&OTHER);

        assert_ok(&out);
        let hint = "note: if origin is GitHub behind an ssh host alias, pass --repo \
                    <owner>/<name> to keep the merged check";
        assert_eq!(
            text(&out.stderr).contains(hint),
            origin.is_some(),
            "{}",
            text(&out.stderr)
        );
    }
}

/// Replaces the fake gh with one that logs its call and fails.
fn fail_every_gh_call(fixture: &Fixture) {
    executable(
        &fixture.gh_dir().join("gh"),
        "#!/bin/sh\necho \"$*\" >> \"$(dirname \"$0\")/calls\"\nexit 1\n",
    );
}

#[test]
fn a_triage_role_mapped_twice_is_refused_before_any_gh_call_or_write() {
    for (first, second, message) in [
        (
            "| `ready-for-agent` | `AFK` | x |",
            "| `ready-for-agent` | `go` | x |",
            "maps ready-for-agent twice, to AFK and go",
        ),
        (
            "| `needs-info` | `Q:Info` | x |",
            "| `needs-info` | `ask` | x |",
            "maps needs-info twice, to Q:Info and ask",
        ),
        (
            "| `ready-for-human` | `HFK` | x |",
            "| `ready-for-human` | `mine` | x |",
            "maps ready-for-human twice, to HFK and mine",
        ),
        (
            "| `ready-for-agent` | `AFK` | x |",
            "| `Ready-For-Agent` | `go` | x |",
            "maps ready-for-agent twice, to AFK and go",
        ),
        (
            "| `needs-info` | `Q:Info` | x |",
            "| `needs-info` | `Q:Info` | x |",
            "maps needs-info twice, to Q:Info and Q:Info",
        ),
    ] {
        let fixture = Fixture::new(&["acme"]);
        write_docs(&fixture, None, &format!("{first}\n{second}\n"));
        fail_every_gh_call(&fixture);

        let out = fixture.init(&[]);

        assert_eq!(out.status.code(), Some(1), "{first} {second}");
        assert!(text(&out.stderr).contains(message), "{}", text(&out.stderr));
        assert_eq!(fixture.gh_calls(), "");
        assert!(!fixture.herds().exists());
        assert!(!fixture.repo().join("docs/agents/issue-tracker.md").exists());
    }
}

#[test]
fn a_role_loopherd_doesnt_read_may_repeat() {
    let fixture = Fixture::new(&["acme"]);
    write_docs(
        &fixture,
        None,
        "| `needs-triage` | `triage` | x |\n\
         | `needs-triage` | `inbox` | x |\n\
         | `wontfix` | `no` | x |\n\
         | `wontfix` | `no` | x |\n",
    );

    assert_ok(&fixture.init(&[]));
}

#[test]
fn the_github_backlog_lists_open_issues_neither_ready_nor_blocked_keeping_those_on_the_human() {
    let fixture = Fixture::new(&["acme"]);
    fixture.gh_json(
        "issues.json",
        r#"[
  {"number": 12, "title": "Spec the widget API", "labels": []},
  {"number": 3, "title": "Ready already", "labels": [{"name": "Ready-For-Agent"}]},
  {"number": 4, "title": "Waits on 3", "labels": [{"name": "BLOCKED"}]},
  {"number": 5, "title": "Which colour?", "labels": [{"name": "needs-info"}]},
  {"number": 6, "title": "Pick a licence", "labels": [{"name": "ready-for-human"}, {"name": "bug"}]},
  {"number": 7, "title": "Asked mid-way", "labels": [{"name": "ready-for-agent"}, {"name": "Needs-Info"}]}
]"#,
    );
    assert_ok(&fixture.init(&[]));

    let backlog = fixture.run(
        fakes::snippet_sh()
            .args(["-c", &fixture.herd_get("queue.backlog")])
            .env("PATH", fakes::path_before([fixture.gh_dir()])),
    );

    assert_ok(&backlog);
    assert_eq!(
        text(&backlog.stdout),
        "5 Which colour?\n6 Pick a licence\n7 Asked mid-way\n12 Spec the widget API\n"
    );
    assert!(
        fixture
            .gh_calls()
            .contains("GH_TOKEN=tok-acme issue list --repo acme/widgets --state open --limit"),
        "{}",
        fixture.gh_calls()
    );
}

#[test]
fn the_local_backlog_lists_open_issue_files_neither_ready_nor_blocked_by_path_and_title() {
    let fixture = Fixture::new(&["acme"]);
    let mut issues = LOCAL_ISSUES.to_vec();
    issues.extend([
        (
            ".scratch/billing/issues/02-refunds.md",
            "# 02: Refunds\n\nStatus: blocked\n",
        ),
        (
            ".scratch/billing/issues/03-taxes.md",
            "No heading and no status yet.\n",
        ),
        (
            ".scratch/billing/issues/04-old.md",
            "# 04: Old\n\nStatus: closed\n",
        ),
        (
            ".scratch/billing/issues/05-credits.md",
            "# 05: Credits\n\nBlocked by: 01\nStatus: needs-triage\n",
        ),
        (
            ".scratch/billing/issues/06-coupons.md",
            "# 06: Coupons\n\nBlocked by: 04\nStatus: needs-triage\n",
        ),
    ]);
    let env = fixture.push_local_issues(&issues);
    assert_ok(&fixture.init(&["--tracker", "local"]));

    let backlog = fixture.run(
        fakes::snippet_sh()
            .args(["-c", &fixture.herd_get("queue.backlog")])
            .envs(env.iter().map(|(k, v)| (k, v))),
    );

    assert_ok(&backlog);
    assert_eq!(
        text(&backlog.stdout),
        ".scratch/auth/issues/03-session-expiry.md 03: Session expiry\n\
         .scratch/auth/issues/08-pick-a-provider.md 08: Pick a provider\n\
         .scratch/billing/issues/03-taxes.md 03-taxes\n\
         .scratch/billing/issues/06-coupons.md 06: Coupons\n"
    );
}

#[test]
fn another_trackers_backlog_is_left_to_fill_in_and_named_in_the_steps() {
    let fixture = Fixture::new(&["acme"]);
    fs::create_dir_all(fixture.repo().join("docs/agents")).unwrap();
    fs::write(
        fixture.repo().join("docs/agents/issue-tracker.md"),
        "# Issue tracker: Jira\n",
    )
    .unwrap();

    let out = fixture.init(&[]);

    assert_ok(&out);
    assert_eq!(fixture.herd_get("queue.backlog"), "(fill in)");
    assert!(
        text(&out.stdout).contains("[queue] source, [queue] backlog, [template.issue] done"),
        "{}",
        text(&out.stdout)
    );
}

#[test]
fn a_lead_with_merge_off_is_guarded_by_hook_unless_init_is_told_credentials() {
    let hook = Fixture::new(&["acme"]);
    assert_ok(&hook.init(&[]));
    assert_eq!(
        herd_toml(&hook)["lead"]["merge_guard"].as_str(),
        Some("hook")
    );
    assert!(herd_toml(&hook).get("worker").is_none());

    let credentials = Fixture::new(&["acme"]);
    let out = credentials.init(&["--merge-guard", "credentials"]);

    assert_ok(&out);
    assert_eq!(
        herd_toml(&credentials)["lead"]["merge_guard"].as_str(),
        Some("credentials")
    );
    assert_eq!(
        herd_toml(&credentials)["worker"]["sandbox"].as_str(),
        Some("require")
    );
    let stdout = text(&out.stdout);
    let setup = stdout.find("loopherd merge-guard widgets").expect(&stdout);
    let lead = stdout.find("loopherd lead widgets").expect(&stdout);
    assert!(setup < lead, "{stdout}");
}

#[test]
fn a_credentials_herd_runs_gh_on_the_leads_own_token_where_a_hook_herd_names_the_account() {
    let hook = Fixture::new(&["acme"]);
    assert_ok(&hook.init(&[]));
    let credentials = Fixture::new(&["acme"]);
    assert_ok(&credentials.init(&["--merge-guard", "credentials"]));

    for (fixture, login) in [
        (&hook, "GH_TOKEN=$(gh auth token --user @) gh "),
        (
            &credentials,
            "GH_TOKEN=${GH_TOKEN:-$(gh auth token --user @)} gh ",
        ),
    ] {
        let gh = login.replace('@', "acme");
        let check_gh = login.replace('@', "{gh_account}");
        let herds = fixture.loopherd(&["herds"]);
        assert!(
            !text(&herds.stdout).contains("invalid"),
            "{}",
            text(&herds.stdout)
        );
        let herd = herd_toml(fixture);
        for check in [
            &herd["template"]["issue"]["merged"],
            &herd["template"]["issue"]["done"],
        ] {
            // A check is a template, where {{ and }} stand for braces.
            let check = check
                .as_str()
                .unwrap()
                .replace("{{", "{")
                .replace("}}", "}");
            assert!(check.starts_with(&check_gh), "{check}");
        }
        for list in [&herd["queue"]["source"], &herd["queue"]["backlog"]] {
            let list = list.as_str().unwrap().trim_start().to_string();
            assert!(list.starts_with(&gh), "{list}");
        }
    }
    let lead = fs::read_to_string(credentials.herds().join("widgets-lead.md")).unwrap();
    assert!(!lead.contains("gh auth token"), "{lead}");
    assert!(lead.contains("--admin --match-head-commit"), "{lead}");
}

#[test]
fn a_credentials_herds_workers_push_and_run_gh_on_the_herds_token_when_their_sandbox_gives_one() {
    for tracker in ["github", "local"] {
        let hook = Fixture::new(&["acme"]);
        hook.push_local_issues_to_plain_origin(LOCAL_ISSUES);
        assert_ok(&hook.init(&["--tracker", tracker, "--repo", "acme/widgets"]));
        let credentials = Fixture::new(&["acme"]);
        credentials.push_local_issues_to_plain_origin(LOCAL_ISSUES);
        assert_ok(&credentials.init(&[
            "--tracker",
            tracker,
            "--repo",
            "acme/widgets",
            "--merge-guard",
            "credentials",
        ]));

        for (fixture, token, not) in [
            (
                &hook,
                "GH_TOKEN=$(gh auth token --user {gh_account})",
                "${GH_TOKEN:-",
            ),
            (
                &credentials,
                "GH_TOKEN=${GH_TOKEN:-$(gh auth token --user {gh_account})}",
                "GH_TOKEN=$(gh auth token",
            ),
        ] {
            let herds = fixture.loopherd(&["herds"]);
            assert!(
                !text(&herds.stdout).contains("invalid"),
                "{}",
                text(&herds.stdout)
            );
            let herd = herd_toml(fixture);
            // The prompt is a template, where {{ and }} stand for braces.
            let prompt = herd["template"]["issue"]["prompt"]
                .as_str()
                .unwrap()
                .replace("{{", "{")
                .replace("}}", "}");
            for line in [
                format!(
                    "{token} git -c credential.helper= -c credential.helper='!gh auth git-credential' push -u origin HEAD"
                ),
                format!("{token} gh pr create --repo acme/widgets"),
            ] {
                assert!(prompt.contains(&line), "{tracker}: {line}\n{prompt}");
            }
            assert!(!prompt.contains(not), "{tracker}: {prompt}");
        }
    }
}

#[test]
fn a_lead_with_merge_on_gets_no_merge_guard_and_refuses_one_given() {
    let fixture = Fixture::new(&["acme"]);
    fs::write(
        fixture.config().join("config.toml"),
        "[lead_defaults]\nmerge = true\n",
    )
    .unwrap();

    let refused = fixture.init(&["--merge-guard", "credentials"]);

    assert_refused(
        &fixture,
        &refused,
        "loopherd init: --merge-guard is for a lead with merge off, and [lead_defaults] \
         turns merge on\n",
    );
    assert_ok(&fixture.init(&[]));
    let lead = herd_toml(&fixture)["lead"].clone();
    assert_eq!(lead.get("merge_guard"), None, "{lead}");
}

#[cfg(unix)]
#[test]
fn on_a_terminal_init_explains_merge_guard_and_takes_credentials() {
    let fixture = Fixture::new(&["acme"]);

    let out = fixture.init_on_terminal(&[], "\n\n\n\nbogus\ncredentials\n");

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert!(
        shown.contains("The lead has merge off. How is it kept from merging?"),
        "{shown}"
    );
    assert!(
        shown.contains("answer hook or credentials, not \"bogus\""),
        "{shown}"
    );
    assert!(
        shown.contains("lead    yes, merge_guard credentials"),
        "{shown}"
    );
    assert_eq!(
        herd_toml(&fixture)["lead"]["merge_guard"].as_str(),
        Some("credentials")
    );
}

fn groom(fixture: &Fixture) -> toml::Table {
    herd_toml(fixture)["template"]["groom"]
        .as_table()
        .expect("a [template.groom]")
        .clone()
}

#[test]
fn with_groom_off_a_terminal_writes_a_slotless_groom_template_feed_never_spawns() {
    let fixture = Fixture::new(&["acme"]);

    let out = fixture.init(&["--with", "groom"]);

    assert_ok(&out);
    let groom = groom(&fixture);
    let mut keys: Vec<&str> = groom.keys().map(String::as_str).collect();
    keys.sort();
    assert_eq!(keys, ["name", "params", "prompt", "slot", "worktree"]);
    assert_eq!(groom["params"].as_array().unwrap().len(), 0);
    assert_eq!(groom["name"].as_str(), Some("groom-{herd}"));
    assert_eq!(groom["worktree"].as_str(), Some("groom-{herd}"));
    assert_eq!(groom["slot"].as_bool(), Some(false));
    let herd = herd_toml(&fixture);
    assert_eq!(herd["queue"]["template"].as_str(), Some("issue"));
    assert!(!herd["queue"].as_table().unwrap().contains_key("templates"));
    let herds = fixture.loopherd(&["herds"]);
    assert_ok(&herds);
    assert!(
        text(&herds.stdout).contains("loopherd add widgets groom  (no slot)"),
        "{}",
        text(&herds.stdout)
    );
    assert!(
        !text(&herds.stdout).contains("warning"),
        "{}",
        text(&herds.stdout)
    );
}

#[test]
fn off_a_terminal_without_with_init_writes_no_groom_template() {
    let fixture = Fixture::new(&["acme"]);

    assert_ok(&fixture.init(&[]));

    assert!(herd_toml(&fixture)["template"].get("groom").is_none());
}

#[test]
fn the_github_groom_prompt_defers_to_the_skill_and_writes_batch_lines_as_gh_commands() {
    let fixture = Fixture::new(&["acme"]);

    assert_ok(&fixture.init(&["--with", "groom"]));

    let prompt = groom(&fixture)["prompt"].as_str().unwrap().to_string();
    let gh = "GH_TOKEN=$(gh auth token --user {gh_account}) gh";
    for expected in [
        "Run `loopherd --skill --section groom` and follow it".to_string(),
        "Read docs/agents/issue-tracker.md and AGENTS.md first.".into(),
        "running the shell command held in the TOML string `loopherd herd get {herd} queue.backlog` prints\n(the text inside its quotes, not the output as is)".into(),
        format!("`{gh} issue view <n> --repo acme/widgets --comments`"),
        format!("- mark ready: `{gh} issue edit <n> --repo acme/widgets --add-label ready-for-agent`"),
        "Keep `<what's missing>` inside its single quotes, writing any `'` in it as `'\\''` and escaping\nnothing else:".into(),
        format!("- needs spec: `{gh} issue comment <n> --repo acme/widgets --body '<what's missing>'`"),
        format!("- close: `{gh} issue close <n> --repo acme/widgets --reason \"not planned\"  # <reason>`"),
        "Never add ready-for-agent, close or move an issue, or add or remove needs-info or blocked."
            .into(),
        "loopherd report --kind done \"$(cat <<'EOF'\n<report>\nEOF\n)\"".into(),
    ] {
        assert!(prompt.contains(&expected), "missing {expected:?} in\n{prompt}");
    }
}

#[test]
fn the_local_groom_prompt_writes_batch_lines_that_edit_and_push_the_issue_file() {
    let fixture = Fixture::new(&["acme"]);
    fixture.push_local_issues_to_plain_origin(LOCAL_ISSUES);
    fixture.fail_gh();

    assert_ok(&fixture.init(&["--tracker", "local", "--with", "groom"]));

    let prompt = groom(&fixture)["prompt"].as_str().unwrap().to_string();
    let repo = fixture.shown_repo().display().to_string();
    for expected in [
        "Run `loopherd --skill --section groom` and follow it".to_string(),
        "running the shell command held in the TOML string `loopherd herd get {herd} queue.backlog` prints\n(the text inside its quotes, not the output as is)".into(),
        format!(
            "Start each command with `cd '{repo}' && ([ \"$(git branch --show-current)\" = main ] \
             && git pull -q --ff-only origin main && [ -z \"$(git rev-list origin/main..HEAD)\" ] \
             && git diff --quiet HEAD -- '<path>' || (echo 'not run: check out main with no unpushed \
             commits or edits to <path>' >&2; false)) && `\nand end it, before any `# <reason>`, \
             with ` && git push -q origin HEAD:main`"
        ),
        "- mark ready: `(cp -p '<path>' '<path>.tmp' && awk -v BINMODE=3 -v value=' ready-for-agent' '{{".into(),
        "'<path>' > '<path>.tmp' && mv '<path>.tmp' '<path>' || {{ rm -f '<path>.tmp'; false; }}) && git commit -qm 'Mark <path> ready' -- '<path>'`".into(),
        "- close: `(cp -p '<path>' '<path>.tmp' && awk -v BINMODE=3 -v value=' closed' -v replace=1 '{{".into(),
        "'<path>' > '<path>.tmp' && mv '<path>.tmp' '<path>' || {{ rm -f '<path>.tmp'; false; }}) && git commit -qm 'Close <path>' -- '<path>'  # <reason>`".into(),
        "Keep each `<path>`\nand `<what's missing>` inside its single quotes, writing any `'` in it as `'\\''` and escaping nothing else:".into(),
        "- needs spec: `(grep -q '^## Comments' '<path>' || printf '\\n## Comments\\n' >> '<path>') && printf '\\n%s\\n' '<what's missing>' >> '<path>' && git commit -qm 'Comment on <path>' -- '<path>'`".into(),
        "Never change a Status: line".into(),
    ] {
        assert!(
            prompt.contains(&expected),
            "missing {expected:?} in\n{prompt}"
        );
    }
    assert!(!prompt.contains("gh issue"), "{prompt}");
}

#[test]
fn the_other_trackers_groom_prompt_leaves_each_command_form_to_fill_in() {
    let fixture = Fixture::new(&["acme"]);

    assert_ok(&fixture.init(&[
        "--tracker",
        "other",
        "--tracker-desc",
        "Issues live in Linear.",
        "--with",
        "groom",
    ]));

    let prompt = groom(&fixture)["prompt"].as_str().unwrap().to_string();
    for expected in [
        "- mark ready: (fill in)",
        "- needs spec, a comment saying what's missing: (fill in)",
        "- close: (fill in)",
    ] {
        assert!(
            prompt.contains(expected),
            "missing {expected:?} in\n{prompt}"
        );
    }
}

#[test]
fn an_unknown_with_is_refused_before_anything_is_written() {
    let fixture = Fixture::new(&["acme"]);

    let out = fixture.init(&["--with", "bogus"]);

    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("bogus"), "{}", text(&out.stderr));
    assert_eq!(
        fixture.config_listing(),
        vec![(
            fixture.config().join("config.toml"),
            ALL_LEAD_DEFAULTS_OFF.to_string()
        )]
    );
    assert!(!fixture.repo().join("docs").exists());
}

#[cfg(unix)]
#[test]
fn on_a_terminal_init_asks_for_a_groom_template_and_enter_adds_it() {
    for tracker in TRACKERS {
        let fixture = Fixture::new(&["acme"]);

        let out = fixture.init_on_terminal(tracker, "acme/widgets");

        assert_ok(&out);
        let shown = text(&out.stdout);
        assert!(
            shown.contains(
                "Add a groom template, to triage unready tasks when the herd runs low? [Y/n]: "
            ),
            "{tracker:?}: {shown}"
        );
        assert!(shown.contains("  groom   yes\r\n"), "{tracker:?}: {shown}");
        assert_eq!(
            groom(&fixture)["slot"].as_bool(),
            Some(false),
            "{tracker:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn on_a_terminal_answering_no_to_groom_writes_none() {
    for tracker in TRACKERS {
        let fixture = Fixture::new(&["acme"]);

        let typed = [
            "",
            "",
            "",             // repo, herd name, member prefix
            "acme/widgets", // GitHub repo
            "",             // max
            "",             // lead
            "",             // merge_guard
            "",             // context_limit
            "",             // gh account
            "",             // default branch
            "n",            // groom
            "",             // wayfinding
            "",             // grill-batch, or confirm
            "",             // confirm
        ];

        let out = fixture.on_terminal(
            &[&["--check", "cargo test"], tracker].concat(),
            &(typed.join("\n") + "\n"),
        );

        assert_ok(&out);
        assert!(
            text(&out.stdout).contains("  groom   no\r\n"),
            "{tracker:?}: {}",
            text(&out.stdout)
        );
        assert!(
            herd_toml(&fixture)["template"].get("groom").is_none(),
            "{tracker:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn on_a_terminal_with_groom_answers_the_question() {
    for tracker in TRACKERS {
        let fixture = Fixture::new(&["acme"]);

        let out =
            fixture.init_on_terminal(&[tracker, &["--with", "groom"]].concat(), "acme/widgets");

        assert_ok(&out);
        assert!(
            !text(&out.stdout).contains("Add a groom template"),
            "{tracker:?}: {}",
            text(&out.stdout)
        );
        assert!(
            herd_toml(&fixture)["template"].get("groom").is_some(),
            "{tracker:?}"
        );
    }
}

#[test]
fn diff_reads_a_groom_template_back_and_shows_its_drift() {
    for tracker in TRACKERS {
        let fixture = Fixture::new(&["acme"]);
        assert_ok(&fixture.init(&[tracker, &["--with", "groom"]].concat()));
        assert_ok(&fixture.init(&["--diff"]));
        let herd_file = fixture.herds().join("widgets.toml");
        let edited = fs::read_to_string(&herd_file)
            .unwrap()
            .replace("worktree = \"groom-{herd}\"\n", "worktree = \"g\"\n");
        fs::write(&herd_file, &edited).unwrap();

        let out = fixture.init(&["--diff"]);

        assert_eq!(
            out.status.code(),
            Some(1),
            "{tracker:?}: {}",
            text(&out.stderr)
        );
        assert!(
            text(&out.stdout).contains("\n-worktree = \"g\"\n+worktree = \"groom-{herd}\"\n"),
            "{tracker:?}: {}",
            text(&out.stdout)
        );
    }
}

#[test]
fn diff_with_groom_shows_the_groom_template_init_would_add() {
    for tracker in TRACKERS {
        let fixture = Fixture::new(&["acme"]);
        assert_ok(&fixture.init(tracker));

        let out = fixture.init(&["--diff", "--with", "groom"]);

        assert_eq!(
            out.status.code(),
            Some(1),
            "{tracker:?}: {}",
            text(&out.stderr)
        );
        assert!(
            text(&out.stdout).contains("\n+[template.groom]\n"),
            "{tracker:?}: {}",
            text(&out.stdout)
        );
    }
}

/// The local groom prompt's `form` line for `path`, with the prefix and
/// suffix it says every command takes.
fn local_groom_line(fixture: &Fixture, form: &str, path: &str) -> String {
    local_groom_line_saying(fixture, form, path, "<what's missing>")
}

fn local_groom_line_saying(fixture: &Fixture, form: &str, path: &str, comment: &str) -> String {
    let prompt = groom(fixture)["prompt"].as_str().unwrap().to_string();
    let between = |start: &str, end: &str| {
        let from = prompt
            .find(start)
            .unwrap_or_else(|| panic!("{start:?} in\n{prompt}"))
            + start.len();
        prompt[from..from + prompt[from..].find(end).unwrap()].to_string()
    };
    let prefix = between("Start each command with `", "`\n");
    let suffix = between("before any `# <reason>`, with `", "`");
    let command = between(&format!("- {form}: `"), "`");
    let command = command.split("  # <reason>").next().unwrap();
    format!("{prefix}{command}{suffix}")
        .replace("{{", "{")
        .replace("}}", "}")
        .replace("<path>", &path.replace('\'', r"'\''"))
        .replace("<what's missing>", &comment.replace('\'', r"'\''"))
}

fn origin_main(fixture: &Fixture) -> String {
    let origin = fixture.root.path().join("origin.git");
    let out = git_command(&origin)
        .args(["log", "--format=%s", "main"])
        .output()
        .unwrap();
    text(&out.stdout)
}

fn run_batch_line(fixture: &Fixture, line: &str) -> Output {
    let mut command = fakes::sh();
    command
        .args(["-c", line])
        .current_dir(fixture.root.path())
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t");
    isolate_git_config(&mut command).output().unwrap()
}

fn local_groom_fixture(issues: &[(&str, &str)]) -> Fixture {
    local_groom_fixture_with(issues, &[])
}

fn local_groom_fixture_with(issues: &[(&str, &str)], with: &[&str]) -> Fixture {
    let fixture = Fixture::new(&["acme"]);
    fixture.push_local_issues_to_plain_origin(issues);
    fixture.fail_gh();
    git(
        &fixture.repo(),
        &["checkout", "-q", "-B", "main", "origin/main"],
    );
    assert_ok(&fixture.init(&[&["--tracker", "local", "--with", "groom"], with].concat()));
    fixture
}

const LOGIN: &str = ".scratch/auth/issues/01-login-form.md";

#[test]
fn a_local_mark_ready_line_on_a_clean_up_to_date_main_pushes_only_its_own_commit() {
    let fixture = local_groom_fixture(LOCAL_ISSUES);
    let before = origin_main(&fixture);

    let out = run_batch_line(&fixture, &local_groom_line(&fixture, "mark ready", LOGIN));

    assert_ok(&out);
    assert_eq!(
        origin_main(&fixture),
        format!("Mark {LOGIN} ready\n{before}")
    );
}

#[test]
fn a_local_mark_ready_line_refuses_a_checkout_with_an_unpushed_commit() {
    let fixture = local_groom_fixture(LOCAL_ISSUES);
    fs::write(fixture.repo().join("wip.txt"), "wip\n").unwrap();
    git(&fixture.repo(), &["add", "wip.txt"]);
    git(
        &fixture.repo(),
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "human WIP",
        ],
    );
    let before = origin_main(&fixture);

    let out = run_batch_line(&fixture, &local_groom_line(&fixture, "mark ready", LOGIN));

    assert!(!out.status.success(), "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("not run:"),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(origin_main(&fixture), before);
}

#[test]
fn a_local_mark_ready_line_refuses_an_issue_file_with_uncommitted_edits() {
    let fixture = local_groom_fixture(LOCAL_ISSUES);
    let issue = fixture.repo().join(LOGIN);
    let edited = fs::read_to_string(&issue).unwrap() + "my edit\n";
    fs::write(&issue, &edited).unwrap();
    let before = origin_main(&fixture);

    let out = run_batch_line(&fixture, &local_groom_line(&fixture, "mark ready", LOGIN));

    assert!(!out.status.success(), "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("not run:"),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(origin_main(&fixture), before);
    assert_eq!(fs::read_to_string(&issue).unwrap(), edited);
}

#[test]
fn local_mark_ready_and_close_lines_rewrite_only_the_first_status_line_in_any_form_the_backlog_reads()
 {
    let bold = ".scratch/auth/issues/05-bold-status.md";
    let two = ".scratch/auth/issues/06-two-statuses.md";
    let issues = [
        (bold, "# 05: Bold status\n\n**Status:** needs-triage\n"),
        (
            two,
            "# 06: Two statuses\n\nstatus: needs-triage\n\nStatus: see above\n\n## Comments\n\nStatus: an old note\n",
        ),
    ];

    for (form, bold_after, two_after) in [
        (
            "mark ready",
            "# 05: Bold status\n\n**Status:** needs-triage ready-for-agent\n",
            "# 06: Two statuses\n\nstatus: needs-triage ready-for-agent\n\nStatus: see above\n\n## Comments\n\nStatus: an old note\n",
        ),
        (
            "close",
            "# 05: Bold status\n\n**Status:** closed\n",
            "# 06: Two statuses\n\nstatus: closed\n\nStatus: see above\n\n## Comments\n\nStatus: an old note\n",
        ),
    ] {
        let fixture = local_groom_fixture(&issues);

        for (path, after) in [(bold, bold_after), (two, two_after)] {
            let out = run_batch_line(&fixture, &local_groom_line(&fixture, form, path));

            assert_ok(&out);
            assert_eq!(
                fs::read_to_string(fixture.repo().join(path)).unwrap(),
                after,
                "{form} {path}"
            );
        }
    }
}

#[test]
fn local_mark_ready_and_close_lines_add_a_status_line_above_the_comments_when_none_exists() {
    let crlf = ".scratch/auth/issues/05-crlf.md";
    let bare = ".scratch/auth/issues/06-bare.md";
    let issues = [
        (
            crlf,
            "# 05: CRLF\r\n\r\nBody.\r\n\r\n## Comments\r\n\r\nStatus: an old note\r\n",
        ),
        (bare, "No heading and no status yet.\n"),
    ];

    for (status, form) in [("ready-for-agent", "mark ready"), ("closed", "close")] {
        let fixture = local_groom_fixture(&issues);

        for (path, after) in [
            (
                crlf,
                format!(
                    "# 05: CRLF\r\n\r\nBody.\r\n\r\nStatus: {status}\r\n\r\n## Comments\r\n\r\nStatus: an old note\r\n"
                ),
            ),
            (
                bare,
                format!("No heading and no status yet.\n\nStatus: {status}\n"),
            ),
        ] {
            let out = run_batch_line(&fixture, &local_groom_line(&fixture, form, path));

            assert_ok(&out);
            assert_eq!(
                fs::read_to_string(fixture.repo().join(path)).unwrap(),
                after,
                "{form} {path}"
            );
        }
        let backlog =
            fixture.run(fakes::snippet_sh().args(["-c", &fixture.herd_get("queue.backlog")]));
        assert_ok(&backlog);
        for path in [crlf, bare] {
            assert!(
                !text(&backlog.stdout).contains(path),
                "{form}: {}",
                text(&backlog.stdout)
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn local_mark_ready_and_close_lines_keep_the_issue_files_mode() {
    use std::os::unix::fs::PermissionsExt;

    for form in ["mark ready", "close"] {
        let fixture = local_groom_fixture(LOCAL_ISSUES);
        let issue = fixture.repo().join(LOGIN);
        fs::set_permissions(&issue, fs::Permissions::from_mode(0o755)).unwrap();
        git(
            &fixture.repo(),
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-qam",
                "executable issue",
            ],
        );
        git(&fixture.repo(), &["push", "-q", "origin", "HEAD:main"]);

        let out = run_batch_line(&fixture, &local_groom_line(&fixture, form, LOGIN));

        assert_ok(&out);
        assert_eq!(
            fs::metadata(&issue).unwrap().permissions().mode() & 0o777,
            0o755,
            "{form}"
        );
        assert!(
            !fixture.repo().join(format!("{LOGIN}.tmp")).exists(),
            "{form}"
        );
        let summary = git_command(&fixture.repo())
            .args(["show", "--summary", "--format=", "HEAD"])
            .output()
            .unwrap();
        assert_eq!(text(&summary.stdout), "", "{form}");
    }
}

#[test]
fn a_local_mark_ready_or_close_line_on_a_missing_issue_file_fails_without_creating_it() {
    let missing = ".scratch/auth/issues/99-missing.md";
    for form in ["mark ready", "close"] {
        let fixture = local_groom_fixture(LOCAL_ISSUES);

        let out = run_batch_line(&fixture, &local_groom_line(&fixture, form, missing));

        assert!(!out.status.success(), "{form}");
        assert!(!fixture.repo().join(missing).exists(), "{form}");
    }
}

/// The parenthesised Status rewrite of the local groom `form` line for
/// `path`, without the checkout guard or the commit around it.
fn local_rewrite_step(fixture: &Fixture, form: &str, path: &str) -> String {
    let line = local_groom_line(fixture, form, path);
    let from = line.find("(cp -p ").unwrap() + 1;
    let to = line.find(") && git commit").unwrap();
    line[from..to].to_string()
}

fn run_in_repo(fixture: &Fixture, step: &str, path_var: &std::ffi::OsStr) -> Output {
    fakes::sh()
        .args(["-c", step])
        .current_dir(fixture.repo())
        .env("PATH", path_var)
        .output()
        .unwrap()
}

#[test]
fn a_local_rewrite_whose_write_back_fails_leaves_the_issue_file_as_it_was() {
    let failing = TempDir::new().unwrap();
    for name in ["cat", "mv"] {
        executable(&failing.path().join(name), "#!/bin/sh\nexit 1\n");
    }
    let path_var = fakes::path_before([failing.path()]);
    for form in ["mark ready", "close"] {
        let fixture = local_groom_fixture(LOCAL_ISSUES);
        let issue = fixture.repo().join(LOGIN);
        let before = fs::read_to_string(&issue).unwrap();

        let out = run_in_repo(
            &fixture,
            &local_rewrite_step(&fixture, form, LOGIN),
            &path_var,
        );

        assert!(!out.status.success(), "{form}");
        assert_eq!(fs::read_to_string(&issue).unwrap(), before, "{form}");
        assert!(
            !fixture.repo().join(format!("{LOGIN}.tmp")).exists(),
            "{form}"
        );
    }
}

#[cfg(unix)]
#[test]
fn a_local_rewrite_of_an_unreadable_issue_file_alone_exits_non_zero() {
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    for form in ["mark ready", "close"] {
        let fixture = local_groom_fixture(LOCAL_ISSUES);
        let issue = fixture.repo().join(LOGIN);
        let before = fs::read_to_string(&issue).unwrap();
        fs::set_permissions(&issue, fs::Permissions::from_mode(0o200)).unwrap();

        let out = run_in_repo(
            &fixture,
            &local_rewrite_step(&fixture, form, LOGIN),
            &std::env::var_os("PATH").unwrap(),
        );

        fs::set_permissions(&issue, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!out.status.success(), "{form}");
        assert_eq!(fs::read_to_string(&issue).unwrap(), before, "{form}");
        assert!(
            !fixture.repo().join(format!("{LOGIN}.tmp")).exists(),
            "{form}"
        );
    }
}

#[test]
fn local_groom_lines_on_a_path_with_a_space_leave_an_unrelated_file_beside_it_intact() {
    let spaced = ".scratch/auth/issues/07-two words.md";
    let unrelated = ".scratch/auth/issues/07-two";
    for (form, after) in [
        (
            "mark ready",
            "# 07\n\nStatus: needs-triage ready-for-agent\n",
        ),
        ("close", "# 07\n\nStatus: closed\n"),
        (
            "needs spec",
            "# 07\n\nStatus: needs-triage\n\n## Comments\n\n<what's missing>\n",
        ),
    ] {
        let fixture = local_groom_fixture(&[(spaced, "# 07\n\nStatus: needs-triage\n")]);
        fs::write(fixture.repo().join(unrelated), "keep me\n").unwrap();

        let out = run_batch_line(&fixture, &local_groom_line(&fixture, form, spaced));

        assert_ok(&out);
        assert_eq!(
            fs::read_to_string(fixture.repo().join(unrelated)).unwrap(),
            "keep me\n",
            "{form}"
        );
        assert_eq!(
            fs::read_to_string(fixture.repo().join(spaced)).unwrap(),
            after,
            "{form}"
        );
    }
}

#[test]
fn local_groom_lines_on_a_path_with_a_quote_or_a_dollar_edit_and_commit_it_running_nothing() {
    let quoted = ".scratch/auth/issues/08-it's.md";
    let dollar = ".scratch/auth/issues/09-$(touch PWNED) `touch PWNED` $HOME.md";
    for (form, subject, after) in [
        (
            "mark ready",
            "Mark {} ready",
            "# 08\n\nStatus: needs-triage ready-for-agent\n",
        ),
        ("close", "Close {}", "# 08\n\nStatus: closed\n"),
        (
            "needs spec",
            "Comment on {}",
            "# 08\n\nStatus: needs-triage\n\n## Comments\n\n<what's missing>\n",
        ),
    ] {
        for path in [quoted, dollar] {
            let fixture = local_groom_fixture(&[(path, "# 08\n\nStatus: needs-triage\n")]);
            let before = origin_main(&fixture);

            let out = run_batch_line(&fixture, &local_groom_line(&fixture, form, path));

            assert_ok(&out);
            assert_eq!(
                fs::read_to_string(fixture.repo().join(path)).unwrap(),
                after,
                "{form} {path}"
            );
            assert_eq!(
                origin_main(&fixture),
                format!("{}\n{before}", subject.replace("{}", path)),
                "{form} {path}"
            );
            for dir in [fixture.root.path().to_path_buf(), fixture.repo()] {
                assert!(!dir.join("PWNED").exists(), "{form} {path}");
            }
        }
    }
}

#[test]
fn a_local_needs_spec_line_writes_its_comment_as_is_running_nothing() {
    let comment = r#"It's unclear what $(touch PWNED) or `touch PWNED` does to "$HOME" \ {x}"#;
    let fixture = local_groom_fixture(LOCAL_ISSUES);
    let issue = fixture.repo().join(LOGIN);

    let out = run_batch_line(
        &fixture,
        &local_groom_line_saying(&fixture, "needs spec", LOGIN, comment),
    );

    assert_ok(&out);
    for dir in [fixture.root.path().to_path_buf(), fixture.repo()] {
        assert!(!dir.join("PWNED").exists(), "{}", dir.display());
    }
    let after = fs::read_to_string(&issue).unwrap();
    assert!(after.ends_with(&format!("\n{comment}\n")), "{after}");
}

#[test]
fn a_github_needs_spec_line_posts_its_comment_as_is_running_nothing() {
    let comment = r#"It's unclear what $(touch PWNED) or `touch PWNED` does to "$HOME" \ {x}"#;
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--with", "groom"]));
    executable(
        &fixture.gh_dir().join("gh"),
        "#!/bin/sh\ncase \"$1 $2\" in\n\
         'auth token') echo tok ;;\n\
         *) printf '%s\\n' \"$@\" > \"$(dirname \"$0\")/args\" ;;\nesac\n",
    );
    let prompt = groom(&fixture)["prompt"].as_str().unwrap().to_string();
    let (_, form) = prompt.split_once("- needs spec: `").unwrap();
    let (form, _) = form.split_once('`').unwrap();
    let line = form
        .replace("{gh_account}", "acme")
        .replace("<n>", "7")
        .replace("<what's missing>", &comment.replace('\'', r"'\''"));

    let out = fakes::sh()
        .args(["-c", &line])
        .current_dir(fixture.root.path())
        .env("PATH", fakes::path_before([fixture.gh_dir()]))
        .output()
        .unwrap();

    assert_ok(&out);
    assert!(!fixture.root.path().join("PWNED").exists(), "{line}");
    assert_eq!(
        fs::read_to_string(fixture.gh_dir().join("args")).unwrap(),
        format!("issue\ncomment\n7\n--repo\nacme/widgets\n--body\n{comment}\n")
    );
}

/// The local batch-line forms each release's init wrote until it single-quoted
/// all of them, by the last release that wrote each, with `@CHECKOUT@` unfilled.
const OLD_LOCAL_GROOM_FORMS: [(&str, &str); 7] = [
    (
        "v0.2.2",
        include_str!("fixtures/upgrade/local-groom-forms-v0.2.2.txt"),
    ),
    (
        "v0.2.3",
        include_str!("fixtures/upgrade/local-groom-forms-v0.2.3.txt"),
    ),
    (
        "v0.2.5",
        include_str!("fixtures/upgrade/local-groom-forms-v0.2.5.txt"),
    ),
    (
        "v0.2.6",
        include_str!("fixtures/upgrade/local-groom-forms-v0.2.6.txt"),
    ),
    (
        "v0.2.9",
        include_str!("fixtures/upgrade/local-groom-forms-v0.2.9.txt"),
    ),
    (
        "v0.2.11",
        include_str!("fixtures/upgrade/local-groom-forms-v0.2.11.txt"),
    ),
    (
        "v0.3.0",
        include_str!("fixtures/upgrade/local-groom-forms-v0.3.0.txt"),
    ),
];

/// A local herd up to date but for its groom prompt's forms, which are `forms`;
/// and its herd file as init writes it now.
fn older_local_groom_herd(issues: &[(&str, &str)], forms: &str) -> (Fixture, String) {
    let with = ["--with", "wayfinding", "--with", "grill-batch"];
    let fixture = local_groom_fixture_with(issues, &with);
    let current = fixture.herd_file();
    let from = current.find("Start each command with `").unwrap();
    let to = from + current[from..].find("\n\n").unwrap();
    let now = &current[from..to];
    let checkout = now.split_once("`cd ").unwrap().1;
    let checkout = checkout.split_once(" && ([").unwrap().0;
    let forms = forms.trim_end().replace("@CHECKOUT@", checkout);
    let older = format!("{}{forms}{}", &current[..from], &current[to..]);
    fs::write(fixture.herds().join("widgets.toml"), older).unwrap();
    (fixture, current)
}

#[track_caller]
fn assert_only_groom_quotes_is_offered(fixture: &Fixture) {
    let listed = fixture.loopherd(&["herd", "upgrade", "widgets"]);
    assert_ok(&listed);
    assert!(
        text(&listed.stdout).contains("widgets: 1 new feature: groom-single-quotes\n"),
        "{}",
        text(&listed.stdout)
    );
}

#[test]
fn herd_upgrade_single_quotes_an_older_local_groom_prompts_forms_so_its_lines_run_nothing() {
    let path = ".scratch/auth/issues/09-it's $(touch PWNED) `touch PWNED` $HOME.md";
    let comment = r#"It's unclear what $(touch PWNED) or `touch PWNED` does to "$HOME" \ {x}"#;
    for (release, forms) in OLD_LOCAL_GROOM_FORMS {
        let issues = [(path, "# 09\n\nStatus: needs-triage\n")];
        let (fixture, current) = older_local_groom_herd(&issues, forms);
        assert_only_groom_quotes_is_offered(&fixture);

        let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "\n") else {
            return;
        };

        assert_ok(&out);
        let before = origin_main(&fixture);
        let line = local_groom_line_saying(&fixture, "needs spec", path, comment);
        assert_ok(&run_batch_line(&fixture, &line));
        for dir in [fixture.root.path().to_path_buf(), fixture.repo()] {
            assert!(!dir.join("PWNED").exists(), "{release}: {line}");
        }
        assert_eq!(
            fs::read_to_string(fixture.repo().join(path)).unwrap(),
            format!("# 09\n\nStatus: needs-triage\n\n## Comments\n\n{comment}\n"),
            "{release}"
        );
        assert_eq!(
            origin_main(&fixture),
            format!("Comment on {path}\n{before}"),
            "{release}"
        );
        // Before v0.2.10 the Status rewrites differ in more than their quotes.
        match release {
            "v0.2.11" | "v0.3.0" => assert_eq!(fixture.herd_file(), current, "{release}"),
            "v0.2.9" => assert_eq!(
                fixture.herd_file(),
                current.replace("-v BINMODE=3 ", ""),
                "{release}"
            ),
            _ => {}
        }
        let again = fixture.loopherd(&["herd", "upgrade", "widgets"]);
        assert_eq!(text(&again.stdout), "herd widgets is up to date\n");
    }
}

#[test]
fn herd_upgrade_shows_a_hand_edited_local_groom_prompt_the_quoted_forms_and_leaves_it() {
    let (_, forms) = OLD_LOCAL_GROOM_FORMS[6];
    for (was, mine) in [
        // The rule on quotes, reworded.
        ("Keep each `<path>` inside", "Always keep `<path>` inside"),
        // A double-quoted message the shell expands.
        ("'Close <path>'", "\"Close <path> $(date +%F)\""),
        // A form of the user's own, which the new rule would make unsafe.
        (
            "  # <reason>`",
            "  # <reason>`\nTo ask for a design: `git commit -qm \"Ask on <path>\" -- '<path>'`",
        ),
    ] {
        assert_eq!(forms.matches(was).count(), 1, "{was}");
        let (fixture, _) = older_local_groom_herd(LOCAL_ISSUES, &forms.replace(was, mine));
        let edited = fixture.herd_file();
        assert_only_groom_quotes_is_offered(&fixture);

        let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "\n") else {
            return;
        };

        assert_ok(&out);
        let shown = text(&out.stdout);
        assert!(
            shown.contains(
                "Not applied: a form or rule on quotes that init didn't write is in [template.groom]'s prompt."
            ),
            "{shown}"
        );
        assert!(
            shown.contains(r"printf '\n%s\n' '<what's missing>' >> '<path>'"),
            "{shown}"
        );
        assert!(!shown.contains("Apply?"), "{shown}");
        assert_eq!(fixture.herd_file(), edited);
    }
}

#[test]
fn herd_upgrade_offers_no_groom_quotes_off_a_local_tracker_or_to_a_prompt_quoted_by_hand() {
    let with = [
        "--with",
        "groom",
        "--with",
        "wayfinding",
        "--with",
        "grill-batch",
    ];
    let github = Fixture::new(&["acme"]);
    assert_ok(&github.init(&with));
    let forms = OLD_LOCAL_GROOM_FORMS[6].1;
    let by_hand = forms.replace("\"<what's missing>\"", "'<what's missing>'");
    assert_ne!(by_hand, forms);
    let (local, _) = older_local_groom_herd(LOCAL_ISSUES, &by_hand);
    // As v0.5.0's init wrote them: the Groom section's own rule covers the first.
    let github_v0_5_0 = Fixture::new(&["acme"]);
    assert_ok(&github_v0_5_0.init(&with));
    let local_v0_5_0 = local_groom_fixture_with(LOCAL_ISSUES, &with[2..]);
    for (fixture, now, then) in [
        (
            &github_v0_5_0,
            "--body '<what's missing>'`",
            "--body \"<what's missing>\"`",
        ),
        (
            &local_v0_5_0,
            "escaping nothing else:",
            "escaping nothing else,\nwhatever the Groom section says of double quotes:",
        ),
    ] {
        let current = fixture.herd_file();
        assert_eq!(current.matches(now).count(), 1, "{now}");
        fs::write(
            fixture.herds().join("widgets.toml"),
            current.replace(now, then),
        )
        .unwrap();
    }

    for fixture in [github, local, github_v0_5_0, local_v0_5_0] {
        let listed = fixture.loopherd(&["herd", "upgrade", "widgets"]);
        assert_eq!(text(&listed.stdout), "herd widgets is up to date\n");
    }
}

#[test]
fn a_local_groom_guard_refusing_a_path_with_a_dollar_names_it_running_nothing() {
    let dollar = ".scratch/auth/issues/09-$(touch PWNED) `touch PWNED` $HOME.md";
    let fixture = local_groom_fixture(&[(dollar, "# 09\n\nStatus: needs-triage\n")]);
    fs::write(fixture.repo().join(dollar), "my edit\n").unwrap();

    let out = run_batch_line(&fixture, &local_groom_line(&fixture, "mark ready", dollar));

    assert!(!out.status.success(), "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains(&format!("edits to {dollar}\n")),
        "{}",
        text(&out.stderr)
    );
    for dir in [fixture.root.path().to_path_buf(), fixture.repo()] {
        assert!(!dir.join("PWNED").exists());
    }
}

#[test]
fn a_local_groom_line_refuses_uncommitted_edits_to_an_issue_file_whose_path_has_a_space() {
    let spaced = ".scratch/auth/issues/07-two words.md";
    let fixture = local_groom_fixture(&[(spaced, "# 07\n\nStatus: needs-triage\n")]);
    let issue = fixture.repo().join(spaced);
    fs::write(&issue, "my edit\n").unwrap();
    let before = origin_main(&fixture);

    let out = run_batch_line(&fixture, &local_groom_line(&fixture, "mark ready", spaced));

    assert!(!out.status.success(), "{}", text(&out.stderr));
    assert_eq!(fs::read_to_string(&issue).unwrap(), "my edit\n");
    assert_eq!(origin_main(&fixture), before);
}

#[test]
fn local_mark_ready_and_close_lines_keep_the_crlf_of_a_status_line_they_rewrite() {
    let crlf = ".scratch/auth/issues/05-crlf-status.md";
    let issues = [(
        crlf,
        "# 05: CRLF\r\n\r\nStatus: needs-triage\r\n\r\n## Comments\r\n\r\nStatus: an old note\r\n",
    )];

    for (form, status) in [
        ("mark ready", "needs-triage ready-for-agent"),
        ("close", "closed"),
    ] {
        let fixture = local_groom_fixture(&issues);

        let out = run_batch_line(&fixture, &local_groom_line(&fixture, form, crlf));

        assert_ok(&out);
        assert_eq!(
            fs::read_to_string(fixture.repo().join(crlf)).unwrap(),
            format!(
                "# 05: CRLF\r\n\r\nStatus: {status}\r\n\r\n## Comments\r\n\r\nStatus: an old note\r\n"
            ),
            "{form}"
        );
    }
}

#[cfg(unix)]
const GROOM_EXPLANATION: &str = "A groomer triages unready tasks when the herd runs low, for you to approve.\r\n\
     Say no if you keep the backlog ready yourself.\r\n";

#[cfg(unix)]
#[test]
fn on_a_terminal_the_groom_question_shows_its_two_line_explanation_first() {
    let fixture = Fixture::new(&["acme"]);

    let out = fixture.init_on_terminal(&[], "\n");

    assert_ok(&out);
    let shown = text(&out.stdout);
    let question = "Add a groom template, to triage unready tasks when the herd runs low? [Y/n]: ";
    assert!(
        shown.contains(&format!("{GROOM_EXPLANATION}{question}")),
        "{shown}"
    );
    for line in GROOM_EXPLANATION.lines() {
        assert!(line.trim_end().chars().count() <= 80, "{line:?}");
    }
}

#[cfg(unix)]
#[test]
fn on_a_terminal_each_question_explains_itself_above_its_prompt() {
    let fixture = Fixture::new(&["acme"]);
    fs::write(
        fixture.repo().join("Cargo.toml"),
        "[package]\nname = \"w\"\n",
    )
    .unwrap();

    let out = fixture.on_terminal(&[], &"\n".repeat(16));

    assert_ok(&out);
    let shown = text(&out.stdout);
    let at = |needle: &str| {
        shown
            .find(needle)
            .unwrap_or_else(|| panic!("missing {needle:?} in\n{shown}"))
    };
    let explained = at("How many workers the herd runs at once");
    let asked = at("max, how many workers run at once (3): ");
    assert!(explained < asked, "{shown}");
    assert!(
        !shown[explained..asked].contains("): "),
        "another prompt between max's explanation and its prompt:\n{shown}"
    );
    for (explanation, prompt) in [
        ("The checkout the herd", "Repo ("),
        ("Names the herd's file", "Herd name ("),
        ("Starts each member's name", "Member prefix ("),
        (
            "Where the herd finds issues",
            "Where does this repo track issues?",
        ),
        ("The GitHub repo the herd", "GitHub repo (owner/name)"),
        ("Commands each worker runs", "Use these checks?"),
        ("A lead is a member", "Give the herd a lead"),
        ("How full a worker's context", "Workers' handoff limit"),
        ("The gh login the herd", "gh account ("),
        ("The branch workers cut", "Default branch ("),
        ("A groomer triages", "Add a groom template"),
        ("Routes research, domain", "Add a wayfinding template"),
    ] {
        assert!(at(explanation) < at(prompt), "{explanation:?}\n{shown}");
    }
}

#[cfg(unix)]
#[test]
fn the_groom_explanation_is_left_out_when_with_groom_answers_or_off_a_terminal() {
    let fixture = Fixture::new(&["acme"]);
    let asked = fixture.init_on_terminal(&["--with", "groom"], "\n");
    assert_ok(&asked);
    assert!(
        !text(&asked.stdout).contains("A groomer triages"),
        "{}",
        text(&asked.stdout)
    );

    let other = Fixture::new(&["acme"]);
    let out = other.init(&[]);
    assert_ok(&out);
    assert!(
        !text(&out.stderr).contains("A groomer triages"),
        "{}",
        text(&out.stderr)
    );
}

#[test]
fn without_a_terminal_init_explains_nothing() {
    let fixture = Fixture::new(&["acme"]);

    let out = fixture.init(&[]);

    assert_ok(&out);
    assert_eq!(text(&out.stderr), "");
}

impl Fixture {
    /// Every file init wrote, herd files then repo docs, each under a `== <name>` line,
    /// with the temp dir shown as `<root>`.
    fn written(&self) -> String {
        let mut files: Vec<(String, PathBuf)> = ["widgets.toml", "widgets-lead.md"]
            .into_iter()
            .map(|name| (name.to_string(), self.herds().join(name)))
            .collect();
        for doc in [
            "AGENTS.md",
            "docs/agents/issue-tracker.md",
            "docs/agents/triage-labels.md",
            "docs/agents/loopherd.md",
        ] {
            files.push((doc.to_string(), self.repo().join(doc)));
        }
        let root = self.root.path().display().to_string();
        let repo = toml::Value::from(self.shown_repo().display().to_string());
        files
            .iter()
            .map(|(name, path)| {
                format!(
                    "== {name}\n{}",
                    fs::read_to_string(path).unwrap_or_default()
                )
            })
            .collect::<String>()
            .replace(&format!("repo = {repo}"), "repo = \"<root>/widgets\"")
            .replace(&root, "<root>")
    }
}

#[test]
fn without_wayfinding_init_writes_what_it_wrote_before_routing_byte_for_byte() {
    for (tracker, args) in [
        ("github", &[][..]),
        ("local", &["--tracker", "local"][..]),
        (
            "other",
            &[
                "--tracker",
                "other",
                "--tracker-desc",
                "Issues live in Linear.",
            ][..],
        ),
    ] {
        let fixture = Fixture::new(&["acme"]);

        assert_ok(&fixture.init(args));

        let golden = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!(
            "tests/fixtures/init/{tracker}-without-wayfinding.txt"
        ));
        assert_eq!(
            fixture.written(),
            fs::read_to_string(&golden).unwrap(),
            "{tracker}"
        );
    }
}

#[test]
fn with_only_wayfinding_init_writes_what_it_wrote_before_grill_batch_byte_for_byte() {
    // herd upgrade adds grill-batch only over a [queue] that is init's own.
    for (tracker, args) in [
        ("github", &["--with", "wayfinding"][..]),
        ("local", &["--tracker", "local", "--with", "wayfinding"][..]),
    ] {
        let fixture = Fixture::new(&["acme"]);

        assert_ok(&fixture.init(args));

        let golden = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("tests/fixtures/init/{tracker}-with-wayfinding.txt"));
        assert_eq!(
            fixture.written(),
            fs::read_to_string(&golden).unwrap(),
            "{tracker}"
        );
    }
}

const WAYFINDING_ISSUES: &str = r#"[
  {"number": 7, "title": "Add the frobnicator!", "labels": [{"name": "ready-for-agent"}]},
  {"number": 13, "title": "Survey queue libraries", "labels": [{"name": "ready-for-agent"}, {"name": "wayfinding:research"}]},
  {"number": 14, "title": "Name the herd's parts", "labels": [{"name": "Wayfinding:Domain"}, {"name": "ready-for-agent"}]},
  {"number": 15, "title": "Try a TUI layout", "labels": [{"name": "ready-for-agent"}, {"name": "wayfinding:prototype"}, {"name": "skill:tdd"}]}
]"#;

fn wayfinding(fixture: &Fixture) -> toml::Table {
    herd_toml(fixture)["template"]["wayfinding"]
        .as_table()
        .expect("a [template.wayfinding]")
        .clone()
}

impl Fixture {
    /// What the herd's queue source prints, run with the fake gh on PATH.
    fn github_tasks(&self) -> String {
        let source = self.herd_get("queue.source");
        let path = fakes::path_before([self.gh_dir()]);
        let out = fakes::snippet_sh()
            .args(["-c", &source])
            .env("PATH", path)
            .output()
            .unwrap();
        assert_ok(&out);
        text(&out.stdout)
    }
}

#[test]
fn the_fake_gh_prints_jq_results_as_gh_does_and_exits_1_on_a_jq_error() {
    let fixture = Fixture::new(&["acme"]);
    fixture.gh_json(
        "issues.json",
        r#"[{"body": "line\n\n"}, {"body": ""}, {"body": null}, {"body": "a\rb\r"}]"#,
    );
    // As loopherd runs gh: Git Bash crashes on an unquoted `[]` argument (docs/decisions/D248.md).
    let gh = |filter: &str| {
        Command::new("gh")
            .args(["issue", "list", "--jq", filter])
            .env("PATH", fakes::path_before([fixture.gh_dir()]))
            .output()
            .unwrap()
    };

    let out = gh(".[].body");
    assert_ok(&out);
    assert_eq!(text(&out.stdout), "line\n\n\n\n\na\rb\r\n");

    assert_eq!(gh(".[] | error").status.code(), Some(1));
}

#[test]
fn with_wayfinding_the_github_queue_routes_each_wayfinding_label_to_its_template_and_skill() {
    let fixture = Fixture::new(&["acme"]);
    fixture.gh_json("issues.json", WAYFINDING_ISSUES);

    assert_ok(&fixture.init(&["--with", "wayfinding"]));

    let queue = herd_toml(&fixture)["queue"].as_table().unwrap().clone();
    assert!(!queue.contains_key("template"), "{queue:?}");
    assert_eq!(
        queue["templates"],
        toml::Value::Array(vec!["issue".into(), "wayfinding".into()])
    );
    assert_eq!(
        fixture.github_tasks(),
        "issue 7 feat tdd add-the-frobnicator\n\
         wayfinding 13 docs research survey-queue-libraries\n\
         wayfinding 14 docs domain-modeling name-the-herd-s-parts\n\
         wayfinding 15 docs prototype try-a-tui-layout\n"
    );
}

#[test]
fn an_issue_with_several_wayfinding_labels_takes_research_then_domain_then_prototype_on_github() {
    let fixture = Fixture::new(&["acme"]);
    fixture.gh_json(
        "issues.json",
        r#"[
  {"number": 1, "title": "a", "labels": [{"name": "ready-for-agent"}, {"name": "wayfinding:prototype"}, {"name": "wayfinding:domain"}]},
  {"number": 2, "title": "b", "labels": [{"name": "wayfinding:prototype"}, {"name": "ready-for-agent"}, {"name": "wayfinding:research"}]},
  {"number": 3, "title": "c", "labels": [{"name": "Wayfinding:Domain"}, {"name": "wayfinding:research"}, {"name": "ready-for-agent"}]}
]"#,
    );

    assert_ok(&fixture.init(&["--with", "wayfinding"]));

    assert_eq!(
        fixture.github_tasks(),
        "wayfinding 1 docs domain-modeling a\n\
         wayfinding 2 docs research b\n\
         wayfinding 3 docs research c\n"
    );
}

#[test]
fn an_issue_with_several_wayfinding_words_takes_research_then_domain_then_prototype_locally() {
    let fixture = Fixture::new(&["acme"]);
    let env = fixture.push_local_issues(&[
        (
            ".scratch/f/issues/01-a.md",
            "Status: ready-for-agent wayfinding:prototype wayfinding:domain\n",
        ),
        (
            ".scratch/f/issues/02-b.md",
            "Status: wayfinding:prototype ready-for-agent wayfinding:research\n",
        ),
        (
            ".scratch/f/issues/03-c.md",
            "Status: Wayfinding:Domain wayfinding:research ready-for-agent\n",
        ),
    ]);
    assert_ok(&fixture.init(&["--tracker", "local", "--with", "wayfinding"]));

    let tasks = fixture.run(
        fakes::snippet_sh()
            .args(["-c", &fixture.herd_get("queue.source")])
            .envs(env.iter().map(|(k, v)| (k, v))),
    );

    assert_ok(&tasks);
    assert_eq!(
        text(&tasks.stdout),
        "wayfinding f-01 docs domain-modeling a .scratch/f/issues/01-a.md\n\
         wayfinding f-02 docs research b .scratch/f/issues/02-b.md\n\
         wayfinding f-03 docs research c .scratch/f/issues/03-c.md\n"
    );
}

#[test]
fn routing_leaves_the_backlog_as_it_was() {
    let plain = Fixture::new(&["acme"]);
    assert_ok(&plain.init(&[]));
    let routed = Fixture::new(&["acme"]);

    assert_ok(&routed.init(&["--with", "wayfinding"]));

    assert_eq!(
        routed.herd_get("queue.backlog"),
        plain.herd_get("queue.backlog")
    );
}

#[test]
fn the_github_wayfinding_template_resolves_the_issue_with_its_skill_on_a_docs_branch() {
    let fixture = Fixture::new(&["acme"]);

    assert_ok(&fixture.init(&["--with", "wayfinding", "--context-limit", "150000"]));

    let template = wayfinding(&fixture);
    let issue = herd_toml(&fixture)["template"]["issue"].clone();
    let mut keys: Vec<&str> = template.keys().map(String::as_str).collect();
    keys.sort();
    assert_eq!(
        keys,
        [
            "branch",
            "context_limit",
            "done",
            "merged",
            "name",
            "params",
            "prompt"
        ]
    );
    assert_eq!(template["params"], issue["params"]);
    assert_eq!(template["name"].as_str(), Some("wid-research-{number}"));
    assert_eq!(template["branch"].as_str(), Some("docs/{number}-{slug}"));
    assert_eq!(template["done"], issue["done"]);
    assert_eq!(template["merged"], issue["merged"]);
    assert_eq!(template["context_limit"], issue["context_limit"]);
    let prompt = template["prompt"].as_str().unwrap();
    let gh = "GH_TOKEN=$(gh auth token --user {gh_account}) gh";
    for expected in [
        format!("`{gh} issue view {{number}} --repo acme/widgets --comments`"),
        format!(
            "`{gh} issue comment {{number}} --repo acme/widgets --body \"claimed by {{name}}\"`"
        ),
        "Resolve it with the {skill} skill".into(),
        "4. Commit its output (a research note, a decision record or a prototype) on {branch}."
            .into(),
        format!(
            "`{gh} pr create --repo acme/widgets --base main --head {{branch}} --assignee {{gh_account}}"
        ),
        "a three-line summary of the outcome".into(),
        "`Closes #{number}`".into(),
        "`loopherd report --kind done \"<PR link and one-line summary>\"`".into(),
        format!("`{gh} issue edit {{number}} --repo acme/widgets --add-label needs-info`"),
        "`loopherd report --kind question \"<the exact question>\"`".into(),
    ] {
        assert!(
            prompt.contains(&expected),
            "missing {expected:?} in\n{prompt}"
        );
    }
}

#[test]
fn with_wayfinding_init_creates_the_three_wayfinding_labels_where_missing() {
    let fixture = Fixture::new(&["acme"]);
    fixture.gh_json("labels.json", r#"[{"name": "Wayfinding:Domain"}]"#);

    assert_ok(&fixture.init(&["--with", "wayfinding"]));

    let calls = fixture.gh_calls();
    assert!(
        calls.contains("label create wayfinding:research --repo acme/widgets"),
        "{calls}"
    );
    assert!(
        calls.contains("label create wayfinding:prototype --repo acme/widgets"),
        "{calls}"
    );
    assert!(!calls.contains("label create wayfinding:domain"), "{calls}");
}

#[test]
fn without_wayfinding_init_creates_no_wayfinding_label() {
    let fixture = Fixture::new(&["acme"]);

    assert_ok(&fixture.init(&[]));

    assert!(
        !fixture.gh_calls().contains("wayfinding"),
        "{}",
        fixture.gh_calls()
    );
}

#[test]
fn with_wayfinding_herds_shows_both_templates_valid_and_feed_names_each_members_template() {
    let fixture = Fixture::new(&["acme"]);
    fixture.gh_json("issues.json", WAYFINDING_ISSUES);
    assert_ok(&fixture.init(&["--with", "wayfinding", "--max", "4"]));

    let herds = fixture.loopherd(&["herds"]);
    let feed = fixture.loopherd(&["feed", "widgets", "--dry-run"]);

    assert_ok(&herds);
    assert!(
        text(&herds.stdout).contains("templates issue, wayfinding"),
        "{}",
        text(&herds.stdout)
    );
    assert!(
        !text(&herds.stdout).contains("invalid"),
        "{}",
        text(&herds.stdout)
    );
    assert_ok(&feed);
    let fed = text(&feed.stdout);
    assert!(fed.contains("would add wid-7 (template issue)"), "{fed}");
    assert!(
        fed.contains("would add wid-research-13 (template wayfinding)"),
        "{fed}"
    );
}

const LOCAL_WAYFINDING_ISSUES: &[(&str, &str)] = &[
    (".scratch/f/issues/01-plain.md", "Status: ready-for-agent\n"),
    (
        ".scratch/f/issues/02-survey.md",
        "Status: ready-for-agent wayfinding:research\n",
    ),
    (
        ".scratch/f/issues/03-names.md",
        "**Status:** Wayfinding:Domain, ready-for-agent\n",
    ),
    (
        ".scratch/f/issues/04-try.md",
        "Status: ready-for-agent, wayfinding:prototype, skill:tdd\n",
    ),
    (
        ".scratch/f/issues/05-later.md",
        "Status: wayfinding:research\n",
    ),
];

#[test]
fn with_wayfinding_the_local_queue_routes_the_wayfinding_words_on_the_status_line() {
    let fixture = Fixture::new(&["acme"]);
    let env = fixture.push_local_issues(LOCAL_WAYFINDING_ISSUES);
    assert_ok(&fixture.init(&["--tracker", "local", "--with", "wayfinding"]));

    let tasks = fixture.run(
        fakes::snippet_sh()
            .args(["-c", &fixture.herd_get("queue.source")])
            .envs(env.iter().map(|(k, v)| (k, v))),
    );

    assert_ok(&tasks);
    assert_eq!(
        text(&tasks.stdout),
        "issue f-01 feat tdd plain .scratch/f/issues/01-plain.md\n\
         wayfinding f-02 docs research survey .scratch/f/issues/02-survey.md\n\
         wayfinding f-03 docs domain-modeling names .scratch/f/issues/03-names.md\n\
         wayfinding f-04 docs prototype try .scratch/f/issues/04-try.md\n"
    );
}

#[test]
fn the_local_wayfinding_template_names_its_member_by_id_and_resolves_the_issue_file() {
    let fixture = Fixture::new(&["acme"]);

    assert_ok(&fixture.init(&["--tracker", "local", "--with", "wayfinding"]));

    let template = wayfinding(&fixture);
    let issue = herd_toml(&fixture)["template"]["issue"].clone();
    assert_eq!(template["params"], issue["params"]);
    assert_eq!(template["name"].as_str(), Some("wid-{id}-research"));
    assert_eq!(template["branch"].as_str(), Some("docs/{id}-{slug}"));
    assert_eq!(template["done"], issue["done"]);
    assert!(!template.contains_key("args"));
    let prompt = template["prompt"].as_str().unwrap();
    for expected in [
        "1. Read {path} in full, comments included.",
        "Resolve it with the {skill} skill",
        "append a three-line summary of the outcome under `## Comments`",
        "the issue's `Status:` line to `needs-info`, append the question",
    ] {
        assert!(
            prompt.contains(expected),
            "missing {expected:?} in\n{prompt}"
        );
    }
}

#[test]
fn a_local_herd_too_long_for_a_research_name_skips_its_wayfinding_issues() {
    let fixture = Fixture::new(&["acme"]);
    let env = fixture.push_local_issues(LOCAL_WAYFINDING_ISSUES);
    let herd = "a-herd-of-twenty-two-c";
    assert_ok(&fixture.init(&["--tracker", "local", "--with", "wayfinding", "--herd", herd]));
    fixture.name_members_by_herd(herd);
    let source = fixture.loopherd(&["herd", "get", herd, "queue.source"]);
    let source: String = toml::from_str::<toml::Table>(&format!("v = {}", text(&source.stdout)))
        .unwrap()["v"]
        .as_str()
        .unwrap()
        .into();

    let tasks = fixture.run(
        fakes::snippet_sh()
            .args(["-c", &source])
            .envs(env.iter().map(|(k, v)| (k, v))),
    );

    assert_ok(&tasks);
    assert_eq!(
        text(&tasks.stdout),
        "issue f-01 feat tdd plain .scratch/f/issues/01-plain.md\n"
    );
    assert!(
        text(&tasks.stderr).contains(
            "skipped .scratch/f/issues/02-survey.md: the herd name leaves no room for its research name"
        ),
        "{}",
        text(&tasks.stderr)
    );
}

#[test]
fn with_wayfinding_another_tracker_leaves_routing_to_fill_in_and_names_the_rule() {
    let fixture = Fixture::new(&["acme"]);

    assert_ok(&fixture.init(&[
        "--tracker",
        "other",
        "--tracker-desc",
        "Issues live in Linear.",
        "--with",
        "wayfinding",
    ]));

    let herd = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();
    assert!(
        herd.contains("templates = [\"issue\", \"wayfinding\"]"),
        "{herd}"
    );
    assert!(
        herd.contains(
            "# \"<template> <number> <type> <skill> <slug>\" per ready task, oldest first: \
             <template> is\n# wayfinding for a task marked wayfinding:research, \
             wayfinding:domain or\n# wayfinding:prototype, whose <skill> is research, \
             domain-modeling or prototype,\n# and issue for any other."
        ),
        "{herd}"
    );
    let prompt = wayfinding(&fixture)["prompt"].as_str().unwrap().to_string();
    for expected in [
        "1. Read task {number} and every comment on it. (fill in)",
        "Resolve it with the {skill} skill",
        "comment a three-line summary of the outcome on task {number}. (fill in)",
    ] {
        assert!(
            prompt.contains(expected),
            "missing {expected:?} in\n{prompt}"
        );
    }
}

#[test]
fn with_wayfinding_the_docs_init_writes_name_the_wayfinding_labels() {
    for args in [&[][..], &["--tracker", "local"][..]] {
        let fixture = Fixture::new(&["acme"]);

        let mut with = args.to_vec();
        with.extend(["--with", "wayfinding"]);
        assert_ok(&fixture.init(&with));

        for doc in ["docs/agents/issue-tracker.md", "docs/agents/loopherd.md"] {
            let text = repo_file(&fixture, doc);
            assert!(text.contains("## Wayfinding tasks"), "{doc}:\n{text}");
            for label in [
                "wayfinding:research",
                "wayfinding:domain",
                "wayfinding:prototype",
            ] {
                assert!(text.contains(label), "{doc} lacks {label}:\n{text}");
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn on_a_terminal_init_asks_for_a_wayfinding_template_and_enter_adds_it() {
    let fixture = Fixture::new(&["acme"]);

    let out = fixture.init_on_terminal(&[], "\n");

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert!(
        shown.contains(&format!(
            "{WAYFINDING_EXPLANATION}Add a wayfinding template, for research, domain and \
             prototype tasks? [Y/n]: "
        )),
        "{shown}"
    );
    for line in WAYFINDING_EXPLANATION.lines() {
        assert!(line.trim_end().chars().count() <= 80, "{line:?}");
    }
    assert!(shown.contains("  wayfinding yes\r\n"), "{shown}");
    assert!(herd_toml(&fixture)["queue"].get("templates").is_some());
    wayfinding(&fixture);
}

#[cfg(unix)]
const WAYFINDING_EXPLANATION: &str = "Routes research, domain and prototype tasks, by their wayfinding: label, to a\r\n\
     worker with its own prompt. Say no if this tracker holds only build work.\r\n";

#[cfg(unix)]
#[test]
fn on_a_terminal_answering_no_to_wayfinding_writes_the_single_template_queue() {
    let fixture = Fixture::new(&["acme"]);
    let typed = [
        "", "", "",  // repo, herd name, member prefix
        "",  // tracker
        "",  // owner/name
        "",  // max
        "",  // lead
        "",  // merge_guard
        "",  // context_limit
        "",  // gh account
        "",  // default branch
        "",  // groom
        "n", // wayfinding
        "n", // grill-batch
        "",  // confirm
    ];

    let out = fixture.on_terminal(&["--check", "cargo test"], &(typed.join("\n") + "\n"));

    assert_ok(&out);
    assert!(
        text(&out.stdout).contains("  wayfinding no\r\n"),
        "{}",
        text(&out.stdout)
    );
    let herd = herd_toml(&fixture);
    assert_eq!(herd["queue"]["template"].as_str(), Some("issue"));
    assert!(herd["template"].get("wayfinding").is_none());
}

#[cfg(unix)]
#[test]
fn on_a_terminal_with_wayfinding_answers_the_question() {
    let fixture = Fixture::new(&["acme"]);

    let out = fixture.init_on_terminal(&["--with", "wayfinding"], "\n");

    assert_ok(&out);
    assert!(
        !text(&out.stdout).contains("Add a wayfinding template")
            && !text(&out.stdout).contains("Routes research, domain"),
        "{}",
        text(&out.stdout)
    );
    wayfinding(&fixture);
}

#[test]
fn diff_reads_a_wayfinding_template_back_and_with_wayfinding_shows_the_one_init_would_add() {
    let routed = Fixture::new(&["acme"]);
    assert_ok(&routed.init(&["--with", "wayfinding"]));
    let plain = Fixture::new(&["acme"]);
    assert_ok(&plain.init(&[]));

    let unchanged = routed.init(&["--diff"]);
    let added = plain.init(&["--diff", "--with", "wayfinding"]);

    assert_ok(&unchanged);
    assert_eq!(text(&unchanged.stdout), "");
    assert_eq!(added.status.code(), Some(1), "{}", text(&added.stderr));
    let shown = text(&added.stdout);
    assert!(shown.contains("\n+[template.wayfinding]\n"), "{shown}");
    assert!(shown.contains("\n-template = \"issue\"\n"), "{shown}");
    assert!(
        shown.contains("\n+templates = [\"issue\", \"wayfinding\"]\n"),
        "{shown}"
    );
}

#[test]
fn a_local_wayfinding_issue_in_a_long_feature_takes_a_shorter_cut_id_that_fits_its_name() {
    let fixture = Fixture::new(&["acme"]);
    let env = fixture.push_local_issues(&[
        (
            ".scratch/queue-routing/issues/03-survey.md",
            "Status: ready-for-agent wayfinding:research\n",
        ),
        (
            ".scratch/queue-routing/issues/04-build.md",
            "Status: ready-for-agent\n",
        ),
    ]);
    assert_ok(&fixture.init(&[
        "--tracker",
        "local",
        "--with",
        "wayfinding",
        "--member-prefix",
        "widgets",
    ]));

    let tasks = fixture.run(
        fakes::snippet_sh()
            .args(["-c", &fixture.herd_get("queue.source")])
            .envs(env.iter().map(|(k, v)| (k, v))),
    );

    assert_ok(&tasks);
    let shown = text(&tasks.stdout);
    let lines: Vec<&str> = shown.lines().collect();
    assert_eq!(lines.len(), 2, "{shown}\n{}", text(&tasks.stderr));
    let research_id = lines[0].split(' ').nth(1).unwrap();
    assert!(lines[0].starts_with("wayfinding queue-ro_"), "{shown}");
    assert!(research_id.ends_with("-03"), "{shown}");
    assert!(
        "widgets-".len() + research_id.len() + "-research".len() <= 32,
        "{research_id}"
    );
    assert_eq!(
        lines[1],
        "issue queue-routing-04 feat tdd build .scratch/queue-routing/issues/04-build.md"
    );
}

#[test]
fn a_local_wayfinding_member_never_takes_a_plain_issues_name() {
    let fixture = Fixture::new(&["acme"]);
    fixture.push_local_issues_to_plain_origin(&[
        (
            ".scratch/queue/issues/01-survey.md",
            "Status: ready-for-agent wayfinding:research\n",
        ),
        (
            ".scratch/research-queue/issues/01-build.md",
            "Status: ready-for-agent\n",
        ),
    ]);
    assert_ok(&fixture.init(&["--tracker", "local", "--with", "wayfinding", "--max", "4"]));

    let feed = fixture.loopherd(&["feed", "widgets", "--dry-run"]);

    assert_ok(&feed);
    let fed = text(&feed.stdout);
    assert!(
        fed.contains("would add wid-research-queue-01 (template issue)"),
        "{fed}"
    );
    assert!(
        fed.contains("would add wid-queue-01-research (template wayfinding)"),
        "{fed}"
    );
}

#[test]
fn routing_leaves_a_local_backlog_as_it_was() {
    let plain = Fixture::new(&["acme"]);
    assert_ok(&plain.init(&["--tracker", "local"]));
    let routed = Fixture::new(&["acme"]);

    assert_ok(&routed.init(&["--tracker", "local", "--with", "wayfinding"]));

    assert_eq!(
        routed.herd_get("queue.backlog"),
        plain.herd_get("queue.backlog")
    );
}

#[test]
fn with_groom_a_herd_name_too_long_for_its_groom_member_name_is_refused() {
    let fitting = Fixture::new(&["acme"]);
    let fixture = Fixture::new(&["acme"]);

    let out = fitting.init(&["--with", "groom", "--herd", "widgets-platform-012345678"]);
    let too_long = fixture.init(&["--with", "groom", "--herd", "widgets-platform-0123456789"]);

    assert_ok(&out);
    assert!(!too_long.status.success());
    assert!(
        text(&too_long.stderr).contains(
            "the herd name widgets-platform-0123456789 leaves no room for its groom member's \
             name, groom-widgets-platform-0123456789, in 32 characters"
        ),
        "{}",
        text(&too_long.stderr)
    );
    assert!(
        !fixture
            .herds()
            .join("widgets-platform-0123456789.toml")
            .exists()
    );
}

#[cfg(unix)]
#[test]
fn on_a_terminal_a_herd_name_too_long_for_its_groom_member_name_isnt_offered_groom() {
    let fixture = Fixture::new(&["acme"]);

    let out = fixture.init_on_terminal(&["--herd", "widgets-platform-0123456789"], "\n");

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert!(!shown.contains("Add a groom template"), "{shown}");
    assert!(
        shown.contains("No groom template: the herd name"),
        "{shown}"
    );
    assert!(shown.contains("  groom   no\r\n"), "{shown}");
}

/// Inits `herd`, then appends a `[template.<name>]` to its herd file, as a
/// hand edit or an older init that allowed the name would have left it.
fn init_with_recorded_template(fixture: &Fixture, herd: &str, name: &str) {
    assert_ok(&fixture.init(&["--herd", herd]));
    fixture.name_members_by_herd(herd);
    let herd_file = fixture.herds().join(format!("{herd}.toml"));
    let mut text = fs::read_to_string(&herd_file).unwrap();
    text.push_str(&format!("\n[template.{name}]\nprompt = \"x\"\n"));
    fs::write(&herd_file, text).unwrap();
}

#[test]
fn diff_notes_on_stderr_why_it_drops_a_groom_template_a_too_long_herd_name_has_no_room_for() {
    let fixture = Fixture::new(&["acme"]);
    init_with_recorded_template(&fixture, "widgets-platform-0123456789", "groom");

    let out = fixture.init(&["--diff", "--herd", "widgets-platform-0123456789"]);

    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert!(
        text(&out.stdout).contains("\n-[template.groom]\n"),
        "{}",
        text(&out.stdout)
    );
    assert!(
        text(&out.stderr).contains(
            "note: dropping [template.groom] from the diff: the herd name \
             widgets-platform-0123456789 leaves no room for its groom member's name, \
             groom-widgets-platform-0123456789, in 32 characters; a herd with groom takes a \
             name of at most 26\n"
        ),
        "{}",
        text(&out.stderr)
    );
    assert!(
        !text(&out.stdout).contains("note:"),
        "{}",
        text(&out.stdout)
    );
    // The name is too long for these two as well, but the herd never had them.
    for unrecorded in ["[template.wayfinding]", "[template.grill-batch]"] {
        assert!(
            !text(&out.stderr).contains(unrecorded),
            "{unrecorded}: {}",
            text(&out.stderr)
        );
    }
}

#[test]
fn diff_notes_nothing_for_templates_a_too_long_herd_name_has_no_room_for_but_never_had() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--herd", "widgets-platform-0123456789"]));
    fixture.name_members_by_herd("widgets-platform-0123456789");

    let out = fixture.init(&["--diff", "--herd", "widgets-platform-0123456789"]);

    assert_ok(&out);
    assert!(
        !text(&out.stderr).contains("note:"),
        "{}",
        text(&out.stderr)
    );
}

#[test]
fn diff_notes_on_stderr_why_it_drops_a_wayfinding_template_a_too_long_herd_name_has_no_room_for() {
    let fixture = Fixture::new(&["acme"]);
    init_with_recorded_template(&fixture, "widgets-platforms", "wayfinding");

    let out = fixture.init(&["--diff", "--herd", "widgets-platforms"]);

    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert!(
        text(&out.stdout).contains("\n-[template.wayfinding]\n"),
        "{}",
        text(&out.stdout)
    );
    assert!(
        text(&out.stderr).contains(
            "note: dropping [template.wayfinding] from the diff: the herd name \
             widgets-platforms leaves no room for wayfinding members' names, \
             widgets-platforms-research-<number>, in 32 characters; a herd with wayfinding \
             takes a name of at most 16\n"
        ),
        "{}",
        text(&out.stderr)
    );
}

#[test]
fn diff_notes_on_stderr_why_it_drops_a_grill_batch_template_a_too_long_herd_name_has_no_room_for() {
    let fixture = Fixture::new(&["acme"]);
    init_with_recorded_template(&fixture, "widgets-batchy", "grill-batch");

    let out = fixture.init(&["--diff", "--herd", "widgets-batchy"]);

    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains(
            "note: dropping [template.grill-batch] from the diff: the herd name \
             widgets-batchy leaves no room for grill-batch members' names, \
             widgets-batchy-grill-batch-<number>, in 32 characters; a herd with grill-batch \
             takes a name of at most 13\n"
        ),
        "{}",
        text(&out.stderr)
    );
}

#[test]
fn diff_notes_nothing_for_templates_a_fitting_herd_name_keeps() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[
        "--herd",
        "widgets",
        "--with",
        "groom",
        "--with",
        "wayfinding",
        "--with",
        "grill-batch",
    ]));

    let out = fixture.init(&["--diff", "--herd", "widgets"]);

    assert_ok(&out);
    assert!(
        !text(&out.stderr).contains("note:"),
        "{}",
        text(&out.stderr)
    );
}

#[test]
fn with_wayfinding_another_trackers_next_steps_name_the_wayfinding_done_check() {
    let fixture = Fixture::new(&["acme"]);

    let out = fixture.init(&[
        "--tracker",
        "other",
        "--tracker-desc",
        "Issues live in Linear.",
        "--with",
        "wayfinding",
    ]);

    assert_ok(&out);
    assert!(
        text(&out.stdout).contains("[template.issue] done, [template.wayfinding] done, and each"),
        "{}",
        text(&out.stdout)
    );
}

fn grill_template(fixture: &Fixture) -> toml::Table {
    herd_toml(fixture)["template"]["grill"]
        .as_table()
        .unwrap()
        .clone()
}

#[test]
fn every_tracker_gets_an_attended_grill_with_the_issue_templates_done_and_merged() {
    let desc = "Issues live in Linear, team WID.";
    for (args, params, name, branch) in [
        (
            &["--tracker", "github"][..],
            &["number", "slug"][..],
            "wid-grill-{number}",
            "docs/{number}-{slug}",
        ),
        (
            &["--tracker", "local"][..],
            &["id", "slug", "path"][..],
            "wid-grill-{id}",
            "docs/{id}-{slug}",
        ),
        (
            &["--tracker", "local", "--no-github"][..],
            &["id", "slug", "path"][..],
            "wid-grill-{id}",
            "docs/{id}-{slug}",
        ),
        (
            &["--tracker", "other", "--tracker-desc", desc][..],
            &["number", "slug"][..],
            "wid-grill-{number}",
            "docs/{number}-{slug}",
        ),
    ] {
        let fixture = Fixture::new(&["acme"]);
        match args {
            [.., "--no-github"] => fixture.push_local_issues_to_plain_origin(LOCAL_ISSUES),
            [_, "local"] => drop(fixture.push_local_issues(LOCAL_ISSUES)),
            _ => {}
        }
        assert_ok(&fixture.init(args));

        let grill = grill_template(&fixture);
        let issue = herd_toml(&fixture)["template"]["issue"].clone();
        let params: Vec<toml::Value> = params.iter().map(|p| (*p).into()).collect();
        assert_eq!(grill["params"], toml::Value::Array(params), "{args:?}");
        assert_eq!(grill["attended"], true.into(), "{args:?}");
        assert_eq!(grill["name"], name.into(), "{args:?}");
        assert_eq!(grill["branch"], branch.into(), "{args:?}");
        assert_eq!(grill["prompt_file"], "widgets-grill.md".into(), "{args:?}");
        assert_eq!(grill.get("done"), issue.get("done"), "{args:?}");
        assert_eq!(grill.get("merged"), issue.get("merged"), "{args:?}");
        assert_eq!(
            grill.contains_key("merged"),
            !args.contains(&"--no-github"),
            "{args:?}"
        );
        assert_eq!(
            grill.contains_key("done"),
            !args.contains(&"other"),
            "{args:?}"
        );
        if !args.contains(&"other") {
            assert_ok(&fixture.loopherd(&["herds"]));
        }
    }
}

#[cfg(unix)]
#[test]
fn on_a_terminal_the_summary_lists_the_attended_grill() {
    let fixture = Fixture::new(&["acme"]);

    let out = fixture.init_on_terminal(&[], "\n");

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert!(
        shown.contains("  groom   yes\r\n  wayfinding yes\r\n  grill-batch yes\r\n  also    grill (attended)\r\n"),
        "{shown}"
    );
}

#[test]
fn herds_shows_the_grill_attended_outside_the_queue_and_the_herd_valid() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[]));

    let herds = fixture.loopherd(&["herds"]);

    assert_ok(&herds);
    let shown = text(&herds.stdout);
    assert!(
        shown.contains("  loopherd add widgets grill <number> <slug>  (attended)\n"),
        "{shown}"
    );
    assert!(
        shown.contains("  loopherd feed widgets  (template issue, max 3, low_at 6)\n"),
        "{shown}"
    );
    assert!(!shown.contains("warning"), "{shown}");
}

fn grill_prompt(fixture: &Fixture) -> String {
    fs::read_to_string(fixture.herds().join("widgets-grill.md")).unwrap()
}

fn assert_has(text: &str, expected: &[&str]) {
    for expected in expected {
        assert!(text.contains(expected), "missing {expected:?} in\n{text}");
    }
}

#[test]
fn the_grill_prompt_claims_waits_grills_records_hands_in_and_focuses_the_shepherd() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[]));

    let prompt = grill_prompt(&fixture);

    assert_has(
        &prompt,
        &[
            "You're {name}, grilling GitHub issue #{number} of acme/widgets\n\
             live with the human in this pane, on branch {branch} in {worktree}.",
            "`GH_TOKEN=$(gh auth token --user {gh_account}) gh issue view {number} --repo acme/widgets --comments`",
            "Claim it first",
            "`GH_TOKEN=$(gh auth token --user {gh_account}) gh issue comment {number} --repo acme/widgets \
             --body \"claimed by {name}\"`",
            "--add-assignee {gh_account}`",
            "Once claimed, end your turn without asking anything: the shepherd sends\n\
             background next with `loopherd tell`",
            "invoke the `grilling` skill",
            "If it isn't\ninstalled: ask one question at a time, each with your recommended answer;",
            "(\"batch the rest\")",
            "(\"discuss 3\")",
            "where AGENTS.md or the repo's docs say decisions go",
            "`docs/adr/<NNNN>-<slug>.md`",
            "Show the human each implementation issue you'd file, in full, before\n  filing it",
            "suggest `/wayfinder`\n(mattpocock-skills)",
            "push -u origin HEAD`",
            "gh pr create --repo acme/widgets --base main --head {branch} --assignee {gh_account}",
            "the body ending with the line `Closes #{number}`.",
            "`loopherd focus-shepherd` to send them back. It focuses the shepherd only\n\
             while the human is still in this pane",
            "on `focused no\nshepherd`, or if the command fails, tell them to switch back themselves",
            "Do no close-out after the merge",
        ],
    );
    let claim = prompt.find("Claim it first").unwrap();
    let wait = prompt.find("Once claimed, end your turn").unwrap();
    let grill = prompt.find("invoke the `grilling` skill").unwrap();
    assert!(claim < wait && wait < grill, "{prompt}");
}

#[test]
fn with_grill_batch_the_attended_grill_leaves_a_batch_task_unclaimed_and_starts_interactive() {
    let desc = "Issues live in Linear, team WID.";
    for tracker in [
        &["--tracker", "github"][..],
        &["--tracker", "local"][..],
        &["--tracker", "other", "--tracker-desc", desc][..],
    ] {
        let fixture = Fixture::new(&["acme"]);
        if tracker.contains(&"local") {
            fixture.push_local_issues(LOCAL_ISSUES);
        }
        assert_ok(&fixture.init(&[tracker, &["--with", "grill-batch"]].concat()));

        let prompt = grill_prompt(&fixture);

        let check = prompt
            .find("If it's marked `grill:batch`")
            .unwrap_or_else(|| panic!("{tracker:?} never checks grill:batch:\n{prompt}"));
        let read = prompt.find("Read AGENTS.md").unwrap();
        let claim = prompt.find("Otherwise claim it first").unwrap();
        assert!(read < check && check < claim, "{prompt}");
        assert_has(
            &prompt,
            &[
                "don't claim it: a batch grill runs unattended as `grill-batch`, never here.",
                "the shepherd should\nretire you, then end your turn.",
                "one question at a time. Switch when the human\nasks:",
                "(\"batch the rest\")",
            ],
        );
        assert!(!prompt.contains("unless the human asks for"), "{prompt}");
    }
}

#[test]
fn without_grill_batch_the_attended_grill_offers_batch_from_the_start() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[]));

    let prompt = grill_prompt(&fixture);

    assert_has(&prompt, &["unless the human asks for\nbatch."]);
    assert!(!prompt.contains("grill:batch"), "{prompt}");
}

#[test]
fn the_grill_prompt_runs_only_report_and_focus_shepherd_of_loopherds_commands() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[]));

    let prompt = grill_prompt(&fixture);

    assert_has(
        &prompt,
        &[
            "Run no `loopherd` command but\n`report` under Outcome and `focus-shepherd` at the end",
            "loopherd report --kind done \"<PR link and one-line summary>\"",
        ],
    );
    assert!(!prompt.contains("Run no `loopherd report`"), "{prompt}");
    assert!(!prompt.contains("herdr agent focus"), "{prompt}");
    let hand_in = prompt.find("gh pr create").unwrap();
    let report = prompt.find("loopherd report --kind done").unwrap();
    let focus = prompt.find("`loopherd focus-shepherd` to send").unwrap();
    assert!(hand_in < report && report < focus, "{prompt}");
}

#[test]
fn the_grill_prompt_merges_the_herds_branch_on_a_conflict_and_never_rebases() {
    for branch in ["main", "trunk"] {
        let fixture = Fixture::new(&["acme"]);
        fixture.gh_json(
            "repo.json",
            &format!(r#"{{"defaultBranchRef": {{"name": "{branch}"}}}}"#),
        );
        assert_ok(&fixture.init(&[]));

        let prompt = grill_prompt(&fixture);

        assert_has(
            &prompt,
            &[&format!(
                "fix it,\n  merge origin/{branch} where it conflicts (never rebase or force-push), \
                 push,\n  and report `done` again."
            )],
        );
    }
}

#[test]
fn the_grill_fallback_is_at_most_four_lines() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[]));

    let prompt = grill_prompt(&fixture);

    let fallback = prompt
        .split("\n\n")
        .find(|paragraph| paragraph.contains("If it isn't\ninstalled"))
        .unwrap();
    assert!(fallback.lines().count() <= 4, "{fallback}");
}

#[test]
fn a_local_grill_resolves_its_issue_on_the_branch_and_hands_it_in_as_the_herd_does() {
    for (no_github, hand_in) in [
        (
            false,
            "gh pr create --repo acme/widgets --base main --head {branch} --assignee {gh_account}",
        ),
        (
            true,
            "push the branch with\n  `git push -u origin HEAD`. Open no pull request",
        ),
    ] {
        let fixture = Fixture::new(&["acme"]);
        let mut args = vec!["--tracker", "local"];
        match no_github {
            true => {
                fixture.push_local_issues_to_plain_origin(LOCAL_ISSUES);
                args.push("--no-github");
            }
            false => drop(fixture.push_local_issues(LOCAL_ISSUES)),
        }
        assert_ok(&fixture.init(&args));

        let prompt = grill_prompt(&fixture);

        assert_has(
            &prompt,
            &[
                "grilling the local issue {path}",
                "then {path} in full, comments\nincluded.",
                "set its `Status:` line to\n`claimed`, append `claimed by {name}`",
                "set {path}'s `Status:` line to\n  `resolved`",
                hand_in,
            ],
        );
        assert_eq!(prompt.contains("gh "), !no_github, "{prompt}");
    }
}

#[test]
fn an_other_trackers_grill_prompt_marks_each_tracker_command_to_fill_in() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--tracker", "other", "--tracker-desc", "Linear"]));

    let prompt = grill_prompt(&fixture);

    assert_has(
        &prompt,
        &[
            "then task {number} and every comment on it. (fill in)",
            "comment `claimed by {name}` on task {number}. (fill in)",
            "Link it on task {number}, so the task closes when the PR merges. (fill in)",
        ],
    );
}

impl Fixture {
    /// `loopherd <args>` on a terminal, typing `input`; None where util-linux
    /// `script` isn't available.
    fn loopherd_on_terminal(&self, args: &[&str], input: &str) -> Option<Output> {
        let util_linux = Command::new("script")
            .arg("--version")
            .output()
            .is_ok_and(|out| text(&out.stdout).contains("util-linux"));
        if !util_linux {
            eprintln!("skipped: needs util-linux script");
            return None;
        }
        let mut line = format!("'{}'", env!("CARGO_BIN_EXE_loopherd"));
        for arg in args {
            line.push_str(&format!(" '{arg}'"));
        }
        let mut command = Command::new("script");
        command
            .args(["-qec", &line, "/dev/null"])
            .env("SHELL", "/bin/sh");
        Some(terminal::output_typing(self.isolated(&mut command), input))
    }

    /// Takes the grill template and its prompt back out of an init'ed herd.
    fn remove_grill(&self) {
        let herd_file = self.herds().join("widgets.toml");
        let herd = fs::read_to_string(&herd_file).unwrap();
        let at = herd.find("# A grill").unwrap();
        let end = herd[at..].find("\n\n").unwrap() + at + 2;
        fs::write(&herd_file, format!("{}{}", &herd[..at], &herd[end..])).unwrap();
        fs::remove_file(self.herds().join("widgets-grill.md")).unwrap();
        assert!(herd_toml(self)["template"].get("grill").is_none());
    }
}

#[test]
fn herd_upgrade_gives_a_herd_without_a_grill_the_one_init_writes_today() {
    for (logins, extra, account) in [
        (&["acme"][..], &[][..], "acme"),
        (&["acme", "jeff"][..], &["--gh-account", "jeff"][..], "jeff"),
    ] {
        let fixture = Fixture::new(logins);
        assert_ok(&fixture.init(&[extra, &["--with", "wayfinding"]].concat()));
        let grill = grill_template(&fixture);
        let prompt = grill_prompt(&fixture);
        fixture.remove_grill();
        fs::write(
            fixture.herds().join("old.toml"),
            "repo = \"/r\"\nbogus = 1\n",
        )
        .unwrap();

        // Yes to grill and groom, and no to grill-batch, which would reword the grill's prompt.
        let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "\n\nn\n")
        else {
            return;
        };

        assert_ok(&out);
        let shown = text(&out.stdout);
        assert!(shown.contains("grill — Adds [template.grill]"), "{shown}");
        assert_eq!(grill_template(&fixture), grill, "{shown}");
        assert!(
            grill["done"]
                .as_str()
                .unwrap()
                .contains("--user {gh_account})"),
            "{grill:?}"
        );
        assert_eq!(herd_toml(&fixture)["gh_account"].as_str(), Some(account));
        assert_eq!(grill_prompt(&fixture), prompt);
        fs::remove_file(fixture.herds().join("old.toml")).unwrap();
        assert_ok(&fixture.loopherd(&["herds"]));
    }
}

#[test]
fn herd_upgrade_without_a_matching_gh_account_says_where_the_herd_names_one() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--with", "wayfinding"]));
    fixture.remove_grill();
    let herd_file = fixture.herds().join("widgets.toml");
    let herd = fs::read_to_string(&herd_file).unwrap();
    fs::write(
        &herd_file,
        herd.replace("gh auth token --user {gh_account}", "gh auth token")
            .replace("gh_account = \"acme\"\n", ""),
    )
    .unwrap();
    fixture.gh_json(
        "auth.json",
        r#"{"hosts": {"github.com": [{"login": "someone", "state": "success"}]}}"#,
    );

    let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "\n\n\n\n")
    else {
        return;
    };

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert!(
        shown.contains(
            "Not applied: can't render it: no logged-in gh account matches the remote owner acme \
             (found: someone); name the account with `gh auth token --user <login>` in \
             [template.issue]'s merged check"
        ),
        "{shown}"
    );
    assert!(!shown.contains("--gh-account"), "{shown}");
}

#[test]
fn herd_upgrade_without_a_terminal_lists_a_missing_grill_and_writes_nothing() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[
        "--with",
        "groom",
        "--with",
        "wayfinding",
        "--with",
        "grill-batch",
    ]));
    assert_ok(&fixture.loopherd(&["herd", "unset", "widgets", "template.grill"]));
    let before = fixture.config_listing();

    let out = fixture.loopherd(&["herd", "upgrade", "widgets"]);

    assert_ok(&out);
    assert!(
        text(&out.stdout).contains("widgets: 1 new feature: grill\n"),
        "{}",
        text(&out.stdout)
    );
    assert_eq!(fixture.config_listing(), before);
}

#[test]
fn herd_upgrade_gives_a_herd_without_wayfinding_the_routing_and_template_init_writes_today() {
    // An other tracker's herd is invalid until its source is filled in, so upgrade skips it.
    for args in [&[][..], &["--tracker", "local"][..]] {
        let routed = Fixture::new(&["acme"]);
        assert_ok(&routed.init(&[args, &["--with", "groom", "--with", "wayfinding"]].concat()));
        let fixture = Fixture::new(&["acme"]);
        assert_ok(&fixture.init(&[args, &["--with", "groom"]].concat()));

        // Takes wayfinding and declines the grill-batch offered after it.
        let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "\nn\n")
        else {
            return;
        };

        assert_ok(&out);
        let shown = text(&out.stdout);
        assert!(
            shown.contains("wayfinding — Adds [template.wayfinding]"),
            "{shown}"
        );
        let routing = |fixture: &Fixture| {
            let herd = herd_toml(fixture);
            format!("{:?}\n{:?}", herd["queue"], herd["template"]["wayfinding"])
                .replace(&fixture.root.path().display().to_string(), "<root>")
        };
        assert_eq!(routing(&fixture), routing(&routed), "{args:?}\n{shown}");
        assert_ok(&fixture.loopherd(&["herds"]));
    }
}

#[test]
fn herd_upgrade_skips_wayfinding_over_a_source_the_human_edited() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--with", "groom"]));
    assert_ok(&fixture.loopherd(&["herd", "set", "widgets", "queue.source", "'echo'"]));
    let before = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();
    fs::remove_file(fixture.gh_dir().join("calls")).unwrap();

    let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "\n\n") else {
        return;
    };

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert!(
        shown.contains("Not applied: [queue]'s source isn't the one init writes for this herd."),
        "{shown}"
    );
    assert_eq!(
        fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap(),
        before
    );
    assert!(
        shown
            .contains("Not created: labels on acme/widgets. Init creates each where missing with:"),
        "{shown}"
    );
    assert!(
        shown.contains("gh label create wayfinding:research --repo acme/widgets"),
        "{shown}"
    );
    assert!(shown.contains("  ## Wayfinding tasks"), "{shown}");
    assert!(
        !fixture.gh_calls().contains("label create"),
        "{}",
        fixture.gh_calls()
    );
    assert!(
        !fs::read_to_string(fixture.repo().join("docs/agents/loopherd.md"))
            .unwrap()
            .contains("## Wayfinding tasks")
    );
}

#[test]
fn herd_upgrade_creates_a_github_herds_missing_wayfinding_labels_as_init_does() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--with", "groom"]));
    fixture.gh_json("labels.json", r#"[{"name": "Wayfinding:Domain"}]"#);
    fs::remove_file(fixture.gh_dir().join("calls")).unwrap();

    // Takes wayfinding and declines the grill-batch offered after it.
    let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "\nn\n") else {
        return;
    };

    assert_ok(&out);
    let calls = fixture.gh_calls();
    assert!(
        calls.contains(
            "label create wayfinding:research --repo acme/widgets \
             --description Resolved with the research skill --color 1D76DB"
        ),
        "{calls}"
    );
    assert!(
        calls.contains("label create wayfinding:prototype --repo acme/widgets"),
        "{calls}"
    );
    assert!(!calls.contains("label create wayfinding:domain"), "{calls}");
    assert!(!calls.contains("label create ready-for-agent"), "{calls}");
    let shown = text(&out.stdout);
    assert!(
        shown.contains("created label wayfinding:research in acme/widgets"),
        "{shown}"
    );
}

const WAYFINDING_DOCS: [&str; 2] = ["docs/agents/issue-tracker.md", "docs/agents/loopherd.md"];

#[test]
fn herd_upgrade_adds_the_wayfinding_sections_init_writes_in_the_repos_docs() {
    for with in [
        &["--with", "groom"][..],
        &["--with", "groom", "--with", "grill-batch"],
    ] {
        let routed = Fixture::new(&["acme"]);
        assert_ok(&routed.init(&[with, &["--with", "wayfinding"]].concat()));
        let fixture = Fixture::new(&["acme"]);
        assert_ok(&fixture.init(with));

        let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "\nn\n")
        else {
            return;
        };

        assert_ok(&out);
        let shown = text(&out.stdout);
        for doc in WAYFINDING_DOCS {
            let read = |fixture: &Fixture| fs::read_to_string(fixture.repo().join(doc)).unwrap();
            assert_eq!(read(&fixture), read(&routed), "{with:?} {doc}\n{shown}");
            assert!(
                shown.contains(&format!(
                    "added the Wayfinding tasks section to {doc} (uncommitted)"
                )),
                "{shown}"
            );
        }
    }
}

#[test]
fn herd_upgrade_adds_the_wayfinding_sections_before_a_batch_section_without_the_https_only_note() {
    let with = [
        "--tracker",
        "local",
        "--with",
        "groom",
        "--with",
        "grill-batch",
    ];
    let routed = Fixture::new(&["acme"]);
    assert_ok(&routed.init(&[&with[..], &["--with", "wayfinding"]].concat()));
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&with));
    for doc in WAYFINDING_DOCS {
        let path = fixture.repo().join(doc);
        let written = fs::read_to_string(&path).unwrap();
        let before = without_https_only(&written);
        assert_ne!(before, written, "{doc}");
        fs::write(&path, before).unwrap();
    }

    let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "\nn\n") else {
        return;
    };

    assert_ok(&out);
    let shown = text(&out.stdout);
    for doc in WAYFINDING_DOCS {
        assert_eq!(
            fs::read_to_string(fixture.repo().join(doc)).unwrap(),
            without_https_only(&repo_file(&routed, doc)),
            "{doc}\n{shown}"
        );
    }
}

#[test]
fn herd_upgrade_shows_the_wayfinding_section_for_a_doc_whose_end_was_edited_by_hand() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--with", "groom"]));
    let loopherd_doc = fixture.repo().join("docs/agents/loopherd.md");
    let edited = format!(
        "{}\n## Batch grills\n\nOurs.\n",
        fs::read_to_string(&loopherd_doc).unwrap()
    );
    fs::write(&loopherd_doc, &edited).unwrap();

    let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "\nn\n") else {
        return;
    };

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert_eq!(fs::read_to_string(&loopherd_doc).unwrap(), edited);
    assert!(
        shown.contains(
            "Not changed: docs/agents/loopherd.md, whose Batch grills section isn't the one \
             init writes at its end. Add this section to it:"
        ),
        "{shown}"
    );
    assert!(shown.contains("  ## Wayfinding tasks"), "{shown}");
    assert!(
        shown.contains(
            "added the Wayfinding tasks section to docs/agents/issue-tracker.md (uncommitted)"
        ),
        "{shown}"
    );
}

#[test]
fn herd_upgrade_shows_the_wayfinding_section_for_a_tracker_doc_init_didnt_write() {
    let fixture = Fixture::new(&["acme"]);
    let tracker_doc = fixture.repo().join("docs/agents/issue-tracker.md");
    fs::create_dir_all(tracker_doc.parent().unwrap()).unwrap();
    let ours = "# Issue tracker: GitHub\n\nIssues live on GitHub.\n";
    fs::write(&tracker_doc, ours).unwrap();
    assert_ok(&fixture.init(&["--with", "groom"]));
    fs::remove_file(fixture.repo().join("docs/agents/loopherd.md")).unwrap();

    let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "\nn\n") else {
        return;
    };

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert_eq!(fs::read_to_string(&tracker_doc).unwrap(), ours);
    assert!(
        shown.contains(
            "Not changed: docs/agents/issue-tracker.md, which isn't the one init writes. \
             Add this section to it:"
        ),
        "{shown}"
    );
    assert!(
        shown.contains(
            "Not changed: docs/agents/loopherd.md, which the repo lacks. Add this section to it:"
        ),
        "{shown}"
    );
}

const EVERY_TEMPLATE: [&str; 6] = [
    "--with",
    "groom",
    "--with",
    "wayfinding",
    "--with",
    "grill-batch",
];

/// `text` without its "Wayfinding tasks" section.
fn without_wayfinding_section(text: &str) -> String {
    let start = text.find("\n## Wayfinding tasks").unwrap();
    let end = text[start + 1..]
        .find("\n## ")
        .map_or(text.len(), |next| start + 1 + next);
    format!("{}{}", &text[..start], &text[end..])
}

impl Fixture {
    /// The herd's repo docs and labels as they were for a herd that took
    /// wayfinding before upgrade wrote them.
    fn forget_wayfinding_setup(&self) {
        for doc in WAYFINDING_DOCS {
            let path = self.repo().join(doc);
            let text = fs::read_to_string(&path).unwrap();
            fs::write(&path, without_wayfinding_section(&text)).unwrap();
        }
        self.gh_json("labels.json", r#"[{"name": "Wayfinding:Domain"}]"#);
        fs::remove_file(self.gh_dir().join("calls")).ok();
    }

    /// Records one member of `widgets`, from `template`.
    fn record_member(&self, name: &str, template: &str, retired: bool, released: bool) {
        let released_at = released.then_some("2026-12-02T00:00:00Z");
        let record = serde_json::json!({name: {
            "name": name, "pane_id": "w1:p1", "session_id": null, "repo": "/",
            "branch": "b", "worktree": "/", "workspace": "w1", "prompt": null,
            "prompt_sent": true, "created": "2026-12-01T00:00:00Z",
            "herd": "widgets", "template": template, "retired": retired,
            "released_at": released_at,
        }});
        let state = self.state().join("loopherd");
        fs::create_dir_all(&state).unwrap();
        fs::write(state.join("ledger.json"), record.to_string()).unwrap();
    }

    /// A local herd whose `old.template` has the name init first gave it.
    fn with_old_local_name(old: &OldLocalName) -> (Fixture, String) {
        let fixture = Fixture::new(&["acme"]);
        let role = old.role;
        fixture.push_local_issues_to_plain_origin(&[
            (".scratch/queue/issues/01-survey.md", old.status),
            (
                &format!(".scratch/{role}-queue/issues/01-build.md"),
                "Status: ready-for-agent\n",
            ),
        ]);
        assert_ok(&fixture.init(&[&["--tracker", "local"], &EVERY_TEMPLATE[..]].concat()));
        fixture.name_members_by_herd("widgets");
        let current = fixture.herd_file();
        fixture.set_local_name(old, &current, &format!("{{herd}}-{role}-{{id}}"));
        (fixture, current)
    }

    fn set_local_name(&self, old: &OldLocalName, herd: &str, name: &str) {
        let renamed = herd.replace(
            &format!("name = \"{{herd}}-{{id}}-{}\"", old.role),
            &format!("name = \"{name}\""),
        );
        assert_ne!(renamed, herd);
        fs::write(self.herds().join("widgets.toml"), renamed).unwrap();
    }

    fn herd_file(&self) -> String {
        fs::read_to_string(self.herds().join("widgets.toml")).unwrap()
    }
}

/// A template whose local member names could once equal a plain issue's.
struct OldLocalName {
    migration: &'static str,
    template: &'static str,
    /// The word its member names carry.
    role: &'static str,
    /// The status that routes a local issue to it.
    status: &'static str,
}

const OLD_LOCAL_NAMES: [OldLocalName; 2] = [
    OldLocalName {
        migration: "wayfinding-name",
        template: "wayfinding",
        role: "research",
        status: "Status: ready-for-agent wayfinding:research\n",
    },
    OldLocalName {
        migration: "grill-batch-name",
        template: "grill-batch",
        role: "grill-batch",
        status: "Status: grilling grill:batch\n",
    },
];

#[test]
fn herd_upgrade_renames_an_older_local_template_so_no_task_is_skipped() {
    for old in &OLD_LOCAL_NAMES {
        let role = old.role;
        let (fixture, current) = Fixture::with_old_local_name(old);
        let fed = || text(&fixture.loopherd(&["feed", "widgets", "--dry-run"]).stdout).to_string();
        let skipped = format!("skipped: exists widgets-{role}-queue-01");
        assert!(fed().contains(&skipped), "{}", fed());

        let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "\n") else {
            return;
        };

        assert_ok(&out);
        let shown = text(&out.stdout);
        assert!(shown.contains(&format!("{} — ", old.migration)), "{shown}");
        assert_eq!(fixture.herd_file(), current, "{shown}");
        let fed = fed();
        for name in [
            format!("widgets-{role}-queue-01"),
            format!("widgets-queue-01-{role}"),
        ] {
            assert!(fed.contains(&format!("would add {name} ")), "{fed}");
        }
    }
}

#[test]
fn herd_upgrade_keeps_an_old_local_name_until_its_member_is_released() {
    for old in &OLD_LOCAL_NAMES {
        let (fixture, current) = Fixture::with_old_local_name(old);
        let before = fixture.herd_file();
        let name = format!("widgets-{}-queue-01", old.role);

        for retired in [false, true] {
            fixture.record_member(&name, old.template, retired, false);
            let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "\n")
            else {
                return;
            };

            assert_ok(&out);
            let shown = text(&out.stdout);
            assert!(shown.contains(&format!("{} — ", old.migration)), "{shown}");
            assert!(
                shown.contains(&format!(
                    "Not applied: {name} still has the old name, and feed would start a second \
                     member for its task under the new one."
                )),
                "{shown}"
            );
            assert!(!shown.contains("Apply?"), "{shown}");
            assert_eq!(fixture.herd_file(), before);
        }

        for (template, released) in [("issue", false), (old.template, true)] {
            fixture.record_member(&name, template, released, released);
            fs::write(fixture.herds().join("widgets.toml"), &before).unwrap();
            let out = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "\n");
            let shown = out.map(|out| text(&out.stdout).to_string());
            assert_eq!(fixture.herd_file(), current, "{template}: {shown:?}");
        }
    }
}

#[test]
fn herd_upgrade_never_renames_a_template_named_by_hand_or_off_a_local_tracker() {
    for old in &OLD_LOCAL_NAMES {
        let (fixture, current) = Fixture::with_old_local_name(old);
        let listed = || {
            let out = fixture.loopherd(&["herd", "upgrade", "widgets"]);
            assert_ok(&out);
            text(&out.stdout).to_string()
        };
        assert!(listed().contains(old.migration), "{}", listed());

        let by_init = fixture.herd_file();
        fixture.set_local_name(old, &current, "{herd}-r-{id}");
        assert_eq!(listed(), "herd widgets is up to date\n");

        // Without its tracker doc the repo counts as GitHub's.
        fs::write(fixture.herds().join("widgets.toml"), by_init).unwrap();
        fs::remove_file(fixture.repo().join("docs/agents/issue-tracker.md")).unwrap();
        assert!(!listed().contains(old.migration), "{}", listed());
    }
}

#[test]
fn herd_upgrade_gives_a_herd_with_wayfinding_the_labels_and_docs_init_writes() {
    for tracker in TRACKERS {
        let fixture = Fixture::with_herd(tracker);
        let docs = || WAYFINDING_DOCS.map(|doc| repo_file(&fixture, doc));
        let (as_init_writes, herd) = (docs(), fixture.herd_file());
        fixture.forget_wayfinding_setup();
        let github = tracker.contains(&"github");
        let other = tracker.contains(&"other");

        let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "\n") else {
            return;
        };

        assert_ok(&out);
        let shown = text(&out.stdout).replace('\r', "");
        assert!(shown.contains("wayfinding-setup — "), "{shown}");
        assert!(shown.contains("+## Wayfinding tasks\n"), "{shown}");
        assert_eq!(docs()[1], as_init_writes[1], "{tracker:?}: {shown}");
        match other {
            true => assert!(
                shown.contains(
                    "Not changed: docs/agents/issue-tracker.md, as this tracker has no built-in doc"
                ),
                "{shown}"
            ),
            false => assert_eq!(docs()[0], as_init_writes[0], "{tracker:?}: {shown}"),
        }
        let calls = fixture.gh_calls();
        for label in ["research", "prototype"] {
            let create = format!("label create wayfinding:{label} --repo acme/widgets");
            assert_eq!(calls.contains(&create), github, "{tracker:?}: {calls}");
        }
        assert!(!calls.contains("label create wayfinding:domain"), "{calls}");
        assert_eq!(fixture.herd_file(), herd);

        let again = fixture.loopherd(&["herd", "upgrade", "widgets"]);
        assert_eq!(text(&again.stdout), "herd widgets is up to date\n");
    }
}

#[test]
fn herd_upgrade_offers_only_the_labels_to_a_github_herd_whose_docs_have_the_section() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&EVERY_TEMPLATE));
    fixture.gh_json("labels.json", "[]");
    fs::remove_file(fixture.gh_dir().join("calls")).unwrap();

    let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "n\n") else {
        return;
    };

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert!(
        shown.contains("gh label create wayfinding:research --repo acme/widgets"),
        "{shown}"
    );
    assert!(!shown.contains("## Wayfinding tasks"), "{shown}");
    assert!(!fixture.gh_calls().contains("label create"));
    assert!(
        fixture
            .herd_file()
            .contains("declined = [\"wayfinding-setup\"]")
    );
    let again = fixture.loopherd(&["herd", "upgrade", "widgets"]);
    assert_eq!(text(&again.stdout), "herd widgets is up to date\n");
}

#[test]
fn herd_upgrade_shows_the_section_and_stops_offering_it_when_it_can_place_none() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&EVERY_TEMPLATE));
    fs::remove_file(fixture.repo().join("docs/agents/loopherd.md")).unwrap();

    let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "y\n") else {
        return;
    };

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert!(
        shown.contains(
            "Not changed: docs/agents/loopherd.md, which the repo lacks. Add this section to it:"
        ),
        "{shown}"
    );
    assert!(shown.contains("  ## Wayfinding tasks"), "{shown}");
    assert!(shown.contains("Stop offering this? [y/N]"), "{shown}");
    assert!(!shown.contains("Apply?"), "{shown}");
    assert!(!fixture.repo().join("docs/agents/loopherd.md").exists());
    assert!(
        fixture
            .herd_file()
            .contains("declined = [\"wayfinding-setup\"]")
    );
}

#[test]
fn herd_upgrade_shows_the_label_commands_when_gh_fails() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&EVERY_TEMPLATE));
    let herd = fixture.herd_file();
    fixture.fail_gh();

    let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "\n") else {
        return;
    };

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert!(
        shown.contains("Not created: labels on acme/widgets, as "),
        "{shown}"
    );
    for label in ["research", "domain", "prototype"] {
        let create = format!(
            "GH_TOKEN=$(gh auth token --user acme) gh label create wayfinding:{label} \
             --repo acme/widgets"
        );
        assert!(shown.contains(&create), "{shown}");
    }
    assert!(!shown.contains("## Wayfinding tasks"), "{shown}");
    assert!(!shown.contains("Apply?"), "{shown}");
    assert_eq!(fixture.herd_file(), herd);
}

#[test]
fn herd_upgrade_shows_the_section_when_gh_fails_and_offers_it_again_whatever_the_answer() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&EVERY_TEMPLATE));
    let docs = || WAYFINDING_DOCS.map(|doc| repo_file(&fixture, doc));
    let as_init_writes = docs();
    fixture.forget_wayfinding_setup();
    let herd = fixture.herd_file();
    let working_gh = fs::read_to_string(fixture.gh_dir().join("gh")).unwrap();
    fixture.fail_gh();

    let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "y\n") else {
        return;
    };

    assert_ok(&out);
    let shown = text(&out.stdout);
    for doc in WAYFINDING_DOCS {
        assert!(
            shown.contains(&format!("Not changed: {doc}, as ")),
            "{shown}"
        );
    }
    assert!(shown.contains("  ## Wayfinding tasks"), "{shown}");
    assert!(
        shown.contains("gh label create wayfinding:research --repo acme/widgets"),
        "{shown}"
    );
    assert!(!shown.contains("Stop offering this?"), "{shown}");
    assert_eq!(fixture.herd_file(), herd);

    executable(&fixture.gh_dir().join("gh"), &working_gh);
    fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "\n");
    assert_eq!(docs(), as_init_writes);
}

#[test]
fn herd_upgrade_can_decline_the_section_when_something_but_gh_keeps_it_from_settling() {
    let without_origin = |fixture: &Fixture| {
        git(&fixture.repo(), &["remote", "remove", "origin"]);
    };
    let logged_in_as_another = |fixture: &Fixture| {
        fixture.gh_json(
            "auth.json",
            r#"{"hosts": {"github.com": [{"login": "someone"}]}}"#,
        );
    };
    // gh 2.46.0's answer, which has no `auth status --json`.
    let logged_out_of_an_old_gh = |fixture: &Fixture| {
        fixture.gh_json(
            "auth-plain.err",
            "You are not logged into any GitHub hosts. To log in, run: gh auth login\n",
        );
        fixture.gh_json("auth-plain.status", "1");
    };
    let repo_gone = |fixture: &Fixture| {
        let gone = FAKE_GH.replace(
            "fixture=repo.json ;;",
            "echo \"GraphQL: Could not resolve to a Repository with the name 'acme/widgets'. \
             (repository)\" >&2; exit 1 ;;",
        );
        assert_ne!(gone, FAKE_GH);
        executable(&fixture.gh_dir().join("gh"), &gone);
    };
    type Case = (&'static [&'static str], fn(&Fixture), &'static str);
    let cases: [Case; 4] = [
        (TRACKERS[1], without_origin, "has no origin remote"),
        (
            TRACKERS[0],
            logged_in_as_another,
            "gh has no logged-in account acme (found: someone)",
        ),
        (
            TRACKERS[0],
            logged_out_of_an_old_gh,
            "You are not logged into any GitHub hosts",
        ),
        (
            TRACKERS[0],
            repo_gone,
            "Could not resolve to a Repository with the name 'acme/widgets'",
        ),
    ];
    for (tracker, breaks, why) in cases {
        let fixture = Fixture::with_herd(tracker);
        fixture.forget_wayfinding_setup();
        breaks(&fixture);

        let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "y\n") else {
            return;
        };

        assert_ok(&out);
        let shown = text(&out.stdout);
        assert!(shown.contains(why), "{shown}");
        assert!(shown.contains("  ## Wayfinding tasks"), "{shown}");
        assert!(!shown.contains("once gh works"), "{shown}");
        assert!(shown.contains("Stop offering this? [y/N]"), "{shown}");
        assert!(
            fixture
                .herd_file()
                .contains("declined = [\"wayfinding-setup\"]"),
            "{shown}"
        );
    }
}

#[test]
fn herd_upgrade_offers_the_wayfinding_setup_again_once_the_triage_labels_doc_is_fixed() {
    let one_label = "| Role | Label |\n|---|---|\n| `needs-info` | `ready-for-agent` |\n";
    let cases: [(&[&str], bool, &[u8], &str); 5] = [
        (
            TRACKERS[0],
            true,
            PROSE_LABELS.as_bytes(),
            "maps needs-info to \"A ",
        ),
        (
            TRACKERS[0],
            false,
            PROSE_LABELS.as_bytes(),
            "maps needs-info to \"A ",
        ),
        (
            TRACKERS[1],
            false,
            PROSE_LABELS.as_bytes(),
            "maps needs-info to \"A ",
        ),
        (
            TRACKERS[0],
            true,
            one_label.as_bytes(),
            "maps ready-for-agent and needs-info to one label",
        ),
        (TRACKERS[0], true, b"\xff", "can't be read: "),
    ];
    for (tracker, has_sections, broken, why) in cases {
        let fixture = Fixture::with_herd(tracker);
        let docs = || WAYFINDING_DOCS.map(|doc| repo_file(&fixture, doc));
        let as_init_writes = docs();
        match has_sections {
            true => fixture.gh_json("labels.json", "[]"),
            false => fixture.forget_wayfinding_setup(),
        }
        let herd = fixture.herd_file();
        let labels_doc = fixture.repo().join("docs/agents/triage-labels.md");
        let fixed = fs::read(&labels_doc).unwrap();
        fs::write(&labels_doc, broken).unwrap();

        // A yes to any question it asked would decline the offer for good.
        let Some(out) =
            fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], &"y\n".repeat(8))
        else {
            return;
        };

        assert_ok(&out);
        let shown = text(&out.stdout).replace('\r', "");
        assert!(
            shown.contains(&format!("as docs/agents/triage-labels.md {why}")),
            "{shown}"
        );
        assert_eq!(
            shown.contains("  ## Wayfinding tasks"),
            !has_sections,
            "{shown}"
        );
        assert!(!shown.contains("Stop offering this?"), "{shown}");
        assert!(!shown.contains("once gh works"), "{shown}");
        assert!(
            shown.contains(
                "Run loopherd herd upgrade widgets again once docs/agents/triage-labels.md is \
                 fixed."
            ),
            "{shown}"
        );
        assert_eq!(fixture.herd_file(), herd);

        fs::write(&labels_doc, fixed).unwrap();
        fs::remove_file(fixture.gh_dir().join("calls")).ok();
        fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "\n");
        assert_eq!(docs(), as_init_writes);
        let calls = fixture.gh_calls();
        assert_eq!(
            calls.contains("label create wayfinding:research --repo acme/widgets"),
            tracker == TRACKERS[0],
            "{calls}"
        );
    }
}

#[test]
fn herd_upgrade_names_the_labels_a_yes_may_create_when_it_cant_list_them() {
    let fixture = Fixture::with_herd(TRACKERS[0]);
    fixture.forget_wayfinding_setup();
    fixture.gh_json("labels-fail", "HTTP 502: Bad gateway");

    let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "\n") else {
        return;
    };

    assert_ok(&out);
    let shown = text(&out.stdout).replace('\r', "");
    let offer = &shown[..shown.find("Apply?").expect(&shown)];
    assert!(offer.contains("HTTP 502: Bad gateway"), "{shown}");
    for label in ["research", "domain", "prototype"] {
        let create = format!("gh label create wayfinding:{label} --repo acme/widgets");
        assert!(offer.contains(&create), "{shown}");
    }
}

/// What the wayfinding offer shows above its "Apply?".
fn wayfinding_offer(shown: &str) -> &str {
    let from = &shown[shown.find("wayfinding — ").expect(shown)..];
    &from[..from.find("Apply?").expect(shown)]
}

#[test]
fn herd_upgrade_names_the_labels_and_docs_a_yes_to_wayfinding_changes_before_asking() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--with", "groom"]));
    fixture.gh_json("labels.json", r#"[{"name": "Wayfinding:Domain"}]"#);

    let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "\nn\n") else {
        return;
    };

    assert_ok(&out);
    let shown = text(&out.stdout).replace('\r', "");
    assert!(
        wayfinding_offer(&shown).ends_with(
            "A yes also:\n  \
             adds the Wayfinding tasks section to docs/agents/issue-tracker.md (uncommitted)\n  \
             adds the Wayfinding tasks section to docs/agents/loopherd.md (uncommitted)\n  \
             creates label wayfinding:research in acme/widgets\n  \
             creates label wayfinding:prototype in acme/widgets\n"
        ),
        "{shown}"
    );
}

#[test]
fn herd_upgrade_offers_whichever_wayfinding_labels_are_missing_when_listing_them_fails() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--with", "groom"]));
    fixture.gh_json("labels-fail", "HTTP 502: Bad gateway");

    let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "n\nn\n") else {
        return;
    };

    assert_ok(&out);
    let shown = text(&out.stdout).replace('\r', "");
    let (_, labels) = wayfinding_offer(&shown)
        .split_once("docs/agents/loopherd.md (uncommitted)\n")
        .expect(&shown);
    let (says, rest) = labels.split_once(" (").expect(&shown);
    let (error, names) = rest.rsplit_once("): ").expect(&shown);
    assert_eq!(
        says,
        "  creates each of these labels acme/widgets lacks, as listing its labels failed"
    );
    assert!(error.contains("HTTP 502: Bad gateway"), "{shown}");
    assert_eq!(
        names,
        "wayfinding:research, wayfinding:domain, wayfinding:prototype\n"
    );
}

#[test]
fn herd_upgrade_creates_no_wayfinding_label_when_the_repo_has_all_three() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--with", "groom"]));
    fixture.gh_json(
        "labels.json",
        r#"[{"name": "wayfinding:research"}, {"name": "wayfinding:domain"},
            {"name": "wayfinding:prototype"}]"#,
    );
    fs::remove_file(fixture.gh_dir().join("calls")).unwrap();

    let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "\nn\n") else {
        return;
    };

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert!(herd_toml(&fixture)["template"].get("wayfinding").is_some());
    let calls = fixture.gh_calls();
    assert!(calls.contains("label list"), "{calls}");
    assert!(!calls.contains("label create"), "{calls}");
    assert!(
        !wayfinding_offer(&shown).contains("creates label"),
        "{shown}"
    );
}

#[test]
fn herd_upgrade_shows_the_wayfinding_section_for_a_loopherd_doc_init_didnt_write() {
    type Edit = fn(&str) -> String;
    let cases: [(&str, Edit); 4] = [
        ("another doc", |_| {
            "# Our workers\n\n## Checks\n\n- `make`\n".to_string()
        }),
        ("text at the end", |init| format!("{init}\nOurs.\n")),
        ("a whitespace line at the end", |init| format!("{init}  \n")),
        ("prose among the checks", |init| {
            init.replacen("\n- `", "\n- `make lint`\nThen the slow one:\n- `", 1)
        }),
    ];
    for (case, edit) in cases {
        let fixture = Fixture::new(&["acme"]);
        assert_ok(&fixture.init(&["--with", "groom"]));
        let loopherd_doc = fixture.repo().join("docs/agents/loopherd.md");
        let written = fs::read_to_string(&loopherd_doc).unwrap();
        let ours = edit(&written);
        assert_ne!(ours, written, "{case}");
        fs::write(&loopherd_doc, &ours).unwrap();

        let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "\nn\n")
        else {
            return;
        };

        assert_ok(&out);
        let shown = text(&out.stdout);
        assert_eq!(
            fs::read_to_string(&loopherd_doc).unwrap(),
            ours,
            "{case}\n{shown}"
        );
        assert!(
            shown.contains(
                "Not changed: docs/agents/loopherd.md, which isn't the one init writes. \
                 Add this section to it:"
            ),
            "{case}\n{shown}"
        );
        assert!(shown.contains("  ## Wayfinding tasks"), "{case}\n{shown}");
        let offer = wayfinding_offer(&shown);
        assert!(
            offer.contains("docs/agents/issue-tracker.md"),
            "{case}\n{shown}"
        );
        assert!(
            !offer.contains("docs/agents/loopherd.md"),
            "{case}\n{shown}"
        );
    }
}

#[test]
fn herd_upgrade_adds_the_wayfinding_section_in_crlf_to_a_crlf_loopherd_doc() {
    let routed = Fixture::new(&["acme"]);
    assert_ok(&routed.init(&["--with", "groom", "--with", "wayfinding"]));
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--with", "groom"]));
    let loopherd_doc = fixture.repo().join("docs/agents/loopherd.md");
    let crlf = |text: String| text.replace('\n', "\r\n");
    let written = fs::read_to_string(&loopherd_doc).unwrap();
    fs::write(&loopherd_doc, crlf(written)).unwrap();

    let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "\nn\n") else {
        return;
    };

    assert_ok(&out);
    assert_eq!(
        fs::read_to_string(&loopherd_doc).unwrap(),
        crlf(repo_file(&routed, "docs/agents/loopherd.md")),
        "{}",
        text(&out.stdout)
    );
}

#[test]
fn herd_upgrade_adds_the_wayfinding_section_to_a_loopherd_doc_naming_any_checks() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--with", "groom"]));
    let loopherd_doc = fixture.repo().join("docs/agents/loopherd.md");
    let written = fs::read_to_string(&loopherd_doc).unwrap();
    let (before, checks_on) = written.split_once("\n- `").unwrap();
    let edited = format!("{before}\n- `make lint`\n- `{checks_on}");
    fs::write(&loopherd_doc, &edited).unwrap();

    let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "\nn\n") else {
        return;
    };

    assert_ok(&out);
    let now = fs::read_to_string(&loopherd_doc).unwrap();
    let section = now.strip_prefix(&edited).expect(&now);
    assert!(section.starts_with("\n## Wayfinding tasks"), "{now}");
}

#[test]
fn herd_upgrade_says_another_tracker_has_no_built_in_doc_and_shows_the_wayfinding_section() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[
        "--tracker",
        "other",
        "--tracker-desc",
        "Issues live in Linear.",
        "--with",
        "groom",
    ]));
    fill_in_the_source(&fixture);
    let written = repo_file(&fixture, "docs/agents/issue-tracker.md");

    let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], &"\n".repeat(8))
    else {
        return;
    };

    assert_ok(&out);
    let shown = text(&out.stdout).replace('\r', "");
    assert_eq!(repo_file(&fixture, "docs/agents/issue-tracker.md"), written);
    assert!(!shown.contains("isn't the one init writes. Add"), "{shown}");
    assert!(
        shown.contains(
            "Not changed: docs/agents/issue-tracker.md, as this tracker has no built-in doc. \
             Add this section to it:\n  ## Wayfinding tasks"
        ),
        "{shown}"
    );
}

/// The route line init wrote before it ordered the wayfinding labels.
const API_ORDER_ROUTE: &str = r#"([$labels[] | {"wayfinding:research": "research", "wayfinding:domain": "domain-modeling", "wayfinding:prototype": "prototype"}[.] | values][0])"#;

#[test]
fn herd_upgrade_moves_a_github_herds_wayfinding_route_off_the_apis_label_order() {
    let fixture = Fixture::new(&["acme"]);
    fixture.gh_json(
        "issues.json",
        r#"[{"number": 1, "title": "a", "labels": [{"name": "ready-for-agent"}, {"name": "wayfinding:prototype"}, {"name": "wayfinding:research"}]}]"#,
    );
    assert_ok(&fixture.init(&["--with", "groom", "--with", "wayfinding"]));
    let herd_file = fixture.herds().join("widgets.toml");
    let herd = fs::read_to_string(&herd_file).unwrap();
    let route = herd.lines().find(|l| l.contains("as $wayfinding")).unwrap();
    let (_, ordered) = route.split_once("| ").unwrap();
    let ordered = ordered.trim_end_matches(" as $wayfinding");
    fs::write(&herd_file, herd.replacen(ordered, API_ORDER_ROUTE, 1)).unwrap();
    assert_eq!(fixture.github_tasks(), "wayfinding 1 docs prototype a\n");

    // Takes the route and declines the grill-batch offered after it.
    let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "\nn\n") else {
        return;
    };

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert!(shown.contains("wayfinding-order — "), "{shown}");
    let upgraded = fs::read_to_string(&herd_file).unwrap();
    let undeclined: Vec<&str> = (upgraded.lines())
        .filter(|line| !line.starts_with("declined = "))
        .collect();
    assert_eq!(undeclined, herd.lines().collect::<Vec<_>>(), "{shown}");
    assert_eq!(fixture.github_tasks(), "wayfinding 1 docs research a\n");
    assert!(!shown.contains("Not applied: [queue]'s source"), "{shown}");
}

const GRILL_BATCH_ISSUES: &str = r#"[
  {"number": 7, "title": "Add the frobnicator!", "labels": [{"name": "ready-for-agent"}]},
  {"number": 21, "title": "Pick a queue model", "labels": [{"name": "grilling"}, {"name": "Grill:Batch"}]},
  {"number": 22, "title": "Name the herd", "labels": [{"name": "grilling"}, {"name": "ready-for-agent"}]},
  {"number": 23, "title": "Settle merges", "labels": [{"name": "grilling"}, {"name": "grill:batch"}, {"name": "needs-info"}]},
  {"number": 24, "title": "Unready", "labels": []},
  {"number": 25, "title": "Survey queues", "labels": [{"name": "ready-for-agent"}, {"name": "wayfinding:research"}]},
  {"number": 26, "title": "Blocked grill", "labels": [{"name": "grilling"}, {"name": "grill:batch"}, {"name": "blocked"}]}
]"#;

fn grill_batch(fixture: &Fixture) -> toml::Table {
    herd_toml(fixture)["template"]["grill-batch"]
        .as_table()
        .expect("a [template.grill-batch]")
        .clone()
}

/// The herd file's comment lines, their `#` dropped and joined on single spaces.
fn herd_comment_text(fixture: &Fixture) -> String {
    let herd = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();
    herd.lines()
        .filter_map(|line| line.trim_start().strip_prefix('#'))
        .flat_map(str::split_whitespace)
        .collect::<Vec<_>>()
        .join(" ")
}

fn grill_batch_prompt(fixture: &Fixture) -> String {
    fs::read_to_string(fixture.herds().join("widgets-grill-batch.md")).unwrap()
}

#[test]
fn with_grill_batch_the_github_queue_routes_batch_grills_ready_or_not_and_leaves_out_live_ones() {
    let fixture = Fixture::new(&["acme"]);
    fixture.gh_json("issues.json", GRILL_BATCH_ISSUES);

    assert_ok(&fixture.init(&["--with", "grill-batch"]));

    let queue = herd_toml(&fixture)["queue"].as_table().unwrap().clone();
    assert!(!queue.contains_key("template"), "{queue:?}");
    assert_eq!(
        queue["templates"],
        toml::Value::Array(vec!["issue".into(), "grill-batch".into()])
    );
    assert_eq!(
        fixture.github_tasks(),
        "issue 7 feat tdd add-the-frobnicator\n\
         grill-batch 21 docs grilling pick-a-queue-model\n\
         issue 25 feat tdd survey-queues\n"
    );
}

#[test]
fn with_grill_batch_and_wayfinding_the_github_queue_routes_to_all_three_templates() {
    let fixture = Fixture::new(&["acme"]);
    fixture.gh_json("issues.json", GRILL_BATCH_ISSUES);

    assert_ok(&fixture.init(&["--with", "wayfinding", "--with", "grill-batch"]));

    assert_eq!(
        herd_toml(&fixture)["queue"]["templates"],
        toml::Value::Array(vec![
            "issue".into(),
            "wayfinding".into(),
            "grill-batch".into()
        ])
    );
    assert_eq!(
        fixture.github_tasks(),
        "issue 7 feat tdd add-the-frobnicator\n\
         grill-batch 21 docs grilling pick-a-queue-model\n\
         wayfinding 25 docs research survey-queues\n"
    );
}

#[test]
fn with_grill_batch_the_github_backlog_keeps_live_grills_and_waiting_batches() {
    let fixture = Fixture::new(&["acme"]);
    fixture.gh_json("issues.json", GRILL_BATCH_ISSUES);
    assert_ok(&fixture.init(&["--with", "grill-batch"]));

    let backlog = fixture.herd_get("queue.backlog");
    let path = fakes::path_before([fixture.gh_dir()]);
    let out = fakes::snippet_sh()
        .args(["-c", &backlog])
        .env("PATH", path)
        .output()
        .unwrap();

    assert_ok(&out);
    assert_eq!(
        text(&out.stdout),
        "22 Name the herd\n23 Settle merges\n24 Unready\n"
    );
}

#[test]
fn the_github_grill_batch_template_takes_the_issues_settings_on_a_docs_branch() {
    let fixture = Fixture::new(&["acme"]);

    assert_ok(&fixture.init(&["--with", "grill-batch", "--context-limit", "150000"]));

    let template = grill_batch(&fixture);
    let issue = herd_toml(&fixture)["template"]["issue"].clone();
    let mut keys: Vec<&str> = template.keys().map(String::as_str).collect();
    keys.sort();
    assert_eq!(
        keys,
        [
            "branch",
            "context_limit",
            "done",
            "fold",
            "merged",
            "name",
            "params",
            "prompt_file"
        ]
    );
    assert_eq!(template["params"], issue["params"]);
    assert_eq!(template["name"].as_str(), Some("wid-grill-batch-{number}"));
    assert_eq!(template["branch"].as_str(), Some("docs/{number}-{slug}"));
    assert_eq!(template["merged"], issue["merged"]);
    assert_eq!(template["context_limit"], issue["context_limit"]);
    assert_eq!(
        template["prompt_file"].as_str(),
        Some("widgets-grill-batch.md")
    );
    assert_eq!(template["fold"].as_bool(), Some(true));
}

impl Fixture {
    /// Whether the grill-batch `done` check passes for issue 21, with gh
    /// answering `issue view` from `issue`.
    fn github_batch_done(&self, issue: &str) -> bool {
        self.gh_json("issue.json", issue);
        let done = grill_batch(self)["done"]
            .as_str()
            .unwrap()
            .replace("{number}", "21");
        let path = fakes::path_before([self.gh_dir()]);
        fakes::snippet_sh()
            .args(["-c", &done])
            .env("PATH", path)
            .status()
            .unwrap()
            .success()
    }
}

#[test]
fn the_github_grill_batch_is_done_once_its_issue_is_closed_or_waits_on_the_human() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--with", "grill-batch"]));

    assert!(fixture.github_batch_done(r#"{"state": "CLOSED", "labels": []}"#));
    assert!(fixture.github_batch_done(
        r#"{"state": "OPEN", "labels": [{"name": "grilling"}, {"name": "Needs-Info"}]}"#
    ));
    assert!(!fixture.github_batch_done(
        r#"{"state": "OPEN", "labels": [{"name": "grilling"}, {"name": "grill:batch"}]}"#
    ));
}

#[test]
fn the_github_grill_batch_prompt_posts_a_batch_waits_then_writes_the_accepted_decision() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--with", "grill-batch"]));

    let prompt = grill_batch_prompt(&fixture);

    let gh = "GH_TOKEN=$(gh auth token --user {gh_account}) gh";
    assert_has(
        &prompt,
        &[
            "You're {name}, batch-grilling GitHub issue #{number} of acme/widgets",
            &format!("`{gh} issue view {{number}} --repo acme/widgets --comments`"),
            &format!(
                "`{gh} issue comment {{number}} --repo acme/widgets --body \"claimed by {{name}}\"`"
            ),
            "nothing is filed, marked ready,\ncommitted or pushed",
            "`Batch grill #{number}, round <k>`",
            "Invoke the `grilling` skill, in batch mode",
            &format!("`{gh} issue comment {{number}} --repo acme/widgets --body-file <file>`"),
            &format!("`{gh} issue edit {{number}} --repo acme/widgets --add-label needs-info`"),
            "`loopherd release {name}`",
            "`accept all`",
            "`discuss <n>`",
            "`docs/adr/<NNNN>-<slug>.md`",
            "the body ending with the line `Closes #{number}`",
            "`loopherd report --kind done \"<PR link and one-line summary>\"`",
        ],
    );
    let post = prompt.find("--body-file").unwrap();
    let report = prompt.find("--kind question \"#{number}: batch").unwrap();
    let wait = prompt.find("--add-label needs-info").unwrap();
    assert!(post < report && report < wait, "{prompt}");
}

const UNRECOGNIZED_ANSWER_BRANCHES: [&str; 5] = [
    "leaving out your own: those starting `claimed by`, `No answer found` or `No accept all`.",
    "comment \"No answer found after round <k>\" as you post a batch",
    "**Comments, but none is `accept all`, an override or `discuss`**",
    "Comment \"No accept all, override or discuss found after round <k>\" as you post a batch",
    "stop as in step 4, but with this report instead, as step 4's reads like round 1 again:",
];

fn one_line(prompt: &str) -> String {
    prompt.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[test]
fn off_a_local_tracker_the_batch_has_the_human_tell_the_shepherd_and_a_non_answer_asks_again() {
    let trackers: [&[&str]; 2] = [
        &[],
        &[
            "--tracker",
            "other",
            "--tracker-desc",
            "Issues live in Linear.",
        ],
    ];
    for tracker in trackers {
        let fixture = Fixture::new(&["acme"]);
        assert_ok(&fixture.init(&[tracker, &["--with", "grill-batch"]].concat()));

        let prompt = one_line(&grill_batch_prompt(&fixture));

        assert_has(&prompt, &UNRECOGNIZED_ANSWER_BRANCHES);
        assert_has(
            &prompt,
            &[
                "`discuss <n>` to take a question back out. Then tell the shepherd you replied: nothing watches for it here.\"",
                "`loopherd report --kind question \"#{number}: no recognized answer to round <k>; reply there with accept all, an override by number (3: <your answer>) or discuss <n>, then tell the shepherd\"`",
            ],
        );
    }
}

#[test]
fn a_local_batch_is_answered_through_its_relayer_and_a_non_answer_asks_again() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--tracker", "local", "--with", "grill-batch"]));

    let prompt = one_line(&grill_batch_prompt(&fixture));

    assert_has(&prompt, &UNRECOGNIZED_ANSWER_BRANCHES);
    assert_has(
        &prompt,
        &[
            "`discuss <n>` to take a question back out.\" 3. Post it",
            "`loopherd report --kind question \"{id}: no recognized answer to round <k> in {path} on {branch}; answer with accept all, an override by number (3: <your answer>) or discuss <n>\"`",
        ],
    );
}

#[test]
fn with_grill_batch_init_creates_the_grilling_labels_where_missing() {
    let fixture = Fixture::new(&["acme"]);
    fixture.gh_json("labels.json", r#"[{"name": "Grilling"}]"#);

    assert_ok(&fixture.init(&["--with", "grill-batch"]));

    let calls = fixture.gh_calls();
    assert!(
        calls.contains("label create grill:batch --repo acme/widgets"),
        "{calls}"
    );
    assert!(!calls.contains("label create grilling"), "{calls}");
}

#[test]
fn without_grill_batch_init_creates_no_grilling_label_and_writes_no_prompt() {
    let fixture = Fixture::new(&["acme"]);

    assert_ok(&fixture.init(&[]));

    assert!(
        !fixture.gh_calls().contains("grill"),
        "{}",
        fixture.gh_calls()
    );
    assert!(!fixture.herds().join("widgets-grill-batch.md").exists());
    assert!(herd_toml(&fixture)["template"].get("grill-batch").is_none());
}

#[test]
fn with_grill_batch_herds_is_valid_and_feed_names_the_batch_members_template() {
    let fixture = Fixture::new(&["acme"]);
    fixture.gh_json("issues.json", GRILL_BATCH_ISSUES);
    assert_ok(&fixture.init(&["--with", "grill-batch", "--max", "4"]));

    let herds = fixture.loopherd(&["herds"]);
    let feed = fixture.loopherd(&["feed", "widgets", "--dry-run"]);

    assert_ok(&herds);
    assert!(
        text(&herds.stdout).contains("templates issue, grill-batch"),
        "{}",
        text(&herds.stdout)
    );
    assert_ok(&feed);
    assert!(
        text(&feed.stdout).contains("would add wid-grill-batch-21 (template grill-batch)"),
        "{}",
        text(&feed.stdout)
    );
}

#[test]
fn init_prints_the_grill_batch_prompt_it_wrote() {
    let fixture = Fixture::new(&["acme"]);

    let out = fixture.init(&["--with", "grill-batch"]);

    assert_ok(&out);
    assert!(
        text(&out.stdout).contains(&format!(
            "wrote {}",
            fixture.herds().join("widgets-grill-batch.md").display()
        )),
        "{}",
        text(&out.stdout)
    );
}

#[test]
fn init_refuses_changing_nothing_when_the_grill_batch_prompt_exists() {
    let fixture = Fixture::new(&["acme"]);
    fs::create_dir_all(fixture.herds()).unwrap();
    fs::write(fixture.herds().join("widgets-grill-batch.md"), "mine").unwrap();
    let before = fixture.config_listing();

    let out = fixture.init(&["--with", "grill-batch"]);

    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        text(&out.stderr),
        format!(
            "loopherd init: {} already exists; init never replaces a grill-batch prompt\n",
            fixture.herds().join("widgets-grill-batch.md").display()
        )
    );
    assert_eq!(fixture.config_listing(), before);
    assert_eq!(fixture.gh_calls(), "");
}

#[cfg(unix)]
#[test]
fn a_failed_grill_batch_prompt_or_herd_file_write_leaves_no_file() {
    for file in ["widgets-grill-batch.md", "widgets.toml"] {
        let fixture = Fixture::new(&["acme"]);

        // A local herd's batch prompt is a block longer than its grill prompt, written before it.
        let out = fixture
            .init_failing_to_write_with(file, &["--tracker", "local", "--with", "grill-batch"]);

        assert_eq!(out.status.code(), Some(1), "{file}");
        assert!(!fixture.herds().exists(), "{file}");
    }
}

#[test]
fn diff_shows_the_grill_batch_template_and_prompt_init_would_add() {
    let batch = Fixture::new(&["acme"]);
    assert_ok(&batch.init(&["--with", "grill-batch"]));
    let plain = Fixture::new(&["acme"]);
    assert_ok(&plain.init(&[]));

    let unchanged = batch.init(&["--diff"]);
    let added = plain.init(&["--diff", "--with", "grill-batch"]);

    assert_ok(&unchanged);
    assert_eq!(text(&unchanged.stdout), "");
    assert_eq!(added.status.code(), Some(1), "{}", text(&added.stderr));
    let shown = text(&added.stdout);
    assert!(shown.contains("\n+[template.grill-batch]\n"), "{shown}");
    assert!(
        shown.contains("\n+templates = [\"issue\", \"grill-batch\"]\n"),
        "{shown}"
    );
    assert!(
        shown.contains(&format!(
            "+++ {} (init now)",
            plain.herds().join("widgets-grill-batch.md").display()
        )),
        "{shown}"
    );
}

#[test]
fn a_local_tracker_takes_grill_batch_named_by_id_on_a_docs_branch() {
    let fixture = Fixture::new(&["acme"]);

    assert_ok(&fixture.init(&[
        "--tracker",
        "local",
        "--with",
        "grill-batch",
        "--context-limit",
        "150000",
    ]));

    let template = grill_batch(&fixture);
    assert_eq!(template["context_limit"].as_integer(), Some(150000));
    let issue = herd_toml(&fixture)["template"]["issue"].clone();
    assert_eq!(template["params"], issue["params"]);
    assert_eq!(template["name"].as_str(), Some("wid-{id}-grill-batch"));
    assert_eq!(template["branch"].as_str(), Some("docs/{id}-{slug}"));
    assert_eq!(
        template["prompt_file"].as_str(),
        Some("widgets-grill-batch.md")
    );
    assert_eq!(
        herd_toml(&fixture)["queue"]["templates"],
        toml::Value::Array(vec!["issue".into(), "grill-batch".into()])
    );
}

#[test]
fn a_local_grill_batch_member_never_takes_a_plain_issues_name() {
    let fixture = Fixture::new(&["acme"]);
    fixture.push_local_issues_to_plain_origin(&[
        (
            ".scratch/q/issues/01-pick.md",
            "Status: grilling grill:batch\n",
        ),
        (
            ".scratch/grill-batch-q/issues/01-build.md",
            "Status: ready-for-agent\n",
        ),
    ]);
    assert_ok(&fixture.init(&["--tracker", "local", "--with", "grill-batch", "--max", "4"]));

    let feed = fixture.loopherd(&["feed", "widgets", "--dry-run"]);

    assert_ok(&feed);
    let fed = text(&feed.stdout);
    assert!(
        fed.contains("would add wid-grill-batch-q-01 (template issue)"),
        "{fed}"
    );
    assert!(
        fed.contains("would add wid-q-01-grill-batch (template grill-batch)"),
        "{fed}"
    );
}

const LOCAL_GRILL_ISSUES: &[(&str, &str)] = &[
    (".scratch/f/issues/01-plain.md", "Status: ready-for-agent\n"),
    (
        ".scratch/f/issues/02-pick-a-queue.md",
        "Status: grilling grill:batch\n",
    ),
    (
        ".scratch/f/issues/03-survey.md",
        "**Status:** Grill:Batch, wayfinding:research, Grilling, ready-for-agent\n",
    ),
    (
        ".scratch/f/issues/04-live.md",
        "Status: grilling ready-for-agent\n",
    ),
    (
        ".scratch/f/issues/05-waiting.md",
        "Status: grilling grill:batch needs-info\n",
    ),
    (
        ".scratch/f/issues/06-blocked.md",
        "Status: grilling grill:batch blocked\n",
    ),
];

impl Fixture {
    fn run_source(&self, env: &[(String, String)], herd: &str) -> Output {
        let source = self.loopherd(&["herd", "get", herd, "queue.source"]);
        let source: String =
            toml::from_str::<toml::Table>(&format!("v = {}", text(&source.stdout))).unwrap()["v"]
                .as_str()
                .unwrap()
                .into();
        self.run(
            fakes::snippet_sh()
                .args(["-c", &source])
                .envs(env.iter().map(|(k, v)| (k, v))),
        )
    }
}

#[test]
fn with_grill_batch_the_local_queue_routes_batch_grills_ready_or_not_and_leaves_out_live_ones() {
    let fixture = Fixture::new(&["acme"]);
    let env = fixture.push_local_issues(LOCAL_GRILL_ISSUES);
    assert_ok(&fixture.init(&[
        "--tracker",
        "local",
        "--with",
        "wayfinding",
        "--with",
        "grill-batch",
    ]));

    let tasks = fixture.run_source(&env, "widgets");

    assert_ok(&tasks);
    assert_eq!(
        text(&tasks.stdout),
        "issue f-01 feat tdd plain .scratch/f/issues/01-plain.md\n\
         grill-batch f-02 docs grilling pick-a-queue .scratch/f/issues/02-pick-a-queue.md\n\
         grill-batch f-03 docs grilling survey .scratch/f/issues/03-survey.md\n"
    );
}

#[test]
fn with_only_grill_batch_the_local_queue_routes_batch_grills_and_any_other_issue_to_issue() {
    let fixture = Fixture::new(&["acme"]);
    let env = fixture.push_local_issues(LOCAL_GRILL_ISSUES);
    assert_ok(&fixture.init(&["--tracker", "local", "--with", "grill-batch"]));

    let tasks = fixture.run_source(&env, "widgets");

    assert_ok(&tasks);
    assert_eq!(
        text(&tasks.stdout),
        "issue f-01 feat tdd plain .scratch/f/issues/01-plain.md\n\
         grill-batch f-02 docs grilling pick-a-queue .scratch/f/issues/02-pick-a-queue.md\n\
         grill-batch f-03 docs grilling survey .scratch/f/issues/03-survey.md\n"
    );
}

#[test]
fn a_local_herd_cuts_a_batch_grills_id_to_fit_its_name_and_skips_it_when_none_fits() {
    // "f-02" fills what a 15-character herd leaves a grill-batch id; 16 leave too little.
    let tasks = |herd: &str| {
        let fixture = Fixture::new(&["acme"]);
        let env = fixture.push_local_issues(&[
            (".scratch/f/issues/01-plain.md", "Status: ready-for-agent\n"),
            (
                ".scratch/f/issues/02-pick-a-queue.md",
                "Status: grilling grill:batch\n",
            ),
        ]);
        assert_ok(&fixture.init(&[
            "--tracker",
            "local",
            "--with",
            "grill-batch",
            "--herd",
            herd,
        ]));
        fixture.name_members_by_herd(herd);
        fixture.run_source(&env, herd)
    };

    let fitting = tasks("herd-of-fifteen");
    let skipping = tasks("herd-of-sixteenn");

    assert_ok(&fitting);
    assert_eq!(
        text(&fitting.stdout),
        "issue f-01 feat tdd plain .scratch/f/issues/01-plain.md\n\
         grill-batch f-02 docs grilling pick-a-queue .scratch/f/issues/02-pick-a-queue.md\n"
    );
    assert_ok(&skipping);
    assert_eq!(
        text(&skipping.stdout),
        "issue f-01 feat tdd plain .scratch/f/issues/01-plain.md\n"
    );
    assert!(
        text(&skipping.stderr).contains(
            "skipped .scratch/f/issues/02-pick-a-queue.md: the herd name leaves no room for its grill-batch name"
        ),
        "{}",
        text(&skipping.stderr)
    );
}

impl Fixture {
    /// Pushes `text` at `path` as the only commit past main on origin's `branch`.
    fn push_issue_branch(&self, branch: &str, path: &str, text: &str) {
        let origin = self.root.path().join("origin.git");
        git(&self.repo(), &["checkout", "-q", "-b", branch]);
        fs::write(self.repo().join(path), text).unwrap();
        git(
            &self.repo(),
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-qam",
                "batch",
            ],
        );
        git(
            &self.repo(),
            &[
                "push",
                "-q",
                origin.to_str().unwrap(),
                &format!("HEAD:refs/heads/{branch}"),
            ],
        );
        git(&self.repo(), &["checkout", "-q", "-"]);
    }

    /// The exit code of the grill-batch done check for `path` on `branch`.
    /// Fills `{path}` and `{branch}` shell-quoted, as feed does.
    fn local_batch_done(&self, env: &[(String, String)], path: &str, branch: &str) -> Option<i32> {
        let quote = |value: &str| format!("'{}'", value.replace('\'', r"'\''"));
        let done = self
            .herd_get("template.grill-batch.done")
            .replace("{path}", &quote(path))
            .replace("{branch}", &quote(branch))
            .replace("{{", "{")
            .replace("}}", "}");
        self.run(
            fakes::snippet_sh()
                .args(["-c", &done])
                .envs(env.iter().map(|(k, v)| (k, v))),
        )
        .status
        .code()
    }
}

#[test]
fn the_local_grill_batch_is_done_once_main_closes_it_or_its_branch_waits_on_the_human() {
    let fixture = Fixture::new(&["acme"]);
    let env = fixture.push_local_issues(&[
        (".scratch/f/issues/01-settled.md", "Status: resolved\n"),
        (
            ".scratch/f/issues/02-waiting.md",
            "Status: grilling grill:batch\n",
        ),
        (
            ".scratch/f/issues/03-unposted.md",
            "Status: grilling grill:batch\n",
        ),
        (
            ".scratch/f/issues/04-no-branch.md",
            "Status: grilling grill:batch\n",
        ),
    ]);
    fixture.push_issue_branch(
        "docs/f-02-waiting",
        ".scratch/f/issues/02-waiting.md",
        "Status: Needs-Info grilling grill:batch\n\n## Comments\n\nBatch grill f-02, round 1\n",
    );
    fixture.push_issue_branch(
        "docs/f-03-unposted",
        ".scratch/f/issues/03-unposted.md",
        "Status: claimed\n\n## Comments\n\nStatus: needs-info\n",
    );
    assert_ok(&fixture.init(&["--tracker", "local", "--with", "grill-batch"]));
    let done = |path, branch| fixture.local_batch_done(&env, path, branch);

    assert_eq!(
        done(".scratch/f/issues/01-settled.md", "docs/f-01-settled"),
        Some(0)
    );
    assert_eq!(
        done(".scratch/f/issues/02-waiting.md", "docs/f-02-waiting"),
        Some(0)
    );
    assert_eq!(
        done(".scratch/f/issues/03-unposted.md", "docs/f-03-unposted"),
        Some(1)
    );
    assert_eq!(
        done(".scratch/f/issues/04-no-branch.md", "docs/f-04-no-branch"),
        Some(1)
    );
    assert_eq!(
        done(".scratch/f/issues/05-no-file.md", "docs/f-02-waiting"),
        Some(1)
    );
}

#[test]
fn the_local_grill_batch_prompt_posts_its_batch_as_a_commit_on_its_own_branch() {
    let fixture = Fixture::new(&["acme"]);

    assert_ok(&fixture.init(&["--tracker", "local", "--with", "grill-batch"]));

    let prompt = grill_batch_prompt(&fixture);
    let one_line = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
    assert_has(
        &one_line,
        &[
            "batch-grilling the local issue {path}",
            "`Batch grill {id}, round <k>`",
            "append it under {path}'s `## Comments` (adding the heading if it's missing) and commit. Push nothing yet.",
            "\"{id}: batch posted in {path} on {branch}, waiting on your answer\"",
            "then set {path}'s `Status:` line to `needs-info grilling grill:batch`, commit, and push the branch as {gh_account}: `GH_TOKEN=$(gh auth token --user {gh_account}) git -c credential.helper=",
            "opening no pull request (if it fails, report that instead). That lets the herd reap you",
            "relays that answer checks out `origin/{branch}` detached in its own worktree, appends the answer under your batch in {path}, sets its `Status:` line back to `grilling grill:batch`, commits, pushes as {gh_account} with `GH_TOKEN=$(gh auth token --user {gh_account}) git -c credential.helper= -c credential.helper='!gh auth git-credential' push origin HEAD:{branch}` and switches back, then runs",
            "The next feed fast-forwards {branch} to origin's",
            "`loopherd release --keep-branch {name}`",
        ],
    );
    assert!(!prompt.contains("{number}"), "{prompt}");
    let golden = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/init/local-grill-batch-prompt.md");
    assert_eq!(prompt, fs::read_to_string(&golden).unwrap());
}

#[test]
fn without_github_the_local_grill_batch_pushes_its_batch_with_plain_git() {
    let fixture = Fixture::new(&["acme"]);
    fixture.push_local_issues_to_plain_origin(LOCAL_GRILL_ISSUES);
    fixture.fail_gh();

    assert_ok(&fixture.init(&["--tracker", "local", "--with", "grill-batch"]));

    let prompt = grill_batch_prompt(&fixture);
    let one_line = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
    assert_has(
        &one_line,
        &["commit, and push the branch with `git push -u origin HEAD`, opening no pull request"],
    );
    for unexpected in ["`gh ", "GH_TOKEN", "acme"] {
        assert!(!prompt.contains(unexpected), "{unexpected:?} in\n{prompt}");
    }
}

#[test]
fn with_grill_batch_the_local_backlog_keeps_live_grills_and_waiting_batches() {
    let fixture = Fixture::new(&["acme"]);
    let env = fixture.push_local_issues(LOCAL_GRILL_ISSUES);
    assert_ok(&fixture.init(&["--tracker", "local", "--with", "grill-batch"]));

    let backlog = fixture.run(
        fakes::snippet_sh()
            .args(["-c", &fixture.herd_get("queue.backlog")])
            .envs(env.iter().map(|(k, v)| (k, v))),
    );

    assert_ok(&backlog);
    assert_eq!(
        text(&backlog.stdout),
        ".scratch/f/issues/04-live.md 04-live\n\
         .scratch/f/issues/05-waiting.md 05-waiting\n"
    );
}

#[test]
fn herd_upgrade_gives_a_local_herd_without_grill_batch_the_herd_file_and_prompt_init_writes() {
    let local = [
        "--tracker",
        "local",
        "--with",
        "groom",
        "--with",
        "wayfinding",
    ];
    for (by_herd, name) in [
        (false, "wid-{id}-grill-batch"),
        (true, "{herd}-{id}-grill-batch"),
    ] {
        let routed = Fixture::new(&["acme"]);
        assert_ok(&routed.init(&[&local[..], &["--with", "grill-batch"]].concat()));
        let fixture = Fixture::new(&["acme"]);
        assert_ok(&fixture.init(&local));
        if by_herd {
            routed.name_members_by_herd("widgets");
            fixture.name_members_by_herd("widgets");
        }

        let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "\n\n")
        else {
            return;
        };

        assert_ok(&out);
        let shown = text(&out.stdout);
        assert!(
            shown.contains("grill-batch — Adds [template.grill-batch]"),
            "{shown}"
        );
        // Upgrade adds a template at the file's end, so the tables and every line,
        // comments included, are compared, not their order.
        let herd_file = |fixture: &Fixture| {
            let root = fixture.root.path().display().to_string();
            let text = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();
            let mut lines: Vec<_> = text.lines().map(|l| l.replace(&root, "<root>")).collect();
            lines.sort();
            (
                format!("{:?}", herd_toml(fixture)).replace(&root, "<root>"),
                lines,
            )
        };
        assert_eq!(grill_batch(&fixture)["name"].as_str(), Some(name));
        assert_eq!(herd_file(&fixture), herd_file(&routed), "{shown}");
        assert_eq!(grill_batch_prompt(&fixture), grill_batch_prompt(&routed));
        assert_eq!(grill_prompt(&fixture), grill_prompt(&routed), "{shown}");
        assert_ok(&fixture.loopherd(&["herds"]));
    }
}

#[cfg(unix)]
#[test]
fn on_a_terminal_a_local_tracker_is_asked_for_grill_batch_and_the_summary_shows_the_answer() {
    for (answer, shown_as) in [("", "yes"), ("n", "no")] {
        let fixture = Fixture::new(&["acme"]);
        let env = fixture.commit_local_issues_under_github_origin(LOCAL_ISSUES);
        fixture.fail_gh();
        let envs: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let typed = [
            "", "", "", // repo, herd name, member prefix
            "", // github or not
            "", // max
            "", // lead
            "", // merge_guard
            "", // context_limit
            "", // default branch
            "", // groom
            "", // wayfinding
            answer, "", // confirm
        ];

        let out = fixture.on_terminal_with(
            &envs,
            &["--check", "cargo test", "--tracker", "local"],
            &(typed.join("\n") + "\n"),
        );

        let shown = text(&out.stdout);
        assert!(shown.contains("Add a grill-batch template"), "{shown}");
        assert!(
            shown.contains(&format!("  grill-batch {shown_as}\r\n")),
            "{shown}"
        );
        assert_eq!(
            herd_toml(&fixture)["template"].get("grill-batch").is_some(),
            answer.is_empty(),
            "{shown}"
        );
    }
}

#[test]
fn with_grill_batch_another_tracker_leaves_routing_and_done_to_fill_in() {
    let fixture = Fixture::new(&["acme"]);

    let out = fixture.init(&[
        "--tracker",
        "other",
        "--tracker-desc",
        "Issues live in Linear.",
        "--with",
        "grill-batch",
    ]);

    assert_ok(&out);
    let herd = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();
    assert!(
        herd.contains("templates = [\"issue\", \"grill-batch\"]"),
        "{herd}"
    );
    assert!(herd.contains("<template> is\n# grill-batch"), "{herd}");
    assert!(
        herd.contains("once task {number} is closed, or open and\n# marked needs-info"),
        "{herd}"
    );
    assert!(
        text(&out.stdout).contains("[template.grill-batch] done"),
        "{}",
        text(&out.stdout)
    );
    assert_has(
        &grill_batch_prompt(&fixture),
        &[
            "batch-grilling task {number}",
            "`Batch grill #{number}, round <k>`",
            "(fill in)",
        ],
    );
}

#[test]
fn the_lead_hands_a_grills_reported_pr_to_land_without_a_reviewer() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[]));

    let lead = fs::read_to_string(fixture.herds().join("widgets-lead.md")).unwrap();

    assert_has(
        &lead,
        &[
            "On a grill's `done`, start no reviewer",
            "Hand its PR to\n`loopherd land <n> <full head sha>`",
            "land waits for its checks, then merges it with merge on, or asks\nthe human with it off",
            "send that to the grill with\n`loopherd tell`, but only after its `done`",
        ],
    );
    assert!(!lead.contains("Its merge line takes the head"), "{lead}");
}

#[test]
fn without_github_the_lead_merges_a_grills_branch_itself_as_land_takes_only_prs() {
    let fixture = Fixture::new(&["acme"]);
    let env = fixture.commit_local_issues_under_github_origin(LOCAL_ISSUES);
    let mut args = vec!["init", "--tracker", "local", "--no-github"];
    args.extend(Fixture::CHECKS);
    assert_ok(&fixture.loopherd_with(&env, &args));

    let lead = fs::read_to_string(fixture.herds().join("widgets-lead.md")).unwrap();

    assert_has(
        &lead,
        &[
            "On a grill's `done`, start no reviewer",
            "With merge off, relay it as a merge question.",
        ],
    );
    assert!(!lead.contains("loopherd land"), "{lead}");
}

#[test]
fn with_grill_batch_the_lead_and_the_loopherd_doc_say_how_a_batch_is_released() {
    for args in [
        &[][..],
        &["--tracker", "other", "--tracker-desc", "Linear."][..],
    ] {
        let fixture = Fixture::new(&["acme"]);
        let mut with = args.to_vec();
        with.extend(["--with", "grill-batch"]);
        assert_ok(&fixture.init(&with));

        let lead = fs::read_to_string(fixture.herds().join("widgets-lead.md")).unwrap();
        let doc = repo_file(&fixture, "docs/agents/loopherd.md");

        for text in [&lead, &doc] {
            assert_has(
                text,
                &["grill:batch", "needs-info", "`loopherd release <member>`"],
            );
        }
        assert!(!lead.contains("Grilling is always the human's."), "{lead}");
    }
}

#[test]
fn with_grill_batch_a_local_herds_docs_and_lead_say_who_records_the_answer_and_releases() {
    let fixture = Fixture::new(&["acme"]);

    assert_ok(&fixture.init(&["--tracker", "local", "--with", "grill-batch"]));

    let tracker_doc = repo_file(&fixture, "docs/agents/issue-tracker.md");
    let section = &tracker_doc[tracker_doc
        .find("## Batch grills")
        .expect("a ## Batch grills section")..];
    let lead = fs::read_to_string(fixture.herds().join("widgets-lead.md")).unwrap();
    let one_line = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    // The docs are read wherever the relayer runs; the lead's prompt is filled on its host.
    for (text, account) in [
        (section, "acme"),
        (&repo_file(&fixture, "docs/agents/loopherd.md"), "acme"),
        (&lead, "{gh_account}"),
    ] {
        assert_has(
            &one_line(text),
            &[
                "grill:batch",
                "wherever they read",
                "own worktree, never the member's",
                "checks out `origin/<branch>` detached",
                "appends the answer under the batch",
                "back to `grilling grill:batch`",
                &format!(
                    "pushes as {account} with `GH_TOKEN=$(gh auth token --user {account}) git -c credential.helper= -c credential.helper='!gh auth git-credential' push origin HEAD:<branch>` and switches back"
                ),
                "`loopherd release --keep-branch <member>`",
                "fast-forwards the kept branch to origin's",
            ],
        );
    }
    assert!(!lead.contains("drops needs-info"), "{lead}");
    assert_has(
        &herd_comment_text(&fixture),
        &[
            "pushes as acme with `GH_TOKEN=$(gh auth token --user acme) git -c credential.helper= -c credential.helper='!gh auth git-credential' push origin HEAD:<branch>` and switches back, then runs `loopherd release --keep-branch <member>`",
        ],
    );
}

#[test]
fn with_grill_batch_a_local_herd_without_github_relays_with_a_plain_push_and_switches_back() {
    let fixture = Fixture::new(&["acme"]);
    let env = fixture.commit_local_issues_under_github_origin(LOCAL_ISSUES);
    fixture.fail_gh();
    let mut args = vec![
        "init",
        "--tracker",
        "local",
        "--no-github",
        "--with",
        "grill-batch",
    ];
    args.extend(Fixture::CHECKS);

    assert_ok(&fixture.loopherd_with(&env, &args));

    let tracker_doc = repo_file(&fixture, "docs/agents/issue-tracker.md");
    let section = &tracker_doc[tracker_doc
        .find("## Batch grills")
        .expect("a ## Batch grills section")..];
    let lead = fs::read_to_string(fixture.herds().join("widgets-lead.md")).unwrap();
    let one_line = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    for (text, branch) in [
        (one_line(section), "<branch>"),
        (
            one_line(&repo_file(&fixture, "docs/agents/loopherd.md")),
            "<branch>",
        ),
        (one_line(&lead), "<branch>"),
        (herd_comment_text(&fixture), "<branch>"),
        (one_line(&grill_batch_prompt(&fixture)), "{branch}"),
    ] {
        assert_has(
            &text,
            &[&format!(
                "pushes with `git push origin HEAD:{branch}` and switches back, then runs"
            )],
        );
        assert!(!text.contains("gh auth token"), "{text}");
    }
}

#[cfg(unix)]
#[test]
fn on_a_terminal_init_asks_for_a_grill_batch_template_and_enter_adds_it() {
    let fixture = Fixture::new(&["acme"]);

    let out = fixture.init_on_terminal(&[], "\n");

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert!(
        shown.contains(
            "Add a grill-batch template, so grilling tasks marked for batch mode run \
             unattended? [Y/n]: "
        ),
        "{shown}"
    );
    let explanation = shown.find("Answers a grilling task's questions").unwrap();
    assert!(
        explanation < shown.find("Add a grill-batch template").unwrap(),
        "{shown}"
    );
    assert!(shown.contains("  grill-batch yes\r\n"), "{shown}");
    grill_batch(&fixture);
}

#[cfg(unix)]
#[test]
fn on_a_terminal_an_existing_grill_batch_prompt_is_asked_again() {
    let fixture = Fixture::new(&["acme"]);
    fs::create_dir_all(fixture.herds()).unwrap();
    fs::write(fixture.herds().join("widgets-grill-batch.md"), "mine\n").unwrap();
    let typed = [
        "", "", "",  // repo, herd name, member prefix
        "",  // tracker
        "",  // owner/name
        "",  // max
        "",  // lead
        "",  // merge_guard
        "",  // context_limit
        "",  // gh account
        "",  // default branch
        "",  // groom
        "",  // wayfinding
        "",  // grill-batch, refused
        "n", // grill-batch, asked again
        "",  // confirm
    ];

    let out = fixture.on_terminal(&["--check", "cargo test"], &(typed.join("\n") + "\n"));

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert!(
        shown.contains(
            "widgets-grill-batch.md already exists; init never replaces a grill-batch prompt; \
             answer n or remove it"
        ),
        "{shown}"
    );
    assert!(shown.contains("  grill-batch no\r\n"), "{shown}");
    assert!(herd_toml(&fixture)["template"].get("grill-batch").is_none());
    assert_eq!(
        fs::read_to_string(fixture.herds().join("widgets-grill-batch.md")).unwrap(),
        "mine\n"
    );
}

#[cfg(unix)]
#[test]
fn on_a_terminal_answering_no_to_grill_batch_writes_none() {
    let fixture = Fixture::new(&["acme"]);
    let typed = [
        "", "", "",  // repo, herd name, member prefix
        "",  // tracker
        "",  // owner/name
        "",  // max
        "",  // lead
        "",  // merge_guard
        "",  // context_limit
        "",  // gh account
        "",  // default branch
        "",  // groom
        "n", // wayfinding
        "n", // grill-batch
        "",  // confirm
    ];

    let out = fixture.on_terminal(&["--check", "cargo test"], &(typed.join("\n") + "\n"));

    assert_ok(&out);
    assert!(
        text(&out.stdout).contains("  grill-batch no\r\n"),
        "{}",
        text(&out.stdout)
    );
    let herd = herd_toml(&fixture);
    assert_eq!(herd["queue"]["template"].as_str(), Some("issue"));
    assert!(herd["template"].get("grill-batch").is_none());
    assert!(!fixture.herds().join("widgets-grill-batch.md").exists());
}

#[test]
fn herd_upgrade_gives_a_herd_without_grill_batch_the_routing_template_and_prompt_init_writes() {
    let routed = Fixture::new(&["acme"]);
    assert_ok(&routed.init(&[
        "--with",
        "groom",
        "--with",
        "wayfinding",
        "--with",
        "grill-batch",
    ]));
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--with", "groom", "--with", "wayfinding"]));

    let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "\n\n\n\n")
    else {
        return;
    };

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert!(
        shown.contains("grill-batch — Adds [template.grill-batch]"),
        "{shown}"
    );
    let routing = |fixture: &Fixture| {
        let herd = herd_toml(fixture);
        format!("{:?}\n{:?}", herd["queue"], herd["template"]["grill-batch"])
            .replace(&fixture.root.path().display().to_string(), "<root>")
    };
    assert_eq!(routing(&fixture), routing(&routed), "{shown}");
    assert_eq!(grill_batch_prompt(&fixture), grill_batch_prompt(&routed));
    assert_ok(&fixture.loopherd(&["herds"]));
}

#[test]
fn herd_upgrade_gives_a_herd_without_groom_the_one_init_with_groom_writes() {
    // An other tracker's herd is invalid until its source is filled in, so upgrade skips it.
    for args in [&[][..], &["--tracker", "local"][..]] {
        let groomed = Fixture::new(&["acme"]);
        assert_ok(&groomed.init(&[args, &["--with", "groom"]].concat()));
        let fixture = Fixture::new(&["acme"]);
        assert_ok(&fixture.init(args));

        // Takes groom and declines whatever is offered after it.
        let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "\nn\nn\n")
        else {
            return;
        };

        assert_ok(&out);
        let shown = text(&out.stdout);
        assert!(shown.contains("groom — Adds [template.groom]"), "{shown}");
        assert!(shown.contains("+[template.groom]"), "{shown}");
        let groom = |fixture: &Fixture| {
            format!("{:?}", herd_toml(fixture)["template"]["groom"])
                .replace(&fixture.root.path().display().to_string(), "<root>")
        };
        assert_eq!(groom(&fixture), groom(&groomed), "{args:?}\n{shown}");
        assert_ok(&fixture.loopherd(&["herds"]));
    }
}

#[test]
fn a_no_to_groom_declines_it_and_upgrade_stops_offering_it() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--with", "wayfinding", "--with", "grill-batch"]));
    let listed = fixture.loopherd(&["herd", "upgrade", "widgets"]);

    let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "n\n") else {
        return;
    };

    assert_ok(&listed);
    assert!(
        text(&listed.stdout).contains("widgets: 1 new feature: groom\n"),
        "{}",
        text(&listed.stdout)
    );
    assert_ok(&out);
    let herd = herd_toml(&fixture);
    assert!(herd["template"].get("groom").is_none());
    assert_eq!(
        herd["declined"].as_array().unwrap()[0].as_str(),
        Some("groom")
    );
    let again = fixture.loopherd(&["herd", "upgrade", "widgets"]);
    assert_eq!(text(&again.stdout), "herd widgets is up to date\n");
}

#[test]
fn a_rerun_of_a_grill_batch_herd_whose_repo_now_names_a_local_tracker_doesnt_panic() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--with", "grill-batch"]));
    fs::write(
        fixture.repo().join("docs/agents/issue-tracker.md"),
        "# Issue tracker: Local Markdown\n",
    )
    .unwrap();

    let out = fixture.loopherd(&["init"]);

    assert_ok(&out);
}

#[test]
fn herd_upgrade_shows_a_local_herd_grill_batch_over_a_source_the_human_edited() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[
        "--tracker",
        "local",
        "--with",
        "groom",
        "--with",
        "wayfinding",
    ]));
    assert_ok(&fixture.loopherd(&["herd", "set", "widgets", "queue.source", "'echo'"]));
    let before = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();

    let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "\n") else {
        return;
    };

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert!(
        shown.contains("Not applied: [queue]'s source isn't the one init writes for this herd."),
        "{shown}"
    );
    assert!(shown.contains("[template.grill-batch]"), "{shown}");
    assert_eq!(
        fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap(),
        before
    );
    assert!(!fixture.herds().join("widgets-grill-batch.md").exists());
}

#[test]
fn herd_upgrade_offers_grill_batch_to_a_github_tracker_whose_source_reads_scratch() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--with", "groom", "--with", "wayfinding"]));
    assert_ok(&fixture.loopherd(&[
        "herd",
        "set",
        "widgets",
        "queue.source",
        "'(cat issues -- .scratch)'",
    ]));

    let out = fixture.loopherd(&["herd", "upgrade", "widgets"]);

    assert_ok(&out);
    assert!(
        text(&out.stdout).contains("widgets: 1 new feature: grill-batch\n"),
        "{}",
        text(&out.stdout)
    );
}

#[test]
fn herd_upgrade_skips_grill_batch_over_a_source_the_human_edited_and_shows_its_prompt() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--with", "groom", "--with", "wayfinding"]));
    assert_ok(&fixture.loopherd(&["herd", "set", "widgets", "queue.source", "'echo'"]));
    let before = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();
    let prompt = fixture.herds().join("widgets-grill-batch.md");

    let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "\n") else {
        return;
    };

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert!(
        shown.contains("Not applied: [queue]'s source isn't the one init writes for this herd."),
        "{shown}"
    );
    assert!(
        shown.contains("prompt_file = \"widgets-grill-batch.md\""),
        "{shown}"
    );
    let shown = shown.replace("\r\n", "\n");
    let with_grill_batch = Fixture::new(&["acme"]);
    assert_ok(&with_grill_batch.init(&[
        "--with",
        "groom",
        "--with",
        "wayfinding",
        "--with",
        "grill-batch",
    ]));
    let written =
        fs::read_to_string(with_grill_batch.herds().join("widgets-grill-batch.md")).unwrap();
    let pasted: String = written
        .lines()
        .map(|line| match line {
            "" => "\n".to_string(),
            line => format!("  {line}\n"),
        })
        .collect();
    assert!(
        shown.contains(&format!(
            "And the prompt it names belongs in {}:\n{pasted}",
            prompt.display()
        )),
        "{shown}"
    );
    assert!(!shown.contains("+++"), "{shown}");
    assert_eq!(
        fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap(),
        before
    );
    assert!(!prompt.exists());
}

#[test]
fn herd_upgrade_skips_grill_batch_over_a_source_the_human_edited_and_keeps_its_existing_prompt() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--with", "groom", "--with", "wayfinding"]));
    assert_ok(&fixture.loopherd(&["herd", "set", "widgets", "queue.source", "'echo'"]));
    let prompt = fixture.herds().join("widgets-grill-batch.md");
    fs::write(&prompt, "mine\n").unwrap();

    let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "\n") else {
        return;
    };

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert!(
        shown.contains(&format!(
            "The prompt it names, {}, exists and is kept.",
            prompt.display()
        )),
        "{shown}"
    );
    assert!(!shown.contains("And the prompt it names"), "{shown}");
    assert_eq!(fs::read_to_string(&prompt).unwrap(), "mine\n");
}

#[test]
fn herd_upgrade_has_a_batch_herds_older_grill_prompt_leave_batch_tasks_as_inits_does_now() {
    let batch = &[
        "--with",
        "groom",
        "--with",
        "wayfinding",
        "--with",
        "grill-batch",
    ];
    let without = Fixture::new(&["acme"]);
    assert_ok(&without.init(&batch[..4]));
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(batch));
    let current = grill_prompt(&fixture);
    let older = grill_prompt(&without);
    fs::write(fixture.herds().join("widgets-grill.md"), older).unwrap();
    let listed = fixture.loopherd(&["herd", "upgrade", "widgets"]);

    let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "\n") else {
        return;
    };

    assert_ok(&out);
    assert!(
        text(&listed.stdout).contains("widgets: 1 new feature: grill-leaves-batch\n"),
        "{}",
        text(&listed.stdout)
    );
    assert_eq!(grill_prompt(&fixture), current);
    let again = fixture.loopherd(&["herd", "upgrade", "widgets"]);
    assert_eq!(text(&again.stdout), "herd widgets is up to date\n");
    let unbatched = without.loopherd(&["herd", "upgrade", "widgets"]);
    assert!(
        !text(&unbatched.stdout).contains("grill-leaves-batch"),
        "{}",
        text(&unbatched.stdout)
    );
}

/// Init's flags for each tracker whose batch grill is worded its own way, and
/// the grill-batch prompt it wrote there before `grill-batch-non-answers`.
const BEFORE_NON_ANSWERS: [(&[&str], &str); 2] = [
    (
        &[],
        include_str!("fixtures/upgrade/github-grill-batch-prompt-before-non-answers.md"),
    ),
    (
        &["--tracker", "local"],
        include_str!("fixtures/upgrade/local-grill-batch-prompt-before-non-answers.md"),
    ),
];

/// A herd up to date but for its grill-batch prompt, which holds `prompt`;
/// and that prompt as init writes it now.
fn grill_batch_herd(tracker: &[&str], prompt: &str) -> (Fixture, String) {
    let fixture = Fixture::new(&["acme"]);
    let with = [
        "--with",
        "groom",
        "--with",
        "wayfinding",
        "--with",
        "grill-batch",
    ];
    assert_ok(&fixture.init(&[tracker, &with].concat()));
    let current = grill_batch_prompt(&fixture);
    fs::write(fixture.herds().join("widgets-grill-batch.md"), prompt).unwrap();
    (fixture, current)
}

#[track_caller]
fn assert_only_non_answers_is_offered(fixture: &Fixture) {
    let listed = fixture.loopherd(&["herd", "upgrade", "widgets"]);
    assert_ok(&listed);
    assert!(
        text(&listed.stdout).contains("widgets: 1 new feature: grill-batch-non-answers\n"),
        "{}",
        text(&listed.stdout)
    );
}

#[test]
fn herd_upgrade_rewords_an_older_grill_batch_prompt_to_inits_now() {
    for (tracker, older) in BEFORE_NON_ANSWERS {
        let (fixture, current) = grill_batch_herd(tracker, older);
        assert_only_non_answers_is_offered(&fixture);

        let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "\n") else {
            return;
        };

        assert_ok(&out);
        assert_eq!(grill_batch_prompt(&fixture), current);
        let again = fixture.loopherd(&["herd", "upgrade", "widgets"]);
        assert_eq!(text(&again.stdout), "herd widgets is up to date\n");
    }
}

#[test]
fn herd_upgrade_shows_a_hand_edited_grill_batch_prompt_the_non_answers_wording_and_leaves_it() {
    let [(github, github_older), (local, local_older)] = BEFORE_NON_ANSWERS;
    let no_answer = (
        "- **No answer after it:** comment",
        "- **Silence:** comment",
    );
    let closing = ("to take a question back out.\"", "to reopen one.\"");
    let github_report = "reply there with accept all, an override by number \
                         (3: <your answer>) or discuss <n>, then tell the shepherd";
    let local_report = "no recognized answer to round <k> in {path} on {branch}; answer with";
    let github_place = "in place of its batch's closing words and its No answer branch";
    let local_place = "in place of its No answer branch";
    for (tracker, older, (was, mine), place, report) in [
        (github, github_older, no_answer, github_place, github_report),
        (github, github_older, closing, github_place, github_report),
        (local, local_older, no_answer, local_place, local_report),
    ] {
        assert_eq!(older.matches(was).count(), 1, "{was}");
        let edited = older.replace(was, mine);
        let (fixture, _) = grill_batch_herd(tracker, &edited);
        let herd = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();

        let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "\n") else {
            return;
        };

        assert_ok(&out);
        let shown = text(&out.stdout);
        let prompt = fixture.herds().join("widgets-grill-batch.md");
        let prompt = prompt.display();
        assert!(
            shown.contains(&format!(
                "Not applied: a sentence it rewords is not in {prompt}. \
                 It belongs in {prompt}, {place}:"
            )),
            "{shown}"
        );
        assert!(shown.contains(report), "{shown}");
        assert!(!shown.contains("Apply?"), "{shown}");
        assert_eq!(grill_batch_prompt(&fixture), edited);
        assert_eq!(
            fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap(),
            herd
        );
        assert_only_non_answers_is_offered(&fixture);
    }
}

#[test]
fn a_no_to_grill_batch_non_answers_declines_it_and_upgrade_stops_offering_it() {
    for (tracker, older) in BEFORE_NON_ANSWERS {
        let (fixture, _) = grill_batch_herd(tracker, older);
        assert_only_non_answers_is_offered(&fixture);

        let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "n\n") else {
            return;
        };

        assert_ok(&out);
        assert_eq!(grill_batch_prompt(&fixture), older);
        let declined = &herd_toml(&fixture)["declined"];
        let declined: Vec<_> = (declined.as_array().unwrap().iter())
            .filter_map(|id| id.as_str())
            .collect();
        assert_eq!(declined, ["grill-batch-non-answers"]);
        let again = fixture.loopherd(&["herd", "upgrade", "widgets"]);
        assert_eq!(text(&again.stdout), "herd widgets is up to date\n");
    }
}

#[test]
fn herd_upgrade_offers_no_non_answers_wording_to_a_herd_whose_tracker_doc_cant_be_read() {
    for (tracker, older) in BEFORE_NON_ANSWERS {
        let (fixture, _) = grill_batch_herd(tracker, older);
        assert_only_non_answers_is_offered(&fixture);
        // Not UTF-8, so it fails to read whoever runs the test.
        let doc = fixture.repo().join("docs/agents/issue-tracker.md");
        fs::write(&doc, b"# Issue tracker: \xff\n").unwrap();

        let out = fixture.loopherd(&["herd", "upgrade", "widgets"]);

        assert_ok(&out);
        assert!(
            !text(&out.stdout).contains("grill-batch-non-answers"),
            "{}",
            text(&out.stdout)
        );
        assert_eq!(grill_batch_prompt(&fixture), older);
    }
}

#[test]
fn herd_upgrade_names_what_grill_batch_needs_beyond_the_herd_file() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--with", "groom", "--with", "wayfinding"]));

    let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "\n\n") else {
        return;
    };

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert!(
        shown.contains("Grilling is the human's, but for a batch grill"),
        "{shown}"
    );
    assert!(
        shown.contains("in place of \"Grilling is always the human's.\""),
        "{shown}"
    );
    assert!(shown.contains("docs/agents/loopherd.md"), "{shown}");
    assert!(shown.contains("## Batch grills"), "{shown}");
    assert!(
        shown.contains("gh label create grill:batch --repo acme/widgets"),
        "{shown}"
    );
    assert!(
        shown.contains("gh label create grilling --repo acme/widgets"),
        "{shown}"
    );
}

/// What `herd upgrade` saved for the widgets herd to have placed by hand.
fn saved_leftovers(fixture: &Fixture) -> String {
    let state = fixture
        .root
        .path()
        .join("state/loopherd/upgrades/widgets.md");
    fs::read_to_string(&state).unwrap_or_else(|e| panic!("{}: {e}", state.display()))
}

#[test]
fn a_yes_to_grill_batch_saves_what_it_needs_beyond_the_herd_file() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--with", "groom", "--with", "wayfinding"]));

    let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "\n\n") else {
        return;
    };

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert!(shown.contains("1 change needs a hand"), "{shown}");
    let saved = saved_leftovers(&fixture);
    let lead = fixture.herds().join("widgets-lead.md");
    let doc = fixture.repo().join("docs/agents/loopherd.md");
    for part in [
        "## Change: grill-batch\n".to_string(),
        "restart or revive it once this is placed".to_string(),
        format!("- Where: {}, in place of ", lead.display()),
        "Grilling is the human's, but for a batch grill".to_string(),
        format!("- Where: {}, and ", doc.display()),
        "\n## Batch grills\n".to_string(),
        "gh label create grill:batch --repo acme/widgets".to_string(),
    ] {
        assert!(saved.contains(&part), "{part}\n---\n{saved}");
    }

    let out = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "\n");
    let shown = text(&out.unwrap().stdout).to_string();
    assert!(!shown.contains("a hand"), "{shown}");
    assert_eq!(saved_leftovers(&fixture), saved);
}

#[test]
fn what_a_yes_to_wayfinding_leaves_is_saved_once_however_often_it_is_offered() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--with", "groom", "--with", "grill-batch"]));
    let doc = fixture.repo().join("docs/agents/loopherd.md");
    fs::write(&doc, "# Ours\n").unwrap();

    for _ in 0..2 {
        let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "\n") else {
            return;
        };
        assert_ok(&out);
        let shown = text(&out.stdout);
        assert!(shown.contains("1 change needs a hand"), "{shown}");
        let saved = saved_leftovers(&fixture);
        assert_eq!(saved.matches("## Change: ").count(), 1, "{saved}");
        assert_eq!(
            saved.matches("\n## Wayfinding tasks\n").count(),
            1,
            "{saved}"
        );
        let place = format!("- Where: {}\n", doc.display());
        assert!(saved.contains(&place), "{saved}");
    }
    assert!(herd_toml(&fixture)["template"].get("wayfinding").is_some());
}

#[test]
fn labels_gh_cant_create_are_saved_with_their_commands_until_it_can() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&EVERY_TEMPLATE));
    fixture.fail_gh();

    let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "\n") else {
        return;
    };

    assert_ok(&out);
    let saved = saved_leftovers(&fixture);
    assert!(saved.contains("## Change: wayfinding-setup\n"), "{saved}");
    assert!(
        saved.contains("- Where: the labels of GitHub repo acme/widgets;"),
        "{saved}"
    );
    assert!(
        saved.contains("gh label create wayfinding:research --repo acme/widgets"),
        "{saved}"
    );
}

#[test]
fn herd_upgrade_offers_no_grill_batch_to_a_herd_whose_checkout_cant_be_read() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[
        "--tracker",
        "local",
        "--with",
        "groom",
        "--with",
        "wayfinding",
    ]));
    // Its checkout stops being a git repo, as a moved or unsafe one reads.
    fs::rename(fixture.repo().join(".git"), fixture.root.path().join("git")).unwrap();

    let out = fixture.loopherd(&["herd", "upgrade", "widgets"]);

    assert_ok(&out);
    assert_eq!(text(&out.stdout), "herd widgets is up to date\n");
}

/// The merge line of the lead's merge question, from `gh pr merge` to the line's end.
fn lead_merge_line(fixture: &Fixture) -> String {
    let lead = fs::read_to_string(fixture.herds().join("widgets-lead.md")).unwrap();
    let at = lead.find("gh pr merge").expect(&lead);
    lead[at..].lines().next().unwrap().to_string()
}

#[test]
fn the_leads_merge_line_takes_the_only_merge_method_the_repo_allows() {
    for (squash, merge_commit, method) in [(true, false, "--squash"), (false, true, "--merge")] {
        for guard in ["hook", "credentials"] {
            let fixture = Fixture::new(&["acme"]);
            fixture.allow_merges(squash, merge_commit);

            assert_ok(&fixture.init(&["--merge-guard", guard]));

            let line = lead_merge_line(&fixture);
            let expected = match guard {
                "hook" => {
                    format!("gh pr merge <n> --repo acme/widgets {method} --match-head-commit")
                }
                _ => format!(
                    "gh pr merge <n> --repo acme/widgets {method} --admin --match-head-commit"
                ),
            };
            assert!(line.contains(&expected), "{guard}: {line}");
        }
    }
}

#[test]
fn off_a_terminal_a_repo_allowing_both_merge_methods_gets_squash() {
    let fixture = Fixture::new(&["acme"]);
    fixture.allow_merges(true, true);

    assert_ok(&fixture.init(&[]));

    let line = lead_merge_line(&fixture);
    assert!(
        line.contains("acme/widgets --squash --match-head-commit"),
        "{line}"
    );
}

#[test]
fn merge_methods_init_cant_read_give_squash_off_a_terminal_rather_than_failing() {
    let unset = Fixture::new(&["acme"]);
    unset.gh_json("repo.json", r#"{"defaultBranchRef": {"name": "main"}}"#);
    let failing = Fixture::new(&["acme"]);
    failing.gh_json("methods-fail", "HTTP 403: Resource not accessible");

    for fixture in [&unset, &failing] {
        assert_ok(&fixture.init(&[]));

        let line = lead_merge_line(fixture);
        assert!(
            line.contains("acme/widgets --squash --match-head-commit"),
            "{line}"
        );
    }
    assert!(
        failing.gh_calls().contains(
            "GH_TOKEN=tok-acme repo view acme/widgets --json squashMergeAllowed,mergeCommitAllowed"
        ),
        "{}",
        failing.gh_calls()
    );
}

#[cfg(unix)]
#[test]
fn on_a_terminal_init_asks_for_the_merge_method_when_the_repo_allows_both_or_cant_say() {
    let both = Fixture::new(&["acme"]);
    both.allow_merges(true, true);
    let unread = Fixture::new(&["acme"]);
    unread.gh_json("methods-fail", "HTTP 403: Resource not accessible");

    for (fixture, why) in [
        (&both, "allows squash and merge commits"),
        (&unread, "can't read which merge methods"),
    ] {
        // tracker, GitHub repo, max, lead, merge_guard, limit, account, branch
        let out = fixture.init_on_terminal(&[], &format!("{}bogus\nmerge", "\n".repeat(8)));

        assert_ok(&out);
        let shown = text(&out.stdout);
        assert!(shown.contains(why), "{shown}");
        assert!(shown.contains("Merge method (squash): "), "{shown}");
        assert!(
            shown.contains("answer squash or merge, not \"bogus\""),
            "{shown}"
        );
        let line = lead_merge_line(fixture);
        assert!(
            line.contains("acme/widgets --merge --match-head-commit"),
            "{line}"
        );
    }
}

#[cfg(unix)]
#[test]
fn on_a_terminal_a_repo_allowing_one_merge_method_is_not_asked() {
    let fixture = Fixture::new(&["acme"]);
    fixture.allow_merges(false, true);

    let out = fixture.init_on_terminal(&[], &"\n".repeat(8));

    assert_ok(&out);
    assert!(
        !text(&out.stdout).contains("Merge method"),
        "{}",
        text(&out.stdout)
    );
    assert!(lead_merge_line(&fixture).contains(" --merge --match-head-commit"));
}

#[cfg(unix)]
#[test]
fn on_a_terminal_a_rerun_adding_a_lead_asks_for_the_merge_method_as_init_does() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--no-lead"]));
    fixture.allow_merges(true, true);
    let typed = [
        "",      // repo
        "",      // checks
        "",      // max
        "y",     // lead
        "",      // merge_guard
        "merge", // merge method
        "y",     // apply
        "",      // limit
        "",      // account
        "",      // branch
        "n",     // groom
        "n",     // wayfinding
        "n",     // grill-batch
        "n",     // squash-merge
    ];

    let out = fixture.on_terminal(&[], &(typed.join("\n") + "\n"));

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert!(shown.contains("allows squash and merge commits"), "{shown}");
    let line = lead_merge_line(&fixture);
    assert!(
        line.contains("acme/widgets --merge --match-head-commit"),
        "{line}"
    );
}

#[test]
fn a_rerun_switches_the_guard_and_account_of_a_lead_whose_merge_line_says_merge() {
    let fixture = Fixture::new(&["acme", "other"]);
    fixture.allow_merges(false, true);
    assert_ok(&fixture.init(&["--gh-account", "acme"]));
    assert!(lead_merge_line(&fixture).contains(" --merge --match-head-commit"));

    let guard = fixture.loopherd(&["init", "--merge-guard", "credentials"]);
    let account = fixture.loopherd(&["init", "--gh-account", "other"]);

    assert_ok(&guard);
    assert_ok(&account);
    assert_eq!(
        herd_toml(&fixture)["lead"]["merge_guard"].as_str(),
        Some("credentials")
    );
    let line = lead_merge_line(&fixture);
    assert!(
        line.contains(" --merge --admin --match-head-commit"),
        "{line}"
    );
    let herd = fs::read_to_string(fixture.herds().join("widgets.toml")).unwrap();
    assert!(herd.contains("gh auth token --user other)"), "{herd}");
}

#[cfg(unix)]
#[test]
fn on_a_terminal_a_rerun_adding_a_lead_asks_for_the_merge_method_when_gh_has_no_token() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--no-lead"]));
    fixture.gh_json("token-fails", "no oauth token found for acme");
    let typed = [
        "",      // repo
        "",      // checks
        "",      // max
        "y",     // lead
        "",      // merge_guard
        "merge", // merge method
        "y",     // apply
        "",      // limit
        "",      // account
        "",      // branch
        "n",     // groom
        "n",     // wayfinding
        "n",     // grill-batch
        "n",     // squash-merge
    ];

    let out = fixture.on_terminal(&[], &(typed.join("\n") + "\n"));

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert!(
        shown.contains(
            "can't read which merge methods acme/widgets allows: no oauth token found for acme"
        ),
        "{shown}"
    );
    let line = lead_merge_line(&fixture);
    assert!(
        line.contains("acme/widgets --merge --match-head-commit"),
        "{line}"
    );
}

#[test]
fn off_a_terminal_init_notes_on_stderr_that_it_took_the_squash_default() {
    let both = Fixture::new(&["acme"]);
    both.allow_merges(true, true);
    let unread = Fixture::new(&["acme"]);
    unread.gh_json("methods-fail", "HTTP 403: Resource not accessible");

    for (fixture, why) in [
        (&both, "acme/widgets allows squash and merge commits."),
        (
            &unread,
            "init can't read which merge methods acme/widgets allows: HTTP 403: Resource not accessible",
        ),
    ] {
        let out = fixture.init(&[]);

        assert_ok(&out);
        let note = text(&out.stderr);
        assert!(note.contains(why), "{note}");
        assert!(
            note.contains("the lead's merge line takes --squash"),
            "{note}"
        );
    }
}

#[test]
fn off_a_terminal_a_repo_allowing_one_merge_method_gets_no_note() {
    let fixture = Fixture::new(&["acme"]);
    fixture.allow_merges(true, false);

    let out = fixture.init(&[]);

    assert_ok(&out);
    assert!(
        !text(&out.stderr).contains("merge"),
        "{}",
        text(&out.stderr)
    );
}

#[cfg(unix)]
#[test]
fn the_unreadable_merge_methods_message_shows_the_first_line_of_ghs_error() {
    let fixture = Fixture::new(&["acme"]);
    fixture.gh_json(
        "methods-fail",
        "HTTP 403: Resource not accessible by personal access token\nhttps://docs.github.com/rest",
    );

    let out = fixture.init_on_terminal(&[], &format!("{}merge", "\n".repeat(8)));

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert!(
        shown.contains(
            "init can't read which merge methods acme/widgets allows: \
             HTTP 403: Resource not accessible by personal access token"
        ),
        "{shown}"
    );
    assert!(!shown.contains("docs.github.com/rest"), "{shown}");
}

/// The lead prompt with `edit` applied, for a re-run to read its merge line from.
fn edit_lead(fixture: &Fixture, edit: impl Fn(String) -> String) {
    let path = fixture.herds().join("widgets-lead.md");
    let lead = fs::read_to_string(&path).unwrap();
    fs::write(&path, edit(lead)).unwrap();
}

#[test]
fn a_rerun_reads_the_merge_method_from_the_merge_line_not_from_prose_mentioning_it() {
    let fixture = Fixture::new(&["acme"]);
    fixture.allow_merges(true, true);
    assert_ok(&fixture.init(&[]));
    edit_lead(&fixture, |lead| {
        lead + "\nNever run gh pr merge with --merge here: this repo squashes.\n"
    });

    let out = fixture.loopherd(&["init", "--merge-guard", "credentials"]);

    assert_ok(&out);
    let line = lead_merge_line(&fixture);
    assert!(
        line.contains(" --squash --admin --match-head-commit"),
        "{line}"
    );
}

#[test]
fn a_rerun_leaves_a_merge_line_init_did_not_write_and_a_missing_one_for_the_human() {
    let rebase = |lead: String| lead.replace(" --squash --match", " --rebase --match");
    let dropped = |lead: String| {
        lead.lines()
            .filter(|line| !line.contains("gh pr merge"))
            .map(|line| format!("{line}\n"))
            .collect()
    };
    for edit in [&rebase as &dyn Fn(String) -> String, &dropped] {
        let fixture = Fixture::new(&["acme"]);
        fixture.allow_merges(true, true);
        assert_ok(&fixture.init(&[]));
        edit_lead(&fixture, edit);
        let lead_file = fixture.herds().join("widgets-lead.md");
        let before = fs::read_to_string(&lead_file).unwrap();

        let out = fixture.loopherd(&["init", "--merge-guard", "credentials"]);

        assert_eq!(out.status.code(), Some(1));
        let shown = text(&out.stderr);
        assert!(
            shown.contains("merge_guard: not changed, as the herd's text isn't init's own"),
            "{shown}"
        );
        assert!(!text(&out.stdout).contains("up to date"));
        assert_eq!(fs::read_to_string(&lead_file).unwrap(), before);
    }
}

#[test]
fn off_a_terminal_a_rerun_refuses_a_check_or_gh_account_it_cant_place() {
    let reworded = |herd: String| herd.replace("   - `cargo test`", "   - run `cargo test` twice");
    let unplaceable = |herd: String| herd.replacen("--user acme", "--user someone", 1);
    for (flag, value, edit, why) in [
        (
            "--check",
            "cargo build",
            &reworded as &dyn Fn(String) -> String,
            "checks: not changed, as the herd's text isn't init's own",
        ),
        (
            "--gh-account",
            "other",
            &unplaceable,
            "gh account: not changed, as the herd's text isn't init's own",
        ),
    ] {
        let fixture = Fixture::new(&["acme", "other"]);
        assert_ok(&fixture.init(&[
            "--with",
            "groom",
            "--with",
            "wayfinding",
            "--with",
            "grill-batch",
        ]));
        let file = fixture.herds().join("widgets.toml");
        fs::write(&file, edit(fs::read_to_string(&file).unwrap())).unwrap();
        let before = fixture.config_listing();

        let out = fixture.loopherd(&["init", flag, value]);

        assert_eq!(out.status.code(), Some(1), "{flag}");
        assert!(
            text(&out.stderr).contains(why),
            "{flag}: {}",
            text(&out.stderr)
        );
        assert!(!text(&out.stdout).contains("up to date"), "{flag}");
        assert_eq!(fixture.config_listing(), before, "{flag}");
    }
}

#[test]
fn off_a_terminal_a_rerun_refusing_a_later_flag_writes_none_of_the_earlier_ones() {
    let fixture = Fixture::new(&["acme", "other"]);
    assert_ok(&fixture.init(&[]));
    let file = fixture.herds().join("widgets.toml");
    let edited = fs::read_to_string(&file)
        .unwrap()
        .replacen("--user acme", "--user someone", 1);
    fs::write(&file, &edited).unwrap();
    let before = fixture.config_listing();

    let out = fixture.loopherd(&["init", "--max", "5", "--gh-account", "other"]);

    assert_eq!(out.status.code(), Some(1));
    let shown = text(&out.stderr);
    assert!(
        shown.contains("gh account: not changed, as the herd's text isn't init's own"),
        "{shown}"
    );
    assert!(
        !text(&out.stdout).contains("+max = 5"),
        "{}",
        text(&out.stdout)
    );
    assert_eq!(fs::read_to_string(&file).unwrap(), edited);
    assert_eq!(fixture.config_listing(), before);
}

#[test]
fn a_herd_init_writes_with_merge_has_squash_merge_declined() {
    let fixture = Fixture::new(&["acme"]);
    fixture.allow_merges(false, true);
    assert_ok(&fixture.init(&[]));

    let out = fixture.loopherd(&["herd", "upgrade", "widgets"]);

    assert_ok(&out);
    assert!(
        !text(&out.stdout).contains("squash-merge"),
        "{}",
        text(&out.stdout)
    );
    let declined = herd_toml(&fixture)["declined"].as_array().cloned();
    assert_eq!(declined, Some(vec!["squash-merge".into()]));
}

#[cfg(unix)]
#[test]
fn a_rerun_adding_a_lead_with_merge_has_squash_merge_declined() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--no-lead"]));
    fixture.allow_merges(false, true);

    let typed = [
        "",  // repo
        "",  // checks
        "",  // max
        "y", // lead
        "",  // merge_guard
        "y", // apply
        "",  // limit
        "",  // account
        "",  // branch
        "n", // groom
        "n", // wayfinding
        "n", // grill-batch
    ];

    let rerun = fixture.on_terminal(&[], &(typed.join("\n") + "\n"));

    assert_ok(&rerun);
    assert!(lead_merge_line(&fixture).contains(" --merge --match-head-commit"));
    let declined = herd_toml(&fixture)["declined"].as_array().cloned().unwrap();
    assert!(declined.contains(&"squash-merge".into()), "{declined:?}");
    assert!(
        !text(&rerun.stdout).contains("squash-merge —"),
        "{}",
        text(&rerun.stdout)
    );
    let upgrade = fixture.loopherd(&["herd", "upgrade", "widgets"]);
    assert_eq!(text(&upgrade.stdout), "herd widgets is up to date\n");
}

#[cfg(unix)]
#[test]
fn a_rerun_adding_a_lead_with_merge_keeps_one_squash_merge_in_declined() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--no-lead"]));
    fixture.allow_merges(false, true);
    let file = fixture.herds().join("widgets.toml");
    let herd = fs::read_to_string(&file).unwrap();
    fs::write(
        &file,
        format!("declined = [\"grill\", \"squash-merge\"]\n{herd}"),
    )
    .unwrap();
    let typed = [
        "",  // repo
        "",  // checks
        "",  // max
        "y", // lead
        "",  // merge_guard
        "y", // apply
        "",  // limit
        "",  // account
        "",  // branch
        "n", // groom
        "n", // wayfinding
        "n", // grill-batch
    ];

    let rerun = fixture.on_terminal(&[], &(typed.join("\n") + "\n"));

    assert_ok(&rerun);
    assert!(lead_merge_line(&fixture).contains(" --merge --match-head-commit"));
    let declined = herd_toml(&fixture)["declined"].as_array().cloned().unwrap();
    let squash_merges = declined.iter().filter(|id| *id == &"squash-merge".into());
    assert_eq!(squash_merges.count(), 1, "{declined:?}");
}

#[cfg(unix)]
#[test]
fn a_rerun_adding_a_lead_with_merge_keeps_a_crlf_herd_files_line_endings_in_its_diff() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--no-lead"]));
    fixture.allow_merges(false, true);
    let file = fixture.herds().join("widgets.toml");
    let herd = fs::read_to_string(&file).unwrap().replace('\n', "\r\n");
    fs::write(&file, &herd).unwrap();
    let typed = [
        "",  // repo
        "",  // checks
        "",  // max
        "y", // lead
        "",  // merge_guard
        "y", // apply
        "",  // limit
        "",  // account
        "",  // branch
        "n", // groom
        "n", // wayfinding
        "n", // grill-batch
    ];

    let rerun = fixture.on_terminal(&[], &(typed.join("\n") + "\n"));

    assert_ok(&rerun);
    let now = fs::read_to_string(&file).unwrap();
    assert!(!now.replace("\r\n", "").contains('\n'), "{now:?}");
    assert!(lead_merge_line(&fixture).contains(" --merge --match-head-commit"));
    let shown = text(&rerun.stdout);
    let removed = shown
        .lines()
        .filter(|line| line.starts_with('-') && !line.starts_with("---"));
    assert_eq!(removed.count(), 0, "{shown}");
}

#[test]
fn a_herd_init_writes_with_squash_declines_nothing() {
    let fixture = Fixture::new(&["acme"]);
    fixture.allow_merges(true, false);

    assert_ok(&fixture.init(&[]));

    assert!(!herd_toml(&fixture).contains_key("declined"));
}

#[cfg(unix)]
#[test]
fn on_a_terminal_a_rerun_changing_the_branch_renders_an_accepted_wayfinding_with_it() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[]));
    let file = fixture.herds().join("widgets.toml");
    assert!(
        !fs::read_to_string(&file)
            .unwrap()
            .contains("[template.wayfinding]")
    );
    let typed = [
        "", "", "", "", "", "",      // repo, checks, max, merge_guard, limit, account
        "trunk", // default branch
        "y",     // apply
        "y", "y", "y", "y",
    ];

    let out = fixture.on_terminal(&[], &(typed.join("\n") + "\n"));

    assert_ok(&out);
    let herd = fs::read_to_string(&file).unwrap();
    let start = herd.find("[template.wayfinding]").expect(&herd);
    let end = herd[start + 1..]
        .find("\n[")
        .map_or(herd.len(), |e| start + 1 + e);
    let wayfinding = &herd[start..end];
    assert!(wayfinding.contains("--base trunk"), "{wayfinding}");
    assert!(!wayfinding.contains("main"), "{wayfinding}");
}

#[test]
fn diff_shows_a_github_default_branch_moved_since_init() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[]));
    fixture.gh_json("repo.json", r#"{"defaultBranchRef": {"name": "trunk"}}"#);

    let out = fixture.init(&["--diff"]);

    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    let shown = text(&out.stdout);
    let changed = |sign: char, branch: &str| {
        shown
            .lines()
            .any(|line| line.starts_with(sign) && line.contains(&format!("--base {branch}")))
    };
    assert!(changed('-', "main") && changed('+', "trunk"), "{shown}");
}

#[test]
fn herd_upgrade_renders_a_github_herds_wayfinding_with_githubs_branch_not_the_recorded_one() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[]));
    let file = fixture.herds().join("widgets.toml");
    assert!(
        fs::read_to_string(&file)
            .unwrap()
            .contains("If main moves under you")
    );
    fixture.gh_json("repo.json", r#"{"defaultBranchRef": {"name": "trunk"}}"#);

    let Some(out) =
        fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "y\ny\ny\ny\ny\n")
    else {
        return;
    };

    assert_ok(&out);
    let herd = fs::read_to_string(&file).unwrap();
    let start = herd.find("[template.wayfinding]").expect(&herd);
    let end = herd[start + 1..]
        .find("\n[")
        .map_or(herd.len(), |e| start + 1 + e);
    let wayfinding = &herd[start..end];
    assert!(wayfinding.contains("--base trunk"), "{wayfinding}");
    assert!(!wayfinding.contains("main"), "{wayfinding}");
}

/// Ready issues under each mix of herd labels, as `gh issue list --label ready-for-agent` gives them.
const READY_HERD_ISSUES: &str = r#"[
  {"number": 1, "title": "Unlabeled", "labels": [{"name": "ready-for-agent"}]},
  {"number": 2, "title": "Ours", "labels": [{"name": "ready-for-agent"}, {"name": "Herd:Widgets"}]},
  {"number": 3, "title": "Theirs", "labels": [{"name": "ready-for-agent"}, {"name": "herd:gizmos"}]},
  {"number": 4, "title": "Both", "labels": [{"name": "ready-for-agent"}, {"name": "herd:widgets"}, {"name": "herd:gizmos"}]},
  {"number": 5, "title": "Theirs twice", "labels": [{"name": "ready-for-agent"}, {"name": "herd:gizmos"}, {"name": "herd:sprockets"}]}
]"#;

/// [`READY_HERD_ISSUES`] and unready ones.
const HERD_ISSUES: &str = r#"[
  {"number": 1, "title": "Unlabeled", "labels": [{"name": "ready-for-agent"}]},
  {"number": 2, "title": "Ours", "labels": [{"name": "ready-for-agent"}, {"name": "Herd:Widgets"}]},
  {"number": 3, "title": "Theirs", "labels": [{"name": "ready-for-agent"}, {"name": "herd:gizmos"}]},
  {"number": 4, "title": "Both", "labels": [{"name": "ready-for-agent"}, {"name": "herd:widgets"}, {"name": "herd:gizmos"}]},
  {"number": 5, "title": "Theirs twice", "labels": [{"name": "ready-for-agent"}, {"name": "herd:gizmos"}, {"name": "herd:sprockets"}]},
  {"number": 6, "title": "Ours unready", "labels": [{"name": "herd:widgets"}]},
  {"number": 7, "title": "Unlabeled unready", "labels": []},
  {"number": 8, "title": "Theirs unready", "labels": [{"name": "herd:gizmos"}]}
]"#;

impl Fixture {
    fn get_of(&self, herd: &str, key: &str) -> String {
        let out = self.loopherd(&["herd", "get", herd, key]);
        assert_ok(&out);
        text(&out.stdout).trim().to_string()
    }

    fn run_snippet_of(&self, herd: &str, key: &str) -> String {
        let snippet: String =
            toml::from_str::<toml::Table>(&format!("v = {}", self.get_of(herd, key))).unwrap()["v"]
                .as_str()
                .unwrap()
                .into();
        let out = self.run(
            fakes::snippet_sh()
                .args(["-c", &snippet])
                .env("PATH", fakes::path_before([self.gh_dir()])),
        );
        assert_ok(&out);
        text(&out.stdout)
    }
}

#[test]
fn the_repos_first_herd_is_its_default_and_feeds_on_its_own_label_or_none() {
    let fixture = Fixture::new(&["acme"]);
    fixture.gh_json("issues.json", READY_HERD_ISSUES);

    assert_ok(&fixture.init(&[]));

    assert_eq!(fixture.get_of("widgets", "default"), "true");
    assert_eq!(
        fixture.run_snippet_of("widgets", "queue.source"),
        "1 feat tdd unlabeled\n2 feat tdd ours\n"
    );
}

#[test]
fn a_second_herd_on_the_repo_is_not_its_default_and_feeds_only_on_its_own_label() {
    let fixture = Fixture::new(&["acme"]);
    fixture.gh_json("issues.json", READY_HERD_ISSUES);
    assert_ok(&fixture.init(&[]));

    let out = fixture.init(&["--herd", "gizmos"]);

    assert_ok(&out);
    assert!(
        text(&out.stderr).contains(
            "note: herd widgets already runs this repo, so gizmos isn't its default herd \
             (default = false): only issues labelled herd:gizmos will feed it\n"
        ),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(fixture.get_of("gizmos", "default"), "false");
    assert_eq!(
        fixture.run_snippet_of("gizmos", "queue.source"),
        "3 feat tdd theirs\n"
    );
    assert_eq!(
        fixture.run_snippet_of("widgets", "queue.source"),
        "1 feat tdd unlabeled\n2 feat tdd ours\n"
    );
}

#[cfg(unix)]
#[test]
fn on_a_terminal_a_second_herd_is_noted_as_non_default_before_the_write_is_confirmed() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[]));

    let out = fixture.on_terminal(
        &["--herd", "gizmos", "--check", "cargo test"],
        &"\n".repeat(20),
    );

    assert_ok(&out);
    let shown = text(&out.stdout);
    let at = |part: &str| {
        shown
            .find(part)
            .unwrap_or_else(|| panic!("{part}: {shown}"))
    };
    assert!(
        at("only issues labelled herd:gizmos will feed it") < at("Write this herd?"),
        "{shown}"
    );
    assert_eq!(shown.matches("(default = false)").count(), 1, "{shown}");
}

#[test]
fn each_herds_backlog_keeps_to_its_own_label_and_lists_issues_with_two_herd_labels() {
    let fixture = Fixture::new(&["acme"]);
    fixture.gh_json("issues.json", HERD_ISSUES);
    assert_ok(&fixture.init(&[]));
    assert_ok(&fixture.init(&["--herd", "gizmos"]));

    assert_eq!(
        fixture.run_snippet_of("widgets", "queue.backlog"),
        "4 Both\n5 Theirs twice\n6 Ours unready\n7 Unlabeled unready\n"
    );
    assert_eq!(
        fixture.run_snippet_of("gizmos", "queue.backlog"),
        "4 Both\n5 Theirs twice\n8 Theirs unready\n"
    );
}

impl Fixture {
    /// What `herd`'s claim check prints for an issue `gh issue view` gives as `issue`.
    fn claim_check(&self, herd: &str, template: &str, issue: &str) -> String {
        let prompt: String = toml::from_str::<toml::Table>(&format!(
            "v = {}",
            self.get_of(herd, &format!("template.{template}.prompt"))
        ))
        .unwrap()["v"]
            .as_str()
            .unwrap()
            .into();
        let check = prompt
            .lines()
            .find_map(|line| {
                let line = line.trim().strip_prefix('`')?.strip_suffix('`')?;
                line.contains("--json state,assignees,labels,comments")
                    .then_some(line)
            })
            .unwrap_or_else(|| panic!("no claim check in\n{prompt}"))
            .replace("{number}", "4")
            .replace("{name}", &format!("{herd}-4"))
            .replace("{gh_account}", "acme");
        self.gh_json("issue.json", issue);
        let out = self.run(
            fakes::snippet_sh()
                .args(["-c", &check])
                .env("PATH", fakes::path_before([self.gh_dir()])),
        );
        assert_ok(&out);
        text(&out.stdout)
    }
}

fn issue_json(state: &str, assignees: &[&str], labels: &[&str]) -> String {
    claimed_issue_json(state, assignees, labels, &[])
}

/// An issue whose comments are `claims`, each by the herd's account.
fn claimed_issue_json(state: &str, assignees: &[&str], labels: &[&str], claims: &[&str]) -> String {
    let comments: Vec<_> = claims.iter().map(|claim| ("Acme", *claim)).collect();
    commented_issue_json(state, assignees, labels, &comments)
}

/// An issue whose comments are each an author's login and a body.
fn commented_issue_json(
    state: &str,
    assignees: &[&str],
    labels: &[&str],
    comments: &[(&str, &str)],
) -> String {
    let names = |key: &str, items: &[&str]| {
        items
            .iter()
            .map(|item| format!(r#"{{"{key}": "{item}"}}"#))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let comments: Vec<String> = comments
        .iter()
        .map(|(author, body)| format!(r#"{{"author": {{"login": "{author}"}}, "body": "{body}"}}"#))
        .collect();
    format!(
        r#"{{"state": "{state}", "assignees": [{}], "labels": [{}], "comments": [{}]}}"#,
        names("login", assignees),
        names("name", labels),
        comments.join(", ")
    )
}

#[test]
fn the_claim_check_counts_only_claims_by_the_herds_own_account() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--with", "wayfinding"]));
    let cases = [
        (
            &[
                ("acme", "claimed by gizmos-4"),
                ("mallory", "claimed by widgets-4"),
            ][..],
            "false",
        ),
        (
            &[
                ("acme", "claimed by widgets-4"),
                ("mallory", "claimed by gizmos-4"),
            ],
            "true",
        ),
        (&[("mallory", "claimed by widgets-4")], "false"),
    ];

    for (comments, expected) in cases {
        let issue = commented_issue_json("OPEN", &["acme"], &["herd:widgets"], comments);
        for template in ["issue", "wayfinding"] {
            assert_eq!(
                fixture.claim_check("widgets", template, &issue),
                format!("{expected}\n"),
                "{template} on {issue}"
            );
        }
    }
}

#[test]
fn the_claim_rechecks_the_issue_is_open_unassigned_and_still_the_herds() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--with", "wayfinding"]));
    assert_ok(&fixture.init(&["--herd", "gizmos"]));
    let cases = [
        ("widgets", "OPEN", &[][..], &[][..], "true"),
        ("widgets", "OPEN", &[], &["HERD:Widgets"], "true"),
        ("widgets", "OPEN", &["Acme"], &["herd:widgets"], "false"),
        ("widgets", "CLOSED", &[], &[], "false"),
        ("widgets", "OPEN", &["someone"], &[], "false"),
        ("widgets", "OPEN", &["acme", "someone"], &[], "false"),
        ("widgets", "OPEN", &[], &["herd:gizmos"], "false"),
        (
            "widgets",
            "OPEN",
            &[],
            &["herd:widgets", "herd:gizmos"],
            "false",
        ),
        ("gizmos", "OPEN", &[], &["herd:gizmos"], "true"),
        ("gizmos", "OPEN", &[], &[], "false"),
        (
            "gizmos",
            "OPEN",
            &[],
            &["herd:gizmos", "herd:widgets"],
            "false",
        ),
    ];

    for (herd, state, assignees, labels, expected) in cases {
        let issue = issue_json(state, assignees, labels);
        assert_eq!(
            fixture.claim_check(herd, "issue", &issue),
            format!("{expected}\n"),
            "{herd} on {issue}"
        );
    }
    let own_claims = [
        ("widgets", &["claimed by widgets-4"][..], "true"),
        ("widgets", &["claimed by widgets-4", "Looks good"], "true"),
        ("widgets", &[], "false"),
        (
            "widgets",
            &["claimed by widgets-4", "claimed by gizmos-4"],
            "false",
        ),
        ("gizmos", &["claimed by widgets-4"], "false"),
        ("gizmos", &["claimed by gizmos-4"], "true"),
    ];
    for (herd, claims, expected) in own_claims {
        let issue = claimed_issue_json("OPEN", &["acme"], &[&format!("herd:{herd}")], claims);
        assert_eq!(
            fixture.claim_check(herd, "issue", &issue),
            format!("{expected}\n"),
            "{herd} on {issue}"
        );
    }
    let issue = issue_json("OPEN", &[], &["herd:gizmos"]);
    assert_eq!(
        fixture.claim_check("widgets", "wayfinding", &issue),
        "false\n"
    );
    let prompt = fixture.get_of("widgets", "template.issue.prompt");
    assert!(
        prompt.contains("else claim nothing:")
            && prompt.contains("loopherd report --kind question"),
        "{prompt}"
    );
}

#[test]
fn the_herds_prompts_label_what_they_file_with_its_herd_label() {
    let fixture = Fixture::new(&["acme"]);

    let out = fixture.init(&["--with", "grill-batch"]);

    assert_ok(&out);
    let read = |file: &str| fs::read_to_string(fixture.herds().join(file)).unwrap();
    let grill = read("widgets-grill.md");
    assert!(
        grill.contains("file only the ones they approve, each labelled `herd:widgets`."),
        "{grill}"
    );
    assert!(
        grill.contains("--json state,assignees,labels,comments"),
        "{grill}"
    );
    let batch = read("widgets-grill-batch.md");
    assert!(
        batch.contains("marking ready only the ones it says, each labelled `herd:widgets`."),
        "{batch}"
    );
    assert!(
        batch.contains("--json state,assignees,labels,comments"),
        "{batch}"
    );
    let lead = read("widgets-lead.md");
    assert!(
        lead.contains("Label each issue you file `herd:widgets`, so it stays with this herd."),
        "{lead}"
    );
    assert!(
        fixture
            .gh_calls()
            .contains("GH_TOKEN=tok-acme label create herd:widgets --repo acme/widgets"),
        "{}",
        fixture.gh_calls()
    );
}

#[test]
fn a_tracker_init_leaves_to_fill_in_gets_the_herd_label_rule_as_a_comment() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--tracker", "other", "--tracker-desc", "Linear"]));

    let out = fixture.init(&["--herd", "gizmos"]);

    assert_ok(&out);
    let read =
        |herd: &str| fs::read_to_string(fixture.herds().join(format!("{herd}.toml"))).unwrap();
    let widgets = read("widgets");
    assert!(
        widgets.contains(
            "\n# A task feeds this herd only when its herd: labels are exactly\n# herd:widgets or \
             none, as this is the repo's default herd. One with two\n# herd: labels feeds no herd \
             and stays in backlog.\n"
        ),
        "{widgets}"
    );
    let gizmos = read("gizmos");
    assert!(
        gizmos.contains(
            "\n# A task feeds this herd only when its herd: labels are exactly\n# herd:gizmos. \
             Unlabeled ones feed the repo's default herd, and one with\n# two herd: labels feeds \
             no herd and stays in backlog.\n"
        ),
        "{gizmos}"
    );
    assert!(
        text(&out.stderr).contains("only tasks labelled herd:gizmos will feed it"),
        "{}",
        text(&out.stderr)
    );
}

impl Fixture {
    /// Replaces the herd init just wrote with the GitHub herd init wrote
    /// before herd labels, which has no `default` key.
    fn write_pre_label_herd(&self) {
        let fixture = self;
        let golden = fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/init/github-before-herd-labels.txt"),
        )
        .unwrap();
        let repo = toml::Value::from(fixture.shown_repo().display().to_string());
        let golden = golden
            .replace("repo = \"<root>/widgets\"", &format!("repo = {repo}"))
            .replace("<root>", &fixture.root.path().display().to_string());
        for section in format!("\n{golden}").split("\n== ").skip(1) {
            let (name, body) = section.split_once('\n').unwrap();
            if name.starts_with("widgets") {
                fs::write(fixture.herds().join(name), format!("{}\n", body.trim_end())).unwrap();
            }
        }
    }
}

#[test]
fn a_herd_written_before_herd_labels_still_diffs_clean() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[]));
    fixture.write_pre_label_herd();
    fs::remove_file(fixture.herds().join("widgets-grill.md")).unwrap();

    let out = fixture.init(&["--diff"]);

    let stdout = text(&out.stdout);
    assert!(!stdout.contains("herd:"), "{stdout}");
    assert!(!stdout.contains("widgets.toml"), "{stdout}");
    assert!(!stdout.contains("widgets-lead.md"), "{stdout}");
}

#[test]
fn a_second_herd_waits_for_a_herd_written_before_herd_labels_to_take_the_rule() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[]));
    fixture.write_pre_label_herd();
    let before = fixture.config_listing();

    let out = fixture.init(&["--herd", "gizmos"]);

    assert_eq!(out.status.code(), Some(1));
    let file = fixture.herds().join("widgets.toml");
    assert_eq!(
        text(&out.stderr),
        format!(
            "loopherd init: herd widgets, written before herd: labels, feeds every issue on {}, \
             so a second herd would race it; set `default = true` in {}, take the herd-label \
             filter and claim check `loopherd init --herd widgets --diff` then shows into it, \
             and run this again\n",
            fixture.shown_repo().display(),
            file.display()
        )
    );
    assert_eq!(fixture.config_listing(), before);

    assert_ok(&fixture.loopherd(&["herd", "set", "widgets", "default", "true"]));
    let with_key_only = fixture.config_listing();

    let out = fixture.init(&["--herd", "gizmos"]);

    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        text(&out.stderr),
        format!(
            "loopherd init: herd widgets's [queue] source has no herd: label filter, so it feeds \
             every issue on {} and a second herd would race it; the `default` key alone filters \
             nothing, so take the herd-label filter and claim check `loopherd init --herd widgets \
             --diff` shows into {}, and run this again\n",
            fixture.shown_repo().display(),
            file.display()
        )
    );
    assert_eq!(fixture.config_listing(), with_key_only);

    let diff = fixture.init(&["--herd", "widgets", "--diff"]);
    assert!(
        text(&diff.stdout).contains(r#"+  | select($herds == ["herd:widgets"] or $herds == [])"#),
        "{}",
        text(&diff.stdout)
    );
    let unfiltered = fs::read_to_string(&file).unwrap();
    let ready = "  | [.labels[].name | ascii_downcase] as $labels\n";
    assert!(unfiltered.contains(ready), "{unfiltered}");
    let filter = "  | ([$labels[] | select(startswith(\"herd:\"))] | unique) as $herds\n  \
                  | select($herds == [\"herd:widgets\"] or $herds == [])\n";
    let filtered = unfiltered.replacen(ready, &format!("{ready}{filter}"), 1);
    fs::write(&file, filtered).unwrap();
    assert_ok(&fixture.init(&["--herd", "gizmos"]));
}

#[cfg(unix)]
#[test]
fn on_a_terminal_a_yes_to_a_lead_asks_each_lead_default_and_writes_the_answers() {
    let fixture = Fixture::new(&["acme"]);
    fs::remove_file(fixture.config().join("config.toml")).unwrap();

    // Tracker, GitHub repo, max and lead by default; then merge and rebase yes,
    // the other switches off by default, and Enter for the rest.
    let out = fixture.init_on_terminal(&[], "\n\n\n\ny\n\ny\n");

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert!(
        shown.contains("What a lead may do on its own wherever its herd file's [lead] doesn't say"),
        "{shown}"
    );
    for question in [
        "  merge: merge a PR its reviewer verified (off means you do it)? [y/N]: ",
        "  follow_ups_ready: file a qualifying review follow-up ready to claim \
         (off means you do it)? [y/N]: ",
    ] {
        assert!(shown.contains(question), "missing {question:?} in\n{shown}");
    }
    assert!(!shown.contains("How is it kept from merging?"), "{shown}");
    assert!(
        shown.contains(
            "sets the lead defaults in config.toml: merge = true, \
             install = false, rebase = true, new_tasks = false"
        ),
        "{shown}"
    );
    assert_eq!(
        fs::read_to_string(fixture.config().join("config.toml")).unwrap(),
        "[lead_defaults]\nmerge = true\ninstall = false\nrebase = true\nnew_tasks = false\n\
         design_escalation = false\nblocked_dialogs = false\nfollow_ups_ready = false\n"
    );
    let herds = text(&fixture.loopherd(&["herds"]).stdout);
    assert!(
        herds.contains("merge on (herd file), install off (herd file), rebase on (herd file)"),
        "{herds}"
    );
}

#[cfg(unix)]
#[test]
fn on_a_terminal_a_lead_asks_only_the_lead_defaults_config_toml_leaves_unset() {
    let fixture = Fixture::new(&["acme"]);
    let config = fixture.config().join("config.toml");
    fs::write(
        &config,
        "# mine\n[lead_defaults]\nmerge = false\nrebase = true\n",
    )
    .unwrap();

    // Tracker, GitHub repo, max and lead by default; then install yes, the
    // other unset switches off, and Enter for the rest.
    let out = fixture.init_on_terminal(&[], "\n\n\n\ny\n\n\n\n\n");

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert!(!shown.contains("  merge: "), "{shown}");
    assert!(!shown.contains("  rebase: "), "{shown}");
    assert!(
        shown.contains("  install: run scripts/install and loopherd install-hook (off means you do it)? [y/N]: "),
        "{shown}"
    );
    assert!(
        shown.contains("The lead has merge off. How is it kept from merging?"),
        "{shown}"
    );
    assert_eq!(
        fs::read_to_string(&config).unwrap(),
        "# mine\n[lead_defaults]\nmerge = false\nrebase = true\ninstall = true\nnew_tasks = false\n\
         design_escalation = false\nblocked_dialogs = false\nfollow_ups_ready = false\n"
    );
}

#[cfg(unix)]
#[test]
fn on_a_terminal_set_lead_defaults_or_a_no_to_a_lead_ask_none() {
    let fixture = Fixture::new(&["acme"]);

    let out = fixture.init_on_terminal(&[], "\n\n\n");
    assert_ok(&out);
    assert!(!text(&out.stdout).contains("off means you do it"));

    let fixture = Fixture::new(&["acme"]);
    fs::remove_file(fixture.config().join("config.toml")).unwrap();

    let out = fixture.init_on_terminal(&[], "\n\n\nn\n");

    assert_ok(&out);
    assert!(!text(&out.stdout).contains("off means you do it"));
    assert!(!fixture.config().join("config.toml").exists());
}

#[cfg(unix)]
#[test]
fn on_a_terminal_declining_the_summary_leaves_the_lead_defaults_unset() {
    let fixture = Fixture::new(&["acme"]);
    fs::remove_file(fixture.config().join("config.toml")).unwrap();

    let out = fixture.on_terminal(
        &["--check", "cargo test"],
        &format!("{}n\n", "\n".repeat(21)),
    );

    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stdout));
    assert!(text(&out.stdout).contains("off means you do it"));
    assert!(text(&out.stdout).contains("nothing written"));
    assert!(!fixture.config().join("config.toml").exists());
}

#[test]
fn off_a_terminal_a_lead_asks_no_lead_defaults_and_leaves_them_unset() {
    let fixture = Fixture::new(&["acme"]);
    fs::remove_file(fixture.config().join("config.toml")).unwrap();

    let out = fixture.init(&[]);

    assert_ok(&out);
    assert!(!text(&out.stderr).contains("off means you do it"));
    assert!(fixture.herds().join("widgets-lead.md").exists());
    assert!(!fixture.config().join("config.toml").exists());
}

#[cfg(unix)]
#[test]
fn on_a_terminal_a_rerun_adding_a_lead_asks_the_unset_lead_defaults_and_writes_them() {
    let fixture = Fixture::new(&["acme"]);
    let config = fixture.config().join("config.toml");
    fs::write(&config, "[lead_defaults]\nrebase = false\n").unwrap();
    assert_ok(&fixture.init(&["--no-lead"]));
    fill_in_the_source(&fixture);
    let typed = [
        "",  // repo
        "",  // checks
        "",  // max
        "y", // lead
        "y", // merge
        "", "", "", "", "",  // the other unset switches
        "y", // apply
    ];
    // Enter for the rest, the template upgrades included.
    let input = typed.join("\n") + &"\n".repeat(12);

    let out = fixture.on_terminal(&[], &input);

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert!(!shown.contains("  rebase: "), "{shown}");
    assert!(!shown.contains("How is it kept from merging?"), "{shown}");
    assert_eq!(
        fs::read_to_string(&config).unwrap(),
        "[lead_defaults]\nrebase = false\nmerge = true\ninstall = false\nnew_tasks = false\n\
         design_escalation = false\nblocked_dialogs = false\nfollow_ups_ready = false\n"
    );
    assert_eq!(herd_toml(&fixture)["lead"]["merge"].as_bool(), Some(true));
}

#[cfg(unix)]
#[test]
fn on_a_terminal_a_merge_guard_given_leaves_the_merge_switch_unasked_and_off() {
    let fixture = Fixture::new(&["acme"]);
    let config = fixture.config().join("config.toml");
    fs::remove_file(&config).unwrap();

    // Tracker, GitHub repo, max and lead by default; then install yes, and Enter for the rest.
    let out = fixture.init_on_terminal(&["--merge-guard", "hook"], "\n\n\n\ny\n\n\n\n\n\n");

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert!(!shown.contains("  merge: "), "{shown}");
    assert!(shown.contains("  install: "), "{shown}");
    let lead = herd_toml(&fixture)["lead"].clone();
    assert_eq!(lead["merge"].as_bool(), Some(false), "{lead}");
    assert_eq!(lead["merge_guard"].as_str(), Some("hook"), "{lead}");
    assert_eq!(
        fs::read_to_string(&config).unwrap(),
        "[lead_defaults]\ninstall = true\nrebase = false\nnew_tasks = false\n\
         design_escalation = false\nblocked_dialogs = false\nfollow_ups_ready = false\n"
    );
}

#[cfg(unix)]
#[test]
fn on_a_terminal_a_rerun_adding_a_lead_with_a_merge_guard_never_asks_the_merge_switch() {
    let fixture = Fixture::new(&["acme"]);
    let config = fixture.config().join("config.toml");
    fs::remove_file(&config).unwrap();
    assert_ok(&fixture.init(&["--no-lead"]));
    fill_in_the_source(&fixture);
    let typed = [
        "",  // repo
        "",  // checks
        "",  // max
        "y", // lead
        "", "", "", "", "", "",  // the switches but merge
        "y", // apply
    ];
    let input = typed.join("\n") + &"\n".repeat(12);

    let out = fixture.on_terminal(&["--merge-guard", "hook"], &input);

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert!(!shown.contains("  merge: "), "{shown}");
    let lead = herd_toml(&fixture)["lead"].clone();
    assert_eq!(lead["merge"].as_bool(), Some(false), "{lead}");
    assert_eq!(lead["merge_guard"].as_str(), Some("hook"), "{lead}");
}

#[cfg(unix)]
#[test]
fn on_a_terminal_a_rerun_refuses_a_merge_guard_under_merge_on_before_asking_a_switch() {
    let fixture = Fixture::new(&["acme"]);
    let config = fixture.config().join("config.toml");
    assert_ok(&fixture.init(&["--no-lead"]));
    fill_in_the_source(&fixture);
    fs::write(&config, "[lead_defaults]\nmerge = true\n").unwrap();

    let out = fixture.on_terminal(&["--merge-guard", "hook"], "\n\n\ny\n");

    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stdout));
    let shown = text(&out.stdout);
    assert!(
        shown.contains(
            "--merge-guard is for a lead with merge off, and [lead_defaults] turns merge on"
        ),
        "{shown}"
    );
    assert!(!shown.contains("off means you do it"), "{shown}");
}

#[test]
fn a_failed_setup_check_is_warned_of_naming_loopherd_start_and_init_goes_on() {
    let fixture = Fixture::new(&["acme"]);
    executable(
        &fixture.gh_dir().join("herdr"),
        "#!/bin/sh\necho '{\"running\":false,\"version\":null,\"socket\":\"/run/stub/herdr.sock\"}'\n",
    );

    let out = fixture.init(&[]);

    assert_ok(&out);
    let stderr = text(&out.stderr);
    assert!(
        stderr.contains("loopherd init: warning: herdr: ")
            && stderr.contains("(`loopherd start` walks you through setup)"),
        "{stderr}"
    );
    assert!(fixture.herds().join("widgets.toml").exists());
}

const WITH_EVERY_TEMPLATE: [&str; 6] = [
    "--with",
    "wayfinding",
    "--with",
    "grill-batch",
    "--with",
    "groom",
];

impl Fixture {
    /// Replaces the herd init just wrote with the one in `golden`, a fixture
    /// of `== <file>` sections.
    fn write_herd_fixture(&self, golden: &str) {
        let golden = fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/init")
                .join(golden),
        )
        .unwrap();
        let repo = toml::Value::from(self.shown_repo().display().to_string());
        let golden = golden
            .replace("repo = \"<root>/widgets\"", &format!("repo = {repo}"))
            .replace("<root>", &self.root.path().display().to_string());
        for section in format!("\n{golden}").split("\n== ").skip(1) {
            let (name, body) = section.split_once('\n').unwrap();
            if name.starts_with("widgets") {
                fs::write(self.herds().join(name), format!("{}\n", body.trim_end())).unwrap();
            }
        }
    }

    /// Every herd and prompt file in the herds directory, each under a
    /// `== <name>` line, with the temp dir shown as `<root>`.
    fn herd_files(&self) -> String {
        let mut names = self.herd_file_names();
        names.retain(|name| name != ".herds.lock");
        let repo = toml::Value::from(self.shown_repo().display().to_string());
        names
            .iter()
            .map(|name| {
                let body = fs::read_to_string(self.herds().join(name)).unwrap();
                format!("== {name}\n{body}")
            })
            .collect::<String>()
            .replace(&format!("repo = {repo}"), "repo = \"<root>/widgets\"")
            .replace(&self.root.path().display().to_string(), "<root>")
    }

    /// Every prompt of the herd: each template's and the lead's, inline or in a file.
    fn herd_prompts(&self) -> Vec<(String, String)> {
        let herd = herd_toml(self);
        let prompt = |table: &toml::Table| match (table.get("prompt"), table.get("prompt_file")) {
            (Some(prompt), _) => prompt.as_str().unwrap().to_string(),
            (None, Some(file)) => {
                fs::read_to_string(self.herds().join(file.as_str().unwrap())).unwrap()
            }
            (None, None) => String::new(),
        };
        let templates = herd["template"].as_table().unwrap();
        let mut prompts: Vec<(String, String)> = templates
            .iter()
            .map(|(name, t)| (name.clone(), prompt(t.as_table().unwrap())))
            .collect();
        prompts.push(("lead".into(), prompt(herd["lead"].as_table().unwrap())));
        prompts
    }
}

#[test]
fn with_every_template_init_writes_the_herd_byte_for_byte() {
    let fixture = Fixture::new(&["acme"]);

    assert_ok(&fixture.init(&WITH_EVERY_TEMPLATE));

    let golden =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/init/github-every-template.txt");
    assert_eq!(fixture.herd_files(), fs::read_to_string(&golden).unwrap());
}

#[test]
fn init_names_the_gh_account_in_prompts_and_checks_as_a_placeholder_and_in_sources_literally() {
    let fixture = Fixture::new(&["acme"]);

    assert_ok(&fixture.init(&WITH_EVERY_TEMPLATE));

    for (name, prompt) in fixture.herd_prompts() {
        for literal in ["--user acme", "--assignee acme", " as acme", "\"acme\""] {
            assert!(
                !prompt.contains(literal),
                "{name} has {literal:?}:\n{prompt}"
            );
        }
        if name != "groom" {
            assert!(prompt.contains("--user {gh_account})"), "{name}:\n{prompt}");
        }
    }
    let herd = herd_toml(&fixture);
    for (name, template) in herd["template"].as_table().unwrap() {
        for check in ["done", "merged"] {
            if let Some(check) = template.get(check) {
                let check = check.as_str().unwrap();
                assert!(check.contains("--user {gh_account})"), "{name}: {check}");
            }
        }
    }
    assert_eq!(herd["gh_account"].as_str(), Some("acme"));
    for key in ["source", "backlog"] {
        let source = herd["queue"][key].as_str().unwrap();
        assert!(source.contains("--user acme)"), "{key}: {source}");
        assert!(!source.contains("gh_account"), "{key}: {source}");
    }
}

#[test]
fn herd_upgrade_rewrites_a_pre_gh_account_herds_prompts_to_what_init_writes_now() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&WITH_EVERY_TEMPLATE));
    fixture.name_members_by_herd("widgets");
    let herd_file = fixture.herds().join("widgets.toml");
    let files = [
        "widgets.toml",
        "widgets-lead.md",
        "widgets-grill.md",
        "widgets-grill-batch.md",
    ];
    let read = || -> Vec<String> {
        files
            .iter()
            .map(|f| fs::read_to_string(fixture.herds().join(f)).unwrap())
            .collect()
    };
    let today: Vec<String> = read().iter().map(|f| without_https_only(f)).collect();
    fixture.write_herd_fixture("github-before-gh-account.txt");
    let checks_before = fs::read_to_string(&herd_file).unwrap();

    let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "\n\n\n\n")
    else {
        return;
    };

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert!(shown.contains("gh-account — "), "{shown}");
    assert_eq!(read(), today, "{shown}");
    let upgraded = herd_toml(&fixture);
    let before: toml::Table = checks_before.parse().unwrap();
    assert_eq!(upgraded["queue"], before["queue"]);
    assert_eq!(upgraded["gh_account"].as_str(), Some("acme"));
    for (name, template) in upgraded["template"].as_table().unwrap() {
        for check in ["done", "merged"] {
            if let Some(check) = template.get(check).and_then(toml::Value::as_str) {
                assert!(check.contains("--user {gh_account})"), "{name}: {check}");
            }
        }
    }
    assert_eq!(
        text(
            &fixture
                .loopherd_on_terminal(&["herd", "upgrade", "widgets"], "")
                .unwrap()
                .stdout
        ),
        "herd widgets is up to date\r\n"
    );
}

#[test]
fn herd_upgrade_has_merged_checks_print_pr_numbers_as_init_writes_them_now() {
    for old in [
        "--jq 'length > 0' | grep -qx true\"",
        "--jq length | grep -qx 1\"",
    ] {
        let fixture = Fixture::new(&["acme"]);
        assert_ok(&fixture.init(&WITH_EVERY_TEMPLATE));
        let herd_file = fixture.herds().join("widgets.toml");
        let today = fs::read_to_string(&herd_file).unwrap();
        let before = today.replace("--jq '.[].number' | grep .\"", old);
        assert_ne!(before, today);
        fs::write(&herd_file, before).unwrap();

        let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "\n") else {
            return;
        };

        assert_ok(&out);
        assert_eq!(fs::read_to_string(&herd_file).unwrap(), today, "{old}");
        let diff = fixture.init(&["--diff"]);
        assert_ok(&diff);
        assert_eq!(text(&diff.stdout), "", "{old}");
    }
}

/// The checks change before the batch grill is offered, so its diff shows the check it will have.
#[test]
fn a_template_herd_upgrade_offers_beside_old_merged_checks_is_shown_printing_pr_numbers() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--with", "wayfinding"]));
    let herd_file = fixture.herds().join("widgets.toml");
    let today = fs::read_to_string(&herd_file).unwrap();
    fs::write(&herd_file, without_named_merges(&today)).unwrap();

    let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], &"y\n".repeat(8))
    else {
        return;
    };

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert!(shown.contains("+[template.grill-batch]"), "{shown}");
    for line in shown.lines().filter(|line| line.starts_with("+merged = ")) {
        assert!(line.contains("--jq '.[].number' | grep ."), "{line}");
    }
    let herd = herd_toml(&fixture);
    for template in ["issue", "wayfinding", "grill-batch"] {
        let merged = herd["template"][template]["merged"].as_str().unwrap();
        assert!(
            merged.ends_with("--jq '.[].number' | grep ."),
            "{template}: {merged}"
        );
    }
}

#[test]
fn a_herd_whose_prompts_name_the_account_itself_still_diffs_clean() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&WITH_EVERY_TEMPLATE));
    fixture.write_herd_fixture("github-before-gh-account.txt");

    let out = fixture.init(&["--diff"]);

    assert_ok(&out);
    assert_eq!(text(&out.stdout), "");
}

/// D352 item 4: `init --diff` shows a herd naming the account itself no HTTPS-only
/// note in its herd file and prompts until it takes the `gh-account` offer, then
/// one for each push there.
#[test]
fn a_herd_naming_the_account_itself_is_shown_the_https_only_note_once_upgraded() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&WITH_EVERY_TEMPLATE));
    let notes = |text: &str| text.matches("over HTTPS only;").count();
    let written_now = notes(&fixture.herd_files());
    assert!(written_now > 0);
    fixture.write_herd_fixture("github-before-gh-account.txt");
    assert_eq!(notes(&text(&fixture.init(&["--diff"]).stdout)), 0);
    let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", "widgets"], "\n\n\n\n")
    else {
        return;
    };
    assert_ok(&out);

    let out = fixture.init(&["--diff"]);

    let shown = text(&out.stdout);
    assert_eq!(notes(&shown), written_now, "{shown}");
}

#[test]
fn a_rerun_moves_the_account_named_in_prompts_written_before_gh_account() {
    let fixture = Fixture::new(&["acme", "bob"]);
    assert_ok(&fixture.init(&WITH_EVERY_TEMPLATE));
    fixture.write_herd_fixture("github-before-gh-account.txt");

    assert_ok(&fixture.init(&["--gh-account", "bob"]));

    for (name, prompt) in fixture.herd_prompts() {
        for literal in ["--user acme", "--assignee acme", " as acme", "\"acme\""] {
            assert!(
                !prompt.contains(literal),
                "{name} has {literal:?}:\n{prompt}"
            );
        }
        if name != "groom" {
            assert!(prompt.contains("--user bob)"), "{name}:\n{prompt}");
        }
    }
    let merged = &herd_toml(&fixture)["template"]["issue"]["merged"];
    assert!(merged.as_str().unwrap().contains("--user bob)"), "{merged}");
}

const PUSH_AS_ACCOUNT: &str = "credential.helper='!gh auth git-credential' push";
const HTTPS_ONLY: &str =
    "push runs as the account over HTTPS only; over SSH, git uses the machine's SSH key.";

/// `text` on one line, without the `#` that starts a comment's lines.
fn unwrapped(text: &str) -> String {
    text.split_whitespace()
        .filter(|word| *word != "#")
        .collect::<Vec<_>>()
        .join(" ")
}

/// `text` as init wrote it before its merged checks printed PR numbers.
fn without_named_merges(text: &str) -> String {
    text.replace(
        "--jq '.[].number' | grep .\"",
        "--jq 'length > 0' | grep -qx true\"",
    )
}

/// `text` as init wrote it before its pushes said they hold over HTTPS only.
fn without_https_only(text: &str) -> String {
    text.split_inclusive('\n')
        .filter(|line| !line.contains("over HTTPS only;") && !line.contains("over SSH, git uses"))
        .collect()
}

#[test]
fn under_an_ssh_origin_every_push_as_the_account_says_it_holds_over_https_only() {
    for tracker in [
        &["--tracker", "github"][..],
        &["--tracker", "local"],
        &OTHER,
    ] {
        let fixture = Fixture::new(&["acme"]);
        fixture.set_origin("git@github.com:acme/widgets.git");
        let routed = ["--with", "wayfinding", "--with", "grill-batch"];

        assert_ok(&fixture.init(&[tracker, &routed].concat()));

        let written = unwrapped(&(fixture.herd_files() + &fixture.written()));
        let pushes = written.matches(PUSH_AS_ACCOUNT).count();
        assert!(pushes >= 4, "{tracker:?}: {pushes} pushes\n{written}");
        assert_eq!(
            written.matches(HTTPS_ONLY).count(),
            pushes,
            "{tracker:?}: {written}"
        );
    }
}

#[test]
fn a_rerun_moves_the_account_in_a_herd_written_before_pushes_said_https_only() {
    let fixture = Fixture::new(&["acme", "bob"]);
    assert_ok(&fixture.init(&["--tracker", "local", "--with", "grill-batch"]));
    let herd_file = fixture.herds().join("widgets.toml");
    let written = fs::read_to_string(&herd_file).unwrap();
    let before = without_https_only(&written);
    assert_ne!(before, written);
    fs::write(&herd_file, before).unwrap();

    assert_ok(&fixture.init(&["--gh-account", "bob"]));

    let comments = herd_comment_text(&fixture);
    assert!(comments.contains("pushes as bob with"), "{comments}");
    assert!(!comments.contains("acme with"), "{comments}");
}

/// What `tests/fixtures/init/v0.2.11/<tracker>-<shape>.txt` holds, one file per
/// tracker and shape: the herds directory v0.2.11's own `init` wrote with these
/// flags. No shape has groom alone: it adds the `[template.groom]` that
/// every-template has and leaves the queue as it was.
const V0_2_TRACKERS: [(&str, &[&str]); 3] = [
    ("github", &[]),
    ("local", &["--tracker", "local"]),
    ("other", &OTHER),
];
const V0_2_SHAPES: [(&str, &[&str]); 4] = [
    ("without-wayfinding", &[]),
    ("with-wayfinding", &["--with", "wayfinding"]),
    ("with-grill-batch", &["--with", "grill-batch"]),
    ("every-template", &WITH_EVERY_TEMPLATE),
];

/// Holds the fixtures to a real v0.2.11. Build one from its tag and run
/// `LOOPHERD_V0_2_11=<its binary> cargo test --test init v0_2_fixtures -- --ignored`.
#[test]
#[ignore = "needs a v0.2.11 binary in LOOPHERD_V0_2_11"]
fn the_v0_2_fixtures_are_what_v0_2_init_writes() {
    let v0_2 = std::env::var("LOOPHERD_V0_2_11").expect("LOOPHERD_V0_2_11, a v0.2.11 binary");
    let version = Command::new(&v0_2).arg("--version").output().unwrap();
    assert_eq!(text(&version.stdout).trim(), "loopherd 0.2.11");
    for (tracker, tracker_args) in V0_2_TRACKERS {
        for (shape, with) in V0_2_SHAPES {
            let fixture = Fixture::new(&["acme"]);
            // Its [lead_defaults] holds a switch v0.2.11 refuses.
            fs::remove_file(fixture.config().join("config.toml")).unwrap();

            let out = fixture.run(
                Command::new(&v0_2)
                    .arg("init")
                    .args(Fixture::CHECKS)
                    .args(tracker_args)
                    .args(with),
            );

            assert_ok(&out);
            let golden = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join(format!("tests/fixtures/init/v0.2.11/{tracker}-{shape}.txt"));
            assert_eq!(
                fixture.herd_files(),
                fs::read_to_string(&golden).unwrap(),
                "{tracker}-{shape}"
            );
        }
    }
}

/// Puts the herd in `v0.2.11/<golden>` where v0.2.11's `init` wrote it.
fn write_v0_2_herd(fixture: &Fixture, golden: &str) {
    fs::create_dir_all(fixture.herds()).unwrap();
    fixture.write_herd_fixture(&format!("v0.2.11/{golden}"));
}

#[test]
fn a_github_herd_v0_2_init_wrote_still_loads_and_feeds() {
    for golden in [
        "github-with-wayfinding.txt",
        "github-without-wayfinding.txt",
    ] {
        let fixture = Fixture::new(&["acme"]);
        fixture.gh_json("issues.json", ISSUES);
        write_v0_2_herd(&fixture, golden);

        assert_ok(&fixture.loopherd(&["herds"]));
        let feed = fixture.loopherd(&["feed", "widgets", "--dry-run"]);
        assert_ok(&feed);
        assert_eq!(
            text(&feed.stdout),
            "would add widgets-7 (template issue)\n\
             would add widgets-8 (template issue)\n\
             would add widgets-12 (template issue)\n\
             widgets: 0 would retire, 3 would add, 0 skipped, 0 errors\n",
            "{golden}"
        );
    }
}

#[test]
fn a_local_herd_v0_2_init_wrote_still_loads_and_feeds() {
    for golden in ["local-with-wayfinding.txt", "local-without-wayfinding.txt"] {
        let fixture = Fixture::new(&["acme"]);
        let env = fixture.push_local_issues(LOCAL_ISSUES);
        write_v0_2_herd(&fixture, golden);

        assert_ok(&fixture.loopherd(&["herds"]));
        let feed = fixture.loopherd_with(&env, &["feed", "widgets", "--dry-run"]);
        assert_ok(&feed);
        assert_eq!(
            text(&feed.stdout),
            "source: skipped .scratch/auth/issues/09-audit-log.md: its Blocked by item \
             \"the login form\" names no issue number\n\
             would add widgets-auth-01 (template issue)\n\
             would add widgets-auth-05 (template issue)\n\
             would add widgets-auth-07 (template issue)\n\
             skipped: no slot widgets-billing-01\n\
             widgets: 0 would retire, 3 would add, 1 skipped, 0 errors\n",
            "{golden}"
        );
    }
}

#[test]
fn a_github_herd_v0_2_init_wrote_still_routes_what_its_templates_take() {
    for (shape, issues, fed) in [
        (
            "with-wayfinding",
            WAYFINDING_ISSUES,
            "would add widgets-7 (template issue)\n\
             would add widgets-research-13 (template wayfinding)\n\
             would add widgets-research-14 (template wayfinding)\n\
             skipped: no slot widgets-research-15\n\
             widgets: 0 would retire, 3 would add, 1 skipped, 0 errors\n",
        ),
        (
            "with-grill-batch",
            GRILL_BATCH_ISSUES,
            "would add widgets-7 (template issue)\n\
             would add widgets-grill-batch-21 (template grill-batch)\n\
             would add widgets-25 (template issue)\n\
             widgets: 0 would retire, 3 would add, 0 skipped, 0 errors\n",
        ),
        (
            "every-template",
            GRILL_BATCH_ISSUES,
            "would add widgets-7 (template issue)\n\
             would add widgets-grill-batch-21 (template grill-batch)\n\
             would add widgets-research-25 (template wayfinding)\n\
             widgets: 0 would retire, 3 would add, 0 skipped, 0 errors\n",
        ),
    ] {
        let fixture = Fixture::new(&["acme"]);
        fixture.gh_json("issues.json", issues);
        write_v0_2_herd(&fixture, &format!("github-{shape}.txt"));

        let feed = fixture.loopherd(&["feed", "widgets", "--dry-run"]);

        assert_ok(&feed);
        assert_eq!(text(&feed.stdout), fed, "{shape}");
    }
}

#[test]
fn a_local_herd_v0_2_init_wrote_still_routes_what_its_templates_take() {
    for (shape, fed) in [
        (
            "with-wayfinding",
            "would add widgets-f-01 (template issue)\n\
             would add widgets-research-f-03 (template wayfinding)\n\
             would add widgets-f-04 (template issue)\n\
             widgets: 0 would retire, 3 would add, 0 skipped, 0 errors\n",
        ),
        (
            "with-grill-batch",
            "would add widgets-f-01 (template issue)\n\
             would add widgets-grill-batch-f-02 (template grill-batch)\n\
             would add widgets-grill-batch-f-03 (template grill-batch)\n\
             widgets: 0 would retire, 3 would add, 0 skipped, 0 errors\n",
        ),
        (
            "every-template",
            "would add widgets-f-01 (template issue)\n\
             would add widgets-grill-batch-f-02 (template grill-batch)\n\
             would add widgets-grill-batch-f-03 (template grill-batch)\n\
             widgets: 0 would retire, 3 would add, 0 skipped, 0 errors\n",
        ),
    ] {
        let fixture = Fixture::new(&["acme"]);
        let env = fixture.push_local_issues(LOCAL_GRILL_ISSUES);
        write_v0_2_herd(&fixture, &format!("local-{shape}.txt"));

        let feed = fixture.loopherd_with(&env, &["feed", "widgets", "--dry-run"]);

        assert_ok(&feed);
        assert_eq!(text(&feed.stdout), fed, "{shape}");
    }
}

/// Its `source` is empty until the human fills it in, so no feed runs before.
#[test]
fn an_other_herd_v0_2_init_wrote_still_feeds_once_its_source_is_filled_in() {
    let issue = ("issue 7 feat tdd add", "widgets-7 (template issue)");
    let wayfinding = (
        "wayfinding 8 docs research survey",
        "widgets-research-8 (template wayfinding)",
    );
    let grill_batch = (
        "grill-batch 9 docs grilling pick",
        "widgets-grill-batch-9 (template grill-batch)",
    );
    for (shape, tasks) in [
        ("without-wayfinding", &[("7 feat tdd add", issue.1)][..]),
        ("with-wayfinding", &[issue, wayfinding]),
        ("with-grill-batch", &[issue, grill_batch]),
        ("every-template", &[issue, wayfinding, grill_batch]),
    ] {
        let fixture = Fixture::new(&["acme"]);
        write_v0_2_herd(&fixture, &format!("other-{shape}.txt"));
        let herds = text(&fixture.loopherd(&["herds"]).stdout);
        assert_eq!(
            herds.lines().next(),
            Some(
                "invalid widgets.toml: queue: source is empty; \
                 set the shell command that prints the ready tasks"
            ),
            "{shape}: {herds}"
        );
        let lines: String = tasks.iter().map(|(line, _)| format!(" '{line}'")).collect();
        let source = toml::Value::from(format!("printf '%s\\n'{lines}"));
        let file = fixture.herds().join("widgets.toml");
        let herd = fs::read_to_string(&file).unwrap();
        fs::write(
            &file,
            herd.replace("source = \"\"\n", &format!("source = {source}\n")),
        )
        .unwrap();

        assert_ok(&fixture.loopherd(&["herds"]));
        let feed = fixture.loopherd(&["feed", "widgets", "--dry-run"]);
        assert_ok(&feed);
        let adds: String = tasks
            .iter()
            .map(|(_, member)| format!("would add {member}\n"))
            .collect();
        assert_eq!(
            text(&feed.stdout),
            format!(
                "{adds}widgets: 0 would retire, {} would add, 0 skipped, 0 errors\n",
                tasks.len()
            ),
            "{shape}"
        );
    }
}

#[test]
fn a_herd_v0_2_init_wrote_with_every_template_still_adds_its_groomer_and_live_grill() {
    for (tracker, id, path) in [
        ("github", "7", &[][..]),
        ("local", "f-07", &[".scratch/f/issues/07-pick.md"]),
        ("other", "7", &[]),
    ] {
        let fixture = Fixture::new(&["acme"]);
        executable(
            &fixture.gh_dir().join("herdr"),
            "#!/bin/sh\ncase \"$*\" in\n\
             'status server --json') echo '{\"running\":true,\"version\":\"9.9.9\",\"socket\":\"/run/stub/herdr.sock\"}' ;;\n\
             'agent list') echo '{\"result\": {\"agents\": []}}' ;;\n\
             'workspace list') echo '{\"result\": {\"workspaces\": [{\"workspace_id\": \"w1\", \"label\": \"widgets\"}]}}' ;;\n\
             *) exit 64 ;;\nesac\n",
        );
        write_v0_2_herd(&fixture, &format!("{tracker}-every-template.txt"));
        fill_in_the_source(&fixture);
        // As a shepherd outside herdr would, name the workspace.
        let file = fixture.herds().join("widgets.toml");
        let herd = fs::read_to_string(&file).unwrap();
        fs::write(&file, format!("workspace = \"widgets\"\n{herd}")).unwrap();

        let grill = [&["grill", id, "pick"], path].concat();
        for (args, member) in [
            (&["groom"][..], "name groom-widgets\nbranch none\n".into()),
            (
                &grill,
                format!("name widgets-grill-{id}\nbranch docs/{id}-pick\n"),
            ),
        ] {
            let add = fixture.loopherd(&[&["add", "--dry-run", "widgets"], args].concat());
            assert_ok(&add);
            assert!(
                text(&add.stdout).starts_with(&member),
                "{tracker} {args:?}:\n{}",
                text(&add.stdout)
            );
        }
    }
}

/// Each `[template.<name>]`'s member name in `herd`'s file.
fn template_names(fixture: &Fixture, herd: &str) -> Vec<(String, String)> {
    let text = fs::read_to_string(fixture.herds().join(format!("{herd}.toml"))).unwrap();
    let table: toml::Table = toml::from_str(&text).unwrap();
    let mut names: Vec<(String, String)> = table["template"]
        .as_table()
        .unwrap()
        .iter()
        .map(|(template, t)| (template.clone(), t["name"].as_str().unwrap().into()))
        .collect();
    names.sort();
    names
}

fn issue_name(fixture: &Fixture, herd: &str) -> String {
    let names = template_names(fixture, herd);
    let (_, name) = names.iter().find(|(t, _)| t == "issue").unwrap();
    name.clone()
}

#[test]
fn members_are_named_by_the_herd_names_initials_or_its_first_three_characters() {
    for (herd, name) in [
        ("my-game-herd", "mgh-{number}"),
        ("loopherd-cloud", "lc-{number}"),
        ("data_sync-2nd", "ds2-{number}"),
        ("double--dash-", "dd-{number}"),
        ("widgets", "wid-{number}"),
        ("ab", "ab-{number}"),
    ] {
        let fixture = Fixture::new(&["acme"]);

        assert_ok(&fixture.init(&["--herd", herd]));

        assert_eq!(issue_name(&fixture, herd), name, "{herd}");
        assert_ok(&fixture.loopherd(&["herds"]));
    }
}

#[test]
fn member_prefix_names_every_template_but_the_groomer() {
    let every = ["--member-prefix", "gm", "--with", "groom"];
    let routed = ["--with", "wayfinding", "--with", "grill-batch"];
    for (tracker, expected) in [
        (
            TRACKERS[0],
            [
                ("grill", "gm-grill-{number}"),
                ("grill-batch", "gm-grill-batch-{number}"),
                ("groom", "groom-{herd}"),
                ("issue", "gm-{number}"),
                ("wayfinding", "gm-research-{number}"),
            ],
        ),
        // A local id is words, so its role goes last, where no plain id can have it (D359, D461).
        (
            TRACKERS[1],
            [
                ("grill", "gm-grill-{id}"),
                ("grill-batch", "gm-{id}-grill-batch"),
                ("groom", "groom-{herd}"),
                ("issue", "gm-{id}"),
                ("wayfinding", "gm-{id}-research"),
            ],
        ),
        (
            TRACKERS[2],
            [
                ("grill", "gm-grill-{number}"),
                ("grill-batch", "gm-grill-batch-{number}"),
                ("groom", "groom-{herd}"),
                ("issue", "gm-{number}"),
                ("wayfinding", "gm-research-{number}"),
            ],
        ),
    ] {
        let fixture = Fixture::new(&["acme"]);

        assert_ok(&fixture.init(&[tracker, &every, &routed].concat()));

        let names = template_names(&fixture, "widgets");
        let names: Vec<(&str, &str)> = names
            .iter()
            .map(|(t, name)| (t.as_str(), name.as_str()))
            .collect();
        assert_eq!(names, expected, "{tracker:?}");
    }
}

#[test]
fn a_long_herd_name_takes_every_routed_template_by_its_short_prefix() {
    let fixture = Fixture::new(&["acme"]);

    assert_ok(&fixture.init(&[
        "--herd",
        "widgets-platform-0123456789",
        "--with",
        "wayfinding",
        "--with",
        "grill-batch",
    ]));

    assert_eq!(
        template_names(&fixture, "widgets-platform-0123456789"),
        [
            ("grill", "wp0-grill-{number}"),
            ("grill-batch", "wp0-grill-batch-{number}"),
            ("issue", "wp0-{number}"),
            ("wayfinding", "wp0-research-{number}"),
        ]
        .map(|(t, name)| (t.to_string(), name.to_string()))
    );
}

#[test]
fn a_local_source_cuts_each_id_to_fit_the_member_prefix() {
    let long = "a-feature-name-of-31-characters";
    let fixture = Fixture::new(&["acme"]);
    let path = format!(".scratch/{long}/issues/01-build.md");
    let short = ".scratch/queue/issues/01-pick.md";
    fixture.push_local_issues_to_plain_origin(&[
        (&path, "Status: ready-for-agent\n"),
        (short, "Status: grilling grill:batch\n"),
    ]);
    let local = ["--tracker", "local", "--with", "grill-batch"];
    assert_ok(&fixture.init(&[&local[..], &["--member-prefix", "thirteen-char"]].concat()));

    let feed = fixture.loopherd(&["feed", "widgets", "--dry-run"]);

    let fed = text(&feed.stdout);
    let added = fed
        .lines()
        .find_map(|line| line.strip_prefix("would add ")?.split(' ').next())
        .unwrap_or_else(|| panic!("{fed}\n{}", text(&feed.stderr)));
    assert_eq!(added.len(), 32, "{added}");
    assert!(added.starts_with("thirteen-char-a-feature-"), "{added}");
    let source = fixture.herd_get("queue.source");
    assert!(
        source.contains("the member prefix leaves no room for its grill-batch name"),
        "{source}"
    );
    assert!(!source.contains("the herd name leaves"), "{source}");
}

/// Runs init with `args` over the herds already there, which must refuse with
/// `why` and change nothing.
fn assert_prefix_refused(fixture: &Fixture, args: &[&str], why: &str) {
    let before = fixture.config_listing();

    let out = fixture.init(args);

    assert_eq!(out.status.code(), Some(1), "{args:?}");
    assert_eq!(
        text(&out.stderr),
        format!("loopherd init: {why}; pass another --member-prefix\n"),
        "{args:?}"
    );
    assert_eq!(fixture.config_listing(), before, "{args:?}");
    assert!(!fixture.repo().join("AGENTS.md").exists(), "{args:?}");
}

#[test]
fn a_member_prefix_that_cant_start_a_member_name_is_refused() {
    let fixture = Fixture::new(&["acme"]);
    for prefix in ["", "Mgh", "2nd", "-x", "a b", "a.b", "{herd}"] {
        assert_prefix_refused(
            &fixture,
            &[&format!("--member-prefix={prefix}")],
            &format!(
                "{prefix:?} can't be a member prefix: it needs a lowercase letter, then only \
                 a-z, 0-9, _ and -"
            ),
        );
    }
}

#[test]
fn a_member_prefix_without_room_for_a_grill_batch_name_is_refused() {
    let fixture = Fixture::new(&["acme"]);

    assert_prefix_refused(
        &fixture,
        &["--member-prefix", "fourteen-chars"],
        "the member prefix fourteen-chars leaves no room for its longest member name, \
         fourteen-chars-grill-batch-<number>, in 32 characters; it takes at most 13",
    );
    assert_ok(&fixture.init(&["--member-prefix", "thirteen-char", "--with", "grill-batch"]));
}

#[test]
fn a_member_prefix_a_shepherd_or_a_lead_is_named_by_is_refused() {
    let fixture = Fixture::new(&["acme"]);
    for (prefix, whose) in [
        ("shepherd", "a shepherd's"),
        ("shepherd-a", "a shepherd's"),
        ("lead", "a lead's"),
        ("lead-widgets", "a lead's"),
    ] {
        assert_prefix_refused(
            &fixture,
            &["--member-prefix", prefix],
            &format!(
                "the member prefix {prefix} is reserved: {prefix}-<n> would read as {whose} name"
            ),
        );
    }
    assert_ok(&fixture.init(&["--member-prefix", "leader"]));
}

impl Fixture {
    /// Rewrites `herd`'s file, one init wrote, to name its members by the herd
    /// itself, as init did before it asked for a prefix.
    fn name_members_by_herd(&self, herd: &str) {
        let path = self.herds().join(format!("{herd}.toml"));
        let text = fs::read_to_string(&path).unwrap();
        let prefix = issue_name(self, herd);
        let (prefix, _) = prefix.split_once("-{").unwrap();
        let room = |name: &str| format!("awk -v room={} ", 32 - name.len() - 1);
        let old = text
            .replace(&format!("name = \"{prefix}-"), "name = \"{herd}-")
            .replace(&room(prefix), &room(herd))
            .replace(
                "the member prefix leaves no room",
                "the herd name leaves no room",
            );
        assert_ne!(old, text);
        fs::write(&path, old).unwrap();
    }

    /// Writes the herd file of `herd`, for another repo, with one template of
    /// `template_name`.
    fn write_other_herd(&self, herd: &str, template: &str, template_name: &str) {
        let repo = self.root.path().join("elsewhere");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(self.herds()).unwrap();
        let repo = toml::Value::from(repo.display().to_string());
        fs::write(
            self.herds().join(format!("{herd}.toml")),
            format!(
                "repo = {repo}\n[template.{template}]\nparams = [\"n\"]\n\
                 name = \"{template_name}\"\nbranch = \"b/{{n}}\"\nprompt = \"go\"\n"
            ),
        )
        .unwrap();
    }
}

#[test]
fn a_member_prefix_another_herds_templates_use_is_refused() {
    for (herd, template, name, prefix, taken) in [
        ("cards", "issue", "lh-{n}", "lh", "lh-{n}"),
        ("cards", "issue", "{herd}-{n}", "cards", "cards-{n}"),
        ("cards", "card", "lh-{n}-x", "lh", "lh-{n}-x"),
        (
            "lh",
            "grill",
            "{herd}-grill-{n}",
            "lh-grill",
            "lh-grill-{n}",
        ),
        // Its grills would be named as that herd's issues.
        ("lh-grill", "issue", "{herd}-{n}", "lh", "lh-grill-{n}"),
    ] {
        let fixture = Fixture::new(&["acme"]);
        fixture.write_other_herd(herd, template, name);

        assert_prefix_refused(
            &fixture,
            &["--member-prefix", prefix],
            &format!(
                "the member prefix {prefix} is taken: herd {herd}'s [template.{template}] names \
                 its members {taken}"
            ),
        );
    }
    // `lh-{herd}` has no param, so it names one member and takes no prefix.
    for name in ["lh-{herd}", "lhc-{n}", "{n}-lh"] {
        let fixture = Fixture::new(&["acme"]);
        fixture.write_other_herd("cards", "issue", name);
        assert_ok(&fixture.init(&["--member-prefix", "lh"]));
    }
}

#[test]
fn a_default_member_prefix_another_herd_uses_is_refused_off_a_terminal() {
    let fixture = Fixture::new(&["acme"]);
    fixture.write_other_herd("wider", "issue", "wid-{n}");

    assert_prefix_refused(
        &fixture,
        &[],
        "the member prefix wid is taken: herd wider's [template.issue] names its members wid-{n}",
    );
}

#[test]
fn herd_upgrade_names_the_templates_it_adds_as_the_herd_names_its_others() {
    // Too long to name a routed template's members itself.
    let herd = "widgets-platform-0123456789";
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--herd", herd, "--member-prefix", "wp"]));

    let Some(out) = fixture.loopherd_on_terminal(&["herd", "upgrade", herd], &"y\n".repeat(4))
    else {
        return;
    };

    assert_ok(&out);
    assert_eq!(
        template_names(&fixture, herd),
        [
            ("grill", "wp-grill-{number}"),
            ("grill-batch", "wp-grill-batch-{number}"),
            ("issue", "wp-{number}"),
            ("wayfinding", "wp-research-{number}"),
        ]
        .map(|(t, name)| (t.to_string(), name.to_string())),
        "{}",
        text(&out.stdout)
    );
}

#[test]
fn a_herd_that_names_its_members_by_the_herd_keeps_its_names() {
    for tracker in TRACKERS {
        let fixture = Fixture::with_herd(tracker);
        fixture.name_members_by_herd("widgets");
        let before = fixture.herd_file();

        let upgrade = fixture.loopherd(&["herd", "upgrade", "widgets"]);
        let rerun = fixture.init(&[]);

        assert_ok(&upgrade);
        assert_eq!(text(&upgrade.stdout), "herd widgets is up to date\n");
        assert_ok(&rerun);
        assert_eq!(fixture.herd_file(), before, "{tracker:?}");
        let diff = text(&fixture.init(&["--diff"]).stdout);
        assert!(!diff.contains("name = "), "{tracker:?}: {diff}");
        assert!(!diff.contains("room"), "{tracker:?}: {diff}");
    }
}

#[test]
fn diff_renders_the_prefix_the_herd_file_has_unless_given_another() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&["--member-prefix", "gm"]));

    let same = fixture.init(&["--diff"]);
    let other = fixture.init(&["--diff", "--member-prefix", "gx"]);

    assert_ok(&same);
    assert_eq!(text(&same.stdout), "");
    assert_eq!(other.status.code(), Some(1), "{}", text(&other.stderr));
    let shown = text(&other.stdout);
    assert_has(
        &shown,
        &["-name = \"gm-{number}\"", "+name = \"gx-{number}\""],
    );
}

#[test]
fn a_rerun_refuses_a_member_prefix() {
    let fixture = Fixture::new(&["acme"]);
    assert_ok(&fixture.init(&[]));
    let before = fixture.config_listing();

    let out = fixture.init(&["--member-prefix", "gm"]);

    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out.stderr).contains("--member-prefix sets up a new herd"),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(fixture.config_listing(), before);
}

#[cfg(unix)]
#[test]
fn on_a_terminal_each_refused_member_prefix_is_asked_again() {
    let fixture = Fixture::new(&["acme"]);
    fixture.write_other_herd("wider", "issue", "wid-{n}");
    let typed = "\n\n\nlead\nfourteen-chars\ngm\n".to_string() + &"\n".repeat(14);

    let out = fixture.on_terminal(&["--check", "cargo test"], &typed);

    assert_ok(&out);
    let shown = text(&out.stdout);
    assert_has(
        &shown,
        &[
            "Member prefix (wid): ",
            "the member prefix wid is taken: herd wider's [template.issue]",
            "the member prefix lead is reserved",
            "the member prefix fourteen-chars leaves no room",
            "  members gm-<n>\r\n",
        ],
    );
    assert!(!shown.contains("--member-prefix"), "{shown}");
    assert_eq!(issue_name(&fixture, "widgets"), "gm-{number}");
}
