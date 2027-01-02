//! `loopherd herd upgrade`: offer a herd the named changes newer init
//! writes that it lacks, one at a time (D157).

use std::collections::BTreeSet;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use toml_edit::{Array, DocumentMut, Item, Table, Value, value};

use super::edit::edit;
use super::{NEW_CARDS, Paths, SwitchValues, expand_home, lead_defaults, load, rename_new_cards};
use crate::authority::{Backed, Backups, Held};
pub use leftovers::Leftover;
use leftovers::Leftovers;
use prompt::{Anchored, Place, Placed, PromptEdit, Reworded};

mod gh_account;
mod groom_quotes;
mod leftovers;
mod merged_numbers;
mod prompt;
mod squash;

/// How an upgrade runs.
pub struct Upgrade<'a> {
    /// Herds whose lead is in the ledger and not retired.
    pub running_leads: &'a BTreeSet<String>,
    /// Stamps the `.bak-` copy taken before a file's first write.
    pub now: SystemTime,
    /// Where answers are read; without one nothing is applied and each herd's
    /// pending ids are listed.
    pub terminal: Option<&'a mut dyn BufRead>,
    /// Renders a herd's named template as init would write it, only when offered.
    pub render: &'a dyn Fn(&str, &str) -> Result<NewTemplate>,
    /// Whether a repo's tracker is local, whose source cuts member names to
    /// fit; none when it can't be read.
    pub local_tracker: &'a dyn Fn(&Path) -> Option<bool>,
    /// The members whose names a rename must not leave behind.
    pub members: &'a dyn Members,
    /// Whether a herd's repo lacks what init writes there for wayfinding.
    pub lacks_wayfinding_setup: &'a dyn Fn(&str) -> bool,
    /// What a herd's repo lacks of it, read only when offered.
    pub wayfinding_setup: &'a dyn Fn(&str) -> Result<RepoSetup>,
}

pub trait Members {
    /// The names `herd`'s members of `template` hold, as feed counts them:
    /// every one not released, retired or not. Read afresh.
    fn unreleased(&self, herd: &str, template: &str) -> Result<Vec<String>>;
    /// Keeps feed from starting a member until dropped.
    fn hold_feed(&self) -> Result<Held>;
}

/// What a yes changes in a herd's repo, outside the herd file.
pub struct RepoSetup {
    pub edits: Vec<RepoEdit>,
    /// What else a yes does, each a heading over the commands it stands for.
    pub creates: Vec<(String, String)>,
    /// What the human must place.
    pub by_hand: Vec<ByHand>,
    /// What must happen before a later run can offer what is shown by hand,
    /// as "gh works", when an answer now must not decline it for good.
    pub again_once: Option<String>,
    /// Makes the change as the repo reads now, and says what it did or left.
    pub run: Box<dyn Fn() -> Vec<Outcome>>,
}

/// A change shown for the human to place.
pub struct ByHand {
    /// Shown over the text, saying what isn't done and where it goes.
    pub heading: String,
    pub left: Leftover,
}

/// One part of a change a yes ran.
pub enum Outcome {
    /// A line saying what it did.
    Done(String),
    Left(ByHand),
}

pub struct RepoEdit {
    pub path: PathBuf,
    pub was: String,
    pub now: String,
}

/// A template as init would write it for one herd.
pub struct NewTemplate {
    /// Its `[template.<name>]` table as TOML, comment included.
    pub table: String,
    /// Its prompt file's name in the herds directory, and text.
    pub prompt: Option<(String, String)>,
    /// For a template the queue routes tasks to, the routing it needs.
    pub queue: Option<RoutedQueue>,
    /// What init also writes for it beyond the herd file and its prompt;
    /// shown, never written.
    pub elsewhere: Vec<ByHand>,
    /// What init also does for it beyond the herd file and its prompt.
    pub on_apply: Option<OnApply>,
}

pub struct OnApply {
    /// What `run` would change as things stand, a line each; asked only when
    /// the template is offered.
    pub offer: Box<dyn Fn() -> Vec<String>>,
    /// Run once the template is added; says what it did or left undone.
    pub run: Box<dyn Fn() -> Vec<Outcome>>,
    /// Shown, as `elsewhere` is, when the template isn't added.
    pub undone: Vec<ByHand>,
    /// The migration that offers a herd with the template what `run` leaves.
    pub offered_by: &'static str,
}

/// The `[queue]` init writes without and with a routed template. The template
/// and its routing are added together or not at all.
pub struct RoutedQueue {
    pub before: Table,
    pub after: Table,
}

/// One change newer init writes. Whether a herd has it is read from the
/// file itself, so a hand edit counts as applied.
struct Migration {
    id: &'static str,
    /// What it does and why, in at most two lines.
    explanation: &'static str,
    /// Whether a running lead only sees the change once restarted or revived.
    lead_reads_at_start: bool,
    state: fn(&Herd) -> State,
}

/// What a migration reads to decide whether a herd has it.
struct Herd<'a> {
    name: &'a str,
    doc: &'a DocumentMut,
    defaults: &'a SwitchValues,
    paths: &'a Paths,
    local_tracker: &'a dyn Fn(&Path) -> Option<bool>,
    lacks_wayfinding_setup: &'a dyn Fn(&str) -> bool,
}

enum State {
    /// Already there, or not for this herd.
    Current,
    /// Made together on one yes, beside any part of it left for a hand edit.
    Pending(Vec<Change>, Option<HandEdit>),
    /// The change can't be placed without guessing, so it's shown, not made.
    Tailored(HandEdit),
    /// A template init writes, rendered when offered.
    Template(&'static str),
    /// Repo docs and labels init writes for wayfinding, worked out when offered.
    WayfindingSetup,
}

struct HandEdit {
    reason: String,
    /// Each a prompt file's path, or a key or table of the herd file, which
    /// starts with `[`.
    places: Vec<String>,
    snippet: String,
}

impl HandEdit {
    fn show(&self, out: &mut dyn Write, outcome: &str) -> Result<()> {
        writeln!(
            out,
            "{outcome}: {}. It belongs in {}:",
            self.reason,
            self.places.join(", ")
        )?;
        for line in self.snippet.lines() {
            writeln!(out, "  {line}")?;
        }
        Ok(())
    }

