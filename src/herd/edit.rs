//! `loopherd herd get|set|unset`: read and edit one value in a herd file,
//! keeping its comments and layout.

use std::path::Path;

use anyhow::{Context, Result, bail};
use toml_edit::{DocumentMut, Item, Key, Table, TableLike, Value};

use super::{
    CredentialsRefusal, Fix, HerdFile, NEW_CARDS, Paths, check, lead_defaults_or_off, one_default,
    one_new_tasks, other_defaults, rename_new_cards,
};
use crate::authority::{Backed, Backups};
use crate::line_ending;

/// The value at dotted `key` in `herd`'s file, as TOML; an error when unset.
pub fn get(paths: &Paths, herd: &str, key: &str) -> Result<String> {
    let herds = &*paths.definitions;
    let mut doc = parse(&herds.read(herd)?, &herds.location(herd)?)?;
    let keys = parse_key(key)?;
    as_new_tasks(&mut doc, &keys)?;
    let mut item = doc.as_item();
    for k in &keys {
        item = match item.as_table_like().and_then(|t| t.get(k.get())) {
            Some(item) => item,
            None => bail!("{key} is not set in {herd}"),
        };
    }
    let mut value = item
        .clone()
        .into_value()
        .map_err(|_| anyhow::anyhow!("{key} has no TOML value"))?;
    value.decor_mut().clear();
    Ok(value.to_string())
}

/// Sets dotted `key` in `herd`'s file to `value`, parsed as a TOML value,
/// creating missing tables.
pub fn set(paths: &Paths, herd: &str, key: &str, value: &str) -> Result<()> {
    let keys = parse_key(key)?;
    let (last, parents) = keys.split_last().context("empty key")?;
    let parsed = value.parse::<Value>();
    // A shepherd's name is a plain word, so it may go unquoted, even one TOML reads as a scalar.
    let word = key == "shepherd"
        && match &parsed {
            Ok(v) => v.is_bool() || v.is_integer() || v.is_float(),
            Err(_) => true,
        };
    let mut value: Value = match parsed {
        _ if word => Value::from(value),
        Ok(value) => value,
        Err(e) => {
            return Err(e).with_context(|| format!("{value} is not a TOML value; quote a string"));
        }
    };
    edit(paths, herd, None, |doc| {
        as_new_tasks(doc, &keys)?;
        let mut table = doc.as_table_mut() as &mut dyn TableLike;
        for k in parents {
            let item = table.entry_format(k).or_insert_with(|| {
                let mut new = Table::new();
                new.set_implicit(true);
                Item::Table(new)
            });
            table = match item.as_table_like_mut() {
                Some(t) => t,
                None => bail!("{} is not a table", k.get()),
            };
        }
        match table.get_mut(last.get()).and_then(Item::as_value_mut) {
            Some(old) => {
                *value.decor_mut() = old.decor().clone();
                *old = value;
            }
            None => {
                table.insert(last.get(), Item::Value(value));
            }
        }
        Ok(true)
    })?;
    Ok(())
}

/// Removes dotted `key` from `herd`'s file; false, writing nothing, when it
/// isn't set.
pub fn unset(paths: &Paths, herd: &str, key: &str) -> Result<bool> {
    let keys = parse_key(key)?;
    let (last, parents) = keys.split_last().context("empty key")?;
    edit(paths, herd, None, |doc| {
        as_new_tasks(doc, &keys)?;
        let mut table = Some(doc.as_table_mut() as &mut dyn TableLike);
        for k in parents {
            table = table
                .and_then(|t| t.get_mut(k.get()))
                .and_then(Item::as_table_like_mut);
        }
        Ok(table.and_then(|t| t.remove(last.get())).is_some())
    })
}

/// Replaces `herd`'s file, which reads `was`, with `now` in its own line
/// ending, once that passes the checks `loopherd herds` makes; refuses a file
/// changed since it read `was`.
pub fn rewrite(paths: &Paths, herd: &str, was: &str, now: &str) -> Result<()> {
    paths.definitions.update(
        herd,
        Box::new(|original, file| {
            if original != was {
                bail!("{} changed while init asked; run it again", file.display());
            }
            checked(paths, herd, file, original, now).map(Some)
        }),
    )?;
    Ok(())
}

