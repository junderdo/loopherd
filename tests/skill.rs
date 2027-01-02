//! `loopherd --skill` and the skill `install-hook` installs, through the binary.

#![cfg(unix)]

#[path = "common/flat.rs"]
mod flat;
mod no_herdr;

use flat::flat;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn loopherd(home: &Path, args: &[&str]) -> Output {
    let out = Command::new(env!("CARGO_BIN_EXE_loopherd"))
        .args(args)
        .env("HOME", home)
        .env_remove("CLAUDE_CONFIG_DIR")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    out
}

fn skill(home: &Path) -> Vec<u8> {
    loopherd(home, &["--skill"]).stdout
}

/// The topics the cores send their reader to, in the order `loopherd docs` lists them.
const DETAIL_TOPICS: [&str; 9] = [
    "task-life",
    "handoffs",
    "revive",
    "notifying",
    "merge-guard",
    "commands",
    "lead-review",
    "lead-sandbox",
    "lead-watch",
];

/// The router, every role's core and every detail topic, as `--skill`,
/// `--section` and `docs` serve them.
fn served_skill(home: &Path) -> String {
    let mut served = skill(home);
    for role in ["shepherd", "lead", "groom"] {
        served.extend(loopherd(home, &["--skill", "--section", role]).stdout);
    }
    for topic in DETAIL_TOPICS {
        served.extend(loopherd(home, &["docs", topic]).stdout);
    }
    String::from_utf8(served).unwrap()
}

#[test]
fn skill_prints_the_router_naming_each_roles_core() {
    let home = tempfile::tempdir().unwrap();
    let printed = String::from_utf8(skill(home.path())).unwrap();
    assert!(printed.starts_with("---\nname: loopherd\n"), "{printed}");
    for role in ["shepherd", "lead", "groom"] {
        let command = format!("`loopherd --skill --section {role}`");
        assert!(printed.contains(&command), "{printed}");
    }
    for core in ["\n## Shepherd\n", "\n## Lead\n", "\n## Groom\n"] {
        assert!(!printed.contains(core), "{printed}");
    }
}

#[test]
fn skill_section_prints_each_roles_core() {
    let home = tempfile::tempdir().unwrap();
    for (role, heading) in [
        ("shepherd", "## Shepherd\n"),
        ("lead", "## Lead\n"),
        ("groom", "## Groom\n"),
    ] {
        let printed = loopherd(home.path(), &["--skill", "--section", role]).stdout;
        let printed = String::from_utf8(printed).unwrap();
        assert!(printed.starts_with(heading), "{printed}");
        assert!(!printed.contains("\nname: loopherd\n"), "{printed}");
    }
}

#[test]
fn install_hook_writes_the_skill_to_skills_dir_and_remove_deletes_it() {
    let home = tempfile::tempdir().unwrap();
    let settings = home.path().join("settings.json");
    let skills = home.path().join("skills");
    let args = |extra: &[&'static str]| {
        let mut args = vec![
            "install-hook",
            "--settings",
            settings.to_str().unwrap(),
            "--skills-dir",
            skills.to_str().unwrap(),
        ];
        args.extend(extra);
        args
    };
    let installed = skills.join("loopherd/SKILL.md");

    loopherd(home.path(), &args(&[]));
    assert_eq!(fs::read(&installed).unwrap(), skill(home.path()));
    let installed_text = fs::read_to_string(&installed).unwrap();
    assert!(
        !installed_text.contains("\n## Shepherd\n"),
        "{installed_text}"
    );
    let again = loopherd(home.path(), &args(&[]));
    assert_eq!(fs::read(&installed).unwrap(), skill(home.path()));
    assert!(
        String::from_utf8_lossy(&again.stdout)
            .contains(&format!("{} already up to date", installed.display())),
        "{again:?}"
    );

    loopherd(home.path(), &args(&["--remove"]));
    assert!(!installed.exists());
    assert!(!home.path().join(".claude").exists());
    assert!(!home.path().join(".agents").exists());
}

fn loopherd_in(home: &Path, claude_config_dir: Option<&Path>, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_loopherd"));
    command.args(args).env("HOME", home);
    match claude_config_dir {
        Some(dir) => command.env("CLAUDE_CONFIG_DIR", dir),
        None => command.env_remove("CLAUDE_CONFIG_DIR"),
    };
    let out = command.output().unwrap();
    assert!(out.status.success(), "{out:?}");
    out
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn hooks_installed(settings: &Path) -> bool {
    fs::read_to_string(settings).is_ok_and(|s| s.contains("loopherd") && s.contains("\"Stop\""))
}

#[test]
fn install_hook_writes_the_skill_to_agents_and_links_claudes_skills_dir_to_it() {
    let home = tempfile::tempdir().unwrap();
    let real = home.path().join(".agents/skills/loopherd");
    let link = home.path().join(".claude/skills/loopherd");

    loopherd(home.path(), &["install-hook"]);
    assert_eq!(fs::read(real.join("SKILL.md")).unwrap(), skill(home.path()));
    assert_eq!(
        fs::read_link(&link).unwrap(),
        Path::new("../../.agents/skills/loopherd")
    );
    assert_eq!(fs::read(link.join("SKILL.md")).unwrap(), skill(home.path()));

    let again = stdout(&loopherd(home.path(), &["install-hook"]));
    assert!(!again.contains("installed"), "{again}");
    assert!(!again.contains("linked"), "{again}");
    assert_eq!(
        fs::read_link(&link).unwrap(),
        Path::new("../../.agents/skills/loopherd")
    );

    loopherd(home.path(), &["install-hook", "--remove"]);
    assert!(fs::symlink_metadata(&link).is_err());
    assert!(!real.exists());
    assert!(home.path().join(".agents/skills").exists());
}

#[test]
fn the_link_sits_in_claude_config_dirs_skills_dir() {
    let home = tempfile::tempdir().unwrap();
    let claude = home.path().join("cfg/claude");
    loopherd_in(home.path(), Some(&claude), &["install-hook"]);
    let link = claude.join("skills/loopherd");
    assert_eq!(
        fs::read_link(&link).unwrap(),
        Path::new("../../../.agents/skills/loopherd")
    );
    assert_eq!(fs::read(link.join("SKILL.md")).unwrap(), skill(home.path()));
    assert!(!home.path().join(".claude").exists());
}

#[test]
fn the_link_resolves_when_claudes_dir_is_a_symlink() {
    let home = tempfile::tempdir().unwrap();
    let dotfiles = home.path().join("dotfiles/claude");
    fs::create_dir_all(&dotfiles).unwrap();
    std::os::unix::fs::symlink(&dotfiles, home.path().join(".claude")).unwrap();

    loopherd(home.path(), &["install-hook"]);
    let link = home.path().join(".claude/skills/loopherd");
    assert_eq!(fs::read(link.join("SKILL.md")).unwrap(), skill(home.path()));

    let again = stdout(&loopherd(home.path(), &["install-hook"]));
    assert!(!again.contains("left"), "{again}");
    assert_eq!(fs::read(link.join("SKILL.md")).unwrap(), skill(home.path()));

    loopherd(home.path(), &["install-hook", "--remove"]);
    assert!(fs::symlink_metadata(&link).is_err());
}

#[test]
fn the_link_resolves_when_claude_config_dir_is_a_symlink() {
    let home = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let claude = home.path().join("cfg");
    std::os::unix::fs::symlink(elsewhere.path(), &claude).unwrap();

    loopherd_in(home.path(), Some(&claude), &["install-hook"]);

    let link = claude.join("skills/loopherd");
    assert_eq!(fs::read(link.join("SKILL.md")).unwrap(), skill(home.path()));
}

#[test]
fn an_old_real_copy_of_the_skill_is_replaced_by_the_link() {
    let home = tempfile::tempdir().unwrap();
    let link = home.path().join(".claude/skills/loopherd");
    fs::create_dir_all(&link).unwrap();
    fs::write(
        link.join("SKILL.md"),
        "---\nname: loopherd\ndescription: old\n---\nold\n",
    )
    .unwrap();

    loopherd(home.path(), &["install-hook"]);

    assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
    assert_eq!(fs::read(link.join("SKILL.md")).unwrap(), skill(home.path()));
}

#[test]
fn a_directory_holding_other_files_is_left_alone_and_said_so() {
    let home = tempfile::tempdir().unwrap();
    let link = home.path().join(".claude/skills/loopherd");
    fs::create_dir_all(&link).unwrap();
    fs::write(link.join("SKILL.md"), "---\nname: loopherd\n---\n").unwrap();
    fs::write(link.join("notes.md"), "mine").unwrap();

    let out = stdout(&loopherd(home.path(), &["install-hook"]));

    assert!(!fs::symlink_metadata(&link).unwrap().is_symlink());
    assert_eq!(fs::read_to_string(link.join("notes.md")).unwrap(), "mine");
    assert!(
        out.contains(&format!("left {} alone", link.display())),
        "{out}"
    );
    assert!(out.contains("then rerun `loopherd install-hook`"), "{out}");
    assert!(hooks_installed(&home.path().join(".claude/settings.json")));
    assert!(
        home.path()
            .join(".agents/skills/loopherd/SKILL.md")
            .exists()
    );

    loopherd(home.path(), &["install-hook", "--remove"]);
    assert_eq!(fs::read_to_string(link.join("notes.md")).unwrap(), "mine");
    assert!(link.join("SKILL.md").exists());
}

#[test]
fn a_symlink_pointing_elsewhere_is_left_alone_by_install_and_remove() {
    let home = tempfile::tempdir().unwrap();
    let mine = home.path().join("dotfiles/loopherd");
    fs::create_dir_all(&mine).unwrap();
    let skills = home.path().join(".claude/skills");
    fs::create_dir_all(&skills).unwrap();
    let link = skills.join("loopherd");
    std::os::unix::fs::symlink(&mine, &link).unwrap();

    let out = stdout(&loopherd(home.path(), &["install-hook"]));
    assert_eq!(fs::read_link(&link).unwrap(), mine);
    assert!(
        out.contains(&format!("left {} alone", link.display())),
        "{out}"
    );
    assert!(out.contains(&mine.display().to_string()), "{out}");
    assert!(hooks_installed(&home.path().join(".claude/settings.json")));

    loopherd(home.path(), &["install-hook", "--remove"]);
    assert_eq!(fs::read_link(&link).unwrap(), mine);
    assert!(mine.exists());
}

#[test]
fn settings_keeps_the_real_dir_and_link_in_the_settings_files_dir_and_leaves_home_alone() {
    let home = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let settings = elsewhere.path().join("claude/settings.json");
    let settings = settings.to_str().unwrap();

    loopherd(home.path(), &["install-hook", "--settings", settings]);

    let real = elsewhere.path().join("claude/.agents/skills/loopherd");
    let link = elsewhere.path().join("claude/skills/loopherd");
    assert_eq!(fs::read(real.join("SKILL.md")).unwrap(), skill(home.path()));
    assert_eq!(
        fs::read_link(&link).unwrap(),
        Path::new("../.agents/skills/loopherd")
    );
    assert!(!elsewhere.path().join(".agents").exists());

    loopherd(
        home.path(),
        &["install-hook", "--settings", settings, "--remove"],
    );
    assert!(fs::symlink_metadata(&link).is_err());
    assert!(!real.exists());
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
}

#[test]
fn settings_naming_the_default_settings_file_use_the_home_layout() {
    let home = tempfile::tempdir().unwrap();
    let settings = home.path().join(".claude/settings.json");
    let link = home.path().join(".claude/skills/loopherd");

    loopherd(
        home.path(),
        &["install-hook", "--settings", settings.to_str().unwrap()],
    );

    assert_eq!(
        fs::read_link(&link).unwrap(),
        Path::new("../../.agents/skills/loopherd")
    );
    assert!(!home.path().join(".claude/.agents").exists());
    let again = stdout(&loopherd(home.path(), &["install-hook"]));
    assert!(!again.contains("left"), "{again}");
}

#[test]
fn without_home_install_hook_installs_the_hooks_and_leaves_the_skill_out() {
    let dir = tempfile::tempdir().unwrap();
    let claude = dir.path().join("claude");
    let out = Command::new(env!("CARGO_BIN_EXE_loopherd"))
        .arg("install-hook")
        .env_clear()
        .env("CLAUDE_CONFIG_DIR", &claude)
        .output()
        .unwrap();

    assert!(out.status.success(), "{out:?}");
    assert!(stdout(&out).contains("HOME is not set, so the skill was left out"));
    assert!(hooks_installed(&claude.join("settings.json")));
    assert!(!claude.join("skills").exists());
}

#[test]
fn a_dangling_link_of_ours_is_relinked_by_install_and_removed_by_remove() {
    let home = tempfile::tempdir().unwrap();
    let real = home.path().join(".agents/skills/loopherd");
    let link = home.path().join(".claude/skills/loopherd");
    loopherd(home.path(), &["install-hook"]);
    fs::remove_dir_all(&real).unwrap();

    let out = stdout(&loopherd(home.path(), &["install-hook"]));
    assert!(!out.contains("left"), "{out}");
    assert_eq!(fs::read(link.join("SKILL.md")).unwrap(), skill(home.path()));

    fs::remove_dir_all(&real).unwrap();
    loopherd(home.path(), &["install-hook", "--remove"]);
    assert!(fs::symlink_metadata(&link).is_err());
}

#[test]
fn the_skills_lock_file_is_left_untouched() {
    let home = tempfile::tempdir().unwrap();
    let lock = home.path().join(".agents/.skill-lock.json");
    fs::create_dir_all(lock.parent().unwrap()).unwrap();
    fs::write(&lock, "{\"skills\":{}}").unwrap();
    loopherd(home.path(), &["install-hook"]);
    loopherd(home.path(), &["install-hook", "--remove"]);
    assert_eq!(fs::read_to_string(&lock).unwrap(), "{\"skills\":{}}");
}

#[test]
fn skill_refuses_a_subcommand_beside_it() {
    let home = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_loopherd"))
        .args(["--skill", "status"])
        .env("HOME", home.path())
        .output()
        .unwrap();
    assert!(!out.status.success(), "{out:?}");
    assert!(out.stdout.is_empty(), "{out:?}");
}

#[test]
fn the_skill_asks_for_a_reviewer_by_role() {
    let home = tempfile::tempdir().unwrap();
    let printed = served_skill(home.path());
    let flat = printed.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        flat.contains(
            "the `reviewer` agent type, else `loopherd-reviewer`, else a general-purpose subagent"
        ),
        "{flat}"
    );
}

