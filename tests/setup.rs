//! `loopherd setup`: its questions on a terminal, its flags, and what it
//! leaves alone without one.

#![cfg(unix)]

mod fakes;
#[path = "common/flat.rs"]
mod flat;
mod no_herdr;
#[path = "common/terminal.rs"]
mod terminal;

use fakes::executable;
use flat::flat;
use std::fs;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

struct Config {
    _dir: tempfile::TempDir,
    dir: PathBuf,
}

impl Config {
    fn new(text: Option<&str>) -> Config {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        if let Some(text) = text {
            fs::write(path.join("config.toml"), text).unwrap();
        }
        Config {
            dir: path,
            _dir: dir,
        }
    }

    fn text(&self) -> Option<String> {
        fs::read_to_string(self.dir.join("config.toml")).ok()
    }

    fn values(&self) -> toml::Table {
        self.text().unwrap_or_default().parse().unwrap()
    }

    fn env(&self, cmd: &mut Command) {
        cmd.env("LOOPHERD_CONFIG_DIR", &self.dir)
            .env("XDG_STATE_HOME", self.dir.join("state"))
            .env_remove("LOOPHERD_BROKER_OF");
    }

    /// Runs setup in a new session, so it has no terminal at all.
    fn setup(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_loopherd"));
        cmd.arg("setup").args(args).stdin(Stdio::null());
        self.env(&mut cmd);
        // SAFETY: setsid is async-signal-safe.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        cmd.output().unwrap()
    }

    /// Runs setup on a pty, typing `answers`, and returns what showed on it;
    /// None where util-linux `script` isn't available.
    fn setup_on_terminal(&self, args: &[&str], answers: &str) -> Option<String> {
        on_terminal(&setup_command(args), answers, |cmd| self.env(cmd))
    }

    /// Adds a herd whose lead leaves merge to the default and guards merges by
    /// credentials with every Unix socket open: valid only while merge is on.
    fn add_open_sockets_herd(&self) {
        fs::create_dir_all(self.dir.join("herds")).unwrap();
        fs::write(
            self.dir.join("herds/open.toml"),
            format!(
                "repo = {:?}\n[lead]\nprompt = \"go\"\nmerge_guard = \"credentials\"\n\
                 unix_sockets = \"all\"\n[worker]\nsandbox = \"require\"\n",
                self.dir.display().to_string()
            ),
        )
        .unwrap();
    }
}

fn setup_command(args: &[&str]) -> String {
    format!(
        "exec '{}' setup {}",
        env!("CARGO_BIN_EXE_loopherd"),
        args.join(" ")
    )
}

fn on_terminal(shell: &str, answers: &str, env: impl Fn(&mut Command)) -> Option<String> {
    let out = run_on_terminal(shell, answers, env)?;
    assert!(out.status.success(), "{out:?}");
    Some(shown(&out))
}

fn shown(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).replace('\r', "")
}

fn run_on_terminal(shell: &str, answers: &str, env: impl Fn(&mut Command)) -> Option<Output> {
    let util_linux = Command::new("script")
        .arg("--version")
        .output()
        .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).contains("util-linux"));
    if !util_linux {
        eprintln!("skipped: needs util-linux script");
        return None;
    }
    let mut cmd = Command::new("script");
    cmd.args(["-qec", shell, "/dev/null"]);
    env(&mut cmd);
    Some(terminal::output_typing(&mut cmd, answers))
}

