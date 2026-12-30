//! The repo's tracker doc, `docs/agents/issue-tracker.md`, and its
//! `triage-labels.md`, in mattpocock-skills' format: read when present,
//! written when not.

use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};

use super::agents::Doc;
use super::ask::{explain, interactive, line};

const GITHUB: &str = include_str!("tracker/github.md");
const LOCAL: &str = include_str!("tracker/local.md");
const TRIAGE_LABELS: &str = include_str!("tracker/triage-labels.md");

pub const TRACKER_DOC: &str = "docs/agents/issue-tracker.md";
pub const LABELS_DOC: &str = "docs/agents/triage-labels.md";

/// What `--tracker` and `--tracker-desc` asked for.
pub enum Choice {
    GitHub,
    Local,
    Other(Option<String>),
}

/// Which built-in snippets fit the tracker.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    GitHub,
    /// mattpocock-skills' local markdown: issue files under `.scratch/`.
    Local,
    /// Anything else, which gets a placeholder queue source.
    Other,
}

#[derive(Clone)]
pub struct Tracker {
    pub kind: Kind,
    pub labels: Labels,
    /// Docs init writes into the repo, relative to it.
    pub writes: Vec<(&'static str, String)>,
}

/// The tracker's label for each triage role the herd uses.
#[derive(Clone)]
pub struct Labels {
    pub ready_for_agent: String,
    pub needs_info: String,
    pub ready_for_human: String,
    /// Each role whose cell isn't one label, with the cell, in the doc's
    /// order. Its label reads [`UNMAPPED`].
    pub unmapped: Vec<(&'static str, String)>,
}

pub const UNMAPPED: &str = "(fill in)";

/// What is wrong with the repo's [`LABELS_DOC`], which editing that doc fixes.
#[derive(Debug)]
pub struct LabelsDocError(String);

impl std::fmt::Display for LabelsDocError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for LabelsDocError {}

fn labels_doc_error<T>(problem: String) -> Result<T> {
    Err(LabelsDocError(format!("{LABELS_DOC} {problem}")).into())
}

impl Labels {
    fn roles(&self) -> [(&'static str, &str); 3] {
        [
            ("ready-for-agent", &self.ready_for_agent),
            ("needs-info", &self.needs_info),
            ("ready-for-human", &self.ready_for_human),
        ]
    }
}

impl Default for Labels {
    fn default() -> Labels {
        Labels {
            ready_for_agent: "ready-for-agent".into(),
            needs_info: "needs-info".into(),
            ready_for_human: "ready-for-human".into(),
            unmapped: vec![],
        }
    }
}

/// The repo's tracker: from its doc when there is one, else from `choice`,
/// else asked on a terminal, else GitHub.
pub fn resolve(repo: &Path, choice: Option<Choice>) -> Result<Tracker> {
    let labels = read_labels(repo)?;
    let (kind, writes) = match read(&repo.join(TRACKER_DOC))? {
        Some(_) if choice.is_some() => {
            bail!("{TRACKER_DOC} already names the tracker; drop --tracker")
        }
        Some(doc) => (kind_named(&doc), vec![]),
        None => {
            let choice = match choice {
                Some(choice) => choice,
                None if interactive() => ask()?,
                None => Choice::GitHub,
            };
            let (kind, doc) = match choice {
                Choice::GitHub => (Kind::GitHub, GITHUB.to_string()),
                Choice::Local => (Kind::Local, LOCAL.to_string()),
                Choice::Other(desc) => (Kind::Other, other_doc(desc)?),
            };
            let mut writes = vec![(TRACKER_DOC, doc)];
            if fs::symlink_metadata(repo.join(LABELS_DOC)).is_err() {
                writes.push((LABELS_DOC, TRIAGE_LABELS.to_string()));
            }
            (kind, writes)
        }
    };
    // The built-in snippets put the labels in shell commands.
    if kind != Kind::Other {
        refuse_unmapped(kind, &labels)?;
        for (role, label) in labels.roles() {
            if !is_label(label) {
                return labels_doc_error(format!(
                    "maps {role} to {label:?}; init takes labels of letters, digits and \
                     - _ . : / only, not starting with -"
                ));
            }
        }
    }
    Ok(Tracker {
        kind,
        labels,
        writes,
    })
}

/// Refuses a role without one label on a built-in tracker, whose commands need it.
fn refuse_unmapped(kind: Kind, labels: &Labels) -> Result<(), LabelsDocError> {
    let tracker = match kind {
        Kind::GitHub => "GitHub",
        Kind::Local => "local",
        Kind::Other => return Ok(()),
    };
    match labels.unmapped.first() {
        Some((role, cell)) => Err(LabelsDocError(format!(
            "{LABELS_DOC} maps {role} to {cell:?}, which isn't one label, and a {tracker} \
             tracker's commands need its label; name one label there"
        ))),
        None => Ok(()),
    }
}

/// How to make a task ready in the tracker the repo's tracker doc names, for
/// a herd that feeds only tasks labelled `herd_label` when there is one; the
/// doc error to fix first, when a built-in tracker's role has no one label.
pub fn making_ready(repo: &Path, herd_label: Option<&str>) -> Result<String> {
    let labels = read_labels(repo)?;
    let kind = read(&repo.join(TRACKER_DOC))?.map_or(Kind::Other, |doc| kind_named(&doc));
    if let Err(e) = refuse_unmapped(kind, &labels) {
        return Ok(e.to_string());
    }
    let label = labels.ready_for_agent;
    Ok(match kind {
        Kind::GitHub => match herd_label {
            Some(herd) => {
                format!("add the `{label}` and `{herd}` labels to an open GitHub issue")
            }
            None => format!("add the `{label}` label to an open GitHub issue"),
        },
        Kind::Local => format!(
            "write an issue file under .scratch/<feature>/issues/ whose `Status:` line says \
             `{label}`"
        ),
        Kind::Other => {
            let labelled = herd_label.map_or(String::new(), |herd| format!(", labelled `{herd}`"));
            format!(
                "make a task ready as {TRACKER_DOC} says{labelled}, so the herd's `[queue] \
                 source` prints it"
            )
        }
    })
}

/// Today's built-in for each tracker doc the repo has, for `--diff`: the
/// tracker doc when its title names a built-in tracker, and the labels doc.
pub fn built_in(repo: &Path, sections: &str) -> Result<Vec<Doc>> {
    let mut docs = vec![];
    if let Some(doc) = read(&repo.join(TRACKER_DOC))? {
        let built_in = match kind_named(&doc) {
            Kind::GitHub => Some(GITHUB),
            Kind::Local => Some(LOCAL),
            Kind::Other => None,
        };
        docs.extend(built_in.map(|text| Doc::new(TRACKER_DOC, format!("{text}{sections}"))));
    }
    if read(&repo.join(LABELS_DOC))?.is_some() {
        docs.push(Doc::new(LABELS_DOC, TRIAGE_LABELS.to_string()));
    }
    Ok(docs)
}

fn other_doc(desc: Option<String>) -> Result<String> {
    let desc = match desc {
        Some(desc) if desc.trim().is_empty() => bail!("the tracker description is empty"),
        Some(desc) => desc,
        None if interactive() => loop {
            let answer = line("Describe how this repo tracks issues, in one paragraph: ")?;
            if !answer.trim().is_empty() {
                break answer;
            }
        },
        None => bail!("--tracker other needs --tracker-desc <text>"),
    };
    Ok(format!("# Issue tracker\n\n{}\n", desc.trim()))
}

/// The tracker the doc's title names in mattpocock-skills' words, in any case.
pub(super) fn kind_named(doc: &str) -> Kind {
    match title_kind(doc).as_deref() {
        Some("github") => Kind::GitHub,
        Some("local markdown") => Kind::Local,
        _ => Kind::Other,
    }
}

/// The lowercased tracker a `# Issue tracker: <kind>` title names.
fn title_kind(doc: &str) -> Option<String> {
    let title = doc
        .trim_start_matches('\u{feff}')
        .lines()
        .find_map(|line| line.trim().strip_prefix("# "))?
        .trim()
        .to_ascii_lowercase();
    Some(title.strip_prefix("issue tracker:")?.trim().to_string())
}

fn read_labels(repo: &Path) -> Result<Labels> {
    let mut labels = Labels::default();
    let doc = read(&repo.join(LABELS_DOC))
        .with_context(|| LabelsDocError(format!("{LABELS_DOC} can't be read")))?;
    let Some(doc) = doc else {
        return Ok(labels);
    };
    let mut mapped = std::collections::HashSet::new();
    for line in doc.lines() {
        let cells: Vec<&str> = line
            .trim()
            .trim_matches('|')
            .split('|')
            .map(|cell| cell.trim().trim_matches('`').trim())
            .collect();
        let [role, label, ..] = cells[..] else {
            continue;
        };
        let (role, slot) = match role.to_ascii_lowercase().as_str() {
            "ready-for-agent" => ("ready-for-agent", &mut labels.ready_for_agent),
            "needs-info" => ("needs-info", &mut labels.needs_info),
            "ready-for-human" => ("ready-for-human", &mut labels.ready_for_human),
            _ => continue,
        };
        if label.eq_ignore_ascii_case("blocked") {
            return labels_doc_error(format!(
                "maps {role} to blocked, which is loopherd's own label"
            ));
        }
        if !mapped.insert(role) {
            return labels_doc_error(format!("maps {role} twice, to {slot} and {label}"));
        }
        match is_one_label(label) {
            true => *slot = label.to_string(),
            false => {
                *slot = UNMAPPED.to_string();
                labels.unmapped.push((role, label.to_string()));
            }
        }
    }
    refuse_queue_vocabulary(&labels.ready_for_agent)?;
    let roles: Vec<_> = (labels.roles().into_iter())
        .filter(|(_, label)| *label != UNMAPPED)
        .collect();
    for (i, (role, label)) in roles.iter().enumerate() {
        if let Some((other, _)) = roles[i + 1..]
            .iter()
            .find(|(_, other)| other.eq_ignore_ascii_case(label))
        {
            return labels_doc_error(format!("maps {role} and {other} to one label, {label}"));
        }
    }
    Ok(labels)
}

/// A cell holding one label: no whitespace, and no backtick once the outer
/// ones are trimmed. A tracker marking a role by list or comment writes prose.
fn is_one_label(cell: &str) -> bool {
    !cell.is_empty() && !cell.contains(|c: char| c.is_whitespace() || c == '`')
}

/// The labels the built-in sources read as a branch type, as in their type maps.
const TYPE_LABELS: [(&str, &str); 2] = [("bug", "fix"), ("documentation", "docs")];

/// Refuses a ready-for-agent label the queue also reads as a type or skill,
/// which would give every claimable issue that type or skill.
fn refuse_queue_vocabulary(label: &str) -> Result<()> {
    let lower = label.to_ascii_lowercase();
    let clash = match TYPE_LABELS.iter().find(|(name, _)| *name == lower) {
        Some((name, ty)) => format!("the queue reads {name} as the branch type {ty}"),
        None if lower.starts_with("skill:") => {
            "the queue reads a skill: label as the worker's skill".to_string()
        }
        None => return Ok(()),
    };
    labels_doc_error(format!(
        "maps ready-for-agent to {label}, but {clash}; pick another label"
    ))
}

/// Safe unquoted in the herd's shell commands and inside its jq strings.
fn is_label(label: &str) -> bool {
    !label.is_empty()
        && !label.starts_with('-')
        && label
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':' | '/'))
}

pub(super) fn read(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound && fs::symlink_metadata(path).is_err() =>
        {
            Ok(None)
        }
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

fn ask() -> Result<Choice> {
    explain(super::explain::TRACKER);
    loop {
        let answer = line(&format!(
            "No {TRACKER_DOC}. Where does this repo track issues? \
             [github/local/other] (github): "
        ))?;
        match answer.trim().to_ascii_lowercase().as_str() {
            "" | "github" => return Ok(Choice::GitHub),
            "local" => return Ok(Choice::Local),
            "other" => return Ok(Choice::Other(None)),
            _ => eprintln!("answer github, local or other"),
        }
    }
}