#[test]
fn the_skill_tells_the_shepherd_to_edit_herd_files_with_herd_set() {
    let home = tempfile::tempdir().unwrap();
    let printed = served_skill(home.path());
    let flat = printed.split_whitespace().collect::<Vec<_>>().join(" ");
    for usage in [
        "`loopherd herd get <herd> <key>`",
        "`loopherd herd set <herd> <key> <value>`",
        "`loopherd herd unset <herd> <key>`",
        "`loopherd herd remove <herd>`",
        "`loopherd herd rename <old> <new>`",
        "The hook always denies `loopherd herd set`, `unset`, `remove` and `rename` in your pane",
        "`[lead_defaults]` in `$LOOPHERD_CONFIG_DIR/config.toml`",
        "`loopherd lead-defaults --set`, `loopherd config set` and `unset`, `loopherd setup`, and `scripts/install --lead-defaults`, `--context` or `--revive-on-startup`",
    ] {
        assert!(flat.contains(usage), "{usage}");
    }
}

/// The shepherd's core and the topics it sends the shepherd to, flattened.
fn shepherd_guide(printed: &str) -> String {
    let core = flat_section(printed, "\n## Shepherd\n", "\n## Lead\n");
    let topics = flat_section(printed, "# A task's life\n", "\n# A lead's reviews\n");
    format!("{core} {topics}")
}

/// The lead's core and the topics written to the lead, flattened.
fn lead_guide(printed: &str) -> String {
    let core = flat_section(printed, "\n## Lead\n", "\n## Groom\n");
    let handoffs = flat_section(printed, "# Handoffs\n", "\n# Notifying the human\n");
    let guard = flat_section(printed, "# The merge guard\n", "\n# Commands\n");
    let topics = flat_section(printed, "# A lead's reviews\n", "\0");
    format!("{core} {handoffs} {guard} {topics}")
}

fn flat_section(printed: &str, start: &str, end: &str) -> String {
    let (_, rest) = printed.split_once(start).expect("section start");
    let body = rest.split_once(end).map_or(rest, |(body, _)| body);
    body.split_whitespace().collect::<Vec<_>>().join(" ")
}

const SEND_BACK_ONLY_BLOCKING: [&str; 12] = [
    "A finding is blocking when it's inside the task's acceptance criteria, or a correctness or safety bug the PR introduces",
    "Every other finding, whatever its severity, is handled as a minor",
    "Only blocking findings fail a round, and only they go back to the member while it fails",
    "in a PR comment holding those",
    "the follow-up minors in a question to the human",
    "Its `<b> blocking` counts only those",
    "checks the previous round's forwarded blocking findings",
    "never hold the merge",
    "one follow-up task per PR",
    "when the member has a next PR in the same card's stack, into that PR's scope",
    "is each previous forwarded blocking finding fixed, or its pushback accepted on ground (a) or (b), and does the fix diff introduce a new correctness or safety bug?",
    "never fails the round",
];

const MEMBER_PUSHBACK: [&str; 12] = [
    "any `pushback-<round - 1>.md`, and `review-<round - 1>-blocking.md`, which holds the ids",
    "A finding sent back with its ruling keeps its original id",
    "number each blocking finding you forward `<round>.<k>` (`1.1`, `1.2`, …)",
    "the `loopherd tell` says, in these words: \"Fix each finding in the blocking comment, or reply on the PR `won't fix <id>: <reason>`; a reason counts only if (a) the finding is wrong: the code doesn't fail as its scenario says, or (b) it isn't blocking: it's neither inside the acceptance criteria nor a correctness or safety bug the PR introduces. Cost is never a ground. Post one such line per finding you push back on, all in one PR comment, before your next `done`, and say in that `done` how many you fixed and how many you pushed back on.\"",
    "Save the member's comment as `<scratch>/pr<n>/pushback-<round>.md`",
    "A `done` with an unchanged head still starts a round",
    "a `## Pushback` section ruling each pushback `accepted` or `rejected`, with a reason",
    "Accepted on (a), the finding is dropped; accepted on (b), it becomes a minor in that round's file, gathered as above",
    "Rejected, it stays blocking and goes back with the ruling; a second `won't fix` on the same id counts as unfixed",
    "Every answered round counts toward `review_rounds`, a pushback-only one included",
    "each rejected pushback's reason and ruling beside its finding",
    "a `## Pushback` section",
];

