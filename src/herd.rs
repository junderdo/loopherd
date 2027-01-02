//! Herd files (D7, D9) and `loopherd add`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use toml_edit::{Item, Key, TableLike};

use crate::authority::{Created, Herds};
use crate::config::ConfigFile;
use crate::herdr::Herdr;
use crate::ledger::{AgentRecord, Attended, Ledger};
use crate::requester::Asker;
use crate::sandbox::{Probe, SandboxMode, UnixSockets};
use crate::sharing::{Kind, Tag};
use crate::spawn::{Checkout, MemberOf, Prompt, SHELL_TIMEOUT, SpawnRequest, Spawned, preview};
use crate::template::Template;
use crate::worker_sandbox::WorkerSandbox;

mod edit;
mod files;
pub mod gh_account;
mod keys;
mod remove;
mod rename;
mod upgrade;

pub use edit::{get, rewrite, set, unset};
pub use files::{FileHerds, NewFiles};
pub use keys::help as keys_help;
pub use remove::{Records, Removal, remove};
pub use rename::{Steps, rename};
pub use upgrade::{
    ByHand, Leftover, Members, NewTemplate, OnApply, Outcome, RepoEdit, RepoSetup, RoutedQueue,
    SQUASH_MERGE, Upgrade, WAYFINDING_SETUP, add_declined, lead_prompt_place, new_features,
    pending, upgrade,
};

#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(serde::Serialize))]
#[serde(deny_unknown_fields)]
struct HerdFile {
    repo: String,
    /// Whether unlabeled cards on `repo` go to this herd (D280).
    #[serde(default)]
    default: bool,
    /// The person, by name or ID, whose shepherd acts on this herd (D278 item 3); the owner person when unset.
    keeper: Option<String>,
    /// The herd's recorded gh account, which [`crate::init::recorded_account`] reads.
    #[serde(rename = "gh_account")]
    _gh_account: Option<String>,
    /// The shepherd over this herd is `shepherd-<this>`; the default shepherd when unset (D336).
    shepherd: Option<String>,
    workspace: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    template: BTreeMap<String, TemplateFile>,
    queue: Option<QueueFile>,
    lead: Option<LeadFile>,
    worker: Option<WorkerFile>,
    /// Commands `feed` runs in `repo` once per member, after it merges.
    #[serde(default)]
    after_merge: Vec<String>,
    /// Minutes a member may sit idle on a paused stop before a watch says it stalled.
    stalled_after: Option<i64>,
    /// Hours a card or member may wait on a Git LFS lock before the wait
    /// becomes a question for the human (D299).
    lock_wait_timeout: Option<i64>,
    /// Ids of upgrade migrations this herd turned down; `herd upgrade` skips them.
    #[serde(default)]
    declined: Vec<String>,
}

/// A herd's lead member (D17).
#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(serde::Serialize))]
#[serde(deny_unknown_fields)]
struct LeadFile {
    prompt: Option<String>,
    prompt_file: Option<String>,
    args: Option<Vec<String>>,
    merge: Option<bool>,
    install: Option<bool>,
    rebase: Option<bool>,
    #[serde(alias = "new_cards")]
    new_tasks: Option<bool>,
    design_escalation: Option<bool>,
    blocked_dialogs: Option<bool>,
    follow_ups_ready: Option<bool>,
    review_rounds: Option<NonZeroU32>,
    regate_rounds: Option<u32>,
    context_limit: Option<crate::context::Limit>,
    #[serde(default)]
    merge_guard: MergeGuard,
    #[serde(default)]
    sandbox: SandboxMode,
    /// MCP servers, by name, from the human's own Claude config; a lead gets no others.
    #[serde(default)]
    mcp_servers: Vec<String>,
    unix_sockets: Option<UnixSockets>,
    /// Lets the lead's sandbox reach macOS's certificate service, which `gh` needs there.
    #[serde(default)]
    weaker_network_isolation: bool,
    /// Commands `loopherd gate` runs, in its broker, on a commit merged with the base.
    #[serde(default)]
    gate: Vec<String>,
}

/// A herd's workers: every member but its lead.
#[derive(Debug, Default, Deserialize)]
#[cfg_attr(test, derive(serde::Serialize))]
#[serde(deny_unknown_fields)]
struct WorkerFile {
    #[serde(default)]
    sandbox: WorkerSandbox,
    unix_sockets: Option<UnixSockets>,
    /// MCP servers, by name, from the human's own Claude config; a sandboxed worker gets no others.
    #[serde(default)]
    mcp_servers: Vec<String>,
}

/// How a lead with `merge` off is kept from merging.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, clap::ValueEnum)]
#[cfg_attr(test, derive(serde::Serialize))]
#[serde(rename_all = "lowercase")]
pub enum MergeGuard {
    /// The lead's tool hook refuses its merges, but it holds the human's
    /// credentials, so the human is also told of every merge.
    #[default]
    Hook,
    /// The lead holds a deploy key and a token that can't merge, and can't
    /// read the human's credentials.
    Credentials,
}

/// What a lead may do on its own; off means the human does it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Switches {
    pub merge: bool,
    pub install: bool,
    pub rebase: bool,
    pub new_tasks: bool,
    pub design_escalation: bool,
    pub blocked_dialogs: bool,
    pub follow_ups_ready: bool,
}

impl MergeGuard {
    pub fn name(self) -> &'static str {
        match self {
            MergeGuard::Hook => "hook",
            MergeGuard::Credentials => "credentials",
        }
    }
}

impl Switches {
    /// One `<switch> on|off` line each, for the lead's `{switches}`.
    pub fn lines(&self) -> String {
        self.named()
            .map(|(name, on)| format!("{name} {}", on_off(on)))
            .join("\n")
    }

    pub fn named(&self) -> [(&'static str, bool); 7] {
        [
            ("merge", self.merge),
            ("install", self.install),
            ("rebase", self.rebase),
            ("new_tasks", self.new_tasks),
            ("design_escalation", self.design_escalation),
            ("blocked_dialogs", self.blocked_dialogs),
            ("follow_ups_ready", self.follow_ups_ready),
        ]
    }
}

/// `new_tasks`'s name before it was renamed, still read in its place.
pub const NEW_CARDS: &str = "new_cards";

/// Refuses `[<table>]` in TOML `text` setting both `new_tasks` and
/// [`NEW_CARDS`]; text that isn't TOML is left for its parse to refuse.
pub fn one_new_tasks(text: &str, table: &str) -> Result<()> {
    let Ok(doc) = toml::from_str::<toml::Table>(text) else {
        return Ok(());
    };
    let switches = doc.get(table).and_then(toml::Value::as_table);
    if switches.is_some_and(|t| t.contains_key("new_tasks") && t.contains_key(NEW_CARDS)) {
        bail!("{table}: set one of new_tasks and {NEW_CARDS}, its old name, not both");
    }
    Ok(())
}

/// Renames `table`'s [`NEW_CARDS`] to `new_tasks` where it stands, keeping
/// its comments and value; false when it has none, or also has `new_tasks`,
/// left for [`one_new_tasks`] to refuse.
pub fn rename_new_cards(table: &mut dyn TableLike) -> bool {
    if !table.contains_key(NEW_CARDS) || table.contains_key("new_tasks") {
        return false;
    }
    let entries: Vec<(Key, Item)> = table
        .iter()
        .filter_map(|(name, _)| table.get_key_value(name))
        .map(|(key, item)| match key.get() {
            NEW_CARDS => (
                Key::new("new_tasks")
                    .with_leaf_decor(key.leaf_decor().clone())
                    .with_dotted_decor(key.dotted_decor().clone()),
                item.clone(),
            ),
            _ => (key.clone(), item.clone()),
        })
        .collect();
    table.clear();
    for (key, item) in entries {
        table.entry_format(&key).or_insert(item);
    }
    true
}

fn on_off(on: bool) -> &'static str {
    if on { "on" } else { "off" }
}

/// The switches and round limits one layer sets: a herd file's `[lead]`,
/// or `config.toml`'s `[lead_defaults]`. A switch neither sets is off, and
/// the limits are [`DEFAULT_REVIEW_ROUNDS`] and [`DEFAULT_REGATE_ROUNDS`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SwitchValues {
    pub merge: Option<bool>,
    pub install: Option<bool>,
    pub rebase: Option<bool>,
    #[serde(alias = "new_cards")]
    pub new_tasks: Option<bool>,
    pub design_escalation: Option<bool>,
    pub blocked_dialogs: Option<bool>,
    pub follow_ups_ready: Option<bool>,
    pub review_rounds: Option<NonZeroU32>,
    pub regate_rounds: Option<u32>,
}

/// How many review rounds a lead runs on a PR before asking the human.
const DEFAULT_REVIEW_ROUNDS: u32 = 3;
/// How many times a land gates again when its base moved while its gate ran.
pub const DEFAULT_REGATE_ROUNDS: u32 = 2;

impl SwitchValues {
    pub const NAMES: [&str; 7] = [
        "merge",
        "install",
        "rebase",
        "new_tasks",
        "design_escalation",
        "blocked_dialogs",
        "follow_ups_ready",
    ];

    /// Whether this layer sets any switch; a round limit alone doesn't count.
    pub fn sets_a_switch(&self) -> bool {
        self.values().iter().any(Option::is_some)
    }

    /// The switches this layer leaves unset, in [`Self::NAMES`] order.
    pub fn unset(&self) -> Vec<&'static str> {
        Self::NAMES
            .into_iter()
            .zip(self.values())
            .filter_map(|(name, value)| value.is_none().then_some(name))
            .collect()
    }

    /// Sets the switch `name`, one of [`Self::NAMES`].
    pub fn set(&mut self, name: &str, on: bool) {
        let value = match name {
            "merge" => &mut self.merge,
            "install" => &mut self.install,
            "rebase" => &mut self.rebase,
            "new_tasks" => &mut self.new_tasks,
            "design_escalation" => &mut self.design_escalation,
            "blocked_dialogs" => &mut self.blocked_dialogs,
            "follow_ups_ready" => &mut self.follow_ups_ready,
            other => unreachable!("no lead switch {other:?}"),
        };
        *value = Some(on);
    }

    fn values(&self) -> [Option<bool>; 7] {
        [
            self.merge,
            self.install,
            self.rebase,
            self.new_tasks,
            self.design_escalation,
            self.blocked_dialogs,
            self.follow_ups_ready,
        ]
    }

    /// Each switch from `self`, else from `defaults`, else off.
    pub fn over(&self, defaults: &SwitchValues) -> Switches {
        let on = |own: Option<bool>, default: Option<bool>| own.or(default).unwrap_or(false);
        Switches {
            merge: on(self.merge, defaults.merge),
            install: on(self.install, defaults.install),
            rebase: on(self.rebase, defaults.rebase),
            new_tasks: on(self.new_tasks, defaults.new_tasks),
            design_escalation: on(self.design_escalation, defaults.design_escalation),
            blocked_dialogs: on(self.blocked_dialogs, defaults.blocked_dialogs),
            follow_ups_ready: on(self.follow_ups_ready, defaults.follow_ups_ready),
        }
    }

    /// The review-round limit from `self`, else from `defaults`, else
    /// built-in, with which of the three it came from.
    fn review_rounds_over(&self, defaults: &SwitchValues) -> (u32, &'static str) {
        match (self.review_rounds, defaults.review_rounds) {
            (Some(rounds), _) => (rounds.get(), "herd file"),
            (None, Some(rounds)) => (rounds.get(), "lead_defaults"),
            (None, None) => (DEFAULT_REVIEW_ROUNDS, "built-in"),
        }
    }

    /// Like [`Self::review_rounds_over`], for the regate limit.
    fn regate_rounds_over(&self, defaults: &SwitchValues) -> (u32, &'static str) {
        match (self.regate_rounds, defaults.regate_rounds) {
            (Some(rounds), _) => (rounds, "herd file"),
            (None, Some(rounds)) => (rounds, "lead_defaults"),
            (None, None) => (DEFAULT_REGATE_ROUNDS, "built-in"),
        }
    }
}

/// What `loopherd feed` spawns (D14).
#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(serde::Serialize))]
#[serde(deny_unknown_fields)]
struct QueueFile {
    template: Option<String>,
    /// Each task's first word names one of these; set this or `template`.
    templates: Option<Vec<String>>,
    /// A shell command printing one task per line.
    source: String,
    /// A shell command printing one unready task per line.
    backlog: Option<String>,
    max: i64,
    /// Claimable at or below this is `running low`; unset is twice `max`.
    low_at: Option<i64>,
    /// Waiting members at or above this saturate the lead; unset never does.
    max_waiting: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(serde::Serialize))]
#[serde(deny_unknown_fields)]
struct TemplateFile {
    params: Vec<String>,
    name: Option<String>,
    branch: Option<String>,
    /// A detached clone's slug pattern, instead of `branch`.
    worktree: Option<String>,
    prompt: Option<String>,
    prompt_file: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    /// A shell command that exits 0 once a member is finished, for `feed` to
    /// retire it. Placeholder values are substituted already shell-quoted.
    done: Option<String>,
    /// Like `done`, exiting 0 once a member's work is merged; a lead's
    /// watch wakes on it.
    merged: Option<String>,
    /// A shell command printing a task's card, whose `locks:` line names the
    /// Git LFS locks feed takes before the member starts (D299).
    locks: Option<String>,
    context_limit: Option<crate::context::Limit>,
    /// The human sits in its member's pane; only `add` starts one (D112).
    #[serde(default)]
    attended: bool,
    /// `false`: its members hold no `max` slot and aren't workers to the watch (D116).
    #[serde(default = "yes")]
    slot: bool,
    /// Its members' released lives fold into one `stats` run (D273).
    #[serde(default)]
    fold: bool,
}

fn yes() -> bool {
    true
}

/// loopherd's config dir, as [`crate::dirs::config`] finds it; `None` when
/// the variable it falls back on is unset.
pub fn config_dir_from_env() -> Option<PathBuf> {
    config_dir_in(crate::dirs::env)
}

fn config_dir_in(var: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    // As a component list, so the sandbox rules get one spelling of each path under it.
    Some(crate::dirs::config(var)?.components().collect())
}

/// Where herd files live, the home a leading `~` expands to, loopherd's
/// state dir, and the paused herds' files.
#[derive(Clone)]
pub struct Paths {
    /// Looks up the environment variables that move the human's credentials
    /// and Claude Code's temp dir; this process's own under [`Paths::of`]; tests supply their own.
    pub env: fn(&str) -> Option<std::ffi::OsString>,
    /// Every `credential.helper` the human's git config, read from `home`, sets, one per line;
    /// [`crate::credentials::git_credential_helpers`] under [`Paths::of`]; tests supply their own.
    pub credential_helpers: fn(&Path) -> String,
    /// The token this host's gh holds for a login, `None` when it holds none, erring when gh can't be asked;
    /// [`crate::github::token_for`] under [`Paths::of`]; tests supply their own.
    pub gh_token: fn(&str) -> Result<Option<String>>,
    /// loopherd's config dir, holding `config.toml` beside the definitions.
    pub config: PathBuf,
    /// The authority's herd definitions.
    pub definitions: std::sync::Arc<dyn crate::authority::Herds>,
    pub home: PathBuf,
    /// The `.claude.json` Claude Code keeps its folder trust in: in
    /// `claude_config_dir` when set, else in the home.
    pub claude_json: PathBuf,
    /// The absolute `CLAUDE_CONFIG_DIR` loopherd runs with, if set.
    pub claude_config_dir: Option<PathBuf>,
    /// The state dir from [`EmbeddedAuthority::local_paths`](crate::authority::EmbeddedAuthority::local_paths),
    /// for what is handed to another process or kept on this host: the
    /// sandbox rules, the broker's request dirs and restart claims.
    pub state: PathBuf,
    /// The herd definitions' folder from
    /// [`EmbeddedAuthority::local_paths`](crate::authority::EmbeddedAuthority::local_paths),
    /// which the sandbox rules let a lead read.
    pub definitions_dir: PathBuf,
    /// The pauses' dir under `state`, which doctor's fix hint prints.
    pub paused: PathBuf,
    /// Whether loopherd runs on native Windows, where Claude Code has no
    /// sandbox (D248, D276); tests set it to act as Windows does.
    pub native_windows: bool,
}

impl std::fmt::Debug for Paths {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.debug_struct("Paths")
            .field("config", &self.config)
            .field("home", &self.home)
            .field("state", &self.state)
            .field("paused", &self.paused)
            .finish_non_exhaustive()
    }
}

impl Paths {
    /// loopherd's config dir, holding `herds/` and `config.toml`.
    pub fn config_dir(&self) -> &Path {
        &self.config
    }

    /// The dir Claude Code keeps the human's user settings in:
    /// `claude_config_dir` when set, else `~/.claude`.
    pub fn claude_dir(&self) -> PathBuf {
        self.claude_config_dir
            .clone()
            .unwrap_or_else(|| self.home.join(".claude"))
    }

    /// Every dir whose user settings some member's Claude reads: the home's
    /// `~/.claude`, which a member started without `CLAUDE_CONFIG_DIR` reads,
    /// and `claude_config_dir` when it is set and is another dir.
    pub fn user_claude_dirs(&self) -> Vec<PathBuf> {
        let home = self.home.join(".claude");
        let config = self
            .claude_config_dir
            .clone()
            .filter(|dir| !crate::worktree::same_dir(dir, &home));
        std::iter::once(home).chain(config).collect()
    }

    /// The brief locks' dir, which a sandboxed lead can't read, so it
    /// can't take a lock there and wedge the process that waits on it.
    pub fn locks_dir(&self) -> PathBuf {
        crate::brief_lock::dir_in(&self.state)
    }

    /// [`Paths::of`] an authority built from the environment, for a caller
    /// that holds none.
    pub fn from_env() -> Result<Paths> {
        home_from_env()?;
        Paths::of(&crate::authority::EmbeddedAuthority::from_env()?)
    }

    /// `authority`'s herd definitions, config dir and local paths.
    pub fn of(authority: &crate::authority::EmbeddedAuthority) -> Result<Paths> {
        let home = home_from_env()?;
        let local = authority.local_paths();
        let state = local.state.to_path_buf();
        let config = local.config.context(crate::dirs::Unset::Config)?;
        let definitions_dir = local.definitions.context(crate::dirs::Unset::Config)?;
        let claude_config_dir = crate::credentials::claude_config_dir(&|n| std::env::var_os(n));
        Ok(Paths {
            env: |name| std::env::var_os(name),
            credential_helpers: crate::credentials::git_credential_helpers,
            gh_token: crate::github::token_for,
            config: config.to_path_buf(),
            definitions_dir: definitions_dir.to_path_buf(),
            definitions: authority.shared_herds(),
            claude_json: claude_config_dir
                .as_ref()
                .unwrap_or(&home)
                .join(".claude.json"),
            claude_config_dir,
            home,
            paused: crate::pause::dir_in(&state),
            state,
            native_windows: cfg!(windows),
        })
    }
}

fn home_from_env() -> Result<PathBuf> {
    crate::dirs::home(crate::dirs::env).context(crate::dirs::Unset::Home)
}

#[cfg(test)]
impl Paths {
    /// Herd files, the state, pauses and `.claude.json` under `root`; home is `/home/me`.
    pub fn under(root: &Path) -> Paths {
        Paths::configured(root, root)
    }

    /// Herd files in `config`'s `herds/`, read as the embedded authority reads
    /// them; the state, pauses and `.claude.json` under `state`; home is `/home/me`.
    pub fn configured(config: &Path, state: &Path) -> Paths {
        let definitions =
            crate::authority::EmbeddedAuthority::new(state, Some(config)).shared_herds();
        Paths {
            env: |_| None,
            credential_helpers: |_| String::new(),
            // Every login is logged in, so only a test that asks sees one missing.
            gh_token: |_| Ok(Some("token".into())),
            config: config.to_path_buf(),
            definitions_dir: definitions.folder().to_path_buf(),
            definitions,
            home: PathBuf::from("/home/me"),
            claude_json: state.join("claude.json"),
            claude_config_dir: None,
            state: state.to_path_buf(),
            paused: crate::pause::dir_in(state),
            native_windows: cfg!(windows),
        }
    }

    /// The herds dir the test store keeps definitions in.
    pub fn herds_dir(&self) -> PathBuf {
        self.definitions.folder().to_path_buf()
    }

    /// loopherd's state dir, holding the ledger.
    pub fn state_dir(&self) -> &Path {
        &self.state
    }

    /// The brief locks in the state dir, as the embedded authority keeps them.
    pub fn locks(&self) -> crate::brief_lock::FileLocks {
        crate::brief_lock::FileLocks::new(&self.state)
    }
}

pub struct AddRequest {
    pub herd: String,
    pub template: String,
    pub params: Vec<String>,
    /// Passed to claude after the herd's and the template's args.
    pub claude_args: Vec<String>,
    pub ready_timeout: Duration,
    /// The caller's herdr pane, recorded on an attended member to return to.
    pub return_pane: Option<String>,
    /// Whether an attended member's pane is focused once it is up and prompted.
    pub focus: bool,
    /// Asked only when the herd's `[worker] sandbox` is on.
    pub sandbox: Probe,
    /// Whose request this is; `None` is the host's own person.
    pub requester: Option<Asker>,
}

#[derive(Debug)]
pub struct Added {
    pub name: String,
    pub spawned: Spawned,
    /// Every warning, joined by `; `: the sandbox's, the member taking the
    /// herd past its queue's `max`, and its pane not taking focus.
    pub warning: Option<String>,
}

/// Spawns a member of `req.herd`.
///
/// Into a herd with a `[queue]`, fails while `feed` holds the feed lock
/// past [`Locks::feed`](crate::authority::Locks::feed)'s 1s wait, and adds past the
/// queue's `max` with a warning: `add` is the human's override. A member
/// that holds no slot skips both.
pub fn add(
    herdr: &dyn Herdr,
    ledger: &mut dyn Ledger,
    locks: &dyn crate::authority::Locks,
    mailboxes: &dyn crate::report::Mailboxes,
    paths: &Paths,
    req: &AddRequest,
    inherited_workspace: Option<&str>,
) -> Result<Added> {
    let spawn_req = resolve(paths, req)?;
    crate::spawn::ensure_name_here(ledger, &spawn_req.name).context("name")?;
    (ledger.refuse_mixed_runs(&spawn_req.name, Some(&req.herd))).context("name")?;
    let member_of = spawn_req.member_of.as_ref();
    let attended = member_of.is_some_and(|m| m.attended.is_some());
    let max = match member_of.is_some_and(|m| m.no_slot) {
        true => None,
        false => load(paths, &req.herd)
            .context("herd")?
            .queue
            .map(|q| q.max as usize),
    };
    let _feed = max.map(|_| locks.feed()).transpose()?;
    let held = match max {
        Some(_) => members(ledger, &req.herd)?,
        None => 0,
    };
    let (spawned, sandbox_warnings) = crate::worker_sandbox::spawn(
        herdr,
        ledger,
        mailboxes,
        paths,
        &spawn_req,
        inherited_workspace,
        &|| (req.sandbox)(&spawn_req.repo),
    )?;
    let past_max = max.filter(|&max| held >= max).map(|max| {
        format!(
            "{} now has {} members, past its queue max of {max}",
            req.herd,
            held + 1
        )
    });
    let mut warnings: Vec<String> = sandbox_warnings.into_iter().chain(past_max).collect();
    if attended
        && req.focus
        && !spawned.blocked
        && let Err(e) = herdr.focus(&spawned.pane_id)
    {
        warnings.push(format!("focus {}: {e:#}", spawned.pane_id));
    }
    Ok(Added {
        name: spawn_req.name,
        spawned,
        warning: (!warnings.is_empty()).then(|| warnings.join("; ")),
    })
}

/// How many unretired ledger entries of this host's belong to `herd`, not
/// counting its lead or members that hold no slot: `max` is each host's.
pub fn members(ledger: &dyn Ledger, herd: &str) -> Result<usize> {
    let entries = ledger.entries().context("ledger")?;
    let here = ledger.host();
    Ok(entries
        .values()
        .filter(|e| holds_slot(e) && e.herd.as_deref() == Some(herd))
        .filter(|e| e.hosted_elsewhere(here).is_none())
        .count())
}

/// Whether `herd` has a herd file in `herds` or any ledger record, retired
/// included. Fails with why `herds` can't tell, for a herd the ledger lacks.
pub fn known(herds: &dyn Herds, ledger: &dyn Ledger, herd: &str) -> Result<bool> {
    let defined = match is_name(herd) {
        true => herds.defines(herd),
        false => Ok(false),
    };
    if matches!(defined, Ok(true)) {
        return Ok(true);
    }
    let entries = ledger.entries().context("ledger")?;
    if entries.values().any(|e| e.herd.as_deref() == Some(herd)) {
        return Ok(true);
    }
    defined.with_context(|| format!("herd {herd}"))
}

/// Whether `record` counts against its herd's queue `max`: an open worker
/// to the watch's herd-level lines.
pub fn holds_slot(record: &AgentRecord) -> bool {
    !record.retired && !record.is_lead() && !record.slotless()
}

/// Whether any of `entries` is an open worker of `herd`.
pub fn has_open_worker(entries: &BTreeMap<String, AgentRecord>, herd: &str) -> bool {
    entries
        .values()
        .any(|e| e.herd.as_deref() == Some(herd) && holds_slot(e))
}

/// What `add` would do, one `key value` line each, then the prompt.
///
/// Makes only read-only herdr and git calls.
pub fn dry_run(
    herdr: &dyn Herdr,
    paths: &Paths,
    req: &AddRequest,
    inherited_workspace: Option<&str>,
) -> Result<String> {
    let spawn_req = resolve(paths, req)?;
    let (facts, prompt) = plan(herdr, &spawn_req, inherited_workspace)?;
    Ok([facts, vec!["prompt".into(), prompt]].concat().join("\n"))
}

/// What spawning `req` would do: `key value` lines, and the rendered prompt.
pub fn plan(
    herdr: &dyn Herdr,
    req: &SpawnRequest,
    inherited_workspace: Option<&str>,
) -> Result<(Vec<String>, String)> {
    let plan = preview(herdr, req, inherited_workspace)?;
    let worktree = plan.worktree.map(|p| crate::private_names::path(&p));
    let args: Vec<String> = req.claude_args.iter().map(|a| quote(a)).collect();
    let facts = vec![
        format!("name {}", req.name),
        format!("branch {}", req.branch().unwrap_or("none")),
        format!("worktree {}", worktree.as_deref().unwrap_or("none")),
        format!("workspace {}", plan.workspace_label),
        format!("args {}", args.join(" ")),
    ];
    Ok((facts, plan.prompt.unwrap_or_default()))
}

fn quote(arg: &str) -> String {
    if arg.is_empty() || arg.contains(char::is_whitespace) {
        format!("{arg:?}")
    } else {
        arg.to_string()
    }
}

/// A herd's `[queue]`, with what `feed` needs from the herd around it.
pub struct Queue {
    /// Each template the queue spawns from, with its param names in order.
    pub templates: BTreeMap<String, Vec<String>>,
    /// Whether each task's first word names its template, rather than the
    /// queue having one.
    pub routed: bool,
    /// The listed templates marked `attended`, which feed never spawns.
    pub attended: BTreeSet<String>,
    /// The listed templates with `slot = false`, which feed never spawns,
    /// since `max` can't bound them.
    pub slotless: BTreeSet<String>,
    pub source: String,
    pub backlog: Option<String>,
    pub max: usize,
    /// The claimable count at or below which the herd is running low.
    pub low_at: usize,
    /// Feed starts no member while this many wait on the lead, when set.
    pub max_waiting: Option<usize>,
    pub repo: PathBuf,
    /// Each template's done check, for those that have one.
    pub done: BTreeMap<String, MemberCheck>,
    /// Each template's merged check, for those that have one.
    pub merged: BTreeMap<String, MemberCheck>,
    /// Each template's card command, for those that have one.
    pub locks: BTreeMap<String, CardCommand>,
    pub after_merge: Vec<String>,
}

pub fn queue(paths: &Paths, herd: &str) -> Result<Queue> {
    let file = load(paths, herd).context("herd")?;
    queue_in(&file, paths, herd)?.with_context(|| format!("herd: {herd} has no [queue]"))
}

/// What a lead's watch checks in `herd`: its members' checks, and its
/// queue if it has one.
pub fn lead_checks(paths: &Paths, herd: &str) -> Result<(MemberChecks, Option<Queue>)> {
    let file = load(paths, herd).context("herd")?;
    Ok((
        checks_in(&file, paths, herd)?,
        queue_in(&file, paths, herd)?,
    ))
}

/// `herd`'s members' checks alone, which a second default herd on its
/// repo doesn't fail as it fails the queue.
pub fn member_checks(paths: &Paths, herd: &str) -> Result<MemberChecks> {
    checks_in(&load(paths, herd).context("herd")?, paths, herd)
}

fn checks_in(file: &HerdFile, paths: &Paths, herd: &str) -> Result<MemberChecks> {
    let local = crate::config::read(&config_file(paths)).unwrap_or_default();
    let account = gh_account::on_this_host(paths, &local, herd);
    let account = account.as_deref();
    Ok(MemberChecks {
        repo: local_repo(paths, &local, herd, &file.repo),
        done: checks_of(file, account, "done", |t| t.done.as_deref())?,
        merged: checks_of(file, account, "merged", |t| t.merged.as_deref())?,
        after_merge: file.queue.is_some() && !file.after_merge.is_empty(),
    })
}

/// Each template's `done` and `merged` checks, and the repo they run in.
pub struct MemberChecks {
    pub repo: PathBuf,
    pub done: BTreeMap<String, MemberCheck>,
    pub merged: BTreeMap<String, MemberCheck>,
    /// Whether feed runs an `after_merge` for the herd's members.
    pub after_merge: bool,
}

fn queue_in(file: &HerdFile, paths: &Paths, herd: &str) -> Result<Option<Queue>> {
    let Some(queue) = &file.queue else {
        return Ok(None);
    };
    one_default(paths, herd, file).with_context(|| shown(&*paths.definitions, herd))?;
    let local = crate::config::read(&config_file(paths)).unwrap_or_default();
    let mut templates = BTreeMap::new();
    let mut attended = BTreeSet::new();
    let mut slotless = BTreeSet::new();
    for name in queue.names() {
        let template = file
            .template
            .get(name)
            .with_context(|| format!("queue: {herd} has no template {name}"))?;
        templates.insert(name.clone(), template.params.clone());
        if template.attended {
            attended.insert(name.clone());
        } else if !template.slot {
            slotless.insert(name.clone());
        }
    }
    let account = gh_account::on_this_host(paths, &local, herd);
    let account = account.as_deref();
    Ok(Some(Queue {
        done: checks_of(file, account, "done", |t| t.done.as_deref())?,
        merged: checks_of(file, account, "merged", |t| t.merged.as_deref())?,
        locks: card_commands(file)?,
        after_merge: file.after_merge.clone(),
        templates,
        routed: queue.templates.is_some(),
        attended,
        slotless,
        source: queue.source.clone(),
        backlog: queue.backlog.clone(),
        max: host_max(&local, herd).unwrap_or(queue.max as usize),
        low_at: queue.low_at() as usize,
        max_waiting: queue.max_waiting.map(|w| w as usize),
        repo: local_repo(paths, &local, herd, &file.repo),
    }))
}

/// Each template's check named `field`, for those that have one.
fn checks_of(
    file: &HerdFile,
    account: Option<&str>,
    field: &'static str,
    command: fn(&TemplateFile) -> Option<&str>,
) -> Result<BTreeMap<String, MemberCheck>> {
    let mut checks = BTreeMap::new();
    for (name, template) in &file.template {
        if let Some(check) = MemberCheck::of(template, field, command(template), account)
            .with_context(|| format!("template {name}"))?
        {
            checks.insert(name.clone(), check);
        }
    }
    Ok(checks)
}

fn card_commands(file: &HerdFile) -> Result<BTreeMap<String, CardCommand>> {
    let mut commands = BTreeMap::new();
    for (name, template) in &file.template {
        let command = pattern(template.locks.as_deref(), &template.params, &CARD_KEYS)
            .context("locks")
            .with_context(|| format!("template {name}"))?;
        if let Some(command) = command {
            commands.insert(name.clone(), CardCommand { command });
        }
    }
    Ok(commands)
}

/// The placeholders a template's `locks` command may use beside its params.
const CARD_KEYS: [&str; 2] = ["herd", "name"];

/// A template's `locks` command, printing the card of a task not yet spawned.
pub struct CardCommand {
    command: Template,
}

impl CardCommand {
    /// The command for the task with `params`, in order, each value shell-quoted.
    pub fn render(
        &self,
        names: &[String],
        params: &[String],
        herd: &str,
        name: &str,
    ) -> Result<String> {
        let quoted: Vec<(&str, String)> = names
            .iter()
            .map(String::as_str)
            .zip(params.iter().map(|v| crate::shell::quote(v)))
            .chain([
                ("herd", crate::shell::quote(herd)),
                ("name", crate::shell::quote(name)),
            ])
            .collect();
        self.command
            .render(&quoted.iter().map(|(k, v)| (*k, v.as_str())).collect())
    }
}

/// A template's `done` or `merged` command, rendered per member like its prompt.
pub struct MemberCheck {
    /// The command as the herd file writes it, placeholders and all.
    text: String,
    command: Template,
    branch: Option<Template>,
    /// What `{gh_account}` fills with on this host, if anything does.
    account: Option<String>,
}

impl MemberCheck {
    /// `command` is `template`'s field named `field`.
    fn of(
        template: &TemplateFile,
        field: &'static str,
        command: Option<&str>,
        account: Option<&str>,
    ) -> Result<Option<MemberCheck>> {
        let Some(text) = command else {
            return Ok(None);
        };
        let Some(command) = pattern(command, &template.params, &CHECK_KEYS).context(field)? else {
            return Ok(None);
        };
        let branch = pattern(
            template.branch.as_deref(),
            &template.params,
            &["herd", "name"],
        )
        .context("branch")?;
        Ok(Some(MemberCheck {
            text: text.to_string(),
            command,
            branch,
            account: account.map(String::from),
        }))
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// The command for `member`, whose `params` are its recorded values, each
    /// value shell-quoted since params come from the source's output.
    pub fn render(
        &self,
        member: &AgentRecord,
        params: &BTreeMap<String, String>,
    ) -> Result<String> {
        let mut values: HashMap<&str, &str> = params
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let herd = member.herd.as_deref().unwrap_or_default();
        values.insert("herd", herd);
        values.insert("name", &member.name);
        if self.command.uses(GH_ACCOUNT) {
            let Some(account) = &self.account else {
                bail!(
                    "{{{GH_ACCOUNT}}}: herd {herd} records no gh account; {}",
                    gh_account::RECORD_ONE
                );
            };
            values.insert(GH_ACCOUNT, account);
        }
        let branch = match (&member.branch, &self.branch) {
            (Some(recorded), _) => recorded.clone(),
            (None, Some(pattern)) => pattern.render(&values)?,
            (None, None) => String::new(),
        };
        let worktree = member
            .worktree
            .as_ref()
            .unwrap_or(&member.repo)
            .display()
            .to_string();
        values.insert("branch", &branch);
        values.insert("worktree", &worktree);
        values.insert("pane", &member.pane_id);
        let quoted: HashMap<&str, String> = values
            .iter()
            .map(|(&k, v)| (k, crate::shell::quote(v)))
            .collect();
        self.command
            .render(&quoted.iter().map(|(&k, v)| (k, v.as_str())).collect())
    }
}

/// What an [`AddRequest`] would spawn, before anyone looked up who asked for it: enough to
/// check or count it. [`Planned::asked_by`] makes the request to spawn.
pub struct Planned(SpawnRequest);

impl std::ops::Deref for Planned {
    type Target = SpawnRequest;

