//! `loopherd docs` and the references `install-hook` writes beside the skill.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

mod no_herdr;

const TOPICS: [&str; 17] = [
    "getting-started",
    "tour",
    "setup",
    "install",
    "glossary",
    "herd-file",
    "runbook",
    "authority",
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

fn loopherd(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_loopherd"))
        .args(args)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("APPDATA", home.join("AppData/Roaming"))
        .env("LOCALAPPDATA", home.join("AppData/Local"))
        .env_remove("CLAUDE_CONFIG_DIR")
        .output()
        .unwrap()
}

fn stdout(out: &Output) -> String {
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout.clone()).unwrap()
}

fn files(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn shipped() -> Vec<String> {
    let mut names: Vec<String> = TOPICS.iter().map(|t| format!("{t}.md")).collect();
    names.sort();
    names
}

#[test]
fn docs_without_a_topic_lists_each_topic_with_when_to_read_it() {
    let home = tempfile::tempdir().unwrap();
    let listed = stdout(&loopherd(home.path(), &["docs"]));
    let lines: Vec<&str> = listed.lines().collect();
    assert_eq!(lines.len(), TOPICS.len(), "{listed}");
    for (line, topic) in lines.iter().zip(TOPICS) {
        let (name, summary) = line.split_once("  ").unwrap();
        assert_eq!(name.trim(), topic, "{listed}");
        assert!(!summary.trim().is_empty(), "{listed}");
    }
    assert!(listed.contains("every command and its flags"), "{listed}");
}

#[test]
fn docs_prints_each_topic_as_install_hook_writes_it() {
    let home = tempfile::tempdir().unwrap();
    let skills = home.path().join("skills");
    let settings = home.path().join("settings.json");
    stdout(&loopherd(
        home.path(),
        &[
            "install-hook",
            "--settings",
            settings.to_str().unwrap(),
            "--skills-dir",
            skills.to_str().unwrap(),
        ],
    ));
    let references = skills.join("loopherd/references");
    assert_eq!(files(&references), shipped());
    for topic in TOPICS {
        let printed = stdout(&loopherd(home.path(), &["docs", topic]));
        assert!(printed.starts_with("# "), "{topic}: {printed}");
        let written = fs::read_to_string(references.join(format!("{topic}.md"))).unwrap();
        assert_eq!(printed, written, "{topic}");
    }
}

#[test]
fn docs_with_an_unknown_topic_names_the_topics_and_exits_2() {
    let home = tempfile::tempdir().unwrap();
    let out = loopherd(home.path(), &["docs", "nope"]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("no topic `nope`"), "{err}");
    assert!(err.contains(&TOPICS.join(", ")), "{err}");
}

#[test]
fn install_hook_writes_references_beside_the_default_skill_and_remove_deletes_them() {
    let home = tempfile::tempdir().unwrap();
    stdout(&loopherd(home.path(), &["install-hook"]));
    let references = home.path().join(".agents/skills/loopherd/references");
    assert_eq!(files(&references), shipped());
    let linked = home.path().join(".claude/skills/loopherd/references");
    assert_eq!(files(&linked), shipped());

    stdout(&loopherd(home.path(), &["install-hook", "--remove"]));
    assert!(!references.exists());
    assert!(!home.path().join(".agents/skills/loopherd").exists());

    stdout(&loopherd(home.path(), &["install-hook"]));
    fs::write(references.join("my-notes.md"), "mine").unwrap();
    stdout(&loopherd(home.path(), &["install-hook", "--remove"]));
    assert_eq!(files(&references), ["my-notes.md"]);
}

#[test]
fn install_hook_beside_a_settings_file_updates_references_keeping_the_humans_and_reruns_change_nothing()
 {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("test-claude");
    fs::create_dir(&dir).unwrap();
    let settings = dir.join("settings.json");
    let install = ["install-hook", "--settings", settings.to_str().unwrap()];
    stdout(&loopherd(home.path(), &install));
    let references = dir.join(".agents/skills/loopherd/references");
    assert_eq!(files(&references), shipped());
    fs::write(references.join("my-notes.md"), "mine").unwrap();
    fs::write(references.join("tour.md"), "an older tour").unwrap();

    let rerun = stdout(&loopherd(home.path(), &install));
    assert!(rerun.contains("installed"), "{rerun}");
    assert_eq!(
        fs::read_to_string(references.join("my-notes.md")).unwrap(),
        "mine"
    );
    let tour = stdout(&loopherd(home.path(), &["docs", "tour"]));
    assert_eq!(
        fs::read_to_string(references.join("tour.md")).unwrap(),
        tour
    );

    let again = stdout(&loopherd(home.path(), &install));
    assert!(again.contains("already up to date"), "{again}");
}

/// The subcommands a `--help` lists, none for a command without any.
fn subcommands(help: &str) -> Vec<String> {
    let Some((_, listed)) = help.split_once("Commands:\n") else {
        return Vec::new();
    };
    listed
        .lines()
        .take_while(|line| line.starts_with("  "))
        .filter_map(|line| line.split_whitespace().next())
        .filter(|name| *name != "help")
        .map(str::to_string)
        .collect()
}

/// The long flags a `--help` lists as options, not those its prose mentions.
fn long_flags(help: &str) -> Vec<String> {
    help.lines()
        .filter_map(|line| line.split_whitespace().find(|word| !is_short_flag(word)))
        .filter(|word| word.starts_with("--") && *word != "--help" && *word != "--version")
        .map(str::to_string)
        .collect()
}

fn is_short_flag(word: &str) -> bool {
    word.len() == 3 && word.starts_with('-') && word.ends_with(',')
}

/// Every command under `command`, nested ones included, with its flags.
fn commands_under(home: &Path, command: &str) -> Vec<(String, Vec<String>)> {
    let mut args: Vec<&str> = command.split(' ').collect();
    args.push("--help");
    subcommands(&stdout(&loopherd(home, &args)))
        .into_iter()
        .flat_map(|name| {
            let nested = format!("{command} {name}");
            let mut args: Vec<&str> = nested.split(' ').collect();
            args.push("--help");
            let flags = long_flags(&stdout(&loopherd(home, &args)));
            let mut all = vec![(nested.clone(), flags)];
            all.extend(commands_under(home, &nested));
            all
        })
        .collect()
}

/// Whether `text` holds `name` whole: `--host` isn't in `--hostname`.
fn names(text: &str, name: &str) -> bool {
    text.match_indices(name).any(|(at, _)| {
        !text[at + name.len()..].starts_with(|c: char| c.is_alphanumeric() || c == '-' || c == '_')
    })
}

/// The table row whose first cell has `command` at the start of a code span.
fn row<'a>(tour: &'a str, command: &str) -> Option<&'a str> {
    tour.lines()
        .filter(|line| line.starts_with("| "))
        .find(|line| {
            let cell = line[2..].split(" | ").next().unwrap();
            names(cell, &format!("`{command}"))
        })
}