#[test]
fn review_rounds_let_a_member_push_back_with_wont_fix_and_the_next_round_rules() {
    let home = tempfile::tempdir().unwrap();
    let printed = served_skill(home.path());
    let verify = flat_section(&printed, "4. **Verify** a finished", "5. **After merge**");
    let brief = flat_section(&printed, "\n## Verify\n", "\n## Review rounds\n");
    let rounds = flat_section(&printed, "\n## Review rounds\n", "\n## Attended members\n");
    for (section, text) in [("Verify", &verify), ("Review rounds", &rounds)] {
        for rule in MEMBER_PUSHBACK {
            assert!(text.contains(rule), "{section} misses {rule:?}");
        }
        assert!(
            !text.contains("under the bar above"),
            "{section} points the member at a bar it can't see"
        );
    }
    assert!(
        brief.contains(
            "numbered `<round>.<k>`, offering `won't fix <id>: <reason>` as Review rounds says"
        ),
        "{brief}"
    );
}

const PASS_WHEN_NOTHING_BLOCKS: [&str; 2] = [
    "`pass <head sha>: <m> minor, <k> nit` when nothing is blocking",
    "the file only to forward findings, to triage before a round passes, to gather minors and nits, or to write a merge question",
];

const GATHER_MINORS_ONCE: [&str; 7] = [
    "Gather minors and nits once, at the first of: the PR passes, you write its merge question, the human answers its round-limit question with merge as-is, or it merges",
    "when the human merges while a review is still running, wait for that post-merge verification to finish, so its minors are gathered too",
    "Gather from every round's review file, not only the last one, into one follow-up and one nit comment",
    "First check for everything an earlier gathering can leave: a follow-up citing PR <n>, a question to the human listing its follow-up minors, a comment on the card (on PR <n> where the tracker has no comments) routing its minors into the member's next PR, and a nit comment on PR <n>; file only what's missing, since a restart before the handoff leaves no record of a gathering",
    "Later rounds don't repeat earlier rounds' minors and nits, so a failed round's live only in its file",
    "records each PR whose minors and nits are gathered",
    "doesn't refile them",
];

const NITS_COMMENT_ONCE: &str = "comment marked non-blocking";

#[test]
fn verify_sends_back_only_blocking_findings_narrows_later_rounds_and_caps_rounds() {
    let home = tempfile::tempdir().unwrap();
    let printed = served_skill(home.path());
    let verify = flat_section(&printed, "4. **Verify** a finished", "5. **After merge**");
    for rule in SEND_BACK_ONLY_BLOCKING
        .into_iter()
        .chain(GATHER_MINORS_ONCE)
        .chain([
            "Nits go on the PR as a comment marked non-blocking and are not tasks",
            "the diff since that round's head, not the whole PR",
            "After round 3, start no other round",
            "merge as-is, narrow the scope, or change approach",
            "the open forwarded blocking findings and the last round's confirmed new ones",
        ])
    {
        assert!(verify.contains(rule), "Verify misses {rule:?}");
    }
    assert!(!verify.contains("fits within the task's scope"), "{verify}");
    let brief = flat_section(&printed, "\n## Verify\n", "\n## Review rounds\n");
    for (section, text) in [("Verify", &verify), ("Task life", &brief)] {
        for rule in PASS_WHEN_NOTHING_BLOCKS {
            assert!(text.contains(rule), "{section} misses {rule:?}");
        }
        assert!(
            !text.contains("forward findings as a PR"),
            "{section}: {text}"
        );
        assert!(
            !text.contains("forward a member's findings"),
            "{section}: {text}"
        );
        assert_eq!(
            text.matches(NITS_COMMENT_ONCE).count(),
            1,
            "{section}: {text}"
        );
    }
    for rule in GATHER_MINORS_ONCE[..2].iter().chain(&[
        "Gather from every round's review file, not only the last one, into one follow-up and one PR comment marked non-blocking for the nits",
        GATHER_MINORS_ONCE[3],
        "one follow-up task per PR, or the member's next PR in the same card's stack",
        "with `new_tasks` off, a question to the human",
        "Later rounds don't repeat earlier rounds' minors and nits",
    ]) {
        assert!(brief.contains(rule), "Task life misses {rule:?}");
    }
    assert!(
        brief.contains("forward only a failing round's blocking findings"),
        "{brief}"
    );
    let lead = flat_section(&printed, "\n## Lead\n", "\n## ");
    let rounds = flat_section(&printed, "\n## Review rounds\n", "\n## Attended members\n");
    for rule in SEND_BACK_ONLY_BLOCKING.into_iter().chain(GATHER_MINORS_ONCE).chain([
        "one nit comment marked non-blocking; the follow-up is routed as above, and nits are not tasks",
        "After your herd's review-round limit (in your prompt; 3 when unset) start no other round",
        "`loopherd report --kind question`",
    ]) {
        assert!(rounds.contains(rule), "Review rounds misses {rule:?}");
    }
    assert_eq!(rounds.matches(NITS_COMMENT_ONCE).count(), 1, "{rounds}");
    assert!(
        lead.contains(
            "naming each PR's current review file and whether its minors and nits are gathered"
        ),
        "{lead}"
    );
    let handoffs = flat_section(&printed, "# Handoffs\n", "\n## Your own handoff\n");
    assert!(!handoffs.contains("no `--self` behind it"), "{handoffs}");
    assert!(
        handoffs.contains(
            "naming each PR's current review file and whether its minors and nits are gathered"
        ),
        "{handoffs}"
    );
    let own_handoff = flat_section(&printed, "\n## Your own handoff\n", "\n# ");
    assert!(
        own_handoff.contains("whether each PR's minors and nits are gathered"),
        "{own_handoff}"
    );
    assert!(!lead.contains("other in-scope findings go back"), "{lead}");
    assert!(!lead.contains("out-of-scope ones become tasks"), "{lead}");
    assert!(!lead.contains("After round 3"), "{lead}");
    let flat = printed.split_whitespace().collect::<Vec<_>>().join(" ");
    for gone in [
        "out-of-scope gaps",
        "<n> nit",
        "file the minors as the follow-up task",
        "as for any minor",
        "later rounds answer only about blockers",
        "post the nits as a non-blocking comment",
        "route the minors",
        "Post nits in a separate PR comment",
        "not only the passing one",
        "or at merge if neither came first",
        "First check for a follow-up citing PR <n> and a nit comment on it",
        "merge or round-limit question",
        "a question to the human naming it",
        "its minors in the member's next PR's scope",
    ] {
        assert!(!flat.contains(gone), "skill still says {gone:?}");
    }
}

const TRIAGE_BEFORE_LEAVING_THE_FILE: [&str; 11] = [
    "sort it into blocking, follow-up, nit or drop against the bar above, before forwarding a failing round's blocking findings, before deciding a round passes, and at the gathering for any minors and nits not yet triaged",
    "A drop is a finding that is wrong, a duplicate, already fixed on the head, or already covered by an open card",
    "Every re-sort and every drop carries a one-line reason",
    "In rounds after the first, a raise must be an unfixed earlier finding the reviewer labelled blocking, whether you forwarded, downgraded or dropped it, or a new correctness or safety bug in the fix diff",
    "A round whose blocking findings are all downgraded or dropped passes",
    "There is no fix-now bucket",
    "The blocking comment lists what goes back, then each downgraded or dropped finding with its reason, unnumbered",
    "The one gathered nit comment lists each minor's follow-up key, or the PR it went into, each nit and each drop with its reason; there is no separate triage comment",
    "The human reverses a triage call by telling the shepherd",
    "A finding ruled in a review file's `## Pushback` is never re-sorted or dropped on any ground: a rejected one is forwarded as blocking with its ruling, and one accepted on (b) stays a minor through the gathering and is never raised back as an unfixed earlier blocker",
    "Only the human reverses a ruling, by telling the shepherd",
];

#[test]
fn triage_sorts_each_finding_before_it_leaves_the_review_file_in_verify_and_review_rounds() {
    let home = tempfile::tempdir().unwrap();
    let printed = served_skill(home.path());
    let verify = flat_section(&printed, "4. **Verify** a finished", "5. **After merge**");
    let rounds = flat_section(&printed, "\n## Review rounds\n", "\n## Attended members\n");
    for (section, text) in [("Verify", &verify), ("Review rounds", &rounds)] {
        for rule in TRIAGE_BEFORE_LEAVING_THE_FILE {
            assert!(text.contains(rule), "{section} misses {rule:?}");
        }
    }
}

const TRIAGE_CARRIES_INTO_LATER_ROUNDS: [&str; 8] = [
    "is each previous forwarded blocking finding fixed, or its pushback accepted on ground (a) or (b)",
    "A previous blocking finding is one forwarded with a `<round>.<k>` id, not one the review file labels blocking: the reviewer skips each finding you downgraded or dropped",
    "Raising one back is a re-sort whose reason says why the downgrade or drop was wrong",
    "the open forwarded blocking findings and the last round's confirmed new ones",
    "The merge question reuses that triage: it lists only the follow-ups, nits and drops the gathering sorted, never a review file's own labels",
    "Triage a passing round's minors and nits, and every earlier round's downgraded or dropped findings, before deciding it passes: a finding raised to blocking fails the round, so forward it numbered as a failing round's and start the next round, or past the round limit ask the round-limit question; gather only once nothing is raised",
    "That raise never applies to a finding a `## Pushback` ruling froze",
    "Raising one back is a re-sort whose reason says why the downgrade or drop was wrong, and never applies to a finding a `## Pushback` ruling froze",
];

const UNNUMBERED: &str = "in a PR comment holding those, then each downgraded or dropped finding with its reason, unnumbered";

