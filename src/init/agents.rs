//! The repo's instructions for workers and the shepherd: a loopherd section
//! in `AGENTS.md`, `docs/agents/loopherd.md` and a `docs/agents/shepherd.md`
//! stub, each written only when missing.

use std::fs;
use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result};

use super::tracker::{Kind, read};

const SECTION: &str = include_str!("agents/section.md");
const LOOPHERD: &str = include_str!("agents/loopherd.md");
const LOOPHERD_LOCAL: &str = include_str!("agents/loopherd-local.md");
const LOOPHERD_OTHER: &str = include_str!("agents/loopherd-other.md");
const SHEPHERD: &str = include_str!("agents/shepherd.md");

const AGENTS_MD: &str = "AGENTS.md";
pub const LOOPHERD_DOC: &str = "docs/agents/loopherd.md";
pub const SHEPHERD_DOC: &str = "docs/agents/shepherd.md";

/// A file init writes into the repo, uncommitted.
#[derive(Clone)]
pub struct Doc {
    pub path: &'static str,
    pub text: String,
    /// Added to the end of an existing file rather than written as a new one.
    pub append: bool,
}

impl Doc {
    pub fn new(path: &'static str, text: String) -> Doc {
        Doc {
            path,
            text,
            append: false,
        }
    }

    pub fn done(&self) -> String {
        match self.append {
            true => format!("added a loopherd section to {} (uncommitted)", self.path),
            false => format!("wrote {} (uncommitted)", self.path),
        }
    }

    pub fn planned(&self) -> String {
        match self.append {
            true => format!("a loopherd section in {}", self.path),
            false => self.path.to_string(),
        }
    }

    /// Refuses a file init would append to but can't write, before any change.
    pub fn refuse_unappendable(&self, repo: &Path) -> Result<()> {
        let path = repo.join(self.path);
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .with_context(|| format!("write {}", path.display()))?;
        Ok(())
    }

    /// Appends the doc to its file under `repo`, leaving the file as it was on failure.
    pub fn append_to(&self, repo: &Path) -> Result<()> {
        let path = repo.join(self.path);
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .with_context(|| format!("write {}", path.display()))?;
        let len = file.metadata()?.len();
        if let Err(e) = file.write_all(self.text.as_bytes()) {
            let _ = file.set_len(len);
            return Err(e).with_context(|| format!("write {}", path.display()));
        }
        Ok(())
    }
}

/// The values `docs/agents/loopherd.md` names.
pub struct Herd<'a> {
    /// The gh account, when the herd has a GitHub repo.
    pub account: Option<&'a str>,
    pub branch: &'a str,
    pub checks: &'a [String],
    pub needs_info: &'a str,
    pub tracker: Kind,
    /// The routed templates' sections, appended to the doc.
    pub sections: &'a str,
}

/// What init writes into the repo, and the steps left to the human where
/// writing could reach outside it.
pub struct Plan {
    /// `AGENTS.md`'s last, so a failed append is the only write left to undo.
    pub docs: Vec<Doc>,
    pub steps: Vec<String>,
}

impl Plan {
    /// Adds `doc` to write, or a step to write it by hand when it would land outside the repo.
    fn place(&mut self, repo: &Path, doc: Doc) -> Result<()> {
        match lands_inside(repo, doc.path)? {
            true => self.docs.push(doc),
            false => self.steps.push(format!(
                "{} would land outside the repo through a symlink, so init didn't write \
                 it; write it in the repo by hand.",
                doc.path
            )),
        }
        Ok(())
    }
}

/// The docs the repo lacks, `tracker_docs` among them.
pub fn missing(repo: &Path, herd: &Herd, tracker_docs: Vec<Doc>) -> Result<Plan> {
    let mut plan = Plan {
        docs: vec![],
        steps: vec![],
    };
    for doc in tracker_docs {
        plan.place(repo, doc)?;
    }
    if fs::symlink_metadata(repo.join(LOOPHERD_DOC)).is_err() {
        plan.place(repo, loopherd_doc(herd))?;
    }
    if fs::symlink_metadata(repo.join(SHEPHERD_DOC)).is_err() {
        plan.place(repo, shepherd_doc())?;
    }
    let agents_md = repo.join(AGENTS_MD);
    let linked = fs::symlink_metadata(&agents_md).is_ok_and(|m| m.file_type().is_symlink());
    if linked {
        // Appending through a link could change a file outside the repo.
        let has_section = fs::read(&agents_md)
            .is_ok_and(|bytes| has_loopherd_section(&String::from_utf8_lossy(&bytes)));
        if !has_section {
            plan.steps.push(format!(
                "{AGENTS_MD} is a symlink, so init left it alone; add a loopherd section \
                 pointing at {LOOPHERD_DOC} and docs/agents/issue-tracker.md to it by hand."
            ));
        }
        return Ok(plan);
    }
    match read(&agents_md)? {
        None => plan.docs.push(Doc::new(
            AGENTS_MD,
            format!("# Agent instructions\n\n{SECTION}"),
        )),
        Some(agents) if has_loopherd_section(&agents) => {}
        Some(agents) => {
            plan.docs.push(Doc {
                path: AGENTS_MD,
                text: appended(&agents),
                append: true,
            });
        }
    }
    Ok(plan)
}