    fn deref(&self) -> &SpawnRequest {
        &self.0
    }
}

impl Planned {
    pub fn asked_by(&self, asker: &Asker) -> SpawnRequest {
        let mut request = self.0.clone();
        if let Some(member) = &mut request.member_of {
            let requester = asker.get();
            let requested_by = (REQUESTED_BY.to_string(), requester.placeholder());
            member.values.push(requested_by);
            member.started_by = requester.started_by();
        }
        request
    }
}

/// The spawn request for `req`, from the named herd file and who asked.
pub fn resolve(paths: &Paths, req: &AddRequest) -> Result<SpawnRequest> {
    let planned = planned(paths, req)?;
    let asker = (req.requester.clone()).unwrap_or_else(|| Asker::host(paths.config_dir()));
    Ok(planned.asked_by(&asker))
}

/// A param's value that a name, branch or worktree can't hold.
#[derive(Debug)]
pub struct BadParam {
    template: String,
    key: String,
    pub value: String,
}

impl std::fmt::Display for BadParam {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "template {}: param {} is {:?}; a param in a name, branch or worktree \
             must match [A-Za-z0-9][A-Za-z0-9._-]* without \"..\"",
            self.template, self.key, self.value
        )
    }
}

impl std::error::Error for BadParam {}

/// What `req` would spawn, from the named herd file alone.
pub fn planned(paths: &Paths, req: &AddRequest) -> Result<Planned> {
    let herd = load(paths, &req.herd).context("herd")?;
    let template = herd.template.get(&req.template).with_context(|| {
        let known: Vec<&str> = herd.template.keys().map(String::as_str).collect();
        format!(
            "template: {} has no template {} (it has: {})",
            req.herd,
            req.template,
            known.join(", ")
        )
    })?;
    let checked = check_template(&req.template, template, paths)?;
    if req.params.len() != template.params.len() {
        bail!(
            "template {} takes {} param{} ({}), got {}\n{USAGE}",
            req.template,
            template.params.len(),
            if template.params.len() == 1 { "" } else { "s" },
            template.params.join(", "),
            req.params.len()
        );
    }
    let params: Vec<(String, String)> = template
        .params
        .iter()
        .cloned()
        .zip(req.params.iter().cloned())
        .collect();
    for (key, value) in &params {
        // The default name joins every param.
        let reaches_a_path = checked.name.is_none()
            || [&checked.name, &checked.branch, &checked.worktree]
                .into_iter()
                .flatten()
                .any(|pattern| pattern.uses(key));
        if reaches_a_path && !is_plain_word(value) {
            bail!(BadParam {
                template: req.template.clone(),
                key: key.clone(),
                value: value.clone(),
            });
        }
    }
    let mut values: HashMap<&str, &str> = params
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    values.insert("herd", &req.herd);
    let attended = template.attended.then(|| Attended {
        return_pane: req.return_pane.clone(),
    });
    let shepherd_pane = attended.as_ref().map(|a| {
        let pane = a.return_pane.clone().unwrap_or_default();
        (SHEPHERD_PANE.to_string(), pane)
    });
    // A broken config.toml leaves the herd's own repo and account, except on a
    // paired machine, which runs as joined and must not miss its own.
    let local = match crate::config::read(&config_file(paths)) {
        Ok(local) => local,
        Err(e) if crate::serve::paired_url(paths.config_dir()).is_some() => {
            bail!("{e:#}; this machine holds a pairing, so add needs it readable")
        }
        Err(_) => ConfigFile::default(),
    };
    let joined = local.joined();
    let repo = local_repo(paths, &local, &req.herd, &herd.repo);
    let host = || {
        crate::serve::host_label(Some(paths.config_dir())).unwrap_or_else(|| "this machine".into())
    };
    if joined && !repo.is_dir() {
        bail!(
            "{herd_name}'s repo {} isn't on {host}; clone it there or set [repos] {herd_name} in config.toml",
            repo.display(),
            herd_name = req.herd,
            host = host(),
        );
    }
    let host_account = local.gh_accounts.get(&req.herd).filter(|_| joined);
    let gh_account = gh_account(paths, &req.herd, &checked.prompt, host_account)
        .with_context(|| format!("template {} {}", req.template, checked.prompt.source))?;
    if let Some((_, account)) = &gh_account
        && joined
    {
        gh_account::token(paths, account, &host(), &req.herd)?;
    }
    if let Some(account) = gh_account::on_this_host(paths, &local, &req.herd)
        && let Some(other) = gh_account::other_login(&checked.prompt.text, &account)
    {
        bail!(
            "template {}'s prompt names {other}; write {{gh_account}} so it pushes as {account} on {}",
            req.template,
            host(),
        );
    }
    let shepherd = (
        SHEPHERD.to_string(),
        crate::context::shepherd_named(herd.shepherd.as_deref()),
    );

    let name = match &checked.name {
        Some(pattern) => pattern.render(&values)?,
        None => [req.template.as_str()]
            .into_iter()
            .chain(req.params.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join("-"),
    };
    values.insert("name", &name);
    let checkout = match (&checked.branch, &checked.worktree) {
        (Some(pattern), _) => Some(Checkout::Branch(pattern.render(&values)?)),
        (None, Some(pattern)) => Some(Checkout::Detached(pattern.render(&values)?)),
        (None, None) => None,
    };

    Ok(Planned(SpawnRequest {
        repo,
        name,
        worktree: checkout,
        workspace: herd.workspace.clone(),
        prompt: Some(Prompt {
            source: format!("template {} {}", req.template, checked.prompt.source),
            text: checked.prompt.text,
        }),
        ready_timeout: req.ready_timeout,
        shell_timeout: SHELL_TIMEOUT,
        claude_args: [&herd.args[..], &template.args, &req.claude_args].concat(),
        shepherd: None,
        member_of: Some(MemberOf {
            herd: req.herd.clone(),
            template: Some(req.template.clone()),
            params,
            values: (shepherd_pane.into_iter().chain(gh_account))
                .chain([shepherd])
                .collect(),
            role: None,
            no_slot: !template.slot || attended.is_some(),
            fold: template.fold,
            attended,
            started_by: None,
        }),
    }))
}

const USAGE: &str = "usage: loopherd add <herd> <template> <param>…";

/// Safe as a path component and a ref component: no `/`, no `..`, and no
/// leading `.` or `-` that git or a shell could read as something else.
fn is_plain_word(value: &str) -> bool {
    value.starts_with(|c: char| c.is_ascii_alphanumeric())
        && !value.contains("..")
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// A template's patterns and prompt, checked as far as they can be without param values.
struct CheckedTemplate {
    name: Option<Template>,
    branch: Option<Template>,
    worktree: Option<Template>,
    prompt: Prompt,
}

/// Every check `add` makes on a template before it knows the params' values,
/// shared with `herds`. Errors name the template and the offending field or file.
fn check_template(
    template_name: &str,
    template: &TemplateFile,
    paths: &Paths,
) -> Result<CheckedTemplate> {
    check_fields(template, paths).with_context(|| format!("template {template_name}"))
}

fn check_fields(template: &TemplateFile, paths: &Paths) -> Result<CheckedTemplate> {
    let name = pattern(template.name.as_deref(), &template.params, &["herd"]).context("name")?;
    let branch = pattern(
        template.branch.as_deref(),
        &template.params,
        &["herd", "name"],
    )
    .context("branch")?;
    let worktree = pattern(
        template.worktree.as_deref(),
        &template.params,
        &["herd", "name"],
    )
    .context("worktree")?;

    let prompt = read_prompt(&template.prompt, &template.prompt_file, paths)?;
    if prompt.text.trim().is_empty() {
        bail!("{} is empty", prompt.source);
    }
    pattern(Some(&prompt.text), &template.params, &prompt_keys(template))
        .context(prompt.source.clone())?;
    pattern(template.done.as_deref(), &template.params, &CHECK_KEYS).context("done")?;
    pattern(template.merged.as_deref(), &template.params, &CHECK_KEYS).context("merged")?;
    pattern(template.locks.as_deref(), &template.params, &CARD_KEYS).context("locks")?;
    Ok(CheckedTemplate {
        name,
        branch,
        worktree,
        prompt,
    })
}

/// A herd's `[lead]`, with what `loopherd lead` needs from the herd around it.
#[derive(Debug)]
pub struct LeadConfig {
    pub repo: PathBuf,
    pub workspace: Option<String>,
    pub prompt: Prompt,
    /// `[lead].args`, else the herd's `args`.
    pub args: Vec<String>,
    pub switches: Switches,
    pub review_rounds: u32,
    /// `{gh_account}` and the herd's recorded account, when the prompt uses it.
    pub gh_account: Option<(String, String)>,
    /// `shepherd`, or `shepherd-<name>` for a herd file naming one.
    pub shepherd: String,
}

/// Placeholders a lead's prompt may use.
pub const LEAD_KEYS: [&str; 7] = [
    "name",
    "herd",
    "worktree",
    "switches",
    "review_rounds",
    GH_ACCOUNT,
    SHEPHERD,
];

pub fn lead_config(paths: &Paths, herd: &str) -> Result<LeadConfig> {
    let file = load(paths, herd).context("herd")?;
    let lead = file
        .lead
        .with_context(|| format!("herd: {herd} has no [lead]"))?;
    let prompt = read_prompt(&lead.prompt, &lead.prompt_file, paths).context("lead")?;
    check_lead_prompt(&prompt).context("lead")?;
    let local = crate::config::read(&config_file(paths)).unwrap_or_default();
    let host_account = local.gh_accounts.get(herd).filter(|_| local.joined());
    let gh_account = gh_account(paths, herd, &prompt, host_account).context("lead")?;
    let defaults = lead_defaults(paths)?;
    Ok(LeadConfig {
        repo: local_repo(paths, &local, herd, &file.repo),
        workspace: file.workspace,
        prompt,
        switches: lead.switches().over(&defaults),
        review_rounds: lead.switches().review_rounds_over(&defaults).0,
        args: lead.args.unwrap_or(file.args),
        gh_account,
        shepherd: crate::context::shepherd_named(file.shepherd.as_deref()),
    })
}

/// The context limit past which `member`'s Stop hook asks for a handoff:
/// its template's or `[lead]`'s `context_limit`, else `config.toml`'s, capped
/// by the window of `model`, the session's.
pub fn context_limit(
    paths: &Paths,
    member: &AgentRecord,
    model: Option<&str>,
) -> Result<crate::context::SessionLimit> {
    let own = match (&member.herd, &member.template) {
        (Some(herd), _) if member.is_lead() => load(paths, herd)?
            .lead
            .and_then(|lead| lead.context_limit)
            .map(|limit| (limit, format!("{herd} lead"))),
        (Some(herd), Some(template)) => load(paths, herd)?
            .template
            .get(template)
            .and_then(|t| t.context_limit)
            .map(|limit| (limit, format!("{herd} template.{template}"))),
        _ => None,
    };
    let limit = own.as_ref().map(|(limit, _)| *limit);
    let mut session = crate::context::effective_limit(limit, &config_file(paths), model)?;
    if let (Some(grown), Some((_, table))) = (&mut session.grown, own) {
        grown.own_set = Some(format!("loopherd herd set {table}.context_limit"));
    }
    Ok(session)
}

pub fn config_file(paths: &Paths) -> PathBuf {
    paths.config_dir().join("config.toml")
}

/// Whether `herd`'s file defines `template`.
/// Whether a herd's template is attended; `None` when the herd has no such template.
pub fn template_attended(paths: &Paths, herd: &str, template: &str) -> Result<Option<bool>> {
    Ok(load(paths, herd)?
        .template
        .get(template)
        .map(|t| t.attended))
}

/// A herd's repo on this machine (`[repos]`, else its file's), even while a
/// value in its file is invalid (an unfilled queue source); a file that doesn't
/// parse is still an error.
pub fn repo(paths: &Paths, herd: &str) -> Result<PathBuf> {
    let file = load_unchecked(paths, herd)?;
    let local = crate::config::read(&config_file(paths)).unwrap_or_default();
    Ok(local_repo(paths, &local, herd, &file.repo))
}

/// Each repo `config.toml` gives a herd on this machine, with the folder of
/// its worktrees.
pub fn local_repos(paths: &Paths) -> Vec<PathBuf> {
    let local = crate::config::read(&config_file(paths)).unwrap_or_default();
    let repos = local.repos.values();
    repos.flat_map(|repo| with_worktrees(repo, paths)).collect()
}

/// The repo each herd `place` says is shared names in its herd file, which
/// goes up whole, with the folder of its worktrees.
pub fn published_repos(paths: &Paths, place: &crate::joined::Place) -> Vec<PathBuf> {
    let shared = (place.own_herds().into_iter()).filter(|herd| place.shares(herd));
    shared
        .filter_map(|herd| load_unchecked(paths, &herd).ok())
        .flat_map(|file| with_worktrees(&file.repo, paths))
        .collect()
}

/// `repo` with a leading `~` expanded, and the folder of its worktrees.
fn with_worktrees(repo: &str, paths: &Paths) -> Vec<PathBuf> {
    let repo = expand_home(repo, &paths.home);
    let beside = crate::worktree::worktree_path(&repo, "x");
    let worktrees = beside.parent().map(Path::to_path_buf);
    worktrees.into_iter().chain([repo]).collect()
}

/// `herd`'s repo on this machine: `[repos] <herd>` in `config.toml`, else
/// `repo`, the herd file's; a leading `~` expands to this machine's home.
fn local_repo(paths: &Paths, local: &ConfigFile, herd: &str, repo: &str) -> PathBuf {
    let repo = local.repos.get(herd).map_or(repo, String::as_str);
    expand_home(repo, &paths.home)
}

/// `[max] <herd>` in this machine's `config.toml`, which overrides the herd's `max` here.
fn host_max(local: &ConfigFile, herd: &str) -> Option<usize> {
    local.max.get(herd).map(|&max| max as usize)
}

/// A herd's file parsed without checking its values.
fn load_unchecked(paths: &Paths, herd: &str) -> Result<HerdFile> {
    let herds = &*paths.definitions;
    let text = herds.read(herd)?;
    one_new_tasks(&text, "lead")
        .and_then(|()| Ok(toml::from_str(&text)?))
        .with_context(|| shown(herds, herd))
}

/// A herd's lead's switches and sandbox mode, without reading its prompt.
pub fn lead_sandbox(paths: &Paths, herd: &str) -> Result<(Switches, SandboxMode)> {
    let file = load(paths, herd).context("herd")?;
    let lead = file
        .lead
        .with_context(|| format!("herd: {herd} has no [lead]"))?;
    Ok((lead.switches().over(&lead_defaults(paths)?), lead.sandbox))
}

/// The args a herd's lead starts with before the command line's: `[lead].args`,
/// else the herd's `args`, which `true` marks as also its workers'.
pub fn lead_args(paths: &Paths, herd: &str) -> Result<(Vec<String>, bool)> {
    let file = load(paths, herd).context("herd")?;
    let lead = file
        .lead
        .with_context(|| format!("herd: {herd} has no [lead]"))?;
    Ok(match lead.args {
        Some(args) => (args, false),
        None => (file.args, true),
    })
}

/// The MCP servers a herd's `[lead]` names, which its lead alone gets.
pub fn lead_mcp_servers(paths: &Paths, herd: &str) -> Result<Vec<String>> {
    let file = load(paths, herd).context("herd")?;
    let lead = file
        .lead
        .with_context(|| format!("herd: {herd} has no [lead]"))?;
    Ok(lead.mcp_servers)
}

/// The Unix sockets a herd's `[lead]` opens to its lead; `None` is none.
pub fn lead_unix_sockets(paths: &Paths, herd: &str) -> Result<Option<UnixSockets>> {
    let file = load(paths, herd).context("herd")?;
    let lead = file
        .lead
        .with_context(|| format!("herd: {herd} has no [lead]"))?;
    Ok(lead.unix_sockets)
}

/// Whether a herd's `[lead]` opens macOS's certificate service to its lead.
pub fn lead_weaker_network_isolation(paths: &Paths, herd: &str) -> Result<bool> {
    let file = load(paths, herd).context("herd")?;
    let lead = file
        .lead
        .with_context(|| format!("herd: {herd} has no [lead]"))?;
    Ok(lead.weaker_network_isolation)
}

/// The commands a herd's `[lead]` gates a merge with; empty when it sets none.
pub fn lead_gate(paths: &Paths, herd: &str) -> Result<Vec<String>> {
    let file = load(paths, herd).context("herd")?;
    let lead = file
        .lead
        .with_context(|| format!("herd: {herd} has no [lead]"))?;
    Ok(lead.gate)
}

/// A herd's `[worker]`: sandbox, Unix sockets and MCP servers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Worker {
    pub sandbox: WorkerSandbox,
    pub unix_sockets: Option<UnixSockets>,
    pub mcp_servers: Vec<String>,
}

/// A herd's `[worker]`; off with no Unix sockets when the herd has none.
pub fn worker(paths: &Paths, herd: &str) -> Result<Worker> {
    let file = load(paths, herd).context("herd")?;
    let worker = file.worker.unwrap_or_default();
    Ok(Worker {
        sandbox: worker.sandbox,
        unix_sockets: worker.unix_sockets,
        mcp_servers: worker.mcp_servers,
    })
}

/// The args a herd member from `template` starts with before the command
/// line's: the herd's `args`, then the template's.
pub fn member_args(
    paths: &Paths,
    herd: &str,
    template: &str,
) -> Result<(Vec<String>, Vec<String>)> {
    let mut file = load(paths, herd).context("herd")?;
    let template = file
        .template
        .remove(template)
        .with_context(|| format!("herd: {herd} has no template {template}"))?;
    Ok((file.args, template.args))
}

/// The herd's `args` and each template's, each named by where it's set.
pub fn args_by_source(paths: &Paths, herd: &str) -> Result<Vec<(Vec<String>, String)>> {
    let file = load(paths, herd).context("herd")?;
    let templates =
        (file.template.into_iter()).map(|(name, t)| (t.args, format!("template {name}'s args")));
    Ok(std::iter::once((file.args, format!("herd {herd}'s args")))
        .chain(templates)
        .collect())
}

/// A herd's lead's switches, without reading its prompt.
pub fn lead_switches(paths: &Paths, herd: &str) -> Result<Switches> {
    Ok(lead_sandbox(paths, herd)?.0)
}

/// How many times a herd's lands gate again on a base that moved under their gate.
pub fn lead_regate_rounds(paths: &Paths, herd: &str) -> Result<u32> {
    let file = load(paths, herd).context("herd")?;
    let lead = file
        .lead
        .with_context(|| format!("herd: {herd} has no [lead]"))?;
    if let Some(rounds) = lead.regate_rounds {
        return Ok(rounds);
    }
    Ok(lead.switches().regate_rounds_over(&lead_defaults(paths)?).0)
}

/// How `herd`'s lead is kept from merging: `None` without a `[lead]`, or
/// with `merge` on, which ignores `merge_guard`.
pub fn merge_guard(paths: &Paths, herd: &str) -> Result<Option<MergeGuard>> {
    let file = load(paths, herd).context("herd")?;
    let Some(lead) = file.lead else {
        return Ok(None);
    };
    let merge = lead.switches().over(&lead_defaults(paths)?).merge;
    Ok((!merge).then_some(lead.merge_guard))
}

/// Whether `herd`'s lead has `merge` off and guards it by credentials, so its
/// workers are confined from the human's. A broken `config.toml`, which
/// `herds` and doctor report, counts as merge off, keeping the confinement.
pub fn guards_by_credentials(paths: &Paths, herd: &str) -> Result<bool> {
    let file = load(paths, herd).context("herd")?;
    Ok(file
        .lead
        .is_some_and(|lead| lead.guards_by_credentials(&lead_defaults_or_off(paths))))
}

/// Whether `herd`'s own `[lead]` sets `merge_guard = "credentials"`, whatever
/// any machine's `[lead_defaults]` says of `merge`.
fn sets_credentials_guard(paths: &Paths, herd: &str) -> Result<bool> {
    let file = load(paths, herd).context("herd")?;
    Ok(file
        .lead
        .is_some_and(|lead| lead.merge_guard == MergeGuard::Credentials))
}

/// Refuses a lead of `herd` on `host`, a joined machine, when the herd's
/// token stays on its own host.
pub fn refuse_joined_credentials_guard(paths: &Paths, herd: &str, host: &str) -> Result<()> {
    if !sets_credentials_guard(paths, herd)? {
        return Ok(());
    }
    let herd_host = crate::joined::herd_host(paths.config_dir());
    bail!(
        "a lead on {host} can't merge for a credentials-guarded herd (D114); \
         its token stays on {}",
        herd_host.as_deref().unwrap_or("the herd's host")
    );
}

/// Whether `herd` keeps merge commits: init declines the squash upgrade for a
/// repo that takes only those, or whose human picked them.
pub fn declines_squash_merges(paths: &Paths, herd: &str) -> bool {
    load(paths, herd).is_ok_and(|file| file.declined.iter().any(|id| id == SQUASH_MERGE))
}

/// The repo whose merges the human hears of while `herd`'s lead runs: one
/// whose `[lead]` has `merge` off and guards it by hook; else `None`.
pub fn merge_alerts(paths: &Paths, herd: &str) -> Result<Option<PathBuf>> {
    Ok(match merge_guard(paths, herd)? {
        Some(MergeGuard::Hook) => Some(repo(paths, herd)?),
        Some(MergeGuard::Credentials) | None => None,
    })
}

/// What a herd's box in `loopherd view` shows from its herd file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outline {
    /// The `[queue]`'s `max`, when the herd has a queue.
    pub max: Option<usize>,
    /// The lead's switches, when the herd has a `[lead]`.
    pub switches: Option<Switches>,
    /// Why `config.toml`'s `[lead_defaults]` couldn't be read; every switch
    /// is then off, as `herds` shows and the lead's hook enforces.
    pub defaults_problem: Option<String>,
}

pub fn outline(paths: &Paths, herd: &str) -> Result<Outline> {
    let file = load(paths, herd)?;
    let (switches, defaults_problem) = match &file.lead {
        None => (None, None),
        Some(lead) => match lead_defaults(paths) {
            Ok(defaults) => (Some(lead.switches().over(&defaults)), None),
            Err(e) => (Some(Switches::default()), Some(format!("{e:#}"))),
        },
    };
    Ok(Outline {
        max: file.queue.map(|q| q.max as usize),
        switches,
        defaults_problem,
    })
}

fn lead_defaults(paths: &Paths) -> Result<SwitchValues> {
    let file = crate::config::read(&config_file(paths))?;
    Ok(file.lead_defaults.unwrap_or_default())
}

/// A broken `config.toml`, which `herds` and doctor report, counts as every
/// switch off, keeping a credentials lead confined.
fn lead_defaults_or_off(paths: &Paths) -> SwitchValues {
    lead_defaults(paths).unwrap_or_default()
}

/// Refuses `defaults` as `config.toml`'s new `[lead_defaults]` when a herd
/// that passes `herds`' checks now would fail them under `defaults`.
pub fn refuse_breaking_lead_defaults(paths: &Paths, defaults: &SwitchValues) -> Result<()> {
    match breaking_lead_defaults(paths, defaults)? {
        Some(refusal) => bail!(refusal),
        None => Ok(()),
    }
}

/// The refusal [`refuse_breaking_lead_defaults`] gives `defaults`, if it does.
pub fn breaking_lead_defaults(paths: &Paths, defaults: &SwitchValues) -> Result<Option<String>> {
    let herds = &*paths.definitions;
    let mut broken = vec![];
    for herd in herds.names()? {
        if checked(&herd, paths).is_ok()
            && check(&herd, &herds.read(&herd)?, paths, defaults).is_err()
        {
            broken.push(herd);
        }
    }
    if broken.is_empty() {
        return Ok(None);
    }
    let fixes: Vec<_> = (broken.iter())
        .map(|herd| format!("loopherd herd set {herd} lead.merge true"))
        .collect();
    Ok(Some(format!(
        "refused, {} is unchanged: the new lead defaults would make {} {} invalid; run {} first",
        config_file(paths).display(),
        if broken.len() == 1 { "herd" } else { "herds" },
        broken.join(", "),
        fixes.join(" and ")
    )))
}

impl LeadFile {
    fn guards_by_credentials(&self, defaults: &SwitchValues) -> bool {
        !self.switches().over(defaults).merge && self.merge_guard == MergeGuard::Credentials
    }

    fn switches(&self) -> SwitchValues {
        SwitchValues {
            merge: self.merge,
            install: self.install,
            rebase: self.rebase,
            new_tasks: self.new_tasks,
            design_escalation: self.design_escalation,
            blocked_dialogs: self.blocked_dialogs,
            follow_ups_ready: self.follow_ups_ready,
            review_rounds: self.review_rounds,
            regate_rounds: self.regate_rounds,
        }
    }
}

fn check_lead_prompt(prompt: &Prompt) -> Result<()> {
    if prompt.text.trim().is_empty() {
        bail!("{} is empty", prompt.source);
    }
    pattern(Some(&prompt.text), &[], &LEAD_KEYS).context(prompt.source.clone())?;
    Ok(())
}

/// `prompt`, else `prompt_file` read relative to the herds directory.
fn read_prompt(
    prompt: &Option<String>,
    prompt_file: &Option<String>,
    paths: &Paths,
) -> Result<Prompt> {
    Ok(match (prompt, prompt_file) {
        (Some(text), _) => Prompt {
            source: "prompt".into(),
            text: text.clone(),
        },
        (None, Some(file)) => {
            let file = expand_home(file, &paths.home);
            let path = paths.definitions.prompt_location(&file);
            Prompt {
                source: format!("prompt_file {}", path.display()),
                text: paths
                    .definitions
                    .read_prompt(&file)
                    .with_context(|| format!("prompt_file: read {}", path.display()))?,
            }
        }
        (None, None) => unreachable!("load rejects a prompt-less template or lead"),
    })
}

/// The warning for an enabled `[notify]` table in `config` that sends nothing,
/// shared by `herds` and `doctor`.
pub fn sends_nothing_warning(config: &Path) -> String {
    format!(
        "{}: [notify] is enabled with herdr = false, no command and no pane_label, \
         so nothing is sent",
        config.display()
    )
}

/// Whether `config` reads as TOML; a missing or unreadable file doesn't.
pub fn parses_as_toml(config: &Path) -> bool {
    std::fs::read_to_string(config).is_ok_and(|text| text.parse::<toml::Table>().is_ok())
}

pub fn expand_home(path: &str, home: &Path) -> PathBuf {
    match path.strip_prefix('~') {
        Some("") => home.to_path_buf(),
        Some(rest) if rest.starts_with('/') => home.join(&rest[1..]),
        // Init on Windows once wrote repo lines with git-breaking \\?\ prefixes.
        _ => crate::worktree::plain_path(Path::new(path)),
    }
}

/// Each herd whose definition names a `keeper` (D278 item 3), with the person it names; fails,
/// naming the herd, on a definition that isn't TOML, so no keeper goes unseen.
pub fn keepers(herds: &dyn crate::authority::Herds) -> Result<Vec<(String, String)>> {
    let mut keepers = Vec::new();
    for herd in herds.names()? {
        let table: toml::Table = toml::from_str(&herds.read(&herd)?)
            .with_context(|| format!("read {}'s keeper", shown(herds, &herd)))?;
        if let Some(keeper) = table.get("keeper").and_then(toml::Value::as_str) {
            keepers.push((herd, keeper.to_string()));
        }
    }
    Ok(keepers)
}

/// Where a live shepherd of a name runs, if one does.
pub type Holder<'a> = &'a dyn Fn(&str) -> Result<Option<String>>;

/// What `herds` prints: its warnings about no one herd, then each herd's lines.
pub struct Listing {
    pub notes: Vec<String>,
    pub herds: Vec<(String, Vec<String>)>,
    pub code: i32,
}

impl Listing {
    pub fn lines(self) -> Vec<String> {
        let herds = self.herds.into_iter().flat_map(|(_, lines)| lines);
        self.notes.into_iter().chain(herds).collect()
    }
}

/// [`listing`] of herds with no tag, as text.
#[cfg(test)]
pub fn herds(
    paths: &Paths,
    paused: &dyn crate::authority::Paused,
    settings: &Path,
    holder: Holder,
) -> Result<(String, i32)> {
    let mut listing = listing(paths, paused, settings, holder, &|_| None)?;
    if listing.herds.is_empty() {
        listing.notes.push(no_herds(paths));
    }
    let code = listing.code;
    Ok((listing.lines().join("\n"), code))
}

/// Every herd file in `paths.definitions`, sorted by herd name, tagged with
/// what `kind` tells, with its shepherd, whether `holder` finds it live, and a usage line per template.
/// Exits 1 if `config.toml` or any herd file is invalid; warns, without
/// changing the exit, when panes are labelled but Claude's `settings` lack the
/// prompt hook that clears a label.
pub fn listing(
    paths: &Paths,
    paused: &dyn crate::authority::Paused,
    settings: &Path,
    holder: Holder,
    kind: &dyn Fn(&str) -> Option<Tag>,
) -> Result<Listing> {
    let mut held = BTreeMap::new();
    let mut shepherd_line = |name: String| {
        let live = held
            .entry(name.clone())
            .or_insert_with(|| match holder(&name) {
                Ok(Some(place)) => format!("live in {place}"),
                Ok(None) => "not live".into(),
                Err(e) => {
                    let why = format!("{e:#}");
                    format!(
                        "liveness unknown: {}",
                        why.lines().next().unwrap_or_default()
                    )
                }
            });
        format!("  shepherd {name}, {live}")
    };
    let mut notes = Vec::new();
    let mut code = 0;
    let defaults = match crate::config::read(&config_file(paths)) {
        Ok(file) => Some(file.lead_defaults.unwrap_or_default()),
        Err(e) => {
            notes.push(format!("invalid {}", format!("{e:#}").trim_end()));
            code = 1;
            None
        }
    };
    let config = config_file(paths);
    let mut hook_warning_at = None;
    if parses_as_toml(&config) {
        match crate::notify::load(&config) {
            Err(e) => {
                notes.push(format!("invalid {}", format!("{e:#}").trim_end()));
                code = 1;
            }
            Ok(Some(notify)) if notify.sends_nothing() => {
                notes.push(format!("warning: {}", sends_nothing_warning(&config)))
            }
            Ok(Some(notify)) if notify.labels_panes() => hook_warning_at = Some(notes.len()),
            Ok(_) => {}
        }
    }
    let roster = crate::keeper::Roster::joined(paths.config_dir());
    if let Err(e) = &roster {
        notes.push(format!(
            "warning: keepers can't be checked: {}",
            format!("{e:#}").trim_end()
        ));
    }
    let names = paths.definitions.names()?;
    let mut valid = Vec::new();
    let mut herds = vec![];
    for herd in names {
        let mut lines = vec![];
        match checked(&herd, paths) {
            Ok(parsed) => {
                let reading = paused.read(&herd);
                let paused = match reading.pause() {
                    Some(pause) => format!("paused {}", pause.when()),
                    None => "paused no".into(),
                };
                let kind = kind(&herd);
                let mut described = describe(&herd, &parsed, &paused, defaults.as_ref());
                tag_header(&herd, kind.as_ref(), &mut described);
                let usages = described.split_off(1);
                lines.extend(described);
                lines.push(shepherd_line(crate::context::shepherd_named(
                    parsed.shepherd.as_deref(),
                )));
                lines.extend(usages);
                lines.extend(gh_account_line(paths, &herd));
                lines.extend(host_max_line(paths, &herd));
                let local = crate::config::read(&config_file(paths)).unwrap_or_default();
                lines.extend(
                    gh_account::faults(paths, &local, &herd)
                        .into_iter()
                        .map(|fault| format!("  warning: {}; {}", fault.what, fault.fix)),
                );
                let installs = parsed.lead.as_ref().is_some_and(|lead| {
                    lead.switches()
                        .over(defaults.as_ref().unwrap_or(&SwitchValues::default()))
                        .install
                });
                if paths.native_windows && installs {
                    let (why, fix) =
                        crate::sandbox::windows_install_refusal(&format!("lead-{herd}"), &herd);
                    lines.push(format!("  warning: {why}; run {fix}"));
                }
                let credentials = parsed
                    .lead
                    .as_ref()
                    .is_some_and(|lead| lead.guards_by_credentials(&lead_defaults_or_off(paths)));
                if paths.native_windows && credentials {
                    let (why, fix) =
                        crate::sandbox::windows_credentials_refusal(&format!("lead-{herd}"), &herd);
                    lines.push(format!("  warning: {why}; run {fix}"));
                }
                lines.extend(reading.warning(&herd).map(|w| format!("  {w}")));
                if let Ok(roster) = &roster {
                    let keeper = roster.keeper(parsed.keeper.as_deref());
                    lines.extend(match (&kind, &parsed.keeper) {
                        (Some(tag), Some(named)) if tag.kind == Kind::Private => {
                            private_keeper_line(&keeper, named)
                        }
                        _ => keeper_line(&keeper),
                    });
                }
                valid.push(herd.clone());
            }
            Err(invalid) => {
                lines.push(invalid);
                lines.extend(
                    lenient_shepherd(paths, &herd).map(|(_, key)| {
                        shepherd_line(crate::context::shepherd_named(key.as_deref()))
                    }),
                );
                code = 1;
            }
        }
        herds.push((herd, lines));
    }
    if let Some(at) = hook_warning_at
        && let Some(warning) = prompt_hook_warning(&config, settings, &valid)
    {
        notes.insert(at, warning);
    }
    Ok(Listing { notes, herds, code })
}

/// What `herds` prints where there is no herd at all.
pub fn no_herds(paths: &Paths) -> String {
    format!(
        "no herds: add a herd file at {}/<herd>.toml",
        paths.definitions.folder().display()
    )
}

/// Puts `tag` after the name in `herd`'s header, the first of `lines`; an
/// invalid herd file has no header.
pub fn tag_header(herd: &str, tag: Option<&Tag>, lines: &mut [String]) {
    let (Some(tag), Some(header)) = (tag, lines.first_mut()) else {
        return;
    };
    let rest = header.strip_prefix(herd).filter(|r| r.starts_with("  "));
    if let Some(rest) = rest {
        *header = format!("{herd}  {}{rest}", tag.text());
    }
}

/// A herd and the shepherd over it (D336).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shepherded {
    pub herd: String,
    /// `shepherd`, or `shepherd-<name>` for a herd file naming one.
    pub shepherd: String,
    pub repo: PathBuf,
    /// The line `herds` prints for a file that fails its checks, whose
    /// `shepherd` and `repo` were still read.
    pub problem: Option<String>,
}

/// Each herd here and each one this machine follows with its shepherd, sorted by herd, a file failing `herds`'
/// checks included while its `repo` and `shepherd` can still be read; and
/// the line `herds` prints for each file whose shepherd can't be.
pub fn shepherds(paths: &Paths) -> Result<(Vec<Shepherded>, Vec<String>)> {
    let kinds = crate::sharing::Kinds::read(paths.config_dir(), &paths.state);
    let mut herds: Vec<Shepherded> =
        kinds.map_or_else(Vec::new, |kinds| kinds.followed_herds(paths));
    let followed: BTreeSet<String> = herds.iter().map(|h| h.herd.clone()).collect();
    let mut unknown = Vec::new();
    for herd in paths.definitions.names()? {
        if followed.contains(&herd) {
            continue;
        }
        let (repo, key, problem) = match checked(&herd, paths) {
            Ok(parsed) => (parsed.repo, parsed.shepherd, None),
            Err(line) => match lenient_shepherd(paths, &herd) {
                Some((repo, key)) => (repo, key, Some(line)),
                None => {
                    unknown.push(line);
                    continue;
                }
            },
        };
        herds.push(Shepherded {
            shepherd: crate::context::shepherd_named(key.as_deref()),
            repo: expand_home(&repo, &paths.home),
            herd,
            problem,
        });
    }
    herds.sort_by(|a, b| a.herd.cmp(&b.herd));
    Ok((herds, unknown))
}