    /// As saved, `herd_file` named beside what belongs in it.
    fn left(&self, herd_file: &Path) -> Leftover {
        let places = self
            .places
            .iter()
            .map(|place| match place.starts_with('[') {
                true => format!("{}: {place}", herd_file.display()),
                false => place.clone(),
            });
        Leftover {
            place: places.collect::<Vec<_>>().join("; "),
            why: self.reason.clone(),
            text: self.snippet.clone(),
            for_lead: false,
        }
    }
}

enum Change {
    Herd(Box<dyn Fn(&mut DocumentMut)>),
    /// Prompt file `file`, as the definition names it; worked out again on
    /// it as it reads at each use.
    Prompt {
        file: PathBuf,
        edit: Box<dyn PromptEdit>,
    },
}

static MIGRATIONS: [Migration; 20] = [
    Migration {
        id: "lead-review-rounds",
        explanation: "Writes the lead's review-round limit into its prompt where init puts it,\n\
                      so the lead reads its {review_rounds} beside its switches.",
        lead_reads_at_start: true,
        state: |herd| lead_prompt(herd, &REVIEW_ROUNDS),
    },
    Migration {
        id: "lead-drained",
        explanation: "Tells the lead to report done and stop on `<herd> drained`,\n\
                      instead of re-arming its watch after every exit.",
        lead_reads_at_start: true,
        state: |herd| lead_prompt(herd, &DRAINED),
    },
    Migration {
        id: "lead-follow-ups-ready",
        explanation: "Writes the lead's follow_ups_ready switch as [lead_defaults] sets it, else off.\n\
                      On, the lead files a reviewer's in-scope follow-ups ready for agents.",
        lead_reads_at_start: true,
        state: follow_ups_ready,
    },
    Migration {
        id: "merged-repo",
        explanation: "Names the repo in [template.issue]'s merged check with --repo <owner>/<name>,\n\
                      so it works from any directory and behind an ssh host alias.",
        lead_reads_at_start: false,
        state: merged_repo,
    },
    // Before the templates below, so that each is offered with the check it will have.
    Migration {
        id: "merged-pr-numbers",
        explanation: "Has each template's merged check print its merged PRs' numbers,\n\
                      so after_merge runs for each of a member's merges, not only the first.",
        lead_reads_at_start: false,
        state: merged_pr_numbers,
    },
    Migration {
        id: "grill",
        explanation: "Adds [template.grill], an attended grill the shepherd starts live with the human,\n\
                      and its prompt file beside the herd file. Feed never spawns it.",
        lead_reads_at_start: false,
        state: |herd| template(herd, "grill"),
    },
    Migration {
        id: "groom",
        explanation: "Adds [template.groom], a groomer the lead or shepherd starts on `running low`\n\
                      to triage unready tasks for you to approve. Feed never spawns it.",
        lead_reads_at_start: false,
        state: groom,
    },
    Migration {
        id: "wayfinding",
        explanation: "Adds [template.wayfinding] and routes wayfinding:research, :domain and :prototype tasks\n\
                      to it on a docs/ branch, with the labels and docs section init writes for them.",
        lead_reads_at_start: false,
        state: wayfinding,
    },
    Migration {
        id: "wayfinding-order",
        explanation: "Routes a GitHub issue with several wayfinding labels by research, then domain,\n\
                      then prototype, as a local tracker does, rather than by gh's label order.",
        lead_reads_at_start: false,
        state: wayfinding_order,
    },
    Migration {
        id: WAYFINDING_RENAME.migration,
        explanation: "Names a local tracker's wayfinding members <herd>-<id>-research, which no plain\n\
                      issue's name can be, so feed never skips one of the two as existing.",
        lead_reads_at_start: false,
        state: |herd| local_rename(herd, &WAYFINDING_RENAME),
    },
    Migration {
        id: WAYFINDING_SETUP,
        explanation: "Adds what init writes in the repo for [template.wayfinding]: the docs' Wayfinding\n\
                      tasks section and, for a GitHub tracker, the wayfinding: labels.",
        lead_reads_at_start: false,
        state: wayfinding_setup,
    },
    Migration {
        id: GRILL_BATCH_STEP,
        explanation: "Adds [template.grill-batch] and routes the queue's grilling tasks marked grill:batch\n\
                      to it; its worker answers the grill itself and posts one batch for the human.",
        lead_reads_at_start: false,
        state: grill_batch,
    },
    Migration {
        id: GRILL_BATCH_RENAME.migration,
        explanation: "Names a local tracker's batch-grill members <herd>-<id>-grill-batch, which no plain\n\
                      issue's name can be, so feed never skips one of the two as existing.",
        lead_reads_at_start: false,
        state: |herd| local_rename(herd, &GRILL_BATCH_RENAME),
    },
    Migration {
        id: SQUASH_MERGE,
        explanation: "Swaps --merge for --squash in the lead prompt's `gh pr merge` lines,\n\
                      and adds the stack step for a squashed parent. Decline it where squash isn't allowed.",
        lead_reads_at_start: true,
        state: |herd| lead_prompt(herd, &squash::SquashMerge),
    },
    Migration {
        id: "gh-account",
        explanation: "Writes {gh_account} where the prompts and checks name the herd's gh account, so a\n\
                      member pushes, and a check reads, as the account of the host that runs it. The herd\n\
                      records the login as gh_account; the queue keeps it.",
        lead_reads_at_start: true,
        state: gh_account_prompts,
    },
    Migration {
        id: "lead-new-tasks",
        explanation: "Renames the lead's new_cards switch to new_tasks, its name now,\n\
                      keeping its value; loopherd still reads new_cards.",
        lead_reads_at_start: true,
        state: new_tasks,
    },
    Migration {
        id: "grill-focus-shepherd",
        explanation: "Has the grill send the human back with `loopherd focus-shepherd`, which focuses\n\
                      the shepherd only while they're still in the grill's pane, not wherever they went.",
        lead_reads_at_start: false,
        state: |herd| table_prompt(herd, &["template", "grill"], &GRILL_FOCUS_SHEPHERD),
    },
    Migration {
        id: GRILL_LEAVES_BATCH_STEP,
        explanation: "Has the attended grill leave a task marked grill:batch for the queue's grill-batch\n\
                      template, and start interactively instead of offering batch from the start.",
        lead_reads_at_start: false,
        state: grill_leaves_batch,
    },
    Migration {
        id: "grill-batch-non-answers",
        explanation: "Has a batch grill ask again when the comments on its batch hold no answer, and,\n\
                      off a local tracker, tell the human to tell the shepherd they replied.",
        lead_reads_at_start: false,
        state: grill_batch_non_answers,
    },
    Migration {
        id: "groom-single-quotes",
        explanation: "Single-quotes <path> and <what's missing> in a local groomer's batch lines, so a\n\
                      $(...) or backtick in a path or a needs-spec comment isn't run with them.",
        lead_reads_at_start: false,
        state: |herd| table_prompt(herd, &["template", "groom"], &groom_quotes::GroomQuotes),
    },
];

/// Only in a herd init wrote, whose prompts each name the one account it
/// recorded; a hand-written prompt is the human's to change.
fn gh_account_prompts(herd: &Herd) -> State {
    let by_init = herd
        .doc
        .to_string()
        .lines()
        .take_while(|line| line.starts_with('#'))
        .any(|line| line.contains("Written by `loopherd init`"));
    let Some(account) = crate::init::recorded_account(herd.paths, herd.name).filter(|_| by_init)
    else {
        return State::Current;
    };
    let edit = gh_account::GhAccount { account };
    let mut changes = vec![];
    if placeholders_inline(&mut herd.doc.clone(), &edit) {
        let edit = edit.clone();
        changes.push(Change::Herd(Box::new(move |doc| {
            placeholders_inline(doc, &edit);
        })));
    }
    let mut rewritten = herd.doc.clone();
    if placeholders_in_checks(&mut rewritten, &edit) {
        let edit = edit.clone();
        changes.push(Change::Herd(Box::new(move |doc| {
            placeholders_in_checks(doc, &edit);
        })));
    }
    // Prompts naming two logins or another login, or whose quoting can't hold the change.
    let mut unplaced = vec![];
    let mut files = BTreeSet::new();
    for (name, table) in prompt_tables(herd.doc) {
        let inline = table.get("prompt").and_then(Item::as_value);
        if let Some(Placed::Unplaced { .. } | Placed::Unquotable) =
            inline.and_then(|prompt| edit.place_in_toml(prompt))
        {
            unplaced.push(format!("{name}'s prompt"));
        }
        if let Some(file) = table.get("prompt_file").and_then(Item::as_str) {
            files.insert(expand_home(file, &herd.paths.home));
        }
    }
    for file in files {
        let Ok(text) = herd.paths.definitions.read_prompt(&file) else {
            continue;
        };
        match edit.place(&text) {
            Placed::Edited(_) => changes.push(Change::Prompt {
                file,
                edit: Box::new(edit.clone()),
            }),
            Placed::Unplaced { .. } => {
                let path = herd.paths.definitions.prompt_location(&file);
                unplaced.push(path.display().to_string());
            }
            _ => {}
        }
    }
    let checks = checks_still_naming(&rewritten, &edit.account);
    let other_form = match checks.is_empty() {
        true => String::new(),
        false => format!(
            ", or it names {} in a form this doesn't rewrite",
            edit.account
        ),
    };
    let record = match checks.is_empty() || records_account(herd.doc) {
        true => String::new(),
        false => format!(
            "\nand gh_account = {:?} above the herd file's first table, to keep {0} as its account",
            edit.account
        ),
    };
    unplaced.extend(checks);
    let by_hand = (!unplaced.is_empty()).then(|| HandEdit {
        reason: format!(
            "it names a gh account other than {}, or more than one, \
             or its quoting can't hold the change{other_form}",
            edit.account
        ),
        places: unplaced,
        snippet: format!(
            "{{gh_account}}, in place of {} where a command runs gh as it{record}",
            edit.account
        ),
    });
    match by_hand {
        Some(by_hand) if changes.is_empty() => State::Tailored(by_hand),
        None if changes.is_empty() => State::Current,
        by_hand => State::Pending(changes, by_hand),
    }
}

/// Each template's `done` and `merged` in `doc`, the checks already rewritten,
/// that still names `account`; one naming only other logins is the human's.
fn checks_still_naming(doc: &DocumentMut, account: &str) -> Vec<String> {
    let mut naming = vec![];
    for (name, table) in prompt_tables(doc) {
        for key in ["done", "merged"] {
            let check = table.get(key).and_then(Item::as_str);
            if check.is_some_and(|check| crate::herd::gh_account::check_names(check, account)) {
                naming.push(format!("{name}'s {key}"));
            }
        }
    }
    naming
}

/// Each `[template.<name>]` and the `[lead]`, the tables that hold a prompt, by name.
fn prompt_tables(doc: &DocumentMut) -> impl Iterator<Item = (String, &dyn toml_edit::TableLike)> {
    let templates = (doc
        .get("template")
        .and_then(Item::as_table_like)
        .into_iter())
    .flat_map(|templates| templates.iter())
    .filter_map(|(name, t)| Some((format!("[template.{name}]"), t.as_table_like()?)));
    let lead = doc.get("lead").and_then(Item::as_table_like);
    templates.chain(lead.map(|lead| ("[lead]".to_string(), lead)))
}

/// Writes `{gh_account}` into each inline prompt that takes it; whether any did.
fn placeholders_inline(doc: &mut DocumentMut, edit: &gh_account::GhAccount) -> bool {
    let mut placed = false;
    if let Some(templates) = doc.get_mut("template").and_then(Item::as_table_like_mut) {
        for (_, template) in templates.iter_mut() {
            if let Some(template) = template.as_table_like_mut() {
                placed |= place_account(template, "prompt", edit);
            }
        }
    }
    if let Some(lead) = doc.get_mut("lead").and_then(Item::as_table_like_mut) {
        placed |= place_account(lead, "prompt", edit);
    }
    placed
}

/// Writes `{gh_account}` in each template's `done` and `merged` that runs gh
/// as the recorded account alone, recording it as the herd's `gh_account`,
/// which the checks then no longer name (D388).
fn placeholders_in_checks(doc: &mut DocumentMut, edit: &gh_account::GhAccount) -> bool {
    let mut placed = false;
    if let Some(templates) = doc.get_mut("template").and_then(Item::as_table_like_mut) {
        for (_, template) in templates.iter_mut() {
            if let Some(template) = template.as_table_like_mut() {
                placed |= place_account(template, "done", edit);
                placed |= place_account(template, "merged", edit);
            }
        }
    }
    if placed && !records_account(doc) {
        record_account(doc, &edit.account);
    }
    placed
}

/// Whether the herd's `gh_account` key holds a valid login, so that no check has to name it.
fn records_account(doc: &DocumentMut) -> bool {
    doc.get("gh_account")
        .and_then(Item::as_str)
        .is_some_and(crate::init::is_github_name)
}

/// Sets the herd's `gh_account`, keeping the comments around one already there.
fn record_account(doc: &mut DocumentMut, account: &str) {
    match doc.get_mut("gh_account").and_then(Item::as_value_mut) {
        Some(old) => {
            let decor = old.decor().clone();
            *old = account.into();
            *old.decor_mut() = decor;
        }
        None => drop(doc.insert("gh_account", value(account))),
    }
}

/// Whether `table`'s string `key` named the account and now says
/// `{gh_account}`, in its own quoting and with its comments kept.
fn place_account(
    table: &mut dyn toml_edit::TableLike,
    key: &str,
    edit: &gh_account::GhAccount,
) -> bool {
    let Some(item) = table.get_mut(key) else {
        return false;
    };
    let Some(old) = item.as_value() else {
        return false;
    };
    let new = match edit.place_in_toml(old) {
        Some(Placed::Edited(new)) => new,
        // A check also names the login as the repo's owner, so it is
        // replaced only where it follows `--user`.
        Some(Placed::Unquotable) => match after_user(old, edit) {
            Some(new) => new,
            None => return false,
        },
        _ => return false,
    };
    *item = Item::Value(new);
    true
}

/// `old` with `--user <account>` written `--user {gh_account}` in its raw
/// text, when that is what the edit makes of it.
fn after_user(old: &toml_edit::Value, edit: &gh_account::GhAccount) -> Option<toml_edit::Value> {
    let Placed::Edited(edited) = edit.place(old.as_str()?) else {
        return None;
    };
    let toml_edit::Value::String(formatted) = old else {
        return None;
    };
    let raw = formatted.as_repr()?.as_raw().as_str()?;
    let user = format!("--user {}", edit.account);
    let raw = raw.replace(
        &user,
        &format!("--user {}", crate::herd::gh_account::PLACEHOLDER),
    );
    let mut new: toml_edit::Value = raw.parse().ok()?;
    *new.decor_mut() = old.decor().clone();
    (new.as_str() == Some(edited.as_str())).then_some(new)
}

/// A local source cuts each id to fit; elsewhere `<prefix>-grill-batch-<number>`
/// must. Not for a herd whose tracker can't be read, which init couldn't render it for.
fn grill_batch(herd: &Herd) -> State {
    match local_tracker(herd) {
        Some(true) => template(herd, "grill-batch"),
        Some(false) if member_name_fits(herd, "grill-batch") => template(herd, "grill-batch"),
        _ => State::Current,
    }
}

/// Only for a herd with a grill-batch template; without one, batch in the pane stands.
fn grill_leaves_batch(herd: &Herd) -> State {
    match table_at(herd.doc, &["template", "grill-batch"]) {
        Some(_) => table_prompt(herd, &["template", "grill"], &GRILL_LEAVES_BATCH),
        None => State::Current,
    }
}

/// Not for a herd whose tracker can't be read, as the wording is per tracker.
fn grill_batch_non_answers(herd: &Herd) -> State {
    let edit = match local_tracker(herd) {
        Some(true) => &LOCAL_GRILL_BATCH_NON_ANSWERS,
        Some(false) => &GRILL_BATCH_NON_ANSWERS,
        None => return State::Current,
    };
    table_prompt(herd, &["template", "grill-batch"], edit)
}

/// A local source cuts each id to fit; elsewhere `<prefix>-research-<number>` must.
fn wayfinding(herd: &Herd) -> State {
    match local_tracker(herd) {
        Some(true) => template(herd, "wayfinding"),
        _ if member_name_fits(herd, "research") => template(herd, "wayfinding"),
        _ => State::Current,
    }
}

/// The skill init's GitHub source took from the first wayfinding label in gh's order.
const API_ORDER_WAYFINDING_SKILL: &str = r#"([$labels[] | {"wayfinding:research": "research", "wayfinding:domain": "domain-modeling", "wayfinding:prototype": "prototype"}[.] | values][0])"#;

fn wayfinding_order(herd: &Herd) -> State {
    let source = herd.doc.get("queue").and_then(|q| q.get("source"));
    let Some(source) = source.and_then(Item::as_value) else {
        return State::Current;
    };
    if !source
        .as_str()
        .is_some_and(|s| s.contains(API_ORDER_WAYFINDING_SKILL))
    {
        return State::Current;
    }
    let Some(ordered) = ordered_wayfinding(source) else {
        return State::Tailored(HandEdit {
            reason: "its quoting can't hold the change".into(),
            places: vec!["[queue]'s source".into()],
            snippet: format!(
                "{} in place of {API_ORDER_WAYFINDING_SKILL}",
                crate::init::GITHUB_WAYFINDING_SKILL
            ),
        });
    };
    State::Pending(
        vec![Change::Herd(Box::new(move |doc| {
            // In place: insert would clear the comment above the key.
            if let Some(source) = doc.get_mut("queue").and_then(|q| q.get_mut("source")) {
                *source = Item::Value(ordered.clone());
            }
        }))],
        None,
    )
}

/// `source` with init's ordered wayfinding pick in place of the API-order
/// one, in its own quoting; none when that quoting escapes the old pick.
fn ordered_wayfinding(source: &Value) -> Option<Value> {
    let Value::String(formatted) = source else {
        return None;
    };
    let raw = formatted.as_repr()?.as_raw().as_str()?;
    if raw.matches(API_ORDER_WAYFINDING_SKILL).count() != 1 {
        return None;
    }
    let raw = raw.replacen(
        API_ORDER_WAYFINDING_SKILL,
        crate::init::GITHUB_WAYFINDING_SKILL,
        1,
    );
    let mut new: Value = raw.parse().ok()?;
    *new.decor_mut() = source.decor().clone();
    Some(new)
}

/// Also offers what a yes to wayfinding leaves undone.
pub const WAYFINDING_SETUP: &str = "wayfinding-setup";
const GRILL_BATCH_STEP: &str = "grill-batch";
const GRILL_LEAVES_BATCH_STEP: &str = "grill-leaves-batch";

/// A local template whose name init once ended in the id, as a plain issue's
/// does, so the two could be equal.
struct LocalRename {
    migration: &'static str,
    template: &'static str,
    /// The name init gave the template first, and gives it now.
    old: &'static str,
    new: &'static str,
}

/// From D359.
static WAYFINDING_RENAME: LocalRename = LocalRename {
    migration: "wayfinding-name",
    template: "wayfinding",
    old: "{herd}-research-{id}",
    new: "{herd}-{id}-research",
};

/// From D461.
static GRILL_BATCH_RENAME: LocalRename = LocalRename {
    migration: "grill-batch-name",
    template: "grill-batch",
    old: "{herd}-grill-batch-{id}",
    new: "{herd}-{id}-grill-batch",
};

static LOCAL_RENAMES: [&LocalRename; 2] = [&WAYFINDING_RENAME, &GRILL_BATCH_RENAME];

fn local_rename(herd: &Herd, rename: &'static LocalRename) -> State {
    let name = table_at(herd.doc, &["template", rename.template])
        .and_then(|t| t.get("name"))
        .and_then(Item::as_str);
    if name != Some(rename.old) || local_tracker(herd) != Some(true) {
        return State::Current;
    }
    State::Pending(
        vec![Change::Herd(Box::new(|doc| {
            let name = (doc.get_mut("template"))
                .and_then(|t| t.get_mut(rename.template))
                .and_then(|t| t.get_mut("name"))
                .and_then(Item::as_value_mut);
            if let Some(name) = name {
                let decor = name.decor().clone();
                *name = Value::from(rename.new);
                *name.decor_mut() = decor;
            }
        }))],
        None,
    )
}

/// Why `rename` can't be made in `herd` now: feed knows a task has a member
/// only by the member's name.
fn keeps_old_name(members: &dyn Members, herd: &str, rename: &LocalRename) -> Option<String> {
    let old_form = rename.old.replace("{herd}", herd).replace("{id}", "");
    let holding = match members.unreleased(herd, rename.template) {
        Ok(mut names) => {
            names.retain(|name| name.starts_with(&old_form));
            names
        }
        Err(e) => return Some(format!("can't tell which members have the old name: {e:#}")),
    };
    let (have, tasks) = match holding.len() {
        0 => return None,
        1 => ("has", "its task"),
        _ => ("have", "their tasks"),
    };
    Some(format!(
        "{} still {have} the old name, and feed would start a second member for {tasks} under \
         the new one. Run loopherd herd upgrade {herd} again once released",
        holding.join(", ")
    ))
}

fn wayfinding_setup(herd: &Herd) -> State {
    match table_at(herd.doc, &["template", "wayfinding"]) {
        Some(_) if (herd.lacks_wayfinding_setup)(herd.name) => State::WayfindingSetup,
        _ => State::Current,
    }
}

fn local_tracker(herd: &Herd) -> Option<bool> {
    let repo = herd
        .doc
        .get("repo")
        .and_then(Item::as_str)
        .unwrap_or_default();
    (herd.local_tracker)(&expand_home(repo, &herd.paths.home))
}

/// Whether `<prefix>-<role>-<number>`, with the prefix `herd`'s members have,
/// takes a member name for a 6-digit task number.
fn member_name_fits(herd: &Herd, role: &str) -> bool {
    let issue_name = table_at(herd.doc, &["template", "issue"])
        .and_then(|t| t.get("name"))
        .and_then(Item::as_str);
    let prefix = crate::init::member_prefix::in_use(herd.name, issue_name);
    crate::spawn::validate_name(&format!("{prefix}-{role}-000000")).is_ok()
}

/// Not for a herd whose groomer, groom-<herd>, can't take a member name.
fn groom(herd: &Herd) -> State {
    match crate::spawn::validate_name(&format!("groom-{}", herd.name)) {
        Ok(()) => template(herd, "groom"),
        Err(_) => State::Current,
    }
}

fn template(herd: &Herd, name: &'static str) -> State {
    match herd.doc.get("template").and_then(|t| t.get(name)) {
        Some(_) => State::Current,
        None => State::Template(name),
    }
}

/// Why `queue` can't route `doc`'s queue to `name` without undoing the human's edits.
fn unroutable(doc: &DocumentMut, name: &str, queue: &RoutedQueue) -> Option<String> {
    let routed = queue
        .after
        .get("templates")
        .and_then(Item::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str);
    for other in routed.filter(|t| *t != name) {
        if doc.get("template").and_then(|t| t.get(other)).is_none() {
            return Some(format!(
                "the herd has no [template.{other}] to route beside it"
            ));
        }
    }
    let current = doc.get("queue").and_then(Item::as_table);
    for key in changed_keys(queue) {
        let have = current.and_then(|q| q.get(key)).map(Item::to_string);
        let was = queue.before.get(key).map(Item::to_string);
        if have.as_deref().map(str::trim) != was.as_deref().map(str::trim) {
            return Some(format!(
                "[queue]'s {key} isn't the one init writes for this herd"
            ));
        }
    }
    None
}

/// The `[queue]` keys init writes differently with the routed template.
fn changed_keys(queue: &RoutedQueue) -> Vec<&str> {
    let (before, after) = (&queue.before, &queue.after);
    let mut keys: Vec<&str> = before
        .iter()
        .map(|(key, _)| key)
        .chain(after.iter().map(|(key, _)| key))
        .filter(|key| before.get(key).map(Item::to_string) != after.get(key).map(Item::to_string))
        .collect();
    let mut seen = BTreeSet::new();
    keys.retain(|key| seen.insert(*key));
    keys
}

/// Rewrites `doc`'s `[queue]` to route as `queue.after`, keeping its other
/// keys, their order and its own comments on keys it changes.
fn route(doc: &mut DocumentMut, queue: &RoutedQueue) -> Result<()> {
    let changed = changed_keys(queue);
    let current = doc
        .get_mut("queue")
        .and_then(Item::as_table_mut)
        .context("the herd has no [queue]")?;
    let mut new: Vec<_> = changed
        .iter()
        .filter(|key| !current.contains_key(key))
        .filter_map(|key| queue.after.get_key_value(key))
        .map(|(key, item)| (key.clone(), item.clone()))
        .collect();
    let mut routed = vec![];
    for (key, item) in current.iter() {
        let key = current.key(key).expect("an iterated key");
        if !changed.contains(&key.get()) {
            routed.push((key.clone(), item.clone()));
            continue;
        }
        match queue.after.get_key_value(key.get()) {
            Some((after, item)) => {
                let before = queue.before.key(key.get());
                // A comment the human rewrote stays theirs.
                let ours = before.is_some_and(|b| b.leaf_decor() == key.leaf_decor());
                routed.push((if ours { after } else { key }.clone(), item.clone()));
            }
            None => routed.append(&mut new),
        }
    }
    routed.append(&mut new);
    current.clear();
    for (key, item) in routed {
        current.insert_formatted(&key, item);
    }
    Ok(())
}

/// Adds `table`, a TOML `[template.<name>]`, at the end of `doc`.
fn add_template(doc: &mut DocumentMut, name: &str, table: &str) -> Result<()> {
    let mut fragment: DocumentMut = table.parse().context("rendered template")?;
    let mut new = fragment
        .get_mut("template")
        .and_then(|t| t.get_mut(name))
        .and_then(|t| t.as_table_mut())
        .map(std::mem::take)
        .with_context(|| format!("rendered template has no [template.{name}]"))?;
    let last = doc.iter().filter_map(|(_, item)| last_position(item)).max();
    new.set_position(last.map(|p| p + 1));
    // A table that follows another starts after a blank line.
    let comment = new
        .decor()
        .prefix()
        .and_then(|p| p.as_str())
        .unwrap_or("")
        .to_string();
    new.decor_mut().set_prefix(format!("\n{comment}"));
    let templates = doc
        .entry("template")
        .or_insert_with(|| {
            let mut t = toml_edit::Table::new();
            t.set_implicit(true);
            Item::Table(t)
        })
        .as_table_mut()
        .context("template is not a table")?;
    templates.insert(name, Item::Table(new));
    Ok(())
}

fn last_position(item: &Item) -> Option<isize> {
    let table = item.as_table()?;
    let nested = table
        .iter()
        .filter_map(|(_, item)| last_position(item))
        .max();
    table.position().max(nested)
}

const REVIEW_ROUNDS: Anchored = Anchored {
    has: "{review_rounds}",
    anchor: "Grilling is always the human's.",
    place: Place::Before,
    text: "Your review-round limit: {review_rounds}.\n\n",
};

/// The grill's rule on loopherd commands and its last step, as init wrote them
/// before `focus-shepherd`, and as it writes them now.
const GRILL_FOCUS_SHEPHERD: Reworded = Reworded {
    has: "loopherd focus-shepherd",
    needs: "herdr agent focus {shepherd_pane}",
    sentences: &[
        (
            "Run no `loopherd` command but the one\n\
             `report` under Outcome: no `feed`, `tell`, `add`, `spawn` or `retire`; the\n\
             human is here.",
            "Run no `loopherd` command but\n\
             `report` under Outcome and `focus-shepherd` at the end: no `feed`, `tell`,\n\
             `add`, `spawn` or `retire`; the human is here.",
        ),
        (
            "`herdr agent focus {shepherd_pane}` to send them back. If that names no\n\
             pane, tell them to switch back themselves.",
            "`loopherd focus-shepherd` to send them back. It focuses the shepherd only\n\
             while the human is still in this pane, and says what it did: on `focused no\n\
             shepherd`, or if the command fails, tell them to switch back themselves; on\n\
             `left focus alone`, they have moved on, so leave them be.",
        ),
    ],
    place: "in place of its rule on loopherd commands and its `herdr agent focus` step",
};

/// The attended grill's claim and mode, as init writes them without a
/// grill-batch template, and as it writes them with one.
const GRILL_LEAVES_BATCH: Reworded = Reworded {
    has: "marked `grill:batch`",
    needs: "unless the human asks for",
    sentences: &[
        (
            crate::init::GRILL_CLAIM_FIRST,
            crate::init::GRILL_BATCH_CHECK,
        ),
        (crate::init::GRILL_MODE, crate::init::GRILL_INTERACTIVE_MODE),
    ],
    place: "in place of its claim step's opening and its Mode paragraph's first sentences",
};

/// The batch grill's own comments and its one branch for no answer, as init
/// wrote them before it told a comment that answers nothing from an answer.
const BATCH_NO_ANSWER_ONLY: &str = "leaving out your own.\n\n\
     - **No answer after it:** comment \"No answer found after round <k>\" as you\n  \
     post a batch, and stop as in step 4.";
const GRILL_BATCH_NON_ANSWERS: Reworded = Reworded {
    has: "`No accept all`",
    needs: "leaving out your own.",
    sentences: &[
        (crate::init::LOCAL_BATCH_CLOSING, crate::init::BATCH_CLOSING),
        (BATCH_NO_ANSWER_ONLY, crate::init::BATCH_UNRECOGNIZED),
    ],
    place: "in place of its batch's closing words and its No answer branch",
};
const LOCAL_GRILL_BATCH_NON_ANSWERS: Reworded = Reworded {
    sentences: &[(BATCH_NO_ANSWER_ONLY, crate::init::LOCAL_BATCH_UNRECOGNIZED)],
    place: "in place of its No answer branch",
    ..GRILL_BATCH_NON_ANSWERS
};

const DRAINED: Anchored = Anchored {
    has: "{herd} drained",
    anchor: "re-arm after every exit.",
    place: Place::Replace,
    text: "re-arm after every exit but `{herd} drained`: on that, report done and\n   stop.",
};

/// `edit` made in the lead's prompt, inline or in its prompt file.
fn lead_prompt(herd: &Herd, edit: &'static dyn PromptEdit) -> State {
    table_prompt(herd, &["lead"], edit)
}

/// `edit` made in the prompt of the table at `at`, inline or in its prompt file.
fn table_prompt(herd: &Herd, at: &'static [&'static str], edit: &'static dyn PromptEdit) -> State {
    let Some(table) = table_at(herd.doc, at) else {
        return State::Current;
    };
    // How often the anchor appears; none when the quoting can't hold the change.
    let (matches, source, prompt) = match (table.get("prompt"), table.get("prompt_file")) {
        (Some(inline), _) => {
            let prompt = inline.as_str().unwrap_or_default().to_string();
            let source = format!("[{}]'s prompt", at.join("."));
            match inline.as_value().and_then(|v| edit.place_in_toml(v)) {
                None | Some(Placed::Has) => return State::Current,
                Some(Placed::Edited(_)) => {
                    return State::Pending(
                        vec![Change::Herd(Box::new(move |doc| {
                            place_inline(doc, at, edit)
                        }))],
                        None,
                    );
                }
                Some(Placed::Unplaced { matches }) => (Some(matches), source, prompt),
                Some(Placed::Unquotable) => (None, source, prompt),
            }
        }
        (None, Some(file)) => {
            let Some(file) = file.as_str() else {
                return State::Current;
            };
            let file = expand_home(file, &herd.paths.home);
            let path = herd.paths.definitions.prompt_location(&file);
            // An unreadable prompt fails the herd's checks, which say so.
            let Ok(text) = herd.paths.definitions.read_prompt(&file) else {
                return State::Current;
            };
            let source = path.display().to_string();
            match edit.place(&text) {
                Placed::Has => return State::Current,
                Placed::Edited(_) => {
                    let edit = Box::new(edit);
                    return State::Pending(vec![Change::Prompt { file, edit }], None);
                }
                Placed::Unplaced { matches } => (Some(matches), source, text),
                Placed::Unquotable => (None, source, text),
            }
        }
        (None, None) => return State::Current,
    };
    let reason = match matches {
        Some(n) => format!("{} in {source}", edit.unplaced(n)),
        None => format!("{source}'s quoting can't hold it as written"),
    };
    State::Tailored(HandEdit {
        reason,
        places: vec![format!("{source}, {}", edit.place_name())],
        snippet: edit.snippet(&prompt),
    })
}

/// Where `herd`'s lead prompt is: its prompt file, or the herd file's `[lead]`.
pub fn lead_prompt_place(paths: &Paths, herd: &str) -> String {
    let doc: Option<DocumentMut> = (paths.definitions.read(herd).ok()).and_then(|t| t.parse().ok());
    let file = (doc.as_ref())
        .and_then(|doc| table_at(doc, &["lead"])?.get("prompt_file")?.as_str())
        .map(|file| expand_home(file, &paths.home));
    match (file, paths.definitions.location(herd)) {
        (Some(file), _) => paths
            .definitions
            .prompt_location(&file)
            .display()
            .to_string(),
        (None, Ok(herd_file)) => format!("{}: [lead]'s prompt", herd_file.display()),
        (None, Err(_)) => "[lead]'s prompt".to_string(),
    }
}

/// The table at the path of keys `at`, such as `["template", "grill"]`.
fn table_at<'a>(doc: &'a DocumentMut, at: &[&str]) -> Option<&'a dyn toml_edit::TableLike> {
    at.iter()
        .try_fold(doc.as_item(), |item, key| item.get(key))?
        .as_table_like()
}

/// Makes `edit` in the inline prompt as it reads now, so a hand edit made
/// while the offer waited is kept.
fn place_inline(doc: &mut DocumentMut, at: &[&str], edit: &dyn PromptEdit) {
    let table = at
        .iter()
        .try_fold(doc.as_item_mut(), |item, key| item.get_mut(key))
        .and_then(Item::as_table_like_mut);
    let Some(table) = table else {
        return;
    };
    let placed = table
        .get("prompt")
        .and_then(Item::as_value)
        .and_then(|v| edit.place_in_toml(v));
    if let Some(Placed::Edited(new)) = placed {
        table.insert("prompt", Item::Value(new));
    }
}

/// Says why nothing is written to `file`, found changed since its change was worked out.
fn not_applied(out: &mut dyn Write, file: &Path, why: &str) -> Result<()> {
    writeln!(out, "Not applied: {} {why}.", file.display())?;
    Ok(())
}

const NO_LONGER_TAKES: &str = "changed and no longer takes it";

/// Why a prompt found changed since it was offered isn't edited, `placed` being
/// the edit on it as it reads now.
fn why_not_placed(placed: &Placed<String>) -> &'static str {
    match placed {
        Placed::Has => "already has this change",
        _ => NO_LONGER_TAKES,
    }
}

/// Prompt file `file` as it reads now and `edit` placed in it.
fn placed_in_file(
    paths: &Paths,
    file: &Path,
    edit: &dyn PromptEdit,
) -> Result<(String, Placed<String>)> {
    let was = paths
        .definitions
        .read_prompt(file)
        .with_context(|| format!("read {}", paths.definitions.prompt_location(file).display()))?;
    let placed = edit.place(&was);
    Ok((was, placed))
}

fn follow_ups_ready(herd: &Herd) -> State {
    // As init writes it, so a lead inheriting the switch keeps it.
    let on = herd.defaults.follow_ups_ready.unwrap_or(false);
    match herd.doc.get("lead").and_then(Item::as_table_like) {
        Some(lead) if !lead.contains_key("follow_ups_ready") => State::Pending(
            vec![Change::Herd(Box::new(move |doc| {
                if let Some(lead) = doc.get_mut("lead").and_then(Item::as_table_like_mut) {
                    lead.insert("follow_ups_ready", value(on));
                }
            }))],
            None,
        ),
        _ => State::Current,
    }
}

fn new_tasks(herd: &Herd) -> State {
    match herd.doc.get("lead").and_then(Item::as_table_like) {
        Some(lead) if lead.contains_key(NEW_CARDS) => State::Pending(
            vec![Change::Herd(Box::new(|doc| {
                if let Some(lead) = doc.get_mut("lead").and_then(Item::as_table_like_mut) {
                    rename_new_cards(lead);
                }
            }))],
            None,
        ),
        _ => State::Current,
    }
}

fn merged_repo(herd: &Herd) -> State {
    let merged = herd
        .doc
        .get("template")
        .and_then(|t| t.get("issue"))
        .and_then(|t| t.get("merged"))
        .and_then(Item::as_str);
    let Some(merged) = merged else {
        return State::Current;
    };
    let names_repo = merged
        .split_whitespace()
        .any(|word| word == "--repo" || word == "-R" || word.starts_with("--repo="));
    if names_repo || !merged.contains("gh pr list") {
        return State::Current;
    }
    let token = merged
        .split_once("gh pr list")
        .map(|(before, _)| before)
        .filter(|before| before.starts_with("GH_TOKEN="))
        .unwrap_or_default();
    let command = format!(
        "{token}gh pr list --repo <owner>/<name> --head {{branch}} --state merged \
         --json number --jq '.[].number' | grep ."
    );
    State::Tailored(HandEdit {
        reason: "this herd's own value is kept".into(),
        places: vec!["[template.issue]".into()],
        snippet: format!("merged = {}", Value::from(command)),
    })
}

