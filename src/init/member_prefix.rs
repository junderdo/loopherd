//! The prefix init names a herd's members with, `<prefix>-<key>`: asked once
//! and written into each template's `name` (D487).

use anyhow::{Result, bail};

use super::Paths;
use crate::context::is_shepherd;
use crate::spawn::is_member_name;

/// The name of a herd written before init asked for a prefix.
const HERD: &str = "{herd}";
/// What follows the prefix in each template init names by it, on a tracker
/// whose tasks are numbered.
const INFIXES: [&str; 4] = ["-", "-grill-", "-grill-batch-", "-research-"];
/// The most characters that leave `<prefix>-grill-batch-<number>` room for a
/// 6-digit number in a member name's 32.
const MAX: usize = 32 - "-grill-batch-".len() - 6;
/// Whose name a local source says left an id no room, in a herd written
/// before init asked for a prefix.
const CUT_BY_HERD_NAME: &str = "the herd name leaves no room for its";

#[derive(Clone)]
pub(super) struct MemberPrefix {
    /// As it stands in a template's `name`: `{herd}` or the prefix itself.
    pub text: String,
    /// Whether a local source cuts its ids to fit the herd name, whatever the
    /// templates' names say, as init wrote it before it asked for a prefix.
    cut_by_herd_name: bool,
}

impl MemberPrefix {
    fn new(prefix: String) -> MemberPrefix {
        MemberPrefix {
            text: prefix,
            cut_by_herd_name: false,
        }
    }

    /// What a herd file has: its `[template.issue]`'s `name` and its `[queue]`'s
    /// `source`. A name not in init's form counts as `{herd}`.
    pub fn recorded(issue_name: Option<&str>, source: Option<&str>) -> MemberPrefix {
        MemberPrefix {
            text: issue_name.and_then(written).unwrap_or(HERD).to_string(),
            cut_by_herd_name: source.is_some_and(|source| source.contains(CUT_BY_HERD_NAME)),
        }
    }

    /// The prefix as `herd`'s members have it.
    pub fn of(&self, herd: &str) -> String {
        self.text.replace(HERD, herd)
    }

    /// The characters a local source leaves an id after `<prefix>-`.
    pub fn id_room(&self, herd: &str) -> usize {
        let prefix = match self.cut_by_herd_name {
            true => herd.len(),
            false => self.of(herd).len(),
        };
        32usize.saturating_sub(prefix + 1)
    }

    /// What a local source says left an id no room.
    pub fn cut_by(&self) -> &'static str {
        match self.cut_by_herd_name {
            true => "herd name",
            false => "member prefix",
        }
    }

    /// Why `<prefix>-<role>-<number>` can't hold a 6-digit number in `herd`,
    /// for its `template`'s members; `None` when it can.
    pub fn no_room(&self, herd: &str, template: &str, role: &str) -> Option<String> {
        let prefix = self.of(herd);
        let most = 32 - role.len() - "--".len() - 6;
        let (whose, kind) = match self.text == HERD {
            true => ("herd name", "name"),
            false => ("member prefix", "prefix"),
        };
        (prefix.len() > most).then(|| {
            format!(
                "the {whose} {prefix} leaves no room for {template} members' names, \
                 {prefix}-{role}-<number>, in 32 characters; a herd with {template} takes a \
                 {kind} of at most {most}"
            )
        })
    }
}

/// `prefix` as the prefix of `herd`'s members, refused when it can't start
/// their names or another herd's members have it.
pub(super) fn parse(paths: &Paths, herd: &str, prefix: &str) -> Result<MemberPrefix> {
    let mut chars = prefix.chars();
    let starts_a_name = chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-'));
    if !starts_a_name {
        bail!(
            "{prefix:?} can't be a member prefix: it needs a lowercase letter, then only \
             a-z, 0-9, _ and -"
        );
    }
    let issue = format!("{prefix}-");
    let reserved = match issue.as_str() {
        name if is_shepherd(name) => Some("a shepherd's"),
        name if name.starts_with("lead-") => Some("a lead's"),
        _ => None,
    };
    if let Some(whose) = reserved {
        bail!("the member prefix {prefix} is reserved: {prefix}-<n> would read as {whose} name");
    }
    if prefix.len() > MAX {
        bail!(
            "the member prefix {prefix} leaves no room for its longest member name, \
             {prefix}-grill-batch-<number>, in 32 characters; it takes at most {MAX}"
        );
    }
    refuse_taken(paths, herd, prefix)?;
    Ok(MemberPrefix::new(prefix.to_string()))
}

/// Refuses `prefix` when a template of a herd other than `herd` names its
/// members as one of `prefix`'s would.
fn refuse_taken(paths: &Paths, herd: &str, prefix: &str) -> Result<()> {
    let ours = INFIXES.map(|infix| format!("{prefix}{infix}"));
    for other in paths.definitions.names()? {
        // A herd file that can't be read names no member either.
        let file =
            (paths.definitions.read(&other).ok()).and_then(|t| t.parse::<toml::Table>().ok());
        let Some(templates) = file
            .as_ref()
            .filter(|_| other != herd)
            .and_then(|file| file.get("template"))
            .and_then(toml::Value::as_table)
        else {
            continue;
        };
        for (template, table) in templates {
            let name = table.get("name").and_then(toml::Value::as_str);
            let name = name.unwrap_or_default().replace(HERD, &other);
            // A name without a param is one member's, such as groom-<herd>.
            let Some((theirs, _)) = name.split_once('{') else {
                continue;
            };
            if ours.iter().any(|ours| ours == theirs) {
                bail!(
                    "the member prefix {prefix} is taken: herd {other}'s [template.{template}] \
                     names its members {name}"
                );
            }
        }
    }
    Ok(())
}

/// The prefix `name`, a template's, has before its one `-{<param>}`, when a
/// member name can start with it.
fn written(name: &str) -> Option<&str> {
    let (prefix, param) = name.strip_suffix('}')?.rsplit_once("-{")?;
    (!param.contains(['{', '}']) && (prefix == HERD || is_member_name(prefix))).then_some(prefix)
}

/// The prefix `herd`'s members have by its `[template.issue]`'s `name`.
pub(crate) fn in_use(herd: &str, issue_name: Option<&str>) -> String {
    MemberPrefix::recorded(issue_name, None).of(herd)
}

/// The initials of `herd`'s words, or the first 3 characters of its only one.
pub(super) fn default(herd: &str) -> String {
    let words: Vec<&str> = herd.split(['-', '_']).filter(|w| !w.is_empty()).collect();
    match words.as_slice() {
        [word] => word.chars().take(3).collect(),
        words => words.iter().filter_map(|w| w.chars().next()).collect(),
    }
}