/// The followed herd `herd` under `shepherd`, whose file is `text`; `None`
/// while that names no repo to be read.
pub fn followed(paths: &Paths, herd: &str, text: &str, shepherd: String) -> Option<Shepherded> {
    let table: toml::Table = toml::from_str(text).ok()?;
    let local = crate::config::read(&config_file(paths)).unwrap_or_default();
    Some(Shepherded {
        repo: local_repo(paths, &local, herd, table.get("repo")?.as_str()?),
        herd: herd.into(),
        shepherd,
        problem: None,
    })
}

/// The `repo` and valid `shepherd` key of a herd file that is TOML but fails
/// other checks.
fn lenient_shepherd(paths: &Paths, herd: &str) -> Option<(String, Option<String>)> {
    let table: toml::Table = toml::from_str(&paths.definitions.read(herd).ok()?).ok()?;
    let repo = table.get("repo")?.as_str()?.to_string();
    Some((repo, shepherd_in(&table)?))
}

/// The valid `shepherd` key `herd`'s file sets, `Some(None)` when it sets
/// none, read without the file's other checks; `None` when the file or the
/// key can't be read.
pub fn shepherd_key(paths: &Paths, herd: &str) -> Option<Option<String>> {
    shepherd_key_in(&*paths.definitions, herd)
}

/// [`shepherd_key`] of `herd`'s file in `herds`.
pub fn shepherd_key_in(herds: &dyn crate::authority::Herds, herd: &str) -> Option<Option<String>> {
    let table: toml::Table = toml::from_str(&herds.read(herd).ok()?).ok()?;
    shepherd_in(&table)
}

/// The valid `shepherd` key `table`, a herd file, sets, as [`shepherd_key`] reads it.
pub fn shepherd_in(table: &toml::Table) -> Option<Option<String>> {
    let Some(value) = table.get("shepherd") else {
        return Some(None);
    };
    let key = value.as_str()?;
    crate::context::check_shepherd_key(key).ok()?;
    Some(Some(key.to_string()))
}

/// `herds`' line for a private herd whose file names `named` as its keeper,
/// which only a shared herd has (D508).
fn private_keeper_line(keeper: &crate::keeper::Keeper, named: &str) -> Option<String> {
    (*keeper != crate::keeper::Keeper::Here).then(|| {
        format!(
            "  warning: keeper {named} counts only once the herd is shared; it is private, so \
             this machine's shepherd acts on it"
        )
    })
}

/// `herds`' line for a herd someone other than the host's person keeps, or whose keeper is no one.
fn keeper_line(keeper: &crate::keeper::Keeper) -> Option<String> {
    match (keeper.problem(), keeper.elsewhere()) {
        (Some(problem), _) => Some(format!("  warning: {problem}")),
        (None, Some(name)) => Some(format!("  keeper {name}")),
        (None, None) => None,
    }
}

/// The `keeper` `herd`'s file names, if any.
pub fn keeper(paths: &Paths, herd: &str) -> Result<Option<String>> {
    Ok(load(paths, herd)?.keeper)
}

/// A warning when `settings` lacks loopherd's prompt hook, or can't be read,
/// without which a question's pane label stays until the pane's next session start.
fn prompt_hook_warning(config: &Path, settings: &Path, herds: &[String]) -> Option<String> {
    let problem = match crate::install_hook::prompt_hook_installed(settings) {
        Ok(true) => return None,
        Ok(false) => format!("loopherd's prompt hook is not in {}", settings.display()),
        Err(e) => format!(
            "loopherd's prompt hook can't be checked ({})",
            format!("{e:#}").trim_end()
        ),
    };
    let affected = match herds {
        [] => String::new(),
        [herd] => format!(" in herd {herd}"),
        _ => format!(" in herds {}", herds.join(", ")),
    };
    Some(format!(
        "warning: {}: [notify] pane_label is on but {problem}, \
         so a pane label{affected} stays until its pane's next session; \
         run scripts/install or loopherd install-hook, \
         or pass herds --settings <file> if you installed into another file",
        config.display(),
    ))
}

/// `herd`'s repo, with a leading `~` expanded, once its file passes the checks
/// `herds` runs; otherwise the line `herds` prints for it.
pub fn checked_repo(paths: &Paths, herd: &str) -> std::result::Result<PathBuf, String> {
    checked(herd, paths).map(|parsed| expand_home(&parsed.repo, &paths.home))
}

/// `herd`'s definition read and checked, or `herds`' line calling it
/// invalid, or why `herd` can't name one.
fn checked(herd: &str, paths: &Paths) -> std::result::Result<HerdFile, String> {
    checked_by(herd, paths, true)
}

/// [`checked`] without the check against the other herd files, for a
/// command a second default herd on the repo mustn't stop.
fn checked_alone(herd: &str, paths: &Paths) -> std::result::Result<HerdFile, String> {
    checked_by(herd, paths, false)
}

fn checked_by(
    herd: &str,
    paths: &Paths,
    one_default_too: bool,
) -> std::result::Result<HerdFile, String> {
    let herds = &*paths.definitions;
    let file = herds.location(herd).map_err(|e| format!("{e:#}"))?;
    herds
        .read(herd)
        // The store's read names the file; this message names it already.
        .map_err(|e| anyhow::anyhow!("{}", e.root_cause()))
        .and_then(|text| check(herd, &text, paths, &lead_defaults_or_off(paths)))
        .and_then(|parsed| match one_default_too {
            true => one_default(paths, herd, &parsed).map(|()| parsed),
            false => Ok(parsed),
        })
        .map_err(|e| {
            let name = file.file_name().unwrap_or_default().to_string_lossy();
            format!("invalid {name}: {}", format!("{e:#}").trim_end())
        })
}

/// How a `CredentialsRefusal` tells its reader to fix the herd.
#[derive(Debug, Clone, Copy)]
enum Fix {
    /// Commands that edit the file as it stands.
    Commands,
    /// What the edit must leave, for a `herd set` or `herd unset`, which a
    /// refusal leaves unchanged.
    Edit,
}

/// The rule a credentials lead's herd breaks.
#[derive(Debug, Clone, Copy)]
enum CredentialsRule {
    /// The `lead` or `worker` table opens every Unix socket.
    Sockets(&'static str),
    /// The workers may run unsandboxed.
    Workers(WorkerSandbox),
}

impl CredentialsRule {
    fn same_as(self, other: Self) -> bool {
        match (self, other) {
            (Self::Sockets(table), Self::Sockets(other)) => table == other,
            (Self::Workers(_), Self::Workers(_)) => true,
            _ => false,
        }
    }
}

/// `check`'s refusal of a credentials lead, typed so an edit can tell
/// whether the file broke the same rule before it.
#[derive(Debug)]
struct CredentialsRefusal {
    herd: String,
    rule: CredentialsRule,
    fix: Fix,
}

impl std::fmt::Display for CredentialsRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let herd = &self.herd;
        match self.rule {
            CredentialsRule::Sockets("lead") => write!(
                f,
                "lead: can't start with merge_guard = \"credentials\": {}",
                sockets_refusal(herd, "lead", self.fix)
            ),
            CredentialsRule::Sockets(table) => write!(
                f,
                "{table}: can't start sandboxed with merge_guard = \"credentials\": {}",
                sockets_refusal(herd, table, self.fix)
            ),
            CredentialsRule::Workers(sandbox) => write!(
                f,
                "lead: can't start with merge_guard = \"credentials\": {}",
                workers_refusal(herd, sandbox, self.fix)
            ),
        }
    }
}

impl std::error::Error for CredentialsRefusal {}

/// `text` parsed as a herd file and checked as far as `add` and `lead` would
/// before knowing any params, with `defaults` as the lead defaults.
fn check(herd: &str, text: &str, paths: &Paths, defaults: &SwitchValues) -> Result<HerdFile> {
    let parsed = parse(text)?;
    if let Some(key) = &parsed.shepherd {
        crate::context::check_shepherd_key(key)?;
    }
    for (name, template) in &parsed.template {
        check_template(name, template, paths)?;
    }
    if let Some(lead) = &parsed.lead {
        let prompt = read_prompt(&lead.prompt, &lead.prompt_file, paths);
        prompt.and_then(|p| check_lead_prompt(&p)).context("lead")?;
        check_mcp_servers(&lead.mcp_servers).context("lead")?;
        if let Some(&rule) = parsed.broken_credentials_rules(defaults).first() {
            return Err(CredentialsRefusal {
                herd: herd.to_string(),
                rule,
                fix: Fix::Commands,
            }
            .into());
        }
    }
    if let Some(worker) = &parsed.worker {
        check_mcp_servers(&worker.mcp_servers).context("worker")?;
    }
    Ok(parsed)
}

fn workers_refusal(herd: &str, sandbox: WorkerSandbox, fix: Fix) -> String {
    match fix {
        Fix::Commands => credentials_with_workers_unrequired(herd, sandbox),
        Fix::Edit => format!(
            "{}; make the edit leave lead.merge = true, or worker.sandbox = \"require\" while \
             lead.merge_guard is \"credentials\"",
            workers_unrequired(sandbox)
        ),
    }
}

fn sockets_refusal(herd: &str, table: &str, fix: Fix) -> String {
    match fix {
        Fix::Commands => credentials_with_sockets(herd, table),
        Fix::Edit => format!(
            "{SOCKETS_ACT_AS_YOU}; make the edit leave lead.merge = true, or only one of \
             {table}.unix_sockets = \"all\" and lead.merge_guard = \"credentials\""
        ),
    }
}

/// Why a credentials herd's lead can't start while its `[worker] sandbox` is
/// `sandbox`, anything but `require`, and how to fix it.
pub fn credentials_with_workers_unrequired(herd: &str, sandbox: WorkerSandbox) -> String {
    format!(
        "{}; run loopherd herd set {herd} worker.sandbox '\"require\"', or loopherd herd set \
         {herd} lead.merge_guard '\"hook\"'",
        workers_unrequired(sandbox)
    )
}

/// The `herd set` commands that switch herd `herd`'s lead to `merge_guard =
/// "credentials"`, requiring its workers' sandbox first where it doesn't yet.
pub fn set_credentials_guard(paths: &Paths, herd: &str) -> String {
    let set_guard = format!("loopherd herd set {herd} lead.merge_guard '\"credentials\"'");
    match worker(paths, herd).map(|w| w.sandbox) {
        Ok(WorkerSandbox::Require) => set_guard,
        _ => format!("loopherd herd set {herd} worker.sandbox '\"require\"', then {set_guard}"),
    }
}

fn workers_unrequired(sandbox: WorkerSandbox) -> String {
    format!(
        "its workers must run sandboxed, or it could have one merge or force-push as you, and \
         [worker] sandbox is \"{}\", not \"require\"",
        sandbox.name()
    )
}

const SOCKETS_ACT_AS_YOU: &str = "unix_sockets = \"all\" opens your ssh agent, Git Credential \
     Manager through WSL2 interop and the Secret Service keyring to it, each of which acts as you";

/// Why a credentials herd's `table` (`lead` or `worker`) can't have every
/// Unix socket open, and how to clear either switch.
pub fn credentials_with_sockets(herd: &str, table: &str) -> String {
    format!(
        "{SOCKETS_ACT_AS_YOU}; run loopherd herd unset {herd} {table}.unix_sockets, or loopherd \
         herd set {herd} lead.merge_guard '\"hook\"'"
    )
}

fn check_mcp_servers(servers: &[String]) -> Result<()> {
    for (at, server) in servers.iter().enumerate() {
        if server.trim().is_empty() {
            bail!("mcp_servers names a blank server");
        }
        if servers[..at].contains(server) {
            bail!("mcp_servers names {server:?} twice");
        }
    }
    Ok(())
}

/// `defaults` is `None` while `config.toml` is invalid.
/// `herds`' lines for a herd file an authority serves, checked only for its
/// form: its prompt files and credentials are on the herd's host. `shepherd`
/// is the one over it here.
pub fn describe_served(
    herd: &str,
    text: &str,
    paused: &str,
    shepherd: Option<&str>,
) -> Vec<String> {
    match parse(text) {
        Ok(parsed) => {
            let mut lines = describe(herd, &parsed, paused, None);
            let named = || crate::context::shepherd_named(parsed.shepherd.as_deref());
            let shepherd = shepherd.map_or_else(named, String::from);
            lines.insert(1, format!("  shepherd {shepherd}"));
            lines
        }
        Err(e) => vec![format!(
            "invalid {herd}.toml: {}",
            format!("{e:#}").trim_end()
        )],
    }
}

fn describe(
    herd: &str,
    parsed: &HerdFile,
    paused: &str,
    defaults: Option<&SwitchValues>,
) -> Vec<String> {
    let workspace = parsed.workspace.as_deref().unwrap_or("(current)");
    let header = format!(
        "{herd}  repo {}  workspace {workspace}  {paused}  stalled after {}m",
        parsed.repo,
        parsed.stalled_after().as_secs() / 60,
    );
    let usages = parsed.template.iter().map(|(template, t)| {
        let params: String = t.params.iter().map(|p| format!(" <{p}>")).collect();
        let mark = match (t.attended, t.slot) {
            (true, _) => "  (attended)",
            (false, false) => "  (no slot)",
            (false, true) => "",
        };
        format!("  loopherd add {herd} {template}{params}{mark}")
    });
    let feed = parsed.queue.as_ref().map(|q| {
        let template = match &q.templates {
            Some(names) => format!("templates {}", names.join(", ")),
            None => format!("template {}", q.names().join(", ")),
        };
        format!(
            "  loopherd feed {herd}  ({template}, max {}{}, low_at {})",
            q.max,
            q.max_waiting
                .map(|w| format!(", max_waiting {w}"))
                .unwrap_or_default(),
            q.low_at()
        )
    });
    let backlog =
        parsed
            .queue
            .as_ref()
            .and_then(|q| q.backlog.as_ref())
            .map(|backlog| match backlog.trim().split_once('\n') {
                Some((first, _)) => format!("  backlog: {first} …"),
                None => format!("  backlog: {}", backlog.trim()),
            });
    let lead = parsed.lead.as_ref().into_iter().flat_map(|lead| {
        [
            format!("  loopherd lead {herd}"),
            format!("  switches: {}", switch_sources(&lead.switches(), defaults)),
            format!(
                "  review_rounds: {}",
                rounds_source(defaults, |d| lead.switches().review_rounds_over(d))
            ),
            format!(
                "  regate_rounds: {}",
                rounds_source(defaults, |d| lead.switches().regate_rounds_over(d))
            ),
            match lead.mcp_servers.is_empty() {
                true => "  mcp_servers: none".into(),
                false => format!("  mcp_servers: {}", lead.mcp_servers.join(", ")),
            },
            match lead.unix_sockets {
                Some(UnixSockets::All) => "  unix_sockets: all".into(),
                None => "  unix_sockets: none".into(),
            },
            match lead.weaker_network_isolation {
                true => "  weaker_network_isolation: on".into(),
                false => "  weaker_network_isolation: off".into(),
            },
            match lead.gate.is_empty() {
                true => "  gate: none".into(),
                false => format!("  gate: {}", lead.gate.join("; ")),
            },
        ]
    });
    let workers = parsed.worker.as_ref().into_iter().flat_map(|worker| {
        let sockets = match worker.unix_sockets {
            Some(UnixSockets::All) => "all",
            None => "none",
        };
        let servers = match worker.mcp_servers.is_empty() {
            true => "none".to_string(),
            false => worker.mcp_servers.join(", "),
        };
        // Only a sandboxed worker's MCP servers are limited.
        let mcp = (worker.sandbox != WorkerSandbox::Off)
            .then(|| format!("  worker mcp_servers: {servers}"));
        std::iter::once(format!(
            "  workers: sandbox {}, unix_sockets {sockets}",
            worker.sandbox.name()
        ))
        .chain(mcp)
    });
    let after_merge = (!parsed.after_merge.is_empty())
        .then(|| format!("  after_merge: {}", parsed.after_merge.join("; ")));
    let unmerged = parsed
        .template
        .iter()
        .filter(|(_, t)| !parsed.after_merge.is_empty() && t.merged.is_none())
        // A slotless member with no done is retired by hand, never after a merge.
        .filter(|(_, t)| t.slot || t.done.is_some())
        .map(|(name, _)| {
            format!("  warning: template {name} has no merged check, so after_merge never runs for its members")
        });
    let queued_attended = parsed.queue.iter().flat_map(|q| q.names()).filter(|name| {
        parsed
            .template
            .get(name.as_str())
            .is_some_and(|t| t.attended)
    });
    let queued_attended = queued_attended.map(|name| {
        format!(
            "  warning: template {name} is attended, so feed never spawns it from [queue] templates"
        )
    });
    let queued_slotless = parsed.queue.iter().flat_map(|q| q.names()).filter(|name| {
        parsed
            .template
            .get(name.as_str())
            .is_some_and(|t| !t.attended && !t.slot)
    });
    let queued_slotless = queued_slotless.map(|name| {
        format!(
            "  warning: template {name} has slot = false, so feed never spawns it from [queue] templates"
        )
    });
    std::iter::once(header)
        .chain(usages)
        .chain(lead)
        .chain(workers)
        .chain(feed)
        .chain(backlog)
        .chain(after_merge)
        .chain(unmerged)
        .chain(queued_attended)
        .chain(queued_slotless)
        .collect()
}

