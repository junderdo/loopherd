// Tests gated to Unix leave some test helpers unused on Windows.
#![cfg_attr(all(test, windows), allow(dead_code))]

mod addressed;
mod authority;
mod awaiting;
mod away;
mod background;
mod brief_lock;
mod broker;
mod config;
mod context;
mod continuation;
#[cfg(test)]
mod conversion_tests;
mod credentials;
mod dirs;
mod divider;
mod doctor;
mod feed;
mod file_hook;
mod follow;
mod gate_runs;
mod gh_renewal;
mod github;
mod grants;
mod handoff;
mod herd;
mod herd_log;
mod herd_state;
mod herd_view;
mod herdr;
mod herdr_keys;
mod host_loop;
mod init;
mod install_allows;
mod install_hook;
mod install_summary;
mod joined;
mod keeper;
mod land;
mod lead;
mod ledger;
mod lfs_lock;
mod line_ending;
mod lock;
mod lock_wait;
mod look;
mod matching;
mod merge_alert;
mod merge_guard;
#[cfg(test)]
#[path = "../tests/no_herdr/mod.rs"]
mod no_herdr;
mod notify;
mod pane_event;
mod pane_label;
mod pane_sight;
mod pause;
mod permission_hook;
mod platform;
mod pr_link;
mod private_names;
mod process;
mod prompt;
mod read;
mod references;
mod reftable;
mod release;
mod replace;
mod report;
mod requester;
mod restart;
mod retire;
mod revive;
mod sandbox;
mod serve;
mod session_hook;
mod setup;
mod share;
mod sharing;
mod shell;
mod shepherd_claim;
mod shepherd_inbox;
mod shepherd_mail;
mod shepherd_pane;
mod shepherd_restart;
mod shepherd_resume;
mod shepherds;
mod skill;
mod spawn;
mod stall;
mod start;
mod stats;
mod status;
mod stop_hook;
mod stop_signal;
mod subagent_hook;
mod subagent_view;
mod subagents;
mod tell;
mod template;
#[cfg(test)]
mod test_fakes;
mod tool_hook;
#[cfg(all(test, unix))]
mod transcript_bench;
mod trust;
mod tui;
mod update;
mod usage;
// build.rs includes it; here only for its tests.
#[cfg(test)]
mod version;
mod view_pane;
mod watch;
mod worker_sandbox;
mod worktree;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, IsTerminal, Read, Write};
use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use clap::error::ErrorKind;
use clap::{Args, CommandFactory, Parser, Subcommand};

use crate::authority::{Authority, EmbeddedAuthority, ShepherdRecord};
use crate::herd::{Paths, SwitchValues};
use crate::herd_view::Options;
use crate::herdr::events::SocketSubscriber;
use crate::herdr::{CliHerdr, Herdr, socket_from_env};
use crate::host_loop::HostLoop;
use crate::host_loop::requests::{Desk, People, Request, Writer};
use crate::lead::LeadRequest;
use crate::ledger::{Ledger, Process, Role};
use crate::process::Procs;
use crate::report::{Filter, Kind, Reporter, report};
use crate::revive::{ReviveRequest, revive};
use crate::spawn::{Checkout, Prompt, SHELL_TIMEOUT, SpawnRequest, spawn};
use crate::status::{Format, Queues};
use crate::worktree::{REMOTE_TIMEOUT, remote_timeout, repo_root};

#[derive(Parser)]
#[command(
    version = env!("LOOPHERD_VERSION"),
    about = "Herd coding agents across herdr sessions",
    args_conflicts_with_subcommands = true
)]
struct Cli {
    /// Print the skill's router, the SKILL.md install-hook writes; --section prints a role's core.
    #[arg(long)]
    skill: bool,
    /// With --skill, print only the `## <SECTION>` section: `shepherd`, `lead` or `groom`.
    #[arg(long, requires = "skill")]
    section: Option<String>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Start a named Claude agent in a new herdr tab and record it in the ledger.
    /// Exits 3 when it's blocked at startup, and 5 when it's running but its
    /// prompt isn't confirmed submitted, so spawning it again would collide.
    Spawn(SpawnArgs),
    /// Spawn a herd member from a template in the herd's file. Exits 3 and 5
    /// as spawn does.
    Add(AddArgs),
    /// Write a herd for the repo around the current directory: its herd file
    /// and lead prompt, plus any missing GitHub issue labels, and, uncommitted,
    /// any missing tracker doc, docs/agents/loopherd.md, docs/agents/shepherd.md
    /// stub and AGENTS.md loopherd section. Infers the repo, its default branch, the gh account matching
    /// origin's owner when the herd has a GitHub repo (only a GitHub tracker
    /// needs one) and checks from Cargo.toml and package.json. On a terminal (stdin and stderr, a herdr
    /// pane included) it asks for each with that as the default, asking again
    /// for a taken herd name or an existing lead prompt, and confirms before
    /// writing; the repo, default branch and confirm questions have no flag.
    /// Without one it refuses, changing nothing, when the herd file exists
    /// for another repo, or the lead prompt does without --no-lead.
    /// In a repo whose herd exists it re-asks max, context_limit, merge_guard,
    /// a lead when there is none, and the checks, gh account and default
    /// branch where their text is still init's, showing each change as a diff
    /// to confirm, then offers the herd's pending `herd upgrade` changes.
    /// Without a terminal, flags change their settings and nothing is upgraded.
    Init(InitArgs),
    /// Walk a first run, one step per run: runs doctor's checks, printing each
    /// failure with its fix and exiting 1, else offers the first step not done
    /// for the repo around the current directory (init, Claude's trust, a fix
    /// to its herd file, the shepherd, its lead, a ready task, feed). On a
    /// terminal it asks before running a step; without one it only prints it.
    Start,
    /// List herd files with a usage line per template; exits 1 if any is invalid.
    Herds {
        /// Check for the prompt hook in this file instead of $CLAUDE_CONFIG_DIR/settings.json or ~/.claude/settings.json.
        #[arg(long)]
        settings: Option<PathBuf>,
    },
    /// Read or edit one value in a herd file, keeping its comments and layout.
    /// Keys are dotted paths such as `queue.max`, `lead.merge` or
    /// `template.card.args`.
    Herd {
        #[command(subcommand)]
        action: HerdAction,
    },
    /// A shepherd session's own steps.
    Shepherd {
        #[command(subcommand)]
        action: ShepherdAction,
    },
    /// Show config.toml's [lead_defaults], each lead's switches wherever its herd
    /// file's [lead] leaves one unset, as one `<switch> on|off` line each.
    /// Prints nothing when config.toml has no [lead_defaults].
    LeadDefaults {
        /// Write [lead_defaults] with these switches on and the rest off: a comma
        /// list such as `merge,install`, or `none`. Keeps config.toml's other
        /// keys and comments. Refuses, changing nothing, switches that would make
        /// a valid herd invalid, naming each.
        #[arg(long, value_name = "SWITCHES")]
        set: Option<String>,
    },
    /// Read or edit one of config.toml's settings, keeping its comments and
    /// layout: `context_window` (every model's window), `context_windows.<model>`
    /// (one model id's, over it), `default_context_limit` or
    /// `shepherd.context_limit`, each a number of tokens (`250000`, `250k`,
    /// `1.5M`), the two limits also a percentage of the window (`65%`),
    /// `lead_defaults.review_rounds`, each lead's review-round limit,
    /// `lead_defaults.regate_rounds`, how many times a land gates again on a
    /// moved base (`0` skips the check),
    /// `shepherd.self_restart`, `herdr_plugin.revive_on_startup` or
    /// `doctor.release_check` (`true` or `false`), `shepherd.self_restart_quiet`,
    /// the minutes the self-restart waits for no prompt (1 to 25, default 5; a
    /// pause of over 30 seconds in its checks, such as a sleep, restarts them,
    /// so a long window may run past the 30-minute give-up), `view.theme`,
    /// `loopherd view`'s palette: `phosphor` (the default), `purple-orange`,
    /// `catppuccin` or `herdr` (the theme herdr's own config names), or `view.layout`, how the view and the
    /// shepherd share a tab: `side-by-side` (the default) or `stacked`.
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Set config.toml's machine-wide settings: the lead defaults, the
    /// handoff limits (the window comes from each session's model), then whether herdr's startup
    /// hook resumes members. On a terminal (/dev/tty, so it
    /// works under `curl … | sh`) it asks each group while config.toml leaves
    /// it unset, current values as defaults, Enter keeping a value or saving
    /// an unset handoff limit's default. Without
    /// one it asks nothing and names the flags for whatever is unset. Naming
    /// a group's flag handles just that group: set with a value, asked without.
    /// Refuses, changing nothing, lead defaults that would make a valid herd
    /// invalid, naming each.
    Setup(SetupArgs),
    /// Set up the split credentials of a herd whose lead has merge off and
    /// `merge_guard = "credentials"` (D83, D95), as your own gh login: makes
    /// the lead's deploy key in the config dir if missing, adds it to the
    /// herd's GitHub repo with write access, creates or updates the rulesets
    /// `loopherd: default branch` (updates and deletions only through a PR
    /// merged by an admin) and `loopherd: no force-push` (deploy keys bypass
    /// it only with `rebase` on), then says how to create and store the
    /// lead's token, which GitHub makes only in the web UI. Safe to re-run.
    MergeGuard { herd: String },
    /// Start the herd's lead member, lead-<herd>, from its herd file's [lead] table,
    /// in a detached worktree of the same name. Exits 3 and 5 as spawn does.
    Lead(LeadArgs),
    /// Retire members whose template's done check exits 0, then fill the herd's
    /// free slots with members, one per task its queue's source prints.
    /// Exits 3 when a member is blocked at startup, 4 when the only errors are
    /// malformed source lines, and 1 on any other error.
    Feed {
        herd: String,
        /// Run the source and done checks and print what would happen, with the source's
        /// stderr notes; retire and spawn nothing.
        #[arg(long)]
        dry_run: bool,
        /// Seconds to wait for each agent to become idle.
        #[arg(long, default_value_t = 60)]
        ready_timeout: u64,
    },
    /// Pause a herd: its `feed` retires finished members but spawns none. Prompts nobody.
    Pause {
        #[command(flatten)]
        herds: HerdsArg,
        /// Why, shown by status and view; replaces an existing pause's reason.
        #[arg(long)]
        reason: Option<String>,
    },
    /// Lift a herd's pause and print the step that gets it workers again. Prompts nobody.
    Resume {
        #[command(flatten)]
        herds: HerdsArg,
    },
    /// Mark a ledger entry finished so revive leaves it alone. Without --close, changes only the ledger.
    /// Refuses a member herdr shows working or blocked, or shows idle with no
    /// done, question or handoff report since its last start, unless --force.
    Retire {
        name: String,
        /// Also close its tab, and remove its clone if clean and merged or pushed
        /// (a linked worktree and its branch: if clean and merged).
        /// Works on an already-retired entry, to finish or retry cleanup.
        #[arg(long)]
        close: bool,
        /// Retire it even if it may still be at work.
        #[arg(long)]
        force: bool,
        /// With --close, close this tab, which you've checked is its, even where
        /// retire would keep it; on Windows its pane's processes are stopped too.
        #[arg(long, requires = "close", value_name = "TAB_ID")]
        tab: Option<String>,
    },
    /// Let `feed` spawn a retired member's name again, for a task it left
    /// unfinished. Deletes its local branch and worktree so the new member
    /// starts afresh, refusing while the branch has changes not all in the base
    /// unless told to keep or drop them, and deletes its branch on origin,
    /// refusing while an open PR is on it unless told to drop it. Marks the
    /// name released only once origin's branch is gone, so feed skips it
    /// until a rerun finishes. Refuses a member not retired or whose tab
    /// may be open. For a name another machine reserved over 30 minutes ago
    /// and never recorded a member for, clears that reservation instead.
    Release {
        name: String,
        /// Leave its branch and worktree; the new member starts from them.
        #[arg(long, conflicts_with = "drop_branch")]
        keep_branch: bool,
        /// Delete its branch and worktree even with changes not all in the base,
        /// or an open PR on its origin branch.
        #[arg(long)]
        drop_branch: bool,
    },
    /// Resume ledger agents after a herdr restart or a closed tab.
    Revive {
        /// Print what would happen; start nothing and leave the ledger alone.
        #[arg(long)]
        dry_run: bool,
        /// Only this ledger entry.
        #[arg(long)]
        name: Option<String>,
        /// As herdr's startup hook: only entries recorded on this herdr's socket.
        /// It starts alive leads' brokers; only with [herdr_plugin]
        /// revive_on_startup = true in config.toml does it also resume members,
        /// noting what it did to each lead whose watch isn't running.
        #[arg(long, conflicts_with = "name")]
        startup: bool,
        /// Resume an entry that revive skipped because no herdr socket is
        /// recorded to show the workspace is its own, once you have checked it
        /// is. Records this herdr's socket and the workspace's label on it.
        #[arg(long, requires = "name")]
        same_workspace: bool,
    },
    /// List the shepherds, then ledger members by herd, with herdr's live
    /// status; read-only.
    /// Exits 2 when herdr is unreachable, or 3 when its `agent list` reply is
    /// malformed, showing every status as unknown.
    Status {
        /// Also show retired entries and herds with only retired entries.
        #[arg(long)]
        all: bool,
        /// List live herdr agents missing from the ledger, not just count them.
        #[arg(long)]
        strays: bool,
        /// Print JSON. Its shape is unstable.
        #[arg(long)]
        json: bool,
    },
    /// How each herd's work flowed: per retired member, time to its first
    /// `done` report, review rounds, time waiting on merge and in total, and
    /// tokens: `in` read (input + cache write + cache read) and `out` written,
    /// over its sessions and their subagents. `-` when retire recorded none and
    /// the transcripts are gone, the mailbox can't be read, or Claude's dir
    /// can't be found. The `outcome` column is how the run ended: `merged`
    /// (feed retired it with its template's `merged` check passing), `closed`
    /// (feed retired it without that), `released` (`loopherd release`),
    /// `retired` (`loopherd retire`, with or without `--close`), or `-` for a
    /// run retired before outcomes were recorded. A summary per herd counts
    /// each outcome and gives medians and maxima over `merged` runs only,
    /// repeated per template within the herd; open members are listed apart.
    /// A run from an attended template is marked `(attended)` in its row and
    /// its template's line, and left out of the herd's summary. A lead overhead line gives the lead's tokens within `--since` and
    /// `--until`; the lead gets no row. `gates`, `re-gates`, `gate time` and
    /// `lead wait` (the first unanswered `done` to the lead's next gate, PR
    /// review or merge)
    /// come from the gate runs the lead's broker records. A `fold = true`
    /// template's member gets one row across its released lives: `lives`
    /// counts them and `waited` sums the gaps between them; `-` otherwise. To judge a template or prompt change,
    /// run it over the window before and the window after. Read-only, and
    /// marks no report read.
    Stats {
        /// Only this herd.
        #[arg(long)]
        herd: Option<String>,
        /// Only members started on or after this date (2026-11-01, midnight UTC) or RFC 3339
        /// time with `Z` or an offset.
        #[arg(long, value_parser = stats::parse_since)]
        since: Option<SystemTime>,
        /// Only members started before this, in `--since`'s forms, so a date leaves
        /// that day out; with `--since` it bounds a window, to compare one against
        /// another.
        #[arg(long, value_parser = stats::parse_since)]
        until: Option<SystemTime>,
        /// Print JSON, with tokens split per model into input, cache write, cache
        /// read and output.
        #[arg(long)]
        json: bool,
    },
    /// The herd view as a live TUI, refreshed every 2s. Read-only except that
    /// Enter focuses the selected agent's or shepherd's pane in herdr, `t` saves the theme it
    /// switches to as `view.theme` in config.toml, `s` focuses the
    /// selected row's shepherd or, run in a pane, starts one beside the view as `view.layout`
    /// places it, and `v` moves a shepherd in the view's tab to the other
    /// layout, saving it as `view.layout`.
    View {
        /// Start with retired entries shown (toggle with `a`).
        #[arg(long)]
        all: bool,
        /// Start with strays listed (toggle with `x`).
        #[arg(long)]
        strays: bool,
        /// Open the view in a herdr pane beside the shepherd's, on the side
        /// `view.layout` picks (else beside $HERDR_PANE_ID's, else in the
        /// plugin's popup) instead of here.
        #[arg(long, conflicts_with_all = ["all", "strays"])]
        beside_shepherd: bool,
        /// Open the view in the plugin's popup instead of here.
        #[arg(long, conflicts_with_all = ["all", "strays", "beside_shepherd"])]
        in_popup: bool,
    },
    /// herdr's link handler for a Ctrl-clicked GitHub PR: shows the open member
    /// that owns it in the plugin's popup, found by a report naming the PR or
    /// by the PR's head branch, and opens any other http(s) link in the browser.
    Pr {
        /// The clicked link; defaults to $HERDR_PLUGIN_CLICKED_URL.
        url: Option<String>,
        /// Be the popup: print $LOOPHERD_PR_MEMBER's card for the PR at
        /// $LOOPHERD_PR_URL and wait for q or Escape.
        #[arg(long, conflicts_with = "url")]
        popup: bool,
    },
    /// Send a ledger entry's stored prompt to its live agent, e.g. after spawn exited 3.
    Prompt {
        name: String,
        /// Send it even if it was already sent.
        #[arg(long)]
        force: bool,
    },
    /// Message a live member, refusing while its pane shows a subagent's view,
    /// then confirm it went working.
    Tell {
        name: String,
        #[arg(
            required_unless_present = "text_file",
            conflicts_with = "text_file",
            allow_hyphen_values = true
        )]
        text: Option<String>,
        #[arg(long)]
        text_file: Option<PathBuf>,
    },
    /// Print a live member's last lines of output, unwrapped, as `herdr agent
    /// read --source recent-unwrapped` does. Read-only.
    Read {
        name: String,
        /// How many lines, up to 1000.
        #[arg(long, default_value_t = read::DEFAULT_LINES as u64,
              value_parser = clap::value_parser!(u64).range(1..=read::MAX_READ_LINES as u64))]
        lines: u64,
    },
    /// Run the herd file's `[lead] gate` commands on a commit pushed to origin,
    /// merged with origin's default branch, in the lead's broker outside its
    /// sandbox. Prints the sha checked and pass, or the failing command's tail.
    Gate {
        /// The commit to check, as a sha of 7 to 40 hex digits: a PR's head.
        sha: String,
        /// The origin branch to merge, as a stacked PR's base; default: origin's default branch.
        #[arg(long)]
        base: Option<String>,
    },
    /// Give a member that wrote its handoff a fresh session in the same pane:
    /// sends it /clear, waits for the ledger to follow the new session, then
    /// prompts it to read its handoff. Refuses unless its last stop is finished.
    Restart {
        #[arg(required_unless_present = "own")]
        name: Option<String>,
        /// Skip the checks that it handed off and is finished since. A /clear sent
        /// mid-turn waits for that turn, then drops whatever the handoff doesn't
        /// record: that turn's work, background tasks and crons.
        #[arg(long)]
        force: bool,
        /// Restart the lead in this pane once its turn ends: starts a detached
        /// waiter that runs the plain restart after its stop since the handoff
        /// reads finished, giving up after 30 minutes with a note. From the
        /// shepherd's recorded pane, unless `[shepherd] self_restart = false`, it also
        /// waits until the human leaves the pane alone for `[shepherd]
        /// self_restart_quiet` minutes (default 5), and any prompt there cancels it.
        #[arg(long = "self", id = "own", conflicts_with_all = ["name", "force"])]
        own: bool,
        /// Skip the /clear and send only the handoff prompt, setting the handoff
        /// aside and recording the start, for a pane a timed-out restart left
        /// showing a cleared session. Refuses, without --force, when nothing
        /// shows a /clear came first.
        #[arg(long, conflicts_with = "own")]
        resume_prompt_only: bool,
    },
    /// The detached waiter `restart --self` starts.
    #[command(hide = true)]
    RestartWait { name: String },
    /// Hand a PR's wait for CI, its gate and its merge to the lead's broker.
    ///
    /// The broker answers at once. A detached waiter waits for every check on the
    /// head, gates it, then merges with `--match-head-commit <SHA>` when the
    /// herd's `[lead] merge` is on, else asks the human to. It merges with
    /// `--squash`, or `--merge` for a herd that declines `squash-merge`. It wakes
    /// the lead with a `land` report whenever it stops without merging or asking,
    /// such as on a failed check, gate or merge, a conflict or a moved head, and
    /// on a merge no `merged` check will report.
    Land {
        pr: u64,
        /// The PR's full head sha, the commit that is checked and merged.
        sha: String,
    },
    /// The detached waiter `land` starts.
    #[command(hide = true)]
    LandWait { lead: String, pr: u64, sha: String },
    /// The detached broker `lead` and `revive` start for a lead (D98).
    #[command(hide = true)]
    Broker {
        lead: String,
        /// Runs the startup checks a broker for <LEAD> would, then exits.
        #[arg(long)]
        check: bool,
    },
    /// Put lead <LEAD>'s broker on this loopherd binary, as after a merge that
    /// changes the broker: asks the running one to stop once its request in
    /// flight is answered, then starts a new one, which serves the requests
    /// still queued. With none running it just starts one. A broker still
    /// busy after 4 hours is left running and the command fails, naming its pid.
    /// The shepherd's or the human's; refused from a lead.
    BrokerRestart { lead: String },
    /// Leave a report for the shepherd from the member running in this pane.
    /// The one command members run against the real state dir.
    Report {
        #[arg(long, value_enum, default_value_t = Kind::Note)]
        kind: Kind,
        /// Report as this member instead of the one whose pane is $HERDR_PANE_ID.
        #[arg(long = "as")]
        as_name: Option<String>,
        text: String,
    },
    /// Write the handoff of the member running in this pane from stdin, to
    /// its own `handoffs/<name>/handoff.md` in the state dir.
    Handoff,
    /// Take one more Git LFS lock for the member running in this pane, as
    /// its card's `locks:` line does: recorded in the repo's lock ledger,
    /// and failing at once, naming the holder, when it is held elsewhere.
    Lock {
        /// A path or glob relative to the repo root, naming files
        /// `.gitattributes` marks `lockable`.
        path: String,
    },
    /// Focus the live shepherd's pane, as the herd view's `s` finds it, only
    /// while the human is still looking at the given pane; otherwise change
    /// nothing. Exits 0 saying what it did, so an attended member can tell the
    /// human to switch back themselves when it focused nothing; fails only when
    /// it has no pane to check or can't open loopherd's state.
    FocusShepherd {
        /// The pane the human must be on; defaults to $HERDR_PANE_ID.
        #[arg(long, value_name = "PANE")]
        if_on: Option<String>,
    },
    /// Print members' unread reports, questions first, and mark them read.
    Reports {
        /// Only these members, retired ones included.
        names: Vec<String>,
        /// Only members of this herd.
        #[arg(long)]
        herd: Option<String>,
        /// Print every report, read or not, and mark none read.
        #[arg(long)]
        all: bool,
        /// Only entries at or after this: a date (2026-11-01), an RFC 3339 time
        /// (2026-11-01T12:00:00Z), a time as printed (2026-11-01 12:00 UTC), or a
        /// span back from now (30m, 2h, 1d). Needs --all.
        #[arg(long, requires = "all", value_parser = since_now)]
        since: Option<SystemTime>,
        /// Only the last N entries, after the other filters. Needs --all.
        #[arg(long, value_name = "N", requires = "all", value_parser = at_least_one)]
        tail: Option<NonZeroUsize>,
    },
    /// Claude's Stop and StopFailure hook: records the stop, read from the hook
    /// input on stdin, in the mailbox of the member running in this pane. Once per
    /// session past the member's context limit, it blocks the stop instead and asks
    /// for a handoff. Outside a member's pane it records nothing. Set up by install-hook.
    StopHook,
    /// The herdr plugin's hook on pane.agent_status_changed, pane.exited,
    /// pane.closed, tab.closed, workspace.closed and pane.moved: records a
    /// member going blocked, or its pane, tab or workspace going, in its
    /// mailbox for the next watch, and follows a member's pane moved to
    /// another tab or workspace in the ledger. Reads HERDR_PLUGIN_EVENT
    /// and HERDR_PLUGIN_EVENT_JSON; any other pane, tab or workspace records
    /// nothing.
    HerdrEventHook,
    /// Claude's SessionStart hook: when a member's Claude is cleared or resumed,
    /// points its ledger entry at the new session, read from the hook input on
    /// stdin. Outside a member's pane it changes nothing. Set up by install-hook.
    SessionHook,
    /// Claude's UserPromptSubmit hook: clears the label a watch or a lead's
    /// question left on this pane's herdr sidebar row, as the human is answering;
    /// a background task's notification keeps it. Elsewhere it does nothing.
    /// Set up by install-hook.
    PromptHook,
    /// Claude's SubagentStart and SubagentStop hook: records a subagent the
    /// member in this pane starts or finishes, read from the hook input on stdin,
    /// in its mailbox, for `view` and `status`. Neither wakes a watch. Outside a
    /// member's pane it records nothing. Set up by install-hook.
    SubagentHook,
    /// Claude's PermissionRequest hook: notes the tool and what it would run
    /// as the reason for the block herdr's plugin or a watch next records for
    /// the member in this pane, for `view`, `watch` and notifications. Outside
    /// a member's pane it notes nothing. Set up by install-hook.
    PermissionHook,
    /// Claude's PreToolUse hook on Bash: in a lead's pane, denies a merge, install,
    /// rebase or force-push its switches leave to the human, and any
    /// `loopherd restart --force`, `pause`, `resume`, `herd set`, `herd unset`,
    /// `herd remove` or
    /// `lead-defaults --set`, `config set`, `config unset` or `setup`, or
    /// `scripts/install --lead-defaults` or `--context`,
    /// read from the hook input on stdin, by printing a
    /// deny decision. Elsewhere it prints nothing.
    /// Always exits 0. Set up by install-hook.
    ToolHook,
    /// A credentials member's PreToolUse hook on Read and Grep: denies a path
    /// that resolves into `/proc`, read from the hook input on stdin. Always
    /// exits 0 once it has read the input. Set up in the member's settings.
    #[command(hide = true)]
    FileHook,
    /// Send one notification for `watch`, detached from it: runs the command
    /// within 30s and notes a failure in the member's mailbox.
    #[command(hide = true)]
    NotifyRun {
        #[arg(long)]
        member: String,
        #[arg(long, value_enum)]
        sender: notify::Sender,
        #[arg(last = true, required = true)]
        args: Vec<String>,
    },
    /// Check this machine's loopherd setup: loopherd's hooks in Claude's
    /// settings, the binary they call against the `loopherd` on PATH, herdr's
    /// server and version, whether loopherd's herdr plugin is installed,
    /// enabled and at loopherd's version (warnings only), whether a newer
    /// loopherd release is out (a warning), config.toml, herd files and their
    /// repos, the ledger, pause files, mailboxes and members' panes, and with
    /// `--trackers` each herd's `source` and `backlog`. Only reads. Prints
    /// each warning and failure with the command that fixes it, and an info
    /// line per herd with new features from `herd upgrade`, then
    /// `doctor: <n> ok, <n> warnings, <n> failures`. Exits 0 when clean, or
    /// only info or warnings, 1 on any failure, 2 when it couldn't run.
    ///
    /// The release check gives up after 5s, says nothing when the lookup
    /// fails or a version can't be parsed, and is skipped on native Windows,
    /// with `LOOPHERD_DOCTOR_OFFLINE` set, with `doctor.release_check = false`
    /// in `config.toml`, when `config.toml` can't be read or parsed, or when
    /// the config or state dir can't be found.
    Doctor {
        /// List every check, not only the info lines, warnings and failures.
        #[arg(long)]
        verbose: bool,
        /// Print every check and the counts as JSON.
        #[arg(long)]
        json: bool,
        /// Check this file instead of $CLAUDE_CONFIG_DIR/settings.json or ~/.claude/settings.json.
        #[arg(long)]
        settings: Option<PathBuf>,
        /// Check the skill `install-hook --skills-dir <dir>` wrote, in place of the linked one.
        #[arg(long, value_name = "dir")]
        skills_dir: Option<PathBuf>,
        /// Also run each herd's `source` and `backlog` from its repo, paused
        /// herds included, 30s each; a nonzero exit or timeout fails. With
        /// `--verbose` or `--json`, shows each exit status and task count, never
        /// task lines.
        #[arg(long)]
        trackers: bool,
        /// Check only this herd's file, repo, state and trackers; the install,
        /// herdr and config checks still run.
        herd: Option<String>,
    },
    /// Print one of loopherd's user docs, the references `install-hook` writes
    /// beside the skill. Without a topic, list the topics.
    Docs {
        /// getting-started, tour, setup, install, glossary, herd-file, runbook or authority.
        topic: Option<String>,
    },
    /// On a machine joined to an authority: publish the herds `[shared]` in
    /// config.toml lists, which `loopherd herd share <herd>` adds to, and run
    /// the requests other devices write there, once each. Beside that, send the
    /// writes and pane states of its members of followed herds, run the
    /// requests addressed to it there, and keep those herds' fold here. Reads
    /// `[shared]` again as it runs. One runs at a time; it runs until stopped.
    Host,
    /// Serve herd logs over TLS to paired devices (docs/protocol.md).
    Authority {
        #[command(subcommand)]
        action: AuthorityAction,
    },
    /// Bring loopherd up to date the way install.toml in the config dir says
    /// it was installed. A release install runs the target release's own
    /// install.sh, or install.ps1 on Windows, never moving to an older
    /// release unless --version names it. A source install fast-forwards its
    /// checkout's default branch and runs scripts/install --update, refusing
    /// a dirty tree or another branch. Either replaces the installed loopherd
    /// (~/.local/bin/loopherd, or on Windows the one on Path), then runs that binary's
    /// `loopherd herd upgrade`, which on a terminal offers each herd's new
    /// features and asks `Apply? [Y/n]`; skipped for a release older than
    /// v0.2.1, the first release with `herd upgrade`.
    Update {
        /// Only report whether a newer release or commits are out, and how
        /// many new features herds have waiting for `herd upgrade`: exits 0
        /// up to date, 1 behind, 2 when it couldn't check.
        #[arg(long, conflicts_with = "version")]
        check: bool,
        /// Install this release, older or the current one included; release
        /// installs only.
        #[arg(long, value_name = "vX.Y.Z")]
        version: Option<String>,
    },
    /// Add loopherd's Stop, StopFailure, SessionStart, PreToolUse, UserPromptSubmit, SubagentStart,
    /// SubagentStop and PermissionRequest hooks to Claude's user settings, calling this binary, and write the `--skill` router as the loopherd
    /// skill; safe to re-run. Backs the settings file up before changing it.
    InstallHook {
        /// Take loopherd's hooks and skill out instead.
        #[arg(long)]
        remove: bool,
        /// Edit this file instead of $CLAUDE_CONFIG_DIR/settings.json or ~/.claude/settings.json.
        #[arg(long)]
        settings: Option<PathBuf>,
        /// Write the skill straight to <dir>/loopherd/SKILL.md. Without it, the skill goes
        /// in ~/.agents/skills/loopherd, linked from skills/loopherd beside the settings
        /// file; with --settings outside the claude dir, both sit in the settings file's
        /// directory. Without HOME, the skill is left out.
        #[arg(long, value_name = "dir")]
        skills_dir: Option<PathBuf>,
    },
    /// Bind keys to the herdr plugin's actions in herdr's config.toml
    /// ($HERDR_CONFIG_PATH, else herdr/config.toml in $XDG_CONFIG_HOME or
    /// ~/.config): prefix+m opens the herd view, prefix+shift+m the view beside
    /// the shepherd. Skips an action already bound and a key the config or
    /// herdr's defaults hold; safe to re-run. Backs the file up before changing
    /// it and reloads a running herdr server's config.
    InstallHerdrKeys {
        /// Take out only the bindings this adds instead.
        #[arg(long)]
        remove: bool,
    },
    /// Allow the shepherd's routine loopherd commands in Claude's user settings: the
    /// lead's list plus watch, broker-restart, lead, spawn and shepherd reply, each as `Bash(loopherd
    /// <cmd>)` and `Bash(loopherd <cmd> *)`. Records the rules it adds to each settings
    /// file in `allows` in the state dir; one already there is yours and never recorded
    /// or removed. A
    /// re-run adds new rules and drops recorded ones no longer in the set, and leaves
    /// out a recorded rule you deleted. Backs the settings file up before changing it.
    InstallAllows(InstallAllowsArgs),
    /// Print the oldest herdr loopherd supports, for the installer's herdr offers.
    #[command(hide = true)]
    MinHerdr,
    /// Print the installers' end-of-install summary: each choice and the
    /// command that changes it.
    #[command(hide = true)]
    InstallSummary(InstallSummaryArgs),
    /// Block until a member needs the shepherd, print what happened, and exit:
    /// an unread report (marked read), a stop from the Stop hook that leaves a
    /// member paused, finished or failed, or one going blocked or gone in
    /// herdr. Polls every 2s, read-only toward herdr. Run from a lead's pane it
    /// reads that lead's herd's workers. Otherwise it is a shepherd's, named
    /// as `shepherd claim` names it, and reads the leads and unled herds
    /// whose herd file names that shepherd (the default `shepherd`: every
    /// herd naming none), and the members in no herd it spawned. One watch
    /// per reader at a time, and only
    /// with loopherd's Stop, StopFailure and SessionStart hooks installed. Run
    /// from no member's pane, it adds `shepherd handoff <n>k over <limit>k`
    /// once per session when its caller's Claude is past the shepherd's limit,
    /// and `shepherd context limit …` once per session when that percentage
    /// limit grew with a newly known model's window.
    /// It exits with `<herd> drained` (a lead's) or `all drained` (the
    /// shepherd's) once the herds it reads are paused with nothing in flight.
    /// When one of them is shared or followed, `all drained` is said once a
    /// drain: re-arm the shepherd's watch after it, and it stays up for
    /// messages from the phone or web page.
    Watch {
        /// Only members of these herds, each one this shepherd's; a led herd
        /// narrows the shepherd to its lead.
        herds: Vec<String>,
        /// Give up after this many seconds, exiting 2 with no output unless a
        /// shepherd handoff or context limit line is due.
        #[arg(long)]
        timeout: Option<u64>,
        /// Check for the hook in this file instead of $CLAUDE_CONFIG_DIR/settings.json or ~/.claude/settings.json.
        #[arg(long)]
        settings: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum AuthorityAction {
    /// Serve the log of each herd `[shared]` in config.toml lists, and those
    /// other devices publish, on the addresses given, or else those `[authority]
    /// listen` names there; refuses to start with neither. Runs until stopped.
    /// Its first start lists the herds it served before, and `loopherd herd
    /// share` lists another.
    Serve {
        /// An address to listen on, such as 0.0.0.0:7443; repeat for more.
        #[arg(long = "listen", value_name = "ADDR")]
        listen: Vec<SocketAddr>,
    },
    /// Print a one-time pairing code, good for 10 minutes, and the `join
    /// … --pin …` command a laptop runs, its pin this authority's certificate
    /// fingerprint. A new code replaces the last;
    /// only its hash is kept, in authority/pairing.json, which a running
    /// `serve` reads. The device it pairs belongs to the person named. Also
    /// prints a QR of the phone page's link with the code, for a phone to scan.
    Pair {
        /// Whose device it is: a person, made an operator when no one has
        /// that name yet; defaults to the owner person.
        #[arg(long)]
        person: Option<String>,
        /// Where a phone reaches `serve`, as https://<host>:<port>, the port
        /// 443 when left out; defaults to the first `[authority] listen`
        /// address that isn't loopback, a 0.0.0.0 one named by this machine's
        /// LAN address.
        #[arg(long)]
        url: Option<String>,
    },
    /// Pair this machine with the authority at <url> (https://<host>:<port>,
    /// where the port may be left out and is then 443):
    /// check its certificate, ask for the code `pair` printed there, keep the
    /// token in the config dir's authority/private/token.json and set
    /// `authority = "<url>"` in config.toml. Without --pin the certificate
    /// must chain to a root this machine trusts; a self-signed one is refused.
    /// This machine's own herds stay private and keep running. Refuses on a
    /// machine that serves an authority, while it has unretired members of
    /// herds it follows on another authority, and over a herd here named like
    /// one it would follow. Joining another URL empties `[shared]`, so this
    /// machine shares no herd until the next `loopherd herd share`.
    Join {
        url: String,
        /// Pin the authority's certificate to this SHA-256, 64 hex digits, as
        /// the `join` command `loopherd authority pair` prints; the code is
        /// asked for only once the certificate matches.
        #[arg(long, value_name = "SHA256")]
        pin: Option<String>,
        /// The name the authority lists this machine under, and its members'
        /// host label; defaults to the label it has, `host` in config.toml or
        /// its hostname. Another one is refused while unretired members carry
        /// the label.
        #[arg(long)]
        device: Option<String>,
        /// Follow only this herd of the authority's; repeat for more. Sets
        /// `follow` in config.toml. Without it `follow` stays as it is, which
        /// unset follows every herd.
        #[arg(long, value_name = "HERD")]
        follow: Vec<String>,
        /// Also print how to share this machine's herds, which stay private
        /// until `loopherd herd share <herd>`.
        #[arg(long)]
        host: bool,
    },
    /// Follow <herd>, one another machine publishes, adding it to `follow` in
    /// config.toml. Refuses a name a herd file here has.
    Follow { herd: String },
    /// Stop following <herd>, so it is in no listing here and none of its
    /// members or leads start here. Without a `follow` in config.toml, writes
    /// every other followed herd there, so herds published later aren't
    /// followed. Refuses while this machine has unretired members of the herd.
    Unfollow { herd: String },
    /// List the paired devices, whose each is, and when each paired.
    Devices,
    /// Unpair a device: its token stops working and its open sockets close at once.
    Revoke { device: String },
    /// List the people paired devices belong to: role, linked GitHub login,
    /// devices, and when removed.
    People {
        #[command(subcommand)]
        action: Option<PeopleAction>,
    },
    /// Revoke every device of a person's and mark them removed, so history
    /// still names them. Refuses to remove the last owner or a herd's keeper.
    RemovePerson { name: String },
}

#[derive(Subcommand)]
enum PeopleAction {
    /// Change a person's role, or link their GitHub login (`--github ""`
    /// unlinks it). Refuses to leave the authority with no owner.
    Set {
        name: String,
        #[arg(long)]
        role: Option<RoleArg>,
        #[arg(long)]
        github: Option<String>,
    },
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum RoleArg {
    /// May do everything, people and herd files included.
    Owner,
    /// May run herds: feed, tell, pause and resume.
    Operator,
}

impl From<RoleArg> for serve::Role {
    fn from(role: RoleArg) -> Self {
        match role {
            RoleArg::Owner => serve::Role::Owner,
            RoleArg::Operator => serve::Role::Operator,
        }
    }
}

#[derive(Subcommand)]
enum ShepherdAction {
    /// Run at a shepherd session's start, in its herdr pane: resolve the
    /// session's name (loopherd's record of this pane, the pane's herdr name
    /// `shepherd` or `shepherd-<name>`, then the herds whose repo holds the
    /// cwd), and name the pane that unless a live shepherd holds it. Prints
    /// the name and its herds; a rename that fails other than on a taken name
    /// warns and exits 0. Exits 3 when the name can't be told, printing the
    /// choices; 4 when a live shepherd holds it, printing its pane and herds;
    /// 5 when herdr gives the name to another agent meanwhile, printing how
    /// to undo a split; 6 when herdr can't be read, claiming nothing.
    Claim {
        /// Give these herds a new shepherd, `shepherd-<name>`, through `herd
        /// set`, then claim it.
        #[arg(long, num_args = 1.., value_name = "HERD")]
        split: Vec<String>,
        /// Claim this name, `shepherd`, `shepherd-<name>` or `<name>`, rather
        /// than resolve one; with --split, the new shepherd's (default: the
        /// one herd's).
        #[arg(long)]
        name: Option<String>,
    },
    /// Answer a message from the phone page, `<herd>/<seq>` as the watch
    /// printed it, on the page. Runs on the herd's host or a joined machine
    /// of its keeper, as often as needed per message; refused from a lead or
    /// a member, and for a message no watch has claimed.
    Reply {
        #[arg(value_name = "HERD/SEQ")]
        message: MessageId,
        #[arg(
            required_unless_present = "text_file",
            conflicts_with = "text_file",
            allow_hyphen_values = true
        )]
        text: Option<String>,
        /// Read the reply from this file, as for one holding quotes or backticks.
        #[arg(long)]
        text_file: Option<PathBuf>,
    },
}

/// A phone message as its watch line names it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct MessageId {
    herd: String,
    seq: u64,
}

impl std::str::FromStr for MessageId {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let named = text.rsplit_once('/').filter(|(herd, _)| !herd.is_empty());
        named
            .and_then(|(herd, seq)| {
                let seq = seq.parse().ok()?;
                let herd = herd.into();
                Some(MessageId { herd, seq })
            })
            .ok_or_else(|| "name the message as its watch line does, such as alpha/12".into())
    }
}

#[derive(Subcommand)]
enum HerdAction {
    /// Print the key's value as TOML; exits 1 if it isn't set.
    ///
    /// Keys are those listed by `loopherd herd set --help`.
    Get { herd: String, key: String },
    /// Set the key to a TOML value (`true`, `3`, `"x"`, `["a", "b"]`), creating
    /// missing tables; `shepherd` takes its name unquoted. Refuses, changing
    /// nothing, a file `loopherd herds` would call invalid.
    #[command(after_long_help = herd::keys_help())]
    Set {
        herd: String,
        key: String,
        value: String,
    },
    /// Remove the key; succeeds if it isn't set. Refuses, changing nothing, a
    /// file `loopherd herds` would call invalid.
    ///
    /// Keys are those listed by `loopherd herd set --help`.
    Unset { herd: String, key: String },
    /// Offer the herd, or every herd, each change newer `loopherd init` writes
    /// that it lacks: its id, why, and a diff, then `Apply? [Y/n]`. A no, or a
    /// yes to `Stop offering this?` for a change its own value blocks, adds the
    /// id to the herd file's `declined`. Backs a file up to `<file>.bak-<time>`
    /// before its first write. Without a terminal it changes nothing and lists
    /// each herd's pending ids.
    Upgrade { herd: Option<String> },
    /// Delete a finished herd: its herd file, its pause, its `[lead]`
    /// `prompt_file` when that lies in the herds dir and no other herd file
    /// names it, and every run of the herd in the ledger, archived ones
    /// included, and its recorded gate runs. A member's mailbox and handoffs go with its entry, unless the
    /// entry still holds another herd's run: then the newest such run becomes
    /// the entry and the name keeps its files.
    /// Refuses, changing nothing, while any member (lead included) is not
    /// retired, ran on another herdr session, or herdr may still show its
    /// agent or pane, or herdr can't be reached. Never touches worktrees, branches or tabs; `retire --close`
    /// does that.
    Remove {
        herd: String,
        /// Print every path and ledger entry it would remove; change nothing.
        #[arg(long)]
        dry_run: bool,
        /// Keep the ledger entries, mailboxes and gate runs, so `stats` still counts them.
        #[arg(long)]
        keep_history: bool,
    },
    /// Rename a finished herd, so its next lead resumes under the new name:
    /// its herd file and the prompt files in the herds dir named for it that
    /// no other herd file names, its pause, every run of it in the ledger,
    /// archived ones included, its recorded gate runs, and its lead's mailbox
    /// and handoffs. Members keep their names. Prints the steps left to you,
    /// such as relabeling its tasks on the tracker. Refuses, changing
    /// nothing, while any member (lead included) is not retired or may still
    /// be open, as `remove` does, when herdr can't be reached, or when the
    /// new name can't be a herd's or already has a herd file or history. If
    /// it is interrupted, run it again to finish.
    Rename { old: String, new: String },
    /// Share one of this machine's herds: publish it to the authority this
    /// machine joined, or on the `serve` it runs, for everyone on the account to read, and leave the
    /// others private. Its lead and members keep running. Says what goes up
    /// and asks first, lists the herd in `[shared]` in config.toml, and
    /// returns once all of it is published; `loopherd host`, or `serve`, keeps
    /// it up to date from then on. Members retired before now stay here with their
    /// mailboxes, as do gate runs that ended before now.
    ///
    /// Refuses, changing nothing, unless this machine is paired as an
    /// owner's device and `loopherd host` runs, or its own `serve` does; for a name another device
    /// publishes; for a herd with an event larger than the authority takes;
    /// and while this machine has unretired members of herds it follows. No
    /// command undoes it yet.
    Share {
        herd: String,
        /// Share without asking.
        #[arg(long)]
        yes: bool,
        /// Print each event it would send, one JSON object a line; send and change nothing.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Args)]
struct InstallAllowsArgs {
    /// Take out only the recorded rules still in the settings.
    #[arg(long)]
    remove: bool,
    /// Refresh only an install whose record exists; otherwise change nothing.
    #[arg(long, conflicts_with = "remove")]
    update: bool,
    /// Edit this file instead of $CLAUDE_CONFIG_DIR/settings.json or ~/.claude/settings.json.
    #[arg(long)]
    settings: Option<PathBuf>,
    /// Print the commands the rules allow, for the installer's offer.
    #[arg(long, hide = true, conflicts_with_all = ["remove", "update", "settings"])]
    commands: bool,
}

#[derive(Args)]
struct InstallSummaryArgs {
    /// The installed loopherd.
    #[arg(long)]
    binary: PathBuf,
    /// The release tag a release installer installed.
    #[arg(long)]
    release: Option<String>,
    /// The file the extras' offers wrote their outcomes to.
    #[arg(long)]
    extras: Option<PathBuf>,
    #[arg(long)]
    settings: Option<PathBuf>,
}

#[derive(Args)]
struct SetupArgs {
    /// Ask every group again, current values as defaults.
    #[arg(long, conflicts_with_all = ["lead_defaults", "context", "revive_on_startup"])]
    again: bool,
    /// Ask nothing about the lead defaults: the installers' run.
    #[arg(long, hide = true, conflicts_with_all = ["again", "lead_defaults"])]
    skip_lead_defaults: bool,
    /// Turn these lead switches on and the rest off: a comma list such as
    /// `merge,install`, or `none`. Alone, ask about them again.
    #[arg(long, value_name = "SWITCHES", num_args = 0..=1)]
    lead_defaults: Option<Option<String>>,
    /// Set any of the default handoff limit, the shepherd's and a context
    /// window for every model, in tokens or, for a limit, a percentage of the
    /// window: `limit=65%,shepherd=400k,window=1M`.
    /// A limit over 80% of the window is refused. Alone, ask about them again.
    #[arg(long, value_name = "window=N,limit=N,shepherd=N", num_args = 0..=1)]
    context: Option<Option<String>>,
    /// Whether herdr's startup hook also resumes members and prompts leads
    /// (`true` or `false`); alive leads' brokers start either way. Alone,
    /// ask about it again.
    #[arg(long, value_name = "true|false", num_args = 0..=1)]
    revive_on_startup: Option<Option<String>>,
}

#[derive(Subcommand)]
enum ConfigAction {
    /// Print the key's value; exits 1 if it isn't set.
    Get { key: String },
    /// Set the key, refusing, changing nothing, a token count under 10000,
    /// a switch that isn't `true` or `false`, or a theme `view` doesn't have.
    Set { key: String, value: String },
    /// Remove the key; succeeds if it isn't set.
    Unset { key: String },
}

#[derive(Args)]
#[group(required = true, multiple = false)]
struct HerdsArg {
    herd: Option<String>,
    /// Every herd with a herd file now; a herd added later starts unpaused.
    #[arg(long)]
    all: bool,
}

impl HerdsArg {
    fn herds(&self) -> pause::Herds<'_> {
        match &self.herd {
            Some(herd) => pause::Herds::One(herd),
            None => pause::Herds::All,
        }
    }
}

#[derive(Args)]
struct SpawnArgs {
    /// Defaults to the main checkout of the repo containing the current directory.
    #[arg(long)]
    repo: Option<PathBuf>,
    #[arg(long)]
    name: String,
    /// Run in a worktree for this branch, created if needed.
    #[arg(long)]
    worktree: Option<String>,
    /// Workspace label; defaults to this pane's workspace.
    #[arg(long)]
    workspace: Option<String>,
    #[arg(long, conflicts_with = "prompt_file")]
    prompt: Option<String>,
    #[arg(long)]
    prompt_file: Option<PathBuf>,
    /// Seconds to wait for the agent to become idle.
    #[arg(long, default_value_t = 60)]
    ready_timeout: u64,
    /// The host label of the machine the member runs on; only this machine's.
    #[arg(long, value_name = "LABEL")]
    host: Option<String>,
    /// Passed through to claude.
    #[arg(last = true)]
    claude_args: Vec<String>,
}

#[derive(Args)]
struct InitArgs {
    /// Defaults to the repo's directory name.
    #[arg(long)]
    herd: Option<String>,
    /// What each member's name starts with, as in <PREFIX>-<n>: at most 13
    /// characters. Defaults to the herd name's initials (my-game-herd gives
    /// mgh), or its first 3 characters when it is one word.
    #[arg(long, value_name = "PREFIX")]
    member_prefix: Option<String>,
    /// A command workers run before calling their work done; repeatable.
    /// Suggested from Cargo.toml and package.json when not given.
    #[arg(long = "check", value_name = "CMD", num_args = 1..)]
    checks: Vec<String>,
    /// The gh account every gh call runs as; needed when no logged-in account
    /// matches origin's owner.
    #[arg(long, value_name = "LOGIN")]
    gh_account: Option<String>,
    /// The GitHub repo, for an origin init can't read as one (an ssh host alias).
    #[arg(long, value_name = "OWNER/NAME")]
    repo: Option<String>,
    /// With a local tracker, write the herd without GitHub even when origin
    /// is GitHub: no gh calls and no merged check.
    #[arg(long, conflicts_with_all = ["repo", "gh_account"])]
    no_github: bool,
    /// Where the repo tracks issues, when it has no docs/agents/issue-tracker.md;
    /// asked on a terminal, else github.
    #[arg(long, value_enum)]
    tracker: Option<TrackerArg>,
    /// How an `other` tracker works, in prose, for the tracker doc.
    #[arg(long, value_name = "TEXT")]
    tracker_desc: Option<String>,
    /// How many workers run at once; default 3.
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(i64).range(1..))]
    max: Option<i64>,
    /// Write no [lead] table and no lead prompt.
    #[arg(long)]
    no_lead: bool,
    /// How a lead with merge off is kept from merging; asked on a terminal,
    /// else hook. credentials needs `loopherd merge-guard <herd>` afterwards.
    #[arg(long, value_enum, conflicts_with = "no_lead")]
    merge_guard: Option<herd::MergeGuard>,
    /// The workers' handoff limit in tokens (`120k`) or a percentage of the
    /// window (`50%`); unset, config.toml's default applies.
    #[arg(long, value_name = "LIMIT")]
    context_limit: Option<String>,
    /// Print a unified diff from the files init wrote to what it would write
    /// now, inferring again; write nothing. Exits 1 when they differ, 2 on error.
    #[arg(long)]
    diff: bool,
    /// A template to add, asked on a terminal and left out otherwise; repeatable.
    #[arg(long = "with", value_enum, value_name = "TEMPLATE")]
    with: Vec<init::Template>,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum TrackerArg {
    Github,
    Local,
    Other,
}

#[derive(Args)]
struct LeadArgs {
    herd: String,
    /// Print the resolved lead; create nothing.
    #[arg(long)]
    dry_run: bool,
    /// Seconds to wait for the agent to become idle.
    #[arg(long, default_value_t = 60)]
    ready_timeout: u64,
    /// The host label of the machine the lead runs on; only this machine's.
    #[arg(long, value_name = "LABEL")]
    host: Option<String>,
    /// Passed to claude after [lead].args, else the herd's args.
    #[arg(last = true)]
    claude_args: Vec<String>,
}

#[derive(Args)]
struct AddArgs {
    herd: String,
    template: String,
    /// The template's params, in order.
    params: Vec<String>,
    /// Print the resolved member; create nothing.
    #[arg(long)]
    dry_run: bool,
    /// Seconds to wait for the agent to become idle.
    #[arg(long, default_value_t = 60)]
    ready_timeout: u64,
    /// Leave focus where it is instead of moving to an attended member's pane.
    #[arg(long)]
    no_focus: bool,
    /// The host label of the machine the member runs on; only this machine's.
    #[arg(long, value_name = "LABEL")]
    host: Option<String>,
    /// Passed to claude after the herd's and the template's args.
    #[arg(last = true)]
    claude_args: Vec<String>,
}

/// clap builds every subcommand in one debug frame, which outgrows the 1 MB
/// Windows gives the main thread, so the work runs on a thread of this size (D440).
const STACK: usize = 8 * 1024 * 1024;

fn main() -> ExitCode {
    std::thread::Builder::new()
        .name("main".into())
        .stack_size(STACK)
        .spawn(run)
        .expect("start loopherd's main thread")
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

fn run() -> ExitCode {
    let cli = Cli::parse();
    if cli.skill {
        let Some(name) = cli.section else {
            print!("{}", skill::router());
            return ExitCode::SUCCESS;
        };
        return match skill::section(&name) {
            Some(section) => {
                print!("{section}");
                ExitCode::SUCCESS
            }
            None => {
                eprintln!(
                    "error: the skill has no section `{name}`; try one of: {}",
                    skill::section_names().join(", ")
                );
                ExitCode::from(2)
            }
        };
    }
    let Some(mut command) = cli.command else {
        Cli::command()
            .error(
                ErrorKind::MissingSubcommand,
                "a subcommand or --skill is required; new here? run `loopherd start`",
            )
            .exit();
    };
    let joined = joined_url();
    let route = match own_or_followed(&mut command, joined.as_ref()) {
        Ok(route) => route,
        Err(e) => {
            eprintln!("loopherd {}: {e:#}", member_command(&command));
            return ExitCode::FAILURE;
        }
    };
    // Asked of every member here, as the herd a command is about may not be its caller's.
    let hides_some = !matches!(route, Route::Joined)
        || (hosts_members(&command).is_some() && names_members(&mut command));
    if joined.is_some()
        && hides_some
        && let Some((name, why)) = refused_to_leads(&command)
        && let Ok(everyone) = EmbeddedAuthority::from_env()
        && !(matches!(command, Command::Update { .. }) && own_lead_installs(&everyone))
        && let Err(e) = refuse_from_lead(&everyone, why, by_pane(&command), ledger_free(&command))
    {
        eprintln!("loopherd {name}: {e:#}");
        return ExitCode::FAILURE;
    }
    let (joined, own) = match route {
        Route::Joined => (joined, None),
        Route::Own(own) => (None, Some(own)),
        Route::Both(own, sides) => {
            let url = joined.expect("only a joined machine follows herds").url;
            let (name, result) = own_then_followed(command, *own, &sides, &url);
            return finish(name, result);
        }
    };
    if let Some(joined) = &joined
        && let Some((name, result)) = run_joined(&command, &joined.url)
    {
        if let Some(problem) = &joined.unread_config
            && !name.ends_with("-hook")
        {
            eprintln!("loopherd {name}: warning: {problem}");
        }
        return finish(name, result);
    }
    let hosting = joined.zip(hosts_members(&command));
    // A lead's feed and tell run in its broker, and `loopherd host` queues what they wrote; a read writes nothing.
    let queues = hosting.is_some()
        && !matches!(
            command,
            Command::Feed { .. } | Command::Tell { .. } | Command::Read { .. }
        );
    let authority = match (&hosting, own) {
        (_, Some(own)) => Ok(*own),
        (Some((joined, members)), _) if names_members(&mut command) => {
            hosting_followed(&joined.url, *members)
        }
        (Some((joined, members)), _) => match joined::hosting_from_env(&joined.url, *members) {
            // A followed herd's copy that can't be read stops no private member's hooks.
            Err(e) if is_hook(&command) => private_from_env().map_err(|_| e),
            hosting => hosting,
        },
        (None, _) => EmbeddedAuthority::from_env(),
    }
    .context("ledger");
    // Hooks stayed silent on a joined machine before it hosted members, and still do without a pairing.
    if hosting.is_some() && authority.is_err() && is_hook(&command) {
        return ExitCode::SUCCESS;
    }
    if let Some((name, why)) = refused_to_leads(&command)
        && let Ok(authority) = &authority
        && !(matches!(command, Command::Update { .. }) && own_lead_installs(authority))
        && let Err(e) = refuse_from_lead(authority, why, by_pane(&command), ledger_free(&command))
    {
        eprintln!("loopherd {name}: {e:#}");
        return ExitCode::FAILURE;
    }
    // A command that needs no state still runs without one.
    let state = || -> Result<EmbeddedAuthority> {
        authority.as_ref().cloned().map_err(|e| anyhow!("{e:#}"))
    };
    let (command, result) = match command {
        Command::Spawn(args) => ("spawn", state().and_then(|mut a| run_spawn(&mut a, args))),
        Command::Add(args) => ("add", state().and_then(|mut a| run_add(&mut a, args))),
        Command::Init(args) => ("init", run_init(args, state())),
        Command::Start => ("start", run_start(state())),
        Command::MergeGuard { herd } => ("merge-guard", run_merge_guard(&herd, state())),
        Command::Herds { settings } => ("herds", state().and_then(|a| run_herds(&a, settings))),
        Command::Herd { action } => ("herd", run_herd(action, state())),
        Command::Shepherd {
            action: ShepherdAction::Claim { split, name },
        } => (
            "shepherd claim",
            state().and_then(|a| run_shepherd_claim(&a, &split, name.as_deref())),
        ),
        Command::Shepherd {
            action:
                ShepherdAction::Reply {
                    message,
                    text,
                    text_file,
                },
        } => (
            "shepherd reply",
            tell_text(text, text_file).and_then(|text| {
                let config = herd::config_dir_from_env().context(dirs::Unset::Config)?;
                run_shepherd_reply(&state()?, &own_pairing(&config)?, &message, text)
            }),
        ),
        Command::LeadDefaults { set } => ("lead-defaults", run_lead_defaults(set)),
        Command::Config { action } => ("config", run_config(action)),
        Command::Setup(args) => ("setup", run_setup(args)),
        Command::Lead(args) => ("lead", state().and_then(|mut a| run_lead(&mut a, args))),
        Command::Feed {
            herd,
            dry_run,
            ready_timeout,
        } => (
            "feed",
            state().and_then(|mut a| run_feed(&mut a, herd, dry_run, ready_timeout)),
        ),
        Command::Pause { herds, reason } => (
            "pause",
            state().and_then(|a| run_pause(&a, &herds, reason.as_deref())),
        ),
        Command::Resume { herds } => ("resume", state().and_then(|a| run_resume(&a, &herds))),
        Command::Retire {
            name,
            close,
            force,
            tab,
        } => (
            "retire",
            state().and_then(|mut a| run_retire(&mut a, &name, close, force, tab)),
        ),
        Command::Release {
            name,
            keep_branch,
            drop_branch,
        } => (
            "release",
            state().and_then(|mut a| run_release(&mut a, &name, keep_branch, drop_branch)),
        ),
        Command::Revive {
            dry_run,
            name,
            startup,
            same_workspace,
        } => (
            "revive",
            state().and_then(|mut a| run_revive(&mut a, dry_run, name, startup, same_workspace)),
        ),
        Command::Prompt { name, force } => (
            "prompt",
            state().and_then(|mut a| run_prompt(&mut a, &name, force)),
        ),
        Command::Tell {
            name,
            text,
            text_file,
        } => ("tell", run_tell(state(), &name, text, text_file)),
        Command::Read { name, lines } => (
            "read",
            state().and_then(|mut a| {
                let op = broker::Op::Read {
                    name,
                    lines: lines as usize,
                };
                run_routed(&mut a, &op)
            }),
        ),
        Command::Gate { sha, base } => (
            "gate",
            state().and_then(|mut a| run_routed(&mut a, &broker::Op::Gate { rev: sha, base })),
        ),
        Command::Restart {
            name: Some(name),
            force,
            own: false,
            resume_prompt_only,
        } => (
            "restart",
            state().and_then(|mut a| run_restart(&mut a, &name, force, resume_prompt_only)),
        ),
        Command::Restart { .. } => (
            "restart",
            state().and_then(|mut a| run_restart_self(&mut a)),
        ),
        Command::RestartWait { name } => ("restart-wait", run_restart_wait(state(), &name)),
        Command::Land { pr, sha } => (
            "land",
            state().and_then(|mut a| run_routed(&mut a, &broker::Op::Land { pr, sha })),
        ),
        Command::LandWait { lead, pr, sha } => {
            ("land-wait", run_land_wait(state(), &lead, pr, &sha))
        }
        Command::Broker { lead, check } => ("broker", run_broker(state(), &lead, check)),
        Command::BrokerRestart { lead } => (
            "broker-restart",
            state().and_then(|a| run_broker_restart(&a, &lead)),
        ),
        Command::Status { all, strays, json } => (
            "status",
            state().and_then(|mut a| run_status(&mut a, all, strays, json)),
        ),
        Command::Stats {
            herd,
            since,
            until,
            json,
        } => (
            "stats",
            run_stats(state(), herd, usage::Window { since, until }, json),
        ),
        Command::View {
            beside_shepherd: true,
            ..
        } => ("view", state().and_then(|a| run_view_beside_shepherd(&a))),
        Command::View { in_popup: true, .. } => ("view", run_view_in_popup()),
        Command::View { all, strays, .. } => {
            ("view", state().and_then(|a| run_view(a, all, strays)))
        }
        Command::Pr { url, popup } => ("pr", state().and_then(|a| run_pr(&a, url, popup))),
        Command::Report {
            kind,
            as_name,
            text,
        } => (
            "report",
            state().and_then(|mut a| run_report(&mut a, kind, as_name, &text)),
        ),
        Command::Handoff => ("handoff", run_handoff(state())),
        Command::FocusShepherd { if_on } => (
            "focus-shepherd",
            state().and_then(|a| run_focus_shepherd(&a, if_on)),
        ),
        Command::Lock { path } => ("lock", state().and_then(|a| run_lock(&a, &path))),
        Command::Reports {
            names,
            herd,
            all,
            since,
            tail,
        } => (
            "reports",
            state().and_then(|a| run_own_reports(&a, names, herd, all, since, tail)),
        ),
        Command::Watch {
            herds,
            timeout,
            settings,
        } => (
            "watch",
            state().and_then(|a| run_watch(&a, &herds, timeout, settings)),
        ),
        Command::StopHook => ("stop-hook", run_stop_hook(state())),
        Command::HerdrEventHook => ("herdr-event-hook", run_herdr_event_hook(state())),
        Command::SessionHook => ("session-hook", run_session_hook(state())),
        Command::PromptHook => ("prompt-hook", run_prompt_hook(state())),
        Command::SubagentHook => ("subagent-hook", run_subagent_hook(state())),
        Command::PermissionHook => ("permission-hook", run_permission_hook(state())),
        Command::ToolHook => ("tool-hook", run_tool_hook(state())),
        Command::FileHook => ("file-hook", run_file_hook()),
        Command::NotifyRun {
            member,
            sender,
            args,
        } => (
            "notify-run",
            state().and_then(|a| run_notify(&a, member, sender, args)),
        ),
        Command::Doctor {
            verbose,
            json,
            settings,
            skills_dir,
            trackers,
            herd,
        } => (
            "doctor",
            run_doctor(state(), verbose, json, settings, skills_dir, trackers, herd),
        ),
        Command::InstallHook {
            remove,
            settings,
            skills_dir,
        } => (
            "install-hook",
            run_install_hook(remove, settings, skills_dir),
        ),
        Command::Docs { topic } => ("docs", run_docs(topic)),
        Command::Host => ("host", run_host()),
        Command::Authority { action } => {
            let members = || state()?.ledger().entries();
            ("authority", run_authority(action, members))
        }
        Command::Update { check, version } => ("update", run_update(check, version, state())),
        Command::InstallHerdrKeys { remove } => {
            ("install-herdr-keys", run_install_herdr_keys(remove))
        }
        Command::InstallAllows(args) => ("install-allows", run_install_allows(args)),
        Command::MinHerdr => {
            println!("{}", doctor::MIN_HERDR);
            ("min-herdr", Ok(0))
        }
        Command::InstallSummary(args) => ("install-summary", run_install_summary(args)),
    };
    if queues && let Ok(authority) = &authority {
        let failed = queue_host_writes(authority).unwrap_or_else(|e| vec![e]);
        for e in failed {
            if !(in_claudes_sandbox() && write_refused(&e)) {
                eprintln!("loopherd {command}: warning: queue the writes for the authority: {e:#}");
            }
        }
    }
    finish(command, result)
}

fn finish(command: &str, result: Result<i32>) -> ExitCode {
    match result {
        Ok(code) => ExitCode::from(code as u8),
        Err(e) => {
            eprintln!("loopherd {command}: {e:#}");
            ExitCode::FAILURE
        }
    }
}

/// Whose stores a command runs on, which its herd or member decides, never
/// the machine (D508).
enum Route {
    /// As on a machine joined to an authority, or on any machine that isn't.
    Joined,
    /// This machine's own stores, as on an embedded machine, for a herd of its own.
    Own(Box<EmbeddedAuthority>),
    /// This machine's own herds, then the followed ones: a command that names
    /// no herd, or `reports` naming members of both, each then with its side.
    Both(Box<EmbeddedAuthority>, Vec<Side>),
}

/// Routes `command`, first turning each `<herd>/<member>` it names into the
/// member; fails for a name both a private and a followed herd have.
fn own_or_followed(command: &mut Command, joined: Option<&JoinedUrl>) -> Result<Route> {
    if joined.is_none() {
        let own = |name: &str| -> Result<Option<ledger::AgentRecord>> {
            let ledger = EmbeddedAuthority::from_env()?;
            Ok(ledger.ledger().entries()?.remove(name))
        };
        for name in member_names(command) {
            if let Some((herd, member)) = name.split_once('/') {
                let found = own(member)?.is_some_and(|r| r.herd.as_deref() == Some(herd));
                if !found {
                    bail!("herd {herd} has no member {member} here");
                }
                *name = member.to_string();
            }
        }
        return Ok(Route::Joined);
    }
    // Without either dir nothing here is known to be private.
    let (Ok(place), Ok(own)) = (joined::Place::from_env(), EmbeddedAuthority::from_env()) else {
        return Ok(Route::Joined);
    };
    let entries = own.ledger().entries().unwrap_or_default();
    let is_own = |herd: &str| owns(&place, &entries, herd);
    let private = |name: &str| {
        let record = entries.get(name);
        record.is_some_and(|r| place.is_own_member(r))
    };
    let own = own.joined_at(&place);
    let whole = |own: EmbeddedAuthority| Ok(Route::Own(Box::new(own)));
    if is_hook(command) {
        // It finds its own member, whose herd says what is queued. Only a
        // sandbox from before the join, or a lost pairing, hides which that is.
        return match place.knows_its_authority() {
            true => Ok(Route::Joined),
            false => whole(own.private_only(&place)),
        };
    }
    if matches!(
        command,
        Command::Report { as_name: None, .. } | Command::Handoff
    ) {
        return match caller(&own).is_some_and(|name| private(&name)) {
            true => whole(own),
            false => Ok(Route::Joined),
        };
    }
    // Whatever a private herd's lead runs is its herd's, as on an embedded machine.
    let lead = || own_lead(&own).map(|found| found.lead().to_string());
    if asks_whose_pane(command)
        && let Some(lead) = lead()
    {
        let side = match private(&lead) {
            true => Side::Own,
            false => Side::Followed,
        };
        for name in member_names(command) {
            if let Some((herd, _)) = name.split_once('/') {
                let herd = herd.to_string();
                if pick_member(name, &place, &entries)? != side {
                    bail!("refused: {herd} isn't this lead's herd");
                }
            }
        }
        return match private(&lead) {
            true => whole(own),
            false => Ok(Route::Joined),
        };
    }
    let mut sides = vec![];
    for name in member_names(command) {
        sides.push(pick_member(name, &place, &entries)?);
    }
    if !sides.is_empty() {
        return match (sides.contains(&Side::Own), sides.contains(&Side::Followed)) {
            (true, false) => whole(own),
            (true, true) => Ok(Route::Both(Box::new(own.private_only(&place)), sides)),
            _ => Ok(Route::Joined),
        };
    }
    let command: &Command = command;
    let herd = match command {
        Command::Add(args) => Some(&args.herd),
        Command::Lead(args) => Some(&args.herd),
        Command::Feed { herd, .. } | Command::MergeGuard { herd } => Some(herd),
        Command::Pause { herds, .. } | Command::Resume { herds } => herds.herd.as_ref(),
        Command::Reports { herd, .. } | Command::Stats { herd, .. } => herd.as_ref(),
        Command::Herd { action } => match action {
            HerdAction::Get { herd, .. }
            | HerdAction::Set { herd, .. }
            | HerdAction::Unset { herd, .. }
            | HerdAction::Remove { herd, .. } => Some(herd),
            HerdAction::Upgrade { herd } => herd.as_ref(),
            HerdAction::Rename { old, .. } => Some(old),
            // It says itself why a herd of another machine's isn't shared here.
            HerdAction::Share { .. } => return whole(own),
        },
        _ => None,
    };
    if let Some(herd) = herd {
        // Interrupted after its files went, its removal or rename is still to be published.
        let unfinished = matches!(
            command,
            Command::Herd {
                action: HerdAction::Remove { .. } | HerdAction::Rename { .. }
            }
        ) && place.lists(herd);
        // So is a private one's rename whose file moved, which left nothing under its name,
        // or by now a followed herd it was renamed to make way for.
        let moved = || -> Result<bool> {
            Ok(matches!(
                command,
                Command::Herd {
                    action: HerdAction::Rename { .. }
                }
            ) && own.herds().unfinished_rename(herd)?.is_some())
        };
        if unfinished || is_own(herd) || moved()? {
            return whole(own);
        }
        place.refuse_unfollowed(herd)?;
        if let Some(name) = host_only(command)
            && place.knows_its_authority()
            && !place.follows(herd)
        {
            bail!("no herd {herd} here; `{name}` of another machine's runs on that one (D277)");
        }
        return Ok(Route::Joined);
    }
    match command {
        // A new herd starts private.
        Command::Init(_) => return whole(own),
        // A lead's broker and waiters serve its herd alone.
        Command::Broker { lead: name, .. }
        | Command::LandWait { lead: name, .. }
        | Command::RestartWait { name }
            if private(name) =>
        {
            return whole(own);
        }
        Command::Shepherd {
            action: ShepherdAction::Claim { split, .. },
        } if !split.is_empty() && split.iter().all(|herd| is_own(herd)) => return whole(own),
        // A private herd gets no messages.
        Command::Shepherd {
            action: ShepherdAction::Reply { message, .. },
        } if place.shares(&message.herd) => {
            return whole(own);
        }
        Command::Watch { herds, .. } if !herds.is_empty() => {
            let (mine, theirs): (Vec<&String>, Vec<&String>) =
                herds.iter().partition(|herd| is_own(herd));
            for herd in &theirs {
                place.refuse_unfollowed(herd)?;
            }
            return match (mine.is_empty(), theirs.is_empty()) {
                (false, true) => whole(own),
                (false, false) => whole(own.private_only(&place)),
                _ => Ok(Route::Joined),
            };
        }
        _ => {}
    }
    if place.own_herds().is_empty() && !matches!(command, Command::View { .. }) {
        return Ok(Route::Joined);
    }
    let own = own.private_only(&place);
    match command {
        Command::Herds { .. }
        | Command::Status { .. }
        | Command::Reports { .. }
        | Command::Stats { .. } => match place.follows_any() {
            true => Ok(Route::Both(Box::new(own), vec![])),
            false => whole(own),
        },
        Command::Watch { .. }
        | Command::View { .. }
        | Command::Herd {
            action: HerdAction::Upgrade { .. },
        } => whole(own),
        Command::Pause { .. } | Command::Resume { .. } => {
            let left = place.followed_herds();
            if !left.is_empty() {
                eprintln!(
                    "left alone, as other machines publish them: {}",
                    left.join(", ")
                );
            }
            whole(own)
        }
        Command::Revive { .. } => Ok(Route::Both(Box::new(own), vec![])),
        _ => Ok(Route::Joined),
    }
}

/// Whether `herd` is this machine's own: defined here, or with a member in `entries`.
fn owns(
    place: &joined::Place,
    entries: &std::collections::BTreeMap<String, ledger::AgentRecord>,
    herd: &str,
) -> bool {
    let of = |r: &ledger::AgentRecord| r.herd.as_deref() == Some(herd);
    place.is_own(herd) && (place.defines(herd) || entries.values().any(of))
}

/// The member this process runs as: its lead, else its pane's.
fn caller(own: &EmbeddedAuthority) -> Option<String> {
    if let Some(lead) = own_lead(own) {
        return Some(lead.lead().to_string());
    }
    let (pane, socket) = (own_pane()?, socket_from_env());
    let ledger = own.ledger();
    let entries = ledger.entries().ok()?;
    let found = report::member_of_own_pane(
        &entries,
        &pane,
        &own_lineage(),
        socket.as_deref(),
        ledger.host(),
    );
    found.map(|record| record.name.clone())
}

/// Whether `command`, run in a lead's pane, is about that lead's herd.
fn asks_whose_pane(command: &Command) -> bool {
    matches!(
        command,
        Command::Add(_)
            | Command::Feed { .. }
            | Command::Gate { .. }
            | Command::Land { .. }
            | Command::Prompt { .. }
            | Command::Read { .. }
            | Command::Release { .. }
            | Command::Reports { .. }
            | Command::Restart { .. }
            | Command::Retire { .. }
            | Command::Status { .. }
            | Command::Tell { .. }
            | Command::Watch { .. }
    )
}

/// The members `command` names, each as `<member>` or `<herd>/<member>`.
fn member_names(command: &mut Command) -> Vec<&mut String> {
    match command {
        Command::Retire { name, .. }
        | Command::Release { name, .. }
        | Command::Prompt { name, .. }
        | Command::Tell { name, .. }
        | Command::Read { name, .. }
        | Command::BrokerRestart { lead: name } => vec![name],
        Command::Revive {
            name: Some(name), ..
        }
        | Command::Restart {
            name: Some(name), ..
        }
        | Command::Report {
            as_name: Some(name),
            ..
        } => vec![name],
        Command::Reports { names, .. } => names.iter_mut().collect(),
        _ => vec![],
    }
}

fn names_members(command: &mut Command) -> bool {
    !member_names(command).is_empty()
}

/// How `command`, which names a member, is typed.
fn member_command(command: &Command) -> &'static str {
    match command {
        Command::Retire { .. } => "retire",
        Command::Release { .. } => "release",
        Command::Prompt { .. } => "prompt",
        Command::Tell { .. } => "tell",
        Command::Read { .. } => "read",
        Command::BrokerRestart { .. } => "broker-restart",
        Command::Revive { .. } => "revive",
        Command::Restart { .. } => "restart",
        Command::Report { .. } => "report",
        Command::Reports { .. } => "reports",
        Command::Watch { .. } => "watch",
        _ => "command",
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Side {
    Own,
    Followed,
}

/// Whose member `name` is, once a `<herd>/<member>` in it is cut to the
/// member; fails when a private and a followed herd both have one so named.
fn pick_member(
    name: &mut String,
    place: &joined::Place,
    entries: &std::collections::BTreeMap<String, ledger::AgentRecord>,
) -> Result<Side> {
    if let Some((herd, member)) = name.split_once('/') {
        let here = entries.get(member).filter(|r| !place.is_own_member(r));
        let here = match place.follows(herd) {
            // The copy may not show this machine's newest member yet, nor that a name moved herds.
            true => here.map_or_else(
                || place.has_member(herd, member),
                |r| r.herd.as_deref() == Some(herd),
            ),
            false => (entries.get(member)).is_some_and(|r| r.herd.as_deref() == Some(herd)),
        };
        let side = match (here, place.follows(herd)) {
            (true, true) => Side::Followed,
            (true, false) => Side::Own,
            (false, true) => bail!(
                "herd {herd} has no member {member}, as last synced; `loopherd status` syncs it"
            ),
            (false, false) => bail!("herd {herd} has no member {member} here"),
        };
        *name = member.to_string();
        return Ok(side);
    }
    let Some(own) = entries.get(name).filter(|r| place.is_own_member(r)) else {
        return Ok(Side::Followed);
    };
    if let (Some(mine), Some(theirs)) = (&own.herd, place.herd_of(name)?) {
        bail!(
            "refused: both {mine}, a herd of this machine's own, and {theirs}, which it follows, \
             have a member {name}; name it {mine}/{name} or {theirs}/{name}"
        );
    }
    Ok(Side::Own)
}

/// [`joined::hosting_from_env`] without this machine's private herds'
/// members, for a command naming a followed herd's.
fn hosting_followed(url: &str, members: joined::Members) -> Result<EmbeddedAuthority> {
    let hosting = joined::hosting_from_env(url, members)?;
    Ok(hosting.followed_only(&joined::Place::from_env()?))
}

/// This machine's stores of its private herds alone.
fn private_from_env() -> Result<EmbeddedAuthority> {
    let place = joined::Place::from_env()?;
    Ok(EmbeddedAuthority::from_env()?.private_only(&place))
}

/// Runs `command` on `own`, this machine's own herds, as an embedded machine
/// does, then on the followed ones, as a machine joined to `url` does.
/// Whatever stops the second leaves the first's output out. `sides` says whose
/// each member `command` names is; it has one of each, or names none.
fn own_then_followed(
    command: Command,
    mut own: EmbeddedAuthority,
    sides: &[Side],
    url: &str,
) -> (&'static str, Result<i32>) {
    if let Command::Revive {
        dry_run,
        startup,
        same_workspace,
        ..
    } = command
    {
        let mut revive = || {
            let mine = run_revive(&mut own, dry_run, None, startup, same_workspace)?;
            let mut hosting = hosting_followed(url, joined::Members::Every)?;
            if hosting.with_own_members().ledger().entries()?.is_empty() {
                return Ok(mine);
            }
            let theirs = run_revive(&mut hosting, dry_run, None, startup, same_workspace)?;
            let failed = queue_host_writes(&hosting)?;
            if !failed.is_empty() {
                let failed: Vec<String> = failed.iter().map(|e| format!("{e:#}")).collect();
                bail!("{}", failed.join("; "));
            }
            Ok(mine.max(theirs))
        };
        return ("revive", revive());
    }
    if let Command::Status { all, strays, json } = command {
        let options = Options { all, strays };
        return ("status", status_of_both(&own, options, json));
    }
    if let Command::Herds { settings } = command {
        return ("herds", herds_of_both(&own, settings, url));
    }
    if let Command::Stats {
        since,
        until,
        json: true,
        ..
    } = command
    {
        let window = usage::Window { since, until };
        return ("stats", stats_json_of_both(own, window));
    }
    if let Command::Reports {
        names,
        all,
        since,
        tail,
        ..
    } = command
    {
        let of = |side: Side| -> Vec<String> {
            let named = names.iter().zip(sides).filter(|(_, of)| **of == side);
            named.map(|(name, _)| name.clone()).collect()
        };
        let (mine, theirs) = (of(Side::Own), of(Side::Followed));
        let filter = |names| Filter {
            names,
            herd: None,
            all,
            since,
            tail,
        };
        return (
            "reports",
            reports_of_both(&own, &filter(&mine), &filter(&theirs)),
        );
    }
    let (name, mine) = match &command {
        Command::Stats { since, until, .. } => {
            let window = usage::Window {
                since: *since,
                until: *until,
            };
            ("stats", run_stats(Ok(own), None, window, false))
        }
        _ => unreachable!("only a command that names no herd runs on both"),
    };
    let mine = match mine {
        Ok(code) => code,
        Err(e) => return (name, Err(e)),
    };
    let (_, theirs) = run_joined(&command, url).expect("a listing runs on a joined machine");
    (name, theirs.map(|theirs| theirs.max(mine)))
}

/// The authority this machine joined.
struct JoinedUrl {
    url: String,
    /// Why `config.toml` couldn't be read, when the pairing named the URL instead.
    unread_config: Option<String>,
}

/// The authority this machine joined, `None` when it is embedded or serves
/// one. A `config.toml` that can't be read leaves a machine holding a
/// pairing joined, so the host's commands still refuse there.
fn joined_url() -> Option<JoinedUrl> {
    let dir = herd::config_dir_from_env()?;
    match config::joined_authority(&dir.join("config.toml")) {
        Ok(url) => url.map(|url| JoinedUrl {
            url,
            unread_config: None,
        }),
        Err(e) => serve::paired_url(&dir).map(|url| JoinedUrl {
            url,
            unread_config: Some(format!(
                "{e:#}; this machine holds a pairing, so it acts as joined"
            )),
        }),
    }
}

/// Runs `command` as a machine joined to `url` does (D277), or `None` for
/// one that runs as it does anywhere, or as its members' host does: the
/// read commands go to the authority and the herd's host commands refuse.
fn run_joined(command: &Command, url: &str) -> Option<(&'static str, Result<i32>)> {
    if restarts_here(command, url) {
        return None;
    }
    if let Some(name) = host_only(command) {
        let refusal =
            anyhow!("`{name}` runs on the herd's host; this machine is joined to {url} (D277)");
        return Some((name, Err(refusal)));
    }
    Some(match command {
        Command::Herds { .. } => ("herds", run_joined_herds(url)),
        Command::Status { all, strays, json } => (
            "status",
            run_joined_status(
                Options {
                    all: *all,
                    strays: *strays,
                },
                *json,
            ),
        ),
        Command::Reports {
            names,
            herd,
            all,
            since,
            tail,
        } => (
            "reports",
            joined_read()
                .and_then(|a| run_reports(&a, names.clone(), herd.clone(), *all, *since, *tail)),
        ),
        Command::Stats {
            herd,
            since,
            until,
            json,
        } => (
            "stats",
            run_stats(
                joined_read(),
                herd.clone(),
                usage::Window {
                    since: *since,
                    until: *until,
                },
                *json,
            ),
        ),
        Command::Watch { herds, timeout, .. } => (
            "watch",
            run_joined_watch(herds, timeout.map(Duration::from_secs)),
        ),
        // This machine's own lead feeds its own members here (D369), and tells
        // through its broker, which reads the token its sandbox hides (D452).
        Command::Feed { .. } | Command::Tell { .. } if in_own_lead(url) => return None,
        Command::Tell {
            name,
            text,
            text_file,
        } => (
            "tell",
            tell_text(text.clone(), text_file.clone()).and_then(|text| run_joined_tell(name, text)),
        ),
        Command::Feed {
            herd,
            dry_run,
            ready_timeout,
        } => (
            "feed",
            run_joined_request(
                Some(herd),
                &Request::Feed {
                    dry_run: *dry_run,
                    ready_timeout: *ready_timeout,
                },
            ),
        ),
        Command::Pause { herds, reason } => (
            "pause",
            run_joined_request(
                herds.herd.as_ref(),
                &Request::Pause {
                    reason: reason.clone(),
                },
            ),
        ),
        Command::Herd {
            action: HerdAction::Get { herd, key },
        } => ("herd", run_joined_herd_get(url, herd, key)),
        Command::Resume { herds } => (
            "resume",
            run_joined_request(herds.herd.as_ref(), &Request::Resume),
        ),
        Command::Shepherd {
            action: ShepherdAction::Claim { split, .. },
        } if !split.is_empty() => (
            "shepherd claim",
            Err(anyhow!(
                "`shepherd claim --split` writes herd files, which stay on the herd's host; \
                 this machine is joined to {url} (D277)"
            )),
        ),
        Command::Shepherd {
            action:
                ShepherdAction::Reply {
                    message,
                    text,
                    text_file,
                },
        } => (
            "shepherd reply",
            tell_text(text.clone(), text_file.clone()).and_then(|text| {
                let hosting = joined::hosting_from_env(url, joined::Members::Own)?;
                let (_, pairing) = joined_unsynced()?;
                run_shepherd_reply(&hosting, &pairing, message, text)
            }),
        ),
        _ => return None,
    })
}

/// Which members `command` reads when a member's host runs it for itself,
/// on [`joined::hosting_from_env`] with its writes queued; `None` for the rest.
fn hosts_members(command: &Command) -> Option<joined::Members> {
    match command {
        Command::Spawn(_) | Command::Add(_) | Command::Lead(_) => Some(joined::Members::Every),
        // A lead's broker serves its add, retire and the rest, which check every host's names.
        Command::Broker { .. } | Command::LandWait { .. } => Some(joined::Members::Every),
        Command::Feed { .. } => Some(joined::Members::Own),
        // Every host's, so a member hosted elsewhere is refused by name, not unknown.
        Command::Retire { .. }
        | Command::Release { .. }
        | Command::Revive { .. }
        | Command::Read { .. }
        | Command::Tell { .. } => Some(joined::Members::Every),
        Command::Report { .. } | Command::Handoff => Some(joined::Members::Own),
        // Only a member this machine hosts gets here; every other restart is the herd's host's.
        Command::Restart { .. } | Command::RestartWait { .. } => Some(joined::Members::Own),
        _ if is_hook(command) => Some(joined::Members::Own),
        _ => None,
    }
}

fn is_hook(command: &Command) -> bool {
    matches!(
        command,
        Command::StopHook
            | Command::HerdrEventHook
            | Command::SessionHook
            | Command::PromptHook
            | Command::SubagentHook
            | Command::PermissionHook
            | Command::ToolHook
            | Command::FileHook
    )
}

/// Queues the writes this machine's own members made for the authority it
/// joined, returning why each herd whose writes weren't queued failed.
fn queue_host_writes(authority: &EmbeddedAuthority) -> Result<Vec<anyhow::Error>> {
    let home = dirs::home(dirs::env).context(dirs::Unset::Home)?;
    let own = authority.with_own_members();
    let outbox =
        host_loop::outbox::Outbox::following(joined::Place::from_env()?, own.local_paths().state);
    Ok(outbox.queue(&own, &home, None)?.failed)
}

/// Whether this runs inside Claude Code's sandbox, where a member isn't meant
/// to write the outbox: its next hook, which runs outside, or `loopherd host`
/// queues its writes (D500).
fn in_claudes_sandbox() -> bool {
    std::env::var_os("SANDBOX_RUNTIME").is_some_and(|v| !v.is_empty())
}

/// Whether `err` is a write the system refused, as a sandbox refuses it.
fn write_refused(err: &anyhow::Error) -> bool {
    use std::io::ErrorKind::{PermissionDenied, ReadOnlyFilesystem};
    err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|e| matches!(e.kind(), ReadOnlyFilesystem | PermissionDenied))
    })
}

/// The commands only the herd's host runs (D277), named as they're typed.
fn host_only(command: &Command) -> Option<&'static str> {
    Some(match command {
        Command::Restart { .. } => "restart",
        Command::View { .. } => "view",
        Command::Herd { action } => match action {
            HerdAction::Set { .. } => "herd set",
            HerdAction::Unset { .. } => "herd unset",
            HerdAction::Upgrade { .. } => "herd upgrade",
            HerdAction::Remove { .. } => "herd remove",
            HerdAction::Rename { .. } => "herd rename",
            HerdAction::Share { .. } => "herd share",
            _ => return None,
        },
        _ => return None,
    })
}

/// Whether `command` restarts a member this machine hosts, whose pane only it
/// can reach (D412), joined to the authority at `url`.
fn restarts_here(command: &Command, url: &str) -> bool {
    match command {
        Command::Restart { own: true, .. } => in_own_lead(url),
        Command::Restart {
            name: Some(name), ..
        } => hosts_member(url, name),
        _ => false,
    }
}

/// Whether this machine hosts member `name`, joined to the authority at `url`.
fn hosts_member(url: &str, name: &str) -> bool {
    let Ok(authority) = hosting_followed(url, joined::Members::Own) else {
        return false;
    };
    let ledger = authority.ledger();
    let record = ledger.entries().ok().and_then(|mut e| e.remove(name));
    record.is_some_and(|r| r.hosted_elsewhere(ledger.host()).is_none())
}

/// Whether this runs in the lead this machine hosts, joined to the authority at `url`.
fn in_own_lead(url: &str) -> bool {
    own_joined_lead(url).is_some()
}

/// The lead this machine hosts that this runs in, joined to the authority at `url`.
fn own_joined_lead(url: &str) -> Option<String> {
    let authority = joined::hosting_from_env(url, joined::Members::Own).ok()?;
    own_lead(&authority).map(|found| found.lead().to_string())
}

/// This machine's view of the authority it joined, caught up.
fn joined_authority() -> Result<(joined::JoinedAuthority, serve::Joined)> {
    let (mut authority, pairing) = joined_unsynced()?;
    if let Some(warning) = authority.sync()? {
        eprintln!("loopherd: {warning}");
    }
    Ok((authority, pairing))
}

/// This machine's view of the authority it joined, as last synced.
fn joined_unsynced() -> Result<(joined::JoinedAuthority, serve::Joined)> {
    let config = herd::config_dir_from_env().context(dirs::Unset::Config)?;
    let pairing = serve::joined(&config)?;
    let log = std::sync::Arc::new(pairing.log.clone());
    let authority = joined::JoinedAuthority::from_env(Ok(log), &pairing.key)?
        .labelled(serve::host_label(Some(&config)));
    Ok((authority, pairing))
}

/// This machine's view of the authority it joined, for a command that only
/// reads it: caught up, or in a sandbox that hides this machine's token as
/// last synced, which stderr says.
fn joined_read() -> Result<joined::JoinedAuthority> {
    let mut authority = joined_read_unsynced()?;
    if let Some(line) = authority.sync_or_last_synced()? {
        eprintln!("loopherd: {line}");
    }
    Ok(authority)
}

/// [`joined_read`] before it syncs.
fn joined_read_unsynced() -> Result<joined::JoinedAuthority> {
    let log: Result<std::sync::Arc<dyn herd_log::HerdLog>, _> = match joined_unsynced() {
        Ok((authority, _)) => return Ok(authority),
        Err(e) => match e.downcast::<serve::LookupFailed>() {
            Ok(failed) => Ok(std::sync::Arc::new(joined::Unreached(failed.to_string()))),
            Err(e) => Err(e.downcast::<serve::TokenHidden>()?),
        },
    };
    let config = herd::config_dir_from_env().context(dirs::Unset::Config)?;
    let key = serve::pairing_key(&config)?;
    let authority = joined::JoinedAuthority::from_env(log, &key)?;
    Ok(authority.labelled(serve::host_label(Some(&config))))
}

/// How long a joined machine waits for the host to answer a request.
const REQUEST_WAIT: Duration = Duration::from_secs(600);
/// How long a shepherd's reply waits: Claude Code's Bash tool kills a command after 2 minutes.
const REPLY_WAIT: Duration = Duration::from_secs(60);

fn run_joined_tell(name: &str, text: String) -> Result<i32> {
    tell::refuse_shepherd(name)?;
    let (authority, pairing) = joined_authority()?;
    let (herd, host) = authority
        .addressee(name)
        .ok_or_else(|| anyhow!("{} has no herd member named {name}", pairing.url))?;
    let tell = Request::Tell {
        member: name.into(),
        text,
    };
    send_requests(&authority, &pairing, &[herd], &tell, host.as_deref())
}

/// Sends `request` to `herd`, or to every herd on the authority when `None`.
fn run_joined_request(herd: Option<&String>, request: &Request) -> Result<i32> {
    let (authority, pairing) = joined_authority()?;
    let herds = match herd {
        Some(herd) if !authority.states().contains_key(herd) => {
            return Err(joined::no_herd(&pairing, herd));
        }
        Some(herd)
            if matches!(request, Request::Feed { .. })
                && let Some(refusal) = herd::hosted_elsewhere(authority.herds(), herd) =>
        {
            eprintln!("{refusal}");
            return Ok(host_loop::requests::REFUSED);
        }
        Some(herd) => vec![herd.clone()],
        None => authority.herds().names()?,
    };
    send_requests(&authority, &pairing, &herds, request, None)
}

/// Prints `key` of `herd`'s file as the herd's host answers it, asked through
/// its broker in this machine's own lead, whose sandbox hides the token (D452).
fn run_joined_herd_get(url: &str, herd: &str, key: &str) -> Result<i32> {
    if let Ok(mut authority) = joined::hosting_from_env(url, joined::Members::Own)
        && let Some(client) = own_broker(&authority)
    {
        let get = broker::Op::HerdGet {
            herd: herd.into(),
            key: key.into(),
        };
        return run_op(&mut authority, Some(&client), &get);
    }
    let config = herd::config_dir_from_env().context(dirs::Unset::Config)?;
    let pairing = serve::joined(&config)?;
    let done = joined::herd_get(&pairing, herd, key, &mut |warning| eprintln!("{warning}"))?;
    Ok(print_answer(&done))
}

/// Has the host run `request` once in each of `herds`, printing each answer; exits with the worst code.
fn send_requests(
    authority: &joined::JoinedAuthority,
    pairing: &serve::Joined,
    herds: &[String],
    request: &Request,
    to: Option<&str>,
) -> Result<i32> {
    let mut ids = host_loop::requests::WriteIds::new(&pairing.device);
    let follow = joined::follows_on(pairing);
    let mut worst = 0;
    for herd in herds {
        let id = ids.next_id();
        let done = authority.send(&follow, herd, &id, request, to, REQUEST_WAIT)?;
        worst = worst.max(print_answer(&done));
    }
    Ok(worst)
}

/// Prints what the host answered, on stderr when it failed; returns its code.
fn print_answer(done: &host_loop::requests::Done) -> i32 {
    for line in done.message.lines() {
        match done.code {
            0 => println!("{line}"),
            _ => eprintln!("{line}"),
        }
    }
    done.code
}

/// Has the authority `pairing` reaches log `text` as this session's
/// shepherd's reply to `message`.
fn run_shepherd_reply(
    authority: &EmbeddedAuthority,
    pairing: &serve::Joined,
    message: &MessageId,
    text: String,
) -> Result<i32> {
    use herd_log::HerdLog;
    let shepherd = match own_lead(authority) {
        Some(_) => None,
        None => shepherd_here(&Session::from_env(), authority, None)?,
    };
    let Some(shepherd) = shepherd else {
        bail!("refused: replying to a phone message is the shepherd's");
    };
    let MessageId { herd, seq } = message;
    // Sent to a herd the authority doesn't have, the request would start a log for it.
    let known = pairing.log.herds().context("list the authority's herds")?;
    if !known.contains(herd) {
        bail!("{} has no herd {herd}", pairing.url);
    }
    let place = joined::Place::from_env()?;
    if joined_url().is_some() && !place.takes(herd) && !place.shares(herd) {
        bail!("refused: this machine doesn't follow herd {herd}");
    }
    // The machine publishing a followed herd knows only the shepherd its file names.
    let shepherd = match joined_url().is_some() && !place.shares(herd) {
        true => {
            let on_authority = pairing.log.snapshot(herd);
            let on_authority = on_authority.with_context(|| format!("read herd {herd}"))?;
            let definition = &on_authority.state["herd"]["definition"];
            let over = place.shepherd_over(herd, definition);
            if over != shepherd {
                bail!("refused: {herd} is {over}'s, not {shepherd}'s");
            }
            joined::shepherd_in_file(definition)
        }
        false => shepherd,
    };
    let request = Request::ShepherdReply {
        message: *seq,
        shepherd,
        text,
    };
    let follow = joined::follows_on(pairing);
    let id = host_loop::requests::WriteIds::new(&pairing.device).next_id();
    let log = std::sync::Arc::new(pairing.log.clone());
    let done = host_loop::requests::send_reply(log, follow, herd, &id, request, REPLY_WAIT)?;
    Ok(print_answer(&done))
}

fn run_joined_herds(url: &str) -> Result<i32> {
    let listing = followed_listing(url)?;
    if listing.herds.is_empty() {
        println!("no herds on {url}");
    }
    let code = listing.code;
    for line in listing.lines() {
        println!("{line}");
    }
    Ok(code)
}

/// The herds this machine follows on `url`, or the last synced while it can't
/// be reached, each saying since when.
fn followed_listing(url: &str) -> Result<herd::Listing> {
    let mut authority = joined_read_unsynced()?;
    let fresh = authority.sync_or_saved()?;
    if let Some(warning) = &fresh.warning {
        eprintln!("loopherd herds: {warning}");
    }
    let place = authority.place();
    let mut herds = vec![];
    // The synced copy `add` reads, so the account shown is the one it fills.
    let here = joined::hosting_from_env(url, joined::Members::Own)
        .and_then(|a| Paths::of(&a))
        .inspect_err(|e| {
            eprintln!(
                "loopherd herds: warning: this machine's gh accounts and maxes aren't shown: {e:#}"
            )
        });
    let shepherds = place.shepherds();
    for herd in authority.herds().names()? {
        let paused = match authority.paused().read(&herd).pause() {
            Some(pause) => format!("paused {}", pause.when()),
            None => "paused no".into(),
        };
        let text = authority.herds().read(&herd)?;
        let shepherd = shepherds.get(&herd).map(String::as_str);
        let mut lines = herd::describe_served(&herd, &text, &paused, shepherd);
        if let Some(since) = &fresh.stale_since {
            let stale = format!("{herd}  {}", away::stale_text(since));
            lines[0] = lines[0].replacen(&herd, &stale, 1);
        }
        let tag = sharing::Tag::followed(&place.publisher(&herd, url), url);
        herd::tag_header(&herd, Some(&tag), &mut lines);
        if let Ok(here) = &here {
            lines.extend(herd::gh_account_line(here, &herd));
            lines.extend(herd::host_max_line(here, &herd));
        }
        herds.push((herd, lines));
    }
    Ok(herd::Listing {
        notes: vec![],
        herds,
        code: i32::from(fresh.failed),
    })
}

fn run_joined_status(options: Options, json: bool) -> Result<i32> {
    let mut authority = joined_read_unsynced()?;
    let format = status_format(json);
    let mut read = joined::read_status(&mut authority, options, format)?;
    if let Some(shown) = &mut read.shown {
        shown.tag_by(sharing::Kinds::from_env().as_ref());
    }
    Ok(print_status(read.output(&authority, format)?))
}

fn run_joined_watch(herds: &[String], timeout: Option<Duration>) -> Result<i32> {
    let deadline = timeout.map(|timeout| Instant::now() + timeout);
    let handover = std::cell::RefCell::default();
    let mut woke = loop {
        let left = deadline.map(|at| at.saturating_duration_since(Instant::now()));
        match watch_followed(herds, left, None, &handover, &|| {})? {
            FollowedEnd::Woke(wake) => break wake,
            FollowedEnd::TimedOut => return Ok(2),
            FollowedEnd::Rescoped => {}
        }
    };
    let (lines, messages) = woke.wake.take_lines();
    let mut out = std::io::stdout().lock();
    (lines.iter().chain(&messages))
        .try_for_each(|line| writeln!(out, "{line}"))
        .and_then(|()| out.flush())
        .context("print the wake; left it unread")?;
    woke.mark_read(&mut |warning| eprintln!("loopherd watch: warning: {warning}"))?;
    Ok(0)
}

/// How [`watch_followed`] ended.
enum FollowedEnd {
    Woke(Box<FollowedWake>),
    TimedOut,
    Rescoped,
}

/// What woke a watch of followed herds, and their locks, held until it is marked read.
struct FollowedWake {
    wake: joined::Wake,
    /// This machine's copy of the herds' mailboxes, whose marks say what was notified of.
    mailboxes: Arc<dyn report::Mailboxes>,
    /// Whose watch it is, to whom a notification that fails is noted.
    shepherd: String,
    /// When the failed notification among its lines was noted.
    failure: Option<String>,
    _held: Vec<lock::Lock>,
}

impl FollowedWake {
    /// Sends the notifications due here, then marks it read.
    fn mark_read(&self, warn: &mut dyn FnMut(&str)) -> Result<()> {
        if !self.wake.waiting.is_empty() {
            let sent = notify_followed(&self.wake.waiting, &*self.mailboxes, &self.shepherd);
            if let Err(e) = sent {
                warn(&format!("sent no notification: {e:#}"));
            }
        }
        if let Some(at) = &self.failure {
            let told = EmbeddedAuthority::from_env()
                .and_then(|own| notify::failure_told(own.mailboxes(), &self.shepherd, at));
            if let Err(e) = told {
                warn(&format!("the failed notification is said again: {e:#}"));
            }
        }
        self.wake.mark_read(warn)
    }
}

/// Sends the notifications `config.toml` asks for of followed herds' members.
/// One that fails is noted to `shepherd`, this machine's, as their mailboxes
/// are another machine's, and its next watch says so.
fn notify_followed(
    waiting: &[notify::Waiting],
    marks: &dyn report::Mailboxes,
    shepherd: &str,
) -> Result<()> {
    let config = herd::config_dir_from_env().context(dirs::Unset::Config)?;
    let own = EmbeddedAuthority::from_env()?;
    let noted = (shepherd, own.mailboxes());
    notify_noting(waiting, &config.join("config.toml"), marks, Some(noted));
    Ok(())
}

/// The shepherd's watch the followed herds are read beside.
struct Alongside<'a> {
    shepherd: &'a str,
    open: &'a std::sync::atomic::AtomicBool,
    heard: &'a Heard,
    sends: &'a Sends,
}

/// The notifications the followed herds' thread sends while the watch goes on,
/// each marked as sent just before: one cut off by the process's exit is lost.
#[derive(Default)]
struct Sends(std::sync::Mutex<()>);

impl Sends {
    fn run(&self, send: impl FnOnce()) {
        let _sending = self.lock();
        send();
    }

    /// Returns once none is being sent. One begun later waits for the process
    /// to end, unmarked, so the next watch sends it.
    fn end(&self) {
        std::mem::forget(self.lock());
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Whether the followed herds' messages are heard, as their thread tells the watch.
struct Heard(std::sync::Mutex<shepherd_inbox::Listening>);

impl Heard {
    fn get(&self) -> shepherd_inbox::Listening {
        *self.0.lock().unwrap()
    }

    /// Keeps that they were heard while an authority is asked anew.
    fn tell(&self, listening: shepherd_inbox::Listening) {
        let mut heard = self.0.lock().unwrap();
        if !(listening.asking && *heard == shepherd_inbox::Listening::YES) {
            *heard = listening;
        }
    }
}

/// Watches the followed `herds`, every one when empty, that are the calling
/// lead's or shepherd's, or with `beside` that watch's shepherd's. Goes on from
/// what the watch before it left in `handover`. Calls `reached` once the
/// authority has answered.
fn watch_followed(
    herds: &[String],
    timeout: Option<Duration>,
    beside: Option<&Alongside>,
    handover: &std::cell::RefCell<joined::Handover>,
    reached: &dyn Fn(),
) -> Result<FollowedEnd> {
    let (mut authority, pairing) = joined_unsynced()?;
    for warning in authority.sync_for_watch(&mut handover.borrow_mut())? {
        eprintln!("loopherd watch: {warning}");
    }
    reached();
    for herd in herds {
        if !authority.states().contains_key(herd) {
            eprintln!(
                "loopherd watch: warning: {} has no herd {herd}",
                pairing.url
            );
        }
    }
    let label = serve::host_label(herd::config_dir_from_env().as_deref());
    let hosting = joined::hosting_from_env(&pairing.url, joined::Members::Own)
        .inspect_err(|e| {
            eprintln!(
                "loopherd watch: warning: this machine's leads go unchecked for restarts: {e:#}"
            )
        })
        .ok();
    let lead = hosting
        .as_ref()
        .filter(|_| beside.is_none())
        .and_then(own_lead)
        .map(|found| found.lead().to_string());
    let _only_watch_of_the_lead = hosting
        .as_ref()
        .zip(lead.as_deref())
        .map(|(hosting, lead)| hosting.watch_locks().hold_lead(lead))
        .transpose()?;
    let session = Session::from_env();
    let over = authority.place().shepherds();
    let told = handover.borrow().shepherd.clone();
    let name = match (beside, &lead) {
        (Some(beside), _) => Some(beside.shepherd.to_string()),
        (None, Some(_)) => None,
        (None, None) => Some(match (&told, &hosting) {
            (Some(told), _) => told.clone(),
            (None, Some(hosting)) => shepherd_watching(&session, hosting)?,
            // Which it is can't be told, and needn't be with the default over every herd.
            (None, None) if over.values().all(|name| name == context::SHEPHERD) => {
                context::SHEPHERD.into()
            }
            (None, None) => bail!("can't tell which shepherd this session is"),
        }),
    };
    handover.borrow_mut().shepherd = name.clone();
    if let Some(name) = &name {
        refuse_out_of_scope(&over, herds, name)?;
    }
    let config = herd::config_dir_from_env();
    let roster = (config.as_deref().filter(|_| lead.is_none())).and_then(|config| {
        keeper::Roster::followed(config, &pairing.url)
            .inspect_err(|e| {
                eprintln!(
                    "loopherd watch: warning: who keeps the followed herds can't be told, so this \
                     watch acts on none of them: {e:#}"
                )
            })
            .ok()
    });
    // `reports` reads the authority's members, so no one else would say it.
    let failure = std::cell::RefCell::new(None);
    let failures = || {
        let Some(name) = name.as_deref().filter(|_| failure.borrow().is_none()) else {
            return vec![];
        };
        let own = EmbeddedAuthority::from_env();
        let noted = own.and_then(|own| notify::untold_failure(own.mailboxes(), name));
        let Ok(Some(note)) = noted else {
            return vec![];
        };
        let lines = report::render(name, &note);
        failure.replace(Some(note.at));
        lines
    };
    let mailboxes = authority.mailboxes().shared();
    let shepherds_name = name.clone().unwrap_or_else(|| context::SHEPHERD.into());
    let notify_left = |waiting: &[notify::Waiting]| {
        let send = || {
            if let Err(e) = notify_followed(waiting, &*mailboxes, &shepherds_name) {
                eprintln!("loopherd watch: warning: sent no notification: {e:#}");
            }
        };
        match beside {
            Some(beside) => beside.sends.run(send),
            None => send(),
        }
    };
    let watcher = joined::Watcher {
        own_lines: Some(&failures),
        roster: roster.as_ref(),
        lead: lead.as_deref(),
        here: label.as_deref(),
        herd_host: joined::url_host(&pairing.url),
        shepherd: name.as_deref(),
        config: config.as_deref(),
        open: beside.map(|beside| beside.open),
        look_every: joined::LOOK_EVERY,
        handover: Some(handover),
        left_waiting: Some(&notify_left),
    };
    // A lead's own watch is no shepherd's, so it neither stands for one nor asks for its lead.
    let hosting = hosting.filter(|_| lead.is_none());
    // Only the watch holding a herd's lock asks of its leads, so two watches never both ask.
    let mut held = vec![];
    let mut held_herds = vec![];
    if let Some(hosting) = &hosting {
        let locks = hosting.watch_locks();
        let default = context::SHEPHERD.to_string();
        let ours = |herd: &&String| name.as_ref() == Some(over.get(*herd).unwrap_or(&default));
        let watched: Vec<&String> = match herds.is_empty() {
            true => authority.states().keys().filter(ours).collect(),
            false => herds.iter().collect(),
        };
        for herd in watched {
            match locks.hold_herd(herd) {
                Ok(Some(lock)) => {
                    held.push(lock);
                    held_herds.push(herd.clone());
                }
                Ok(None) => {}
                Err(e) => eprintln!(
                    "loopherd watch: warning: {herd}'s leads here go unchecked for restarts: {e:#}"
                ),
            }
        }
    }
    let mut own = (hosting.as_ref())
        .filter(|_| !held_herds.is_empty())
        .map(|hosting| {
            watch::OwnRestarts::new(
                hosting.mailboxes(),
                hosting.ledger(),
                hosting.paused(),
                &held_herds,
            )
        });
    let checks_own = own.is_some();
    let mut poll = || match own.as_mut() {
        Some(own) => own.poll(&mut |warning| eprintln!("loopherd watch: {warning}")),
        None => None,
    };
    let shepherd = hosting.as_ref().and_then(|hosting| {
        joined_shepherd(&session, hosting, herds, told.as_deref())
            .inspect_err(|e| {
                eprintln!("loopherd watch: warning: phone messages go unclaimed here: {e:#}")
            })
            .ok()
            .flatten()
    });
    let route = shepherd_inbox::Route {
        connect: std::sync::Arc::new(|| {
            let config = herd::config_dir_from_env().context(dirs::Unset::Config)?;
            serve::joined(&config).map(connection)
        }),
        dir: authority.place().message_claims.clone(),
        asks: std::sync::Arc::new(|_: &str| true),
        shares: std::sync::Arc::new(|_: &str| shepherd_inbox::Listening::STARTING),
        followed: true,
        left: None,
    };
    let inbox = shepherd_inbox::Inbox::routed(move || Ok(Some(route.clone())));
    let mut unclaimed = None;
    let mut claim = || {
        let (name, own) = shepherd.as_ref()?;
        let claimed = inbox.claim(name, own);
        let failure = claimed.as_ref().err().map(|e| format!("{e:#}"));
        watch::warn_once(&mut unclaimed, failure, &mut |why| {
            eprintln!("loopherd watch: warning: claim the phone's messages: {why}")
        });
        let claimed = claimed.ok().flatten();
        // One claimed is heard of by the wake it makes.
        if let (Some(beside), None) = (beside, &claimed) {
            beside.heard.tell(inbox.listening());
        }
        claimed
    };
    let claims: Option<&mut joined::ClaimMessages> = match shepherd.is_some() {
        true => Some(&mut claim),
        false => {
            if let Some(beside) = beside {
                beside.heard.tell(shepherd_inbox::Listening::NO);
            }
            None
        }
    };
    let remote = pairing.log;
    let follows: std::sync::Arc<joined::Follows> =
        std::sync::Arc::new(move |herd: &str, cursor: u64| {
            Box::new(remote.follow(herd, cursor)) as Box<dyn herd_log::Follow>
        });
    let restarts: Option<&mut joined::OwnRestarts> = match checks_own {
        true => Some(&mut poll),
        false => None,
    };
    let woke = joined::watch(
        &mut authority,
        follows,
        herds,
        timeout,
        &watcher,
        restarts,
        claims,
    )?;
    Ok(match woke {
        joined::Ended::Woke(wake) => FollowedEnd::Woke(Box::new(FollowedWake {
            wake: *wake,
            mailboxes: mailboxes.clone(),
            failure: failure.take(),
            shepherd: shepherds_name.clone(),
            _held: held,
        })),
        joined::Ended::TimedOut => FollowedEnd::TimedOut,
        joined::Ended::Rescoped => FollowedEnd::Rescoped,
    })
}

/// Fails on one of `named` that `over` gives another shepherd than `name`.
fn refuse_out_of_scope(
    over: &std::collections::BTreeMap<String, String>,
    named: &[String],
    name: &str,
) -> Result<()> {
    for herd in named {
        if let Some(other) = over.get(herd).filter(|other| *other != name) {
            bail!("herd {herd} is {other}'s, so {name}'s watch can't read it");
        }
    }
    Ok(())
}

/// The followed herds as this machine's own shepherd's watch reads them: in
/// a thread, since the authority may take long to answer, or not answer.
struct FollowedWatch {
    news: std::sync::mpsc::Receiver<FollowedNews>,
    /// Has the thread, which ends its watch once woken, watch again.
    again: std::sync::mpsc::Sender<()>,
    open: Arc<std::sync::atomic::AtomicBool>,
    heard: Arc<Heard>,
    sends: Arc<Sends>,
    /// Why they aren't read now, as last warned.
    unread: Option<String>,
}

enum FollowedNews {
    Reached,
    Unread(String),
    Woke(Box<FollowedWake>),
}

impl FollowedWatch {
    /// How long until an authority that was down is tried again.
    const RETRY: Duration = Duration::from_secs(5);

    /// Watches `herds`, every followed one when empty, as `shepherd`'s.
    fn start(place: &joined::Place, herds: Vec<String>, shepherd: &str) -> Result<FollowedWatch> {
        use shepherd_inbox::Listening;
        use std::sync::atomic::AtomicBool;

        let over = place.shepherds();
        refuse_out_of_scope(&over, &herds, shepherd)?;
        // As last synced, until the authority answers.
        let ours = over
            .iter()
            .filter(|(herd, name)| (herds.is_empty() || herds.contains(herd)) && *name == shepherd);
        let ours: Vec<&String> = ours.map(|(herd, _)| herd).collect();
        let mut states = ours.iter().filter_map(|herd| place.state(herd));
        let open = Arc::new(AtomicBool::new(
            states.any(|state| joined::has_work(&state)),
        ));
        // A shepherd with no followed herd never waits for the authority.
        let heard = match ours.is_empty() {
            false => Listening::STARTING,
            true if place.ever_synced() => Listening::NO,
            true => Listening::UNTOLD,
        };
        let heard = Arc::new(Heard(heard.into()));
        let (send, news) = std::sync::mpsc::channel();
        let (again, dropped) = std::sync::mpsc::channel();
        let (shepherd, still_open) = (shepherd.to_string(), open.clone());
        let still_heard = heard.clone();
        let sends = Arc::new(Sends::default());
        let sent_here = sends.clone();
        let watch = move || {
            let beside = Alongside {
                shepherd: &shepherd,
                open: &still_open,
                heard: &still_heard,
                sends: &sent_here,
            };
            let reached = || drop(send.send(FollowedNews::Reached));
            let handover = std::cell::RefCell::default();
            loop {
                let news = match watch_followed(&herds, None, Some(&beside), &handover, &reached) {
                    // The watch prints it and ends, and the next one reads on
                    // from there, unless it drops it as no longer its own.
                    Ok(FollowedEnd::Woke(wake)) => {
                        let sent = send.send(FollowedNews::Woke(wake)).is_ok();
                        if !sent || dropped.recv().is_err() {
                            return;
                        }
                        continue;
                    }
                    Ok(FollowedEnd::TimedOut | FollowedEnd::Rescoped) => continue,
                    Err(e) => {
                        still_heard.tell(still_heard.get().asked());
                        FollowedNews::Unread(format!("{e:#}"))
                    }
                };
                if send.send(news).is_err() {
                    return;
                }
                std::thread::sleep(FollowedWatch::RETRY);
            }
        };
        std::thread::Builder::new()
            .name("followed herds".into())
            .stack_size(STACK)
            .spawn(watch)
            .context("start watching the followed herds")?;
        Ok(FollowedWatch {
            news,
            again,
            open,
            heard,
            sends,
            unread: None,
        })
    }
}

/// Dropped as the watch ends, right before the process does.
impl Drop for FollowedWatch {
    fn drop(&mut self) {
        self.sends.end();
    }
}

impl watch::Beside for FollowedWatch {
    fn poll(&mut self, warn: &mut dyn FnMut(&str)) -> Option<watch::BesideWake> {
        while let Ok(news) = self.news.try_recv() {
            match news {
                FollowedNews::Reached => self.unread = None,
                FollowedNews::Unread(why) => {
                    let why = format!(
                        "warning: the followed herds go unwatched until the authority answers: {why}"
                    );
                    watch::warn_once(&mut self.unread, Some(why), warn);
                }
                FollowedNews::Woke(mut woke) => {
                    if woke.wake.moved() {
                        drop(woke);
                        let _ = self.again.send(());
                        continue;
                    }
                    let (lines, messages) = woke.wake.take_lines();
                    return Some(watch::BesideWake {
                        lines,
                        messages,
                        waiting: woke.wake.waiting.clone(),
                        mark_read: Box::new(move |warn| woke.mark_read(warn)),
                    });
                }
            }
        }
        None
    }

    fn has_work(&self) -> bool {
        self.open.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn listening(&self) -> shepherd_inbox::Listening {
        self.heard.get()
    }
}

/// The commands a lead's pane refuses, named, with why (D110). Commands a
/// lead's broker carries out, or that refuse a lead themselves, aren't here.
fn refused_to_leads(command: &Command) -> Option<(&'static str, &'static str)> {
    const HERD_FILE: &str = "a herd file is the human's to change";
    const CONFIG: &str = "config.toml is the human's to change";
    const PAUSE: &str = "pausing a herd is the human's";
    const REPLYING: &str = "replying to a phone message is the shepherd's";
    Some(match command {
        Command::Lead(_) => ("lead", "starting a lead is the shepherd's"),
        Command::Revive { .. } => ("revive", "reviving members is the shepherd's"),
        Command::Pause { .. } => ("pause", PAUSE),
        Command::Resume { .. } => ("resume", PAUSE),
        Command::Herd {
            action: HerdAction::Set { .. },
        } => ("herd set", HERD_FILE),
        Command::Herd {
            action: HerdAction::Unset { .. },
        } => ("herd unset", HERD_FILE),
        Command::Herd {
            action: HerdAction::Remove { .. },
        } => ("herd remove", HERD_FILE),
        Command::Herd {
            action: HerdAction::Rename { .. },
        } => ("herd rename", HERD_FILE),
        Command::Herd {
            action: HerdAction::Share { .. },
        } => ("herd share", "sharing a herd is the human's"),
        Command::Authority {
            action: AuthorityAction::Follow { .. },
        } => ("authority follow", CONFIG),
        Command::Authority {
            action: AuthorityAction::Unfollow { .. },
        } => ("authority unfollow", CONFIG),
        Command::Init(_) => ("init", HERD_FILE),
        Command::Shepherd {
            action: ShepherdAction::Claim { .. },
        } => ("shepherd claim", "naming a shepherd is the shepherd's"),
        Command::Shepherd {
            action: ShepherdAction::Reply { .. },
        } => ("shepherd reply", REPLYING),
        Command::Start => ("start", "a first run's setup is the human's"),
        Command::LeadDefaults { set: Some(_) } => ("lead-defaults", CONFIG),
        Command::Config {
            action: ConfigAction::Set { .. } | ConfigAction::Unset { .. },
        } => ("config", CONFIG),
        // Plain setup only names its flags without a terminal, and the
        // installer a lead may run (D17) runs it so.
        Command::Setup(args)
            if args.again || args.lead_defaults.is_some() || args.context.is_some() =>
        {
            ("setup", CONFIG)
        }
        Command::MergeGuard { .. } => (
            "merge-guard",
            "a herd's credentials are the human's to set up",
        ),
        Command::Broker { .. } => ("broker", "a lead's broker starts outside its sandbox"),
        Command::RestartWait { .. } => {
            ("restart-wait", "a lead's broker starts its restart waiter")
        }
        Command::LandWait { .. } => ("land-wait", "a lead's broker starts its land waiter"),
        // --check changes nothing, as doctor doesn't.
        Command::Update { check: false, .. } => (
            "update",
            "updating loopherd is the human's unless the lead's herd sets [lead] install = true",
        ),
        _ => return None,
    })
}

/// Refuses the running command, `why` saying whose it is, in a lead's pane
/// or sandbox, as [`own_lead`] places it.
fn refuse_from_lead(
    authority: &EmbeddedAuthority,
    why: &str,
    by_pane: bool,
    ledger_free: bool,
) -> Result<()> {
    let ledger = authority.ledger();
    let lead = match by_pane {
        true => own_lead(authority),
        false => Paths::of(authority).ok().and_then(|paths| {
            broker::find_lead(
                &paths,
                ledger,
                &process::ProcFs,
                std::process::id(),
                None,
                || false,
            )
        }),
    };
    broker::refuse_from_lead(lead.as_ref(), ledger, &process::ProcFs, why, ledger_free)
}

/// Whether the lead in this pane may install, by its herd's `[lead] install`.
fn own_lead_installs(authority: &EmbeddedAuthority) -> bool {
    let Some(lead) = own_lead(authority) else {
        return false;
    };
    let installs = || -> Result<bool> {
        let herd = authority
            .ledger()
            .entries()?
            .remove(lead.lead())
            .and_then(|record| record.herd)
            .context("the lead's herd")?;
        Ok(herd::lead_switches(&Paths::of(authority)?, &herd)?.install)
    };
    installs().unwrap_or(false)
}

/// Refused commands that change only config or herd files, never the ledger.
fn ledger_free(command: &Command) -> bool {
    matches!(
        command,
        Command::Herd {
            action: HerdAction::Set { .. } | HerdAction::Unset { .. },
        } | Command::Init(_)
            | Command::LeadDefaults { .. }
            | Command::Config { .. }
            | Command::Setup(_)
            | Command::MergeGuard { .. }
            | Command::Update { .. }
    )
}

/// herdr runs `revive --startup` with its focused pane's id, which may be a
/// lead's, so only its lineage or a sandbox can make it a lead's.
fn by_pane(command: &Command) -> bool {
    !matches!(command, Command::Revive { startup: true, .. })
}

fn run_herd(action: HerdAction, authority: Result<EmbeddedAuthority>) -> Result<i32> {
    let paths = paths_of(&authority)?;
    match action {
        HerdAction::Get { herd, key } => println!("{}", herd::get(&paths, &herd, &key)?),
        HerdAction::Set { herd, key, value } => {
            herd::set(&paths, &herd, &key, &value)?;
            println!("set {key} = {value} in {herd}");
        }
        HerdAction::Unset { herd, key } => match herd::unset(&paths, &herd, &key)? {
            true => println!("unset {key} in {herd}"),
            false => println!("{key} was not set in {herd}"),
        },
        HerdAction::Upgrade { herd } => {
            let authority = authority?;
            let running_leads = running_leads(&authority)?;
            let stdin = std::io::stdin();
            let mut input = stdin.lock();
            let terminal = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
            let how = herd::Upgrade {
                running_leads: &running_leads,
                now: SystemTime::now(),
                terminal: terminal.then_some(&mut input as &mut dyn BufRead),
                render: &|herd, template| init::template(&paths, herd, template, None),
                local_tracker: &init::tracker_is_local,
                members: &LedgerMembers(Some(&authority)),
                lacks_wayfinding_setup: &|herd| init::lacks_wayfinding_setup(&paths, herd),
                wayfinding_setup: &|herd| init::wayfinding_setup(&paths, herd),
            };
            herd::upgrade(&paths, herd.as_deref(), how, &mut std::io::stdout())?;
        }
        HerdAction::Remove {
            herd,
            dry_run,
            keep_history,
        } => {
            let mut authority = authority?;
            if !dry_run {
                refuse_before_conversion(&paths, &[&herd], "its removal")?;
            }
            let shared = match dry_run {
                true => None,
                false => shared_as(&paths, &herd)?,
            };
            let stores = authority.clone();
            // Only while [shared] lists it can its rename be run again.
            if shared.is_some()
                && stores.herds().stored(&herd)?.is_none()
                && let Some(new) = stores.herds().unfinished_rename(&herd)?
            {
                bail!(
                    "refused: renaming {herd} to {new} was interrupted; finish it first: \
                     loopherd herd rename {herd} {new}"
                );
            }
            let publishing = shared.as_ref().map(|s| s.ground(&stores));
            let publishing = publishing
                .as_ref()
                .map(|ground| share::command::Moving::begin(ground, &herd))
                .transpose()?;
            let has_runs = |r: &ledger::AgentRecord| r.herd.as_deref() == Some(&*herd);
            if let Some(publishing) = &publishing
                && authority.herds().stored(&herd)?.is_none()
                && !authority.ledger().entries()?.values().any(has_runs)
            {
                println!("{}", publishing.removed()?);
                return Ok(0);
            }
            let state = authority.local_paths().state.to_path_buf();
            let records = herd::Records {
                herds: stores.herds(),
                reports: &report::local::dir(&state),
                handoffs: stores.handoffs(),
                paused: stores.paused(),
                gates: stores.gates(),
            };
            let ledger = authority.ledger_mut();
            let how = herd::Removal {
                dry_run,
                keep_history,
            };
            let mut out = vec![];
            let result = herd::remove(
                &paths.home,
                &CliHerdr,
                ledger,
                &records,
                &herd,
                how,
                &mut out,
            );
            for line in out {
                println!("{line}");
            }
            result?;
            if !dry_run {
                share::command::forget_renaming(&paths.state, &herd)?;
            }
            match publishing {
                Some(publishing) => println!("{}", publishing.removed()?),
                // `serve` publishes the removal from its own log.
                None if !dry_run
                    && share::serves(paths.config_dir())
                    && config::remove_share(&config_of(&paths), &herd)? =>
                {
                    println!("took {herd} off [shared]");
                }
                None => {}
            }
        }
        HerdAction::Rename { old, new } => {
            let mut authority = authority?;
            refuse_followed_name(&new)?;
            refuse_before_conversion(&paths, &[&old, &new], "a rename")?;
            let stores = authority.clone();
            let shared = shared_as(&paths, &old)?;
            // Whether this machine's own `serve` publishes it, from its own log.
            let served = match share::serves(paths.config_dir()) {
                true => config::shares(&config_of(&paths))?.remove(&old),
                false => None,
            };
            let publishing = shared.as_ref().map(|s| s.ground(&stores));
            let publishing = publishing
                .as_ref()
                .map(|ground| share::command::Moving::begin(ground, &old))
                .transpose()?;
            let renamed = match &publishing {
                Some(publishing) => publishing.left_unpublished(&new)?,
                None => false,
            };
            if !renamed {
                // The name of a herd here already is refused below, and is nobody else's to know.
                if let Some(publishing) = &publishing
                    && stores.herds().stored(&new)?.is_none()
                {
                    publishing.refuse_taken(&new)?;
                }
                let moving = || {
                    unlist_undefined(&paths, &new)?;
                    // Before the files move, so that `new` is never private.
                    if let Some(share) = served {
                        config::set_share(&config_of(&paths), &new, share)?;
                    }
                    Ok(())
                };
                let moved = || match &publishing {
                    Some(publishing) => publishing.renamed_to(&new),
                    None => Ok(()),
                };
                let steps = herd::Steps {
                    moving: &moving,
                    moved: &moved,
                };
                let ledger = authority.ledger_mut();
                let lines = herd::rename(&paths, &CliHerdr, ledger, &stores, &old, &new, &steps);
                if served.is_some() {
                    let gone = match lines.is_err() && stores.herds().stored(&old)?.is_some() {
                        true => &new,
                        false => &old,
                    };
                    if stores.herds().stored(gone)?.is_none() {
                        config::remove_share(&config_of(&paths), gone)?;
                    }
                }
                let lines = lines?;
                lines.iter().for_each(|line| println!("{line}"));
                if served.is_some() {
                    println!("{new} is shared in {old}'s place");
                }
            }
            if let Some(publishing) = publishing {
                println!("{}", publishing.renamed(&new)?);
            }
        }
        HerdAction::Share { herd, yes, dry_run } => {
            let authority = authority?;
            if let Some(member) = caller(&authority) {
                bail!("refused: sharing a herd is the human's, and this runs in {member}'s pane");
            }
            let config = paths.config_dir();
            let terminal = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
            let how = share::command::How {
                yes,
                dry_run,
                terminal,
            };
            if share::serves(config) {
                share_on_own_serve(&paths, &authority, &herd, how)?;
                return Ok(0);
            }
            if config::joined_authority(&config.join("config.toml"))?.is_none() {
                bail!(
                    "refused: this machine is joined to no authority to share {herd} on; \
                     `loopherd authority join <url>` joins one{}",
                    match config::hosted_authority(&config.join("config.toml"))? {
                        Some(_) =>
                            ", or start `loopherd host`, which rewrites [authority] url, \
                             and until it can publishes only herds already published from here",
                        None => "",
                    }
                );
            }
            let here = Here::read(&paths)?;
            let authority = EmbeddedAuthority::from_env()?;
            share::command::share(
                &here.ground(&authority),
                &herd,
                how,
                &mut std::io::stdin().lock(),
                &mut std::io::stdout(),
            )?;
        }
    }
    Ok(0)
}

/// Shares `herd` on the `serve` this machine runs, which needs no pairing but
/// the one `serve` keeps for this machine's own commands.
fn share_on_own_serve(
    paths: &Paths,
    authority: &EmbeddedAuthority,
    herd: &str,
    how: share::command::How,
) -> Result<()> {
    let config = paths.config_dir();
    if !serve::is_served(&serve::log_dir(&paths.state))? {
        bail!(
            "refused: no `loopherd authority serve` runs here, which publishes a shared herd; \
             start it, then run this again"
        );
    }
    if !matches!(
        config::serve_list(&config_of(paths))?,
        config::ServeList::Has(_)
    ) {
        bail!(
            "refused: {} has no list of the herds `loopherd authority serve` shares, which that \
             writes as it starts; restart it, and if it warns that it can't, fix that first",
            config_of(paths).display()
        );
    }
    let pairing = serve::local(config)?;
    let people = || serve::people_now(&pairing);
    let ground = share::command::OwnServe {
        config: config_of(paths),
        log: &pairing.log,
        authority,
        home: &paths.home,
        people: &people,
    };
    let (stdin, stdout) = (std::io::stdin(), std::io::stdout());
    share::command::share_on_serve(&ground, herd, how, &mut stdin.lock(), &mut stdout.lock())
}

/// What this machine shares its herds through.
struct Here {
    sharing: share::Sharing,
    pairing: serve::Joined,
    place: joined::Place,
    places: PathBuf,
    home: PathBuf,
    people: Box<dyn Fn() -> Result<serve::RemotePeople>>,
    agents: Option<Vec<herdr::Agent>>,
}

impl Here {
    fn read(paths: &Paths) -> Result<Here> {
        let config = paths.config_dir().to_path_buf();
        let pairing = serve::joined(&config).context("refused: this machine isn't paired")?;
        let url = pairing.url.clone();
        let mut agents = herdr::Herdr::agents_within(&CliHerdr, Duration::from_secs(5))
            .ok()
            .flatten();
        if let Some(agents) = &mut agents {
            let entries = EmbeddedAuthority::from_env()?.ledger().entries()?;
            matching::follow_continued(&CliHerdr, agents, entries.values());
        }
        Ok(Here {
            sharing: sharing_of(paths, &pairing),
            place: joined::Place::from_env()?,
            places: host_places(paths, &pairing.key),
            home: paths.home.clone(),
            people: Box::new(move || serve::people_of(&config, &url)),
            agents,
            pairing,
        })
    }

    fn ground<'a>(&'a self, authority: &'a EmbeddedAuthority) -> share::command::Ground<'a> {
        share::command::Ground {
            sharing: &self.sharing,
            log: &self.pairing.log,
            authority,
            place: &self.place,
            home: &self.home,
            places: &self.places,
            people: &*self.people,
            agents: self.agents.as_deref(),
        }
    }
}

/// What `herd` is shared through; `None` for a private one.
fn shared_as(paths: &Paths, herd: &str) -> Result<Option<Here>> {
    let file = config::read(&paths.config_dir().join("config.toml"))?;
    let joined = matches!(file.authority, Some(config::AuthoritySetting::Joined(_)));
    match joined && file.shared.contains_key(herd) {
        true => Here::read(paths).map(Some),
        false => Ok(None),
    }
}

/// Fails, on a machine whose `config.toml` has the old `[authority] url`, when
/// one of `herds` is published from here, as `change` to it is recorded
/// nowhere until the authority has it: a herd renamed would be private, and
/// one made under the name of a herd removed would be published. Where this
/// machine's own `serve` published herds and has no list of them yet, writes
/// that, or fails while `serve` runs, which is then failing to.
fn refuse_before_conversion(paths: &Paths, herds: &[&str], change: &str) -> Result<()> {
    let config = paths.config_dir();
    if share::serves(config) {
        let log = serve::log_dir(&paths.state);
        if log.exists() && config::serve_list(&config_of(paths))? == config::ServeList::Never {
            let can = "refused: can't tell which herds `loopherd authority serve` published";
            let Some(log) =
                serve::JournaledLog::open_unserved(&log, herd_state::fold).context(can)?
            else {
                bail!(
                    "refused: `loopherd authority serve` hasn't written which herds it shares, so \
                     {change} could share or hide one; restart it, then run this again"
                );
            };
            if let Some(converted) = share::Serving::new(config).convert(&log)? {
                say_converted(&config_of(paths), &converted);
            }
        }
        return Ok(());
    }
    let Some(url) = config::hosted_authority(&config.join("config.toml"))? else {
        return Ok(());
    };
    const FIRST: &str = "start `loopherd host`, which rewrites [authority] url in config.toml, \
                         then run this again";
    let own = own_herds(config, &paths.state);
    for herd in herds {
        let published = own.shares(herd).with_context(|| {
            format!("refused: can't tell whether {herd} is published from here; {FIRST}")
        })?;
        if published {
            bail!(
                "refused: {herd} is published on {url} from here, and {change} can't be \
                 published yet; {FIRST}"
            );
        }
    }
    Ok(())
}

/// Takes `herd`, about to be written or renamed to and defined here by no
/// file, off `[shared]`, where an earlier herd of that name left it, so that
/// the new one starts private.
fn unlist_undefined(paths: &Paths, herd: &str) -> Result<()> {
    if paths.definitions.stored(herd)?.is_none() {
        share::command::forget_renaming(&paths.state, herd)?;
    }
    let config = paths.config_dir().join("config.toml");
    let listed = config::shares(&config).is_ok_and(|shares| shares.contains_key(herd));
    if listed && paths.definitions.stored(herd)?.is_none() {
        config::remove_share(&config, herd)?;
        println!("took {herd} off [shared] in config.toml, left there by an earlier herd");
    }
    Ok(())
}

/// `authority`'s [`Paths`]; with no authority, why [`Paths::from_env`] fails.
fn paths_of(authority: &Result<EmbeddedAuthority>) -> Result<Paths> {
    match authority {
        Ok(authority) => Paths::of(authority),
        Err(_) => Paths::from_env(),
    }
}

/// The [`Paths`] that hold `herd`: `authority`'s, or this machine's own files
/// for a private herd on a machine that follows others.
fn paths_of_herd(authority: &EmbeddedAuthority, herd: Option<&str>) -> Result<Paths> {
    if authority.ledger().joined()
        && let Some(herd) = herd
        && joined::Place::from_env()?.is_own(herd)
    {
        return Paths::of(&EmbeddedAuthority::from_env()?);
    }
    Paths::of(authority)
}

/// For a command that holds no authority.
fn config_path() -> Result<PathBuf> {
    Ok(herd::config_file(&Paths::from_env()?))
}

fn run_config(action: ConfigAction) -> Result<i32> {
    let config = config_path()?;
    match action {
        ConfigAction::Get { key } => match config::get(&config, &key)? {
            Some(value) => println!("{value}"),
            None => bail!("{key} is not set"),
        },
        ConfigAction::Set { key, value } => {
            config::set(&config, &key, &value)?;
            println!(
                "set {key} = {}",
                config::get(&config, &key)?.unwrap_or_default()
            );
        }
        ConfigAction::Unset { key } => match config::unset(&config, &key)? {
            true => println!("unset {key}"),
            false => println!("{key} was not set"),
        },
    }
    Ok(0)
}

fn run_install_summary(args: InstallSummaryArgs) -> Result<i32> {
    let hooks_file = match &args.settings {
        Some(settings) => settings.clone(),
        None => install_hook::default_settings()?,
    };
    // A missing file means no offers ran, as from an installer without bash.
    let extras = match &args.extras {
        Some(file) => std::fs::read_to_string(file).unwrap_or_default(),
        None => String::new(),
    };
    let install = install_summary::Install {
        binary: &args.binary,
        settings: args.settings.as_deref(),
        hooks_file: &hooks_file,
        hooks: install_hook::installed(&hooks_file)?,
        release: args.release.as_deref(),
        extras: &extras,
        allows: install_allows::present(&hooks_file),
    };
    let look = look::Look::new(std::io::stdout().is_terminal(), dirs::env);
    install_summary::lines(&install, &config_path()?, &look)
        .iter()
        .for_each(|line| println!("{line}"));
    Ok(0)
}

fn run_setup(args: SetupArgs) -> Result<i32> {
    let paths = Paths::from_env()?;
    let mut terminal =
        platform::terminal().map(|(input, output)| (std::io::BufReader::new(input), output));
    // Bytes written to `CONOUT$` are read in the console's code page, so only
    // through std, which writes a console UTF-16, do the drawn lines survive.
    let mut stderr = std::io::stderr();
    let through_std = cfg!(windows) && stderr.is_terminal();
    let lines = setup::setup(
        setup::Request {
            paths: &paths,
            again: args.again,
            skip_lead_defaults: args.skip_lead_defaults,
            lead_defaults: args.lead_defaults,
            context: args.context,
            revive_on_startup: args.revive_on_startup,
            sections: std::env::var(setup::SECTIONS)
                .ok()
                .filter(|s| !s.is_empty()),
        },
        terminal.as_mut().map(|(input, output)| setup::Tty {
            input,
            output: match through_std {
                true => &mut stderr,
                false => output,
            },
            look: look::Look::new(cfg!(unix) || through_std, dirs::env),
        }),
    )?;
    lines
        .iter()
        .for_each(|line| println!("{}", look::wrapped("", line)));
    if let Ok(sandbox::Sockets::Open(sandbox::Unavailable { why, fix })) =
        sandbox::probe(&dirs::lasting(dirs::env))
    {
        // One that fits a line may be a command to paste.
        let fix = match fix.chars().count() {
            ..=80 => look::whole(&fix),
            _ => fix,
        };
        let note = format!(
            "note: Claude Code's sandbox can't block Unix sockets here ({why}), so a sandboxed \
             lead can reach herdr, your ssh agent and WSL2's Windows interop; to close them: {fix}"
        );
        println!("\n{}", look::wrapped("", &note));
    }
    Ok(0)
}

fn run_merge_guard(herd: &str, authority: Result<EmbeddedAuthority>) -> Result<i32> {
    let paths = paths_of(&authority)?;
    merge_guard::setup(&paths, herd)?
        .iter()
        .for_each(|line| println!("{line}"));
    Ok(0)
}

fn run_lead_defaults(set: Option<String>) -> Result<i32> {
    let paths = Paths::from_env()?;
    let config = herd::config_file(&paths);
    if let Some(list) = set {
        let defaults = config::lead_defaults_after_set(&config, &list)?;
        herd::refuse_breaking_lead_defaults(&paths, &defaults)?;
        config::set_lead_defaults(&config, &list)?;
    }
    if let Some(defaults) = config::lead_defaults(&config)?.filter(SwitchValues::sets_a_switch) {
        println!("{}", defaults.over(&Default::default()).lines());
    }
    Ok(0)
}

fn run_pause(authority: &EmbeddedAuthority, herds: &HerdsArg, reason: Option<&str>) -> Result<i32> {
    let paths = Paths::of(authority).context("herd")?;
    let paused = authority.paused();
    let done = pause::pause(&paths, paused, herds.herds(), reason, SystemTime::now())?;
    done.lines.iter().for_each(|line| println!("{line}"));
    Ok(done.code)
}

fn run_resume(authority: &EmbeddedAuthority, herds: &HerdsArg) -> Result<i32> {
    let paths = Paths::of(authority).context("herd")?;
    let ledger = authority.ledger();
    let mailboxes = authority.mailboxes();
    let done = pause::resume(
        &paths,
        authority.paused(),
        ledger,
        mailboxes,
        &authority.watch_locks(),
        authority.handoffs(),
        herds.herds(),
    )?;
    done.lines.iter().for_each(|line| println!("{line}"));
    Ok(done.code)
}

fn run_retire(
    authority: &mut EmbeddedAuthority,
    name: &str,
    close: bool,
    force: bool,
    tab: Option<String>,
) -> Result<i32> {
    run_routed(
        authority,
        &broker::Op::Retire {
            name: name.into(),
            close,
            force,
            tab,
        },
    )
}

fn run_release(
    authority: &mut EmbeddedAuthority,
    name: &str,
    keep_branch: bool,
    drop_branch: bool,
) -> Result<i32> {
    run_routed(
        authority,
        &broker::Op::Release {
            name: name.into(),
            keep_branch,
            drop_branch,
        },
    )
}

fn run_revive(
    authority: &mut EmbeddedAuthority,
    dry_run: bool,
    name: Option<String>,
    startup: bool,
    same_workspace: bool,
) -> Result<i32> {
    let refusal = "refused: revive is the shepherd's or the human's, and a lead runs this loopherd";
    let paths = Paths::of(authority)?;
    let caller = sandbox::calling_lead(
        &paths,
        authority.ledger(),
        &process::ProcFs,
        std::process::id(),
    );
    if !dry_run && !matches!(caller, Ok(None)) {
        bail!(refusal);
    }
    let mut brokers_only = false;
    let startup = match startup {
        false => None,
        true => {
            let config = herd::config_file(&Paths::of(authority).context("config")?);
            let full = config::revive_on_startup(&config)?;
            // Never herdr's own answer: outside a hook that is whichever server the CLI reaches.
            let socket = socket_from_env().context(
                "refused: HERDR_SOCKET_PATH is unset; --startup revives only the members of the herdr whose startup hook runs it",
            )?;
            if !full {
                println!(
                    "revive on startup is off, so this is for alive leads' brokers only; \
                     set [herdr_plugin] revive_on_startup = true in {} to resume and prompt members too",
                    config.display()
                );
                brokers_only = true;
            }
            Some(socket)
        }
    };
    let req = ReviveRequest {
        name,
        dry_run,
        settle_timeout: Duration::from_secs(30),
        poll_interval: Duration::from_millis(250),
        start_timeout: Duration::from_secs(60),
        mailboxes: authority.mailboxes().shared(),
        watch_locks: authority.watch_locks(),
        lock_timeout: Duration::from_secs(600),
        locks: authority.shared_locks(),
        server: startup.as_ref().and(platform::parent_id()),
        startup,
        paths: Paths::of(authority)?,
        sandbox: sandbox::probe,
        broker: broker::start,
        restart_broker: |paths, lead, within| {
            let exe = broker::runnable_exe().with_context(|| {
                format!(
                    "{lead}'s broker can't start; run loopherd revive --name {lead} to try again"
                )
            })?;
            broker::restart_broker(paths, lead, &exe, within, &mut Printed)
        },
        brokers_only,
        same_workspace,
        terminate: process::terminate,
        signalable: process::signalable,
        backgrounded: background::backgrounded,
        handoffs: authority.shared_handoffs(),
    };
    let revived = revive(
        &CliHerdr,
        &process::ProcFs,
        authority.ledger_mut(),
        &req,
        &live_session,
    )
    .map(|r| r.report());
    if let Ok((message, _)) = &revived
        && !message.is_empty()
    {
        println!("{message}");
    }
    // After the members, so none waits on a typed view's pane reaching its prompt.
    if let Some(socket) = req.startup.as_deref().filter(|_| !dry_run) {
        reopen_views(
            authority.local_paths().state,
            &herd::config_file(&paths),
            socket,
        );
    }
    Ok(revived?.1)
}

/// Reopens the views a restart of the herdr at `socket` killed; a live
/// handoff leaves them running.
fn reopen_views(state: &Path, config: &Path, socket: &Path) {
    let mut warnings = vec![];
    let Some(server) = platform::parent_id() else {
        return;
    };
    let layout = config::view_layout(config).0;
    let prompt = Duration::from_secs(10);
    let lines = view_pane::restore::reopen(&CliHerdr, state, socket, layout, prompt, &mut || {
        revive::live_handoff(&CliHerdr, &process::ProcFs, server, &mut warnings)
    });
    let swept = view_pane::restore::sweep_abandoned(state, socket, SystemTime::now());
    for line in warnings
        .iter()
        .map(|w| format!("warning: {w}"))
        .chain(lines)
        .chain(swept)
    {
        println!("{line}");
    }
}

fn run_status(
    authority: &mut EmbeddedAuthority,
    all: bool,
    strays: bool,
    json: bool,
) -> Result<i32> {
    use std::io::IsTerminal;
    if let Some(client) = own_broker(authority) {
        let op = broker::Op::Status {
            all,
            strays,
            json,
            color: std::io::stdout().is_terminal(),
        };
        return run_op(authority, Some(&client), &op);
    }
    let format = status_format(json);
    let shown = own_status(authority, Options { all, strays }, format)?;
    Ok(print_status(shown.output(format, None)?))
}

/// What `status` shows of the herds whose stores `authority` holds.
fn own_status(
    authority: &EmbeddedAuthority,
    options: Options,
    format: Format,
) -> Result<status::Shown> {
    let ledger = authority.ledger();
    broker::refuse_unrouted(ledger, "status")?;
    let pauses = pause::Pauses {
        store: authority.paused(),
        herds: authority.herds(),
    };
    // Paths needs HOME; without it status counts no herd's tasks.
    let paths = Paths::of(authority).ok();
    let timeout = remote_timeout().unwrap_or_else(|e| {
        let default = humantime::format_duration(REMOTE_TIMEOUT);
        eprintln!("loopherd status: warning: {e:#}; counting tasks with the default {default}");
        REMOTE_TIMEOUT
    });
    let queues = paths.as_ref().map(|paths| Queues { paths, timeout });
    let subagents = status::Subagents {
        mailboxes: authority.mailboxes(),
        now: SystemTime::now(),
    };
    let elsewhere = elsewhere(authority);
    let elsewhere = elsewhere.as_deref().map(|e| e as &dyn broker::Elsewhere);
    let kinds = sharing::Kinds::read_for(authority);
    let followed = kinds.as_ref().map(|k| k.followed_shepherds());
    let mut shown = status::shown(
        &CliHerdr,
        ledger,
        &pauses,
        queues.as_ref(),
        options,
        format,
        None,
        Some(&subagents),
        &authority.watch_locks(),
        &away::read(elsewhere, ledger, None),
        Some(&shepherds::Shepherds {
            herds: Some(authority.herds()),
            followed: &followed.unwrap_or_default(),
            checks: Some(shepherds::Checks {
                record: authority.shepherd(),
                procs: &process::ProcFs,
            }),
        }),
    )?;
    shown.tag_by(kinds.as_ref());
    Ok(shown)
}

/// `status` of `own`'s herds and the followed ones, as one listing.
fn status_of_both(own: &EmbeddedAuthority, options: Options, json: bool) -> Result<i32> {
    let format = status_format(json);
    // Synced first, so the shepherds over the followed herds are as of now.
    let followed = joined_read_unsynced().and_then(|mut followed| {
        let read = joined::read_status(&mut followed, options, format)?;
        Ok((followed, read))
    });
    let mut mine = own_status(own, options, format)?;
    let said = mine.problem.take().map(|p| p + "\n").unwrap_or_default();
    let out = match followed {
        Ok((followed, mut read)) => {
            // With no followed herd, none is stale, whatever its authority answers.
            if read.shown.is_none() || !followed.states().is_empty() {
                mine.code = mine.code.max(read.code);
            }
            read.code = mine.code;
            read.stderr = said + &read.stderr;
            if let Some(theirs) = read.shown.take() {
                mine.merge(theirs);
            }
            mine.tag_by(sharing::Kinds::from_env().as_ref());
            read.shown = Some(mine);
            read.output(&followed, format)?
        }
        Err(e) => status::Output {
            stderr: format!("{said}{e:#}\n"),
            code: 1,
            ..mine.output(format, None)?
        },
    };
    Ok(print_status(out))
}

fn status_format(json: bool) -> Format {
    use std::io::IsTerminal;
    match json {
        true => Format::Json,
        false => Format::Text {
            color: std::io::stdout().is_terminal(),
        },
    }
}

/// Prints `out` as `status` does, returning its exit code.
fn print_status(out: status::Output) -> i32 {
    print!("{}", out.stdout);
    for line in out.stderr.lines() {
        eprintln!("loopherd status: {line}");
    }
    out.code
}

/// The JSON object `mine` with `theirs`' lists added to its own and the
/// fields only `theirs` has; `theirs` may be empty.
fn merged_json(mine: &str, theirs: &str) -> Result<String> {
    use serde_json::{Map, Value};
    let mut merged: Map<String, Value> = serde_json::from_str(mine)?;
    if !theirs.trim().is_empty() {
        for (key, value) in serde_json::from_str::<Map<String, Value>>(theirs)? {
            match (merged.get_mut(&key), value) {
                (Some(Value::Array(held)), Value::Array(more)) => held.extend(more),
                (Some(_), _) => {}
                (None, value) => {
                    merged.insert(key, value);
                }
            }
        }
    }
    Ok(serde_json::to_string_pretty(&merged)? + "\n")
}

fn run_stats(
    authority: Result<impl Authority>,
    herd: Option<String>,
    window: usage::Window,
    json: bool,
) -> Result<i32> {
    let (out, warnings) = stats_of(authority, herd, window, json)?;
    print!("{out}");
    for warning in warnings {
        eprintln!("loopherd stats: warning: {warning}");
    }
    Ok(0)
}

/// `stats --json` of `own`'s herds and the followed ones, as one document.
fn stats_json_of_both(own: EmbeddedAuthority, window: usage::Window) -> Result<i32> {
    let (mine, mut warnings) = stats_of(Ok(own), None, window, true)?;
    let theirs = stats_of(joined_read(), None, window, true);
    let (theirs, code) = match theirs {
        Ok((theirs, more)) => {
            warnings.extend(more);
            (theirs, 0)
        }
        Err(e) => {
            eprintln!("loopherd stats: {e:#}");
            (String::new(), 1)
        }
    };
    print!("{}", merged_json(&mine, &theirs)?);
    for warning in warnings {
        eprintln!("loopherd stats: warning: {warning}");
    }
    Ok(code)
}

/// What `stats` prints of `herd`, or of every herd `authority` holds, and its warnings.
fn stats_of(
    authority: Result<impl Authority>,
    herd: Option<String>,
    window: usage::Window,
    json: bool,
) -> Result<(String, Vec<String>)> {
    if let (Some(since), Some(until)) = (window.since, window.until)
        && until <= since
    {
        let mut cli = Cli::command();
        // Building fills in each subcommand's usage line.
        cli.build();
        cli.find_subcommand_mut("stats")
            .expect("stats is a subcommand")
            .error(ErrorKind::ValueValidation, "--until must be after --since")
            .exit();
    }
    let authority = authority?;
    let ledger = authority.ledger();
    let claude_dir = install_hook::claude_dir().ok();
    let query = stats::Query {
        herd: herd.as_deref(),
        window,
        now: SystemTime::now(),
        claude_dir: claude_dir.as_deref(),
        gates: Some(authority.gates()),
    };
    require_known(authority.herds(), ledger, herd.as_deref())?;
    let (herds, warnings) = stats::stats(ledger, authority.mailboxes(), &query)?;
    let out = match json {
        true => serde_json::to_string_pretty(&serde_json::json!({ "herds": herds }))? + "\n",
        false => stats::render(&herds),
    };
    Ok((out, warnings))
}

fn run_view(authority: EmbeddedAuthority, all: bool, strays: bool) -> Result<i32> {
    let subscriber = SocketSubscriber::new(CliHerdr.socket());
    let herds = Paths::of(&authority)?;
    let (state, config) = (
        authority.local_paths().state.to_path_buf(),
        herd::config_file(&herds),
    );
    let view_pane = match own_pane() {
        // The split pane gets the herdr server's environment, so pin the
        // roots this view resolved, set in its own environment or not.
        Some(pane) => Some(shepherd_pane::ViewPane {
            pane,
            cwd: workspace_cwd()?,
            env: vec![
                ("XDG_STATE_HOME".into(), env_path(state.parent())?),
                ("LOOPHERD_CONFIG_DIR".into(), env_path(config.parent())?),
            ],
        }),
        None => None,
    };
    let recorded = record_view(&state);
    let dirs = tui::Dirs {
        herds,
        local_mailboxes: report::local::dir(&state),
        watch_locks: authority.watch_locks(),
        config,
        herdr_config: herdr_keys::config_path(dirs::env).ok(),
        // A popup with no readable cwd still opens, its `s` taking the default.
        cwd: match &view_pane {
            Some(view) => view.cwd.clone(),
            None => workspace_cwd().unwrap_or_default(),
        },
        view_pane,
        followed: follows_herds().then(|| tui::followed::Followed::reading(followed_snapshot)),
    };
    let forget = || {
        if let Some(view) = recorded
            && let Err(e) = view_pane::restore::forget(&state, &view.socket, &view.pane)
        {
            eprintln!("loopherd view: warning: {e:#}");
        }
    };
    let run = || {
        tui::run(
            CliHerdr,
            subscriber,
            authority,
            dirs,
            Options { all, strays },
            tui::theme::Theme::from_env(
                std::env::var("COLORTERM").ok().as_deref(),
                std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()),
            ),
            std::env::var(view_pane::NOTE)
                .ok()
                .filter(|n| !n.is_empty()),
        )
    };
    run_recorded(run, forget)
}

fn follows_herds() -> bool {
    joined_url().is_some() && joined::Place::from_env().is_ok_and(|place| place.follows_any())
}

/// The followed herds for the view, or the `last` read of them when they can't be read at all.
fn followed_snapshot(last: tui::followed::Snapshot) -> tui::followed::Snapshot {
    use tui::followed::Snapshot;

    let options = Options {
        all: true,
        strays: false,
    };
    let unread = |why: &str| {
        let why = why.lines().next().unwrap_or_default();
        Some(format!("followed herds: {why}"))
    };
    let read = joined_read_unsynced().and_then(|mut authority| {
        // As JSON, whose members list their subagents, as the view does.
        let read = joined::read_status(&mut authority, options, Format::Json)?;
        Ok((authority, read))
    });
    let (authority, read) = match read {
        Ok(read) => read,
        Err(e) => {
            return Snapshot {
                problem: unread(&format!("{e:#}")),
                ..last
            };
        }
    };
    let problem = match read.code {
        0 => None,
        _ => unread(&read.stderr),
    };
    let Some(mut shown) = read.shown else {
        return Snapshot { problem, ..last };
    };
    shown.tag_by(sharing::Kinds::from_env().as_ref());
    let place = authority.place();
    Snapshot {
        mail: tui::mail::Mail::read(authority.mailboxes(), &place.mailboxes, &shown.view),
        herds: shown.view.herds,
        retired: shown.view.retired.unwrap_or_default(),
        shepherds: place.shepherds(),
        problem,
    }
}

/// Runs a view, forgetting its record unless herdr stopping ended it. A panic
/// forgets it too before unwinding on.
fn run_recorded(run: impl FnOnce() -> Result<i32>, forget: impl FnOnce()) -> Result<i32> {
    let exit = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run));
    if !view_record_outlives(&exit) {
        forget();
    }
    exit.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

/// A view stopped by SIGHUP or SIGTERM, as herdr going down stops it, leaves
/// its record for a restart to reopen. Any other exit leaves its pane to the
/// human, so a reused shell isn't replaced at the next restart.
#[cfg(unix)]
fn view_record_outlives(exit: &std::thread::Result<Result<i32>>) -> bool {
    matches!(exit, Ok(Ok(code)) if [libc::SIGHUP, libc::SIGTERM].map(|s| 128 + s).contains(code))
}

#[cfg(windows)]
fn view_record_outlives(_: &std::thread::Result<Result<i32>>) -> bool {
    false
}

/// Records a view running in a pane, so a herdr restart reopens it.
fn record_view(state: &Path) -> Option<view_pane::restore::OpenView> {
    let var = |name| std::env::var(name).ok().filter(|v: &String| !v.is_empty());
    let pane = own_pane()?;
    let tab = var("HERDR_TAB_ID").or_else(|| CliHerdr.pane(&pane).ok().map(|p| p.tab_id));
    let view = view_pane::restore::OpenView {
        tab: tab?,
        socket: socket_from_env()?,
        beside: var(view_pane::BESIDE),
        plugin: var("HERDR_PLUGIN_ENTRYPOINT_ID").as_deref() == Some("view"),
        pane,
    };
    match view_pane::restore::record(state, &view) {
        Ok(()) => Some(view),
        Err(e) => {
            eprintln!("loopherd view: warning: a herdr restart won't reopen this view: {e:#}");
            None
        }
    }
}

fn env_path(dir: Option<&Path>) -> Result<String> {
    let dir = dir.context("a state or config path has no parent")?;
    dir.to_str()
        .map(String::from)
        .with_context(|| format!("{} is not UTF-8", dir.display()))
}

/// Where the human works: a plugin pane's workspace, whose own cwd is the
/// plugin's directory, else the current directory.
fn workspace_cwd() -> Result<PathBuf> {
    let context = std::env::var("HERDR_PLUGIN_CONTEXT_JSON").ok();
    let workspace = context
        .and_then(|json| serde_json::from_str::<serde_json::Value>(&json).ok())
        .and_then(|c| c["workspace_cwd"].as_str().map(PathBuf::from));
    match workspace {
        Some(cwd) => Ok(cwd),
        None => std::env::current_dir().context("current directory"),
    }
}

fn run_view_beside_shepherd(authority: &EmbeddedAuthority) -> Result<i32> {
    let current = std::env::var("HERDR_PANE_ID")
        .ok()
        .filter(|p| !p.is_empty());
    // A malformed layout's warning is the opened view's to show.
    let layout = Paths::of(authority).map_or(Default::default(), |paths| {
        config::view_layout(&herd::config_file(&paths)).0
    });
    match view_pane::open(
        &CliHerdr,
        &process::ProcFs,
        authority.shepherd(),
        current.as_deref(),
        layout,
        &[],
    )? {
        view_pane::Opened::BesideShepherd { pane, how } => {
            println!("{} beside the shepherd's pane {pane}", view_outcome(&how))
        }
        view_pane::Opened::Beside { pane, why, how } => {
            println!("{} beside pane {pane}: {why}", view_outcome(&how))
        }
        view_pane::Opened::Popup { why } => println!("opened the view in the popup: {why}"),
    }
    Ok(0)
}

fn run_focus_shepherd(authority: &EmbeddedAuthority, if_on: Option<String>) -> Result<i32> {
    let pane = if_on
        .or_else(own_pane)
        .context("refused: no pane to check; pass --if-on <pane>, or run it in a herdr pane")?;
    let named = shepherd_of_pane(authority, &pane);
    let named = (named != context::SHEPHERD).then(|| authority.shepherd().of(&named));
    let shepherd = named.as_deref().unwrap_or(authority.shepherd());
    let handback = shepherd_pane::hand_back(&CliHerdr, &process::ProcFs, shepherd, &pane);
    println!("{handback}");
    Ok(0)
}

/// The shepherd of the member in `pane`: its herd's, else the named shepherd
/// that spawned it, else the one the herd view's `s` would bring up from here.
fn shepherd_of_pane(authority: &EmbeddedAuthority, pane: &str) -> String {
    let member = authority.ledger().entries().ok().and_then(|entries| {
        entries
            .into_values()
            .find(|r| !r.retired && (r.pane_id == pane || r.env_pane_id.as_deref() == Some(pane)))
    });
    if let Some(named) = member
        .as_ref()
        .filter(|m| m.herd.is_none())
        .and_then(|m| m.shepherd.clone())
    {
        return named;
    }
    let herd = member.and_then(|m| m.herd);
    let cwd = std::env::current_dir().unwrap_or_default();
    match Paths::of(authority) {
        Ok(paths) => shepherd_pane::shepherd_for(&paths, herd.as_deref(), &cwd),
        Err(_) => context::SHEPHERD.into(),
    }
}

fn run_view_in_popup() -> Result<i32> {
    CliHerdr.open_plugin_pane("view", &herdr::Placement::Manifest, &[])?;
    Ok(0)
}

fn view_outcome(how: &view_pane::How) -> String {
    match how {
        view_pane::How::Opened => "opened the view".into(),
        view_pane::How::OpenedFocused => "opened and focused the view".into(),
        view_pane::How::Focused { view } => format!("focused the view already open in {view}"),
        view_pane::How::Unswapped { why, focused } => {
            let opened = match focused {
                true => "opened and focused",
                false => "opened",
            };
            format!("{opened} the view on herdr's side, not the layout's ({why}),")
        }
    }
}

fn run_pr(authority: &dyn Authority, url: Option<String>, popup: bool) -> Result<i32> {
    let ledger = authority.ledger();
    let mailboxes = authority.mailboxes();
    if popup {
        use std::io::IsTerminal;
        let width = match std::io::stdout().is_terminal() {
            true => ratatui::crossterm::terminal::size().map_or(0, |(w, _)| usize::from(w)),
            false => 0,
        };
        // A zero width is a terminal that can't say; cut nothing.
        let width = if width == 0 { usize::MAX } else { width };
        let var = |name: &str| std::env::var(name).map_err(|_| anyhow!("{name} is not set"));
        let card = (|| {
            pr_link::card(
                &var("LOOPHERD_PR_MEMBER")?,
                &var("LOOPHERD_PR_URL")?,
                &ledger.entries()?,
                mailboxes,
                &CliHerdr,
                ledger.host(),
                width,
            )
        })();
        match &card {
            Ok(card) => print!("{card}"),
            Err(e) => print!("{}", pr_link::failed_card(e, width)),
        }
        std::io::stdout().flush()?;
        // Without a terminal on stdin crossterm would take /dev/tty, the caller's.
        if std::io::stdin().is_terminal() {
            ratatui::crossterm::terminal::enable_raw_mode()?;
            let closed = pr_link::wait_to_close(&mut ratatui::crossterm::event::read);
            ratatui::crossterm::terminal::disable_raw_mode()?;
            closed?;
        }
        return Ok(i32::from(card.is_err()));
    }
    let url = match url {
        Some(url) => url,
        None => std::env::var("HERDR_PLUGIN_CLICKED_URL")
            .context("no link given and HERDR_PLUGIN_CLICKED_URL is not set")?,
    };
    let entries = ledger.entries().unwrap_or_else(|e| {
        eprintln!("loopherd pr: can't read the ledger, so no member owns {url}: {e:#}");
        Default::default()
    });
    let paths = Paths::from_env();
    let herd_repo = |herd: &str| herd::repo(paths.as_ref().ok()?, herd).ok();
    let shown = pr_link::click(
        &url,
        &entries,
        mailboxes,
        &CliHerdr,
        &github::GhCli::default(),
        &pr_link::Here {
            host: ledger.host(),
            herd_repo: &herd_repo,
        },
        &mut open_in_browser,
    )?;
    match shown {
        pr_link::Shown::Popup { member } => println!("showed {member} for {url}"),
        pr_link::Shown::Browser => println!("opened {url} in the browser"),
    }
    Ok(0)
}

/// Starts the opener without waiting: a browser it launches would hold this
/// action's output pipes, and herdr its log entry, open until it quits.
fn open_in_browser(url: &str) -> Result<()> {
    let (opener, args) = browser_opener(std::env::consts::OS, url)?;
    std::process::Command::new(opener)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .with_context(|| format!("run {opener}"))?;
    Ok(())
}

/// Refuses anything but http(s): every opener also launches local files and
/// programs. On Windows the URL goes to rundll32, not through `cmd /c start`,
/// where an `&` in it would end the command.
fn browser_opener<'a>(os: &str, url: &'a str) -> Result<(&'static str, Vec<&'a str>)> {
    let web = ["http://", "https://"].iter().any(|scheme| {
        url.get(..scheme.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(scheme))
    });
    if !web {
        bail!("won't open {url}: only http(s) links open in the browser");
    }
    // On Windows std quotes an argument only for a space, a tab or an empty
    // argument, and backslash-escapes a `"` without quoting (D248). Either way
    // rundll32 would get a different string from the one checked.
    if url
        .chars()
        .any(|c| c.is_whitespace() || c == '"' || c.is_control())
    {
        bail!("won't open {url:?}: a link holding whitespace, a quote or a control character");
    }
    Ok(match os {
        "macos" => ("open", vec![url]),
        "windows" => ("rundll32", vec!["url.dll,FileProtocolHandler", url]),
        _ => ("xdg-open", vec![url]),
    })
}

fn run_prompt(authority: &mut EmbeddedAuthority, name: &str, force: bool) -> Result<i32> {
    run_routed(
        authority,
        &broker::Op::Prompt {
            name: name.into(),
            force,
        },
    )
}

fn tell_text(text: Option<String>, text_file: Option<PathBuf>) -> Result<String> {
    match (text, text_file) {
        (Some(text), _) => Ok(text),
        (None, Some(path)) => {
            std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))
        }
        (None, None) => unreachable!("clap requires text or --text-file"),
    }
}

fn run_tell(
    authority: Result<EmbeddedAuthority>,
    name: &str,
    text: Option<String>,
    text_file: Option<PathBuf>,
) -> Result<i32> {
    let text = tell_text(text, text_file)?;
    let mut authority = authority?;
    run_routed(
        &mut authority,
        &broker::Op::Tell {
            name: name.into(),
            text,
        },
    )
}

/// Runs `op` through `client`, the lead's broker, or in this process when there is none.
fn run_op(
    authority: &mut EmbeddedAuthority,
    client: Option<&broker::Client>,
    op: &broker::Op,
) -> Result<i32> {
    let paths = Paths::of(authority).context("herd")?;
    let reserver = match op {
        broker::Op::Feed { .. } => reserver(authority)?,
        _ => None,
    };
    let elsewhere = elsewhere(authority);
    // A second handle, since the ledger is borrowed mutably throughout.
    let shepherd = authority.clone();
    let mut ctx = broker::Ctx {
        herdr: &CliHerdr,
        ledger: authority.ledger_mut(),
        shepherd: shepherd.shepherd(),
        mailboxes: shepherd.mailboxes(),
        handoffs: shepherd.handoffs(),
        paused: shepherd.paused(),
        locks: shepherd.locks(),
        gates: shepherd.gates(),
        paths: &paths,
        procs: &process::ProcFs,
        claude_dir: install_hook::claude_dir().ok(),
        caller: broker::Caller {
            requested: None,
            pane: own_pane(),
            socket: socket_from_env(),
            lineage: own_lineage(),
            workspace: std::env::var("HERDR_WORKSPACE_ID")
                .ok()
                .filter(|v| !v.is_empty()),
            process: own_process()?,
            lead: None,
            requester: None,
        },
        live: live_session,
        backgrounded: background::backgrounded,
        spawn_waiter,
        prs: &github::GhCli::default(),
        lfs: &crate::lfs_lock::GitLfs,
        elsewhere: elsewhere.as_deref().map(|e| e as &dyn broker::Elsewhere),
        reserve: reserver.as_deref().map(|r| r as &dyn feed::Reserve),
    };
    broker::run(&mut ctx, client, op, &mut Printed)
}

/// Runs `op` through this process's lead's broker, if a lead runs it.
fn run_routed(authority: &mut EmbeddedAuthority, op: &broker::Op) -> Result<i32> {
    let broker = own_broker(authority);
    run_op(authority, broker.as_ref(), op)
}

/// Prints an operation's output as it comes.
struct Printed;

impl broker::Sink for Printed {
    fn out(&mut self, text: &str) {
        println!("{text}");
    }

    fn err(&mut self, text: &str) {
        eprintln!("{text}");
    }
}

/// The broker of the lead running this loopherd, if a lead runs it.
fn own_broker(authority: &EmbeddedAuthority) -> Option<broker::Client> {
    let paths = Paths::of(authority).ok()?;
    Some(broker::Client::for_lead(
        &paths,
        own_lead(authority)?.lead(),
    ))
}

/// The lead running this loopherd, if one does. The shepherd's pane may
/// carry a dead lead's old id after a herdr restart, so only a lead ancestor
/// makes it a lead's.
fn own_lead(authority: &EmbeddedAuthority) -> Option<broker::Found> {
    let paths = Paths::of(authority).ok()?;
    let ledger = authority.ledger();
    let id = own_pane();
    let shepherd = || own_shepherd(authority, id.as_deref()).is_some();
    let lineage = own_lineage();
    let socket = socket_from_env();
    let pane = id.as_deref().map(|id| tool_hook::Pane {
        id,
        socket: socket.as_deref(),
        lineage: &lineage,
    });
    broker::find_lead(
        &paths,
        ledger,
        &process::ProcFs,
        std::process::id(),
        pane.as_ref(),
        shepherd,
    )
}

fn run_restart(
    authority: &mut EmbeddedAuthority,
    name: &str,
    force: bool,
    resume_only: bool,
) -> Result<i32> {
    run_routed(
        authority,
        &broker::Op::Restart {
            name: name.into(),
            force,
            resume_only,
        },
    )
}

const WAITER_FD: &str = "LOOPHERD_RESTART_WAITER_FD";
/// The `/clear`s counted as a restart waiter's claim was taken. Passed beside
/// the claim, not as an argument, which an older loopherd would refuse.
const WAITER_CLEARS: &str = "LOOPHERD_RESTART_WAITER_CLEARS";
const LAND_FD: &str = "LOOPHERD_LAND_WAITER_FD";

fn run_restart_self(authority: &mut EmbeddedAuthority) -> Result<i32> {
    let caller = sandbox::calling_lead(
        &Paths::of(authority)?,
        authority.ledger(),
        &process::ProcFs,
        std::process::id(),
    );
    if matches!(caller, Ok(None))
        && let Some((shepherd, place)) = own_shepherd(authority, own_pane().as_deref())
    {
        println!("{}", arm_shepherd(&shepherd, &place)?);
        return Ok(0);
    }
    run_routed(authority, &broker::Op::RestartSelf)
}

fn arm_shepherd(authority: &EmbeddedAuthority, place: &shepherd_resume::Place) -> Result<String> {
    let config = Paths::of(authority)?.config_dir().join("config.toml");
    let switches = shepherd_switches(&config)?;
    let name = authority.shepherd().name();
    let mut notify = |text: &str| notify_self_restart(authority, text, &config);
    shepherd_restart::arm(
        &shepherd_arming(authority, place, &switches),
        &mut watch::RealClock::start(),
        &mut notify,
        |waiter| spawn_waiter(broker::Waiter::Restart { name, clears: None }, waiter),
    )
}

/// Arms the shepherd's self-restart on its first stop after its handoff.
fn arm_shepherd_at_stop(
    authority: &EmbeddedAuthority,
    place: &shepherd_resume::Place,
) -> Result<()> {
    let config = Paths::of(authority)?.config_dir().join("config.toml");
    let switches = shepherd_switches(&config)?;
    let name = authority.shepherd().name();
    let mut notify = |text: &str| notify_self_restart(authority, text, &config);
    shepherd_restart::arm_at_stop(
        &shepherd_arming(authority, place, &switches),
        &mut watch::RealClock::start(),
        &mut notify,
        |waiter| spawn_waiter(broker::Waiter::Restart { name, clears: None }, waiter),
    )
}

fn shepherd_arming<'a>(
    authority: &'a EmbeddedAuthority,
    place: &'a shepherd_resume::Place,
    switches: &'a shepherd_restart::Switches,
) -> shepherd_restart::Arming<'a> {
    shepherd_restart::Arming {
        state: authority.local_paths().state,
        shepherd: authority.shepherd(),
        place,
        switches,
        herdr: &CliHerdr,
        mailboxes: authority.mailboxes(),
    }
}

fn shepherd_switches(config: &Path) -> Result<shepherd_restart::Switches> {
    Ok(shepherd_restart::Switches {
        enabled: config::self_restart(config)?,
        prompt_hook: install_hook::prompt_hook_installed(&install_hook::default_settings()?)?,
        quiet: Duration::from_secs(config::self_restart_quiet(config)? * 60),
    })
}

fn hand_clears(command: &mut std::process::Command, clears: Option<u64>) {
    match clears {
        Some(clears) => command.env(WAITER_CLEARS, clears.to_string()),
        None => command.env_remove(WAITER_CLEARS),
    };
}

/// Starts `restart-wait <name>` detached, handing it `waiter`, and lets go of
/// `waiter` once the waiter holds it, since a broker lives on: the claim
/// lasts as long as the waiter runs, and no longer.
#[cfg(windows)]
fn spawn_waiter(waiter: broker::Waiter, claim: lock::Lock) -> Result<()> {
    let (name, clears) = match waiter {
        broker::Waiter::Restart { name, clears } => (name, clears),
        broker::Waiter::Land { lead, pr, sha } => {
            let waiter = format!("{lead}'s land of PR {pr} at {sha}");
            return Err(platform::unsupported(&waiter).into());
        }
    };
    let waiter = claim;
    use std::os::windows::io::{AsHandle, AsRawHandle};
    let exe = broker::runnable_exe()?;
    let mut command = std::process::Command::new(&exe);
    command
        .args(["restart-wait", name])
        .env(WAITER_FD, (waiter.as_raw_handle() as usize).to_string())
        .env_remove("HERDR_PANE_ID");
    hand_clears(&mut command, clears);
    let child = process::spawn_detached_inheriting(&command, waiter.as_handle())
        .with_context(|| format!("start {} restart-wait", exe.display()))?;
    waiter
        .release_once_adopted(Duration::from_secs(10), &child)
        .with_context(|| format!("hand {name}'s self-restart claim to its waiter"))
}

/// Starts `waiter` in a session of its own, handing it `claim`. Closes this
/// process's copy, since a broker lives on: the claim lasts as long as the
/// waiter runs, and no longer.
#[cfg(unix)]
fn spawn_waiter(waiter: broker::Waiter, claim: lock::Lock) -> Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    let file = claim.into_file();
    let fd = file.as_raw_fd();
    let exe = broker::runnable_exe()?;
    let mut command = std::process::Command::new(&exe);
    let (args, fd_env) = match waiter {
        broker::Waiter::Restart { name, clears } => {
            hand_clears(&mut command, clears);
            (vec!["restart-wait".to_string(), name.into()], WAITER_FD)
        }
        broker::Waiter::Land { lead, pr, sha } => (
            vec!["land-wait".into(), lead.into(), pr.to_string(), sha.into()],
            LAND_FD,
        ),
    };
    let name = &args[0];
    command
        .args(&args)
        .env(fd_env, fd.to_string())
        .env_remove("HERDR_PANE_ID")
        .env_remove(broker::BROKER_ENV)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // SAFETY: fork, _exit, fcntl and setsid are async-signal-safe. The waiter is
    // the grandchild, so init reaps it: a broker's re-exec would end a reaping thread.
    // A session of its own outlives the calling Claude's shells and their hangups.
    unsafe {
        command.pre_exec(move || {
            match libc::fork() {
                -1 => return Err(std::io::Error::last_os_error()),
                0 => {}
                _ => libc::_exit(0),
            }
            // Only here, not in the broker, where another thread's child would inherit the claim.
            if libc::fcntl(fd, libc::F_SETFD, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            match libc::setsid() {
                -1 => Err(std::io::Error::last_os_error()),
                _ => Ok(()),
            }
        });
    }
    let mut child = command
        .spawn()
        .with_context(|| format!("start {} {name}", exe.display()))?;
    drop(file);
    child
        .wait()
        .with_context(|| format!("reap the {name} waiter's parent"))?;
    Ok(())
}

fn run_broker(authority: Result<EmbeddedAuthority>, lead: &str, check: bool) -> Result<i32> {
    // Before anything slow: an install landing during startup renames over this image's path.
    let origin = broker::origin();
    let inherited = broker::inherited_lock();
    let start_errors = broker::says_start_errors();
    let paths = paths_of(&authority).context("herd")?;
    let mut env =
        broker::lead_env(&paths, lead).with_context(|| format!("{lead}'s broker can't start"))?;
    if check {
        sandbox::Lead::kept(&paths, lead)?
            .with_context(|| format!("{lead} has no launch record, so its broker has no herd"))?;
        reserver(&authority?)?;
        return Ok(0);
    }
    #[cfg(windows)]
    stop_signal::ignore_on_a_console_of_its_own()?;
    broker::leave_callers_dir(&paths, lead)?;
    let path = env
        .iter()
        .find(|(name, _)| name == "PATH")
        .map(|(_, value)| value.clone());
    env.push((broker::BROKER_ENV.into(), lead.into()));
    // A move hands on this, not its herd's credentials, which the new image sets afresh.
    let outer_env: Vec<_> = env
        .iter()
        .map(|(name, _)| (name.clone(), std::env::var_os(name)))
        .collect();
    for (name, value) in env {
        // SAFETY: the broker has started no threads yet, and main's only waits for this one.
        unsafe { std::env::set_var(name, value) };
    }
    let authority = authority?;
    let (elsewhere, reserver) = (elsewhere(&authority), reserver(&authority)?);
    let follow = broker::Follow {
        installed: &|| installed_as(&origin.as_ref()?.path),
        reexec: &|exe, lead, lock| broker::reexec(exe, lead, lock, &outer_env),
        every: Duration::from_secs(1),
        moved_onto: origin.as_ref().and_then(|o| o.moved_onto),
    };
    // Windows has no re-exec, so a broker there stays on its build until broker-restart.
    let host = broker::Host {
        herdr: &CliHerdr,
        procs: &process::ProcFs,
        claude_dir: install_hook::claude_dir().ok(),
        process: own_process()?,
        live: live_session,
        backgrounded: background::backgrounded,
        spawn_waiter,
        prs: &github::GhCli::default(),
        lfs: &crate::lfs_lock::GitLfs,
        shepherd: authority.shepherd(),
        handoffs: authority.handoffs(),
        paused: authority.paused(),
        locks: authority.locks(),
        gates: authority.gates(),
        follow: cfg!(unix).then_some(follow),
        leash: broker::leash(),
        start_errors,
        path,
        elsewhere: elsewhere.as_deref(),
        reserve: reserver.as_deref(),
        gh: gh_renewal::renewing(broker::leash()),
    };
    let served = broker::serve(
        &host,
        &authority,
        &paths,
        lead,
        Duration::from_millis(100),
        inherited,
    )?;
    if served == broker::Served::AlreadyRunning {
        eprintln!("loopherd broker: a broker already serves {lead}");
    }
    Ok(0)
}

/// The loopherd on PATH, canonicalized, when it is installed at `exe`: a
/// broker started from a dev build or a test's binary stays on it.
fn installed_as(exe: &Path) -> Option<PathBuf> {
    let exe = exe.canonicalize().ok()?;
    // Unlike a shell, not skipping the broker's own install for its x bit, so it notes that.
    let installed = std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join("loopherd"))
        .filter_map(|path| path.canonicalize().ok())
        .find(|path| {
            *path == exe
                || path
                    .metadata()
                    .is_ok_and(|m| m.is_file() && platform::executable(&m))
        })?;
    (installed == exe).then_some(installed)
}

fn run_broker_restart(authority: &EmbeddedAuthority, lead: &str) -> Result<i32> {
    // Before anything else: a reinstall after this still leaves a path to start the new broker from.
    let exe = broker::runnable_exe().with_context(|| {
        format!(
            "{lead}'s broker is left as it was; run loopherd broker-restart {lead} to try again"
        )
    })?;
    let paths = Paths::of(authority)?;
    let caller = sandbox::calling_lead(
        &paths,
        authority.ledger(),
        &process::ProcFs,
        std::process::id(),
    );
    let ledger = authority.ledger();
    // A broker, or a command its request runs, would wait on itself.
    let in_a_broker = std::env::var_os(broker::BROKER_ENV).is_some();
    let why = "broker-restart is the shepherd's or the human's";
    if in_a_broker || !matches!(caller, Ok(None)) {
        bail!("refused: {why}, and a lead runs this loopherd");
    }
    broker::refuse_from_lead(
        own_lead(authority).as_ref(),
        ledger,
        &process::ProcFs,
        why,
        false,
    )?;
    broker::restart_broker(&paths, lead, &exe, broker::FEED_WITHIN, &mut Printed)?;
    Ok(0)
}

fn run_land_wait(
    authority: Result<EmbeddedAuthority>,
    lead: &str,
    pr: u64,
    sha: &str,
) -> Result<i32> {
    let fd = std::env::var(LAND_FD)
        .ok()
        .and_then(|v| v.parse::<i32>().ok())
        .context("land-wait runs only from a lead's broker, which holds its claim")?;
    let authority = authority?;
    let started = (|| -> Result<_> {
        let claim = land::adopt_claim(authority.local_paths().state, lead, pr, fd)?;
        let paths = Paths::of(&authority)?;
        let herd = sandbox::Lead::kept(&paths, lead)?
            .with_context(|| format!("{lead} has no launch record, so its land has no herd"))?
            .herd;
        let github = land::GhCli::for_herd(&paths, &herd)?;
        let created = (authority.ledger().entries()?.remove(lead))
            .with_context(|| format!("{lead} has no record in the ledger"))?
            .created;
        Ok((claim, paths, herd, github, created))
    })();
    // Its output goes nowhere, and the lead was told it would hear of trouble.
    let (_claim, paths, herd, github, created) = started.inspect_err(|e| {
        let text = format!("PR {pr} at {sha}: land couldn't start: {e:#}; not merged");
        let entry = report::Entry::new(SystemTime::now(), report::Body::Land { text });
        let _ = authority.mailboxes().append(&land::mailbox(lead), &entry);
    })?;
    let mut lead_side = land::BrokerHerd {
        paths: &paths,
        ledger: authority.ledger(),
        mailboxes: authority.mailboxes(),
        lead,
        created: &created,
        herd: &herd,
    };
    land::land(
        pr,
        sha,
        &github,
        &mut lead_side,
        &mut watch::RealClock::start(),
    );
    Ok(0)
}

fn run_restart_wait(authority: Result<EmbeddedAuthority>, name: &str) -> Result<i32> {
    let fd = std::env::var(WAITER_FD)
        .ok()
        .and_then(|v| v.parse::<i32>().ok())
        .context("restart-wait runs only from `loopherd restart --self`, which holds its claim")?;
    // Unset when a broker on an older loopherd started this.
    let clears = std::env::var(WAITER_CLEARS)
        .ok()
        .and_then(|v| v.parse::<u64>().ok());
    #[cfg(windows)]
    stop_signal::ignore_on_a_console_of_its_own()?;
    let mut authority = authority?;
    // Restart claims are liveness locks, kept on this host.
    let state = authority.local_paths().state.to_path_buf();
    let mailboxes = authority.mailboxes().shared();
    // A second handle, since the ledger is borrowed mutably below.
    let handoffs = authority.clone();
    if let Some(shepherd) = shepherd_waiting(&authority, name) {
        return run_shepherd_wait(&shepherd, fd);
    }
    let _claim = restart::adopt_claim(&state, name, fd)?;
    let paths = Paths::of(&authority).inspect_err(|e| {
        let text = format!("self-restart failed: {e:#}");
        let note = report::Entry::new(SystemTime::now(), report::Body::Note { text });
        let _ = mailboxes.append(name, &note);
    })?;
    let req = restart::RestartRequest {
        name,
        force: false,
        resume_only: false,
        own_pane: None,
        own_lineage: &[],
        pane_shell: &pane_shell,
        state: &state,
        mailboxes: &*mailboxes,
        handoffs: handoffs.handoffs(),
        paths: &paths,
        procs: &process::ProcFs,
        guard: &sandbox::Guard::new(paths.clone(), None),
        settle_timeout: Duration::from_secs(30),
        poll: Duration::from_millis(250),
        live: &live_session,
        backgrounded: &background::backgrounded,
    };
    restart::wait_then_restart(
        &CliHerdr,
        authority.ledger_mut(),
        &req,
        clears,
        restart::SELF_RESTART_TIMEOUT,
        Duration::from_secs(2),
    )?;
    Ok(0)
}

fn run_shepherd_wait(authority: &EmbeddedAuthority, fd: i32) -> Result<i32> {
    let state = authority.local_paths().state;
    let config_file = Paths::of(authority).map(|p| p.config_dir().join("config.toml"));
    let name = authority.shepherd().name();
    let recorded = authority.shepherd().place();
    let mut notify = |text: &str| match &config_file {
        Ok(config_file) => notify_self_restart(authority, text, config_file),
        Err(e) => eprintln!("loopherd restart-wait: warning: sent no notification: {e:#}"),
    };
    // Before any notify: adopting sets close-on-exec, so no notify-run inherits the claim.
    let adopted = restart::adopt_claim(state, name, fd);
    let Some((place, _)) = recorded.clone() else {
        let why = "the shepherd's handoff record is gone";
        notify(&format!("self-restart gave up: {why}"));
        bail!(why);
    };
    let alive = |p: &ledger::Process| process::live(&process::ProcFs, Some(*p)).is_some();
    let enabled = || match &config_file {
        Ok(config_file) => config::self_restart(config_file),
        Err(e) => Err(anyhow!("{e:#}")),
    };
    // A config that can't be read fails `enabled` at the first check, before the window counts.
    let quiet = config_file
        .as_ref()
        .ok()
        .and_then(|c| config::self_restart_quiet(c).ok())
        .unwrap_or(config::SELF_RESTART_QUIET_DEFAULT);
    let waiter = shepherd_restart::Waiter {
        herdr: &CliHerdr,
        state,
        handoffs: authority.handoffs(),
        // A restart with no resume pastes the handoff's path to the shepherd.
        local: authority.local_paths().state,
        shepherd: authority.shepherd(),
        mailboxes: authority.mailboxes(),
        place: &place,
        alive: &alive,
        enabled: &enabled,
        quiet: Duration::from_secs(quiet * 60),
    };
    let _claim = match adopted {
        Ok(claim) => claim,
        Err(e) => {
            if let Err(unsaid) = shepherd_restart::refused(&waiter, &format!("{e:#}"), &mut notify)
            {
                eprintln!("loopherd restart-wait: warning: {unsaid:#}");
            }
            return Err(e);
        }
    };
    shepherd_restart::wait(&waiter, &mut watch::RealClock::start(), &mut notify)?;
    Ok(0)
}

/// Sends `text` as a `self_restart` notification of the shepherd whose
/// record `shepherd` holds.
fn notify_self_restart(shepherd: &EmbeddedAuthority, text: &str, config: &Path) {
    let notice = self_restart_notice(shepherd, text);
    notify_waiting(&[notice], config, shepherd.mailboxes());
}

fn self_restart_notice(shepherd: &EmbeddedAuthority, text: &str) -> notify::Waiting {
    notify::Waiting {
        herd: None,
        member: shepherd.shepherd().name().into(),
        kind: notify::Kind::SelfRestart,
        text: text.into(),
        at: Some(humantime::format_rfc3339_nanos(SystemTime::now()).to_string()),
    }
}

fn run_report(
    authority: &mut EmbeddedAuthority,
    kind: Kind,
    as_name: Option<String>,
    text: &str,
) -> Result<i32> {
    if let Some(broker) = own_broker(authority) {
        if let Some(other) = as_name.filter(|other| other != broker.lead()) {
            let lead = broker.lead();
            bail!("{lead} reports only as itself; {other}'s reports are {other}'s own");
        }
        let op = broker::Op::Report {
            kind,
            text: text.into(),
        };
        match run_op(authority, Some(&broker), &op) {
            // A lead still on settings from before its broker wrote reports may write its own.
            Err(e) if e.downcast_ref::<broker::TooOld>().is_some() => {
                let unlabelled = match kind {
                    Kind::Question => ", and its pane gets no label",
                    _ => "",
                };
                eprintln!(
                    "loopherd report: warning: {e:#}; writing the report directly{unlabelled}"
                );
                let entry = report::Entry::new(SystemTime::now(), report::Body::report(kind, text));
                authority.mailboxes().append(broker.lead(), &entry)?;
                return Ok(0);
            }
            done => return done,
        }
    }
    let ledger = authority.ledger();
    let own_pane = own_pane();
    let own_socket = socket_from_env();
    let who = Reporter {
        own_pane: own_pane.as_deref(),
        own_lineage: &own_lineage(),
        own_socket: own_socket.as_deref(),
        as_name: as_name.as_deref(),
    };
    let name = report(
        ledger,
        authority.mailboxes(),
        &who,
        kind,
        text,
        SystemTime::now(),
    )?;
    if let Err(e) = awaiting::filed(ledger, authority.mailboxes(), &name, kind) {
        eprintln!("loopherd report: warning: {}: {e:#}", broker::UNMARKED);
    }
    let config = Paths::of(authority).map(|p| p.config_dir().join("config.toml"));
    let labels = config.is_ok_and(|config| notify::labels_panes(&config));
    if kind != Kind::Question || !labels {
        return Ok(0);
    }
    if let Some(pane) = &own_pane
        && let Err(e) =
            pane_label::lead_asked(&CliHerdr, ledger, authority.mailboxes(), pane, &name, text)
    {
        eprintln!("loopherd report: warning: label pane {pane}: {e:#}");
    }
    Ok(0)
}

fn run_handoff(authority: Result<EmbeddedAuthority>) -> Result<i32> {
    let mut text = String::new();
    std::io::stdin()
        .read_to_string(&mut text)
        .context("read the handoff from stdin")?;
    let authority = authority?;
    let state = authority.local_paths().state;
    let own_pane = own_pane();
    let ledger = authority.ledger();
    let socket = socket_from_env();
    let member = || -> Result<Option<String>> {
        let entries = ledger.entries()?;
        Ok(own_pane.as_deref().and_then(|pane| {
            let lineage = own_lineage();
            let host = ledger.host();
            let found =
                report::member_of_own_pane(&entries, pane, &lineage, socket.as_deref(), host);
            found.map(|e| e.name.clone())
        }))
    };
    let of = handoff_of(
        own_broker(&authority).map(|b| b.lead().to_string()),
        own_shepherd(&authority, own_pane.as_deref()).map(|(s, _)| s.shepherd().name().to_string()),
        member,
        || pane_shepherd(&authority).map(|s| s.shepherd().name().to_string()),
    )?;
    let Some(of) = of else {
        let pane = own_pane.context("no HERDR_PANE_ID; run it in your herdr pane")?;
        match socket {
            Some(socket) => bail!("pane {pane} of {} is not a member", socket.display()),
            None => bail!("pane {pane} is not a member"),
        }
    };
    let written = match of {
        HandoffOf::Member(name) => handoff::write(state, &name, &text)?,
        HandoffOf::Shepherd(name) => handoff::write_shepherds(state, &name, &text)?,
    };
    println!("wrote {}", written.display());
    Ok(0)
}

#[derive(Debug, PartialEq)]
enum HandoffOf {
    Member(String),
    Shepherd(String),
}

/// Whose handoff `loopherd handoff` writes: the calling lead's; else the
/// shepherd whose record places this pane, since a shepherd's pane may
/// carry a dead member's old id after a herdr restart; else the pane's
/// member's; else the shepherd herdr names the pane. `None` for a stray pane.
/// `member` reads the ledger, so an unreadable one fails any caller not already
/// placed, an unsandboxed lead included: only its ledger entry names it.
fn handoff_of(
    lead: Option<String>,
    recorded: Option<String>,
    member: impl FnOnce() -> Result<Option<String>>,
    named: impl FnOnce() -> Option<String>,
) -> Result<Option<HandoffOf>> {
    if let Some(lead) = lead {
        return Ok(Some(HandoffOf::Member(lead)));
    }
    if let Some(shepherd) = recorded {
        return Ok(Some(HandoffOf::Shepherd(shepherd)));
    }
    if let Some(member) = member()? {
        return Ok(Some(HandoffOf::Member(member)));
    }
    Ok(named().map(HandoffOf::Shepherd))
}

fn run_lock(authority: &EmbeddedAuthority, path: &str) -> Result<i32> {
    let ledger = authority.ledger();
    let name = match own_broker(authority) {
        Some(broker) => broker.lead().to_string(),
        None => {
            let own_pane = own_pane();
            let own_socket = socket_from_env();
            let who = Reporter {
                own_pane: own_pane.as_deref(),
                own_lineage: &own_lineage(),
                own_socket: own_socket.as_deref(),
                as_name: None,
            };
            report::reporter(ledger, &who)?
        }
    };
    let entries = ledger.entries()?;
    let member = entries
        .get(&name)
        .with_context(|| format!("{name} is not in the ledger"))?;
    let herd = member
        .herd
        .as_deref()
        .with_context(|| format!("{name} is in no herd, and only a herd's members take locks"))?;
    let taker = lfs_lock::Taker {
        herd,
        member: &name,
    };
    let server = lfs_lock::LockServers::at(&lfs_lock::GitLfs, &member.repo);
    let state = authority.local_paths().state;
    let waits = lock_wait::LockWaits::in_dir(state, herd);
    let locked = lock_wait::lock(
        &*server,
        state,
        &waits,
        &member.repo,
        path,
        taker,
        SystemTime::now(),
    )?;
    println!("locked for {herd}/{name}: {}", locked.join(", "));
    Ok(0)
}

fn since_now(value: &str) -> Result<SystemTime> {
    report::parse_since(value, SystemTime::now())
}

fn at_least_one(value: &str) -> Result<NonZeroUsize> {
    value
        .parse::<usize>()
        .ok()
        .and_then(NonZeroUsize::new)
        .ok_or_else(|| anyhow!("{value:?} is not a count; it must be at least 1"))
}

fn run_reports(
    authority: &dyn Authority,
    names: Vec<String>,
    herd: Option<String>,
    all: bool,
    since: Option<SystemTime>,
    tail: Option<NonZeroUsize>,
) -> Result<i32> {
    let ledger = authority.ledger();
    require_known(authority.herds(), ledger, herd.as_deref())?;
    let filter = Filter {
        names: &names,
        herd: herd.as_deref(),
        all,
        since,
        tail,
    };
    let mut read = authority.mailboxes().reports(ledger, &filter)?;
    read.name_members(&ledger.entries()?, &Default::default());
    print_reports(read);
    Ok(0)
}

/// [`run_reports`] on this machine's own stores.
fn run_own_reports(
    own: &dyn Authority,
    names: Vec<String>,
    herd: Option<String>,
    all: bool,
    since: Option<SystemTime>,
    tail: Option<NonZeroUsize>,
) -> Result<i32> {
    match own_mailboxes(names)? {
        Some(names) => run_reports(own, names, herd, all, since, tail),
        None => {
            require_known(own.herds(), own.ledger(), herd.as_deref())?;
            print_reports(report::Read::default());
            Ok(0)
        }
    }
}

/// Whose mailboxes here `reports` of this machine's own members reads, `names`
/// or when empty everyone's: on a joined machine without those of herds that
/// aren't its own, which it follows or did. `None` when that leaves nobody.
fn own_mailboxes(names: Vec<String>) -> Result<Option<Vec<String>>> {
    if !names.is_empty() || joined_url().is_none() {
        return Ok(Some(names));
    }
    let everyone = EmbeddedAuthority::from_env()?.ledger().entries()?;
    let names = joined::Place::from_env()?.own_mailboxes(&everyone)?;
    Ok((!names.is_empty()).then_some(names))
}

/// `reports` of `own`'s members and the followed herds', as one listing.
fn reports_of_both(own: &EmbeddedAuthority, mine: &Filter, theirs: &Filter) -> Result<i32> {
    // Synced before either is read, since reading marks read what is still to print.
    let followed = joined_read();
    let members = own.ledger().entries()?;
    let mut read = match own_mailboxes(mine.names.to_vec())? {
        Some(names) => {
            let mine = Filter {
                names: &names,
                ..*mine
            };
            own.mailboxes().reports(own.ledger(), &mine)?
        }
        None => report::Read::default(),
    };
    let more = followed.and_then(|followed| {
        let their_members = followed.ledger().entries()?;
        let mut more = followed.mailboxes().reports(followed.ledger(), theirs)?;
        more.name_members(&their_members, &members);
        Ok((more, their_members))
    });
    let code = match more {
        Ok((more, their_members)) => {
            read.name_members(&members, &their_members);
            read.merge(more, mine);
            0
        }
        Err(e) => {
            eprintln!("loopherd reports: {e:#}");
            read.name_members(&members, &Default::default());
            1
        }
    };
    print_reports(read);
    Ok(code)
}

fn print_reports(read: report::Read) {
    for line in read.lines {
        println!("{line}");
    }
    for warning in read.warnings {
        eprintln!("loopherd reports: warning: {warning}");
    }
}

/// Refuses a `--herd` naming no herd, so a typo isn't read as a quiet herd.
fn require_known(
    herds: &dyn crate::authority::Herds,
    ledger: &dyn Ledger,
    herd: Option<&str>,
) -> Result<()> {
    match herd {
        Some(herd) if !herd::known(herds, ledger, herd)? => {
            bail!("no herd {herd}")
        }
        _ => Ok(()),
    }
}

fn run_watch(
    authority: &EmbeddedAuthority,
    herds: &[String],
    timeout: Option<u64>,
    settings: Option<PathBuf>,
) -> Result<i32> {
    let herd_paths = Paths::of(authority).context("herd")?;
    let caller = sandbox::calling_lead(
        &herd_paths,
        authority.ledger(),
        &process::ProcFs,
        std::process::id(),
    )?;
    let settings = match (settings, &caller) {
        // Outside the sandbox, reading it would reach files the lead's sandbox denies.
        (Some(_), Some(lead)) => bail!(
            "refused: {lead}'s Claude runs this watch, which checks Claude's own settings; \
             drop --settings"
        ),
        (Some(settings), None) => settings,
        (None, _) => install_hook::default_settings()?,
    };
    if !install_hook::installed(&settings)? {
        bail!(
            "loopherd's hooks are not all in {}, so stops could go unseen; run scripts/install",
            settings.display()
        );
    }
    for herd in herds {
        if !herd::is_name(herd) {
            bail!("{herd:?} is not a herd name");
        }
    }
    // A lead's watch reads its own herd alone.
    let place = joined_url()
        .filter(|_| own_lead(authority).is_none())
        .and_then(|_| joined::Place::from_env().ok());
    let entries = authority.ledger().entries()?;
    let (herds, followed): (Vec<String>, Vec<String>) = (herds.iter().cloned())
        .partition(|herd| (place.as_ref()).is_none_or(|place| owns(place, &entries, herd)));
    let named = !herds.is_empty() || !followed.is_empty();
    let place = place.filter(|place| match named {
        true => !followed.is_empty(),
        false => place.follows_any(),
    });
    let herds = &herds;
    for herd in herds {
        if !authority.herds().defines(herd).unwrap_or(false) {
            eprintln!("loopherd watch: warning: no herd file for {herd}");
        }
    }
    let ledger = authority.ledger();
    let own_pane = own_pane();
    let own_socket = socket_from_env();
    // Its checks and merge lookups run outside the sandbox, so as the lead, not the human.
    let as_lead = |lead: &str| -> Result<()> {
        let env = broker::lead_env(&herd_paths, lead)
            .with_context(|| format!("{lead}'s watch can't start"))?;
        for (name, value) in env {
            // SAFETY: the watch has started no threads yet, and main's only waits for this one.
            unsafe { std::env::set_var(name, value) };
        }
        Ok(())
    };
    let req = watch::Request {
        herds,
        timeout: timeout.map(Duration::from_secs),
        poll: Duration::from_secs(2),
        own_pane: own_pane.as_deref(),
        own_lineage: &own_lineage(),
        own_socket: own_socket.as_deref(),
        caller: caller.as_deref(),
        as_lead: Some(&as_lead),
        herd_files: Some(&herd_paths),
        paused: authority.paused(),
        locks: authority.locks(),
        lfs: &lfs_lock::GitLfs,
        check_timeout: remote_timeout,
        shepherd_lines: None,
        procs: &process::ProcFs,
        notify_own: None,
        merges: None,
        pane_label: false,
        kept_by: None,
        shepherd: None,
        inbox: None,
        beside: None,
    };
    // Which sessions were asked to hand off is noted on this host.
    let state = authority.local_paths().state.to_path_buf();
    let own_lines = || shepherd_lines(&herd_paths, &state);
    let config = herd_paths.config_dir().join("config.toml");
    let mailboxes = authority.mailboxes();
    let notify_own = |events: &[notify::Waiting]| notify_waiting(events, &config, mailboxes);
    let gh = github::GhCli::default();
    let roster = keeper::Roster::read(herd_paths.config_dir())
        .inspect_err(|e| {
            eprintln!("loopherd watch: warning: keepers can't be read, so this watch keeps every herd: {e:#}")
        })
        .ok();
    let own_herds = own_herds(herd_paths.config_dir(), &state);
    // Herds left to a keeper who may not count, warned of once each.
    let unsure = std::cell::RefCell::new(std::collections::HashSet::new());
    let kept_by = |herd: &str| -> Option<String> {
        let setting = herd::keeper(&herd_paths, herd).ok()?;
        let keeper = roster.as_ref()?.keeper(setting.as_deref());
        let elsewhere = keeper.elsewhere()?;
        let private = own_herds.keeps_private(herd);
        if private.is_none() && unsure.borrow_mut().insert(herd.to_string()) {
            eprintln!(
                "loopherd watch: warning: the authority hasn't said whether {herd} is shared, so \
                 it is left to its keeper {elsewhere} until it does"
            );
        }
        (private != Some(true)).then(|| elsewhere.to_string())
    };
    let shepherd = || {
        let cwd = std::env::current_dir().context("the current directory")?;
        shepherd_claim::watching(&shepherd_claim::Ground {
            paths: &herd_paths,
            herdr: &CliHerdr,
            procs: &process::ProcFs,
            shepherd: authority.shepherd(),
            pane: own_pane.as_deref(),
            cwd: &cwd,
            sleep: &std::thread::sleep,
        })
    };
    let inbox = own_inbox(&herd_paths, &state);
    let start_beside = |shepherd: &str| -> Result<Box<dyn watch::Beside>> {
        let place = place.as_ref().context("this machine follows no herd")?;
        let watch = FollowedWatch::start(place, followed.clone(), shepherd)?;
        Ok(Box::new(watch))
    };
    let req = watch::Request {
        beside: (place.is_some()).then_some(&start_beside as &watch::StartBeside),
        inbox: Some(&inbox),
        shepherd: Some(&shepherd),
        kept_by: Some(&kept_by),
        shepherd_lines: Some(&own_lines),
        notify_own: Some(&notify_own),
        merges: merge_lookups(&config, &gh),
        pane_label: notify::labels_panes(&config),
        ..req
    };
    let woke = watch::watch(
        &CliHerdr,
        ledger,
        authority.mailboxes(),
        &authority.watch_locks(),
        &req,
        &mut watch::RealClock::start(),
        &mut |warning| eprintln!("loopherd watch: {warning}"),
    )?;
    let Some(wake) = woke else {
        return Ok(2);
    };
    let mut out = std::io::stdout().lock();
    wake.lines
        .iter()
        .try_for_each(|line| writeln!(out, "{line}"))
        .and_then(|()| out.flush())
        .context("print the wake; left it unread")?;
    notify_waiting(&wake.waiting, &config, mailboxes);
    wake.mark_read(authority.shepherd(), &mut |warning| {
        eprintln!("loopherd watch: warning: {warning}")
    })?;
    Ok(0)
}

/// Where this machine's watch claims its owner's messages.
fn own_inbox(paths: &Paths, state: &Path) -> shepherd_inbox::Inbox {
    let (config, state) = (paths.config_dir().to_path_buf(), state.to_path_buf());
    let own = own_herds(&config, &state);
    shepherd_inbox::Inbox::routed(move || own_route(&config, &state, &own))
}

/// What tells which herds the machine configured in `config` publishes.
fn own_herds(config: &Path, state: &Path) -> Arc<addressed::OwnHerds> {
    let label = serve::host_label(Some(config)).unwrap_or_default();
    Arc::new(addressed::OwnHerds::new(config.into(), state.into(), label))
}

/// The `serve` this machine runs, or once it publishes any herd to a remote
/// authority that one, which is asked for no private herd, not even by name.
/// `None` while `config.toml` can't be read, which others warn of.
fn own_route(
    config: &Path,
    state: &Path,
    own: &Arc<addressed::OwnHerds>,
) -> Result<Option<shepherd_inbox::Route>> {
    let Ok(publishes_to) = config::publishing_authority(&config.join("config.toml")) else {
        return Ok(None);
    };
    type Connect = std::sync::Arc<shepherd_inbox::Connect>;
    type Shares = std::sync::Arc<shepherd_inbox::Shares>;
    let (connect, dir, left, asks, shares): (Connect, _, _, _, Shares) = match publishes_to {
        None => {
            let (config, serves) = (config.to_path_buf(), config.to_path_buf());
            let kept = config.clone();
            let private = move |herd: &str| {
                let private = share::kept_private_from_serve(&kept, herd);
                private.ok().flatten() == Some(true)
            };
            let hidden = private.clone();
            let asks: std::sync::Arc<shepherd_inbox::Asks> =
                std::sync::Arc::new(move |herd: &str| !private(herd));
            (
                std::sync::Arc::new(move || serve::local(&config).map(connection)),
                state.join("authority").join("message-claims").join("own"),
                None,
                asks,
                // `serve` leaves its pairing behind as it stops, and may be back.
                std::sync::Arc::new(move |herd: &str| {
                    match serve::has_served(&serves) && !hidden(herd) {
                        true => shepherd_inbox::Listening::STARTING,
                        false => shepherd_inbox::Listening::NO,
                    }
                }),
            )
        }
        Some(_) => {
            let place = joined::Place::of(state, config, Some(&serve::joined(config)?.key));
            // One on the old `[authority] url` follows no herd, whatever it leaves unsaid.
            let follows = config::joined_authority(&config.join("config.toml"))?.is_some()
                && place.follows_any();
            let shared = place.message_claims.join("shared");
            let (config, own, told) = (config.to_path_buf(), own.clone(), own.clone());
            // The followed herds' watch holds the claims there as long as one goes unanswered.
            let (dir, left) = match follows {
                true => (shared, None),
                false => (place.message_claims, Some(shared)),
            };
            (
                std::sync::Arc::new(move || serve::joined(&config).map(connection)),
                dir,
                left,
                // Asked in the watch's own thread, which reports members too.
                std::sync::Arc::new(move |herd: &str| own.shares_so_far(herd)),
                std::sync::Arc::new(move |herd: &str| told.told_shared(herd)),
            )
        }
    };
    Ok(Some(shepherd_inbox::Route {
        connect,
        dir,
        asks,
        shares,
        followed: false,
        left,
    }))
}

/// Whether the machine configured in `config` publishes herds to a remote authority.
fn publishes_elsewhere(config: &Path) -> Result<bool> {
    Ok(config::publishing_authority(&config.join("config.toml"))?.is_some())
}

/// This machine's pairing with the authority its herds are on, whose page
/// messages its shepherd: the `serve` it runs, or the remote one it publishes to.
fn own_pairing(config: &Path) -> Result<serve::Joined> {
    match publishes_elsewhere(config)? {
        true => serve::joined(config),
        false => serve::local(config),
    }
}

fn connection(pairing: serve::Joined) -> shepherd_inbox::Connection {
    let remote = pairing.log.clone();
    let asked = pairing.clone();
    shepherd_inbox::Connection {
        people: std::sync::Arc::new(move || keeper::Roster::asked(&asked)),
        log: std::sync::Arc::new(pairing.log),
        follows: std::sync::Arc::new(move |herd: &str, cursor: u64| {
            Box::new(remote.follow(herd, cursor)) as Box<dyn herd_log::Follow>
        }),
        device: pairing.device,
    }
}

/// The shepherd a joined machine's watch claims phone messages for, the one
/// `told` unless that is none, and those of `herds`, every one when empty,
/// whose files name it; `None` in a member's pane.
fn joined_shepherd(
    session: &Session,
    hosting: &EmbeddedAuthority,
    herds: &[String],
    told: Option<&str>,
) -> Result<Option<(String, Vec<String>)>> {
    let Some(name) = shepherd_here(session, hosting, told)? else {
        return Ok(None);
    };
    let paths = Paths::of(hosting).context("herd")?;
    let names = paths.definitions.names()?;
    let (over, _) = herd::shepherds(&paths)?;
    let mut own: Vec<String> = (over.into_iter())
        .filter(|h| h.shepherd == name && names.contains(&h.herd))
        .map(|h| h.herd)
        .collect();
    own.retain(|herd| herds.is_empty() || herds.contains(herd));
    Ok(Some((name, own)))
}

/// Where this process runs, which tells whose session it is.
struct Session<'a> {
    herdr: &'a dyn Herdr,
    procs: &'a dyn Procs,
    pane: Option<String>,
    lineage: Vec<Process>,
    socket: Option<PathBuf>,
    /// `None` when it can't be read, as once it is deleted.
    cwd: Option<PathBuf>,
}

impl Session<'_> {
    fn from_env() -> Session<'static> {
        Session {
            herdr: &CliHerdr,
            procs: &process::ProcFs,
            pane: own_pane(),
            lineage: own_lineage(),
            socket: socket_from_env(),
            cwd: std::env::current_dir().ok(),
        }
    }
}

/// The shepherd `session` is, the one `told` or else resolved as its watch
/// resolves it; `None` in a member's pane.
fn shepherd_here(
    session: &Session,
    authority: &EmbeddedAuthority,
    told: Option<&str>,
) -> Result<Option<String>> {
    let pane = session.pane.as_deref();
    let ledger = authority.ledger();
    let entries = ledger.entries()?;
    let member = pane.and_then(|pane| {
        report::member_of_own_pane(
            &entries,
            pane,
            &session.lineage,
            session.socket.as_deref(),
            ledger.host(),
        )
    });
    if member.is_some() {
        return Ok(None);
    }
    match told {
        Some(told) => Ok(Some(told.to_string())),
        None => shepherd_watching(session, authority).map(Some),
    }
}

/// The shepherd a watch in `session` runs as.
fn shepherd_watching(session: &Session, authority: &EmbeddedAuthority) -> Result<String> {
    let paths = Paths::of(authority).context("herd")?;
    let cwd = session.cwd.as_deref().context("the current directory")?;
    shepherd_claim::watching(&shepherd_claim::Ground {
        paths: &paths,
        herdr: session.herdr,
        procs: session.procs,
        shepherd: authority.shepherd(),
        pane: session.pane.as_deref(),
        cwd,
        sleep: &std::thread::sleep,
    })
}

/// `gh` while `config`'s `[notify]` would send a merge alert, else `None`,
/// so a herd that sends none never asks GitHub.
fn merge_lookups<'a>(config: &Path, gh: &'a dyn github::Merges) -> Option<&'a dyn github::Merges> {
    let sends =
        notify::load(config).is_ok_and(|c| c.is_some_and(|c| c.sends(notify::Kind::MergeAlert)));
    sends.then_some(gh)
}

/// Launches each notification `config` asks for as its own `notify-run`,
/// so neither a slow command nor its failure holds up the watch.
fn notify_waiting(waiting: &[notify::Waiting], config: &Path, mailboxes: &dyn report::Mailboxes) {
    notify_noting(waiting, config, mailboxes, None);
}

/// As [`notify_waiting`], noting a failure to the member `noted` names, in
/// its mailbox there, rather than to the one waiting.
fn notify_noting(
    waiting: &[notify::Waiting],
    config: &Path,
    mailboxes: &dyn report::Mailboxes,
    noted: Option<(&str, &dyn report::Mailboxes)>,
) {
    if waiting.is_empty() {
        return;
    }
    let config = match notify::load(config) {
        Ok(Some(config)) => config,
        Ok(None) => return,
        Err(e) => {
            eprintln!("loopherd watch: warning: sent no notification: {e:#}");
            return;
        }
    };
    let exe = broker::runnable_exe().unwrap_or_else(|_| PathBuf::from("loopherd"));
    #[cfg(windows)]
    keep_std_handles_from_children();
    let sent = notify::send(&config, mailboxes, waiting, &mut |mut launch| {
        let mailboxes = match noted {
            Some((name, own)) => {
                launch.member = name.to_string();
                own
            }
            None => mailboxes,
        };
        let sender = match launch.sender {
            notify::Sender::Herdr => "herdr",
            notify::Sender::Command => "command",
        };
        let mut command = std::process::Command::new(&exe);
        command
            .args(["notify-run", "--member", &launch.member, "--sender", sender])
            .arg("--")
            .args(&launch.args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        // Its own group, so ending the watch's task leaves it running.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        let spawned = command.spawn();
        match spawned {
            Ok(mut child) => {
                // `serve` runs on, and a child nobody waits for stays a zombie.
                std::thread::spawn(move || child.wait());
                Ok(())
            }
            Err(e) => {
                let problem = format!("could not start {}: {e}", exe.display());
                notify::failed(&launch, mailboxes, &problem, SystemTime::now())
                    .and(Err(e).context("start notify-run"))
            }
        }
    });
    if let Err(e) = sent {
        eprintln!("loopherd watch: warning: notify: {e:#}");
    }
}

/// Makes this process's own std handles uninheritable, so a detached child
/// can't hold open the pipe a caller reads the watch's output from.
/// `Stdio::inherit` duplicates its handle, so children that ask still get it.
#[cfg(windows)]
fn keep_std_handles_from_children() {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};

    let handles = [
        std::io::stdin().as_raw_handle(),
        std::io::stdout().as_raw_handle(),
        std::io::stderr().as_raw_handle(),
    ];
    for handle in handles.into_iter().filter(|h| !h.is_null()) {
        // SAFETY: a std handle of this process; a failure leaves it as it was.
        unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
    }
}

fn run_notify(
    authority: &dyn Authority,
    member: String,
    sender: notify::Sender,
    args: Vec<String>,
) -> Result<i32> {
    let launch = notify::Launch {
        sender,
        member,
        args,
    };
    notify::run(
        &launch,
        authority.mailboxes(),
        notify::TIMEOUT,
        SystemTime::now(),
    )?;
    Ok(0)
}

/// The lines the shepherd's Claude is due about its own context; a failing
/// check adds none, and warns once per session.
fn shepherd_lines(paths: &Paths, state: &Path) -> Vec<context::ShepherdLine> {
    let config = paths.config_dir().join("config.toml");
    let Ok(claude_dir) = install_hook::claude_dir() else {
        return vec![];
    };
    context::shepherd_lines(&context::ShepherdCheck {
        procs: &process::ProcFs,
        claude_pid: std::env::var("CLAUDE_PID").ok().as_deref(),
        me: std::process::id(),
        claude_dir: &claude_dir,
        state,
        limit: &|model| context::shepherd_limit(&config, model),
        warn: &|warning| eprintln!("loopherd watch: warning: {warning}"),
        pane: own_pane().as_deref(),
        socket: socket_from_env().as_deref(),
        shell_pid: &|| match own_pane() {
            Some(pane) => CliHerdr.shell_pid(&pane),
            None => Ok(None),
        },
    })
}

/// The session `session` lives on in, unchanged when Claude's dir is unknown.
fn live_session(session: &str) -> String {
    CliHerdr.live_session(session)
}

fn run_stop_hook(authority: Result<EmbeddedAuthority>) -> Result<i32> {
    // Outside herdr there is no member to find; skip even the ledger read.
    let Some(pane) = own_pane() else {
        return Ok(0);
    };
    let mut input = vec![];
    std::io::stdin()
        .read_to_end(&mut input)
        .context("read hook input")?;
    let socket = socket_from_env();
    let pane = stop_hook::Pane {
        id: &pane,
        lineage: &own_lineage(),
        socket: socket.as_deref(),
        claude_pid: process::claude_pid_from_env(&process::ProcFs),
    };
    let mut authority = authority?;
    let mailboxes = authority.mailboxes().shared();
    // The ask names where the member writes its handoff.
    let local = authority.local_paths().state.to_path_buf();
    let state = local.clone();
    let handoffs = authority.clone();
    if let Some((shepherd, place)) = own_shepherd(&authority, Some(pane.id)) {
        let authority = &shepherd;
        // Armed before the stop is recorded: the waiter takes only a stop at or after its arming.
        if let Err(e) = arm_shepherd_at_stop(authority, &place) {
            eprintln!("loopherd stop-hook: warning: arm the shepherd's self-restart: {e:#}");
        }
        if let Err(e) =
            stop_hook::shepherd_stopped(authority.shepherd(), &place, &input, SystemTime::now())
        {
            eprintln!("loopherd stop-hook: warning: record the shepherd's stop: {e:#}");
        }
    }
    let handoff = |member: &ledger::AgentRecord| {
        let limit = |model: Option<&str>| {
            paths_of_herd(&handoffs, member.herd.as_deref())
                .and_then(|paths| herd::context_limit(&paths, member, model))
        };
        let note = |text| {
            let entry = report::Entry::new(SystemTime::now(), report::Body::Note { text });
            mailboxes.append(&member.name, &entry)
        };
        context::handoff_block(
            member,
            &input,
            &limit,
            &state,
            &*mailboxes,
            handoffs.handoffs(),
            &local,
            &note,
        )
    };
    let listing = background::Listing::within(background::LIST_TIMEOUT);
    let stopped = stop_hook::stop_hook(
        authority.ledger_mut(),
        &process::ProcFs,
        &*mailboxes,
        &pane,
        &input,
        SystemTime::now(),
        &live_session,
        &|session, repo| listing.backgrounded(session, repo),
        &handoff,
        &mut |warning| eprintln!("loopherd stop-hook: {warning}"),
    )?;
    if let Some(stop_hook::Stopped::Blocked { reason, .. }) = stopped {
        println!(
            "{}",
            serde_json::json!({"decision": "block", "reason": reason})
        );
    }
    Ok(0)
}

/// Exits 0 on every error, after printing it: a running watch's poll
/// still covers a missed `blocked` or `gone`, though not a missed move.
fn run_herdr_event_hook(authority: Result<impl Authority>) -> Result<i32> {
    let record = || -> Result<()> {
        let event = std::env::var("HERDR_PLUGIN_EVENT").context("no HERDR_PLUGIN_EVENT")?;
        let json =
            std::env::var("HERDR_PLUGIN_EVENT_JSON").context("no HERDR_PLUGIN_EVENT_JSON")?;
        let mut authority = authority?;
        let mailboxes = authority.mailboxes().shared();
        pane_event::event_hook(
            authority.ledger_mut(),
            &*mailboxes,
            &event,
            &json,
            socket_from_env().as_deref(),
            SystemTime::now(),
            &pane_shell,
        )
    };
    if let Err(e) = record() {
        eprintln!("loopherd herdr-event-hook: {e:#}");
    }
    Ok(0)
}

fn run_session_hook(authority: Result<impl Authority>) -> Result<i32> {
    let Some(pane) = own_pane() else {
        return Ok(0);
    };
    let mut input = vec![];
    std::io::stdin()
        .read_to_end(&mut input)
        .context("read hook input")?;
    let socket = socket_from_env();
    let pane = session_hook::Pane {
        id: &pane,
        lineage: &own_lineage(),
        socket: socket.as_deref(),
        claude_pid: process::claude_pid_from_env(&process::ProcFs),
    };
    let mut authority = authority?;
    match shepherd_resume(authority.shepherd(), &pane, &input) {
        Ok(None) => {}
        Ok(Some(context)) => println!(
            "{}",
            serde_json::json!({"hookSpecificOutput": {
                "hookEventName": "SessionStart",
                "additionalContext": context,
            }})
        ),
        Err(e) => eprintln!("loopherd session-hook: warning: shepherd resume: {e:#}"),
    }
    if let Err(e) = pane_label::session_started(&CliHerdr, authority.mailboxes(), pane.id, &input) {
        eprintln!(
            "loopherd session-hook: warning: clear pane {}'s label: {e:#}",
            pane.id
        );
    }
    let listing = background::Listing::within(background::LIST_TIMEOUT);
    let moved = session_hook::session_hook(
        authority.ledger_mut(),
        &process::ProcFs,
        &pane,
        &input,
        &live_session,
        &|session, repo| listing.backgrounded(session, repo),
        &mut |warning| eprintln!("loopherd session-hook: {warning}"),
    )?;
    if let Some(name) = moved
        && let Err(e) =
            restart::session_started(authority.mailboxes(), &name, &input, &live_session)
    {
        eprintln!("loopherd session-hook: warning: {e:#}");
    }
    Ok(0)
}

/// Follows the Claude where the shepherd's last handoff was recorded across
/// its session starts, and returns its resume context on the `/clear` that resumes it.
fn shepherd_resume(
    shepherd: &dyn ShepherdRecord,
    pane: &session_hook::Pane,
    input: &[u8],
) -> Result<Option<String>> {
    let Some(place) = own_place(Some(pane.id)) else {
        return Ok(None);
    };
    for named in shepherd.named() {
        match named.session_started(&place, input, &live_session) {
            Ok(None) => {}
            Ok(resume) => return Ok(resume),
            // Another shepherd's broken record mustn't keep this one from resuming.
            Err(e) => eprintln!(
                "loopherd session-hook: warning: {}'s resume: {e:#}",
                named.name()
            ),
        }
    }
    shepherd.session_started(&place, input, &live_session)
}

/// The shepherd whose handoff record names this pane's [`own_place`], and that place.
fn own_shepherd(
    authority: &EmbeddedAuthority,
    pane: Option<&str>,
) -> Option<(EmbeddedAuthority, shepherd_resume::Place)> {
    let place = own_place(pane)?;
    shepherd_at(authority, &place).map(|shepherd| (shepherd, place))
}

/// The shepherd whose last record names `place`, a named one before the default.
fn shepherd_at(
    authority: &EmbeddedAuthority,
    place: &shepherd_resume::Place,
) -> Option<EmbeddedAuthority> {
    authority.recorded_shepherds().into_iter().find(|shepherd| {
        shepherd
            .shepherd()
            .place()
            .is_some_and(|(p, _)| p == *place)
    })
}

/// `restart-wait <name>`'s shepherd, when `name` is one's rather than a
/// member's: no member may take a shepherd's name.
fn shepherd_waiting(authority: &EmbeddedAuthority, name: &str) -> Option<EmbeddedAuthority> {
    context::valid_shepherd_name(name).then(|| authority.as_shepherd(name))
}

/// The shepherd this pane runs: [`own_shepherd`]'s, else the one herdr
/// names the pane; `None` in no shepherd's pane.
fn pane_shepherd(authority: &EmbeddedAuthority) -> Option<EmbeddedAuthority> {
    let pane = own_pane()?;
    if let Some((shepherd, _)) = own_shepherd(authority, Some(&pane)) {
        return Some(shepherd);
    }
    let agents = CliHerdr.agents().ok()?;
    let name = agents.into_iter().find(|a| a.pane_id == pane)?.name?;
    context::valid_shepherd_name(&name).then(|| authority.as_shepherd(&name))
}

/// This pane, herdr and the Claude this process runs under, as a shepherd
/// record names them; `None` when any is unknown.
fn own_place(pane: Option<&str>) -> Option<shepherd_resume::Place> {
    let socket = socket_from_env()?;
    let pid = process::claude_pid_from_env(&process::ProcFs)?;
    let start = process::ProcFs.start(pid)?;
    Some(shepherd_resume::Place {
        pane: pane?.to_string(),
        socket,
        process: ledger::Process { pid, start },
    })
}

fn run_subagent_hook(authority: Result<impl Authority>) -> Result<i32> {
    let Some(pane) = own_pane() else {
        return Ok(0);
    };
    let mut input = vec![];
    std::io::stdin()
        .read_to_end(&mut input)
        .context("read hook input")?;
    let socket = socket_from_env();
    let mut authority = authority?;
    let mailboxes = authority.mailboxes().shared();
    let pane = subagent_hook::Pane {
        id: &pane,
        lineage: &own_lineage(),
        socket: socket.as_deref(),
    };
    let listing = background::Listing::within(background::SUBAGENT_LIST_TIMEOUT);
    subagent_hook::subagent_hook(
        authority.ledger_mut(),
        &*mailboxes,
        &pane,
        &input,
        SystemTime::now(),
        &live_session,
        &|session, repo| listing.backgrounded(session, repo),
    )?;
    Ok(0)
}

fn run_permission_hook(authority: Result<impl Authority>) -> Result<i32> {
    let Some(pane) = own_pane() else {
        return Ok(0);
    };
    let mut input = vec![];
    std::io::stdin()
        .read_to_end(&mut input)
        .context("read hook input")?;
    let socket = socket_from_env();
    let authority = authority?;
    let pane = subagent_hook::Pane {
        id: &pane,
        lineage: &own_lineage(),
        socket: socket.as_deref(),
    };
    permission_hook::permission_hook(
        authority.ledger(),
        authority.mailboxes(),
        &pane,
        &input,
        SystemTime::now(),
    )?;
    Ok(0)
}

fn run_prompt_hook(authority: Result<EmbeddedAuthority>) -> Result<i32> {
    let Some(pane) = own_pane() else {
        return Ok(0);
    };
    let mut input = vec![];
    std::io::stdin()
        .read_to_end(&mut input)
        .context("read hook input")?;
    let authority = authority?;
    let ledger = authority.ledger();
    // The shepherd's restart claim is a liveness lock, kept on this host.
    let state = authority.local_paths().state.to_path_buf();
    if let Some((shepherd, place)) = own_shepherd(&authority, Some(&pane)) {
        let authority = &shepherd;
        let mut notify = |text: &str| match Paths::of(authority) {
            Ok(paths) => {
                notify_self_restart(authority, text, &paths.config_dir().join("config.toml"))
            }
            Err(e) => eprintln!("loopherd prompt-hook: warning: sent no notification: {e:#}"),
        };
        match shepherd_restart::prompted(&state, authority.shepherd(), &place, &input, &mut notify)
        {
            Ok(None) => {}
            Ok(Some(context)) => println!(
                "{}",
                serde_json::json!({"hookSpecificOutput": {
                    "hookEventName": "UserPromptSubmit",
                    "additionalContext": context,
                }})
            ),
            Err(e) => eprintln!("loopherd prompt-hook: warning: shepherd self-restart: {e:#}"),
        }
    }
    if let Err(e) = awaiting::prompted(
        ledger,
        authority.mailboxes(),
        &pane,
        &own_lineage(),
        &input,
        SystemTime::now(),
    ) {
        eprintln!("loopherd prompt-hook: warning: answer the member's wait: {e:#}");
    }
    if let Err(e) = pane_label::prompted(&CliHerdr, authority.mailboxes(), &pane, &input) {
        eprintln!("loopherd prompt-hook: warning: clear the pane's label: {e:#}");
    }
    Ok(0)
}

fn run_tool_hook(authority: Result<EmbeddedAuthority>) -> Result<i32> {
    let Some(pane) = own_pane() else {
        return Ok(0);
    };
    let Some(socket) = socket_from_env() else {
        return Ok(0);
    };
    let mut input = vec![];
    std::io::stdin()
        .read_to_end(&mut input)
        .context("read hook input")?;
    let authority = authority?;
    let ledger = authority.ledger();
    let pane = tool_hook::Pane {
        id: &pane,
        lineage: &own_lineage(),
        socket: Some(&socket),
    };
    let switches = |herd: &str| {
        let paths = paths_of_herd(&authority, Some(herd))?;
        herd::lead_switches(&paths, herd)
    };
    if let Some(reason) = tool_hook::tool_hook(ledger, &pane, &input, &switches)? {
        println!("{}", tool_hook::deny(&reason));
    }
    Ok(0)
}

fn run_file_hook() -> Result<i32> {
    let mut input = vec![];
    std::io::stdin()
        .read_to_end(&mut input)
        .context("read hook input")?;
    let home = std::env::var_os("HOME").map(PathBuf::from);
    if let Some(reason) = file_hook::refusal(&input, home.as_deref()) {
        println!("{}", tool_hook::deny(&reason));
    }
    Ok(0)
}

fn run_doctor(
    authority: Result<EmbeddedAuthority>,
    verbose: bool,
    json: bool,
    settings: Option<PathBuf>,
    skills_dir: Option<PathBuf>,
    trackers: bool,
    herd: Option<String>,
) -> Result<i32> {
    let setup = paths_of(&authority).and_then(|paths| {
        Ok(doctor::Setup {
            paths,
            authority: authority?,
        })
    });
    let probes = doctor::probe_sandboxes(&setup, herd.as_deref(), sandbox::probe);
    let checks = doctor_install(settings, skills_dir, probes).and_then(|install| {
        let mut checks = doctor_checks(&install, &setup, herd.as_deref())?;
        if trackers {
            let paths = &setup.as_ref().map_err(|e| anyhow!("{e:#}"))?.paths;
            let only = herd.as_deref();
            checks.extend(doctor::tracker_checks(paths, only, doctor::TRACKER_TIMEOUT));
        }
        Ok(checks)
    });
    let mut checks = match checks {
        Ok(checks) => checks,
        Err(e) => {
            eprintln!("loopherd doctor: {e:#}");
            return Ok(2);
        }
    };
    if let Some(joined) = joined_url() {
        let (check, listed) = authority_check(&joined.url);
        let answered = check.status == doctor::Status::Ok;
        checks.push(check);
        if let (Ok(setup), Ok(place)) = (&setup, joined::Place::from_env()) {
            let only = |clash: &joined::Clash| herd.as_ref().is_none_or(|h| *h == clash.herd);
            let clashes = place.clashing(&listed).into_iter().filter(only);
            checks.extend(clashes.map(|clash| doctor::clash_check(&joined.url, &clash)));
            let unfollowed = place.unfollowed_shepherds(answered.then_some(&listed));
            checks.extend(unfollowed_shepherds(&unfollowed, herd.as_deref()));
            // This machine's own herds' members send the authority nothing.
            let followed = setup.authority.followed_only(&place);
            let mut shared = place.own_herds();
            shared.retain(|herd| place.shares(herd));
            let running = share::running(&setup.paths.state);
            checks.extend(doctor::joined_host_check(
                followed.ledger(),
                &shared,
                running,
            ));
            let outbox = host_loop::outbox::Outbox::following(place, &setup.paths.state);
            checks.extend(doctor::refused_writes_checks(outbox.refused()));
            let locks = setup.authority.watch_locks();
            checks.extend(doctor::joined_lead_watch_checks(
                followed.ledger(),
                &|herd| locks.herd_watched(herd),
            ));
        }
        // The herd files and members `add` reads here, not the local herds folder.
        let hosting = hosting_followed(&joined.url, joined::Members::Own);
        match hosting.and_then(|a| Ok((Paths::of(&a)?, a))) {
            Ok((paths, hosting)) => checks.extend(doctor::joined_account_checks(
                &paths,
                hosting.ledger(),
                herd.as_deref(),
                &github::GhCli::default(),
            )),
            Err(e) => checks.push(doctor::Check {
                name: "gh account".into(),
                status: doctor::Status::Warning,
                detail: format!("not checked: {e:#}"),
                fix: Some(serve::PAIR_AGAIN.to_string()),
            }),
        }
    }
    if let (Ok(setup), None) = (&setup, joined_url()) {
        // It follows no herd. One that can't be read fails a check of its own.
        let file = config::read(&setup.paths.config_dir().join("config.toml")).unwrap_or_default();
        let named: Vec<String> = file.shepherds.into_keys().collect();
        checks.extend(unfollowed_shepherds(&named, herd.as_deref()));
    }
    if let Ok(setup) = &setup {
        let listen = config::authority_listen(&setup.paths.config_dir().join("config.toml"));
        let running = serve::is_served(&serve::log_dir(&setup.paths.state));
        checks.extend(doctor::serve_check(&listen.unwrap_or_default(), running));
    }
    match json {
        true => println!("{}", doctor::json(&checks)),
        false => print!("{}", doctor::text(&checks, verbose)),
    }
    Ok(doctor::exit_code(&checks))
}

/// The checks of `herds`, those only `[shepherds]` names, or of `only` alone.
fn unfollowed_shepherds(herds: &[String], only: Option<&str>) -> Vec<doctor::Check> {
    let shown = herds
        .iter()
        .filter(|herd| only.is_none_or(|only| only == *herd));
    shown
        .map(|herd| doctor::unfollowed_shepherd_check(herd))
        .collect()
}

/// Every doctor check but `--trackers`' and the joined authority's.
fn doctor_checks(
    install: &doctor::Install,
    setup: &Result<doctor::Setup>,
    herd: Option<&str>,
) -> Result<Vec<doctor::Check>> {
    let rules = github::GhCli::default();
    let mut checks = doctor::checks(
        install,
        setup,
        herd,
        &CliHerdr,
        &process::ProcFs,
        &doctor::CliLogins,
        &rules,
    )?;
    if let Ok(setup) = setup {
        checks.extend(doctor::ruleset_checks(&setup.paths, herd, &rules));
        checks.extend(doctor::token_checks(&setup.paths, herd, &rules));
        checks.extend(doctor::lfs_lock_checks(
            &setup.paths,
            herd,
            &lfs_lock::GitLfs,
        ));
    }
    Ok(checks)
}

/// Whether the authority this machine joined answers it, with its paired
/// certificate and token, and the herds it lists.
fn authority_check(url: &str) -> (doctor::Check, Vec<String>) {
    let reached = herd::config_dir_from_env()
        .context(dirs::Unset::Config)
        .and_then(|config| serve::joined(&config))
        .and_then(|pairing| Ok(herd_log::HerdLog::herds(&pairing.log)?));
    let listed = reached.as_ref().map(Vec::clone).unwrap_or_default();
    let (status, detail, fix) = match reached {
        Ok(herds) => (
            doctor::Status::Ok,
            format!("{url} answers, serving {} herds", herds.len()),
            None,
        ),
        Err(e) if e.is::<serve::TokenHidden>() => (
            doctor::Status::Warning,
            format!("not checked: {e:#}"),
            Some("run loopherd doctor from your own shell".into()),
        ),
        Err(e) => (
            doctor::Status::Failure,
            format!("{url}: {e:#}"),
            Some(format!(
                "start `loopherd authority serve` on the herd's host, or {}",
                serve::PAIR_AGAIN
            )),
        ),
    };
    let check = doctor::Check {
        name: "authority".into(),
        status,
        detail,
        fix,
    };
    (check, listed)
}

fn run_update(
    check: bool,
    version: Option<String>,
    authority: Result<EmbeddedAuthority>,
) -> Result<i32> {
    let places = (|| -> Result<update::Places> {
        let installed = match cfg!(windows) {
            true => {
                PathBuf::from(std::env::var_os("LOCALAPPDATA").context("LOCALAPPDATA is not set")?)
                    .join(r"Programs\loopherd\bin\loopherd.exe")
            }
            false => PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?)
                .join(".local/bin/loopherd"),
        };
        Ok(update::Places {
            paths: paths_of(&authority)?,
            installed,
            running: std::env::current_exe().context("find this binary")?,
            base: release_base(),
        })
    })();
    let places = match places {
        Err(e) if check => {
            eprintln!("loopherd update: {e:#}");
            return Ok(2);
        }
        places => places?,
    };
    let want = match (check, version) {
        (true, _) => update::Want::Check,
        (false, Some(version)) => update::Want::Version(version),
        (false, None) => update::Want::Latest,
    };
    let on_path = |name: &str| on_path(name).is_some();
    update::update(&places, want, &on_path, &mut std::io::stdout())
}

fn doctor_install(
    settings: Option<PathBuf>,
    skills_dir: Option<PathBuf>,
    sandboxes: Vec<doctor::SandboxProbe>,
) -> Result<doctor::Install> {
    let settings_given = settings.is_some();
    let skill = skill_layout(skills_dir, settings.as_deref())?;
    let settings = match settings {
        Some(path) => path,
        None => install_hook::default_settings()?,
    };
    // No config dir, or a [notify] that doesn't load, leaves pane labels off.
    let pane_label = herd::config_dir_from_env()
        .is_some_and(|config| notify::labels_panes(&config.join("config.toml")));
    Ok(doctor::Install {
        settings,
        settings_given,
        skill,
        pane_label,
        on_path: on_path("loopherd"),
        running: std::env::current_exe().context("find this binary")?,
        sandboxes,
        wsl_interop: sandbox::wsl_interop(),
        native_windows: cfg!(windows),
        macos: cfg!(target_os = "macos"),
        #[cfg(windows)]
        long_paths: platform::long_paths_enabled(),
        #[cfg(unix)]
        long_paths: None,
        #[cfg(windows)]
        git_bash: Some(shell::git_bash()),
        #[cfg(unix)]
        git_bash: None,
        herdr_lookalikes: Box::new(|| {
            let dir = |var: &str| std::env::var_os(var).map(PathBuf::from);
            doctor::herdr_lookalikes(
                std::env::var_os("PATH").as_deref(),
                dir("LOCALAPPDATA").as_deref(),
                dir("HOME").as_deref(),
                cfg!(target_os = "macos").then_some(Path::new("/Applications")),
                cfg!(windows),
            )
        }),
        herdr_off_path: Box::new(|| {
            doctor::herdr_off_path(
                std::env::var_os("PATH").as_deref(),
                std::env::var_os("HOME").map(PathBuf::from).as_deref(),
                cfg!(windows),
            )
        }),
        in_broker_of: std::env::var(broker::BROKER_ENV).ok(),
        broker_move_grace: Duration::from_secs(3),
        latest_release: std::env::var_os(update::DOCTOR_OFFLINE).is_none().then(
            || -> Box<dyn Fn() -> Result<String>> {
                Box::new(|| {
                    let base = release_base();
                    let on_path = |name: &str| on_path(name).is_some();
                    update::latest_release(base.as_deref(), &on_path, update::DOCTOR_LOOKUP_TIMEOUT)
                })
            },
        ),
    })
}

/// `$LOOPHERD_RELEASE_BASE`, when set, in place of GitHub's releases.
fn release_base() -> Option<String> {
    std::env::var("LOOPHERD_RELEASE_BASE")
        .ok()
        .filter(|base| !base.is_empty())
}

/// The `name` a shell would run: the first executable file of that name on PATH.
fn on_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX)))
        .find(|path| {
            path.metadata()
                .is_ok_and(|m| m.is_file() && platform::executable(&m))
        })
}

/// The skill layout `install-hook` and `doctor` use for these flags; `None`
/// when it needs a `HOME` that isn't set.
fn skill_layout(
    skills_dir: Option<PathBuf>,
    settings: Option<&Path>,
) -> Result<Option<skill::Layout>> {
    let home = dirs::home(dirs::env);
    skill::Layout::resolve(skills_dir, settings, home, install_hook::claude_dir().ok())
}

fn install_hook_command(settings_given: bool, settings: &Path) -> String {
    match settings_given {
        true => format!(
            "loopherd install-hook --settings {}",
            shell::quote(&settings.to_string_lossy())
        ),
        false => "loopherd install-hook".into(),
    }
}

fn install_or_remove_skill(
    remove: bool,
    layout: &skill::Layout,
    settings_given: bool,
    settings: &Path,
) -> Result<()> {
    let skill = layout.skill();
    let outcome = match remove {
        true => skill::uninstall(layout)?,
        false => skill::install(layout)?,
    };
    match (remove, outcome.skill) {
        (true, true) => println!("removed {}", skill.display()),
        (true, false) => println!("no skill at {}", skill.display()),
        (false, true) => println!("installed {}", skill.display()),
        (false, false) => println!("{} already up to date", skill.display()),
    }
    if let skill::Layout::Linked { link, .. } = layout {
        let link = link.join("loopherd");
        match (outcome.link, &outcome.left_alone, remove) {
            (true, _, false) => println!(
                "linked {} to {}",
                link.display(),
                skill.parent().unwrap().display()
            ),
            (true, _, true) => println!("removed {}", link.display()),
            (false, Some(why), true) => println!("left {} alone: it {why}", link.display()),
            (false, Some(why), false) => println!(
                "left {} alone: it {why}; move it aside, then rerun `{}`",
                link.display(),
                install_hook_command(settings_given, settings),
            ),
            (false, None, _) => {}
        }
    }
    Ok(())
}

fn run_authority(
    action: AuthorityAction,
    members: impl Fn() -> Result<std::collections::BTreeMap<String, ledger::AgentRecord>>,
) -> Result<i32> {
    let dir = || -> Result<PathBuf> { Ok(Paths::from_env()?.config_dir().join("authority")) };
    let trust = || -> Result<serve::Trust> {
        let trust = serve::Trust::at(dir()?);
        trust.adopt()?;
        Ok(trust)
    };
    match action {
        AuthorityAction::Serve { listen } => run_authority_serve(listen),
        AuthorityAction::Pair { person, url } => {
            let dir = dir()?;
            let issued = trust()?.issue(std::time::SystemTime::now(), person.as_deref())?;
            println!(
                "pairing code {} for {} ({}), good once for 10 minutes",
                issued.code,
                issued.person.name,
                role_name(issued.person.role)
            );
            let pin = serve::hex(&serve::fingerprint(&dir)?);
            let config = Paths::from_env()?.config_dir().join("config.toml");
            let base = match url {
                Some(url) => Some(url.trim_end_matches('/').to_string()),
                None => serve::phone_url(&config::authority_listen(&config)?, serve::lan_ip),
            };
            let laptop = |base: &str| {
                println!("on a laptop, run: loopherd authority join {base} --pin {pin}");
            };
            match base {
                Some(base) => {
                    laptop(&base);
                    let link = format!("{base}/phone#code={}", issued.code);
                    println!("on a phone, open {link}, or scan:\n{}", serve::qr(&link)?);
                }
                None => {
                    laptop("https://<host>:<port>");
                    println!(
                        "no phone link: set [authority] listen in {} to an address other than loopback, or pass --url",
                        config.display()
                    );
                }
            }
            Ok(0)
        }
        AuthorityAction::Join {
            url,
            device,
            follow,
            host,
            pin,
        } => {
            let paths = Paths::from_env()?;
            let config_dir = paths.config_dir().to_path_buf();
            let members_now = || members().context("read this machine's members");
            let members = members_now()?;
            let join = serve::Join {
                url: &url,
                device: device.as_deref(),
                config_dir: &config_dir,
                state: &paths.state,
                members: &members,
                members_now: &members_now,
                follow: &follow,
                host,
                pin: pin.as_deref(),
            };
            serve::join(&join, &mut std::io::stdin().lock(), &mut std::io::stdout())?;
            // A herd synced now is followed even if a herd file here takes its name later.
            let Some(joined) = joined_url() else {
                return Ok(0);
            };
            match joined_authority() {
                Ok((authority, _)) => follow::say_followed(
                    authority.place(),
                    &joined.url,
                    !follow.is_empty(),
                    &mut std::io::stdout(),
                )?,
                Err(e) => eprintln!(
                    "loopherd authority: warning: joined, but the herds aren't synced yet; \
                     `loopherd status` syncs them: {e:#}"
                ),
            }
            Ok(0)
        }
        AuthorityAction::Follow { herd } => change_followed(&herd, follow::follow),
        AuthorityAction::Unfollow { herd } => change_followed(&herd, follow::unfollow),
        AuthorityAction::Devices => {
            let trust = trust()?;
            let devices = trust.devices()?;
            let people = trust.people()?;
            if devices.is_empty() {
                println!("no paired devices");
            }
            for device in devices {
                let owner = people
                    .iter()
                    .find(|p| Some(&p.person.id) == device.person.as_ref())
                    .map_or("-", |p| p.person.name.as_str());
                let this = match (device.local, device.phone) {
                    (true, _) => "  this machine",
                    (false, true) => "  phone",
                    (false, false) => "",
                };
                println!(
                    "{}  {owner}  paired {}{this}",
                    device.name, device.paired_at
                );
            }
            Ok(0)
        }
        AuthorityAction::Revoke { device } => match trust()?.revoke(&device)? {
            true => {
                println!("revoked {device}");
                Ok(0)
            }
            false => Err(anyhow!("no paired device named {device}")),
        },
        AuthorityAction::People { action: None } => {
            if let Some(remote) = serve::remote_people(Paths::from_env()?.config_dir()) {
                if let Some(unread) = remote.unread {
                    eprintln!("loopherd authority: {unread}");
                }
                for person in &remote.people {
                    println!("{}  {}", person.id, person_line(person, &[]));
                }
                return Ok(0);
            }
            for view in trust()?.people()? {
                println!("{}", person_line(&view.person, &view.devices));
            }
            Ok(0)
        }
        AuthorityAction::People {
            action: Some(PeopleAction::Set { name, role, github }),
        } => {
            if role.is_none() && github.is_none() {
                return Err(anyhow!("nothing to set: pass --role or --github"));
            }
            let person = trust()?
                .set_person(&name, role.map(Into::into), github.as_deref())?
                .map_err(|refused| anyhow!("{refused}"))?;
            println!("{}", person_line(&person, &[]));
            Ok(0)
        }
        AuthorityAction::RemovePerson { name } => {
            let keepers = herd::keepers(Paths::from_env()?.definitions.as_ref())?;
            let revoked = trust()?
                .remove_person(&name, &keepers)?
                .map_err(|refused| anyhow!("{refused}"))?;
            match revoked.is_empty() {
                true => println!("removed {name}"),
                false => println!("removed {name}, revoked {}", revoked.join(", ")),
            }
            Ok(0)
        }
    }
}

/// Runs `change`, [`follow::follow`] or [`follow::unfollow`], on `herd`.
fn change_followed(
    herd: &str,
    change: fn(&follow::Ground, &str, &mut dyn std::io::Write) -> Result<()>,
) -> Result<i32> {
    let paths = Paths::from_env()?;
    let config_dir = paths.config_dir();
    let config = config_dir.join("config.toml");
    let url = match config::read(&config)?.authority {
        Some(config::AuthoritySetting::Joined(url)) => url,
        Some(config::AuthoritySetting::Hosts(_)) => bail!(
            "refused: {} still has the old `[authority] url` form, which follows no herd; start \
             `loopherd host` to convert it first",
            config.display()
        ),
        _ => bail!(
            "refused: this machine joined no authority, so it follows no herd; pair it with \
             `loopherd authority join <url>`"
        ),
    };
    let own = EmbeddedAuthority::from_env()?;
    // One change at a time, and no feed meanwhile.
    let _feed = own.locks().feed()?;
    let members = || own.ledger().entries();
    let sync = || -> Result<follow::Synced> {
        let mut authority = joined_read_unsynced()?;
        let freshness = authority.sync_or_saved()?;
        if let Some(warning) = &freshness.warning {
            eprintln!("loopherd authority: warning: {warning}");
        }
        Ok(follow::Synced {
            place: authority.place().clone(),
            fresh: freshness.stale_since.is_none(),
        })
    };
    let place = joined::Place::from_env()?;
    let ground = follow::Ground {
        config_dir,
        outbox: &place.outbox()?,
        members: &members,
        url: &url,
        place: &place,
        sync: &sync,
    };
    change(&ground, herd, &mut std::io::stdout())?;
    Ok(0)
}

fn role_name(role: serve::Role) -> &'static str {
    match role {
        serve::Role::Owner => "owner",
        serve::Role::Operator => "operator",
    }
}

fn person_line(person: &serve::Person, devices: &[String]) -> String {
    let mut line = format!("{}  {}", person.name, role_name(person.role));
    if let Some(login) = &person.github {
        line += &format!("  github {login}");
    }
    if !devices.is_empty() {
        line += &format!("  devices {}", devices.join(", "));
    }
    if let Some(removed) = &person.removed_at {
        line += &format!("  removed {removed}");
    }
    line
}

/// How long a starting `serve` waits for a feed that is reserving a name in its log.
const SERVE_WAIT: Duration = Duration::from_secs(5);

fn run_authority_serve(listen: Vec<SocketAddr>) -> Result<i32> {
    let paths = Paths::from_env()?;
    let config = paths.config_dir().join("config.toml");
    if config::paired(paths.config_dir()) {
        bail!(
            "refused: this machine is paired with another authority, so its members can read \
             {}, where serve would keep an owner's token; to serve here, remove `authority` \
             from {} and delete client.json there first",
            paths.config_dir().join("authority").display(),
            config.display()
        );
    }
    let listen = match listen.is_empty() {
        true => config::authority_listen(&config)?,
        false => listen,
    };
    if listen.is_empty() {
        return Err(anyhow!(
            "no address to listen on: pass --listen <addr>, or set [authority] listen in {}",
            config.display()
        ));
    }
    let log = serve::JournaledLog::open_within(
        &serve::log_dir(&paths.state),
        herd_state::fold,
        SERVE_WAIT,
    )?;
    let serving = Arc::new(share::Serving::new(paths.config_dir()));
    serve_log(&paths, listen, Arc::new(log), serving)
}

/// Serves `log` on `listen`, showing the herds `serving` shares, and runs its
/// host loop, until told to stop or the loop ends in an error.
fn serve_log(
    paths: &Paths,
    listen: Vec<SocketAddr>,
    log: Arc<dyn herd_log::HerdLog>,
    serving: Arc<share::Serving>,
) -> Result<i32> {
    let authority = EmbeddedAuthority::from_env()?;
    // Before any client can ask, so none finds a herd served until now gone,
    // and said before anything can fail, since no later start says it.
    let converted = serving.convert(&*log);
    if let Ok(Some(converted)) = &converted {
        say_converted(&config_of(paths), converted);
    }
    let shown = serving.clone();
    let running = serve::start(serve::Config {
        listen,
        dir: paths.config_dir().join("authority"),
        request_timeout: serve::REQUEST_TIMEOUT,
        log: log.clone(),
        defines: Box::new(move |herd| authority.herds().defines(herd)),
        keeps_private: Box::new(move |herd| shown.keeps_private(herd)),
    })?;
    let certificate = serve::hex(&running.fingerprint());
    for addr in running.addrs() {
        eprintln!("serving herd logs on {addr}, certificate sha256 {certificate}");
    }
    // Caught so that the loop kills the check command it runs, which would outlive this process.
    let stop = Arc::new(AtomicBool::new(false));
    stop_signal::catch(stop.clone())?;
    let label = serve::host_label(Some(paths.config_dir())).unwrap_or_default();
    let sharing = Some(share::Sharing::served(&paths.state, label, serving.clone()));
    let (label, people) = (Writer::Authority, People::Local);
    let over = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| convert_serving(paths, &serving, &*log, converted, &[&stop, &over]));
        let watch = tui::watcher::watch(SocketSubscriber::new(CliHerdr.socket()));
        let (log, stop) = (&*log, stop.clone());
        let ran = run_host_loop(
            log,
            None,
            label,
            None,
            people,
            REQUEST_POLL,
            sharing,
            watch,
            stop,
        );
        over.store(true, Ordering::SeqCst);
        ran
    })
    .context("run requests and publish the herds")?;
    Ok(0)
}

/// Prints which herds `serve` shares by the list it just wrote, and how to
/// share the others.
fn say_converted(config: &Path, converted: &share::Converted) {
    let config = config.display();
    let share::Converted {
        shared,
        private,
        set_aside,
    } = converted;
    if !set_aside.is_empty() {
        println!(
            "took {} off [shared] in {config}: that list was written for another authority, so \
             it isn't used here. If this machine joins that authority again, it shares none of \
             its herds there until you run `loopherd herd share <herd>` for each again; what \
             went up there stays there",
            set_aside.join(", ")
        );
    }
    let listed: Vec<String> = shared.iter().map(|h| format!("{h} = true")).collect();
    match listed.is_empty() {
        true => println!("{config} now says that `serve` shares no herd of this machine's"),
        false => println!(
            "{config} now lists the herds `serve` publishes; wrote [shared] {}",
            listed.join(", ")
        ),
    }
    for (herd, publisher) in private {
        println!("{}", left_private(herd, publisher.as_deref()));
    }
}

/// Tries [`share::Serving::convert`] again, `converted` being its first try,
/// until it works or one of `stops` is set, and says what it did. A failure is
/// warned of once for each cause (D508 item 14).
fn convert_serving(
    paths: &Paths,
    serving: &share::Serving,
    log: &dyn herd_log::HerdLog,
    mut converted: Result<Option<share::Converted>>,
    stops: &[&AtomicBool],
) {
    let config = config_of(paths);
    let mut warned = None;
    loop {
        match converted {
            Ok(_) => return,
            Err(e) => {
                let why = format!("{e:#}");
                let cause = warned_cause(&why);
                if warned.as_ref() != Some(&cause) {
                    eprintln!(
                        "loopherd: warning: `serve` can't read or write the list of herds it \
                         shares in {}, and keeps trying; until then it publishes only herds it \
                         already published, and none while the file can't be read: {why}",
                        config.display()
                    );
                    warned = Some(cause);
                }
            }
        }
        let start = Instant::now();
        while start.elapsed() < CONVERT_RETRY {
            if stops.iter().any(|stop| stop.load(Ordering::SeqCst)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        converted = serving.convert(log);
        if let Ok(Some(converted)) = &converted {
            say_converted(&config, converted);
        }
    }
}

/// Says that `herd`, which a conversion found unpublished from here, is
/// private, and how to share it where `publisher` may publish one of its name.
fn left_private(herd: &str, publisher: Option<&str>) -> String {
    match publisher {
        None => format!(
            "{herd} isn't published from here, so it is private; \
             `loopherd herd share {herd}` shares it"
        ),
        Some(publisher) => format!(
            "{publisher} publishes a herd {herd} there, so the one here is private; to share \
             it, first give it another name with `loopherd herd rename {herd} <name>`"
        ),
    }
}

/// `why` without its rest that names a temp file, another one at each try.
fn warned_cause(why: &str) -> String {
    why.split(" at path ").next().unwrap_or_default().into()
}

/// Publishes the herds this machine shares to the authority it joined and runs
/// the requests written there, and beside that does what [`run_members_host`]
/// does for the herds it follows, until stopped: one process, under one lock
/// and one herdr subscription. Either job goes on while the other fails.
fn run_host() -> Result<i32> {
    let paths = Paths::from_env()?;
    let config_dir = paths.config_dir();
    let config = config_dir.join("config.toml");
    let hosted = config::hosted_authority(&config)?;
    let Some(url) = hosted.clone().or(config::joined_authority(&config)?) else {
        bail!(
            "this machine is joined to no authority: `loopherd authority join <url>` joins one, \
             and `loopherd herd share <herd>` then publishes a herd there"
        );
    };
    if let Some(paired) = serve::paired_url(config_dir).filter(|paired| *paired != url) {
        bail!(
            "config.toml joins {url}, but this machine is paired with {paired}; \
             run the `loopherd authority join {url} …` command \
             that `loopherd authority pair` prints there"
        );
    }
    let _held = host_loop::take_host_lock(&paths.state)?;
    let stop = Arc::new(AtomicBool::new(false));
    stop_signal::catch(stop.clone())?;
    let mut told = None;
    if hosted.is_some() {
        // Said before a feed asks, as it goes by the names this grants meanwhile too.
        let sharing = sharing_of(&paths, &serve::joined(config_dir)?);
        told = Some(share::HostFile::write(&sharing)?);
        convert_until_done(&paths, &url, &stop)?;
        if stop.load(Ordering::SeqCst) {
            eprintln!("stopped hosting on {url}");
            return Ok(0);
        }
        if config::joined_authority(&config)?.as_deref() != Some(&*url) {
            bail!(
                "{} no longer publishes this machine's herds to {url}; \
                 run `loopherd host` again to go by what it says now",
                config.display()
            );
        }
    }
    // `config.toml` says what is shared now, and may list a herd of such a name.
    removals_begun(&paths, &url).clear()?;
    let label = serve::host_label(Some(config_dir)).unwrap_or_default();
    let place = joined::Place::from_env()?;
    // Only requests to followed herds' members are addressed by it.
    if let Some(device) = serve::paired_device(config_dir).filter(|device| *device != label)
        && place.follows_any()
    {
        bail!(
            "config.toml's host is {label}, but this machine is paired as {device}; \
             set host = \"{device}\" in {}",
            config.display()
        );
    }
    let pairing = serve::joined(config_dir)?;
    let sharing = sharing_of(&paths, &pairing);
    let _told = match told {
        Some(told) => told.rewrite(&sharing)?,
        None => share::HostFile::write(&sharing)?,
    };
    let herdr = tui::watcher::SharedWatch::new(SocketSubscriber::new(CliHerdr.socket()));
    let publish = |stop: &Arc<AtomicBool>| {
        if sharing.now()?.is_empty() {
            return Ok(());
        }
        eprintln!("sharing herds of this machine's on {url} as {label}");
        // Its own, as the loop ends itself once nothing is shared.
        let over = Arc::new(AtomicBool::new(false));
        run_until(stop, &over, || {
            let (sharing, watch) = (sharing.clone(), herdr.view());
            run_publishing(&paths, &pairing, sharing, watch, over.clone())
        })
    };
    let host_members =
        |stop: &Arc<AtomicBool>| run_members_host(&paths, &pairing, herdr.view(), stop);
    let jobs = [
        host_loop::Job {
            does: "publishing the herds this machine shares",
            run: &publish,
        },
        host_loop::Job {
            does: "hosting this machine's members of followed herds",
            run: &host_members,
        },
    ];
    host_loop::run_jobs(&jobs, HOST_POLL, JOB_RETRY, &stop);
    eprintln!("stopped hosting on {url}");
    Ok(0)
}

/// Runs `publishing`, which ends once `over` is set, by itself or as `stop` is.
fn run_until(
    stop: &AtomicBool,
    over: &AtomicBool,
    publishing: impl FnOnce() -> Result<()>,
) -> Result<()> {
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !stop.load(Ordering::SeqCst) && !over.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(50));
            }
            over.store(true, Ordering::SeqCst);
        });
        let ran = publishing();
        over.store(true, Ordering::SeqCst);
        ran
    })
}

/// What this machine shares through `pairing`.
fn sharing_of(paths: &Paths, pairing: &serve::Joined) -> share::Sharing {
    share::Sharing {
        config_dir: paths.config_dir().to_path_buf(),
        state: paths.state.clone(),
        url: pairing.url.clone(),
        key: pairing.key,
        device: pairing.device.clone(),
        hosted: None,
        serving: None,
    }
}

/// How long a host waits before it tries again to convert `[authority] url`.
const CONVERT_RETRY: Duration = Duration::from_secs(5);

/// How one try at converting `[authority] url` ended.
enum Tried {
    /// `config.toml` has another form, by this try or by hand.
    Converted,
    /// It names no authority just now, as while someone rewrites it by hand.
    Unsettled,
    /// It still has the old one, for this reason. What is published from here
    /// already, when the authority could say.
    Not(anyhow::Error, Option<Box<Published>>),
}

/// The herds defined here that are published through `pairing` already.
struct Published {
    pairing: serve::Joined,
    herds: BTreeSet<String>,
}

/// A host's tries at converting `config.toml`'s `[authority] url`.
struct Conversion<'a> {
    paths: &'a Paths,
    url: &'a str,
    hosting: Arc<share::Hosting>,
    /// The cause last warned of.
    warned: Option<String>,
    /// The herds the authority lists that are neither defined here nor the
    /// named device's to remove, which are asked about only once.
    others: (String, BTreeSet<String>),
    /// The herds whose removal this, or a host before it, began to publish, as
    /// far as read from `begun` or seen in their logs.
    removing: BTreeSet<String>,
    begun: share::begun::Begun,
    /// How far each herd's log was read for who publishes it.
    publishers: host_loop::requests::LastPublishers,
    /// Prints a line of what it did.
    say: Box<dyn Fn(&str) + Send + 'a>,
}

/// Converts `config.toml`'s `[authority] url`, trying again until that works,
/// someone rewrites the file by hand, or `stop` is set. Meanwhile publishes
/// the herds published from here already, and no other (D508 item 14).
fn convert_until_done(paths: &Paths, url: &str, stop: &AtomicBool) -> Result<()> {
    let hosting = share::Hosting::new(config_of(paths), url.into(), BTreeSet::new());
    let hosting = Arc::new(hosting);
    let mut conversion = Conversion::new(paths, url, hosting.clone());
    // Until the next try is due, or something else is to be done first.
    let wait = |over: &AtomicBool| {
        let start = Instant::now();
        while !stop.load(Ordering::SeqCst)
            && !over.load(Ordering::SeqCst)
            && start.elapsed() < CONVERT_RETRY
            && !hosting.over()
        {
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    while !stop.load(Ordering::SeqCst) {
        let published = match conversion.attempt() {
            Tried::Converted => return Ok(()),
            Tried::Unsettled => None,
            Tried::Not(_, published) => published,
        };
        let over = Arc::new(AtomicBool::new(false));
        let Some(published) = published.filter(|p| !p.herds.is_empty()) else {
            wait(&over);
            continue;
        };
        let Published { pairing, herds } = *published;
        let named: Vec<&str> = herds.iter().map(String::as_str).collect();
        eprintln!(
            "publishing {} on {url} as {}",
            named.join(", "),
            pairing.device
        );
        let sharing = share::Sharing {
            hosted: Some(hosting.clone()),
            ..sharing_of(paths, &pairing)
        };
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !stop.load(Ordering::SeqCst) && !over.load(Ordering::SeqCst) {
                    wait(&over);
                    // Paired anew, as after a revoke: what publishes holds a dead token.
                    let now = serve::joined(paths.config_dir());
                    if now.is_ok_and(|now| !now.is(&pairing)) {
                        break;
                    }
                    if !over.load(Ordering::SeqCst)
                        && matches!(conversion.attempt(), Tried::Converted)
                    {
                        break;
                    }
                }
                over.store(true, Ordering::SeqCst);
            });
            let watch = tui::watcher::watch(SocketSubscriber::new(CliHerdr.socket()));
            let ran = run_publishing(paths, &pairing, sharing, watch, over.clone());
            over.store(true, Ordering::SeqCst);
            ran
        })?;
    }
    Ok(())
}

/// The removals of herds published to `url` that a host here began.
fn removals_begun(paths: &Paths, url: &str) -> share::begun::Begun {
    share::begun::Begun::new(&paths.state, url)
}

fn config_of(paths: &Paths) -> PathBuf {
    paths.config_dir().join("config.toml")
}

impl<'a> Conversion<'a> {
    fn new(paths: &'a Paths, url: &'a str, hosting: Arc<share::Hosting>) -> Self {
        Conversion {
            paths,
            url,
            hosting,
            warned: None,
            others: Default::default(),
            removing: BTreeSet::new(),
            begun: removals_begun(paths, url),
            publishers: Default::default(),
            say: Box::new(|line| println!("{line}")),
        }
    }

    /// Tries once, through this machine's pairing as it is now, and warns of a
    /// cause not warned of last.
    fn attempt(&mut self) -> Tried {
        let tried = self.convert();
        if let Tried::Not(why, _) = &tried {
            let why = format!("{why:#}");
            let cause = warned_cause(&why);
            if self.warned.as_ref() != Some(&cause) {
                eprintln!(
                    "loopherd host: warning: {} keeps [authority] url, and this host keeps \
                     trying to rewrite it; until then only herds already published from here \
                     are published, and any other is private: {why}",
                    config_of(self.paths).display()
                );
                self.warned = Some(cause);
            }
        }
        tried
    }

    /// What `config.toml` has in place of `[authority] url`; `None` while it has that.
    fn rewritten(&self) -> Option<Tried> {
        if self.hosting.over() {
            return Some(Tried::Converted);
        }
        match config::hosted_authority(&config_of(self.paths)) {
            Ok(Some(url)) if url == self.url => None,
            Ok(_) => Some(Tried::Unsettled),
            Err(e) => Some(Tried::Not(e, None)),
        }
    }

    /// Rewrites `[authority] url = "<url>"` as joined to that URL and sharing,
    /// whole, the herds here it publishes already (D508 item 14), and prints
    /// what it wrote. Before that, publishes the removal of each it still
    /// holds that is gone here, as nothing here names those afterwards.
    /// Changes nothing when the authority can't say which those are, of one
    /// herd or of all; those it can tell are published meanwhile.
    fn convert(&mut self) -> Tried {
        if let Some(tried) = self.rewritten() {
            return tried;
        }
        let url = self.url;
        let pairing = match serve::joined(self.paths.config_dir()) {
            Ok(pairing) if pairing.url == url => pairing,
            Ok(pairing) => {
                let why = anyhow!("this machine is paired with {}, not {url}", pairing.url);
                return Tried::Not(why, None);
            }
            Err(e) => return Tried::Not(e, None),
        };
        self.convert_through(&pairing, &pairing.log)
    }

    /// [`Conversion::convert`], once `pairing`, whose log is `log`, was read.
    fn convert_through(&mut self, pairing: &serve::Joined, log: &dyn herd_log::HerdLog) -> Tried {
        let (config, url) = (config_of(self.paths), self.url);
        let on_authority = match self.published_here(&pairing.device, log) {
            Ok(told) => told,
            Err(e) => return Tried::Not(e, None),
        };
        let OnAuthority {
            published,
            mut private,
            removed,
            untold,
            unnamed,
        } = on_authority;
        // One found published before stays so while its log can't be read.
        let before = self.hosting.published().into_iter();
        let before = before.filter(|herd| untold.contains_key(herd));
        let now: BTreeSet<String> = before.chain(published.iter().cloned()).collect();
        self.hosting.publish_only(now.clone());
        let not = |why| {
            let herds = now.clone();
            let pairing = pairing.clone();
            Tried::Not(why, Some(Box::new(Published { pairing, herds })))
        };
        if let Err(e) = self.publish_removals(pairing, log, &removed) {
            return not(e);
        }
        if !untold.is_empty() {
            let each = untold.values().map(|why| format!("{why:#}"));
            return not(anyhow!(each.collect::<Vec<_>>().join("; ")));
        }
        // Telling the authority may take long, and a listed herd outlives its file.
        let defined = match self.paths.definitions.names() {
            Ok(defined) => defined,
            Err(e) => return not(e),
        };
        if let Some(herd) = published.iter().find(|herd| !defined.contains(herd)) {
            return not(anyhow!("{herd} is gone here since it was looked up"));
        }
        private.retain(|herd, _| defined.contains(herd));
        for herd in defined.iter().filter(|herd| !published.contains(herd)) {
            if self.removing.contains(herd) {
                private.entry(herd.clone()).or_default();
            } else if !private.contains_key(herd) {
                return not(anyhow!(
                    "{herd} was made here since the herds were looked up"
                ));
            }
        }
        if let Err(e) = config::convert_hosted_authority(&config, url, &published) {
            return self.rewritten().unwrap_or_else(|| not(e));
        }
        let shared = published.iter().map(|herd| format!("{herd} = true"));
        let shared: Vec<String> = shared.collect();
        (self.say)(&format!(
            "{} now shares herds one by one; wrote authority = \"{url}\", follow = [] and [shared] {}",
            config.display(),
            match shared.is_empty() {
                true => "with no herd".to_string(),
                false => shared.join(", "),
            }
        ));
        for (herd, publisher) in private {
            (self.say)(&left_private(&herd, publisher.as_deref()));
        }
        for herd in unnamed {
            (self.say)(&format!(
                "{herd} is left on {url} as it is: it isn't defined here, and its log no longer \
                 says who published it"
            ));
        }
        Tried::Converted
    }

    /// Sorts the herds defined here, and those the authority lists.
    fn published_here(&mut self, label: &str, log: &dyn herd_log::HerdLog) -> Result<OnAuthority> {
        let device = Writer::Device(label.into());
        let listed = (log.herds())
            .map_err(|e| anyhow!(e))
            .context("ask which herds it publishes")?;
        use host_loop::requests;
        self.removing.extend(self.begun.herds()?);
        let publishers = self.publishers.clone();
        let whose = |herd: &str| {
            requests::whose(&device, log, &publishers, &listed, herd)
                .map_err(|e| anyhow!(e))
                .with_context(|| format!("ask who publishes {herd}"))
        };
        let half_removed = |herd: &str| {
            if !listed.iter().any(|name| name == herd) {
                return Ok(false);
            }
            requests::half_removed(&device, log, &publishers, herd)
                .map_err(|e| anyhow!(e))
                .with_context(|| format!("ask what is left of {herd}"))
        };
        // Each herd's own answer, so that one that can't be read holds up no other.
        let whose = |herd: &str| {
            let whose = whose(herd)?;
            let half_removed = whose == requests::Whose::Nobodys && half_removed(herd)?;
            Ok::<_, anyhow::Error>((whose, half_removed))
        };
        let defined = self.paths.definitions.names()?;
        let mut told = OnAuthority::default();
        let grants = self.grants()?;
        for herd in &defined {
            let (whose, half_removed) = match whose(herd) {
                Ok(told) => told,
                Err(e) => {
                    told.untold.insert(herd.clone(), e);
                    continue;
                }
            };
            let publisher = match whose {
                requests::Whose::Own if self.removing.contains(herd) => {
                    told.removed.push(herd.clone());
                    None
                }
                requests::Whose::Own => {
                    told.published.push(herd.clone());
                    continue;
                }
                requests::Whose::CantTell => {
                    // Another machine may publish it by now.
                    self.hosting.forget(herd);
                    (told.untold).insert(herd.clone(), requests::cant_tell(herd));
                    continue;
                }
                requests::Whose::Another(publisher) => {
                    grants.doubt(herd)?;
                    Some(publisher)
                }
                // A host before this kept the names of private herds too.
                requests::Whose::Nobodys => {
                    if half_removed {
                        // Its log says it was begun, whatever host did.
                        self.removing.insert(herd.clone());
                        told.removed.push(herd.clone());
                    }
                    self.hosting.forget(herd);
                    grants.leave_out(herd)?;
                    None
                }
            };
            told.private.insert(herd.clone(), publisher);
        }
        if self.others.0 != label {
            self.others = (label.into(), BTreeSet::new());
        }
        for herd in listed.iter().filter(|herd| !defined.contains(herd)) {
            if self.others.1.contains(herd) {
                continue;
            }
            match whose(herd) {
                Ok((requests::Whose::Own, _) | (_, true)) => told.removed.push(herd.clone()),
                Ok((requests::Whose::CantTell, _)) => told.unnamed.push(herd.clone()),
                Ok(_) => drop(self.others.1.insert(herd.clone())),
                Err(e) => drop(told.untold.insert(herd.clone(), e)),
            }
        }
        Ok(told)
    }

    /// The names granted in the herds published on the old form.
    fn grants(&self) -> Result<grants::Grants> {
        let gone = || {
            format!(
                "{} no longer hosts on {}",
                config_of(self.paths).display(),
                self.url
            )
        };
        grants::Grants::of(self.paths)?.with_context(gone)
    }

    /// Publishes that each of `herds`, published through `pairing` before, is
    /// gone here. Fails for one defined again before its removal was begun,
    /// which is then left as it is.
    fn publish_removals(
        &mut self,
        pairing: &serve::Joined,
        log: &dyn herd_log::HerdLog,
        herds: &[String],
    ) -> Result<()> {
        if herds.is_empty() {
            return Ok(());
        }
        let removed = herds.iter().cloned().collect();
        let removing = share::Hosting::new(config_of(self.paths), self.url.into(), removed);
        let sharing = share::Sharing {
            hosted: Some(Arc::new(removing)),
            ..sharing_of(self.paths, pairing)
        };
        let authority = EmbeddedAuthority::new(&self.paths.state, Some(self.paths.config_dir()));
        let device = Writer::Device(pairing.device.clone());
        let mirror = host_loop::mirror::Mirror::new(&authority, log, &self.paths.home, device)
            .knowing(self.publishers.clone())
            .sharing(Some(sharing));
        mirror.hold()?;
        let defined = self.paths.definitions.names()?;
        let is_back = |herd: &&String| defined.contains(herd) && !self.removing.contains(*herd);
        let (back, gone): (Vec<&String>, Vec<&String>) = herds.iter().partition(is_back);
        let gone: Vec<String> = gone.into_iter().cloned().collect();
        // What can fail on this machine alone comes first, as nothing is begun then.
        let grants = self.grants()?;
        // All of them before anything is sent: the first event removes a herd
        // there even if its answer is lost, and one that fails ends this try.
        let mut new = vec![];
        // A herd made under such a name is private, and holds none of its names.
        let begun = grants.leave_out_once_begun(&gone, || {
            new = self.begun.add(&gone)?;
            Ok(())
        });
        if let Err(e) = begun {
            self.begun.take_back(&new)?;
            return Err(e);
        }
        gone.iter().for_each(|herd| self.hosting.forget(herd));
        self.removing.extend(gone.iter().cloned());
        let named = gone.join(", ");
        for herd in &gone {
            mirror.publish_removed(herd, 1).with_context(|| {
                format!("publish the removal of herds gone here ({named}), at {herd}")
            })?;
            let why = match defined.contains(herd) {
                true => "as the herd published from here is gone; the one here now is another",
                false => "as it is gone here",
            };
            (self.say)(&format!(
                "published {herd}'s removal to {}, {why}",
                self.url
            ));
        }
        match back.first() {
            Some(herd) => bail!("{herd} is defined here again since it was looked up"),
            None => Ok(()),
        }
    }
}

/// The herds here and on the authority, as [`Conversion::published_here`] sorts them.
#[derive(Default)]
struct OnAuthority {
    /// Defined here, and published from here already.
    published: Vec<String>,
    /// Defined here, and not.
    private: share::LeftPrivate,
    /// Published from here and not all removed since, but defined here no more,
    /// or only by a herd made since its removal was begun, which is in `private` too.
    removed: Vec<String>,
    /// Of which that can't be told just now, and why.
    untold: BTreeMap<String, anyhow::Error>,
    /// Not defined here, and published by someone their logs no longer name.
    unnamed: Vec<String>,
}

/// Publishes this machine's herds that `sharing` shares through `pairing`, and
/// runs the requests written there, until `stop` is set.
fn run_publishing(
    paths: &Paths,
    pairing: &serve::Joined,
    sharing: share::Sharing,
    watch: tui::watcher::Watch,
    stop: Arc<AtomicBool>,
) -> Result<()> {
    run_host_loop(
        &pairing.log,
        Some(following_as_host(pairing.log.clone())),
        Writer::Device(pairing.device.clone()),
        Some(host_places(paths, &pairing.key)),
        People::Remote,
        HOST_POLL,
        Some(sharing),
        watch,
        stop,
    )
}

/// Follows `log`'s herds as their host, which the authority takes as this device being connected.
fn following_as_host(log: serve::RemoteLog) -> Arc<joined::Follows> {
    Arc::new(move |herd: &str, cursor: u64| {
        Box::new(log.follow_as_host(herd, cursor)) as Box<dyn herd_log::Follow>
    })
}

/// Where a host keeps its place in each herd of the authority `key` tells apart.
fn host_places(paths: &Paths, key: &[u8; 32]) -> PathBuf {
    let prefix = &serve::hex(key)[..16];
    paths.state.join("authority").join("host").join(prefix)
}

/// Runs the requests addressed to this joined machine and sends its own
/// members' writes to the authority it joined, keeping the herds' fold
/// here, until stopped.
fn run_members_host(
    paths: &Paths,
    pairing: &serve::Joined,
    watch: tui::watcher::Watch,
    stop: &AtomicBool,
) -> Result<()> {
    let config = paths.config_dir();
    let url = &pairing.url;
    let label = &pairing.device;
    let home = dirs::home(dirs::env).context(dirs::Unset::Home)?;
    let dirs = joined::Dirs {
        state: &paths.state,
        config,
        home: &home,
    };
    let own = joined::hosting(dirs, &pairing.key, url, joined::Members::Own)?;
    let own_paths = Paths {
        home: home.clone(),
        ..Paths::of(&own)?
    };
    let prs = github::GhCli::default();
    let remote = pairing.log.clone();
    let host = host_loop::MembersHost {
        log: Arc::new(pairing.log.clone()),
        hosting: following_as_host(remote),
        key: pairing.key,
        url,
        dirs,
        desk: Desk {
            authority: own,
            paths: &own_paths,
            herdr: &CliHerdr,
            procs: &process::ProcFs,
            process: own_process()?,
            claude_dir: install_hook::claude_dir().ok(),
            live: live_session,
            backgrounded: background::backgrounded,
            spawn_waiter,
            prs: &prs,
            lfs: &crate::lfs_lock::GitLfs,
            people: People::Remote,
            notify: notify_waiting,
        },
        places: Some(host_places(paths, &pairing.key)),
        watch,
        poll: HOST_POLL,
    };
    eprintln!("hosting this machine's members of {url}'s herds as {label}");
    host.run(stop);
    Ok(())
}

/// How often `serve` looks for requests to run.
const REQUEST_POLL: Duration = Duration::from_millis(100);
/// How often `host` does, each look a connection to the remote authority.
const HOST_POLL: Duration = Duration::from_secs(1);
/// How long after one of `host`'s jobs failed it is begun again.
const JOB_RETRY: Duration = Duration::from_secs(5);

/// Runs the host loop for `log` as `label`, on this machine's stores, herdr and
/// credentials, for the herds of `sharing`,
/// until `stop` is set; an error if the loop panics.
#[allow(clippy::too_many_arguments)] // each a field of the loop's
fn run_host_loop(
    log: &dyn herd_log::HerdLog,
    hosting: Option<Arc<joined::Follows>>,
    label: Writer,
    places: Option<PathBuf>,
    people: People,
    request_poll: Duration,
    sharing: Option<share::Sharing>,
    watch: tui::watcher::Watch,
    stop: Arc<AtomicBool>,
) -> Result<()> {
    let authority = EmbeddedAuthority::from_env()?;
    let paths = Paths::of(&authority)?;
    let prs = github::GhCli::default();
    let host = HostLoop {
        log,
        hosting,
        label,
        desk: Desk {
            authority,
            paths: &paths,
            herdr: &CliHerdr,
            procs: &process::ProcFs,
            process: own_process()?,
            claude_dir: install_hook::claude_dir().ok(),
            live: live_session,
            backgrounded: background::backgrounded,
            spawn_waiter,
            prs: &prs,
            lfs: &crate::lfs_lock::GitLfs,
            people,
            notify: notify_waiting,
        },
        watch,
        places,
        request_poll,
        sharing,
    };
    catch_unwind(AssertUnwindSafe(|| host.run(stop))).map_err(|panic| {
        anyhow!(
            "the host loop panicked: {}",
            host_loop::requests::panic_message(&*panic)
        )
    })
}

fn run_docs(topic: Option<String>) -> Result<i32> {
    let Some(topic) = topic else {
        let width = references::ALL
            .iter()
            .map(|r| r.topic.len())
            .max()
            .unwrap_or(0);
        for reference in &references::ALL {
            println!("{:width$}  {}", reference.topic, reference.summary);
        }
        return Ok(0);
    };
    match references::find(&topic) {
        Some(reference) => {
            print!("{}", reference.text());
            Ok(0)
        }
        None => {
            let topics: Vec<&str> = references::ALL.iter().map(|r| r.topic).collect();
            eprintln!(
                "loopherd docs: no topic `{topic}`; try one of: {}",
                topics.join(", ")
            );
            Ok(2)
        }
    }
}

fn run_install_hook(
    remove: bool,
    settings: Option<PathBuf>,
    skills_dir: Option<PathBuf>,
) -> Result<i32> {
    let settings_given = settings.is_some();
    let layout = skill_layout(skills_dir, settings.as_deref())?;
    let settings = match settings {
        Some(path) => path,
        None => install_hook::default_settings()?,
    };
    // First, so a skill that can't be written leaves the settings untouched.
    match &layout {
        Some(layout) => install_or_remove_skill(remove, layout, settings_given, &settings)
            .map_err(|e| hint_a_bare_install(e, remove))?,
        None => println!("{} is not set, so the skill was left out", dirs::HOME),
    }
    let outcome = match remove {
        true => install_hook::remove(&settings, SystemTime::now()),
        false => {
            let exe = std::env::current_exe().context("find this binary")?;
            install_hook::install(&settings, &exe, SystemTime::now())
        }
    }
    .map_err(|e| hint_a_bare_install(e, remove))?;
    let events = install_hook::events();
    let done = match remove {
        true => format!("removed loopherd's {events} hooks from"),
        false => format!("installed loopherd's {events} hooks in"),
    };
    match outcome {
        install_hook::Outcome::Unchanged => println!("{} already up to date", settings.display()),
        install_hook::Outcome::Changed { backup } => {
            let done = format!("{done} {}", look::whole(&settings.display().to_string()));
            println!("{}", look::wrapped("", &done));
            if let Some(backup) = backup {
                println!("backup {}", backup.display());
            }
        }
    }
    Ok(0)
}

/// A write a lead's sandbox refuses only succeeds as a bare `scripts/install`,
/// with `--remove` when that is what failed (D272).
fn hint_a_bare_install(err: anyhow::Error, remove: bool) -> anyhow::Error {
    let install = match remove {
        true => "scripts/install --remove",
        false => "scripts/install",
    };
    match write_refused(&err) {
        true => anyhow::anyhow!(
            "{err:#}; if this runs inside a lead's sandbox, run `{install}` bare, as its own Bash call"
        ),
        false => err,
    }
}

fn run_install_allows(args: InstallAllowsArgs) -> Result<i32> {
    let InstallAllowsArgs {
        remove,
        update,
        settings,
        commands,
    } = args;
    if commands {
        println!("{}", install_allows::commands().join(", "));
        return Ok(0);
    }
    let settings = match settings {
        Some(path) => path,
        None => install_hook::default_settings()?,
    };
    let state_dir = dirs::state(dirs::env).ok_or(dirs::Unset::State)?;
    let record = install_allows::record_path(&state_dir);
    let now = SystemTime::now();
    let change = match (remove, update) {
        (true, _) => install_allows::remove(&settings, &record, now)?,
        (false, true) => match install_allows::update(&settings, &record, now)? {
            Some(change) => change,
            None => return Ok(0),
        },
        (false, false) => install_allows::install(&settings, &record, now)?,
    };
    let path = settings.display();
    let count = |n: usize| match n {
        1 => "1 allow rule".to_string(),
        n => format!("{n} allow rules"),
    };
    if !change.added.is_empty() {
        let added = count(change.added.len());
        println!("added {added} for loopherd's routine commands to {path}");
    }
    if !change.removed.is_empty() {
        let removed = count(change.removed.len());
        println!("removed {removed} loopherd added from {path}");
    }
    if !change.theirs.is_empty() {
        let theirs = count(change.theirs.len());
        println!("left {theirs} already in {path} as yours");
    }
    if change.added.is_empty() && change.removed.is_empty() && change.theirs.is_empty() {
        println!("loopherd's allow rules in {path} already up to date");
    }
    if let Some(backup) = change.backup {
        println!("backup {}", backup.display());
    }
    Ok(0)
}

fn run_install_herdr_keys(remove: bool) -> Result<i32> {
    let path = herdr_keys::config_path(dirs::env)?;
    let now = SystemTime::now();
    let written = if remove {
        let outcome = herdr_keys::remove(&path, now)?;
        for removed in &outcome.steps {
            println!("removed the {} binding for {}", removed.key, removed.action);
        }
        if outcome.steps.is_empty() {
            println!("no loopherd key bindings in {}", path.display());
        }
        outcome.written
    } else {
        let out = std::process::Command::new(herdr::program())
            .arg("--default-config")
            .output()
            .context("run herdr --default-config")?;
        if !out.status.success() {
            bail!(
                "herdr --default-config failed: {}; left {} unchanged",
                String::from_utf8_lossy(&out.stderr).trim(),
                path.display()
            );
        }
        let outcome = herdr_keys::install(&path, &String::from_utf8_lossy(&out.stdout), now)?;
        for step in &outcome.steps {
            match step {
                herdr_keys::Step::Bound(b) => {
                    println!("bound {} to {} in {}", b.key, b.action, path.display())
                }
                herdr_keys::Step::AlreadyBound { action, key } => {
                    println!("{action} is already bound to {key}; left as is")
                }
                herdr_keys::Step::KeyTaken { binding, holder } => println!(
                    "skipped {}: {} is already bound by {holder}",
                    binding.action, binding.key
                ),
            }
        }
        outcome.written
    };
    let Some(backup) = written else {
        return Ok(0);
    };
    if let Some(backup) = backup {
        println!("backup {}", backup.display());
    }
    reload_herdr_config();
    Ok(0)
}

/// A failed reload is only reported: the bindings are written either way.
fn reload_herdr_config() {
    const WAIT: Duration = Duration::from_secs(10);
    let failed = |why: String| {
        eprintln!(
            "loopherd install-herdr-keys: {why}; the bindings are written, run herdr server reload-config once herdr answers"
        )
    };
    match CliHerdr.server(WAIT) {
        Ok(herdr::Server::Running { .. }) => {
            let mut reload = std::process::Command::new(herdr::program());
            reload.args(["server", "reload-config"]);
            match shell::run_within(&mut reload, WAIT) {
                Ok(Some(out)) if out.status.success() => println!("reloaded herdr's config"),
                Ok(Some(out)) => failed(format!(
                    "herdr server reload-config failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                )),
                Ok(None) => failed("herdr server reload-config didn't answer".into()),
                Err(e) => failed(format!("{e:#}")),
            }
        }
        Ok(herdr::Server::NotRunning { .. } | herdr::Server::Missing) => {
            println!("no herdr server running; herdr reads the bindings when it starts")
        }
        Ok(herdr::Server::NoAnswer { .. }) => failed("herdr's server didn't answer".into()),
        Err(e) => failed(format!("{e:#}")),
    }
}

/// The shell herdr started in `pane`, which a moved member's old pane id is kept for.
fn pane_shell(pane: &str) -> Result<Option<Process>> {
    let pid = CliHerdr.shell_pid(pane)?;
    Ok(pid.and_then(|pid| {
        let start = process::ProcFs.start(pid)?;
        Some(Process { pid, start })
    }))
}

/// loopherd and its ancestors, which carry a moved member's old pane id.
fn own_lineage() -> Vec<ledger::Process> {
    process::lineage(&process::ProcFs, std::process::id())
}

fn own_pane() -> Option<String> {
    std::env::var("HERDR_PANE_ID")
        .ok()
        .filter(|p| !p.is_empty())
}

/// Refuses a `--host` naming a machine other than this one.
fn member_on_this_host(host: Option<&str>) -> Result<()> {
    let own = serve::host_label(herd::config_dir_from_env().as_deref());
    match host {
        Some(host) if Some(host) != own.as_deref() => bail!(
            "--host {host}: this machine is {}, and a spawned member is in no herd, whose log \
             would carry the request to {host}; `loopherd add --host {host}` starts a herd's",
            own.as_deref().unwrap_or("unlabelled")
        ),
        _ => Ok(()),
    }
}

/// How this machine has another run a request for a member it hosts: through
/// the authority this machine joined or shares the herd on, else the one it
/// serves. `authority` is what the command runs on: this machine's own herds
/// reach the authority it joined only for the ones it shares (D508).
fn elsewhere(authority: &EmbeddedAuthority) -> Option<Box<dyn broker::Elsewhere + Sync>> {
    let config = herd::config_dir_from_env()?;
    match on_own_herds(authority) {
        true => {
            let label = serve::host_label(Some(&config))?;
            let state = authority::state_dir_from_env().ok()?;
            Some(Box::new(addressed::OwnHerds::new(config, state, label)))
        }
        false => elsewhere_in(config, authority::state_dir_from_env().ok()),
    }
}

/// Whether `authority` is this machine's own herds' on a machine that joined an authority.
fn on_own_herds(authority: &EmbeddedAuthority) -> bool {
    !authority.ledger().joined() && joined_url().is_some()
}

fn elsewhere_in(
    config: PathBuf,
    state: Option<PathBuf>,
) -> Option<Box<dyn broker::Elsewhere + Sync>> {
    let label = serve::host_label(Some(&config))?;
    let setting = config::read(&config.join("config.toml")).map(|f| f.authority);
    Some(match setting {
        Ok(Some(config::AuthoritySetting::Joined(_))) => {
            Box::new(addressed::Addressed::joined(config, label))
        }
        Ok(Some(config::AuthoritySetting::Hosts(_))) => {
            Box::new(addressed::OwnHerds::new(config, state?, label))
        }
        _ => {
            let log = serve::log_dir(&state?);
            Box::new(addressed::Addressed::serving(config, log, label))
        }
    })
}

/// Where feed reserves names: the authority a herd is on, which a private one isn't.
/// Not knowing where is an error, since feeding unreserved there could start a
/// task another machine's feed starts too. `authority` is what feed runs on.
fn reserver(authority: &EmbeddedAuthority) -> Result<Option<Box<dyn feed::Reserve + Sync>>> {
    let Some(config) = herd::config_dir_from_env() else {
        return Ok(None);
    };
    if on_own_herds(authority) {
        return own_reserver(config, authority::state_dir_from_env().ok());
    }
    reserver_in(config, authority::state_dir_from_env().ok())
}

/// Reserves for this machine's own herds, a broker's as each is shared or not by then.
fn own_reserver(
    config: PathBuf,
    state: Option<PathBuf>,
) -> Result<Option<Box<dyn feed::Reserve + Sync>>> {
    let Some(label) = serve::host_label(Some(&config)) else {
        return Ok(None);
    };
    let state = state.context(NOWHERE_TO_RESERVE)?;
    Ok(Some(Box::new(addressed::OwnHerds::new(
        config, state, label,
    ))))
}

const NOWHERE_TO_RESERVE: &str =
    "feed can't tell where to reserve names: this machine has no host label or state dir";

fn reserver_in(
    config: PathBuf,
    state: Option<PathBuf>,
) -> Result<Option<Box<dyn feed::Reserve + Sync>>> {
    let file = config::read(&config.join("config.toml"))
        .context("feed can't tell where to reserve names")?;
    let label = || serve::host_label(Some(&config)).context(NOWHERE_TO_RESERVE);
    Ok(Some(match file.authority {
        // It may join an authority and share the herd while a broker runs.
        None | Some(config::AuthoritySetting::Embedded) => return own_reserver(config, state),
        Some(config::AuthoritySetting::Hosts(_)) => {
            let label = label()?;
            let state = state.context(NOWHERE_TO_RESERVE)?;
            Box::new(addressed::OwnHerds::new(config, state, label))
        }
        Some(config::AuthoritySetting::Joined(_)) => {
            let label = label()?;
            Box::new(addressed::Addressed::joined(config, label))
        }
        Some(config::AuthoritySetting::Serves(_)) => {
            let label = label()?;
            let log = serve::log_dir(&state.context(NOWHERE_TO_RESERVE)?);
            Box::new(addressed::Addressed::serving(config, log, label))
        }
    }))
}

fn run_spawn(authority: &mut EmbeddedAuthority, args: SpawnArgs) -> Result<i32> {
    member_on_this_host(args.host.as_deref())?;
    let ledger = authority.ledger();
    broker::refuse_spawn(own_broker(authority).as_ref(), ledger)?;
    let prompt = match &args.prompt_file {
        Some(path) => Some(Prompt {
            source: format!("--prompt-file {}", path.display()),
            text: std::fs::read_to_string(path)
                .with_context(|| format!("prompt: read {}", path.display()))?,
        }),
        None => args.prompt.map(|text| Prompt {
            source: "--prompt".into(),
            text,
        }),
    };
    let repo = match &args.repo {
        Some(repo) => {
            worktree::canonical(repo).with_context(|| format!("repo: {}", repo.display()))?
        }
        None => repo_root(&std::env::current_dir().context("repo: current directory")?)
            .context("repo")?,
    };
    let shepherd = own_pane().and_then(|pane| match CliHerdr.agents() {
        Ok(agents) => shepherd_claim::shepherd_named_by_herdr(&agents, &pane),
        Err(e) => {
            eprintln!(
                "loopherd spawn: warning: can't tell whether a named shepherd spawns {0}, so {0} \
                 is recorded as the default shepherd's: {e:#}",
                args.name
            );
            None
        }
    });
    let req = SpawnRequest {
        repo,
        name: args.name,
        worktree: args.worktree.map(Checkout::Branch),
        workspace: args.workspace,
        prompt,
        ready_timeout: Duration::from_secs(args.ready_timeout),
        shell_timeout: SHELL_TIMEOUT,
        claude_args: args.claude_args,
        member_of: None,
        shepherd,
    };
    let inherited = inherited_workspace(authority.ledger())?;
    let trust = match &req.worktree {
        Some(_) => Some(trust::Trust::of(&Paths::of(authority)?)),
        None => None,
    };
    let mailboxes = authority.mailboxes().shared();
    let ledger = authority.ledger_mut();
    let spawned = spawn(
        &CliHerdr,
        ledger,
        &*mailboxes,
        &req,
        inherited.as_deref(),
        trust.as_ref(),
    )?;
    let (message, code) = spawned.report(&req.name);
    println!("{message}");
    Ok(code)
}

fn run_add(authority: &mut EmbeddedAuthority, args: AddArgs) -> Result<i32> {
    let op = broker::Op::Add {
        herd: args.herd,
        template: args.template,
        params: args.params,
        claude_args: args.claude_args,
        dry_run: args.dry_run,
        ready_timeout_secs: args.ready_timeout,
        no_focus: args.no_focus,
        host: args.host,
    };
    run_routed(authority, &op)
}

fn run_lead(authority: &mut EmbeddedAuthority, args: LeadArgs) -> Result<i32> {
    let own = serve::host_label(herd::config_dir_from_env().as_deref());
    if let Some(host) = args
        .host
        .as_deref()
        .filter(|&host| Some(host) != own.as_deref())
    {
        bail!("--host {host}: a lead starts on the machine that runs `lead`; run it on {host}");
    }
    let paths = Paths::of(authority).context("herd")?;
    if let Some(refusal) = herd::hosted_elsewhere(&*paths.definitions, &args.herd) {
        eprintln!("{refusal}");
        return Ok(host_loop::requests::REFUSED);
    }
    let req = LeadRequest {
        herd: args.herd,
        claude_args: args.claude_args,
        ready_timeout: Duration::from_secs(args.ready_timeout),
        sandbox: sandbox::probe,
        broker: broker::start,
    };
    // Before the lock, so a mistyped herd leaves no lock file.
    herd::require(&paths, &req.herd)?;
    // Held past the lead's ledger record, so the shepherd's watch counts the herd led meanwhile.
    let _starting = match args.dry_run {
        true => None,
        false => Some(authority.watch_locks().hold_lead_start(&req.herd)?),
    };
    let mailboxes = authority.mailboxes().shared();
    let ledger = authority.ledger_mut();
    let inherited = inherited_workspace(ledger)?;
    let (message, code) = lead::run(
        &CliHerdr,
        ledger,
        &*mailboxes,
        &paths,
        &req,
        args.dry_run,
        inherited.as_deref(),
    )?;
    println!("{message}");
    Ok(code)
}

fn run_feed(
    authority: &mut EmbeddedAuthority,
    herd: String,
    dry_run: bool,
    ready_timeout: u64,
) -> Result<i32> {
    let op = broker::Op::Feed {
        herd,
        dry_run,
        ready_timeout_secs: ready_timeout,
    };
    run_routed(authority, &op)
}

fn own_process() -> Result<Process> {
    let pid = std::process::id();
    let start = process::ProcFs
        .start(pid)
        .context("read this process's start time")?;
    Ok(Process { pid, start })
}

fn run_start(authority: Result<EmbeddedAuthority>) -> Result<i32> {
    let setup = paths_of(&authority).and_then(|paths| {
        Ok(doctor::Setup {
            paths,
            authority: authority?,
        })
    });
    let install = doctor_install(
        None,
        None,
        doctor::probe_sandboxes(&setup, None, sandbox::probe),
    )?;
    let mut checks = doctor_checks(&install, &setup, None)?;
    // Doctor only warns without config and state; start can't go on without them.
    if setup.is_err() {
        for check in &mut checks {
            if check.name == "config and state" {
                check.status = doctor::Status::Failure;
            }
        }
    }
    if let Some(code) = start::failures(&checks, &mut std::io::stdout())? {
        return Ok(code);
    }
    let setup = setup?;
    let dir = std::env::current_dir().context("current directory")?;
    let repo = worktree::checkout_root(&dir).with_context(|| {
        format!(
            "run `loopherd start` inside your repo's checkout, not {}",
            dir.display()
        )
    })?;
    let (state, config) = (
        setup.authority.local_paths().state.to_path_buf(),
        herd::config_file(&setup.paths),
    );
    let tab = match std::env::var("HERDR_WORKSPACE_ID") {
        Ok(workspace) if !workspace.is_empty() => Some(start::TabAt {
            workspace,
            env: vec![
                ("XDG_STATE_HOME".into(), env_path(state.parent())?),
                ("LOOPHERD_CONFIG_DIR".into(), env_path(config.parent())?),
            ],
        }),
        _ => None,
    };
    let ground = start::Ground {
        paths: &setup.paths,
        repo: &repo,
        herdr: &CliHerdr,
        procs: &process::ProcFs,
        shepherd: setup.authority.shepherd(),
        ledger: setup.authority.ledger(),
        tab,
        layout: config::view_layout(&config).0,
        sandbox: sandbox::probe,
    };
    let terminal = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    let mut yes = |question: &str| -> Result<bool> {
        loop {
            eprint!("{question} [Y/n] ");
            let mut answer = String::new();
            if std::io::stdin().read_line(&mut answer)? == 0 {
                eprintln!();
                return Ok(false);
            }
            match answer.trim().to_ascii_lowercase().as_str() {
                "" | "y" | "yes" => return Ok(true),
                "n" | "no" => return Ok(false),
                _ => eprintln!("answer y or n"),
            }
        }
    };
    let ask: start::Ask = match terminal {
        true => Some(&mut yes),
        false => None,
    };
    start::run(&ground, &checks, ask, &CliAct, &mut std::io::stdout())
}

/// Runs a step `start` offers as this binary's own subcommand.
struct CliAct;

impl start::Act for CliAct {
    fn loopherd(&self, args: &[&str]) -> Result<i32> {
        let status = std::process::Command::new(std::env::current_exe()?)
            .args(args)
            .status()
            .with_context(|| format!("run loopherd {}", args.join(" ")))?;
        Ok(status.code().unwrap_or(1))
    }
}

fn run_init(args: InitArgs, authority: Result<EmbeddedAuthority>) -> Result<i32> {
    let diff = args.diff;
    if !diff {
        match doctor_install(None, None, vec![]) {
            Ok(install) => {
                for warning in start::warnings(&doctor::install_checks(&install, &CliHerdr)) {
                    eprintln!("loopherd init: {warning}");
                }
            }
            Err(e) => eprintln!("loopherd init: warning: setup not checked: {e:#}"),
        }
    }
    match init_or_diff(args, authority) {
        // diff(1)'s codes, so trouble can't read as drift.
        Err(e) if diff => {
            eprintln!("loopherd init: {e:#}");
            Ok(2)
        }
        result => result,
    }
}

fn init_or_diff(args: InitArgs, authority: Result<EmbeddedAuthority>) -> Result<i32> {
    let paths = paths_of(&authority).context("herd")?;
    let dir = std::env::current_dir().context("current directory")?;
    // The name of a herd that is new here.
    let new_herd = std::cell::RefCell::new(None);
    let followed = |herd: &str| {
        refuse_followed_name(herd)?;
        let new = paths.definitions.stored(herd)?.is_none();
        *new_herd.borrow_mut() = new.then(|| herd.to_string());
        Ok(())
    };
    let req = init::Request {
        dir: &dir,
        herd: args.herd.as_deref(),
        member_prefix: args.member_prefix.as_deref(),
        checks: &args.checks,
        gh_account: args.gh_account.as_deref(),
        github: args.repo.as_deref(),
        no_github: args.no_github,
        tracker: match (args.tracker, args.tracker_desc) {
            (Some(TrackerArg::Other), desc) => Some(init::Tracker::Other(desc)),
            (_, Some(_)) => bail!("--tracker-desc goes with --tracker other"),
            (Some(TrackerArg::Github), None) => Some(init::Tracker::GitHub),
            (Some(TrackerArg::Local), None) => Some(init::Tracker::Local),
            (None, None) => None,
        },
        max: args.max.map(|max| max as u64),
        lead: args.no_lead.then_some(false),
        merge_guard: args.merge_guard,
        context_limit: args.context_limit,
        with: &args.with,
        // Only a re-run's migration offers read these.
        members: &LedgerMembers(authority.as_ref().ok()),
        running_leads: &authority
            .as_ref()
            .ok()
            .and_then(|a| running_leads(a).ok())
            .unwrap_or_default(),
        followed: &followed,
        writing: &|herd| unlist_undefined(&paths, herd),
    };
    if args.diff {
        return Ok(match init::diff(&paths, req)? {
            None => 0,
            Some(diff) => {
                print!("{diff}");
                1
            }
        });
    }
    for line in init::init(&paths, req)? {
        println!("{line}");
    }
    if let Some(herd) = new_herd.take() {
        let on = match joined_url() {
            Some(joined) => Some(format!("to {}", joined.url)),
            None => share::serves(paths.config_dir())
                .then(|| "on this machine's `loopherd authority serve`".to_string()),
        };
        if let Some(on) = on {
            println!(
                "{herd} is private to this machine; `loopherd herd share {herd}` publishes it {on}"
            );
        }
    }
    Ok(0)
}

/// Fails when this machine follows a herd `name` on the authority it joined,
/// since one of its own couldn't be told apart (D508 item 7): as last synced,
/// or as the authority lists its herds now, when it answers. One published
/// from here and since removed, or renamed, leaves its name free.
///
/// On a machine that serves, when a device publishes one there, as last logged.
fn refuse_followed_name(name: &str) -> Result<()> {
    let Some(joined) = joined_url() else {
        return refuse_served_name(name);
    };
    let place = joined::Place::from_env()?;
    let config = herd::config_dir_from_env().context(dirs::Unset::Config)?;
    let listed = || -> Result<(serve::Joined, bool)> {
        let pairing = serve::joined(&config)?;
        let herds = herd_log::HerdLog::herds(&pairing.log)?;
        Ok((pairing, herds.iter().any(|herd| herd == name)))
    };
    let new = !place.defines(name) && place.may_follow(name);
    let follows = place.follows(name);
    let taken = match follows || new {
        false => false,
        true if follows && !place.saw_removed(name) => true,
        true => match listed() {
            Ok((pairing, true)) => !removed_from_here(&pairing, name)
                .with_context(|| format!("ask {} whose its herd {name} is", joined.url))?,
            Ok((_, false)) => follows,
            Err(_) => {
                let device = serve::paired_device(&config);
                follows && !device.is_some_and(|device| place.saw_removed_by(name, &device))
            }
        },
    };
    if taken {
        bail!(
            "refused: this machine follows a herd {name} on {}; pick another name, or stop \
             following that one (`loopherd authority unfollow {name}`)",
            joined.url
        );
    }
    place.forget_unfollowed(name)
}

/// Whether the herd `name` that the authority lists was last published by this
/// machine, and is removed there.
fn removed_from_here(pairing: &serve::Joined, name: &str) -> Result<bool> {
    let publisher = host_loop::requests::last_publisher(&pairing.log, name)?;
    Ok(publisher == Some(Writer::Device(pairing.device.clone()))
        && herd_log::HerdLog::snapshot(&pairing.log, name)?.state["herd"].is_null())
}

/// What `read` finds in the log of this machine's own `serve`, asked of it
/// while it runs; `None` when it never ran.
fn in_own_log<T>(
    paths: &Paths,
    read: impl FnOnce(&dyn herd_log::HerdLog) -> Result<T>,
) -> Result<Option<T>> {
    let dir = serve::log_dir(&paths.state);
    if !dir.exists() {
        return Ok(None);
    }
    match serve::JournaledLog::open_unserved(&dir, herd_state::fold)? {
        Some(log) => read(&log),
        None => read(&serve::local(paths.config_dir())?.log),
    }
    .map(Some)
}

/// Fails when a device publishes a herd `name` on the `serve` this machine
/// runs, if that can be told.
fn refuse_served_name(name: &str) -> Result<()> {
    let paths = Paths::from_env()?;
    let config = paths.config_dir();
    if !share::serves(config) || paths.definitions.present(name)? {
        return Ok(());
    }
    let device = in_own_log(&paths, |log| Ok(serve::device_publishing(log, name)));
    match device.ok().flatten().flatten() {
        Some(device) => bail!(
            "refused: {device} publishes a herd {name} on this machine's \
             `loopherd authority serve`; pick another name"
        ),
        None => Ok(()),
    }
}

/// The members in the authority's ledger, none when it can't be opened.
struct LedgerMembers<'a>(Option<&'a EmbeddedAuthority>);

impl LedgerMembers<'_> {
    fn authority(&self) -> Result<&EmbeddedAuthority> {
        self.0.context("the ledger can't be opened")
    }
}

impl herd::Members for LedgerMembers<'_> {
    fn unreleased(&self, herd: &str, template: &str) -> Result<Vec<String>> {
        let entries = self.authority()?.ledger().entries()?;
        Ok(entries
            .into_values()
            .filter(|r| r.released_at.is_none() && r.herd.as_deref() == Some(herd))
            .filter(|r| r.template.as_deref() == Some(template))
            .map(|r| r.name)
            .collect())
    }

    fn hold_feed(&self) -> Result<authority::Held> {
        self.authority()?.locks().feed()
    }
}

/// The herds whose lead is in the ledger and not retired.
fn running_leads(authority: &dyn Authority) -> Result<std::collections::BTreeSet<String>> {
    let ledger = authority.ledger();
    Ok(ledger
        .entries()?
        .into_values()
        .filter(|r| r.role == Some(Role::Lead) && !r.retired)
        .filter_map(|r| r.herd)
        .collect())
}

fn run_shepherd_claim(
    authority: &EmbeddedAuthority,
    split: &[String],
    name: Option<&str>,
) -> Result<i32> {
    let pane = own_pane();
    let cwd = std::env::current_dir().context("the current directory")?;
    let paths = Paths::of(authority).context("herd")?;
    let ground = shepherd_claim::Ground {
        paths: &paths,
        herdr: &CliHerdr,
        procs: &process::ProcFs,
        shepherd: authority.shepherd(),
        pane: pane.as_deref(),
        cwd: &cwd,
        sleep: &std::thread::sleep,
    };
    let request = shepherd_claim::Request { split, name };
    let (text, code) = shepherd_claim::claim(&ground, &request)?;
    println!("{text}");
    Ok(code)
}

fn run_herds(authority: &EmbeddedAuthority, settings: Option<PathBuf>) -> Result<i32> {
    let paths = Paths::of(authority).context("herd")?;
    print_herds(own_listing(authority, &paths, settings)?, &paths)
}

/// `herds` of `own`'s herds and the ones followed on `url`, as one listing by name.
fn herds_of_both(own: &EmbeddedAuthority, settings: Option<PathBuf>, url: &str) -> Result<i32> {
    let paths = Paths::of(own).context("herd")?;
    let mut listing = own_listing(own, &paths, settings)?;
    match followed_listing(url) {
        Ok(theirs) => {
            // An authority that is down leaves nothing here stale when it has no herd here.
            if !theirs.herds.is_empty() {
                listing.code = listing.code.max(theirs.code);
            }
            listing.herds.extend(theirs.herds);
            listing.herds.sort_by(|(a, _), (b, _)| a.cmp(b));
        }
        Err(e) => {
            eprintln!("loopherd herds: {e:#}");
            listing.code = 1;
        }
    }
    print_herds(listing, &paths)
}

fn own_listing(
    authority: &EmbeddedAuthority,
    paths: &Paths,
    settings: Option<PathBuf>,
) -> Result<herd::Listing> {
    let settings = match settings {
        Some(settings) => settings,
        None => install_hook::default_settings()?,
    };
    let holder = |name: &str| {
        let record = authority.shepherd();
        shepherd_claim::holder(&CliHerdr, &process::ProcFs, record, name, None)
    };
    let kinds = sharing::Kinds::read_for(authority);
    let kind = |herd: &str| kinds.as_ref()?.of(herd);
    let mut listing = herd::listing(paths, authority.paused(), &settings, &holder, &kind)?;
    listing
        .notes
        .extend(kinds.as_ref().and_then(|kinds| kinds.problem()));
    Ok(listing)
}

fn print_herds(listing: herd::Listing, paths: &Paths) -> Result<i32> {
    let (none, code) = (listing.herds.is_empty(), listing.code);
    let mut lines = listing.lines();
    if none {
        lines.push(herd::no_herds(paths));
    }
    println!("{}", lines.join("\n"));
    Ok(code)
}

fn inherited_workspace(ledger: &dyn Ledger) -> Result<Option<String>> {
    let env = std::env::var("HERDR_WORKSPACE_ID")
        .ok()
        .filter(|v| !v.is_empty());
    Ok(spawn::inherited_workspace(
        &ledger.entries().context("ledger")?,
        own_pane().as_deref(),
        &own_lineage(),
        socket_from_env().as_deref(),
        ledger.host(),
        env,
    ))
}

#[cfg(test)]
mod tests {
    /// Set in the child of [`serve_exits_with_an_error_naming_what_killed_its_host_loop`].
    const DYING_SERVE: &str = "LOOPHERD_TEST_DYING_SERVE";

    /// Not a test of its own: in that child, `serve` on a log whose request runner
    /// panics, exiting as `loopherd` does.
    #[test]
    fn a_watch_asks_a_remote_authority_only_for_shared_herds_as_soon_as_one_is_shared() {
        let dir = tempfile::tempdir().unwrap();
        let people = crate::test_fakes::cloud_people();
        let _remote = crate::test_fakes::RemoteAuthority::hosting(dir.path(), people, "p-olive");
        let url = serve::paired_url(dir.path()).unwrap();
        let config = |shared: &str| {
            let text = format!("authority = \"{url}\"\n{shared}");
            std::fs::write(dir.path().join("config.toml"), text).unwrap();
            let own = super::own_herds(dir.path(), dir.path());
            own_route(dir.path(), dir.path(), &own).unwrap().unwrap()
        };
        let private = config("");
        assert!(private.dir.ends_with("message-claims/own"));
        assert!(
            (private.connect)().is_err(),
            "it reached the remote authority"
        );

        let shares = config("[shared]\nalpha = true\n");
        assert_ne!(shares.dir, private.dir);
        assert!((shares.asks)("alpha") && !(shares.asks)("beta"));
        use crate::shepherd_inbox::Listening;
        let told = ["alpha", "beta"].map(|herd| (shares.shares)(herd));
        assert_eq!(told, [Listening::STARTING, Listening::NO]);
        assert_eq!((private.shares)("alpha"), Listening::NO);
        let local = dir.path().join("authority/local.json");
        std::fs::write(&local, "{}").unwrap();
        let served = (private.shares)("alpha");
        assert_eq!(served, Listening::STARTING, "`serve` ran here");
        std::fs::remove_file(local).unwrap();
        assert_eq!((shares.connect)().unwrap().device, "desk");
        assert!(shares.dir.ends_with("shared"));

        // Following none, on either form, its claims are where they were
        // before any herd was followed, with what another setting left.
        let alone = config("follow = []\n[shared]\nalpha = true\n");
        assert_eq!(alone.left, Some(shares.dir));
        std::fs::write(
            dir.path().join("config.toml"),
            format!("[authority]\nurl = \"{url}\"\n"),
        )
        .unwrap();
        let own = super::own_herds(dir.path(), dir.path());
        let old_form = own_route(dir.path(), dir.path(), &own).unwrap().unwrap();
        assert_eq!((old_form.dir, old_form.left), (alone.dir, alone.left));
    }

    #[test]
    fn a_watch_ends_after_the_notification_being_sent_beside_it_and_before_any_other() {
        use crate::shepherd_inbox::Listening;
        use std::sync::{Arc, mpsc};
        use std::time::Duration;

        let sends = Arc::new(super::Sends::default());
        let (news, again) = (mpsc::channel().1, mpsc::channel().0);
        let watch = super::FollowedWatch {
            news,
            again,
            open: Arc::default(),
            heard: Arc::new(super::Heard(Listening::NO.into())),
            sends: sends.clone(),
            unread: None,
        };
        let (said, told) = mpsc::channel();
        let (finish, finishing) = mpsc::channel::<()>();
        let (sending, first) = (sends.clone(), said.clone());
        std::thread::spawn(move || {
            sending.run(|| {
                first.send("sending").unwrap();
                finishing.recv().unwrap();
                first.send("sent").unwrap();
            });
        });
        let within = |secs| told.recv_timeout(Duration::from_secs(secs));
        assert_eq!(within(60), Ok("sending"));

        let ended = said.clone();
        std::thread::spawn(move || {
            drop(watch);
            ended.send("ended").unwrap();
        });
        assert!(within(1).is_err(), "it ended with one being sent");
        finish.send(()).unwrap();
        assert_eq!([within(60), within(60)], [Ok("sent"), Ok("ended")]);

        std::thread::spawn(move || sends.run(|| said.send("another").unwrap()));
        assert!(within(1).is_err(), "one began after it ended");
    }

    #[test]
    fn dying_serve() {
        use crate::test_fakes::{Half, Panicking};

        if std::env::var_os(DYING_SERVE).is_none() {
            return;
        }
        let paths = super::Paths::from_env().unwrap();
        let listen = vec!["127.0.0.1:0".parse().unwrap()];
        let log = std::sync::Arc::new(Panicking(Half::Runner));
        let serving = std::sync::Arc::new(crate::share::Serving::new(paths.config_dir()));
        let exit = super::finish("authority", super::serve_log(&paths, listen, log, serving));
        std::process::exit(i32::from(exit != std::process::ExitCode::SUCCESS));
    }

    #[test]
    fn serve_exits_with_an_error_naming_what_killed_its_host_loop() {
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        let root = tempfile::tempdir().unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--nocapture", "tests::dying_serve"])
            .env(DYING_SERVE, "1")
            .env("LOOPHERD_CONFIG_DIR", root.path().join("config"))
            .env("XDG_STATE_HOME", root.path().join("state"))
            .env("HOME", root.path())
            .env("CLAUDE_CONFIG_DIR", root.path().join("claude"))
            .env("HERDR_SOCKET_PATH", root.path().join("no-herdr.sock"))
            .env("PATH", root.path())
            .env_remove("HERDR_BIN_PATH")
            .env_remove("HERDR_PANE_ID")
            .env_remove("LOOPHERD_BROKER_OF")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let still_running = child.try_wait().unwrap().is_none();
        let _ = child.kill();
        let out = child.wait_with_output().unwrap();
        let said = String::from_utf8_lossy(&out.stderr);

        assert!(!still_running, "still serving: {said}");
        assert_eq!(out.status.code(), Some(1), "{said}");
        assert!(said.contains("serving herd logs on 127.0.0.1:"), "{said}");
        let last = said.lines().last().unwrap_or_default();
        assert_eq!(
            last,
            "loopherd authority: run requests and publish the herds: \
             the host loop panicked: the log broke"
        );
    }

    #[test]
    fn parsing_the_command_line_fits_in_half_the_stack() {
        use clap::Parser;

        std::thread::Builder::new()
            .stack_size(super::STACK / 2)
            .spawn(|| super::Cli::try_parse_from(["loopherd", "min-herdr"]).is_ok())
            .unwrap()
            .join()
            .map(|parsed| assert!(parsed))
            .unwrap();
    }

    #[test]
    fn a_handoff_is_the_leads_then_a_recorded_shepherds_then_the_members_then_a_named_shepherds() {
        use super::HandoffOf::{Member, Shepherd};
        let s = |t: &str| Some(t.to_string());
        let of = |lead, recorded, member, named: Option<String>| {
            super::handoff_of(lead, recorded, || Ok(member), || named).unwrap()
        };

        assert_eq!(
            of(s("lead-h"), s("shepherd"), None, None),
            Some(Member("lead-h".into()))
        );
        let recorded = of(None, s("shepherd-caelum"), s("lh-1"), None);
        assert_eq!(recorded, Some(Shepherd("shepherd-caelum".into())));
        let member = of(None, None, s("lh-1"), s("shepherd-caelum"));
        assert_eq!(member, Some(Member("lh-1".into())));
        let named = of(None, None, None, s("shepherd-caelum"));
        assert_eq!(named, Some(Shepherd("shepherd-caelum".into())));
        assert_eq!(of(None, None, None, None), None);
    }

    #[test]
    fn an_unreadable_ledger_fails_only_a_handoff_that_may_be_a_members() {
        use super::HandoffOf::{Member, Shepherd};
        let of = |lead: Option<&str>, recorded: Option<&str>| {
            let unread = || anyhow::bail!("ledger unread");
            super::handoff_of(
                lead.map(Into::into),
                recorded.map(Into::into),
                unread,
                || Some("shepherd-wise".into()),
            )
        };

        let lead = of(Some("lead-h"), None).unwrap();
        assert_eq!(lead, Some(Member("lead-h".into())));
        let recorded = of(None, Some("shepherd-caelum")).unwrap();
        assert_eq!(recorded, Some(Shepherd("shepherd-caelum".into())));
        assert_eq!(of(None, None).unwrap_err().to_string(), "ledger unread");
    }

    /// Whether feed finds where to reserve on a machine whose `config.toml` is `text`.
    fn reserves_through(text: &str, state: Option<PathBuf>) -> Result<bool> {
        let config = tempfile::tempdir().unwrap();
        std::fs::write(config.path().join("config.toml"), text).unwrap();
        Ok(super::reserver_in(config.path().into(), state)?.is_some())
    }

    #[test]
    fn feed_knows_where_to_reserve_whatever_the_authority_setting_says() {
        let label = "host = \"desk\"\n";
        for setting in [
            "",
            "authority = \"embedded\"\n",
            "[authority]\nlisten = [\"127.0.0.1:7443\"]\n",
            "[authority]\nurl = \"https://cloud.example\"\n",
            "authority = \"https://desk.example:7443\"\n",
        ] {
            let through = reserves_through(&format!("{label}{setting}"), Some("/state".into()));
            assert!(through.unwrap(), "{setting}");
        }
    }

    #[test]
    fn feed_fails_rather_than_reserving_nowhere_when_it_cant_tell_where() {
        let serves = "host = \"desk\"\n[authority]\nlisten = [\"127.0.0.1:7443\"]\n";
        for (text, state) in [("authority = 7\n", Some("/state".into())), (serves, None)] {
            let error = reserves_through(text, state).unwrap_err();

            assert!(
                format!("{error:#}").starts_with("feed can't tell where to reserve names"),
                "{error:#}"
            );
        }
    }

    #[test]
    fn restart_wait_for_a_shepherds_name_waits_on_that_shepherds_record() {
        let dir = tempfile::tempdir().unwrap();
        let authority = EmbeddedAuthority::at(dir.path());
        let waits_as = |name: &str| {
            super::shepherd_waiting(&authority, name).map(|s| s.shepherd().name().to_string())
        };

        assert_eq!(
            waits_as("shepherd-caelum").as_deref(),
            Some("shepherd-caelum")
        );
        assert_eq!(waits_as("shepherd").as_deref(), Some("shepherd"));
        assert_eq!(waits_as("lh-1"), None);
        assert_eq!(waits_as("shepherd-Not_A_Key"), None);
    }

    #[test]
    fn restart_self_from_a_named_shepherds_pane_arms_and_notifies_as_that_shepherd() {
        let dir = tempfile::tempdir().unwrap();
        let authority = EmbeddedAuthority::at(dir.path());
        let place = |pane: &str| shepherd_resume::Place {
            pane: pane.into(),
            socket: "/run/herdr.sock".into(),
            process: ledger::Process {
                pid: 40,
                start: 400,
            },
        };
        let at = SystemTime::UNIX_EPOCH;
        let record = |name: &str, pane: &str| {
            let shepherd = authority.as_shepherd(name);
            shepherd
                .shepherd()
                .record(&place(pane), None, "s1", at)
                .unwrap();
        };
        record("shepherd", "w1:p1");
        record("shepherd-caelum", "w2:p1");
        let at_pane = |pane: &str| {
            super::shepherd_at(&authority, &place(pane)).map(|s| s.shepherd().name().to_string())
        };

        assert_eq!(at_pane("w2:p1").as_deref(), Some("shepherd-caelum"));
        assert_eq!(at_pane("w1:p1").as_deref(), Some("shepherd"));
        assert_eq!(at_pane("w3:p1"), None);
        let notified = |pane: &str| {
            let shepherd = super::shepherd_at(&authority, &place(pane)).unwrap();
            super::self_restart_notice(&shepherd, "armed").member
        };
        assert_eq!(notified("w2:p1"), "shepherd-caelum");
        assert_eq!(notified("w1:p1"), "shepherd");
    }

    use super::*;
    use std::collections::BTreeSet;

    /// The `run_*` names that follow `marker` in `text` and pass `keep`.
    fn run_names(text: &str, marker: &str, keep: impl Fn(&str) -> bool) -> BTreeSet<String> {
        text.split(marker)
            .skip(1)
            .filter(|rest| keep(rest))
            .filter_map(|rest| {
                rest.split(|c: char| !(c.is_alphanumeric() || c == '_'))
                    .next()
            })
            .map(|name| format!("run_{name}"))
            .collect()
    }

    /// The `run_*` commands whose signature, up to its body, passes `keep`.
    fn commands_whose_signature(keep: impl Fn(&str) -> bool) -> BTreeSet<String> {
        let (code, _) = include_str!("main.rs").split_once("mod tests {").unwrap();
        run_names(code, "fn run_", |rest| {
            rest.split_once('{')
                .is_some_and(|(signature, _)| keep(signature))
        })
    }

    /// D277's host-only section, split into its intro and its bullets.
    fn d277_host_only() -> (&'static str, &'static str) {
        let decision = include_str!("../docs/decisions/D277.md");
        let (_, section) = decision.split_once("## Host-only commands").unwrap();
        let section = section.split("\n## ").next().unwrap();
        section.split_once("\n- ").unwrap()
    }

    #[test]
    fn the_host_only_commands_d277_lists_are_the_ones_taking_an_embedded_authority() {
        let taking_embedded = commands_whose_signature(|s| s.contains("EmbeddedAuthority"));
        let listed = run_names(d277_host_only().1, "`run_", |_| true);
        assert_eq!(listed, taking_embedded);
    }

    #[test]
    fn the_commands_d277_names_as_taking_an_authority_are_the_ones_whose_signature_does() {
        let taking_authority = commands_whose_signature(|s| {
            s.split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .any(|word| word == "Authority")
        });
        let named = run_names(d277_host_only().0, "`run_", |_| true);
        assert_eq!(named, taking_authority);
    }

    #[test]
    fn each_os_opens_a_link_with_its_own_opener_keeping_the_url_whole() {
        let url = "https://github.com/o/r/pull/7?a=1&b=2";
        let cases: [(&str, &str, &[&str]); 3] = [
            ("macos", "open", &[url]),
            ("linux", "xdg-open", &[url]),
            ("windows", "rundll32", &["url.dll,FileProtocolHandler", url]),
        ];
        for (os, program, args) in cases {
            let (got_program, got_args) = browser_opener(os, url).unwrap();
            assert_eq!((got_program, got_args.as_slice()), (program, args), "{os}");
        }
    }

    #[test]
    fn no_os_opens_a_link_that_is_not_http_or_https() {
        let refused = [
            "file:///C:/Users/me/setup.exe",
            r"C:\Users\me\setup.exe",
            "/usr/bin/xterm",
            "javascript:alert(1)",
        ];
        for os in ["macos", "linux", "windows"] {
            for url in refused {
                let err = browser_opener(os, url).unwrap_err();
                assert!(format!("{err:#}").contains(url), "{os}: {err:#}");
            }
            assert!(
                browser_opener(os, "http://example.com/pull/1").is_ok(),
                "{os}"
            );
            assert!(
                browser_opener(os, "HTTPS://github.com/o/r/pull/7").is_ok(),
                "{os}"
            );
        }
    }

    #[test]
    fn no_os_opens_a_link_holding_whitespace_a_quote_or_a_control_character() {
        let refused = [
            r#"https://x\" C:\Windows\System32\calc.exe"#,
            r#"https://github.com/o/r/pull/7"x"#,
            "https://github.com/o/r/pull/7 extra",
            "https://github.com/o/r/pull/7\textra",
            "https://github.com/o/r/pull/7\n",
            "https://github.com/o/r/pull/7\u{7f}",
            "https://github.com/o/r/pull/7\u{a0}",
        ];
        for os in ["macos", "linux", "windows"] {
            for url in refused {
                let err = browser_opener(os, url).unwrap_err();
                assert!(
                    format!("{err:#}").contains(&format!("{url:?}")),
                    "{os}: {url:?}: {err:#}"
                );
            }
        }
    }

    #[test]
    #[cfg(unix)]
    fn only_a_view_stopped_by_sighup_or_sigterm_keeps_its_record() {
        let exit = |code: Option<i32>| code.ok_or_else(|| anyhow!("herdr reader thread stopped"));
        let cases = [
            (Some(0), false),
            (Some(128 + libc::SIGHUP), true),
            (Some(128 + libc::SIGTERM), true),
            (None, false),
        ];
        for (code, kept) in cases {
            let mut forgot = false;
            let ran = run_recorded(|| exit(code), || forgot = true);
            assert_eq!(!forgot, kept, "{ran:?}");
            let shown = |ran: Result<i32>| ran.map_err(|e| format!("{e:#}"));
            assert_eq!(shown(ran), shown(exit(code)));
        }
    }

    #[test]
    fn a_view_that_panics_forgets_its_record_then_panics_on() {
        let forgot = std::cell::Cell::new(false);
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_recorded(|| panic!("boom"), || forgot.set(true))
        }))
        .unwrap_err();
        assert_eq!(panic.downcast_ref::<&str>(), Some(&"boom"));
        assert!(forgot.get());
    }

    #[test]
    fn merges_are_looked_up_only_while_notify_sends_merge_alerts() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        let gh = github::fake::FakeMerges::new(dir.path(), vec![]);
        for (notify, looks) in [
            ("", false),
            ("[notify]\nenabled = false\n", false),
            (
                "[notify]\nenabled = true\nkinds = ['question', 'blocked']\n",
                false,
            ),
            ("[notify]\nenabled = true\nkinds = ['merge_alert']\n", true),
            ("[notify]\nenabled = true\n", true),
        ] {
            std::fs::write(&config, notify).unwrap();

            assert_eq!(merge_lookups(&config, &gh).is_some(), looks, "{notify}");
        }
    }

    #[test]
    fn tell_takes_text_that_starts_with_a_hyphen() {
        for text in ["- fix the test", "--text"] {
            let cli = Cli::try_parse_from(["loopherd", "tell", "lh-1", text]).unwrap();
            let Some(Command::Tell {
                name, text: sent, ..
            }) = cli.command
            else {
                panic!("not a tell: {text}");
            };
            assert_eq!((name.as_str(), sent.as_deref()), ("lh-1", Some(text)));
        }
        let cli = Cli::try_parse_from(["loopherd", "tell", "lh-1", "--text-file", "m.md"]).unwrap();
        let Some(Command::Tell {
            text, text_file, ..
        }) = cli.command
        else {
            panic!("not a tell");
        };
        assert_eq!((text, text_file), (None, Some(PathBuf::from("m.md"))));
    }

    #[test]
    fn tell_sends_a_flag_name_as_text_after_a_double_dash() {
        for flag in ["--help", "-h", "--text-file"] {
            let cli = Cli::try_parse_from(["loopherd", "tell", "lh-1", "--", flag]).unwrap();
            let Some(Command::Tell { text, .. }) = cli.command else {
                panic!("not a tell: {flag}");
            };
            assert_eq!(text.as_deref(), Some(flag));
        }
    }

    #[test]
    #[cfg(unix)]
    fn a_feeds_own_process_is_live_by_its_pid_and_start_time() {
        let owner = own_process().unwrap();
        assert_eq!(owner.pid, std::process::id());
        assert_eq!(process::live(&process::ProcFs, Some(owner)), Some(owner));
    }

    #[test]
    #[cfg(target_os = "linux")] // /proc
    fn a_child_another_thread_starts_while_a_waiter_spawns_never_holds_its_claim() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = tempfile::tempdir().unwrap();
        // /proc's fd links give resolved paths, so a TMPDIR through a symlink must match them.
        let root = dir.path().canonicalize().unwrap();
        let claims: Vec<_> = (0..30)
            .map(|n| root.join(format!("w{n}.waiter.lock")))
            .collect();
        let spawning = AtomicBool::new(true);
        let bystanders = std::thread::scope(|scope| {
            let forker = scope.spawn(|| {
                let (mut started, writer) = std::io::pipe().unwrap();
                let mut children = vec![];
                while spawning.load(Ordering::SeqCst) && children.len() < 400 {
                    children.push(
                        std::process::Command::new("sh")
                            .args(["-c", "printf .; exec sleep 5"])
                            .stdout(writer.try_clone().unwrap())
                            .spawn()
                            .unwrap(),
                    );
                }
                drop(writer);
                // spawn returns once exec replaces the child's memory, before the
                // kernel closes its close-on-exec descriptors; a byte means that's done.
                let mut bytes = vec![0; children.len()];
                std::io::Read::read_exact(&mut started, &mut bytes).unwrap();
                children
            });
            for claim in &claims {
                let file = std::fs::File::create(claim).unwrap();
                let waiter = lock::Lock::try_take(file).unwrap().unwrap();
                // The waiter is this test binary, which runs no test named "restart-wait".
                let started = broker::Waiter::Restart {
                    name: "no-such-test",
                    clears: None,
                };
                spawn_waiter(started, waiter).unwrap();
            }
            spawning.store(false, Ordering::SeqCst);
            forker.join().unwrap()
        });
        let holding: Vec<u32> = bystanders
            .iter()
            .map(std::process::Child::id)
            .filter(|pid| {
                std::fs::read_dir(format!("/proc/{pid}/fd")).is_ok_and(|fds| {
                    fds.filter_map(Result::ok).any(|fd| {
                        std::fs::read_link(fd.path()).is_ok_and(|target| claims.contains(&target))
                    })
                })
            })
            .collect();
        for mut child in bystanders {
            let _ = child.kill();
            let _ = child.wait();
        }
        assert_eq!(holding, Vec::<u32>::new(), "bystanders inherited a claim");
    }

    fn refused_by(kind: std::io::ErrorKind) -> anyhow::Error {
        anyhow::Error::from(std::io::Error::from(kind)).context("write /x/SKILL.md")
    }

    /// Herds `cards` and `docs` are the default shepherd's, `wise` is
    /// `shepherd-caelum`'s, `broken`'s file can't be read, and member `lh-1` runs in `w1:p2`.
    fn joined_herds(root: &Path) -> EmbeddedAuthority {
        let mut authority = EmbeddedAuthority::at(root);
        std::fs::create_dir_all(root.join("herds")).unwrap();
        for (herd, text) in [
            ("broken", "shepherd = \n"),
            ("cards", "repo = \"/src/cards\"\n"),
            ("docs", "repo = \"/src/docs\"\n"),
            ("wise", "repo = \"/src/wise\"\nshepherd = \"caelum\"\n"),
        ] {
            std::fs::write(root.join(format!("herds/{herd}.toml")), text).unwrap();
        }
        let member = serde_json::json!({
            "name": "lh-1", "pane_id": "w1:p2", "session_id": null, "repo": "/src/cards",
            "worktree": null, "workspace": "w1", "prompt": null, "prompt_sent": true,
            "created": "2026-12-21T10:00:00Z", "herd": "cards",
        });
        let member = serde_json::from_value(member).unwrap();
        authority.ledger_mut().record(member).unwrap();
        authority
    }

    /// What [`joined_shepherd`] claims for from `pane`, which herdr calls `agent`, in `watched`.
    fn claims_for(pane: &str, agent: Option<&str>, watched: &[&str]) -> Option<(String, String)> {
        claims_told(None, pane, agent, watched).unwrap()
    }

    /// [`claims_for`] by a watch `told` whose it is.
    fn claims_told(
        told: Option<&str>,
        pane: &str,
        agent: Option<&str>,
        watched: &[&str],
    ) -> Result<Option<(String, String)>> {
        let dir = tempfile::tempdir().unwrap();
        let authority = joined_herds(dir.path());
        let herdr =
            herdr::fake::FakeHerdr::new(&[("w1", "main")]).with_live_agent(agent, None, pane);
        let session = Session {
            herdr: &herdr,
            procs: &process::FakeProcs::default(),
            pane: Some(pane.into()),
            lineage: vec![],
            socket: None,
            cwd: Some("/elsewhere".into()),
        };
        let watched: Vec<String> = watched.iter().map(|h| h.to_string()).collect();
        let found = joined_shepherd(&session, &authority, &watched, told)?;
        Ok(found.map(|(name, herds)| (name, herds.join(" "))))
    }

    #[test]
    fn a_watch_begun_anew_claims_as_the_shepherd_it_was_told() {
        let told = Some("shepherd");
        assert!(claims_told(None, "w1:p1", None, &[]).is_err());
        let claimed = claims_told(told, "w1:p1", None, &[]).unwrap();
        assert_eq!(claimed, Some(("shepherd".into(), "cards docs".into())));
        assert_eq!(claims_told(told, "w1:p2", None, &[]).unwrap(), None);
    }

    #[test]
    fn a_joined_machine_claims_only_for_herds_whose_shepherd_key_names_this_shepherd() {
        let claims = |name: &str, herds: &str| Some((name.to_string(), herds.to_string()));
        assert_eq!(
            claims_for("w1:p1", Some("shepherd"), &[]),
            claims("shepherd", "cards docs")
        );
        assert_eq!(
            claims_for("w1:p1", Some("shepherd-caelum"), &[]),
            claims("shepherd-caelum", "wise")
        );
        assert_eq!(
            claims_for("w1:p1", Some("shepherd"), &["docs", "wise"]),
            claims("shepherd", "docs")
        );
    }

    #[test]
    fn a_members_pane_on_a_joined_machine_claims_no_phone_message() {
        assert_eq!(claims_for("w1:p2", None, &[]), None);
        assert_eq!(claims_for("w1:p2", Some("shepherd"), &["cards"]), None);
    }

    #[test]
    fn a_read_only_file_system_hints_a_bare_install() {
        let err = hint_a_bare_install(refused_by(std::io::ErrorKind::ReadOnlyFilesystem), false);
        assert!(
            format!("{err:#}").ends_with(
                "; if this runs inside a lead's sandbox, run `scripts/install` bare, as its own Bash call"
            ),
            "{err:#}"
        );
    }

    #[test]
    fn a_refused_remove_hints_a_bare_install_remove() {
        let err = hint_a_bare_install(refused_by(std::io::ErrorKind::ReadOnlyFilesystem), true);
        assert!(
            format!("{err:#}").ends_with(
                "; if this runs inside a lead's sandbox, run `scripts/install --remove` bare, as its own Bash call"
            ),
            "{err:#}"
        );
    }

    #[test]
    fn an_error_no_sandbox_causes_gets_no_hint() {
        let err = hint_a_bare_install(refused_by(std::io::ErrorKind::NotFound), false);
        assert!(!format!("{err:#}").contains("sandbox"), "{err:#}");
    }
}