/// Applies `change` to `herd`'s definition under its lock and, when it
/// returns true, replaces the definition with the result, once that passes
/// the checks `loopherd herds` makes. Given `backups`, the definition is
/// backed up only once the result passes, so a refused change leaves none.
pub(super) fn edit(
    paths: &Paths,
    herd: &str,
    backups: Option<&mut Backups>,
    change: impl FnOnce(&mut DocumentMut) -> Result<bool>,
) -> Result<bool> {
    paths.definitions.update(
        herd,
        Box::new(|original, file| {
            let mut doc = parse(original, file)?;
            if !change(&mut doc)? {
                return Ok(None);
            }
            let text = checked(paths, herd, file, original, &doc.to_string())?;
            if let Some(backups) = backups {
                paths
                    .definitions
                    .back_up(Backed::Definition(herd), backups)?;
            }
            Ok(Some(text))
        }),
    )
}

/// `text` in the line ending of `original`, which `file` held, once it
/// passes the checks `loopherd herds` makes.
fn checked(paths: &Paths, herd: &str, file: &Path, original: &str, text: &str) -> Result<String> {
    let text = line_ending::restore(original, text);
    check_edit(paths, herd, original, &text)
        .and_then(|parsed| introduces_no_second_default(paths, herd, original, &parsed))
        .with_context(|| format!("refused, {} is unchanged", file.display()))?;
    Ok(text)
}

/// Refuses an edit that makes `herd` conflict with a default herd `original`
/// didn't: a conflict already there isn't the edit's to block.
fn introduces_no_second_default(
    paths: &Paths,
    herd: &str,
    original: &str,
    edited: &HerdFile,
) -> Result<()> {
    let before = match toml::from_str::<HerdFile>(original) {
        Ok(was) => other_defaults(paths, herd, &was)?,
        Err(_) => vec![],
    };
    let after = other_defaults(paths, herd, edited)?;
    match after.iter().all(|other| before.contains(other)) {
        true => Ok(()),
        false => one_default(paths, herd, edited),
    }
}

/// `check` of `text`, an edit of `original`. A credentials refusal says what
/// the edit must leave, unless `original` already broke the same rule: then
/// only commands that fix the file as it stands can clear it.
fn check_edit(paths: &Paths, herd: &str, original: &str, text: &str) -> Result<HerdFile> {
    let defaults = lead_defaults_or_off(paths);
    let refusal =
        match check(herd, text, paths, &defaults).map_err(|e| e.downcast::<CredentialsRefusal>()) {
            Ok(parsed) => return Ok(parsed),
            Err(Err(other)) => return Err(other),
            Err(Ok(refusal)) => refusal,
        };
    let already = toml::from_str::<HerdFile>(original).is_ok_and(|was| {
        was.broken_credentials_rules(&defaults)
            .iter()
            .any(|rule| rule.same_as(refusal.rule))
    });
    let fix = if already { Fix::Commands } else { Fix::Edit };
    Err(CredentialsRefusal { fix, ..refusal }.into())
}

fn parse(text: &str, file: &Path) -> Result<DocumentMut> {
    text.parse::<DocumentMut>()
        .with_context(|| file.display().to_string())
}

/// For `lead.new_tasks`, renames `doc`'s `lead.new_cards` first, so the
/// edit lands on the one switch rather than beside it; refuses a `[lead]`
/// that sets both.
fn as_new_tasks(doc: &mut DocumentMut, keys: &[Key]) -> Result<()> {
    if !matches!(keys, [lead, switch] if lead.get() == "lead" && switch.get() == "new_tasks") {
        return Ok(());
    }
    one_new_tasks(&doc.to_string(), "lead")?;
    if let Some(lead) = doc.get_mut("lead").and_then(Item::as_table_like_mut) {
        rename_new_cards(lead);
    }
    Ok(())
}