#[test]
fn later_rounds_the_round_limit_and_merge_questions_follow_the_triage() {
    let home = tempfile::tempdir().unwrap();
    let printed = served_skill(home.path());
    let verify = flat_section(&printed, "4. **Verify** a finished", "5. **After merge**");
    let brief = flat_section(&printed, "\n## Verify\n", "\n## Review rounds\n");
    let rounds = flat_section(&printed, "\n## Review rounds\n", "\n## Attended members\n");
    for (section, text) in [("Verify", &verify), ("Review rounds", &rounds)] {
        for rule in TRIAGE_CARRIES_INTO_LATER_ROUNDS {
            assert!(text.contains(rule), "{section} misses {rule:?}");
        }
        for gone in [
            "is each previous blocking finding fixed",
            "a raise must be an unfixed earlier blocker",
        ] {
            assert!(!text.contains(gone), "{section} still says {gone:?}");
        }
    }
    for (section, text) in [
        ("Verify", &verify),
        ("Lead Verify", &brief),
        ("Review rounds", &rounds),
    ] {
        assert!(text.contains(UNNUMBERED), "{section} misses {UNNUMBERED:?}");
    }
}

fn assert_gathers_before_deleting(section: &str, text: &str, gather: &str, delete: &str) {
    let gathered = text
        .find(gather)
        .unwrap_or_else(|| panic!("{section} misses {gather:?}: {text}"));
    let deleted = text
        .find(delete)
        .unwrap_or_else(|| panic!("{section} misses {delete:?}: {text}"));
    assert!(
        gathered < deleted,
        "{section} deletes before gathering: {text}"
    );
}

#[test]
fn cleanup_gathers_a_merged_prs_minors_and_nits_before_deleting_its_scratch_dir() {
    let home = tempfile::tempdir().unwrap();
    let printed = served_skill(home.path());
    let gather = "gather the PR's minors and nits if not yet gathered";
    let shepherd = flat_section(&printed, "5. **After merge** (confirm", "6. **Triage**");
    assert_gathers_before_deleting(
        "Shepherd after merge",
        &shepherd,
        gather,
        "delete that directory",
    );
    assert_gathers_before_deleting(
        "Shepherd after merge",
        &shepherd,
        "any post-merge verification are done",
        gather,
    );
    assert!(
        shepherd.contains("Same for a PR closed unmerged, except that it gathers nothing"),
        "{shepherd}"
    );
    let brief = flat_section(&printed, "**Task life:**", "6. **Handoff:**");
    let lead = flat_section(&brief, "5. **After merge**", "\u{0}");
    assert_gathers_before_deleting("Lead after merge", &lead, gather, "delete that directory");
    assert!(
        lead.contains(&format!(
            "{gather}, once any post-merge verification finishes"
        )),
        "{lead}"
    );
    let handoffs = flat_section(&printed, "# Handoffs\n", "\n## Your own handoff\n");
    assert_gathers_before_deleting(
        "Handoffs",
        &handoffs,
        "first gather a merged PR's minors and nits if not yet gathered, once any post-merge verification finishes",
        "remove its worktrees and the directory",
    );
}

#[test]
fn neither_round_limit_question_gathers() {
    let home = tempfile::tempdir().unwrap();
    let printed = served_skill(home.path());
    let verify = flat_section(&printed, "4. **Verify** a finished", "5. **After merge**");
    let rounds = flat_section(&printed, "\n## Review rounds\n", "\n## Attended members\n");
    for (section, text, limit) in [
        ("Shepherd", &verify, "After round 3, start no other round"),
        (
            "Lead Review rounds",
            &rounds,
            "After your herd's review-round limit",
        ),
    ] {
        let (_, bullet) = text
            .split_once(limit)
            .unwrap_or_else(|| panic!("{section} misses {limit:?}"));
        assert!(
            !bullet.to_lowercase().contains("gather"),
            "{section}'s round-limit question gathers: {bullet}"
        );
    }
}

const CLOSED_PR_CLOSES_ITS_FOLLOW_UP: &str = "a follow-up already gathered for it is closed with it: close its follow-up task, withdraw its follow-up question to the human, or `loopherd tell` the member to drop its minors from the next PR's scope";

#[test]
fn a_pr_closed_unmerged_closes_the_follow_up_gathered_for_it() {
    let home = tempfile::tempdir().unwrap();
    let printed = served_skill(home.path());
    let shepherd = flat_section(&printed, "5. **After merge** (confirm", "6. **Triage**");
    assert!(
        shepherd.contains(&format!(
            "Same for a PR closed unmerged, except that it gathers nothing, and {CLOSED_PR_CLOSES_ITS_FOLLOW_UP}"
        )),
        "{shepherd}"
    );
    let brief = flat_section(&printed, "\n## Verify\n", "\n## Review rounds\n");
    assert!(
        brief.contains(&format!(
            "Keep the files until the PR merges or closes. A PR closed unmerged gathers nothing, and {CLOSED_PR_CLOSES_ITS_FOLLOW_UP}"
        )),
        "{brief}"
    );
}

#[test]
fn the_lead_cores_after_merge_points_to_the_closed_pr_rule() {
    let home = tempfile::tempdir().unwrap();
    let printed = served_skill(home.path());
    let brief = flat_section(&printed, "**Task life:**", "6. **Handoff:**");
    let lead = flat_section(&brief, "5. **After merge**", "\u{0}");
    assert!(
        lead.contains("For a PR closed unmerged, follow Verify in `loopherd docs lead-review`"),
        "{lead}"
    );
}

#[test]
fn the_lead_section_says_what_a_post_merge_verification_is() {
    let home = tempfile::tempdir().unwrap();
    let printed = served_skill(home.path());
    let shepherd = flat_section(&printed, "5. **After merge** (confirm", "6. **Triage**");
    assert!(
        shepherd.contains("If the human merged before verification finished, point the verifier at the merge commit in a detached worktree under the PR's directory, since reaping removes the member's"),
        "{shepherd}"
    );
    let brief = flat_section(&printed, "**Task life:**", "6. **Handoff:**");
    let lead = flat_section(&brief, "5. **After merge**", "\u{0}");
    assert_gathers_before_deleting(
        "Lead after merge",
        &lead,
        "If it merged mid-review, the post-merge verification reruns the verifier on the merge commit in a detached worktree under the PR's directory, since feed reaps the member's",
        "gather the PR's minors and nits if not yet gathered",
    );
}

const NEXT_PR_ROUTING_COMMENT: &str = "when the member has a next PR in the same card's stack, into that PR's scope, recorded in a comment on the card naming PR <n> (on PR <n> itself where the tracker has no comments)";

#[test]
fn minors_routed_into_the_next_pr_leave_a_comment_the_check_finds() {
    let home = tempfile::tempdir().unwrap();
    let printed = served_skill(home.path());
    let verify = flat_section(&printed, "4. **Verify** a finished", "5. **After merge**");
    let rounds = flat_section(&printed, "\n## Review rounds\n", "\n## Attended members\n");
    for (section, text) in [("Verify", &verify), ("Review rounds", &rounds)] {
        assert!(
            text.contains(NEXT_PR_ROUTING_COMMENT),
            "{section} misses {NEXT_PR_ROUTING_COMMENT:?}"
        );
    }
}

#[test]
fn a_handoff_lists_a_still_running_post_merge_verification_under_state() {
    let home = tempfile::tempdir().unwrap();
    let printed = served_skill(home.path());
    let handoffs = flat_section(&printed, "# Handoffs\n", "\n## Your own handoff\n");
    assert!(
        handoffs.contains(
            "If a post-merge verification is still running, still stop (TaskStop) its verifier and every background shell or Monitor for that PR, but skip the gathering and the removal, and list the directory under State as needing that verification rerun"
        ),
        "{handoffs}"
    );
    assert!(!handoffs.contains("skip that PR's cleanup"), "{handoffs}");
}

#[test]
fn d366_closes_a_closed_prs_follow_up_and_records_next_pr_routing_on_the_card() {
    let decisions = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/decisions");
    let d366 = fs::read_to_string(decisions.join("D366.md")).unwrap();
    let d366 = d366.split_whitespace().collect::<Vec<_>>().join(" ");
    for rule in [
        "Amends D184",
        "A PR closed unmerged closes its gathered follow-up",
        "Next-PR routing is recorded on the card",
        "## Why",
    ] {
        assert!(d366.contains(rule), "D366 misses {rule:?}");
    }
    let d184 = fs::read_to_string(decisions.join("D184.md")).unwrap();
    assert!(d184.contains("Amended by D245, D366."), "{d184}");
    let wayfinding =
        fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/wayfinding.md"))
            .unwrap();
    assert!(
        wayfinding.lines().any(|line| line.starts_with("| [D366]")),
        "no D366 row"
    );
}

#[test]
fn round_limit_gathering_waits_for_merge_as_is_in_d184() {
    let d184 =
        fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/decisions/D184.md"))
            .unwrap();
    let d184 = d184.split_whitespace().collect::<Vec<_>>().join(" ");
    for rule in [
        "the human answers its round-limit question with merge as-is",
        "once that post-merge verification finishes",
        "a question to the human listing its follow-up minors, its minors in the member's next PR's scope",
        "only a question listing the follow-up minors counts",
        "files only what's missing",
        "before deleting its scratch directory",
    ] {
        assert!(d184.contains(rule), "D184 misses {rule:?}");
    }
    assert!(
        d184.contains("The round-limit question itself gathers nothing"),
        "{d184}"
    );
    let wayfinding =
        fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/wayfinding.md"))
            .unwrap();
    let row = wayfinding
        .lines()
        .find(|line| line.starts_with("| [D184]"))
        .expect("D184 row");
    for rule in [
        "a merge-as-is answer to the round-limit question",
        "after any post-merge verification",
        "before cleanup deletes a merged PR's scratch dir",
        "(follow-up, question listing its follow-up minors, next PR's scope, nit comment) and file only what's missing",
    ] {
        assert!(row.contains(rule), "D184 row misses {rule:?}");
    }
}

