//! `loopherd install-summary`: the block each installer prints before doctor,
//! one row per choice with the command that changes it (D275, D517).

use std::path::Path;

use anyhow::Result;

use crate::config;
use crate::look::Look;

const SKILLS: &str = "mattpocock-skills@claude-plugins-official";

/// What the installer did and where, for [`lines`].
pub struct Install<'a> {
    pub binary: &'a Path,
    /// The `--settings` file the installer was given, if any.
    pub settings: Option<&'a Path>,
    /// The settings file the hooks went to: `settings`, or Claude's default.
    pub hooks_file: &'a Path,
    pub hooks: bool,
    /// The release tag a release installer installed; none from a checkout.
    pub release: Option<&'a str>,
    /// Each extra's outcome as the offers wrote it, `name=yes|no|skipped`
    /// a line, the last line for a name winning; empty when none ran.
    pub extras: &'a str,
    /// The hooks file already allows loopherd's routine commands, offered or not.
    pub allows: bool,
}

/// One choice: what it is, the values it has, one to a line, and what
/// changes it. `note`, a path or an error, has lines of its own below.
struct Row {
    what: &'static str,
    state: Vec<String>,
    command: String,
    note: Option<String>,
}

impl Row {
    fn new(what: &'static str, state: &str, command: String) -> Row {
        Row {
            what,
            state: vec![state.to_string()],
            command,
            note: None,
        }
    }

    fn noting(self, note: String) -> Row {
        Row {
            note: Some(note),
            ..self
        }
    }
}

/// The summary block under its heading, in columns, `config` supplying
/// setup's limits; a config it can't read leaves only those rows saying so.
pub fn lines(install: &Install, config: &Path, look: &Look) -> Vec<String> {
    let rows = rows(install, config);
    let what = rows.iter().map(|r| r.what.len()).max().unwrap_or(0);
    let states = rows.iter().flat_map(|r| &r.state);
    let state = states.map(|s| s.len()).max().unwrap_or(0);

    let mut lines = vec![String::new(), look.heading(None, "Summary"), String::new()];
    for row in rows {
        let first = &row.state[0];
        lines.push(format!(
            "  {:what$}  {first:state$}  {}",
            row.what, row.command
        ));
        for more in &row.state[1..] {
            lines.push(format!("  {:what$}  {more}", ""));
        }
        for note in row.note.iter().flat_map(|n| n.lines()) {
            lines.push(format!("    {note}").trim_end().to_string());
        }
    }
    lines
}