/// Dotted `key`, with `lead.new_cards` read as `lead.new_tasks`.
fn parse_key(key: &str) -> Result<Vec<Key>> {
    let mut keys = Key::parse(key).with_context(|| format!("{key:?} is not a dotted key"))?;
    if let [lead, switch] = keys.as_mut_slice()
        && lead.get() == "lead"
        && switch.get() == NEW_CARDS
    {
        *switch = Key::new("new_tasks");
    }
    Ok(keys)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::herd::Paths;
    use std::fs;
    use std::path::PathBuf;

    const HERD: &str = r#"# the routed herd
repo = "/src/repo"

[queue]
template = "card"
source = "scripts/trello ready"
max = 2 # slots

[template.card]
params = ["key"]
prompt = "work {key}"
args = ["--model", "opus"]

[lead]
prompt = "lead {herd}"
merge = false
"#;

    fn herds(text: &str) -> (tempfile::TempDir, Paths) {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        fs::create_dir(paths.herds_dir()).unwrap();
        fs::write(paths.herds_dir().join("h.toml"), text).unwrap();
        (dir, paths)
    }

    #[test]
    fn get_prints_a_value_as_toml() {
        let (_dir, paths) = herds(HERD);
        assert_eq!(get(&paths, "h", "queue.max").unwrap(), "2");
        assert_eq!(get(&paths, "h", "repo").unwrap(), "\"/src/repo\"");
        assert_eq!(
            get(&paths, "h", "template.card.args").unwrap(),
            "[\"--model\", \"opus\"]"
        );
        assert_eq!(get(&paths, "h", "lead.merge").unwrap(), "false");
    }

    #[test]
    fn get_of_a_missing_key_fails_naming_it() {
        let (_dir, paths) = herds(HERD);
        for key in ["workspace", "lead.install", "template.pr.args", "repo.x"] {
            let err = get(&paths, "h", key).unwrap_err().to_string();
            assert_eq!(err, format!("{key} is not set in h"));
        }
    }

    #[test]
    fn get_of_a_table_prints_it_inline() {
        let (_dir, paths) = herds(HERD);
        assert_eq!(
            get(&paths, "h", "lead").unwrap(),
            "{ prompt = \"lead {herd}\", merge = false }"
        );
    }

    fn text(paths: &Paths) -> String {
        fs::read_to_string(paths.herds_dir().join("h.toml")).unwrap()
    }

    #[test]
    fn set_changes_one_value_and_keeps_the_rest_of_the_file() {
        let (_dir, paths) = herds(HERD);
        set(&paths, "h", "queue.max", "3").unwrap();
        set(&paths, "h", "lead.merge", "true").unwrap();
        set(
            &paths,
            "h",
            "template.card.args",
            r#"["--model", "sonnet"]"#,
        )
        .unwrap();
        assert_eq!(
            text(&paths),
            HERD.replace("max = 2 # slots", "max = 3 # slots")
                .replace("merge = false", "merge = true")
                .replace(r#""opus""#, r#""sonnet""#)
        );
    }

    #[test]
    fn new_cards_and_new_tasks_name_one_lead_switch_written_as_new_tasks() {
        let (_dir, paths) = herds(HERD);
        set(&paths, "h", "lead.new_cards", "true").unwrap();
        assert_eq!(
            text(&paths),
            HERD.replace("merge = false", "merge = false\nnew_tasks = true")
        );
        assert_eq!(get(&paths, "h", "lead.new_cards").unwrap(), "true");
        assert!(unset(&paths, "h", "lead.new_cards").unwrap());
        assert_eq!(text(&paths), HERD);

        let old = HERD.replace("merge = false", "new_cards = false # mine\nmerge = false");
        let (_dir, paths) = herds(&old);
        assert_eq!(get(&paths, "h", "lead.new_tasks").unwrap(), "false");
        set(&paths, "h", "lead.new_tasks", "true").unwrap();
        assert_eq!(
            text(&paths),
            old.replace("new_cards = false", "new_tasks = true")
        );

        let (_dir, paths) = herds(&old);
        assert!(unset(&paths, "h", "lead.new_tasks").unwrap());
        assert_eq!(text(&paths), HERD);
    }

    #[test]
    fn a_lead_setting_new_tasks_and_new_cards_refuses_their_edit_and_keeps_both() {
        let both = HERD.replace(
            "merge = false",
            "new_tasks = false\nnew_cards = true\nmerge = false",
        );
        let (_dir, paths) = herds(&both);
        for key in ["lead.new_tasks", "lead.new_cards"] {
            let err = format!("{:#}", set(&paths, "h", key, "true").unwrap_err());
            assert!(err.contains("set one of new_tasks and new_cards"), "{err}");
            let err = format!("{:#}", unset(&paths, "h", key).unwrap_err());
            assert!(err.contains("set one of new_tasks and new_cards"), "{err}");
        }
        assert_eq!(text(&paths), both);
    }

    #[test]
    fn set_writes_a_leads_review_rounds() {
        let (_dir, paths) = herds(HERD);
        set(&paths, "h", "lead.review_rounds", "5").unwrap();
        assert_eq!(get(&paths, "h", "lead.review_rounds").unwrap(), "5");
        assert_eq!(
            crate::herd::lead_config(&paths, "h").unwrap().review_rounds,
            5
        );
    }

    #[test]
    fn set_and_unset_take_a_leads_regate_rounds_zero_included() {
        let (_dir, paths) = herds(HERD);
        let rounds = || crate::herd::lead_regate_rounds(&paths, "h").unwrap();
        set(&paths, "h", "lead.regate_rounds", "0").unwrap();
        assert_eq!(get(&paths, "h", "lead.regate_rounds").unwrap(), "0");
        assert_eq!(rounds(), 0);

        let config = crate::herd::config_file(&paths);
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        fs::write(&config, "[lead_defaults\n").unwrap();
        assert_eq!(rounds(), 0, "the herd file's own value, config.toml broken");
        fs::remove_file(&config).unwrap();

        assert!(unset(&paths, "h", "lead.regate_rounds").unwrap());
        assert_eq!(rounds(), crate::herd::DEFAULT_REGATE_ROUNDS);
        let err = set(&paths, "h", "lead.regate_rounds", "-1").unwrap_err();
        assert!(format!("{err:#}").contains("regate_rounds"), "{err:#}");
    }

    #[test]
    fn set_creates_missing_tables() {
        let (_dir, paths) = herds("repo = \"/r\"\n");
        set(&paths, "h", "lead.prompt", "\"lead {herd}\"").unwrap();
        assert_eq!(
            text(&paths),
            "repo = \"/r\"\n\n[lead]\nprompt = \"lead {herd}\"\n"
        );
    }

    #[test]
    fn set_refuses_a_result_herds_would_call_invalid_and_leaves_the_file() {
        let (_dir, paths) = herds(HERD);
        for (key, value, expected) in [
            ("queue.max", "0", "queue: max must be at least 1, got 0"),
            ("max", "3", "unknown field `max`"),
            (
                "template.card.prompt",
                "\"hi {nmae}\"",
                "template card: prompt: unknown placeholder {nmae}",
            ),
            (
                "lead.prompt_file",
                "\"missing.md\"",
                "lead: set one of prompt and prompt_file, not both",
            ),
            ("lead.review_rounds", "0", "review_rounds"),
            ("lead.review_rounds", "-2", "review_rounds"),
            ("queue.max", "three", "three is not a TOML value"),
            ("repo.x", "1", "repo is not a table"),
        ] {
            let err = format!("{:#}", set(&paths, "h", key, value).unwrap_err());
            assert!(err.contains(expected), "{key} = {value}: {err}");
            assert_eq!(text(&paths), HERD, "{key} = {value}");
        }
    }

    #[test]
    fn set_refuses_a_second_default_on_the_repo_and_unset_clears_one() {
        let (_dir, paths) = herds(HERD);
        let other = "default = true\nrepo = \"/src/repo\"\n";
        fs::write(paths.herds_dir().join("other.toml"), other).unwrap();

        let err = format!("{:#}", set(&paths, "h", "default", "true").unwrap_err());

        assert!(
            err.contains("default: herd other also sets default = true for repo /src/repo"),
            "{err}"
        );
        assert_eq!(text(&paths), HERD);
        fs::write(
            paths.herds_dir().join("h.toml"),
            format!("default = true\n{HERD}"),
        )
        .unwrap();
        set(&paths, "h", "default", "false").unwrap();
    }

    #[test]
    fn set_of_another_key_on_a_herd_already_a_second_default_goes_through() {
        let (_dir, paths) = herds(&format!("default = true\n{HERD}"));
        let other = "default = true\nrepo = \"/src/repo\"\n";
        fs::write(paths.herds_dir().join("other.toml"), other).unwrap();

        set(&paths, "h", "queue.max", "3").unwrap();

        assert!(text(&paths).contains("max = 3"), "{}", text(&paths));
    }

    #[test]
    fn set_refuses_moving_a_herd_already_a_second_default_onto_another_repos_default() {
        let conflicting = format!("default = true\n{HERD}");
        let (_dir, paths) = herds(&conflicting);
        for (name, repo) in [("a", "/src/repo"), ("c", "/src/other")] {
            let other = format!("default = true\nrepo = {repo:?}\n");
            fs::write(paths.herds_dir().join(format!("{name}.toml")), other).unwrap();
        }

        let err = format!(
            "{:#}",
            set(&paths, "h", "repo", "\"/src/other\"").unwrap_err()
        );

        assert!(
            err.contains("default: herd c also sets default = true for repo /src/other"),
            "{err}"
        );
        assert_eq!(text(&paths), conflicting);
        set(&paths, "h", "repo", "\"/src/free\"").unwrap();
    }

    #[test]
    fn set_names_a_herds_shepherd_bare_or_quoted_and_unset_returns_it_to_the_default() {
        let (_dir, paths) = herds("repo = \"/src/repo\"\n");

        set(&paths, "h", "shepherd", "caelum").unwrap();
        assert_eq!(
            text(&paths),
            "repo = \"/src/repo\"\nshepherd = \"caelum\"\n"
        );
        set(&paths, "h", "shepherd", "\"cards\"").unwrap();
        assert_eq!(text(&paths), "repo = \"/src/repo\"\nshepherd = \"cards\"\n");
        for word in ["true", "7", "nan"] {
            set(&paths, "h", "shepherd", word).unwrap();
            let expected = format!("repo = \"/src/repo\"\nshepherd = \"{word}\"\n");
            assert_eq!(text(&paths), expected);
        }

        assert!(unset(&paths, "h", "shepherd").unwrap());
        assert_eq!(text(&paths), "repo = \"/src/repo\"\n");
    }

    #[test]
    fn set_refuses_a_shepherd_name_that_cant_name_a_herdr_agent() {
        let (_dir, paths) = herds("repo = \"/src/repo\"\n");
        for (value, expected) in [
            ("Caelum", "shepherd-<name> must match [a-z][a-z0-9_-]{0,31}"),
            (
                "a-name-longer-than-23-chars",
                "at most 23 of a-z, 0-9, _ and -",
            ),
            ("\"\"", "at most 23 of a-z, 0-9, _ and -"),
            ("shepherd", "the default shepherd is the unset key"),
            ("shepherd-x", "name it without the shepherd- prefix"),
            ("[1]", "invalid type"),
        ] {
            let err = format!("{:#}", set(&paths, "h", "shepherd", value).unwrap_err());
            assert!(err.contains(expected), "{value}: {err}");
            assert_eq!(text(&paths), "repo = \"/src/repo\"\n", "{value}");
        }
    }

    const CREDENTIALS_HERD: &str = r#"repo = "/src/repo"

[lead]
prompt = "lead {herd}"
merge = false
merge_guard = "credentials"

[worker]
sandbox = "require"
"#;

    #[test]
    fn set_refuses_opening_every_socket_to_a_credentials_lead_with_advice_for_the_edit() {
        let (_dir, paths) = herds(CREDENTIALS_HERD);
        for table in ["lead", "worker"] {
            let key = format!("{table}.unix_sockets");
            let err = format!("{:#}", set(&paths, "h", &key, "\"all\"").unwrap_err());
            assert!(err.contains("is unchanged"), "{err}");
            assert!(
                err.contains(&format!(
                    "each of which acts as you; make the edit leave lead.merge = true, or only \
                     one of {table}.unix_sockets = \"all\" and lead.merge_guard = \
                     \"credentials\""
                )),
                "{err}"
            );
            assert!(!err.contains("run loopherd"), "{err}");
            assert_eq!(text(&paths), CREDENTIALS_HERD, "{key}");
        }
    }

    #[test]
    fn set_refuses_guarding_credentials_with_every_socket_open_with_advice_for_the_edit() {
        let open =
            CREDENTIALS_HERD.replace("merge_guard = \"credentials\"", "unix_sockets = \"all\"");
        let (_dir, paths) = herds(&open);
        let err = format!(
            "{:#}",
            set(&paths, "h", "lead.merge_guard", "\"credentials\"").unwrap_err()
        );
        assert!(
            err.contains(
                "make the edit leave lead.merge = true, or only one of lead.unix_sockets = \
                 \"all\" and lead.merge_guard = \"credentials\""
            ),
            "{err}"
        );
        assert!(!err.contains("run loopherd"), "{err}");
        assert_eq!(text(&paths), open);
    }

    #[test]
    fn set_refuses_unrequiring_a_credentials_herds_worker_sandbox_with_advice_for_the_edit() {
        let (_dir, paths) = herds(CREDENTIALS_HERD);
        let err = format!(
            "{:#}",
            set(&paths, "h", "worker.sandbox", "\"prefer\"").unwrap_err()
        );
        assert!(
            err.contains(
                "[worker] sandbox is \"prefer\", not \"require\"; make the edit leave \
                 lead.merge = true, or worker.sandbox = \"require\" while lead.merge_guard is \
                 \"credentials\""
            ),
            "{err}"
        );
        assert!(!err.contains("run loopherd"), "{err}");
        assert_eq!(text(&paths), CREDENTIALS_HERD);
    }

    #[test]
    fn set_refuses_turning_merge_off_beside_the_pair_with_advice_naming_merge() {
        let paired = CREDENTIALS_HERD.replace(
            "merge = false\nmerge_guard = \"credentials\"",
            "merge = true\nmerge_guard = \"credentials\"\nunix_sockets = \"all\"",
        );
        let (_dir, paths) = herds(&paired);
        let refusals = [
            set(&paths, "h", "lead.merge", "false").unwrap_err(),
            unset(&paths, "h", "lead.merge").unwrap_err(),
        ];
        for err in refusals {
            let err = format!("{err:#}");
            assert!(
                err.contains(
                    "make the edit leave lead.merge = true, or only one of lead.unix_sockets = \
                     \"all\" and lead.merge_guard = \"credentials\""
                ),
                "{err}"
            );
            assert_eq!(text(&paths), paired);
        }
    }

    #[test]
    fn an_unrelated_set_on_an_already_invalid_credentials_herd_gives_the_files_fix() {
        let paired = CREDENTIALS_HERD.replace(
            "merge_guard = \"credentials\"",
            "merge_guard = \"credentials\"\nunix_sockets = \"all\"",
        );
        let unrequired = CREDENTIALS_HERD.replace("\n[worker]\nsandbox = \"require\"\n", "");
        let worker_open = format!("{CREDENTIALS_HERD}unix_sockets = \"all\"\n");
        for (file, fix) in [
            (paired, "run loopherd herd unset h lead.unix_sockets"),
            (worker_open, "run loopherd herd unset h worker.unix_sockets"),
            (
                unrequired,
                "run loopherd herd set h worker.sandbox '\"require\"'",
            ),
        ] {
            let (_dir, paths) = herds(&file);
            let err = format!(
                "{:#}",
                set(&paths, "h", "lead.prompt", "\"x {herd}\"").unwrap_err()
            );
            assert!(err.contains(fix), "{err}");
            assert!(!err.contains("make the edit"), "{err}");
            assert_eq!(text(&paths), file);
        }
    }

    #[test]
    fn clearing_one_broken_credentials_rule_gives_the_files_fix_for_another_it_already_broke() {
        let open_and_unrequired = CREDENTIALS_HERD
            .replace("\n[worker]\nsandbox = \"require\"\n", "")
            + "unix_sockets = \"all\"\n";
        let (_dir, paths) = herds(&open_and_unrequired);
        let err = format!("{:#}", unset(&paths, "h", "lead.unix_sockets").unwrap_err());
        assert!(
            err.contains("run loopherd herd set h worker.sandbox '\"require\"'"),
            "{err}"
        );
        assert!(!err.contains("make the edit"), "{err}");
        assert_eq!(text(&paths), open_and_unrequired);
    }

    #[test]
    fn clearing_an_unrelated_error_gives_the_files_fix_for_a_credentials_rule_it_already_broke() {
        let open = CREDENTIALS_HERD.replace(
            "merge_guard = \"credentials\"",
            "merge_guard = \"credentials\"\nunix_sockets = \"all\"",
        );
        let duplicated = open.replace(
            "\n[worker]",
            "mcp_servers = [\"github\", \"github\"]\n\n[worker]",
        );
        let stalled = format!("stalled_after = 0\n{open}");
        for (file, key, value) in [
            (duplicated, "lead.mcp_servers", "[\"github\"]"),
            (stalled, "stalled_after", "5"),
        ] {
            let (_dir, paths) = herds(&file);
            let err = format!("{:#}", set(&paths, "h", key, value).unwrap_err());
            assert!(
                err.contains("run loopherd herd unset h lead.unix_sockets"),
                "{key}: {err}"
            );
            assert!(!err.contains("make the edit"), "{key}: {err}");
            assert_eq!(text(&paths), file);
        }
    }

    #[test]
    fn breaking_a_credentials_rule_beside_a_different_broken_one_gives_advice_for_the_edit() {
        let unrequired = CREDENTIALS_HERD.replace("\"require\"", "\"prefer\"");
        let (_dir, paths) = herds(&unrequired);
        let err = format!(
            "{:#}",
            set(&paths, "h", "worker.unix_sockets", "\"all\"").unwrap_err()
        );
        assert!(
            err.contains(
                "make the edit leave lead.merge = true, or only one of worker.unix_sockets = \
                 \"all\" and lead.merge_guard = \"credentials\""
            ),
            "{err}"
        );
        assert!(!err.contains("run loopherd"), "{err}");
        assert_eq!(text(&paths), unrequired);
    }

    #[test]
    fn a_credentials_refusal_on_a_herd_invalid_for_another_reason_gives_advice_for_the_edit() {
        let duplicated = format!("{CREDENTIALS_HERD}mcp_servers = [\"github\", \"github\"]\n");
        let (_dir, paths) = herds(&duplicated);
        let err = format!(
            "{:#}",
            set(&paths, "h", "lead.unix_sockets", "\"all\"").unwrap_err()
        );
        assert!(
            err.contains(
                "make the edit leave lead.merge = true, or only one of lead.unix_sockets = \
                 \"all\" and lead.merge_guard = \"credentials\""
            ),
            "{err}"
        );
        assert!(!err.contains("run loopherd herd unset"), "{err}");
        assert_eq!(text(&paths), duplicated);
    }

    #[test]
    fn set_and_unset_write_through_the_herd_definitions() {
        let (_dir, mut paths) = herds(HERD);
        let file = paths.herds_dir().join("h.toml");
        paths.config = PathBuf::from("/nonexistent");
        set(&paths, "h", "queue.max", "3").unwrap();
        assert!(unset(&paths, "h", "lead.merge").unwrap());
        assert_eq!(
            fs::read_to_string(file).unwrap(),
            HERD.replace("max = 2 # slots", "max = 3 # slots")
                .replace("merge = false\n", "")
        );
    }

    #[test]
    fn unset_removes_a_key_and_keeps_the_rest_of_the_file() {
        let (_dir, paths) = herds(HERD);
        assert!(unset(&paths, "h", "lead.merge").unwrap());
        assert!(unset(&paths, "h", "template.card.args").unwrap());
        assert_eq!(
            text(&paths),
            HERD.replace("merge = false\n", "")
                .replace("args = [\"--model\", \"opus\"]\n", "")
        );
    }

    #[test]
    fn unset_of_a_missing_key_succeeds_and_leaves_the_file() {
        let (_dir, paths) = herds(HERD);
        for key in ["workspace", "lead.install", "template.pr.args", "repo.x"] {
            assert!(!unset(&paths, "h", key).unwrap(), "{key}");
        }
        assert_eq!(text(&paths), HERD);
    }

    #[test]
    fn unset_refuses_a_result_herds_would_call_invalid() {
        let (_dir, paths) = herds(HERD);
        let err = format!("{:#}", unset(&paths, "h", "repo").unwrap_err());
        assert!(err.contains("missing field `repo`"), "{err}");
        assert_eq!(text(&paths), HERD);
    }

    #[test]
    fn set_and_unset_keep_a_crlf_files_line_endings() {
        let crlf = HERD.replace('\n', "\r\n");
        let (_dir, paths) = herds(&crlf);
        set(&paths, "h", "queue.max", "3").unwrap();
        set(&paths, "h", "workspace", "\"w\"").unwrap();
        assert!(unset(&paths, "h", "lead.merge").unwrap());
        assert_eq!(
            text(&paths),
            HERD.replace("max = 2 # slots", "max = 3 # slots")
                .replace("/src/repo\"\n", "/src/repo\"\nworkspace = \"w\"\n")
                .replace("merge = false\n", "")
                .replace('\n', "\r\n")
        );
    }

    #[test]
    fn set_adds_a_new_table_to_a_crlf_file_with_crlf() {
        let (_dir, paths) = herds("repo = \"/r\"\r\n");
        set(&paths, "h", "lead.prompt", "\"lead {herd}\"").unwrap();
        assert_eq!(
            text(&paths),
            "repo = \"/r\"\r\n\r\n[lead]\r\nprompt = \"lead {herd}\"\r\n"
        );
    }

    #[test]
    fn a_mixed_file_keeps_each_untouched_lines_ending_and_ends_new_ones_as_most_do() {
        let (_dir, paths) = herds("repo = \"/r\"\r\n\nworkspace = \"a\"\n");
        set(&paths, "h", "workspace", "\"b\"").unwrap();
        assert_eq!(text(&paths), "repo = \"/r\"\r\n\nworkspace = \"b\"\n");

        let (_dir, paths) = herds("repo = \"/r\"\n\r\nworkspace = \"a\"\r\n");
        set(&paths, "h", "workspace", "\"b\"").unwrap();
        assert_eq!(text(&paths), "repo = \"/r\"\n\r\nworkspace = \"b\"\r\n");
    }

    #[test]
    fn a_refused_edit_of_a_crlf_file_leaves_its_bytes() {
        let crlf = HERD.replace('\n', "\r\n");
        let (_dir, paths) = herds(&crlf);
        assert!(set(&paths, "h", "queue.max", "0").is_err());
        assert!(unset(&paths, "h", "repo").is_err());
        assert_eq!(text(&paths), crlf);
    }

    #[test]
    fn set_writes_through_a_symlinked_herd_file() {
        let (dir, paths) = herds("");
        let target = dir.path().join("dotfiles.toml");
        fs::write(&target, "repo = \"/r\"\n").unwrap();
        fs::remove_file(paths.herds_dir().join("h.toml")).unwrap();
        std::os::unix::fs::symlink(&target, paths.herds_dir().join("h.toml")).unwrap();

        set(&paths, "h", "workspace", "\"w\"").unwrap();

        assert!(paths.herds_dir().join("h.toml").is_symlink());
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "repo = \"/r\"\nworkspace = \"w\"\n"
        );
    }

    #[test]
    fn unset_of_a_required_queue_key_is_refused() {
        let (_dir, paths) = herds(HERD);
        let err = format!("{:#}", unset(&paths, "h", "queue.source").unwrap_err());
        assert!(err.contains("missing field `source`"), "{err}");
        assert_eq!(text(&paths), HERD);
    }

    #[test]
    fn set_replaces_the_file_rather_than_rewriting_it_in_place() {
        use std::os::unix::fs::MetadataExt;
        let (_dir, paths) = herds(HERD);
        let file = paths.herds_dir().join("h.toml");
        let before = fs::metadata(&file).unwrap().ino();

        set(&paths, "h", "queue.max", "3").unwrap();

        assert_ne!(fs::metadata(&file).unwrap().ino(), before);
        assert_eq!(
            fs::read_dir(paths.herds_dir()).unwrap().count(),
            3,
            "h.toml, its lock and the folder's lock"
        );
    }

    #[test]
    fn set_keeps_the_files_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, paths) = herds(HERD);
        let file = paths.herds_dir().join("h.toml");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).unwrap();

        set(&paths, "h", "queue.max", "3").unwrap();

        let mode = fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o640);
    }

    #[test]
    fn concurrent_sets_all_land_and_leave_a_valid_file() {
        let (_dir, paths) = herds(HERD);
        let herds_dir = paths.herds_dir();
        for round in 0..20 {
            let writers: Vec<_> = [
                ("queue.max", format!("{}", round + 3)),
                ("template.card.prompt", format!("\"work {{key}} {round}\"")),
                ("lead.prompt", format!("\"lead {{herd}} {round}\"")),
            ]
            .into_iter()
            .map(|(key, value)| {
                let paths = Paths::under(herds_dir.parent().unwrap());
                std::thread::spawn(move || set(&paths, "h", key, &value))
            })
            .collect();
            for writer in writers {
                writer.join().unwrap().unwrap();
            }
            assert_eq!(
                get(&paths, "h", "queue.max").unwrap(),
                format!("{}", round + 3)
            );
            assert_eq!(
                get(&paths, "h", "template.card.prompt").unwrap(),
                format!("\"work {{key}} {round}\"")
            );
            assert_eq!(
                get(&paths, "h", "lead.prompt").unwrap(),
                format!("\"lead {{herd}} {round}\"")
            );
        }
        let defaults = crate::herd::lead_defaults_or_off(&paths);
        crate::herd::check("h", &text(&paths), &paths, &defaults).unwrap();
    }
}