#[test]
fn skill_section_prints_only_that_section() {
    let home = tempfile::tempdir().unwrap();
    let printed =
        String::from_utf8(loopherd(home.path(), &["--skill", "--section", "lead"]).stdout).unwrap();
    assert!(printed.starts_with("## Lead\n"), "{printed}");
    assert!(printed.contains("- **On each wake**"), "{printed}");
    assert!(!printed.contains("## Shepherd"), "{printed}");
    assert!(!printed.contains("name: loopherd"), "{printed}");
    assert!(!printed.contains("## Groom"), "{printed}");
    assert!(printed.ends_with("never commit in it.\n\n"), "{printed}");
}

#[test]
fn skill_section_runs_to_the_next_section() {
    let home = tempfile::tempdir().unwrap();
    let printed =
        String::from_utf8(loopherd(home.path(), &["--skill", "--section", "Shepherd"]).stdout)
            .unwrap();
    assert!(printed.starts_with("## Shepherd\n"), "{printed}");
    assert!(printed.contains("\n### Talking to members\n"), "{printed}");
    assert!(printed.contains("\n### Gotchas\n"), "{printed}");
    assert!(!printed.contains("\n## Lead\n"), "{printed}");
}

#[test]
fn skill_section_names_the_sections_when_it_knows_none_by_that_name() {
    let home = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_loopherd"))
        .args(["--skill", "--section", "nope"])
        .env("HOME", home.path())
        .output()
        .unwrap();
    assert!(!out.status.success(), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("no section `nope`"), "{err}");
    assert!(err.contains("shepherd") && err.contains("lead"), "{err}");
}

#[test]
fn section_needs_skill() {
    let home = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_loopherd"))
        .args(["--section", "lead"])
        .env("HOME", home.path())
        .output()
        .unwrap();
    assert!(!out.status.success(), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("--skill"), "{err}");
}

#[test]
fn the_shepherd_runs_doctor_at_session_start_and_relays_failures() {
    let home = tempfile::tempdir().unwrap();
    let printed = served_skill(home.path());
    let start = flat_section(&printed, "\n## Shepherd\n", "\n### Setting up a project\n");
    for rule in [
        "At the start of each session, run `loopherd doctor`",
        "relay each failure to the human with the fix it names",
    ] {
        assert!(start.contains(rule), "{start}");
    }
}

#[test]
fn only_the_humans_shepherd_claims_its_name_at_session_start() {
    let home = tempfile::tempdir().unwrap();
    let printed = served_skill(home.path());
    let start = flat_section(&printed, "\n## Shepherd\n", "\n### Setting up a project\n");
    let (_, naming) = start
        .split_once("The human's shepherd only, never a lead or member: ")
        .expect("the claim is guarded to the human's shepherd");
    for rule in [
        "run `loopherd shepherd claim` in your herdr pane",
        "a warning exits 0: tell the human what it says",
        "Exit 3: it can't tell which shepherd you are and lists the choices; ask the human \
         which, then run `loopherd shepherd claim --name <name>`",
        "Exit 4: a live shepherd holds the name, in the pane and over the herds it prints; \
         ask the human whether to make you `shepherd-<name>` over some of those herds, and \
         which, or close you",
        "run `loopherd shepherd claim --split <herd>... [--name <name>]` with the herds they \
         name",
        "Exit 5: another shepherd took the name while you started; stop and tell the human",
        "Exit 6: herdr can't be read, so a shepherd may already run; ask the human before \
         acting as one",
        "Any other exit is an error it prints; relay it to the human",
    ] {
        assert!(naming.contains(rule), "{rule}\n{naming}");
    }
    let flat = printed.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(!flat.contains("herdr agent rename"), "{flat}");
}

#[test]
fn only_a_forced_restart_is_the_humans_call() {
    let home = tempfile::tempdir().unwrap();
    let printed = served_skill(home.path());
    let handoffs = flat_section(&printed, "# Handoffs\n", "\n## Your own handoff\n");
    assert!(
        handoffs.contains(
            "Forcing is the human's call (a lead's PreToolUse hook denies it); \
             a plain restart is not, so run it as soon as the `finished` line arrives."
        ),
        "{handoffs}"
    );
    assert!(!handoffs.contains("It's the human's call"), "{handoffs}");
    let own = flat_section(&printed, "\n## Your own handoff\n", "\n# ");
    assert!(
        own.contains(
            "First restart any member whose `handoff` and `finished` lines you've already read \
             and that is yours to restart, so the herd doesn't wait on the next shepherd."
        ),
        "{own}"
    );
}

#[test]
fn a_lead_restarts_itself_after_its_handoff() {
    let home = tempfile::tempdir().unwrap();
    let printed = served_skill(home.path());
    let lead = flat_section(&printed, "\n## Lead\n", "\n### ");
    assert!(
        lead.contains(
            "Then report `--kind handoff`, stop every background shell and Monitor you started \
             (your watch among them), run `loopherd restart --self`, and end your turn"
        ),
        "{lead}"
    );
    assert!(!lead.contains("The shepherd restarts you"), "{lead}");
    let whole = flat_section(&printed, "\n## Lead\n", "\n## NO SUCH SECTION\n");
    assert!(
        whole.contains("your Stop hook asks you for a handoff like any member's: do step 6"),
        "{whole}"
    );
    assert!(!whole.contains("The shepherd restarts you"), "{whole}");
    let handoffs = flat_section(&printed, "# Handoffs\n", "\n## Your own handoff\n");
    assert!(
        handoffs.contains("**A lead restarts itself.**"),
        "{handoffs}"
    );
}

#[test]
fn the_shepherd_tells_the_human_to_clear_and_send_any_message_with_the_paste_line_as_fallback() {
    let home = tempfile::tempdir().unwrap();
    let printed = served_skill(home.path());
    let own = flat_section(&printed, "\n## Your own handoff\n", "\n# ");
    let clear = own.find("Run `/clear`, then send any message (e.g. `go`)");
    let paste = own.find("`continue as the loopherd shepherd from ");
    assert!(clear.is_some() && clear < paste, "{own}");
    assert!(
        own.contains("given that resume (naming the `prev.md` path) or the pasted line"),
        "{own}"
    );
}

#[test]
fn unless_self_restart_is_set_off_the_shepherd_arms_its_own_restart_and_warns_the_human() {
    let home = tempfile::tempdir().unwrap();
    let printed = served_skill(home.path());
    let own = flat_section(&printed, "\n## Your own handoff\n", "\n# ");
    for part in [
        "Self-restart is on unless `config.toml` sets `[shepherd] self_restart = false`",
        "your Stop hook arms the restart when this turn ends, with no command from you",
        "you restart yourself in this pane once this turn ends, after the minutes `[shepherd] self_restart_quiet` sets (1 to 25, default 5), and any prompt here stops that",
        "A sleep or other pause of over 30 seconds in the waiter's checks restarts those minutes, so a long window may run past the 30-minute give-up",
        "When it refuses, its reason shows on your pane's label",
        "`self_restart` notification",
        "ask whether to re-arm",
    ] {
        assert!(own.contains(part), "{part}: {own}");
    }
}

#[test]
fn with_follow_ups_ready_on_a_lead_files_a_qualifying_follow_up_ready_and_blocked() {
    let home = tempfile::tempdir().unwrap();
    let printed = served_skill(home.path());
    let lead = flat_section(&printed, "\n## Lead\n", "\n## ");
    for rule in [
        "Your prompt lists seven",
        "| `follow_ups_ready` | file a qualifying review follow-up ready to claim once its parent card is Done (D116); needs `new_tasks` on |",
    ] {
        assert!(lead.contains(rule), "Lead misses {rule:?}");
    }
    let rounds = flat_section(&printed, "\n## Review rounds\n", "\n## Attended members\n");
    for rule in [
        "With `new_tasks` and `follow_ups_ready` on, file a qualifying follow-up with `--label ready-for-agent --label blocked` and the line `blocked-by: <parent key>` in its description, in your tracker's key form",
        "File it before the parent merges, so the after-merge unblock frees it; if the parent is already Done, unblock in the tracker right after filing",
        "Comment `filed ready: follow-up of PR <n>` on it",
        "`loopherd report --kind note` naming it",
        "It qualifies only if it holds findings from the parent PR's review files, under the parent card's scope",
        "Its criteria may offer the worker alternatives (\"fix X, or D<n> records why not\")",
        "It doesn't qualify if any criterion needs the human's decision, changes a decision's direction, or carries a finding the reviewer called out of scope or design",
        "File any other follow-up as with `follow_ups_ready` off",
    ] {
        assert!(rounds.contains(rule), "Review rounds misses {rule:?}");
    }
    let shepherd = shepherd_guide(&printed);
    assert!(
        shepherd.contains(
            "a lead's note naming a follow-up it filed ready: tell the human, who may veto it"
        ),
        "{shepherd}"
    );
    let low = flat_section(&lead, "**Running low.**", "- **Out of work.**");
    assert!(!low.contains("whatever your switches"), "{low}");
    assert!(
        low.contains(
            "Never mark a task ready yourself; the shepherd does it once the human approves. \
             The one exception is a qualifying review follow-up with `new_tasks` and \
             `follow_ups_ready` on (see Review rounds)"
        ),
        "{low}"
    );
}