fn switch_sources(own: &SwitchValues, defaults: Option<&SwitchValues>) -> String {
    let Some(defaults) = defaults else {
        return "every switch off until config.toml is fixed".into();
    };
    let sources = own.values().into_iter().zip(defaults.values());
    SwitchValues::NAMES
        .iter()
        .zip(sources)
        .map(|(name, sources)| {
            let (on, source) = match sources {
                (Some(on), _) => (on, "herd file"),
                (None, Some(on)) => (on, "lead_defaults"),
                (None, None) => (false, "built-in"),
            };
            format!("{name} {} ({source})", on_off(on))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn rounds_source(
    defaults: Option<&SwitchValues>,
    over: impl FnOnce(&SwitchValues) -> (u32, &'static str),
) -> String {
    let Some(defaults) = defaults else {
        return "unknown until config.toml is fixed".into();
    };
    let (rounds, source) = over(defaults);
    format!("{rounds} ({source})")
}

/// `text` parsed, failing on a placeholder that is neither a param nor in `built_ins`.
fn pattern(text: Option<&str>, params: &[String], built_ins: &[&str]) -> Result<Option<Template>> {
    let Some(text) = text else {
        return Ok(None);
    };
    let pattern = Template::parse(text)?;
    pattern.check(
        params
            .iter()
            .map(String::as_str)
            .chain(built_ins.iter().copied()),
    )?;
    Ok(Some(pattern))
}

/// Placeholders every template gets.
const BUILT_INS: [&str; 5] = ["name", "herd", "branch", "worktree", "pane"];

/// The placeholder for the gh account the herd's checks run as (D308), which
/// the host that runs a prompt or check fills.
const GH_ACCOUNT: &str = "gh_account";
/// Placeholders a `done` or `merged` check may use beside its params.
const CHECK_KEYS: [&str; 6] = ["name", "herd", "branch", "worktree", "pane", GH_ACCOUNT];
/// The person who asked for the member, and their linked GitHub login (D278 item 5).
const REQUESTED_BY: &str = "requested_by";
/// The herdr name of the member's shepherd, for a prompt that pings it (D336 item 7).
const SHEPHERD: &str = "shepherd";
/// The pane an attended member sends the human back to (D112).
const SHEPHERD_PANE: &str = "shepherd_pane";

/// Placeholders loopherd fills in `template`'s prompt, so none of its params
/// may take their names.
fn prompt_keys(template: &TemplateFile) -> Vec<&'static str> {
    let mut keys = [&BUILT_INS[..], &[GH_ACCOUNT, REQUESTED_BY, SHEPHERD]].concat();
    if template.attended {
        keys.push(SHEPHERD_PANE);
    }
    keys
}

/// The gh account for a prompt that uses `{gh_account}`: this host's own
/// for `herd` when it names one, else the herd's recorded account.
fn gh_account(
    paths: &Paths,
    herd: &str,
    prompt: &Prompt,
    host_account: Option<&String>,
) -> Result<Option<(String, String)>> {
    if !Template::parse(&prompt.text)?.uses(GH_ACCOUNT) {
        return Ok(None);
    }
    let account = host_account
        .cloned()
        .or_else(|| crate::init::recorded_account(paths, herd));
    let Some(account) = account else {
        bail!(
            "{{{GH_ACCOUNT}}}: herd {herd} records no gh account; {}",
            gh_account::RECORD_ONE
        );
    };
    Ok(Some((GH_ACCOUNT.to_string(), account)))
}

/// Why no member of `herd` starts on this machine: another device hosts it, and all its members (D399).
pub fn hosted_elsewhere(herds: &dyn crate::authority::Herds, herd: &str) -> Option<String> {
    let device = herds.hosted_on(herd)?;
    Some(format!(
        "{herd} is hosted on {device}; its members run there"
    ))
}

/// The gh account `herd`'s prompts act as on this machine.
pub fn account_on_this_host(paths: &Paths, herd: &str) -> Option<String> {
    let local = crate::config::read(&config_file(paths)).unwrap_or_default();
    gh_account::on_this_host(paths, &local, herd)
}

/// `herds`' line for the gh account `herd`'s prompts act as on this machine,
/// marked as this host's on a joined one, whose own account it may be.
pub fn gh_account_line(paths: &Paths, herd: &str) -> Option<String> {
    let local = crate::config::read(&config_file(paths)).unwrap_or_default();
    let account = gh_account::on_this_host(paths, &local, herd)?;
    let here = if local.joined() { " (this host)" } else { "" };
    Some(format!("  gh account: {account}{here}"))
}

/// The gh token a lead on a joined machine lands `herd`'s PRs with: its
/// account on this host's gh. `None` on the herd's host, whose lead merges
/// as that host's own gh login.
pub fn land_token(paths: &Paths, herd: &str) -> Result<Option<String>> {
    // As `add` reads it: only a paired machine needs its config.toml to merge.
    let local = match crate::config::read(&config_file(paths)) {
        Ok(local) => local,
        Err(e) if crate::serve::paired_url(paths.config_dir()).is_some() => {
            bail!("{e:#}; this machine holds a pairing, so land needs it readable")
        }
        Err(_) => return Ok(None),
    };
    if !local.joined() {
        return Ok(None);
    }
    let host =
        crate::serve::host_label(Some(paths.config_dir())).unwrap_or_else(|| "this machine".into());
    refuse_joined_credentials_guard(paths, herd, &host)?;
    let Some(account) = gh_account::on_this_host(paths, &local, herd) else {
        bail!(
            "herd {herd} records no gh account for {host}'s lead to merge as; \
             set [gh_accounts] {herd} in config.toml, or {}",
            gh_account::RECORD_ONE
        );
    };
    gh_account::token(paths, &account, &host, herd).map(Some)
}

/// `herds`' line for this machine's `[max] <herd>`, when the herd has a queue.
pub fn host_max_line(paths: &Paths, herd: &str) -> Option<String> {
    let local = crate::config::read(&config_file(paths)).unwrap_or_default();
    let max = host_max(&local, herd)?;
    load(paths, herd).ok()?.queue?;
    Some(format!("  max: {max} (this host)"))
}

/// Fails as `feed` does when `herd` has no herd file.
pub fn require(paths: &Paths, herd: &str) -> Result<()> {
    if !paths.definitions.present(herd).context("herd")? {
        paths.definitions.read(herd).context("herd")?;
    }
    Ok(())
}

pub use crate::herd_log::is_name;

fn load(paths: &Paths, herd: &str) -> Result<HerdFile> {
    let herds = &*paths.definitions;
    parse(&herds.read(herd)?).with_context(|| shown(herds, herd))
}

/// Writes a new herd as [`Herds::create`] does, refusing a second default on
/// its repo (D280). Runs `writing` once nothing is left to refuse, before the
/// first write.
pub fn create(
    paths: &Paths,
    herd: &str,
    definition: &str,
    prompts: &[(&Path, &str)],
    writing: &dyn Fn() -> Result<()>,
) -> Result<Created> {
    let file: HerdFile =
        toml::from_str(definition).with_context(|| shown(&*paths.definitions, herd))?;
    paths.definitions.create(herd, definition, prompts, &|| {
        one_default(paths, herd, &file)?;
        writing()
    })
}

/// Fails when another herd file on `file`'s repo also sets `default` (D280).
fn one_default(paths: &Paths, herd: &str, file: &HerdFile) -> Result<()> {
    match other_defaults(paths, herd, file)?.as_slice() {
        [] => Ok(()),
        [other] => bail!(
            "default: herd {} also sets default = true for repo {}",
            crate::private_names::herd(other),
            file.repo
        ),
        others => bail!(
            "default: herds {} also set default = true for repo {}",
            others
                .iter()
                .map(|other| crate::private_names::herd(other))
                .collect::<Vec<_>>()
                .join(", "),
            file.repo
        ),
    }
}

/// The herds that conflict with `file` as `herd`'s: each other default on its
/// repo, none when `file` isn't a default itself.
fn other_defaults(paths: &Paths, herd: &str, file: &HerdFile) -> Result<Vec<String>> {
    if !file.default {
        return Ok(vec![]);
    }
    let repo = expand_home(&file.repo, &paths.home);
    let names = paths.definitions.names()?;
    // Where the filesystem ignores case, a name in another case reads this herd's file.
    let own = (names.iter().find(|name| *name == herd))
        .or_else(|| names.iter().find(|name| name.eq_ignore_ascii_case(herd)));
    let others = (names.iter())
        .filter(|other| Some(*other) != own)
        .filter(|other| {
            load_unchecked(paths, other).is_ok_and(|o| {
                o.default && crate::worktree::same_dir(&expand_home(&o.repo, &paths.home), &repo)
            })
        })
        .cloned()
        .collect();
    Ok(others)
}

/// Where `herd`'s definition is, for a message about one already read.
fn shown(herds: &dyn Herds, herd: &str) -> String {
    let file = herds.location(herd).unwrap_or_default();
    file.display().to_string()
}

fn parse(text: &str) -> Result<HerdFile> {
    one_new_tasks(text, "lead")?;
    let parsed: HerdFile = toml::from_str(text)?;
    for (name, template) in &parsed.template {
        validate(template).with_context(|| format!("template {name}"))?;
    }
    if let Some(queue) = &parsed.queue {
        validate_queue(queue, &parsed.template).context("queue")?;
    }
    parsed.check_stalled_after()?;
    parsed.check_lock_wait_timeout()?;
    if let Some(lead) = &parsed.lead {
        one_prompt(&lead.prompt, &lead.prompt_file).context("lead")?;
        crate::context::check_limit("context_limit", lead.context_limit).context("lead")?;
    }
    Ok(parsed)
}

/// A herd's `[queue] max_waiting`, `None` when unset. One whose file can't
/// give it is read as unset, and says why.
pub fn max_waiting(paths: &Paths, herd: &str) -> (Option<usize>, Option<String>) {
    let read = || -> Result<Option<usize>> {
        if !paths.definitions.present(herd)? {
            return Ok(None);
        }
        let file = load_unchecked(paths, herd)?;
        let Some(waiting) = file.queue.and_then(|q| q.max_waiting) else {
            return Ok(None);
        };
        if waiting < 1 {
            bail!("max_waiting must be at least 1, got {waiting}");
        }
        Ok(Some(waiting as usize))
    };
    match read() {
        Ok(waiting) => (waiting, None),
        Err(e) => (
            None,
            Some(format!(
                "warning: {herd}'s max_waiting is unreadable, saturating as if unset: {e:#}"
            )),
        ),
    }
}

impl HerdFile {
    /// Every rule this herd breaks as a credentials lead's, in the order
    /// `check` refuses them; none when its lead isn't one under `defaults`.
    fn broken_credentials_rules(&self, defaults: &SwitchValues) -> Vec<CredentialsRule> {
        let Some(lead) = (self.lead.as_ref()).filter(|lead| lead.guards_by_credentials(defaults))
        else {
            return vec![];
        };
        let mut broken = vec![];
        if lead.unix_sockets == Some(UnixSockets::All) {
            broken.push(CredentialsRule::Sockets("lead"));
        }
        let worker = self.worker.as_ref();
        if worker.is_some_and(|w| {
            w.sandbox != WorkerSandbox::Off && w.unix_sockets == Some(UnixSockets::All)
        }) {
            broken.push(CredentialsRule::Sockets("worker"));
        }
        let workers = worker.map(|w| w.sandbox).unwrap_or_default();
        if workers != WorkerSandbox::Require {
            broken.push(CredentialsRule::Workers(workers));
        }
        broken
    }

    fn check_stalled_after(&self) -> Result<()> {
        if let Some(minutes) = self.stalled_after
            && minutes < 1
        {
            bail!("stalled_after must be at least 1 minute, got {minutes}");
        }
        Ok(())
    }

    fn check_lock_wait_timeout(&self) -> Result<()> {
        if let Some(hours) = self.lock_wait_timeout
            && hours < 1
        {
            bail!("lock_wait_timeout must be at least 1 hour, got {hours}");
        }
        Ok(())
    }

    fn lock_wait_timeout(&self) -> Duration {
        self.lock_wait_timeout
            .map_or(crate::lock_wait::DEFAULT_TIMEOUT, |hours| {
                Duration::from_secs((hours as u64).saturating_mul(60 * 60))
            })
    }

    fn stalled_after(&self) -> Duration {
        self.stalled_after
            .map_or(crate::stall::DEFAULT_AFTER, |minutes| {
                Duration::from_secs((minutes as u64).saturating_mul(60))
            })
    }
}

/// How long `herd`'s members may sit parked before a watch says they stalled,
/// read even while an unrelated value in its file is invalid. A herd without a
/// file gets the default; one whose file can't give it, the default and why.
pub fn stalled_after(paths: &Paths, herd: &str) -> (Duration, Option<String>) {
    let read = || -> Result<Option<Duration>> {
        if !paths.definitions.present(herd)? {
            return Ok(None);
        }
        let file = load_unchecked(paths, herd)?;
        file.check_stalled_after()?;
        Ok(Some(file.stalled_after()))
    };
    let default = crate::stall::DEFAULT_AFTER;
    match read() {
        Ok(after) => (after.unwrap_or(default), None),
        Err(e) => {
            let minutes = default.as_secs() / 60;
            let why = format!(
                "warning: {herd}'s stalled_after is unreadable, using the default {minutes}m: {e:#}"
            );
            (default, Some(why))
        }
    }
}

/// How long `herd`'s cards and members may wait on a Git LFS lock before
/// the wait is put to the human, read as [`stalled_after`] is.
pub fn lock_wait_timeout(paths: &Paths, herd: &str) -> (Duration, Option<String>) {
    let read = || -> Result<Option<Duration>> {
        if !paths.definitions.present(herd)? {
            return Ok(None);
        }
        let file = load_unchecked(paths, herd)?;
        file.check_lock_wait_timeout()?;
        Ok(Some(file.lock_wait_timeout()))
    };
    let default = crate::lock_wait::DEFAULT_TIMEOUT;
    match read() {
        Ok(timeout) => (timeout.unwrap_or(default), None),
        Err(e) => {
            let hours = default.as_secs() / 3600;
            let why = format!(
                "warning: {herd}'s lock_wait_timeout is unreadable, using the default {hours}h: {e:#}"
            );
            (default, Some(why))
        }
    }
}

impl QueueFile {
    fn names(&self) -> &[String] {
        match (&self.template, &self.templates) {
            (Some(one), _) => std::slice::from_ref(one),
            (None, Some(names)) => names,
            (None, None) => &[],
        }
    }

    fn low_at(&self) -> i64 {
        self.low_at.unwrap_or(self.max.saturating_mul(2))
    }
}

fn validate_queue(queue: &QueueFile, templates: &BTreeMap<String, TemplateFile>) -> Result<()> {
    match (&queue.template, &queue.templates) {
        (Some(_), Some(_)) => bail!("set one of template and templates, not both"),
        (None, None) => bail!("set one of template and templates"),
        (None, Some(names)) if names.is_empty() => bail!("templates is empty"),
        _ => {}
    }
    for name in queue.names() {
        if !templates.contains_key(name) {
            let known: Vec<&str> = templates.keys().map(String::as_str).collect();
            bail!("no template {name} (it has: {})", known.join(", "));
        }
    }
    if queue.max < 1 {
        bail!("max must be at least 1, got {}", queue.max);
    }
    if let Some(low_at) = queue.low_at
        && low_at < queue.max
    {
        bail!("low_at must be at least max ({}), got {low_at}", queue.max);
    }
    if let Some(waiting) = queue.max_waiting
        && waiting < 1
    {
        bail!("max_waiting must be at least 1, got {waiting}");
    }
    if queue.source.trim().is_empty() {
        bail!("source is empty; set the shell command that prints the ready tasks");
    }
    if queue.backlog.as_ref().is_some_and(|b| b.trim().is_empty()) {
        bail!("backlog is empty; set the shell command that prints the unready tasks, or drop it");
    }
    Ok(())
}

fn one_prompt(prompt: &Option<String>, prompt_file: &Option<String>) -> Result<()> {
    match (prompt, prompt_file) {
        (Some(_), Some(_)) => bail!("set one of prompt and prompt_file, not both"),
        (None, None) => bail!("set one of prompt and prompt_file"),
        _ => Ok(()),
    }
}

fn validate(template: &TemplateFile) -> Result<()> {
    one_prompt(&template.prompt, &template.prompt_file)?;
    crate::context::check_limit("context_limit", template.context_limit)?;
    if template.branch.is_some() && template.worktree.is_some() {
        bail!("set one of branch and worktree, not both");
    }
    let built_ins = prompt_keys(template);
    for (i, param) in template.params.iter().enumerate() {
        if built_ins.contains(&param.as_str()) {
            bail!("param {param} is a built-in placeholder");
        }
        if template.params[..i].contains(param) {
            bail!("param {param} appears twice");
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use crate::report::FileMailboxes;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, UNIX_EPOCH};

    use crate::authority::Locks;

    use super::*;
    use crate::herdr::fake::FakeHerdr;

    /// [`super::herds`] with the pauses `paths` names.
    fn herds(paths: &Paths, settings: &Path) -> Result<(String, i32)> {
        super::herds(
            paths,
            &crate::pause::FilePaused::new(&paths.paused),
            settings,
            &|_| Ok(None),
        )
    }
    use crate::ledger::MemLedger;

    #[test]
    fn paths_of_an_authority_read_its_own_herd_store() {
        let dir = tempfile::tempdir().unwrap();
        let authority = crate::authority::EmbeddedAuthority::at(dir.path());

        let paths = Paths::of(&authority).unwrap();

        let shared = authority.shared_herds();
        assert!(std::ptr::addr_eq(
            std::sync::Arc::as_ptr(&paths.definitions),
            std::sync::Arc::as_ptr(&shared),
        ));
        assert_eq!(paths.state, dir.path());
    }

    #[test]
    fn paths_of_an_authority_keep_config_toml_in_the_authoritys_config_dir() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config");
        let authority =
            crate::authority::EmbeddedAuthority::new(&dir.path().join("state"), Some(&config));

        let paths = Paths::of(&authority).unwrap();

        assert_eq!(config_file(&paths), config.join("config.toml"));
        assert_eq!(paths.definitions_dir, config.join("herds"));
    }

    #[test]
    fn a_configured_paths_herds_dir_is_where_its_definitions_read() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::configured(&dir.path().join("config"), &dir.path().join("state"));
        fs::create_dir_all(paths.herds_dir()).unwrap();
        fs::write(paths.herds_dir().join("h.toml"), "repo = \"/r\"\n").unwrap();

        assert_eq!(paths.herds_dir(), dir.path().join("config/herds"));
        assert_eq!(paths.definitions_dir, paths.herds_dir());
        assert_eq!(paths.definitions.names().unwrap(), ["h"]);
    }

    #[test]
    fn the_config_dir_drops_doubled_slashes_dot_steps_and_a_trailing_slash() {
        let config = |dir: &'static str| {
            config_dir_in(move |name| (name == "LOOPHERD_CONFIG_DIR").then(|| dir.into()))
                .map(PathBuf::into_os_string)
        };

        assert_eq!(config("/x//y/"), Some("/x/y".into()));
        assert_eq!(config("/x/./y"), Some("/x/y".into()));
    }

    #[test]
    fn the_herd_definitions_sit_in_the_normalized_config_dir() {
        let authority = crate::authority::EmbeddedAuthority::new(
            Path::new("/s"),
            config_dir_in(|name| (name == "LOOPHERD_CONFIG_DIR").then(|| "/x//./y".into()))
                .as_deref(),
        );

        assert_eq!(
            authority.local_paths().definitions.map(Path::as_os_str),
            Some(std::ffi::OsStr::new("/x/y/herds"))
        );
    }

    const PR_HERD: &str = r#"
repo = "/src/repo"
args = ["--permission-mode", "auto"]

[template.pr]
params = ["number"]
name = "zpr-{number}"
prompt = "You're {name} in {herd}. Run `gh pr checkout {number}`."
args = ["--model", "opus"]
"#;

    struct Config {
        dir: tempfile::TempDir,
    }

    impl Config {
        fn with(herds: &[(&str, &str)]) -> Config {
            let dir = tempfile::tempdir().unwrap();
            fs::create_dir(dir.path().join("herds")).unwrap();
            for (name, text) in herds {
                fs::write(dir.path().join(format!("herds/{name}.toml")), text).unwrap();
            }
            Config { dir }
        }

        fn paths(&self) -> Paths {
            Paths::under(self.dir.path())
        }

        fn path(&self) -> &Path {
            self.dir.path()
        }

        /// Claude's settings for this config; missing until a test writes it.
        fn settings(&self) -> PathBuf {
            self.dir.path().join("settings.json")
        }
    }

    fn request(herd: &str, template: &str, params: &[&str]) -> AddRequest {
        AddRequest {
            herd: herd.into(),
            template: template.into(),
            params: params.iter().map(|p| p.to_string()).collect(),
            claude_args: vec![],
            ready_timeout: Duration::from_secs(60),
            return_pane: None,
            focus: true,
            sandbox: |_| Ok(crate::sandbox::Sockets::Blocked),
            requester: None,
        }
    }

    fn herdr() -> FakeHerdr {
        FakeHerdr::new(&[("w1", "loopherd"), ("w2", "my-app")])
    }

    #[test]
    fn paths_from_the_env_look_up_this_processs_environment() {
        let paths = Paths::from_env().expect("from_env needs HOME set");

        assert_eq!((paths.env)("HOME"), std::env::var_os("HOME"));
    }

    #[test]
    fn paths_from_the_env_read_the_credential_helpers_a_homes_git_config_sets() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join(".gitconfig"),
            "[credential]\n\thelper = store --file=/srv/from-home\n",
        )
        .unwrap();

        let helpers = crate::credentials::testing::helpers_in_child(
            "herd::tests::prints_the_credential_helpers_paths_from_the_env_read",
            home.path(),
        );

        assert_eq!(helpers, ["store --file=/srv/from-home"]);
    }

    /// Runs only as the child of the test above.
    #[test]
    fn prints_the_credential_helpers_paths_from_the_env_read() {
        crate::credentials::testing::print_helpers_in_child(|home| {
            (Paths::from_env().unwrap().credential_helpers)(home)
        });
    }

    #[test]
    fn adds_a_member_from_a_template_and_records_its_herd() {
        let config = Config::with(&[("prs", PR_HERD)]);
        let herdr = herdr();
        let mut ledger = MemLedger::default();

        let Added { name, spawned, .. } = add(
            &herdr,
            &mut ledger,
            &config.paths().locks(),
            &crate::report::FileMailboxes::in_state(config.paths().state_dir()),
            &config.paths(),
            &request("prs", "pr", &["1050"]),
            Some("w1"),
        )
        .unwrap();

        assert_eq!(name, "zpr-1050");
        assert_eq!(spawned.report(&name).1, 0);
        assert_eq!(
            ledger.0["zpr-1050"].params,
            Some([("number".to_string(), "1050".to_string())].into())
        );
        assert_eq!(herdr.tabs()[0].label, "zpr-1050");
        assert_eq!(herdr.tabs()[0].cwd, PathBuf::from("/src/repo"));
        assert_eq!(
            herdr.prompts(),
            vec![(
                "zpr-1050".into(),
                "You're zpr-1050 in prs. Run `gh pr checkout 1050`.".into()
            )]
        );
        let rec = &ledger.0["zpr-1050"];
        assert_eq!(rec.herd.as_deref(), Some("prs"));
        assert_eq!(rec.template.as_deref(), Some("pr"));
    }

    /// Herd `prs` in a git repo with an origin, whose template `pr` checks
    /// out `feature/existing`, with `[worker]` set to `worker`.
    fn worker_config(worker: &str) -> (Config, tempfile::TempDir) {
        let root = tempfile::tempdir().unwrap();
        let repo = crate::worktree::testing::repo_with_origin(root.path());
        let herd = format!(
            "repo = {repo:?}\n[template.pr]\nparams = [\"number\"]\nname = \"zpr-{{number}}\"\n\
             branch = \"feature/existing\"\nprompt = \"go\"\nargs = [\"--model\", \"opus\"]\n\
             [worker]\n{worker}\n"
        );
        (Config::with(&[("prs", &herd)]), root)
    }

    fn unavailable(
        _: &Path,
    ) -> std::result::Result<crate::sandbox::Sockets, crate::sandbox::Unavailable> {
        Err(crate::sandbox::Unavailable {
            why: "bubblewrap isn't installed".into(),
            fix: "install bubblewrap".into(),
        })
    }

    #[test]
    fn add_refuses_a_required_worker_its_new_worktrees_checked_out_settings_loosen() {
        let (config, root) = worker_config("sandbox = \"require\"");
        let seed = root.path().join("seed");
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .arg("-C")
                .arg(&seed)
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?}");
        };
        git(&["checkout", "--quiet", "feature/existing"]);
        fs::create_dir_all(seed.join(".claude")).unwrap();
        fs::write(
            seed.join(".claude/settings.json"),
            r#"{"permissions": {"allow": ["Write"]}}"#,
        )
        .unwrap();
        git(&["add", ".claude"]);
        git(&["commit", "--quiet", "-m", "loosen"]);
        let origin = root.path().join("origin.git");
        git(&[
            "push",
            "--quiet",
            origin.to_str().unwrap(),
            "feature/existing",
        ]);
        let repo = root.path().join("proj/proj");
        let fetched = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["fetch", "--quiet", "origin"])
            .status()
            .unwrap();
        assert!(fetched.success());
        let paths = config.paths();
        let herdr = herdr();
        let mut ledger = MemLedger::default();

        let err = add(
            &herdr,
            &mut ledger,
            &paths.locks(),
            &crate::report::FileMailboxes::in_state(paths.state_dir()),
            &paths,
            &request("prs", "pr", &["1050"]),
            Some("w1"),
        )
        .unwrap_err();

        assert!(
            err.downcast_ref::<crate::worker_sandbox::NotStarted>()
                .is_some(),
            "{err:#}"
        );
        let worktree = crate::worktree::planned_worktree(&repo, "feature/existing").unwrap();
        assert!(
            format!("{err:#}").contains(&format!(
                "your Claude settings loosen its sandbox: {}: permissions.allow opens Write to \
                 writes",
                worktree.join(".claude/settings.json").display()
            )),
            "{err:#}"
        );
        assert!(!worktree.exists(), "the new worktree is removed");
        assert!(
            !crate::worktree::has_local_branch(&repo, "feature/existing"),
            "the branch it created is deleted, so a retry checks out origin's tip"
        );
        assert!(herdr.started().is_empty());
        assert!(ledger.0.is_empty());
    }

    /// What a joined machine answers to an `add` of a worker, under `[worker]
    /// sandbox = "<mode>"`, whose worktree is in a folder named for its private
    /// herd, with what `arrange` does to the machine's paths and that worktree.
    fn answer_to_an_add_beside_a_private_folder(
        mode: &str,
        arrange: impl FnOnce(&mut Paths, &Path),
    ) -> String {
        use crate::authority::{Authority, EmbeddedAuthority};
        let (config, root) = worker_config(&format!("sandbox = \"{mode}\""));
        let repo = root.path().join("proj/proj");
        let claude_tmp = (root.path().join("topsecret")).join(crate::test_fakes::claude_uid_dir());
        std::fs::create_dir_all(&claude_tmp).unwrap();
        let worktree = claude_tmp.join("pr");
        let linked = ["worktree", "add", "--quiet", worktree.to_str().unwrap()];
        let linked = [&linked[..], &["feature/existing"]].concat();
        crate::worktree::testing::git(&repo, &linked).unwrap();
        let mut paths = config.paths();
        arrange(&mut paths, &worktree);
        let answer = crate::private_names::tests::answer(root.path(), "topsecret", "bobby", "");
        let (state, herds) = (root.path().join("state"), root.path().join("config"));
        let mut ledger = EmbeddedAuthority::new(&state, Some(&herds));
        let mailboxes = crate::report::FileMailboxes::in_state(paths.state_dir());
        // The herd answered is alpha, the one that machine follows.
        let herd = std::fs::read_to_string(paths.herds_dir().join("prs.toml")).unwrap();
        std::fs::write(paths.herds_dir().join("alpha.toml"), herd).unwrap();

        let said = crate::private_names::answering(&answer, || {
            let added = add(
                &herdr(),
                ledger.ledger_mut(),
                &paths.locks(),
                &mailboxes,
                &paths,
                &request("alpha", "pr", &["1050"]),
                Some("w1"),
            );
            match added {
                Ok(added) => {
                    let (report, _) = added.spawned.report(&added.name);
                    format!("{report}\n{}", added.warning.unwrap_or_default())
                }
                Err(e) => format!("{e:#}"),
            }
        });
        let said = answer.told(&said);
        said.replace(root.path().to_str().unwrap(), "<root>")
            .replace(&crate::test_fakes::claude_uid_dir(), "<claude>")
    }

    fn with_loosening_settings(_: &mut Paths, worktree: &Path) {
        let settings = r#"{"permissions": {"allow": ["Write"]}}"#;
        fs::create_dir_all(worktree.join(".claude")).unwrap();
        fs::write(worktree.join(".claude/settings.json"), settings).unwrap();
    }

    fn with_worktree_in_claudes_temp_dir(paths: &mut Paths, worktree: &Path) {
        let base = worktree.parent().unwrap().parent().unwrap();
        paths.env = crate::test_fakes::claude_tmpdir_env(base);
    }

    #[test]
    fn an_answer_shows_the_worktree_of_an_add_that_ran_whole_in_a_settings_warning() {
        let said = answer_to_an_add_beside_a_private_folder("prefer", with_loosening_settings);

        let worktree = "<root>/topsecret/<claude>/pr";
        assert!(said.contains(&format!("\nworktree {worktree}\n")), "{said}");
        let warning = format!("is loosened by {worktree}/.claude/settings.json: permissions.allow");
        assert!(said.contains(&warning), "{said}");
        assert!(!said.contains("[private]"), "{said}");
    }

    #[test]
    fn an_answer_shows_the_worktree_of_an_add_that_ran_whole_in_a_temp_dir_warning() {
        let arrange = with_worktree_in_claudes_temp_dir;
        let said = answer_to_an_add_beside_a_private_folder("prefer", arrange);

        let worktree = "<root>/topsecret/<claude>/pr";
        assert!(said.contains(&format!("\nworktree {worktree}\n")), "{said}");
        let warning = format!("its worktree {worktree} is inside <root>/topsecret/<claude>, which");
        assert!(said.contains(&warning), "{said}");
        assert!(!said.contains("[private]"), "{said}");
    }

    #[test]
    fn an_answer_cuts_the_worktree_of_an_add_its_sandbox_refused() {
        let settings = answer_to_an_add_beside_a_private_folder("require", with_loosening_settings);
        let arrange = with_worktree_in_claudes_temp_dir;
        let temp_dir = answer_to_an_add_beside_a_private_folder("require", arrange);

        let worktree = "<root>/[private]/<claude>/pr";
        for (said, named) in [
            (settings, format!("{worktree}/.claude/settings.json: ")),
            (temp_dir, format!("its worktree {worktree} is inside ")),
        ] {
            assert!(said.contains(&named), "{said}");
            assert!(!said.contains("topsecret"), "{said}");
        }
    }

    #[test]
    fn an_answer_cuts_each_private_herd_that_is_a_default_on_the_repo_too() {
        let default = herd_on("/r", "default = true");
        let config = Config::with(&[
            ("a", &default),
            ("alpha", &default),
            ("topsecret", &default),
        ]);
        let machine = tempfile::tempdir().unwrap();
        let answer = crate::private_names::tests::answer(machine.path(), "topsecret", "bobby", "");

        let refused = crate::private_names::answering(&answer, || {
            one_default(&config.paths(), "a", &parse(&default).unwrap()).unwrap_err()
        });

        assert_eq!(
            refused.to_string(),
            "default: herds alpha, [private] also set default = true for repo /r"
        );
    }

    #[test]
    fn add_refuses_a_credentials_herds_worker_with_its_sandbox_off_before_its_worktree() {
        for worker in ["sandbox = \"off\"", ""] {
            let (config, root) = worker_config(&format!(
                "{worker}\n[lead]\nprompt = \"go\"\nmerge_guard = \"credentials\""
            ));
            let repo = root.path().join("proj/proj");
            let herdr = herdr();
            let mut ledger = MemLedger::default();
            let paths = config.paths();

            let err = add(
                &herdr,
                &mut ledger,
                &paths.locks(),
                &crate::report::FileMailboxes::in_state(paths.state_dir()),
                &paths,
                &request("prs", "pr", &["1050"]),
                Some("w1"),
            )
            .unwrap_err();

            assert!(
                err.downcast_ref::<crate::worker_sandbox::NotStarted>()
                    .is_some(),
                "{err:#}"
            );
            assert_eq!(
                format!("{err:#}"),
                "zpr-1050 can't start with merge_guard = \"credentials\": its workers must run \
                 sandboxed, or it could have one merge or force-push as you, and [worker] \
                 sandbox is \"off\", not \"require\"; run loopherd herd set prs worker.sandbox \
                 '\"require\"', or loopherd herd set prs lead.merge_guard '\"hook\"'",
                "{worker}"
            );
            let worktree = crate::worktree::planned_worktree(&repo, "feature/existing").unwrap();
            assert!(!worktree.exists(), "{worker}");
            assert!(herdr.started().is_empty(), "{worker}");
            assert!(ledger.0.is_empty(), "{worker}");
        }
    }

    #[test]
    fn add_refuses_a_credentials_herds_attended_member_with_its_sandbox_off() {
        for worker in ["sandbox = \"off\"", ""] {
            let herd = format!(
                "{GRILL_HERD}[worker]\n{worker}\n[lead]\nprompt = \"go\"\n\
                 merge_guard = \"credentials\"\n"
            );
            let config = Config::with(&[("h", &herd)]);

            let err = add_err(&config, &attended_request(None, false));

            assert!(
                err.starts_with(
                    "grill-lh-1 can't start with merge_guard = \"credentials\": its workers must \
                     run sandboxed"
                ),
                "{worker}: {err}"
            );
        }
    }

    /// `worker_config`'s herd with a home whose Claude settings allow Write.
    fn loosening_home(config: &Config, root: &Path) -> Paths {
        let mut paths = config.paths();
        paths.home = root.join("home");
        fs::create_dir_all(paths.home.join(".claude")).unwrap();
        fs::write(
            paths.home.join(".claude/settings.json"),
            r#"{"permissions": {"allow": ["Write"]}}"#,
        )
        .unwrap();
        paths
    }

    #[test]
    fn a_refused_workers_branch_that_was_local_before_is_kept_and_only_its_worktree_removed() {
        let (config, root) = worker_config("sandbox = \"require\"");
        let paths = loosening_home(&config, root.path());
        let repo = root.path().join("proj/proj");
        crate::worktree::testing::git_in(
            &repo,
            &[
                "branch",
                "--quiet",
                "feature/existing",
                "origin/feature/existing",
            ],
        );
        let herdr = herdr();
        let mut ledger = MemLedger::default();

        let err = add(
            &herdr,
            &mut ledger,
            &paths.locks(),
            &crate::report::FileMailboxes::in_state(paths.state_dir()),
            &paths,
            &request("prs", "pr", &["1050"]),
            Some("w1"),
        )
        .unwrap_err();

        assert!(
            format!("{err:#}").contains("your Claude settings loosen its sandbox"),
            "{err:#}"
        );
        let worktree = crate::worktree::planned_worktree(&repo, "feature/existing").unwrap();
        assert!(!worktree.exists(), "the new worktree is removed");
        assert!(crate::worktree::has_local_branch(&repo, "feature/existing"));
    }

    #[test]
    fn a_required_workers_args_refuse_it_before_its_worktree_is_checked_out() {
        let (config, root) = worker_config("sandbox = \"require\"");
        let paths = config.paths();
        let repo = root.path().join("proj/proj");
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        let mut req = request("prs", "pr", &["1050"]);
        req.claude_args = vec!["--add-dir".into(), "/tmp".into()];

        let err = add(
            &herdr,
            &mut ledger,
            &paths.locks(),
            &crate::report::FileMailboxes::in_state(paths.state_dir()),
            &paths,
            &req,
            Some("w1"),
        )
        .unwrap_err();

        assert!(
            format!("{err:#}").contains("its args may loosen its sandbox or permissions"),
            "{err:#}"
        );
        let worktree = crate::worktree::planned_worktree(&repo, "feature/existing").unwrap();
        assert!(!worktree.exists());
        assert!(!crate::worktree::has_local_branch(
            &repo,
            "feature/existing"
        ));
        assert!(!paths.config_dir().join("sandbox").exists());
    }

    #[test]
    fn add_refuses_a_lead_named_worker_before_its_worktree_or_branch_is_made_in_every_mode() {
        for mode in ["off", "prefer", "require"] {
            let root = tempfile::tempdir().unwrap();
            let repo = crate::worktree::testing::repo_with_origin(root.path());
            let herd = format!(
                "repo = {repo:?}\n[template.pr]\nparams = [\"number\"]\nname = \"lead-{{number}}\"\n\
                 branch = \"feature/lead-{{number}}\"\nprompt = \"go\"\n\
                 [worker]\nsandbox = \"{mode}\"\n"
            );
            let config = Config::with(&[("prs", &herd)]);
            let paths = config.paths();
            let herdr = herdr();
            let mut ledger = MemLedger::default();

            let err = add(
                &herdr,
                &mut ledger,
                &paths.locks(),
                &crate::report::FileMailboxes::in_state(paths.state_dir()),
                &paths,
                &request("prs", "pr", &["x"]),
                Some("w1"),
            )
            .unwrap_err();

            assert!(
                format!("{err:#}").contains("lead-x can't start as a worker"),
                "{mode}: {err:#}"
            );
            let worktree = crate::worktree::planned_worktree(&repo, "feature/lead-x").unwrap();
            assert!(!worktree.exists(), "{mode}");
            assert!(
                !crate::worktree::has_local_branch(&repo, "feature/lead-x"),
                "{mode}"
            );
            assert!(herdr.tabs().is_empty(), "{mode}");
            assert!(ledger.0.is_empty(), "{mode}");
            assert!(!paths.config_dir().join("sandbox").exists(), "{mode}");
        }
    }

    #[test]
    fn add_starts_a_sandboxed_herds_worker_with_its_settings() {
        let (config, _repo) = worker_config("sandbox = \"require\"");
        let paths = config.paths();
        let herdr = herdr();
        let mut ledger = MemLedger::default();

        add(
            &herdr,
            &mut ledger,
            &paths.locks(),
            &crate::report::FileMailboxes::in_state(paths.state_dir()),
            &paths,
            &request("prs", "pr", &["1050"]),
            Some("w1"),
        )
        .unwrap();

        let settings = paths.config_dir().join("sandbox/zpr-1050.json");
        assert!(settings.is_file());
        let rec = &ledger.0["zpr-1050"];
        assert_eq!(
            rec.claude_args,
            [
                "--model",
                "opus",
                "--settings",
                &settings.display().to_string(),
                "--strict-mcp-config",
                "--mcp-config",
                &paths
                    .config_dir()
                    .join("sandbox/zpr-1050.mcp.json")
                    .display()
                    .to_string(),
            ]
        );
        assert_eq!(rec.unsandboxed, None);
    }

    #[test]
    fn a_sandboxed_worker_whose_spawn_fails_leaves_no_settings_behind() {
        let (config, _repo) = worker_config("sandbox = \"require\"");
        let paths = config.paths();
        let mut herdr = herdr();
        herdr.startup = crate::herdr::fake::Startup::Fails;

        add(
            &herdr,
            &mut MemLedger::default(),
            &paths.locks(),
            &crate::report::FileMailboxes::in_state(paths.state_dir()),
            &paths,
            &request("prs", "pr", &["1"]),
            Some("w1"),
        )
        .unwrap_err();

        assert_eq!(
            fs::read_dir(paths.config_dir().join("sandbox"))
                .unwrap()
                .count(),
            0
        );
    }

    #[test]
    fn re_adding_a_retired_worker_whose_claude_still_runs_leaves_its_sandbox_files() {
        let (config, _repo) = worker_config("sandbox = \"require\"");
        let paths = config.paths();
        let dir = paths.config_dir().join("sandbox");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("zpr-1050.json"), "held").unwrap();
        fs::write(dir.join("zpr-1050.member.json"), "held").unwrap();
        let herdr = herdr().with_agent("zpr-1050");

        let err = add(
            &herdr,
            &mut MemLedger::default(),
            &paths.locks(),
            &crate::report::FileMailboxes::in_state(paths.state_dir()),
            &paths,
            &request("prs", "pr", &["1050"]),
            Some("w1"),
        )
        .unwrap_err();

        assert!(
            format!("{err:#}").contains("already a live agent"),
            "{err:#}"
        );
        for file in ["zpr-1050.json", "zpr-1050.member.json"] {
            assert_eq!(fs::read_to_string(dir.join(file)).unwrap(), "held");
        }
    }

    #[test]
    fn add_into_a_herd_with_the_worker_sandbox_off_makes_only_spawns_own_herdr_calls() {
        let (config, _repo) = worker_config("sandbox = \"off\"");
        let req = request("prs", "pr", &["1050"]);
        let added = herdr();
        add(
            &added,
            &mut MemLedger::default(),
            &config.paths().locks(),
            &crate::report::FileMailboxes::in_state(config.paths().state_dir()),
            &config.paths(),
            &req,
            Some("w1"),
        )
        .unwrap();

        let (config, _repo) = worker_config("sandbox = \"off\"");
        let spawned = herdr();
        let spawn_req = resolve(&config.paths(), &req).unwrap();
        crate::spawn::spawn(
            &spawned,
            &mut MemLedger::default(),
            &FileMailboxes::at(std::path::Path::new("/nonexistent/reports")),
            &spawn_req,
            Some("w1"),
            Some(&crate::trust::Trust::of(&config.paths())),
        )
        .unwrap();

        assert_eq!(added.calls(), spawned.calls());
    }

    #[test]
    fn add_refuses_a_required_worker_whose_sandbox_cant_start() {
        let (config, _repo) = worker_config("sandbox = \"require\"");
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        let req = AddRequest {
            sandbox: |repo| {
                Err(crate::sandbox::Unavailable {
                    why: format!("seen from {}", repo.display()),
                    fix: "none".into(),
                })
            },
            ..request("prs", "pr", &["1050"])
        };

        let err = add(
            &herdr,
            &mut ledger,
            &config.paths().locks(),
            &crate::report::FileMailboxes::in_state(config.paths().state_dir()),
            &config.paths(),
            &req,
            Some("w1"),
        )
        .unwrap_err();

        assert!(
            format!("{err:#}").contains("zpr-1050 can't start sandboxed"),
            "{err:#}"
        );
        let probed = format!(
            "seen from {}",
            repo(&config.paths(), "prs").unwrap().display()
        );
        assert!(format!("{err:#}").contains(&probed), "{err:#}");
        assert!(herdr.tabs().is_empty());
        assert!(ledger.0.is_empty());
    }

    #[test]
    fn add_refuses_a_required_worker_whose_branch_is_checked_out_in_the_main_checkout() {
        let (config, root) = worker_config("sandbox = \"require\"");
        let repo = root.path().join("proj/proj");
        let checkout = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["checkout", "--quiet", "feature/existing"])
            .status()
            .unwrap();
        assert!(checkout.success());
        let herdr = herdr();

        let err = add(
            &herdr,
            &mut MemLedger::default(),
            &config.paths().locks(),
            &crate::report::FileMailboxes::in_state(config.paths().state_dir()),
            &config.paths(),
            &request("prs", "pr", &["1050"]),
            Some("w1"),
        )
        .unwrap_err();

        assert!(
            format!("{err:#}").contains("it has no worktree of its own"),
            "{err:#}"
        );
        assert!(herdr.tabs().is_empty());
    }

    #[test]
    fn add_refuses_an_unmarked_member_clone_as_its_herds_repo_before_any_git_runs() {
        use crate::worktree::testing::{git_in, git_processes};
        let (config, _root) = worker_config("sandbox = \"require\"");
        let mut ledger = MemLedger::default();
        let mut add_to = |config: &Config, number: &str| {
            add(
                &herdr(),
                &mut ledger,
                &config.paths().locks(),
                &crate::report::FileMailboxes::in_state(config.paths().state_dir()),
                &config.paths(),
                &request("prs", "pr", &[number]),
                Some("w1"),
            )
        };
        let clone = add_to(&config, "1050").unwrap().spawned.worktree.unwrap();
        git_in(&clone, &["config", "--unset", "loopherd.checkout"]);
        let from_clone = Config::with(&[(
            "prs",
            &format!(
                "repo = {clone:?}\n[template.pr]\nparams = [\"number\"]\n\
                 name = \"zpr-{{number}}\"\nbranch = \"feat/y\"\nprompt = \"go\"\n\
                 [worker]\nsandbox = \"require\"\n"
            ),
        )]);
        let before = git_processes();

        let err = add_to(&from_clone, "1051").unwrap_err();

        assert!(
            format!("{err:#}").contains("is a member's clone, not a main checkout"),
            "{err:#}"
        );
        assert_eq!(git_processes(), before);
    }

    #[test]
    fn add_starts_a_preferred_worker_unsandboxed_flagged_and_warned() {
        let (config, _repo) = worker_config("sandbox = \"prefer\"");
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        let req = AddRequest {
            sandbox: unavailable,
            ..request("prs", "pr", &["1050"])
        };

        let added = add(
            &herdr,
            &mut ledger,
            &config.paths().locks(),
            &crate::report::FileMailboxes::in_state(config.paths().state_dir()),
            &config.paths(),
            &req,
            Some("w1"),
        )
        .unwrap();

        let rec = &ledger.0["zpr-1050"];
        assert_eq!(
            rec.unsandboxed.as_deref(),
            Some("bubblewrap isn't installed")
        );
        assert!(!rec.claude_args.iter().any(|a| a == "--settings"));
        assert_eq!(
            added.warning.as_deref(),
            Some("zpr-1050 runs unsandboxed (bubblewrap isn't installed); install bubblewrap")
        );
    }

    fn queue_herd(max: i64) -> String {
        format!("{PR_HERD}\n[queue]\ntemplate = \"pr\"\nsource = \"true\"\nmax = {max}\n")
    }

    #[test]
    fn a_second_feed_lock_is_refused_until_the_first_is_dropped() {
        let config = Config::with(&[]);
        let paths = config.paths();
        let first = paths.locks().feed().unwrap();
        let err = paths.locks().feed().unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "feed, add or release already running; retry once it ends"
        );
        drop(first);
        paths.locks().feed().unwrap();
    }

    #[test]
    fn a_feed_lock_held_briefly_is_waited_for() {
        let config = Config::with(&[]);
        let paths = config.paths();
        let probe = paths.locks().feed().unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(probe);
        });
        paths.locks().feed().unwrap();
        release.join().unwrap();
    }

    #[test]
    fn add_into_a_queue_herd_is_refused_while_feed_runs() {
        let config = Config::with(&[("prs", &queue_herd(5))]);
        let _feed = config.paths().locks().feed().unwrap();
        let err = add_err(&config, &request("prs", "pr", &["1"]));
        assert_eq!(
            err,
            "feed, add or release already running; retry once it ends"
        );
    }

    #[test]
    fn add_into_a_herd_without_a_queue_ignores_a_running_feed() {
        let config = Config::with(&[("prs", PR_HERD)]);
        let _feed = config.paths().locks().feed().unwrap();
        let (herdr, _, name) = add_ok(&config, &request("prs", "pr", &["1"]));
        assert_eq!(name, "zpr-1");
        assert_eq!(herdr.tabs().len(), 1);
    }

    #[test]
    fn add_into_a_paused_herd_still_adds() {
        let config = Config::with(&[("prs", &queue_herd(5))]);
        let herds = crate::pause::Herds::One("prs");
        let paths = config.paths();
        let paused = crate::pause::FilePaused::new(&paths.paused);
        crate::pause::pause(&paths, &paused, herds, None, std::time::SystemTime::now()).unwrap();
        let (herdr, _, name) = add_ok(&config, &request("prs", "pr", &["1"]));
        assert_eq!(name, "zpr-1");
        assert_eq!(herdr.tabs().len(), 1);
    }

    #[test]
    fn add_past_a_queue_max_still_adds_with_a_warning() {
        let config = Config::with(&[("prs", &queue_herd(1))]);
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        let mut add_pr = |number| {
            add(
                &herdr,
                &mut ledger,
                &config.paths().locks(),
                &crate::report::FileMailboxes::in_state(config.paths().state_dir()),
                &config.paths(),
                &request("prs", "pr", &[number]),
                Some("w1"),
            )
            .unwrap()
        };

        assert_eq!(add_pr("1").warning, None);
        let past = add_pr("2");

        assert_eq!(past.name, "zpr-2");
        assert_eq!(
            past.warning.as_deref(),
            Some("prs now has 2 members, past its queue max of 1")
        );
        assert_eq!(herdr.tabs().len(), 2);
    }

    #[test]
    fn a_slot_false_member_holds_no_slot_in_add_and_add_never_warns_for_it() {
        let herd = format!(
            "{}\n[template.groom]\nparams = []\nname = \"groom-{{herd}}\"\nprompt = \"groom\"\nslot = false\n",
            queue_herd(1)
        );
        let config = Config::with(&[("prs", &herd)]);
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        let mut add_one = |template, params: &[&str]| {
            add(
                &herdr,
                &mut ledger,
                &config.paths().locks(),
                &crate::report::FileMailboxes::in_state(config.paths().state_dir()),
                &config.paths(),
                &request("prs", template, params),
                Some("w1"),
            )
            .unwrap()
            .warning
        };

        assert_eq!(add_one("pr", &["1"]), None);
        assert_eq!(add_one("groom", &[]), None);
        assert_eq!(
            add_one("pr", &["2"]).as_deref(),
            Some("prs now has 2 members, past its queue max of 1")
        );
        let entries = ledger.entries().unwrap();
        assert!(entries["groom-prs"].no_slot);
        assert!(!entries["zpr-1"].no_slot, "slot defaults to true");
        assert_eq!(members(&ledger, "prs").unwrap(), 2);
    }

    #[test]
    fn a_fold_true_template_marks_its_members_record_fold() {
        let herd = format!(
            "{}\n[template.grill]\nparams = []\nname = \"grill-{{herd}}\"\nprompt = \"grill\"\nfold = true\n",
            queue_herd(2)
        );
        let config = Config::with(&[("prs", &herd)]);
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        for (template, params) in [("grill", &[][..]), ("pr", &["1"][..])] {
            add(
                &herdr,
                &mut ledger,
                &config.paths().locks(),
                &crate::report::FileMailboxes::in_state(config.paths().state_dir()),
                &config.paths(),
                &request("prs", template, params),
                Some("w1"),
            )
            .unwrap();
        }

        let entries = ledger.entries().unwrap();
        assert!(entries["grill-prs"].fold);
        assert!(!entries["zpr-1"].fold, "fold defaults to false");
    }

    #[test]
    fn an_attended_template_implies_slot_false() {
        let config = Config::with(&[("h", GRILL_HERD)]);
        let (_, ledger, name) = add_ok(&config, &attended_request(None, false));
        assert!(ledger.entries().unwrap()[&name].no_slot);
    }

    #[test]
    fn a_retired_member_frees_its_queue_slot_for_add() {
        let config = Config::with(&[("prs", &queue_herd(1))]);
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        let paths = config.paths();
        add(
            &herdr,
            &mut ledger,
            &paths.locks(),
            &crate::report::FileMailboxes::in_state(paths.state_dir()),
            &paths,
            &request("prs", "pr", &["1"]),
            Some("w1"),
        )
        .unwrap();
        ledger.0.get_mut("zpr-1").unwrap().retired = true;

        let added = add(
            &herdr,
            &mut ledger,
            &paths.locks(),
            &crate::report::FileMailboxes::in_state(paths.state_dir()),
            &paths,
            &request("prs", "pr", &["2"]),
            Some("w1"),
        )
        .unwrap();

        assert_eq!(added.warning, None);
    }

    fn add_err(config: &Config, req: &AddRequest) -> String {
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        let err = add(
            &herdr,
            &mut ledger,
            &config.paths().locks(),
            &crate::report::FileMailboxes::in_state(config.paths().state_dir()),
            &config.paths(),
            req,
            Some("w1"),
        )
        .unwrap_err();
        assert!(herdr.tabs().is_empty(), "{err:#}");
        assert!(ledger.0.is_empty(), "{err:#}");
        format!("{err:#}")
    }

    #[test]
    fn a_missing_herd_file_is_an_error_naming_its_path() {
        let config = Config::with(&[]);
        let err = add_err(&config, &request("nope", "pr", &["1"]));
        let path = config.path().join("herds/nope.toml");
        assert!(
            err.starts_with(&format!("herd: read {}: ", path.display())),
            "{err}"
        );
    }

    #[test]
    fn a_herd_name_cannot_reach_outside_the_herds_directory() {
        let config = Config::with(&[]);
        fs::write(config.path().join("evil.toml"), PR_HERD).unwrap();
        for herd in ["../evil", "", "a/b"] {
            let err = add_err(&config, &request(herd, "pr", &["1"]));
            assert!(err.starts_with("herd: "), "{herd:?}: {err}");
            assert!(err.contains("not a herd name"), "{herd:?}: {err}");
        }
    }

    #[test]
    fn an_invalid_herd_file_is_an_error() {
        let template = "[template.pr]\nparams = []\nprompt = \"go\"\n";
        for (text, expected) in [
            ("repo = ".to_string(), "TOML parse error"),
            (
                format!("repo = \"/r\"\ncolour = 1\n{template}"),
                "unknown field `colour`",
            ),
            (
                format!("repo = \"/r\"\n{template}model = \"x\"\n"),
                "unknown field `model`",
            ),
            (template.to_string(), "missing field `repo`"),
            (
                "repo = \"/r\"\n[template.pr]\nprompt = \"go\"\n".to_string(),
                "missing field `params`",
            ),
            (
                format!("repo = \"/r\"\n{template}prompt_file = \"p.md\"\n"),
                "template pr: set one of prompt and prompt_file, not both",
            ),
            (
                "repo = \"/r\"\n[template.pr]\nparams = []\n".to_string(),
                "template pr: set one of prompt and prompt_file",
            ),
            (
                "repo = \"/r\"\n[template.pr]\nparams = [\"n\", \"n\"]\nprompt = \"go\"\n"
                    .to_string(),
                "template pr: param n appears twice",
            ),
            (
                "repo = \"/r\"\n[template.pr]\nparams = [\"name\"]\nprompt = \"go\"\n".to_string(),
                "template pr: param name is a built-in placeholder",
            ),
            (
                "repo = \"/r\"\n[template.pr]\nparams = [\"shepherd\"]\nprompt = \"go\"\n"
                    .to_string(),
                "template pr: param shepherd is a built-in placeholder",
            ),
            (
                "repo = \"/r\"\n[template.pr]\nparams = [\"requested_by\"]\nprompt = \"go\"\n"
                    .to_string(),
                "template pr: param requested_by is a built-in placeholder",
            ),
            (
                "repo = \"/r\"\n[template.pr]\nparams = [\"shepherd_pane\"]\nprompt = \"go\"\n\
                 attended = true\n"
                    .to_string(),
                "template pr: param shepherd_pane is a built-in placeholder",
            ),
            (
                format!("repo = \"/r\"\n{template}branch = \"b\"\nworktree = \"w\"\n"),
                "template pr: set one of branch and worktree, not both",
            ),
        ] {
            let config = Config::with(&[("h", &text)]);
            let err = add_err(&config, &request("h", "pr", &[]));
            assert!(err.starts_with("herd: "), "{text:?}: {err}");
            assert!(err.contains(expected), "{text:?}: {err}");
        }
    }

    #[test]
    fn an_unknown_template_is_an_error_listing_the_known_ones() {
        let config = Config::with(&[("prs", PR_HERD)]);
        let err = add_err(&config, &request("prs", "issue", &["1"]));
        assert_eq!(err, "template: prs has no template issue (it has: pr)");
    }

    #[test]
    fn a_wrong_param_count_fails_with_usage() {
        let config = Config::with(&[("prs", PR_HERD)]);
        for params in [&[][..], &["1", "2"]] {
            let err = add_err(&config, &request("prs", "pr", params));
            assert_eq!(
                err,
                format!(
                    "template pr takes 1 param (number), got {}\n\
                     usage: loopherd add <herd> <template> <param>…",
                    params.len()
                )
            );
        }
    }

    #[test]
    fn a_param_that_reaches_a_name_branch_or_worktree_must_be_a_plain_word() {
        let herd = "repo = \"/r\"\n\
             [template.named]\nparams = [\"n\"]\nname = \"z-{n}\"\nprompt = \"go\"\n\
             [template.default]\nparams = [\"n\"]\nprompt = \"go\"\n\
             [template.branched]\nparams = [\"n\"]\nname = \"z\"\nbranch = \"fix/{n}\"\nprompt = \"go\"\n\
             [template.detached]\nparams = [\"n\"]\nname = \"z\"\nworktree = \"review-{n}\"\nprompt = \"go\"\n";
        let config = Config::with(&[("h", herd)]);
        for template in ["named", "default", "branched", "detached"] {
            for value in ["..", "a/b", "../lead-h", "-x", ".hidden", "a b", ""] {
                let err = add_err(&config, &request("h", template, &[value]));
                assert_eq!(
                    err,
                    format!(
                        "template {template}: param n is {value:?}; a param in a name, branch or \
                         worktree must match [A-Za-z0-9][A-Za-z0-9._-]* without \"..\""
                    )
                );
            }
        }
    }

    #[test]
    fn a_param_only_the_prompt_uses_may_hold_any_text() {
        let herd = "repo = \"/r\"\n[template.ask]\nparams = [\"n\", \"q\"]\nname = \"z-{n}\"\n\
                    prompt = \"{q}\"\n";
        let config = Config::with(&[("h", herd)]);
        let (herdr, _, name) = add_ok(&config, &request("h", "ask", &["v1_x-3", "../a/b c"]));
        assert_eq!(name, "z-v1_x-3");
        assert_eq!(herdr.prompts()[0].1, "../a/b c");
    }

    fn add_ok(config: &Config, req: &AddRequest) -> (FakeHerdr, MemLedger, String) {
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        let Added { name, .. } = add(
            &herdr,
            &mut ledger,
            &config.paths().locks(),
            &crate::report::FileMailboxes::in_state(config.paths().state_dir()),
            &config.paths(),
            req,
            Some("w1"),
        )
        .unwrap();
        (herdr, ledger, name)
    }

    const GRILL_HERD: &str = "repo = \"/r\"\n[template.grill]\nparams = [\"key\"]\n\
                              prompt = \"grill {key}, then focus {shepherd_pane}\"\nattended = true\n";

    fn attended_request(return_pane: Option<&str>, focus: bool) -> AddRequest {
        AddRequest {
            return_pane: return_pane.map(String::from),
            focus,
            ..request("h", "grill", &["lh-1"])
        }
    }

    #[test]
    fn add_of_an_attended_template_records_its_return_pane_and_focuses_the_new_pane() {
        let config = Config::with(&[("h", GRILL_HERD)]);
        let herdr = herdr();
        let mut ledger = MemLedger::default();

        let added = add(
            &herdr,
            &mut ledger,
            &config.paths().locks(),
            &crate::report::FileMailboxes::in_state(config.paths().state_dir()),
            &config.paths(),
            &attended_request(Some("w1:p9"), true),
            Some("w1"),
        )
        .unwrap();

        assert_eq!(herdr.focused(), [added.spawned.pane_id]);
        assert_eq!(herdr.prompts()[0].1, "grill lh-1, then focus w1:p9");
        let record = &ledger.entries().unwrap()["grill-lh-1"];
        assert_eq!(
            record.attended,
            Some(Attended {
                return_pane: Some("w1:p9".into())
            })
        );
    }

    #[test]
    fn add_of_an_attended_template_outside_herdr_records_no_return_pane() {
        let config = Config::with(&[("h", GRILL_HERD)]);
        let (herdr, ledger, name) = add_ok(&config, &attended_request(None, true));

        assert_eq!(herdr.prompts()[0].1, "grill lh-1, then focus ");
        let record = &ledger.entries().unwrap()[&name];
        assert_eq!(record.attended, Some(Attended { return_pane: None }));
    }

    #[test]
    fn add_of_an_attended_template_leaves_focus_alone_with_no_focus_or_when_blocked() {
        let config = Config::with(&[("h", GRILL_HERD)]);
        let (unfocused, _, _) = add_ok(&config, &attended_request(Some("w1:p9"), false));
        assert_eq!(unfocused.focused(), Vec::<String>::new());

        let mut blocked = herdr();
        blocked.startup = crate::herdr::fake::Startup::BlockedForever;
        let mut ledger = MemLedger::default();
        let req = AddRequest {
            ready_timeout: Duration::ZERO,
            ..attended_request(Some("w1:p9"), true)
        };
        let added = add(
            &blocked,
            &mut ledger,
            &config.paths().locks(),
            &crate::report::FileMailboxes::in_state(config.paths().state_dir()),
            &config.paths(),
            &req,
            Some("w1"),
        )
        .unwrap();
        assert!(added.spawned.blocked);
        assert_eq!(blocked.focused(), Vec::<String>::new());
    }

    #[test]
    fn a_failed_focus_is_warned_after_the_sandbox_warning() {
        let herd = format!("{GRILL_HERD}[worker]\nsandbox = \"prefer\"\n");
        let config = Config::with(&[("h", &herd)]);
        let mut herdr = herdr();
        herdr.fail_focus = true;

        let added = add(
            &herdr,
            &mut MemLedger::default(),
            &config.paths().locks(),
            &crate::report::FileMailboxes::in_state(config.paths().state_dir()),
            &config.paths(),
            &attended_request(None, true),
            Some("w1"),
        )
        .unwrap();

        assert_eq!(
            added.warning,
            Some(format!(
                "grill-lh-1 runs unsandboxed (it has no worktree of its own, and its sandbox \
                 won't open the main checkout); give herd h's template grill a branch; \
                 focus {}: focus failed",
                added.spawned.pane_id
            ))
        );
    }

    #[test]
    fn add_of_a_plain_template_neither_focuses_nor_marks_it_attended() {
        let herd = "repo = \"/r\"\n[template.card]\nparams = []\nprompt = \"go\"\n";
        let config = Config::with(&[("h", herd)]);
        let req = AddRequest {
            return_pane: Some("w1:p9".into()),
            ..request("h", "card", &[])
        };
        let (herdr, ledger, name) = add_ok(&config, &req);

        assert_eq!(herdr.focused(), Vec::<String>::new());
        assert_eq!(ledger.entries().unwrap()[&name].attended, None);
    }

    #[test]
    fn only_an_attended_template_may_use_shepherd_pane() {
        let herd =
            "repo = \"/r\"\n[template.card]\nparams = []\nprompt = \"back to {shepherd_pane}\"\n";
        let config = Config::with(&[("h", herd)]);

        let err = add_err(&config, &request("h", "card", &[]));

        assert!(err.contains("unknown placeholder {shepherd_pane}"), "{err}");
    }

    #[test]
    fn a_template_that_isnt_attended_may_name_a_param_shepherd_pane() {
        let herd = "repo = \"/r\"\n[template.card]\nparams = [\"shepherd_pane\"]\n\
                    prompt = \"back to {shepherd_pane}\"\n";
        let config = Config::with(&[("h", herd)]);

        let (herdr, _, _) = add_ok(&config, &request("h", "card", &["mine"]));

        assert_eq!(herdr.prompts()[0].1, "back to mine");
    }

    const REQUESTED_HERD: &str = "repo = \"/r\"\n[template.card]\nparams = []\n\
                                  prompt = \"go; requested by {requested_by}\"\n";

    #[test]
    fn a_requested_add_records_its_requester_and_names_them_with_their_login_in_the_prompt() {
        let config = Config::with(&[("h", REQUESTED_HERD)]);
        let req = AddRequest {
            requester: Some(
                crate::requester::Requester {
                    person: Some("p-alice".into()),
                    name: "alice".into(),
                    github: Some("alice-gh".into()),
                }
                .into(),
            ),
            ..request("h", "card", &[])
        };

        let (herdr, ledger, name) = add_ok(&config, &req);

        assert_eq!(herdr.prompts()[0].1, "go; requested by alice (@alice-gh)");
        let record = &ledger.entries().unwrap()[&name];
        assert_eq!(record.started_by.as_ref().unwrap().person, "p-alice");
    }

    #[test]
    fn an_add_on_the_host_is_started_by_the_owner_person() {
        let config = Config::with(&[("h", REQUESTED_HERD)]);
        let authority = config.paths().config_dir().join("authority");
        std::fs::create_dir_all(&authority).unwrap();
        let people = serde_json::json!({"people": [
            {"id": "p-ann", "name": "ann", "role": "operator"},
            {"id": "p-own", "name": "olive", "role": "owner"},
        ]});
        std::fs::write(authority.join("devices.json"), people.to_string()).unwrap();

        let (herdr, ledger, name) = add_ok(&config, &request("h", "card", &[]));

        assert_eq!(herdr.prompts()[0].1, "go; requested by olive");
        let record = &ledger.entries().unwrap()[&name];
        assert_eq!(
            record.started_by,
            Some(crate::ledger::StartedBy {
                person: "p-own".into(),
                name: "olive".into()
            })
        );
    }

    #[test]
    fn an_add_on_a_host_on_a_remote_authority_is_started_by_the_person_its_device_is() {
        let config = Config::with(&[("h", REQUESTED_HERD)]);
        let people = crate::test_fakes::cloud_people();
        let _remote = crate::test_fakes::RemoteAuthority::hosting(
            config.paths().config_dir(),
            people,
            "p-dana",
        );

        let (herdr, ledger, name) = add_ok(&config, &request("h", "card", &[]));

        assert_eq!(herdr.prompts()[0].1, "go; requested by dana (@dana-gh)");
        assert_eq!(
            ledger.entries().unwrap()[&name].started_by,
            Some(crate::ledger::StartedBy {
                person: "p-dana".into(),
                name: "dana".into()
            })
        );
    }

    #[test]
    fn an_add_reads_a_remote_authoritys_people_once_and_planning_one_never() {
        let config = Config::with(&[("h", REQUESTED_HERD)]);
        let remote = crate::test_fakes::HangsUp::hosting(config.paths().config_dir());

        planned(&config.paths(), &request("h", "card", &[])).unwrap();
        assert_eq!(remote.reads(), 0);

        add_ok(&config, &request("h", "card", &[]));
        assert_eq!(remote.reads(), 1);
    }

    #[test]
    fn an_add_on_a_host_that_never_paired_names_the_default_person_and_records_no_id() {
        let config = Config::with(&[("h", REQUESTED_HERD)]);

        let (herdr, ledger, name) = add_ok(&config, &request("h", "card", &[]));

        let expected = format!("go; requested by {}", crate::serve::default_person_name());
        assert_eq!(herdr.prompts()[0].1, expected);
        assert_eq!(ledger.entries().unwrap()[&name].started_by, None);
    }

    /// A `[template.issue]` whose merged check records snuedev, as `init` writes one.
    const ISSUE_AS_SNUEDEV: &str = "[template.issue]\nparams = []\nprompt = \"go\"\n\
         merged = \"GH_TOKEN=$(gh auth token --user snuedev) gh pr view --json state\"\n";

    fn account_herd() -> String {
        format!(
            "repo = \"/r\"\n{ISSUE_AS_SNUEDEV}[template.grill]\nparams = [\"key\"]\n\
             prompt = \"grill {{key}}, push as {{gh_account}}\"\n"
        )
    }

    #[test]
    fn a_prompt_names_the_herds_recorded_gh_account() {
        let config = Config::with(&[("h", &account_herd())]);

        let (herdr, _, _) = add_ok(&config, &request("h", "grill", &["lh-1"]));

        assert_eq!(herdr.prompts()[0].1, "grill lh-1, push as snuedev");
    }

    #[test]
    fn the_issue_templates_account_wins_over_another_templates() {
        let herd = format!(
            "repo = \"/r\"\n[template.a]\nparams = []\nprompt = \"go\"\n\
             merged = \"GH_TOKEN=$(gh auth token --user other) true\"\n{ISSUE_AS_SNUEDEV}"
        );
        let config = Config::with(&[("h", &herd)]);

        let account = crate::init::recorded_account(&config.paths(), "h");

        assert_eq!(account.as_deref(), Some("snuedev"));
    }

    #[test]
    fn a_prompt_naming_the_gh_account_fails_on_a_herd_with_none_recorded() {
        let herd =
            "repo = \"/r\"\n[template.grill]\nparams = []\nprompt = \"push as {gh_account}\"\n";
        let config = Config::with(&[("h", herd)]);

        let err = add_err(&config, &request("h", "grill", &[]));

        assert!(
            err.contains(
                "{gh_account}: herd h records no gh account; \
                 record it as `gh_account = \"<login>\"` in the herd file"
            ),
            "{err}"
        );
    }

    /// Each prompt `add` resolves for every template of the herd in `fixture`,
    /// one of init's, then its lead's, with the temp dir shown as `<root>`.
    fn resolved_prompts(fixture: &str) -> Vec<String> {
        let root = tempfile::tempdir().unwrap();
        let repo = crate::worktree::testing::repo_with_origin(root.path());
        let config = Config::with(&[]);
        let fixture = fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/init")
                .join(fixture),
        )
        .unwrap()
        .replace(
            "\"<root>/widgets\"",
            &format!("{:?}", repo.display().to_string()),
        );
        for section in format!("\n{fixture}").split("\n== ").skip(1) {
            let (name, body) = section.split_once('\n').unwrap();
            fs::write(config.path().join("herds").join(name), body).unwrap();
        }
        let paths = config.paths();
        let templates = [
            ("issue", &["7", "feat", "tdd", "frob"][..]),
            ("wayfinding", &["8", "docs", "research", "survey"]),
            ("grill-batch", &["9", "docs", "grilling", "pick"]),
            ("grill", &["10", "pick"]),
            ("groom", &[]),
        ];
        let mut prompts: Vec<String> = templates
            .iter()
            .map(|(template, params)| {
                let req = request("widgets", template, params);
                let report = dry_run(&herdr(), &paths, &req, Some("w1")).unwrap();
                report.split_once("\nprompt\n").unwrap().1.to_string()
            })
            .collect();
        let lead = crate::lead::rendered(&paths, "widgets", "lead-widgets", Path::new("/wt"));
        prompts.push(lead.unwrap().text);
        let root = root.path().display().to_string();
        prompts.iter().map(|p| p.replace(&root, "<root>")).collect()
    }

    #[test]
    fn add_fills_an_init_herds_gh_account_so_its_prompts_act_as_before_init_wrote_it() {
        let before = resolved_prompts("github-before-gh-account.txt");

        let now = resolved_prompts("github-every-template.txt");

        // The claim check now lowercases the filled account itself, and counts
        // only that account's claims, and a push says it holds over HTTPS only.
        // Members are now named by a prefix, not the herd.
        let own = r#".comments[] | select(.author.login | ascii_downcase == "acme") | .body"#;
        let now: Vec<String> = (now.iter())
            .map(|p| p.replace(r#"("acme" | ascii_downcase)"#, r#""acme""#))
            .map(|p| p.replace(own, ".comments[].body"))
            .map(|p| p.replace("wid-", "widgets-"))
            .map(|p| {
                p.split_inclusive('\n')
                    .filter(|l| {
                        !l.contains("over HTTPS only;") && !l.contains("over SSH, git uses")
                    })
                    .collect()
            })
            .collect();
        assert_eq!(now, before);
        assert!(before.iter().all(|p| !p.contains("{gh_account}")));
    }

    #[test]
    fn herds_shows_a_herds_recorded_gh_account() {
        let config = Config::with(&[("h", &account_herd())]);

        let (report, _) = herds(&config.paths(), &config.settings()).unwrap();

        assert_eq!(
            report,
            "h  repo /r  workspace (current)  paused no  stalled after 30m\n  shepherd shepherd, not live\n\
             \x20 loopherd add h grill <key>\n\
             \x20 loopherd add h issue\n\
             \x20 gh account: snuedev"
        );
    }

    #[test]
    fn herds_warns_of_a_prompt_writing_gh_account_on_a_herd_that_records_none() {
        let herd = "repo = \"/r\"\n[template.issue]\nparams = []\nprompt = \"go\"\n\
                    [template.grill]\nparams = [\"key\"]\nprompt = \"push as {gh_account}\"\n";
        let config = Config::with(&[("h", herd)]);

        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();

        assert_eq!(
            report,
            "h  repo /r  workspace (current)  paused no  stalled after 30m\n  shepherd shepherd, not live\n\
             \x20 loopherd add h grill <key>\n\
             \x20 loopherd add h issue\n\
             \x20 warning: template grill's prompt writes {gh_account}, but herd h records no gh \
             account; record it as `gh_account = \"<login>\"` in the herd file"
        );
        assert_eq!(code, 0);
    }

    #[test]
    fn herds_warns_of_each_check_writing_gh_account_on_a_herd_that_records_none() {
        let as_account = "GH_TOKEN=$(gh auth token --user {gh_account}) gh pr list";
        for (issue, writes) in [
            (
                format!("prompt = \"go\"\ndone = \"{as_account}\"\n"),
                "template issue's done writes",
            ),
            (
                format!("prompt = \"go\"\nmerged = \"{as_account}\"\n"),
                "template issue's merged writes",
            ),
            (
                format!(
                    "prompt = \"as {{gh_account}}\"\ndone = \"{as_account}\"\n\
                     merged = \"{as_account}\"\n\
                     [template.chat]\nparams = []\nprompt = \"go\"\ndone = \"{as_account}\"\n"
                ),
                "templates chat's done, issue's prompt, done and merged write",
            ),
        ] {
            let report = herds_report(&format!(
                "repo = \"/r\"\n[template.issue]\nparams = []\n{issue}"
            ));

            assert!(
                report.ends_with(&format!(
                    "\n  warning: {writes} {{gh_account}}, but herd h records no gh account; \
                     record it as `gh_account = \"<login>\"` in the herd file"
                )),
                "{report}"
            );
        }
    }

    #[test]
    fn herds_says_nothing_of_a_check_whose_gh_account_is_filled_or_escaped() {
        for (key, account) in [
            ("gh_account = \"acme\"\n", "{gh_account}"),
            ("", "{{gh_account}}"),
        ] {
            let report = herds_report(&format!(
                "repo = \"/r\"\n{key}[template.issue]\nparams = []\nprompt = \"go\"\n\
                 done = \"echo {account}\"\n"
            ));

            assert!(!report.contains("warning"), "{report}");
        }
    }

    #[test]
    fn herds_warns_of_templates_whose_checks_run_gh_as_different_logins() {
        let herd = format!(
            "repo = \"/r\"\n{ISSUE_AS_SNUEDEV}[template.groom]\nparams = []\nprompt = \"go\"\n\
             done = \"GH_TOKEN=$(gh auth token --user bob) gh pr list\"\n\
             [template.chat]\nparams = []\nprompt = \"go\"\n\
             merged = \"GH_TOKEN=$(gh auth token --user snuedev) gh pr list\"\n"
        );
        let config = Config::with(&[("h", &herd)]);

        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();

        assert!(
            report.ends_with(
                "\n  gh account: snuedev\n  warning: templates' checks run gh as different \
                 logins: issue as snuedev, chat as snuedev, groom as bob, so herd h records \
                 snuedev; run every template's done and merged as one login"
            ),
            "{report}"
        );
        assert_eq!(code, 0);
    }

    #[test]
    fn herds_warns_of_one_template_whose_checks_run_gh_as_two_logins() {
        let herd = "repo = \"/r\"\n[template.issue]\nparams = []\nprompt = \"go\"\n\
                    done = \"GH_TOKEN=$(gh auth token --user acme) gh pr list\"\n\
                    merged = \"GH_TOKEN=$(gh auth token --user bob) gh pr view\"\n";
        let config = Config::with(&[("h", herd)]);

        let (report, _) = herds(&config.paths(), &config.settings()).unwrap();

        assert!(
            report.ends_with(
                "\n  warning: templates' checks run gh as different logins: issue as acme, \
                 issue as bob, so herd h records acme; run every template's done and merged \
                 as one login"
            ),
            "{report}"
        );
    }

    #[test]
    fn herds_warns_of_a_gh_account_that_isnt_a_login() {
        for (checks, records) in [
            ("", "no gh account"),
            (ISSUE_AS_SNUEDEV, "snuedev, from its checks"),
        ] {
            let herd = format!("repo = \"/r\"\ngh_account = \"acme corp\"\n{checks}");
            let config = Config::with(&[("h", &herd)]);

            let (report, code) = herds(&config.paths(), &config.settings()).unwrap();

            let warning = format!(
                "\n  warning: gh_account = \"acme corp\" isn't a GitHub login, so herd h records \
                 {records}; set gh_account to a GitHub login in the herd file"
            );
            assert!(report.ends_with(&warning), "{report}");
            assert_eq!(code, 0);
        }
    }

    #[test]
    fn herds_warns_of_checks_that_run_gh_as_a_login_other_than_gh_account() {
        let herd = format!(
            "repo = \"/r\"\ngh_account = \"carol\"\n{ISSUE_AS_SNUEDEV}\
             [template.groom]\nparams = []\nprompt = \"go\"\n\
             done = \"GH_TOKEN=$(gh auth token --user carol) gh pr list\"\n"
        );
        let config = Config::with(&[("h", &herd)]);

        let (report, _) = herds(&config.paths(), &config.settings()).unwrap();

        assert!(
            report.ends_with(
                "\n  gh account: carol\n  warning: herd h records gh_account carol, but \
                 templates' checks run gh as another login: issue as snuedev; write \
                 {gh_account} in those templates' done and merged, or fix gh_account"
            ),
            "{report}"
        );
    }

    #[test]
    fn herds_says_nothing_of_checks_that_run_gh_as_the_herds_gh_account() {
        let herd = format!("repo = \"/r\"\ngh_account = \"snuedev\"\n{ISSUE_AS_SNUEDEV}");
        let config = Config::with(&[("h", &herd)]);

        let (report, _) = herds(&config.paths(), &config.settings()).unwrap();

        assert!(!report.contains("warning"), "{report}");
    }

    /// What `herds` prints for a herd `h` of the file `herd`.
    fn herds_report(herd: &str) -> String {
        let config = Config::with(&[("h", herd)]);
        herds(&config.paths(), &config.settings()).unwrap().0
    }

    #[test]
    fn herds_says_nothing_of_an_escaped_gh_account() {
        let report = herds_report(
            "repo = \"/r\"\n[template.issue]\nparams = []\n\
             prompt = \"write a literal {{gh_account}}\"\n",
        );

        assert!(!report.contains("warning"), "{report}");
    }

    #[test]
    fn herds_warns_of_a_prompt_file_writing_gh_account_on_a_herd_that_records_none() {
        let herd = "repo = \"/r\"\n[template.issue]\nparams = []\nprompt_file = \"t.md\"\n";
        let config = Config::with(&[("h", herd)]);
        fs::write(config.path().join("herds/t.md"), "push as {gh_account}\n").unwrap();

        let (report, _) = herds(&config.paths(), &config.settings()).unwrap();

        assert!(
            report.contains(
                "warning: template issue's prompt writes {gh_account}, but herd h records no \
                 gh account"
            ),
            "{report}"
        );
    }

    #[test]
    fn herds_says_nothing_of_a_gh_account_that_a_joined_hosts_own_entry_fills() {
        let herd =
            "repo = \"/r\"\n[template.issue]\nparams = []\nprompt = \"push as {gh_account}\"\n";
        let config = Config::with(&[("h", herd)]);
        let repo = tempfile::tempdir().unwrap();
        joined_with_repo(&config, repo.path(), "");
        let (unfilled, _) = herds(&config.paths(), &config.settings()).unwrap();
        assert!(unfilled.contains("records no gh account"), "{unfilled}");

        joined_with_repo(&config, repo.path(), "[gh_accounts]\nh = \"lapuser\"\n");
        let (report, _) = herds(&config.paths(), &config.settings()).unwrap();

        assert!(!report.contains("warning"), "{report}");
    }

    /// A herd whose `issue` and `groom` checks each run gh as the given login.
    fn herd_checking_as(issue: &str, groom: &str) -> String {
        format!(
            "repo = \"/r\"\n[template.issue]\nparams = []\nprompt = \"go\"\n\
             merged = \"GH_TOKEN=$(gh auth token --user {issue}) gh pr list\"\n\
             [template.groom]\nparams = []\nprompt = \"go\"\n\
             done = \"GH_TOKEN=$(gh auth token --user {groom}) gh pr list\"\n"
        )
    }

    #[test]
    fn herds_says_nothing_of_templates_whose_checks_share_one_login_in_any_case() {
        for groom in ["acme", "Acme"] {
            let report = herds_report(&herd_checking_as("acme", groom));

            assert!(!report.contains("warning"), "{report}");
        }
    }

    #[test]
    fn a_login_after_one_that_isnt_plain_in_the_same_check_is_recorded_and_counted() {
        for first in ["$X", "{gh_account}"] {
            let issue = format!("{first}) true; T=$(gh auth token --user bob");
            let report = herds_report(&herd_checking_as(&issue, "carol"));

            assert!(
                report.ends_with(
                    "\n  gh account: bob\n  warning: templates' checks run gh as different \
                     logins: issue as bob, groom as carol, so herd h records bob; run every \
                     template's done and merged as one login"
                ),
                "{report}"
            );
        }
    }

    /// `config.toml` for a laptop joined to an authority, labelled `laptop`, then `rest`.
    fn joined_laptop(config: &Config, rest: &str) {
        let text = format!("authority = \"https://desk.lan:7443\"\nhost = \"laptop\"\n{rest}");
        fs::write(config.path().join("config.toml"), text).unwrap();
    }

    #[test]
    fn a_joined_hosts_prompt_names_its_own_gh_account_for_the_herd() {
        let config = Config::with(&[("h", &account_herd())]);
        let repo = tempfile::tempdir().unwrap();
        let repos = format!("[repos]\nh = {:?}\n", repo.path().display().to_string());
        joined_laptop(&config, &format!("{repos}[gh_accounts]\nh = \"lapuser\"\n"));

        let (herdr, _, _) = add_ok(&config, &request("h", "grill", &["lh-1"]));

        assert_eq!(herdr.prompts()[0].1, "grill lh-1, push as lapuser");
    }

    /// `add` of `req` with `paths`, which a test gives its own gh.
    fn add_with(paths: &Paths, req: &AddRequest) -> Result<Added> {
        add(
            &herdr(),
            &mut MemLedger::default(),
            &paths.locks(),
            &crate::report::FileMailboxes::in_state(paths.state_dir()),
            paths,
            req,
            Some("w1"),
        )
    }

    /// A laptop joined with `h`'s repo cloned at `repo`, and `rest` after `[repos]`.
    fn joined_with_repo(config: &Config, repo: &Path, rest: &str) {
        let repos = format!("[repos]\nh = {:?}\n", repo.display().to_string());
        joined_laptop(config, &format!("{repos}{rest}"));
    }

    #[test]
    fn a_paired_machine_whose_config_toml_is_unreadable_refuses_the_add_naming_it() {
        let config = Config::with(&[("h", &account_herd())]);
        fs::write(config.path().join("config.toml"), "authority = [\n").unwrap();
        let paths = config.paths();

        add_with(&paths, &request("h", "grill", &["lh-1"])).unwrap();

        fs::create_dir_all(config.path().join("authority")).unwrap();
        fs::write(
            config.path().join("authority/client.json"),
            r#"{"url": "https://desk.lan:7443", "device": "laptop", "token": "t"}"#,
        )
        .unwrap();
        let err = add_with(&paths, &request("h", "grill", &["lh-2"])).unwrap_err();

        let shown = config.path().join("config.toml").display().to_string();
        let err = format!("{err:#}");
        assert!(err.starts_with(&shown), "{err}");
        assert!(
            err.ends_with("this machine holds a pairing, so add needs it readable"),
            "{err}"
        );
    }

    #[test]
    fn a_joined_lead_lands_with_its_hosts_gh_account_for_the_herd() {
        let config = Config::with(&[("h", &account_herd())]);
        joined_laptop(&config, "[gh_accounts]\nh = \"lapuser\"\n");
        let paths = Paths {
            gh_token: |account| Ok(Some(format!("token-of-{account}"))),
            ..config.paths()
        };

        let token = land_token(&paths, "h").unwrap();

        assert_eq!(token.as_deref(), Some("token-of-lapuser"));
    }

    #[test]
    fn a_joined_lead_without_an_entry_lands_with_the_herds_recorded_account() {
        let config = Config::with(&[("h", &account_herd())]);
        joined_laptop(&config, "");
        let paths = Paths {
            gh_token: |account| Ok(Some(format!("token-of-{account}"))),
            ..config.paths()
        };

        let token = land_token(&paths, "h").unwrap();

        assert_eq!(token.as_deref(), Some("token-of-snuedev"));
    }

    #[test]
    fn the_herds_hosts_lead_lands_with_its_own_gh_login() {
        let config = Config::with(&[("h", &account_herd())]);
        let paths = Paths {
            gh_token: |account| Ok(Some(format!("token-of-{account}"))),
            ..config.paths()
        };

        assert_eq!(land_token(&paths, "h").unwrap(), None);
    }

    #[test]
    fn the_herds_hosts_lead_lands_past_a_config_toml_it_cant_read() {
        let config = Config::with(&[("h", &account_herd())]);
        fs::write(config.path().join("config.toml"), "authority = [\n").unwrap();

        assert_eq!(land_token(&config.paths(), "h").unwrap(), None);
    }

    #[test]
    fn a_joined_lead_whose_gh_lacks_the_account_cant_land() {
        let config = Config::with(&[("h", &account_herd())]);
        joined_laptop(&config, "[gh_accounts]\nh = \"lapuser\"\n");
        let paths = Paths {
            gh_token: |_| Ok(None),
            ..config.paths()
        };

        let err = land_token(&paths, "h").unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "lapuser isn't logged in to gh on laptop; run gh auth login, \
             or set [gh_accounts] h in config.toml"
        );
    }

    #[test]
    fn a_joined_lead_of_a_herd_recording_no_account_cant_land() {
        let config = Config::with(&[("h", "repo = \"/r\"\n")]);
        joined_laptop(&config, "");

        let err = land_token(&config.paths(), "h").unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "herd h records no gh account for laptop's lead to merge as; set [gh_accounts] h \
             in config.toml, or record it as `gh_account = \"<login>\"` in the herd file"
        );
    }

    const CREDENTIALS_LEAD: &str =
        "[lead]\nprompt = \"go\"\nmerge = true\nmerge_guard = \"credentials\"\n";

    #[test]
    fn a_joined_lead_cant_land_once_its_herd_is_guarded_by_credentials() {
        let herd = format!("{}{CREDENTIALS_LEAD}", account_herd());
        let config = Config::with(&[("h", &herd)]);
        joined_laptop(&config, "[gh_accounts]\nh = \"lapuser\"\n");

        let err = land_token(&config.paths(), "h").unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "a lead on laptop can't merge for a credentials-guarded herd (D114); \
             its token stays on the herd's host"
        );
    }

    #[test]
    fn the_herds_hosts_lead_lands_for_a_herd_guarded_by_credentials() {
        let herd = format!("{}{CREDENTIALS_LEAD}", account_herd());
        let config = Config::with(&[("h", &herd)]);

        assert_eq!(land_token(&config.paths(), "h").unwrap(), None);
    }

    #[test]
    fn a_joined_hosts_lead_prompt_names_its_own_gh_account_for_the_herd() {
        let lead = "[lead]\nprompt = \"merge as {gh_account}\"\n";
        let config = Config::with(&[("h", &format!("{}{lead}", account_herd()))]);
        joined_laptop(&config, "[gh_accounts]\nh = \"lapuser\"\n");

        let config = lead_config(&config.paths(), "h").unwrap();

        assert_eq!(
            config.gh_account,
            Some(("gh_account".into(), "lapuser".into()))
        );
    }

    #[test]
    fn a_joined_host_whose_gh_lacks_the_account_refuses_the_add() {
        let config = Config::with(&[("h", &account_herd())]);
        let repo = tempfile::tempdir().unwrap();
        joined_with_repo(&config, repo.path(), "[gh_accounts]\nh = \"lapuser\"\n");
        let paths = Paths {
            gh_token: |_| Ok(None),
            ..config.paths()
        };

        let err = add_with(&paths, &request("h", "grill", &["lh-1"])).unwrap_err();

        assert!(
            format!("{err:#}").ends_with(
                "lapuser isn't logged in to gh on laptop; run gh auth login, \
                 or set [gh_accounts] h in config.toml"
            ),
            "{err:#}"
        );
    }

    #[test]
    fn a_joined_host_whose_gh_cant_be_asked_refuses_the_add_and_the_land_without_blaming_the_login()
    {
        let config = Config::with(&[("h", &account_herd())]);
        let repo = tempfile::tempdir().unwrap();
        joined_with_repo(&config, repo.path(), "[gh_accounts]\nh = \"lapuser\"\n");
        let paths = Paths {
            gh_token: |_| bail!("gh auth token didn't answer in time"),
            ..config.paths()
        };

        let added = add_with(&paths, &request("h", "grill", &["lh-1"])).unwrap_err();
        let landed = land_token(&paths, "h").unwrap_err();

        let why = "couldn't ask gh on laptop for lapuser's token: \
                   gh auth token didn't answer in time";
        assert!(format!("{added:#}").ends_with(why), "{added:#}");
        assert_eq!(format!("{landed:#}"), why);
    }

    #[test]
    fn a_joined_host_asks_gh_for_the_herds_recorded_account_without_an_entry() {
        let config = Config::with(&[("h", &account_herd())]);
        let repo = tempfile::tempdir().unwrap();
        joined_with_repo(&config, repo.path(), "");
        let paths = Paths {
            gh_token: |account| Ok((account != "snuedev").then(|| "t".into())),
            ..config.paths()
        };

        let err = add_with(&paths, &request("h", "grill", &["lh-1"])).unwrap_err();

        assert!(
            format!("{err:#}").contains("snuedev isn't logged in to gh on laptop"),
            "{err:#}"
        );
    }

    /// `account_herd` with a `[template.push]` whose prompt is `prompt`.
    fn pushing(prompt: &str) -> String {
        format!(
            "{}[template.push]\nparams = []\nprompt = {prompt:?}\n",
            account_herd()
        )
    }

    #[test]
    fn a_prompt_running_gh_as_another_login_than_the_hosts_is_refused() {
        let herd = pushing("GH_TOKEN=$(gh auth token --user snuedev) git push");
        let config = Config::with(&[("h", &herd)]);
        let repo = tempfile::tempdir().unwrap();
        joined_with_repo(&config, repo.path(), "[gh_accounts]\nh = \"lapuser\"\n");

        let err = add_err(&config, &request("h", "push", &[]));

        assert!(
            err.ends_with(
                "template push's prompt names snuedev; write {gh_account} so it pushes as \
                 lapuser on laptop"
            ),
            "{err}"
        );
    }

    #[test]
    fn a_prompt_assigning_another_login_than_the_herds_is_refused() {
        let config = Config::with(&[("h", &pushing("gh pr create --assignee carol"))]);

        let err = add_err(&config, &request("h", "push", &[]));

        assert!(err.contains("template push's prompt names carol"), "{err}");
    }

    #[test]
    fn a_prompt_running_gh_as_the_account_in_another_case_is_refused() {
        let config = Config::with(&[("h", &pushing("gh auth token --user SnueDev"))]);

        let err = add_err(&config, &request("h", "push", &[]));

        assert!(
            err.contains("template push's prompt names SnueDev"),
            "{err}"
        );
    }

    #[test]
    fn a_prompt_naming_the_resolved_account_me_or_a_placeholder_is_added() {
        let prompt = "GH_TOKEN=$(gh auth token --user snuedev) gh pr create --assignee @me, \
                      --assignee SnueDev, --assignee {requested_by} and --assignee {gh_account}.";
        let config = Config::with(&[("h", &pushing(prompt))]);

        add_ok(&config, &request("h", "push", &[]));
    }

    #[test]
    fn herds_on_a_joined_host_shows_the_account_its_members_act_as_here() {
        let config = Config::with(&[("h", &account_herd())]);
        let repo = tempfile::tempdir().unwrap();
        joined_with_repo(&config, repo.path(), "[gh_accounts]\nh = \"lapuser\"\n");

        let line = gh_account_line(&config.paths(), "h");

        assert_eq!(line.as_deref(), Some("  gh account: lapuser (this host)"));
    }

    #[test]
    fn herds_on_a_joined_host_without_an_entry_shows_the_herds_account_as_this_hosts() {
        let config = Config::with(&[("h", &account_herd())]);
        let repo = tempfile::tempdir().unwrap();
        joined_with_repo(&config, repo.path(), "");

        let line = gh_account_line(&config.paths(), "h");

        assert_eq!(line.as_deref(), Some("  gh account: snuedev (this host)"));
    }

    #[test]
    fn a_machine_not_joined_adds_without_asking_gh() {
        let config = Config::with(&[("h", &account_herd())]);
        let paths = Paths {
            gh_token: |_| Ok(None),
            ..config.paths()
        };

        add_with(&paths, &request("h", "grill", &["lh-1"])).unwrap();
    }

    #[test]
    fn a_machine_not_joined_keeps_the_herds_recorded_gh_account() {
        let config = Config::with(&[("h", &account_herd())]);
        let text = "[gh_accounts]\nh = \"lapuser\"\n";
        fs::write(config.path().join("config.toml"), text).unwrap();

        let (herdr, _, _) = add_ok(&config, &request("h", "grill", &["lh-1"]));

        assert_eq!(herdr.prompts()[0].1, "grill lh-1, push as snuedev");
    }

    #[test]
    fn a_hosts_repos_entry_overrides_the_herds_repo_with_its_own_home() {
        let config = Config::with(&[(
            "h",
            "repo = \"~/r\"\n[template.a]\nparams = []\nprompt = \"go\"\n",
        )]);
        let paths = config.paths();

        let default = resolve(&paths, &request("h", "a", &[])).unwrap();
        fs::write(
            config.path().join("config.toml"),
            "[repos]\nh = \"~/src/r\"\n",
        )
        .unwrap();
        let overridden = resolve(&paths, &request("h", "a", &[])).unwrap();

        assert_eq!(default.repo, PathBuf::from("/home/me/r"));
        assert_eq!(overridden.repo, PathBuf::from("/home/me/src/r"));
        assert_eq!(repo(&paths, "h").unwrap(), PathBuf::from("/home/me/src/r"));
    }

    #[test]
    fn a_lead_starts_in_the_hosts_own_repo_for_the_herd() {
        let config = Config::with(&[(
            "h",
            "repo = \"~/r\"\n[template.a]\nparams = []\nprompt = \"go\"\n[lead]\nprompt = \"lead\"\n",
        )]);
        let paths = config.paths();
        fs::write(
            config.path().join("config.toml"),
            "[repos]\nh = \"~/src/r\"\n",
        )
        .unwrap();

        let lead = lead_config(&paths, "h").unwrap();

        assert_eq!(lead.repo, PathBuf::from("/home/me/src/r"));
    }

    #[test]
    fn a_lead_runs_its_queue_and_its_members_checks_in_the_hosts_own_repo() {
        let config = Config::with(&[(
            "h",
            "repo = \"~/r\"\n[template.a]\nparams = []\nprompt = \"go\"\ndone = \"true\"\n\
             [queue]\ntemplate = \"a\"\nsource = \"true\"\nmax = 1\n",
        )]);
        let paths = config.paths();
        fs::write(
            config.path().join("config.toml"),
            "[repos]\nh = \"~/src/r\"\n",
        )
        .unwrap();

        let (checks, queue) = lead_checks(&paths, "h").unwrap();

        assert_eq!(checks.repo, PathBuf::from("/home/me/src/r"));
        assert_eq!(queue.unwrap().repo, PathBuf::from("/home/me/src/r"));
    }

    /// `h` recording snuedev, with a template `pr` whose merged check runs gh as `{gh_account}`.
    fn check_account_herd() -> String {
        format!(
            "repo = \"/r\"\n{ISSUE_AS_SNUEDEV}[template.pr]\nparams = []\nprompt = \"go\"\n\
             merged = \"GH_TOKEN=$(gh auth token --user {{gh_account}}) gh pr list --head {{name}}\"\n"
        )
    }

    fn merged_check(paths: &Paths) -> Result<String> {
        let (checks, _) = lead_checks(paths, "h").unwrap();
        checks.merged["pr"].render(&record(Some("h"), Some("pr"), false), &BTreeMap::new())
    }

    #[test]
    fn a_joined_hosts_check_runs_gh_as_its_own_account_for_the_herd() {
        let config = Config::with(&[("h", &check_account_herd())]);
        joined_laptop(&config, "[gh_accounts]\nh = \"lapuser\"\n");

        assert_eq!(
            merged_check(&config.paths()).unwrap(),
            "GH_TOKEN=$(gh auth token --user 'lapuser') gh pr list --head 'm'"
        );
    }

    #[test]
    fn the_herds_hosts_check_runs_gh_as_the_recorded_account() {
        let config = Config::with(&[("h", &check_account_herd())]);
        fs::write(
            config.path().join("config.toml"),
            "[gh_accounts]\nh = \"lapuser\"\n",
        )
        .unwrap();

        assert_eq!(
            merged_check(&config.paths()).unwrap(),
            "GH_TOKEN=$(gh auth token --user 'snuedev') gh pr list --head 'm'"
        );
    }

    #[test]
    fn a_herd_files_gh_account_is_the_recorded_account_before_any_checks_login() {
        let herd = "repo = \"/r\"\ngh_account = \"carol\"\n\
                    [template.a]\nparams = []\nprompt = \"go\"\n\
                    done = \"GH_TOKEN=$(gh auth token --user bob) gh pr list\"\n";
        let config = Config::with(&[("h", herd)]);

        assert_eq!(
            gh_account_line(&config.paths(), "h").as_deref(),
            Some("  gh account: carol")
        );
    }

    #[test]
    fn a_check_writing_gh_account_records_no_account_so_a_later_literal_one_does() {
        let herd = "repo = \"/r\"\n\
                    [template.a]\nparams = []\nprompt = \"go\"\n\
                    done = \"GH_TOKEN=$(gh auth token --user {gh_account}) gh pr list\"\n\
                    [template.b]\nparams = []\nprompt = \"go\"\n\
                    done = \"GH_TOKEN=$(gh auth token --user bob) gh pr list\"\n";
        let config = Config::with(&[("h", herd)]);

        assert_eq!(
            gh_account_line(&config.paths(), "h").as_deref(),
            Some("  gh account: bob")
        );
    }

    #[test]
    fn a_check_naming_gh_account_fails_to_render_where_no_account_fills_it() {
        let herd = "repo = \"/r\"\n[template.pr]\nparams = []\nprompt = \"go\"\n\
                    merged = \"gh pr list --author {gh_account}\"\n";
        let config = Config::with(&[("h", herd)]);
        joined_laptop(&config, "");

        let err = merged_check(&config.paths()).unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "{gh_account}: herd h records no gh account; \
             record it as `gh_account = \"<login>\"` in the herd file"
        );
    }

    #[test]
    fn a_joined_host_without_the_herds_repo_refuses_the_add() {
        let config = Config::with(&[(
            "h",
            "repo = \"/no/such/r\"\n[template.a]\nparams = []\nprompt = \"go\"\n",
        )]);
        joined_laptop(&config, "");

        let err = add_err(&config, &request("h", "a", &[]));

        assert!(
            err.ends_with(
                "h's repo /no/such/r isn't on laptop; clone it there or set [repos] h in config.toml"
            ),
            "{err}"
        );
    }

    #[test]
    fn the_default_name_is_the_template_then_the_params() {
        let herd = "repo = \"/r\"\n[template.pair]\nparams = [\"a\", \"b\"]\nprompt = \"go\"\n";
        let config = Config::with(&[("h", herd)]);
        let (_, _, name) = add_ok(&config, &request("h", "pair", &["x", "y"]));
        assert_eq!(name, "pair-x-y");
    }

    #[test]
    fn the_branch_renders_params_herd_and_name_into_a_worktree() {
        let root = tempfile::tempdir().unwrap();
        let repo = crate::worktree::testing::repo_with_origin(root.path());
        let herd = format!(
            "repo = {:?}\n[template.pr]\nparams = [\"n\"]\nname = \"z-{{n}}\"\n\
             branch = \"{{herd}}/{{name}}/{{n}}\"\nprompt = \"on {{branch}} in {{worktree}}\"\n",
            repo.display().to_string()
        );
        let config = Config::with(&[("prs", &herd)]);
        let (herdr, ledger, _) = add_ok(&config, &request("prs", "pr", &["7"]));
        let wt = root.path().join("proj/worktrees/prs-z-7-7");
        assert_eq!(herdr.tabs()[0].cwd, wt);
        assert_eq!(
            herdr.prompts()[0].1,
            format!("on prs/z-7/7 in {}", wt.display())
        );
        assert_eq!(ledger.0["z-7"].worktree, Some(wt));
    }

    fn detached_herd(repo: &Path) -> String {
        format!(
            "repo = {:?}\n[template.pr]\nparams = [\"n\"]\nname = \"z-{{n}}\"\n\
             worktree = \"{{herd}}-review-{{name}}\"\nprompt = \"on [{{branch}}] in {{worktree}}\"\n",
            repo.display().to_string()
        )
    }

    #[test]
    fn a_worktree_pattern_adds_a_member_in_its_own_trusted_clone_at_origins_default_branch() {
        let root = tempfile::tempdir().unwrap();
        let repo = crate::worktree::testing::repo_with_origin(root.path());
        let config = Config::with(&[("prs", &detached_herd(&repo))]);
        let branches_before = crate::worktree::testing::branches(&repo);

        let (herdr, ledger, _) = add_ok(&config, &request("prs", "pr", &["7"]));

        let wt = root.path().join("proj/worktrees/prs-review-z-7");
        assert_eq!(herdr.tabs()[0].cwd, wt);
        assert_eq!(herdr.prompts()[0].1, format!("on [] in {}", wt.display()));
        assert_eq!(ledger.0["z-7"].worktree, Some(wt.clone()));
        assert_eq!(ledger.0["z-7"].branch.as_deref(), Some(""));
        assert_eq!(crate::worktree::testing::current_branch(&wt), "");
        assert_eq!(
            crate::worktree::testing::head(&wt),
            crate::worktree::testing::head_of(&repo, "origin/main")
        );
        assert_eq!(crate::worktree::testing::branches(&repo), branches_before);
        assert!(wt.join(".git").is_dir(), "{} isn't a clone", wt.display());
        assert!(!crate::worktree::testing::worktree_list(&repo).contains("prs-review-z-7"));
        let claude: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&config.paths().claude_json).unwrap())
                .unwrap();
        let key = wt.canonicalize().unwrap();
        assert_eq!(
            claude["projects"][key.to_str().unwrap()]["hasTrustDialogAccepted"],
            true
        );
    }

    #[test]
    fn a_sandboxed_detached_member_asks_origin_for_its_worktree_once() {
        let one_ensure = {
            let root = tempfile::tempdir().unwrap();
            let repo = crate::worktree::testing::repo_with_origin(root.path());
            let calls = crate::worktree::testing::count_origin_calls(root.path(), &repo);
            crate::worktree::ensure_detached_clone(&repo, "x").unwrap();
            calls()
        };
        let root = tempfile::tempdir().unwrap();
        let repo = crate::worktree::testing::repo_with_origin(root.path());
        let calls = crate::worktree::testing::count_origin_calls(root.path(), &repo);
        let herd = detached_herd(&repo) + "[worker]\nsandbox = \"require\"\n";
        let config = Config::with(&[("prs", &herd)]);

        add_ok(&config, &request("prs", "pr", &["7"]));

        assert_eq!(calls(), one_ensure);
    }

    #[test]
    fn a_detached_member_starts_at_origins_current_default_not_a_stale_origin_head() {
        let root = tempfile::tempdir().unwrap();
        let repo = crate::worktree::testing::repo_with_origin(root.path());
        crate::worktree::testing::move_origin_default(root.path(), "staging");
        let config = Config::with(&[("prs", &detached_herd(&repo))]);

        add_ok(&config, &request("prs", "pr", &["7"]));

        let wt = root.path().join("proj/worktrees/prs-review-z-7");
        assert_eq!(
            crate::worktree::testing::head(&wt),
            crate::worktree::testing::head_of(&repo, "origin/staging")
        );
    }

    #[test]
    fn a_detached_member_reuses_an_existing_worktree_at_its_path() {
        let root = tempfile::tempdir().unwrap();
        let repo = crate::worktree::testing::repo_with_origin(root.path());
        let config = Config::with(&[("prs", &detached_herd(&repo))]);
        let (_, _, _) = add_ok(&config, &request("prs", "pr", &["7"]));
        let wt = root.path().join("proj/worktrees/prs-review-z-7");
        fs::write(wt.join("work.txt"), "keep").unwrap();

        let herdr = herdr();
        let mut ledger = MemLedger::default();
        add(
            &herdr,
            &mut ledger,
            &config.paths().locks(),
            &crate::report::FileMailboxes::in_state(config.paths().state_dir()),
            &config.paths(),
            &request("prs", "pr", &["7"]),
            Some("w1"),
        )
        .unwrap();

        assert_eq!(herdr.tabs()[0].cwd, wt);
        assert_eq!(fs::read_to_string(wt.join("work.txt")).unwrap(), "keep");
    }

    #[test]
    fn dry_run_of_a_detached_member_shows_no_branch_and_creates_nothing() {
        let root = tempfile::tempdir().unwrap();
        let repo = crate::worktree::testing::repo_with_origin(root.path());
        let config = Config::with(&[("prs", &detached_herd(&repo))]);

        let report = dry_run(
            &herdr(),
            &config.paths(),
            &request("prs", "pr", &["7"]),
            Some("w1"),
        )
        .unwrap();

        let wt = root.path().join("proj/worktrees/prs-review-z-7");
        assert!(
            report.starts_with(&format!(
                "name z-7\nbranch none\nworktree {}\n",
                wt.display()
            )),
            "{report}"
        );
        assert!(report.ends_with(&format!("on [] in {}", wt.display())));
        assert!(!root.path().join("proj/worktrees").exists());
    }

    #[test]
    fn unknown_placeholders_fail_before_anything_is_created() {
        let root = tempfile::tempdir().unwrap();
        let repo = crate::worktree::testing::repo_with_origin(root.path());
        for (name, branch, prompt, message) in [
            (
                "z-{nmber}",
                "b",
                "go",
                "template pr: name: unknown placeholder {nmber}",
            ),
            (
                "z-{pane}",
                "b",
                "go",
                "template pr: name: unknown placeholder {pane}",
            ),
            (
                "z",
                "b-{worktree}",
                "go",
                "template pr: branch: unknown placeholder {worktree}",
            ),
            (
                "z",
                "b",
                "hi {nmber}",
                "template pr: prompt: unknown placeholder {nmber}",
            ),
        ] {
            let herd = format!(
                "repo = {:?}\n[template.pr]\nparams = [\"number\"]\n\
                 name = {name:?}\nbranch = {branch:?}\nprompt = {prompt:?}\n",
                repo.display().to_string()
            );
            let config = Config::with(&[("prs", &herd)]);
            let err = add_err(&config, &request("prs", "pr", &["1"]));
            assert_eq!(err, message, "{herd}");
            assert!(!root.path().join("proj/worktrees").exists());
        }
    }

    #[test]
    fn a_leading_tilde_in_repo_is_the_home_directory() {
        let herd = "repo = \"~/src/repo\"\n[template.t]\nparams = []\nprompt = \"go\"\n";
        let config = Config::with(&[("h", herd)]);
        let (herdr, ledger, _) = add_ok(&config, &request("h", "t", &[]));
        assert_eq!(herdr.tabs()[0].cwd, PathBuf::from("/home/me/src/repo"));
        assert_eq!(ledger.0["t"].repo, PathBuf::from("/home/me/src/repo"));
    }

    #[test]
    fn prompt_file_is_read_relative_to_the_herd_file_and_rendered() {
        let herd = "repo = \"/r\"\n[template.t]\nparams = [\"n\"]\nprompt_file = \"t.md\"\n";
        let config = Config::with(&[("h", herd)]);
        fs::write(config.path().join("herds/t.md"), "{name} takes {n}\n").unwrap();
        let (herdr, _, _) = add_ok(&config, &request("h", "t", &["5"]));
        assert_eq!(herdr.prompts()[0].1, "t-5 takes 5\n");
    }

    #[test]
    fn a_missing_prompt_file_fails_before_anything_is_created() {
        let herd = "repo = \"/r\"\n[template.t]\nparams = []\nprompt_file = \"t.md\"\n";
        let config = Config::with(&[("h", herd)]);
        let err = add_err(&config, &request("h", "t", &[]));
        let path = config.path().join("herds/t.md");
        assert!(
            err.starts_with(&format!(
                "template t: prompt_file: read {}: ",
                path.display()
            )),
            "{err}"
        );
    }

    #[test]
    fn an_empty_prompt_fails_before_anything_is_created() {
        for prompt in ["prompt = \" \\n\"", "prompt_file = \"t.md\""] {
            let herd = format!("repo = \"/src/repo\"\n[template.t]\nparams = []\n{prompt}\n");
            let config = Config::with(&[("h", &herd)]);
            let path = config.path().join("herds/t.md");
            fs::write(&path, "\n").unwrap();
            // A clash on the name would surface if herdr were asked first.
            let herdr = herdr().with_agent("t");
            let mut ledger = MemLedger::default();
            let req = request("h", "t", &[]);
            let err = add(
                &herdr,
                &mut ledger,
                &config.paths().locks(),
                &crate::report::FileMailboxes::in_state(config.paths().state_dir()),
                &config.paths(),
                &req,
                Some("w1"),
            )
            .unwrap_err();
            let source = if prompt.starts_with("prompt_file") {
                format!("prompt_file {}", path.display())
            } else {
                "prompt".into()
            };
            assert_eq!(format!("{err:#}"), format!("template t: {source} is empty"));
            assert!(herdr.tabs().is_empty());
            assert!(ledger.0.is_empty());
        }
    }

    #[test]
    fn claude_args_are_the_herds_then_the_templates_then_the_command_lines() {
        let config = Config::with(&[("prs", PR_HERD)]);
        let req = AddRequest {
            claude_args: vec!["--verbose".into()],
            ..request("prs", "pr", &["1"])
        };
        let (herdr, ledger, _) = add_ok(&config, &req);
        let expected = ["--permission-mode", "auto", "--model", "opus", "--verbose"];
        assert_eq!(herdr.started()[0].args, expected);
        assert_eq!(ledger.0["zpr-1"].claude_args, expected);
    }

    #[test]
    fn the_workspace_is_the_herds_label_or_else_the_current_one() {
        let labeled = PR_HERD.replace(
            "args = [\"--permission",
            "workspace = \"my-app\"\nargs = [\"--permission",
        );
        let config = Config::with(&[("prs", PR_HERD), ("zag", &labeled)]);
        let (herdr, _, _) = add_ok(&config, &request("prs", "pr", &["1"]));
        assert_eq!(herdr.tabs()[0].workspace_id, "w1");
        let (herdr, ledger, _) = add_ok(&config, &request("zag", "pr", &["1"]));
        assert_eq!(herdr.tabs()[0].workspace_id, "w2");
        assert_eq!(ledger.0["zpr-1"].workspace_label.as_deref(), Some("my-app"));
    }

    #[test]
    fn a_workspace_label_matching_no_workspace_fails_before_anything_is_created() {
        let herd = PR_HERD.replace(
            "args = [\"--permission",
            "workspace = \"nope\"\nargs = [\"--permission",
        );
        let config = Config::with(&[("prs", &herd)]);
        let err = add_err(&config, &request("prs", "pr", &["1"]));
        assert_eq!(err, "workspace: no workspace labeled \"nope\"");
    }

    #[test]
    fn spawns_checks_still_apply_to_members() {
        let config = Config::with(&[("prs", PR_HERD)]);
        let herdr = herdr().with_agent("zpr-1");
        let mut ledger = MemLedger::default();
        let err = add(
            &herdr,
            &mut ledger,
            &config.paths().locks(),
            &crate::report::FileMailboxes::in_state(config.paths().state_dir()),
            &config.paths(),
            &request("prs", "pr", &["1"]),
            Some("w1"),
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("already a live agent"),
            "{err:#}"
        );
        assert!(herdr.tabs().is_empty());

        let err = add_err(&config, &request("prs", "pr", &["Bad"]));
        assert!(err.starts_with("name: "), "{err}");
    }

    #[test]
    fn a_member_blocked_at_startup_exits_3_and_a_failed_start_closes_its_tab() {
        use crate::herdr::fake::Startup;
        let config = Config::with(&[("prs", PR_HERD)]);
        let mut herdr = herdr();
        herdr.startup = Startup::BlockedForever;
        let mut ledger = MemLedger::default();
        let Added { name, spawned, .. } = add(
            &herdr,
            &mut ledger,
            &config.paths().locks(),
            &crate::report::FileMailboxes::in_state(config.paths().state_dir()),
            &config.paths(),
            &request("prs", "pr", &["1"]),
            Some("w1"),
        )
        .unwrap();
        assert_eq!(spawned.report(&name).1, 3);
        assert!(!ledger.0["zpr-1"].prompt_sent);

        let mut herdr = self::herdr();
        herdr.startup = Startup::Fails;
        let mut ledger = MemLedger::default();
        let err = add(
            &herdr,
            &mut ledger,
            &config.paths().locks(),
            &crate::report::FileMailboxes::in_state(config.paths().state_dir()),
            &config.paths(),
            &request("prs", "pr", &["1"]),
            Some("w1"),
        )
        .unwrap_err();
        assert!(format!("{err:#}").starts_with("start: "), "{err:#}");
        assert!(herdr.tabs().is_empty());
        assert!(ledger.0.is_empty());
    }

    #[test]
    fn dry_run_prints_the_resolved_member_and_creates_nothing() {
        let root = tempfile::tempdir().unwrap();
        let repo = crate::worktree::testing::repo_with_origin(root.path());
        let herd = format!(
            "repo = {:?}\nworkspace = \"my-app\"\nargs = [\"--model\", \"opus\"]\n\
             [template.pr]\nparams = [\"n\"]\nname = \"z-{{n}}\"\nbranch = \"pr-{{n}}\"\n\
             prompt = \"{{name}} on {{branch}} in {{worktree}}, pane {{pane}}\"\n",
            repo.display().to_string()
        );
        let config = Config::with(&[("prs", &herd)]);
        let herdr = herdr();
        let req = AddRequest {
            claude_args: vec!["--add-dir".into(), "/tmp/a b".into()],
            ..request("prs", "pr", &["7"])
        };

        let report = dry_run(&herdr, &config.paths(), &req, Some("w1")).unwrap();

        let wt = root.path().join("proj/worktrees/pr-7");
        assert_eq!(
            report,
            format!(
                "name z-7\nbranch pr-7\nworktree {wt}\nworkspace my-app\n\
                 args --model opus --add-dir \"/tmp/a b\"\nprompt\n\
                 z-7 on pr-7 in {wt}, pane {{pane}}",
                wt = wt.display()
            )
        );
        assert!(herdr.tabs().is_empty());
        assert!(herdr.started().is_empty());
        assert!(herdr.prompts().is_empty());
        assert!(!root.path().join("proj/worktrees").exists());
    }

    #[test]
    fn dry_run_without_a_branch_runs_in_the_repo_and_still_checks_the_workspace() {
        let config = Config::with(&[("prs", PR_HERD)]);
        let report = dry_run(
            &herdr(),
            &config.paths(),
            &request("prs", "pr", &["1"]),
            Some("w1"),
        )
        .unwrap();
        assert!(
            report.starts_with("name zpr-1\nbranch none\nworktree none\nworkspace loopherd\n"),
            "{report}"
        );
        let err = dry_run(
            &herdr(),
            &config.paths(),
            &request("prs", "pr", &["1"]),
            None,
        )
        .unwrap_err();
        assert!(format!("{err:#}").starts_with("workspace: "), "{err:#}");
    }

    #[test]
    fn herds_shows_each_herds_shepherd_and_whether_it_is_live_asking_once_per_name() {
        let config = Config::with(&[
            ("cards", "repo = \"/r\"\n"),
            ("caelum", "repo = \"/c\"\nshepherd = \"caelum\"\n"),
            ("docs", "repo = \"/d\"\n"),
            ("wise", "repo = \"/w\"\nshepherd = \"wise\"\n"),
        ]);
        let asked = std::cell::RefCell::new(Vec::new());
        let holder = |name: &str| {
            asked.borrow_mut().push(name.to_string());
            match name {
                "shepherd" => Ok(Some("w8:p5".into())),
                "shepherd-wise" => anyhow::bail!("herdr server not running"),
                _ => Ok(None),
            }
        };

        let paused = crate::pause::FilePaused::new(&config.paths().paused);
        let (report, code) =
            super::herds(&config.paths(), &paused, &config.settings(), &holder).unwrap();

        let shepherds: Vec<&str> = report.lines().filter(|l| l.contains("shepherd")).collect();
        assert_eq!(
            shepherds,
            [
                "  shepherd shepherd-caelum, not live",
                "  shepherd shepherd, live in w8:p5",
                "  shepherd shepherd, live in w8:p5",
                "  shepherd shepherd-wise, liveness unknown: herdr server not running",
            ]
        );
        assert_eq!(code, 0);
        assert_eq!(
            *asked.borrow(),
            ["shepherd-caelum", "shepherd", "shepherd-wise"]
        );
    }

    #[test]
    fn herds_lists_each_herd_with_a_usage_line_per_template_sorted_by_name() {
        let issues = "repo = \"~/src/z\"\nworkspace = \"my-app\"\n\
                      [template.issue]\nparams = [\"key\", \"slug\"]\nprompt = \"go\"\n\
                      [template.chat]\nparams = []\nprompt = \"go\"\n";
        let config = Config::with(&[("zissues", issues), ("prs", PR_HERD)]);

        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();

        assert_eq!(
            report,
            "prs  repo /src/repo  workspace (current)  paused no  stalled after 30m\n  shepherd shepherd, not live\n\
             \x20 loopherd add prs pr <number>\n\
             zissues  repo ~/src/z  workspace my-app  paused no  stalled after 30m\n  shepherd shepherd, not live\n\
             \x20 loopherd add zissues chat\n\
             \x20 loopherd add zissues issue <key> <slug>"
        );
        assert_eq!(code, 0);
    }

    #[test]
    fn herds_flags_a_keeper_no_one_is_and_a_removed_one_but_not_a_present_one() {
        let kept_by = |keeper: &str| format!("repo = \"/r\"\nkeeper = \"{keeper}\"\n");
        let config = Config::with(&[
            ("alpha", &kept_by("dave")),
            ("beta", &kept_by("carol")),
            ("gamma", &kept_by("bob")),
            ("delta", "repo = \"/r\"\n"),
        ]);
        let trust = crate::serve::Trust::at(config.paths().config_dir().join("authority"));
        trust.adopt().unwrap();
        for name in ["bob", "carol"] {
            trust
                .issue(std::time::SystemTime::now(), Some(name))
                .unwrap();
        }
        trust.remove_person("carol", &[]).unwrap().unwrap();

        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();

        let flagged: Vec<&str> = report.lines().filter(|l| l.contains("keeper")).collect();
        assert_eq!(
            flagged,
            [
                "  warning: keeper dave is no one on this authority; the owner's shepherd keeps it \
                 until the herd file names someone in `loopherd authority people`",
                "  warning: keeper carol was removed; the owner's shepherd keeps it \
                 until the herd file names someone in `loopherd authority people`",
                "  keeper bob",
            ]
        );
        assert_eq!(code, 0);
    }

    #[test]
    fn herds_shows_max_waiting_beside_max_when_set() {
        let queued = format!(
            "{PR_HERD}[queue]\ntemplate = \"pr\"\nsource = \"echo 1\"\nmax = 3\nmax_waiting = 2\n"
        );
        let config = Config::with(&[("prs", &queued)]);

        let (report, _) = herds(&config.paths(), &config.settings()).unwrap();

        assert!(
            report.contains("  loopherd feed prs  (template pr, max 3, max_waiting 2, low_at 6)"),
            "{report}"
        );
    }

    #[test]
    fn herds_lists_a_herds_after_merge_and_warns_of_templates_with_no_merged_check() {
        let herd = "repo = \"/r\"\nafter_merge = [\"git pull --ff-only\", \"scripts/install\"]\n\
                    [template.card]\nparams = []\nprompt = \"go\"\nmerged = \"exit 0\"\n\
                    [template.chat]\nparams = []\nprompt = \"go\"\n";
        let config = Config::with(&[("prs", herd)]);

        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();

        let lines: Vec<&str> = report.lines().skip(4).collect();
        assert_eq!(
            lines,
            [
                "  after_merge: git pull --ff-only; scripts/install",
                "  warning: template chat has no merged check, so after_merge never runs for its members",
            ]
        );
        assert_eq!(code, 0);
    }

    #[test]
    fn herds_doesnt_warn_of_a_slotless_template_with_no_done_lacking_a_merged_check() {
        let herd = "repo = \"/r\"\nafter_merge = [\"scripts/install\"]\n\
                    [template.groom]\nparams = []\nslot = false\nprompt = \"go\"\n\
                    [template.side]\nparams = []\nslot = false\ndone = \"true\"\nprompt = \"go\"\n";
        let config = Config::with(&[("prs", herd)]);

        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();

        assert!(
            !report.contains("template groom has no merged check"),
            "{report}"
        );
        assert!(
            report.contains("template side has no merged check"),
            "{report}"
        );
        assert_eq!(code, 0);
    }

    #[test]
    fn herds_marks_an_attended_template_and_warns_when_its_queue_lists_it() {
        let herd = "repo = \"/r\"\n\
                    [queue]\ntemplates = [\"card\", \"grill\"]\nsource = \"true\"\nmax = 2\n\
                    [template.card]\nparams = [\"key\"]\nprompt = \"go\"\n\
                    [template.grill]\nparams = [\"key\"]\nprompt = \"go\"\nattended = true\n";
        let config = Config::with(&[("prs", herd)]);

        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();

        let lines: Vec<&str> = report.lines().skip(2).collect();
        assert_eq!(
            lines,
            [
                "  loopherd add prs card <key>",
                "  loopherd add prs grill <key>  (attended)",
                "  loopherd feed prs  (templates card, grill, max 2, low_at 4)",
                "  warning: template grill is attended, so feed never spawns it from [queue] templates",
            ]
        );
        assert_eq!(code, 0);
    }

    #[test]
    fn herds_marks_a_slot_false_template_and_warns_when_its_queue_lists_it() {
        let herd = "repo = \"/r\"\n\
                    [queue]\ntemplates = [\"card\", \"groom\"]\nsource = \"true\"\nmax = 2\n\
                    [template.card]\nparams = [\"key\"]\nprompt = \"go\"\n\
                    [template.groom]\nparams = []\nprompt = \"go\"\nslot = false\n";
        let config = Config::with(&[("prs", herd)]);

        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();

        let lines: Vec<&str> = report.lines().skip(2).collect();
        assert_eq!(
            lines,
            [
                "  loopherd add prs card <key>",
                "  loopherd add prs groom  (no slot)",
                "  loopherd feed prs  (templates card, groom, max 2, low_at 4)",
                "  warning: template groom has slot = false, so feed never spawns it from [queue] templates",
            ]
        );
        assert_eq!(code, 0);
    }

    #[test]
    fn herds_shows_an_unreadable_pause_as_paused_with_its_time_unknown() {
        let config = Config::with(&[("prs", "repo = \"/r\"\n")]);
        fs::create_dir(config.path().join("paused")).unwrap();
        fs::write(config.path().join("paused/prs"), "").unwrap();

        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();

        let lines: Vec<&str> = report.lines().collect();
        assert_eq!(
            lines[0],
            "prs  repo /r  workspace (current)  paused (time unknown)  stalled after 30m"
        );
        assert_eq!(lines[1], "  shepherd shepherd, not live");
        let warning = "  warning: prs's pause is unreadable, counted as paused: parse ";
        assert!(lines[2].starts_with(warning), "{report}");
        assert_eq!(lines.len(), 3, "{report}");
        assert_eq!(code, 0);
    }

    #[test]
    fn herds_shows_a_herds_stalled_after_and_rejects_one_below_a_minute() {
        let config = Config::with(&[
            ("a", "repo = \"/r\"\nstalled_after = 45\n"),
            ("b", "repo = \"/r\"\nstalled_after = 0\n"),
            ("c", "repo = \"/r\"\nstalled_after = -5\n"),
        ]);

        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();

        let report = report.replace(&config.path().display().to_string(), "CONFIG");
        assert_eq!(
            report.lines().collect::<Vec<_>>(),
            [
                "a  repo /r  workspace (current)  paused no  stalled after 45m",
                "  shepherd shepherd, not live",
                "invalid b.toml: stalled_after must be at least 1 minute, got 0",
                "  shepherd shepherd, not live",
                "invalid c.toml: stalled_after must be at least 1 minute, got -5",
                "  shepherd shepherd, not live",
            ]
        );
        assert_eq!(code, 1);
    }

    #[test]
    fn lock_wait_timeout_is_hours_defaulting_to_24_and_below_1_is_invalid() {
        let config = Config::with(&[
            ("a", "repo = \"/r\"\nlock_wait_timeout = 2\n"),
            ("b", "repo = \"/r\"\nlock_wait_timeout = 0\n"),
            ("c", "repo = \"/r\"\n"),
        ]);

        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();

        assert_eq!(
            report.lines().nth(2),
            Some("invalid b.toml: lock_wait_timeout must be at least 1 hour, got 0")
        );
        assert_eq!(code, 1);
        let hours = |h: u64| Duration::from_secs(h * 60 * 60);
        assert_eq!(lock_wait_timeout(&config.paths(), "a"), (hours(2), None));
        assert_eq!(lock_wait_timeout(&config.paths(), "c"), (hours(24), None));
        let (timeout, why) = lock_wait_timeout(&config.paths(), "b");
        assert_eq!(timeout, hours(24));
        assert!(
            why.unwrap().starts_with(
                "warning: b's lock_wait_timeout is unreadable, using the default 24h: "
            )
        );
    }

    #[test]
    fn stalled_after_reads_past_an_unrelated_invalid_value() {
        let both_prompts = "[lead]\nprompt = \"go\"\nprompt_file = \"go.md\"\n";
        let config = Config::with(&[
            (
                "a",
                &format!("repo = \"/r\"\nstalled_after = 5\n{both_prompts}"),
            ),
            ("b", "repo = \"/r\"\nstalled_after = 0\n"),
        ]);

        assert!(load(&config.paths(), "a").is_err());
        assert_eq!(
            stalled_after(&config.paths(), "a"),
            (Duration::from_secs(5 * 60), None)
        );
        let (after, why) = stalled_after(&config.paths(), "b");
        assert_eq!(after, crate::stall::DEFAULT_AFTER);
        let why = why.unwrap();
        assert!(
            why.starts_with("warning: b's stalled_after is unreadable, using the default 30m: ")
        );
        assert!(why.contains("at least 1 minute"), "{why}");
    }

    #[test]
    fn stalled_after_says_why_a_structural_error_falls_back_but_not_a_missing_file() {
        let config = Config::with(&[
            (
                "typo",
                "repo = \"/r\"\nstalled_after = 5\nafter_merg = \"x\"\n",
            ),
            ("typed", "repo = \"/r\"\nstalled_after = \"5\"\n"),
        ]);

        for herd in ["typo", "typed"] {
            let (after, why) = stalled_after(&config.paths(), herd);
            assert_eq!(after, crate::stall::DEFAULT_AFTER);
            let why = why.unwrap();
            let start =
                format!("warning: {herd}'s stalled_after is unreadable, using the default 30m: ");
            assert!(why.starts_with(&start), "{why}");
        }
        assert_eq!(
            stalled_after(&config.paths(), "gone"),
            (crate::stall::DEFAULT_AFTER, None)
        );
    }

    #[test]
    fn stalled_after_gives_the_default_without_a_warning_for_a_herd_no_definitions_hold() {
        let config = Config::with(&[]);
        let paths = Paths {
            definitions: std::sync::Arc::new(crate::authority::NoHerds),
            ..config.paths()
        };
        assert_eq!(
            stalled_after(&paths, "gone"),
            (crate::stall::DEFAULT_AFTER, None)
        );
    }

    #[test]
    fn stalled_after_warns_on_a_herd_file_it_cannot_reach() {
        use std::os::unix::fs::PermissionsExt;
        let config = Config::with(&[]);
        let herds = config.path().join("herds");
        std::os::unix::fs::symlink(herds.join("nowhere.toml"), herds.join("dangling.toml"))
            .unwrap();
        let (after, why) = stalled_after(&config.paths(), "dangling");
        assert_eq!(after, crate::stall::DEFAULT_AFTER);
        let why = why.expect("a dangling herd file warns");
        assert!(
            why.starts_with("warning: dangling's stalled_after is unreadable"),
            "{why}"
        );

        fs::set_permissions(&herds, fs::Permissions::from_mode(0o000)).unwrap();
        let locked = stalled_after(&config.paths(), "locked");
        fs::set_permissions(&herds, fs::Permissions::from_mode(0o755)).unwrap();
        let why = locked.1.expect("an unsearchable herds dir warns");
        assert!(
            why.starts_with("warning: locked's stalled_after is unreadable"),
            "{why}"
        );
    }

    #[test]
    fn herds_sorts_by_herd_name_not_file_name() {
        let config = Config::with(&[("prs-old", PR_HERD), ("prs", PR_HERD)]);
        let (report, _) = herds(&config.paths(), &config.settings()).unwrap();
        let headers: Vec<&str> = report.lines().filter(|l| !l.starts_with(' ')).collect();
        assert_eq!(
            headers[0],
            "prs  repo /src/repo  workspace (current)  paused no  stalled after 30m"
        );
        assert!(headers[1].starts_with("prs-old  "), "{report}");
    }

    #[test]
    fn herds_reports_invalid_files_lists_the_rest_and_exits_1() {
        let config = Config::with(&[
            ("a-broken", "repo = "),
            ("prs", PR_HERD),
            ("z-bad", "repo = \"/r\"\n[template.t]\nparams = []\n"),
        ]);

        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();

        let lines: Vec<&str> = report.lines().collect();
        assert!(
            lines[0].starts_with("invalid a-broken.toml: TOML parse error"),
            "{report}"
        );
        assert!(!lines[0].contains(&config.path().display().to_string()));
        assert_eq!(
            lines[lines.len() - 5..],
            [
                "prs  repo /src/repo  workspace (current)  paused no  stalled after 30m",
                "  shepherd shepherd, not live",
                "  loopherd add prs pr <number>",
                "invalid z-bad.toml: template t: set one of prompt and prompt_file",
                "  shepherd shepherd, not live",
            ]
        );
        assert_eq!(code, 1);
    }

    #[test]
    fn herds_shows_an_invalid_files_shepherd_while_it_can_be_read() {
        let config = Config::with(&[
            (
                "a",
                "repo = \"/r\"\nshepherd = \"caelum\"\nstalled_after = 0\n",
            ),
            ("b", "repo = \"/r\"\nshepherd = 3\n"),
        ]);

        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();

        let shepherds: Vec<&str> = report
            .lines()
            .filter(|l| l.starts_with("  shepherd "))
            .collect();
        assert_eq!(
            shepherds,
            ["  shepherd shepherd-caelum, not live"],
            "{report}"
        );
        assert!(report.starts_with("invalid a.toml: "), "{report}");
        assert_eq!(code, 1);
    }

    fn herd_on(repo: &str, default: &str) -> String {
        format!("repo = {repo:?}\n{default}\n[template.t]\nparams = []\nprompt = \"go\"\n")
    }

    #[test]
    fn herds_accepts_one_default_per_repo_or_none() {
        let config = Config::with(&[
            ("a", &herd_on("/r", "default = true")),
            ("b", &herd_on("/r", "default = false")),
            ("c", &herd_on("/r", "")),
            ("d", &herd_on("/other", "")),
        ]);

        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();

        assert!(!report.contains("default"), "{report}");
        assert_eq!(code, 0, "{report}");
    }

    #[test]
    fn two_default_herds_created_at_once_on_one_repo_leave_only_one() {
        for round in 0..20 {
            let config = Config::with(&[]);
            let paths = config.paths();
            let start = std::sync::Barrier::new(2);
            let create_default = |herd: &str| {
                start.wait();
                create(&paths, herd, &herd_on("/r", "default = true"), &[], &|| {
                    Ok(())
                })
                .map(|_| ())
            };

            let (a, b) = std::thread::scope(|threads| {
                let a = threads.spawn(|| create_default("a"));
                let b = threads.spawn(|| create_default("b"));
                (a.join().unwrap(), b.join().unwrap())
            });

            let (winner, refused) = match (a, b) {
                (Ok(()), Err(refused)) => ("a", refused),
                (Err(refused), Ok(())) => ("b", refused),
                both => panic!("round {round}: {both:?}"),
            };
            let refused = format!("{refused:#}");
            assert!(
                refused.contains(&format!(
                    "default: herd {winner} also sets default = true for repo /r"
                )),
                "{refused}"
            );
            assert_eq!(paths.definitions.names().unwrap(), [winner]);
        }
    }

    #[test]
    fn a_refused_second_default_herd_leaves_none_of_its_prompts() {
        let config = Config::with(&[("a", &herd_on("/r", "default = true"))]);
        let paths = config.paths();
        let prompt = Path::new("b-lead.md");

        let refused = create(
            &paths,
            "b",
            &herd_on("/r", "default = true"),
            &[(prompt, "lead\n")],
            &|| Ok(()),
        );

        assert!(refused.is_err());
        assert!(!paths.definitions.has_prompt(prompt));
        create(&paths, "b", &herd_on("/r", "default = false"), &[], &|| {
            Ok(())
        })
        .unwrap();
        create(
            &paths,
            "c",
            &herd_on("/other", "default = true"),
            &[],
            &|| Ok(()),
        )
        .unwrap();
    }

    #[test]
    fn herds_reports_a_non_boolean_default_as_invalid() {
        let config = Config::with(&[("a", &herd_on("/r", "default = \"yes\""))]);

        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();

        assert!(report.starts_with("invalid a.toml: "), "{report}");
        assert!(report.contains("default"), "{report}");
        assert_eq!(code, 1);
    }

    #[test]
    fn herds_reports_each_of_two_defaults_on_one_repo_naming_the_other() {
        let config = Config::with(&[
            ("a", &herd_on("/home/me/r", "default = true")),
            ("b", &herd_on("~/r", "default = true")),
            ("c", &herd_on("/other", "default = true")),
        ]);

        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();

        let invalid: Vec<&str> = report
            .lines()
            .filter(|l| l.starts_with("invalid"))
            .collect();
        assert_eq!(
            invalid,
            [
                "invalid a.toml: default: herd b also sets default = true for repo /home/me/r",
                "invalid b.toml: default: herd a also sets default = true for repo ~/r",
            ]
        );
        assert!(report.contains("\nc  repo /other"), "{report}");
        assert_eq!(code, 1);
    }

    #[test]
    fn herds_names_every_other_default_on_the_repo() {
        let config = Config::with(&[
            ("a", &herd_on("/r", "default = true")),
            ("b", &herd_on("/r", "default = true")),
            ("c", &herd_on("/r", "default = true")),
        ]);

        let (report, _) = herds(&config.paths(), &config.settings()).unwrap();

        assert!(
            report.contains(
                "invalid a.toml: default: herds b, c also set default = true for repo /r"
            ),
            "{report}"
        );
    }

    fn herds_line(template: &str, files: &[(&str, &str)]) -> (String, i32) {
        let herd = format!("repo = \"/r\"\n[template.t]\nparams = [\"n\"]\n{template}\n");
        let config = Config::with(&[("h", &herd)]);
        for (name, text) in files {
            fs::write(config.path().join("herds").join(name), text).unwrap();
        }
        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();
        let report = report.replace(&config.path().display().to_string(), "CONFIG");
        (report, code)
    }

    #[test]
    fn herds_reports_templates_add_would_reject() {
        for (template, files, message) in [
            (
                "name = \"z-{nmber}\"\nprompt = \"go\"",
                &[][..],
                "name: unknown placeholder {nmber}",
            ),
            (
                "name = \"z-{pane}\"\nprompt = \"go\"",
                &[],
                "name: unknown placeholder {pane}",
            ),
            (
                "branch = \"b-{worktree}\"\nprompt = \"go\"",
                &[],
                "branch: unknown placeholder {worktree}",
            ),
            (
                "worktree = \"w-{branch}\"\nprompt = \"go\"",
                &[],
                "worktree: unknown placeholder {branch}",
            ),
            (
                "branch = \"b\"\nworktree = \"w\"\nprompt = \"go\"",
                &[],
                "set one of branch and worktree, not both",
            ),
            (
                "branch = \"b-{n\"\nprompt = \"go\"",
                &[],
                "branch: unclosed placeholder {n",
            ),
            (
                "prompt = \"hi {nmber}\"",
                &[],
                "prompt: unknown placeholder {nmber}",
            ),
            (
                "prompt_file = \"t.md\"",
                &[("t.md", "{n} in {wrktree}\n")],
                "prompt_file CONFIG/herds/t.md: unknown placeholder {wrktree}",
            ),
            (
                "prompt_file = \"t.md\"",
                &[],
                "prompt_file: read CONFIG/herds/t.md: No such file or directory (os error 2)",
            ),
            ("prompt = \" \\n\"", &[], "prompt is empty"),
            (
                "prompt = \"go\"\ndone = \"gh pr view {nmber}\"",
                &[],
                "done: unknown placeholder {nmber}",
            ),
            (
                "prompt = \"go\"\nlocks = \"scripts/trello show LH-{branch}\"",
                &[],
                "locks: unknown placeholder {branch}",
            ),
            (
                "prompt = \"go\"\nmerged = \"gh pr list --head {brnch}\"",
                &[],
                "merged: unknown placeholder {brnch}",
            ),
            (
                "prompt_file = \"t.md\"",
                &[("t.md", "\n")],
                "prompt_file CONFIG/herds/t.md is empty",
            ),
        ] {
            let (report, code) = herds_line(template, files);
            assert_eq!(
                report,
                format!("invalid h.toml: template t: {message}\n  shepherd shepherd, not live")
            );
            assert_eq!(code, 1);
        }
    }

    #[test]
    fn herds_accepts_every_placeholder_add_accepts() {
        let template = "name = \"z-{herd}-{n}\"\nbranch = \"{herd}/{name}/{n}\"\n\
                        prompt_file = \"t.md\"\n\
                        done = \"{name} {herd} {branch} {worktree} {pane} {n} {{x}}\"\n\
                        merged = \"{name} {branch} {worktree} {n}\"\n\
                        locks = \"{herd} {name} {n} {{x}}\"";
        let prompt = "{name} {herd} {branch} {worktree} {pane} {n} {{x}}";
        let (report, code) = herds_line(template, &[("t.md", prompt)]);
        assert_eq!(
            report,
            "h  repo /r  workspace (current)  paused no  stalled after 30m\n  shepherd shepherd, not live\n  loopherd add h t <n>"
        );
        assert_eq!(code, 0);
    }

    #[test]
    fn herds_lists_a_detached_template_like_any_other() {
        let template = "name = \"z-{n}\"\nworktree = \"{herd}-review-{name}-{n}\"\n\
                        prompt = \"{branch} {worktree}\"";
        let (report, code) = herds_line(template, &[]);
        assert_eq!(
            report,
            "h  repo /r  workspace (current)  paused no  stalled after 30m\n  shepherd shepherd, not live\n  loopherd add h t <n>"
        );
        assert_eq!(code, 0);
    }

    #[test]
    fn a_worktree_pattern_with_an_unknown_placeholder_fails_before_anything_is_created() {
        let root = tempfile::tempdir().unwrap();
        let repo = crate::worktree::testing::repo_with_origin(root.path());
        let herd = detached_herd(&repo).replace("{herd}-review", "{nmber}-review");
        let config = Config::with(&[("prs", &herd)]);
        let err = add_err(&config, &request("prs", "pr", &["1"]));
        assert_eq!(err, "template pr: worktree: unknown placeholder {nmber}");
        assert!(!root.path().join("proj/worktrees").exists());
    }

    #[test]
    fn herds_with_no_herd_files_hints_at_the_directory_and_exits_0() {
        let config = Config::with(&[]);
        fs::write(config.path().join("herds/notes.md"), "").unwrap();
        fs::write(config.path().join("herds/.draft.toml"), "repo = ").unwrap();
        let missing = Paths::configured(&config.path().join("nope"), config.path());
        for paths in [config.paths(), missing] {
            let (report, code) = herds(&paths, &config.settings()).unwrap();
            assert_eq!(
                report,
                format!(
                    "no herds: add a herd file at {}/<herd>.toml",
                    paths.herds_dir().display()
                )
            );
            assert_eq!(code, 0);
        }
    }

    #[test]
    fn herds_reports_an_invalid_config_toml_and_exits_1() {
        for herds_files in [&[("prs", PR_HERD)][..], &[]] {
            let config = Config::with(herds_files);
            let file = config.path().join("config.toml");
            fs::write(&file, "context_windw = 1000000\n").unwrap();

            let (report, code) = herds(&config.paths(), &config.settings()).unwrap();

            let first = report.lines().next().unwrap();
            assert!(
                first.starts_with(&format!("invalid {}: ", file.display())),
                "{report}"
            );
            assert!(report.contains("context_windw"), "{report}");
            assert_eq!(code, 1, "{report}");
        }
        let config = Config::with(&[("prs", PR_HERD)]);
        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();
        assert!(!report.contains("invalid"), "{report}");
        assert_eq!(code, 0);
    }

    #[test]
    fn herds_checks_the_shepherds_self_restart_switch() {
        let config = Config::with(&[("prs", PR_HERD)]);
        let file = config.path().join("config.toml");
        fs::write(&file, "[shepherd]\nself_restart = \"on\"\n").unwrap();

        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();

        assert!(
            report.starts_with(&format!("invalid {}: ", file.display())),
            "{report}"
        );
        assert!(report.contains("self_restart"), "{report}");
        assert_eq!(code, 1, "{report}");

        fs::write(&file, "[shepherd]\nself_restart = true\n").unwrap();
        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();
        assert!(!report.contains("invalid"), "{report}");
        assert_eq!(code, 0);
    }

    #[test]
    fn herds_checks_the_herdr_plugin_table() {
        let config = Config::with(&[("prs", PR_HERD)]);
        let file = config.path().join("config.toml");
        fs::write(&file, "[herdr_plugin]\nrevive_on_startup = 1\n").unwrap();

        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();

        assert!(
            report.starts_with(&format!("invalid {}: ", file.display())),
            "{report}"
        );
        assert!(report.contains("revive_on_startup"), "{report}");
        assert_eq!(code, 1, "{report}");

        fs::write(&file, "[herdr_plugin]\nrevive_on_startup = true\n").unwrap();
        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();
        assert!(!report.contains("invalid"), "{report}");
        assert_eq!(code, 0, "{report}");
    }

    #[test]
    fn herds_warns_of_an_enabled_notify_table_that_sends_nothing() {
        let config = Config::with(&[("prs", PR_HERD)]);
        let file = config.path().join("config.toml");
        fs::write(&file, "[notify]\nenabled = true\nherdr = false\n").unwrap();

        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();

        assert!(
            report.starts_with(&format!(
                "warning: {}: [notify] is enabled with herdr = false, no command and no pane_label",
                file.display()
            )),
            "{report}"
        );
        assert_eq!(code, 0, "{report}");
    }

    #[test]
    fn herds_warns_when_pane_label_is_on_without_the_prompt_hook_and_still_exits_0() {
        let config = Config::with(&[("prs", PR_HERD)]);
        let file = config.path().join("config.toml");
        fs::write(&file, "[notify]\nenabled = true\npane_label = true\n").unwrap();

        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();

        let warning = report.lines().next().unwrap();
        assert!(
            warning.starts_with(&format!(
                "warning: {}: [notify] pane_label is on but loopherd's prompt hook is not in {}",
                file.display(),
                config.settings().display()
            )),
            "{report}"
        );
        assert!(warning.contains(" in herd prs "), "{report}");
        assert!(
            warning.contains(
                "run scripts/install or loopherd install-hook, or pass herds --settings <file>"
            ),
            "{report}"
        );
        assert!(report.contains("loopherd add prs"), "{report}");
        assert_eq!(code, 0, "{report}");
    }

    #[test]
    fn herds_names_only_valid_herds_in_the_prompt_hook_warning() {
        let config = Config::with(&[("a", PR_HERD), ("b", PR_HERD), ("bad", "repo = ")]);
        fs::write(
            config.path().join("config.toml"),
            "[notify]\nenabled = true\npane_label = true\n",
        )
        .unwrap();

        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();

        let warning = report.lines().next().unwrap();
        assert!(warning.contains(" in herds a, b stays "), "{report}");
        assert!(report.contains("invalid bad.toml"), "{report}");
        assert_eq!(code, 1, "{report}");
    }

    #[test]
    fn herds_says_nothing_of_the_prompt_hook_once_it_is_installed_or_when_nothing_labels_panes() {
        let config = Config::with(&[("prs", PR_HERD)]);
        let file = config.path().join("config.toml");
        for notify in [
            "[notify]\nenabled = true\n",
            "[notify]\nenabled = false\npane_label = true\n",
        ] {
            fs::write(&file, notify).unwrap();
            let (report, code) = herds(&config.paths(), &config.settings()).unwrap();
            assert!(!report.contains("prompt hook"), "{notify}: {report}");
            assert_eq!(code, 0, "{report}");
        }

        fs::write(&file, "[notify]\nenabled = true\npane_label = true\n").unwrap();
        crate::install_hook::install(&config.settings(), Path::new("/bin/loopherd"), UNIX_EPOCH)
            .unwrap();
        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();
        assert!(!report.contains("warning"), "{report}");
        assert_eq!(code, 0, "{report}");
    }

    #[test]
    fn herds_warns_and_still_exits_0_when_claudes_settings_cannot_be_read() {
        let config = Config::with(&[("prs", PR_HERD)]);
        fs::write(
            config.path().join("config.toml"),
            "[notify]\nenabled = true\npane_label = true\n",
        )
        .unwrap();
        fs::write(config.settings(), "{ not json").unwrap();

        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();

        let warning = report.lines().next().unwrap();
        assert!(
            warning.contains(&format!(
                "[notify] pane_label is on but loopherd's prompt hook can't be checked (parse {}",
                config.settings().display()
            )),
            "{report}"
        );
        assert!(warning.contains(" in herd prs "), "{report}");
        assert!(
            warning.contains("run scripts/install or loopherd install-hook"),
            "{report}"
        );
        assert_eq!(code, 0, "{report}");
    }

    #[test]
    fn herds_takes_a_notify_table_that_only_labels_panes_and_refuses_a_non_bool_pane_label() {
        let config = Config::with(&[("prs", PR_HERD)]);
        let file = config.path().join("config.toml");
        fs::write(
            &file,
            "[notify]\nenabled = true\nherdr = false\npane_label = true\n",
        )
        .unwrap();
        crate::install_hook::install(&config.settings(), Path::new("/bin/loopherd"), UNIX_EPOCH)
            .unwrap();
        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();
        assert!(!report.contains("warning"), "{report}");
        assert_eq!(code, 0, "{report}");

        fs::write(&file, "[notify]\nenabled = true\npane_label = 1\n").unwrap();
        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();
        assert!(
            report.starts_with(&format!("invalid {}: [notify]", file.display())),
            "{report}"
        );
        assert!(report.contains("pane_label"), "{report}");
        assert_eq!(code, 1, "{report}");
    }

    #[test]
    fn herds_reports_a_broken_notify_table_beside_a_context_error() {
        let config = Config::with(&[("prs", PR_HERD)]);
        let file = config.path().join("config.toml");
        fs::write(&file, "context_window = 0\n[notify]\nkinds = [\"done\"]\n").unwrap();

        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();

        assert_eq!(report.matches("invalid").count(), 2, "{report}");
        assert!(report.contains("[notify]"), "{report}");
        assert_eq!(code, 1, "{report}");
    }

    #[test]
    fn herds_reports_a_broken_notify_table_and_exits_1_while_context_limits_still_read() {
        let config = Config::with(&[("prs", PR_HERD)]);
        let file = config.path().join("config.toml");
        fs::write(
            &file,
            "context_window = 300000\n[notify]\nkinds = [\"done\"]\n",
        )
        .unwrap();

        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();

        let first = report.lines().next().unwrap();
        assert!(
            first.starts_with(&format!("invalid {}: [notify]", file.display())),
            "{report}"
        );
        assert!(first.contains("done"), "{report}");
        assert_eq!(report.matches("invalid").count(), 1, "{report}");
        assert_eq!(code, 1, "{report}");
        assert_eq!(
            crate::context::effective_limit(None, &file, None)
                .unwrap()
                .tokens,
            240_000
        );
    }

    #[test]
    fn herds_lists_a_queue_with_its_feed_usage() {
        let (report, code) = herds_line(
            "prompt = \"go\"\n[queue]\ntemplate = \"t\"\nsource = \"echo 1\"\nmax = 3",
            &[],
        );
        assert_eq!(
            report,
            "h  repo /r  workspace (current)  paused no  stalled after 30m\n  shepherd shepherd, not live\n\
             \x20 loopherd add h t <n>\n\
             \x20 loopherd feed h  (template t, max 3, low_at 6)"
        );
        assert_eq!(code, 0);
    }

    #[test]
    fn herds_shows_a_queues_low_at_when_set() {
        let (report, _) = herds_line(
            "prompt = \"go\"\n[queue]\ntemplate = \"t\"\nsource = \"echo 1\"\nmax = 3\nlow_at = 4",
            &[],
        );
        assert!(
            report.ends_with("\n  loopherd feed h  (template t, max 3, low_at 4)"),
            "{report}"
        );
    }

    #[test]
    fn herds_saturates_the_default_low_at_of_a_huge_max() {
        let (report, code) = herds_line(
            "prompt = \"go\"\n[queue]\ntemplate = \"t\"\nsource = \"echo 1\"\n\
             max = 5000000000000000000",
            &[],
        );
        assert!(
            report.ends_with(
                "\n  loopherd feed h  (template t, max 5000000000000000000, \
                 low_at 9223372036854775807)"
            ),
            "{report}"
        );
        assert_eq!(code, 0);
    }

    #[test]
    fn herds_lists_a_queues_backlog_when_set() {
        let (report, code) = herds_line(
            "prompt = \"go\"\n[queue]\ntemplate = \"t\"\nsource = \"echo 1\"\n\
             backlog = \"cat unready\"\nmax = 3",
            &[],
        );
        assert_eq!(
            report,
            "h  repo /r  workspace (current)  paused no  stalled after 30m\n  shepherd shepherd, not live\n\
             \x20 loopherd add h t <n>\n\
             \x20 loopherd feed h  (template t, max 3, low_at 6)\n\
             \x20 backlog: cat unready"
        );
        assert_eq!(code, 0);
    }

    #[test]
    fn herds_lists_a_multi_line_backlog_by_its_first_line() {
        let (report, _) = herds_line(
            "prompt = \"go\"\n[queue]\ntemplate = \"t\"\nsource = \"echo 1\"\n\
             backlog = \"\"\"\ncat unready |\n  sort\n\"\"\"\nmax = 3",
            &[],
        );
        assert!(report.ends_with("\n  backlog: cat unready | …"), "{report}");
    }

    #[test]
    fn herds_lists_a_routed_queue_with_its_templates() {
        let (report, code) = herds_line(
            "prompt = \"go\"\n[template.u]\nparams = []\nprompt = \"go\"\n\
             [queue]\ntemplates = [\"u\", \"t\"]\nsource = \"echo 1\"\nmax = 3",
            &[],
        );
        assert_eq!(
            report,
            "h  repo /r  workspace (current)  paused no  stalled after 30m\n  shepherd shepherd, not live\n\
             \x20 loopherd add h t <n>\n\
             \x20 loopherd add h u\n\
             \x20 loopherd feed h  (templates u, t, max 3, low_at 6)"
        );
        assert_eq!(code, 0);
    }

    #[test]
    fn a_leads_checks_fail_on_an_invalid_queue() {
        for (queue, message) in [
            (
                "template = \"t\"\ntemplates = [\"t\"]\n",
                "queue: set one of template and templates, not both",
            ),
            ("", "queue: set one of template and templates"),
            (
                "template = \"t\"\nlow_at = 0\n",
                "queue: low_at must be at least max (1), got 0",
            ),
        ] {
            let herd = format!(
                "repo = \"/r\"\n[template.t]\nparams = []\nprompt = \"go\"\n\
                 [queue]\n{queue}source = \"true\"\nmax = 1\n"
            );
            let config = Config::with(&[("h", &herd)]);

            let err = lead_checks(&config.paths(), "h").err().unwrap();

            assert!(format!("{err:#}").ends_with(message), "{err:#}");
        }
    }

    #[test]
    fn a_watchs_lead_checks_report_a_second_default_herd_on_the_repo() {
        let queued = "default = true\n[queue]\ntemplate = \"t\"\nsource = \"true\"\nmax = 1";
        let config = Config::with(&[
            ("a", &herd_on("/r", queued)),
            ("b", &herd_on("/r", "default = true")),
        ]);

        let err = lead_checks(&config.paths(), "a").err().unwrap();

        assert!(
            format!("{err:#}").ends_with("default: herd b also sets default = true for repo /r"),
            "{err:#}"
        );
    }

    #[test]
    fn herds_reports_an_invalid_queue() {
        for (queue, message) in [
            (
                "template = \"nope\"\nsource = \"echo 1\"\nmax = 1",
                "queue: no template nope (it has: t)",
            ),
            (
                "template = \"t\"\nsource = \"echo 1\"\nmax = 0",
                "queue: max must be at least 1, got 0",
            ),
            (
                "template = \"t\"\nsource = \"echo 1\"\nmax = -2",
                "queue: max must be at least 1, got -2",
            ),
            (
                "template = \"t\"\nsource = \"echo 1\"\nmax = 1\nmax_waiting = 0",
                "queue: max_waiting must be at least 1, got 0",
            ),
            ("template = \"t\"\nmax = 1", "missing field `source`"),
            (
                "template = \"t\"\nsource = \" \\n\"\nmax = 1",
                "queue: source is empty",
            ),
            (
                "template = \"t\"\ntemplates = [\"t\"]\nsource = \"echo 1\"\nmax = 1",
                "queue: set one of template and templates, not both",
            ),
            (
                "source = \"echo 1\"\nmax = 1",
                "queue: set one of template and templates",
            ),
            (
                "templates = []\nsource = \"echo 1\"\nmax = 1",
                "queue: templates is empty",
            ),
            (
                "templates = [\"t\", \"nope\"]\nsource = \"echo 1\"\nmax = 1",
                "queue: no template nope (it has: t)",
            ),
            (
                "template = \"t\"\nsource = \"echo 1\"\nbacklog = 3\nmax = 1",
                "invalid type: integer `3`, expected a string",
            ),
            (
                "template = \"t\"\nsource = \"echo 1\"\nbacklog = \" \"\nmax = 1",
                "queue: backlog is empty",
            ),
            (
                "template = \"t\"\nsource = \"echo 1\"\nmax = 3\nlow_at = 2",
                "queue: low_at must be at least max (3), got 2",
            ),
        ] {
            let (report, code) = herds_line(&format!("prompt = \"go\"\n[queue]\n{queue}"), &[]);
            assert!(report.starts_with("invalid h.toml: "), "{report}");
            assert!(report.contains(message), "{queue}: {report}");
            assert_eq!(code, 1);
        }
    }

    const LEAD_HERD: &str = "repo = \"/r\"\nargs = [\"--model\", \"opus\"]\n\
                             [template.t]\nparams = []\nprompt = \"go\"\n";

    #[test]
    fn merge_guard_is_hook_by_default_and_ignored_while_merge_is_on() {
        let herd = |lead: &str| format!("{LEAD_HERD}[lead]\nprompt = \"go\"\n{lead}");
        let config = Config::with(&[
            ("unset", &herd("")),
            ("hook", &herd("merge_guard = \"hook\"\n")),
            ("credentials", &herd("merge_guard = \"credentials\"\n")),
            (
                "merging",
                &herd("merge = true\nmerge_guard = \"credentials\"\n"),
            ),
            ("unknown", &herd("merge_guard = \"token\"\n")),
            ("leadless", LEAD_HERD),
        ]);
        let paths = config.paths();

        for name in ["unset", "hook"] {
            assert_eq!(merge_guard(&paths, name).unwrap(), Some(MergeGuard::Hook));
            assert_eq!(
                merge_alerts(&paths, name).unwrap(),
                Some(PathBuf::from("/r"))
            );
        }
        assert_eq!(
            merge_guard(&paths, "credentials").unwrap(),
            Some(MergeGuard::Credentials)
        );
        assert_eq!(merge_alerts(&paths, "credentials").unwrap(), None);
        for name in ["merging", "leadless"] {
            assert_eq!(merge_guard(&paths, name).unwrap(), None);
            assert_eq!(merge_alerts(&paths, name).unwrap(), None);
        }
        let err = format!("{:#}", merge_guard(&paths, "unknown").unwrap_err());
        assert!(err.contains("unknown variant `token`"), "{err}");
    }

    #[test]
    fn a_lead_table_parses_with_every_switch_off_by_default() {
        let herd = format!("{LEAD_HERD}[lead]\nprompt = \"lead {{herd}}\"\nmerge = true\n");
        let config = Config::with(&[("h", &herd)]);

        let lead = lead_config(&config.paths(), "h").unwrap();

        assert_eq!(lead.prompt.text, "lead {herd}");
        assert_eq!(lead.args, ["--model", "opus"]);
        assert_eq!(
            lead.switches.lines(),
            "merge on\ninstall off\nrebase off\nnew_tasks off\n\
             design_escalation off\nblocked_dialogs off\nfollow_ups_ready off"
        );
    }

    #[test]
    fn lead_switches_reads_only_the_switches() {
        let herd = format!(
            "{LEAD_HERD}[lead]\nprompt_file = \"missing.md\"\nrebase = true\ninstall = true\n"
        );
        let config = Config::with(&[("h", &herd), ("no-lead", LEAD_HERD)]);
        let switches = lead_switches(&config.paths(), "h").unwrap();
        assert_eq!(
            (switches.merge, switches.install, switches.rebase),
            (false, true, true)
        );
        assert!(lead_switches(&config.paths(), "no-lead").is_err());
        assert!(lead_switches(&config.paths(), "absent").is_err());
    }

    #[test]
    fn a_switch_the_herd_file_leaves_unset_comes_from_lead_defaults() {
        let herd = format!("{LEAD_HERD}[lead]\nprompt = \"go\"\nmerge = false\n");
        let config = Config::with(&[("h", &herd)]);
        fs::write(
            config.path().join("config.toml"),
            "[lead_defaults]\nmerge = true\ninstall = true\n",
        )
        .unwrap();

        let switches = lead_switches(&config.paths(), "h").unwrap();

        assert_eq!(
            (switches.merge, switches.install, switches.rebase),
            (false, true, false)
        );
        assert_eq!(
            lead_config(&config.paths(), "h").unwrap().switches,
            switches
        );
    }

    #[test]
    fn review_rounds_come_from_the_herd_file_else_lead_defaults_else_three() {
        let config = Config::with(&[
            (
                "own",
                &format!("{LEAD_HERD}[lead]\nprompt = \"go\"\nreview_rounds = 5\n"),
            ),
            ("unset", &format!("{LEAD_HERD}[lead]\nprompt = \"go\"\n")),
        ]);
        let rounds = |herd: &str| lead_config(&config.paths(), herd).unwrap().review_rounds;
        assert_eq!((rounds("own"), rounds("unset")), (5, 3));

        fs::write(
            config.path().join("config.toml"),
            "[lead_defaults]\nreview_rounds = 2\n",
        )
        .unwrap();
        assert_eq!((rounds("own"), rounds("unset")), (5, 2));
    }

    #[test]
    fn regate_rounds_come_from_the_herd_file_over_lead_defaults_else_two() {
        let config = Config::with(&[
            (
                "own",
                &format!("{LEAD_HERD}[lead]\nprompt = \"go\"\nregate_rounds = 0\n"),
            ),
            ("unset", &format!("{LEAD_HERD}[lead]\nprompt = \"go\"\n")),
        ]);
        let rounds = |herd: &str| lead_regate_rounds(&config.paths(), herd).unwrap();
        assert_eq!((rounds("own"), rounds("unset")), (0, 2));

        fs::write(
            config.path().join("config.toml"),
            "[lead_defaults]\nregate_rounds = 4\n",
        )
        .unwrap();
        assert_eq!((rounds("own"), rounds("unset")), (0, 4));

        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();
        assert_eq!(code, 0, "{report}");
        let shown: Vec<_> = (report.lines())
            .filter_map(|l| l.strip_prefix("  regate_rounds: "))
            .collect();
        assert_eq!(shown, ["0 (herd file)", "4 (lead_defaults)"]);
    }

    #[test]
    fn herds_shows_each_leads_review_rounds_and_where_they_came_from() {
        let lead = |rounds: &str| format!("{LEAD_HERD}[lead]\nprompt = \"go\"\n{rounds}");
        let config = Config::with(&[("own", &lead("review_rounds = 5\n")), ("unset", &lead(""))]);
        let shown = |herd: &str| {
            let (report, code) = herds(&config.paths(), &config.settings()).unwrap();
            assert_eq!(code, 0, "{report}");
            let (_, rest) = report
                .split_once(&format!("  loopherd lead {herd}\n"))
                .unwrap();
            rest.lines()
                .find_map(|l| l.strip_prefix("  review_rounds: "))
                .unwrap()
                .to_string()
        };
        assert_eq!(shown("own"), "5 (herd file)");
        assert_eq!(shown("unset"), "3 (built-in)");

        fs::write(
            config.path().join("config.toml"),
            "[lead_defaults]\nreview_rounds = 2\n",
        )
        .unwrap();
        assert_eq!(shown("own"), "5 (herd file)");
        assert_eq!(shown("unset"), "2 (lead_defaults)");
    }

    #[test]
    fn herds_reports_review_rounds_that_are_not_a_positive_integer_as_invalid() {
        for bad in ["0", "-1", "2.5", "\"3\""] {
            let herd = format!("{LEAD_HERD}[lead]\nprompt = \"go\"\nreview_rounds = {bad}\n");
            let config = Config::with(&[("h", &herd)]);

            let (report, code) = herds(&config.paths(), &config.settings()).unwrap();

            assert_eq!(code, 1, "{bad}: {report}");
            assert!(report.contains("review_rounds"), "{bad}: {report}");

            let config = Config::with(&[("h", &format!("{LEAD_HERD}[lead]\nprompt = \"go\"\n"))]);
            fs::write(
                config.path().join("config.toml"),
                format!("[lead_defaults]\nreview_rounds = {bad}\n"),
            )
            .unwrap();

            let (report, code) = herds(&config.paths(), &config.settings()).unwrap();

            assert_eq!(code, 1, "{bad}: {report}");
            assert!(report.starts_with("invalid "), "{bad}: {report}");
            assert!(report.contains("review_rounds"), "{bad}: {report}");
        }
    }

    #[test]
    fn herds_shows_each_leads_switches_and_where_each_came_from() {
        let herd = format!("{LEAD_HERD}[lead]\nprompt = \"go\"\nmerge = false\nrebase = true\n");
        let config = Config::with(&[("h", &herd), ("unled", LEAD_HERD)]);
        fs::write(
            config.path().join("config.toml"),
            "[lead_defaults]\nmerge = true\ninstall = true\nfollow_ups_ready = true\n",
        )
        .unwrap();

        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();

        assert_eq!(code, 0, "{report}");
        assert!(
            report.contains(
                "  loopherd lead h\n  switches: merge off (herd file), install on (lead_defaults), \
                 rebase on (herd file), new_tasks off (built-in), design_escalation off (built-in), \
                 blocked_dialogs off (built-in), follow_ups_ready on (lead_defaults)\n"
            ),
            "{report}"
        );
        assert_eq!(report.matches("switches:").count(), 1, "{report}");
    }

    #[test]
    fn herds_on_windows_marks_a_lead_whose_install_is_on_wherever_it_is_set() {
        let config = Config::with(&[
            (
                "own",
                &format!("{LEAD_HERD}[lead]\nprompt = \"go\"\ninstall = true\n"),
            ),
            (
                "off",
                &format!("{LEAD_HERD}[lead]\nprompt = \"go\"\ninstall = false\n"),
            ),
            ("inherits", &format!("{LEAD_HERD}[lead]\nprompt = \"go\"\n")),
        ]);
        fs::write(
            config.path().join("config.toml"),
            "[lead_defaults]\ninstall = true\n",
        )
        .unwrap();
        let paths = Paths {
            native_windows: true,
            ..config.paths()
        };

        let (report, _) = herds(&paths, &config.settings()).unwrap();
        let (on_unix, _) = herds(&config.paths(), &config.settings()).unwrap();

        let marked = |herd: &str| {
            format!(
                "  warning: lead-{herd} can't start on native Windows with install = true, \
                 which runs a source install of loopherd that Windows doesn't have yet; run \
                 loopherd herd set {herd} lead.install false"
            )
        };
        assert!(report.contains(&marked("own")), "{report}");
        assert!(report.contains(&marked("inherits")), "{report}");
        assert!(!report.contains(&marked("off")), "{report}");
        assert!(!on_unix.contains("native Windows"), "{on_unix}");
    }

    #[test]
    fn herds_on_windows_marks_a_credentials_lead() {
        let lead = |guard: &str| {
            format!(
                "{LEAD_HERD}[lead]\nprompt = \"go\"\nsandbox = \"prefer\"\nmerge_guard = \
                 \"{guard}\"\n[worker]\nsandbox = \"require\"\n"
            )
        };
        let config = Config::with(&[("creds", &lead("credentials")), ("hooked", &lead("hook"))]);
        let paths = Paths {
            native_windows: true,
            ..config.paths()
        };

        let (report, _) = herds(&paths, &config.settings()).unwrap();
        let (on_unix, _) = herds(&config.paths(), &config.settings()).unwrap();

        let marked = |herd: &str| {
            format!(
                "  warning: lead-{herd} can't start with merge_guard = \"credentials\": Claude \
                 Code has no sandbox on native Windows, and without its sandbox the lead could \
                 read your GitHub credentials; run loopherd herd set {herd} lead.merge_guard \
                 '\"hook\"', or run the herd in WSL2"
            )
        };
        assert!(report.contains(&marked("creds")), "{report}");
        assert!(!report.contains(&marked("hooked")), "{report}");
        assert!(!on_unix.contains("native Windows"), "{on_unix}");
    }

    #[test]
    fn herds_shows_the_mcp_servers_each_lead_may_use_and_refuses_a_blank_or_repeated_name() {
        let herd = |servers: &str| {
            format!("{LEAD_HERD}[lead]\nprompt = \"go\"\nmcp_servers = [{servers}]\n")
        };
        let config = Config::with(&[
            ("named", &herd("\"docs\", \"browser\"")),
            ("none", &format!("{LEAD_HERD}[lead]\nprompt = \"go\"\n")),
            ("blank", &herd("\"\"")),
            ("twice", &herd("\"docs\", \"docs\"")),
        ]);

        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();

        assert_eq!(code, 1, "{report}");
        assert!(
            report.contains("  mcp_servers: docs, browser\n"),
            "{report}"
        );
        assert!(report.contains("  mcp_servers: none\n"), "{report}");
        assert!(
            report.contains("lead: mcp_servers names a blank server"),
            "{report}"
        );
        assert!(
            report.contains("lead: mcp_servers names \"docs\" twice"),
            "{report}"
        );
    }

    #[test]
    fn herds_shows_the_mcp_servers_a_herds_workers_may_use_and_refuses_a_blank_or_repeated_name() {
        let herd = |servers: &str| {
            format!("{LEAD_HERD}[worker]\nsandbox = \"require\"\nmcp_servers = [{servers}]\n")
        };
        let config = Config::with(&[
            ("named", &herd("\"docs\", \"browser\"")),
            (
                "none",
                &format!("{LEAD_HERD}[worker]\nsandbox = \"prefer\"\n"),
            ),
            ("blank", &herd("\" \"")),
            ("twice", &herd("\"docs\", \"docs\"")),
        ]);

        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();

        assert_eq!(code, 1, "{report}");
        assert!(
            report.contains("  worker mcp_servers: docs, browser\n"),
            "{report}"
        );
        assert!(report.contains("  worker mcp_servers: none\n"), "{report}");
        assert!(
            report.contains("worker: mcp_servers names a blank server"),
            "{report}"
        );
        assert!(
            report.contains("worker: mcp_servers names \"docs\" twice"),
            "{report}"
        );
    }

    #[test]
    fn herds_shows_the_commands_each_lead_gates_a_merge_with() {
        let lead = |line: &str| format!("{LEAD_HERD}[lead]\nprompt = \"go\"\n{line}\n");
        let config = Config::with(&[
            (
                "gated",
                &lead("gate = [\"cargo fmt --check\", \"cargo test\"]"),
            ),
            ("ungated", &lead("")),
        ]);

        let (report, _) = herds(&config.paths(), &config.settings()).unwrap();

        let shown = |herd: &str| {
            let at = report.find(&format!("{herd}  repo")).unwrap();
            report[at..]
                .lines()
                .find(|line| line.starts_with("  gate:"))
                .unwrap()
                .to_string()
        };
        assert_eq!(shown("gated"), "  gate: cargo fmt --check; cargo test");
        assert_eq!(shown("ungated"), "  gate: none");
    }

    #[test]
    fn herds_shows_which_unix_sockets_each_lead_may_use_and_refuses_any_but_all() {
        let lead = |line: &str| format!("{LEAD_HERD}[lead]\nprompt = \"go\"\n{line}\n");
        let config = Config::with(&[
            ("all", &lead("unix_sockets = \"all\"")),
            ("none", &lead("")),
            ("some", &lead("unix_sockets = \"herdr\"")),
        ]);

        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();

        assert_eq!(code, 1, "{report}");
        let shown = |herd: &str| {
            let at = report.find(&format!("{herd}  repo")).unwrap();
            report[at..]
                .lines()
                .find(|line| line.starts_with("  unix_sockets:"))
                .unwrap()
                .to_string()
        };
        assert_eq!(shown("all"), "  unix_sockets: all");
        assert_eq!(shown("none"), "  unix_sockets: none");
        assert!(report.contains("invalid some.toml"), "{report}");
        assert!(report.contains("unknown variant `herdr`"), "{report}");
    }

    #[test]
    fn herds_shows_each_leads_weaker_network_isolation_and_takes_it_beside_credentials() {
        let lead = |lines: &str| format!("{LEAD_HERD}[lead]\nprompt = \"go\"\n{lines}\n");
        let on = "weaker_network_isolation = true";
        let credentials = lead(&format!(
            "merge_guard = \"credentials\"\n{on}\n[worker]\nsandbox = \"require\""
        ));
        let config = Config::with(&[
            ("creds", &credentials),
            ("off", &lead("weaker_network_isolation = false")),
            ("on", &lead(on)),
            ("unset", &lead("")),
            ("word", &lead("weaker_network_isolation = \"all\"")),
        ]);

        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();

        assert_eq!(code, 1, "{report}");
        let shown: Vec<&str> = report
            .lines()
            .filter_map(|line| line.strip_prefix("  weaker_network_isolation: "))
            .collect();
        assert_eq!(shown, ["on", "off", "on", "off"], "{report}");
        assert_eq!(report.matches("invalid").count(), 2, "{report}");
        assert!(report.contains("invalid word.toml"), "{report}");
    }

    #[test]
    fn herds_shows_each_herds_worker_sandbox_and_refuses_unknown_values() {
        let herd = |worker: &str| format!("{LEAD_HERD}[worker]\n{worker}\n");
        let config = Config::with(&[
            ("off", &herd("")),
            ("prefer", &herd("sandbox = \"prefer\"")),
            (
                "require",
                &herd("sandbox = \"require\"\nunix_sockets = \"all\""),
            ),
            ("bad-mode", &herd("sandbox = \"on\"")),
            ("bad-sockets", &herd("unix_sockets = \"herdr\"")),
            ("plain", LEAD_HERD),
        ]);

        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();

        assert_eq!(code, 1, "{report}");
        let shown = |herd: &str| {
            let at = report.find(&format!("\n{herd}  repo")).unwrap() + 1;
            report[at..]
                .lines()
                .skip(1)
                .take_while(|line| line.starts_with("  "))
                .find(|line| line.starts_with("  workers:"))
                .map(str::to_string)
        };
        let workers = |line: &str| Some(format!("  workers: {line}"));
        assert_eq!(shown("off"), workers("sandbox off, unix_sockets none"));
        assert_eq!(
            shown("prefer"),
            workers("sandbox prefer, unix_sockets none")
        );
        assert_eq!(
            shown("require"),
            workers("sandbox require, unix_sockets all")
        );
        assert_eq!(shown("plain"), None);
        assert_eq!(
            report.matches("  worker mcp_servers: none").count(),
            2,
            "only the herds whose workers are sandboxed: {report}"
        );
        assert!(report.contains("invalid bad-mode.toml"), "{report}");
        assert!(report.contains("invalid bad-sockets.toml"), "{report}");
    }

    #[test]
    fn herds_calls_credentials_with_every_unix_socket_open_invalid() {
        let lead = |lines: &str| format!("{LEAD_HERD}[lead]\nprompt = \"go\"\n{lines}\n");
        let config = Config::with(&[
            (
                "both",
                &lead("merge_guard = \"credentials\"\nunix_sockets = \"all\""),
            ),
            (
                "merging",
                &lead("merge = true\nmerge_guard = \"credentials\"\nunix_sockets = \"all\""),
            ),
            ("sockets", &lead("unix_sockets = \"all\"")),
        ]);

        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();

        assert_eq!(code, 1, "{report}");
        assert!(
            report.contains(
                "invalid both.toml: lead: can't start with merge_guard = \"credentials\": \
                 unix_sockets = \"all\" opens your ssh agent, Git Credential Manager \
                 through WSL2 interop and the Secret Service keyring to it, each of which acts \
                 as you; run loopherd herd unset both lead.unix_sockets, or loopherd herd set \
                 both lead.merge_guard '\"hook\"'"
            ),
            "{report}"
        );
        assert_eq!(report.matches("invalid").count(), 1, "{report}");
    }

    #[test]
    fn herds_calls_credentials_with_every_unix_socket_open_to_sandboxed_workers_invalid() {
        let herd = |lead: &str, worker: &str| {
            format!("{LEAD_HERD}[lead]\nprompt = \"go\"\n{lead}\n[worker]\n{worker}\n")
        };
        let credentials = "merge_guard = \"credentials\"";
        let config = Config::with(&[
            (
                "required",
                &herd(credentials, "sandbox = \"require\"\nunix_sockets = \"all\""),
            ),
            (
                "preferred",
                &herd(credentials, "sandbox = \"prefer\"\nunix_sockets = \"all\""),
            ),
            (
                "off",
                &herd(credentials, "sandbox = \"off\"\nunix_sockets = \"all\""),
            ),
            (
                "hook",
                &herd("", "sandbox = \"require\"\nunix_sockets = \"all\""),
            ),
        ]);

        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();

        assert_eq!(code, 1, "{report}");
        assert!(
            report.contains(
                "invalid required.toml: worker: can't start sandboxed with merge_guard = \
                 \"credentials\": unix_sockets = \"all\" opens your ssh agent, Git Credential \
                 Manager through WSL2 interop and the Secret Service keyring to it, each of \
                 which acts as you; run loopherd herd unset required worker.unix_sockets, or \
                 loopherd herd set required lead.merge_guard '\"hook\"'"
            ),
            "{report}"
        );
        assert!(report.contains("invalid preferred.toml"), "{report}");
        assert!(report.contains("invalid off.toml"), "{report}");
        assert_eq!(report.matches("invalid").count(), 3, "{report}");
    }

    #[test]
    fn herds_calls_credentials_with_workers_not_required_sandboxed_invalid() {
        let herd = |lead: &str, worker: &str| {
            format!("{LEAD_HERD}[lead]\nprompt = \"go\"\n{lead}\n{worker}\n")
        };
        let credentials = "merge_guard = \"credentials\"";
        let config = Config::with(&[
            ("unset", &herd(credentials, "")),
            ("off", &herd(credentials, "[worker]\nsandbox = \"off\"")),
            (
                "preferred",
                &herd(credentials, "[worker]\nsandbox = \"prefer\""),
            ),
            (
                "required",
                &herd(credentials, "[worker]\nsandbox = \"require\""),
            ),
            ("hook", &herd("", "[worker]\nsandbox = \"off\"")),
        ]);

        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();

        assert_eq!(code, 1, "{report}");
        assert!(
            report.contains(
                "invalid preferred.toml: lead: can't start with merge_guard = \"credentials\": \
                 its workers must run sandboxed, or it could have one merge or force-push as \
                 you, and [worker] sandbox is \"prefer\", not \"require\"; run loopherd herd \
                 set preferred worker.sandbox '\"require\"', or loopherd herd set preferred \
                 lead.merge_guard '\"hook\"'"
            ),
            "{report}"
        );
        assert!(report.contains("invalid unset.toml"), "{report}");
        assert!(report.contains("invalid off.toml"), "{report}");
        assert_eq!(report.matches("invalid").count(), 3, "{report}");
    }

    #[test]
    fn herds_shows_every_switch_off_while_config_toml_is_broken() {
        let herd = format!("{LEAD_HERD}[lead]\nprompt = \"go\"\nmerge = true\n");
        let config = Config::with(&[("h", &herd)]);
        fs::write(
            config.path().join("config.toml"),
            "[lead_defaults]\nmerj = true\n",
        )
        .unwrap();

        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();

        assert_eq!(code, 1, "{report}");
        assert!(report.starts_with("invalid "), "{report}");
        assert!(report.contains("merj"), "{report}");
        assert!(
            report.contains(
                "  loopherd lead h\n  switches: every switch off until config.toml is fixed\n  \
                 review_rounds: unknown until config.toml is fixed"
            ),
            "{report}"
        );
    }

    #[test]
    fn herds_reports_a_self_restart_quiet_past_25_minutes_as_a_broken_config() {
        let config = Config::with(&[("h", LEAD_HERD)]);
        fs::write(
            config.path().join("config.toml"),
            "[shepherd]\nself_restart_quiet = 30\n",
        )
        .unwrap();

        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();

        assert_eq!(code, 1, "{report}");
        assert!(report.starts_with("invalid "), "{report}");
        assert!(
            report.contains(
                "self_restart_quiet must be a whole number of minutes from 1 to 25, got 30"
            ),
            "{report}"
        );
    }

    #[test]
    fn a_broken_config_toml_or_unknown_lead_default_fails_the_switches() {
        let herd = format!("{LEAD_HERD}[lead]\nprompt = \"go\"\nmerge = true\n");
        let config = Config::with(&[("h", &herd)]);
        for (text, expected) in [
            ("[lead_defaults]\nmerj = true\n", "merj"),
            ("[lead_defaults]\nmerge = \"yes\"\n", "merge"),
            ("[lead_defaults", "config.toml"),
        ] {
            fs::write(config.path().join("config.toml"), text).unwrap();

            let err = format!("{:#}", lead_switches(&config.paths(), "h").unwrap_err());

            assert!(err.contains(expected), "{text}: {err}");
        }
    }

    #[test]
    fn a_lead_tables_args_replace_the_herds() {
        let herd = format!("{LEAD_HERD}[lead]\nprompt = \"go\"\nargs = [\"--effort\", \"max\"]\n");
        let config = Config::with(&[("h", &herd)]);
        assert_eq!(
            lead_config(&config.paths(), "h").unwrap().args,
            ["--effort", "max"]
        );
    }

    #[test]
    fn a_lead_prompt_file_is_read_relative_to_the_herds_directory() {
        let herd = format!("{LEAD_HERD}[lead]\nprompt_file = \"lead.md\"\n");
        let config = Config::with(&[("h", &herd)]);
        fs::write(config.path().join("herds/lead.md"), "from file {name}").unwrap();
        assert_eq!(
            lead_config(&config.paths(), "h").unwrap().prompt.text,
            "from file {name}"
        );
    }

    #[test]
    fn an_invalid_lead_table_is_an_error_naming_the_problem() {
        for (lead, expected) in [
            (
                "prompt = \"go\"\nmerge_prs = true",
                "unknown field `merge_prs`",
            ),
            ("prompt = \"go\"\nmerge = \"yes\"", "invalid type"),
            (
                "prompt = \"go\"\nprompt_file = \"p.md\"",
                "lead: set one of prompt and prompt_file, not both",
            ),
            ("merge = true", "lead: set one of prompt and prompt_file"),
            (
                "prompt = \"{branch}\"",
                "lead: prompt: unknown placeholder {branch}",
            ),
        ] {
            let config = Config::with(&[("h", &format!("{LEAD_HERD}[lead]\n{lead}\n"))]);
            let err = format!("{:#}", lead_config(&config.paths(), "h").unwrap_err());
            assert!(err.contains(expected), "{lead}: {err}");
        }
    }

    #[test]
    fn a_herd_without_a_lead_table_has_no_lead() {
        let config = Config::with(&[("h", LEAD_HERD)]);
        let err = format!("{:#}", lead_config(&config.paths(), "h").unwrap_err());
        assert_eq!(err, "herd: h has no [lead]");
    }

    #[test]
    fn herds_lists_a_lead_and_reports_an_invalid_lead_prompt() {
        let ok = format!("{LEAD_HERD}[lead]\nprompt = \"go\"\n");
        let bad = format!("{LEAD_HERD}[lead]\nprompt = \"{{pane}}\"\n");
        let config = Config::with(&[("a", &ok), ("b", &bad)]);

        let (report, code) = herds(&config.paths(), &config.settings()).unwrap();

        assert_eq!(
            report,
            "a  repo /r  workspace (current)  paused no  stalled after 30m\n  shepherd shepherd, not live\n\
             \x20 loopherd add a t\n\
             \x20 loopherd lead a\n\
             \x20 switches: merge off (built-in), install off (built-in), rebase off (built-in), \
             new_tasks off (built-in), design_escalation off (built-in), blocked_dialogs off (built-in), \
             follow_ups_ready off (built-in)\n\
             \x20 review_rounds: 3 (built-in)\n\
             \x20 regate_rounds: 2 (built-in)\n\
             \x20 mcp_servers: none\n\
             \x20 unix_sockets: none\n\
             \x20 weaker_network_isolation: off\n\
             \x20 gate: none\n\
             invalid b.toml: lead: prompt: unknown placeholder {pane}\n\
             \x20 shepherd shepherd, not live"
        );
        assert_eq!(code, 1);
    }

    #[test]
    fn the_documented_loopherd_cards_lead_parses() {
        let table = include_str!("../docs/examples/loopherd-cards-lead.toml");
        let config = Config::with(&[("loopherd-core", &format!("{LEAD_HERD}{table}"))]);
        fs::write(
            config.path().join("herds/loopherd-core-lead.md"),
            include_str!("../docs/examples/loopherd-cards-lead.md"),
        )
        .unwrap();

        let lead = lead_config(&config.paths(), "loopherd-core").unwrap();
        assert!(
            lead.prompt
                .text
                .contains("Read `loopherd --skill --section lead`")
        );
        assert!(!lead.prompt.text.contains("docs/agents/"));
        assert!(
            lead.prompt
                .text
                .contains("`loopherd land <n> <full head sha>`")
        );
        assert!(!lead.prompt.text.contains("background task, as it"));
        let grill = &lead.prompt.text[lead.prompt.text.find("An attended `grill-<n>`").unwrap()..];
        let grill = &grill[..grill.find("\n\n").unwrap()];
        assert!(
            grill.contains("`loopherd land <n> <full head sha>`"),
            "{grill}"
        );
        for by_hand in [
            "statusCheckRollup",
            "Merge it\nwith `--squash`",
            "relay it as a merge",
        ] {
            assert!(!grill.contains(by_hand), "{grill}");
        }

        assert_eq!(lead.switches, Switches::default());
        assert_eq!(lead.args, ["--model", "opus"]);

        let merged = table
            .lines()
            .find_map(|line| line.strip_prefix("# merged = "))
            .expect("the example's merged line");
        let herd = format!(
            "repo = \"/r\"\n[template.card]\nparams = [\"card\", \"type\"]\nprompt = \"go\"\n\
             branch = \"{{type}}/LH-{{card}}\"\nmerged = {merged}\n\
             [queue]\ntemplate = \"card\"\nsource = \"true\"\nmax = 1\n"
        );
        let config = Config::with(&[("cards", &herd)]);
        let (checks, _) = lead_checks(&config.paths(), "cards").unwrap();
        assert!(checks.merged.contains_key("card"));
    }

    #[test]
    fn the_documented_loopherd_cards_grill_adds_an_attended_member_on_the_cards_branch() {
        let root = tempfile::tempdir().unwrap();
        let repo = crate::worktree::testing::repo_with_origin(root.path());
        let table = include_str!("../docs/examples/loopherd-cards-grill.toml")
            .replace("<gh-user>", "snuedev");
        let herd = format!("repo = {:?}\n{table}", repo.display().to_string());
        let config = Config::with(&[("loopherd-core", &herd)]);
        let prompt_dir = config.path().join("herds/docs/agents");
        fs::create_dir_all(&prompt_dir).unwrap();
        fs::write(
            prompt_dir.join("grill-prompt.md"),
            include_str!("../docs/agents/grill-prompt.md"),
        )
        .unwrap();
        let req = AddRequest {
            return_pane: Some("w1:p9".into()),
            ..request("loopherd-core", "grill", &["345", "docs", "side-sessions"])
        };

        let (herdr, ledger, name) = add_ok(&config, &req);

        assert_eq!(name, "grill-345");
        let record = &ledger.entries().unwrap()["grill-345"];
        assert_eq!(record.branch.as_deref(), Some("docs/LH-345-side-sessions"));
        assert_eq!(
            record.attended,
            Some(Attended {
                return_pane: Some("w1:p9".into())
            })
        );
        let prompt = &herdr.prompts()[0].1;
        assert!(prompt.contains("scripts/trello show LH-345"), "{prompt}");
        let label_check = prompt.find("grill:batch").unwrap();
        let claim = prompt.find("move LH-345 \"In Progress\"").unwrap();
        assert!(label_check < claim, "{prompt}");
        assert_eq!(
            prompt.matches("`loopherd focus-shepherd`").count(),
            2,
            "{prompt}"
        );
        assert_eq!(
            prompt.matches("or if the command fails, tell").count(),
            2,
            "{prompt}"
        );
        assert!(!prompt.contains("herdr agent focus"), "{prompt}");
        assert!(prompt.contains("runs no focus"), "{prompt}");
        assert!(!prompt.contains("git worktree remove"), "{prompt}");
        assert!(prompt.contains("then echo ERROR; break; fi"), "{prompt}");
        assert_eq!(prompt.matches("gh auth token --user snuedev").count(), 3);
        assert!(!prompt.contains("junderdo"), "{prompt}");
        let (checks, _) = lead_checks(&config.paths(), "loopherd-core").unwrap();
        assert!(checks.done.contains_key("grill"));
        assert!(checks.merged.contains_key("grill"));
        let (report, _) = herds(&config.paths(), &config.settings()).unwrap();
        assert!(report.contains("\n  gh account: snuedev"), "{report}");
    }

    #[test]
    fn the_documented_grill_pings_its_herds_own_shepherd() {
        for (key, close_out) in [
            (
                "shepherd = \"caelum\"\n",
                "herdr agent prompt shepherd-caelum \"LH-345",
            ),
            ("", "herdr agent prompt shepherd \"LH-345"),
        ] {
            let root = tempfile::tempdir().unwrap();
            let repo = crate::worktree::testing::repo_with_origin(root.path());
            let table = include_str!("../docs/examples/loopherd-cards-grill.toml")
                .replace("<gh-user>", "snuedev");
            let herd = format!("repo = {:?}\n{key}{table}", repo.display().to_string());
            let config = Config::with(&[("loopherd-core", &herd)]);
            let prompt_dir = config.path().join("herds/docs/agents");
            fs::create_dir_all(&prompt_dir).unwrap();
            fs::write(
                prompt_dir.join("grill-prompt.md"),
                include_str!("../docs/agents/grill-prompt.md"),
            )
            .unwrap();
            let req = AddRequest {
                return_pane: Some("w1:p9".into()),
                ..request("loopherd-core", "grill", &["345", "docs", "side-sessions"])
            };

            let (herdr, _, _) = add_ok(&config, &req);

            let prompt = &herdr.prompts()[0].1;
            assert!(prompt.contains(close_out), "{key}: {prompt}");
        }
    }

    #[test]
    fn every_switch_maps_to_its_own_line() {
        let herd = format!(
            "{LEAD_HERD}[lead]\nprompt = \"go\"\nmerge = true\ninstall = true\nrebase = true\n\
             new_tasks = true\ndesign_escalation = true\nblocked_dialogs = true\n\
             follow_ups_ready = true\n"
        );
        let config = Config::with(&[("h", &herd)]);
        assert_eq!(
            lead_config(&config.paths(), "h").unwrap().switches.lines(),
            "merge on\ninstall on\nrebase on\nnew_tasks on\n\
             design_escalation on\nblocked_dialogs on\nfollow_ups_ready on"
        );
        for switch in [
            "install",
            "rebase",
            "new_tasks",
            "design_escalation",
            "blocked_dialogs",
            "follow_ups_ready",
        ] {
            let herd = format!("{LEAD_HERD}[lead]\nprompt = \"go\"\n{switch} = true\n");
            let config = Config::with(&[("h", &herd)]);
            let lines = lead_config(&config.paths(), "h").unwrap().switches.lines();
            let on: Vec<&str> = lines.lines().filter(|l| l.ends_with(" on")).collect();
            assert_eq!(on, [format!("{switch} on")], "{switch}");
        }
    }

    #[test]
    fn a_lead_reads_new_cards_as_new_tasks_and_refuses_both() {
        let lead = |switches: &str| {
            let herd = format!("{LEAD_HERD}[lead]\nprompt = \"go\"\n{switches}\n");
            let config = Config::with(&[("h", &herd)]);
            lead_config(&config.paths(), "h").map(|lead| lead.switches.new_tasks)
        };
        assert!(lead("new_cards = true").unwrap());
        assert!(!lead("new_cards = false").unwrap());
        let err = format!(
            "{:#}",
            lead("new_tasks = true\nnew_cards = true").unwrap_err()
        );
        assert!(
            err.contains("lead: set one of new_tasks and new_cards, its old name, not both"),
            "{err}"
        );
    }

    #[test]
    fn lead_defaults_read_new_cards_as_new_tasks() {
        let herd = format!("{LEAD_HERD}[lead]\nprompt = \"go\"\n");
        let config = Config::with(&[("h", &herd)]);
        fs::write(
            config.path().join("config.toml"),
            "[lead_defaults]\nnew_cards = true\n",
        )
        .unwrap();
        assert!(
            lead_config(&config.paths(), "h")
                .unwrap()
                .switches
                .new_tasks
        );
    }

    fn record(herd: Option<&str>, template: Option<&str>, lead: bool) -> AgentRecord {
        AgentRecord {
            started_by: None,
            host: None,
            name: "m".into(),
            pane_id: "w1:p1".into(),
            env_pane_id: None,
            env_pane_shell: None,
            tab_id: None,
            session_id: None,
            repo: "/src/repo".into(),
            worktree: None,
            branch: None,
            workspace: "w1".into(),
            workspace_label: None,
            claude_args: vec![],
            prompt: None,
            prompt_sent: true,
            created: "2026-11-01T00:00:00Z".into(),
            retired: false,
            retired_at: None,
            outcome: None,
            released_at: None,
            herd: herd.map(str::to_string),
            shepherd: None,
            template: template.map(str::to_string),
            params: None,
            socket: None,
            process: None,
            role: lead.then_some(crate::ledger::Role::Lead),
            attended: None,
            restarted_at: None,
            no_slot: false,
            fold: false,
            after_merge: None,
            merged_prs: Default::default(),
            unsandboxed: None,
            sockets_unblocked: None,
            claude_config_dir: None,
            earlier: vec![],
            unknown: Default::default(),
        }
    }

    const LIMITED_HERD: &str = r#"
