//! `loopherd install-allows`: the shepherd's allow rules for loopherd's routine
//! commands in Claude's user settings (D274), recorded so a later run touches
//! only the rules it added.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value};

use crate::install_hook::{self, Outcome};
use crate::sandbox::LEAD_ROUTINE_COMMANDS;

const SHEPHERD_COMMANDS: [&str; 5] = ["watch", "broker-restart", "lead", "spawn", "shepherd reply"];

/// The commands whose rules this adds: the lead's routine list, then the shepherd's own.
pub fn commands() -> Vec<&'static str> {
    LEAD_ROUTINE_COMMANDS
        .iter()
        .chain(SHEPHERD_COMMANDS.iter())
        .copied()
        .collect()
}

/// Each command's bare and argument-taking rule.
pub fn rules() -> Vec<String> {
    commands()
        .into_iter()
        .flat_map(|command| {
            [
                format!("Bash(loopherd {command})"),
                format!("Bash(loopherd {command} *)"),
            ]
        })
        .collect()
}

/// Whether `settings` allows every rule, whoever added them; false when it
/// is missing or unreadable.
pub fn present(settings: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(settings) else {
        return false;
    };
    let Ok(root) = serde_json::from_str::<serde_json::Value>(&text) else {
        return false;
    };
    let allowed = root["permissions"]["allow"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    rules()
        .iter()
        .all(|rule| allowed.iter().any(|a| a.as_str() == Some(rule)))
}

/// `allows` in loopherd's state dir.
pub fn record_path(state_dir: &Path) -> PathBuf {
    state_dir.join("allows")
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Change {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    /// Rules this would add that the settings already held, which stay the human's.
    pub theirs: Vec<String>,
    pub backup: Option<PathBuf>,
}

/// Adds the rules missing from the settings and records them. On a recorded
/// install it also drops recorded rules no longer in the set, and leaves out a
/// recorded rule the human deleted.
pub fn install(settings: &Path, record: &Path, now: SystemTime) -> Result<Change> {
    let recorded = read_record(record, settings)?.unwrap_or_default();
    let wanted = rules();
    let mut change = Change::default();
    let outcome = install_hook::edit(settings, now, |root| {
        let present = allow_rules(root)?;
        change.removed = recorded
            .iter()
            .filter(|rule| !wanted.contains(rule) && present.contains(rule))
            .cloned()
            .collect();
        for rule in &wanted {
            if recorded.contains(rule) {
                continue;
            }
            match present.contains(rule) {
                true => change.theirs.push(rule.clone()),
                false => change.added.push(rule.clone()),
            }
        }
        rewrite_allow(root, &change.removed, &change.added)
    })?;
    change.backup = backup_of(outcome);
    let kept = recorded.into_iter().filter(|rule| wanted.contains(rule));
    let now_recorded: Vec<String> = kept.chain(change.added.iter().cloned()).collect();
    write_record(record, settings, Some(&now_recorded))?;
    Ok(change)
}

/// [`install`], only where a record says an earlier run took the offer.
pub fn update(settings: &Path, record: &Path, now: SystemTime) -> Result<Option<Change>> {
    match read_record(record, settings)? {
        Some(_) => install(settings, record, now).map(Some),
        None => Ok(None),
    }
}

/// Takes out the rules recorded for these settings that are still in them,
/// then their entry in the record.
pub fn remove(settings: &Path, record: &Path, now: SystemTime) -> Result<Change> {
    let recorded = read_record(record, settings)?.unwrap_or_default();
    let mut change = Change::default();
    if !recorded.is_empty() {
        let outcome = install_hook::edit(settings, now, |root| {
            let present = allow_rules(root)?;
            change.removed = recorded
                .iter()
                .filter(|rule| present.contains(rule))
                .cloned()
                .collect();
            rewrite_allow(root, &change.removed, &[])
        })?;
        change.backup = backup_of(outcome);
    }
    write_record(record, settings, None)?;
    Ok(change)
}

fn backup_of(outcome: Outcome) -> Option<PathBuf> {
    match outcome {
        Outcome::Changed { backup } => backup,
        Outcome::Unchanged => None,
    }
}

fn allow_rules(root: &Map<String, Value>) -> Result<Vec<String>> {
    let Some(permissions) = root.get("permissions") else {
        return Ok(vec![]);
    };
    let Some(permissions) = permissions.as_object() else {
        bail!("permissions in the settings is not an object");
    };
    let Some(allow) = permissions.get("allow") else {
        return Ok(vec![]);
    };
    let Some(allow) = allow.as_array() else {
        bail!("permissions.allow in the settings is not an array");
    };
    Ok(allow
        .iter()
        .filter_map(|rule| rule.as_str().map(str::to_string))
        .collect())
}

/// Leaves the settings as they were when there's nothing to change, so a
/// missing `permissions` isn't created empty.
fn rewrite_allow(root: &mut Map<String, Value>, drop: &[String], add: &[String]) -> Result<()> {
    if drop.is_empty() && add.is_empty() {
        return Ok(());
    }
    let permissions = root
        .entry("permissions")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .context("permissions in the settings is not an object")?;
    let allow = permissions
        .entry("allow")
        .or_insert_with(|| Value::Array(vec![]))
        .as_array_mut()
        .context("permissions.allow in the settings is not an array")?;
    allow.retain(|rule| !rule.as_str().is_some_and(|r| drop.iter().any(|d| d == r)));
    allow.extend(add.iter().cloned().map(Value::String));
    Ok(())
}

/// The settings file a path names, spelled one way however it's given, so
/// each settings file keeps its own entry in the record.
fn settings_key(settings: &Path) -> Result<String> {
    let file = std::path::absolute(install_hook::through_symlinks(settings)?)
        .with_context(|| format!("resolve {}", settings.display()))?;
    let resolved = file.ancestors().skip(1).find_map(|dir| {
        let real = fs::canonicalize(dir).ok()?;
        Some(real.join(file.strip_prefix(dir).ok()?))
    });
    Ok(resolved.unwrap_or(file).to_string_lossy().into_owned())
}

/// Each settings file's recorded rules, keyed by [`settings_key`].
fn read_entries(record: &Path) -> Result<Map<String, Value>> {
    let text = match fs::read_to_string(record) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) => return Err(e).with_context(|| format!("read {}", record.display())),
    };
    match serde_json::from_str(&text) {
        Ok(Value::Object(entries)) => Ok(entries),
        _ => bail!(
            "{} is not loopherd's record of allow rules",
            record.display()
        ),
    }
}