/// What init would write now over the docs the repo already has, for
/// `--diff`. Not the shepherd runbook: it's a stub meant to be filled in.
pub fn present(repo: &Path, herd: &Herd) -> Result<Vec<Doc>> {
    let mut docs = Vec::new();
    if read(&repo.join(LOOPHERD_DOC))?.is_some() {
        docs.push(loopherd_doc(herd));
    }
    Ok(docs)
}

fn shepherd_doc() -> Doc {
    Doc::new(SHEPHERD_DOC, SHEPHERD.to_string())
}

fn loopherd_doc(herd: &Herd) -> Doc {
    let checks: Vec<String> = herd.checks.iter().map(|c| check_line(c)).collect();
    let template = match herd.tracker {
        Kind::GitHub => LOOPHERD,
        Kind::Local => LOOPHERD_LOCAL,
        Kind::Other => LOOPHERD_OTHER,
    };
    let (gh_note, hand_in, handed_in) = match herd.account {
        Some(account) => (
            format!(" Every gh command runs as {account}."),
            format!(
                "Push the branch and open a PR with `--base {}`.",
                herd.branch
            ),
            "PR link",
        ),
        None => (
            String::new(),
            format!(
                "Push the branch and open no pull request; the human merges it \
                 into {}.",
                herd.branch
            ),
            "branch",
        ),
    };
    let mut text = super::fill(
        template,
        &[
            ("ACCOUNT", herd.account.unwrap_or_default()),
            ("BRANCH", herd.branch),
            ("CHECKS", &checks.join("\n")),
            ("NEEDS_INFO", herd.needs_info),
            ("GH_NOTE", &gh_note),
            ("HAND_IN", &hand_in),
            ("HANDED_IN", handed_in),
            ("FILL_IN", super::FILL_IN),
        ],
    );
    text.push_str(herd.sections);
    Doc::new(LOOPHERD_DOC, text)
}

/// The doc init writes for one herd, on either side of its checks, which init
/// doesn't record.
pub struct LoopherdBody {
    before: String,
    after: String,
}

impl LoopherdBody {
    /// `herd`'s doc whatever checks it names; its own checks are ignored.
    pub fn of(herd: &Herd) -> Option<LoopherdBody> {
        const CHECK: &str = "<any check>";
        let doc = loopherd_doc(&Herd {
            checks: &[CHECK.to_string()],
            ..*herd
        });
        let (before, after) = doc.text.split_once(&check_line(CHECK))?;
        Some(LoopherdBody {
            before: before.to_string(),
            after: after.to_string(),
        })
    }

    pub fn is(&self, text: &str) -> bool {
        text.strip_prefix(&self.before)
            .and_then(|rest| rest.strip_suffix(&self.after))
            .is_some_and(|checks| {
                checks
                    .lines()
                    .all(|line| line.starts_with("- `") && line.ends_with('`'))
            })
    }
}

fn check_line(check: &str) -> String {
    format!("- `{check}`")
}

/// The section to append to `existing`, a blank line apart and in its line endings.
fn appended(existing: &str) -> String {
    let nl = match existing.contains("\r\n") {
        true => "\r\n",
        false => "\n",
    };
    let gap = match existing {
        "" => "",
        text if text.ends_with("\n\n") || text.ends_with("\n\r\n") => "",
        text if text.ends_with('\n') => nl,
        _ => &format!("{nl}{nl}"),
    };
    format!("{gap}{}", SECTION.replace('\n', nl))
}

/// Whether `rel`'s directory, or its nearest existing ancestor, resolves
/// inside the repo's work tree, outside its `.git`.
pub(super) fn lands_inside(repo: &Path, rel: &str) -> Result<bool> {
    let root = repo
        .canonicalize()
        .with_context(|| format!("read {}", repo.display()))?;
    let mut dir = repo.join(rel);
    while dir.pop() {
        match dir.canonicalize() {
            Ok(dir) => return Ok(dir.starts_with(&root) && !dir.starts_with(root.join(".git"))),
            // A dangling link may yet be created outside.
            Err(_) if fs::symlink_metadata(&dir).is_ok() => return Ok(false),
            Err(_) => {}
        }
    }
    Ok(false)
}