fn merged_pr_numbers(herd: &Herd) -> State {
    match name_merges(&mut herd.doc.clone()) {
        true => State::Pending(
            vec![Change::Herd(Box::new(|doc| {
                name_merges(doc);
            }))],
            None,
        ),
        false => State::Current,
    }
}

/// Has each template's `merged` that ends in an older form print PR numbers
/// (D471), its comments kept; whether any did.
fn name_merges(doc: &mut DocumentMut) -> bool {
    let mut named = false;
    let templates = doc.get_mut("template").and_then(Item::as_table_like_mut);
    for (_, template) in templates.into_iter().flat_map(|t| t.iter_mut()) {
        let merged = template
            .as_table_like_mut()
            .and_then(|t| t.get_mut("merged"))
            .and_then(Item::as_value_mut);
        if let Some(merged) = merged
            && let Some(new) = merged_numbers::naming_merges(merged)
        {
            *merged = new;
            named = true;
        }
    }
    named
}

/// Offers `herd`, or every herd, its pending migrations, writing to `out`.
pub fn upgrade(
    paths: &Paths,
    herd: Option<&str>,
    mut how: Upgrade,
    out: &mut dyn Write,
) -> Result<()> {
    let herd_named = herd.is_some();
    let herds = match herd {
        Some(herd) => vec![herd.to_string()],
        None => paths.definitions.names()?,
    };
    let mut leftovers = Leftovers::new(paths);
    let outcome = upgrade_herds(
        paths,
        &herds,
        herd_named,
        &mut how,
        &mut leftovers,
        &mut *out,
    );
    // A run stopped partway still says where what it left is.
    let told = leftovers.tell(out);
    outcome.and(told)
}

fn upgrade_herds(
    paths: &Paths,
    herds: &[String],
    herd_named: bool,
    how: &mut Upgrade,
    leftovers: &mut Leftovers,
    out: &mut dyn Write,
) -> Result<()> {
    let mut backups = Backups::new(how.now);
    for herd in herds {
        // A name that can't be a herd's fails the run rather than being skipped.
        paths.definitions.location(herd)?;
        if let Err(invalid) = super::checked_alone(herd, paths) {
            if herd_named {
                bail!("{herd}: {invalid}");
            }
            writeln!(out, "{herd}: skipped, {invalid}")?;
            continue;
        }
        upgrade_herd(paths, herd, how, &mut backups, leftovers, out)
            .with_context(|| format!("upgrade {herd}"))?;
    }
    Ok(())
}

/// Each valid herd's pending migration ids, declined ones left out, for
/// the herds that have any.
pub fn pending(
    paths: &Paths,
    local_tracker: &dyn Fn(&Path) -> Option<bool>,
    lacks_wayfinding_setup: &dyn Fn(&str) -> bool,
) -> Result<Vec<(String, Vec<&'static str>)>> {
    let defaults = lead_defaults(paths)?;
    let mut pending = vec![];
    for herd in paths.definitions.names()? {
        if super::checked_alone(&herd, paths).is_err() {
            continue;
        }
        let ids = offered(
            paths,
            &herd,
            &defaults,
            local_tracker,
            lacks_wayfinding_setup,
        )?;
        if !ids.is_empty() {
            pending.push((herd, ids.iter().map(|m| m.id).collect()));
        }
    }
    Ok(pending)
}

/// `n new feature(s)`.
pub fn new_features(n: usize) -> String {
    match n {
        1 => "1 new feature".to_string(),
        n => format!("{n} new features"),
    }
}

fn offered(
    paths: &Paths,
    herd: &str,
    defaults: &SwitchValues,
    local_tracker: &dyn Fn(&Path) -> Option<bool>,
    lacks_wayfinding_setup: &dyn Fn(&str) -> bool,
) -> Result<Vec<&'static Migration>> {
    let declined = load(paths, herd)?.declined;
    let file = paths.definitions.location(herd)?;
    let doc: DocumentMut = paths
        .definitions
        .read(herd)?
        .parse()
        .with_context(|| file.display().to_string())?;
    Ok(MIGRATIONS
        .iter()
        .filter(|m| !declined.iter().any(|id| id == m.id))
        .filter(|m| {
            let herd = Herd {
                name: herd,
                doc: &doc,
                defaults,
                paths,
                local_tracker,
                lacks_wayfinding_setup,
            };
            !matches!((m.state)(&herd), State::Current)
        })
        .collect())
}

fn upgrade_herd(
    paths: &Paths,
    herd: &str,
    how: &mut Upgrade,
    backups: &mut Backups,
    leftovers: &mut Leftovers,
    out: &mut dyn Write,
) -> Result<()> {
    let file = paths.definitions.location(herd)?;
    let defaults = lead_defaults(paths)?;
    let state = |migration: &Migration, doc: &DocumentMut| {
        (migration.state)(&Herd {
            name: herd,
            doc,
            defaults: &defaults,
            paths,
            local_tracker: how.local_tracker,
            lacks_wayfinding_setup: how.lacks_wayfinding_setup,
        })
    };
    let pending = offered(
        paths,
        herd,
        &defaults,
        how.local_tracker,
        how.lacks_wayfinding_setup,
    )?;
    if pending.is_empty() {
        writeln!(out, "herd {herd} is up to date")?;
        return Ok(());
    }
    let Some(input) = how.terminal.as_deref_mut() else {
        let ids: Vec<_> = pending.iter().map(|m| m.id).collect();
        writeln!(
            out,
            "{herd}: {}: {}",
            new_features(ids.len()),
            ids.join(", ")
        )?;
        writeln!(out, "  run: loopherd herd upgrade {herd}")?;
        return Ok(());
    };
    // A yes to grill-batch leaves the grill's prompt to reword, not pending until then.
    let adds_batch = pending.iter().any(|m| m.id == GRILL_BATCH_STEP);
    let declined = load(paths, herd)?.declined;
    let follows = |m: &Migration| {
        adds_batch && m.id == GRILL_LEAVES_BATCH_STEP && !declined.iter().any(|id| id == m.id)
    };
    let steps = (MIGRATIONS.iter()).filter(|m| pending.iter().any(|p| p.id == m.id) || follows(m));
    for migration in steps {
        // Read again: an earlier answer may have written the file.
        let doc: DocumentMut = paths
            .definitions
            .read(herd)?
            .parse()
            .with_context(|| file.display().to_string())?;
        let header = format!("{} — {}", migration.id, migration.explanation);
        let decline = |declined: bool, backups: &mut Backups, leftovers: &mut Leftovers| {
            if declined {
                edit(paths, herd, Some(backups), |doc| {
                    add_declined(doc, migration.id);
                    Ok(true)
                })?;
                leftovers.settle(herd, migration.id);
            }
            anyhow::Ok(())
        };
        let declined = match state(migration, &doc) {
            State::Current => continue,
            State::Pending(changes, by_hand) => {
                writeln!(out, "{header}")?;
                if migration.lead_reads_at_start && how.running_leads.contains(herd) {
                    writeln!(
                        out,
                        "lead-{herd} is running; it reads this at its next restart or revive."
                    )?;
                }
                let mut offered = vec![];
                // Prompt files changed since the state above was read.
                let mut dropped = vec![];
                for change in changes {
                    let (shown, was, now) = match &change {
                        Change::Herd(change) => {
                            let mut after = doc.clone();
                            change(&mut after);
                            (file.clone(), doc.to_string(), after.to_string())
                        }
                        Change::Prompt { file, edit } => {
                            let path = paths.definitions.prompt_location(file);
                            match placed_in_file(paths, file, edit.as_ref())? {
                                (was, Placed::Edited(now)) => (path, was, now),
                                (_, placed) => {
                                    dropped.push((path, why_not_placed(&placed)));
                                    continue;
                                }
                            }
                        }
                    };
                    let shown = shown.display().to_string();
                    let diff = similar::TextDiff::from_lines(&was, &now);
                    write!(out, "{}", diff.unified_diff().header(&shown, &shown))?;
                    offered.push(change);
                }
                if let Some(by_hand) = &by_hand {
                    leftovers.save(herd, migration, [&by_hand.left(&file)], "");
                    by_hand.show(out, "Left for a hand edit")?;
                }
                if offered.is_empty() {
                    for (path, why) in dropped {
                        not_applied(out, &path, why)?;
                    }
                    continue;
                }
                let rename = LOCAL_RENAMES.iter().find(|r| r.migration == migration.id);
                let kept = || rename.and_then(|r| keeps_old_name(how.members, herd, r));
                if let Some(why) = kept() {
                    writeln!(out, "Not applied: {why}.")?;
                    continue;
                }
                if ask(input, out, "Apply?", true)? {
                    // Held through the edit, so no feed that read the old name starts a member.
                    let held = rename.map(|_| how.members.hold_feed()).transpose();
                    let _feed = match held {
                        Ok(held) => held,
                        Err(e) => {
                            writeln!(out, "Not applied: {e:#}.")?;
                            continue;
                        }
                    };
                    if let Some(why) = kept() {
                        writeln!(out, "Not applied: {why}.")?;
                        continue;
                    }
                    for change in offered {
                        let pending = |doc: &DocumentMut| state(migration, doc);
                        apply(paths, herd, &pending, change, backups, out)?;
                    }
                    if by_hand.is_none() {
                        leftovers.settle(herd, migration.id);
                    }
                    false
                } else {
                    true
                }
            }
            State::Template(name) => {
                writeln!(out, "{header}")?;
                let offer = (how.render)(herd, name).and_then(|new| {
                    let mut after = doc.clone();
                    add_template(&mut after, name, &new.table)?;
                    if let Some(queue) = &new.queue
                        && unroutable(&doc, name, queue).is_none()
                    {
                        route(&mut after, queue)?;
                    }
                    Ok((new, after))
                });
                let (new, after) = match offer {
                    Ok(offer) => offer,
                    Err(e) => {
                        writeln!(out, "Not applied: can't render it: {e:#}")?;
                        // The doc's fault, so a yes would decline the template for good over it.
                        if e.downcast_ref::<crate::init::LabelsDocError>().is_some() {
                            writeln!(
                                out,
                                "Run loopherd herd upgrade {herd} again once that doc is fixed."
                            )?;
                            continue;
                        }
                        let stop = ask(input, out, "Stop offering this?", false)?;
                        decline(stop, backups, leftovers)?;
                        continue;
                    }
                };
                let prompt = new
                    .prompt
                    .as_ref()
                    .map(|(name, text)| (Path::new(name), text));
                let unrouted = new
                    .queue
                    .as_ref()
                    .and_then(|queue| Some((queue, unroutable(&doc, name, queue)?)));
                if let Some((queue, reason)) = unrouted {
                    let mut snippet = DocumentMut::new();
                    let changed = changed_keys(queue);
                    let mut keys = Table::new();
                    for (key, item) in queue.after.iter() {
                        if changed.contains(&key) {
                            let key = queue.after.key(key).expect("an iterated key");
                            keys.insert_formatted(key, item.clone());
                        }
                    }
                    snippet.insert("queue", Item::Table(keys));
                    let snippet = format!("{snippet}\n{}", new.table);
                    let mut left = vec![Leftover {
                        place: format!("{}: [queue] and [template.{name}]", file.display()),
                        why: reason.clone(),
                        text: snippet.clone(),
                        for_lead: false,
                    }];
                    let missing = (prompt.as_ref())
                        .filter(|(prompt, _)| !paths.definitions.has_prompt(prompt));
                    left.extend(missing.map(|(prompt, text)| {
                        Leftover {
                            place: paths
                                .definitions
                                .prompt_location(prompt)
                                .display()
                                .to_string(),
                            why: format!("[template.{name}], which names it, wasn't added"),
                            text: text.to_string(),
                            for_lead: false,
                        }
                    }));
                    left.extend(beyond_herd_file(&new).cloned());
                    leftovers.save(
                        herd,
                        migration,
                        &left,
                        "These go together: place all of them or none.",
                    );
                    writeln!(
                        out,
                        "Not applied: {reason}. Together they belong in {}:",
                        file.display()
                    )?;
                    show_indented(out, &snippet)?;
                    match &prompt {
                        Some((prompt, _)) if paths.definitions.has_prompt(prompt) => writeln!(
                            out,
                            "The prompt it names, {}, exists and is kept.",
                            paths.definitions.prompt_location(prompt).display()
                        )?,
                        Some((prompt, text)) => {
                            writeln!(
                                out,
                                "And the prompt it names belongs in {}:",
                                paths.definitions.prompt_location(prompt).display()
                            )?;
                            show_indented(out, text)?;
                        }
                        None => {}
                    }
                    show_by_hand(out, &new.elsewhere)?;
                    show_undone(out, &new)?;
                    ask(input, out, "Stop offering this?", false)?
                } else if let Some((prompt, _)) = prompt
                    .as_ref()
                    .filter(|(prompt, _)| paths.definitions.has_prompt(prompt))
                {
                    let path = paths.definitions.prompt_location(prompt);
                    let mut left = vec![Leftover {
                        place: format!("{}: [template.{name}]", file.display()),
                        why: format!(
                            "{} already exists, and upgrade never replaces a prompt",
                            path.display()
                        ),
                        text: new.table.clone(),
                        for_lead: false,
                    }];
                    left.extend(beyond_herd_file(&new).cloned());
                    let note = format!(
                        "Or, if the human says so, delete {} to have this change offered again.",
                        path.display()
                    );
                    leftovers.save(herd, migration, &left, &note);
                    writeln!(
                        out,
                        "Not applied: {} already exists, and upgrade never replaces a prompt.",
                        path.display()
                    )?;
                    writeln!(out, "The template belongs in {}:", file.display())?;
                    for line in new.table.lines() {
                        writeln!(out, "  {line}")?;
                    }
                    writeln!(
                        out,
                        "Or delete {} to have this change offered again.",
                        path.display()
                    )?;
                    show_by_hand(out, &new.elsewhere)?;
                    show_undone(out, &new)?;
                    ask(input, out, "Stop offering this?", false)?
                } else {
                    let (was, now) = (doc.to_string(), after.to_string());
                    let shown = file.display().to_string();
                    let diff = similar::TextDiff::from_lines(&was, &now);
                    write!(out, "{}", diff.unified_diff().header(&shown, &shown))?;
                    if let Some((prompt, text)) = &prompt {
                        let diff = similar::TextDiff::from_lines("", text.as_str());
                        let shown = paths
                            .definitions
                            .prompt_location(prompt)
                            .display()
                            .to_string();
                        write!(out, "{}", diff.unified_diff().header("/dev/null", &shown))?;
                    }
                    if !new.elsewhere.is_empty() {
                        let note = format!(
                            "This goes with [template.{name}]: place it only if {} has that \
                             template.",
                            file.display()
                        );
                        let left = new.elsewhere.iter().map(|e| &e.left);
                        leftovers.save(herd, migration, left, &note);
                    }
                    show_by_hand(out, &new.elsewhere)?;
                    show_offer(out, &new)?;
                    if ask(input, out, "Apply?", true)? {
                        if let Some((prompt, text)) = &prompt {
                            paths.definitions.create_prompt(prompt, text)?;
                        }
                        let mut named = false;
                        let added = edit(paths, herd, Some(backups), |doc| {
                            named = prompt
                                .as_ref()
                                .is_some_and(|(prompt, _)| names_prompt(doc, paths, prompt));
                            // Added since it was read, by hand or another run.
                            if doc.get("template").and_then(|t| t.get(name)).is_some() {
                                return Ok(false);
                            }
                            if let Some(queue) = &new.queue
                                && unroutable(doc, name, queue).is_some()
                            {
                                return Ok(false);
                            }
                            if let Some(queue) = &new.queue {
                                route(doc, queue)?;
                            }
                            add_template(doc, name, &new.table)?;
                            Ok(true)
                        });
                        if !matches!(added, Ok(true))
                            && !named
                            && let Some((prompt, text)) = &prompt
                        {
                            let _ = paths.definitions.remove_prompt(prompt, text);
                        }
                        if !added? {
                            writeln!(
                                out,
                                "Not applied: {} changed while the offer waited.",
                                file.display()
                            )?;
                        } else {
                            if new.elsewhere.is_empty() {
                                leftovers.settle(herd, migration.id);
                            }
                            if let Some(on_apply) = &new.on_apply {
                                let by = migration_named(on_apply.offered_by);
                                show_outcomes(out, &(on_apply.run)(), herd, by, leftovers)?;
                            }
                        }
                        false
                    } else {
                        true
                    }
                }
            }
            State::WayfindingSetup => {
                let setup = match (how.wayfinding_setup)(herd) {
                    Ok(setup) => setup,
                    Err(e) => {
                        writeln!(out, "{header}")?;
                        writeln!(out, "Not applied: can't work it out: {e:#}")?;
                        continue;
                    }
                };
                let applies = !setup.edits.is_empty() || !setup.creates.is_empty();
                if !applies && setup.by_hand.is_empty() {
                    continue;
                }
                writeln!(out, "{header}")?;
                for RepoEdit { path, was, now } in &setup.edits {
                    let shown = path.display().to_string();
                    let diff = similar::TextDiff::from_lines(was, now);
                    write!(out, "{}", diff.unified_diff().header(&shown, &shown))?;
                }
                show_elsewhere(out, &setup.creates)?;
                if !applies {
                    let note = match &setup.again_once {
                        Some(once) => format!(
                            "Or run `loopherd herd upgrade {herd}` again once {once}, and it may \
                             place this itself."
                        ),
                        None => String::new(),
                    };
                    let left = setup.by_hand.iter().map(|b| &b.left);
                    leftovers.save(herd, migration, left, &note);
                    show_by_hand(out, &setup.by_hand)?;
                    if let Some(once) = &setup.again_once {
                        writeln!(out, "Run loopherd herd upgrade {herd} again once {once}.")?;
                        continue;
                    }
                    ask(input, out, "Stop offering this?", false)?
                } else if ask(input, out, "Apply?", true)? {
                    show_outcomes(out, &(setup.run)(), herd, migration, leftovers)?;
                    false
                } else {
                    show_by_hand(out, &setup.by_hand)?;
                    true
                }
            }
            State::Tailored(by_hand) => {
                writeln!(out, "{header}")?;
                leftovers.save(herd, migration, [&by_hand.left(&file)], "");
                by_hand.show(out, "Not applied")?;
                ask(input, out, "Stop offering this?", false)?
            }
        };
        decline(declined, backups, leftovers)?;
    }
    Ok(())
}

/// Makes `change`, worked out again as its file reads now, so a hand edit
/// made while the offer waited is kept; `pending` is the migration's state
/// over a herd file.
fn apply(
    paths: &Paths,
    herd: &str,
    pending: &dyn Fn(&DocumentMut) -> State,
    change: Change,
    backups: &mut Backups,
    out: &mut dyn Write,
) -> Result<()> {
    match change {
        Change::Herd(_) => {
            let mut why = NO_LONGER_TAKES;
            let applied = edit(paths, herd, Some(backups), |doc| {
                let change = match pending(doc) {
                    State::Pending(changes, _) => changes.into_iter().find_map(|c| match c {
                        Change::Herd(change) => Some(change),
                        Change::Prompt { .. } => None,
                    }),
                    State::Current => {
                        // Current also means the migration is no longer for this herd.
                        why = "changed and no longer needs it";
                        None
                    }
                    _ => None,
                };
                let Some(change) = change else {
                    return Ok(false);
                };
                change(doc);
                Ok(true)
            })?;
            if !applied {
                not_applied(out, &paths.definitions.location(herd)?, why)?;
            }
        }
        Change::Prompt { file, edit } => {
            let mut why = NO_LONGER_TAKES;
            let applied = paths.definitions.update_prompt(
                &file,
                Box::new(|was, _| match edit.place(was) {
                    Placed::Edited(now) => {
                        paths.definitions.back_up(Backed::Prompt(&file), backups)?;
                        Ok(Some(now))
                    }
                    placed => {
                        why = why_not_placed(&placed);
                        Ok(None)
                    }
                }),
            )?;
            if !applied {
                let path = paths.definitions.prompt_location(&file);
                not_applied(out, &path, why)?;
            }
        }
    }
    Ok(())
}

fn show_offer(out: &mut dyn Write, new: &NewTemplate) -> Result<()> {
    let changes = match &new.on_apply {
        Some(on_apply) => (on_apply.offer)(),
        None => vec![],
    };
    if changes.is_empty() {
        return Ok(());
    }
    show_elsewhere(out, &[("A yes also:".to_string(), changes.join("\n"))])
}

fn show_undone(out: &mut dyn Write, new: &NewTemplate) -> Result<()> {
    match &new.on_apply {
        Some(on_apply) => show_by_hand(out, &on_apply.undone),
        None => Ok(()),
    }
}

fn show_elsewhere(out: &mut dyn Write, elsewhere: &[(String, String)]) -> Result<()> {
    for (heading, text) in elsewhere {
        writeln!(out, "{heading}")?;
        show_indented(out, text)?;
    }
    Ok(())
}

fn show_by_hand(out: &mut dyn Write, by_hand: &[ByHand]) -> Result<()> {
    for ByHand { heading, left } in by_hand {
        writeln!(out, "{heading}")?;
        show_indented(out, &left.text)?;
    }
    Ok(())
}

fn show_indented(out: &mut dyn Write, text: &str) -> Result<()> {
    for line in text.lines() {
        match line {
            "" => writeln!(out)?,
            line => writeln!(out, "  {line}")?,
        }
    }
    Ok(())
}

/// Shows what a yes did, and saves what it left as `migration`'s entry.
fn show_outcomes(
    out: &mut dyn Write,
    outcomes: &[Outcome],
    herd: &str,
    migration: &Migration,
    leftovers: &mut Leftovers,
) -> Result<()> {
    let left: Vec<_> = (outcomes.iter())
        .filter_map(|outcome| match outcome {
            Outcome::Done(_) => None,
            Outcome::Left(by_hand) => Some(&by_hand.left),
        })
        .collect();
    match left.is_empty() {
        true => leftovers.settle(herd, migration.id),
        false => leftovers.save(herd, migration, left, ""),
    }
    for outcome in outcomes {
        match outcome {
            Outcome::Done(line) => writeln!(out, "{line}")?,
            Outcome::Left(by_hand) => show_by_hand(out, std::slice::from_ref(by_hand))?,
        }
    }
    Ok(())
}