/// What the tour misses: a row for each command (the hooks Claude and herdr
/// run are named under `## Hooks` instead), and each authority flag in its
/// own command's row.
fn tour_gaps(tour: &str, commands: &[String], authority: &[(String, Vec<String>)]) -> Vec<String> {
    let hooks = tour.split_once("## Hooks").map_or("", |(_, hooks)| hooks);
    let mut gaps = Vec::new();
    for command in commands {
        let found = match command.ends_with("-hook") && command != "install-hook" {
            true => names(hooks, &format!("`{command}")),
            false => row(tour, command).is_some(),
        };
        if !found {
            gaps.push(command.clone());
        }
    }
    for (command, flags) in authority {
        let Some(row) = row(tour, command) else {
            gaps.push(command.clone());
            continue;
        };
        for flag in flags.iter().filter(|flag| !names(row, flag)) {
            gaps.push(format!("{command} {flag}"));
        }
    }
    gaps
}

#[test]
fn the_authority_doc_names_every_authority_command_and_flag() {
    let home = tempfile::tempdir().unwrap();
    let doc = stdout(&loopherd(home.path(), &["docs", "authority"]));
    let commands = commands_under(home.path(), "authority");
    assert!(commands.len() >= 5, "{commands:?}");
    for (command, flags) in commands {
        let usage = format!("loopherd {command}");
        assert!(names(&doc, &usage), "the authority doc misses `{usage}`");
        for flag in flags {
            assert!(
                names(&doc, &flag),
                "the authority doc misses {command}'s {flag}"
            );
        }
    }
}