fn rows(install: &Install, config: &Path) -> Vec<Row> {
    let source = install.release.is_none();
    let settings_flag = install
        .settings
        .map(|s| format!(" --settings {}", s.display()))
        .unwrap_or_default();
    let claude_env = install
        .settings
        .and_then(Path::parent)
        .map(|dir| format!("CLAUDE_CONFIG_DIR={} ", dir.display()))
        .unwrap_or_default();
    let again = "run the installer again".to_string();
    let plugin_dir = if cfg!(windows) {
        "herdr-plugin-windows"
    } else {
        "herdr-plugin"
    };

    let hooks = match install.hooks {
        true => ("yes", "remove: loopherd install-hook --remove"),
        false => ("no", "add: loopherd install-hook"),
    };
    let mut rows = vec![
        Row::new("binary", "installed", "update: loopherd update".into())
            .noting(install.binary.display().to_string()),
        Row::new("hooks", hooks.0, format!("{}{settings_flag}", hooks.1))
            .noting(format!("in {}", install.hooks_file.display())),
    ];

    let extras: [(&str, &'static str, String, String); 5] = [
        (
            "agents",
            "agent types",
            if source {
                format!("scripts/install --with-agents{settings_flag}")
            } else {
                again
            },
            "see loopherd docs install".to_string(),
        ),
        (
            "skills",
            "mattpocock-skills plugin",
            if source {
                format!("scripts/install --with-skills{settings_flag}")
            } else {
                format!("{claude_env}claude plugin install {SKILLS}")
            },
            format!("{claude_env}claude plugin uninstall {SKILLS}"),
        ),
        (
            "herdr-plugin",
            "herdr plugin",
            match install.release {
                None => "scripts/install --with-herdr-plugin".to_string(),
                Some(tag) => {
                    format!("herdr plugin install junderdo/loopherd/{plugin_dir} --ref {tag}")
                }
            },
            "herdr plugin uninstall loopherd".to_string(),
        ),
        (
            "herdr-keys",
            "herdr key bindings",
            "loopherd install-herdr-keys".to_string(),
            "loopherd install-herdr-keys --remove".to_string(),
        ),
        (
            "allows",
            "allow rules",
            format!("loopherd install-allows{settings_flag}"),
            format!("loopherd install-allows --remove{settings_flag}"),
        ),
    ];
    for (name, label, add, remove) in extras {
        let said = match outcome(install.extras, name) {
            _ if name == "allows" && install.allows => Some("yes"),
            said => said,
        };
        // A no was the answer on a terminal; the rest of these may have had none.
        let asks = name == "agents" && !source && !matches!(said, Some("yes" | "no"));
        let row = match said {
            Some("yes") => Row::new(label, "yes", format!("remove: {remove}")),
            Some(said) => Row::new(label, said, format!("add: {add}")),
            None => Row::new(label, "not offered", format!("add: {add}")),
        };
        rows.push(match asks {
            true => row.noting("it asks on a terminal".to_string()),
            false => row,
        });
    }

    let limits = "change: loopherd setup --context".to_string();
    let revive = "change: loopherd setup --revive-on-startup".to_string();
    match setup_values(config) {
        Ok((values, on)) => rows.extend([
            Row {
                state: values,
                ..Row::new("handoff limits", "", limits)
            },
            Row::new("startup revive", on, revive),
        ]),
        Err(e) => rows.extend([
            Row::new("handoff limits", "unreadable", limits),
            Row::new("startup revive", "unreadable", revive).noting(format!("{e:#}")),
        ]),
    }
    rows
}

fn setup_values(config: &Path) -> Result<(Vec<String>, &'static str)> {
    let value = |key: &str| config::get(config, key);
    let or_default = |v: Option<String>| v.unwrap_or_else(|| "default".to_string());
    let limit = or_default(value("default_context_limit")?);
    let shepherd = or_default(value("shepherd.context_limit")?);
    let window = value("context_window")?.unwrap_or_else(|| "from each model".to_string());
    let revive = match config::revive_on_startup(config)? {
        true => "on",
        false => "off",
    };
    Ok((
        vec![
            format!("limit {limit}"),
            format!("shepherd {shepherd}"),
            format!("window {window}"),
        ],
        revive,
    ))
}

fn outcome<'a>(extras: &'a str, name: &str) -> Option<&'a str> {
    extras
        .lines()
        .filter_map(|line| line.split_once('='))
        .filter(|(key, _)| key.trim() == name)
        .map(|(_, said)| said.trim())
        .next_back()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// v1.2.3 with its hooks in and no extra offered.
    fn release() -> Install<'static> {
        Install {
            binary: Path::new("/bin/loopherd"),
            settings: None,
            hooks_file: Path::new("/home/.claude/settings.json"),
            hooks: true,
            release: Some("v1.2.3"),
            extras: "",
            allows: false,
        }
    }

    /// `lines` over a config file holding `config`, or none.
    fn lines_with(install: &Install, config: Option<&str>) -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        if let Some(config) = config {
            std::fs::write(&path, config).unwrap();
        }
        lines(install, &path, &Look::new(false, |_| None))
    }

    /// The one row for `label` without it, its columns and the lines below it
    /// each a single space apart.
    fn line(lines: &[String], label: &str) -> String {
        let start = format!("  {label}  ");
        let at: Vec<usize> = (0..lines.len())
            .filter(|&i| lines[i].starts_with(&start))
            .collect();
        assert_eq!(at.len(), 1, "{label}: {lines:#?}");
        let below = lines[at[0] + 1..]
            .iter()
            .take_while(|l| l.starts_with("   "));
        let row = lines[at[0]][start.len()..].split_whitespace();
        row.chain(below.flat_map(|l| l.split_whitespace()))
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn the_block_is_one_aligned_row_per_choice_in_order() {
        let extras = "agents=no\nskills=yes\nherdr-plugin=failed\n";
        let lines = lines_with(
            &Install {
                extras,
                release: None,
                ..release()
            },
            None,
        );
        assert_eq!(
            lines.join("\n"),
            "
---- Summary ----

  binary                    installed               update: loopherd update
    /bin/loopherd
  hooks                     yes                     remove: loopherd install-hook --remove
    in /home/.claude/settings.json
  agent types               no                      add: scripts/install --with-agents
  mattpocock-skills plugin  yes                     remove: claude plugin uninstall mattpocock-skills@claude-plugins-official
  herdr plugin              failed                  add: scripts/install --with-herdr-plugin
  herdr key bindings        not offered             add: loopherd install-herdr-keys
  allow rules               not offered             add: loopherd install-allows
  handoff limits            limit default           change: loopherd setup --context
                            shepherd default
                            window from each model
  startup revive            off                     change: loopherd setup --revive-on-startup"
        );
    }

    #[test]
    fn hooks_say_how_to_remove_or_add_them() {
        assert_eq!(
            line(&lines_with(&release(), None), "hooks"),
            "yes remove: loopherd install-hook --remove in /home/.claude/settings.json"
        );
        let without = Install {
            hooks: false,
            ..release()
        };
        assert_eq!(
            line(&lines_with(&without, None), "hooks"),
            "no add: loopherd install-hook in /home/.claude/settings.json"
        );
    }

    #[test]
    fn a_yes_says_how_to_remove_the_extra() {
        let lines = lines_with(
            &Install {
                extras: "agents=yes\nskills=yes\nherdr-plugin=yes\nherdr-keys=yes\nallows=yes\n",
                ..release()
            },
            None,
        );
        for (label, remove) in [
            ("agent types", "see loopherd docs install"),
            (
                "mattpocock-skills plugin",
                "claude plugin uninstall mattpocock-skills@claude-plugins-official",
            ),
            ("herdr plugin", "herdr plugin uninstall loopherd"),
            ("herdr key bindings", "loopherd install-herdr-keys --remove"),
            ("allow rules", "loopherd install-allows --remove"),
        ] {
            assert_eq!(line(&lines, label), format!("yes remove: {remove}"));
        }
    }

    #[test]
    fn any_other_outcome_is_named_with_how_to_add_the_extra() {
        let lines = lines_with(
            &Install {
                extras: "agents=no\nskills=skipped\nherdr-plugin=failed\nherdr-keys=partly\n",
                ..release()
            },
            None,
        );
        assert_eq!(
            line(&lines, "agent types"),
            "no add: run the installer again"
        );
        assert_eq!(
            line(&lines, "mattpocock-skills plugin"),
            "skipped add: claude plugin install mattpocock-skills@claude-plugins-official"
        );
        let plugin_dir = if cfg!(windows) {
            "herdr-plugin-windows"
        } else {
            "herdr-plugin"
        };
        assert_eq!(
            line(&lines, "herdr plugin"),
            format!("failed add: herdr plugin install junderdo/loopherd/{plugin_dir} --ref v1.2.3")
        );
        assert_eq!(
            line(&lines, "herdr key bindings"),
            "partly add: loopherd install-herdr-keys"
        );
        assert_eq!(
            line(&lines, "allow rules"),
            "not offered add: loopherd install-allows"
        );
    }

    #[test]
    fn the_last_outcome_an_extra_wrote_wins() {
        let lines = lines_with(
            &Install {
                extras: "skills=skipped\nagents=skipped\nskills=yes\n",
                ..release()
            },
            None,
        );
        assert!(line(&lines, "mattpocock-skills plugin").starts_with("yes "));
        assert!(line(&lines, "agent types").starts_with("skipped "));
    }

    #[test]
    fn allow_rules_already_in_the_hooks_file_are_a_yes_whatever_was_answered() {
        for extras in ["", "allows=no\n"] {
            let lines = lines_with(
                &Install {
                    extras,
                    allows: true,
                    ..release()
                },
                None,
            );
            assert_eq!(
                line(&lines, "allow rules"),
                "yes remove: loopherd install-allows --remove"
            );
        }
    }

    #[test]
    fn a_checkout_names_scripts_install_and_the_settings_file_it_was_given() {
        let lines = lines_with(
            &Install {
                settings: Some(Path::new("/cfg/settings.json")),
                hooks: false,
                release: None,
                extras: "allows=yes\n",
                ..release()
            },
            None,
        );
        for (label, end) in [
            (
                "hooks",
                "loopherd install-hook --settings /cfg/settings.json in /home/.claude/settings.json",
            ),
            (
                "agent types",
                "scripts/install --with-agents --settings /cfg/settings.json",
            ),
            (
                "mattpocock-skills plugin",
                "scripts/install --with-skills --settings /cfg/settings.json",
            ),
            ("herdr plugin", "scripts/install --with-herdr-plugin"),
            (
                "allow rules",
                "loopherd install-allows --remove --settings /cfg/settings.json",
            ),
        ] {
            let said = line(&lines, label);
            assert!(said.ends_with(&format!(": {end}")), "{label}: {said}");
        }
    }

    #[test]
    fn a_settings_file_puts_its_dir_in_the_claude_commands() {
        let settings = Some(Path::new("/cfg/settings.json"));
        for (extras, verb) in [("skills=no\n", "install"), ("skills=yes\n", "uninstall")] {
            let lines = lines_with(
                &Install {
                    settings,
                    extras,
                    ..release()
                },
                None,
            );
            let said = line(&lines, "mattpocock-skills plugin");
            assert!(
                said.ends_with(&format!(
                    ": CLAUDE_CONFIG_DIR=/cfg claude plugin {verb} mattpocock-skills@claude-plugins-official"
                )),
                "{said}"
            );
        }
    }

    #[test]
    fn setups_lines_give_the_configs_values_or_the_defaults() {
        let lines = lines_with(&release(), None);
        assert_eq!(
            line(&lines, "handoff limits"),
            "limit default change: loopherd setup --context shepherd default window from each model"
        );
        assert_eq!(
            line(&lines, "startup revive"),
            "off change: loopherd setup --revive-on-startup"
        );

        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        for (key, value) in [
            ("default_context_limit", "150000"),
            ("shepherd.context_limit", "250000"),
            ("context_window", "1000000"),
            ("herdr_plugin.revive_on_startup", "true"),
        ] {
            config::set(&config, key, value).unwrap();
        }
        let lines = super::lines(&release(), &config, &Look::new(false, |_| None));
        assert_eq!(
            line(&lines, "handoff limits"),
            "limit 150000 change: loopherd setup --context shepherd 250000 window 1000000"
        );
        assert_eq!(
            line(&lines, "startup revive"),
            "on change: loopherd setup --revive-on-startup"
        );
    }

    #[test]
    fn an_unreadable_config_is_said_on_setups_lines_alone() {
        let lines = lines_with(&release(), Some("not toml ["));
        for label in ["handoff limits", "startup revive"] {
            let said = line(&lines, label);
            assert!(said.starts_with("unreadable change: "), "{said}");
        }
        assert!(line(&lines, "startup revive").contains("config.toml"));
        assert!(line(&lines, "hooks").starts_with("yes "));
    }
}