/// What goes with a template that isn't added, outside the herd file and its prompt.
fn beyond_herd_file(new: &NewTemplate) -> impl Iterator<Item = &Leftover> {
    let undone = new.on_apply.iter().flat_map(|on_apply| &on_apply.undone);
    new.elsewhere.iter().chain(undone).map(|b| &b.left)
}

fn migration_named(id: &str) -> &'static Migration {
    (MIGRATIONS.iter().find(|m| m.id == id)).expect("a migration of this table")
}

/// Whether the lead or a template of `doc` names `prompt` as its prompt file.
fn names_prompt(doc: &DocumentMut, paths: &Paths, prompt: &Path) -> bool {
    let templates = doc.get("template").and_then(Item::as_table_like);
    let tables = templates
        .into_iter()
        .flat_map(|t| t.iter().map(|(_, item)| item))
        .chain(doc.get("lead"));
    tables
        .filter_map(|t| t.as_table_like()?.get("prompt_file")?.as_str())
        .any(|f| {
            let f = expand_home(f, &paths.home);
            paths.definitions.same_prompt(&f, prompt)
        })
}

/// The migration a herd whose lead merges with `--merge` has no use for.
pub const SQUASH_MERGE: &str = "squash-merge";

pub fn add_declined(doc: &mut DocumentMut, id: &str) {
    match doc.get_mut("declined").and_then(Item::as_array_mut) {
        Some(declined) if declined.iter().any(|d| d.as_str() == Some(id)) => {}
        Some(declined) => declined.push(id),
        None => {
            let mut declined = Array::new();
            declined.push(id);
            doc.insert("declined", value(declined));
        }
    }
}