repo = "/src/repo"

[template.pr]
params = ["number"]
prompt = "hi"
context_limit = 120000

[template.plain]
params = []
prompt = "hi"

[lead]
prompt = "lead"
context_limit = 90000
"#;

    #[test]
    fn a_members_context_limit_is_its_templates_or_its_leads() {
        let config = Config::with(&[("cards", LIMITED_HERD)]);
        let paths = config.paths();
        let limit = |herd, template, lead| {
            context_limit(&paths, &record(herd, template, lead), None).map(|l| l.tokens)
        };
        assert_eq!(limit(Some("cards"), Some("pr"), false).unwrap(), 120_000);
        assert_eq!(limit(Some("cards"), None, true).unwrap(), 90_000);
    }

    #[test]
    fn without_its_own_limit_a_member_gets_config_tomls_default() {
        let config = Config::with(&[("cards", LIMITED_HERD)]);
        let paths = config.paths();
        let limit = |herd, template| {
            context_limit(&paths, &record(herd, template, false), None).map(|l| l.tokens)
        };
        assert_eq!(limit(Some("cards"), Some("plain")).unwrap(), 160_000);
        assert_eq!(limit(None, None).unwrap(), 160_000);
        fs::write(
            config.path().join("config.toml"),
            "default_context_limit = 70000\n",
        )
        .unwrap();
        assert_eq!(limit(Some("cards"), Some("plain")).unwrap(), 70_000);
        assert_eq!(limit(None, None).unwrap(), 70_000);
        assert_eq!(limit(Some("cards"), Some("pr")).unwrap(), 120_000);
    }

    #[test]
    fn a_percentage_context_limit_is_of_config_tomls_window() {
        let herd = "repo = \"/r\"\n[template.t]\nparams = []\nprompt = \"p\"\ncontext_limit = \"50%\"\n\
                    [lead]\nprompt = \"p\"\ncontext_limit = \"60%\"\n";
        let config = Config::with(&[("cards", herd)]);
        let paths = config.paths();
        let limit = |template, lead| {
            context_limit(&paths, &record(Some("cards"), template, lead), None).map(|l| l.tokens)
        };
        assert_eq!(limit(Some("t"), false).unwrap(), 100_000);
        assert_eq!(limit(None, true).unwrap(), 120_000);
        fs::write(
            config.path().join("config.toml"),
            "context_window = 1000000\n",
        )
        .unwrap();
        assert_eq!(limit(Some("t"), false).unwrap(), 500_000);
        assert_eq!(limit(None, true).unwrap(), 600_000);
    }

    #[test]
    fn a_grown_percentage_limits_fix_sets_the_key_it_came_from() {
        let herd = "repo = \"/r\"\n[template.t]\nparams = []\nprompt = \"p\"\ncontext_limit = \"50%\"\n\
                    [template.plain]\nparams = []\nprompt = \"p\"\n\
                    [lead]\nprompt = \"p\"\ncontext_limit = \"60%\"\n";
        let config = Config::with(&[("cards", herd)]);
        let paths = config.paths();
        fs::write(
            config.path().join("config.toml"),
            "default_context_limit = \"65%\"\n",
        )
        .unwrap();
        for (template, lead, pin) in [
            (
                Some("t"),
                false,
                "loopherd herd set cards template.t.context_limit 100000",
            ),
            (
                None,
                true,
                "loopherd herd set cards lead.context_limit 120000",
            ),
            (
                Some("plain"),
                false,
                "loopherd config set default_context_limit 130000",
            ),
        ] {
            let member = record(Some("cards"), template, lead);
            let limit = context_limit(&paths, &member, Some("claude-sonnet-5-6")).unwrap();
            let fix = limit.grown.unwrap().fix();
            assert!(fix.contains(&format!("`{pin}`")), "{fix}");
        }
    }

    #[test]
    fn a_context_limit_under_the_minimum_is_an_invalid_herd_file() {
        for (herd, message) in [
            (
                "repo = \"/r\"\n[template.t]\nparams = []\nprompt = \"p\"\ncontext_limit = 0\n",
                "template t: context_limit must be at least 10000, got 0",
            ),
            (
                "repo = \"/r\"\n[lead]\nprompt = \"p\"\ncontext_limit = 500\n",
                "lead: context_limit must be at least 10000, got 500",
            ),
        ] {
            let config = Config::with(&[("cards", herd)]);
            let err = context_limit(
                &config.paths(),
                &record(Some("cards"), Some("t"), false),
                None,
            )
            .unwrap_err();
            let err = format!("{err:#}");
            assert!(
                err.contains("cards.toml") && err.ends_with(message),
                "{err}"
            );
        }
    }

    #[test]
    fn a_missing_herd_file_fails_the_limit() {
        let config = Config::with(&[]);
        let err = context_limit(
            &config.paths(),
            &record(Some("gone"), Some("pr"), false),
            None,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("gone.toml"), "{err:#}");
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use std::fs;

    use super::*;

    #[test]
    fn a_verbatim_repo_line_reads_as_the_plain_path() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::configured(&dir.path().join("config"), &dir.path().join("state"));
        fs::create_dir_all(paths.herds_dir()).unwrap();
        fs::write(
            paths.herds_dir().join("h.toml"),
            "repo = '\\\\?\\C:\\work\\r'\n",
        )
        .unwrap();

        assert_eq!(repo(&paths, "h").unwrap(), Path::new(r"C:\work\r"));
    }
}