fn succeeded(out: &Output) -> String {
    assert!(out.status.success(), "{out:?}");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn int(table: &toml::Table, path: &str) -> Option<i64> {
    let mut value = table;
    let mut keys = path.split('.').peekable();
    while let Some(key) = keys.next() {
        if keys.peek().is_none() {
            return value.get(key).and_then(toml::Value::as_integer);
        }
        value = value.get(key)?.as_table()?;
    }
    None
}

fn on(table: &toml::Table, switch: &str) -> Option<bool> {
    table
        .get("lead_defaults")?
        .get(switch)
        .and_then(toml::Value::as_bool)
}

#[test]
fn a_first_setup_asks_the_lead_switches_then_the_limits_but_not_the_window() {
    let config = Config::new(Some("# mine\n"));

    // merge yes, install no, rebase yes, the rest by default; a limit over
    // the largest window's cap, then one under; Enter for the shepherd.
    let Some(out) = config.setup_on_terminal(&[], "y\nn\ny\n\n\n\n\n900000\n500000\n\n") else {
        return;
    };

    assert!(
        out.contains("Lets a lead merge a PR its reviewer verified.\n\n  Turn it on? [y/N]"),
        "{out}"
    );
    assert!(!out.contains("Window?"), "{out}");
    assert!(out.contains("[250000]"), "{out}");
    assert!(out.contains("over the cap of 800000"), "{out}");
    assert!(
        out.contains("Shepherd's handoff limit") && out.contains("[500000]"),
        "{out}"
    );
    let values = config.values();
    assert_eq!(on(&values, "merge"), Some(true));
    assert_eq!(on(&values, "install"), Some(false));
    assert_eq!(on(&values, "rebase"), Some(true));
    assert_eq!(on(&values, "blocked_dialogs"), Some(false));
    assert_eq!(int(&values, "context_window"), None);
    assert_eq!(int(&values, "default_context_limit"), Some(500_000));
    assert_eq!(int(&values, "shepherd.context_limit"), None);
    let text = config.text().unwrap();
    assert!(text.starts_with("# mine\n"), "{text}");
}

/// Each section heading's title, as drawn or in plain ASCII.
fn headings(out: &str) -> Vec<&str> {
    out.lines()
        .filter_map(|l| l.strip_prefix("── ").or_else(|| l.strip_prefix("---- ")))
        .map(|l| l.trim_end_matches(['─', '-', ' ']))
        .collect()
}

/// A fresh install's setup, with `sections` as the installer says its offers
/// went, in a UTF-8 locale but for what `env` changes.
fn installers_setup(
    config: &Config,
    sections: &str,
    answers: &str,
    env: &[(&str, &str)],
) -> Option<String> {
    on_terminal(&setup_command(&["--skip-lead-defaults"]), answers, |cmd| {
        config.env(cmd);
        cmd.env("LC_ALL", "C.UTF-8")
            .env("TERM", "xterm")
            .env_remove("NO_COLOR")
            .env("LOOPHERD_INSTALL_SECTIONS", sections)
            .envs(env.iter().copied());
    })
}

#[test]
fn a_fresh_installs_setup_is_sections_three_and_four_with_each_answers_result() {
    let config = Config::new(None);

    let Some(out) = installers_setup(&config, "asked", "\n\n\n", &[("NO_COLOR", "1")]) else {
        return;
    };

    // Typed ahead, each Enter echoes before the first line, not after its question.
    assert_eq!(
        out.trim_start(),
        "\
── 3 of 4 · Handoffs ────────────────────────────────

  Handoff limit (default: 250000 tokens)
  Past it, a member or lead writes a handoff and starts a fresh session,
  unless its herd file sets its own. Saved as default_context_limit.
  Give tokens (250000, 250k, 1.5M) or a percentage of each model's window.

  Limit? [250000]   ✓ 250,000 tokens

  Shepherd's handoff limit (default: 250000 tokens)
  The same for the shepherd. Enter leaves it following the limit above;
  a number is saved as shepherd.context_limit.

  Limit? [250000]   ✓ 250,000 tokens

── 4 of 4 · After a restart ─────────────────────────

  Resume members (optional)
  After herdr restarts, each lead's broker starts whatever you answer. On,
  loopherd also resumes the members herdr didn't bring back and prompts the
  leads to watch again. Saved as revive_on_startup.

  Turn it on? [y/N]   ✓ off
"
    );
}

#[test]
fn a_fresh_install_says_why_a_section_asks_nothing() {
    let config = Config::new(Some(
        "default_context_limit = 300000\n[herdr_plugin]\nrevive_on_startup = true\n",
    ));

    let Some(out) = installers_setup(&config, "bash", "", &[("LC_ALL", "C"), ("NO_COLOR", "1")])
    else {
        return;
    };

    assert_eq!(
        out.trim_start(),
        "\
---- 1 of 4: Claude Code ----

  - skipped: needs bash

---- 2 of 4: herdr ----

  - skipped: needs bash

---- 3 of 4: Handoffs ----

  + already set; to change it: loopherd setup --context

---- 4 of 4: After a restart ----

  + already set; to change it: loopherd setup --revive-on-startup
"
    );
}

#[test]
fn setup_colours_its_marks_only_where_the_terminal_takes_colour() {
    for (env, colour) in [
        (&[][..], true),
        (&[("NO_COLOR", "1")], false),
        (&[("TERM", "dumb")], false),
    ] {
        let config = Config::new(None);
        let Some(out) = installers_setup(&config, "asked", "\n\n\n", env) else {
            return;
        };
        assert_eq!(out.contains('\x1b'), colour, "{env:?}: {out:?}");
        assert!(
            out.lines().all(|l| l.chars().count() <= 80) || colour,
            "{out}"
        );
    }
}

#[test]
fn setup_by_hand_has_the_same_sections_unnumbered() {
    let config = Config::new(None);

    let Some(out) = config.setup_on_terminal(&[], "") else {
        return;
    };

    let plain = out.replace("\x1b[1m", "").replace("\x1b[0m", "");
    assert_eq!(
        headings(&plain),
        ["Lead defaults", "Handoffs", "After a restart"],
        "{out}"
    );
    assert!(plain.contains("  merge (optional)\n"), "{out}");
}

#[test]
fn enter_saves_an_unset_default_limit_but_leaves_the_shepherd_following_it() {
    let text = "[lead_defaults]\nmerge = true\n\n[herdr_plugin]\nrevive_on_startup = false\n";
    let config = Config::new(Some(text));

    let Some(out) = config.setup_on_terminal(&[], "\n\n\n") else {
        return;
    };

    assert!(!out.contains("merge a PR"), "{out}");
    assert!(
        out.contains("Handoff limit")
            && out.contains("[250000]")
            && out.contains(" 250,000 tokens"),
        "{out}"
    );
    let values = config.values();
    assert_eq!(int(&values, "context_window"), None);
    assert_eq!(int(&values, "default_context_limit"), Some(250_000));
    assert_eq!(int(&values, "shepherd.context_limit"), None);
    assert_eq!(on(&values, "merge"), Some(true));
}

#[test]
fn enter_keeps_a_limit_already_set_and_writes_no_shepherd_limit() {
    let text = "default_context_limit = 300000\n\n[lead_defaults]\nmerge = true\n\n\
                [herdr_plugin]\nrevive_on_startup = false\n";
    let config = Config::new(Some(text));

    let Some(out) = config.setup_on_terminal(&["--context"], "\n\n") else {
        return;
    };

    assert!(
        out.contains("Shepherd's handoff limit") && out.contains("[300000]"),
        "{out}"
    );
    assert_eq!(config.text().unwrap(), text);
}

#[test]
fn an_unset_shepherd_limit_shows_the_percentage_it_follows() {
    let text = "default_context_limit = \"65%\"\n";
    let config = Config::new(Some(text));

    let Some(out) = config.setup_on_terminal(&["--context"], "\n\n") else {
        return;
    };

    let (_, shepherd) = out.split_once("Shepherd's handoff limit").unwrap();
    assert!(shepherd.contains("[65%]"), "{out}");
    assert_eq!(config.text().unwrap(), text);
}

#[test]
fn enter_on_an_unset_limit_shows_and_saves_tokens_at_a_set_window() {
    for (window, tokens, shown) in [
        (400_000, 250_000, "[250000]"),
        (1_000_000, 250_000, "[250000]"),
        (200_000, 160_000, "[160000]"),
    ] {
        let config = Config::new(Some(&format!("context_window = {window}\n")));

        let Some(out) = config.setup_on_terminal(&["--context"], "\n\n\n") else {
            return;
        };

        assert!(
            out.contains("Handoff limit") && out.contains(shown),
            "{out}"
        );
        assert!(!out.contains("%]"), "{out}");
        let values = config.values();
        assert_eq!(int(&values, "context_window"), Some(window));
        assert_eq!(int(&values, "default_context_limit"), Some(tokens));
        assert_eq!(int(&values, "shepherd.context_limit"), None);
    }
}

#[test]
fn enter_on_an_unset_limit_saves_a_percentage_only_where_the_cap_is_under_the_floor() {
    for (window, shown, echoed, saved) in [
        (10_000, "[80%]", " 8,000 tokens", "80%"),
        (12_499, "[80%]", " 9,996 tokens", "80%"),
        (12_500, "[10000]", " 10,000 tokens", "10000"),
    ] {
        let config = Config::new(Some(&format!("context_window = {window}\n")));

        let Some(out) = config.setup_on_terminal(&["--context"], "\n\n\n") else {
            return;
        };

        let (_, limits) = out.split_once("Handoff limit").unwrap();
        let (limit, shepherd) = limits.split_once("Shepherd's handoff limit").unwrap();
        for question in [limit, shepherd] {
            assert!(
                question.contains(shown) && question.contains(echoed),
                "{out}"
            );
        }
        let values = config.values();
        let limit = &values["default_context_limit"];
        match saved.parse() {
            Ok(tokens) => assert_eq!(limit.as_integer(), Some(tokens)),
            Err(_) => assert_eq!(limit.as_str(), Some(saved)),
        }
        assert_eq!(int(&values, "shepherd.context_limit"), None);
    }
}

#[test]
fn after_a_first_setup_taking_every_default_doctor_finds_the_context_limits_set() {
    let config = Config::new(None);
    let Some(out) = config.setup_on_terminal(&[], &"\n".repeat(20)) else {
        return;
    };
    assert!(out.contains(" 250,000 tokens"), "{out}");

    let settings = config.dir.join("settings.json");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_loopherd"));
    cmd.args(["doctor", "--verbose", "--settings"])
        .arg(&settings)
        .env("HOME", &config.dir);
    config.env(&mut cmd);
    let doctor = String::from_utf8_lossy(&cmd.output().unwrap().stdout).into_owned();

    assert!(doctor.contains("ok context limits: set in "), "{doctor}");
    assert!(!doctor.contains("context limits: unset"), "{doctor}");
}

#[test]
fn once_every_group_is_set_setup_asks_nothing_until_again() {
    let text = "context_window = 1000000\n\n[lead_defaults]\nmerge = true\n\n\
                [herdr_plugin]\nrevive_on_startup = false\n";
    let config = Config::new(Some(text));

    let Some(out) = config.setup_on_terminal(&[], "") else {
        return;
    };
    assert!(!out.contains('?') && !out.contains('['), "{out}");
    assert_eq!(config.text().unwrap(), text);

    // Keep merge, turn rebase on, the rest by default; keep the window, set the shepherd's limit.
    let Some(out) = config.setup_on_terminal(&["--again"], "\n\ny\n\n\n\n\n\n\n300000\n") else {
        return;
    };
    assert!(
        out.contains(
            "(recommended)\n  Lets a lead merge a PR its reviewer verified.\n\n  Turn it on? [Y/n]"
        ),
        "{out}"
    );
    assert!(
        out.contains("[1000000]") && out.contains("[250000]"),
        "{out}"
    );
    let values = config.values();
    assert_eq!(on(&values, "merge"), Some(true));
    assert_eq!(on(&values, "rebase"), Some(true));
    assert_eq!(int(&values, "context_window"), Some(1_000_000));
    assert_eq!(int(&values, "default_context_limit"), Some(250_000));
    assert_eq!(int(&values, "shepherd.context_limit"), Some(300_000));
}

#[test]
fn context_answers_take_k_m_and_percentages_and_echo_what_they_read() {
    let config = Config::new(Some("context_window = 200000\n"));

    // A 1M window as 1M; a refused limit, then 65%; the shepherd's as 300k.
    let Some(out) = config.setup_on_terminal(&["--context"], "1M\n65 tokens\n65%\n300k\n") else {
        return;
    };

    assert!(out.contains(" 1,000,000 tokens"), "{out}");
    assert!(
        flat(&out).contains("250000, 250k, 1.5M or 1_000_000"),
        "{out}"
    );
    assert!(out.contains(" 650,000 tokens (65% of 1,000,000)"), "{out}");
    assert!(out.contains(" 300,000 tokens"), "{out}");
    let values = config.values();
    assert_eq!(int(&values, "context_window"), Some(1_000_000));
    assert_eq!(values["default_context_limit"].as_str(), Some("65%"));
    assert_eq!(int(&values, "shepherd.context_limit"), Some(300_000));
}

#[test]
fn a_percentage_over_the_cap_is_asked_again() {
    let config = Config::new(None);

    let Some(out) = config.setup_on_terminal(&["--context"], "90%\n80%\n\n") else {
        return;
    };

    assert!(out.contains("90% is over the cap of 800000"), "{out}");
    assert_eq!(
        config.values()["default_context_limit"].as_str(),
        Some("80%")
    );
}

#[test]
fn a_window_too_big_to_save_is_asked_again() {
    let config = Config::new(Some("context_window = 1000000\n"));

    let Some(out) = config.setup_on_terminal(&["--context"], "9999999999999999999\n2M\n\n\n")
    else {
        return;
    };

    assert!(
        out.contains("context_window: 9999999999999999999 is too big"),
        "{out}"
    );
    assert!(out.contains(" 2,000,000 tokens"), "{out}");
    assert_eq!(int(&config.values(), "context_window"), Some(2_000_000));
}

#[test]
fn the_context_flag_takes_k_m_separators_and_percentages() {
    let config = Config::new(None);

    let out =
        succeeded(&config.setup(&["--context", "window=1,000,000,limit=65%,shepherd=150.5k"]));

    assert!(out.contains("set default_context_limit = 65%"), "{out}");
    let values = config.values();
    assert_eq!(int(&values, "context_window"), Some(1_000_000));
    assert_eq!(values["default_context_limit"].as_str(), Some("65%"));
    assert_eq!(int(&values, "shepherd.context_limit"), Some(150_500));

    let out = config.setup(&["--context", "window=1M,limt"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("unknown --context name \"limt\""),
        "{stderr}"
    );
}

#[test]
fn a_small_percentage_answer_echoes_the_minimum_it_is_floored_at() {
    let config = Config::new(None);

    let Some(out) = config.setup_on_terminal(&["--context"], "1%\n\n") else {
        return;
    };

    assert!(out.contains(" 10,000 tokens (1% of 1,000,000)"), "{out}");
}

#[test]
fn a_stored_percentage_over_the_cap_is_shown_as_the_cap() {
    let config = Config::new(Some("default_context_limit = \"100%\"\n"));

    let Some(out) = config.setup_on_terminal(&["--context"], "\n\n\n") else {
        return;
    };

    assert!(out.contains("[80%]") && !out.contains("[100%]"), "{out}");
    assert!(out.contains(" 800,000 tokens"), "{out}");
}

#[test]
fn a_bare_group_flag_asks_just_that_group() {
    let config = Config::new(None);

    let Some(out) = config.setup_on_terminal(&["--context"], "900000\n\n\n") else {
        return;
    };

    assert!(!out.contains("merge a PR"), "{out}");
    assert!(out.contains("over the cap of 800000"), "{out}");
    let values = config.values();
    assert_eq!(values.keys().collect::<Vec<_>>(), ["default_context_limit"]);
}

#[test]
fn flags_set_values_without_asking() {
    let config = Config::new(None);

    let out = succeeded(&config.setup(&[
        "--lead-defaults",
        "merge,install",
        "--context",
        "window=1000000,shepherd=400000",
    ]));

    assert!(
        out.contains("set the lead defaults: merge,install"),
        "{out}"
    );
    let values = config.values();
    assert_eq!(on(&values, "install"), Some(true));
    assert_eq!(on(&values, "rebase"), Some(false));
    assert_eq!(int(&values, "context_window"), Some(1_000_000));
    assert_eq!(int(&values, "shepherd.context_limit"), Some(400_000));
    assert_eq!(int(&values, "default_context_limit"), None);
}

#[test]
fn a_bad_flag_is_refused_and_changes_nothing() {
    for args in [
        ["--lead-defaults=merj", "--context=limit=100000"],
        ["--lead-defaults=merge", "--context=limit=900000"],
        ["--lead-defaults=merge", "--context=size=500000"],
        ["--lead-defaults=merge", "--context=window=5000"],
        ["--lead-defaults=merge", "--context=window=lots"],
        ["--lead-defaults=merge", "--revive-on-startup=yes"],
        ["--context=window=1000000", "--revive-on-startup=yes"],
        ["--lead-defaults=merge", "--context=window=1M,limt"],
    ] {
        let config = Config::new(None);

        let out = config.setup(&args);

        assert!(!out.status.success(), "{args:?}: {out:?}");
        assert_eq!(config.text(), None, "{args:?}");
    }
}

#[test]
fn without_a_terminal_setup_asks_nothing_and_names_the_flags_for_whats_unset() {
    let config = Config::new(None);
    let out = succeeded(&config.setup(&[]));
    assert!(
        out.contains("--lead-defaults <switches|none>")
            && out.contains("--context window=<n>,limit=<n>,shepherd=<n>"),
        "{out}"
    );
    assert_eq!(config.text(), None);

    let config = Config::new(Some("[lead_defaults]\nmerge = true\n"));
    let out = succeeded(&config.setup(&["--context=limit=100000"]));
    assert!(
        !out.contains("--lead-defaults") && !out.contains("--context"),
        "{out}"
    );

    let config = Config::new(Some("[lead_defaults]\nreview_rounds = 5\n"));
    let out = succeeded(&config.setup(&["--context=limit=100000"]));
    assert!(out.contains("--lead-defaults <switches|none>"), "{out}");

    let config = Config::new(Some("[shepherd]\ncontext_limit = 100000\n"));
    let out = succeeded(&config.setup(&[]));
    assert!(
        out.contains("--lead-defaults") && !out.contains("--context"),
        "{out}"
    );

    let config = Config::new(None);
    let out = succeeded(&config.setup(&["--lead-defaults=merge"]));
    assert!(
        out.contains("set the lead defaults: merge")
            && out.contains("--context window=<n>,limit=<n>,shepherd=<n>")
            && !out.contains("--lead-defaults <"),
        "{out}"
    );

    let config = Config::new(None);
    let out = succeeded(&config.setup(&["--context=window=1000000"]));
    assert!(
        out.contains("--lead-defaults <switches|none>") && !out.contains("--context window="),
        "{out}"
    );
}

#[test]
fn a_smaller_window_is_refused_when_a_limit_already_set_goes_over_its_cap() {
    let text = "context_window = 1000000\ndefault_context_limit = 700000\n";
    let config = Config::new(Some(text));

    let out = config.setup(&["--context", "window=300000"]);

    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("default_context_limit 700000 is over the cap of 240000"),
        "{err}"
    );
    assert_eq!(config.text().unwrap(), text);

    let config = Config::new(Some("[shepherd]\ncontext_limit = 700000\n"));
    let out = config.setup(&["--context", "window=300000,limit=200000"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("shepherd.context_limit 700000"),
        "{out:?}"
    );

    let config = Config::new(Some(text));
    succeeded(&config.setup(&["--context", "window=300000,limit=200000"]));
    assert_eq!(
        config.values()["default_context_limit"].as_integer(),
        Some(200000)
    );
}

#[test]
fn a_stored_percentage_over_80_does_not_block_a_new_window() {
    let text = "default_context_limit = \"90%\"\n[shepherd]\ncontext_limit = \"100%\"\n";
    let config = Config::new(Some(text));

    succeeded(&config.setup(&["--context", "window=2M"]));

    let values = config.values();
    assert_eq!(int(&values, "context_window"), Some(2_000_000));
    assert_eq!(values["default_context_limit"].as_str(), Some("90%"));
    assert_eq!(int(&values, "shepherd.context_limit"), None);
    assert_eq!(values["shepherd"]["context_limit"].as_str(), Some("100%"));
}

#[test]
fn at_a_window_whose_cap_is_under_the_floor_a_percentage_is_over_it_only_past_80() {
    let config = Config::new(None);

    succeeded(&config.setup(&["--context", "window=10000,limit=50%"]));
    assert_eq!(
        config.values()["default_context_limit"].as_str(),
        Some("50%")
    );

    let out = config.setup(&["--context", "window=12499,limit=81%"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("81% is over the cap of 9996"), "{err}");
}

#[test]
fn the_over_cap_message_offers_a_token_count_only_when_setup_would_take_it() {
    let config = Config::new(None);
    let over_cap = |context: &str| {
        let out = config.setup(&["--context", context]);
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        String::from_utf8_lossy(&out.stderr).into_owned()
    };

    for limit in ["81%", "10000"] {
        let err = over_cap(&format!("window=12499,limit={limit}"));
        assert!(
            err.contains("over the cap of 9996, 80% of the 12499-token window; give 80% or less,"),
            "{err}"
        );
    }
    let err = over_cap("window=12500,limit=81%");
    assert!(err.contains("give 10000 or 80% or less,"), "{err}");

    succeeded(&config.setup(&["--context", "window=12499,limit=80%"]));
    succeeded(&config.setup(&["--context", "window=12500,limit=10000"]));
}

#[test]
fn a_percentage_answer_floored_over_the_cap_echoes_the_cap() {
    let config = Config::new(Some("context_window = 10000\n"));

    let Some(out) = config.setup_on_terminal(&["--context"], "\n50%\n\n") else {
        return;
    };

    assert!(out.contains(" 8,000 tokens (50% of 10,000)"), "{out}");
    assert_eq!(
        config.values()["default_context_limit"].as_str(),
        Some("50%")
    );
}

#[test]
fn an_invalid_config_fails_setup() {
    let text = "[lead_defaults]\nmerge = tru\n";
    let config = Config::new(Some(text));

    let out = config.setup(&[]);

    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("loopherd setup:"),
        "{out:?}"
    );
    assert_eq!(config.text().unwrap(), text);
}

fn revive_on_startup(table: &toml::Table) -> Option<bool> {
    table
        .get("herdr_plugin")?
        .get("revive_on_startup")
        .and_then(toml::Value::as_bool)
}

const OTHER_GROUPS_SET: &str = "context_window = 1000000\n\n[lead_defaults]\nmerge = true\n";

#[test]
fn setup_asks_revive_on_startup_while_unset_saying_brokers_start_regardless() {
    for (answer, want) in [("y\n", true), ("\n", false)] {
        let config = Config::new(Some(OTHER_GROUPS_SET));

        let Some(out) = config.setup_on_terminal(&[], answer) else {
            return;
        };

        assert!(
            out.contains("each lead's broker starts whatever you answer"),
            "{out}"
        );
        assert!(out.contains("revive_on_startup"), "{out}");
        assert!(out.contains("[y/N]"), "{out}");
        assert_eq!(revive_on_startup(&config.values()), Some(want), "{out}");

        let Some(out) = config.setup_on_terminal(&[], "") else {
            return;
        };
        assert!(!out.contains("revive_on_startup"), "{out}");
    }
}

#[test]
fn the_revive_on_startup_flag_sets_it_without_asking_or_asks_alone() {
    let config = Config::new(None);
    let out = succeeded(&config.setup(&["--revive-on-startup", "true"]));
    assert!(out.contains("set revive_on_startup: true"), "{out}");
    assert_eq!(revive_on_startup(&config.values()), Some(true));
    assert_eq!(int(&config.values(), "context_window"), None);

    let out = config.setup(&["--revive-on-startup=yes"]);
    assert!(!out.status.success(), "{out:?}");
    assert_eq!(revive_on_startup(&config.values()), Some(true));

    let Some(out) = config.setup_on_terminal(&["--revive-on-startup"], "n\n") else {
        return;
    };
    assert!(
        out.contains("Resume members") && out.contains("[Y/n]"),
        "{out}"
    );
    assert!(!out.contains("merge a PR"), "{out}");
    assert_eq!(revive_on_startup(&config.values()), Some(false));
}

#[test]
fn without_a_terminal_setup_names_the_revive_on_startup_flag_while_unset() {
    let config = Config::new(Some(OTHER_GROUPS_SET));
    let out = succeeded(&config.setup(&[]));
    assert!(out.contains("--revive-on-startup <true|false>"), "{out}");

    let config = Config::new(Some(&format!(
        "{OTHER_GROUPS_SET}\n[herdr_plugin]\nrevive_on_startup = false\n"
    )));
    let out = succeeded(&config.setup(&[]));
    assert!(!out.contains("--revive-on-startup"), "{out}");
}

#[test]
fn lead_defaults_prints_nothing_while_the_table_sets_only_review_rounds() {
    let config = Config::new(Some("[lead_defaults]\nreview_rounds = 5\n"));
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_loopherd"));
    cmd.arg("lead-defaults");
    config.env(&mut cmd);
    assert_eq!(succeeded(&cmd.output().unwrap()), "");
}

fn on_path(program: &str) -> bool {
    Command::new("sh")
        .args(["-c", &format!("command -v {program}")])
        .output()
        .is_ok_and(|out| out.status.success())
}

#[test]
fn setup_names_the_package_when_claude_code_has_no_seccomp_filter_and_installs_nothing() {
    let sandboxes = Command::new("bwrap")
        .args(["--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc"])
        .args(["--unshare-pid", "true"])
        .output()
        .is_ok_and(|out| out.status.success());
    if !cfg!(target_os = "linux") || !sandboxes || !on_path("socat") {
        eprintln!("skipped: needs Linux with socat and a bubblewrap that can make a sandbox");
        return;
    }
    let config = Config::new(Some(
        "context_window = 1000000\n\n[lead_defaults]\nmerge = true\n",
    ));
    // A claude that isn't Claude Code's native binary, with no npm package beside it.
    let bin = config.dir.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let claude = bin.join("claude");
    executable(&claude, "#!/bin/sh\necho '2.1.329 (Claude Code)'\n");
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let npm_prefix = config.dir.join("npm-prefix");

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_loopherd"));
    cmd.arg("setup")
        .stdin(Stdio::null())
        .env("PATH", path)
        .env("npm_config_prefix", &npm_prefix);
    config.env(&mut cmd);
    let out = cmd.output().unwrap();

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}");
    assert!(
        flat(stdout.as_bytes()).contains(
            "note: Claude Code's sandbox can't block Unix sockets here (Claude Code finds no \
             seccomp filter to block them with), so a sandboxed lead can reach herdr, your ssh \
             agent and WSL2's Windows interop; to close them: npm install -g \
             @anthropic-ai/sandbox-runtime"
        ),
        "{stdout}"
    );
    assert!(
        !npm_prefix.join("lib/node_modules/@anthropic-ai").exists(),
        "setup installed the package"
    );
}

#[test]
fn setup_renames_lead_defaults_new_cards_to_new_tasks_in_place() {
    let config = Config::new(Some(
        "[lead_defaults]\nmerge = true\nnew_cards = true # file follow-ups\n",
    ));

    let out = succeeded(&config.setup(&["--revive-on-startup", "false"]));

    assert!(
        out.contains("renamed [lead_defaults] new_cards to new_tasks"),
        "{out}"
    );
    assert!(
        config
            .text()
            .unwrap()
            .starts_with("[lead_defaults]\nmerge = true\nnew_tasks = true # file follow-ups\n"),
        "{:?}",
        config.text()
    );
    let again = succeeded(&config.setup(&["--revive-on-startup", "false"]));
    assert!(!again.contains("renamed"), "{again}");
}

#[test]
fn a_refused_setup_leaves_config_toml_unchanged() {
    let text = "[lead_defaults]\nnew_cards = true # mine\n";
    for (args, refusal) in [
        (["--lead-defaults", "merge,new_cards"], "unknown switch"),
        (["--context", "window=abc"], "whole number of tokens"),
        (["--context", "window=9999999999999999999"], "too big"),
        (["--revive-on-startup", "maybe"], "must be true or false"),
    ] {
        let config = Config::new(Some(text));

        let out = config.setup(&args);

        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{args:?}");
        assert!(err.contains(refusal), "{args:?}: {err}");
        assert_eq!(config.text().unwrap(), text, "{args:?}");
    }
}

const MERGE_ON: &str = "# mine\n[lead_defaults]\nmerge = true\nnew_cards = true\n";

fn assert_names_the_herd_and_its_fix(refusal: &str) {
    assert!(refusal.contains("herd open"), "{refusal}");
    assert!(
        refusal.contains("loopherd herd set open lead.merge true"),
        "{refusal}"
    );
}

#[test]
fn a_lead_defaults_flag_that_would_invalidate_a_herd_is_refused_and_changes_nothing() {
    let config = Config::new(Some(MERGE_ON));
    config.add_open_sockets_herd();

    let out = config.setup(&["--lead-defaults", "none", "--context", "limit=100000"]);

    assert!(!out.status.success(), "{out:?}");
    assert_names_the_herd_and_its_fix(&String::from_utf8_lossy(&out.stderr));
    assert_eq!(config.text().unwrap(), MERGE_ON);
}

#[test]
fn lead_default_answers_that_would_invalidate_a_herd_are_refused_and_change_nothing() {
    let config = Config::new(Some(MERGE_ON));
    config.add_open_sockets_herd();
    let args = ["--context", "limit=100000", "--lead-defaults"];

    let Some(out) = run_on_terminal(&setup_command(&args), "n\n\n\n\n\n\n\n", |cmd| {
        config.env(cmd)
    }) else {
        return;
    };

    assert!(!out.status.success(), "{out:?}");
    assert_names_the_herd_and_its_fix(&shown(&out));
    assert_eq!(config.text().unwrap(), MERGE_ON);
}

#[test]
fn input_ending_while_refused_answers_are_asked_again_changes_nothing() {
    let config = Config::new(Some(MERGE_ON));
    config.add_open_sockets_herd();
    let args = ["--context", "limit=100000", "--lead-defaults"];

    // Merge no is refused; merge yes would pass, but the input ends right after it.
    let Some(out) = run_on_terminal(&setup_command(&args), "n\n\n\n\n\n\n\ny\n", |cmd| {
        config.env(cmd)
    }) else {
        return;
    };

    assert!(!out.status.success(), "{out:?}");
    assert_names_the_herd_and_its_fix(&shown(&out));
    assert_eq!(config.text().unwrap(), MERGE_ON);
}

#[test]
fn refused_lead_default_answers_are_asked_again_with_those_answers_as_defaults() {
    let config = Config::new(Some(MERGE_ON));
    config.add_open_sockets_herd();
    let args = ["--context", "limit=100000", "--lead-defaults"];

    // merge no, install yes, Enter for the other five; then merge yes, Enter for the other six.
    let answers = "n\ny\n\n\n\n\n\ny\n\n\n\n\n\n\n";
    let Some(out) = config.setup_on_terminal(&args, answers) else {
        return;
    };

    assert_names_the_herd_and_its_fix(&out);
    assert_eq!(out.matches("merge a PR its reviewer").count(), 2, "{out}");
    let values = config.values();
    assert_eq!(on(&values, "merge"), Some(true));
    assert_eq!(on(&values, "install"), Some(true));
    assert_eq!(on(&values, "new_tasks"), Some(true));
    assert_eq!(on(&values, "rebase"), Some(false));
    assert_eq!(int(&values, "default_context_limit"), Some(100_000));
}

#[test]
fn lead_defaults_keeping_merge_on_are_set_for_a_herd_that_needs_it() {
    let config = Config::new(Some(MERGE_ON));
    config.add_open_sockets_herd();

    succeeded(&config.setup(&["--lead-defaults", "merge"]));

    assert_eq!(on(&config.values(), "merge"), Some(true));
    assert_eq!(on(&config.values(), "new_tasks"), Some(false));
}