#[test]
fn the_tour_has_a_row_for_every_command_and_each_authority_flag_in_its_own() {
    let home = tempfile::tempdir().unwrap();
    let tour = stdout(&loopherd(home.path(), &["docs", "tour"]));
    let commands = subcommands(&stdout(&loopherd(home.path(), &["--help"])));
    assert!(commands.len() >= 40, "{commands:?}");
    let authority = commands_under(home.path(), "authority");
    let set = authority
        .iter()
        .find(|(command, _)| command == "authority people set");
    assert_eq!(set.unwrap().1, ["--role", "--github"]);
    assert_eq!(tour_gaps(&tour, &commands, &authority), [""; 0]);

    // Without its own mention or row, each of these is a gap, wherever else
    // the tour names it.
    for (command, flag) in [
        ("authority join", "--host"),
        ("authority join", "--pin"),
        ("authority people set", "--role"),
    ] {
        let own = row(&tour, command).unwrap();
        let without = tour.replace(own, &own.replace(flag, "--gone"));
        assert_eq!(
            tour_gaps(&without, &commands, &authority),
            [format!("{command} {flag}")]
        );
    }
    for command in [
        "pr", "lead", "herd", "retire", "release", "prompt", "gate", "report",
    ] {
        let mut without = tour.clone();
        while let Some(own) = row(&without, command).map(str::to_string) {
            without = without.replace(&own, "");
        }
        let gaps = tour_gaps(&without, &commands, &authority);
        assert!(gaps.contains(&command.to_string()), "{command}: {gaps:?}");
    }
}

#[test]
fn the_getting_started_page_covers_install_start_the_terms_and_the_three_commands() {
    let home = tempfile::tempdir().unwrap();
    let page = stdout(&loopherd(home.path(), &["docs", "getting-started"]));
    assert!(page.lines().count() <= 80, "{} lines", page.lines().count());
    for needed in [
        "curl -fsSL https://junderdo.dev/loopherd/install.sh | sh",
        "scripts/install",
        "(install.md)",
        "loopherd doctor",
        "loopherd init",
        "`claude`",
        "loopherd lead",
        "loopherd feed",
        "**Herd**",
        "**Member** (worker)",
        "**Shepherd**",
        "**Lead**",
        "loopherd view",
        "loopherd start",
        "loopherd docs tour",
    ] {
        assert!(
            page.contains(needed),
            "the getting-started page misses {needed:?}"
        );
    }
}

/// Every way doctor's `release` check stays silent, worded alike wherever a
/// user reads it. Change it with `release_check` in src/doctor.rs.
const RELEASE_CHECK_SILENCES: &str = "says nothing when the lookup fails or a version can't be \
     parsed, and is skipped on native Windows, with `LOOPHERD_DOCTOR_OFFLINE` set, with \
     `doctor.release_check = false` in `config.toml`, when `config.toml` can't be read or parsed, \
     or when the config or state dir can't be found";

#[test]
fn doctors_help_and_docs_name_the_same_release_check_skips() {
    let home = tempfile::tempdir().unwrap();
    for args in [["doctor", "--help"], ["docs", "tour"], ["docs", "commands"]] {
        let text = stdout(&loopherd(home.path(), &args));
        let unwrapped = text.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            unwrapped.contains(RELEASE_CHECK_SILENCES),
            "{args:?} doesn't say: {RELEASE_CHECK_SILENCES}"
        );
    }
}