/// The rules recorded for `settings`; `None` when no run has recorded any there.
fn read_record(record: &Path, settings: &Path) -> Result<Option<Vec<String>>> {
    let key = settings_key(settings)?;
    let Some(rules) = read_entries(record)?.remove(&key) else {
        return Ok(None);
    };
    serde_json::from_value(rules)
        .map(Some)
        .with_context(|| format!("read {}'s entry in {}", key, record.display()))
}

/// Sets `settings`' entry, or with `None` drops it, removing the record once
/// it's empty. An empty entry is kept: it still says the offer was taken.
fn write_record(record: &Path, settings: &Path, rules: Option<&[String]>) -> Result<()> {
    let key = settings_key(settings)?;
    let mut entries = read_entries(record)?;
    match rules {
        Some(rules) => entries.insert(key, rules.into()),
        None => entries.remove(&key),
    };
    if entries.is_empty() {
        return match fs::remove_file(record) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(e).with_context(|| format!("remove {}", record.display()))
            }
            _ => Ok(()),
        };
    }
    let mut bytes = serde_json::to_vec_pretty(&Value::Object(entries))?;
    bytes.push(b'\n');
    install_hook::write_atomically(record, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Files {
        dir: tempfile::TempDir,
    }

    impl Files {
        fn new() -> Files {
            Files {
                dir: tempfile::tempdir().unwrap(),
            }
        }

        fn settings(&self) -> PathBuf {
            self.dir.path().join("claude/settings.json")
        }

        fn record(&self) -> PathBuf {
            record_path(&self.dir.path().join("state/loopherd"))
        }

        fn write_settings(&self, value: Value) {
            fs::create_dir_all(self.settings().parent().unwrap()).unwrap();
            fs::write(self.settings(), value.to_string()).unwrap();
        }

        fn allow(&self) -> Vec<String> {
            let text = fs::read_to_string(self.settings()).unwrap();
            let value: Value = serde_json::from_str(&text).unwrap();
            serde_json::from_value(value["permissions"]["allow"].clone()).unwrap_or_default()
        }

        fn recorded(&self) -> Option<Vec<String>> {
            read_record(&self.record(), &self.settings()).unwrap()
        }

        fn install(&self) -> Change {
            install(&self.settings(), &self.record(), SystemTime::now()).unwrap()
        }
    }

    fn feed() -> String {
        "Bash(loopherd feed *)".to_string()
    }

    #[test]
    fn the_set_is_the_leads_list_plus_the_shepherds_commands_in_both_forms() {
        let rules = rules();
        for command in [
            "feed",
            "herd get",
            "--skill",
            "watch",
            "broker-restart",
            "lead",
            "spawn",
        ] {
            assert!(
                rules.contains(&format!("Bash(loopherd {command})")),
                "{command}"
            );
            assert!(
                rules.contains(&format!("Bash(loopherd {command} *)")),
                "{command}"
            );
        }
        assert_eq!(rules.len(), 2 * (LEAD_ROUTINE_COMMANDS.len() + 5));
        for command in [
            "pause",
            "resume",
            "herd set",
            "config set",
            "update",
            "init",
        ] {
            assert!(!rules.iter().any(|r| r.contains(command)), "{command}");
        }
    }

    #[test]
    fn adds_every_rule_records_them_and_writes_no_deny_rules() {
        let files = Files::new();
        files.write_settings(json!({"permissions": {"allow": ["Read"]}, "model": "x"}));

        let change = files.install();

        let mut expected = vec!["Read".to_string()];
        expected.extend(rules());
        assert_eq!(files.allow(), expected);
        assert_eq!(change.added, rules());
        assert_eq!(files.recorded(), Some(rules()));
        let text = fs::read_to_string(files.settings()).unwrap();
        assert!(!text.contains("deny"), "{text}");
        assert!(change.backup.is_some());
    }

    #[test]
    fn backs_up_the_settings_before_changing_them() {
        let files = Files::new();
        files.write_settings(json!({"model": "x"}));
        let before = fs::read_to_string(files.settings()).unwrap();

        let change = files.install();

        assert_eq!(fs::read_to_string(change.backup.unwrap()).unwrap(), before);
    }

    #[test]
    fn a_missing_settings_file_is_created() {
        let files = Files::new();

        files.install();

        assert_eq!(files.allow(), rules());
    }

    #[test]
    fn a_rule_already_there_is_the_humans_not_added_or_recorded() {
        let files = Files::new();
        files.write_settings(json!({"permissions": {"allow": [feed()]}}));

        let change = files.install();

        assert_eq!(files.allow().iter().filter(|r| **r == feed()).count(), 1);
        assert_eq!(change.theirs, vec![feed()]);
        assert!(!files.recorded().unwrap().contains(&feed()));
    }

    #[test]
    fn remove_leaves_the_humans_rule() {
        let files = Files::new();
        files.write_settings(json!({"permissions": {"allow": ["Read", feed()]}}));
        files.install();

        remove(&files.settings(), &files.record(), SystemTime::now()).unwrap();

        assert_eq!(files.allow(), vec!["Read".to_string(), feed()]);
        assert_eq!(files.recorded(), None);
    }

    #[test]
    fn a_rerun_changes_nothing() {
        let files = Files::new();
        files.install();
        let before = fs::read_to_string(files.settings()).unwrap();

        let change = files.install();

        assert_eq!(change, Change::default());
        assert_eq!(fs::read_to_string(files.settings()).unwrap(), before);
    }

    #[test]
    fn a_rerun_adds_new_rules_and_drops_recorded_ones_left_out_of_the_set() {
        let files = Files::new();
        let old = "Bash(loopherd gone)".to_string();
        let mut allow = vec![old.clone()];
        allow.extend(rules().into_iter().filter(|r| *r != feed()));
        files.write_settings(json!({"permissions": {"allow": allow}}));
        write_record(&files.record(), &files.settings(), Some(&allow)).unwrap();

        let change = files.install();

        assert_eq!(change.added, vec![feed()]);
        assert_eq!(change.removed, vec![old.clone()]);
        assert!(!files.allow().contains(&old));
        assert!(files.allow().contains(&feed()));
        let recorded = files.recorded().unwrap();
        assert!(recorded.contains(&feed()) && !recorded.contains(&old));
    }

    #[test]
    fn a_recorded_rule_the_human_deleted_stays_deleted() {
        let files = Files::new();
        files.install();
        let allow: Vec<String> = files.allow().into_iter().filter(|r| *r != feed()).collect();
        files.write_settings(json!({"permissions": {"allow": allow}}));

        let change = files.install();

        assert_eq!(change, Change::default());
        assert!(!files.allow().contains(&feed()));
    }

    #[test]
    fn update_without_a_record_changes_nothing() {
        let files = Files::new();
        files.write_settings(json!({"model": "x"}));

        let change = update(&files.settings(), &files.record(), SystemTime::now()).unwrap();

        assert_eq!(change, None);
        assert_eq!(files.allow(), Vec::<String>::new());
        assert_eq!(files.recorded(), None);
    }

    #[test]
    fn an_install_where_every_rule_was_already_there_still_records_the_offer() {
        let files = Files::new();
        files.write_settings(json!({"permissions": {"allow": rules()}}));

        files.install();

        assert_eq!(files.recorded(), Some(vec![]));
        assert!(
            update(&files.settings(), &files.record(), SystemTime::now())
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn remove_takes_out_only_recorded_rules_still_present() {
        let files = Files::new();
        files.install();
        let mut allow: Vec<String> = files.allow().into_iter().filter(|r| *r != feed()).collect();
        allow.push("Read".into());
        files.write_settings(json!({"permissions": {"allow": allow}}));

        let change = remove(&files.settings(), &files.record(), SystemTime::now()).unwrap();

        assert_eq!(files.allow(), vec!["Read".to_string()]);
        assert!(!change.removed.contains(&feed()));
        assert_eq!(change.removed.len(), rules().len() - 1);
    }

    #[test]
    fn remove_without_a_record_leaves_the_settings_alone() {
        let files = Files::new();
        files.write_settings(json!({"permissions": {"allow": rules()}}));

        let change = remove(&files.settings(), &files.record(), SystemTime::now()).unwrap();

        assert_eq!(change, Change::default());
        assert_eq!(files.allow(), rules());
    }

    #[test]
    fn an_allow_that_is_not_an_array_is_refused_and_left_unchanged() {
        let files = Files::new();
        files.write_settings(json!({"permissions": {"allow": "Read"}}));
        let before = fs::read_to_string(files.settings()).unwrap();

        let err = install(&files.settings(), &files.record(), SystemTime::now()).unwrap_err();

        assert!(format!("{err:#}").contains("not an array"), "{err:#}");
        assert_eq!(fs::read_to_string(files.settings()).unwrap(), before);
        assert_eq!(files.recorded(), None);
    }

    #[test]
    fn each_settings_file_keeps_its_own_record() {
        let files = Files::new();
        let other = files.dir.path().join("other/settings.json");
        files.write_settings(json!({"permissions": {"allow": [feed()]}}));
        install(&other, &files.record(), SystemTime::now()).unwrap();

        let change = files.install();
        remove(&files.settings(), &files.record(), SystemTime::now()).unwrap();

        assert_eq!(change.theirs, vec![feed()]);
        assert_eq!(files.allow(), vec![feed()]);
        assert_eq!(read_record(&files.record(), &other).unwrap(), Some(rules()));
    }

    #[test]
    fn removing_one_settings_files_rules_leaves_anothers_tracked() {
        let files = Files::new();
        let other = files.dir.path().join("other/settings.json");
        files.install();
        install(&other, &files.record(), SystemTime::now()).unwrap();

        remove(&other, &files.record(), SystemTime::now()).unwrap();
        remove(&files.settings(), &files.record(), SystemTime::now()).unwrap();

        assert_eq!(files.allow(), Vec::<String>::new());
        assert!(!files.record().exists());
    }

    #[test]
    fn another_spelling_of_the_same_settings_file_finds_its_record() {
        let files = Files::new();
        files.install();
        let spelled = files.dir.path().join("claude/../claude/settings.json");

        remove(&spelled, &files.record(), SystemTime::now()).unwrap();

        assert_eq!(files.allow(), Vec::<String>::new());
    }
}
