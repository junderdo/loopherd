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