/// A yes or no to `question` read from `input`, Enter taking `default`.
fn ask(
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    question: &str,
    default: bool,
) -> Result<bool> {
    let options = if default { "[Y/n]" } else { "[y/N]" };
    loop {
        write!(out, "{question} {options} ")?;
        out.flush()?;
        let mut line = String::new();
        if input.read_line(&mut line)? == 0 {
            bail!("no answer to {question:?}; stopped");
        }
        match line.trim().to_ascii_lowercase().as_str() {
            "" => return Ok(default),
            "y" | "yes" => return Ok(true),
            "n" | "no" => return Ok(false),
            _ => writeln!(out, "answer y or n")?,
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;

    use super::*;

    struct NoMembers;

    impl Members for NoMembers {
        fn unreleased(&self, _: &str, _: &str) -> Result<Vec<String>> {
            Ok(vec![])
        }

        fn hold_feed(&self) -> Result<Held> {
            bail!("nothing here renames")
        }
    }

    const LED: &str = r#"# Herd h
repo = "/src/repo"

[queue]
template = "issue"
source = "list"
max = 2

[template.issue]
params = ["number"]
prompt = "work {number}"
done = "exit 0"

[template.grill]
params = ["number"]
attended = true
prompt = "grill {number}"

[template.wayfinding]
params = ["number"]
prompt = "answer {number}"

[template.grill-batch]
params = ["number"]
prompt = "batch {number}"

[template.groom]
params = []
slot = false
prompt = "groom"

[lead]
prompt = "lead {herd} to {herd} drained in {review_rounds} rounds"
# From [lead_defaults] when init ran.
merge = false # the human merges
"#;

    fn herds(text: &str) -> (tempfile::TempDir, Paths) {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        fs::create_dir(paths.herds_dir()).unwrap();
        fs::write(paths.herds_dir().join("h.toml"), text).unwrap();
        (dir, paths)
    }

    fn text(paths: &Paths) -> String {
        fs::read_to_string(paths.herds_dir().join("h.toml")).unwrap()
    }

    fn at(stamp: &str) -> SystemTime {
        humantime::parse_rfc3339(stamp).unwrap()
    }

    fn render(_herd: &str, template: &str) -> Result<NewTemplate> {
        Ok(match template {
            "grill" => NewTemplate {
                table:
                    "# Started live.\n[template.grill]\nparams = [\"number\"]\nattended = true\n\
                        prompt_file = \"h-grill.md\"\n"
                        .into(),
                prompt: Some(("h-grill.md".into(), "grill {number}\n".into())),
                queue: None,
                elsewhere: vec![],
                on_apply: None,
            },
            "wayfinding" => NewTemplate {
                table:
                    "[template.wayfinding]\nparams = [\"number\"]\nprompt = \"answer {number}\"\n"
                        .into(),
                prompt: None,
                queue: Some(RoutedQueue {
                    before: queue(
                        "template = \"issue\"\n# Prints tasks.\nsource = \"list\"\nmax = 2\n",
                    ),
                    after: queue(
                        "templates = [\"issue\", \"wayfinding\"]\n# Prints routed tasks.\n\
                         source = \"routed list\"\nmax = 2\n",
                    ),
                }),
                elsewhere: vec![],
                on_apply: None,
            },
            "grill-batch" => NewTemplate {
                table:
                    "[template.grill-batch]\nparams = [\"number\"]\nprompt = \"batch {number}\"\n"
                        .into(),
                prompt: None,
                queue: None,
                elsewhere: vec![],
                on_apply: None,
            },
            _ => bail!("no template {template}"),
        })
    }

    fn queue(keys: &str) -> Table {
        let doc: DocumentMut = format!("[queue]\n{keys}").parse().unwrap();
        doc["queue"].as_table().unwrap().clone()
    }

    /// Runs an upgrade of `herd` answering `answers` on a terminal; what it printed.
    fn answered(paths: &Paths, herd: Option<&str>, answers: &str, leads: &[&str]) -> String {
        let running_leads = leads.iter().map(|h| h.to_string()).collect();
        let mut input = answers.as_bytes();
        let mut out = vec![];
        let how = Upgrade {
            running_leads: &running_leads,
            now: at("2026-11-24T10:00:00Z"),
            terminal: Some(&mut input),
            render: &render,
            local_tracker: &|_| Some(false),
            members: &NoMembers,
            lacks_wayfinding_setup: &|_| false,
            wayfinding_setup: &|_| bail!("nothing lacking"),
        };
        upgrade(paths, herd, how, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn a_yes_adds_follow_ups_ready_to_the_lead_keeping_comments_and_layout() {
        let (_dir, paths) = herds(LED);
        answered(&paths, Some("h"), "\n", &[]);
        assert_eq!(
            text(&paths),
            LED.replace(
                "merge = false # the human merges\n",
                "merge = false # the human merges\nfollow_ups_ready = false\n"
            )
        );
    }

    #[test]
    fn an_offer_prints_its_id_explanation_and_a_diff_of_just_that_change() {
        let (_dir, paths) = herds(LED);
        let file = paths.herds_dir().join("h.toml").display().to_string();
        let printed = answered(&paths, Some("h"), "n\n", &[]);
        assert_eq!(
            printed,
            format!(
                "lead-follow-ups-ready — Writes the lead's follow_ups_ready switch as [lead_defaults] sets it, else off.\n\
                 On, the lead files a reviewer's in-scope follow-ups ready for agents.\n\
                 --- {file}\n\
                 +++ {file}\n\
                 @@ -33,3 +33,4 @@\n \
                 prompt = \"lead {{herd}} to {{herd}} drained in {{review_rounds}} rounds\"\n \
                 # From [lead_defaults] when init ran.\n \
                 merge = false # the human merges\n\
                 +follow_ups_ready = false\n\
                 Apply? [Y/n] "
            )
        );
    }

    #[test]
    fn a_no_declines_it_in_the_herd_file_and_it_is_not_offered_again() {
        let (_dir, paths) = herds(LED);
        answered(&paths, Some("h"), "n\n", &[]);
        assert_eq!(
            text(&paths),
            LED.replace(
                "repo = \"/src/repo\"\n",
                "repo = \"/src/repo\"\ndeclined = [\"lead-follow-ups-ready\"]\n"
            )
        );
        assert_eq!(
            super::super::checked_repo(&paths, "h"),
            Ok("/src/repo".into())
        );
        assert_eq!(
            answered(&paths, Some("h"), "", &[]),
            "herd h is up to date\n"
        );
    }

    #[test]
    fn a_herd_that_has_follow_ups_ready_or_no_lead_is_up_to_date() {
        let has_it = LED.replace("merge = false", "follow_ups_ready = true\nmerge = false");
        let unled = &LED[..LED.find("[lead]").unwrap()];
        for herd in [has_it.as_str(), unled] {
            let (_dir, paths) = herds(herd);
            assert_eq!(
                answered(&paths, Some("h"), "", &[]),
                "herd h is up to date\n"
            );
            assert_eq!(text(&paths), herd);
        }
    }

    #[test]
    fn a_running_lead_is_told_it_reads_the_switch_at_its_next_start() {
        let (_dir, paths) = herds(LED);
        let printed = answered(&paths, Some("h"), "y\n", &["h"]);
        assert!(
            printed.contains(
                "ready for agents.\nlead-h is running; it reads this at its next restart or revive.\n---"
            ),
            "{printed}"
        );
    }

    /// LED with follow_ups_ready, so only lead-new-tasks is pending, and `new_cards`.
    fn with_new_cards() -> String {
        LED.replace(
            "merge = false # the human merges\n",
            "merge = false # the human merges\nfollow_ups_ready = false\n\
             # Files follow-ups.\nnew_cards = true # mine\n",
        )
    }

    #[test]
    fn a_yes_renames_new_cards_to_new_tasks_keeping_its_value_and_comments() {
        let (_dir, paths) = herds(&with_new_cards());
        let file = paths.herds_dir().join("h.toml").display().to_string();
        let printed = answered(&paths, Some("h"), "y\n", &["h"]);
        assert_eq!(
            text(&paths),
            with_new_cards().replace("new_cards = true", "new_tasks = true")
        );
        assert!(
            printed.starts_with(&format!(
                "lead-new-tasks — Renames the lead's new_cards switch to new_tasks, its name now,\n\
                 keeping its value; loopherd still reads new_cards.\n\
                 lead-h is running; it reads this at its next restart or revive.\n\
                 --- {file}\n"
            )),
            "{printed}"
        );
        assert!(
            printed.contains("-new_cards = true # mine\n+new_tasks = true # mine\n"),
            "{printed}"
        );
        assert_eq!(
            answered(&paths, Some("h"), "", &[]),
            "herd h is up to date\n"
        );
    }

    #[test]
    fn a_lead_without_new_cards_has_nothing_to_rename() {
        let current = with_new_cards().replace("new_cards", "new_tasks");
        let (_dir, paths) = herds(&current);
        assert_eq!(
            answered(&paths, Some("h"), "", &[]),
            "herd h is up to date\n"
        );
        assert_eq!(text(&paths), current);
    }

    const MERGED_BY_HAND: &str = "merged = \"GH_TOKEN=$(gh auth token --user me) gh pr list --head {branch} --state merged --json number --jq '.[].number' | grep .\"\n";

    fn unled_with(merged: &str) -> String {
        let unled = &LED[..LED.find("[lead]").unwrap()];
        unled.replace(
            "done = \"exit 0\"\n",
            &format!("done = \"exit 0\"\n{merged}"),
        )
    }

    #[test]
    fn a_merged_check_naming_its_repo_is_up_to_date() {
        let herd = unled_with(
            "merged = \"gh pr list --repo o/r --head {branch} --state merged --json number --jq '.[].number' | grep .\"\n",
        );
        let (_dir, paths) = herds(&herd);
        assert_eq!(
            answered(&paths, Some("h"), "", &[]),
            "herd h is up to date\n"
        );
    }

    #[test]
    fn a_merged_check_without_its_repo_is_shown_not_changed() {
        let herd = unled_with(MERGED_BY_HAND);
        let (dir, paths) = herds(&herd);
        let printed = answered(&paths, Some("h"), "\n", &[]);
        assert_eq!(
            before_block(&printed),
            "merged-repo — Names the repo in [template.issue]'s merged check with --repo <owner>/<name>,\n\
             so it works from any directory and behind an ssh host alias.\n\
             Not applied: this herd's own value is kept. It belongs in [template.issue]:\n  \
             merged = \"GH_TOKEN=$(gh auth token --user me) gh pr list --repo <owner>/<name> --head {branch} --state merged --json number --jq '.[].number' | grep .\"\n\
             Stop offering this? [y/N] "
        );
        assert_eq!(text(&paths), herd);
        assert_eq!(
            fs::read_dir(paths.herds_dir()).unwrap().count(),
            1,
            "{dir:?}"
        );
        assert!(answered(&paths, Some("h"), "\n", &[]).starts_with("merged-repo — "));
    }

    const LISTED: &str = "gh pr list --repo o/r --head {branch} --state merged --json number";

    /// `check` after an upgrade of a herd whose issue template has it, all offers taken.
    fn merged_after(check: &str) -> String {
        let (_dir, paths) = herds(&unled_with(&format!("merged = {check}\n")));
        answered(&paths, Some("h"), "\n", &[]);
        let text = text(&paths);
        let line = text.lines().find_map(|line| line.strip_prefix("merged = "));
        line.unwrap().to_string()
    }

    #[test]
    fn a_yes_has_every_old_merged_check_print_its_prs_numbers() {
        let herd = unled_with(&format!(
            "merged = \"{LISTED} --jq 'length > 0' | grep -qx true\" # mine\n"
        ))
        .replace(
            "prompt = \"batch {number}\"\n",
            &format!(
                "prompt = \"batch {{number}}\"\nmerged = \"{LISTED} --jq length | grep -qx 1\"\n"
            ),
        );
        let (_dir, paths) = herds(&herd);

        let printed = answered(&paths, Some("h"), "y\n", &[]);

        assert!(printed.starts_with("merged-pr-numbers — "), "{printed}");
        assert_eq!(printed.matches("Apply?").count(), 1, "{printed}");
        let after = herd
            .replace(
                "--jq 'length > 0' | grep -qx true\"",
                "--jq '.[].number' | grep .\"",
            )
            .replace("--jq length | grep -qx 1\"", "--jq '.[].number' | grep .\"");
        assert_eq!(text(&paths), after);
        assert_eq!(
            answered(&paths, Some("h"), "", &[]),
            "herd h is up to date\n"
        );
    }

    #[test]
    fn a_no_to_printing_pr_numbers_declines_it_and_keeps_the_check() {
        let merged = format!("merged = \"{LISTED} --jq length | grep -qx 1\"\n");
        let (_dir, paths) = herds(&unled_with(&merged));

        answered(&paths, Some("h"), "n\n", &[]);

        let text = text(&paths);
        assert!(text.contains(&merged), "{text}");
        assert!(
            text.contains("declined = [\"merged-pr-numbers\"]"),
            "{text}"
        );
        assert_eq!(
            answered(&paths, Some("h"), "", &[]),
            "herd h is up to date\n"
        );
    }

    #[test]
    fn a_merged_check_whose_quotes_cant_hold_the_jq_filter_is_requoted() {
        assert_eq!(
            merged_after(&format!("'{LISTED} --jq length | grep -qx 1' # mine")),
            format!("\"{LISTED} --jq '.[].number' | grep .\" # mine")
        );
    }

    #[test]
    fn a_merged_check_it_doesnt_recognise_is_up_to_date_and_left_alone() {
        for check in [
            format!("{LISTED} --jq length | grep -qx 2"),
            format!("{LISTED} --jq length | grep -qx 1 && true"),
            // No number to print.
            format!(
                "{} --jq length | grep -qx 1",
                LISTED.replace("number", "title")
            ),
            // Not PRs.
            format!(
                "{} --jq length | grep -qx 1",
                LISTED.replace("gh pr", "gh issue")
            ),
            format!("{LISTED}; gh issue list --json number --jq length | grep -qx 1"),
            format!("{LISTED} --jq '.[].number' | grep ."),
        ] {
            let herd = unled_with(&format!("merged = \"{check}\"\n"));
            let (_dir, paths) = herds(&herd);
            assert_eq!(
                answered(&paths, Some("h"), "", &[]),
                "herd h is up to date\n",
                "{check}"
            );
            assert_eq!(text(&paths), herd);
        }
    }

    const OLD_ENDINGS: [&str; 2] = [
        "--jq length | grep -qx 1",
        "--jq 'length > 0' | grep -qx true",
    ];

    /// Every order of `items`.
    fn orders<'a>(items: &[&'a str]) -> Vec<Vec<&'a str>> {
        if items.is_empty() {
            return vec![vec![]];
        }
        let mut all = vec![];
        for (at, first) in items.iter().enumerate() {
            let rest = [&items[..at], &items[at + 1..]].concat();
            all.extend(
                orders(&rest)
                    .into_iter()
                    .map(|o| [vec![*first], o].concat()),
            );
        }
        all
    }

    #[test]
    fn an_old_merged_check_is_offered_whatever_the_order_of_its_flags() {
        let flags = [
            "--repo o/r",
            "--head {branch}",
            "--state merged",
            "--json number",
            "--limit 1",
        ];
        for order in orders(&flags) {
            let list = format!("gh pr list {}", order.join(" "));
            for old in OLD_ENDINGS {
                assert_eq!(
                    merged_after(&format!("\"{list} {old}\"")),
                    format!("\"{list} --jq '.[].number' | grep .\""),
                );
            }
        }
    }

    /// Whether an upgrade has `list`, ending in each old form, print numbers:
    /// the same for both, and nothing but the ending changed.
    fn is_named(list: &str) -> bool {
        let named = OLD_ENDINGS.map(|old| {
            let herd = unled_with(&format!("merged = \'\'\'{list} {old}\'\'\'\n"));
            let (_dir, paths) = herds(&herd);
            answered(&paths, Some("h"), "\n", &[]);
            let after = text(&paths);
            let new = herd.replace(
                &format!("{list} {old}\'\'\'"),
                &format!("{list} --jq '.[].number' | grep .\'\'\'"),
            );
            assert!(after == herd || after == new, "{after}");
            after == new
        });
        assert_eq!(named[0], named[1], "{list}");
        named[0]
    }

    #[test]
    fn an_old_merged_check_is_offered_however_the_shell_lets_it_be_spelled() {
        for list in [
            "gh pr list -R o/r --json 'number'",
            "gh pr list -R o/r --json \"number\" --state merged",
            "gh pr list -R o/r --json=number --state merged",
            "gh pr list -R o/r --json title,number,url --state merged",
            "gh pr list -R o/r --json title --json number",
            "gh pr list -R o/r --search 'a & b; c | d' --json number",
            "gh pr list -R o/r --json number --search \"a & \\\"b\\\"; c\"",
            "gh pr list -R o/r --search a\\&b --json number",
            "gh pr  list   -R o/r\t--json  number ",
            "gh pr ls -R o/r --json number",
            "gh pr -R o/r list --json number",
            "gh pr --repo=o/r list --json number",
            "gh pr list \\\n  -R o/r \\\n  --json number \\\n ",
            "gh pr list -R o/r --json number 2>/dev/null",
            "gh pr list -R o/r --json number 2>&1",
            "gh pr list -R o/r --json number &>/dev/null",
            "gh pr list --repo $(cat repo; true) --json number",
            "gh pr list --repo \"$(cat repo)\" --json number",
            "GH_TOKEN=$(gh auth token --user me) gh pr list -R o/r --json number",
            "GH_TOKEN=`gh auth token` gh pr list -R o/r --json number",
            "export GH_TOKEN=x; gh pr list -R o/r --json number",
            "cd /src && gh pr list -R o/r --json number",
            "# PRs; not issues\ngh pr list -R o/r --json number",
        ] {
            assert!(is_named(list), "{list}");
        }
    }

    #[test]
    fn a_merged_check_counting_another_commands_list_is_left_alone() {
        let prs = "gh pr list -R o/r --json number";
        for separator in [";", "\n", " \n ", "&", "&&", "|", "||", "|&", " ; ", "\n\n"] {
            let list = format!("{prs}{separator}gh issue list -R o/r --json number");
            assert!(!is_named(&list), "{list}");
            let list = format!("gh pr list -R o/r{separator}cat --json number");
            assert!(!is_named(&list), "{list}");
            let list = format!("{prs}{separator}cat");
            assert!(!is_named(&list), "{list}");
        }
        for list in [
            "gh issue list -R o/r --search 'gh pr list ' --json number",
            "gh issue list -R o/r --search $(gh pr list -R o/r --json number) --json number",
            "(gh pr list -R o/r --json number) cat",
            "# gh pr list -R o/r --json number",
            "gh pr list -R o/r --search '--json number'",
            "gh pr list -R o/r --json numbers",
            "gh pr list -R o/r --json title",
            "gh pr list -R o/r",
            "gh pr view -R o/r --json number",
            "scripts/prs --json number",
        ] {
            assert!(!is_named(list), "{list}");
        }
    }

    /// What a run printed before the block naming what it left.
    fn before_block(printed: &str) -> &str {
        printed.split("\n---- ").next().unwrap()
    }

    fn leftovers(paths: &Paths, herd: &str) -> String {
        fs::read_to_string(paths.state.join(format!("upgrades/{herd}.md"))).unwrap()
    }

    #[test]
    fn a_change_shown_for_a_hand_edit_is_saved_and_the_run_ends_with_a_prompt_for_it() {
        let (dir, paths) = herds(&unled_with(MERGED_BY_HAND));
        let out = answered(&paths, Some("h"), "\n", &[]);
        let file = dir.path().join("upgrades/h.md");
        let block = format!(
            "Stop offering this? [y/N] \n---- 1 change needs a hand ----\n  \
             Paste this to your shepherd:\n\n  \
             Spawn an agent to place the loopherd changes listed in\n  {}.",
            file.display()
        );
        assert!(out.contains(&block), "{out}");
        assert!(out.ends_with("herd settings or prompts.\n"), "{out}");
        let saved = leftovers(&paths, "h");
        let herd_file = paths.herds_dir().join("h.toml");
        for part in [
            "## Change: merged-repo\n",
            "Names the repo in [template.issue]'s merged check",
            &format!("- Where: {}: [template.issue]\n", herd_file.display()),
            "- Why it wasn't placed: this herd's own value is kept\n",
            "```text\nmerged = \"GH_TOKEN=$(gh auth token --user me) gh pr list --repo <owner>/<name>",
            "No running lead needs a restart",
        ] {
            assert!(saved.contains(part), "{part}\n---\n{saved}");
        }
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    fn saved_files(paths: &Paths) -> Vec<String> {
        let dir = paths.state.join("upgrades");
        let Ok(entries) = fs::read_dir(dir) else {
            return vec![];
        };
        entries
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect()
    }

    #[test]
    fn leftovers_in_several_herds_share_one_block_naming_every_file() {
        let (dir, paths) = herds(&unled_with(MERGED_BY_HAND));
        for herd in ["i", "j"] {
            let text = unled_with(MERGED_BY_HAND).replace("/src/repo", &format!("/src/{herd}"));
            fs::write(paths.herds_dir().join(format!("{herd}.toml")), text).unwrap();
        }
        let out = answered(&paths, None, "\n\n\n", &[]);
        assert_eq!(out.matches("Paste this to your shepherd:").count(), 1);
        assert!(out.contains("---- 3 changes need a hand ----\n"), "{out}");
        let prompt = out.split("your shepherd:\n\n").nth(1).unwrap();
        assert!(prompt.lines().all(|l| l.starts_with("  ")), "{prompt}");
        let prompt = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
        let at = |herd: &str| dir.path().join(format!("upgrades/{herd}.md"));
        assert_eq!(
            prompt,
            format!(
                "Spawn an agent to place the loopherd changes listed in {}, {} and {}. Keep my \
                 own wording. Put repo docs in a PR, and show me a diff before changing any herd \
                 settings or prompts.",
                at("h").display(),
                at("i").display(),
                at("j").display()
            )
        );
        for herd in ["h", "i", "j"] {
            assert!(leftovers(&paths, herd).contains("## Change: merged-repo"));
        }
    }

    #[test]
    fn a_later_run_replaces_an_entry_and_keeps_the_others() {
        let (_dir, paths) = herds(&unled_with(MERGED_BY_HAND));
        answered(&paths, Some("h"), "\n", &[]);
        let first = leftovers(&paths, "h");
        let file = paths.state.join("upgrades/h.md");
        let other = "## Change: from-a-newer-release\n\nkept\n\n```text\n## Any heading\n```\n";
        let old = first.replace("this herd's own value is kept", "an old reason");
        assert_ne!(old, first);
        fs::write(&file, format!("{old}\n{other}")).unwrap();

        let out = answered(&paths, Some("h"), "\n", &[]);

        assert!(out.contains("1 change needs a hand"), "{out}");
        assert_eq!(leftovers(&paths, "h"), format!("{first}\n{other}"));
    }

    #[test]
    fn a_yes_to_stop_offering_removes_the_entry_and_the_file_with_its_last_one() {
        let (_dir, paths) = herds(&unled_with(MERGED_BY_HAND));
        answered(&paths, Some("h"), "\n", &[]);
        assert_eq!(saved_files(&paths), ["h.md"]);

        let out = answered(&paths, Some("h"), "y\n", &[]);

        assert!(!out.contains("need"), "{out}");
        assert_eq!(saved_files(&paths), [""; 0]);
    }

    #[test]
    fn a_run_stopped_at_a_question_has_saved_what_it_showed_and_says_where() {
        let (_dir, paths) = herds(&unled_with(MERGED_BY_HAND));
        let mut out = vec![];
        let stopped = upgraded_typing(&paths, "", &mut out);
        assert!(stopped.is_err());
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("1 change needs a hand"), "{out}");
        assert!(leftovers(&paths, "h").contains("## Change: merged-repo"));
    }

    #[test]
    fn a_change_is_saved_before_its_question_is_read() {
        struct AtQuestion<'a>(&'a Paths, bool);
        impl std::io::Read for AtQuestion<'_> {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                unreachable!("read by line")
            }
        }
        impl BufRead for AtQuestion<'_> {
            fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
                self.1 = leftovers(self.0, "h").contains("## Change: merged-repo");
                Ok(b"\n")
            }
            fn consume(&mut self, _: usize) {}
        }
        let (_dir, paths) = herds(&unled_with(MERGED_BY_HAND));
        let mut input = AtQuestion(&paths, false);
        upgraded_from(&paths, Some(&mut input), &mut vec![]).unwrap();
        assert!(input.1);
    }

    #[test]
    fn without_a_terminal_no_file_is_written() {
        let (_dir, paths) = herds(&unled_with(MERGED_BY_HAND));
        let mut out = vec![];
        upgraded_from(&paths, None, &mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "h: 1 new feature: merged-repo\n  run: loopherd herd upgrade h\n"
        );
        assert!(!paths.state.join("upgrades").exists());
    }

    #[test]
    fn an_unwritable_state_dir_is_told_and_the_run_still_shows_each_change() {
        let (dir, paths) = herds(&unled_with(MERGED_BY_HAND));
        fs::write(dir.path().join("upgrades"), "not a folder").unwrap();
        for (answer, unsaved) in [("\n", true), ("y\n", false)] {
            let out = answered(&paths, Some("h"), answer, &[]);
            assert!(out.contains("  merged = \"GH_TOKEN="), "{out}");
            let told = format!(
                "Couldn't save h's 1 change to {} (",
                dir.path().join("upgrades/h.md").display()
            );
            assert_eq!(out.contains(&told), unsaved, "{out}");
            assert!(!out.contains("Paste this"), "{out}");
        }
    }

    #[test]
    fn a_file_that_cant_be_read_is_left_as_it_is() {
        let (_dir, paths) = herds(&unled_with(MERGED_BY_HAND));
        let file = paths.state.join("upgrades/h.md");
        fs::create_dir(file.parent().unwrap()).unwrap();
        fs::write(&file, b"\xff").unwrap();
        let out = answered(&paths, Some("h"), "\n", &[]);
        assert!(out.contains("Couldn't save h's 1 change"), "{out}");
        assert_eq!(fs::read(&file).unwrap(), b"\xff");
    }

    fn upgraded_typing(paths: &Paths, answers: &str, out: &mut Vec<u8>) -> Result<()> {
        upgraded_from(paths, Some(&mut answers.as_bytes()), out)
    }

    fn upgraded_from(
        paths: &Paths,
        terminal: Option<&mut dyn BufRead>,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let running_leads = BTreeSet::new();
        let how = Upgrade {
            running_leads: &running_leads,
            now: at("2026-11-24T10:00:00Z"),
            terminal: terminal.map(|input| input as &mut dyn BufRead),
            render: &render,
            local_tracker: &|_| Some(false),
            members: &NoMembers,
            lacks_wayfinding_setup: &|_| false,
            wayfinding_setup: &|_| bail!("nothing lacking"),
        };
        upgrade(paths, Some("h"), how, out)
    }

    #[test]
    fn stop_offering_a_tailored_change_declines_it() {
        let herd = unled_with(MERGED_BY_HAND);
        let (_dir, paths) = herds(&herd);
        answered(&paths, Some("h"), "y\n", &[]);
        assert_eq!(
            text(&paths),
            herd.replace(
                "repo = \"/src/repo\"\n",
                "repo = \"/src/repo\"\ndeclined = [\"merged-repo\"]\n"
            )
        );
        assert_eq!(
            answered(&paths, Some("h"), "", &[]),
            "herd h is up to date\n"
        );
    }

    #[test]
    fn the_first_write_of_a_run_backs_the_file_up_once() {
        let (_dir, paths) = herds(&LED.replace(
            "done = \"exit 0\"\n",
            &format!("done = \"exit 0\"\n{MERGED_BY_HAND}"),
        ));
        let before = text(&paths);
        answered(&paths, Some("h"), "y\ny\n", &[]);
        let backups: Vec<_> = fs::read_dir(paths.herds_dir())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n != "h.toml" && !n.starts_with('.'))
            .collect();
        assert_eq!(backups, ["h.toml.bak-2026-11-24T10-00-00Z"]);
        let kept = fs::read_to_string(paths.herds_dir().join(&backups[0])).unwrap();
        assert_eq!(kept, before);
        assert!(text(&paths).contains("follow_ups_ready = false"));
        assert!(text(&paths).contains("declined = [\"merged-repo\"]"));
    }

    #[test]
    fn two_runs_in_one_second_keep_a_backup_of_the_original() {
        let (_dir, paths) = herds(&LED.replace(
            "done = \"exit 0\"\n",
            &format!("done = \"exit 0\"\n{MERGED_BY_HAND}"),
        ));
        let original = text(&paths);
        answered(&paths, Some("h"), "y\nn\n", &[]);
        answered(&paths, Some("h"), "y\n", &[]);
        let mut backups: Vec<_> = fs::read_dir(paths.herds_dir())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.contains(".bak-"))
            .collect();
        backups.sort();
        assert_eq!(
            backups,
            [
                "h.toml.bak-2026-11-24T10-00-00Z",
                "h.toml.bak-2026-11-24T10-00-00Z-1"
            ]
        );
        let first = fs::read_to_string(paths.herds_dir().join(&backups[0])).unwrap();
        assert_eq!(first, original);
    }

    /// Answers `answer` once `meanwhile` has run, as a hand edit made while
    /// the question waited.
    struct Meanwhile<F: FnMut()> {
        meanwhile: Option<F>,
        answer: &'static [u8],
    }

    impl<F: FnMut()> std::io::Read for Meanwhile<F> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.fill_buf()?.len().min(buf.len());
            buf[..n].copy_from_slice(&self.answer[..n]);
            self.consume(n);
            Ok(n)
        }
    }

    impl<F: FnMut()> BufRead for Meanwhile<F> {
        fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
            if let Some(mut meanwhile) = self.meanwhile.take() {
                meanwhile();
            }
            Ok(self.answer)
        }

        fn consume(&mut self, n: usize) {
            self.answer = &self.answer[n..];
        }
    }

    #[test]
    fn a_yes_keeps_a_switch_set_by_hand_while_the_offer_waited() {
        let (_dir, paths) = herds(LED);
        let file = paths.herds_dir().join("h.toml");
        let set_by_hand = LED.replace("merge = false", "follow_ups_ready = true\nmerge = false");
        let mut input = Meanwhile {
            meanwhile: Some(|| fs::write(&file, &set_by_hand).unwrap()),
            answer: b"y\n",
        };
        let how = Upgrade {
            running_leads: &BTreeSet::new(),
            now: at("2026-11-24T10:00:00Z"),
            terminal: Some(&mut input),
            render: &render,
            local_tracker: &|_| Some(false),
            members: &NoMembers,
            lacks_wayfinding_setup: &|_| false,
            wayfinding_setup: &|_| bail!("nothing lacking"),
        };
        let mut out = vec![];
        upgrade(&paths, Some("h"), how, &mut out).unwrap();
        let printed = String::from_utf8(out).unwrap();
        assert!(
            printed.ends_with(&format!(
                "Apply? [Y/n] Not applied: {} changed and no longer needs it.\n",
                file.display()
            )),
            "{printed}"
        );
        assert_eq!(text(&paths), set_by_hand);
        let names: Vec<_> = fs::read_dir(paths.herds_dir())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| !n.starts_with('.'))
            .collect();
        assert_eq!(names, ["h.toml"]);
    }

    /// Runs an upgrade of h answering `answer`, with the herd file rewritten
    /// to `meanwhile` while the first question waits.
    fn answered_after(paths: &Paths, meanwhile: &str, answer: &'static [u8]) -> Result<()> {
        rendered_after(paths, meanwhile, answer, &render)
    }

    /// As `answered_after`, offering what `render` renders.
    fn rendered_after(
        paths: &Paths,
        meanwhile: &str,
        answer: &'static [u8],
        render: &dyn Fn(&str, &str) -> Result<NewTemplate>,
    ) -> Result<()> {
        let file = paths.herds_dir().join("h.toml");
        let mut input = Meanwhile {
            meanwhile: Some(|| fs::write(&file, meanwhile).unwrap()),
            answer,
        };
        let how = Upgrade {
            running_leads: &BTreeSet::new(),
            now: at("2026-11-24T10:00:00Z"),
            terminal: Some(&mut input),
            render,
            local_tracker: &|_| Some(false),
            members: &NoMembers,
            lacks_wayfinding_setup: &|_| false,
            wayfinding_setup: &|_| bail!("nothing lacking"),
        };
        upgrade(paths, Some("h"), how, &mut vec![])
    }

    #[test]
    fn a_yes_refused_because_the_file_went_invalid_while_the_offer_waited_leaves_no_backup() {
        let (_dir, paths) = herds(LED);
        let repoless = LED.replace("repo = \"/src/repo\"\n", "");

        let err = answered_after(&paths, &repoless, b"y\n").unwrap_err();

        assert!(
            format!("{err:#}").contains("missing field `repo`"),
            "{err:#}"
        );
        assert_eq!(text(&paths), repoless);
        assert_eq!(listing(&paths), ["h.toml"]);
    }

    #[test]
    fn a_decline_refused_because_the_herd_is_already_invalid_leaves_no_backup() {
        let (_dir, paths) = herds(LED);
        let repoless = LED.replace("repo = \"/src/repo\"\n", "");

        let err = answered_after(&paths, &repoless, b"n\n").unwrap_err();

        assert!(
            format!("{err:#}").contains("missing field `repo`"),
            "{err:#}"
        );
        assert_eq!(text(&paths), repoless);
        assert_eq!(listing(&paths), ["h.toml"]);
    }

    #[test]
    fn a_yes_after_the_lead_was_removed_while_the_offer_waited_does_not_claim_the_change() {
        let (_dir, paths) = herds(LED);
        let file = paths.herds_dir().join("h.toml");
        let lead_removed = LED[..LED.find("[lead]").unwrap()].to_string();
        let mut input = Meanwhile {
            meanwhile: Some(|| fs::write(&file, &lead_removed).unwrap()),
            answer: b"y\n",
        };
        let how = Upgrade {
            running_leads: &BTreeSet::new(),
            now: at("2026-11-24T10:00:00Z"),
            terminal: Some(&mut input),
            render: &render,
            local_tracker: &|_| Some(false),
            members: &NoMembers,
            lacks_wayfinding_setup: &|_| false,
            wayfinding_setup: &|_| bail!("nothing lacking"),
        };
        let mut out = vec![];
        upgrade(&paths, Some("h"), how, &mut out).unwrap();
        let printed = String::from_utf8(out).unwrap();
        assert!(
            printed.ends_with(&format!(
                "Apply? [Y/n] Not applied: {} changed and no longer needs it.\n",
                file.display()
            )),
            "{printed}"
        );
        assert_eq!(text(&paths), lead_removed);
    }

    fn upgraded(paths: &Paths, herd: Option<&str>) -> Result<String> {
        let mut input = "\n".as_bytes();
        let mut out = vec![];
        let how = Upgrade {
            running_leads: &BTreeSet::new(),
            now: at("2026-11-24T10:00:00Z"),
            terminal: Some(&mut input),
            render: &render,
            local_tracker: &|_| Some(false),
            members: &NoMembers,
            lacks_wayfinding_setup: &|_| false,
            wayfinding_setup: &|_| bail!("nothing lacking"),
        };
        upgrade(paths, herd, how, &mut out)?;
        Ok(String::from_utf8(out).unwrap())
    }

    #[test]
    fn a_named_herd_that_is_missing_or_invalid_fails() {
        let (_dir, paths) = herds(LED);
        fs::write(
            paths.herds_dir().join("b.toml"),
            "repo = \"/r\"\nstalled_after = 0\n",
        )
        .unwrap();
        let missing = upgraded(&paths, Some("nope")).unwrap_err();
        assert_eq!(
            format!("{missing:#}"),
            format!(
                "nope: invalid nope.toml: {}",
                std::io::Error::from_raw_os_error(2)
            )
        );
        let invalid = upgraded(&paths, Some("b")).unwrap_err();
        assert!(
            format!("{invalid:#}").starts_with("b: invalid b.toml: "),
            "{invalid:#}"
        );
    }

    #[test]
    fn without_a_terminal_every_herd_is_listed_and_nothing_is_written() {
        let (_dir, paths) = herds(&LED.replace(
            "done = \"exit 0\"\n",
            &format!("done = \"exit 0\"\n{MERGED_BY_HAND}"),
        ));
        let unled = &LED[..LED.find("[lead]").unwrap()];
        fs::write(paths.herds_dir().join("g.toml"), unled).unwrap();
        fs::write(paths.herds_dir().join("k.toml"), unled_with(MERGED_BY_HAND)).unwrap();
        let before = text(&paths);
        let running_leads = BTreeSet::new();
        let mut out = vec![];
        let how = Upgrade {
            running_leads: &running_leads,
            now: at("2026-11-24T10:00:00Z"),
            terminal: None,
            render: &render,
            local_tracker: &|_| Some(false),
            members: &NoMembers,
            lacks_wayfinding_setup: &|_| false,
            wayfinding_setup: &|_| bail!("nothing lacking"),
        };
        upgrade(&paths, None, how, &mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "herd g is up to date\n\
             h: 2 new features: lead-follow-ups-ready, merged-repo\n  run: loopherd herd upgrade h\n\
             k: 1 new feature: merged-repo\n  run: loopherd herd upgrade k\n"
        );
        assert_eq!(text(&paths), before);
        assert_eq!(fs::read_dir(paths.herds_dir()).unwrap().count(), 3);
    }

    #[test]
    fn declined_ids_are_not_counted() {
        let herd = unled_with(MERGED_BY_HAND).replace(
            "repo = \"/src/repo\"\n",
            "repo = \"/src/repo\"\ndeclined = [\"merged-repo\"]\n",
        );
        let (_dir, paths) = herds(&herd);
        let running_leads = BTreeSet::new();
        let mut out = vec![];
        let how = Upgrade {
            running_leads: &running_leads,
            now: at("2026-11-24T10:00:00Z"),
            terminal: None,
            render: &render,
            local_tracker: &|_| Some(false),
            members: &NoMembers,
            lacks_wayfinding_setup: &|_| false,
            wayfinding_setup: &|_| bail!("nothing lacking"),
        };
        upgrade(&paths, Some("h"), how, &mut out).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "herd h is up to date\n");
    }

    #[test]
    fn a_merged_check_naming_its_repo_anywhere_or_not_using_gh_is_up_to_date() {
        for merged in [
            "merged = \"gh pr list --head {branch} -R o/r --state merged --json number --jq '.[].number' | grep .\"\n",
            "merged = \"git merge-base --is-ancestor {branch} origin/main\"\n",
        ] {
            let (_dir, paths) = herds(&unled_with(merged));
            assert_eq!(
                answered(&paths, Some("h"), "", &[]),
                "herd h is up to date\n"
            );
        }
    }

    #[test]
    fn an_invalid_herd_is_skipped_and_the_rest_upgraded() {
        let (_dir, paths) = herds(LED);
        fs::write(
            paths.herds_dir().join("b.toml"),
            "repo = \"/r\"\nstalled_after = 0\n",
        )
        .unwrap();
        let printed = answered(&paths, None, "\n", &[]);
        assert!(
            printed.starts_with("b: skipped, invalid b.toml: "),
            "{printed}"
        );
        assert!(text(&paths).contains("follow_ups_ready = false"));
    }

    #[test]
    fn a_herd_another_herd_on_its_repo_also_makes_the_default_is_still_upgraded() {
        let (_dir, paths) = herds(&format!("default = true\n{LED}"));
        let other = "default = true\nrepo = \"/src/repo\"\n";
        fs::write(paths.herds_dir().join("b.toml"), other).unwrap();

        let named = answered(&paths, Some("h"), "\n", &[]);

        assert!(!named.contains("default:"), "{named}");
        assert!(text(&paths).contains("follow_ups_ready = false"), "{named}");
        let running_leads = BTreeSet::new();
        let mut every = vec![];
        let listing = Upgrade {
            running_leads: &running_leads,
            now: at("2026-11-24T10:00:00Z"),
            terminal: None,
            render: &render,
            local_tracker: &|_| Some(false),
            members: &NoMembers,
            lacks_wayfinding_setup: &|_| false,
            wayfinding_setup: &|_| bail!("nothing lacking"),
        };
        upgrade(&paths, None, listing, &mut every).unwrap();
        let every = String::from_utf8(every).unwrap();
        assert!(!every.contains("skipped"), "{every}");
    }

    #[test]
    fn a_lead_inheriting_follow_ups_ready_from_lead_defaults_keeps_it_on() {
        let (_dir, paths) = herds(LED);
        fs::write(
            paths.config_dir().join("config.toml"),
            "[lead_defaults]\nfollow_ups_ready = true\n",
        )
        .unwrap();
        let printed = answered(&paths, Some("h"), "\n", &[]);
        assert!(
            printed.contains("\n+follow_ups_ready = true\n"),
            "{printed}"
        );
        assert_eq!(
            text(&paths),
            LED.replace(
                "merge = false # the human merges\n",
                "merge = false # the human merges\nfollow_ups_ready = true\n"
            )
        );
        assert!(
            super::super::lead_config(&paths, "h")
                .unwrap()
                .switches
                .follow_ups_ready
        );
    }

    const GRILLLESS: &str = "# Herd h\nrepo = \"/src/repo\"\n\n[template.wayfinding]\nparams = []\n\
                             prompt = \"answer\"\n\n[template.grill-batch]\nparams = []\n\
                             prompt = \"batch\"\n\n[template.groom]\nparams = []\n\
                             slot = false\nprompt = \"groom\"\n\n[template.issue]\nparams = [\"number\"]\n\
                             prompt = \"work {number}\"\ndone = \"exit 0\"\n";

    /// A herd with init's grill, whose prompt file holds `prompt`.
    fn grilled(prompt: &str) -> (tempfile::TempDir, Paths) {
        grilled_with(prompt, "\"number\"")
    }

    /// A herd whose grill takes `params` and whose prompt file holds `prompt`.
    fn grilled_with(prompt: &str, params: &str) -> (tempfile::TempDir, Paths) {
        let herd = GRILLLESS.replace(
            "repo = \"/src/repo\"\n",
            "repo = \"/src/repo\"\ngh_account = \"snuedev\"\n",
        );
        let (dir, paths) = herds(&format!(
            "{herd}\n[template.grill]\nparams = [{params}]\nattended = true\n\
             prompt_file = \"h-grill.md\"\n"
        ));
        fs::write(paths.herds_dir().join("h-grill.md"), prompt).unwrap();
        (dir, paths)
    }

    /// Init's grill prompt as it was before `focus-shepherd`.
    fn grill_before_focus_shepherd() -> String {
        let mut prompt = include_str!("../init/grill.md").to_string();
        for (old, new) in GRILL_FOCUS_SHEPHERD.sentences {
            assert_eq!(prompt.matches(new).count(), 1, "init's grill lacks {new:?}");
            prompt = prompt.replace(new, old);
        }
        prompt
    }

    #[test]
    fn a_yes_rewords_a_grill_prompt_init_wrote_before_focus_shepherd_to_inits_text_now() {
        let (_dir, paths) = grilled(&grill_before_focus_shepherd());

        let printed = answered(&paths, Some("h"), "\n", &[]);

        assert!(
            printed.starts_with("grill-focus-shepherd — Has the grill send the human back"),
            "{printed}"
        );
        assert!(
            printed.contains("-`herdr agent focus {shepherd_pane}` to send them back."),
            "{printed}"
        );
        assert_eq!(
            fs::read_to_string(paths.herds_dir().join("h-grill.md")).unwrap(),
            include_str!("../init/grill.md")
        );
        assert_eq!(
            answered(&paths, Some("h"), "", &[]),
            "herd h is up to date\n"
        );
    }

    #[test]
    fn a_grill_prompt_that_would_keep_a_raw_focus_is_shown_the_step_and_offered_again() {
        let old =
            include_str!("../../tests/fixtures/upgrade/repo-grill-prompt-before-focus-shepherd.md");
        let (_dir, paths) = grilled_with(old, "\"card\", \"type\", \"slug\"");

        let printed = answered(&paths, Some("h"), "\n", &[]);

        assert!(printed.contains("grill-focus-shepherd — "), "{printed}");
        assert!(
            printed.contains("`loopherd focus-shepherd` to send them back."),
            "{printed}"
        );
        assert_eq!(
            fs::read_to_string(paths.herds_dir().join("h-grill.md")).unwrap(),
            old
        );
        assert!(
            answered(&paths, Some("h"), "\n", &[]).contains("grill-focus-shepherd — "),
            "a second run must offer it again"
        );
    }

    #[test]
    fn a_grill_prompt_written_by_hand_is_shown_the_new_step_and_left_alone() {
        let mine = "Grill {number}, then run `herdr agent focus {shepherd_pane}`.\n";
        let (_dir, paths) = grilled(mine);

        let printed = answered(&paths, Some("h"), "\n", &[]);

        assert!(printed.contains("grill-focus-shepherd — "), "{printed}");
        assert!(
            printed.contains("`loopherd focus-shepherd` to send them back."),
            "{printed}"
        );
        assert_eq!(
            fs::read_to_string(paths.herds_dir().join("h-grill.md")).unwrap(),
            mine
        );
    }

    #[test]
    fn a_herd_without_a_grill_is_offered_one_and_a_yes_writes_the_template_and_its_prompt() {
        let (_dir, paths) = herds(GRILLLESS);
        let file = paths.herds_dir().join("h.toml").display().to_string();
        let prompt = paths.herds_dir().join("h-grill.md").display().to_string();

        let printed = answered(&paths, Some("h"), "\n", &[]);

        assert_eq!(
            printed,
            format!(
                "grill — Adds [template.grill], an attended grill the shepherd starts live with the human,\n\
                 and its prompt file beside the herd file. Feed never spawns it.\n\
                 --- {file}\n\
                 +++ {file}\n\
                 @@ -18,3 +18,9 @@\n \
                 params = [\"number\"]\n \
                 prompt = \"work {{number}}\"\n \
                 done = \"exit 0\"\n\
                 +\n\
                 +# Started live.\n\
                 +[template.grill]\n\
                 +params = [\"number\"]\n\
                 +attended = true\n\
                 +prompt_file = \"h-grill.md\"\n\
                 --- /dev/null\n\
                 +++ {prompt}\n\
                 @@ -0,0 +1 @@\n\
                 +grill {{number}}\n\
                 Apply? [Y/n] "
            )
        );
        assert_eq!(
            text(&paths),
            format!(
                "{GRILLLESS}\n# Started live.\n[template.grill]\nparams = [\"number\"]\n\
                 attended = true\nprompt_file = \"h-grill.md\"\n"
            )
        );
        assert_eq!(
            fs::read_to_string(paths.herds_dir().join("h-grill.md")).unwrap(),
            "grill {number}\n"
        );
        assert_eq!(
            super::super::checked_repo(&paths, "h"),
            Ok("/src/repo".into())
        );
    }

    #[test]
    fn a_no_to_the_grill_declines_it_and_writes_no_prompt() {
        let (_dir, paths) = herds(GRILLLESS);

        answered(&paths, Some("h"), "n\n", &[]);

        assert_eq!(
            text(&paths),
            GRILLLESS.replace(
                "repo = \"/src/repo\"\n",
                "repo = \"/src/repo\"\ndeclined = [\"grill\"]\n"
            )
        );
        assert!(!paths.herds_dir().join("h-grill.md").exists());
        assert_eq!(
            answered(&paths, Some("h"), "", &[]),
            "herd h is up to date\n"
        );
    }

    #[test]
    fn a_grill_prompt_without_its_template_is_shown_not_replaced() {
        let (_dir, paths) = herds(GRILLLESS);
        fs::write(paths.herds_dir().join("h-grill.md"), "mine\n").unwrap();
        let file = paths.herds_dir().join("h.toml").display().to_string();
        let prompt = paths.herds_dir().join("h-grill.md").display().to_string();

        let printed = answered(&paths, Some("h"), "\n", &[]);

        assert!(
            before_block(&printed).ends_with(&format!(
                "Not applied: {prompt} already exists, and upgrade never replaces a prompt.\n\
                 The template belongs in {file}:\n\
                 \x20 # Started live.\n  [template.grill]\n  params = [\"number\"]\n  attended = true\n  \
                 prompt_file = \"h-grill.md\"\n\
                 Or delete {prompt} to have this change offered again.\n\
                 Stop offering this? [y/N] "
            )),
            "{printed}"
        );
        assert_eq!(text(&paths), GRILLLESS);
        assert_eq!(
            fs::read_to_string(paths.herds_dir().join("h-grill.md")).unwrap(),
            "mine\n"
        );
    }

    /// Runs an upgrade of h answering yes, with the herd file rewritten to
    /// `meanwhile` while the grill's offer waits.
    fn grill_applied_after(paths: &Paths, meanwhile: &str) -> Result<String> {
        applied_after(paths, meanwhile, &render)
    }

    /// As `grill_applied_after`, offering what `offered` renders.
    fn applied_after(
        paths: &Paths,
        meanwhile: &str,
        offered: &dyn Fn(&str, &str) -> Result<NewTemplate>,
    ) -> Result<String> {
        let file = paths.herds_dir().join("h.toml");
        let render = |herd: &str, template: &str| {
            fs::write(&file, meanwhile).unwrap();
            offered(herd, template)
        };
        let running_leads = BTreeSet::new();
        let mut input = "\n".as_bytes();
        let how = Upgrade {
            running_leads: &running_leads,
            now: at("2026-11-24T10:00:00Z"),
            terminal: Some(&mut input),
            render: &render,
            local_tracker: &|_| Some(false),
            members: &NoMembers,
            lacks_wayfinding_setup: &|_| false,
            wayfinding_setup: &|_| bail!("nothing lacking"),
        };
        let mut out = vec![];
        upgrade(paths, Some("h"), how, &mut out)?;
        Ok(String::from_utf8(out).unwrap())
    }

    #[test]
    fn a_grill_added_by_hand_while_the_offer_waits_leaves_no_prompt_behind() {
        let (_dir, paths) = herds(GRILLLESS);
        let by_hand = format!("{GRILLLESS}\n[template.grill]\nparams = []\nprompt = \"mine\"\n");

        let printed = grill_applied_after(&paths, &by_hand).unwrap();

        assert!(
            printed.ends_with(&format!(
                "Apply? [Y/n] Not applied: {} changed while the offer waited.\n",
                paths.herds_dir().join("h.toml").display()
            )),
            "{printed}"
        );
        assert_eq!(text(&paths), by_hand);
        assert_eq!(listing(&paths), ["h.toml"]);
    }

    #[test]
    fn a_grill_pasted_by_hand_while_the_offer_waits_keeps_the_prompt_it_names() {
        let (_dir, paths) = herds(GRILLLESS);
        let by_hand = format!(
            "{GRILLLESS}\n[template.grill]\nparams = [\"number\"]\nprompt_file = \"h-grill.md\"\n"
        );

        grill_applied_after(&paths, &by_hand).unwrap();

        assert_eq!(text(&paths), by_hand);
        assert_eq!(
            fs::read_to_string(paths.herds_dir().join("h-grill.md")).unwrap(),
            "grill {number}\n"
        );
    }

    #[test]
    fn a_grill_whose_herd_file_fails_to_edit_leaves_no_prompt_behind() {
        let (_dir, paths) = herds(GRILLLESS);
        let broken = format!("{GRILLLESS}[template.issue\n");

        assert!(grill_applied_after(&paths, &broken).is_err());

        assert_eq!(text(&paths), broken);
        assert_eq!(listing(&paths), ["h.toml"]);
    }

    #[test]
    fn a_grill_refused_because_the_file_went_invalid_while_the_offer_waited_leaves_no_backup() {
        let (_dir, paths) = herds(GRILLLESS);
        let repoless = GRILLLESS.replace("repo = \"/src/repo\"\n", "");

        let err = grill_applied_after(&paths, &repoless).unwrap_err();

        assert!(
            format!("{err:#}").contains("missing field `repo`"),
            "{err:#}"
        );
        assert_eq!(text(&paths), repoless);
        assert_eq!(listing(&paths), ["h.toml"]);
    }

    /// The herds dir's file names, sorted, without dot files.
    fn listing(paths: &Paths) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(paths.herds_dir())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| !n.starts_with('.'))
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_routed_grill_unroutable_by_the_time_of_the_yes_keeps_a_prompt_the_herd_file_names() {
        let routed = format!(
            "{GRILLLESS}\n[queue]\ntemplate = \"issue\"\n# Prints tasks.\nsource = \"list\"\nmax = 2\n"
        );
        let (_dir, paths) = herds(&routed);
        let by_hand = format!(
            "{}\n[lead]\nprompt_file = \"h-grill.md\"\n",
            routed.replace("source = \"list\"", "source = \"mine\"")
        );
        let routed_grill = |herd: &str, template: &str| {
            let mut grill = render(herd, template)?;
            grill.queue = Some(RoutedQueue {
                before: queue(
                    "template = \"issue\"\n# Prints tasks.\nsource = \"list\"\nmax = 2\n",
                ),
                after: queue(
                    "templates = [\"issue\", \"grill\"]\n# Prints routed tasks.\n\
                     source = \"routed list\"\nmax = 2\n",
                ),
            });
            Ok(grill)
        };

        let printed = applied_after(&paths, &by_hand, &routed_grill).unwrap();

        assert!(
            printed.ends_with(&format!(
                "Apply? [Y/n] Not applied: {} changed while the offer waited.\n",
                paths.herds_dir().join("h.toml").display()
            )),
            "{printed}"
        );
        assert_eq!(text(&paths), by_hand);
        assert_eq!(listing(&paths), ["h-grill.md", "h.toml"]);
    }

    const UNROUTED: &str = "# Herd h\nrepo = \"/src/repo\"\n\n[queue]\ntemplate = \"issue\"\n\
                            # Prints tasks.\nsource = \"list\"\nmax = 2\n\n[template.issue]\n\
                            params = [\"number\"]\nprompt = \"work {number}\"\n\n[template.grill]\n\
                            params = [\"number\"]\nattended = true\nprompt = \"grill {number}\"\n\n\
                            [template.grill-batch]\nparams = [\"number\"]\nprompt = \"batch {number}\"\n\n\
                            [template.groom]\nparams = []\nslot = false\nprompt = \"groom\"\n";

    #[test]
    fn a_herd_without_wayfinding_is_offered_it_and_a_yes_writes_the_template_and_its_routing() {
        let (_dir, paths) = herds(UNROUTED);
        let file = paths.herds_dir().join("h.toml").display().to_string();

        let printed = answered(&paths, Some("h"), "\n", &[]);

        assert_eq!(
            printed,
            format!(
                "wayfinding — Adds [template.wayfinding] and routes wayfinding:research, :domain and :prototype tasks\n\
                 to it on a docs/ branch, with the labels and docs section init writes for them.\n\
                 --- {file}\n\
                 +++ {file}\n\
                 @@ -2,9 +2,9 @@\n \
                 repo = \"/src/repo\"\n \n \
                 [queue]\n\
                 -template = \"issue\"\n\
                 -# Prints tasks.\n\
                 -source = \"list\"\n\
                 +templates = [\"issue\", \"wayfinding\"]\n\
                 +# Prints routed tasks.\n\
                 +source = \"routed list\"\n \
                 max = 2\n \n \
                 [template.issue]\n\
                 @@ -24,3 +24,7 @@\n \
                 params = []\n \
                 slot = false\n \
                 prompt = \"groom\"\n\
                 +\n\
                 +[template.wayfinding]\n\
                 +params = [\"number\"]\n\
                 +prompt = \"answer {{number}}\"\n\
                 Apply? [Y/n] "
            )
        );
        assert_eq!(
            text(&paths),
            UNROUTED.replace(
                "template = \"issue\"\n# Prints tasks.\nsource = \"list\"\n",
                "templates = [\"issue\", \"wayfinding\"]\n# Prints routed tasks.\n\
                     source = \"routed list\"\n"
            ) + "\n[template.wayfinding]\nparams = [\"number\"]\nprompt = \"answer {number}\"\n"
        );
        assert_eq!(
            answered(&paths, Some("h"), "", &[]),
            "herd h is up to date\n"
        );
    }

    /// A herd whose grill offers batch in its pane, with no grill-batch template.
    fn batchless() -> String {
        let batch =
            "[template.grill-batch]\nparams = [\"number\"]\nprompt = \"batch {number}\"\n\n";
        assert!(LED.contains(batch));
        LED.replace(batch, "").replace(
            "prompt = \"grill {number}\"",
            &format!(
                "prompt = '''\n{}.\n\n{} \"batch\".\n'''",
                crate::init::GRILL_CLAIM_FIRST,
                crate::init::GRILL_MODE
            ),
        )
    }

    #[test]
    fn a_yes_to_grill_batch_offers_the_grills_rewording_in_the_same_run() {
        let (_dir, paths) = herds(&batchless());

        let printed = answered(&paths, Some("h"), "n\ny\ny\n", &[]);

        assert!(printed.contains("grill-leaves-batch — "), "{printed}");
        let now = text(&paths);
        assert!(now.contains("[template.grill-batch]"), "{now}");
        assert!(now.contains(crate::init::GRILL_BATCH_CHECK), "{now}");
        assert!(now.contains(crate::init::GRILL_INTERACTIVE_MODE), "{now}");
        assert_eq!(
            answered(&paths, Some("h"), "", &[]),
            "herd h is up to date\n"
        );
    }

    #[test]
    fn the_grills_rewording_is_not_offered_after_a_no_to_grill_batch_or_once_declined() {
        let declined = format!("declined = [\"grill-leaves-batch\"]\n{}", batchless());
        for (herd, answers) in [(batchless(), "n\nn\n"), (declined, "n\ny\n")] {
            let (_dir, paths) = herds(&herd);

            let printed = answered(&paths, Some("h"), answers, &[]);

            assert!(printed.contains("grill-batch — "), "{printed}");
            assert!(!printed.contains("grill-leaves-batch — "), "{printed}");
            assert!(!text(&paths).contains(crate::init::GRILL_BATCH_CHECK));
        }
    }

    #[test]
    fn routing_keeps_a_comment_the_human_rewrote_on_a_key_it_changes() {
        let mine = UNROUTED.replace("# Prints tasks.", "# My tasks.");
        let (_dir, paths) = herds(&mine);

        answered(&paths, Some("h"), "\n", &[]);

        assert!(
            text(&paths).contains("# My tasks.\nsource = \"routed list\"\n"),
            "{}",
            text(&paths)
        );
    }

    #[test]
    fn a_no_to_wayfinding_declines_it_and_leaves_the_queue() {
        let (_dir, paths) = herds(UNROUTED);

        answered(&paths, Some("h"), "n\n", &[]);

        assert_eq!(
            text(&paths),
            UNROUTED.replace(
                "repo = \"/src/repo\"\n",
                "repo = \"/src/repo\"\ndeclined = [\"wayfinding\"]\n"
            )
        );
    }

    #[test]
    fn wayfinding_over_a_tailored_source_or_no_issue_template_is_shown_not_applied() {
        for (herd, reason) in [
            (
                UNROUTED.replace("source = \"list\"", "source = \"mine\""),
                "[queue]'s source isn't the one init writes for this herd",
            ),
            (
                UNROUTED
                    .replace("[template.issue]", "[template.feature]")
                    .replace("template = \"issue\"", "template = \"feature\""),
                "the herd has no [template.issue] to route beside it",
            ),
        ] {
            let (_dir, paths) = herds(&herd);
            let file = paths.herds_dir().join("h.toml").display().to_string();

            let printed = answered(&paths, Some("h"), "\n", &[]);

            assert!(
                before_block(&printed).ends_with(&format!(
                    "Not applied: {reason}. Together they belong in {file}:\n  \
                     [queue]\n  templates = [\"issue\", \"wayfinding\"]\n  # Prints routed tasks.\n  \
                     source = \"routed list\"\n\n  [template.wayfinding]\n  params = [\"number\"]\n  \
                     prompt = \"answer {{number}}\"\nStop offering this? [y/N] "
                )),
                "{printed}"
            );
            assert_eq!(text(&paths), herd);

            answered(&paths, Some("h"), "y\n", &[]);
            assert!(text(&paths).contains("declined = [\"wayfinding\"]"));
        }
    }

    #[test]
    fn groom_is_offered_only_to_a_herd_whose_groom_member_name_fits_32_characters() {
        let groomless = GRILLLESS.replace(
            "[template.groom]\nparams = []\nslot = false\nprompt = \"groom\"\n\n",
            "",
        );
        let (_dir, paths) = herds(&groomless);
        fs::remove_file(paths.herds_dir().join("h.toml")).unwrap();
        let fits = "a".repeat(32 - "groom-".len());
        let too_long = format!("{fits}b");
        for herd in [&fits, &too_long] {
            fs::write(paths.herds_dir().join(format!("{herd}.toml")), &groomless).unwrap();
        }

        let pending = pending(&paths, &|_| Some(false), &|_| false).unwrap();

        assert_eq!(
            pending,
            [(fits, vec!["grill", "groom"]), (too_long, vec!["grill"])]
        );
    }

    /// Writes `text` as herds `fits` and `fits` + "b", whose name is one character too long.
    fn herds_at_the_limit(text: &str, fits: usize) -> (tempfile::TempDir, Paths, String, String) {
        let (dir, paths) = herds(text);
        fs::remove_file(paths.herds_dir().join("h.toml")).unwrap();
        let fits = "a".repeat(fits);
        let too_long = format!("{fits}b");
        for herd in [&fits, &too_long] {
            fs::write(paths.herds_dir().join(format!("{herd}.toml")), text).unwrap();
        }
        (dir, paths, fits, too_long)
    }

    #[test]
    fn wayfinding_is_offered_to_a_non_local_herd_only_when_its_research_member_name_fits() {
        let without = GRILLLESS.replace(
            "[template.wayfinding]\nparams = []\nprompt = \"answer\"\n\n",
            "",
        );
        let (_dir, paths, fits, too_long) = herds_at_the_limit(&without, 16);

        let elsewhere = pending(&paths, &|_| Some(false), &|_| false).unwrap();
        let local = pending(&paths, &|_| Some(true), &|_| false).unwrap();

        assert_eq!(
            elsewhere,
            [
                (fits.clone(), vec!["grill", "wayfinding"]),
                (too_long.clone(), vec!["grill"])
            ]
        );
        assert_eq!(
            local,
            [
                (fits, vec!["grill", "wayfinding"]),
                (too_long, vec!["grill", "wayfinding"])
            ]
        );
    }

    #[test]
    fn grill_batch_is_offered_to_a_herd_whose_member_name_fits_or_whose_tracker_is_local() {
        let without = GRILLLESS.replace(
            "[template.grill-batch]\nparams = []\nprompt = \"batch\"\n\n",
            "",
        );
        let (_dir, paths, fits, too_long) = herds_at_the_limit(&without, 13);

        let not_local = pending(&paths, &|_| Some(false), &|_| false).unwrap();
        let local = pending(&paths, &|_| Some(true), &|_| false).unwrap();

        assert_eq!(
            not_local,
            [
                (fits.clone(), vec!["grill", "grill-batch"]),
                (too_long.clone(), vec!["grill"])
            ]
        );
        assert_eq!(
            local,
            [
                (fits, vec!["grill", "grill-batch"]),
                (too_long, vec!["grill", "grill-batch"])
            ]
        );
    }

    #[test]
    fn grill_batch_is_pending_only_for_a_herd_whose_tracker_can_be_read() {
        let without = LED.replace(
            "[template.grill-batch]\nparams = [\"number\"]\nprompt = \"batch {number}\"\n\n",
            "",
        );
        let (_dir, paths) = herds(&without);

        let not_local = pending(&paths, &|_| Some(false), &|_| false).unwrap();
        let local = pending(&paths, &|_| Some(true), &|_| false).unwrap();
        let unreadable = pending(&paths, &|_| None, &|_| false).unwrap();

        let offered = [(
            "h".to_string(),
            vec!["lead-follow-ups-ready", "grill-batch"],
        )];
        assert_eq!(not_local, offered);
        assert_eq!(local, offered);
        assert_eq!(
            unreadable,
            [("h".to_string(), vec!["lead-follow-ups-ready"])]
        );
    }

    /// Members whose open names change between reads, as when feed runs
    /// while an offer waits.
    struct Joining {
        reads: std::cell::RefCell<Vec<Vec<&'static str>>>,
        feeding: bool,
    }

    impl Members for Joining {
        fn unreleased(&self, _: &str, _: &str) -> Result<Vec<String>> {
            let now = self.reads.borrow_mut().remove(0);
            Ok(now.into_iter().map(String::from).collect())
        }

        fn hold_feed(&self) -> Result<Held> {
            match self.feeding {
                true => bail!("another feed is running"),
                false => Ok(Held::new(())),
            }
        }
    }

    const OLD_NAME: &str = "repo = \"/src/repo\"\n\n[template.wayfinding]\nparams = [\"id\"]\n\
         name = \"{herd}-research-{id}\" # ours\nprompt = \"answer {id}\"\n\n\
         [template.grill]\nparams = []\nprompt = \"g\"\n\n\
         [template.groom]\nparams = []\nprompt = \"g\"\n\n\
         [template.grill-batch]\nparams = []\nprompt = \"g\"\n";

    fn renamed_with(paths: &Paths, members: &dyn Members) -> String {
        let mut input = "y\n".as_bytes();
        let mut out = vec![];
        let how = Upgrade {
            running_leads: &BTreeSet::new(),
            now: at("2026-11-24T10:00:00Z"),
            terminal: Some(&mut input),
            render: &render,
            local_tracker: &|_| Some(true),
            members,
            lacks_wayfinding_setup: &|_| false,
            wayfinding_setup: &|_| bail!("nothing lacking"),
        };
        upgrade(paths, Some("h"), how, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn a_wayfinding_rename_keeps_the_comment_beside_the_name() {
        let (_dir, paths) = herds(OLD_NAME);
        let members = Joining {
            reads: vec![vec!["h-r-1"], vec!["h-r-1"]].into(),
            feeding: false,
        };

        renamed_with(&paths, &members);

        assert_eq!(
            text(&paths),
            OLD_NAME.replace("{herd}-research-{id}", "{herd}-{id}-research")
        );
    }

    #[test]
    fn a_wayfinding_rename_is_dropped_when_a_member_joins_or_feed_runs_while_it_waits() {
        for (joined, feeding, why) in [
            (
                vec!["h-research-q-01", "h-research-q-02"],
                false,
                "Not applied: h-research-q-01, h-research-q-02 still have the old name",
            ),
            (vec![], true, "Not applied: another feed is running."),
        ] {
            let (_dir, paths) = herds(OLD_NAME);
            let members = Joining {
                reads: vec![vec![], joined].into(),
                feeding,
            };

            let printed = renamed_with(&paths, &members);

            assert!(printed.contains(why), "{printed}");
            assert_eq!(text(&paths), OLD_NAME);
        }
    }

    /// Members no migration but a rename may ask for.
    struct Unread;

    impl Members for Unread {
        fn unreleased(&self, _: &str, _: &str) -> Result<Vec<String>> {
            panic!("read the members")
        }

        fn hold_feed(&self) -> Result<Held> {
            panic!("held feed")
        }
    }

    #[test]
    fn a_migration_that_renames_nothing_reads_no_members() {
        let (_dir, paths) = herds(LED);

        let printed = renamed_with(&paths, &Unread);

        assert!(printed.contains("Apply? [Y/n]"), "{printed}");
        assert!(text(&paths).contains("follow_ups_ready = false"));
    }

    #[test]
    fn a_herd_with_wayfinding_is_not_offered_it() {
        let (_dir, paths) = herds(&format!(
            "{UNROUTED}\n[template.wayfinding]\nparams = []\nprompt = \"x\"\n"
        ));

        assert_eq!(
            answered(&paths, Some("h"), "", &[]),
            "herd h is up to date\n"
        );
    }

    fn unrenderable(paths: &Paths, answers: &str) -> String {
        let running_leads = BTreeSet::new();
        let mut input = answers.as_bytes();
        let mut out = vec![];
        let how = Upgrade {
            running_leads: &running_leads,
            now: at("2026-11-24T10:00:00Z"),
            terminal: Some(&mut input),
            render: &|_, _| bail!("no origin"),
            local_tracker: &|_| Some(false),
            members: &NoMembers,
            lacks_wayfinding_setup: &|_| false,
            wayfinding_setup: &|_| bail!("nothing lacking"),
        };
        upgrade(paths, Some("h"), how, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn a_grill_that_cant_be_rendered_says_why_and_a_no_offers_it_again() {
        let (_dir, paths) = herds(GRILLLESS);

        let printed = unrenderable(&paths, "\n");

        assert!(
            printed
                .ends_with("Not applied: can't render it: no origin\nStop offering this? [y/N] "),
            "{printed}"
        );
        assert_eq!(text(&paths), GRILLLESS);
        assert!(unrenderable(&paths, "\n").contains("can't render it"));
    }

    #[test]
    fn stop_offering_a_grill_that_cant_be_rendered_declines_it() {
        let (_dir, paths) = herds(GRILLLESS);

        unrenderable(&paths, "y\n");

        assert_eq!(
            text(&paths),
            GRILLLESS.replace(
                "repo = \"/src/repo\"\n",
                "repo = \"/src/repo\"\ndeclined = [\"grill\"]\n"
            )
        );
    }

    #[test]
    fn a_decline_refused_when_a_grill_cant_be_rendered_leaves_no_backup() {
        let (_dir, paths) = herds(GRILLLESS);
        let repoless = GRILLLESS.replace("repo = \"/src/repo\"\n", "");

        let err =
            rendered_after(&paths, &repoless, b"y\n", &|_, _| bail!("no origin")).unwrap_err();

        assert!(
            format!("{err:#}").contains("missing field `repo`"),
            "{err:#}"
        );
        assert_eq!(text(&paths), repoless);
        assert_eq!(listing(&paths), ["h.toml"]);
    }

    #[test]
    fn a_herd_whose_template_table_is_inline_is_told_and_the_next_herd_still_offered() {
        let (_dir, paths) = herds(GRILLLESS);
        fs::write(
            paths.herds_dir().join("a.toml"),
            "repo = \"/r\"\ntemplate = { issue = { params = [], prompt = \"x\" } }\n",
        )
        .unwrap();

        let printed = answered(&paths, None, "\n\n\n\n\n", &[]);

        assert!(
            printed.contains("Not applied: can't render it: template is not a table\n"),
            "{printed}"
        );
        assert!(text(&paths).contains("[template.grill]"), "{printed}");
    }

    #[test]
    fn stop_offering_a_grill_whose_prompt_exists_declines_it() {
        let (_dir, paths) = herds(GRILLLESS);
        fs::write(paths.herds_dir().join("h-grill.md"), "mine\n").unwrap();

        answered(&paths, Some("h"), "y\n", &[]);

        assert_eq!(
            text(&paths),
            GRILLLESS.replace(
                "repo = \"/src/repo\"\n",
                "repo = \"/src/repo\"\ndeclined = [\"grill\"]\n"
            )
        );
    }
    /// The lead prompt init writes for a herd without a batch grill.
    fn init_lead_prompt() -> String {
        include_str!("../init/lead.md").replace("@GRILLING@", "Grilling is always the human's.")
    }
    const REVIEW_ROUNDS_LINE: &str = "Your review-round limit: {review_rounds}.\n\n";
    const DRAINED_RULE: &str =
        "re-arm after every exit but `{herd} drained`: on that, report done and\n   stop.";

    /// The lead prompt init wrote before `lead-review-rounds` and `lead-drained`.
    fn old_lead_prompt() -> String {
        let prompt = init_lead_prompt();
        assert!(prompt.contains(REVIEW_ROUNDS_LINE) && prompt.contains(DRAINED_RULE));
        prompt
            .replace(REVIEW_ROUNDS_LINE, "")
            .replace(DRAINED_RULE, "re-arm after every exit.")
    }

    /// A herd whose lead reads `prompt` from `h-lead.md` and has every other change.
    fn led_by_file(prompt: &str) -> (tempfile::TempDir, Paths) {
        let herd = LED.replace(
            "prompt = \"lead {herd} to {herd} drained in {review_rounds} rounds\"\n",
            "prompt_file = \"h-lead.md\"\nfollow_ups_ready = false\n",
        );
        let (dir, paths) = herds(&herd);
        fs::write(paths.herds_dir().join("h-lead.md"), prompt).unwrap();
        (dir, paths)
    }

    fn lead_prompt_text(paths: &Paths) -> String {
        fs::read_to_string(paths.herds_dir().join("h-lead.md")).unwrap()
    }

    #[test]
    fn yes_to_both_prompt_changes_gives_an_old_lead_prompt_inits_text() {
        let (_dir, paths) = led_by_file(&old_lead_prompt());
        let herd = text(&paths);
        let printed = answered(&paths, Some("h"), "y\ny\n", &[]);
        assert_eq!(lead_prompt_text(&paths), init_lead_prompt());
        assert_eq!(text(&paths), herd);
        let file = paths.herds_dir().join("h-lead.md").display().to_string();
        assert!(
            printed.starts_with(&format!(
                "lead-review-rounds — Writes the lead's review-round limit into its prompt where init puts it,\n\
                 so the lead reads its {{review_rounds}} beside its switches.\n\
                 --- {file}\n+++ {file}\n"
            )),
            "{printed}"
        );
        assert!(
            printed.contains("\n+Your review-round limit: {review_rounds}.\n+\n Grilling"),
            "{printed}"
        );
        assert!(
            printed.contains(
                "-   re-arm after every exit. @ON_MERGED@ On `<name> claimable`, feed.\n\
                 +   re-arm after every exit but `{herd} drained`: on that, report done and\n\
                 +   stop. @ON_MERGED@ On `<name> claimable`, feed.\n"
            ),
            "{printed}"
        );
        assert_eq!(
            answered(&paths, Some("h"), "", &[]),
            "herd h is up to date\n"
        );
    }

    #[test]
    fn a_yes_to_a_prompt_file_changed_by_hand_while_the_offer_waited_writes_nothing() {
        let (_dir, paths) = led_by_file(&old_lead_prompt());
        let file = paths.herds_dir().join("h-lead.md");
        let mut input = Meanwhile {
            meanwhile: Some(|| fs::write(&file, init_lead_prompt()).unwrap()),
            answer: b"y\n",
        };
        let how = Upgrade {
            running_leads: &BTreeSet::new(),
            now: at("2026-11-24T10:00:00Z"),
            terminal: Some(&mut input),
            render: &render,
            local_tracker: &|_| Some(false),
            members: &NoMembers,
            lacks_wayfinding_setup: &|_| false,
            wayfinding_setup: &|_| bail!("nothing lacking"),
        };
        let mut out = vec![];
        upgrade(&paths, Some("h"), how, &mut out).unwrap();
        let printed = String::from_utf8(out).unwrap();
        assert!(
            printed.ends_with(&format!(
                "Apply? [Y/n] Not applied: {} already has this change.\n",
                file.display()
            )),
            "{printed}"
        );
        assert_eq!(lead_prompt_text(&paths), init_lead_prompt());
        let mut names: Vec<_> = fs::read_dir(paths.herds_dir())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| !n.starts_with('.'))
            .collect();
        names.sort();
        assert_eq!(names, ["h-lead.md", "h.toml"]);
    }

    #[test]
    fn a_prompt_change_backs_up_the_prompt_file_not_the_herd_file() {
        let (_dir, paths) = led_by_file(&old_lead_prompt());
        answered(&paths, Some("h"), "y\nn\n", &[]);
        let mut files: Vec<_> = fs::read_dir(paths.herds_dir())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| !n.starts_with('.'))
            .collect();
        files.sort();
        assert_eq!(
            files,
            [
                "h-lead.md",
                "h-lead.md.bak-2026-11-24T10-00-00Z",
                "h.toml",
                "h.toml.bak-2026-11-24T10-00-00Z"
            ]
        );
        let kept = fs::read_to_string(paths.herds_dir().join(&files[1])).unwrap();
        assert_eq!(kept, old_lead_prompt());
        assert!(text(&paths).contains("declined = [\"lead-drained\"]"));
    }

    #[test]
    fn a_lead_prompt_with_each_change_by_hand_is_up_to_date() {
        let by_hand = "Lead {herd}; stop at {herd} drained.\nAt most {review_rounds} rounds.\n";
        let (_dir, paths) = led_by_file(by_hand);
        assert_eq!(
            answered(&paths, Some("h"), "", &[]),
            "herd h is up to date\n"
        );
        assert_eq!(lead_prompt_text(&paths), by_hand);
    }

    #[test]
    fn a_running_lead_is_told_it_reads_a_prompt_change_at_its_next_start() {
        let (_dir, paths) = led_by_file(&old_lead_prompt());
        let printed = answered(&paths, Some("h"), "y\ny\n", &["h"]);
        assert!(
            printed.starts_with(
                "lead-review-rounds — Writes the lead's review-round limit into its prompt where init puts it,\n\
                 so the lead reads its {review_rounds} beside its switches.\n\
                 lead-h is running; it reads this at its next restart or revive.\n---"
            ),
            "{printed}"
        );
        assert!(
            printed.contains(
                "instead of re-arming its watch after every exit.\n\
                 lead-h is running; it reads this at its next restart or revive.\n---"
            ),
            "{printed}"
        );
    }

    #[test]
    fn a_reworded_anchor_is_shown_where_it_belongs_not_changed() {
        let reworded = old_lead_prompt().replace("Grilling is always", "Grilling stays");
        let (_dir, paths) = led_by_file(&reworded);
        let file = paths.herds_dir().join("h-lead.md").display().to_string();
        let printed = answered(&paths, Some("h"), "\nn\n", &[]);
        assert!(
            printed.starts_with(&format!(
                "lead-review-rounds — Writes the lead's review-round limit into its prompt where init puts it,\n\
                 so the lead reads its {{review_rounds}} beside its switches.\n\
                 Not applied: \"Grilling is always the human's.\" is not in {file}. \
                 It belongs in {file}, before \"Grilling is always the human's.\":\n  \
                 Your review-round limit: {{review_rounds}}.\n  \n\
                 Stop offering this? [y/N] lead-drained — "
            )),
            "{printed}"
        );
        assert_eq!(lead_prompt_text(&paths), reworded);
    }

    #[test]
    fn a_doubled_anchor_is_shown_not_changed_and_can_be_declined() {
        let doubled = old_lead_prompt().replace(
            "re-arm after every exit.",
            "re-arm after every exit. Then re-arm after every exit.",
        );
        let (_dir, paths) = led_by_file(&doubled);
        let file = paths.herds_dir().join("h-lead.md").display().to_string();
        let printed = answered(&paths, Some("h"), "n\ny\n", &[]);
        assert!(
            printed.ends_with(&format!(
                "lead-drained — Tells the lead to report done and stop on `<herd> drained`,\n\
                 instead of re-arming its watch after every exit.\n\
                 Not applied: \"re-arm after every exit.\" appears 2 times in {file}. \
                 It belongs in {file}, in place of \"re-arm after every exit.\":\n  \
                 re-arm after every exit but `{{herd}} drained`: on that, report done and\n     \
                 stop.\n\
                 Stop offering this? [y/N] "
            )),
            "{printed}"
        );
        assert_eq!(lead_prompt_text(&paths), doubled);
        assert!(
            text(&paths).contains("declined = [\"lead-review-rounds\", \"lead-drained\"]"),
            "{}",
            text(&paths)
        );
    }

    #[test]
    fn each_prompt_migration_skips_and_tells_on_a_reworded_or_doubled_anchor() {
        let grilling = "Grilling is always the human's.";
        let re_arm = "re-arm after every exit.";
        let reworded = old_lead_prompt()
            .replace(grilling, "Grilling stays the human's.")
            .replace(re_arm, "re-arm after each exit.");
        let doubled = old_lead_prompt()
            .replace(grilling, &format!("{grilling} {grilling}"))
            .replace(re_arm, &format!("{re_arm} Then {re_arm}"));
        for (prompt, times) in [(reworded, "is not"), (doubled, "appears 2 times")] {
            let (_dir, paths) = led_by_file(&prompt);
            let file = paths.herds_dir().join("h-lead.md").display().to_string();
            let printed = answered(&paths, Some("h"), "\n\n", &[]);
            for (id, anchor) in [("lead-review-rounds", grilling), ("lead-drained", re_arm)] {
                assert!(printed.contains(&format!("{id} — ")), "{printed}");
                assert!(
                    printed.contains(&format!("Not applied: {anchor:?} {times} in {file}.")),
                    "{id}: {printed}"
                );
            }
            assert!(!printed.contains("Apply?"), "{printed}");
            assert_eq!(lead_prompt_text(&paths), prompt);
            assert!(!text(&paths).contains("declined"), "{}", text(&paths));
        }
    }

    #[test]
    fn an_inline_lead_prompt_is_edited_in_its_own_quoting_and_layout() {
        let herd = LED.replace(
            "prompt = \"lead {herd} to {herd} drained in {review_rounds} rounds\"\n",
            "prompt = \"\"\"\nLead {herd}.\n\nGrilling is always the human's.\n\
             Watch, and re-arm after every exit.\n\"\"\" # by hand\nfollow_ups_ready = false\n",
        );
        let (_dir, paths) = herds(&herd);
        answered(&paths, Some("h"), "y\ny\n", &[]);
        assert_eq!(
            text(&paths),
            herd.replace(
                "Grilling is always",
                "Your review-round limit: {review_rounds}.\n\nGrilling is always"
            )
            .replace(
                "re-arm after every exit.",
                "re-arm after every exit but `{herd} drained`: on that, report done and\n   stop."
            )
        );
        let prompt = super::super::lead_config(&paths, "h").unwrap();
        assert!(prompt.prompt.text.contains("Your review-round limit"));
    }

    #[test]
    fn a_yes_to_an_inline_prompt_reworded_while_the_offer_waited_is_not_applied() {
        let inline = "prompt = \"Lead {herd} to {herd} drained. Grilling is always the human's.\"\n\
                      follow_ups_ready = false\n";
        let herd = LED.replace(
            "prompt = \"lead {herd} to {herd} drained in {review_rounds} rounds\"\n",
            inline,
        );
        let (_dir, paths) = herds(&herd);
        let file = paths.herds_dir().join("h.toml");
        let reworded = herd
            .replace("Grilling is always", "Grilling stays")
            .replace('\n', "\r\n");
        let mut input = Meanwhile {
            meanwhile: Some(|| fs::write(&file, &reworded).unwrap()),
            answer: b"y\n",
        };
        let mut out = vec![];
        let how = Upgrade {
            running_leads: &BTreeSet::new(),
            now: at("2026-11-24T10:00:00Z"),
            terminal: Some(&mut input),
            render: &render,
            local_tracker: &|_| Some(false),
            members: &NoMembers,
            lacks_wayfinding_setup: &|_| false,
            wayfinding_setup: &|_| bail!("nothing lacking"),
        };
        upgrade(&paths, Some("h"), how, &mut out).unwrap();
        let printed = String::from_utf8(out).unwrap();
        assert!(
            printed.ends_with(&format!(
                "Apply? [Y/n] Not applied: {} changed and no longer takes it.\n",
                file.display()
            )),
            "{printed}"
        );
        assert_eq!(text(&paths), reworded);
        let names: Vec<_> = fs::read_dir(paths.herds_dir())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| !n.starts_with('.'))
            .collect();
        assert_eq!(names, ["h.toml"]);
    }

    /// `paths` with only its definitions able to reach the herds dir.
    fn through_definitions(paths: Paths) -> (Paths, PathBuf) {
        let dir = paths.herds_dir();
        let paths = Paths {
            config: PathBuf::from("/nonexistent"),
            ..paths
        };
        (paths, dir)
    }

    #[test]
    fn upgrade_reads_and_writes_herd_files_through_the_herd_definitions() {
        let (_herd_dir, paths) = herds(&LED.replace(
            "done = \"exit 0\"\n",
            &format!("done = \"exit 0\"\n{MERGED_BY_HAND}"),
        ));
        let before = text(&paths);
        let (paths, dir) = through_definitions(paths);
        answered(&paths, Some("h"), "y\ny\n", &[]);
        let edited = fs::read_to_string(dir.join("h.toml")).unwrap();
        assert!(edited.contains("follow_ups_ready = false"), "{edited}");
        assert!(edited.contains("declined = [\"merged-repo\"]"), "{edited}");
        let backup = dir.join("h.toml.bak-2026-11-24T10-00-00Z");
        assert_eq!(fs::read_to_string(backup).unwrap(), before);

        let (_prompt_dir, paths) = led_by_file(&old_lead_prompt());
        let (paths, dir) = through_definitions(paths);
        answered(&paths, Some("h"), "y\nn\n", &[]);
        let backup = dir.join("h-lead.md.bak-2026-11-24T10-00-00Z");
        assert_eq!(fs::read_to_string(backup).unwrap(), old_lead_prompt());
        assert_ne!(
            fs::read_to_string(dir.join("h-lead.md")).unwrap(),
            old_lead_prompt()
        );

        let (_grill_dir, paths) = herds(GRILLLESS);
        let (paths, dir) = through_definitions(paths);
        answered(&paths, Some("h"), "\n", &[]);
        assert!(
            fs::read_to_string(dir.join("h.toml"))
                .unwrap()
                .contains("prompt_file = \"h-grill.md\"")
        );
        assert_eq!(
            fs::read_to_string(dir.join("h-grill.md")).unwrap(),
            "grill {number}\n"
        );
    }

    /// The merge question init wrote before squash, for a lead whose token merges.
    const MERGE_ASK: &str = "When you need the human, run `loopherd report --kind question \"<the exact\n\
        question>\"` and end your turn. With merge off, a merge question carries the PR\n\
        link, any PR that must merge first, and the line\n\
        `! GH_TOKEN=$(gh auth token --user acme) gh pr merge <n> --repo acme/widgets --merge --match-head-commit <full sha>`\n\
        for the head your reviewer verified. Single-quote that question ('...', not\n\
        \"...\"): double quotes run the $(...) and leak the token.\n";
    const STACK_STEP: &str = "Once a stacked PR's parent is squash-merged, `loopherd tell` the member to\n\
        merge `origin/<default>` into the child and push, never force-push, before\n\
        the child's gate and merge.";

    /// A lead prompt opening that has every other prompt change.
    const LEAD_OPENING: &str = "Lead {herd} to {herd} drained in {review_rounds} rounds.\n\n";

    fn squashed(prompt: &str) -> String {
        prompt.replace(" --merge ", " --squash ")
    }

    #[test]
    fn a_yes_to_squash_merge_swaps_a_prompt_files_merge_line_and_adds_the_stack_step() {
        let prompt = format!(
            "{}\n{MERGE_ASK}",
            init_lead_prompt().replace(" @MERGE_ASK@", "")
        );
        let (_dir, paths) = led_by_file(&prompt);
        let printed = answered(&paths, Some("h"), "y\n", &[]);
        assert!(
            printed.starts_with(
                "squash-merge — Swaps --merge for --squash in the lead prompt's `gh pr merge` lines,\n\
                 and adds the stack step for a squashed parent. Decline it where squash isn't allowed.\n"
            ),
            "{printed}"
        );
        assert_eq!(
            lead_prompt_text(&paths),
            format!("{}\n{STACK_STEP}\n", squashed(&prompt))
        );
        assert_eq!(
            answered(&paths, Some("h"), "", &[]),
            "herd h is up to date\n"
        );
    }

    #[test]
    fn squash_merge_swaps_every_merge_line_keeping_the_rest_of_each() {
        let admin = "the human merges from their own\nterminal: \
                     `gh pr merge <n> --repo acme/widgets --merge --admin --match-head-commit <full sha>`.\n";
        let prompt = format!("{LEAD_OPENING}{MERGE_ASK}\nOr {admin}");
        let (_dir, paths) = led_by_file(&prompt);
        answered(&paths, Some("h"), "y\n", &[]);
        assert_eq!(
            lead_prompt_text(&paths),
            format!(
                "{LEAD_OPENING}{}\n{STACK_STEP}\n\nOr {}",
                squashed(MERGE_ASK),
                squashed(admin)
            )
        );
    }

    #[test]
    fn squash_merge_edits_an_inline_prompt_in_its_own_quoting() {
        let line = "Ask with `gh pr merge <n> --repo acme/widgets --merge --admin --match-head-commit <sha>`.";
        let herd = LED.replace(
            "prompt = \"lead {herd} to {herd} drained in {review_rounds} rounds\"\n",
            &format!(
                "prompt = \"Lead {{herd}} to {{herd}} drained in {{review_rounds}}.\\n\\n{line}\\n\" # by hand\n\
                 follow_ups_ready = false\n"
            ),
        );
        let (_dir, paths) = herds(&herd);
        answered(&paths, Some("h"), "y\n", &[]);
        let step = STACK_STEP.replace('\n', "\\n");
        assert_eq!(
            text(&paths),
            herd.replace(line, &format!("{}\\n\\n{step}", squashed(line)))
        );
    }

    #[test]
    fn a_no_to_squash_merge_declines_it_and_leaves_the_prompt() {
        let prompt = format!("{LEAD_OPENING}{MERGE_ASK}");
        let (_dir, paths) = led_by_file(&prompt);
        answered(&paths, Some("h"), "n\n", &[]);
        assert_eq!(lead_prompt_text(&paths), prompt);
        assert!(text(&paths).contains("declined = [\"squash-merge\"]"));
        assert_eq!(
            answered(&paths, Some("h"), "", &[]),
            "herd h is up to date\n"
        );
    }

    #[test]
    fn a_prompt_already_squashing_or_without_a_merge_line_is_up_to_date_for_squash_merge() {
        for prompt in [
            format!("{LEAD_OPENING}{}", squashed(MERGE_ASK)),
            format!("{LEAD_OPENING}Run `git merge --merge` on a conflict.\n"),
        ] {
            let (_dir, paths) = led_by_file(&prompt);
            assert_eq!(
                answered(&paths, Some("h"), "", &[]),
                "herd h is up to date\n",
                "{prompt}"
            );
        }
    }

    const BY_INIT: &str = "# Herd h: one worker per ready GitHub issue in acme/widgets.\n\
        # Written by `loopherd init`; yours to edit.\n";

    const PUSH_AS_ACME: &str =
        "Push as acme with `GH_TOKEN=$(gh auth token --user acme) git push`.\n";

    const MERGED_AS_ACME: &str =
        "GH_TOKEN=$(gh auth token --user acme) gh pr list --repo acme/widgets";

    /// The herd file's own record of acme, as init writes it now.
    const ACME_RECORDED: &str = "gh_account = \"acme\"\n";

    const MERGED_AS_PLACEHOLDER: &str =
        "GH_TOKEN=$(gh auth token --user {gh_account}) gh pr list --repo acme/widgets";

    fn issue_herd(prompt: &str, merged: &str) -> String {
        format!(
            "repo = \"/src/repo\"\n\n[queue]\ntemplate = \"issue\"\nsource = \"list\"\nmax = 2\n\n\
             [template.issue]\nparams = [\"number\"]\nprompt = '''\n{prompt}'''\nmerged = {merged:?}\n"
        )
    }

    fn offers_gh_account(herd: &str) -> bool {
        let (_dir, paths) = herds(herd);
        let pending = pending(&paths, &|_| Some(false), &|_| false).unwrap();
        pending.iter().any(|(_, ids)| ids.contains(&"gh-account"))
    }

    #[test]
    fn gh_account_is_offered_only_to_a_herd_init_wrote_that_records_an_account() {
        let herd = issue_herd(PUSH_AS_ACME, MERGED_AS_ACME);
        assert!(offers_gh_account(&format!("{BY_INIT}{herd}")));

        assert!(!offers_gh_account(&herd), "hand-written");
        let unrecorded = issue_herd(PUSH_AS_ACME, "gh pr list --repo acme/widgets");
        assert!(!offers_gh_account(&format!("{BY_INIT}{unrecorded}")));
        let prompt_placed = issue_herd(
            "Push with `gh auth token --user {gh_account}`.\n",
            MERGED_AS_ACME,
        );
        assert!(
            offers_gh_account(&format!("{BY_INIT}{prompt_placed}")),
            "its check still names acme"
        );
        let placed = issue_herd(
            "Push with `gh auth token --user {gh_account}`.\n",
            MERGED_AS_PLACEHOLDER,
        );
        assert!(!offers_gh_account(&format!(
            "{BY_INIT}{ACME_RECORDED}{placed}"
        )));
    }

    #[test]
    fn a_prompt_naming_two_logins_is_shown_for_a_hand_edit_not_skipped() {
        let prompt = "Push with `gh auth token --user acme)` or `gh auth token --user bot)`.\n";
        let herd = format!(
            "{BY_INIT}{ACME_RECORDED}{}",
            issue_herd(prompt, MERGED_AS_PLACEHOLDER)
        );
        let (_dir, paths) = herds(&herd);

        let shown = answered(&paths, Some("h"), &"\n".repeat(10), &[]);

        assert!(
            shown.contains(
                "Not applied: it names a gh account other than acme, or more than one, or its \
                 quoting can't hold the change. It belongs in [template.issue]'s prompt:\n  \
                 {gh_account}, in place of acme where a command runs gh as it\n"
            ),
            "{shown}"
        );
        let after: toml::Table = text(&paths).parse().unwrap();
        assert_eq!(after["template"]["issue"]["prompt"].as_str(), Some(prompt));
    }

    const TWO_LOGINS: &str =
        "Push with `gh auth token --user acme)` or `gh auth token --user bot)`.\n";

    /// A herd init wrote whose only pending change is `gh-account`: `issue`
    /// holds its issue template's prompt, and its lead's names two logins.
    fn led_as_two_logins(issue: &str) -> (tempfile::TempDir, Paths) {
        let (dir, paths) = led_by_file(&format!("{LEAD_OPENING}{TWO_LOGINS}"));
        let herd = text(&paths).replace("prompt = \"work {number}\"\n", issue);
        let herd = format!("{BY_INIT}{ACME_RECORDED}{herd}");
        fs::write(paths.herds_dir().join("h.toml"), herd).unwrap();
        (dir, paths)
    }

    /// The note `led_as_two_logins` gets for its lead's prompt.
    fn lead_left_for_a_hand_edit(paths: &Paths) -> String {
        format!(
            "Left for a hand edit: it names a gh account other than acme, or more than one, \
             or its quoting can't hold the change. It belongs in {}:\n  \
             {{gh_account}}, in place of acme where a command runs gh as it\n",
            paths.herds_dir().join("h-lead.md").display()
        )
    }

    #[test]
    fn a_prompt_gh_account_cannot_place_is_shown_with_the_offer_for_those_it_can() {
        for answer in ["y\n", "n\n"] {
            let (_dir, paths) = led_as_two_logins(&format!("prompt = '''\n{PUSH_AS_ACME}'''\n"));
            let herd = text(&paths);
            let lead_prompt = lead_prompt_text(&paths);

            let shown = answered(&paths, Some("h"), answer, &[]);

            let (_, offer) = shown.split_once("gh-account — ").expect(&shown);
            let (offer, _) = offer.split_once("Apply?").expect(&shown);
            assert!(offer.contains("+Push as {gh_account} with"), "{shown}");
            assert!(
                offer.contains(&lead_left_for_a_hand_edit(&paths)),
                "{shown}"
            );
            assert_eq!(lead_prompt_text(&paths), lead_prompt);
            let after = text(&paths);
            if answer == "y\n" {
                let placed = "Push as {gh_account} with \
                              `GH_TOKEN=$(gh auth token --user {gh_account}) git push`.\n";
                assert_eq!(after, herd.replace(PUSH_AS_ACME, placed));
            } else {
                let declined = "declined = [\"gh-account\"]\n";
                assert!(after.contains(declined), "{after}");
                assert_eq!(after.replacen(declined, "", 1), herd);
            }
        }
    }

    /// Collects what is printed, running `meanwhile` once `at` has been, as a
    /// hand edit made while an offer is built.
    struct MeanwhilePrinting<F: FnMut()> {
        at: &'static str,
        meanwhile: Option<F>,
        printed: Vec<u8>,
    }

    impl<F: FnMut()> Write for MeanwhilePrinting<F> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.printed.extend_from_slice(buf);
            if String::from_utf8_lossy(&self.printed).contains(self.at)
                && let Some(mut meanwhile) = self.meanwhile.take()
            {
                meanwhile();
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn an_offer_whose_prompt_files_all_changed_while_it_was_built_says_so_and_asks_nothing() {
        let placed = "Push as {gh_account} with `gh auth token --user {gh_account}`.\n";
        for (now, why) in [
            (placed, "already has this change"),
            (TWO_LOGINS, "changed and no longer takes it"),
        ] {
            let (_dir, paths) = led_as_two_logins("prompt_file = \"h-issue.md\"\n");
            let issue = paths.herds_dir().join("h-issue.md");
            fs::write(&issue, PUSH_AS_ACME).unwrap();
            let herd = text(&paths);
            let mut out = MeanwhilePrinting {
                at: "gh-account — ",
                meanwhile: Some(|| fs::write(&issue, now).unwrap()),
                printed: vec![],
            };
            let how = Upgrade {
                running_leads: &BTreeSet::new(),
                now: at("2026-11-24T10:00:00Z"),
                terminal: Some(&mut std::io::empty()),
                render: &render,
                local_tracker: &|_| Some(false),
                members: &NoMembers,
                lacks_wayfinding_setup: &|_| false,
                wayfinding_setup: &|_| bail!("nothing lacking"),
            };

            upgrade(&paths, Some("h"), how, &mut out).unwrap();

            let printed = String::from_utf8(out.printed).unwrap();
            assert!(
                before_block(&printed).ends_with(&format!(
                    "{}Not applied: {} {why}.\n",
                    lead_left_for_a_hand_edit(&paths),
                    issue.display()
                )),
                "{printed}"
            );
            assert_eq!(text(&paths), herd);
            assert_eq!(fs::read_to_string(&issue).unwrap(), now);
        }
    }

    #[test]
    fn a_prompt_running_gh_as_a_login_the_herd_does_not_record_is_shown_for_a_hand_edit() {
        let prompt = "Push as bot with `GH_TOKEN=$(gh auth token --user bot) git push`.\n";
        let herd = format!(
            "{BY_INIT}{ACME_RECORDED}{}",
            issue_herd(prompt, MERGED_AS_PLACEHOLDER)
        );
        let (_dir, paths) = herds(&herd);

        let shown = answered(&paths, Some("h"), &"\n".repeat(10), &[]);

        assert!(
            shown.contains(
                "Not applied: it names a gh account other than acme, or more than one, or its \
                 quoting can't hold the change. It belongs in [template.issue]'s prompt:\n"
            ),
            "{shown}"
        );
        let after: toml::Table = text(&paths).parse().unwrap();
        assert_eq!(after["template"]["issue"]["prompt"].as_str(), Some(prompt));
    }

    #[test]
    fn a_yes_to_gh_account_rewrites_the_prompt_and_the_check_and_records_the_account() {
        let (_dir, paths) = herds(&format!(
            "{BY_INIT}{}",
            issue_herd(PUSH_AS_ACME, MERGED_AS_ACME)
        ));

        let shown = answered(&paths, Some("h"), &"\n".repeat(10), &[]);

        assert!(
            shown.contains("gh-account — Writes {gh_account}"),
            "{shown}"
        );
        let herd: toml::Table = text(&paths).parse().unwrap();
        let issue = &herd["template"]["issue"];
        assert_eq!(
            issue["prompt"].as_str(),
            Some(
                "Push as {gh_account} with `GH_TOKEN=$(gh auth token --user {gh_account}) git push`.\n"
            )
        );
        assert_eq!(issue["merged"].as_str(), Some(MERGED_AS_PLACEHOLDER));
        assert_eq!(herd["gh_account"].as_str(), Some("acme"));
        assert_eq!(
            crate::init::recorded_account(&paths, "h").as_deref(),
            Some("acme")
        );
    }

    #[test]
    fn a_yes_to_gh_account_replaces_a_recorded_key_that_is_not_a_login() {
        for bad in ["gh_account = \"\"\n", "gh_account = \"acme corp\"\n"] {
            let (_dir, paths) = herds(&format!(
                "{BY_INIT}{bad}{}",
                issue_herd(PUSH_AS_ACME, MERGED_AS_ACME)
            ));

            answered(&paths, Some("h"), &"\n".repeat(10), &[]);

            let herd: toml::Table = text(&paths).parse().unwrap();
            assert_eq!(herd["gh_account"].as_str(), Some("acme"), "{bad}");
            assert_eq!(
                crate::init::recorded_account(&paths, "h").as_deref(),
                Some("acme"),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_replaced_gh_account_key_keeps_its_comments() {
        let (_dir, paths) = herds(&format!(
            "{BY_INIT}# who merges\ngh_account = \"acme corp\"  # ask Ann\n{}",
            issue_herd(PUSH_AS_ACME, MERGED_AS_ACME)
        ));

        answered(&paths, Some("h"), &"\n".repeat(10), &[]);

        let after = text(&paths);
        assert!(after.starts_with(BY_INIT), "{after}");
        assert!(
            after.contains("# who merges\ngh_account = \"acme\"  # ask Ann\n"),
            "{after}"
        );
    }

    #[test]
    fn gh_account_rewrites_only_the_checks_that_run_gh_as_the_recorded_account() {
        let as_bob = "GH_TOKEN=$(gh auth token --user bob) gh pr list";
        let herd = format!(
            "{BY_INIT}{}\n[template.other]\nparams = []\nprompt = \"go\"\ndone = {as_bob:?}\n",
            issue_herd(PUSH_AS_ACME, MERGED_AS_ACME)
        );
        let (_dir, paths) = herds(&herd);

        answered(&paths, Some("h"), &"\n".repeat(10), &[]);

        let herd: toml::Table = text(&paths).parse().unwrap();
        let templates = &herd["template"];
        assert_eq!(
            templates["issue"]["merged"].as_str(),
            Some(MERGED_AS_PLACEHOLDER)
        );
        assert_eq!(templates["other"]["done"].as_str(), Some(as_bob));
    }

    /// What `herd upgrade h` offers as `gh-account` for a herd recording acme
    /// whose `[template.issue]` has the check `done`, given in TOML.
    fn gh_account_offer_over(done: &str) -> Option<String> {
        let herd = issue_herd("go\n", MERGED_AS_PLACEHOLDER);
        let (_dir, paths) = herds(&format!("{BY_INIT}{ACME_RECORDED}{herd}done = {done}\n"));
        let shown = answered(&paths, Some("h"), &"\n".repeat(10), &[]);
        let (_, offer) = shown.split_once("gh-account — ")?;
        Some(offer.to_string())
    }

    #[test]
    fn a_check_naming_the_recorded_login_that_gh_account_cannot_rewrite_is_shown_for_a_hand_edit() {
        for done in [
            // Another case, with the login also the repo's owner.
            r#""GH_TOKEN=$(gh auth token --user Acme) gh pr list --repo Acme/widgets""#,
            r#""GH_TOKEN=$(gh auth token -u acme) gh pr list""#,
            r#""GH_TOKEN=$(gh auth token --user=acme) gh pr list""#,
            r#""gh auth token --user acme && gh auth token --user bob""#,
            // Quotes nested in a quoted command substitution.
            r#"'GH_TOKEN="$(gh auth token --user "acme")" gh pr list'"#,
            r#"'GH_TOKEN="$(gh auth token -u "acme")" gh pr list'"#,
            r#"'GH_TOKEN="$(gh auth token --user="acme")" gh pr list'"#,
        ] {
            let offer = gh_account_offer_over(done).expect(done);

            assert!(
                offer.contains(
                    "Not applied: it names a gh account other than acme, or more than one, or \
                     its quoting can't hold the change, or it names acme in a form this doesn't \
                     rewrite. It belongs in [template.issue]'s done:\n  \
                     {gh_account}, in place of acme where a command runs gh as it\n"
                ),
                "{offer}"
            );
            assert!(
                !offer.contains("gh_account = "),
                "already recorded: {offer}"
            );
        }
    }

    #[test]
    fn a_hand_edit_to_a_check_says_to_record_the_account_where_no_valid_key_does() {
        let two_logins = "GH_TOKEN=$(gh auth token --user acme) gh pr list; \
                          GH_TOKEN=$(gh auth token --user bob) gh pr list";
        for key in ["", "gh_account = \"acme corp\"\n"] {
            let (_dir, paths) = herds(&format!(
                "{BY_INIT}{key}{}done = {two_logins:?}\n",
                issue_herd("go\n", MERGED_AS_PLACEHOLDER)
            ));

            let shown = answered(&paths, Some("h"), &"\n".repeat(10), &[]);

            assert!(
                shown.contains(
                    "It belongs in [template.issue]'s done:\n  \
                     {gh_account}, in place of acme where a command runs gh as it\n  \
                     and gh_account = \"acme\" above the herd file's first table, to keep \
                     acme as its account\n"
                ),
                "{shown}"
            );
        }
    }

    #[test]
    fn a_check_that_does_not_run_gh_as_the_recorded_login_is_not_shown_for_a_hand_edit() {
        for done in [
            r#""GH_TOKEN=$(gh auth token --user bob) gh pr list --repo acme/widgets""#,
            r#""gh pr list --repo acme/widgets""#,
        ] {
            assert_eq!(gh_account_offer_over(done), None, "{done}");
        }
    }

    #[test]
    fn a_check_left_naming_the_recorded_login_is_shown_with_the_offer_for_those_rewritten() {
        let herd = format!(
            "{BY_INIT}{}done = \"GH_TOKEN=$(gh auth token -u acme) gh pr list\"\n",
            issue_herd("go\n", MERGED_AS_ACME)
        );
        let (_dir, paths) = herds(&herd);

        let shown = answered(&paths, Some("h"), &"\n".repeat(10), &[]);

        let (_, offer) = shown.split_once("gh-account — ").expect(&shown);
        let (offer, _) = offer.split_once("Apply?").expect(&shown);
        assert!(offer.contains("Left for a hand edit: "), "{shown}");
        assert!(
            offer.contains("It belongs in [template.issue]'s done:\n"),
            "{shown}"
        );
        let after: toml::Table = text(&paths).parse().unwrap();
        let issue = &after["template"]["issue"];
        assert_eq!(issue["merged"].as_str(), Some(MERGED_AS_PLACEHOLDER));
    }
}
