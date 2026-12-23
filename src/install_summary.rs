//! `loopherd install-summary`: the block each installer prints before doctor,
//! one line per choice with the command that changes it (D275).

use std::path::Path;

use anyhow::Result;

use crate::config;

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

/// The summary block, `config` supplying setup's limits; a config it can't
/// read leaves only those lines saying so.
pub fn lines(install: &Install, config: &Path) -> Vec<String> {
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
    let again = "run the installer again on a terminal".to_string();
    let plugin_dir = if cfg!(windows) {
        "herdr-plugin-windows"
    } else {
        "herdr-plugin"
    };

    let mut lines = vec![
        "install: summary".to_string(),
        format!(
            "  binary: {}; to update: loopherd update",
            install.binary.display()
        ),
    ];
    let hooks = install.hooks_file.display();
    lines.push(if install.hooks {
        format!(
            "  hooks: yes, in {hooks}; to remove: loopherd install-hook --remove{settings_flag}"
        )
    } else {
        format!("  hooks: no, in {hooks}; to add: loopherd install-hook{settings_flag}")
    });

    let extras: [(&str, &str, String, String); 5] = [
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
        lines.push(match said {
            Some("yes") => format!("  {label}: yes; to remove: {remove}"),
            Some(said) => format!("  {label}: {said}; to add: {add}"),
            None => format!("  {label}: not offered; to add: {add}"),
        });
    }

    let (limits, revive) = match setup_values(config) {
        Ok(values) => values,
        Err(e) => {
            let unreadable = format!("unreadable ({e:#})");
            (unreadable.clone(), unreadable)
        }
    };
    lines.push(format!(
        "  handoff limits: {limits}; to change: loopherd setup --context"
    ));
    lines.push(format!(
        "  startup revive: {revive}; to change: loopherd setup --revive-on-startup"
    ));
    lines
}

fn setup_values(config: &Path) -> Result<(String, String)> {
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
        format!("limit {limit}, shepherd {shepherd}, window {window}"),
        revive.to_string(),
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
        lines(install, &path)
    }

    /// The one line that starts with `label`, without it.
    fn line(lines: &[String], label: &str) -> String {
        let start = format!("  {label}: ");
        let found: Vec<&str> = lines
            .iter()
            .filter_map(|l| l.strip_prefix(&start))
            .collect();
        assert_eq!(found.len(), 1, "{label}: {lines:#?}");
        found[0].to_string()
    }

    #[test]
    fn the_block_has_one_line_per_choice_in_order() {
        let lines = lines_with(&release(), None);
        let labels: Vec<&str> = lines
            .iter()
            .map(|l| l.split(": ").next().unwrap())
            .collect();
        assert_eq!(
            labels,
            [
                "install",
                "  binary",
                "  hooks",
                "  agent types",
                "  mattpocock-skills plugin",
                "  herdr plugin",
                "  herdr key bindings",
                "  allow rules",
                "  handoff limits",
                "  startup revive",
            ]
        );
        assert_eq!(lines[0], "install: summary");
        assert_eq!(
            line(&lines, "binary"),
            "/bin/loopherd; to update: loopherd update"
        );
    }

    #[test]
    fn hooks_say_how_to_remove_or_add_them() {
        assert_eq!(
            line(&lines_with(&release(), None), "hooks"),
            "yes, in /home/.claude/settings.json; to remove: loopherd install-hook --remove"
        );
        let without = Install {
            hooks: false,
            ..release()
        };
        assert_eq!(
            line(&lines_with(&without, None), "hooks"),
            "no, in /home/.claude/settings.json; to add: loopherd install-hook"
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
            assert_eq!(line(&lines, label), format!("yes; to remove: {remove}"));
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
            "no; to add: run the installer again on a terminal"
        );
        assert_eq!(
            line(&lines, "mattpocock-skills plugin"),
            "skipped; to add: claude plugin install mattpocock-skills@claude-plugins-official"
        );
        let plugin_dir = if cfg!(windows) {
            "herdr-plugin-windows"
        } else {
            "herdr-plugin"
        };
        assert_eq!(
            line(&lines, "herdr plugin"),
            format!(
                "failed; to add: herdr plugin install junderdo/loopherd/{plugin_dir} --ref v1.2.3"
            )
        );
        assert_eq!(
            line(&lines, "herdr key bindings"),
            "partly; to add: loopherd install-herdr-keys"
        );
        assert_eq!(
            line(&lines, "allow rules"),
            "not offered; to add: loopherd install-allows"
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
        assert!(line(&lines, "mattpocock-skills plugin").starts_with("yes; "));
        assert!(line(&lines, "agent types").starts_with("skipped; "));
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
                "yes; to remove: loopherd install-allows --remove"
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
                "loopherd install-hook --settings /cfg/settings.json",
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
            "limit default, shepherd default, window from each model; to change: loopherd setup --context"
        );
        assert_eq!(
            line(&lines, "startup revive"),
            "off; to change: loopherd setup --revive-on-startup"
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
        let lines = super::lines(&release(), &config);
        assert_eq!(
            line(&lines, "handoff limits"),
            "limit 150000, shepherd 250000, window 1000000; to change: loopherd setup --context"
        );
        assert_eq!(
            line(&lines, "startup revive"),
            "on; to change: loopherd setup --revive-on-startup"
        );
    }

    #[test]
    fn an_unreadable_config_is_said_on_setups_lines_alone() {
        let lines = lines_with(&release(), Some("not toml ["));
        assert_eq!(lines.len(), 10);
        for label in ["handoff limits", "startup revive"] {
            let said = line(&lines, label);
            assert!(said.starts_with("unreadable ("), "{said}");
        }
        assert!(line(&lines, "hooks").starts_with("yes, "));
    }
}