/// Whether any heading outside a code block is about loopherd: an ATX `#`
/// heading or a setext one underlined with `=` or `-`.
fn has_loopherd_section(text: &str) -> bool {
    let mut fence: Option<(char, usize)> = None;
    let mut paragraph = String::new();
    // In a list item or blockquote, where an underline can't make a heading.
    let mut container = false;
    let mut first_heading = true;
    let mut is_section = |level: usize, heading: &str| {
        let is_title = std::mem::take(&mut first_heading) && level == 1;
        match is_title {
            true => is_only_loopherd(heading),
            false => names_loopherd(heading),
        }
    };
    for line in text.trim_start_matches('\u{feff}').lines() {
        let indent = line.len() - line.trim_start_matches(' ').len();
        let code = indent >= 4 || line.starts_with('\t');
        let line = line.trim();
        let run = |c: char| line.len() - line.trim_start_matches(c).len();
        if let Some((c, len)) = fence {
            if !code && run(c) >= len && line.trim_start_matches(c).is_empty() {
                fence = None;
            }
            continue;
        }
        if code {
            if !paragraph.is_empty() && !container {
                paragraph.push_str(line);
                paragraph.push('\n');
            }
            continue;
        }
        let opener = ['`', '~']
            .into_iter()
            .find(|&c| run(c) >= 3 && (c == '~' || !line.trim_start_matches(c).contains('`')));
        if let Some(c) = opener {
            fence = Some((c, run(c)));
            paragraph.clear();
            container = false;
            continue;
        }
        let underline = ['=', '-']
            .into_iter()
            .any(|c| run(c) > 0 && line.trim_start_matches(c).is_empty());
        let marks: String = line.chars().filter(|c| !matches!(c, ' ' | '\t')).collect();
        let thematic_break = marks.len() >= 3
            && ['-', '*', '_']
                .into_iter()
                .any(|c| marks.chars().all(|m| m == c));
        if underline || thematic_break {
            let level = if line.starts_with('=') { 1 } else { 2 };
            if underline && !paragraph.is_empty() && is_section(level, &paragraph) {
                return true;
            }
            paragraph.clear();
            // An `=` run after a list item or blockquote is lazy text, not a break.
            if thematic_break {
                container = false;
            }
            continue;
        }
        let title = line.trim_start_matches('#');
        let level = line.len() - title.len();
        if (1..=6).contains(&level) && (title.is_empty() || title.starts_with(char::is_whitespace))
        {
            if is_section(level, title) {
                return true;
            }
            paragraph.clear();
            container = false;
            continue;
        }
        if line.is_empty() {
            paragraph.clear();
            container = false;
        } else if container || opens_container(line, !paragraph.is_empty()) {
            paragraph.clear();
            container = true;
        } else {
            paragraph.push_str(line);
            paragraph.push('\n');
        }
    }
    false
}

/// Whether `heading` names loopherd in any case as a word of its own, not as
/// part of another project's name such as `loopherd-cloud`.
fn names_loopherd(heading: &str) -> bool {
    heading
        .split(|c: char| !c.is_alphanumeric() && !matches!(c, '-' | '_'))
        .any(|word| word.eq_ignore_ascii_case("loopherd"))
}

/// Whether `heading` is the word loopherd alone. A file's title that says more,
/// such as `# Loopherd Cloud`, names the repo.
fn is_only_loopherd(heading: &str) -> bool {
    heading
        .trim_matches(|c: char| !c.is_alphanumeric())
        .eq_ignore_ascii_case("loopherd")
}

/// Whether `line` starts a blockquote or a list item that holds text. Only a
/// `1.` or `1)` ordered item can interrupt a paragraph.
fn opens_container(line: &str, interrupts_paragraph: bool) -> bool {
    let holds_text = |rest: &str| rest.starts_with([' ', '\t']) && !rest.trim().is_empty();
    if let Some(rest) = line.strip_prefix('>') {
        return !rest.trim().is_empty();
    }
    if let Some(rest) = line.strip_prefix(['-', '*', '+']) {
        return holds_text(rest);
    }
    let digits = line.len() - line.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    (1..=9).contains(&digits)
        && (!interrupts_paragraph || &line[..digits] == "1")
        && line[digits..]
            .strip_prefix(['.', ')'])
            .is_some_and(holds_text)
}