fn skill_section(home: &Path, name: &str) -> String {
    let out = loopherd(home, &["--skill", "--section", name]);
    String::from_utf8(out.stdout)
        .unwrap()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[test]
fn the_groom_section_gives_the_groomers_rights_limits_and_report() {
    let home = tempfile::tempdir().unwrap();
    let groom = skill_section(home.path(), "groom");
    for rule in [
        "You may edit a card's text, comment on it, mark a duplicate by a comment naming the card it duplicates, and check whether a card is stale against the code",
        "Never add `ready-for-agent`, archive a card, move a card between lists, or add or remove `need-human` or `blocked`",
        "For a `need-human` card, change nothing: restate its open question in your report",
        "On each `wayfinding:grilling` card without `need-human`, post a draft grill prompt as a comment",
        "Edit text only with the command your prompt names for it; with none, comment the edit instead",
        "ready, needs a decision (naming it), needs spec (saying what's missing), or stale (saying why)",
        "The edits you made",
        "A numbered batch of proposed actions, one per line, each with the exact command that applies it",
        "in your tracker's command form, as your prompt or the project's tracker doc gives it",
        "mark ready, archive, relabel to another herd, or comment what's missing on a needs-spec card",
        "Triage only the tasks your herd's `backlog` lists",
        "For the default herd, that includes tasks with no `herd:` label; you may propose relabeling one to another herd's `herd:<name>` as a batch line",
        "A task with two `herd:` labels needs one removed",
        "Any task you file carries your herd's label",
        "Each line is `<n>. <command>`, and the command is complete on its own: it needs no setup line, variable or earlier command",
        "Give the reason after the command as a shell comment, `# <reason>`",
        r"Single-quote each text you fill in, write an apostrophe in it as `'\''` and escape nothing else",
        "Where the form you were given shows that text in double quotes, put single quotes in their place",
        "Send the report as one `loopherd report --kind done \"$(cat <<'EOF'`",
    ] {
        assert!(groom.contains(rule), "Groom misses {rule:?}: {groom}");
    }
    assert!(!groom.contains("Double-quote"), "{groom}");
}

#[test]
fn the_lead_and_shepherd_state_the_herd_label_rules() {
    let home = tempfile::tempdir().unwrap();
    let lead = skill_section(home.path(), "lead");
    for rule in [
        "On a tracker with `herd:<name>` labels (D280), every task you file, follow-ups included, carries your herd's `herd:` label, even when yours is the default herd or the only one",
        "If your worker prompt's claim step doesn't re-check that label, ask for that change",
        "Unblock dependents tracker-wide",
    ] {
        assert!(lead.contains(rule), "Lead misses {rule:?}: {lead}");
    }
    assert!(!lead.contains("When herds share your tracker"), "{lead}");
    let shepherd = skill_section(home.path(), "shepherd");
    for rule in [
        "A task belongs to a herd by a `herd:<herd file name>` label",
        "the herd file that sets `default = true`",
        "A task changes herd by relabeling, only while unclaimed",
        "A task with two `herd:` labels matches no `source` and shows in `backlog`",
        "The worker prompt's claim step must re-check that the task is still unclaimed and still matches its herd, else report a `question`",
        "`loopherd init` writes that only for GitHub issues; on other trackers, or in an older herd file, add it yourself",
        "A task a lead, groomer or worker files carries its herd's label, even the default herd's or an only herd's",
        "its groomer may propose a `herd:` relabel",
        "Unblocking stays tracker-wide",
    ] {
        assert!(
            shepherd.contains(rule),
            "Shepherd misses {rule:?}: {shepherd}"
        );
    }
}

#[test]
fn a_lead_running_low_starts_its_herds_groomer_when_it_has_one() {
    let home = tempfile::tempdir().unwrap();
    let lead = skill_section(home.path(), "lead");
    let (_, low) = lead.split_once("- **Running low.**").expect("Running low");
    let (low, _) = low.split_once("- **").unwrap();
    for rule in [
        "If your herd file has a `[template.groom]`, run `loopherd add <herd> groom` and end your turn",
        "Do nothing while `groom-<herd>` is open",
        "On its `done`, relay its report as one `loopherd report --kind question`, batch unchanged, through a quoted heredoc as the Groom section sends it, then `loopherd retire --close groom-<herd>`",
        "Without the template, have a read-only subagent run your herd's `backlog`",
    ] {
        assert!(low.contains(rule), "Running low misses {rule:?}: {low}");
    }
}

#[test]
fn the_shepherd_starts_an_unled_herds_groomer_and_runs_only_the_approved_batch_lines() {
    let home = tempfile::tempdir().unwrap();
    let printed = served_skill(home.path());
    let triage = flat_section(&printed, "6. **Triage**", "7. **Out of work.**");
    for rule in [
        "If it has a `[template.groom]`, run `loopherd add <herd> groom` (nothing while `groom-<herd>` is open)",
        "on its `done`, relay its report to the human, then `loopherd retire --close groom-<herd>`",
        "Without the template, run the herd's `backlog` and sort each task the same way",
        "run the command of each batch line the human approved, as written after its number, and no others",
    ] {
        assert!(triage.contains(rule), "Triage misses {rule:?}: {triage}");
    }
}

#[test]
fn a_lead_getting_ready_for_a_revive_keeps_its_watch_and_reports_every_handoff() {
    let home = tempfile::tempdir().unwrap();
    let printed = served_skill(home.path());
    let lead = lead_guide(&printed);
    for rule in [
        "## A lead getting ready for a revive Keep your watch armed and keep working until the human quits your Claude",
        "Stopping every background shell and Monitor you started, your watch among them, applies only before `restart --self` or on `<herd> drained`, where your stop must read finished",
        "Any handoff you write, for any reason, is followed by `loopherd report --kind handoff`, never a plain `note`",
        "Start the text of the handoff report you write while getting ready for a revive with `for revive:`",
    ] {
        assert!(lead.contains(rule), "{rule}: {lead}");
    }
    assert!(
        !lead.contains("Stopping background shells and Monitors applies only before"),
        "{lead}"
    );
    assert!(
        !lead.contains("applies only before `restart --self`, whose stop"),
        "{lead}"
    );
}

#[test]
fn verify_tells_the_reviewer_to_bound_waits_and_stop_its_shells() {
    let home = tempfile::tempdir().unwrap();
    let printed = served_skill(home.path());
    let rule = "every wait it runs has a timeout, and it stops every background shell it started before it returns";
    let verify = flat_section(&printed, "4. **Verify** a finished", "5. **After merge**");
    let brief = flat_section(&printed, "\n## Verify\n", "\n## Review rounds\n");
    for (section, text) in [("Verify", &verify), ("Task life", &brief)] {
        assert!(text.contains(rule), "{section} misses {rule:?}");
    }
}

#[test]
fn install_hook_names_every_hook_it_installs_and_removes() {
    let home = tempfile::tempdir().unwrap();
    let settings = home.path().join("settings.json");
    let settings = settings.to_str().unwrap();
    let every = "Stop, StopFailure, SessionStart, PreToolUse, UserPromptSubmit, SubagentStart, SubagentStop and PermissionRequest hooks";

    let installed = flat(stdout(&loopherd(
        home.path(),
        &["install-hook", "--settings", settings],
    )));
    assert!(
        installed.contains(&format!("installed loopherd's {every} in")),
        "{installed}"
    );

    let removed = flat(stdout(&loopherd(
        home.path(),
        &["install-hook", "--remove", "--settings", settings],
    )));
    assert!(
        removed.contains(&format!("removed loopherd's {every} from")),
        "{removed}"
    );
}

#[test]
fn every_hand_written_hook_list_matches_the_hooks_install_hook_installs() {
    let home = tempfile::tempdir().unwrap();
    let settings = home.path().join("settings.json");
    let installed = flat(stdout(&loopherd(
        home.path(),
        &["install-hook", "--settings", settings.to_str().unwrap()],
    )));
    let (_, rest) = installed
        .split_once("installed loopherd's ")
        .expect("install message");
    let (list, _) = rest.split_once(" hooks in").expect("install message");

    let help = flat(stdout(&loopherd(home.path(), &["install-hook", "--help"])));
    let install = Command::new(concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/install"))
        .arg("--help")
        .output()
        .unwrap();
    assert!(
        install.status.success(),
        "scripts/install --help: {install:?}"
    );
    let install_help = flat(stdout(&install));
    let printed = flat(served_skill(home.path()));

    // The words before each list anchor it, so a hook added in front or dropped from the front fails.
    for (source, text, before) in [
        ("install-hook --help", &help, "Add loopherd's"),
        ("scripts/install --help", &install_help, "add its Claude"),
        ("--skill", &printed, "install-hook` adds the"),
    ] {
        let sentence = format!("{before} {list} hooks");
        assert!(
            text.contains(&sentence),
            "{source} misses {sentence:?}:\n{text}"
        );
    }
}

/// Only loopherd's own grill prompt sends a close-out; one `loopherd init`
/// wrote is told not to.
#[test]
fn the_merged_and_all_drained_rows_promise_a_close_out_prompt_only_from_a_grill_that_sends_one() {
    let home = tempfile::tempdir().unwrap();
    let printed = served_skill(home.path());
    let merged = flat_section(&printed, "| `<member> merged` |", "| `<grill> merged`");
    let drained = flat_section(&printed, "| `all drained` |", "\n\n");
    for (row, texts) in [
        (
            merged,
            [
                "The merge then arrives as its grill's close-out prompt when that grill's prompt sends one.",
                "Otherwise (a grill `loopherd init` wrote sends none, and one whose pane closed or whose merge loop errored can't) nothing announces it until the lead's watch runs again, on its first round, or a shepherd's run reaches its second round (D345)",
                "so check that grill's PR yourself meanwhile",
            ],
        ),
        (
            drained,
            [
                "prints no watch line while no watch runs, or for a led herd before a watch's second round",
                "it arrives as its grill's close-out prompt when that grill's prompt sends one, and nothing announces it otherwise (a grill `loopherd init` wrote sends none)",
                "so check that grill's PR yourself",
            ],
        ),
    ] {
        for text in texts {
            assert!(row.contains(text), "{text}: {row}");
        }
    }
}

#[test]
fn a_drained_herds_lead_and_shepherd_each_hand_off_for_the_resume() {
    let home = tempfile::tempdir().unwrap();
    let printed = served_skill(home.path());
    let shepherd = shepherd_guide(&printed);
    assert!(
        shepherd.contains(
            "| `<herd> drained` | Lead's watch only: your herd is paused and has no open (non-retired) worker."
        ),
        "{shepherd}"
    );
    assert!(
        shepherd.contains(
            "Write your handoff and report `--kind handoff`, then report done, and stop without \
             restarting: no `loopherd restart --self`, and don't re-arm. If your Stop hook then \
             asks for a handoff, it has moved that one to `prev.md` (it predates your report): \
             write it again and report `--kind handoff`, then end your turn, still without \
             `restart --self`. After `loopherd resume`, the shepherd restarts you onto it. |"
        ),
        "{shepherd}"
    );
    assert!(
        shepherd.contains(
            "| `all drained` | Every herd your watch reads is paused with no open worker"
        ),
        "{shepherd}"
    );
    assert!(
        shepherd.contains(
            "Write your own handoff (steps 2 and 3 of Your own handoff in `loopherd docs \
             handoffs`), then tell the human to run \
             `/clear` and paste step 4's `continue as the loopherd shepherd from <path>` line, with \
             the path spelled out: a `go` alone resumes nothing here, since only a `shepherd \
             handoff` line records the resume. Arm no `restart --self`. Then, if any herd your \
             watch reads is on an authority (`loopherd herds` tags it `shared` or `followed from \
             …`, or this machine runs `loopherd authority serve`), re-arm your watch before you \
             end your turn"
        ),
        "{shepherd}"
    );
    assert!(
        shepherd.contains(
            "after `loopherd resume`, re-arm yours by hand if none runs, and run `loopherd restart lead-<herd>` \
             for a lead that handed off on `<herd> drained`"
        ),
        "{shepherd}"
    );
    assert!(
        shepherd.contains(
            "Force only a lead that shows no work since the revive: `resume` said its watch \
             isn't running; and, checked right before forcing, at least one stop follows the \
             revive's `start` in its reports, each a bare `finished` (not `error …; finished`), \
             with no report of its own; `loopherd reports --all --herd <herd> --since '<that \
             start's time, as printed>'` shows no worker `start` (`--since` keeps the whole \
             printed minute, so count a `start` printed in that minute); its pane (`loopherd \
             read lead-<herd> --lines 1000`, the most `read` shows) holds the revive's prompt, \
             `You were revived after a restart`, and no merge or `tell` after its first occurrence, and a read \
             without that text fails the check; `loopherd status` shows it idle or done; and \
             its drain handoff and handoff file are there."
        ),
        "{shepherd}"
    );
    let lead = lead_guide(&printed);
    assert!(
        lead.contains(
            "On `<herd> drained` (your herd is paused and no worker is open), stop every \
             background shell and Monitor you started, write your handoff, report `--kind \
             handoff`, then report done, and stop without restarting"
        ),
        "{lead}"
    );
    assert!(
        lead.contains(
            "If your Stop hook then asks for a handoff, it has moved that one to `prev.md`: write \
             it again and report `--kind handoff`, then end your turn, still without `restart \
             --self`."
        ),
        "{lead}"
    );
}

#[test]
fn a_leads_handoff_before_a_revive_is_reported_for_the_forced_restart_and_not_restarted() {
    let home = tempfile::tempdir().unwrap();
    let printed = served_skill(home.path());
    let revive = flat_section(&printed, "\n## A lead getting ready for a revive\n", "\n# ");
    assert!(
        revive.contains(
            "the revive's start makes a plain `loopherd restart` refuse you anyway, so the report \
             is what the shepherd or human checks in `loopherd reports --all <name>` before \
             `loopherd restart <name> --force`, which the human runs only after you handed off on \
             `<herd> drained`"
        ),
        "{revive}"
    );
    assert!(
        revive.contains(
            "Start the text of the handoff report you write while getting ready for a revive with \
             `for revive:` (`loopherd report --kind handoff \"for revive: …\"`): your stops read \
             `paused` while your watch runs, and the label is what tells the shepherd you from a \
             lead that ran `restart --self` with its watch up."
        ),
        "{revive}"
    );
    assert!(
        !revive.contains("hasn't handed off since it started"),
        "{revive}"
    );
    let body = flat_section(
        &printed,
        "### Detail on demand\n",
        "\n### Talking to members\n",
    );
    assert!(
        body.contains(
            "Reviving after a herdr restart, and when `loopherd restart --force` is the human's \
             (only for a lead that handed off on drained): `loopherd docs revive`."
        ),
        "{body}"
    );

    let handoffs = flat_section(&printed, "# Handoffs\n", "\n# Notifying the human\n");
    for rule in [
        "A lead getting ready for a revive keeps its watch armed, so its handoff gets no \
         `finished` and no `start`, and its stops read `paused` while the watch runs. Your watch \
         prints no line for a lead's pauses, so look for the sign in `loopherd reports --all \
         <lead>`: a `handoff` whose text starts `for revive:`, followed by `paused` stops, is a \
         lead getting ready for a revive. Leave it: don't restart it; after the revive it is left \
         or told to re-arm, since only a lead that handed off on `<herd> drained` is forced \
         (`loopherd docs revive`).",
        "A `handoff` without that label, followed by `paused` stops and no `finished` or \
         `start`, is a lead that ran `restart --self` with its watch up (or forgot the label): \
         `loopherd tell` it to stop its watch and background shells and end its turn. The waiter \
         then restarts it only if one is still running (a `restart --self` within its 30 \
         minutes); otherwise run `loopherd restart <name>` yourself once its stop reads \
         `finished`.",
        "or a `self-restart` note arrives, restart the lead yourself; the locks make that safe \
         beside a waiter. A note naming a revive's start is the exception: after a revive, \
         forcing it is the human's, only as `loopherd docs revive` says.",
        "A lead stops every background shell and Monitor it started (TaskStop each), its \
         `loopherd watch` among them, before ending a handoff turn that runs `restart --self`",
        "**A lead restarts itself.** In a handoff turn, after reporting `--kind handoff` and \
         stopping every background shell and Monitor it started, it runs `loopherd restart --self`",
        "After a herdr restart, revive doesn't prompt a member whose handoff is waiting (its \
         handoff file is there and its stop after the `handoff` reads `finished` with nothing in \
         flight): its line reads `<name> handed off, so not prompted: loopherd restart <name>`, \
         adding `once its herd resumes` for a lead. Its resumed `start` doesn't make restart \
         refuse while the member has done nothing since, so run that plain restart",
        "Only a lead that handed off on `<herd> drained` may then be forced:",
        "A worker or other non-lead member is never forced: the revive doesn't prompt it, so \
         nothing in its pane marks the revive. `loopherd tell` it to rewrite its handoff and \
         report `--kind handoff`; once its next stop reads `finished`, a plain `loopherd restart \
         <name>` works.",
        "A lead outside a drain (its herd isn't paused, say a herdr restart cut its `restart \
         --self` waiter) is never forced: `resume` can't say its watch isn't running, and the \
         revive's `start` for each worker it resumed fails the check below. Leave it, or \
         `loopherd tell` it to re-arm if its watch is down.",
        "For a drained lead, the human runs `loopherd restart <name> --force` only when it shows \
         no work since the revive, checked right before forcing: `resume` said its watch isn't \
         running; `loopherd reports --all <name>` shows that its last `handoff` before the \
         revive's `start` is its drain handoff, and after that `start` at least one stop and \
         nothing else, each a bare `finished` (not `error …; finished`), with no report of its \
         own; `loopherd reports \
         --all --herd <herd> --since '<the revive's start time, as printed>'` shows no worker \
         `start` (its drained herd had no open worker for the revive to resume); its handoff \
         file is still there; and `loopherd status` shows it idle or done. `--since` keeps the \
         whole printed minute, so a `start` printed in the revive's minute may predate it; count \
         it anyway.",
        "The drain handoff's text doesn't start `for revive:`, and a `done` follows it, as \
         `<herd> drained` asks. If its Stop hook then asked for the handoff again, the reports \
         read `handoff`, `done`, `handoff`, and the last one counts. A handoff without that \
         `done`, such as one written while getting ready for a revive, isn't a drain's, so the \
         lead fails this check.",
        "These can't see a merge or a `tell` it sent, so read its pane (`loopherd read <name> \
         --lines 1000`, the most `read` shows) for either since the revive, which the revive's \
         prompt marks: the read must hold `You were revived after a restart` and no merge or \
         `tell` after its first occurrence; a read without that text doesn't reach the revive, so \
         leave the lead. A drained lead that fails any of these is working on its old context: \
         leave it, or `loopherd tell` it to re-arm if its watch is down.",
    ] {
        assert!(
            handoffs.contains(rule),
            "Handoffs misses {rule:?}: {handoffs}"
        );
    }
}

/// The skill's own wording is pinned above; these two restate it for the repo.
#[test]
fn d207_and_the_runbook_force_only_a_drained_lead_after_a_revive() {
    let docs = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs");
    let flat = |path: &str| {
        let text = fs::read_to_string(docs.join(path)).unwrap();
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    };
    for (path, rules) in [
        (
            "decisions/D207.md",
            [
                "the human forces it (`loopherd restart lead-<herd> --force`) only for a lead that \
                 shows no work since the revive:",
                "and its drain handoff and file are there.",
                "is left, or told to re-arm if its watch is down; so is a lead with no drain handoff. \
                 - The drain handoff is told from any other in `loopherd reports --all <lead>`: a \
                 `done` follows it (then a second `handoff` if the Stop hook asked again), and its \
                 text doesn't start `for revive:`.",
                "Only a lead that handed off on drained is forced after a revive. A lead outside a \
                 drain is left, or told to re-arm if its watch is down. A non-lead member is never \
                 forced: it is told to rewrite its handoff and report `--kind handoff`, after which \
                 a plain `restart` works.",
            ],
        ),
        (
            "agents/shepherd.md",
            [
                "Ask the human for `--force` on that one only when it shows no work since the \
                 revive:",
                "and the drain handoff and its file are there.",
                "Otherwise the lead is working; leave it, or `loopherd tell` it to re-arm if its \
                 watch is down",
                "Never ask for `--force` after a revive on a worker or on a lead outside a drain: \
                 tell a worker to rewrite its handoff and report `--kind handoff`, then \
                 plain-restart it; leave such a lead, or tell it to re-arm (`loopherd docs revive`, \
                 D207).",
            ],
        ),
    ] {
        let text = flat(path);
        for rule in rules {
            assert!(text.contains(rule), "{path} misses {rule:?}");
        }
    }
}

#[test]
fn each_revive_step_that_ends_a_pid_leaves_a_different_process_alone() {
    let docs = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs");
    for (path, start, end, steps, rule) in [
        (
            "decisions/D285.md",
            "\nClear the lock, then restart.",
            "\nThe restart follows once",
            [
                "`can't end stale watch pid N: Operation not permitted`",
                "`stale watch pid N still holds its lock 5s after SIGTERM`",
                "A holder that isn't a loopherd watch (`NotAWatch`)",
            ],
            "a different process, they end nothing and run `revive` again.",
        ),
        (
            "skill/revive.md",
            "\n## A fault on a waiting lead's watch lock\n",
            "\nRestart the lead once",
            [
                "`can't end stale watch pid <n>: Operation not permitted`",
                "`stale watch pid <n> still holds its lock 5s after SIGTERM`",
                "`not prompted to re-arm: its watch lock names pid <n>",
            ],
            "If it shows a different process, end nothing and run `revive` again.",
        ),
    ] {
        let list = flat_section(&fs::read_to_string(docs.join(path)).unwrap(), start, end);
        for step in steps {
            let text = list
                .split(" - ")
                .find(|item| item.starts_with(step))
                .unwrap_or_else(|| panic!("{path} misses {step:?}: {list}"));
            assert!(text.contains(rule), "{path}: {text}");
        }
    }
    let d285 = fs::read_to_string(docs.join("decisions/D285.md")).unwrap();
    let not_a_watch = flat_section(&d285, "(`NotAWatch`)", "\n- ");
    assert!(
        not_a_watch.contains("the lock holder revive reported")
            && not_a_watch.contains("still shows that holder's args"),
        "{not_a_watch}"
    );
}

#[test]
fn the_skill_gives_d178s_context_window_order() {
    let home = tempfile::tempdir().unwrap();
    let printed = served_skill(home.path());
    let flat = printed.split_whitespace().collect::<Vec<_>>().join(" ");
    for wording in [
        "never over 80% of the context window: that file's `context_windows.<model>` for the \
         session's model, else its `context_window`, else the one loopherd knows for the \
         model:",
        "A model loopherd doesn't know gets 200000 and a `note` once per session. That 200000, and \
         the 160000 cap it puts on the limit, is a default and not the model's real window: \
         override it with `loopherd config set context_windows.<model> <tokens>`",
        "a `65%` limit there went from 130000 to 650000, and `250000` only lost its 160000 cap",
        "`loopherd setup --context` sets `context_window`, `default_context_limit` and \
         `shepherd.context_limit` in `config.toml`, and `loopherd config get|set|unset <key>` \
         reads or writes one key:",
        "found in the same order as a member's (see Handoffs), except that an unknown model gets \
         200000 with no `note`",
    ] {
        assert!(flat.contains(wording), "{wording}");
    }
    assert!(!flat.contains("1M for 4.7 and later"), "{flat}");
}

#[test]
fn the_shepherds_handoff_reads_reports_from_the_earlier_bound() {
    let home = tempfile::tempdir().unwrap();
    let printed = served_skill(home.path());
    let own_handoff = flat_section(&printed, "\n## Your own handoff\n", "\n# ");
    assert!(
        own_handoff.contains(
            "`loopherd reports --all --since <whichever is earlier: your session start or your oldest report not acted on>`"
        ),
        "{own_handoff}"
    );
    assert!(
        !own_handoff.contains("<your session start, or your oldest report not acted on>"),
        "{own_handoff}"
    );
}

fn config_keys(dir: &Path) -> BTreeSet<String> {
    let out = Command::new(env!("CARGO_BIN_EXE_loopherd"))
        .args(["config", "get", "no.such.key"])
        .env("LOOPHERD_CONFIG_DIR", dir)
        .env("XDG_STATE_HOME", dir.join("state"))
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    let (_, list) = err.split_once("name one of ").expect("key list");
    let list = list.lines().next().unwrap().trim();
    list.replace(", or ", ", ")
        .split(", ")
        .map(String::from)
        .collect()
}

#[test]
fn the_skill_names_every_key_loopherd_config_takes_and_no_other() {
    let home = tempfile::tempdir().unwrap();
    let printed = served_skill(home.path());
    let sentence = flat_section(
        &printed,
        "`loopherd config get|set|unset <key>`",
        "; change them only when",
    );
    let (_, list) = sentence.split_once("one key:").expect("key list");
    let named: BTreeSet<String> = list
        .split('`')
        .skip(1)
        .step_by(2)
        .map(String::from)
        .collect();
    let keys = config_keys(home.path());
    assert!(keys.len() >= 9, "{keys:?}");
    assert!(keys.contains("context_windows.<model>"), "{keys:?}");
    assert_eq!(named, keys, "{sentence}");
}

#[test]
fn the_shepherd_offers_a_lead_on_four_triggers_and_never_drops_one_to_save_cost() {
    let home = tempfile::tempdir().unwrap();
    let printed = loopherd(home.path(), &["--skill", "--section", "shepherd"]).stdout;
    let printed = String::from_utf8(printed).unwrap();
    let offer = flat_section(&printed, "### Offering a lead\n", "\n### ");
    for rule in [
        "A herd is **unled** when its shepherd does the lead's job",
        "tell the human the herd runs unled",
        "Never skip, decline or retire a lead on your own to save cost",
        "offer `loopherd lead <herd>` when:",
        "With no `[lead]` table, the human adds one by hand or with `loopherd init` on a terminal",
        "Never run init for one: off a terminal it adds none",
        "1. two or more workers are open and a PR waits for review;",
        "2. the human says they're stepping away;",
        "3. the human wants what a lead's switch covers (`merge`, `install`, `new_tasks` …);",
        "4. a second herd runs.",
        "Offer once per trigger per session",
        "its cost, another Claude session's tokens",
        "the routine loop runs without the human, though merges still need the human unless `merge` is on",
    ] {
        assert!(offer.contains(rule), "Offering a lead misses {rule:?}");
    }
    let flat = printed.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(!flat.contains("when they want one"), "{flat}");
    assert!(!flat.contains("`loopherd init` to add one"), "{flat}");
    assert!(
        !offer.contains("never run it."),
        "unscoped, it forbids setup's init: {offer}"
    );
}

const SHEPHERD_MODEL_TIERS: [&str; 7] = [
    "Pick by how much judgment the answer needs, not by how long the task runs",
    "**Haiku** for a fully specified errand with an exact command list and a mechanical outcome",
    "**Sonnet** for rechecking known findings against a small diff",
    "a first-round review runs the reviewer as",
    "(d46)",
    "own model** for triage",
    "spot-check its verdict against the raw output before",
];

const LEAD_MODEL_TIERS: [&str; 6] = [
    "by judgment, not duration",
    "**haiku** for exact-command errands",
    "**sonnet** to recheck findings on a small diff",
    "own model** for triage",
    "a first-round review runs the reviewer as defined (d46)",
    "spot-check a cheaper model's verdict against the raw output",
];

#[test]
fn shepherd_and_lead_pick_a_subagents_model_by_judgment_and_spot_check_cheaper_ones() {
    let home = tempfile::tempdir().unwrap();
    for (role, tiers) in [
        ("shepherd", &SHEPHERD_MODEL_TIERS[..]),
        ("lead", &LEAD_MODEL_TIERS[..]),
    ] {
        let printed = loopherd(home.path(), &["--skill", "--section", role]).stdout;
        let flat = String::from_utf8(printed)
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        for rule in tiers {
            assert!(
                flat.contains(&rule.to_lowercase()),
                "{role} core misses {rule:?}"
            );
        }
        assert!(
            !flat.contains("own model** for a first-round review"),
            "{role} core gives a first-round review the caller's model"
        );
    }
}

#[test]
fn shepherd_and_lead_brief_a_cheaper_model_on_what_makes_a_test_run_invalid() {
    let home = tempfile::tempdir().unwrap();
    for (role, start, end) in [
        ("shepherd", "### Subagent models\n", "\n### "),
        ("lead", "- **Subagent models.**", "\n- **"),
    ] {
        let printed = loopherd(home.path(), &["--skill", "--section", role]).stdout;
        let models = flat_section(&String::from_utf8(printed).unwrap(), start, end);
        for caveat in [
            "the exact commands, the success signal, and what makes a result invalid",
            "`--nocapture`",
            "never from a temp dir for tests that skip there",
            "a `skipped:` line or an implausible time makes it inconclusive, never a pass",
        ] {
            assert!(
                models.contains(caveat),
                "the {role} core's subagent models miss {caveat:?}: {models}"
            );
        }
    }
}
