//! A lead's broker (D98): one process per lead, outside its sandbox, that
//! carries out the lead's herdr-touching operations within its herd's reach.
//!
//! The lead writes requests to its own folder in the state dir; the broker
//! answers in the config dir, which the lead can read but not write.
//!
//! A test hook: with `LOOPHERD_BROKER_LEASH_PID` naming a pid, the broker
//! stops as on retirement once that process is gone, so a killed test's
//! brokers don't serve on. A leashed broker never has gh renew a token (D512).
//! Production never sets it.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
#[cfg(unix)]
use std::ffi::{CStr, CString};
use std::fs::OpenOptions;
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::authority::{Authority, Gates, Handoffs, Locks, Paused, ShepherdRecord};
use crate::away::{Away, HostedHerd, Wait};
use crate::context::SHEPHERD;
use crate::feed::{FeedRequest, ForLead, run_after_merge};
use crate::github::PullRequests;
use crate::herd::{AddRequest, Paths};
use crate::herdr::Herdr;
use crate::host_loop::requests::{self, Done};
use crate::ledger::{Ledger, Process};
use crate::lock::Lock;
#[cfg(windows)]
use crate::process::alive;
use crate::process::{self, Procs};
use crate::report::{Body, Kind, Mailboxes};
use crate::restart::RestartRequest;
use crate::sandbox::{self, Guard};
use crate::spawn::validate_name;
use crate::tool_hook;

/// An operation a lead asks its broker for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Op {
    Tell {
        name: String,
        text: String,
    },
    Feed {
        herd: String,
        dry_run: bool,
        ready_timeout_secs: u64,
    },
    Add {
        herd: String,
        template: String,
        params: Vec<String>,
        /// Refused from a lead: a worker's command line comes only from its herd file.
        claude_args: Vec<String>,
        dry_run: bool,
        ready_timeout_secs: u64,
        /// Leaves focus where it is after starting an attended member.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        no_focus: bool,
        /// The machine to start the member on, when that isn't this one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<String>,
    },
    Prompt {
        name: String,
        force: bool,
    },
    Restart {
        name: String,
        force: bool,
        /// Skips the `/clear`, for a pane a timed-out restart already cleared.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        resume_only: bool,
    },
    /// The lead restarting itself once its turn after its handoff ends.
    RestartSelf,
    Retire {
        name: String,
        close: bool,
        force: bool,
        /// A tab the human confirms is the member's, which `close` closes even where retire would keep it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tab: Option<String>,
    },
    Release {
        name: String,
        keep_branch: bool,
        drop_branch: bool,
    },
    /// The lead's own report, written to its mailbox; a question also
    /// labels its pane.
    Report {
        kind: Kind,
        text: String,
    },
    /// `loopherd status`; a lead sees its own herd alone.
    Status {
        all: bool,
        /// Refused from a lead: strays are herdr's agents outside every herd.
        strays: bool,
        json: bool,
        color: bool,
    },
    /// A member's last `lines` lines of output.
    Read {
        name: String,
        lines: usize,
    },
    /// The herd file's `[lead] gate` commands, run on a commit pushed to
    /// origin, merged with origin's default branch.
    Gate {
        rev: String,
        /// A branch of origin's to merge instead of its default, as a stacked PR's base.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base: Option<String>,
    },
    /// A joined machine's `loopherd herd get`, answered by the herd's host.
    HerdGet {
        herd: String,
        key: String,
    },
    /// Starts a land waiter for PR `pr` at head `sha` and answers at once (D270).
    Land {
        pr: u64,
        sha: String,
    },
}

/// What an operation acts on, for the broker's reach rule.
enum Reach<'a> {
    Member(&'a str),
    /// A member, retired or not: retire --close reruns and release needs one retired.
    AnyMember(&'a str),
    Herd(&'a str),
    /// The lead itself, found by its pane.
    Lead,
}

/// Who runs an operation and what it runs against.
pub struct Ctx<'a> {
    pub herdr: &'a dyn Herdr,
    pub ledger: &'a mut dyn Ledger,
    pub shepherd: &'a dyn ShepherdRecord,
    pub mailboxes: &'a dyn Mailboxes,
    pub handoffs: &'a dyn Handoffs,
    pub paused: &'a dyn Paused,
    pub locks: &'a dyn Locks,
    pub gates: &'a dyn Gates,
    pub paths: &'a Paths,
    pub procs: &'a dyn Procs,
    pub claude_dir: Option<PathBuf>,
    pub caller: Caller,
    pub live: LiveSession,
    pub backgrounded: Backgrounded,
    pub spawn_waiter: SpawnWaiter,
    pub prs: &'a dyn PullRequests,
    /// Where a leaving member's Git LFS locks are freed (D299).
    pub lfs: &'a dyn crate::lfs_lock::LockServers,
    /// How this machine reaches the hosts of members on other machines; `None` refuses them.
    pub elsewhere: Option<&'a dyn Elsewhere>,
    /// Where a feed reserves each name before it spawns; `None` on a herd with no authority.
    pub reserve: Option<&'a dyn crate::feed::Reserve>,
}

/// A lead's step on a member whose host is disconnected waits for it (D328 item 8).
pub const WAITING_EXIT: i32 = 6;

/// While `host` is disconnected, records in `herd`'s log that `step` for
/// `member` waits for it and returns the line saying so; once it's back,
/// clears any such wait and returns `None`, so the step goes ahead.
fn wait_for_host(
    elsewhere: &dyn Elsewhere,
    herd: &str,
    member: &str,
    host: &str,
    step: &str,
) -> Result<Option<String>> {
    let away = elsewhere.away(herd)?;
    let Some(since) = away.disconnected_since(host) else {
        if away.waiting(member).is_some() {
            elsewhere.set_waiting(herd, member, None)?;
        }
        return Ok(None);
    };
    let wait = Wait {
        step: step.into(),
        host: host.into(),
    };
    if away.waiting(member) != Some(&wait) {
        elsewhere.set_waiting(herd, member, Some(&wait))?;
    }
    let line = crate::away::waiting_line(step, member, host, since);
    Ok(Some(format!("{line}; try it again on a later pass")))
}

/// A reservation in `herd`'s log with no member recorded for it since.
#[derive(Debug, Clone, PartialEq)]
pub struct Unrecorded {
    pub herd: String,
    pub host: String,
    pub clearing: Clearing,
}

impl Unrecorded {
    /// Why this reservation of `name` was left, and what to do about it;
    /// nothing for one that was cleared.
    fn kept(&self, name: &str) -> Option<String> {
        let host = &self.host;
        match &self.clearing {
            Clearing::Cleared => None,
            Clearing::Live => Some(format!(
                "{host} reserved {name} less than 30 minutes ago, so it may be starting it; \
                 release it after that"
            )),
            Clearing::StillLive => Some(format!(
                "the authority still counts {host}'s reservation of {name} in {} live by its own \
                 clock, so {host} may be starting it; check this machine's clock against the \
                 authority's, then release it again once 30 minutes have passed there",
                self.herd
            )),
            Clearing::DatedAhead(at) => Some(format!(
                "{host}'s reservation of {name} is dated {at}, which is still to come, so a \
                 machine's clock is wrong and {host} may be starting it; check the clocks on this \
                 machine, {host} and the authority, then release it again; if they are right and \
                 it isn't running there, `loopherd add` starts it"
            )),
        }
    }
}

/// What became of a reservation `release` found.
#[derive(Debug, Clone, PartialEq)]
pub enum Clearing {
    Cleared,
    /// Left, as its host may still be starting the member.
    Live,
    /// Left, as it is dated this time, still to come, so its age can't be told.
    DatedAhead(String),
    /// Left, as the authority refused to clear it: by its clock, unlike this
    /// machine's, the host may still be starting the member.
    StillLive,
}

/// Has the machine that hosts a member run a request for it, through the
/// authority this machine serves or joined.
pub trait Elsewhere {
    /// This machine's host label.
    fn label(&self) -> &str;
    /// Whether this machine serves the authority, rather than reaching a remote one.
    fn serves(&self) -> bool;
    /// Whether this machine is joined to its authority, where `retire`,
    /// `release` and `restart` steer its own members alone.
    fn joined(&self) -> bool {
        false
    }
    /// Has `host` run `request` in `herd`, waiting up to `wait` for its answer.
    fn send(
        &self,
        herd: &str,
        host: &str,
        request: &requests::Request,
        wait: Duration,
    ) -> Result<Done>;
    /// What `herd`'s host answers for `key` of its herd file, on a machine
    /// joined to its authority; `warn` takes lines for the lead (D482).
    fn herd_get(&self, herd: &str, _key: &str, _warn: &mut dyn FnMut(&str)) -> Result<Done> {
        bail!("refused: this machine holds herd {herd}'s file itself")
    }
    /// What `herd`'s log holds of its members' hosts and the steps waiting for them.
    fn away(&self, _herd: &str) -> Result<Away> {
        Ok(Away::default())
    }
    /// The herds other devices publish to the authority this machine serves.
    fn hosted_elsewhere(&self) -> Result<Vec<HostedHerd>> {
        Ok(vec![])
    }
    /// Records in `herd`'s log that `wait` holds a step for `member`; `None` clears it.
    fn set_waiting(&self, _herd: &str, _member: &str, _wait: Option<&Wait>) -> Result<()> {
        Ok(())
    }
    /// Ends the reservations of `member` that no machine can still be
    /// starting it under, and returns every one found.
    fn clear_reservations(&self, _member: &str) -> Result<Vec<Unrecorded>> {
        Ok(vec![])
    }
}

/// The session a Claude session lives on in, after any continuations.
pub type LiveSession = fn(&str) -> String;

/// The short id of the background session holding a session, if `claude
/// agents`, run from its member's repo, lists one (D398).
pub type Backgrounded = fn(&str, &Path) -> Option<String>;

/// A detached waiter a broker or the shepherd starts.
#[derive(Debug, Clone, Copy)]
pub enum Waiter<'a> {
    /// `restart-wait` for the member or shepherd named, with a member's
    /// [`Scheduled::clears`](crate::restart::Scheduled::clears).
    Restart { name: &'a str, clears: Option<u64> },
    /// `land-wait` for a lead's land of a PR.
    Land {
        lead: &'a str,
        pr: u64,
        sha: &'a str,
    },
}

/// Starts a waiter, handing it the claim it holds.
pub type SpawnWaiter = fn(Waiter, Lock) -> Result<()>;

/// Where an operation runs: loopherd's own pane and process, or, in a
/// broker, the pane of the lead it serves.
pub struct Caller {
    pub pane: Option<String>,
    pub socket: Option<PathBuf>,
    pub lineage: Vec<Process>,
    /// `$HERDR_WORKSPACE_ID`, or in a broker its lead's.
    pub workspace: Option<String>,
    pub process: Process,
    /// The lead a broker serves.
    pub lead: Option<ForLead>,
    /// When the broker's request was made; `None` run directly.
    pub requested: Option<SystemTime>,
    /// Whose request `serve` runs this for; `None` is the host's own person.
    pub requester: Option<crate::requester::Asker>,
}

/// Takes an operation's output as it is made.
pub trait Sink {
    fn out(&mut self, text: &str);
    fn err(&mut self, text: &str);
}

impl Op {
    fn command(&self) -> &'static str {
        match self {
            Op::Tell { .. } => "tell",
            Op::Feed { .. } => "feed",
            Op::Add { .. } => "add",
            Op::Prompt { .. } => "prompt",
            Op::Restart { .. } => "restart",
            Op::RestartSelf => "restart --self",
            Op::Retire { .. } => "retire",
            Op::Release { .. } => "release",
            Op::Report { .. } => "report",
            Op::Status { .. } => "status",
            Op::Read { .. } => "read",
            Op::Gate { .. } => "gate",
            Op::HerdGet { .. } => "herd get",
            Op::Land { .. } => "land",
        }
    }

    fn reach(&self) -> Reach<'_> {
        match self {
            Op::Tell { name, .. }
            | Op::Prompt { name, .. }
            | Op::Restart { name, .. }
            | Op::Read { name, .. } => Reach::Member(name),
            Op::Feed { herd, .. } | Op::Add { herd, .. } | Op::HerdGet { herd, .. } => {
                Reach::Herd(herd)
            }
            // Status reads the herd the launch record names, never one a request does.
            Op::RestartSelf
            | Op::Report { .. }
            | Op::Status { .. }
            | Op::Gate { .. }
            | Op::Land { .. } => Reach::Lead,
            Op::Retire { name, .. } | Op::Release { name, .. } => Reach::AnyMember(name),
        }
    }

    /// Herd changes run one at a time, apart from the quick requests and
    /// from status, whose queue source and backlog may each take a git timeout,
    /// and `herd get`, which may wait 15 seconds on the herd's host.
    fn lane(&self) -> Lane {
        match self {
            Op::Feed { .. }
            | Op::Add { .. }
            | Op::Restart { .. }
            | Op::Retire { .. }
            | Op::Release { .. } => Lane::Herd,
            Op::Tell { .. }
            | Op::Read { .. }
            | Op::Prompt { .. }
            | Op::RestartSelf
            | Op::Report { .. }
            | Op::Land { .. } => Lane::Quick,
            Op::Status { .. } | Op::HerdGet { .. } => Lane::Status,
            Op::Gate { .. } => Lane::Gate,
        }
    }

    /// Why no lead may run this operation as flagged, whichever member it names.
    pub(crate) fn flag_refusal(&self) -> Option<&'static str> {
        match self {
            Op::Restart { force: true, .. } => Some(
                "restart --force skips the checks that a member is finished since its handoff, \
                 so the human forces a restart; restart it once its stop reads finished",
            ),
            Op::Retire { force: true, .. } => Some(
                "retire --force skips the check that a member is finished, so the human forces \
                 a retire; retire it once its stop reads finished",
            ),
            Op::Retire { tab: Some(_), .. } => Some(
                "retire --tab closes a tab retire would keep, so the human confirms it is the \
                 member's and closes it",
            ),
            Op::Release {
                drop_branch: true, ..
            } => Some(
                "release --drop-branch deletes commits not on the base, so the human drops a \
                 branch; release it plain or with --keep-branch",
            ),
            _ => None,
        }
    }

    /// The herd, host and request that carry this operation out on another
    /// machine, for a member that machine hosts or an add placed there;
    /// `None` runs it on this one, labelled `here`.
    fn elsewhere(
        &self,
        ctx: &Ctx,
        here: &str,
    ) -> Result<Option<(String, String, requests::Request)>> {
        if let Op::Add {
            herd,
            template,
            params,
            claude_args,
            dry_run,
            ready_timeout_secs,
            host: Some(host),
            ..
        } = self
            && host != here
        {
            if !claude_args.is_empty() {
                bail!(
                    "refused: an add on {host} takes its command line from the herd file alone; \
                     drop the Claude arguments"
                );
            }
            let request = requests::Request::Add {
                template: template.clone(),
                params: params.clone(),
                dry_run: *dry_run,
                ready_timeout: *ready_timeout_secs,
            };
            return Ok(Some((herd.clone(), host.clone(), request)));
        }
        let lead = || ctx.caller.lead.as_ref().map(|lead| lead.name.clone());
        let (name, request) = match self {
            Op::Tell { name, text } => (
                name,
                requests::Request::Tell {
                    member: name.clone(),
                    text: text.clone(),
                },
            ),
            Op::Retire {
                name, close, force, ..
            } => (
                name,
                requests::Request::Retire {
                    member: name.clone(),
                    close: *close,
                    force: *force,
                    lead: lead(),
                },
            ),
            Op::Release {
                name,
                keep_branch,
                drop_branch,
            } => (
                name,
                requests::Request::Release {
                    member: name.clone(),
                    keep_branch: *keep_branch,
                    drop_branch: *drop_branch,
                    lead: lead(),
                },
            ),
            Op::Restart {
                name,
                force,
                resume_only,
            } => (
                name,
                requests::Request::Restart {
                    member: name.clone(),
                    force: *force,
                    resume_only: *resume_only,
                    lead: lead(),
                },
            ),
            _ => return Ok(None),
        };
        let entries = ctx.ledger.entries()?;
        let Some(record) = entries.get(name) else {
            return Ok(None);
        };
        let Some(host) = record
            .hosted_elsewhere(ctx.ledger.host())
            .filter(|host| *host != here)
        else {
            return Ok(None);
        };
        if let Op::Retire { tab: Some(_), .. } = self {
            bail!("refused: {name} runs on {host}, and --tab names a tab on this machine");
        }
        let herd = record.herd.clone().with_context(|| {
            format!("refused: {name} runs on {host} in no herd, so no request reaches it")
        })?;
        Ok(Some((herd, host.to_string(), request)))
    }

    /// How long to wait for another machine to answer this operation: within
    /// a lead's own wait in its broker, whose lane it holds meanwhile.
    fn elsewhere_wait(&self, ctx: &Ctx) -> Duration {
        let wait = match self {
            Op::Add {
                ready_timeout_secs, ..
            } => ELSEWHERE_WAIT.max(Duration::from_secs(
                (*ready_timeout_secs).min(MAX_READY_TIMEOUT_SECS) + 300,
            )),
            _ => ELSEWHERE_WAIT,
        };
        match &ctx.caller.lead {
            Some(_) => {
                let remote =
                    crate::worktree::remote_timeout().unwrap_or(crate::worktree::REMOTE_TIMEOUT);
                wait.min(
                    self.answer_within(remote)
                        .saturating_sub(Duration::from_secs(10)),
                )
            }
            None => wait,
        }
    }

    /// How long a lead waits for its broker to answer, `remote` being the
    /// broker's git timeout.
    fn answer_within(&self, remote: Duration) -> Duration {
        match self {
            Op::Tell { .. }
            | Op::Prompt { .. }
            | Op::RestartSelf
            | Op::Read { .. }
            | Op::Report { .. }
            | Op::HerdGet { .. }
            | Op::Land { .. } => Duration::from_secs(120),
            // Its queue's source and backlog may each take the git timeout.
            Op::Status { .. } => remote * 2 + Duration::from_secs(120),
            // Its settle timeout, with room for herdr and the member's view.
            Op::Restart { .. } => Duration::from_secs(300),
            Op::Retire { .. } | Op::Release { .. } => origin_wait(remote),
            Op::Gate { .. } => longest_wait(remote),
            // Each member may take its ready timeout, then after_merge its own.
            Op::Feed { .. } => FEED_WITHIN,
            Op::Add {
                ready_timeout_secs, ..
            } => Duration::from_secs((*ready_timeout_secs).min(MAX_READY_TIMEOUT_SECS) + 300),
        }
    }

    /// Carries the operation out, returning its exit code.
    fn carry_out(&self, ctx: &mut Ctx, sink: &mut dyn Sink) -> Result<i32> {
        if let Op::Add { herd, .. } | Op::Feed { herd, .. } = self
            && let Some(refusal) = crate::herd::hosted_elsewhere(&*ctx.paths.definitions, herd)
        {
            sink.err(&refusal);
            return Ok(requests::REFUSED);
        }
        if let (
            Op::Add {
                host: Some(host), ..
            },
            None,
        ) = (self, ctx.elsewhere)
        {
            bail!("refused: --host {host}: this machine has no host label to reach {host} from");
        }
        if let Op::Release {
            name,
            keep_branch: false,
            drop_branch: false,
        } = self
            && ctx.caller.lead.is_none()
            && clear_reservations(ctx, name, sink)?
        {
            return Ok(0);
        }
        let steers = |e: &dyn Elsewhere| {
            !e.joined()
                || !matches!(
                    self,
                    Op::Retire { .. } | Op::Release { .. } | Op::Restart { .. }
                )
        };
        if let Some(elsewhere) = ctx.elsewhere.filter(|e| steers(*e))
            && let Some((herd, host, request)) = self.elsewhere(ctx, elsewhere.label())?
        {
            if matches!(self, Op::Add { .. }) && ctx.caller.lead.is_some() {
                bail!(
                    "refused: a lead adds members on its herd's host alone, where its broker \
                     checks their worktrees; the shepherd may add one on {host}"
                );
            }
            if ctx.caller.lead.is_some()
                && let Op::Tell { name, .. }
                | Op::Retire { name, .. }
                | Op::Release { name, .. }
                | Op::Restart { name, .. } = self
                && let Some(line) = wait_for_host(elsewhere, &herd, name, &host, self.command())?
            {
                sink.err(&line);
                return Ok(WAITING_EXIT);
            }
            let done = elsewhere.send(&herd, &host, &request, self.elsewhere_wait(ctx))?;
            match done.code {
                0 => sink.out(&done.message),
                _ => sink.err(&done.message),
            }
            return Ok(done.code);
        }
        match self {
            Op::Tell { name, text } => {
                let told = crate::tell::tell(ctx.herdr, name, text, crate::tell::WORKING_TIMEOUT)?;
                sink.out(&told);
                Ok(0)
            }
            Op::Feed {
                herd,
                dry_run,
                ready_timeout_secs,
            } => feed(ctx, herd, *dry_run, *ready_timeout_secs, sink),
            Op::Add {
                herd,
                template,
                params,
                claude_args,
                dry_run,
                ready_timeout_secs,
                no_focus,
                ..
            } => {
                let req = AddRequest {
                    herd: herd.clone(),
                    template: template.clone(),
                    params: params.clone(),
                    claude_args: claude_args.clone(),
                    ready_timeout: Duration::from_secs(*ready_timeout_secs),
                    return_pane: ctx.caller.pane.clone(),
                    focus: !no_focus,
                    sandbox: crate::sandbox::probe,
                    requester: ctx.caller.requester.clone(),
                };
                add(ctx, &req, *dry_run, sink)
            }
            Op::Prompt { name, force } => {
                let guard = ctx.guard();
                crate::prompt::prompt(ctx.herdr, ctx.ledger, name, *force, &guard)?;
                sink.out(&format!("prompted {name}"));
                Ok(0)
            }
            Op::Restart {
                name,
                force,
                resume_only,
            } => restart(ctx, name, *force, *resume_only, sink),
            Op::RestartSelf => {
                let caller = &ctx.caller;
                let state = ctx.paths.state.as_path();
                let scheduled = match &caller.lead {
                    Some(lead) => crate::restart::schedule_member(
                        &own_record(ctx.herdr, &*ctx.ledger, &lead.name)?,
                        state,
                        ctx.mailboxes,
                        ctx.handoffs,
                    )?,
                    None => crate::restart::schedule_self(
                        ctx.herdr,
                        &*ctx.ledger,
                        caller.pane.as_deref(),
                        &caller.lineage,
                        state,
                        ctx.mailboxes,
                        ctx.handoffs,
                    )?,
                };
                let waiter = Waiter::Restart {
                    name: &scheduled.name,
                    clears: Some(scheduled.clears),
                };
                (ctx.spawn_waiter)(waiter, scheduled.waiter)?;
                sink.out(&scheduled.message);
                Ok(0)
            }
            Op::Retire {
                name,
                close,
                force,
                tab,
            } => retire(ctx, name, *close, *force, tab.as_deref(), sink),
            Op::Release {
                name,
                keep_branch,
                drop_branch,
            } => release(ctx, name, *keep_branch, *drop_branch, sink),
            Op::Report { kind, text } => report(ctx, *kind, text, sink),
            // The broker refused strays already.
            Op::Status {
                all, json, color, ..
            } => status(ctx, *all, *json, *color, sink),
            Op::Gate { rev, base } => gate(ctx, rev, base.as_deref(), sink),
            Op::Land { pr, sha } => land(ctx, *pr, sha, sink),
            Op::HerdGet { herd, key } => herd_get(ctx, herd, key, sink),
            Op::Read { name, lines } => {
                let read = crate::read::read(ctx.herdr, &*ctx.ledger, name, *lines)?;
                // A reply drops empty output, so an empty screen prints nothing either way.
                let read = read.trim_end_matches('\n');
                if !read.is_empty() {
                    sink.out(read);
                }
                Ok(0)
            }
        }
    }
}

/// A lead's `loopherd status`: its own herd's. The shepherd's runs directly.
fn status(ctx: &mut Ctx, all: bool, json: bool, color: bool, sink: &mut dyn Sink) -> Result<i32> {
    use crate::status::{Format, Queues};
    let herd = &ctx
        .caller
        .lead
        .as_ref()
        .context("only a lead's broker runs status")?
        .herd;
    let format = match json {
        true => Format::Json,
        false => Format::Text { color },
    };
    let pauses = crate::pause::Pauses {
        store: ctx.paused,
        herds: &*ctx.paths.definitions,
    };
    let timeout = crate::worktree::remote_timeout().unwrap_or_else(|e| {
        let default = humantime::format_duration(crate::worktree::REMOTE_TIMEOUT);
        sink.err(&format!(
            "loopherd status: warning: {e:#}; counting tasks with the default {default}"
        ));
        crate::worktree::REMOTE_TIMEOUT
    });
    let queues = Queues {
        paths: ctx.paths,
        timeout,
    };
    let out = crate::status::herd_status(
        ctx.herdr,
        &*ctx.ledger,
        &pauses,
        Some(&queues),
        all,
        format,
        herd,
        Some(&crate::status::Subagents {
            mailboxes: ctx.mailboxes,
            now: SystemTime::now(),
        }),
        &crate::watch::WatchLocks::in_state(&ctx.paths.state),
        &crate::away::read(ctx.elsewhere, &*ctx.ledger, Some(herd)),
        crate::sharing::Kinds::read(ctx.paths.config_dir(), &ctx.paths.state).as_ref(),
    )?;
    if !out.stdout.is_empty() {
        sink.out(out.stdout.trim_end_matches('\n'));
    }
    for line in out.stderr.lines() {
        sink.err(&format!("loopherd status: {line}"));
    }
    Ok(out.code)
}

/// What a report whose awaiting mark failed is warned of.
pub const UNMARKED: &str =
    "the report went out, but it won't show as waiting and no prompt will answer it";

/// A joined machine's `herd get`, which prints and exits as it does outside a lead.
fn herd_get(ctx: &Ctx, herd: &str, key: &str, sink: &mut dyn Sink) -> Result<i32> {
    let elsewhere = ctx
        .elsewhere
        .context("this machine has no host label to reach the herd's host from")?;
    match elsewhere.herd_get(herd, key, &mut |warning| sink.err(warning)) {
        Ok(done) => {
            match done.code {
                0 => sink.out(&done.message),
                _ => sink.err(&done.message),
            }
            Ok(done.code)
        }
        Err(e) => {
            sink.err(&format!("loopherd herd: {e:#}"));
            Ok(1)
        }
    }
}

/// Writes the lead's report to its own mailbox, marks its pane awaiting an
/// answer for a question or gate request, then labels its pane for a
/// question, from the lead's own record; a mark or label that fails only warns.
fn report(ctx: &mut Ctx, kind: Kind, text: &str, sink: &mut dyn Sink) -> Result<i32> {
    let lead = ctx
        .caller
        .lead
        .as_ref()
        .context("only a lead's broker writes its report")?;
    let entry = crate::report::Entry::new(SystemTime::now(), Body::report(kind, text));
    ctx.mailboxes.append(&lead.name, &entry)?;
    let mailboxes = ctx.mailboxes;
    if let Err(e) = crate::awaiting::filed(&*ctx.ledger, mailboxes, &lead.name, kind) {
        sink.err(&format!("loopherd report: warning: {UNMARKED}: {e:#}"));
    }
    if kind != Kind::Question || !crate::notify::labels_panes(&crate::herd::config_file(ctx.paths))
    {
        return Ok(0);
    }
    let labelled = match own_record(ctx.herdr, &*ctx.ledger, &lead.name) {
        Ok(record) => crate::pane_label::lead_asked(
            ctx.herdr,
            &*ctx.ledger,
            mailboxes,
            &record.pane_id,
            &record.name,
            text,
        )
        .with_context(|| format!("label pane {}", record.pane_id)),
        Err(e) => Err(e.context("the report went out, but its pane gets no label")),
    };
    if let Err(e) = labelled {
        sink.err(&format!("loopherd report: warning: {e:#}"));
    }
    Ok(0)
}

/// How long each of a gate's commands may run.
const GATE_COMMAND_TIMEOUT: Duration = Duration::from_secs(60 * 60);
/// How long a lead waits on its gate's commands, past fetching and merging.
const GATE_WITHIN: Duration = Duration::from_secs(4 * 60 * 60);

/// Runs the lead's herd's gate on `rev` merged with origin's `base` branch,
/// else its default branch, in a worktree of the lead's own; exit 1 when a command fails or the merge conflicts.
fn gate(ctx: &mut Ctx, rev: &str, base: Option<&str>, sink: &mut dyn Sink) -> Result<i32> {
    let lead = ctx.caller.lead.as_ref().context(
        "gate runs in a lead's broker, from its pane; elsewhere run the checks directly",
    )?;
    let commands = crate::herd::lead_gate(ctx.paths, &lead.herd)?;
    if commands.is_empty() {
        bail!(
            "refused: herd {} sets no [lead] gate, the commands to check a merge with; \
             ask the human to add them",
            lead.herd
        );
    }
    if !is_sha(rev) {
        bail!("refused: {rev:?} is not a commit sha");
    }
    let repo = crate::herd::repo(ctx.paths, &lead.herd)?;
    let Some(sha) = crate::worktree::pushed_commit(&repo, rev)? else {
        bail!(
            "refused: {rev} is on none of origin's branches in {}; push it, then gate it",
            repo.display()
        );
    };
    let started = SystemTime::now();
    let member = gated_member(ctx, &repo, &lead.herd, &sha);
    let slug = format!("loopherd-gate-{}", lead.name);
    let merged = crate::worktree::merge_with_base(&repo, &slug, &sha, base)?;
    for left in &merged.left {
        sink.out(&format!("warning: {left}"));
    }
    let checked = checked_line(&sha, &merged.base, &merged.base_sha);
    let failure = match merged.conflicts.is_empty() {
        false => Some(format!(
            "it doesn't merge cleanly; conflicts in:\n{}",
            merged.conflicts.join("\n")
        )),
        true => unlocked_edits(ctx, &repo, &merged, &sha, &lead.herd, member.as_deref()).or_else(
            // A gate checks another checkout; a loopherd it runs isn't a request this broker serves.
            || {
                // Logged on the clone's disk: a full temp dir would lose the output that says so.
                let failure = crate::feed::run_commands(
                    &commands,
                    &merged.path,
                    &merged.path.join(".git"),
                    &[BROKER_ENV],
                    GATE_COMMAND_TIMEOUT,
                )?;
                let disks = [std::env::temp_dir(), merged.path.clone()]
                    .map(|dir| (crate::platform::free_space(&dir), dir));
                let full = full_disk(failure.out_of_space, &disks).unwrap_or_default();
                Some(format!("{}{full}{}", failure.why, failure.tail))
            },
        ),
    };
    let rfc3339 = |at: SystemTime| humantime::format_rfc3339_nanos(at).to_string();
    let run = crate::gate_runs::GateRun {
        member,
        head: sha,
        base: merged.base,
        base_sha: merged.base_sha,
        queued: ctx.caller.requested.map(rfc3339),
        started: rfc3339(started),
        ended: rfc3339(SystemTime::now()),
        outcome: match failure {
            None => crate::gate_runs::Outcome::Pass,
            Some(_) => crate::gate_runs::Outcome::Fail,
        },
    };
    // Only `stats` reads the record, so failing to write it doesn't fail the gate.
    let _ = ctx.gates.record(&lead.herd, &run);
    match failure {
        None => {
            sink.out(&format!("{checked}: pass"));
            Ok(0)
        }
        Some(why) => {
            sink.out(&format!("{checked}: failed: {why}"));
            Ok(1)
        }
    }
}

/// Free space below which a failed gate's disk counts as full, whatever its output says.
const FULL_BELOW: u64 = 64 << 20;

/// What a failed gate says when a disk it used was full: its output said so,
/// or one of `disks`, each a dir and the bytes free there, has almost none left.
fn full_disk(said: bool, disks: &[(Option<u64>, PathBuf)]) -> Option<String> {
    let full = said
        || disks
            .iter()
            .any(|(free, _)| free.is_some_and(|free| free < FULL_BELOW));
    let free: Vec<String> = disks
        .iter()
        .filter_map(|(free, dir)| Some(format!("{} MiB in {}", (*free)? >> 20, dir.display())))
        .collect();
    full.then(|| {
        format!(
            "; the disk is full, so this may not be the commit's fault: \
             free some space and gate it again (free now: {})",
            free.join(", ")
        )
    })
}

fn checked_line(sha: &str, base: &str, base_sha: &str) -> String {
    format!("gate {sha} merged with {base} {base_sha}")
}

/// The base commit the gate that answered `out` merged with, read from
/// its [`checked_line`]; a branch name holds no space.
pub fn gated_base(out: &str) -> Option<&str> {
    let merged = out.lines().find_map(|line| {
        let (_, merged) = line.strip_prefix("gate ")?.split_once(" merged with ")?;
        Some(merged)
    })?;
    let (_, base_sha) = merged.split_once(' ')?;
    let (base_sha, _) = base_sha.split_once(':')?;
    is_sha(base_sha).then_some(base_sha)
}

/// Why `sha`'s changes to `lockable` paths fail the gate: any its member
/// holds no LFS lock on in the ledger (D299). A check that can't be made fails.
fn unlocked_edits(
    ctx: &Ctx,
    repo: &Path,
    merged: &crate::worktree::Merged,
    sha: &str,
    herd: &str,
    member: Option<&str>,
) -> Option<String> {
    use crate::lfs_lock::LockServers;
    let server = crate::lfs_lock::GitLfs.at(repo);
    let taker = member.map(|member| crate::lfs_lock::Taker { herd, member });
    let state = ctx.paths.state.as_path();
    let range = (merged.base_sha.as_str(), sha);
    let unheld = match crate::lfs_lock::unheld(&*server, state, repo, &merged.path, range, taker) {
        Ok(unheld) if unheld.is_empty() => return None,
        Ok(unheld) => unheld.join("\n"),
        Err(e) => return Some(format!("can't check the lockable paths it changes: {e:#}")),
    };
    Some(match member {
        Some(member) => format!(
            "{member} changes lockable paths it holds no LFS lock on:\n{unheld}\n\
             declare them in the card's locks: line, or take them with loopherd lock <path>"
        ),
        None => format!(
            "no running member's branch is at it, nor that of a retired one still holding locks, \
             so nobody holds a lock on the lockable paths it changes:\n{unheld}\ngate it from the member's branch"
        ),
    })
}

/// Claims the land of `pr` and starts its waiter, which holds the claim
/// while it runs; the waiter, not this request, waits on CI.
fn land(ctx: &mut Ctx, pr: u64, sha: &str, sink: &mut dyn Sink) -> Result<i32> {
    let lead =
        ctx.caller.lead.as_ref().context(
            "land runs in a lead's broker, from its pane; elsewhere merge with gh pr merge",
        )?;
    if sha.len() != 40 || !is_sha(sha) {
        bail!("refused: {sha:?} is not a full 40-digit commit sha");
    }
    let claim = crate::land::claim(&ctx.paths.state, &lead.name, pr)?;
    let sha = sha.to_ascii_lowercase();
    let waiter = Waiter::Land {
        lead: &lead.name,
        pr,
        sha: &sha,
    };
    (ctx.spawn_waiter)(waiter, claim)?;
    sink.out(&format!(
        "landing PR {pr} at {sha}: a waiter waits for its checks and gate; \
         you are woken only if it needs you"
    ));
    Ok(0)
}

/// The member of `herd` whose branch on origin points at `sha`, else the one
/// whose branch has moved past it; two such name neither. In each case an
/// unretired member comes first, then a retired one whose locks were kept.
fn gated_member(ctx: &Ctx, repo: &Path, herd: &str, sha: &str) -> Option<String> {
    use crate::lfs_lock::LockServers;
    let branches = crate::worktree::origin_branches_containing(repo, sha).ok()?;
    let entries = ctx.ledger.entries().ok()?;
    let server = crate::lfs_lock::GitLfs.at(repo);
    let keeps_locks = |member: &str| {
        let holder = crate::lfs_lock::Taker { herd, member };
        crate::lfs_lock::may_hold(&*server, &ctx.paths.state, holder)
    };
    let only = |retired: bool, at_tip: bool| {
        let members: Vec<&str> = entries
            .values()
            .filter(|r| r.retired == retired && r.herd.as_deref() == Some(herd))
            .filter(|r| {
                branches
                    .iter()
                    .any(|(tip, name)| r.branch.as_ref() == Some(name) && (!at_tip || tip == sha))
            })
            .map(|r| r.name.as_str())
            .filter(|name| !retired || keeps_locks(name))
            .collect();
        match members[..] {
            [one] => Some(one.to_string()),
            _ => None,
        }
    };
    only(false, true)
        .or_else(|| only(true, true))
        .or_else(|| only(false, false))
        .or_else(|| only(true, false))
}

fn is_sha(rev: &str) -> bool {
    (7..=40).contains(&rev.len()) && rev.bytes().all(|b| b.is_ascii_hexdigit())
}

/// How long a lead waits on an operation that asks origin a few things in
/// turn, each within `remote`, the git timeout: release usually asks nine,
/// and a fetch may retry once or `remote set-head` join them, so twice that.
fn origin_wait(remote: Duration) -> Duration {
    remote * 18 + Duration::from_secs(300)
}

/// How long a lead waits on a gate, the longest it waits on any operation.
fn longest_wait(remote: Duration) -> Duration {
    GATE_WITHIN + origin_wait(remote)
}

/// Lead `lead`'s own unretired record, in this herdr; by name, since a stale
/// entry may share its pane id.
fn own_record(
    herdr: &dyn Herdr,
    ledger: &dyn Ledger,
    lead: &str,
) -> Result<crate::ledger::AgentRecord> {
    let record = ledger
        .entries()?
        .remove(lead)
        .filter(|r| !r.retired)
        .ok_or_else(|| anyhow!("{lead} has no unretired record in the ledger"))?;
    if record.socket != herdr.socket() {
        bail!("{lead} runs in another herdr than its broker's");
    }
    Ok(record)
}

/// The longest ready timeout a lead may ask for.
pub(crate) const MAX_READY_TIMEOUT_SECS: u64 = 60 * 60;
/// How long another machine has to answer a request sent for one of its members.
pub(crate) const ELSEWHERE_WAIT: Duration = Duration::from_secs(600);

/// Long enough for `scripts/install` to build a release binary.
const AFTER_MERGE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// How long a lead waits on a feed through its broker.
pub const FEED_WITHIN: Duration = Duration::from_secs(4 * 60 * 60);

fn feed_request<'a>(
    ctx: &Ctx<'a>,
    herd: &str,
    dry_run: bool,
    ready_timeout_secs: u64,
) -> Result<FeedRequest<'a>> {
    let caller = &ctx.caller;
    Ok(FeedRequest {
        herd: herd.into(),
        dry_run,
        ready_timeout: Duration::from_secs(ready_timeout_secs),
        command_timeout: crate::worktree::remote_timeout()?,
        own_pane: caller.pane.clone(),
        own_lineage: caller.lineage.clone(),
        own_socket: caller.socket.clone(),
        mailboxes: ctx.mailboxes,
        claude_dir: ctx.claude_dir.clone(),
        after_merge_timeout: AFTER_MERGE_TIMEOUT,
        // Another feed holds the lock across all its members' commands.
        after_merge_wait: FEED_WITHIN,
        owner: caller.process,
        procs: ctx.procs,
        paused: ctx.paused,
        locks: ctx.locks,
        shepherd: ctx.shepherd,
        lead: caller.lead.clone(),
        sandbox: crate::sandbox::probe,
        lfs: ctx.lfs,
        requester: caller.requester.clone(),
        // Only an authority this machine serves takes its ledger writes for another host's member.
        elsewhere: ctx.elsewhere.filter(|e| e.serves()),
        reserve: ctx.reserve.filter(|_| !dry_run),
    })
}

fn feed(
    ctx: &mut Ctx,
    herd: &str,
    dry_run: bool,
    ready_timeout_secs: u64,
    sink: &mut dyn Sink,
) -> Result<i32> {
    let req = feed_request(ctx, herd, dry_run, ready_timeout_secs)?;
    let mut unsent = crate::feed::Unsent::default();
    let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // A dry run changes nothing, so it must not block a real one.
        let lock = (!dry_run).then(|| ctx.locks.feed()).transpose()?;
        let inherited = ctx.inherited_workspace()?;
        let mut fed = crate::feed::feed(
            ctx.herdr,
            ctx.ledger,
            ctx.paths,
            &req,
            inherited.as_deref(),
            &mut unsent,
        )?;
        drop(lock);
        crate::feed::send_elsewhere(&req, &mut fed, &mut unsent);
        for line in &fed.lines {
            sink.out(line);
        }
        let printed = fed.lines.len();
        run_after_merge(ctx.ledger, &req, &mut fed, &mut unsent)?;
        for line in &fed.lines[printed..] {
            sink.out(line);
        }
        Ok(fed.code)
    }));
    let panicked = ran.as_ref().err().map(|payload| {
        let text = payload
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| payload.downcast_ref::<String>().map(String::as_str));
        // Nothing tells which words of it are names, and this machine's stderr has it.
        let text = match crate::private_names::is_answering() {
            true => "the machine's stderr says why",
            false => text.unwrap_or("no message"),
        };
        format!("the feed panicked: {text}")
    });
    let failed = match (&ran, &panicked) {
        (Ok(Ok(_)), _) => None,
        (Ok(Err(e)), _) => Some(format!("the feed failed before noting an outcome: {e:#}")),
        (Err(_), panicked) => panicked
            .as_ref()
            .map(|p| format!("{p}, before noting an outcome")),
    };
    // A broker outlives its feeds, so no later feed would see these as interrupted.
    if let Some(why) = failed.filter(|_| !dry_run) {
        for line in crate::feed::abandon(ctx.ledger, &req, &why, &mut unsent) {
            sink.err(&line);
        }
    }
    // An error, not a panic, so a broker's reply keeps the lines above.
    ran.unwrap_or_else(|_| Err(anyhow!(panicked.unwrap_or_default())))
}

fn add(ctx: &mut Ctx, req: &AddRequest, dry_run: bool, sink: &mut dyn Sink) -> Result<i32> {
    let planned = crate::herd::planned(ctx.paths, req)?;
    crate::private_names::own_member(&planned.name);
    if let Some(why) = ctx.guard().spawn_refusal(&planned, &*ctx.ledger)? {
        bail!("refused: {why}");
    }
    let inherited = ctx.inherited_workspace()?;
    if dry_run {
        (ctx.ledger.refuse_mixed_runs(&planned.name, Some(&req.herd))).context("name")?;
        let plan = crate::herd::dry_run(ctx.herdr, ctx.paths, req, inherited.as_deref())?;
        sink.out(&plan);
        return Ok(0);
    }
    let added = crate::herd::add(
        ctx.herdr,
        ctx.ledger,
        ctx.locks,
        ctx.mailboxes,
        ctx.paths,
        req,
        inherited.as_deref(),
    )?;
    let (message, code) = added.spawned.report(&added.name);
    sink.out(&message);
    if let Some(warning) = added.warning {
        sink.err(&format!("loopherd add: warning: {warning}"));
    }
    Ok(code)
}

fn restart(
    ctx: &mut Ctx,
    name: &str,
    force: bool,
    resume_only: bool,
    sink: &mut dyn Sink,
) -> Result<i32> {
    let (herdr, procs) = (ctx.herdr, ctx.procs);
    let pane_shell = |pane: &str| -> Result<Option<Process>> {
        Ok(herdr.shell_pid(pane)?.and_then(|pid| {
            let start = procs.start(pid)?;
            Some(Process { pid, start })
        }))
    };
    let caller = &ctx.caller;
    let guard = ctx.guard();
    let req = RestartRequest {
        name,
        force,
        resume_only,
        own_pane: caller.pane.as_deref(),
        own_lineage: &caller.lineage,
        pane_shell: &pane_shell,
        state: ctx.paths.state.as_path(),
        mailboxes: ctx.mailboxes,
        handoffs: ctx.handoffs,
        paths: ctx.paths,
        procs: ctx.procs,
        guard: &guard,
        settle_timeout: Duration::from_secs(30),
        poll: Duration::from_millis(250),
        live: &ctx.live,
        backgrounded: &ctx.backgrounded,
    };
    sink.out(&crate::restart::restart(
        herdr,
        ctx.ledger,
        &req,
        SystemTime::now(),
    )?);
    Ok(0)
}

fn retire(
    ctx: &mut Ctx,
    name: &str,
    close: bool,
    force: bool,
    tab: Option<&str>,
    sink: &mut dyn Sink,
) -> Result<i32> {
    use crate::ledger::Outcome;
    use crate::retire::{refuse_own_lead, refuse_unfinished, retire_and_close};
    if let Some(record) = ctx.ledger.entries()?.get(name) {
        crate::retire::refuse_hosted_elsewhere(record, ctx.ledger.host())?;
    }
    let caller = &ctx.caller;
    let pane = caller.pane.as_deref().map(|id| tool_hook::Pane {
        id,
        socket: caller.socket.as_deref(),
        lineage: &caller.lineage,
    });
    refuse_own_lead(
        &*ctx.ledger,
        name,
        pane.as_ref(),
        ctx.procs,
        caller.process.pid,
    )?;
    let mailboxes = ctx.mailboxes;
    if !force {
        refuse_unfinished(
            ctx.herdr,
            &*ctx.ledger,
            name,
            mailboxes,
            caller.lead.is_some(),
        )?;
    }
    if tab.is_some() && !close {
        bail!("refused: --tab names a tab to close, so it needs --close");
    }
    let now = SystemTime::now();
    if !close {
        let record = crate::retire::retire(ctx.ledger, name, now, Outcome::Retired)?;
        sink.out(&format!("retired {name}"));
        for line in free_unmerged(ctx, &record) {
            sink.out(&line);
        }
        // The lead's Claude may still be running on its settings.
        for line in ctx.guard().forget_launch(&record, false) {
            sink.out(&line);
        }
        let warnings = crate::notify::forget_marks(mailboxes, name)
            .into_iter()
            .chain(crate::usage::record_at_retire(
                mailboxes,
                ctx.claude_dir.as_deref(),
                &record,
                now,
            ));
        for warning in warnings {
            sink.err(&warning);
        }
        return Ok(0);
    }
    let guard = ctx.guard();
    let mut lines = vec![];
    let result = retire_and_close(
        ctx.herdr,
        ctx.procs,
        ctx.ledger,
        ctx.shepherd,
        &guard,
        name,
        now,
        Outcome::Retired,
        mailboxes,
        ctx.claude_dir.as_deref(),
        pane.as_ref(),
        tab,
        &mut lines,
    );
    let retired = ctx.ledger.entries().ok().and_then(|mut e| e.remove(name));
    let retired = retired.filter(|r| r.retired);
    if let Some(record) = retired {
        lines.extend(free_unmerged(ctx, &record));
    }
    lines.iter().for_each(|line| sink.out(line));
    result.map(|()| 0)
}

/// Frees the LFS locks of `record`, retired without its change on the
/// default branch, keeping those its unmerged commits touch.
fn free_unmerged(ctx: &Ctx, record: &crate::ledger::AgentRecord) -> Vec<String> {
    let unmerged = || crate::lfs_lock::unmerged_of(record);
    let leaving = crate::lfs_lock::Leaving::Unmerged(&unmerged);
    let mut lines =
        crate::lfs_lock::free_leaving(ctx.lfs, &ctx.paths.state, ctx.mailboxes, record, leaving);
    lines.extend(ask_unless_later(ctx, record));
    lines
}

/// Asks about the failed unlocks `record`'s leaving may have left in a herd
/// with no open worker, unless the asking can be [left](asked_later) to a
/// feed that may follow and spawn or, if none comes, to the herd's watch.
fn ask_unless_later(ctx: &Ctx, record: &crate::ledger::AgentRecord) -> Vec<String> {
    let herd = record.herd.as_deref().unwrap_or_default();
    // An unreadable ledger is warned of as the question is asked.
    if asked_later(ctx, herd).unwrap_or(false) {
        return vec![];
    }
    crate::lfs_lock::ask_if_drained(
        ctx.lfs,
        &ctx.paths.state,
        ctx.mailboxes,
        &*ctx.ledger,
        &record.repo,
        herd,
    )
}

/// Whether a feed or watch on this machine, whose LFS locks no other reads,
/// may still ask about `herd`'s failed unlocks. None does for whoever asked
/// from another machine, nor where only others run the herd's lead or feeds;
/// and a paused herd gets no feed to wait for, while its watch may be ending.
fn asked_later(ctx: &Ctx, herd: &str) -> Result<bool> {
    if ctx.caller.requester.is_some() || ctx.paused.read(herd).pause().is_some() {
        return Ok(false);
    }
    let entries = ctx.ledger.entries()?;
    let here = ctx.ledger.host();
    let mut leads = (entries.values())
        .filter(|r| !r.retired && r.is_lead() && r.herd.as_deref() == Some(herd))
        .peekable();
    if leads.peek().is_none() {
        // A joined machine feeds only through its own lead.
        return Ok(!ctx.ledger.joined());
    }
    Ok(leads.any(|lead| lead.hosted_elsewhere(here).is_none()))
}

/// Frees `name` where only a reservation holds it, before a request could go
/// to a host that may be gone; false when there is none to clear. A name is
/// reserved only while it has no record or a released one.
fn clear_reservations(ctx: &Ctx, name: &str, sink: &mut dyn Sink) -> Result<bool> {
    let Some(elsewhere) = ctx.elsewhere else {
        return Ok(false);
    };
    let record = ctx.ledger.entries()?.remove(name);
    if record.as_ref().is_some_and(|r| r.released_at.is_none()) {
        return Ok(false);
    }
    let found = match elsewhere.clear_reservations(name) {
        Ok(found) => found,
        Err(e) if record.is_some() => {
            sink.err(&format!("warning: can't check {name}'s reservation: {e:#}"));
            return Ok(false);
        }
        Err(e) => {
            return Err(e.context(format!(
                "{name} is not in the ledger, and its reservation can't be checked"
            )));
        }
    };
    let (cleared, left): (Vec<_>, Vec<_>) = found
        .into_iter()
        .partition(|r| r.clearing == Clearing::Cleared);
    for Unrecorded { herd, host, .. } in &cleared {
        sink.out(&format!(
            "cleared {host}'s reservation of {name} in {herd}: feed may spawn it again"
        ));
    }
    let mut kept = left.iter().filter_map(|r| r.kept(name));
    if cleared.is_empty()
        && record.is_none()
        && let Some(why) = kept.next()
    {
        bail!("refused: {why}");
    }
    for why in kept {
        sink.err(&format!("warning: {why}"));
    }
    Ok(!cleared.is_empty())
}

fn release(
    ctx: &mut Ctx,
    name: &str,
    keep_branch: bool,
    drop_branch: bool,
    sink: &mut dyn Sink,
) -> Result<i32> {
    use crate::worktree::Fate;
    // A feed spawning this name owns its fresh worktree before the ledger says so.
    let _feed = ctx.locks.feed()?;
    let fate = match (keep_branch, drop_branch) {
        (true, _) => Fate::Keep,
        (_, true) => Fate::Drop,
        _ => Fate::Clear,
    };
    let guard = ctx.guard();
    let mut lines = vec![];
    // Read before release clears the branch and checkout that hold the work.
    let leaving = ctx.ledger.entries()?.remove(name).map(|record| {
        let holds = crate::lfs_lock::holds_any(ctx.lfs, &ctx.paths.state, &record);
        let unmerged =
            holds.then(|| crate::lfs_lock::unmerged_of(&record).map_err(|e| format!("{e:#}")));
        (record, unmerged)
    });
    let result = crate::release::release(
        ctx.herdr,
        ctx.prs,
        ctx.ledger,
        &guard,
        name,
        fate,
        SystemTime::now(),
        ctx.mailboxes,
        &mut lines,
    );
    if let (Ok(()), Some((record, Some(unmerged)))) = (&result, leaving) {
        let read = || unmerged.clone().map_err(anyhow::Error::msg);
        let leaving = crate::lfs_lock::Leaving::Unmerged(&read);
        lines.extend(crate::lfs_lock::free_leaving(
            ctx.lfs,
            &ctx.paths.state,
            ctx.mailboxes,
            &record,
            leaving,
        ));
        lines.extend(ask_unless_later(ctx, &record));
    }
    lines.iter().for_each(|line| sink.out(line));
    result.map(|()| 0)
}

impl Ctx<'_> {
    /// Refuses, for a broker, entries outside its lead's herd.
    fn guard(&self) -> Guard {
        let paths = self.paths.clone();
        match self.caller.lead.clone() {
            Some(lead) if lead.elsewhere => Guard::for_lead_elsewhere(paths, lead.name, lead.herd),
            lead => Guard::new(paths, lead.map(|lead| lead.name)),
        }
    }

    /// The workspace a new member joins when its herd names none: the caller's.
    fn inherited_workspace(&self) -> Result<Option<String>> {
        let caller = &self.caller;
        Ok(crate::spawn::inherited_workspace(
            &self.ledger.entries().context("ledger")?,
            caller.pane.as_deref(),
            &caller.lineage,
            caller.socket.as_deref(),
            self.ledger.host(),
            caller.workspace.clone(),
        ))
    }
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Reply {
    Done {
        out: String,
        err: String,
        code: i32,
    },
    Refused(String),
    /// Refused for now, unrun: its lane was full, or the broker stopped before starting it.
    Busy(String),
    Failed(String),
}

/// Output kept for a reply, one line per `out` or `err`.
#[derive(Default)]
struct Kept {
    out: Vec<String>,
    err: Vec<String>,
}

impl Sink for Kept {
    fn out(&mut self, text: &str) {
        self.out.push(text.into());
    }

    fn err(&mut self, text: &str) {
        self.err.push(text.into());
    }
}

/// How a broker's run ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Served {
    /// Its lead was retired, or left the ledger.
    Retired,
    /// Another broker already serves the lead.
    AlreadyRunning,
    /// `loopherd broker-restart` asked it to stop.
    Stopped,
}

/// Set in a broker's environment, naming its lead, so the commands its
/// requests run know they run inside it.
pub const BROKER_ENV: &str = "LOOPHERD_BROKER_OF";

const LEASH_ENV: &str = "LOOPHERD_BROKER_LEASH_PID";

/// The pid `LOOPHERD_BROKER_LEASH_PID` names; unset, empty or not a pid is no leash.
pub fn leash() -> Option<u32> {
    let pid: i32 = std::env::var(LEASH_ENV).ok()?.parse().ok()?;
    u32::try_from(pid).ok().filter(|&pid| pid > 0)
}

/// Requests bigger than this are refused unread.
const MAX_REQUEST: u64 = 1 << 20;
/// A reply nobody read by now belongs to a client that gave up.
pub const REPLY_KEPT: Duration = Duration::from_secs(600);

/// Runs `op` through the lead's broker when `client` is set, else in
/// `ctx`, returning its exit code.
pub fn run(ctx: &mut Ctx, client: Option<&Client>, op: &Op, sink: &mut dyn Sink) -> Result<i32> {
    let Some(client) = client else {
        refuse_unrouted(&*ctx.ledger, op.command())?;
        return op.carry_out(ctx, sink);
    };
    let (out, err, code) = client.call(op)?;
    if !out.is_empty() {
        sink.out(&out);
    }
    if !err.is_empty() {
        sink.err(&err);
    }
    Ok(code)
}

/// Refuses a lead's `loopherd spawn`, routed by `client`, and a spawn in a
/// sandbox that found no lead to route by.
pub fn refuse_spawn(client: Option<&Client>, ledger: &dyn Ledger) -> Result<()> {
    if client.is_some() {
        bail!(
            "a lead can't run loopherd spawn: add and feed start its herd's workers from its herd file"
        );
    }
    refuse_unrouted(ledger, "spawn")
}

/// Refuses a command that is the shepherd's or the human's, `why` saying so,
/// where `found` places a lead, or where the ledger is read-only, as in a
/// sandbox. A pane with a writable ledger places a lead only while its
/// recorded Claude lives, so the human's shell in a dead lead's pane runs it.
/// `ledger_free` commands run when the ledger's writability can't be told.
pub fn refuse_from_lead(
    found: Option<&Found>,
    ledger: &dyn Ledger,
    procs: &dyn Procs,
    why: &str,
    ledger_free: bool,
) -> Result<()> {
    let read_only = || match ledger.read_only() {
        Err(_) if ledger_free => Ok(false),
        read_only => read_only,
    };
    let lead = match found {
        None => {
            if read_only()? {
                bail!("refused: this loopherd {}, and {why}", cant_write(ledger));
            }
            return Ok(());
        }
        Some(Found::Lineage(lead)) => lead,
        // Inside a sandbox the lead's Claude is out of sight, so liveness can't tell a lead
        // from a dead lead's pane whose state dir has bad permissions.
        Some(Found::Pane { lead, .. }) if read_only()? => bail!(
            "refused: this is lead {lead}'s pane, and this loopherd {}, and {why}",
            cant_write(ledger)
        ),
        Some(Found::Pane {
            lead,
            process: None,
        }) => bail!(
            "refused: this is lead {lead}'s pane, and {why}; the ledger records no process \
             to tell whether {lead} still runs here, so run it from another pane"
        ),
        Some(Found::Pane { lead, process }) => match process::live(procs, *process) {
            None => return Ok(()),
            Some(_) => lead,
        },
    };
    bail!("refused: lead {lead} runs this loopherd, and {why}")
}

/// Refuses `command` run directly where the ledger is read-only: in a lead's
/// sandbox, yet the ledger places no lead in this pane, so no broker runs it.
pub fn refuse_unrouted(ledger: &dyn Ledger, command: &str) -> Result<()> {
    if ledger.read_only()? {
        bail!(
            "refused: this loopherd {}, so it can't run loopherd {command} itself, and the \
             ledger places no lead in this pane (as after the pane moved), so no lead's broker \
             can; if a lead runs here, ask the shepherd to run loopherd revive --name <lead>, \
             since loopherd doctor doesn't see a moved pane",
            cant_write(ledger)
        );
    }
    Ok(())
}

/// Why a read-only ledger is read-only, as far as loopherd can tell.
fn cant_write(ledger: &dyn Ledger) -> String {
    let dir = ledger
        .dir_shown()
        .map_or("its dir".into(), |dir| dir.display().to_string());
    format!("can't write the ledger (a lead's sandbox, or permissions on {dir})")
}

/// What a broker runs operations with, beside the ledger and paths.
pub struct Host<'a> {
    pub herdr: &'a (dyn Herdr + Sync),
    pub procs: &'a (dyn Procs + Sync),
    pub claude_dir: Option<PathBuf>,
    /// The broker's own process, which owns the after_merge its feeds take on.
    pub process: Process,
    pub live: LiveSession,
    pub backgrounded: Backgrounded,
    pub spawn_waiter: SpawnWaiter,
    pub prs: &'a (dyn PullRequests + Sync),
    pub lfs: &'a (dyn crate::lfs_lock::LockServers + Sync),
    pub shepherd: &'a dyn ShepherdRecord,
    pub handoffs: &'a dyn Handoffs,
    pub paused: &'a dyn Paused,
    pub locks: &'a dyn Locks,
    pub gates: &'a dyn Gates,
    /// Moves the broker onto a reinstalled loopherd; `None` keeps it on its own.
    pub follow: Option<Follow<'a>>,
    /// A process whose exit stops the broker as its lead's retirement does;
    /// a request still running [`LEASH_GRACE`] later makes [`serve`] exit the process, with
    /// status [`LEASH_ABANDONED`].
    pub leash: Option<u32>,
    /// Whether its stderr is the [`errors_file`] its starter reads, which it
    /// lets go of once it serves.
    pub start_errors: bool,
    /// The `PATH` the broker took on from its lead's launch record as it
    /// started. It pays off a restart owed for that `PATH`, or for none named.
    pub path: Option<String>,
    pub elsewhere: Option<&'a (dyn Elsewhere + Sync)>,
    pub reserve: Option<&'a (dyn crate::feed::Reserve + Sync)>,
    /// Has gh renew the lead's expiring tokens, which its sandbox stops gh doing (D512).
    pub gh: Option<crate::gh_renewal::Renewing>,
}

/// How a broker follows a reinstall of the loopherd on its PATH.
pub struct Follow<'a> {
    /// The loopherd its PATH resolves to now, canonicalized.
    pub installed: &'a (dyn Fn() -> Option<PathBuf> + Sync),
    /// Replaces this process with `exe` serving `lead` under `lock`, as
    /// [`reexec`] does; returns only when it couldn't.
    pub reexec: &'a (dyn Fn(&Path, &str, &Lock) -> anyhow::Error + Sync),
    /// How long an idle broker goes between looks; it also looks after each
    /// request, but never while one is in flight.
    pub every: Duration,
    /// The install this broker last moved onto, which it counts as running.
    pub moved_onto: Option<FileId>,
}

/// Serves lead `lead`'s requests, polling every `poll`, until it is retired
/// or `host.leash` exits.
/// Its herd comes from the record `loopherd lead` kept in the config dir,
/// never from a request or the ledger.
///
/// Requests run in four lanes, each one at a time: herd changes (feed,
/// add, restart, retire, release), status and `herd get`, gates, and everything else, so a long
/// feed holds up no tell, except while a restart drains the broker. A lane
/// holds at most [`LANE_WAITING`] requests waiting and refuses more as busy.
/// While its lead reads retired it refuses every request it hasn't started,
/// and returns once none is in flight. Once its leash dies, it does the same,
/// but past [`LEASH_GRACE`] answers any request still in flight as failed and
/// exits the process from here with status [`LEASH_ABANDONED`], skipping callers'
/// destructors: its lanes may be stuck in a herdr call, which nothing bounds.
///
/// `inherited` is the lock a broker it replaced handed it across `exec`.
/// When `host.follow` finds a new loopherd installed while no request is in
/// flight, the broker re-execs it; one that can't take over is noted in the
/// lead's mailbox once, and the broker serves on.
///
/// With `host.gh`, it has gh renew the lead's token on a thread of its own,
/// which holds up no request and no stop.
pub fn serve<A: Authority + Clone + Send>(
    host: &Host,
    authority: &A,
    paths: &Paths,
    lead: &str,
    poll: Duration,
    inherited: Option<std::fs::File>,
) -> Result<Served> {
    validate_name(lead)?;
    // Before the lock: a client writes as soon as it sees the lock held.
    let _ = Dir::open(paths.state.as_path(), &["broker", lead, "requests"]);
    let replies = replies_dir(paths, lead);
    std::fs::create_dir_all(&replies).with_context(|| format!("create {}", replies.display()))?;
    let lock = match inherited.and_then(|file| adopt_lock(paths, lead, file)) {
        Some(lock) => lock,
        None => match take_lock(paths, lead)? {
            Some(lock) => lock,
            None => return Ok(Served::AlreadyRunning),
        },
    };
    // Its lead sizes waits on origin by the broker's git timeout, not its own, and trusts
    // a missing start mark or a withdrawal mark only with a broker that heeds them. A plain
    // write is safe: the lead's sandbox can't write config/broker to plant a link.
    let remote =
        crate::worktree::remote_timeout().map_or(String::new(), |r| r.as_secs().to_string());
    let running = Binary::running();
    let mut installs = host.follow.as_ref().map(|follow| Installs {
        follow,
        running: follow
            .moved_onto
            .or_else(|| running.as_ref().map(|b| b.file)),
        failed: None,
        looked: Instant::now(),
        noted_vanished: None,
    });
    let binary = running.map_or(String::new(), |b| {
        format!(
            "{VERSION}{}\n{BINARY}{}\n{FILE}{} {}\n",
            b.version,
            b.path.display(),
            b.file.dev,
            b.file.ino
        )
    });
    let mut record = LockRecord {
        path: lock_file(paths, lead),
        text: format!("{remote}\n{MARKS}\n{WITHDRAWALS}\n{binary}"),
    };
    record.write();
    // Before its pid: a restart that reads the pid then owes itself again, after this clears it.
    pay_off_restart(paths, lead, |owed| match owed {
        Owed::Any => true,
        Owed::Path(path) => *path == host.path,
    });
    write_replacing(&pid_file(paths, lead), &std::process::id().to_string())?;
    let _pid = RemovedOnExit(pid_file(paths, lead));
    let herd = sandbox::Lead::kept(paths, lead)?
        .ok_or_else(|| anyhow!("{lead} has no launch record, so its broker has no herd"))?
        .herd;
    let broker = Broker {
        lead,
        herd: &herd,
        host,
        paths,
    };
    // Nothing past here fails a start, and what it and its children say over
    // days would pile up in a file nobody can read. Before any lane starts a child.
    if host.start_errors {
        let _ = crate::platform::silence_stderr();
    }
    let broker_stopping = AtomicBool::new(false);
    let notes = HeldNotes::new(replies.clone());
    std::thread::scope(|scope| {
        let (done_tx, done) = mpsc::channel::<(String, bool)>();
        let mut senders = vec![];
        for _ in [Lane::Quick, Lane::Herd, Lane::Status, Lane::Gate] {
            let (tx, jobs) = mpsc::channel::<Job>();
            let (mut authority, done_tx) = (authority.clone(), done_tx.clone());
            let mailboxes = authority.mailboxes().shared();
            let (broker, replies, notes) = (&broker, &replies, &notes);
            let stopping = &broker_stopping;
            scope.spawn(move || {
                for job in jobs {
                    let decided = broker.take_up(
                        authority.ledger_mut(),
                        &*mailboxes,
                        &job,
                        replies,
                        notes,
                        stopping,
                    );
                    let _ = done_tx.send((job.name, decided));
                }
            });
            senders.push(tx);
        }
        let mut in_flight: HashMap<String, Lane> = HashMap::new();
        let mut unleashed_at: Option<Instant> = None;
        let mut renewals = host.gh.clone().map(crate::gh_renewal::Renewals::new);
        loop {
            let mut answered = false;
            for (name, decided) in done.try_iter() {
                in_flight.remove(&name);
                answered |= decided;
            }
            let unleashed = host.leash.is_some_and(|pid| !alive(pid));
            if unleashed {
                unleashed_at.get_or_insert_with(Instant::now);
            }
            let abandoning = unleashed_at.is_some_and(|at| at.elapsed() >= LEASH_GRACE);
            let round = notes.start_round();
            // Read every round: `lead` may relaunch a retired lead under its name.
            let ledger = authority.ledger();
            let read = retirement(ledger, lead);
            let stopping = unleashed || read.as_ref().is_ok_and(|&retired| retired);
            if stopping && (in_flight.is_empty() || abandoning) {
                // Cleared before the last read, so a relaunch that saw the record finds this broker serving.
                record.clear();
                if !unleashed && unretired(ledger, lead) {
                    record.write();
                    continue;
                }
                if let Ok(requests) =
                    Dir::open(paths.state.as_path(), &["broker", lead, "requests"])
                {
                    let requests = Arc::new(requests);
                    // A request a relaunch let through is left for the relaunch's broker.
                    let retired = || unleashed || retirement(ledger, lead).unwrap_or(true);
                    for name in requests.names().unwrap_or_default() {
                        if !in_flight.contains_key(&name) {
                            broker.job(&requests, &name, &replies, &retired);
                        }
                    }
                }
                if !in_flight.is_empty() {
                    if let Ok(requests) =
                        Dir::open(paths.state.as_path(), &["broker", lead, "requests"])
                    {
                        abandon(&requests, &replies, in_flight.keys());
                    }
                    // The scope would join a lane still waiting on its request, so leave without it.
                    let _ = std::fs::remove_file(pid_file(paths, lead));
                    std::process::exit(LEASH_ABANDONED);
                }
                return Ok(Served::Retired);
            }
            // Not kept: a restart that gives up withdraws its stop, and serving resumes.
            let asked = asked_to_stop(paths, lead);
            broker_stopping.store(asked || unleashed, Ordering::SeqCst);
            if asked {
                if in_flight.is_empty() {
                    return Ok(Served::Stopped);
                }
                std::thread::sleep(poll);
                continue;
            }
            if let Some(renewals) = renewals.as_mut()
                && !stopping
                && let Some(why) = renewals.tick(|| crate::gh_renewal::account(paths, &herd))
            {
                note_unrenewed(authority.mailboxes(), lead, &why);
            }
            // Only between requests, so a move never holds up a lane behind a long feed. And
            // only between renewals, as nothing would reap a gh the old image started.
            if let Some(installs) = installs.as_mut()
                && in_flight.is_empty()
                && !renewals.as_ref().is_some_and(|r| r.running())
                && (answered || installs.due())
                && let Some(failed) = installs.move_onto_newer(authority.mailboxes(), lead, &lock)
            {
                record.failed(failed);
            }
            // Reopened each round: the lead can replace any folder on the way.
            let mut listed = None;
            if let Ok(requests) = Dir::open(paths.state.as_path(), &["broker", lead, "requests"])
                && let Ok(names) = requests.names()
            {
                let requests = Arc::new(requests);
                // Read per request, after listing: a retire or relaunch just before it was written decides it.
                // A failed reread keeps the round's read rather than undo a retirement it saw.
                let retired = || unleashed || retirement(ledger, lead).unwrap_or(stopping);
                for name in listed.insert(names).iter() {
                    if in_flight.contains_key(name) {
                        continue;
                    }
                    let Some(job) = broker.job(&requests, name, &replies, &retired) else {
                        continue;
                    };
                    let lane = job.op.lane();
                    if in_flight.values().filter(|&&l| l == lane).count() > LANE_WAITING {
                        write_reply(&replies, &job.id, &Reply::Busy(lane.busy()));
                        requests.remove(name);
                        continue;
                    }
                    in_flight.insert(name.clone(), lane);
                    let _ = senders[lane as usize].send(job);
                }
            }
            // The ledger reads again, so an earlier read's note would blame a busy lane on it,
            // queued requests' notes included.
            if read.is_ok() {
                notes.sweep(round, &in_flight);
            }
            // Unlisted, an answered request's old reply looks unneeded, and pruning it would run the request again.
            if let Some(listed) = &listed {
                prune(&replies, &in_flight, listed);
            }
            std::thread::sleep(poll);
        }
    })
}

/// Tells the shepherd, by a note in `lead`'s mailbox, that gh couldn't renew the lead's
/// token, and `why`.
fn note_unrenewed(mailboxes: &dyn Mailboxes, lead: &str, why: &str) {
    let text = format!(
        "{lead}'s broker couldn't renew {why} Until it is renewed, {lead}'s gh and git fetch may \
         fail with HTTP 401. If it stays so, the human runs gh auth login, or gh auth login \
         --no-expiring for a token that doesn't expire"
    );
    let note = crate::report::Entry::new(SystemTime::now(), Body::Note { text });
    let _ = mailboxes.append(lead, &note);
}

/// Answers requests `names`, still in a lane past [`LEASH_GRACE`], and removes
/// them, so no later broker runs them again: one with a start mark as failed,
/// one still queued as refused. A reply a lane wrote meanwhile is kept.
fn abandon<'n>(requests: &Dir, replies: &Path, names: impl Iterator<Item = &'n String>) {
    let grace = LEASH_GRACE.as_secs();
    let failed = Reply::Failed(format!(
        "the broker's leash died and this request ran past its {grace}s grace, so the broker \
         gave it up; it may have partly run"
    ));
    let refused = Reply::Busy(format!(
        "the broker's leash died and it stopped after its {grace}s grace before starting \
         this request, so it never ran"
    ));
    for name in names.filter(|name| requests.has(name)) {
        if let Some(id) = name.strip_suffix(".json") {
            // Lanes start nothing once the leash is dead, so a mark missing now stays missing.
            let started = replies.join(format!("{id}.started")).exists();
            let reply = if started { &failed } else { &refused };
            // Not the lane's own temp name, which a lane still answering would rename over the reply.
            let partial = replies.join(format!(".{id}.abandoned.part"));
            if std::fs::write(&partial, serde_json::to_vec(reply).unwrap_or_default()).is_ok() {
                // A link, unlike a rename, never replaces a reply the lane wrote meanwhile.
                let _ = std::fs::hard_link(&partial, replies.join(name));
                let _ = std::fs::remove_file(&partial);
            }
        }
        requests.remove(name);
    }
}

/// What a broker following installs knows of the loopherd on its PATH.
struct Installs<'a> {
    follow: &'a Follow<'a>,
    running: Option<FileId>,
    /// An install that couldn't take over, not tried again.
    failed: Option<FileId>,
    looked: Instant,
    /// The install last noted vanished, noted again only once a look finds
    /// another install, or one that stays put, as each answered request looks.
    noted_vanished: Option<PathBuf>,
}

impl Installs<'_> {
    fn due(&self) -> bool {
        self.looked.elapsed() >= self.follow.every
    }

    /// Re-execs the loopherd on PATH when it is another file than this
    /// broker runs and not one that already failed to take over. Returns
    /// only when it didn't move, noting the lead's mailbox and returning the
    /// install if it tried, unless the install changed during its check. An
    /// install gone after its check is noted, once until it settles or
    /// another path is installed, but not returned, so that file is followed
    /// again should it come back.
    fn move_onto_newer(
        &mut self,
        mailboxes: &dyn Mailboxes,
        lead: &str,
        lock: &Lock,
    ) -> Option<FileId> {
        self.looked = Instant::now();
        let exe = (self.follow.installed)()?;
        let file = FileId::of(&exe)?;
        if Some(file) == self.running || Some(file) == self.failed {
            self.noted_vanished = None;
            return None;
        }
        let e = (self.follow.reexec)(&exe, lead, lock);
        if e.is::<ChangedDuringCheck>() {
            return None;
        }
        let vanished = e.is::<Vanished>();
        if vanished && self.noted_vanished.as_ref() == Some(&exe) {
            return None;
        }
        let text = if vanished {
            format!(
                "{lead}'s broker couldn't move onto {e}, so it moves once one is installed there"
            )
        } else {
            format!(
                "{lead}'s broker couldn't move onto the loopherd installed at {}, so it serves on \
                 its old build until that changes again: {e:#}; the shepherd runs \
                 loopherd broker-restart {lead}",
                exe.display()
            )
        };
        let note = crate::report::Entry::new(SystemTime::now(), Body::Note { text });
        let _ = mailboxes.append(lead, &note);
        if vanished {
            self.noted_vanished = Some(exe);
            return None;
        }
        self.noted_vanished = None;
        self.failed = Some(file);
        Some(file)
    }
}

/// An unreadable ledger is no proof of retirement.
fn unretired(ledger: &dyn Ledger, lead: &str) -> bool {
    !retirement(ledger, lead).unwrap_or(false)
}

/// Whether `lead` reads retired, as it does once gone from the ledger.
fn retirement(ledger: &dyn Ledger, lead: &str) -> Result<bool> {
    let entries = ledger.entries()?;
    Ok(entries.get(lead).is_none_or(|r| r.retired))
}

/// How many requests a lane holds waiting behind the one it runs.
const LANE_WAITING: usize = 8;

/// How long requests in flight when its leash dies get to be answered before the
/// broker exits without them: nothing bounds a herdr call, and their requester is gone.
const LEASH_GRACE: Duration = Duration::from_secs(5);

/// The status a broker exits with past [`LEASH_GRACE`]: not 0, so a test that leashes an
/// in-process broker and leaves it past the grace fails rather than ends green.
const LEASH_ABANDONED: i32 = 70;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lane {
    Quick = 0,
    Herd = 1,
    Status = 2,
    Gate = 3,
}

impl Lane {
    fn busy(self) -> String {
        let queue = match self {
            Lane::Quick => "quick requests",
            Lane::Herd => "herd changes",
            Lane::Status => "status and herd get",
            Lane::Gate => "gates",
        };
        format!(
            "its queue for {queue} already holds {LANE_WAITING} waiting requests; ask again later"
        )
    }
}

/// A request read and waiting in its lane.
struct Job {
    requests: Arc<Dir>,
    name: String,
    id: String,
    op: Op,
}

/// The environment `lead`'s broker, and its unsandboxed watch, take on
/// before running anything. The `PATH` its launch record keeps, so nothing
/// the lead sets picks the gh, git or checks they run. And the lead's
/// narrowed credentials, as in its sandbox, so their git and gh reach origin
/// as it: none unless the herd its launch record names guards merges by
/// credentials (D95). Errs, naming the fix, while they're missing.
pub fn lead_env(paths: &Paths, lead: &str) -> Result<Vec<(String, String)>> {
    use crate::herd::MergeGuard;
    validate_name(lead)?;
    let Some(kept) = sandbox::Lead::kept(paths, lead)? else {
        return Ok(vec![]);
    };
    // An empty PATH would have children search the cwd, which the lead can write.
    let mut env: Vec<(String, String)> = (kept.path.into_iter())
        .filter(|p| !p.is_empty())
        .map(|p| ("PATH".into(), p))
        .collect();
    let herd = &kept.herd;
    let guard = crate::herd::merge_guard(paths, herd)
        .with_context(|| format!("whether herd {herd} guards merges by credentials is unknown"))?;
    if guard != Some(MergeGuard::Credentials) {
        return Ok(env);
    }
    let credentials = crate::credentials::lead_env(paths, herd)
        .with_context(|| format!("herd {herd} guards merges by credentials"))?;
    env.extend(
        credentials
            .into_iter()
            .map(|(name, value)| (name, value.as_str().unwrap_or_default().to_string())),
    );
    // Outside the sandbox the human's keys are readable: a core.sshCommand -i or
    // a `Host *` IdentityFile would offer them, so ssh reads loopherd's config alone.
    if let Some(missing) = crate::credentials::host_block_missing(paths, herd) {
        bail!("herd {herd} guards merges by credentials: {missing}");
    }
    let ssh_config = crate::credentials::ssh_config(paths);
    // Setting it turns off loopherd's own BatchMode, so a prompt would hang until the git timeout.
    env.push((
        "GIT_SSH_COMMAND".into(),
        format!(
            "ssh -F {} -o IdentitiesOnly=yes -o IdentityAgent=none -o BatchMode=yes",
            crate::shell::quote(&ssh_config.to_string_lossy())
        ),
    ));
    Ok(env)
}

/// Removes its file when dropped, so a broker's pid outlives it only if it is killed.
struct RemovedOnExit(PathBuf);

impl Drop for RemovedOnExit {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// What a serving broker keeps in its lock. Cleared on the way out, so its
/// start marks mislead no older broker after it, and a cleared record on a
/// held lock reads as a broker exiting.
struct LockRecord {
    path: PathBuf,
    text: String,
}

impl LockRecord {
    /// Rewrites the record in place, as renaming over it would drop the lock
    /// on it. Padding a shorter record with blank lines before trimming it
    /// keeps the file from reading empty; a read racing the rewrite can still
    /// mix the old and new changed line or end on a fragment, so readers use
    /// `read_until_agreed`.
    fn write(&self) {
        let Ok(file) = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&self.path)
        else {
            return;
        };
        let old = file.metadata().map_or(0, |m| m.len());
        let mut bytes = self.text.clone().into_bytes();
        bytes.resize(bytes.len().max(old as usize), b'\n');
        if crate::platform::write_all_at(&file, &bytes, 0).is_ok() {
            let _ = file.set_len(self.text.len() as u64);
        }
    }

    fn clear(&self) {
        let _ = std::fs::write(&self.path, "");
    }

    /// Records `file` as the install this broker couldn't move onto, for doctor.
    fn failed(&mut self, file: FileId) {
        let mut text: String = self
            .text
            .lines()
            .filter(|line| !line.starts_with(FAILED))
            .map(|line| format!("{line}\n"))
            .collect();
        text.push_str(&format!("{FAILED}{} {}\n", file.dev, file.ino));
        self.text = text;
        self.write();
    }
}

impl Drop for LockRecord {
    fn drop(&mut self) {
        self.clear();
    }
}

struct Broker<'a> {
    lead: &'a str,
    herd: &'a str,
    host: &'a Host<'a>,
    paths: &'a Paths,
}

impl Broker<'_> {
    /// Request `name` as a job for its lane, or `None` once it is answered
    /// here: refused unread, or because the lead is retired or gave up on it. A request whose
    /// name can't name a reply, or that has a reply already, is only removed;
    /// one that can't be opened yet is left for a later round.
    fn job(
        &self,
        requests: &Arc<Dir>,
        name: &str,
        replies: &Path,
        retired: &dyn Fn() -> bool,
    ) -> Option<Job> {
        let Some(id) = name.strip_suffix(".json").filter(|id| is_id(id)) else {
            requests.remove(name);
            return None;
        };
        // Answered already, but its removal failed, as a reader without delete sharing makes it on Windows.
        if replies.join(format!("{id}.json")).exists() {
            requests.remove(name);
            return None;
        }
        // One marked started may have partly run, so its lane answers it instead.
        if withdrawal_mark(replies, id).exists() && !replies.join(format!("{id}.started")).exists()
        {
            let why = "its lead gave up waiting before it was started, so it never ran";
            write_reply(replies, id, &Reply::Busy(why.into()));
            requests.remove(name);
            return None;
        }
        let reply = match requests.read_request(name) {
            Ok(None) => return None,
            Ok(Some(_)) if retired() => {
                self.refuse_retired(requests, name, id, replies);
                return None;
            }
            Ok(Some(op)) => {
                return Some(Job {
                    requests: requests.clone(),
                    name: name.into(),
                    id: id.into(),
                    op,
                });
            }
            Err(e) => Reply::Refused(format!("{e:#}")),
        };
        write_reply(replies, id, &reply);
        requests.remove(name);
        None
    }

    /// Refuses request `name` as its lead is retired, unless it was withdrawn since it was
    /// read: its client is gone, so nobody would read the reply.
    fn refuse_retired(&self, requests: &Dir, name: &str, id: &str, replies: &Path) {
        if requests.has(name) {
            let why = format!(
                "{} is retired, so its broker takes no new requests",
                self.lead
            );
            write_reply(replies, id, &Reply::Refused(why));
            requests.remove(name);
        }
    }

    /// Carries `job` out and answers it, marking it started first so a lead
    /// that gives up can tell; a request withdrawn before then never runs.
    /// Returns false when it leaves `job` queued instead.
    fn take_up(
        &self,
        ledger: &mut dyn Ledger,
        mailboxes: &dyn Mailboxes,
        job: &Job,
        replies: &Path,
        notes: &HeldNotes,
        stopping: &AtomicBool,
    ) -> bool {
        let Job {
            requests,
            name,
            id,
            op,
        } = job;
        // Read now, not the round's: a request written after a retirement is always refused.
        match retirement(ledger, self.lead) {
            Ok(true) => {
                self.refuse_retired(requests, name, id, replies);
                return true;
            }
            // Left queued: a later round reads the ledger again and decides it.
            // The client withdraws, then reads and removes the note, so a withdrawal between this
            // check and the write leaves a note after the client has gone; prune clears it.
            Err(e) => {
                if requests.has(name) {
                    notes.hold(id, &format!("{e:#}"));
                }
                return false;
            }
            Ok(false) => notes.clear(id),
        }
        // Left in the queue for the broker a restart starts next.
        if stopping.load(Ordering::SeqCst) {
            return false;
        }
        let started = replies.join(format!("{id}.started"));
        let marked = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&started)
            .and_then(|mut file| file.write_all(&start_mark(op)));
        if let Err(e) = marked {
            let why = if e.kind() == std::io::ErrorKind::AlreadyExists {
                interrupted_by_a_dead_broker(self.lead, op)
            } else {
                format!(
                    "the broker couldn't mark {} started, so it didn't run it: {e}",
                    op.command()
                )
            };
            write_reply(replies, id, &Reply::Failed(why));
            requests.remove(name);
            return true;
        }
        // The lead withdraws, then looks for the mark, so marking first leaves no gap.
        // One it couldn't remove is answered by the next round's `job`.
        if !requests.has(name) || withdrawal_mark(replies, id).exists() {
            let _ = std::fs::remove_file(&started);
            return true;
        }
        let reply = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.reply(ledger, mailboxes, op, id)
        }))
        .unwrap_or_else(|_| Reply::Failed("the broker panicked on this request".into()));
        write_reply(replies, id, &reply);
        requests.remove(name);
        true
    }

    fn reply(
        &self,
        ledger: &mut dyn Ledger,
        mailboxes: &dyn Mailboxes,
        op: &Op,
        id: &str,
    ) -> Reply {
        match self.refusal(ledger, mailboxes, op) {
            Ok(Some(why)) => return Reply::Refused(why),
            Ok(None) => {}
            Err(e) => return Reply::Failed(format!("{e:#}")),
        }
        let caller = match self.caller(ledger) {
            Ok(caller) => Caller {
                requested: requested_at(id),
                ..caller
            },
            Err(e) => return Reply::Failed(format!("{e:#}")),
        };
        let mut ctx = Ctx {
            herdr: self.host.herdr,
            ledger,
            shepherd: self.host.shepherd,
            mailboxes,
            handoffs: self.host.handoffs,
            paused: self.host.paused,
            locks: self.host.locks,
            gates: self.host.gates,
            paths: self.paths,
            procs: self.host.procs,
            claude_dir: self.host.claude_dir.clone(),
            caller,
            live: self.host.live,
            backgrounded: self.host.backgrounded,
            spawn_waiter: self.host.spawn_waiter,
            prs: self.host.prs,
            lfs: self.host.lfs,
            elsewhere: self.host.elsewhere.map(|e| e as &dyn Elsewhere),
            reserve: self.host.reserve.map(|r| r as &dyn crate::feed::Reserve),
        };
        let mut kept = Kept::default();
        let carried = op.carry_out(&mut ctx, &mut kept);
        if let Err(e) = &carried
            && kept.out.is_empty()
            && kept.err.is_empty()
        {
            return Reply::Failed(format!("{e:#}"));
        }
        // What it printed before failing is part of the answer, as it is run directly.
        let code = carried.unwrap_or_else(|e| {
            kept.err(&format!("loopherd {}: {e:#}", op.command()));
            1
        });
        Reply::Done {
            out: kept.out.join("\n"),
            err: kept.err.join("\n"),
            code,
        }
    }

    /// The lead as an operation's caller: in its own pane, with the herd its
    /// launch record names.
    fn caller(&self, ledger: &dyn Ledger) -> Result<Caller> {
        let lead = self.lead;
        let record = ledger
            .entries()?
            .remove(lead)
            .ok_or_else(|| anyhow!("{lead} is not in the ledger"))?;
        Ok(Caller {
            pane: Some(record.pane_id),
            socket: record.socket,
            lineage: vec![],
            workspace: Some(record.workspace),
            process: self.host.process,
            lead: Some(ForLead {
                name: lead.into(),
                herd: self.herd.into(),
                elsewhere: false,
            }),
            requested: None,
            requester: None,
        })
    }

    /// Why `op` is outside the lead's reach: its own herd's unretired
    /// workers, and the templates of its herd's file.
    fn refusal(
        &self,
        ledger: &dyn Ledger,
        mailboxes: &dyn Mailboxes,
        op: &Op,
    ) -> Result<Option<String>> {
        let (lead, herd) = (self.lead, self.herd);
        let target = match op.reach() {
            Reach::Herd(other) if other != herd => {
                return Ok(Some(format!(
                    "herd {other} isn't {lead}'s; {lead} reaches only herd {herd}"
                )));
            }
            Reach::Herd(_) => return self.start_refusal(op),
            Reach::Lead if matches!(op, Op::Status { strays: true, .. }) => {
                return Ok(Some(format!(
                    "strays are herdr's agents outside every herd; {lead} sees only herd \
                     {herd}, so run loopherd status without --strays"
                )));
            }
            Reach::Lead => return Ok(None),
            Reach::Member(target) | Reach::AnyMember(target) => target,
        };
        let retired_too = matches!(op.reach(), Reach::AnyMember(_));
        if let Some(why) = op.flag_refusal() {
            return Ok(Some(why.into()));
        }
        let reach = format!("{lead} reaches only herd {herd}'s workers");
        if crate::context::is_shepherd(target) {
            let which = if target == SHEPHERD { "the" } else { "a" };
            let instead = match op {
                Op::Tell { .. } => format!("; {}", crate::tell::SHEPHERDS_ARE_MESSAGED_FROM),
                _ => String::new(),
            };
            return Ok(Some(format!(
                "{target} is {which} shepherd; {reach}{instead}"
            )));
        }
        if target == lead {
            let hint = match op {
                Op::Restart { .. } => "; it restarts itself with loopherd restart --self",
                Op::Retire { .. } => "; retiring a lead is the shepherd's or the human's job",
                _ => "",
            };
            return Ok(Some(format!(
                "{target} is the lead itself; {} reaches only herd {herd}'s workers{hint}",
                op.command()
            )));
        }
        let entries = ledger.entries()?;
        let Some(record) = entries.get(target).filter(|r| retired_too || !r.retired) else {
            let which = if retired_too { "" } else { "unretired " };
            return Ok(Some(format!("no {which}member is named {target}; {reach}")));
        };
        Ok(match record.herd.as_deref() {
            None => Some(format!("{target} is in no herd; {reach}")),
            Some(other) if other != herd => Some(format!("{target} is in herd {other}; {reach}")),
            Some(_) if record.is_lead() => Some(format!("{target} is a lead; {reach}")),
            // A tell, once its PR is up, is how the lead sends a grill's failing PR back to it (D250).
            Some(_)
                if record.attended.is_some()
                    && !matches!(op, Op::Read { .. } | Op::Tell { .. }) =>
            {
                let what_remains = if record.retired {
                    "it is retired, so its release is the shepherd's or the human's"
                } else {
                    "once merged, its done check reaps it, or the shepherd or the human retires it"
                };
                Some(format!(
                    "{target} is attended: the human works in its pane, so {lead} leaves it to them \
                 for its whole life; {what_remains} (D112)"
                ))
            }
            Some(_)
                if record.attended.is_some()
                    && matches!(op, Op::Tell { .. })
                    && !crate::report::any_done_since_start(mailboxes, record) =>
            {
                Some(format!(
                    "{target} is attended and hasn't reported done since its start; tell it only \
                     once its PR is up (D112/D250)"
                ))
            }
            Some(_) if record.may_be_lead() => Some(format!(
                "{target}'s role is from another loopherd version; {reach}"
            )),
            Some(_) => None,
        })
    }

    /// Why `op` would start a worker other than as the herd file says.
    fn start_refusal(&self, op: &Op) -> Result<Option<String>> {
        if let Op::Feed {
            ready_timeout_secs, ..
        }
        | Op::Add {
            ready_timeout_secs, ..
        } = op
            && *ready_timeout_secs > MAX_READY_TIMEOUT_SECS
        {
            return Ok(Some(format!(
                "a ready timeout of {ready_timeout_secs}s is over the {MAX_READY_TIMEOUT_SECS}s a lead may ask for"
            )));
        }
        let Op::Add {
            template,
            claude_args,
            ..
        } = op
        else {
            return Ok(None);
        };
        let herd = self.herd;
        if !claude_args.is_empty() {
            return Ok(Some(format!(
                "a worker's claude args come only from herd {herd}'s file; {} adds without its own",
                self.lead
            )));
        }
        let lead = self.lead;
        Ok(
            match crate::herd::template_attended(self.paths, herd, template).context("herd")? {
                None => Some(format!(
                    "herd {herd} has no template {template}; {lead} adds only its herd's templates"
                )),
                Some(true) => Some(format!(
                    "template {template} is attended, so only the shepherd or the human adds it (D112)"
                )),
                Some(false) => None,
            },
        )
    }
}

/// A folder opened one part at a time without following symlinks, so a
/// lead that can write the parts can't point the broker anywhere else.
#[cfg(unix)]
struct Dir(OwnedFd);

/// On Windows each part opens relative to the last with `FILE_OPEN_REPARSE_POINT`,
/// and a reparse point is refused, so a junction never points the broker elsewhere.
#[cfg(windows)]
struct Dir(std::fs::File);

#[cfg(windows)]
impl Dir {
    /// Opens `root`/`parts`…, creating missing parts; `root` is trusted.
    fn open(root: &Path, parts: &[&str]) -> std::io::Result<Dir> {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Wdk::Storage::FileSystem::{FILE_DIRECTORY_FILE, FILE_OPEN_IF};
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_TRAVERSE,
        };
        let mut dir = Dir(OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(root)?);
        for part in parts {
            let access = FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES;
            let opened =
                windows_dir::open_at(&dir.0, part, access, FILE_OPEN_IF, FILE_DIRECTORY_FILE)?;
            if windows_dir::is_reparse_point(&opened)? {
                return Err(std::io::Error::other(format!("{part} is a reparse point")));
            }
            dir = Dir(opened);
        }
        Ok(dir)
    }

    /// Entries ready to answer, oldest name first; dotfiles are still being written.
    fn names(&self) -> std::io::Result<Vec<String>> {
        let mut names: Vec<String> = windows_dir::list(&self.0)?
            .into_iter()
            .filter(|name| !name.starts_with('.'))
            .collect();
        names.sort();
        Ok(names)
    }

    /// Request `name`, refusing anything but a small regular file of one known op,
    /// or `None` while it can't be opened yet. One held open past the longest a
    /// lead waits for an answer is refused, so it never runs once its lead has given up.
    fn read_request(&self, name: &str) -> Result<Option<Op>> {
        use windows_sys::Wdk::Storage::FileSystem::FILE_OPEN;
        use windows_sys::Win32::Foundation::{
            ERROR_DELETE_PENDING, ERROR_FILE_NOT_FOUND, ERROR_SHARING_VIOLATION,
        };
        use windows_sys::Win32::Storage::FileSystem::{FILE_READ_ATTRIBUTES, FILE_READ_DATA};
        let access = FILE_READ_DATA | FILE_READ_ATTRIBUTES;
        // Opened as any entry, so only what it is refuses it as not a plain file.
        let file = match windows_dir::open_at(&self.0, name, access, FILE_OPEN, 0) {
            Ok(file) => file,
            Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32) => {
                // Unread, so its op's own wait is unknown.
                let remote =
                    crate::worktree::remote_timeout().unwrap_or(crate::worktree::REMOTE_TIMEOUT);
                let longest = longest_wait(remote);
                let past_every_wait = (name.strip_suffix(".json").and_then(requested_at))
                    .and_then(|at| at.elapsed().ok())
                    .is_some_and(|age| age > longest);
                if past_every_wait {
                    bail!(
                        "not run: another process kept it open past the longest a lead waits \
                         for an answer ({}): {e}",
                        humantime::format_duration(longest)
                    );
                }
                return Ok(None);
            }
            // Withdrawn, so no reply: it can't be opened again, and its name goes once let go.
            Err(e)
                if [ERROR_DELETE_PENDING, ERROR_FILE_NOT_FOUND]
                    .map(|code| Some(code as i32))
                    .contains(&e.raw_os_error()) =>
            {
                return Ok(None);
            }
            Err(e) => bail!("not a request: it can't be opened: {e}"),
        };
        let meta = file.metadata().context("not a request")?;
        // A hard link would hand the broker a file the lead can't read itself.
        let links = crate::platform::file_id(&file)
            .context("not a request")?
            .links;
        if windows_dir::is_reparse_point(&file)? || !meta.is_file() || links > 1 {
            bail!("not a request: not a plain file");
        }
        if meta.len() > MAX_REQUEST {
            bail!("not a request: over {MAX_REQUEST} bytes");
        }
        let mut text = vec![];
        file.take(MAX_REQUEST + 1).read_to_end(&mut text)?;
        let request: Request = serde_json::from_slice(&text).context(MALFORMED)?;
        Ok(Some(request.op))
    }

    /// Whether entry `name` is still there, reparse point or not.
    fn has(&self, name: &str) -> bool {
        use windows_sys::Wdk::Storage::FileSystem::FILE_OPEN;
        use windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES;
        windows_dir::open_at(&self.0, name, FILE_READ_ATTRIBUTES, FILE_OPEN, 0).is_ok()
    }

    /// Removes entry `name` itself, never a reparse point's target; a folder only when empty.
    fn remove(&self, name: &str) {
        let _ = windows_dir::remove_at(&self.0, name);
    }
}

/// Opening, listing and removing entries relative to an open folder, as
/// `openat`, `readdir` and `unlinkat` do on Unix.
#[cfg(windows)]
mod windows_dir {
    use std::fs::File;
    use std::io;
    use std::os::windows::fs::MetadataExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle};

    use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
    use windows_sys::Wdk::Storage::FileSystem::{
        FILE_COMPLETE_IF_OPLOCKED, FILE_OPEN, FILE_OPEN_REPARSE_POINT,
        FILE_SYNCHRONOUS_IO_NONALERT, NTCREATEFILE_CREATE_DISPOSITION, NTCREATEFILE_CREATE_OPTIONS,
        NtCreateFile,
    };
    use windows_sys::Win32::Foundation::{
        ERROR_DELETE_PENDING, ERROR_FILE_NOT_FOUND, ERROR_INVALID_FUNCTION,
        ERROR_INVALID_PARAMETER, ERROR_NO_MORE_FILES, ERROR_NOT_SUPPORTED, INVALID_HANDLE_VALUE,
        OBJ_CASE_INSENSITIVE, RtlNtStatusToDosError, STATUS_DELETE_PENDING, UNICODE_STRING,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_ACCESS_RIGHTS, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_READONLY,
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_BASIC_INFO, FILE_DISPOSITION_FLAG_DELETE,
        FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
        FILE_DISPOSITION_INFO, FILE_DISPOSITION_INFO_EX, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_FULL_DIR_INFO, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_WRITE_ATTRIBUTES, FileBasicInfo,
        FileDispositionInfo, FileDispositionInfoEx, FileFullDirectoryInfo,
        FileFullDirectoryRestartInfo, GetFileInformationByHandleEx, ReOpenFile, SYNCHRONIZE,
        SetFileInformationByHandle,
    };
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

    /// Opens entry `name` of `dir` itself, never through a reparse point.
    pub fn open_at(
        dir: &File,
        name: &str,
        access: FILE_ACCESS_RIGHTS,
        disposition: NTCREATEFILE_CREATE_DISPOSITION,
        options: NTCREATEFILE_CREATE_OPTIONS,
    ) -> io::Result<File> {
        // A separator or dot name would reach past the entry, as openat never does.
        if name.is_empty() || name == "." || name == ".." || name.contains(['\\', '/']) {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        let wide: Vec<u16> = name.encode_utf16().collect();
        let bytes = u16::try_from(wide.len() * 2).map_err(|_| io::ErrorKind::InvalidInput)?;
        let object_name = UNICODE_STRING {
            Length: bytes,
            MaximumLength: bytes,
            Buffer: wide.as_ptr().cast_mut(),
        };
        let attributes = OBJECT_ATTRIBUTES {
            Length: std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
            RootDirectory: dir.as_raw_handle(),
            ObjectName: &object_name,
            Attributes: OBJ_CASE_INSENSITIVE,
            ..Default::default()
        };
        let mut handle = std::ptr::null_mut();
        // SAFETY: plain data, valid all zeroes.
        let mut status_block: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
        // SAFETY: every pointer is to a local that outlives the call, and `dir` keeps its handle open.
        let status = unsafe {
            NtCreateFile(
                &mut handle,
                access | SYNCHRONIZE,
                &attributes,
                &mut status_block,
                std::ptr::null(),
                FILE_ATTRIBUTE_NORMAL,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                disposition,
                // An oplock the lead holds must not stall the broker's loop, as O_NONBLOCK keeps a lease from doing on Unix.
                options
                    | FILE_OPEN_REPARSE_POINT
                    | FILE_SYNCHRONOUS_IO_NONALERT
                    | FILE_COMPLETE_IF_OPLOCKED,
                std::ptr::null(),
                0,
            )
        };
        // Mapped apart, as RtlNtStatusToDosError makes it ERROR_ACCESS_DENIED.
        if status == STATUS_DELETE_PENDING {
            return Err(io::Error::from_raw_os_error(ERROR_DELETE_PENDING as i32));
        }
        if status < 0 {
            // SAFETY: takes no pointers.
            let code = unsafe { RtlNtStatusToDosError(status) };
            return Err(io::Error::from_raw_os_error(code as i32));
        }
        // SAFETY: NtCreateFile just returned this handle, owned by nothing else.
        Ok(unsafe { File::from_raw_handle(handle) })
    }

    pub fn is_reparse_point(file: &File) -> io::Result<bool> {
        Ok(file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
    }

    /// The names in `dir`, from the start; a name that isn't UTF-8 is left out.
    pub fn list(dir: &File) -> io::Result<Vec<String>> {
        let mut names = vec![];
        // u64s, so each entry lands aligned as FILE_FULL_DIR_INFO needs.
        let mut buf = vec![0u64; 8192];
        let mut class = FileFullDirectoryRestartInfo;
        loop {
            // SAFETY: `buf` is writable for its whole length, and `dir` keeps its handle open.
            let ok = unsafe {
                GetFileInformationByHandleEx(
                    dir.as_raw_handle(),
                    class,
                    buf.as_mut_ptr().cast(),
                    (buf.len() * 8) as u32,
                )
            };
            if ok == 0 {
                let e = io::Error::last_os_error();
                let ended = [ERROR_NO_MORE_FILES, ERROR_FILE_NOT_FOUND]
                    .map(|code| Some(code as i32))
                    .contains(&e.raw_os_error());
                return if ended { Ok(names) } else { Err(e) };
            }
            class = FileFullDirectoryInfo;
            let mut offset = 0usize;
            loop {
                // SAFETY: the call wrote a chain of entries into `buf`, each at an
                // aligned offset its predecessor's NextEntryOffset gives.
                let start = unsafe { buf.as_ptr().cast::<u8>().add(offset) };
                // SAFETY: as above.
                let entry = unsafe { &*start.cast::<FILE_FULL_DIR_INFO>() };
                // SAFETY: FileNameLength bytes of UTF-16 follow FileName's start,
                // reached from the buffer, which they lie within.
                let name = unsafe {
                    std::slice::from_raw_parts(
                        start
                            .add(std::mem::offset_of!(FILE_FULL_DIR_INFO, FileName))
                            .cast::<u16>(),
                        entry.FileNameLength as usize / 2,
                    )
                };
                if let Ok(name) = String::from_utf16(name)
                    && name != "."
                    && name != ".."
                {
                    names.push(name);
                }
                if entry.NextEntryOffset == 0 {
                    break;
                }
                offset += entry.NextEntryOffset as usize;
            }
        }
    }

    /// The access [`remove_at`] opens an entry with.
    pub const REMOVING: FILE_ACCESS_RIGHTS = DELETE | FILE_READ_ATTRIBUTES;

    /// Removes entry `name` of `dir` by handle; a folder that isn't empty stays.
    pub fn remove_at(dir: &File, name: &str) -> io::Result<()> {
        let entry = open_at(dir, name, REMOVING, FILE_OPEN, 0)?;
        let posix = FILE_DISPOSITION_INFO_EX {
            Flags: FILE_DISPOSITION_FLAG_DELETE
                | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS
                | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
        };
        // SAFETY: `posix` is the struct this class takes, sized to match, and `entry` is open.
        let ok = unsafe {
            SetFileInformationByHandle(
                entry.as_raw_handle(),
                FileDispositionInfoEx,
                (&raw const posix).cast(),
                std::mem::size_of_val(&posix) as u32,
            )
        };
        if ok != 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        // Older Windows and file systems without POSIX deletes refuse the class itself.
        let unsupported = [
            ERROR_INVALID_FUNCTION,
            ERROR_INVALID_PARAMETER,
            ERROR_NOT_SUPPORTED,
        ]
        .map(|code| Some(code as i32))
        .contains(&e.raw_os_error());
        if !unsupported {
            return Err(e);
        }
        mark_deleted(&entry)
    }

    /// Deletes `entry` the pre-POSIX way: its name stays listed until its last handle closes.
    /// A read-only attribute cleared for it is set again when the delete still fails.
    pub fn mark_deleted(entry: &File) -> io::Result<()> {
        // This class can't ignore the read-only attribute, so it is cleared first; never
        // through a hard link, whose attributes are its other names' too.
        let attributes = entry.metadata()?.file_attributes();
        let cleared = if attributes & FILE_ATTRIBUTE_READONLY != 0
            && crate::platform::file_id(entry)?.links == 1
        {
            // Asked for only here: unlike DELETE, the folder's rights can't grant it.
            // SAFETY: `entry` keeps its handle open for the call.
            let writing = unsafe {
                ReOpenFile(
                    entry.as_raw_handle(),
                    FILE_WRITE_ATTRIBUTES,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
                )
            };
            if writing == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: ReOpenFile just returned this handle, owned by nothing else.
            let writing = unsafe { File::from_raw_handle(writing) };
            let writable = match attributes & !FILE_ATTRIBUTE_READONLY {
                0 => FILE_ATTRIBUTE_NORMAL,
                left => left,
            };
            set_attributes(&writing, writable)?;
            Some(writing)
        } else {
            None
        };
        let plain = FILE_DISPOSITION_INFO { DeleteFile: true };
        // SAFETY: `plain` is the struct this class takes, sized to match, and `entry` is open.
        if unsafe {
            SetFileInformationByHandle(
                entry.as_raw_handle(),
                FileDispositionInfo,
                (&raw const plain).cast(),
                std::mem::size_of_val(&plain) as u32,
            )
        } == 0
        {
            let e = io::Error::last_os_error();
            if let Some(writing) = cleared {
                let _ = set_attributes(&writing, attributes);
            }
            return Err(e);
        }
        Ok(())
    }

    fn set_attributes(file: &File, attributes: u32) -> io::Result<()> {
        // Zero times leave them as they are.
        let basic = FILE_BASIC_INFO {
            FileAttributes: attributes,
            ..Default::default()
        };
        // SAFETY: `basic` is the struct this class takes, sized to match, and `file` is open.
        if unsafe {
            SetFileInformationByHandle(
                file.as_raw_handle(),
                FileBasicInfo,
                (&raw const basic).cast(),
                std::mem::size_of_val(&basic) as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(unix)]
impl Dir {
    /// Opens `root`/`parts`…, creating missing parts; `root` is trusted.
    fn open(root: &Path, parts: &[&str]) -> std::io::Result<Dir> {
        let mut dir = Dir(std::fs::File::open(root)?.into());
        for part in parts {
            let name = CString::new(*part)?;
            // SAFETY: both calls take a descriptor `dir` keeps open and a C string.
            let fd = unsafe {
                libc::mkdirat(dir.0.as_raw_fd(), name.as_ptr(), 0o700);
                libc::openat(
                    dir.0.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // SAFETY: openat just returned this descriptor, owned by nothing else.
            dir = Dir(unsafe { OwnedFd::from_raw_fd(fd) });
        }
        Ok(dir)
    }

    /// Entries ready to answer, oldest name first; dotfiles are still being written.
    fn names(&self) -> std::io::Result<Vec<String>> {
        let mut names = vec![];
        // SAFETY: fdopendir takes ownership of the dup, which closedir closes;
        // each entry is read before the next readdir.
        unsafe {
            let fd = libc::fcntl(self.0.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0);
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let dir = libc::fdopendir(fd);
            if dir.is_null() {
                let e = std::io::Error::last_os_error();
                libc::close(fd);
                return Err(e);
            }
            // The dup shares the descriptor's offset, which an earlier listing moved.
            libc::rewinddir(dir);
            loop {
                // readdir returns NULL both at the end and on an error, which only errno tells apart.
                *errno() = 0;
                let entry = libc::readdir(dir);
                if entry.is_null() {
                    let e = std::io::Error::last_os_error();
                    libc::closedir(dir);
                    return match e.raw_os_error() {
                        Some(0) => {
                            names.sort();
                            Ok(names)
                        }
                        _ => Err(e),
                    };
                }
                let name = CStr::from_ptr((*entry).d_name.as_ptr());
                if let Ok(name) = name.to_str()
                    && !name.starts_with('.')
                {
                    names.push(name.to_string());
                }
            }
        }
    }

    /// Request `name`, refusing anything but a small regular file of one known op,
    /// or `None` once it is gone, withdrawn since it was listed.
    fn read_request(&self, name: &str) -> Result<Option<Op>> {
        let c_name = CString::new(name)?;
        // SAFETY: openat on a descriptor `self` keeps open and a C string.
        let fd = unsafe {
            libc::openat(
                self.0.as_raw_fd(),
                c_name.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::NotFound {
                return Ok(None);
            }
            bail!("not a request: not a plain file");
        }
        // SAFETY: openat just returned this descriptor, owned by nothing else.
        let file = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
        let meta = file.metadata().context("not a request")?;
        // A hard link would hand the broker a file the lead can't read itself.
        if !meta.is_file() || meta.nlink() > 1 {
            bail!("not a request: not a plain file");
        }
        if meta.len() > MAX_REQUEST {
            bail!("not a request: over {MAX_REQUEST} bytes");
        }
        let mut text = vec![];
        file.take(MAX_REQUEST + 1).read_to_end(&mut text)?;
        let request: Request = serde_json::from_slice(&text).context(MALFORMED)?;
        Ok(Some(request.op))
    }

    /// Whether entry `name` is still there, symlink or not.
    fn has(&self, name: &str) -> bool {
        let Ok(c_name) = CString::new(name) else {
            return false;
        };
        // SAFETY: fstatat on a descriptor `self` keeps open, a C string and a zeroed stat.
        unsafe {
            let mut stat: libc::stat = std::mem::zeroed();
            libc::fstatat(
                self.0.as_raw_fd(),
                c_name.as_ptr(),
                &mut stat,
                libc::AT_SYMLINK_NOFOLLOW,
            ) == 0
        }
    }

    /// Removes entry `name` itself, never what a symlink names; a folder only when empty.
    fn remove(&self, name: &str) {
        let Ok(c_name) = CString::new(name) else {
            return;
        };
        // SAFETY: unlinkat on a descriptor `self` keeps open and a C string.
        unsafe {
            if libc::unlinkat(self.0.as_raw_fd(), c_name.as_ptr(), 0) != 0 {
                libc::unlinkat(self.0.as_raw_fd(), c_name.as_ptr(), libc::AT_REMOVEDIR);
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn errno() -> *mut libc::c_int {
    // SAFETY: returns this thread's errno, valid for the thread's life.
    unsafe { libc::__errno_location() }
}

#[cfg(all(unix, not(target_os = "linux")))]
fn errno() -> *mut libc::c_int {
    // SAFETY: returns this thread's errno, valid for the thread's life.
    unsafe { libc::__error() }
}

const MALFORMED: &str = "malformed request";

/// A broker older than its lead's loopherd refused a request it can't read.
#[derive(Debug)]
pub struct TooOld(String);

impl std::fmt::Display for TooOld {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TooOld {}

/// Why a request wasn't carried out, or may not have been.
#[derive(Debug)]
pub enum Declined {
    /// Not for now: its lane was full, or the broker stopped before starting it. Asking again may run it.
    Busy(String),
    Refused(String),
    /// It ran and erred, or may have run, or may still run: its broker stopped or timed out
    /// after marking it started, or it couldn't be withdrawn.
    Failed(String),
}

impl std::fmt::Display for Declined {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Declined::Busy(why) | Declined::Refused(why) | Declined::Failed(why) => {
                f.write_str(why)
            }
        }
    }
}

impl std::error::Error for Declined {}

/// The lead's side of the transport: writes requests, reads replies.
pub struct Client {
    lead: String,
    requests: PathBuf,
    replies: PathBuf,
    lock: PathBuf,
    stop: PathBuf,
    restart: PathBuf,
    /// Overrides the op's own wait.
    answer_within: Option<Duration>,
    /// Whether a broker holds the lock: [`held`], but for tests that act between two looks.
    held: Box<dyn Fn(&Path) -> bool + Send + Sync>,
}

impl Client {
    /// The lead this client hands operations to.
    pub fn lead(&self) -> &str {
        &self.lead
    }

    pub fn for_lead(paths: &Paths, lead: &str) -> Client {
        Client {
            lead: lead.into(),
            requests: requests_dir(paths, lead),
            replies: replies_dir(paths, lead),
            lock: lock_file(paths, lead),
            stop: stop_file(paths, lead),
            restart: restart_file(paths, lead),
            answer_within: None,
            held: Box::new(held),
        }
    }

    /// Hands `op` to the broker and waits for its answer. Fails at once when
    /// no broker runs, and as soon as one stops without answering, unless a
    /// restart is replacing it, then withdraws the request so no later
    /// broker carries it out.
    pub fn call(&self, op: &Op) -> Result<(String, String, i32)> {
        let lead = &self.lead;
        if !(self.held)(&self.lock) && live_stop(&self.stop, &self.restart).is_none() {
            bail!(
                "no broker is running for {lead}, so it can't {}: \
                 the shepherd's loopherd revive --name {lead} starts it",
                op.command()
            );
        }
        let id = new_id();
        write_atomically(
            &self.requests,
            &id,
            &serde_json::to_vec(&Request { op: op.clone() })?,
        )
        .with_context(|| format!("hand {} to {lead}'s broker", op.command()))?;
        let answer = self.answer(&id, op);
        if answer.is_err() {
            let _ = std::fs::remove_file(self.requests.join(format!("{id}.json")));
        }
        answer
    }

    fn answer(&self, id: &str, op: &Op) -> Result<(String, String, i32)> {
        let lead = &self.lead;
        let reply = self.replies.join(format!("{id}.json"));
        let answer_within = self
            .answer_within
            .unwrap_or_else(|| op.answer_within(broker_remote_timeout(&self.lock)));
        let given_up = Instant::now() + answer_within;
        let note = held_note(&self.replies, id);
        let mark = self.replies.join(format!("{id}.started"));
        let check = match op {
            Op::Report { .. } => {
                format!("check loopherd reports --all {lead} before reporting again")
            }
            _ => "check before asking again".into(),
        };
        // Declined, so a caller that asks again after other errors never runs it twice.
        let may_run = |why: String| Err(Declined::Failed(why).into());
        loop {
            // Both before the reply, which a broker writes before freeing its lock; the stop
            // before the lock, which a restart's new broker holds before the stop goes.
            let restarting = live_stop(&self.stop, &self.restart).is_some();
            let stopped = !restarting && !(self.held)(&self.lock);
            if let Ok(text) = std::fs::read(&reply) {
                let _ = std::fs::remove_file(&note);
                let reply = serde_json::from_slice(&text).with_context(|| {
                    format!(
                        "{lead}'s broker answered {} in a form this loopherd can't read, so it may \
                         run an older loopherd; the shepherd can restart it with loopherd \
                         broker-restart {lead}",
                        op.command()
                    )
                })?;
                return match reply {
                    Reply::Done { out, err, code } => Ok((out, err, code)),
                    // This client wrote a well-formed request, so only an older broker can't read it.
                    Reply::Refused(why) if why.starts_with(MALFORMED) => Err(TooOld(format!(
                        "{lead}'s broker predates this loopherd, so it can't {}; the shepherd must \
                         restart it with loopherd broker-restart {lead}",
                        op.command()
                    ))
                    .into()),
                    Reply::Refused(why) => Err(Declined::Refused(format!(
                        "{lead}'s broker refused {}: {why}",
                        op.command()
                    ))
                    .into()),
                    Reply::Busy(why) => Err(Declined::Busy(format!(
                        "{lead}'s broker refused {}: {why}",
                        op.command()
                    ))
                    .into()),
                    Reply::Failed(why) => Err(Declined::Failed(why).into()),
                };
            }
            if stopped {
                // The lock again after the mark: a broker revived meanwhile, which takes the
                // lock before marking, may have marked it itself and will answer it.
                // Not withdrawn yet, as that broker answers only a request still there.
                let marked = mark.exists();
                if (self.held)(&self.lock) || live_stop(&self.stop, &self.restart).is_some() {
                    continue;
                }
                if marked {
                    return Err(Declined::Failed(format!(
                        "{}; the shepherd's loopherd revive --name {lead} starts the broker again",
                        interrupted_by_a_dead_broker(lead, op)
                    ))
                    .into());
                }
                // Withdrawn before the last look for the mark, as below: a broker revived since
                // the lock was looked at may have marked it.
                let withdrawal = self.withdraw(id);
                if reply.exists() {
                    std::thread::sleep(Duration::from_millis(20));
                    continue;
                }
                if mark.exists() {
                    return may_run(format!(
                        "{lead}'s broker stopped before answering {}, and one started since may be \
                         carrying it out, so {check}, and check the broker with loopherd doctor",
                        op.command()
                    ));
                }
                if let Err(e) = withdrawal {
                    return may_run(format!(
                        "{lead}'s broker stopped before answering {}, and it couldn't be withdrawn \
                         ({e}), so the next broker may still run it; {check}",
                        op.command()
                    ));
                }
                bail!(
                    "{lead}'s broker stopped before answering {}: \
                     the shepherd's loopherd revive --name {lead} starts it again",
                    op.command()
                );
            }
            if Instant::now() >= given_up {
                // Withdrawn before looking for the mark, so a broker that hasn't marked it won't run it.
                let withdrawal = self.withdraw(id);
                if reply.exists() {
                    std::thread::sleep(Duration::from_millis(20));
                    continue;
                }
                let waited = humantime::format_duration(answer_within);
                if mark.exists() || !marks_starts(&self.lock) {
                    return may_run(format!(
                        "{lead}'s broker didn't answer {} within {waited}; it may still be carrying it out, \
                         so {check}, and check the broker with loopherd doctor",
                        op.command(),
                    ));
                }
                if let Err(e) = withdrawal {
                    let _ = std::fs::remove_file(&note);
                    return may_run(format!(
                        "{lead}'s broker didn't start {} within {waited}, and it couldn't be \
                         withdrawn ({e}), so the broker may still run it; {check}",
                        op.command(),
                    ));
                }
                let why = match std::fs::read_to_string(&note) {
                    Ok(e) => format!("it couldn't read the ledger: {e}"),
                    Err(_) => "the broker is busy with an earlier request; ask again later".into(),
                };
                let _ = std::fs::remove_file(&note);
                bail!(
                    "{lead}'s broker didn't start {} within {waited}, so it was not started and is \
                     withdrawn: {why}",
                    op.command(),
                );
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Withdraws request `id`, so no broker that hasn't started it runs it. One that can't be
    /// removed, as one held open without delete sharing on Windows, gets a withdrawal mark
    /// instead; fails when a broker may yet run it, the mark unwritten or the broker too old for it.
    fn withdraw(&self, id: &str) -> std::io::Result<()> {
        match std::fs::remove_file(self.requests.join(format!("{id}.json"))) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                let marked = std::fs::write(withdrawal_mark(&self.replies, id), "");
                match marked.is_ok() && lock_says(&self.lock, WITHDRAWALS) {
                    true => Ok(()),
                    false => Err(e),
                }
            }
            _ => Ok(()),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    op: Op,
}

/// The broker of the lead running this loopherd, process `me`: the lead
/// whose sandboxed Claude is an ancestor, else the unretired lead the ledger
/// has in `pane`. Asks herdr nothing; a ledger it can't read names no lead.
/// A lead from another config dir falls back to the pane alone. `shepherd`
/// skips that fallback: the shepherd's pane may carry a dead lead's old id
/// after a herdr restart, but an ancestor can't be forged.
#[cfg(test)]
fn route(
    paths: &Paths,
    ledger: &dyn Ledger,
    procs: &dyn Procs,
    me: u32,
    pane: Option<&tool_hook::Pane>,
    shepherd: impl FnOnce() -> bool,
) -> Option<Client> {
    let found = find_lead(paths, ledger, procs, me, pane, shepherd)?;
    Some(Client::for_lead(paths, found.lead()))
}

/// How [`find_lead`] placed a lead here.
pub enum Found {
    /// A lead's Claude is an ancestor.
    Lineage(String),
    /// The ledger has the lead's unretired record in this pane, its Claude
    /// recorded as `process`.
    Pane {
        lead: String,
        process: Option<Process>,
    },
}

impl Found {
    pub fn lead(&self) -> &str {
        match self {
            Found::Lineage(lead) => lead,
            Found::Pane { lead, .. } => lead,
        }
    }
}

/// The lead whose Claude is an ancestor of `me`, else, unless `shepherd`
/// says this is the shepherd's pane, the unretired lead the ledger has in `pane`.
pub fn find_lead(
    paths: &Paths,
    ledger: &dyn Ledger,
    procs: &dyn Procs,
    me: u32,
    pane: Option<&tool_hook::Pane>,
    shepherd: impl FnOnce() -> bool,
) -> Option<Found> {
    if let Some(lead) = sandbox::calling_lead(paths, ledger, procs, me)
        .ok()
        .flatten()
    {
        return Some(Found::Lineage(lead));
    }
    if shepherd() {
        return None;
    }
    let record = tool_hook::lead_in(ledger, pane?).ok()??;
    (!record.retired).then_some(Found::Pane {
        lead: record.name,
        process: record.process,
    })
}

/// Starts lead `lead`'s broker unless one runs, saying whether it started one.
pub type StartBroker = fn(&Paths, &str) -> Result<bool>;

/// Restarts a lead's broker, or starts one when none runs, as [`restart_broker`] does,
/// giving up on the old one after the duration given.
pub type RestartBroker = fn(&Paths, &str, Duration) -> Result<()>;

/// How long `start` waits for the broker it started to take its lock.
const START_TIMEOUT: Duration = Duration::from_secs(5);

/// Starts `loopherd broker <lead>` detached, in a session of its own, unless
/// a broker already serves `lead`, and waits until it serves. Fails, naming
/// the holder, when the lock stays held with nothing recorded in it.
pub fn start(paths: &Paths, lead: &str) -> Result<bool> {
    start_from(
        paths,
        lead,
        std::env::current_exe(),
        &spawnable,
        &mut |exe| spawn(paths, lead, exe).map(|_| ()),
    )
}

fn start_from(
    paths: &Paths,
    lead: &str,
    current_exe: std::io::Result<PathBuf>,
    exists: &dyn Fn(&Path) -> bool,
    spawn: &mut dyn FnMut(&Path) -> Result<()>,
) -> Result<bool> {
    let exe = runnable_from(current_exe, exists).with_context(|| {
        format!("{lead}'s broker can't start; run loopherd revive --name {lead} to try again")
    })?;
    start_with(paths, lead, &process::ProcFs, START_TIMEOUT, &mut || {
        spawn(&exe)
    })
}

/// This binary, or once a reinstall has moved a new one over it, the executable file now
/// at its path, or `loopherd` on PATH when there is none.
pub fn runnable_exe() -> Result<PathBuf> {
    runnable_from(std::env::current_exe(), &spawnable)
}

fn runnable_from(
    current_exe: std::io::Result<PathBuf>,
    exists: &dyn Fn(&Path) -> bool,
) -> Result<PathBuf> {
    Ok(runnable(
        current_exe.context("find the loopherd binary")?,
        exists,
    ))
}

fn runnable(exe: PathBuf, exists: &dyn Fn(&Path) -> bool) -> PathBuf {
    match replaced_path(&exe) {
        Some(path) if exists(path) => path.into(),
        Some(_) => PathBuf::from("loopherd"),
        None => exe,
    }
}

/// Whether a spawn of the file at `path` can run it: an install caught half done
/// may leave an empty one.
fn spawnable(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|m| m.is_file() && m.len() > 0 && crate::platform::executable(&m))
}

/// The path `exe` had before a reinstall renamed over it, or `None` when none did.
fn replaced_path(exe: &Path) -> Option<&Path> {
    let path = exe
        .as_os_str()
        .as_encoded_bytes()
        .strip_suffix(DELETED.as_bytes())?;
    // SAFETY: the bytes are an OsStr's, cut just before DELETED, which is non-empty UTF-8.
    Some(Path::new(unsafe {
        OsStr::from_encoded_bytes_unchecked(path)
    }))
}

/// What Linux appends to `current_exe` once a reinstall renamed over the running file.
const DELETED: &str = " (deleted)";

/// Names the install a broker re-execed, as `<dev> <ino> <path>`, which the
/// new image can't learn from its own once another install lands while it starts.
const STARTED_FROM_ENV: &str = "LOOPHERD_BROKER_STARTED_FROM";

/// Where a broker was started from.
pub struct Origin {
    /// The path it was started at, as it was before any reinstall.
    pub path: PathBuf,
    /// The install a moving broker re-execed, which may be a script that execs another.
    pub moved_onto: Option<FileId>,
}

/// Where this broker was started from: the install a moving broker
/// re-execed, else this binary. Call before any thread starts.
pub fn origin() -> Option<Origin> {
    let passed = std::env::var_os(STARTED_FROM_ENV);
    // SAFETY: no thread runs yet to read the environment.
    unsafe { std::env::remove_var(STARTED_FROM_ENV) };
    let moved = passed.filter(|_| std::env::var_os(LOCK_FD_ENV).is_some());
    if let Some(moved) = moved.as_deref().and_then(moved_from) {
        return Some(moved);
    }
    let exe = std::env::current_exe().ok()?;
    let path = replaced_path(&exe).map(Path::to_path_buf).unwrap_or(exe);
    Some(Origin {
        path,
        moved_onto: None,
    })
}

#[cfg(windows)]
fn moved_from(_: &std::ffi::OsStr) -> Option<Origin> {
    None
}

#[cfg(unix)]
fn moved_from(passed: &std::ffi::OsStr) -> Option<Origin> {
    use std::os::unix::ffi::OsStrExt;
    let mut fields = passed.as_bytes().splitn(3, |&b| b == b' ');
    let mut number = || std::str::from_utf8(fields.next()?).ok()?.parse().ok();
    let (dev, ino) = (number()?, number()?);
    Some(Origin {
        path: std::ffi::OsStr::from_bytes(fields.next()?).into(),
        moved_onto: Some(FileId { dev, ino }),
    })
}

fn start_with(
    paths: &Paths,
    lead: &str,
    procs: &dyn Procs,
    wait: Duration,
    spawn: &mut dyn FnMut() -> Result<()>,
) -> Result<bool> {
    validate_name(lead)?;
    let lock = lock_file(paths, lead);
    // A held lock with no record is a broker exiting (or one just starting, or one that records nothing).
    let given_up = Instant::now() + wait;
    while held(&lock) {
        if std::fs::metadata(&lock).is_ok_and(|m| m.len() > 0) {
            return Ok(false);
        }
        if Instant::now() >= given_up {
            let recorded = serving_pid(paths, lead);
            let cmdline = recorded.and_then(|pid| procs.cmdline(pid));
            let pid = recorded.filter(|_| cmdline.as_deref().is_some_and(|a| is_broker(a, lead)));
            let (holder, fix) = match pid {
                Some(pid) => (
                    format!("pid {pid}"),
                    format!("run loopherd broker-restart {lead} to replace it"),
                ),
                None => (
                    format!(
                        "a process that recorded no pid{}",
                        not_a_broker(recorded, cmdline.is_some(), lead)
                    ),
                    format!(
                        "stop it yourself (pgrep -f 'loopherd broker {lead}' finds it), then run \
                         loopherd broker-restart {lead}; with none to find, the lock is held by \
                         a lead's loopherd, so try again once that command ends"
                    ),
                ),
            };
            return Err(LockHeld {
                pid,
                why: format!(
                    "{} is held by {holder}, which records nothing in it and didn't let it go \
                     within {}; {fix}",
                    lock.display(),
                    humantime::format_duration(wait)
                ),
            }
            .into());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    spawn()?;
    Ok(true)
}

/// `start` found a lead's lock held with nothing recorded in it past the wait,
/// so no broker starts until its holder lets go.
#[derive(Debug)]
pub struct LockHeld {
    /// The pid `lead`'s broker recorded, while that pid still runs as its broker: one stuck
    /// exiting, which `broker-restart` replaces. Without one, the holder may not be a broker.
    pub pid: Option<u32>,
    pub why: String,
}

impl LockHeld {
    /// Who holds the lock, as a warning's reason that no broker started.
    pub fn holder(&self) -> String {
        match self.pid {
            Some(pid) => format!("a broker (pid {pid}) still holds its lock with nothing recorded"),
            None => "something that recorded no pid still holds its lock".into(),
        }
    }
}

impl std::fmt::Display for LockHeld {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.why)
    }
}

impl std::error::Error for LockHeld {}

/// A restart refused because another `broker-restart` of `lead` is running.
#[derive(Debug)]
pub struct RestartRunning {
    lead: String,
}

impl std::fmt::Display for RestartRunning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "another loopherd broker-restart {} is running",
            self.lead
        )
    }
}

impl std::error::Error for RestartRunning {}

/// The broker serving once a start returns.
#[derive(Debug, Clone, Copy)]
enum Started {
    Own(u32),
    /// Another broker took the lock first, as a `revive` or `lead` may in a restart's gap.
    Another(u32),
}

/// The variables naming the dirs a broker shares with its lead's loopherd.
const DIR_VARS: [&str; 4] = [
    "LOOPHERD_CONFIG_DIR",
    "XDG_CONFIG_HOME",
    "XDG_STATE_HOME",
    "CLAUDE_CONFIG_DIR",
];

/// Moves this process, `lead`'s broker, from the dir it was started in, which
/// a retire may delete, to its herd's main checkout, or to a
/// [lasting dir](crate::dirs::lasting) while that can't be entered.
pub fn leave_callers_dir(paths: &Paths, lead: &str) -> Result<()> {
    let repo = sandbox::Lead::kept(paths, lead)?
        .and_then(|kept| crate::herd::repo(paths, &kept.herd).ok())
        .filter(|repo| repo.is_absolute());
    if repo.is_some_and(|repo| std::env::set_current_dir(repo).is_ok()) {
        return Ok(());
    }
    let dir = crate::dirs::lasting(crate::dirs::env);
    std::env::set_current_dir(&dir).with_context(|| format!("enter {}", dir.display()))
}

/// Set for a broker whose stderr is its starter's [`errors_file`], not one a person gave it.
const START_ERRORS_ENV: &str = "LOOPHERD_BROKER_START_ERRORS";

/// Whether this broker's stderr is its starter's [`errors_file`], as
/// [`START_ERRORS_ENV`] says, which this removes so nothing it starts sees it.
/// Call before any thread starts.
pub fn says_start_errors() -> bool {
    let set = std::env::var_os(START_ERRORS_ENV).is_some();
    // SAFETY: no thread runs yet to read the environment.
    unsafe { std::env::remove_var(START_ERRORS_ENV) };
    set
}

/// Starts `loopherd broker <lead>` detached and waits until it, or another, serves.
fn spawn(paths: &Paths, lead: &str, exe: &Path) -> Result<Started> {
    let said = errors_file(paths);
    let stderr = said.as_ref().and_then(|said| said.try_clone().ok());
    let mut command = std::process::Command::new(exe);
    command
        .args(["broker", lead])
        .env_remove("HERDR_PANE_ID")
        .env(START_ERRORS_ENV, "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(stderr.map_or_else(std::process::Stdio::null, Into::into));
    // The broker leaves this dir, which would change what a relative one names.
    for name in DIR_VARS {
        if let Some(dir) = std::env::var_os(name).filter(|dir| !dir.is_empty()) {
            command.env(name, std::path::absolute(dir)?);
        }
    }
    let child = spawn_detached(&mut command).with_context(|| {
        format!(
            "start {} broker {lead}; run loopherd broker-restart {lead} to try again",
            exe.display()
        )
    })?;
    serving_once_started(paths, lead, child, said)
}

/// An unnamed file for a broker's stderr, as a pipe would break its writes once
/// its starter exits. It is beside the broker's lock, not in the temp dir: a
/// full disk under it panics the broker's warnings, and that one stops it anyway.
/// The broker lets go of it once it serves.
/// None if it can't be made, which costs only the reason a start failed.
fn errors_file(paths: &Paths) -> Option<std::fs::File> {
    let dir = dir(paths);
    std::fs::create_dir_all(&dir).ok()?;
    tempfile::tempfile_in(dir).ok()
}

/// The error a broker that exited left in `said`, its stderr, without the
/// command's own prefix; else the first line there, if any.
fn first_error(mut said: std::fs::File) -> Option<String> {
    use std::io::Seek;
    let mut bytes = vec![];
    said.rewind().ok()?;
    said.take(4096).read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let first = lines.clone().next()?;
    let error = lines.find_map(|line| line.strip_prefix("loopherd broker: "));
    Some(error.unwrap_or(first).to_string())
}

/// Starts `command` in a session of its own, which outlives the shell that started it.
#[cfg(unix)]
fn spawn_detached(command: &mut std::process::Command) -> std::io::Result<std::process::Child> {
    // SAFETY: setsid is async-signal-safe.
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(command, || match libc::setsid() {
            -1 => Err(std::io::Error::last_os_error()),
            _ => Ok(()),
        });
    }
    command.spawn()
}

/// Starts `command` on a console no window shows, which the console programs
/// it starts inherit, in a process group of its own, and out of this process's
/// job where the job lets it break away.
#[cfg(windows)]
fn spawn_detached(command: &mut std::process::Command) -> std::io::Result<std::process::Child> {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::Foundation::{
        ERROR_ACCESS_DENIED, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
    };
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW,
    };
    // An inherited handle stays inheritable, so a piping caller of this process
    // would wait on its output until the broker exits; std re-duplicates stdio per child.
    for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: GetStdHandle takes no pointers, and a std handle stays open while this process runs.
        unsafe {
            let handle = GetStdHandle(id);
            if !handle.is_null() && handle != INVALID_HANDLE_VALUE {
                SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
    // Without a console, each console program it starts would open a window.
    let detached = CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP;
    match command
        .creation_flags(detached | CREATE_BREAKAWAY_FROM_JOB)
        .spawn()
    {
        // A job without JOB_OBJECT_LIMIT_BREAKAWAY_OK refuses the breakaway itself.
        Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) => {
            command.creation_flags(detached).spawn()
        }
        spawned => spawned,
    }
}

/// Waits until `child`, started as `lead`'s broker, or another broker serves.
fn serving_once_started(
    paths: &Paths,
    lead: &str,
    mut child: std::process::Child,
    said: Option<std::fs::File>,
) -> Result<Started> {
    let given_up = Instant::now() + START_TIMEOUT;
    loop {
        let serving = serving_pid(paths, lead).filter(|_| running(paths, lead));
        let exited = child.try_wait()?;
        match (serving, exited) {
            (Some(pid), _) if pid == child.id() => return Ok(Started::Own(pid)),
            // Another broker serves, as when this one lost the lock to it.
            (Some(pid), Some(_)) => return Ok(Started::Another(pid)),
            (None, Some(status)) if !running(paths, lead) => match said.and_then(first_error) {
                Some(why) => bail!(
                    "it exited at once ({status}): {why}; once that is fixed, run loopherd \
                     broker-restart {lead} to start it"
                ),
                None => bail!(
                    "it exited at once ({status}); run loopherd broker {lead} to see why, \
                     then loopherd broker-restart {lead} to start it"
                ),
            },
            _ => {}
        }
        if Instant::now() >= given_up {
            bail!(
                "it didn't take {} within {}, which a lead's loopherd may hold; run loopherd \
                 broker-restart {lead} to try again",
                lock_file(paths, lead).display(),
                humantime::format_duration(START_TIMEOUT)
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Names the descriptor of the lock a broker hands the loopherd it re-execs.
pub const LOCK_FD_ENV: &str = "LOOPHERD_BROKER_LOCK_FD";

/// How long a new install has to pass its startup check before a broker moves onto it.
#[cfg(unix)]
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Replaces this process with `exe` serving `lead`, handing it `lock` so no
/// client sees the lead without a broker. First runs `exe broker <lead>
/// --check`, so a binary that is missing, can't run, or can't serve `lead`'s
/// config leaves this one serving. `exe` gets `outer_env` back as this
/// broker was started with it, unset where it was unset. Returns only when
/// `exe` couldn't take over.
#[cfg(unix)]
pub fn reexec(
    exe: &Path,
    lead: &str,
    lock: &Lock,
    outer_env: &[(String, Option<std::ffi::OsString>)],
) -> anyhow::Error {
    use std::os::unix::process::CommandExt;
    let probed = FileId::of(exe);
    let checked = probe(exe, lead);
    // A missing file isn't a change to follow, as there is nothing to probe next.
    let Some(now) = FileId::of(exe) else {
        return Vanished(exe.to_path_buf()).into();
    };
    // Compared first: a check that failed judged a file no longer installed.
    let Some(file) = probed.filter(|&file| now == file) else {
        return ChangedDuringCheck(exe.to_path_buf()).into();
    };
    if let Err(e) = checked {
        return e;
    }
    let fd = lock.as_raw_fd();
    // SAFETY: fcntl only changes close-on-exec on a descriptor `lock` keeps open.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, 0) } != 0 {
        return anyhow!(std::io::Error::last_os_error()).context("hand over the broker's lock");
    }
    let mut command = std::process::Command::new(exe);
    for (name, value) in outer_env {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    command
        .args(["broker", lead])
        .env(LOCK_FD_ENV, fd.to_string());
    let mut origin = std::ffi::OsString::from(format!("{} {} ", file.dev, file.ino));
    origin.push(exe);
    let e = command.env(STARTED_FROM_ENV, origin).exec();
    // SAFETY: as above; children started later must not hold the lock.
    unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    // A failed exec leaves SIGPIPE at its default, which Rust's runtime had ignored.
    // SAFETY: setting a signal's disposition to ignore has no preconditions.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
    anyhow!(e).context(format!("exec {}", exe.display()))
}

#[cfg(windows)]
pub fn reexec(
    _: &Path,
    _: &str,
    _: &Lock,
    _: &[(String, Option<std::ffi::OsString>)],
) -> anyhow::Error {
    crate::platform::unsupported("a broker's re-exec").into()
}

/// An install replaced while it was probed, which the next look probes afresh.
#[derive(Debug)]
struct ChangedDuringCheck(PathBuf);

impl std::fmt::Display for ChangedDuringCheck {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} changed during its startup check", self.0.display())
    }
}

impl std::error::Error for ChangedDuringCheck {}

/// An install gone after its check, which isn't judged failed: the same file
/// may come back.
#[derive(Debug)]
struct Vanished(PathBuf);

impl std::fmt::Display for Vanished {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}, which vanished during its startup check",
            self.0.display()
        )
    }
}

impl std::error::Error for Vanished {}

#[cfg(unix)]
fn probe(exe: &Path, lead: &str) -> Result<()> {
    let mut child = std::process::Command::new(exe)
        .args(["broker", lead, "--check"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .with_context(|| format!("run {}", exe.display()))?;
    // Read aside: a child leaving its stderr to a process of its own must not block the broker.
    let (said_tx, said_rx) = mpsc::channel();
    if let Some(stderr) = child.stderr.take() {
        std::thread::spawn(move || {
            let mut said = String::new();
            let _ = stderr.take(4096).read_to_string(&mut said);
            let _ = said_tx.send(said);
        });
    }
    let given_up = Instant::now() + PROBE_TIMEOUT;
    loop {
        if let Some(status) = child.try_wait()? {
            if status.success() {
                return Ok(());
            }
            let said = said_rx
                .recv_timeout(Duration::from_millis(500))
                .unwrap_or_default();
            let said = match said.trim() {
                "" => String::new(),
                said => format!(": {said}"),
            };
            bail!(
                "{} failed its startup check ({status}){said}",
                exe.display()
            );
        }
        if Instant::now() >= given_up {
            let _ = child.kill();
            let _ = child.wait();
            bail!(
                "{}'s startup check didn't finish within {}",
                exe.display(),
                humantime::format_duration(PROBE_TIMEOUT)
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The lock file the broker that re-execed this process handed it, named
/// by [`LOCK_FD_ENV`], which this removes so nothing it starts sees it.
/// Call before any thread starts.
#[cfg(unix)]
pub fn inherited_lock() -> Option<std::fs::File> {
    let fd: i32 = std::env::var(LOCK_FD_ENV).ok()?.parse().ok()?;
    // SAFETY: no thread runs yet to read the environment.
    unsafe { std::env::remove_var(LOCK_FD_ENV) };
    // SAFETY: F_GETFD only reads the flags, failing on a descriptor that isn't open.
    if fd <= 2 || unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
        return None;
    }
    // SAFETY: open and handed over for this process to own; set close-on-exec again at once.
    let file = unsafe { std::fs::File::from_raw_fd(fd) };
    unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    Some(file)
}

#[cfg(windows)]
pub fn inherited_lock() -> Option<std::fs::File> {
    None
}

/// `file` as `lead`'s lock, when it is that lock file and holds its flock.
fn adopt_lock(paths: &Paths, lead: &str, file: std::fs::File) -> Option<Lock> {
    let held = FileId::of_file(&file)?;
    if Some(held) != FileId::of(&lock_file(paths, lead)) {
        return None;
    }
    Lock::try_take_keeping_contents(file).ok().flatten()
}

/// Stops lead `lead`'s broker once its request in flight is answered, then
/// starts one from this loopherd's binary; with none running, just starts one.
/// Requests still queued wait for the new broker. Gives up, leaving the old
/// one running, after `within`, or at once when a new one couldn't take on the
/// lead's environment. Until one succeeds or a broker starts, a restart is
/// [owed](restart_owed) once this one ends.
/// `exe` is resolved by the caller up front, since a reinstall during the wait
/// renames over it.
pub fn restart_broker(
    paths: &Paths,
    lead: &str,
    exe: &Path,
    within: Duration,
    sink: &mut dyn Sink,
) -> Result<()> {
    let path = std::env::var_os("PATH");
    restart_broker_with(
        paths,
        lead,
        &process::ProcFs,
        within,
        exe,
        path.as_deref(),
        sink,
        &mut || spawn(paths, lead, exe),
    )
}

/// `path` is the PATH a bare `exe` is found on, as the start spawning it finds it.
#[allow(clippy::too_many_arguments)]
fn restart_broker_with(
    paths: &Paths,
    lead: &str,
    procs: &dyn Procs,
    within: Duration,
    exe: &Path,
    path: Option<&OsStr>,
    sink: &mut dyn Sink,
    start: &mut dyn FnMut() -> Result<Started>,
) -> Result<()> {
    validate_name(lead)?;
    // Held until it returns: what makes its stop live, to brokers and to leads in any pid namespace.
    // Records this process, as a lead holding the lock can't, so a lead's hold hides no restart owed.
    let restart = restart_file(paths, lead);
    let Some(_restarting) = take_lock_at(&restart, Lock::try_take)? else {
        if restart_under_way(paths, lead) {
            return Err(RestartRunning { lead: lead.into() }.into());
        }
        bail!(
            "another loopherd broker-restart {lead} is running, or a process (a sandboxed lead's \
             loopherd, say) holds {} locked",
            restart.display()
        );
    };
    owe_any_restart(paths, lead)?;
    owe_restart_for_record(paths, lead)?;
    let stop = stop_file(paths, lead);
    // A killed restart's leftover, which a broker given its pid would obey.
    let _ = std::fs::remove_file(&stop);
    // A broker that just took its lock writes its pid a moment later, and one exiting has removed it.
    let given_up = Instant::now() + START_TIMEOUT;
    let old = loop {
        if !running(paths, lead) {
            let started = start().with_context(|| format!("start {lead}'s broker"))?;
            pay_off_restart(paths, lead, |owed| matches!(owed, Owed::Any));
            sink.out(&format!("started {lead}'s broker: pid {}", started.pid()));
            warn_of_another_binary(paths, lead, started, exe, path, sink);
            return Ok(());
        }
        let recorded = serving_pid(paths, lead);
        let cmdline = recorded.and_then(|pid| procs.cmdline(pid));
        if let Some(pid) =
            recorded.filter(|_| cmdline.as_deref().is_some_and(|a| is_broker(a, lead)))
        {
            break pid;
        }
        if Instant::now() >= given_up {
            bail!(
                "{lead}'s broker lock is held by a process that recorded no pid{}: a broker that \
                 predates loopherd broker-restart, which can't be asked to stop, or a lead's \
                 loopherd that holds it locked. Stop such a broker yourself (pgrep -f 'loopherd \
                 broker {lead}' finds it); with none to find, the lock is the lead's, so run \
                 loopherd broker-restart {lead} again once its loopherd command ends",
                not_a_broker(recorded, cmdline.is_some(), lead)
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    // Again: a broker that was still starting as this began has cleared it since.
    owe_any_restart(paths, lead)?;
    // What a new broker would fail on at once, so the old one isn't stopped for nothing.
    lead_env(paths, lead).with_context(|| {
        format!(
            "{lead}'s broker (pid {old}) is left running, as a new one couldn't start; once that \
             is fixed, run loopherd broker-restart {lead}"
        )
    })?;
    write_replacing(&stop, &old.to_string())?;
    sink.out(&format!(
        "asked {lead}'s broker (pid {old}) to stop once its request in flight is answered"
    ));
    // Not "while the lock is held": a revive's broker may take it as soon as the old one exits.
    let old_serves = || running(paths, lead) && serving_pid(paths, lead) == Some(old);
    let given_up = Instant::now() + within;
    while old_serves() {
        if Instant::now() >= given_up {
            let _ = std::fs::remove_file(&stop);
            // A broker that stopped at the bound holds its lock until its lanes are joined.
            let grace = Instant::now() + STOP_GRACE;
            while old_serves() && Instant::now() < grace {
                std::thread::sleep(Duration::from_millis(20));
            }
            if old_serves() {
                bail!(
                    "{lead}'s broker (pid {old}) didn't stop within {}, so it is left running; \
                     run loopherd broker-restart {lead} again once its request is answered",
                    humantime::format_duration(within)
                );
            }
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    wait_out_an_exiting_broker(paths, lead);
    let started = start();
    let _ = std::fs::remove_file(&stop);
    let new = started.with_context(|| {
        format!(
            "{lead}'s broker (pid {old}) stopped, but none started in its place, so {lead} has \
             no broker"
        )
    })?;
    pay_off_restart(paths, lead, |owed| matches!(owed, Owed::Any));
    sink.out(&format!(
        "restarted {lead}'s broker: pid {old} stopped, pid {} serves",
        new.pid()
    ));
    warn_of_another_binary(paths, lead, new, exe, path, sink);
    Ok(())
}

/// Waits while `lead`'s lock is held but names no broker. An exiting broker removes its pid
/// file before it lets go of its lock, and a busy disk can hold that removal up for longer
/// than the [`LOCK_GRACE`] a new broker waits. Bounded, as a lead's loopherd may hold the lock.
fn wait_out_an_exiting_broker(paths: &Paths, lead: &str) {
    let given_up = Instant::now() + START_TIMEOUT;
    while running(paths, lead) && serving_pid(paths, lead).is_none() && Instant::now() < given_up {
        std::thread::sleep(Duration::from_millis(20));
    }
}

impl Started {
    fn pid(self) -> u32 {
        match self {
            Started::Own(pid) | Started::Another(pid) => pid,
        }
    }
}

/// Warns when the broker that took the lock before the restart's own runs another binary than
/// `exe`, finding a bare name, as a reinstalled binary's is, on `path`.
fn warn_of_another_binary(
    paths: &Paths,
    lead: &str,
    started: Started,
    exe: &Path,
    path: Option<&OsStr>,
    sink: &mut dyn Sink,
) {
    let Started::Another(pid) = started else {
        return;
    };
    let exe = match exe.parent() == Some(Path::new("")) {
        true => on_path(exe, path),
        false => Some(exe.to_path_buf()),
    };
    let runs = match (recorded_binary(paths, lead), exe) {
        (Some(b), Some(exe)) if FileId::of(&exe).is_some_and(|file| file != b.file) => format!(
            "runs {} ({}), not {}",
            b.path.display(),
            b.version,
            exe.display()
        ),
        (Some(_), _) => return,
        (None, _) => "records no binary, as a loopherd older than this one does".into(),
    };
    sink.err(&format!(
        "warning: pid {pid} took {lead}'s broker lock first and {runs}; run loopherd \
         broker-restart {lead} again to replace it"
    ));
}

/// The dirs the target libc's execvp searches when PATH is unset.
#[cfg(target_env = "musl")]
const DEFAULT_PATH: &str = "/usr/local/bin:/bin:/usr/bin";
#[cfg(target_os = "macos")]
const DEFAULT_PATH: &str = "/usr/bin:/bin";
#[cfg(not(any(target_env = "musl", target_os = "macos")))]
const DEFAULT_PATH: &str = "/bin:/usr/bin";

/// The first executable file named `name` in `path`'s dirs, or in [`DEFAULT_PATH`]'s with
/// PATH unset: the one a spawn of `name` runs.
fn on_path(name: &Path, path: Option<&OsStr>) -> Option<PathBuf> {
    std::env::split_paths(path.unwrap_or(OsStr::new(DEFAULT_PATH)))
        .map(|dir| dir.join(name))
        .find(|file| {
            file.metadata()
                .is_ok_and(|m| m.is_file() && crate::platform::executable(&m))
        })
}

/// How long a restart past its bound still waits for the broker to let go of its lock.
const STOP_GRACE: Duration = Duration::from_millis(500);

/// Whether a running `broker-restart` asked this process, as `lead`'s broker, to stop.
fn asked_to_stop(paths: &Paths, lead: &str) -> bool {
    live_stop(&stop_file(paths, lead), &restart_file(paths, lead)) == Some(std::process::id())
}

/// The broker pid the stop at `stop` names, while a restart holds `restart`;
/// a restart that was killed leaves a stop nothing obeys.
fn live_stop(stop: &Path, restart: &Path) -> Option<u32> {
    if !restarting(restart) {
        return None;
    }
    std::fs::read_to_string(stop).ok()?.trim().parse().ok()
}

/// The pid of `lead`'s broker, as it recorded it, while that process lives.
fn serving_pid(paths: &Paths, lead: &str) -> Option<u32> {
    let text = std::fs::read_to_string(pid_file(paths, lead)).ok()?;
    let pid = text.trim().parse().ok()?;
    alive(pid).then_some(pid)
}

/// Whether a recorded pid's `args` are `lead`'s broker's: a killed broker's pid file outlives
/// it, and the kernel may hand its pid to any process. A `--check` probe isn't the broker.
fn is_broker(args: &[String], lead: &str) -> bool {
    matches!(args, [_, verb, name] if verb == "broker" && name == lead)
}

/// Notes a `recorded` pid that isn't `lead`'s broker, so a holder said to record none doesn't
/// contradict the pid file.
fn not_a_broker(recorded: Option<u32>, readable: bool, lead: &str) -> String {
    recorded
        .map(|pid| {
            if readable {
                format!(" (pid {pid}, which its pid file names, isn't loopherd broker {lead})")
            } else {
                format!(
                    " (its pid file names pid {pid}, but couldn't read pid {pid}'s command \
                     line, so can't tell whether it is loopherd broker {lead})"
                )
            }
        })
        .unwrap_or_default()
}

#[cfg(unix)]
fn alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 only checks that the process exists.
    pid > 0
        && (unsafe { libc::kill(pid, 0) } == 0
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
        && !zombie(pid)
}

/// Whether `/proc` shows `pid` exited and waiting to be reaped, which signal 0 can't tell.
#[cfg(unix)]
fn zombie(pid: libc::pid_t) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        stat.rfind(')')
            .is_some_and(|end| stat[end + 1..].split_whitespace().next() == Some("Z"))
    })
}

pub fn write_replacing(path: &Path, text: &str) -> Result<()> {
    let partial = PathBuf::from(format!("{}.part", path.display()));
    std::fs::write(&partial, text).with_context(|| format!("write {}", partial.display()))?;
    std::fs::rename(&partial, path).with_context(|| format!("write {}", path.display()))
}

/// Whether a broker serves `lead` now.
pub fn running(paths: &Paths, lead: &str) -> bool {
    held(&lock_file(paths, lead))
}

/// The git timeout the broker holding `lock` recorded; an older broker's
/// record is empty, so this loopherd's own stands in.
fn broker_remote_timeout(lock: &Path) -> Duration {
    read_ascii_lines(|| read_at_once(lock))
        .and_then(|text| text.lines().next()?.trim().parse().ok())
        .map(Duration::from_secs)
        .unwrap_or_else(|| {
            crate::worktree::remote_timeout().unwrap_or(crate::worktree::REMOTE_TIMEOUT)
        })
}

/// What a broker's lock holds once it marks each request it starts; an older one doesn't.
const MARKS: &str = "marks";
/// What a broker's lock holds when it never starts a request with a [`withdrawal_mark`].
const WITHDRAWALS: &str = "withdrawals";

const VERSION: &str = "version ";
const BINARY: &str = "binary ";
const FILE: &str = "file ";
const FAILED: &str = "failed ";

/// A loopherd binary, which a broker records in its lock so a newer one can tell it is stale.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binary {
    pub path: PathBuf,
    /// What `loopherd --version` prints, which names its commit off a release tag.
    pub version: String,
    /// Tells two builds apart that print one version, such as two dirty builds of a commit.
    pub file: FileId,
}

impl Binary {
    /// The binary this process runs.
    fn running() -> Option<Binary> {
        let path = std::env::current_exe().ok()?;
        // /proc's is the running file even once a reinstall replaced its path. Only Linux has it:
        // Windows would look for a \proc folder on the current drive.
        let file = cfg!(target_os = "linux")
            .then(|| FileId::of(Path::new("/proc/self/exe")))
            .flatten()
            .or_else(|| FileId::of(&path))?;
        Some(Binary {
            path,
            version: env!("LOOPHERD_VERSION").into(),
            file,
        })
    }
}

/// A file's device and inode, which a rebuild or reinstall changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileId {
    dev: u64,
    ino: u64,
}

impl FileId {
    /// The file at `path`, following links.
    #[cfg(unix)]
    pub fn of(path: &Path) -> Option<FileId> {
        FileId::of_meta(&std::fs::metadata(path).ok()?)
    }

    #[cfg(unix)]
    fn of_file(file: &std::fs::File) -> Option<FileId> {
        FileId::of_meta(&file.metadata().ok()?)
    }

    #[cfg(unix)]
    fn of_meta(meta: &std::fs::Metadata) -> Option<FileId> {
        Some(FileId {
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }

    /// The file at `path`, following links: its volume serial and file index.
    #[cfg(windows)]
    pub fn of(path: &Path) -> Option<FileId> {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;
        // Access 0 reads metadata only, so no sharing mode refuses it, even a running exe's.
        let file = OpenOptions::new()
            .access_mode(0)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
            .ok()?;
        FileId::of_file(&file)
    }

    #[cfg(windows)]
    fn of_file(file: &std::fs::File) -> Option<FileId> {
        let id = crate::platform::file_id(file).ok()?;
        Some(FileId {
            dev: id.volume.into(),
            ino: id.index,
        })
    }
}

/// The binary `lead`'s broker recorded; `None` from one that predates recording it.
fn recorded_binary(paths: &Paths, lead: &str) -> Option<Binary> {
    match recorded(&record_reader(paths, lead)) {
        Recorded::Binary(binary) => Some(binary),
        Recorded::Unwritten | Recorded::Unreadable | Recorded::NoBuild => None,
    }
}

/// What `lead`'s broker lock record says of its build, from one read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recorded {
    /// Empty, as from a broker just started or exiting.
    Unwritten,
    /// Still not text once reads give up settling, or gone, so it will never name a build.
    Unreadable,
    /// Written by a broker that predates recording its build.
    NoBuild,
    Binary(Binary),
}

/// One read of a broker's lock record, `None` when it can't be read.
pub type ReadRecord<'a> = &'a dyn Fn() -> Option<Vec<u8>>;

/// Reads the lock record of `lead`'s broker.
pub fn record_reader(paths: &Paths, lead: &str) -> impl Fn() -> Option<Vec<u8>> + use<> {
    let lock = lock_file(paths, lead);
    move || read_at_once(&lock)
}

pub fn recorded(read: ReadRecord) -> Recorded {
    let Some(text) = read_until_settled(read) else {
        return Recorded::Unreadable;
    };
    if text.trim().is_empty() {
        return Recorded::Unwritten;
    }
    let field = |prefix: &str| text.lines().find_map(|line| line.strip_prefix(prefix));
    let binary = || {
        let (dev, ino) = field(FILE)?.split_once(' ')?;
        Some(Binary {
            version: field(VERSION)?.into(),
            path: field(BINARY)?.into(),
            file: FileId {
                dev: dev.parse().ok()?,
                ino: ino.parse().ok()?,
            },
        })
    };
    binary().map_or(Recorded::NoBuild, Recorded::Binary)
}

/// The install the broker last couldn't move onto, which it won't try again.
pub fn failed_install(read: ReadRecord) -> Option<FileId> {
    let text = read_until_settled(read)?;
    let (dev, ino) = text
        .lines()
        .find_map(|line| line.strip_prefix(FAILED))?
        .split_once(' ')?;
    Some(FileId {
        dev: dev.parse().ok()?,
        ino: ino.parse().ok()?,
    })
}

fn marks_starts(lock: &Path) -> bool {
    lock_says(lock, MARKS)
}

fn lock_says(lock: &Path, what: &str) -> bool {
    read_ascii_lines(|| read_at_once(lock))
        .is_some_and(|text| text.lines().any(|line| line == what))
}

/// Reads the record in one `read` where it fits: `read_to_string` reads a file
/// it saw empty in small pieces, and a clear landing between them cut the record.
/// Linux finds a file's page before it checks the size, so a record written
/// between the two reads as zeros where the page held nothing. A record holds
/// no NUL, so it ends at the first.
fn read_at_once(lock: &Path) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut file = std::fs::File::open(lock).ok()?;
    let mut bytes = vec![0; RECORD_READ_SIZE];
    let mut len = 0;
    loop {
        match file.read(&mut bytes[len..]) {
            Ok(0) => break,
            Ok(n) => len += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
        if len == bytes.len() {
            bytes.resize(len * 2, 0);
        }
    }
    let held = bytes[..len].iter().position(|&b| b == 0).unwrap_or(len);
    bytes.truncate(held);
    Some(bytes)
}

/// Far past any record, so a whole one comes from a single `read`.
const RECORD_READ_SIZE: usize = 64 * 1024;

/// The record for its ASCII lines alone: bytes that aren't UTF-8 can only sit
/// in other lines, so they are replaced rather than read again.
fn read_ascii_lines(read: impl FnMut() -> Option<Vec<u8>>) -> Option<String> {
    let bytes = read_until_agreed(&mut crate::watch::RealClock::start(), read, |_| true)?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// The record as text, `None` if it still isn't UTF-8 at [`RECORD_GIVEN_UP`]:
/// a read torn inside a multibyte character, as of a non-ASCII path, isn't.
fn read_until_settled(read: impl FnMut() -> Option<Vec<u8>>) -> Option<String> {
    read_until_settled_on(&mut crate::watch::RealClock::start(), read)
}

/// As [`read_until_settled`], timed by `clock`.
fn read_until_settled_on(
    clock: &mut dyn crate::watch::Clock,
    read: impl FnMut() -> Option<Vec<u8>>,
) -> Option<String> {
    let bytes = read_until_agreed(clock, read, |bytes| std::str::from_utf8(bytes).is_ok())?;
    String::from_utf8(bytes).ok()
}

/// Reads until two reads agree on whole lines that are `usable`, as a read
/// racing a rewrite can mix the old and new bytes of a line or stop partway
/// through the new record, alike for as long as the writer stalls. Past
/// [`RECORD_SETTLES_WITHIN`] two agreeing back-to-back usable reads suffice,
/// whole or not, with a millisecond between pairs; past [`RECORD_GIVEN_UP`]
/// the last read does, unchecked. `clock` times the bounds.
fn read_until_agreed(
    clock: &mut dyn crate::watch::Clock,
    mut read: impl FnMut() -> Option<Vec<u8>>,
    usable: fn(&[u8]) -> bool,
) -> Option<Vec<u8>> {
    let started = clock.elapsed();
    let mut text = read()?;
    loop {
        let again = read()?;
        // An older broker's record is one unterminated line, as `300`.
        let whole = again.ends_with(b"\n") || !again.contains(&b'\n');
        let waited = clock.elapsed().saturating_sub(started);
        let agree = again == text && usable(&again);
        if (agree && (whole || waited >= RECORD_SETTLES_WITHIN)) || waited >= RECORD_GIVEN_UP {
            return Some(again);
        }
        text = if waited >= RECORD_SETTLES_WITHIN {
            clock.sleep(Duration::from_millis(1));
            read()?
        } else {
            again
        };
    }
}

/// Rewrites are rare, so a record whose reads agree but stay unsettled
/// this long is taken as read.
const RECORD_SETTLES_WITHIN: Duration = Duration::from_millis(100);

/// A record whose reads still disagree this long is taken as last read.
const RECORD_GIVEN_UP: Duration = Duration::from_secs(1);

/// Whether a restart holds `restart`.
fn restarting(restart: &Path) -> bool {
    std::fs::File::open(restart)
        .and_then(|file| crate::lock::held_by_another(&file))
        .unwrap_or(false)
}

fn held(lock: &Path) -> bool {
    // Read-only, so a sandboxed lead can probe a lock in the config dir.
    let Ok(file) = std::fs::File::open(lock) else {
        return false;
    };
    crate::lock::held_by_another(&file).unwrap_or(false)
}

/// How long a starting broker retries its lock: a probe holds it for an instant.
const LOCK_GRACE: Duration = Duration::from_secs(1);

fn take_lock(paths: &Paths, lead: &str) -> Result<Option<Lock>> {
    take_lock_at(&lock_file(paths, lead), Lock::try_take_keeping_contents)
}

fn take_lock_at(
    path: &Path,
    take: fn(std::fs::File) -> std::io::Result<Option<Lock>>,
) -> Result<Option<Lock>> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .with_context(|| format!("open {}", path.display()))?;
    let given_up = Instant::now() + LOCK_GRACE;
    loop {
        let attempt = file
            .try_clone()
            .with_context(|| format!("open {}", path.display()))?;
        let lock = take(attempt).with_context(|| format!("lock {}", path.display()))?;
        if lock.is_some() || Instant::now() >= given_up {
            return Ok(lock);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Removes replies, marks and held notes past [`REPLY_KEPT`], but not the marks of a request
/// still in flight or `listed`, nor the reply of one still `listed`, which keep it from running again.
fn prune(replies: &Path, in_flight: &HashMap<String, Lane>, listed: &[String]) {
    let Ok(entries) = std::fs::read_dir(replies) else {
        return;
    };
    for entry in entries.filter_map(|e| e.ok()) {
        let marks_kept = entry
            .file_name()
            .to_str()
            .and_then(|name| {
                name.strip_suffix(".started")
                    .or_else(|| name.strip_suffix(".withdrawn"))
            })
            .map(|id| format!("{id}.json"))
            // So a request a dead broker started, or its client gave up on, is never run later.
            .is_some_and(|request| in_flight.contains_key(&request) || listed.contains(&request));
        let old = past_kept(entry.metadata());
        let answers_listed = listed.iter().any(|name| entry.file_name() == name.as_str());
        if old && !marks_kept && !answers_listed {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn past_kept(meta: std::io::Result<std::fs::Metadata>) -> bool {
    older_than(REPLY_KEPT, meta)
}

fn older_than(limit: Duration, meta: std::io::Result<std::fs::Metadata>) -> bool {
    meta.and_then(|m| m.modified())
        .ok()
        .and_then(|at| SystemTime::now().duration_since(at).ok())
        .is_some_and(|age| age > limit)
}

/// Requests a broker took up long ago that are still there, as one stays whose
/// removal keeps failing; each oldest first.
#[derive(Debug, Default)]
pub struct Stuck {
    /// Answered over [`REPLY_KEPT`] ago.
    pub answered: Vec<PathBuf>,
    /// Marked started longer ago than their lead waits for an answer, with no
    /// reply, as when writing the reply failed too.
    pub unanswered: Vec<PathBuf>,
    /// Where the broker writes its replies.
    pub replies: PathBuf,
}

pub fn stuck_requests(paths: &Paths, lead: &str) -> Stuck {
    let replies = replies_dir(paths, lead);
    let remote = broker_remote_timeout(&lock_file(paths, lead));
    let mut stuck = Stuck::default();
    for (id, path) in files(&requests_dir(paths, lead), ".json") {
        let reply = std::fs::metadata(replies.join(format!("{id}.json")));
        if reply.is_ok() {
            if past_kept(reply) {
                stuck.answered.push(path);
            }
            continue;
        }
        // One still running, as a gate may be for hours, has only its mark too.
        let waited = read_small::<Request>(&path)
            .map_or_else(|| longest_wait(remote), |r| r.op.answer_within(remote))
            .max(REPLY_KEPT);
        if older_than(
            waited,
            std::fs::metadata(replies.join(format!("{id}.started"))),
        ) {
            stuck.unanswered.push(path);
        }
    }
    stuck.answered.sort();
    stuck.unanswered.sort();
    stuck.replies = replies;
    stuck
}

/// The notes of requests lanes left queued on a failed ledger read, and the
/// round each was written in, so a round that reads the ledger clears only
/// notes older than its read, never one a lane wrote after it.
struct HeldNotes {
    replies: PathBuf,
    round: AtomicU64,
    /// Also serializes the lanes' and the sweep's writes of the notes' files; `prune` and
    /// the client remove notes without it. A request withdrawn while held keeps its entry
    /// until a round reads the ledger, so the map stays bounded by the requests.
    written_in: Mutex<HashMap<String, u64>>,
}

impl HeldNotes {
    fn new(replies: PathBuf) -> HeldNotes {
        HeldNotes {
            replies,
            round: AtomicU64::new(0),
            written_in: Mutex::new(HashMap::new()),
        }
    }

    /// Call before the round's ledger read.
    fn start_round(&self) -> u64 {
        self.round.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn hold(&self, id: &str, why: &str) {
        // Keep this a plain delegation: the lock test drives hold_with, so a write
        // inlined here would escape it.
        self.hold_with(id, why, write_replacing);
    }

    fn hold_with(&self, id: &str, why: &str, write: impl FnOnce(&Path, &str) -> Result<()>) {
        // Written under the lock, so a sweep never drops the record of a note yet to land.
        let mut written_in = self.written_in.lock().unwrap();
        written_in.insert(id.into(), self.round.load(Ordering::SeqCst));
        let _ = write(&held_note(&self.replies, id), why);
    }

    fn clear(&self, id: &str) {
        let mut written_in = self.written_in.lock().unwrap();
        written_in.remove(id);
        let _ = std::fs::remove_file(held_note(&self.replies, id));
    }

    /// Clears in-flight requests' notes written before `round`'s read, and
    /// unrecorded ones, which an earlier broker wrote.
    fn sweep(&self, round: u64, in_flight: &HashMap<String, Lane>) {
        let mut written_in = self.written_in.lock().unwrap();
        written_in.retain(|id, _| in_flight.contains_key(&format!("{id}.json")));
        for id in in_flight
            .keys()
            .filter_map(|name| name.strip_suffix(".json"))
        {
            if written_in.get(id).is_none_or(|&at| at < round) {
                written_in.remove(id);
                let _ = std::fs::remove_file(held_note(&self.replies, id));
            }
        }
    }
}

/// Why a lane last left request `id` queued: the ledger read that failed.
fn held_note(replies: &Path, id: &str) -> PathBuf {
    replies.join(format!("{id}.held"))
}

/// Left by a client that gave up on request `id` but couldn't remove it, so it is never started.
fn withdrawal_mark(replies: &Path, id: &str) -> PathBuf {
    replies.join(format!("{id}.withdrawn"))
}

fn write_reply(replies: &Path, id: &str, reply: &Reply) {
    let _ = write_atomically(replies, id, &serde_json::to_vec(reply).unwrap_or_default());
}

fn write_atomically(dir: &Path, id: &str, bytes: &[u8]) -> Result<()> {
    let partial = dir.join(format!(".{id}.part"));
    std::fs::write(&partial, bytes).with_context(|| format!("write {}", partial.display()))?;
    let done = dir.join(format!("{id}.json"));
    std::fs::rename(&partial, &done).with_context(|| format!("write {}", done.display()))
}

fn new_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    // The clock can repeat a nanosecond across threads, so a count keeps one process's ids apart.
    static HANDED: AtomicU64 = AtomicU64::new(0);
    let n = HANDED.fetch_add(1, Ordering::Relaxed);
    format!("{nanos}-{}-{n}", std::process::id())
}

fn is_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// A gate request in lead `lead`'s broker: waiting in its lane, running, or
/// answered within the last [`REPLY_KEPT`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gate {
    /// The commit as the lead spelled it; the full sha once answered.
    pub rev: String,
    pub state: GateState,
    pub queued: Option<SystemTime>,
    pub started: Option<SystemTime>,
    pub finished: Option<SystemTime>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateState {
    Queued,
    Running,
    Passed,
    Failed,
}

/// Lead `lead`'s gates in lane order, oldest request first. Reads only its
/// broker's files, so a missing or unreadable folder reads as none.
pub fn gates(paths: &Paths, lead: &str) -> Vec<Gate> {
    let requests = requests_dir(paths, lead);
    let replies = replies_dir(paths, lead);
    let modified = |path: &Path| std::fs::metadata(path).and_then(|m| m.modified()).ok();
    let marked: BTreeMap<String, (String, Option<SystemTime>)> = files(&replies, ".started")
        .into_iter()
        .filter_map(|(id, path)| {
            let rev = read_small::<String>(&path).filter(|rev| is_sha(rev))?;
            Some((id, (rev, modified(&path))))
        })
        .collect();
    let started = |id: &str| modified(&replies.join(format!("{id}.started")));
    // A gate runs on after its lead withdraws the request, leaving only its mark.
    let mut gates: BTreeMap<String, Gate> = marked
        .iter()
        .map(|(id, (rev, started))| {
            let gate = Gate {
                rev: rev.clone(),
                state: GateState::Running,
                queued: requested_at(id),
                started: *started,
                finished: None,
            };
            (id.clone(), gate)
        })
        .collect();
    for (id, path) in files(&requests, ".json") {
        let Some(Op::Gate { rev, .. }) = read_small::<Request>(&path).map(|r| r.op) else {
            continue;
        };
        // The broker refuses anything else; the lead could write any text here.
        if !is_sha(&rev) {
            continue;
        }
        let started = started(&id);
        let gate = Gate {
            rev,
            state: match started {
                Some(_) => GateState::Running,
                None => GateState::Queued,
            },
            queued: requested_at(&id).or_else(|| modified(&path)),
            started,
            finished: None,
        };
        gates.insert(id, gate);
    }
    // After the requests: one answered between the two listings reads answered.
    for (id, path) in files(&replies, ".json") {
        let marked = marked.get(&id).map(|(rev, _)| rev.as_str());
        let Some((rev, passed)) = gate_answer(&path, marked) else {
            // Answered, so not running, whatever its mark says.
            gates.remove(&id);
            continue;
        };
        let gate = Gate {
            rev,
            state: match passed {
                true => GateState::Passed,
                false => GateState::Failed,
            },
            queued: requested_at(&id),
            started: started(&id),
            finished: modified(&path),
        };
        gates.insert(id, gate);
    }
    gates.into_values().collect()
}

/// Why `op`, which a broker of `lead` marked started and then stopped without
/// answering, is answered failed rather than run again: it may have partly run.
fn interrupted_by_a_dead_broker(lead: &str, op: &Op) -> String {
    format!(
        "{lead}'s request to {} was marked started by a broker that stopped before \
         answering it, so it may have partly run and is not run again",
        op.command()
    )
}

/// What a request's start mark holds: a gate's rev, which the lane reads
/// once the request is withdrawn or answered by a failure.
fn start_mark(op: &Op) -> Vec<u8> {
    match op {
        Op::Gate { rev, .. } => serde_json::to_vec(rev).unwrap_or_default(),
        _ => vec![],
    }
}

/// `dir`'s `<id><suffix>` files by id; none when it can't be read.
fn files(dir: &Path, suffix: &str) -> Vec<(String, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return vec![];
    };
    entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let id = name.strip_suffix(suffix).filter(|id| is_id(id))?;
            Some((id.to_string(), e.path()))
        })
        .collect()
}

/// A plain file of at most [`MAX_REQUEST`] bytes, parsed. Checked once open,
/// as the lead can swap in a link, a fifo or a growing file between steps.
fn read_small<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    #[cfg(unix)]
    let file = std::os::unix::fs::OpenOptionsExt::custom_flags(
        OpenOptions::new().read(true),
        libc::O_NOFOLLOW | libc::O_NONBLOCK,
    )
    .open(path)
    .ok()?;
    #[cfg(unix)]
    let links = file.metadata().ok()?.nlink();
    #[cfg(windows)]
    let file = std::os::windows::fs::OpenOptionsExt::custom_flags(
        OpenOptions::new().read(true),
        windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT,
    )
    .open(path)
    .ok()?;
    #[cfg(windows)]
    let links = match windows_dir::is_reparse_point(&file).ok()? {
        true => return None,
        false => crate::platform::file_id(&file).ok()?.links,
    };
    let meta = file.metadata().ok()?;
    if !meta.is_file() || links > 1 || meta.len() > MAX_REQUEST {
        return None;
    }
    let mut text = vec![];
    file.take(MAX_REQUEST + 1).read_to_end(&mut text).ok()?;
    serde_json::from_slice(&text).ok()
}

/// When a [`new_id`] was made.
fn requested_at(id: &str) -> Option<SystemTime> {
    let nanos: u64 = id.split_once('-')?.0.parse().ok()?;
    Some(SystemTime::UNIX_EPOCH + Duration::from_nanos(nanos))
}

/// The sha a gate's reply names and whether it passed; `None` for any other
/// reply. A gate that errors answers without its sha, so `marked`, the rev
/// its start mark holds, names it.
fn gate_answer(path: &Path, marked: Option<&str>) -> Option<(String, bool)> {
    // Most replies answer other requests, so only a gate's is parsed whole.
    if marked.is_none() {
        let mut start = [0; GATE_REPLY.len()];
        std::fs::File::open(path)
            .ok()?
            .read_exact(&mut start)
            .ok()?;
        if start != GATE_REPLY.as_bytes() {
            return None;
        }
    }
    match read_small(path)? {
        Reply::Done { out, code, .. } => {
            let (sha, _) = out.strip_prefix("gate ")?.split_once(" merged with ")?;
            is_sha(sha).then(|| (sha.to_string(), code == 0))
        }
        Reply::Failed(_) => Some((marked?.to_string(), false)),
        Reply::Refused(_) | Reply::Busy(_) => None,
    }
}

/// How a gate's reply, as [`write_reply`] writes it, begins.
const GATE_REPLY: &str = r#"{"done":{"out":"gate "#;

/// Where lead `lead` hands its broker requests, the one folder of the
/// broker's that the lead's sandbox lets it write.
pub fn requests_dir(paths: &Paths, lead: &str) -> PathBuf {
    paths
        .state
        .as_path()
        .join("broker")
        .join(lead)
        .join("requests")
}

fn replies_dir(paths: &Paths, lead: &str) -> PathBuf {
    dir(paths).join(lead).join("replies")
}

/// Each broker's lock, pid, stop and restart files, and its replies.
pub fn dir(paths: &Paths) -> PathBuf {
    paths.config_dir().join("broker")
}

/// Holds `lead`'s broker lock, so [`running`] reads true until it drops.
#[cfg(test)]
pub fn stand_in(paths: &Paths, lead: &str) -> Lock {
    take_lock(paths, lead).unwrap().expect("no broker holds it")
}

/// A liveness lock, held for the broker's life, so it stays host-local (D221).
fn lock_file(paths: &Paths, lead: &str) -> PathBuf {
    dir(paths).join(format!("{lead}.lock"))
}

fn pid_file(paths: &Paths, lead: &str) -> PathBuf {
    dir(paths).join(format!("{lead}.pid"))
}

/// Locked by `broker-restart` while it runs.
fn restart_file(paths: &Paths, lead: &str) -> PathBuf {
    dir(paths).join(format!("{lead}.restart"))
}

/// Marks a restart begun and not yet succeeded, so revive retries it and doctor warns.
fn owed_file(paths: &Paths, lead: &str) -> PathBuf {
    dir(paths).join(format!("{lead}.restart-owed"))
}

/// Whether a restart of `lead`'s broker failed, or never began, with no broker
/// serving since; not while a restart is under way.
pub fn restart_owed(paths: &Paths, lead: &str) -> bool {
    // Probed on both sides, so a restart that ends or begins around the read isn't counted owed.
    !restart_under_way(paths, lead)
        && owed_file(paths, lead).exists()
        && !restart_under_way(paths, lead)
}

/// Whether a `broker-restart` of `lead` runs: its lock is held by the live process recorded in
/// it. A lead can lock the file but not write it, and in its own pid namespace sees no holder.
pub fn restart_under_way(paths: &Paths, lead: &str) -> bool {
    let restart = restart_file(paths, lead);
    // A restart records itself a moment after it takes the lock.
    let given_up = Instant::now() + RECORD_GRACE;
    loop {
        if !restarting(&restart) {
            return false;
        }
        if crate::lock::live_holder(&restart).is_some() {
            return true;
        }
        if Instant::now() >= given_up {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// How long a restart that just took its lock may take to record itself in it.
const RECORD_GRACE: Duration = Duration::from_millis(50);

/// What a restart owed is for, as its file records it.
enum Owed {
    /// Any broker that starts pays it off: a restart begun, or one an older loopherd owed.
    Any,
    /// Only a broker that took on this kept `PATH` pays it off.
    Path(Option<String>),
}

/// Marks a restart of `lead`'s broker owed until one serves `path`, as
/// keeping a lead's changed `PATH` does.
pub fn owe_restart(paths: &Paths, lead: &str, path: Option<&str>) -> Result<()> {
    validate_name(lead)?;
    let owed = owed_file(paths, lead);
    if let Some(dir) = owed.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    write_replacing(&owed, &serde_json::to_string(&path)?)
}

/// Held while `lead`'s launch record is kept, from owing its `PATH` to writing it, so no other
/// keep or `broker-restart` acts on a `PATH` owed but not yet kept. Two `loopherd lead`s, or
/// one beside a revive, share no other lock. In the locks dir, which a sandboxed lead can't
/// read, so it can't hold a keep up.
pub fn hold_keep(paths: &Paths, lead: &str) -> Result<Lock> {
    validate_name(lead)?;
    let dir = paths.locks_dir();
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let path = dir.join(format!("keep-{lead}.lock"));
    let file = crate::lock::open(&path).with_context(|| format!("open {}", path.display()))?;
    Lock::wait(file, crate::lock::BRIEF).with_context(|| format!("lock {}", path.display()))
}

/// Moves a restart owed for another `PATH` onto `path`, the one a launch
/// record keeps now: the other was never kept, or was replaced since.
pub fn owe_restart_for_kept(paths: &Paths, lead: &str, path: Option<&str>) -> Result<()> {
    validate_name(lead)?;
    let text = std::fs::read_to_string(owed_file(paths, lead)).unwrap_or_default();
    match serde_json::from_str::<Option<String>>(&text) {
        Ok(owed) if owed.as_deref() != path => owe_restart(paths, lead, path),
        _ => Ok(()),
    }
}

/// [`owe_restart_for_kept`] for the `PATH` in `lead`'s launch record, so the broker a restart
/// starts pays off one owed by a keep that failed or was killed before writing its record.
fn owe_restart_for_record(paths: &Paths, lead: &str) -> Result<()> {
    let _keeping = hold_keep(paths, lead)?;
    match sandbox::Lead::kept(paths, lead) {
        Ok(Some(kept)) => {
            let path = kept.path.filter(|path| !path.is_empty());
            owe_restart_for_kept(paths, lead, path.as_deref())
        }
        // No broker starts without its record, and the start's own error says so.
        Ok(None) | Err(_) => Ok(()),
    }
}

/// Marks a restart owed until any broker starts, keeping one owed for a `PATH`.
fn owe_any_restart(paths: &Paths, lead: &str) -> Result<()> {
    let owed = owed_file(paths, lead);
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&owed)
    {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
            Err(e).with_context(|| format!("create {}", owed.display()))
        }
        _ => Ok(()),
    }
}

/// Clears the restart owed to `lead` when `paid` says so; one owed afresh meanwhile stays.
fn pay_off_restart(paths: &Paths, lead: &str, paid: impl FnOnce(&Owed) -> bool) {
    static CLAIMS: AtomicU64 = AtomicU64::new(0);
    let owed = owed_file(paths, lead);
    let n = CLAIMS.fetch_add(1, Ordering::Relaxed);
    let claimed = owed.with_extension(format!("restart-owed.{}-{n}", std::process::id()));
    // Taken aside first, so an owe landing while this reads it isn't removed with it.
    if std::fs::rename(&owed, &claimed).is_err() {
        return;
    }
    let text = std::fs::read_to_string(&claimed).unwrap_or_default();
    let what = serde_json::from_str(&text).map_or(Owed::Any, Owed::Path);
    if !paid(&what) {
        // A link, not a rename: it fails rather than replace a restart owed since.
        match std::fs::hard_link(&claimed, &owed) {
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
                let _ = std::fs::rename(&claimed, &owed);
            }
            _ => {}
        }
    }
    let _ = std::fs::remove_file(&claimed);
}

/// Names the pid of the broker `broker-restart` is stopping; in the config
/// dir, so a lead can read it but not write it.
fn stop_file(paths: &Paths, lead: &str) -> PathBuf {
    dir(paths).join(format!("{lead}.stop"))
}

#[cfg(test)]
pub mod testing {
    /// Leaves `lead` a restart owed, as one that failed or never began does.
    pub fn owe_restart(paths: &crate::herd::Paths, lead: &str) {
        std::fs::create_dir_all(super::dir(paths)).unwrap();
        super::owe_any_restart(paths, lead).unwrap();
    }

    /// Holds `lead`'s restart lock, as a `broker-restart` under way does.
    pub fn hold_restart(paths: &crate::herd::Paths, lead: &str) -> crate::lock::Lock {
        super::take_lock_at(
            &super::restart_file(paths, lead),
            crate::lock::Lock::try_take,
        )
        .unwrap()
        .unwrap()
    }

    /// Locks `lead`'s restart file through a read-only fd, as a sandboxed lead's loopherd can.
    pub fn hold_restart_read_only(paths: &crate::herd::Paths, lead: &str) -> crate::lock::Lock {
        drop(hold_restart(paths, lead));
        let file = std::fs::File::open(super::restart_file(paths, lead)).unwrap();
        crate::lock::Lock::try_take_keeping_contents(file)
            .unwrap()
            .unwrap()
    }

    /// Holds `lead`'s restart lock as a `broker-restart` that hasn't recorded itself yet does.
    pub fn hold_restart_unrecorded(paths: &crate::herd::Paths, lead: &str) -> crate::lock::Lock {
        super::take_lock_at(
            &super::restart_file(paths, lead),
            crate::lock::Lock::try_take_keeping_contents,
        )
        .unwrap()
        .unwrap()
    }

    /// Records this process in `lead`'s restart lock, as a `broker-restart` holding it does.
    pub fn record_restart(paths: &crate::herd::Paths, lead: &str) {
        use crate::process::Procs;
        let me = std::process::id();
        let start = crate::process::ProcFs.start(me).unwrap();
        std::fs::write(super::restart_file(paths, lead), format!("{me} {start}\n")).unwrap();
    }

    /// The real restart, whose start fails, so no broker is ever spawned.
    pub fn restart_broker(
        paths: &crate::herd::Paths,
        lead: &str,
        within: std::time::Duration,
    ) -> anyhow::Result<()> {
        super::restart_broker_with(
            paths,
            lead,
            &crate::process::ProcFs,
            within,
            std::path::Path::new("loopherd"),
            None,
            &mut super::Kept::default(),
            &mut || anyhow::bail!("no broker starts in tests"),
        )
    }
}

#[cfg(test)]
mod record_tests {
    use super::*;

    // The kernel's zeros can't be raced for on demand, so the file holds them.
    #[test]
    fn a_read_the_kernel_zero_filled_sees_only_what_the_record_held() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("lead-h.lock");
        let read = |held: &[u8]| {
            std::fs::write(&lock, held).unwrap();
            read_at_once(&lock).unwrap()
        };

        assert_eq!(read(&[0; 84]), b"");
        assert_eq!(read(b"300\nmarks\n\0\0\0"), b"300\nmarks\n");
    }

    #[test]
    fn a_read_racing_a_broker_writing_its_first_record_and_clearing_it_sees_all_or_none() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("lead-h.lock");
        let record = "300\nmarks\nversion 0.2.10 (981c45fc)\nbinary /usr/local/bin/loopherd\nfile 2080 123456\n";
        std::fs::write(&lock, "").unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let broker = std::thread::spawn({
            let (stop, lock) = (stop.clone(), lock.clone());
            move || {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    std::fs::write(&lock, record).unwrap();
                    std::fs::write(&lock, "").unwrap();
                }
            }
        });

        let fragments: Vec<Vec<u8>> = (0..100_000)
            .filter_map(|_| read_at_once(&lock))
            .filter(|text| !text.is_empty() && text != record.as_bytes())
            .collect();

        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        broker.join().unwrap();
        assert_eq!(fragments, Vec::<Vec<u8>>::new());
    }
}

#[cfg(all(test, unix))]
mod tests {
    use crate::report::FileMailboxes;
    use std::sync::Mutex;
    use std::sync::mpsc::{Receiver, Sender};
    use std::thread::JoinHandle;

    use serde_json::json;

    use super::*;
    use crate::authority::MemAuthority;

    #[test]
    fn a_binary_a_reinstall_replaced_runs_as_loopherd_on_path() {
        let replaced = PathBuf::from("/home/u/.local/bin/loopherd (deleted)");
        let here = PathBuf::from("/home/u/.local/bin/loopherd");
        let installed = |path: &Path| path == Path::new("/home/u/.local/bin/loopherd");
        let nothing = |_: &Path| false;

        assert_eq!(runnable(replaced.clone(), &installed), here);
        assert_eq!(runnable(replaced, &nothing), PathBuf::from("loopherd"));
        assert_eq!(runnable(here.clone(), &nothing), here);
    }

    #[test]
    fn a_start_from_a_replaced_binary_spawns_the_reinstalled_file() {
        let world = World::new();
        let replaced = PathBuf::from("/repo/target/release/loopherd (deleted)");
        let installed = |path: &Path| path == Path::new("/repo/target/release/loopherd");
        let mut spawned = Vec::new();

        let started = start_from(
            &world.paths,
            "lead-h",
            Ok(replaced),
            &installed,
            &mut |exe| {
                spawned.push(exe.to_path_buf());
                Ok(())
            },
        );

        assert!(started.unwrap());
        assert_eq!(spawned, [PathBuf::from("/repo/target/release/loopherd")]);
    }

    #[test]
    fn a_replaced_binary_at_a_non_utf8_path_runs_as_the_reinstalled_file() {
        use std::os::unix::ffi::OsStrExt;
        let replaced = PathBuf::from(OsStr::from_bytes(b"/home/\xff/loopherd (deleted)"));
        let here = PathBuf::from(OsStr::from_bytes(b"/home/\xff/loopherd"));

        assert_eq!(runnable(replaced, &|path| path == here), here);
    }

    #[test]
    fn only_an_executable_file_at_a_replaced_binarys_path_runs_in_its_place() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        crate::test_fakes::executable(&at("installed"), "#!/bin/sh\n");
        crate::test_fakes::executable(&at("empty"), "");
        std::fs::create_dir(at("folder")).unwrap();
        std::fs::write(at("plain"), "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(at("plain"), PermissionsExt::from_mode(0o644)).unwrap();
        let runs = |name: &str| runnable(at(&format!("{name} (deleted)")), &spawnable);

        assert_eq!(runs("installed"), at("installed"));
        for name in ["empty", "folder", "plain", "missing"] {
            assert_eq!(runs(name), PathBuf::from("loopherd"), "{name}");
        }
    }

    #[cfg(target_os = "linux")]
    const REPLACED_BY: &str = "LOOPHERD_TEST_REPLACED_BY";

    /// Notes, beside the script itself, how it was run.
    #[cfg(target_os = "linux")]
    const NOTES_ITS_RUN: &str = "#!/bin/sh\necho \"$0 $*\" > \"$0.ran\"\n";

    #[cfg(target_os = "linux")]
    #[test]
    fn start_in_a_process_whose_binary_was_replaced_runs_the_reinstalled_file() {
        let replaced = Replaced::by(|path| crate::test_fakes::executable(path, NOTES_ITS_RUN));

        replaced.assert_runs(&replaced.running, &replaced.running);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn start_in_a_process_whose_binary_an_unusable_file_replaced_runs_loopherd_on_path() {
        // Not executable, so it exists but no spawn can run it.
        let replaced = Replaced::by(|path| std::fs::write(path, NOTES_ITS_RUN).unwrap());

        replaced.assert_runs(Path::new("loopherd"), &replaced.on_path);
    }

    /// A process that ran `start` and `runnable_exe` after its binary was replaced.
    #[cfg(target_os = "linux")]
    struct Replaced {
        _bin: tempfile::TempDir,
        _world: World,
        /// The path of the replaced binary.
        running: PathBuf,
        /// The `loopherd` on the process's PATH.
        on_path: PathBuf,
        out: std::process::Output,
    }

    #[cfg(target_os = "linux")]
    impl Replaced {
        /// Replaces the binary with the file `reinstall` makes at the path it is given.
        fn by(reinstall: impl FnOnce(&Path)) -> Replaced {
            let world = World::new();
            // Beside the test binary, as a hard link can't cross filesystems.
            let exe = std::env::current_exe().unwrap();
            let bin = tempfile::tempdir_in(exe.parent().unwrap()).unwrap();
            let running = bin.path().join("loopherd");
            std::fs::hard_link(&exe, &running).unwrap();
            let reinstalled = bin.path().join("reinstalled");
            reinstall(&reinstalled);
            let path_dir = bin.path().join("path");
            std::fs::create_dir(&path_dir).unwrap();
            let on_path = path_dir.join("loopherd");
            crate::test_fakes::executable(&on_path, NOTES_ITS_RUN);

            let out = std::process::Command::new(&running)
                .args([
                    "--exact",
                    "--nocapture",
                    "broker::tests::start_after_replacing_this_binary_in_child",
                ])
                .env(REPLACED_BY, &reinstalled)
                .env("XDG_STATE_HOME", world.dir.path())
                .env("LOOPHERD_CONFIG_DIR", world.dir.path())
                // So a fallback finds this loopherd, never an installed one.
                .env("PATH", &path_dir)
                .output()
                .unwrap();
            Replaced {
                _bin: bin,
                _world: world,
                running,
                on_path,
                out,
            }
        }

        /// Asserts `runnable_exe` gave `exe`, and `start` ran the script at `script` alone.
        fn assert_runs(&self, exe: &Path, script: &Path) {
            let out = &self.out;
            assert!(out.status.success(), "{out:?}");
            let stdout = String::from_utf8_lossy(&out.stdout);
            let runnable = format!("runnable_exe: {:?}\n", exe);
            assert!(stdout.contains(&runnable), "no {runnable:?} in {out:?}");
            for at in [&self.running, &self.on_path] {
                let ran = std::fs::read_to_string(at.with_extension("ran")).ok();
                let expected = (at == script).then(|| format!("{} broker lead-h\n", at.display()));
                assert_eq!(ran, expected, "{}: {out:?}", at.display());
            }
        }
    }

    /// Run by [`Replaced::by`] in a process of its own, whose binary it replaces.
    #[cfg(target_os = "linux")]
    #[test]
    fn start_after_replacing_this_binary_in_child() {
        let Some(reinstalled) = std::env::var_os(REPLACED_BY) else {
            return;
        };
        let state = std::env::var_os("XDG_STATE_HOME").unwrap();
        std::fs::rename(reinstalled, std::env::current_exe().unwrap()).unwrap();

        println!("runnable_exe: {:?}", runnable_exe().unwrap());
        let started = start(&Paths::under(Path::new(&state)), "lead-h");

        // The script takes no lock, so it reads as a broker that exited.
        println!("{started:?}");
    }

    #[test]
    fn with_path_unset_a_bare_name_is_found_where_the_spawn_finds_it() {
        let sh = on_path(Path::new("sh"), None);

        assert!(sh.is_some());
        assert_eq!(sh, on_path(Path::new("sh"), Some(OsStr::new(DEFAULT_PATH))));
    }
    use crate::herdr::fake::FakeHerdr;
    use crate::ledger::{AgentRecord, FileLedger, Role};
    use crate::sandbox::{self, Unavailable};
    use crate::subagent_view::screens::MAIN_VIEW;

    const POLL: Duration = Duration::from_millis(10);

    /// A config and state dir holding herd `h` with lead `lead-h`, and herds'
    /// repos outside it, where a lead's guard lets git run.
    struct World {
        dir: tempfile::TempDir,
        repos: tempfile::TempDir,
        paths: Paths,
    }

    /// Retires `lead-h` on a panic too, which `thread::scope` otherwise holds until the
    /// broker thread it joins exits, and that serves until its lead is retired.
    struct RetireOnDrop<'a>(&'a World);

    impl Drop for RetireOnDrop<'_> {
        fn drop(&mut self) {
            self.0.retire("lead-h");
        }
    }

    impl World {
        fn new() -> World {
            let dir = tempfile::tempdir().unwrap();
            let paths = Paths::under(dir.path());
            let repos = tempfile::tempdir().unwrap();
            let world = World { dir, repos, paths };
            world.herd("h");
            world.launch("lead-h", "h");
            world
        }

        fn herd(&self, herd: &str) {
            let repo = self.repos.path().join(herd);
            std::fs::create_dir_all(repo.join(".git")).unwrap();
            std::fs::create_dir_all(self.paths.herds_dir()).unwrap();
            let text = format!(
                "repo = {:?}\n\
                 [template.pr]\nparams = [\"number\"]\nname = \"pr-{{number}}\"\nprompt = \"review {{number}}\"\n\
                 [queue]\ntemplate = \"pr\"\nsource = \"true\"\nmax = 2\n\
                 [lead]\nprompt = \"go\"\nsandbox = \"prefer\"\n",
                repo.to_str().unwrap()
            );
            std::fs::write(self.paths.herds_dir().join(format!("{herd}.toml")), text).unwrap();
        }

        /// Keeps `lead`'s launch record, as `loopherd lead` does, and records it in the ledger.
        fn launch(&self, lead: &str, herd: &str) {
            let kept = sandbox::Lead {
                herd: herd.into(),
                args: vec![],
                path: None,
            };
            fn no_sandbox() -> Result<sandbox::Sockets, Unavailable> {
                Err(Unavailable {
                    why: "none here".into(),
                    fix: "none".into(),
                })
            }
            sandbox::prepare(&self.paths, lead, &kept, no_sandbox).unwrap();
            let mut lead = member(lead, Some(herd));
            lead.role = Some(Role::Lead);
            self.ledger().record(lead).unwrap();
        }

        fn ledger(&self) -> FileLedger {
            FileLedger::new(self.dir.path().join("ledger.json"))
        }

        fn add(&self, record: AgentRecord) {
            self.ledger().record(record).unwrap();
        }

        fn serve(&self, herdr: FakeHerdr) -> JoinHandle<(Result<Served>, FakeHerdr)> {
            self.serve_every(herdr, POLL)
        }

        fn serve_every(
            &self,
            herdr: FakeHerdr,
            poll: Duration,
        ) -> JoinHandle<(Result<Served>, FakeHerdr)> {
            self.serve_on(herdr, poll, self.ledger())
        }

        fn serve_on<L: Ledger + Clone + Send + 'static>(
            &self,
            herdr: FakeHerdr,
            poll: Duration,
            ledger: L,
        ) -> JoinHandle<(Result<Served>, FakeHerdr)> {
            self.serve_spawning(herdr, poll, ledger, no_waiter)
        }

        /// A broker reaching other machines' members through `elsewhere`.
        fn serve_reaching(
            &self,
            herdr: FakeHerdr,
            elsewhere: Arc<Sends>,
        ) -> JoinHandle<(Result<Served>, FakeHerdr)> {
            self.serve_with(herdr, POLL, self.ledger(), no_waiter, Some(elsewhere))
        }

        fn serve_spawning<L: Ledger + Clone + Send + 'static>(
            &self,
            herdr: FakeHerdr,
            poll: Duration,
            ledger: L,
            spawn_waiter: SpawnWaiter,
        ) -> JoinHandle<(Result<Served>, FakeHerdr)> {
            self.serve_with(herdr, poll, ledger, spawn_waiter, None)
        }

        fn serve_with<L: Ledger + Clone + Send + 'static>(
            &self,
            herdr: FakeHerdr,
            poll: Duration,
            ledger: L,
            spawn_waiter: SpawnWaiter,
            elsewhere: Option<Arc<Sends>>,
        ) -> JoinHandle<(Result<Served>, FakeHerdr)> {
            let paths = self.paths.clone();
            let serving = std::thread::spawn(move || {
                let mailboxes = crate::report::local::dir(paths.state_dir());
                let handoffs = crate::handoff::FileHandoffs::new(paths.state_dir());
                let paused = crate::pause::FilePaused::new(&paths.paused);
                let gates = crate::gate_runs::FileGates::new(paths.state_dir());
                let served = serve(
                    &Host {
                        handoffs: &handoffs,
                        paused: &paused,
                        gates: &gates,
                        spawn_waiter,
                        path: kept_path(&paths),
                        elsewhere: elsewhere.as_deref().map(|e| e as &(dyn Elsewhere + Sync)),
                        reserve: None,
                        ..host(&herdr)
                    },
                    &MemAuthority::new(ledger).with_mailboxes(&mailboxes),
                    &paths,
                    "lead-h",
                    poll,
                    None,
                );
                (served, herdr)
            });
            let given_up = Instant::now() + Duration::from_secs(5);
            while !running(&self.paths, "lead-h") && !serving.is_finished() {
                assert!(Instant::now() < given_up, "the broker never started");
                std::thread::sleep(POLL);
            }
            if !serving.is_finished() {
                assert!(requests_dir(&self.paths, "lead-h").is_dir());
            }
            serving
        }

        /// A broker renewing its lead's token with the gh at `program`, every [`POLL`].
        fn serve_renewing(&self, program: PathBuf) -> JoinHandle<Result<Served>> {
            let (paths, ledger) = (self.paths.clone(), self.ledger());
            let serving = std::thread::spawn(move || {
                let herdr = FakeHerdr::new(&[]);
                let mailboxes = crate::report::local::dir(paths.state_dir());
                let gh = crate::gh_renewal::Renewing {
                    program,
                    every: POLL,
                    limit: Duration::from_secs(60),
                };
                serve(
                    &Host {
                        gh: Some(gh),
                        ..host(&herdr)
                    },
                    &MemAuthority::new(ledger).with_mailboxes(&mailboxes),
                    &paths,
                    "lead-h",
                    POLL,
                    None,
                )
            });
            self.wait_until_running();
            serving
        }

        /// The notes in lead-h's mailbox.
        fn notes(&self) -> Vec<String> {
            let mailboxes = FileMailboxes::in_state(self.paths.state_dir());
            let (entries, _) = mailboxes.history("lead-h").unwrap();
            let notes = entries.into_iter().filter_map(|e| match e.body {
                Body::Note { text } => Some(text),
                _ => None,
            });
            notes.collect()
        }

        /// Waits until the stand-in gh in `dir` has run `count` times.
        fn wait_for_gh(&self, dir: &Path, count: usize) {
            let given_up = Instant::now() + Duration::from_secs(30);
            while crate::gh_renewal::testing::runs(dir).len() < count {
                assert!(Instant::now() < given_up, "gh never ran {count} times");
                std::thread::sleep(POLL);
            }
        }

        /// Waits for a broker served inside a `thread::scope`, whose test holds a
        /// [`RetireOnDrop`] so that giving up here ends the scope too. The bound is long for a
        /// loaded machine, and only a broker that never starts waits it out.
        fn wait_until_running(&self) {
            let given_up = Instant::now() + Duration::from_secs(30);
            while !running(&self.paths, "lead-h") {
                assert!(Instant::now() < given_up, "the broker never started");
                std::thread::sleep(POLL);
            }
        }

        fn retire(&self, name: &str) {
            self.ledger()
                .update(name, &mut |r| {
                    r.retired = true;
                    Ok(())
                })
                .unwrap();
        }

        fn client(&self) -> Client {
            Client::for_lead(&self.paths, "lead-h")
        }

        /// The route from pane `id` inside a lead's sandbox, whose own pid
        /// namespace hides the lead's Claude: by pane and socket alone.
        fn route_from(&self, id: &str) -> Option<Client> {
            let socket = Path::new(crate::herdr::fake::FAKE_SOCKET);
            self.ledger()
                .update("lead-h", &mut |r| {
                    r.socket = Some(socket.into());
                    Ok(())
                })
                .unwrap();
            let pane = tool_hook::Pane {
                id,
                socket: Some(socket),
                lineage: &[],
            };
            let procs = procs(&["bwrap", "--unshare-pid"]);
            route(&self.paths, &self.ledger(), &procs, 50, Some(&pane), || {
                false
            })
        }

        /// Runs `f` with the state dir read-only, as in a lead's sandbox (D97).
        fn read_only<T>(&self, f: impl FnOnce() -> T) -> T {
            /// Makes the dir writable again, even if `f` panics, so it can be removed.
            struct Restore<'a>(&'a Path);
            impl Drop for Restore<'_> {
                fn drop(&mut self) {
                    mode(self.0, 0o755);
                    mode(&self.0.join("ledger.lock"), 0o644);
                }
            }
            fn mode(path: &Path, mode: u32) {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
            }
            let root = self.dir.path();
            std::fs::write(root.join("ledger.lock"), "").unwrap();
            let _restore = Restore(root);
            mode(&root.join("ledger.lock"), 0o444);
            mode(root, 0o555);
            f()
        }
    }

    #[test]
    fn a_broker_keeps_renewing_its_leads_token_and_reports_a_failure_once() {
        use crate::gh_renewal::testing::{expiring, gh, runs};
        let w = World::new();
        let herd = w.paths.herds_dir().join("h.toml");
        let text = std::fs::read_to_string(&herd).unwrap();
        std::fs::write(&herd, format!("gh_account = \"acme\"\n{text}")).unwrap();
        let bin = tempfile::tempdir().unwrap();
        let left = Duration::from_secs(5 * 60);
        let failing = expiring(
            left,
            "Could not refresh the token of account acme: timeout.",
        );

        let serving = w.serve_renewing(gh(bin.path(), &failing));
        w.wait_for_gh(bin.path(), 5);
        w.retire("lead-h");

        assert_eq!(serving.join().unwrap().unwrap(), Served::Retired);
        assert!(
            runs(bin.path())
                .iter()
                .all(|r| r == "auth token --user acme")
        );
        let notes = w.notes();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(
            notes[0].starts_with(
                "lead-h's broker couldn't renew gh's token for acme, which expires: Could not \
                 refresh the token of account acme: timeout."
            ),
            "{notes:?}"
        );
        assert!(!notes[0].contains("gho_secret"), "{notes:?}");
    }

    #[test]
    fn a_broker_renews_ghs_active_account_beside_its_herds_and_notes_each_by_name() {
        use crate::gh_renewal::testing::{activate, expiring, gh, runs};
        let w = World::new();
        let herd = w.paths.herds_dir().join("h.toml");
        let text = std::fs::read_to_string(&herd).unwrap();
        std::fs::write(&herd, format!("gh_account = \"acme\"\n{text}")).unwrap();
        let bin = tempfile::tempdir().unwrap();
        activate(bin.path(), "other");
        let failing = expiring(Duration::from_secs(5 * 60), "Could not refresh: timeout.");

        let serving = w.serve_renewing(gh(bin.path(), &failing));
        w.wait_for_gh(bin.path(), 8);
        w.retire("lead-h");

        assert_eq!(serving.join().unwrap().unwrap(), Served::Retired);
        assert_eq!(
            runs(bin.path())[..4],
            [
                "auth token --user acme",
                "auth token --user other",
                "auth token --user acme",
                "auth token --user other"
            ]
        );
        let notes = w.notes();
        assert_eq!(notes.len(), 2, "{notes:?}");
        for (note, login) in notes.iter().zip(["acme", "other"]) {
            let whose = format!("couldn't renew gh's token for {login}, which expires: Could not");
            assert!(note.contains(&whose), "{notes:?}");
        }
    }

    #[test]
    fn a_gh_that_hangs_holds_up_neither_requests_nor_a_retire() {
        let w = World::new();
        let bin = tempfile::tempdir().unwrap();
        let hung = crate::gh_renewal::testing::gh(bin.path(), "exec sleep 60");

        let serving = w.serve_renewing(hung);
        w.wait_for_gh(bin.path(), 1);
        let began = Instant::now();
        let report = Op::Report {
            kind: Kind::Question,
            text: "which?".into(),
        };
        run_here(&FakeHerdr::new(&[]), &w, Some(&w.client()), &report).unwrap();
        w.retire("lead-h");
        serving.join().unwrap().unwrap();

        assert!(began.elapsed() < Duration::from_secs(30), "waited on gh");
        assert_eq!(crate::gh_renewal::testing::runs(bin.path()).len(), 1);
    }

    #[test]
    fn a_credentials_leads_token_is_left_alone() {
        let w = World::new();
        assert_eq!(crate::gh_renewal::account(&w.paths, "h"), Some(None));
        let herd = w.paths.herds_dir().join("h.toml");
        let text = std::fs::read_to_string(&herd).unwrap();
        std::fs::write(&herd, format!("{text}merge_guard = \"credentials\"\n")).unwrap();

        assert_eq!(crate::gh_renewal::account(&w.paths, "h"), None);
    }

    /// The `PATH` lead-h's broker takes on from its launch record, as `loopherd broker` does.
    fn kept_path(paths: &Paths) -> Option<String> {
        let kept = sandbox::Lead::kept(paths, "lead-h").ok().flatten()?;
        kept.path.filter(|p| !p.is_empty())
    }

    /// Root writes past file modes, so nothing is read-only to it.
    fn is_root() -> bool {
        // SAFETY: geteuid has no preconditions.
        unsafe { libc::geteuid() == 0 }
    }

    fn host(herdr: &FakeHerdr) -> Host<'_> {
        Host {
            shepherd: Box::leak(Box::new(crate::authority::MemShepherd::default())),
            handoffs: &crate::authority::NoHandoffs,
            paused: Box::leak(Box::new(crate::authority::MemPaused::default())),
            locks: Box::leak(Box::new(crate::authority::MemLocks::default())),
            gates: Box::leak(Box::new(crate::authority::MemGates::default())),
            herdr,
            procs: &crate::process::ProcFs,
            claude_dir: None,
            process: me(),
            live: same_session,
            backgrounded: |_, _| None,
            spawn_waiter: no_waiter,
            prs: &NO_PRS,
            lfs: &crate::lfs_lock::GitLfs,
            follow: None,
            leash: None,
            start_errors: false,
            path: None,
            elsewhere: None,
            reserve: None,
            gh: None,
        }
    }

    fn same_session(session: &str) -> String {
        session.into()
    }

    const NO_PRS: crate::github::fake::FakePrs =
        crate::github::fake::FakePrs(Ok(crate::github::PrLookup::None));

    fn no_waiter(_: Waiter, _: Lock) -> Result<()> {
        Ok(())
    }

    fn me() -> Process {
        let pid = std::process::id();
        let start = crate::process::ProcFs.start(pid).unwrap();
        Process { pid, start }
    }

    /// What `op` printed when run in a process outside any pane.
    fn run_here(
        herdr: &FakeHerdr,
        world: &World,
        client: Option<&Client>,
        op: &Op,
    ) -> Result<(i32, Kept)> {
        run_with_locks(herdr, world, client, op, &crate::lfs_lock::GitLfs, None)
    }

    /// Like [`run_here`], with LFS locks on `lfs`.
    fn run_with_locks(
        herdr: &FakeHerdr,
        world: &World,
        client: Option<&Client>,
        op: &Op,
        lfs: &dyn crate::lfs_lock::LockServers,
        elsewhere: Option<&dyn Elsewhere>,
    ) -> Result<(i32, Kept)> {
        let mut kept = Kept::default();
        let ledger = &mut world.ledger();
        let code = run_on(ledger, herdr, world, client, op, lfs, elsewhere, &mut kept)?;
        Ok((code, kept))
    }

    /// Like `run_with_locks`, on `ledger`, leaving in `kept` what a failed run printed.
    #[allow(clippy::too_many_arguments)]
    fn run_on(
        ledger: &mut dyn Ledger,
        herdr: &FakeHerdr,
        world: &World,
        client: Option<&Client>,
        op: &Op,
        lfs: &dyn crate::lfs_lock::LockServers,
        elsewhere: Option<&dyn Elsewhere>,
        kept: &mut Kept,
    ) -> Result<i32> {
        let mut ctx = Ctx {
            shepherd: &crate::authority::MemShepherd::default(),
            herdr,
            ledger,
            paths: &world.paths,
            mailboxes: &FileMailboxes::in_state(world.paths.state_dir()),
            handoffs: &crate::handoff::FileHandoffs::new(world.paths.state_dir()),
            paused: &crate::pause::FilePaused::new(&world.paths.paused),
            locks: &world.paths.locks(),
            gates: &crate::gate_runs::FileGates::new(world.paths.state_dir()),
            procs: &crate::process::ProcFs,
            claude_dir: None,
            caller: Caller {
                requested: None,
                pane: None,
                socket: None,
                lineage: vec![],
                workspace: None,
                process: me(),
                lead: None,
                requester: None,
            },
            live: same_session,
            backgrounded: |_, _| None,
            spawn_waiter: no_waiter,
            prs: &NO_PRS,
            lfs,
            elsewhere,
            reserve: None,
        };
        run(&mut ctx, client, op, kept)
    }

    /// A machine labelled `desk` that answers each request it is handed to send with `done`.
    struct Sends {
        done: requests::Done,
        sent: Mutex<Vec<(String, String, requests::Request)>>,
        waits: Mutex<Vec<Duration>>,
        joined: bool,
        /// Whether it hosts its herds on a remote authority rather than serving one.
        remote: bool,
        /// Where to look, at each send, for whether a feed holds its lock.
        locks: Option<crate::brief_lock::FileLocks>,
        feeding: Mutex<Vec<bool>>,
        /// Herd h's fold of `hosts` and `waiting`, which recorded waits change.
        fold: Mutex<serde_json::Value>,
        reserved: Vec<Unrecorded>,
        /// The names it was asked to clear reservations of.
        clears: Mutex<Vec<String>>,
    }

    impl Sends {
        fn answering(code: i32, message: &str) -> Self {
            Sends {
                done: requests::Done {
                    code,
                    message: message.into(),
                    unreached: false,
                },
                sent: Mutex::default(),
                waits: Mutex::default(),
                joined: false,
                remote: false,
                locks: None,
                feeding: Mutex::default(),
                fold: Mutex::default(),
                reserved: vec![],
                clears: Mutex::default(),
            }
        }

        /// An authority where laptop reserved a name it recorded no member for.
        fn reserved_by_laptop(clearing: Clearing) -> Self {
            Sends {
                reserved: vec![Unrecorded {
                    herd: "h".into(),
                    host: "laptop".into(),
                    clearing,
                }],
                ..Sends::answering(0, "released lh-1")
            }
        }

        /// Folds in that laptop is `connected`, as `serve` publishes it.
        fn laptop(&self, connected: bool) {
            let body = serde_json::json!({
                "kind": "host.state", "host": "laptop", "connected": connected,
                "since": "2026-12-19T10:00:00Z",
            });
            self.fold_in(body);
        }

        fn fold_in(&self, body: serde_json::Value) {
            let event = crate::herd_log::Event {
                seq: 0,
                write_id: String::new(),
                body,
            };
            crate::herd_state::fold(&mut self.fold.lock().unwrap(), &event);
        }

        fn waiting(&self) -> serde_json::Value {
            self.fold.lock().unwrap()["waiting"].clone()
        }

        fn waits(&self) -> Vec<Duration> {
            self.waits.lock().unwrap().clone()
        }

        fn sent(&self) -> Vec<(String, String, requests::Request)> {
            self.sent.lock().unwrap().clone()
        }
    }

    impl Elsewhere for Sends {
        fn label(&self) -> &str {
            "desk"
        }

        fn serves(&self) -> bool {
            !self.remote
        }

        fn joined(&self) -> bool {
            self.joined
        }

        fn send(
            &self,
            herd: &str,
            host: &str,
            request: &requests::Request,
            wait: Duration,
        ) -> Result<Done> {
            if let Some(locks) = &self.locks {
                self.feeding.lock().unwrap().push(locks.feeding().unwrap());
            }
            self.waits.lock().unwrap().push(wait);
            let sent = (herd.into(), host.into(), request.clone());
            self.sent.lock().unwrap().push(sent);
            Ok(self.done.clone())
        }

        fn away(&self, herd: &str) -> Result<Away> {
            assert_eq!(herd, "h");
            Ok(Away::of(&self.fold.lock().unwrap()))
        }

        fn set_waiting(&self, herd: &str, member: &str, wait: Option<&Wait>) -> Result<()> {
            assert_eq!(herd, "h");
            self.fold_in(crate::away::wait_body(member, wait));
            Ok(())
        }

        fn clear_reservations(&self, member: &str) -> Result<Vec<Unrecorded>> {
            self.clears.lock().unwrap().push(member.into());
            Ok(self.reserved.clone())
        }
    }

    #[test]
    fn releasing_a_name_only_a_reservation_holds_clears_it_without_asking_its_host() {
        let world = World::new();
        let laptop = Sends::reserved_by_laptop(Clearing::Cleared);

        let unrecorded = reaching(&world, &laptop, &release_op("lh-1", false)).unwrap();
        world.add(released_on_laptop());
        let fed_before = reaching(&world, &laptop, &release_op("lh-1", false)).unwrap();

        let line = "cleared laptop's reservation of lh-1 in h: feed may spawn it again";
        for (code, kept) in [unrecorded, fed_before] {
            assert_eq!((code, kept.out), (0, vec![line.to_string()]));
        }
        assert!(laptop.sent().is_empty());
    }

    #[test]
    fn releasing_a_name_reserved_minutes_ago_is_refused_and_an_unknown_name_is_not_in_the_ledger() {
        let world = World::new();
        let release = |elsewhere: &Sends| {
            let released = reaching(&world, elsewhere, &release_op("lh-1", false));
            format!("{:#}", released.err().unwrap())
        };

        let starting = release(&Sends::reserved_by_laptop(Clearing::Live));
        let ahead = Clearing::DatedAhead("2026-12-19T10:00:00Z".into());
        let dated_ahead = release(&Sends::reserved_by_laptop(ahead));
        let still_live = release(&Sends::reserved_by_laptop(Clearing::StillLive));
        let unknown = release(&Sends::answering(0, ""));

        assert_eq!(
            starting,
            "refused: laptop reserved lh-1 less than 30 minutes ago, so it may be starting it; \
             release it after that"
        );
        assert_eq!(
            dated_ahead,
            "refused: laptop's reservation of lh-1 is dated 2026-12-19T10:00:00Z, which is still \
             to come, so a machine's clock is wrong and laptop may be starting it; check the \
             clocks on this machine, laptop and the authority, then release it again; if they \
             are right and it isn't running there, `loopherd add` starts it"
        );
        assert_eq!(
            still_live,
            "refused: the authority still counts laptop's reservation of lh-1 in h live by its own \
             clock, so laptop may be starting it; check this machine's clock against the \
             authority's, then release it again once 30 minutes have passed there"
        );
        assert_eq!(unknown, "lh-1 is not in the ledger");
    }

    #[test]
    fn a_release_that_leaves_a_reservation_of_a_name_released_before_warns_why() {
        let ahead = Clearing::DatedAhead("2026-12-19T10:00:00Z".into());
        for (clearing, why) in [
            (
                Clearing::Live,
                "laptop reserved lh-1 less than 30 minutes ago",
            ),
            (
                ahead,
                "laptop's reservation of lh-1 is dated 2026-12-19T10:00:00Z",
            ),
            (
                Clearing::StillLive,
                "the authority still counts laptop's reservation of lh-1 in h live",
            ),
        ] {
            let world = World::new();
            world.add(released_on_laptop());
            let laptop = Sends::reserved_by_laptop(clearing);

            let (code, kept) = reaching(&world, &laptop, &release_op("lh-1", false)).unwrap();

            assert_eq!((code, kept.out), (0, vec!["released lh-1".to_string()]));
            assert_eq!(kept.err.len(), 1, "{:?}", kept.err);
            assert!(
                kept.err[0].starts_with(&format!("warning: {why}")),
                "{:?}",
                kept.err
            );
        }
    }

    #[test]
    fn a_release_that_clears_one_herds_reservation_warns_of_another_it_leaves() {
        let world = World::new();
        let mut laptop = Sends::reserved_by_laptop(Clearing::Cleared);
        laptop.reserved.push(Unrecorded {
            herd: "g".into(),
            host: "tower".into(),
            clearing: Clearing::Live,
        });

        let (code, kept) = reaching(&world, &laptop, &release_op("lh-1", false)).unwrap();

        assert_eq!((code, kept.out.len()), (0, 1));
        assert_eq!(
            kept.err,
            [
                "warning: tower reserved lh-1 less than 30 minutes ago, so it may be starting it; \
              release it after that"
            ]
        );
    }

    fn released_on_laptop() -> AgentRecord {
        let mut released = on("laptop", "lh-1");
        released.retired = true;
        released.released_at = Some("2026-12-19T10:00:00Z".into());
        released
    }

    #[test]
    fn a_leads_release_never_clears_another_machines_reservation() {
        let world = World::new();
        world.add(released_on_laptop());
        let laptop = Arc::new(Sends::reserved_by_laptop(Clearing::Cleared));
        let serving = world.serve_reaching(FakeHerdr::new(&[]), laptop.clone());

        let (out, ..) = world.client().call(&release_op("lh-1", false)).unwrap();

        assert_eq!(out, "released lh-1");
        assert!(laptop.clears.lock().unwrap().is_empty());
        world.retire("lead-h");
        let (served, _) = serving.join().unwrap();
        served.unwrap();
    }

    #[test]
    fn a_release_told_what_to_do_with_the_branch_never_clears_another_machines_reservation() {
        for (keep_branch, drop_branch) in [(true, false), (false, true)] {
            let world = World::new();
            let laptop = Sends::reserved_by_laptop(Clearing::Cleared);
            let release = Op::Release {
                name: "lh-1".into(),
                keep_branch,
                drop_branch,
            };

            let unrecorded = reaching(&world, &laptop, &release);
            world.add(released_on_laptop());
            let (_, kept) = reaching(&world, &laptop, &release).unwrap();

            let refused = format!("{:#}", unrecorded.err().unwrap());
            assert_eq!(refused, "lh-1 is not in the ledger");
            assert_eq!(kept.out, ["released lh-1"]);
            assert!(laptop.clears.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn a_member_not_yet_released_is_released_as_ever_whatever_its_authority_holds() {
        let world = World::new();
        world.add(on("laptop", "lh-1"));
        let laptop = Sends::reserved_by_laptop(Clearing::Cleared);

        let (_, kept) = reaching(&world, &laptop, &release_op("lh-1", false)).unwrap();

        assert_eq!(kept.out, ["released lh-1"]);
        assert_eq!(laptop.sent().len(), 1);
    }

    fn reaching(world: &World, elsewhere: &Sends, op: &Op) -> Result<(i32, Kept)> {
        let herdr = FakeHerdr::new(&[]);
        let lfs = &crate::lfs_lock::GitLfs;
        run_with_locks(&herdr, world, None, op, lfs, Some(elsewhere))
    }

    fn on(host: &str, name: &str) -> AgentRecord {
        let mut record = member(name, Some("h"));
        record.host = Some(host.into());
        record
    }

    /// A member of herd h on laptop whose done check passes at the next feed.
    fn finished_on_laptop(world: &World) {
        let file = world.paths.herds_dir().join("h.toml");
        let herd = std::fs::read_to_string(&file).unwrap();
        let checked = herd.replace("[queue]", "done = \"true\"\n[queue]");
        std::fs::write(file, checked).unwrap();
        let mut finished = on("laptop", "lh-1");
        finished.template = Some("pr".into());
        finished.params = Some([("number".to_string(), "1".to_string())].into());
        world.add(finished);
    }

    fn feed_op() -> Op {
        Op::Feed {
            herd: "h".into(),
            dry_run: false,
            ready_timeout_secs: 60,
        }
    }

    #[test]
    fn a_feed_sends_to_another_host_only_once_its_lock_is_released() {
        let world = World::new();
        finished_on_laptop(&world);
        let laptop = Sends {
            locks: Some(world.paths.locks()),
            ..Sends::answering(0, "retired lh-1; tab closed")
        };

        let (code, kept) = reaching(&world, &laptop, &feed_op()).unwrap();

        assert_eq!(
            (code, kept.out[0].as_str()),
            (0, "retired lh-1; tab closed")
        );
        assert_eq!(*laptop.feeding.lock().unwrap(), [false]);
    }

    #[test]
    fn a_feed_on_a_machine_that_serves_no_authority_leaves_remote_members_alone() {
        let world = World::new();
        finished_on_laptop(&world);
        let laptop = Sends {
            remote: true,
            ..Sends::answering(0, "retired lh-1; tab closed")
        };

        let (code, kept) = reaching(&world, &laptop, &feed_op()).unwrap();

        assert_eq!(code, 0);
        assert_eq!(
            kept.out[0],
            "left lh-1: it runs on laptop, which this feed doesn't reach"
        );
        assert_eq!(laptop.sent(), []);
    }

    struct RefusesUpdateOf(FileLedger, &'static str);

    impl Ledger for RefusesUpdateOf {
        fn entries(&self) -> Result<BTreeMap<String, AgentRecord>> {
            self.0.entries()
        }

        fn record(&mut self, record: AgentRecord) -> Result<()> {
            self.0.record(record)
        }

        fn update(
            &mut self,
            name: &str,
            change: &mut dyn FnMut(&mut AgentRecord) -> Result<()>,
        ) -> Result<AgentRecord> {
            if name == self.1 {
                bail!("disk full")
            }
            self.0.update(name, change)
        }

        fn remove_herd(
            &mut self,
            _: &str,
            _: &mut dyn FnMut(&[String]) -> Result<()>,
        ) -> Result<crate::ledger::RemovedHerd> {
            unreachable!()
        }

        fn started(
            &mut self,
            mailboxes: &dyn Mailboxes,
            name: &str,
            at: SystemTime,
            resumed: bool,
        ) -> Result<Option<String>> {
            self.0.started(mailboxes, name, at, resumed)
        }
    }

    #[test]
    fn a_feed_that_fails_after_queueing_a_remote_note_still_sends_it_or_warns_naming_it() {
        use crate::ledger::AfterMerge;
        let unsent = "warning: note to lh-1's mailbox on laptop: refused: host laptop is not \
                      connected";
        for (done, warned) in [
            (requests::Done::not_connected("laptop"), vec![unsent]),
            (Sends::answering(0, "").done, vec![]),
        ] {
            let world = World::new();
            let exited = Process { pid: 8, start: 80 };
            for name in ["lh-1", "lh-2"] {
                let mut interrupted = on("laptop", name);
                interrupted.after_merge = Some(AfterMerge::Pending { owner: exited });
                world.add(interrupted);
            }
            let laptop = Sends {
                done,
                ..Sends::answering(0, "")
            };
            let mut ledger = RefusesUpdateOf(world.ledger(), "lh-2");
            let mut kept = Kept::default();

            let failed = run_on(
                &mut ledger,
                &FakeHerdr::new(&[]),
                &world,
                None,
                &feed_op(),
                &crate::lfs_lock::GitLfs,
                Some(&laptop),
                &mut kept,
            );

            assert_eq!(format!("{:#}", failed.unwrap_err()), "ledger: disk full");
            assert_eq!(
                world.ledger().entries().unwrap()["lh-1"].after_merge,
                Some(AfterMerge::Noted)
            );
            let note = requests::Request::Note {
                member: "lh-1".into(),
                created: Some(on("laptop", "lh-1").created),
                text: "after_merge interrupted: the feed running it exited before noting an \
                       outcome; check what ran and finish its commands by hand"
                    .into(),
            };
            assert_eq!(laptop.sent(), [("h".into(), "laptop".into(), note)]);
            assert_eq!(kept.err, warned);
        }
    }

    #[test]
    fn a_joined_machine_tells_a_member_elsewhere_but_retires_releases_and_restarts_only_its_own() {
        let world = World::new();
        world.add(on("laptop", "lh-1"));
        let joined = Sends {
            joined: true,
            ..Sends::answering(0, "told lh-1; it's working")
        };
        let steering = [
            retire_op("lh-1", true, false),
            release_op("lh-1", false),
            Op::Restart {
                name: "lh-1".into(),
                force: true,
                resume_only: false,
            },
        ];

        let told = reaching(&world, &joined, &tell("lh-1", "rebase")).unwrap();
        let refused: Vec<String> = steering
            .iter()
            .map(|op| format!("{:#}", reaching(&world, &joined, op).err().unwrap()))
            .collect();

        assert_eq!(told.0, 0);
        assert_eq!(joined.sent().len(), 1, "{:?}", joined.sent());
        for refusal in refused {
            assert!(refusal.contains("lh-1 runs on laptop"), "{refusal}");
        }
    }

    #[test]
    fn a_members_verbs_go_to_the_machine_hosting_it_and_its_answer_is_theirs() {
        let world = World::new();
        world.add(on("laptop", "lh-1"));
        let laptop = Sends::answering(0, "told lh-1; it's working");
        let ops = [
            tell("lh-1", "rebase"),
            retire_op("lh-1", true, false),
            release_op("lh-1", false),
            Op::Restart {
                name: "lh-1".into(),
                force: true,
                resume_only: false,
            },
        ];

        let ran: Vec<(i32, Vec<String>)> = ops
            .iter()
            .map(|op| reaching(&world, &laptop, op).map(|(code, kept)| (code, kept.out)))
            .collect::<Result<_>>()
            .unwrap();

        let told = (0, vec!["told lh-1; it's working".to_string()]);
        assert_eq!(ran, vec![told; 4]);
        let member = || "lh-1".to_string();
        let to_laptop = |request| ("h".to_string(), "laptop".to_string(), request);
        assert_eq!(
            laptop.sent(),
            [
                to_laptop(requests::Request::Tell {
                    member: member(),
                    text: "rebase".into(),
                }),
                to_laptop(requests::Request::Retire {
                    member: member(),
                    close: true,
                    force: false,
                    lead: None,
                }),
                to_laptop(requests::Request::Release {
                    member: member(),
                    keep_branch: false,
                    drop_branch: false,
                    lead: None,
                }),
                to_laptop(requests::Request::Restart {
                    member: member(),
                    force: true,
                    resume_only: false,
                    lead: None,
                }),
            ]
        );
        assert!(!world.ledger().entries().unwrap()["lh-1"].retired);
    }

    #[test]
    fn a_leads_broker_sends_its_herds_member_elsewhere_and_refuses_anothers_and_an_add() {
        let world = World::new();
        world.herd("g");
        world.add(on("laptop", "lh-1"));
        let mut other = on("laptop", "lh-9");
        other.herd = Some("g".into());
        world.add(other);
        let laptop = Arc::new(Sends::answering(0, "told lh-1; it's working"));
        let serving = world.serve_reaching(FakeHerdr::new(&[]), laptop.clone());
        let add = Op::Add {
            herd: "h".into(),
            template: "pr".into(),
            params: vec!["7".into()],
            claude_args: vec![],
            dry_run: false,
            ready_timeout_secs: 30,
            no_focus: false,
            host: Some("laptop".into()),
        };

        let told = world.client().call(&tell("lh-1", "rebase")).unwrap();
        let elsewhere = world.client().call(&tell("lh-9", "rebase")).unwrap_err();
        let added = world.client().call(&add).unwrap_err();
        let restart = Op::Restart {
            name: "lh-1".into(),
            force: false,
            resume_only: true,
        };
        for op in [release_op("lh-1", false), restart] {
            world.client().call(&op).unwrap();
        }

        assert_eq!(told.0, "told lh-1; it's working");
        assert_eq!(
            format!("{elsewhere:#}"),
            "lead-h's broker refused tell: lh-9 is in herd g; lead-h reaches only herd h's workers"
        );
        assert!(
            format!("{added:#}").contains("refused: a lead adds members on its herd's host alone"),
            "{added:#}"
        );
        let sent: Vec<requests::Request> = laptop.sent().into_iter().map(|(.., r)| r).collect();
        let lead = Some("lead-h".to_string());
        assert_eq!(
            sent[1..],
            [
                requests::Request::Release {
                    member: "lh-1".into(),
                    keep_branch: false,
                    drop_branch: false,
                    lead: lead.clone(),
                },
                requests::Request::Restart {
                    member: "lh-1".into(),
                    force: false,
                    resume_only: true,
                    lead,
                },
            ]
        );
        // Within the 120s the lead waits for a tell, whose lane the broker holds meanwhile.
        assert!(
            laptop.waits()[0] < Duration::from_secs(120),
            "{:?}",
            laptop.waits()
        );
        world.retire("lead-h");
        let (served, _) = serving.join().unwrap();
        served.unwrap();
    }

    #[test]
    fn a_leads_retire_release_and_restart_wait_for_a_disconnected_host_too() {
        let world = World::new();
        world.add(on("laptop", "lh-1"));
        let laptop = Arc::new(Sends::answering(0, "ran on laptop"));
        let serving = world.serve_reaching(FakeHerdr::new(&[]), laptop.clone());
        let restart = Op::Restart {
            name: "lh-1".into(),
            force: false,
            resume_only: false,
        };

        for (step, op) in [
            ("retire", retire_op("lh-1", true, false)),
            ("release", release_op("lh-1", false)),
            ("restart", restart),
        ] {
            let sent_before = laptop.sent().len();
            laptop.laptop(false);
            let (out, err, code) = world.client().call(&op).unwrap();
            let wait_while_away = laptop.waiting();
            let sent_while_away = laptop.sent().len() - sent_before;
            laptop.laptop(true);
            let back = world.client().call(&op).unwrap();

            let line = format!(
                "waiting: {step} for lh-1, laptop disconnected since 2026-12-19T10:00:00Z; \
                 try it again on a later pass"
            );
            assert_eq!((out, err, code), (String::new(), line, WAITING_EXIT));
            assert_eq!(
                wait_while_away,
                serde_json::json!({"lh-1": {"step": step, "host": "laptop"}})
            );
            assert_eq!(sent_while_away, 0, "{step}");
            assert_eq!((back.0.as_str(), back.2), ("ran on laptop", 0), "{step}");
            assert_eq!(laptop.sent().len() - sent_before, 1, "{step}");
            assert_eq!(laptop.waiting(), serde_json::json!({}), "{step}");
        }
        world.retire("lead-h");
        let (served, _) = serving.join().unwrap();
        served.unwrap();
    }

    #[test]
    fn a_leads_step_on_a_member_whose_host_is_disconnected_waits_and_runs_on_a_later_try() {
        let world = World::new();
        world.add(on("laptop", "lh-1"));
        let laptop = Arc::new(Sends::answering(0, "told lh-1; it's working"));
        laptop.laptop(false);
        let serving = world.serve_reaching(FakeHerdr::new(&[]), laptop.clone());

        let away = world.client().call(&tell("lh-1", "rebase")).unwrap();
        let wait_while_away = laptop.waiting();
        laptop.laptop(true);
        let back = world.client().call(&tell("lh-1", "rebase")).unwrap();

        assert_eq!(
            away,
            (
                String::new(),
                "waiting: tell for lh-1, laptop disconnected since 2026-12-19T10:00:00Z; \
                 try it again on a later pass"
                    .to_string(),
                WAITING_EXIT
            )
        );
        assert_eq!(
            wait_while_away,
            serde_json::json!({"lh-1": {"step": "tell", "host": "laptop"}})
        );
        assert_eq!(back.0, "told lh-1; it's working");
        assert_eq!(laptop.sent().len(), 1);
        assert_eq!(laptop.waiting(), serde_json::json!({}));
        world.retire("lead-h");
        let (served, _) = serving.join().unwrap();
        served.unwrap();
    }

    #[test]
    fn a_persons_step_on_a_member_whose_host_is_disconnected_is_sent_and_refused_at_once() {
        let world = World::new();
        world.add(on("laptop", "lh-1"));
        let laptop = Sends::answering(2, "refused: host laptop is not connected");
        laptop.laptop(false);

        let (code, kept) = reaching(&world, &laptop, &tell("lh-1", "rebase")).unwrap();

        assert_eq!(code, 2);
        assert_eq!(kept.err, ["refused: host laptop is not connected"]);
        assert_eq!(laptop.sent().len(), 1);
        assert_eq!(laptop.waiting(), serde_json::json!({}));
    }

    #[test]
    fn an_add_placed_on_another_machine_this_one_cant_reach_is_refused_not_started_here() {
        let world = World::new();
        let add = Op::Add {
            herd: "h".into(),
            template: "pr".into(),
            params: vec!["7".into()],
            claude_args: vec![],
            dry_run: false,
            ready_timeout_secs: 30,
            no_focus: false,
            host: Some("laptop".into()),
        };

        let refused = run_here(&FakeHerdr::new(&[]), &world, None, &add)
            .err()
            .unwrap();

        assert_eq!(
            format!("{refused:#}"),
            "refused: --host laptop: this machine has no host label to reach laptop from"
        );
        assert!(!world.ledger().entries().unwrap().contains_key("pr-7"));
    }

    #[test]
    fn a_refusal_from_the_members_host_is_printed_as_an_error_with_its_code() {
        let world = World::new();
        world.add(on("laptop", "lh-1"));
        let laptop = Sends::answering(2, "refused: host laptop is not connected");

        let (code, kept) = reaching(&world, &laptop, &tell("lh-1", "rebase")).unwrap();

        assert_eq!((code, kept.out), (2, vec![]));
        assert_eq!(kept.err, ["refused: host laptop is not connected"]);
    }

    #[test]
    fn a_member_on_this_machine_or_named_by_its_own_label_runs_here() {
        let world = World::new();
        world.add(member("lh-1", Some("h")));
        world.add(on("desk", "lh-2"));
        let desk = Sends::answering(0, "sent");

        let ran: Vec<String> = ["lh-1", "lh-2"]
            .iter()
            .map(
                |name| match reaching(&world, &desk, &tell(name, "rebase")) {
                    Ok((_, kept)) => kept.out.join("\n"),
                    Err(e) => format!("{e:#}"),
                },
            )
            .collect();

        assert_eq!(desk.sent(), []);
        // This machine's herdr has neither, so each tell fails here rather than answering "sent".
        assert!(ran.iter().all(|r| r != "sent" && !r.is_empty()), "{ran:?}");
    }

    #[test]
    fn an_add_placed_on_another_machine_sends_its_template_and_takes_no_claude_arguments() {
        let world = World::new();
        let laptop = Sends::answering(0, "added pr-7");
        let add = |host: &str, claude_args: Vec<String>| Op::Add {
            herd: "h".into(),
            template: "pr".into(),
            params: vec!["7".into()],
            claude_args,
            dry_run: false,
            ready_timeout_secs: 30,
            no_focus: false,
            host: Some(host.into()),
        };

        let mut slow = add("laptop", vec![]);
        if let Op::Add {
            ready_timeout_secs, ..
        } = &mut slow
        {
            *ready_timeout_secs = 900;
        }
        let added = reaching(&world, &laptop, &add("laptop", vec![]));
        reaching(&world, &laptop, &slow).unwrap();
        let with_args = reaching(&world, &laptop, &add("laptop", vec!["--model".into()]));

        assert_eq!(added.unwrap().1.out, ["added pr-7"]);
        assert_eq!(
            format!("{:#}", with_args.err().unwrap()),
            "refused: an add on laptop takes its command line from the herd file alone; \
             drop the Claude arguments"
        );
        assert_eq!(
            laptop.sent()[0],
            (
                "h".to_string(),
                "laptop".to_string(),
                requests::Request::Add {
                    template: "pr".into(),
                    params: vec!["7".into()],
                    dry_run: false,
                    ready_timeout: 30,
                }
            )
        );
        assert_eq!(laptop.sent().len(), 2);
        // Ten minutes, or its ready timeout with five minutes to spare.
        assert_eq!(
            laptop.waits(),
            [Duration::from_secs(600), Duration::from_secs(1200)]
        );
    }

    #[test]
    fn a_member_hosted_elsewhere_in_no_herd_or_retired_with_a_tab_here_is_refused() {
        let world = World::new();
        let mut herdless = on("laptop", "lh-1");
        herdless.herd = None;
        world.add(herdless);
        world.add(on("laptop", "lh-2"));
        let laptop = Sends::answering(0, "sent");
        let with_tab = Op::Retire {
            name: "lh-2".into(),
            close: true,
            force: false,
            tab: Some("w1:t1".into()),
        };

        let herdless = reaching(&world, &laptop, &tell("lh-1", "rebase"))
            .err()
            .unwrap();
        let tabbed = reaching(&world, &laptop, &with_tab).err().unwrap();

        assert_eq!(
            format!("{herdless:#}"),
            "refused: lh-1 runs on laptop in no herd, so no request reaches it"
        );
        assert_eq!(
            format!("{tabbed:#}"),
            "refused: lh-2 runs on laptop, and --tab names a tab on this machine"
        );
        assert_eq!(laptop.sent(), []);
    }

    fn member(name: &str, herd: Option<&str>) -> AgentRecord {
        serde_json::from_value(json!({
            "name": name, "pane_id": format!("p-{name}"), "session_id": null, "repo": "/r",
            "worktree": null, "workspace": "w1", "prompt": null, "prompt_sent": true,
            "created": "2026-11-01T00:00:00Z", "herd": herd,
        }))
        .unwrap()
    }

    fn tell(name: &str, text: &str) -> Op {
        Op::Tell {
            name: name.into(),
            text: text.into(),
        }
    }

    /// A herdr whose `lh-1` shows its main view.
    fn telling_herdr() -> FakeHerdr {
        let herdr = FakeHerdr::new(&[]).with_agent("lh-1");
        herdr.set_screen("w9:p9", MAIN_VIEW);
        herdr
    }

    #[test]
    fn a_target_outside_the_herds_unretired_workers_is_refused_naming_why() {
        let world = World::new();
        world.herd("g");
        world.add(member("lh-9", Some("g")));
        world.add(member("lh-8", None));
        let mut unknown_role = member("lh-5", Some("h"));
        unknown_role.role = Some(crate::ledger::Role::Unknown("reviewer".into()));
        world.add(unknown_role);
        let mut retired = member("lh-7", Some("h"));
        retired.retired = true;
        world.add(retired);
        let serving = world.serve(telling_herdr());
        let reach = "lead-h reaches only herd h's workers";

        for (target, why) in [
            ("shepherd", format!("shepherd is the shepherd; {reach}")),
            (
                "shepherd-caelum",
                format!("shepherd-caelum is a shepherd; {reach}"),
            ),
            ("lh-9", format!("lh-9 is in herd g; {reach}")),
            ("lh-8", format!("lh-8 is in no herd; {reach}")),
            (
                "lh-5",
                format!("lh-5's role is from another loopherd version; {reach}"),
            ),
            (
                "lh-7",
                format!("no unretired member is named lh-7; {reach}"),
            ),
            (
                "lh-6",
                format!("no unretired member is named lh-6; {reach}"),
            ),
            (
                "lead-h",
                "lead-h is the lead itself; {command} reaches only herd h's workers".into(),
            ),
        ] {
            for op in [
                tell(target, "hi"),
                Op::Prompt {
                    name: target.into(),
                    force: true,
                },
                Op::Restart {
                    name: target.into(),
                    force: false,
                    resume_only: false,
                },
                Op::Restart {
                    name: target.into(),
                    force: false,
                    resume_only: true,
                },
                Op::Read {
                    name: target.into(),
                    lines: 40,
                },
            ] {
                let err = world.client().call(&op).unwrap_err();
                let command = op.command();
                let hint = match (target, &op) {
                    ("lead-h", Op::Restart { .. }) => {
                        "; it restarts itself with loopherd restart --self"
                    }
                    ("shepherd" | "shepherd-caelum", Op::Tell { .. }) => {
                        "; an owner messages a shepherd from the phone page \
                         (docs/authority.md, section 9)"
                    }
                    _ => "",
                };
                assert_eq!(
                    format!("{err:#}"),
                    format!(
                        "lead-h's broker refused {command}: {}{hint}",
                        why.replace("{command}", command)
                    )
                );
            }
        }
        world.add(member("lh-1", Some("h")));
        for resume_only in [false, true] {
            let forced = Op::Restart {
                name: "lh-1".into(),
                force: true,
                resume_only,
            };
            assert_eq!(
                format!("{:#}", world.client().call(&forced).unwrap_err()),
                "lead-h's broker refused restart: restart --force skips the checks that a member is \
                 finished since its handoff, so the human forces a restart; restart it once its stop \
                 reads finished"
            );
        }

        world.retire("lead-h");
        let (_, herdr) = serving.join().unwrap();
        assert_eq!(herdr.calls(), 0);
    }

    /// Herd h's file with an attended `grill` template whose `done` check passes.
    fn with_grill(world: &World) {
        let herd_file = world.paths.herds_dir().join("h.toml");
        let mut text = std::fs::read_to_string(&herd_file).unwrap();
        text = text.replace(
            "[queue]",
            "[template.grill]\nparams = [\"card\"]\nname = \"grill-{card}\"\nprompt = \"grill {card}\"\n\
             done = \"true\"\nattended = true\n[queue]",
        );
        std::fs::write(&herd_file, text).unwrap();
    }

    fn grill(name: &str) -> AgentRecord {
        let mut grill = member(name, Some("h"));
        grill.template = Some("grill".into());
        grill.params = Some([("card".to_string(), "1".to_string())].into());
        grill.attended = Some(Default::default());
        grill
    }

    #[test]
    fn a_lead_s_broker_leaves_an_attended_member_and_template_to_the_human() {
        let world = World::new();
        with_grill(&world);
        world.add(grill("grill-1"));
        let serving = world.serve(telling_herdr());
        let why = "grill-1 is attended: the human works in its pane, so lead-h leaves it to them \
                   for its whole life; once merged, its done check reaps it, or the shepherd or \
                   the human retires it (D112)";

        for op in [
            Op::Prompt {
                name: "grill-1".into(),
                force: false,
            },
            Op::Restart {
                name: "grill-1".into(),
                force: false,
                resume_only: false,
            },
            Op::Restart {
                name: "grill-1".into(),
                force: false,
                resume_only: true,
            },
            retire_op("grill-1", true, false),
            release_op("grill-1", false),
        ] {
            assert_eq!(
                format!("{:#}", world.client().call(&op).unwrap_err()),
                format!("lead-h's broker refused {}: {why}", op.command())
            );
        }
        let add = Op::Add {
            herd: "h".into(),
            template: "grill".into(),
            params: vec!["2".into()],
            claude_args: vec![],
            dry_run: false,
            ready_timeout_secs: 60,
            no_focus: false,
            host: None,
        };
        assert_eq!(
            format!("{:#}", world.client().call(&add).unwrap_err()),
            "lead-h's broker refused add: template grill is attended, so only the shepherd or \
             the human adds it (D112)"
        );

        assert!(!world.ledger().entries().unwrap()["grill-1"].retired);
        world.retire("lead-h");
        let (_, herdr) = serving.join().unwrap();
        assert_eq!(herdr.calls(), 0);
    }

    /// Appends `body` to `name`'s mailbox, `minute` minutes after a fixed time.
    fn post(world: &World, name: &str, minute: u64, body: Body) {
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000 + minute * 60);
        FileMailboxes::in_state(world.paths.state_dir())
            .append(name, &crate::report::Entry::new(at, body))
            .unwrap();
    }

    fn done() -> Body {
        Body::report(Kind::Done, "PR 7 is up")
    }

    const UNDONE: &str = "lead-h's broker refused tell: lh-1 is attended and hasn't reported \
                          done since its start; tell it only once its PR is up (D112/D250)";

    #[test]
    fn a_lead_s_broker_tells_an_attended_member_what_holds_up_its_pr() {
        let world = World::new();
        with_grill(&world);
        world.add(grill("lh-1"));
        post(&world, "lh-1", 0, Body::Start { resumed: false });
        post(&world, "lh-1", 1, done());
        let serving = world.serve(telling_herdr());

        let told = world.client().call(&tell("lh-1", "CI fails on PR 7"));

        assert_eq!(told.unwrap().2, 0);
        world.retire("lead-h");
        let (_, herdr) = serving.join().unwrap();
        assert!(herdr.calls() > 0);
    }

    #[test]
    fn a_lead_s_broker_refuses_to_tell_an_attended_member_that_has_not_reported_done() {
        let world = World::new();
        with_grill(&world);
        world.add(grill("lh-1"));
        post(&world, "lh-1", 0, Body::Start { resumed: false });
        let serving = world.serve(telling_herdr());

        let told = world.client().call(&tell("lh-1", "CI fails on PR 7"));

        assert_eq!(format!("{:#}", told.unwrap_err()), UNDONE);
        world.retire("lead-h");
        let (_, herdr) = serving.join().unwrap();
        assert_eq!(herdr.calls(), 0);
    }

    #[test]
    fn a_lead_s_broker_refuses_to_tell_an_attended_member_restarted_since_its_done() {
        let world = World::new();
        with_grill(&world);
        world.add(grill("lh-1"));
        post(&world, "lh-1", 0, Body::Start { resumed: false });
        post(&world, "lh-1", 1, done());
        post(&world, "lh-1", 2, Body::Start { resumed: true });
        let serving = world.serve(telling_herdr());

        let before = world.client().call(&tell("lh-1", "CI fails on PR 7"));
        post(&world, "lh-1", 3, done());
        let after = world.client().call(&tell("lh-1", "CI fails on PR 7"));

        assert_eq!(format!("{:#}", before.unwrap_err()), UNDONE);
        assert_eq!(after.unwrap().2, 0);
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_lead_s_broker_refuses_to_tell_an_attended_member_whose_done_came_before_a_handoff_restart()
    {
        let world = World::new();
        with_grill(&world);
        world.add(grill("lh-1"));
        post(&world, "lh-1", 0, Body::Start { resumed: false });
        post(&world, "lh-1", 1, done());
        post(&world, "lh-1", 2, Body::report(Kind::Handoff, "limit"));
        post(&world, "lh-1", 3, Body::Start { resumed: false });
        let serving = world.serve(telling_herdr());

        let before = world.client().call(&tell("lh-1", "CI fails on PR 7"));
        post(&world, "lh-1", 4, done());
        let after = world.client().call(&tell("lh-1", "CI fails on PR 7"));

        assert_eq!(format!("{:#}", before.unwrap_err()), UNDONE);
        assert_eq!(after.unwrap().2, 0);
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_lead_s_broker_tells_an_attended_member_that_reported_again_since_its_done() {
        let world = World::new();
        with_grill(&world);
        world.add(grill("lh-1"));
        post(&world, "lh-1", 0, Body::Start { resumed: false });
        post(&world, "lh-1", 1, done());
        post(&world, "lh-1", 2, Body::report(Kind::Note, "CI is slow"));
        let serving = world.serve(telling_herdr());

        let told = world.client().call(&tell("lh-1", "CI fails on PR 7"));

        assert_eq!(told.unwrap().2, 0);
        world.retire("lead-h");
        let (_, herdr) = serving.join().unwrap();
        assert!(herdr.calls() > 0);
    }

    #[test]
    fn a_lead_s_broker_counts_no_done_from_before_an_attended_member_s_run() {
        let world = World::new();
        with_grill(&world);
        let mut added_again = grill("lh-1");
        added_again.created = "2027-01-15T08:02:00Z".into();
        world.add(added_again);
        post(&world, "lh-1", 0, Body::Start { resumed: false });
        post(&world, "lh-1", 1, done());
        let serving = world.serve(telling_herdr());

        let unmarked = world.client().call(&tell("lh-1", "CI fails on PR 7"));
        post(&world, "lh-1", 2, done());
        let own = world.client().call(&tell("lh-1", "CI fails on PR 7"));

        assert_eq!(format!("{:#}", unmarked.unwrap_err()), UNDONE);
        assert_eq!(own.unwrap().2, 0);
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_lead_s_broker_counts_no_done_from_before_an_attended_member_s_recorded_restart() {
        let world = World::new();
        with_grill(&world);
        let mut restarted = grill("lh-1");
        restarted.restarted_at = Some("2027-01-15T08:02:00Z".into());
        world.add(restarted);
        post(&world, "lh-1", 0, Body::Start { resumed: false });
        post(&world, "lh-1", 1, done());
        let serving = world.serve(telling_herdr());

        let unmarked = world.client().call(&tell("lh-1", "CI fails on PR 7"));
        post(&world, "lh-1", 3, done());
        let own = world.client().call(&tell("lh-1", "CI fails on PR 7"));

        assert_eq!(format!("{:#}", unmarked.unwrap_err()), UNDONE);
        assert_eq!(own.unwrap().2, 0);
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_lead_s_broker_refuses_to_tell_an_attended_member_whose_start_times_it_can_t_read() {
        for (created, restarted_at) in [
            ("later", None),
            ("2026-11-01T00:00:00Z", Some("later".to_string())),
        ] {
            let world = World::new();
            with_grill(&world);
            let mut unreadable = grill("lh-1");
            unreadable.created = created.into();
            unreadable.restarted_at = restarted_at;
            world.add(unreadable);
            post(&world, "lh-1", 0, Body::Start { resumed: false });
            post(&world, "lh-1", 1, done());
            let serving = world.serve(telling_herdr());

            let told = world.client().call(&tell("lh-1", "CI fails on PR 7"));

            world.retire("lead-h");
            let (_, herdr) = serving.join().unwrap();
            assert_eq!(format!("{:#}", told.unwrap_err()), UNDONE, "{created}");
            assert_eq!(herdr.calls(), 0);
        }
    }

    #[test]
    fn a_lead_s_broker_still_refuses_an_attended_member_once_it_is_retired() {
        let world = World::new();
        with_grill(&world);
        let mut retired = grill("grill-1");
        retired.retired = true;
        world.add(retired);
        let serving = world.serve(telling_herdr());

        for op in [
            retire_op("grill-1", true, false),
            release_op("grill-1", false),
        ] {
            assert_eq!(
                format!("{:#}", world.client().call(&op).unwrap_err()),
                format!(
                    "lead-h's broker refused {}: grill-1 is attended: the human works in its \
                     pane, so lead-h leaves it to them for its whole life; it is retired, so its \
                     release is the shepherd's or the human's (D112)",
                    op.command()
                )
            );
        }

        world.retire("lead-h");
        let (_, herdr) = serving.join().unwrap();
        assert_eq!(herdr.calls(), 0);
    }

    #[test]
    fn a_lead_s_feed_still_reaps_an_attended_member_once_its_done_check_passes() {
        let world = World::new();
        with_grill(&world);
        world.add(grill("grill-1"));
        let serving = world.serve(FakeHerdr::new(&[]));

        let (out, _, code) = world.client().call(&feed("h")).unwrap();

        assert_eq!(code, 0, "{out}");
        assert!(
            world.ledger().entries().unwrap()["grill-1"].retired,
            "{out}"
        );
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    fn retire_op(name: &str, close: bool, force: bool) -> Op {
        Op::Retire {
            name: name.into(),
            close,
            force,
            tab: None,
        }
    }

    fn release_op(name: &str, drop_branch: bool) -> Op {
        Op::Release {
            name: name.into(),
            keep_branch: false,
            drop_branch,
        }
    }

    /// A worker `pr-1` of herd `h` on a repo with an origin, its branch
    /// `feat/1` changing `changes` in a commit the default branch lacks,
    /// holding locks on `art/a.psd` and `art/b.psd`.
    struct Locked {
        world: World,
        _root: tempfile::TempDir,
        server: crate::lfs_lock::fake::FakeLfs,
    }

    impl Locked {
        fn new(changes: &str, retired: bool) -> Locked {
            use crate::worktree::testing::{git, repo_with_origin};
            let world = World::new();
            let root = tempfile::tempdir().unwrap();
            let repo = repo_with_origin(root.path());
            git(&repo, &["checkout", "--quiet", "-b", "feat/1"]).unwrap();
            let file = repo.join(changes);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "edited").unwrap();
            git(&repo, &["add", changes]).unwrap();
            let who = ["-c", "user.name=t", "-c", "user.email=t@t"];
            git(
                &repo,
                &[&who[..], &["commit", "--quiet", "-m", "edit"]].concat(),
            )
            .unwrap();
            git(&repo, &["checkout", "--quiet", "main"]).unwrap();
            let herd_file = world.paths.herds_dir().join("h.toml");
            let old = world.repos.path().join("h");
            let text = std::fs::read_to_string(&herd_file).unwrap().replace(
                &format!("{:?}", old.to_str().unwrap()),
                &format!("{:?}", repo.to_str().unwrap()),
            );
            std::fs::write(&herd_file, text).unwrap();
            let mut pr_1 = member("pr-1", Some("h"));
            pr_1.repo = repo;
            pr_1.branch = Some("feat/1".into());
            pr_1.retired = retired;
            world.add(pr_1);
            let server = crate::lfs_lock::fake::FakeLfs::new("o");
            let taker = crate::lfs_lock::Taker {
                herd: "h",
                member: "pr-1",
            };
            let paths = ["art/a.psd".to_string(), "art/b.psd".to_string()];
            let me = server.as_user("me");
            crate::lfs_lock::take_all(&me, &world.paths.state, &paths, taker, SystemTime::now())
                .unwrap();
            Locked {
                world,
                _root: root,
                server,
            }
        }

        fn run(&self, op: &Op) -> Kept {
            let herdr = FakeHerdr::new(&[]);
            let me = self.server.as_user("me");
            run_with_locks(&herdr, &self.world, None, op, &me, None)
                .unwrap()
                .1
        }

        /// Like `run`, on `ledger`.
        fn run_beside(&self, ledger: &mut FileLedger, op: &Op) -> Kept {
            let mut kept = Kept::default();
            run_on(
                ledger,
                &FakeHerdr::new(&[]),
                &self.world,
                None,
                op,
                &self.server.as_user("me"),
                None,
                &mut kept,
            )
            .unwrap();
            kept
        }

        fn locked(&self) -> Vec<String> {
            self.server.locks().into_iter().map(|l| l.path).collect()
        }

        fn questions(&self) -> Vec<String> {
            let mailboxes = FileMailboxes::in_state(self.world.paths.state_dir());
            mailboxes
                .history(&crate::lfs_lock::mailbox("h"))
                .unwrap()
                .0
                .into_iter()
                .filter_map(|e| match e.body {
                    Body::Question { text } => Some(text),
                    _ => None,
                })
                .collect()
        }
    }

    /// Each op that takes pr-1, the last worker, away, and whether it is retired before it.
    fn last_worker_leaves() -> [(Op, bool); 3] {
        let release = Op::Release {
            name: "pr-1".into(),
            keep_branch: true,
            drop_branch: false,
        };
        [
            (retire_op("pr-1", false, true), false),
            (retire_op("pr-1", true, true), false),
            (release, true),
        ]
    }

    #[test]
    fn retiring_a_member_whose_unmerged_commits_touch_a_locked_path_asks_and_keeps_that_lock() {
        let locked = Locked::new("art/a.psd", false);

        let kept = locked.run(&retire_op("pr-1", false, true));

        assert_eq!(locked.locked(), ["art/a.psd"], "{:?}", kept.out);
        assert!(
            kept.out
                .contains(&"unlocked for pr-1: art/b.psd".to_string())
        );
        assert!(
            kept.out
                .iter()
                .any(|l| l.starts_with("question: pr-1's unmerged commits touch art/a.psd")),
            "{:?}",
            kept.out
        );
        assert_eq!(locked.questions().len(), 1);
    }

    #[test]
    fn a_failed_unlock_as_the_last_worker_is_retired_or_released_is_left_to_the_next_feed_or_watch()
    {
        for (op, retired) in last_worker_leaves() {
            let locked = Locked::new("notes.txt", retired);
            locked.server.fail_unlock("L1");

            let kept = locked.run(&op);

            assert_eq!(locked.locked(), ["art/a.psd"], "{:?}", kept.out);
            assert!(
                (kept.out.iter()).any(|l| l.contains("unlock art/a.psd (L1) failed, retried")),
                "{:?}",
                kept.out
            );
            assert_eq!(locked.questions(), Vec::<String>::new(), "{:?}", kept.out);
        }
    }

    /// Whether each op in [`last_worker_leaves`] asks at once, run on what
    /// `ledger` makes of `h`'s own once `set_up`.
    fn asks_as_the_last_worker_leaves(
        set_up: impl Fn(&World),
        ledger: impl Fn(&World) -> FileLedger,
    ) -> Vec<bool> {
        let asks = |(op, retired): (Op, bool)| {
            let locked = Locked::new("notes.txt", retired);
            locked.server.fail_unlock("L1");
            set_up(&locked.world);

            let kept = locked.run_beside(&mut ledger(&locked.world), &op);

            let questions = locked.questions();
            let said = (kept.out.iter()).any(|l| l.starts_with("question: h has no open worker"));
            assert_eq!(questions.len(), usize::from(said), "{:?}", kept.out);
            assert!(questions.iter().all(|q| q.contains("art/a.psd (L1)")));
            said
        };
        last_worker_leaves().into_iter().map(asks).collect()
    }

    #[test]
    fn a_paused_herds_last_workers_failed_unlock_is_asked_about_at_once() {
        let pause = |world: &World| {
            crate::pause::pause(
                &world.paths,
                &crate::pause::FilePaused::new(&world.paths.paused),
                crate::pause::Herds::One("h"),
                None,
                SystemTime::now(),
            )
            .unwrap();
        };
        assert_eq!(
            asks_as_the_last_worker_leaves(pause, World::ledger),
            [true; 3]
        );
    }

    #[test]
    fn a_failed_unlock_is_asked_about_at_once_where_no_feed_or_watch_reads_this_machines_locks() {
        let unled = |world: &World| world.retire("lead-h");
        let led = |_: &World| {};
        let lead_there = || {
            let mut lead = on("desktop", "lead-h-desktop");
            lead.role = Some(Role::Lead);
            lead
        };
        let shared = |world: &World| {
            world.ledger().record(lead_there()).unwrap();
            world.ledger()
        };
        let joined = |others: Vec<AgentRecord>| {
            move |world: &World| {
                let others = others.iter().map(|r| (r.name.clone(), r.clone()));
                let path = world.dir.path().join("ledger.json");
                FileLedger::beside(path, "laptop".into(), others.collect())
            }
        };

        assert_eq!(asks_as_the_last_worker_leaves(unled, shared), [true; 3]);
        for others in [vec![], vec![lead_there()]] {
            let asks = asks_as_the_last_worker_leaves(unled, joined(others.clone()));
            assert_eq!(asks, [true; 3], "{others:?}");
            let asks = asks_as_the_last_worker_leaves(led, joined(others.clone()));
            assert_eq!(asks, [false; 3], "{others:?}");
        }
        assert_eq!(asks_as_the_last_worker_leaves(led, shared), [false; 3]);
        assert_eq!(
            asks_as_the_last_worker_leaves(unled, World::ledger),
            [false; 3]
        );
    }

    #[test]
    fn retiring_a_member_with_no_unmerged_commits_on_its_locked_paths_unlocks_them() {
        let locked = Locked::new("notes.txt", false);

        let kept = locked.run(&retire_op("pr-1", false, true));

        assert_eq!(locked.locked(), Vec::<String>::new(), "{:?}", kept.out);
        assert_eq!(locked.questions(), Vec::<String>::new());
    }

    #[test]
    fn releasing_a_member_whose_unmerged_commits_touch_a_locked_path_asks_and_keeps_that_lock() {
        let locked = Locked::new("art/b.psd", true);
        let keep = Op::Release {
            name: "pr-1".into(),
            keep_branch: true,
            drop_branch: false,
        };

        let kept = locked.run(&keep);

        assert_eq!(
            locked.locked(),
            ["art/b.psd"],
            "{:?} {:?}",
            kept.out,
            kept.err
        );
        assert_eq!(locked.questions().len(), 1);
    }

    #[test]
    fn releasing_a_member_with_no_unmerged_commits_on_its_locked_paths_unlocks_them() {
        let locked = Locked::new("notes.txt", true);
        let keep = Op::Release {
            name: "pr-1".into(),
            keep_branch: true,
            drop_branch: false,
        };

        let kept = locked.run(&keep);

        assert_eq!(
            locked.locked(),
            Vec::<String>::new(),
            "{:?} {:?}",
            kept.out,
            kept.err
        );
    }

    #[test]
    fn retire_and_release_reach_the_herd_s_workers_retired_or_not_and_nothing_else() {
        let world = World::new();
        world.herd("g");
        world.add(member("lh-9", Some("g")));
        world.add(member("lh-8", None));
        let mut other_lead = member("lead-x", Some("h"));
        other_lead.role = Some(Role::Lead);
        world.add(other_lead);
        let mut retired_lead = member("lead-y", Some("h"));
        retired_lead.role = Some(Role::Lead);
        retired_lead.retired = true;
        world.add(retired_lead);
        let mut retired_elsewhere = member("lh-10", Some("g"));
        retired_elsewhere.retired = true;
        world.add(retired_elsewhere);
        let serving = world.serve(telling_herdr());
        let reach = "lead-h reaches only herd h's workers";
        for (target, why) in [
            ("shepherd", format!("shepherd is the shepherd; {reach}")),
            (
                "shepherd-caelum",
                format!("shepherd-caelum is a shepherd; {reach}"),
            ),
            ("lh-9", format!("lh-9 is in herd g; {reach}")),
            ("lh-8", format!("lh-8 is in no herd; {reach}")),
            ("lead-x", format!("lead-x is a lead; {reach}")),
            ("lead-y", format!("lead-y is a lead; {reach}")),
            ("lh-10", format!("lh-10 is in herd g; {reach}")),
            ("lh-6", format!("no member is named lh-6; {reach}")),
            (
                "lead-h",
                "lead-h is the lead itself; {command} reaches only herd h's workers".into(),
            ),
        ] {
            for op in [
                retire_op(target, false, false),
                retire_op(target, true, false),
                release_op(target, false),
            ] {
                let command = op.command();
                let hint = match (target, &op) {
                    ("lead-h", Op::Retire { .. }) => {
                        "; retiring a lead is the shepherd's or the human's job"
                    }
                    _ => "",
                };
                assert_eq!(
                    format!("{:#}", world.client().call(&op).unwrap_err()),
                    format!(
                        "lead-h's broker refused {command}: {}{hint}",
                        why.replace("{command}", command)
                    )
                );
            }
        }
        world.add(member("lh-1", Some("h")));
        for (op, why) in [
            (
                retire_op("lh-1", false, true),
                "retire --force skips the check that a member is finished, so the human forces \
                 a retire; retire it once its stop reads finished",
            ),
            (
                retire_op("lh-1", true, true),
                "retire --force skips the check that a member is finished, so the human forces \
                 a retire; retire it once its stop reads finished",
            ),
            (
                Op::Retire {
                    name: "lh-1".into(),
                    close: true,
                    force: false,
                    tab: Some("w1:t1".into()),
                },
                "retire --tab closes a tab retire would keep, so the human confirms it is the \
                 member's and closes it",
            ),
            (
                release_op("lh-1", true),
                "release --drop-branch deletes commits not on the base, so the human drops a \
                 branch; release it plain or with --keep-branch",
            ),
            (
                Op::Release {
                    name: "lh-1".into(),
                    keep_branch: true,
                    drop_branch: true,
                },
                "release --drop-branch deletes commits not on the base, so the human drops a \
                 branch; release it plain or with --keep-branch",
            ),
        ] {
            assert_eq!(
                format!("{:#}", world.client().call(&op).unwrap_err()),
                format!("lead-h's broker refused {}: {why}", op.command())
            );
        }
        assert!(!world.ledger().entries().unwrap()["lh-1"].retired);

        world.retire("lead-h");
        let (_, herdr) = serving.join().unwrap();
        assert_eq!(herdr.calls(), 0);
    }

    #[test]
    fn in_a_sandboxed_lead_s_pane_retire_and_release_go_through_its_broker_and_call_no_herdr() {
        let world = World::new();
        let repo = world.repos.path().join("h");
        let mut lh_1 = member("lh-1", Some("h"));
        lh_1.repo = repo;
        world.add(lh_1);
        let serving = world.serve(FakeHerdr::new(&[]));
        let own = FakeHerdr::new(&[]);
        let client = world.route_from("p-lead-h");

        let retired = run_here(
            &own,
            &world,
            client.as_ref(),
            &retire_op("lh-1", false, false),
        );
        let closed = run_here(
            &own,
            &world,
            client.as_ref(),
            &retire_op("lh-1", true, false),
        );
        let released = run_here(&own, &world, client.as_ref(), &release_op("lh-1", false));

        let out = |done: Result<(i32, Kept)>| done.map(|(code, kept)| (code, kept.out));
        assert_eq!(out(retired).unwrap(), (0, vec!["retired lh-1".to_string()]));
        // A rerun of --close on a retired member, as after a failed close.
        let (code, closed) = out(closed).unwrap();
        assert_eq!(code, 0);
        assert!(
            closed[0].starts_with("lh-1 is already retired"),
            "{closed:?}"
        );
        assert_eq!(
            out(released).unwrap(),
            (
                0,
                vec!["released lh-1: feed may spawn it again".to_string()]
            )
        );
        assert!(world.ledger().entries().unwrap()["lh-1"].retired);
        assert_eq!(own.calls(), 0);
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_broker_feed_waits_on_after_merge_as_long_as_its_lead_waits_on_the_feed() {
        let world = World::new();
        let herdr = FakeHerdr::new(&[]);
        let mut ledger = world.ledger();
        let ctx = Ctx {
            shepherd: &crate::authority::MemShepherd::default(),
            herdr: &herdr,
            ledger: &mut ledger,
            paths: &world.paths,
            mailboxes: &FileMailboxes::in_state(world.paths.state_dir()),
            handoffs: &crate::handoff::FileHandoffs::new(world.paths.state_dir()),
            paused: &crate::pause::FilePaused::new(&world.paths.paused),
            locks: &world.paths.locks(),
            gates: &crate::gate_runs::FileGates::new(world.paths.state_dir()),
            procs: &crate::process::ProcFs,
            claude_dir: None,
            caller: Caller {
                requested: None,
                pane: None,
                socket: None,
                lineage: vec![],
                workspace: None,
                process: me(),
                lead: None,
                requester: None,
            },
            live: same_session,
            backgrounded: |_, _| None,
            spawn_waiter: no_waiter,
            prs: &NO_PRS,
            lfs: &crate::lfs_lock::GitLfs,
            elsewhere: None,
            reserve: None,
        };

        let req = feed_request(&ctx, "h", false, 60).unwrap();

        assert_eq!(req.after_merge_wait, Duration::from_secs(4 * 60 * 60));
    }

    /// Past the broker's reach check, as if it were ever loosened, the
    /// handlers' own guard still holds a lead to its herd.
    #[test]
    fn a_lead_s_retire_close_and_release_guard_its_herd_behind_the_reach_check() {
        let world = World::new();
        world.herd("g");
        let mut lh_9 = member("lh-9", Some("g"));
        lh_9.retired = true;
        world.add(lh_9);
        let herdr = FakeHerdr::new(&[]);
        let mut ledger = world.ledger();
        let mut ctx = Ctx {
            shepherd: &crate::authority::MemShepherd::default(),
            herdr: &herdr,
            ledger: &mut ledger,
            paths: &world.paths,
            mailboxes: &FileMailboxes::in_state(world.paths.state_dir()),
            handoffs: &crate::handoff::FileHandoffs::new(world.paths.state_dir()),
            paused: &crate::pause::FilePaused::new(&world.paths.paused),
            locks: &world.paths.locks(),
            gates: &crate::gate_runs::FileGates::new(world.paths.state_dir()),
            procs: &crate::process::ProcFs,
            claude_dir: None,
            caller: Caller {
                requested: None,
                pane: None,
                socket: None,
                lineage: vec![],
                workspace: None,
                process: me(),
                lead: Some(ForLead {
                    name: "lead-h".into(),
                    herd: "h".into(),
                    elsewhere: false,
                }),
                requester: None,
            },
            live: same_session,
            backgrounded: |_, _| None,
            spawn_waiter: no_waiter,
            prs: &NO_PRS,
            lfs: &crate::lfs_lock::GitLfs,
            elsewhere: None,
            reserve: None,
        };
        let mut kept = Kept::default();

        let close = retire_op("lh-9", true, false).carry_out(&mut ctx, &mut kept);
        let release = release_op("lh-9", false).carry_out(&mut ctx, &mut kept);

        let why = "refused: lh-9 isn't a member of lead-h's herd, and lead-h runs this loopherd";
        assert_eq!(format!("{:#}", close.unwrap_err()), why);
        assert_eq!(format!("{:#}", release.unwrap_err()), why);
    }

    #[test]
    fn a_retire_of_a_member_hosted_elsewhere_is_refused_before_asking_herdr_of_its_session() {
        let world = World::new();
        let mut away = member("lh-9", Some("h"));
        away.host = Some("laptop".into());
        away.socket = Some("/run/other/herdr.sock".into());
        world.add(away);
        let herdr = FakeHerdr::new(&[]);
        let mut ledger = world.ledger();
        let mut ctx = Ctx {
            shepherd: &crate::authority::MemShepherd::default(),
            herdr: &herdr,
            ledger: &mut ledger,
            paths: &world.paths,
            mailboxes: &FileMailboxes::in_state(world.paths.state_dir()),
            handoffs: &crate::handoff::FileHandoffs::new(world.paths.state_dir()),
            paused: &crate::pause::FilePaused::new(&world.paths.paused),
            locks: &world.paths.locks(),
            gates: &crate::gate_runs::FileGates::new(world.paths.state_dir()),
            procs: &crate::process::ProcFs,
            claude_dir: None,
            caller: Caller {
                requested: None,
                pane: None,
                socket: None,
                lineage: vec![],
                workspace: None,
                process: me(),
                lead: None,
                requester: None,
            },
            live: same_session,
            backgrounded: |_, _| None,
            spawn_waiter: no_waiter,
            prs: &NO_PRS,
            lfs: &crate::lfs_lock::GitLfs,
            elsewhere: None,
            reserve: None,
        };
        let mut kept = Kept::default();

        for op in [
            retire_op("lh-9", false, false),
            retire_op("lh-9", true, false),
            retire_op("lh-9", true, true),
        ] {
            let err = op.carry_out(&mut ctx, &mut kept).unwrap_err();
            assert_eq!(
                format!("{err:#}"),
                "refused: lh-9 runs on laptop; run it there"
            );
        }
        assert!(!world.ledger().entries().unwrap()["lh-9"].retired);
        assert_eq!(herdr.calls(), 0);
    }

    #[test]
    fn a_plain_retire_of_a_lead_removes_its_mcp_servers_and_keeps_the_settings_its_claude_runs_on()
    {
        let world = World::new();
        let mut lead = member("lead-x", Some("x"));
        lead.role = Some(Role::Lead);
        world.add(lead);
        let sandbox = world.paths.config_dir().join("sandbox");
        std::fs::create_dir_all(&sandbox).unwrap();
        for file in ["lead-x.json", "lead-x.mcp.json", "lead-x.lead.json"] {
            std::fs::write(sandbox.join(file), "{}").unwrap();
        }
        let herdr = FakeHerdr::new(&[]);
        let mut ledger = world.ledger();
        let mut ctx = Ctx {
            shepherd: &crate::authority::MemShepherd::default(),
            herdr: &herdr,
            ledger: &mut ledger,
            paths: &world.paths,
            mailboxes: &FileMailboxes::in_state(world.paths.state_dir()),
            handoffs: &crate::handoff::FileHandoffs::new(world.paths.state_dir()),
            paused: &crate::pause::FilePaused::new(&world.paths.paused),
            locks: &world.paths.locks(),
            gates: &crate::gate_runs::FileGates::new(world.paths.state_dir()),
            procs: &crate::process::ProcFs,
            claude_dir: None,
            caller: Caller {
                requested: None,
                pane: None,
                socket: None,
                lineage: vec![],
                workspace: None,
                process: me(),
                lead: None,
                requester: None,
            },
            live: same_session,
            backgrounded: |_, _| None,
            spawn_waiter: no_waiter,
            prs: &NO_PRS,
            lfs: &crate::lfs_lock::GitLfs,
            elsewhere: None,
            reserve: None,
        };
        let mut kept = Kept::default();

        let code = retire_op("lead-x", false, true)
            .carry_out(&mut ctx, &mut kept)
            .unwrap();

        let mcp = sandbox.join("lead-x.mcp.json");
        assert_eq!(
            (code, kept.out, kept.err),
            (
                0,
                vec![
                    "retired lead-x".into(),
                    format!("removed {}", mcp.display())
                ],
                vec![]
            )
        );
        assert!(!mcp.exists());
        assert!(sandbox.join("lead-x.json").exists());
        assert!(sandbox.join("lead-x.lead.json").exists());
    }

    #[test]
    fn a_leads_retire_of_an_entry_forged_as_its_member_leaves_that_names_lead_files() {
        let world = World::new();
        world.add(member("lead-x", Some("h")));
        let sandbox = world.paths.config_dir().join("sandbox");
        std::fs::create_dir_all(&sandbox).unwrap();
        for file in ["lead-x.json", "lead-x.mcp.json"] {
            std::fs::write(sandbox.join(file), "{}").unwrap();
        }
        let herdr = FakeHerdr::new(&[]);
        let mut ledger = world.ledger();
        let mut ctx = Ctx {
            shepherd: &crate::authority::MemShepherd::default(),
            herdr: &herdr,
            ledger: &mut ledger,
            paths: &world.paths,
            mailboxes: &FileMailboxes::in_state(world.paths.state_dir()),
            handoffs: &crate::handoff::FileHandoffs::new(world.paths.state_dir()),
            paused: &crate::pause::FilePaused::new(&world.paths.paused),
            locks: &world.paths.locks(),
            gates: &crate::gate_runs::FileGates::new(world.paths.state_dir()),
            procs: &crate::process::ProcFs,
            claude_dir: None,
            caller: Caller {
                requested: None,
                pane: Some("p-lead-h".into()),
                socket: None,
                lineage: vec![],
                workspace: Some("w1".into()),
                process: me(),
                lead: Some(ForLead {
                    name: "lead-h".into(),
                    herd: "h".into(),
                    elsewhere: false,
                }),
                requester: None,
            },
            live: same_session,
            backgrounded: |_, _| None,
            spawn_waiter: no_waiter,
            prs: &NO_PRS,
            lfs: &crate::lfs_lock::GitLfs,
            elsewhere: None,
            reserve: None,
        };
        let mut kept = Kept::default();

        let code = retire_op("lead-x", false, false)
            .carry_out(&mut ctx, &mut kept)
            .unwrap();

        assert_eq!((code, kept.out), (0, vec!["retired lead-x".to_string()]));
        assert!(sandbox.join("lead-x.mcp.json").exists());
        assert!(sandbox.join("lead-x.json").exists());
    }

    #[test]
    fn a_broker_s_plain_retire_removes_marks_and_records_tokens_in_the_state_dir_s_mailboxes() {
        let world = World::new();
        let mut worker = member("lh-1", Some("h"));
        worker.session_id = Some("s1".into());
        world.add(worker);
        let mailboxes = world.paths.state_dir().join("reports");
        std::fs::create_dir_all(mailboxes.join("lh-1")).unwrap();
        std::fs::write(mailboxes.join("lh-1.notified"), "question t1\n").unwrap();
        std::fs::write(mailboxes.join("lh-1.blocked"), "").unwrap();
        let stop = r#"{"at": "2026-11-01T09:30:00Z", "kind": "stop", "session": "s1", "crons": 0, "background": {"shells": 0, "subagents": 0, "other": 0}}"#;
        std::fs::write(mailboxes.join("lh-1/mailbox.jsonl"), format!("{stop}\n")).unwrap();
        let claude_dir = world.dir.path().join("claude");
        let project = claude_dir.join("projects/-r");
        std::fs::create_dir_all(&project).unwrap();
        let line = r#"{"type": "assistant", "timestamp": "2026-11-01T09:10:00Z", "message": {"id": "m1", "model": "opus", "usage": {"input_tokens": 1, "cache_creation_input_tokens": 2, "cache_read_input_tokens": 3, "output_tokens": 4}}}"#;
        std::fs::write(project.join("s1.jsonl"), format!("{line}\n")).unwrap();
        let herdr = FakeHerdr::new(&[]);
        let mut ledger = world.ledger();
        let mut ctx = Ctx {
            shepherd: &crate::authority::MemShepherd::default(),
            herdr: &herdr,
            ledger: &mut ledger,
            paths: &world.paths,
            mailboxes: &FileMailboxes::in_state(world.paths.state_dir()),
            handoffs: &crate::handoff::FileHandoffs::new(world.paths.state_dir()),
            paused: &crate::pause::FilePaused::new(&world.paths.paused),
            locks: &world.paths.locks(),
            gates: &crate::gate_runs::FileGates::new(world.paths.state_dir()),
            procs: &crate::process::ProcFs,
            claude_dir: Some(claude_dir),
            caller: Caller {
                requested: None,
                pane: Some("p-lead-h".into()),
                socket: None,
                lineage: vec![],
                workspace: Some("w1".into()),
                process: me(),
                lead: Some(ForLead {
                    name: "lead-h".into(),
                    herd: "h".into(),
                    elsewhere: false,
                }),
                requester: None,
            },
            live: same_session,
            backgrounded: |_, _| None,
            spawn_waiter: no_waiter,
            prs: &NO_PRS,
            lfs: &crate::lfs_lock::GitLfs,
            elsewhere: None,
            reserve: None,
        };
        let mut kept = Kept::default();

        let code = retire_op("lh-1", false, false)
            .carry_out(&mut ctx, &mut kept)
            .unwrap();

        assert_eq!(
            (code, kept.out, kept.err),
            (0, vec!["retired lh-1".into()], vec![])
        );
        assert!(!mailboxes.join("lh-1.notified").exists());
        assert!(!mailboxes.join("lh-1.blocked").exists());
        let text = std::fs::read_to_string(mailboxes.join("lh-1/mailbox.jsonl")).unwrap();
        let usage: serde_json::Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
        assert_eq!(usage["kind"], "usage", "{text}");
        assert_eq!(usage["models"]["opus"]["output"], 4);
        assert!(world.ledger().entries().unwrap()["lh-1"].retired);
    }

    #[test]
    fn the_herd_comes_from_the_launch_record_not_the_ledger() {
        let world = World::new();
        world.herd("g");
        world.add(member("lh-9", Some("g")));
        world
            .ledger()
            .update("lead-h", &mut |r| {
                r.herd = Some("g".into());
                Ok(())
            })
            .unwrap();
        let serving = world.serve(telling_herdr());

        let err = world.client().call(&tell("lh-9", "hi")).unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "lead-h's broker refused tell: lh-9 is in herd g; lead-h reaches only herd h's workers"
        );
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn forged_and_malformed_requests_are_refused_and_the_broker_keeps_serving() {
        let world = World::new();
        world.add(member("lh-1", Some("h")));
        let requests = requests_dir(&world.paths, "lead-h");
        std::fs::create_dir_all(&requests).unwrap();
        let secret = world.dir.path().join("secret");
        std::fs::write(&secret, r#"{"op":{"tell":{"name":"lh-1","text":"hi"}}}"#).unwrap();
        std::os::unix::fs::symlink(&secret, requests.join("link.json")).unwrap();
        std::fs::hard_link(&secret, requests.join("hard.json")).unwrap();
        std::fs::write(requests.join("garbage.json"), "{ nope").unwrap();
        std::fs::write(
            requests.join("spawn.json"),
            r#"{"op":{"spawn":{"name":"x"}}}"#,
        )
        .unwrap();
        std::fs::write(
            requests.join("extra.json"),
            r#"{"op":{"tell":{"name":"lh-1","text":"hi"}},"lead":"lead-g"}"#,
        )
        .unwrap();
        std::fs::create_dir(requests.join("dir.json")).unwrap();
        std::fs::write(requests.join("bad name.json"), "{}").unwrap();
        std::fs::write(
            requests.join("huge.json"),
            vec![b' '; MAX_REQUEST as usize + 1],
        )
        .unwrap();
        let serving = world.serve(telling_herdr());
        // The client's id sorts first, so in a shared round its answer could beat these refusals.
        let given_up = Instant::now() + Duration::from_secs(5);
        while std::fs::read_dir(&requests).unwrap().count() > 0 {
            assert!(
                Instant::now() < given_up,
                "the forged requests were never answered"
            );
            std::thread::sleep(POLL);
        }

        let (out, _, _) = world.client().call(&tell("lh-1", "hi")).unwrap();

        assert_eq!(out, "told lh-1; it's working");
        let replies = replies_dir(&world.paths, "lead-h");
        let refused = |id: &str| -> String {
            let text = std::fs::read_to_string(replies.join(format!("{id}.json"))).unwrap();
            match serde_json::from_str(&text).unwrap() {
                Reply::Refused(why) => why,
                other => panic!("{id}: {other:?}"),
            }
        };
        assert_eq!(refused("link"), "not a request: not a plain file");
        assert_eq!(refused("hard"), "not a request: not a plain file");
        assert!(refused("garbage").starts_with("malformed request: "));
        assert!(refused("spawn").starts_with("malformed request: unknown variant `spawn`"));
        assert!(refused("extra").starts_with("malformed request: unknown field `lead`"));
        assert_eq!(refused("dir"), "not a request: not a plain file");
        assert_eq!(refused("huge"), "not a request: over 1048576 bytes");
        assert!(!replies.join("bad name.json").exists());
        assert_eq!(std::fs::read_dir(&requests).unwrap().count(), 0);
        world.retire("lead-h");
        let (_, herdr) = serving.join().unwrap();
        assert_eq!(herdr.prompts().len(), 1);
    }

    #[test]
    fn a_second_broker_for_the_same_lead_does_not_start() {
        let world = World::new();
        let serving = world.serve(FakeHerdr::new(&[]));

        let second = serve(
            &host(&FakeHerdr::new(&[])),
            &MemAuthority::new(world.ledger()),
            &world.paths,
            "lead-h",
            POLL,
            None,
        );

        assert_eq!(second.unwrap(), Served::AlreadyRunning);
        world.retire("lead-h");
        assert_eq!(serving.join().unwrap().0.unwrap(), Served::Retired);
    }

    #[test]
    fn a_serving_broker_records_its_git_timeout_for_its_leads_waits() {
        let world = World::new();
        let serving = world.serve(FakeHerdr::new(&[]));

        let lock = lock_file(&world.paths, "lead-h");
        // The broker records it just after taking the lock.
        let given_up = Instant::now() + Duration::from_secs(5);
        while std::fs::read_to_string(&lock).unwrap().is_empty() {
            assert!(
                Instant::now() < given_up,
                "the broker never recorded its timeout"
            );
            std::thread::sleep(POLL);
        }
        let recorded = broker_remote_timeout(&lock);

        let own = crate::worktree::remote_timeout().unwrap();
        assert!(
            std::fs::read_to_string(&lock)
                .unwrap()
                .starts_with(&format!("{}\nmarks\nwithdrawals\n", own.as_secs()))
        );
        assert_eq!(recorded, own);
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_serving_broker_records_the_binary_it_runs() {
        let world = World::new();
        let serving = world.serve(FakeHerdr::new(&[]));
        let given_up = Instant::now() + Duration::from_secs(5);
        while recorded_binary(&world.paths, "lead-h").is_none() {
            assert!(
                Instant::now() < given_up,
                "the broker never recorded its binary"
            );
            std::thread::sleep(POLL);
        }

        let recorded = recorded_binary(&world.paths, "lead-h").unwrap();

        let exe = std::env::current_exe().unwrap();
        assert_eq!(recorded.path, exe);
        assert_eq!(recorded.file, FileId::of(&exe).unwrap());
        assert_eq!(recorded.version, env!("LOOPHERD_VERSION"));
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_broker_that_records_no_binary_predates_recording_it() {
        let world = World::new();
        let _held = take_lock(&world.paths, "lead-h").unwrap().unwrap();
        std::fs::write(lock_file(&world.paths, "lead-h"), "300\nmarks\n").unwrap();

        assert_eq!(recorded_binary(&world.paths, "lead-h"), None);
    }

    #[test]
    fn a_lead_sizes_its_wait_by_the_brokers_git_timeout_else_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("lead-h.lock");
        let own = crate::worktree::remote_timeout().unwrap();

        std::fs::write(&lock, "7").unwrap();
        assert_eq!(broker_remote_timeout(&lock), Duration::from_secs(7));
        std::fs::write(&lock, "").unwrap();
        assert_eq!(broker_remote_timeout(&lock), own);
    }

    #[test]
    fn a_corrupt_record_still_tells_a_lead_its_brokers_timeout_and_marks() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("lead-h.lock");
        std::fs::write(&lock, b"7\nmarks\nbinary /zo\xff\xfe\n").unwrap();

        assert_eq!(broker_remote_timeout(&lock), Duration::from_secs(7));
        assert!(marks_starts(&lock));
    }

    #[test]
    fn a_corrupt_record_is_read_for_its_ascii_lines_without_a_wait() {
        let reads = std::cell::Cell::new(0);
        let read = || {
            reads.set(reads.get() + 1);
            Some(b"7\nmarks\nbinary /zo\xff\xfe\n".to_vec())
        };

        let text = read_ascii_lines(read).unwrap();

        assert!(text.starts_with("7\nmarks\n"), "{text:?}");
        assert_eq!(reads.get(), 2);
    }

    #[test]
    fn with_no_broker_running_a_lead_s_command_fails_at_once_naming_it_and_revive() {
        let world = World::new();
        let started = Instant::now();

        let err = world.client().call(&tell("lh-1", "hi")).unwrap_err();

        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(
            format!("{err:#}"),
            "no broker is running for lead-h, so it can't tell: \
             the shepherd's loopherd revive --name lead-h starts it"
        );
    }

    /// herdr → shell → claude → bash 40 → loopherd 50, where the Claude was started with `args`.
    fn procs(args: &[&str]) -> crate::process::FakeProcs {
        let mut procs = crate::process::FakeProcs::pane();
        procs.set_cmdline(30, args);
        procs.add(40, "/bin/bash", 30, 400);
        procs.add(50, "/usr/bin/loopherd", 40, 500);
        procs
    }

    #[test]
    fn in_a_sandboxed_lead_s_pane_tell_goes_through_its_broker_and_calls_no_herdr() {
        let world = World::new();
        world.add(member("lh-1", Some("h")));
        let serving = world.serve(telling_herdr());
        let own = FakeHerdr::new(&[]);

        let client = world.route_from("p-lead-h");
        assert!(client.is_some());
        let (_, kept) = run_here(&own, &world, client.as_ref(), &tell("lh-1", "hi")).unwrap();

        assert_eq!(kept.out, ["told lh-1; it's working"]);
        assert_eq!(own.calls(), 0);
        world.retire("lead-h");
        let (_, herdr) = serving.join().unwrap();
        assert_eq!(herdr.prompts().len(), 1);
    }

    #[test]
    fn a_sandboxed_lead_s_report_is_written_to_its_own_mailbox_by_its_broker() {
        let world = World::new();
        let serving = world.serve(FakeHerdr::new(&[]));
        let own = FakeHerdr::new(&[]);
        let client = world.route_from("p-lead-h");
        let report = Op::Report {
            kind: crate::report::Kind::Handoff,
            text: "at step 3".into(),
        };

        let (code, _) = run_here(&own, &world, client.as_ref(), &report).unwrap();

        assert_eq!(code, 0);
        let mailbox = world.paths.state_dir().join("reports/lead-h/mailbox.jsonl");
        let mailbox = std::fs::read_to_string(mailbox).unwrap();
        assert!(
            mailbox.contains(r#""kind":"handoff","text":"at step 3""#),
            "{mailbox}"
        );
        assert_eq!(own.calls(), 0);
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_lead_s_report_is_written_even_when_its_record_names_another_herdr() {
        let world = World::new();
        let client = world.route_from("p-lead-h");
        let serving = world.serve(FakeHerdr::new(&[]));
        world
            .ledger()
            .update("lead-h", &mut |r| {
                r.socket = Some("/elsewhere.sock".into());
                Ok(())
            })
            .unwrap();
        let report = Op::Report {
            kind: Kind::Handoff,
            text: "at step 3".into(),
        };

        let (_, _, code) = client.unwrap().call(&report).unwrap();

        assert_eq!(code, 0);
        let mailbox = world.paths.state_dir().join("reports/lead-h/mailbox.jsonl");
        let mailbox = std::fs::read_to_string(mailbox).unwrap();
        assert!(mailbox.contains("at step 3"), "{mailbox}");
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_lead_s_question_or_gate_request_marks_its_pane_awaiting_and_a_note_does_not() {
        let world = World::new();
        let client = world.route_from("p-lead-h").unwrap();
        let serving = world.serve(FakeHerdr::new(&[]));
        let reports = world.paths.state_dir().join("reports");
        let mark = reports.join(".awaiting-p-lead-h");
        let report = |kind, text: &str| Op::Report {
            kind,
            text: text.into(),
        };

        client.call(&report(Kind::Note, "starting")).unwrap();
        assert!(!mark.exists());
        client
            .call(&report(Kind::Gate, "Gate request: #9 at abc123"))
            .unwrap();
        assert_eq!(std::fs::read_to_string(&mark).unwrap(), "lead-h");
        std::fs::remove_file(&mark).unwrap();
        client.call(&report(Kind::Question, "which DB?")).unwrap();
        assert_eq!(std::fs::read_to_string(&mark).unwrap(), "lead-h");

        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_moved_lead_s_gate_request_marks_the_pane_id_its_own_process_carries() {
        let world = World::new();
        let client = world.route_from("p-lead-h").unwrap();
        let serving = world.serve(FakeHerdr::new(&[]));
        world
            .ledger()
            .update("lead-h", &mut |r| {
                r.env_pane_id = Some(r.pane_id.clone());
                r.pane_id = "w2:p1".into();
                Ok(())
            })
            .unwrap();
        let reports = world.paths.state_dir().join("reports");
        let gate = Op::Report {
            kind: Kind::Gate,
            text: "Gate request: #9 at abc123".into(),
        };

        client.call(&gate).unwrap();

        let mark = reports.join(".awaiting-p-lead-h");
        assert_eq!(std::fs::read_to_string(mark).unwrap(), "lead-h");
        assert!(!reports.join(".awaiting-w2%3Ap1").exists());
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_lead_s_question_whose_record_names_another_herdr_is_written_and_warns_of_no_label() {
        let world = World::new();
        std::fs::write(
            crate::herd::config_file(&world.paths),
            "[notify]\nenabled = true\nherdr = false\npane_label = true\n",
        )
        .unwrap();
        let client = world.route_from("p-lead-h");
        let serving = world.serve(FakeHerdr::new(&[]));
        world
            .ledger()
            .update("lead-h", &mut |r| {
                r.socket = Some("/elsewhere.sock".into());
                Ok(())
            })
            .unwrap();
        let report = Op::Report {
            kind: Kind::Question,
            text: "which DB?".into(),
        };

        let (_, err, code) = client.unwrap().call(&report).unwrap();

        assert_eq!(code, 0);
        assert_eq!(
            err,
            "loopherd report: warning: the report went out, but its pane gets no label: \
             lead-h runs in another herdr than its broker's"
        );
        let mailbox = world.paths.state_dir().join("reports/lead-h/mailbox.jsonl");
        let mailbox = std::fs::read_to_string(mailbox).unwrap();
        assert!(mailbox.contains("which DB?"), "{mailbox}");
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    fn status_op(all: bool, strays: bool) -> Op {
        Op::Status {
            all,
            strays,
            json: false,
            color: false,
        }
    }

    #[test]
    fn in_a_sandboxed_lead_s_pane_status_shows_its_herd_alone_through_its_broker() {
        let world = World::new();
        world.herd("g");
        world.add(member("lh-1", Some("h")));
        world.add(member("lh-9", Some("g")));
        world.add(member("lh-8", None));
        let mut retired = member("lh-7", Some("h"));
        retired.retired = true;
        world.add(retired);
        let serving = world.serve(telling_herdr());
        let own = FakeHerdr::new(&[]);
        let client = world.route_from("p-lead-h");

        let (code, status) =
            run_here(&own, &world, client.as_ref(), &status_op(true, false)).unwrap();

        let pauses = crate::pause::Pauses {
            store: &crate::pause::FilePaused::new(&world.paths.paused),
            herds: &*world.paths.definitions,
        };
        let direct = crate::status::herd_status(
            &telling_herdr(),
            &world.ledger(),
            &pauses,
            None,
            true,
            crate::status::Format::Text { color: false },
            "h",
            None,
            &crate::watch::WatchLocks::in_state(&world.paths.state),
            &crate::away::HerdsAway::default(),
            None,
        )
        .unwrap();
        assert_eq!((code, status.out.join("\n") + "\n"), (0, direct.stdout));
        let shown = status.out.join("\n");
        for hidden in ["lh-9", "lh-8", "stray"] {
            assert!(!shown.contains(hidden), "{shown}");
        }
        for seen in ["lh-1", "lh-7", "lead-h"] {
            assert!(shown.contains(seen), "{shown}");
        }
        assert_eq!(own.calls(), 0);
        world.retire("lead-h");
        let (_, herdr) = serving.join().unwrap();
        assert_eq!(herdr.mutations(), 0);
    }

    #[test]
    fn a_sandboxed_lead_s_status_reads_its_watch_lock_under_reports_through_its_broker() {
        let world = World::new();
        let stopped = SystemTime::now() - Duration::from_secs(40 * 60);
        let waiting_on_a_subagent = Body::Stop(crate::report::Stop {
            background: crate::report::Tally::Known(crate::report::Background {
                subagents: 1,
                ..Default::default()
            }),
            crons: crate::report::Tally::Known(0),
            error: None,
            session: None,
            context: None,
            limit: None,
            window: None,
        });
        let entry = crate::report::Entry::new(stopped, waiting_on_a_subagent);
        FileMailboxes::in_state(world.paths.state_dir())
            .append("lead-h", &entry)
            .unwrap();
        let serving = world
            .serve(FakeHerdr::new(&[]).with_agent_in("lead-h", crate::herdr::AgentStatus::Idle));
        let client = world.route_from("p-lead-h");
        let lead_row = || {
            let status = status_op(false, false);
            let ran = run_here(&FakeHerdr::new(&[]), &world, client.as_ref(), &status);
            let out = ran.unwrap().1.out.join("\n");
            let line = out.lines().find(|l| l.contains("lead-h (lead)"));
            line.unwrap_or_else(|| panic!("{out}")).to_string()
        };
        let reports = world.paths.state_dir().join("reports");
        let lock = std::fs::File::create(reports.join("watch-lead-h.lock")).unwrap();
        let watching = Lock::try_take(lock).unwrap().unwrap();

        let row = lead_row();
        assert!(!row.contains("stalled"), "{row}");
        drop(watching);
        let row = lead_row();
        assert!(row.contains("stalled 40m"), "{row}");
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn an_empty_screen_reads_as_nothing_through_the_broker_and_directly() {
        let world = World::new();
        world.add(member("lh-1", Some("h")));
        let blank = || FakeHerdr::new(&[]).with_agent("lh-1");
        let serving = world.serve(blank());
        let read = Op::Read {
            name: "lh-1".into(),
            lines: 40,
        };

        let (_, brokered) =
            run_here(&FakeHerdr::new(&[]), &world, Some(&world.client()), &read).unwrap();
        let (_, direct) = run_here(&blank(), &world, None, &read).unwrap();

        assert_eq!((brokered.out, brokered.err), (vec![], vec![]));
        assert_eq!((direct.out, direct.err), (vec![], vec![]));
        world.retire("lead-h");
        let (served, _) = serving.join().unwrap();
        assert_eq!(served.unwrap(), Served::Retired);
    }

    #[test]
    fn in_a_sandboxed_lead_s_pane_read_goes_through_its_broker_and_calls_no_herdr() {
        let world = World::new();
        world.add(member("lh-1", Some("h")));
        let herdr = telling_herdr();
        herdr.set_screen("w9:p9", "one\ntwo\nthree\n");
        let serving = world.serve(herdr);
        let own = FakeHerdr::new(&[]);
        let client = world.route_from("p-lead-h");
        let read = Op::Read {
            name: "lh-1".into(),
            lines: 2,
        };

        let (code, kept) = run_here(&own, &world, client.as_ref(), &read).unwrap();

        assert_eq!((code, kept.out), (0, vec!["two\nthree".to_string()]));
        assert_eq!(own.calls(), 0);
        world.retire("lead-h");
        let (_, herdr) = serving.join().unwrap();
        assert_eq!(herdr.mutations(), 0);
    }

    #[test]
    fn a_lead_s_status_strays_are_refused() {
        let world = World::new();
        let serving = world.serve(telling_herdr());

        let err = world.client().call(&status_op(false, true)).unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "lead-h's broker refused status: strays are herdr's agents outside every herd; \
             lead-h sees only herd h, so run loopherd status without --strays"
        );
        world.retire("lead-h");
        let (_, herdr) = serving.join().unwrap();
        assert_eq!(herdr.calls(), 0);
    }

    #[test]
    fn a_hook_only_lead_routes_by_its_pane_and_others_go_to_herdr_directly() {
        let world = World::new();
        let socket = Path::new("/run/h.sock");
        let on_socket = |mut record: AgentRecord| {
            record.socket = Some(socket.into());
            record
        };
        world
            .ledger()
            .update("lead-h", &mut |r| {
                r.socket = Some(socket.into());
                Ok(())
            })
            .unwrap();
        world.add(on_socket(member("lh-1", Some("h"))));
        let mut gone = on_socket(member("lead-g", Some("g")));
        gone.role = Some(Role::Lead);
        gone.retired = true;
        world.add(gone);
        let procs = procs(&["claude"]);
        let routed = |id: &str| {
            let pane = tool_hook::Pane {
                id,
                socket: Some(socket),
                lineage: &[],
            };
            route(
                &world.paths,
                &world.ledger(),
                &procs,
                50,
                Some(&pane),
                || false,
            )
            .map(|c| c.lead)
        };

        assert_eq!(routed("p-lead-h").as_deref(), Some("lead-h"));
        assert_eq!(routed("p-lh-1"), None);
        assert_eq!(routed("p-lead-g"), None);
        let herdr = telling_herdr();
        run_here(&herdr, &world, None, &tell("lh-1", "hi")).unwrap();
        assert_eq!(herdr.prompts().len(), 1);
    }

    #[test]
    fn a_hook_only_lead_s_release_goes_through_its_broker_by_its_pane() {
        let world = World::new();
        let socket = Path::new("/run/h.sock");
        world
            .ledger()
            .update("lead-h", &mut |r| {
                r.socket = Some(socket.into());
                Ok(())
            })
            .unwrap();
        let repo = world.repos.path().join("h");
        let mut done = member("lh-1", Some("h"));
        done.repo = repo;
        done.retired = true;
        world.add(done);
        let serving = world.serve(FakeHerdr::new(&[]));
        let pane = tool_hook::Pane {
            id: "p-lead-h",
            socket: Some(socket),
            lineage: &[],
        };
        let client = route(
            &world.paths,
            &world.ledger(),
            &procs(&["claude"]),
            50,
            Some(&pane),
            || false,
        );
        let own = FakeHerdr::new(&[]);

        let (code, kept) =
            run_here(&own, &world, client.as_ref(), &release_op("lh-1", false)).unwrap();

        assert_eq!(client.unwrap().lead, "lead-h");
        let released = "released lh-1: feed may spawn it again".to_string();
        assert_eq!((code, kept.out), (0, vec![released]));
        assert_eq!(own.calls(), 0);
        assert!(
            world.ledger().entries().unwrap()["lh-1"]
                .released_at
                .is_some()
        );
        world.retire("lead-h");
        let (_, herdr) = serving.join().unwrap();
        assert!(herdr.calls() > 0);
    }

    #[test]
    fn a_lead_ancestor_routes_to_its_broker_even_in_the_shepherd_s_pane() {
        let world = World::new();
        let socket = Path::new("/run/h.sock");
        world
            .ledger()
            .update("lead-h", &mut |r| {
                r.socket = Some(socket.into());
                Ok(())
            })
            .unwrap();
        let pane = tool_hook::Pane {
            id: "p-lead-h",
            socket: Some(socket),
            lineage: &[],
        };
        let settings = sandbox::settings_file(&world.paths, "lead-h");
        let lead_ancestor = procs(&["claude", "--settings", settings.to_str().unwrap()]);
        let routed = |procs: &crate::process::FakeProcs| {
            route(
                &world.paths,
                &world.ledger(),
                procs,
                50,
                Some(&pane),
                || true,
            )
            .map(|c| c.lead)
        };

        assert_eq!(routed(&lead_ancestor).as_deref(), Some("lead-h"));
        assert_eq!(routed(&procs(&["claude"])), None);
    }

    #[test]
    fn the_shepherd_s_release_runs_in_its_own_process_where_the_ledger_is_writable() {
        let world = World::new();
        let repo = world.repos.path().join("h");
        let mut done = member("lh-1", Some("h"));
        done.repo = repo;
        done.retired = true;
        world.add(done);
        let own = FakeHerdr::new(&[]);
        assert!(world.route_from("w1:p-shepherd").is_none());

        let (code, _) = run_here(&own, &world, None, &release_op("lh-1", false)).unwrap();

        assert_eq!(code, 0);
        assert!(own.calls() > 0);
        assert!(
            world.ledger().entries().unwrap()["lh-1"]
                .released_at
                .is_some()
        );
    }

    #[test]
    fn an_unreadable_ledger_routes_nowhere_rather_than_failing() {
        let world = World::new();
        std::fs::write(world.dir.path().join("ledger.json"), "{ nope").unwrap();
        let pane = tool_hook::Pane {
            id: "p-lead-h",
            socket: Some(Path::new("/run/h.sock")),
            lineage: &[],
        };

        let client = route(
            &world.paths,
            &world.ledger(),
            &procs(&["claude"]),
            50,
            Some(&pane),
            || false,
        );

        assert!(client.is_none());
    }

    fn swap_for_symlink(path: &Path, target: &Path) {
        // A serving broker recreates a missing folder each round, so move each one aside until the link lands.
        const ATTEMPTS: u32 = 100;
        for aside in 0..ATTEMPTS {
            std::fs::rename(path, path.with_extension(format!("aside-{aside}")))
                .unwrap_or_else(|e| panic!("move {} aside (attempt {aside}): {e}", path.display()));
            match std::os::unix::fs::symlink(target, path) {
                Ok(()) => return,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("symlink {}: {e}", path.display()),
            }
        }
        panic!(
            "symlink {}: the folder was recreated before each of {ATTEMPTS} attempts",
            path.display()
        );
    }

    #[test]
    fn a_requests_folder_swapped_for_a_symlink_is_never_followed() {
        let world = World::new();
        let victim = world.dir.path().join("victim");
        std::fs::create_dir_all(victim.join("projects")).unwrap();
        std::fs::write(victim.join("notes.json"), "{}").unwrap();
        let serving = world.serve(FakeHerdr::new(&[]));
        swap_for_symlink(&requests_dir(&world.paths, "lead-h"), &victim);
        std::thread::sleep(POLL * 10);
        swap_for_symlink(&world.dir.path().join("broker"), &victim);
        std::fs::create_dir_all(victim.join("lead-h/requests")).unwrap();
        std::fs::write(victim.join("lead-h/requests/kept.json"), "{}").unwrap();

        std::thread::sleep(POLL * 10);

        assert!(victim.join("projects").is_dir());
        assert!(victim.join("notes.json").is_file());
        assert!(victim.join("lead-h/requests/kept.json").is_file());
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_lead_name_that_is_not_a_member_name_gets_no_broker() {
        let world = World::new();
        for lead in ["../x", "/tmp/x", "Lead"] {
            let served = serve(
                &host(&FakeHerdr::new(&[])),
                &MemAuthority::new(world.ledger()),
                &world.paths,
                lead,
                POLL,
                None,
            );
            assert!(
                format!("{:#}", served.unwrap_err()).contains("must match"),
                "{lead}"
            );
            assert!(format!("{:#}", start(&world.paths, lead).unwrap_err()).contains("must match"));
        }
    }

    #[test]
    fn a_request_the_lead_gave_up_on_is_withdrawn() {
        let world = World::new();
        let _held = take_lock(&world.paths, "lead-h").unwrap().unwrap();
        std::fs::write(lock_file(&world.paths, "lead-h"), "300\nmarks\n").unwrap();
        let client = Client {
            answer_within: Some(Duration::from_millis(50)),
            ..world.client()
        };
        std::fs::create_dir_all(requests_dir(&world.paths, "lead-h")).unwrap();

        let err = client.call(&tell("lh-1", "hi")).unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "lead-h's broker didn't start tell within 50ms, so it was not started and is \
             withdrawn: the broker is busy with an earlier request; ask again later"
        );
        let left = std::fs::read_dir(requests_dir(&world.paths, "lead-h")).unwrap();
        assert_eq!(left.count(), 0);
    }

    /// The error of a tell that times out after 500ms on a request the client can't withdraw,
    /// under a lock recording `record`; `started` marks it started first. The world comes back
    /// with that request still in it and removable again. `None` as root.
    fn unwithdrawable_tell(record: &str, started: bool) -> Option<(World, String)> {
        use std::os::unix::fs::PermissionsExt;
        if is_root() {
            return None;
        }
        let world = World::new();
        let _held = take_lock(&world.paths, "lead-h").unwrap().unwrap();
        std::fs::write(lock_file(&world.paths, "lead-h"), record).unwrap();
        let client = Client {
            answer_within: Some(Duration::from_millis(500)),
            ..world.client()
        };
        let requests = requests_dir(&world.paths, "lead-h");
        let replies = replies_dir(&world.paths, "lead-h");
        std::fs::create_dir_all(&requests).unwrap();
        std::fs::create_dir_all(&replies).unwrap();
        let mode = |mode| {
            std::fs::set_permissions(&requests, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        let locking = std::thread::spawn({
            let requests = requests.clone();
            move || {
                // The rename, not the dotted temp file before it, so the chmod can't fail the write.
                let mut name = None;
                wait_for("the client never wrote its request", || {
                    name = std::fs::read_dir(&requests).unwrap().find_map(|entry| {
                        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
                        (name.ends_with(".json") && !name.starts_with('.')).then_some(name)
                    });
                    name.is_some()
                });
                std::fs::set_permissions(&requests, std::fs::Permissions::from_mode(0o555))
                    .unwrap();
                if started {
                    let id = name.unwrap().replace(".json", "");
                    std::fs::write(replies.join(format!("{id}.started")), "").unwrap();
                }
            }
        });

        let err = client.call(&tell("lh-1", "hi")).unwrap_err();

        locking.join().unwrap();
        let left = std::fs::read_dir(&requests).unwrap().count();
        mode(0o755);
        assert_eq!(left, 1);
        Some((world, format!("{err:#}")))
    }

    #[test]
    fn a_request_that_cant_be_withdrawn_is_said_to_maybe_still_run() {
        let Some((_, err)) = unwithdrawable_tell("300\nmarks\n", false) else {
            return;
        };

        assert!(
            err.starts_with(
                "lead-h's broker didn't start tell within 500ms, and it couldn't be withdrawn ("
            ),
            "{err}"
        );
        assert!(
            err.ends_with("so the broker may still run it; check before asking again"),
            "{err}"
        );
    }

    #[test]
    fn a_request_its_client_couldnt_withdraw_is_never_run_once_it_can_be_removed() {
        let Some((world, err)) = unwithdrawable_tell("300\nmarks\nwithdrawals\n", false) else {
            return;
        };
        let request = format!("{}.json", only_request(&world));
        world.add(member("lh-1", Some("h")));

        let serving = world.serve(telling_herdr());
        wait_for("the broker never removed the request", || {
            !requests_dir(&world.paths, "lead-h").join(&request).exists()
        });

        world.retire("lead-h");
        let (served, herdr) = serving.join().unwrap();
        assert_eq!(served.unwrap(), Served::Retired);
        assert!(herdr.prompts().is_empty(), "{:?}", herdr.prompts());
        assert_eq!(
            err,
            "lead-h's broker didn't start tell within 500ms, so it was not started and is \
             withdrawn: the broker is busy with an earlier request; ask again later"
        );
    }

    #[test]
    fn a_request_given_up_on_while_its_lane_was_busy_is_never_run() {
        let (world, herdr, entered, release) = slow_feed();
        let serving = world.serve(herdr);
        hand_over(&world, "0-001", &feed("h"));
        entered
            .recv_timeout(Duration::from_secs(10))
            .expect("the feed never reached start_claude");
        hand_over(&world, "0-002", &feed("h"));
        wait_until_queued(&world, "0-002");
        let replies = replies_dir(&world.paths, "lead-h");
        std::fs::write(replies.join("0-002.withdrawn"), "").unwrap();

        drop(release);
        let answer = answer_to(&world, "0-002");

        assert!(
            matches!(&answer, Reply::Busy(why) if why.contains("so it never ran")),
            "{answer:?}"
        );
        assert!(!replies.join("0-002.started").exists());
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_request_a_dead_broker_started_and_its_client_gave_up_on_is_not_said_to_have_never_run() {
        let world = World::new();
        world.add(member("lh-1", Some("h")));
        let replies = replies_dir(&world.paths, "lead-h");
        std::fs::create_dir_all(requests_dir(&world.paths, "lead-h")).unwrap();
        std::fs::create_dir_all(&replies).unwrap();
        hand_over(&world, "0-001", &tell("lh-1", "hi"));
        std::fs::write(replies.join("0-001.started"), "").unwrap();
        std::fs::write(replies.join("0-001.withdrawn"), "").unwrap();

        let serving = world.serve(telling_herdr());
        let answer = answer_to(&world, "0-001");

        assert!(
            matches!(&answer, Reply::Failed(why) if why.contains("may have partly run")),
            "{answer:?}"
        );
        world.retire("lead-h");
        let (served, herdr) = serving.join().unwrap();
        assert_eq!(served.unwrap(), Served::Retired);
        assert!(herdr.prompts().is_empty());
    }

    #[test]
    fn a_started_request_that_cant_be_withdrawn_may_still_be_running() {
        let Some((_, err)) = unwithdrawable_tell("300\nmarks\n", true) else {
            return;
        };

        assert_eq!(
            err,
            "lead-h's broker didn't answer tell within 500ms; it may still be carrying it out, \
             so check before asking again, and check the broker with loopherd doctor"
        );
    }

    #[test]
    fn a_request_that_cant_be_withdrawn_from_a_broker_that_writes_no_start_marks_may_still_be_running()
     {
        let Some((_, err)) = unwithdrawable_tell("300", false) else {
            return;
        };

        assert_eq!(
            err,
            "lead-h's broker didn't answer tell within 500ms; it may still be carrying it out, \
             so check before asking again, and check the broker with loopherd doctor"
        );
    }

    #[test]
    fn a_broker_that_writes_no_start_marks_may_still_be_running_what_timed_out() {
        let world = World::new();
        let _held = take_lock(&world.paths, "lead-h").unwrap().unwrap();
        std::fs::write(lock_file(&world.paths, "lead-h"), "300").unwrap();
        let client = Client {
            answer_within: Some(Duration::from_millis(50)),
            ..world.client()
        };
        std::fs::create_dir_all(requests_dir(&world.paths, "lead-h")).unwrap();

        let err = client.call(&tell("lh-1", "hi")).unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "lead-h's broker didn't answer tell within 50ms; it may still be carrying it out, \
             so check before asking again, and check the broker with loopherd doctor"
        );
        let lock = lock_file(&world.paths, "lead-h");
        assert_eq!(broker_remote_timeout(&lock), Duration::from_secs(300));
    }

    #[test]
    fn a_report_that_timed_out_says_to_check_the_reports_before_reporting_again() {
        let world = World::new();
        let _held = take_lock(&world.paths, "lead-h").unwrap().unwrap();
        let client = Client {
            answer_within: Some(Duration::from_millis(50)),
            ..world.client()
        };
        std::fs::create_dir_all(requests_dir(&world.paths, "lead-h")).unwrap();
        let report = Op::Report {
            kind: Kind::Note,
            text: "at step 3".into(),
        };

        let err = client.call(&report).unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "lead-h's broker didn't answer report within 50ms; it may still be carrying it out, \
             so check loopherd reports --all lead-h before reporting again, and check the broker \
             with loopherd doctor"
        );
    }

    #[test]
    fn a_feed_the_broker_started_but_did_not_finish_in_time_may_still_be_running() {
        let (world, herdr, entered, release) = slow_feed();
        let serving = world.serve(herdr);
        let client = Client {
            answer_within: Some(Duration::from_secs(2)),
            ..world.client()
        };

        let err = client.call(&feed("h")).unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "lead-h's broker didn't answer feed within 2s; it may still be carrying it out, \
             so check before asking again, and check the broker with loopherd doctor"
        );
        // Marked started, the feed still runs its queue source before start_claude.
        entered
            .recv_timeout(Duration::from_secs(10))
            .expect("the feed never reached start_claude");
        drop(release);
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    /// A world whose herd h's queue holds PR 7, and a herdr whose `start_claude`
    /// signals `entered`, then blocks until `release` sends or drops.
    fn slow_feed() -> (World, FakeHerdr, Receiver<()>, Sender<()>) {
        let world = World::new();
        let herd_file = world.paths.herds_dir().join("h.toml");
        let text = std::fs::read_to_string(&herd_file).unwrap();
        std::fs::write(
            &herd_file,
            text.replace("source = \"true\"", "source = \"echo 7\""),
        )
        .unwrap();
        world.add(member("lh-1", Some("h")));
        let (entered_tx, entered) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel::<()>();
        let (entered_tx, release_rx) = (Mutex::new(entered_tx), Mutex::new(release_rx));
        let mut herdr = telling_herdr();
        herdr.workspaces = FakeHerdr::new(&[("w1", "main")]).workspaces;
        herdr.on_start = Some(Box::new(move || {
            let _ = entered_tx.lock().unwrap().send(());
            let _ = release_rx.lock().unwrap().recv();
        }));
        (world, herdr, entered, release)
    }

    /// Sends a feed from its own thread and waits until it reaches `start_claude`.
    fn feeding(world: &World, entered: &Receiver<()>) -> JoinHandle<Result<(String, String, i32)>> {
        let client = world.client();
        let fed = std::thread::spawn(move || client.call(&feed("h")));
        entered
            .recv_timeout(Duration::from_secs(10))
            .expect("the feed never reached start_claude");
        fed
    }

    #[test]
    fn a_tell_is_answered_while_a_feed_runs() {
        let (world, herdr, entered, release) = slow_feed();
        let serving = world.serve(herdr);
        let fed = feeding(&world, &entered);
        let client = Client {
            answer_within: Some(Duration::from_secs(5)),
            ..world.client()
        };

        let told = client.call(&tell("lh-1", "hi"));

        drop(release);
        assert_eq!(told.unwrap().2, 0);
        assert_eq!(fed.join().unwrap().unwrap().2, 0);
        world.retire("lead-h");
        let (served, _) = serving.join().unwrap();
        assert_eq!(served.unwrap(), Served::Retired);
    }

    #[test]
    fn a_new_install_waits_for_the_feed_in_flight_and_a_tell_is_answered_meanwhile() {
        let (world, herdr, entered, release) = slow_feed();
        let installed = world.paths.state_dir().join("bin/loopherd");
        std::fs::create_dir_all(installed.parent().unwrap()).unwrap();
        std::fs::write(&installed, "").unwrap();
        let tried = Mutex::new(vec![]);
        let reinstalled = AtomicBool::new(false);
        let installed_now = || {
            reinstalled
                .load(Ordering::SeqCst)
                .then(|| installed.clone())
        };
        let reexec = |exe: &Path, _: &str, _: &Lock| {
            tried.lock().unwrap().push(exe.to_path_buf());
            anyhow!("refused in this test")
        };
        let mut host = host(&herdr);
        host.follow = Some(Follow {
            installed: &installed_now,
            reexec: &reexec,
            every: Duration::from_millis(20),
            moved_onto: None,
        });
        let ledger = world.ledger();
        let mailboxes = world.paths.state_dir().join("reports");
        std::thread::scope(|scope| {
            let serving = scope.spawn(|| {
                serve(
                    &host,
                    &MemAuthority::new(ledger.clone()).with_mailboxes(&mailboxes),
                    &world.paths,
                    "lead-h",
                    POLL,
                    None,
                )
            });
            let _retire = RetireOnDrop(&world);
            world.wait_until_running();
            let fed = feeding(&world, &entered);
            reinstalled.store(true, Ordering::SeqCst);
            let client = Client {
                answer_within: Some(Duration::from_secs(5)),
                ..world.client()
            };

            std::thread::sleep(Duration::from_millis(200));
            let told = client.call(&tell("lh-1", "hi"));

            assert_eq!(told.unwrap().2, 0);
            assert!(tried.lock().unwrap().is_empty());
            drop(release);
            assert_eq!(fed.join().unwrap().unwrap().2, 0);
            let given_up = Instant::now() + Duration::from_secs(5);
            while tried.lock().unwrap().is_empty() {
                assert!(
                    Instant::now() < given_up,
                    "the broker never tried the install"
                );
                std::thread::sleep(POLL);
            }
            world.retire("lead-h");
            assert_eq!(serving.join().unwrap().unwrap(), Served::Retired);
        });
        assert_eq!(*tried.lock().unwrap(), vec![installed]);
    }

    #[test]
    fn a_second_feed_waits_for_the_first_and_times_out_not_started() {
        let (world, herdr, entered, release) = slow_feed();
        let serving = world.serve(herdr);
        let fed = feeding(&world, &entered);
        let client = Client {
            answer_within: Some(Duration::from_millis(300)),
            ..world.client()
        };

        let second = client.call(&feed("h")).unwrap_err();
        let added = client.call(&add("h", "pr", &[])).unwrap_err();

        assert_eq!(
            format!("{second:#}"),
            "lead-h's broker didn't start feed within 300ms, so it was not started and is \
             withdrawn: the broker is busy with an earlier request; ask again later"
        );
        assert!(
            format!("{added:#}").contains("was not started"),
            "{added:#}"
        );
        drop(release);
        assert_eq!(fed.join().unwrap().unwrap().2, 0);
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
        // Only the first feed was marked started or answered: the withdrawn two never ran.
        let replies: Vec<_> = std::fs::read_dir(replies_dir(&world.paths, "lead-h"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(
            replies.iter().filter(|n| n.ends_with(".json")).count(),
            1,
            "{replies:?}"
        );
        assert_eq!(
            replies.iter().filter(|n| n.ends_with(".started")).count(),
            1,
            "{replies:?}"
        );
    }

    #[test]
    fn a_broker_whose_lead_retires_mid_feed_refuses_new_requests_then_stops() {
        let (world, herdr, entered, release) = slow_feed();
        let serving = world.serve(herdr);
        let fed = feeding(&world, &entered);

        world.retire("lead-h");
        let told = world.client().call(&tell("lh-1", "hi")).unwrap_err();

        assert_eq!(
            format!("{told:#}"),
            "lead-h's broker refused tell: lead-h is retired, so its broker takes no new requests"
        );
        assert!(!serving.is_finished());
        drop(release);
        assert_eq!(fed.join().unwrap().unwrap().2, 0);
        let (served, _) = serving.join().unwrap();
        assert_eq!(served.unwrap(), Served::Retired);
    }

    #[test]
    fn a_lead_relaunched_under_its_name_mid_feed_is_served_by_the_same_broker() {
        let (world, herdr, entered, release) = slow_feed();
        let serving = world.serve(herdr);
        let fed = feeding(&world, &entered);
        world.retire("lead-h");
        let refused = world.client().call(&tell("lh-1", "hi")).unwrap_err();
        assert!(format!("{refused:#}").contains("is retired"), "{refused:#}");

        world.launch("lead-h", "h");
        let told = world.client().call(&tell("lh-1", "hi"));
        drop(release);
        assert_eq!(fed.join().unwrap().unwrap().2, 0);
        let after_the_feed = world.client().call(&tell("lh-1", "again"));

        assert_eq!(told.unwrap().2, 0);
        assert_eq!(after_the_feed.unwrap().2, 0);
        assert!(!serving.is_finished());
        world.retire("lead-h");
        let (served, _) = serving.join().unwrap();
        assert_eq!(served.unwrap(), Served::Retired);
    }

    /// Hands the broker request `id` without waiting for its answer.
    fn hand_over(world: &World, id: &str, op: &Op) {
        let request = serde_json::to_vec(&Request { op: op.clone() }).unwrap();
        write_atomically(&requests_dir(&world.paths, "lead-h"), id, &request).unwrap();
    }

    fn reply_to(world: &World, id: &str) -> Option<Reply> {
        let text = std::fs::read(replies_dir(&world.paths, "lead-h").join(format!("{id}.json")));
        Some(serde_json::from_slice(&text.ok()?).unwrap())
    }

    #[test]
    fn a_reply_already_written_is_not_overwritten_by_a_refusal_once_its_lead_retires() {
        let world = World::new();
        world.add(member("lh-1", Some("h")));
        let replies = replies_dir(&world.paths, "lead-h");
        std::fs::create_dir_all(requests_dir(&world.paths, "lead-h")).unwrap();
        std::fs::create_dir_all(&replies).unwrap();
        let done = Reply::Done {
            out: "told lh-1".into(),
            err: String::new(),
            code: 0,
        };
        write_reply(&replies, "0-001", &done);
        hand_over(&world, "0-001", &tell("lh-1", "hi"));
        world.retire("lead-h");

        let (served, herdr) = world.serve(telling_herdr()).join().unwrap();

        assert_eq!(served.unwrap(), Served::Retired);
        let reply = reply_to(&world, "0-001");
        assert!(
            matches!(&reply, Some(Reply::Done { out, code: 0, .. }) if out == "told lh-1"),
            "{reply:?}"
        );
        assert!(
            !requests_dir(&world.paths, "lead-h")
                .join("0-001.json")
                .exists()
        );
        assert!(herdr.prompts().is_empty());
    }

    #[test]
    fn a_lane_full_of_waiting_requests_refuses_the_next_as_busy() {
        let (world, herdr, entered, release) = slow_feed();
        let serving = world.serve(herdr);
        let fed = feeding(&world, &entered);
        // Named to sort before any client's id, so they queue first.
        let waiting: Vec<String> = (0..LANE_WAITING).map(|n| format!("0-{n:03}")).collect();
        for id in &waiting {
            hand_over(&world, id, &release_op("lh-9", false));
        }
        let client = Client {
            answer_within: Some(Duration::from_secs(5)),
            ..world.client()
        };

        let refused = client.call(&release_op("lh-9", false)).unwrap_err();

        assert!(matches!(refused.downcast_ref(), Some(Declined::Busy(_))));
        assert_eq!(
            format!("{refused:#}"),
            format!(
                "lead-h's broker refused release: its queue for herd changes already holds \
                 {LANE_WAITING} waiting requests; ask again later"
            )
        );
        assert!(waiting.iter().all(|id| reply_to(&world, id).is_none()));
        drop(release);
        assert_eq!(fed.join().unwrap().unwrap().2, 0);
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
        assert!(waiting.iter().all(|id| reply_to(&world, id).is_some()));
    }

    #[test]
    fn a_broker_that_stopped_leaves_no_start_marks_for_an_older_broker_after_it() {
        let world = World::new();
        let serving = world.serve(FakeHerdr::new(&[]));
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
        // An older broker, which writes nothing to its lock.
        let _held = take_lock(&world.paths, "lead-h").unwrap().unwrap();
        let client = Client {
            answer_within: Some(Duration::from_millis(50)),
            ..world.client()
        };

        let err = client.call(&tell("lh-1", "hi")).unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "lead-h's broker didn't answer tell within 50ms; it may still be carrying it out, \
             so check before asking again, and check the broker with loopherd doctor"
        );
    }

    #[test]
    fn a_broker_retiring_idle_answers_the_requests_still_waiting_as_retired() {
        let world = World::new();
        world.add(member("lh-1", Some("h")));
        let ledger = Scripted::new(&world, vec![]);
        let serving = world.serve_on(telling_herdr(), Duration::from_secs(1), ledger.clone());
        let client = Client {
            answer_within: Some(Duration::from_secs(5)),
            ..world.client()
        };
        // Answered in a round, so the broker now sleeps out its poll.
        assert_eq!(client.call(&tell("lh-1", "hi")).unwrap().2, 0);

        // Paused, so no round that wakes early decides the request before the retirement lands.
        let paused = ledger.paused.lock().unwrap();
        hand_over(&world, "0-001", &tell("lh-1", "late"));
        world.retire("lead-h");
        drop(paused);

        assert_eq!(serving.join().unwrap().0.unwrap(), Served::Retired);
        assert!(
            matches!(reply_to(&world, "0-001"), Some(Reply::Refused(why)) if why.contains("is retired"))
        );
    }

    type Entries = std::collections::BTreeMap<String, AgentRecord>;
    type NextRead = Box<dyn FnOnce(&FileLedger) -> Result<Entries> + Send>;

    /// The world's ledger, whose reads take the next of `reads` while any are
    /// left, and wait while a test holds `paused`.
    #[derive(Clone)]
    struct Scripted {
        file: FileLedger,
        reads: Arc<Mutex<std::collections::VecDeque<NextRead>>>,
        paused: Arc<Mutex<()>>,
    }

    impl Scripted {
        fn new(world: &World, reads: Vec<NextRead>) -> Scripted {
            Scripted {
                file: world.ledger(),
                reads: Arc::new(Mutex::new(reads.into())),
                paused: Arc::default(),
            }
        }

        fn then(&self, reads: Vec<NextRead>) {
            self.reads.lock().unwrap().extend(reads);
        }
    }

    impl Ledger for Scripted {
        fn entries(&self) -> Result<Entries> {
            drop(self.paused.lock().unwrap());
            let next = self.reads.lock().unwrap().pop_front();
            next.map_or_else(|| self.file.entries(), |read| read(&self.file))
        }
        fn record(&mut self, record: AgentRecord) -> Result<()> {
            self.file.record(record)
        }
        fn update(
            &mut self,
            name: &str,
            change: &mut dyn FnMut(&mut AgentRecord) -> Result<()>,
        ) -> Result<AgentRecord> {
            self.file.update(name, change)
        }
        fn remove_herd(
            &mut self,
            herd: &str,
            before: &mut dyn FnMut(&[String]) -> Result<()>,
        ) -> Result<crate::ledger::RemovedHerd> {
            self.file.remove_herd(herd, before)
        }
        fn started(
            &mut self,
            mailboxes: &dyn crate::report::Mailboxes,
            name: &str,
            at: SystemTime,
            resumed: bool,
        ) -> Result<Option<String>> {
            self.file.started(mailboxes, name, at, resumed)
        }
    }

    fn lead_retired(file: &FileLedger) -> Result<Entries> {
        let mut entries = file.entries()?;
        entries.get_mut("lead-h").unwrap().retired = true;
        Ok(entries)
    }

    fn answer_to(world: &World, id: &str) -> Reply {
        let given_up = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(reply) = reply_to(world, id) {
                return reply;
            }
            assert!(Instant::now() < given_up, "{id} was never answered");
            std::thread::sleep(POLL);
        }
    }

    #[test]
    fn a_retire_landing_between_the_round_s_read_and_its_listing_refuses_the_request() {
        let world = World::new();
        world.add(member("lh-1", Some("h")));
        std::fs::create_dir_all(requests_dir(&world.paths, "lead-h")).unwrap();
        hand_over(&world, "0-001", &tell("lh-1", "hi"));
        let readers = Arc::new(Mutex::new(vec![]));
        let (round, listing) = (readers.clone(), readers.clone());
        let ledger = Scripted::new(
            &world,
            vec![
                Box::new(move |file| {
                    round.lock().unwrap().push(std::thread::current().id());
                    file.entries()
                }),
                Box::new(move |file| {
                    listing.lock().unwrap().push(std::thread::current().id());
                    lead_retired(file)
                }),
            ],
        );

        let serving = world.serve_on(telling_herdr(), POLL, ledger);

        let answer = answer_to(&world, "0-001");
        assert!(
            matches!(&answer, Reply::Refused(why) if why == "lead-h is retired, so its broker takes no new requests"),
            "{answer:?}"
        );
        let readers = readers.lock().unwrap().clone();
        assert_eq!(
            readers[0], readers[1],
            "the retirement was read by a lane, not the listing"
        );
        world.retire("lead-h");
        let (served, herdr) = serving.join().unwrap();
        assert_eq!(served.unwrap(), Served::Retired);
        assert!(herdr.prompts().is_empty());
    }

    #[test]
    fn a_relaunch_landing_during_the_final_scan_leaves_its_request_for_the_next_broker() {
        let world = World::new();
        world.add(member("lh-1", Some("h")));
        std::fs::create_dir_all(requests_dir(&world.paths, "lead-h")).unwrap();
        hand_over(&world, "0-001", &tell("lh-1", "hi"));
        // The round reads retired, and so does the reread after clearing; the relaunch lands next.
        let ledger = Scripted::new(&world, vec![Box::new(lead_retired), Box::new(lead_retired)]);

        let (served, herdr) = world
            .serve_on(telling_herdr(), POLL, ledger)
            .join()
            .unwrap();

        assert_eq!(served.unwrap(), Served::Retired);
        assert!(reply_to(&world, "0-001").is_none());
        assert!(
            requests_dir(&world.paths, "lead-h")
                .join("0-001.json")
                .exists()
        );
        assert!(herdr.prompts().is_empty());
    }

    #[test]
    fn a_reread_that_fails_keeps_the_round_s_read_that_the_lead_is_retired() {
        let (world, herdr, entered, release) = slow_feed();
        let ledger = Scripted::new(&world, vec![]);
        let serving = world.serve_on(herdr, POLL, ledger.clone());
        let fed = feeding(&world, &entered);
        let requests = requests_dir(&world.paths, "lead-h");
        let request = serde_json::to_vec(&Request {
            op: tell("lh-1", "hi"),
        })
        .unwrap();
        // The read writes the request, so no reread can take it: only a round's start read can.
        ledger.then(vec![
            Box::new(move |file| {
                write_atomically(&requests, "0-001", &request).unwrap();
                lead_retired(file)
            }),
            Box::new(|_| Err(anyhow!("ledger unreadable"))),
        ]);

        let answer = answer_to(&world, "0-001");
        assert!(
            matches!(&answer, Reply::Refused(why) if why == "lead-h is retired, so its broker takes no new requests"),
            "{answer:?}"
        );
        drop(release);
        assert_eq!(fed.join().unwrap().unwrap().2, 0);
        world.retire("lead-h");
        assert_eq!(serving.join().unwrap().0.unwrap(), Served::Retired);
    }

    #[test]
    fn a_retire_whose_rereads_both_fail_still_keeps_the_request_from_running() {
        let world = World::new();
        world.add(member("lh-1", Some("h")));
        std::fs::create_dir_all(requests_dir(&world.paths, "lead-h")).unwrap();
        hand_over(&world, "0-001", &tell("lh-1", "hi"));
        let ledger = Scripted::new(
            &world,
            vec![
                Box::new(|file| file.entries()),
                Box::new(|file| {
                    file.clone()
                        .update("lead-h", &mut |r| {
                            r.retired = true;
                            Ok(())
                        })
                        .unwrap();
                    Err(anyhow!("ledger unreadable"))
                }),
                Box::new(|_| Err(anyhow!("ledger unreadable"))),
            ],
        );

        let (served, herdr) = world
            .serve_on(telling_herdr(), POLL, ledger)
            .join()
            .unwrap();

        assert_eq!(served.unwrap(), Served::Retired);
        let answer = answer_to(&world, "0-001");
        assert!(
            matches!(&answer, Reply::Refused(why) if why == "lead-h is retired, so its broker takes no new requests"),
            "{answer:?}"
        );
        assert!(herdr.prompts().is_empty());
    }

    #[test]
    fn a_good_round_clears_only_held_notes_written_before_its_read() {
        let dir = tempfile::tempdir().unwrap();
        let notes = HeldNotes::new(dir.path().into());
        let in_flight: HashMap<String, Lane> = ["stale.json", "fresh.json", "unrecorded.json"]
            .map(|name| (name.to_string(), Lane::Herd))
            .into();
        notes.hold("stale", "ledger unreadable");
        std::fs::write(
            held_note(dir.path(), "unrecorded"),
            "from an earlier broker",
        )
        .unwrap();

        let round = notes.start_round();
        notes.hold("fresh", "ledger unreadable");
        notes.sweep(round, &in_flight);

        assert!(!held_note(dir.path(), "stale").exists());
        assert!(!held_note(dir.path(), "unrecorded").exists());
        assert_eq!(
            std::fs::read_to_string(held_note(dir.path(), "fresh")).unwrap(),
            "ledger unreadable"
        );
    }

    #[test]
    fn clearing_a_held_note_drops_its_record() {
        let dir = tempfile::tempdir().unwrap();
        let notes = HeldNotes::new(dir.path().into());
        notes.hold("a", "ledger unreadable");

        notes.clear("a");

        assert!(!held_note(dir.path(), "a").exists());
        assert!(!notes.written_in.lock().unwrap().contains_key("a"));
    }

    #[test]
    fn a_held_note_is_written_under_the_lock_the_sweep_takes() {
        let dir = tempfile::tempdir().unwrap();
        let notes = HeldNotes::new(dir.path().into());
        let mut locked_while_written = None;

        notes.hold_with("a", "ledger unreadable", |path, why| {
            locked_while_written = Some(matches!(
                notes.written_in.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            ));
            write_replacing(path, why)
        });

        assert_eq!(locked_while_written, Some(true));
        assert!(held_note(dir.path(), "a").exists());
    }

    #[test]
    fn requests_this_process_hands_over_at_once_get_their_own_ids() {
        let ids: Vec<String> = (0..4)
            .map(|_| std::thread::spawn(|| (0..2000).map(|_| new_id()).collect::<Vec<_>>()))
            .collect::<Vec<_>>()
            .into_iter()
            .flat_map(|t| t.join().unwrap())
            .collect();

        let unique: std::collections::HashSet<_> = ids.iter().collect();
        assert_eq!(unique.len(), ids.len());
        assert!(ids.iter().all(|id| is_id(id)));
    }

    /// Leaves the world's ledger unparseable until the returned guard drops.
    fn corrupt_ledger(world: &World) -> impl Drop + use<> {
        struct Restored(PathBuf, Vec<u8>);
        impl Drop for Restored {
            fn drop(&mut self) {
                // Atomic, so no lane reads the ledger half restored.
                let partial = self.0.with_extension("part");
                std::fs::write(&partial, &self.1).unwrap();
                std::fs::rename(&partial, &self.0).unwrap();
            }
        }
        let path = world.dir.path().join("ledger.json");
        let good = std::fs::read(&path).unwrap();
        std::fs::write(&path, "{not json").unwrap();
        Restored(path, good)
    }

    #[test]
    fn a_request_held_by_an_unreadable_ledger_runs_once_the_ledger_reads_unretired() {
        let world = World::new();
        world.add(member("lh-1", Some("h")));
        std::fs::create_dir_all(requests_dir(&world.paths, "lead-h")).unwrap();
        hand_over(&world, "0-001", &tell("lh-1", "hi"));
        let corrupt = corrupt_ledger(&world);
        let serving = world.serve_on(telling_herdr(), POLL, world.ledger());
        let held = replies_dir(&world.paths, "lead-h").join("0-001.held");
        let given_up = Instant::now() + Duration::from_secs(5);
        while !held.exists() {
            assert!(Instant::now() < given_up, "no lane ever held the request");
            std::thread::sleep(POLL);
        }
        assert!(reply_to(&world, "0-001").is_none());

        drop(corrupt);
        let answer = answer_to(&world, "0-001");

        assert!(matches!(&answer, Reply::Done { code: 0, .. }), "{answer:?}");
        world.retire("lead-h");
        let (served, herdr) = serving.join().unwrap();
        assert_eq!(served.unwrap(), Served::Retired);
        assert_eq!(herdr.prompts().len(), 1);
    }

    #[test]
    fn a_request_answered_but_not_removed_is_not_run_again_and_is_removed_later() {
        use std::os::unix::fs::PermissionsExt;
        if is_root() {
            return;
        }
        let world = World::new();
        world.add(member("lh-1", Some("h")));
        let requests = requests_dir(&world.paths, "lead-h");
        std::fs::create_dir_all(&requests).unwrap();
        hand_over(&world, "0-001", &tell("lh-1", "hi"));
        let mode = |mode| {
            std::fs::set_permissions(&requests, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        mode(0o555);
        let serving = world.serve_on(telling_herdr(), POLL, world.ledger());

        let answer = answer_to(&world, "0-001");
        std::thread::sleep(POLL * 20);
        mode(0o755);
        wait_for("the broker never removed the request", || {
            !requests.join("0-001.json").exists()
        });

        assert!(matches!(&answer, Reply::Done { code: 0, .. }), "{answer:?}");
        world.retire("lead-h");
        let (served, herdr) = serving.join().unwrap();
        assert_eq!(served.unwrap(), Served::Retired);
        assert_eq!(herdr.prompts().len(), 1);
    }

    #[test]
    fn a_request_whose_removal_stays_pending_through_a_retire_and_a_restart_runs_once() {
        use std::os::unix::fs::PermissionsExt;
        if is_root() {
            return;
        }
        let world = World::new();
        world.add(member("lh-1", Some("h")));
        let (requests, replies) = (
            requests_dir(&world.paths, "lead-h"),
            replies_dir(&world.paths, "lead-h"),
        );
        std::fs::create_dir_all(&requests).unwrap();
        hand_over(&world, "0-001", &tell("lh-1", "hi"));
        let mode = |mode| {
            std::fs::set_permissions(&requests, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        mode(0o555);
        let first = world.serve(telling_herdr());
        let answer = answer_to(&world, "0-001");
        world.retire("lead-h");
        let (served, ran_first) = first.join().unwrap();
        assert_eq!(served.unwrap(), Served::Retired);
        assert!(requests.join("0-001.json").exists());
        let reply = std::fs::File::options()
            .write(true)
            .open(replies.join("0-001.json"))
            .unwrap();
        reply
            .set_modified(SystemTime::now() - REPLY_KEPT * 2)
            .unwrap();
        world
            .ledger()
            .update("lead-h", &mut |r| {
                r.retired = false;
                Ok(())
            })
            .unwrap();

        let second = world.serve(telling_herdr());
        std::thread::sleep(POLL * 20);
        let kept = reply_to(&world, "0-001");
        mode(0o755);
        wait_for("the broker never removed the request", || {
            !requests.join("0-001.json").exists()
        });

        assert!(matches!(&answer, Reply::Done { code: 0, .. }), "{answer:?}");
        assert_eq!(kept, Some(answer));
        world.retire("lead-h");
        let (served, ran_second) = second.join().unwrap();
        assert_eq!(served.unwrap(), Served::Retired);
        assert_eq!(ran_first.prompts().len() + ran_second.prompts().len(), 1);
    }

    #[test]
    fn a_round_that_cant_list_requests_keeps_the_old_reply_of_one_still_waiting() {
        use std::os::unix::fs::PermissionsExt;
        if is_root() {
            return;
        }
        let world = World::new();
        world.add(member("lh-1", Some("h")));
        let (requests, replies) = (
            requests_dir(&world.paths, "lead-h"),
            replies_dir(&world.paths, "lead-h"),
        );
        std::fs::create_dir_all(&requests).unwrap();
        hand_over(&world, "0-001", &tell("lh-1", "hi"));
        std::fs::create_dir_all(&replies).unwrap();
        let answered = Reply::Done {
            out: "told\n".into(),
            err: String::new(),
            code: 0,
        };
        write_reply(&replies, "0-001", &answered);
        let reply = std::fs::File::options()
            .write(true)
            .open(replies.join("0-001.json"))
            .unwrap();
        reply
            .set_modified(SystemTime::now() - REPLY_KEPT * 2)
            .unwrap();
        // By mode, as restoring it is one step: were the folder swapped out and back, a round
        // between could list a new empty one, and rightly prune the reply.
        let mode = |mode| {
            std::fs::set_permissions(&requests, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        mode(0o300);
        let serving = world.serve(telling_herdr());

        std::thread::sleep(POLL * 20);
        let kept = reply_to(&world, "0-001");
        mode(0o755);
        wait_for("the broker never removed the request", || {
            !requests.join("0-001.json").exists()
        });

        assert_eq!(kept, Some(answered));
        world.retire("lead-h");
        let (served, herdr) = serving.join().unwrap();
        assert_eq!(served.unwrap(), Served::Retired);
        assert!(herdr.prompts().is_empty());
    }

    /// Linux only: its `/proc` has a folder that opens and then fails to list on demand.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_readdir_that_fails_is_an_error_not_an_empty_folder() {
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        // Lists a process's network files, and fails with EINVAL once that process is gone.
        let net = std::fs::File::open(format!("/proc/{}/net", child.id())).unwrap();
        let folder = Dir(net.into());

        let while_alive = folder.names();
        child.kill().unwrap();
        child.wait().unwrap();
        let once_gone = folder.names();

        assert!(while_alive.is_ok_and(|names| !names.is_empty()));
        assert_eq!(
            once_gone.map_err(|e| e.raw_os_error()),
            Err(Some(libc::EINVAL))
        );
    }

    #[test]
    fn a_request_a_dead_broker_marked_started_is_answered_failed_and_not_run_again() {
        let world = World::new();
        world.add(member("lh-1", Some("h")));
        let (requests, replies) = (
            requests_dir(&world.paths, "lead-h"),
            replies_dir(&world.paths, "lead-h"),
        );
        std::fs::create_dir_all(&requests).unwrap();
        std::fs::create_dir_all(&replies).unwrap();
        let op = tell("lh-1", "hi");
        hand_over(&world, "0-001", &op);
        std::fs::write(replies.join("0-001.started"), start_mark(&op)).unwrap();
        let serving = world.serve(telling_herdr());

        let answer = answer_to(&world, "0-001");
        wait_for("the broker never removed the request", || {
            !requests.join("0-001.json").exists()
        });

        assert!(
            matches!(&answer, Reply::Failed(why) if why.contains("broker that stopped")),
            "{answer:?}"
        );
        world.retire("lead-h");
        let (served, herdr) = serving.join().unwrap();
        assert_eq!(served.unwrap(), Served::Retired);
        assert!(herdr.prompts().is_empty());
    }

    #[test]
    fn an_old_start_mark_is_kept_while_its_request_is_still_listed() {
        let replies = tempfile::tempdir().unwrap();
        let long_ago = SystemTime::now() - REPLY_KEPT * 2;
        for name in ["0-001.started", "0-002.started"] {
            let mark = std::fs::File::create(replies.path().join(name)).unwrap();
            mark.set_modified(long_ago).unwrap();
        }

        prune(replies.path(), &HashMap::new(), &["0-001.json".into()]);

        assert!(replies.path().join("0-001.started").exists());
        assert!(!replies.path().join("0-002.started").exists());
    }

    #[test]
    fn an_old_withdrawal_is_kept_while_its_request_is_still_listed() {
        let replies = tempfile::tempdir().unwrap();
        let long_ago = SystemTime::now() - REPLY_KEPT * 2;
        for name in ["0-001.withdrawn", "0-002.withdrawn"] {
            let mark = std::fs::File::create(replies.path().join(name)).unwrap();
            mark.set_modified(long_ago).unwrap();
        }

        prune(replies.path(), &HashMap::new(), &["0-001.json".into()]);

        assert!(replies.path().join("0-001.withdrawn").exists());
        assert!(!replies.path().join("0-002.withdrawn").exists());
    }

    #[test]
    fn an_old_reply_is_kept_while_its_request_is_still_listed() {
        let replies = tempfile::tempdir().unwrap();
        let long_ago = SystemTime::now() - REPLY_KEPT * 2;
        for name in ["0-001.json", "0-002.json"] {
            let reply = std::fs::File::create(replies.path().join(name)).unwrap();
            reply.set_modified(long_ago).unwrap();
        }

        prune(replies.path(), &HashMap::new(), &["0-001.json".into()]);

        assert!(replies.path().join("0-001.json").exists());
        assert!(!replies.path().join("0-002.json").exists());
    }

    /// Polls until `done` holds, failing with `what` after a bound generous for a loaded host.
    fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        let given_up = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < given_up, "{what}");
            std::thread::sleep(POLL);
        }
    }

    /// Plants an unrecorded note for request `id` and waits for a round's sweep
    /// to clear it, which it does only once `id` is in flight and the ledger reads.
    fn wait_until_queued(world: &World, id: &str) {
        let note = held_note(&replies_dir(&world.paths, "lead-h"), id);
        std::fs::write(&note, "planted").unwrap();
        wait_for(&format!("no round queued {id}"), || !note.exists());
    }

    #[test]
    fn a_held_note_never_reads_empty_while_the_lane_rewrites_it() {
        let world = World::new();
        world.add(member("lh-1", Some("h")));
        std::fs::create_dir_all(requests_dir(&world.paths, "lead-h")).unwrap();
        hand_over(&world, "0-001", &tell("lh-1", "hi"));
        let corrupt = corrupt_ledger(&world);
        let serving = world.serve_on(telling_herdr(), POLL, world.ledger());
        let held = replies_dir(&world.paths, "lead-h").join("0-001.held");
        let given_up = Instant::now() + Duration::from_secs(10);
        let mut writes = std::collections::HashSet::new();

        // Read without pausing, to land inside a rewrite.
        while writes.len() < 20 {
            assert!(
                Instant::now() < given_up,
                "the lane wrote the note only {} times",
                writes.len()
            );
            let Ok(mut file) = std::fs::File::open(&held) else {
                continue;
            };
            let meta = file.metadata().unwrap();
            let mut note = String::new();
            file.read_to_string(&mut note).unwrap();
            assert!(!note.is_empty(), "read an empty note");
            writes.insert((meta.ino(), meta.mtime_nsec()));
        }

        drop(corrupt);
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_request_withdrawn_while_queued_leaves_no_held_note() {
        let (world, herdr, entered, release) = slow_feed();
        let serving = world.serve(herdr);
        let fed = feeding(&world, &entered);
        hand_over(&world, "0-001", &feed("h"));
        wait_until_queued(&world, "0-001");
        hand_over(&world, "0-002", &feed("h"));
        wait_until_queued(&world, "0-002");
        let corrupt = corrupt_ledger(&world);
        std::fs::remove_file(requests_dir(&world.paths, "lead-h").join("0-001.json")).unwrap();

        drop(release);
        let _ = fed.join().unwrap();
        // The lane takes up its queue in order, so 0-002's note means it has decided 0-001.
        let replies = replies_dir(&world.paths, "lead-h");
        wait_for("the lane never held 0-002", || {
            held_note(&replies, "0-002").exists()
        });

        assert!(!held_note(&replies, "0-001").exists());
        drop(corrupt);
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_request_withdrawn_while_queued_is_not_answered_once_its_lead_retires() {
        let (world, herdr, entered, release) = slow_feed();
        let serving = world.serve(herdr);
        let fed = feeding(&world, &entered);
        for id in ["0-001", "0-002"] {
            hand_over(&world, id, &feed("h"));
            wait_until_queued(&world, id);
        }
        std::fs::remove_file(requests_dir(&world.paths, "lead-h").join("0-001.json")).unwrap();

        world.retire("lead-h");
        drop(release);

        assert_eq!(fed.join().unwrap().unwrap().2, 0);
        assert_eq!(serving.join().unwrap().0.unwrap(), Served::Retired);
        let withdrawn = reply_to(&world, "0-001");
        assert!(withdrawn.is_none(), "{withdrawn:?}");
        let waiting = reply_to(&world, "0-002");
        assert!(
            matches!(&waiting, Some(Reply::Refused(why)) if why.contains("is retired")),
            "{waiting:?}"
        );
    }

    #[test]
    fn a_request_withdrawn_while_the_ledger_stays_unreadable_names_the_read_error() {
        let world = World::new();
        world.add(member("lh-1", Some("h")));
        let serving = world.serve_on(telling_herdr(), POLL, world.ledger());
        let corrupt = corrupt_ledger(&world);
        // A slow broker start would otherwise outlast the client's wait and read as busy.
        std::fs::create_dir_all(requests_dir(&world.paths, "lead-h")).unwrap();
        hand_over(&world, "0-001", &tell("lh-1", "warm-up"));
        let held = replies_dir(&world.paths, "lead-h").join("0-001.held");
        let given_up = Instant::now() + Duration::from_secs(5);
        while !held.exists() {
            assert!(Instant::now() < given_up, "no lane ever held the warm-up");
            std::thread::sleep(POLL);
        }
        std::fs::remove_file(requests_dir(&world.paths, "lead-h").join("0-001.json")).unwrap();
        let client = Client {
            answer_within: Some(Duration::from_secs(1)),
            ..world.client()
        };

        let err = format!("{:#}", client.call(&tell("lh-1", "hi")).unwrap_err());

        assert!(
            err.starts_with(
                "lead-h's broker didn't start tell within 1s, so it was not started and is \
                 withdrawn: it couldn't read the ledger: "
            ),
            "{err}"
        );
        assert!(err.contains("ledger.json"), "{err}");
        assert!(!err.contains("busy"), "{err}");
        drop(corrupt);
        world.retire("lead-h");
        let (served, herdr) = serving.join().unwrap();
        assert_eq!(served.unwrap(), Served::Retired);
        assert!(herdr.prompts().is_empty());
    }

    #[test]
    fn a_request_held_through_an_outage_then_kept_waiting_by_a_busy_lane_says_busy() {
        let (world, herdr, entered, release) = slow_feed();
        let serving = world.serve(herdr);
        let corrupt = corrupt_ledger(&world);
        let replies = replies_dir(&world.paths, "lead-h");
        let notes = || {
            std::fs::read_dir(&replies)
                .unwrap()
                .filter(|e| e.as_ref().unwrap().path().extension() == Some("held".as_ref()))
                .count()
        };
        // Generous, as the outage and the restore must both fit inside the clients' wait;
        // the test's own waits end at the same instant, and say why when they fail.
        let patience = Duration::from_secs(15);
        let given_up = Instant::now() + patience;
        // Two feeds, as a held request may requeue behind the other: either can run first.
        let feeding = || {
            let client = Client {
                answer_within: Some(patience),
                ..world.client()
            };
            std::thread::spawn(move || format!("{:#}", client.call(&feed("h")).unwrap_err()))
        };
        let waiting = [feeding(), feeding()];
        while notes() < 2 {
            assert!(Instant::now() < given_up, "the lanes never held both feeds");
            std::thread::sleep(POLL);
        }

        drop(corrupt);
        entered
            .recv_timeout(given_up.saturating_duration_since(Instant::now()))
            .expect("neither feed reached start_claude");
        let started: Vec<_> = std::fs::read_dir(&replies)
            .unwrap()
            .filter_map(|e| {
                e.unwrap()
                    .file_name()
                    .to_str()?
                    .strip_suffix(".started")
                    .map(String::from)
            })
            .collect();
        let errs = waiting.map(|w| w.join().unwrap());

        let busy = "the broker is busy with an earlier request; ask again later";
        let running = "didn't answer feed within 15s; it may still be carrying it out";
        assert!(
            errs.iter().any(|e| e.ends_with(busy)) && errs.iter().any(|e| e.contains(running)),
            "{errs:#?}"
        );
        drop(release);
        let [ran] = started.as_slice() else {
            panic!("expected one started feed: {started:?}");
        };
        let answer = answer_to(&world, ran);
        assert!(matches!(answer, Reply::Done { code: 0, .. }), "{answer:?}");
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_request_held_by_an_unreadable_ledger_doesn_t_hurry_the_install_check() {
        let world = World::new();
        world.add(member("lh-1", Some("h")));
        let herdr = telling_herdr();
        let looks = std::sync::atomic::AtomicUsize::new(0);
        let installed_now = || {
            looks.fetch_add(1, Ordering::SeqCst);
            None
        };
        let reexec = |_: &Path, _: &str, _: &Lock| anyhow!("never moves in this test");
        let mut host = host(&herdr);
        host.follow = Some(Follow {
            installed: &installed_now,
            reexec: &reexec,
            every: Duration::from_secs(3600),
            moved_onto: None,
        });
        let ledger = world.ledger();
        let mailboxes = world.paths.state_dir().join("reports");
        std::thread::scope(|scope| {
            let serving = scope.spawn(|| {
                serve(
                    &host,
                    &MemAuthority::new(ledger.clone()).with_mailboxes(&mailboxes),
                    &world.paths,
                    "lead-h",
                    POLL,
                    None,
                )
            });
            let _retire = RetireOnDrop(&world);
            world.wait_until_running();
            let corrupt = corrupt_ledger(&world);
            let client = Client {
                answer_within: Some(Duration::from_millis(300)),
                ..world.client()
            };

            let held = client.call(&tell("lh-1", "hi"));

            // Sampled before the ledger reads again, which lets a lane answer the withdrawn request.
            let looked = looks.load(Ordering::SeqCst);
            drop(corrupt);
            world.retire("lead-h");
            assert!(held.is_err());
            assert_eq!(looked, 0);
            assert_eq!(serving.join().unwrap().unwrap(), Served::Retired);
        });
    }

    #[test]
    fn an_install_that_keeps_vanishing_is_noted_once_however_far_apart_requests_are_answered() {
        let world = World::new();
        world.add(member("lh-1", Some("h")));
        let herdr = telling_herdr();
        let installed = world.paths.state_dir().join("bin/loopherd");
        std::fs::create_dir_all(installed.parent().unwrap()).unwrap();
        std::fs::write(&installed, "").unwrap();
        let installed_now = || Some(installed.clone());
        let reexec = |exe: &Path, _: &str, _: &Lock| Vanished(exe.to_path_buf()).into();
        let mut host = host(&herdr);
        host.follow = Some(Follow {
            installed: &installed_now,
            reexec: &reexec,
            every: Duration::from_secs(1),
            moved_onto: None,
        });
        let ledger = world.ledger();
        let mailboxes = world.paths.state_dir().join("reports");
        std::thread::scope(|scope| {
            let serving = scope.spawn(|| {
                serve(
                    &host,
                    &MemAuthority::new(ledger.clone()).with_mailboxes(&mailboxes),
                    &world.paths,
                    "lead-h",
                    POLL,
                    None,
                )
            });
            let _retire = RetireOnDrop(&world);
            world.wait_until_running();
            let client = world.client();

            for n in 0..3 {
                assert_eq!(client.call(&tell("lh-1", &format!("hi {n}"))).unwrap().2, 0);
                // Past an `every`, as a chatty lead's requests a few seconds apart are.
                std::thread::sleep(Duration::from_millis(1100));
            }

            world.retire("lead-h");
            assert_eq!(serving.join().unwrap().unwrap(), Served::Retired);
        });
        let (entries, _) = FileMailboxes::at(&world.paths.state_dir().join("reports"))
            .history("lead-h")
            .unwrap();
        let vanished = entries
            .iter()
            .filter(|e| matches!(&e.body, Body::Note { text } if text.contains("vanished")))
            .count();
        assert_eq!(vanished, 1);
    }

    #[test]
    fn an_install_vanishing_at_another_path_is_noted_again() {
        let world = World::new();
        world.add(member("lh-1", Some("h")));
        let herdr = telling_herdr();
        let bin = world.paths.state_dir().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let (first, second) = (bin.join("loopherd"), bin.join("loopherd-2"));
        std::fs::write(&first, "").unwrap();
        std::fs::write(&second, "1").unwrap();
        let moved = AtomicBool::new(false);
        let installed_now = || {
            Some(if moved.load(Ordering::SeqCst) {
                second.clone()
            } else {
                first.clone()
            })
        };
        let reexec = |exe: &Path, _: &str, _: &Lock| Vanished(exe.to_path_buf()).into();
        let mut host = host(&herdr);
        host.follow = Some(Follow {
            installed: &installed_now,
            reexec: &reexec,
            every: Duration::from_secs(1),
            moved_onto: None,
        });
        let ledger = world.ledger();
        let mailboxes = world.paths.state_dir().join("reports");
        let vanished = || -> Vec<String> {
            let (entries, _) = FileMailboxes::at(&mailboxes).history("lead-h").unwrap();
            entries
                .into_iter()
                .filter_map(|e| match e.body {
                    Body::Note { text } if text.contains("vanished") => Some(text),
                    _ => None,
                })
                .collect()
        };
        std::thread::scope(|scope| {
            let serving = scope.spawn(|| {
                serve(
                    &host,
                    &MemAuthority::new(ledger.clone()).with_mailboxes(&mailboxes),
                    &world.paths,
                    "lead-h",
                    POLL,
                    None,
                )
            });
            let _retire = RetireOnDrop(&world);
            world.wait_until_running();
            let client = world.client();
            let given_up = Instant::now() + Duration::from_secs(10);
            let wait_for_note = |count: usize, at: &str| {
                while vanished().len() < count {
                    assert!(Instant::now() < given_up, "no note for the vanish at {at}");
                    std::thread::sleep(POLL);
                }
            };

            for n in 0..4 {
                if n == 2 {
                    wait_for_note(1, "loopherd");
                    moved.store(true, Ordering::SeqCst);
                }
                assert_eq!(client.call(&tell("lh-1", &format!("hi {n}"))).unwrap().2, 0);
            }
            wait_for_note(2, "loopherd-2");

            world.retire("lead-h");
            assert_eq!(serving.join().unwrap().unwrap(), Served::Retired);
        });
        let vanished = vanished();
        assert_eq!(vanished.len(), 2, "{vanished:?}");
        assert!(vanished[1].contains("loopherd-2"), "{vanished:?}");
    }

    #[test]
    fn starting_a_broker_while_the_last_one_exits_waits_for_it_and_starts_one() {
        let world = World::new();
        // An exiting broker: it still holds its lock, with its record cleared.
        let exiting = take_lock(&world.paths, "lead-h").unwrap().unwrap();
        let exited = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(exiting);
        });
        let mut spawned = 0;

        let started = start_with(
            &world.paths,
            "lead-h",
            &lead_h_broker(),
            START_TIMEOUT,
            &mut || {
                spawned += 1;
                Ok(())
            },
        );

        assert!(started.unwrap());
        assert_eq!(spawned, 1);
        exited.join().unwrap();
    }

    #[test]
    fn a_lock_held_with_no_record_past_the_wait_fails_the_start_naming_its_holder() {
        let world = World::new();
        // A broker that recorded its pid but holds its lock with nothing recorded.
        let _held = take_lock(&world.paths, "lead-h").unwrap().unwrap();
        std::fs::write(
            pid_file(&world.paths, "lead-h"),
            std::process::id().to_string(),
        )
        .unwrap();
        let mut spawned = 0;

        let started = start_with(
            &world.paths,
            "lead-h",
            &lead_h_broker(),
            Duration::from_millis(50),
            &mut || {
                spawned += 1;
                Ok(())
            },
        );

        let error = started.unwrap_err();
        assert!(error.is::<LockHeld>(), "{error:#}");
        let why = format!("{error:#}");
        assert!(
            why.contains(&format!("pid {}", std::process::id())),
            "{why}"
        );
        assert!(why.contains("loopherd broker-restart lead-h"), "{why}");
        assert_eq!(spawned, 0);
    }

    /// This test process, running as `loopherd broker lead-h`, as the brokers a `World` serves record it.
    fn lead_h_broker() -> crate::process::FakeProcs {
        running_as(&["loopherd", "broker", "lead-h"])
    }

    fn running_as(args: &[&str]) -> crate::process::FakeProcs {
        let mut procs = crate::process::FakeProcs::default();
        procs.set_cmdline(std::process::id(), args);
        procs
    }

    #[test]
    fn a_lock_held_past_the_wait_with_a_reused_pid_recorded_names_no_broker_and_no_restart() {
        let world = World::new();
        // A killed broker's pid file, whose pid now runs an editor, while something pidless holds the lock.
        let _held = take_lock(&world.paths, "lead-h").unwrap().unwrap();
        std::fs::write(
            pid_file(&world.paths, "lead-h"),
            std::process::id().to_string(),
        )
        .unwrap();

        let started = start_with(
            &world.paths,
            "lead-h",
            &running_as(&["vim", "notes.md"]),
            Duration::from_millis(50),
            &mut || Ok(()),
        );

        let error = started.unwrap_err();
        let held = error.downcast_ref::<LockHeld>().expect("a LockHeld");
        assert_eq!(held.pid, None);
        assert!(!held.holder().contains("a broker"), "{}", held.holder());
        let why = format!("{error:#}");
        assert!(
            why.contains(&format!(
                "pid {}, which its pid file names, isn't loopherd broker lead-h",
                std::process::id()
            )),
            "{why}"
        );
        assert!(!why.contains("to replace it"), "{why}");
        assert!(why.contains("pgrep -f 'loopherd broker lead-h'"), "{why}");
    }

    fn argv(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| arg.to_string()).collect()
    }

    #[test]
    fn a_broker_runs_as_exactly_loopherd_broker_and_its_lead() {
        assert!(is_broker(
            &argv(&["/any/path/loopherd", "broker", "lead-h"]),
            "lead-h"
        ));
        assert!(!is_broker(
            &argv(&["sh", "-c", "sleep 3", "broker", "lead-h"]),
            "lead-h"
        ));
        assert!(!is_broker(
            &argv(&["loopherd", "broker", "lead-h", "--check"]),
            "lead-h"
        ));
        assert!(!is_broker(
            &argv(&["foo", "", "broker", "lead-h"]),
            "lead-h"
        ));
        assert!(!is_broker(
            &argv(&["loopherd", "broker", "lead-x"]),
            "lead-h"
        ));
    }

    #[test]
    fn a_lock_held_past_the_wait_with_an_unreadable_pid_recorded_says_it_cant_tell() {
        let world = World::new();
        let _held = take_lock(&world.paths, "lead-h").unwrap().unwrap();
        std::fs::write(
            pid_file(&world.paths, "lead-h"),
            std::process::id().to_string(),
        )
        .unwrap();

        let started = start_with(
            &world.paths,
            "lead-h",
            &crate::process::FakeProcs::default(),
            Duration::from_millis(50),
            &mut || Ok(()),
        );

        let error = started.unwrap_err();
        let held = error.downcast_ref::<LockHeld>().expect("a LockHeld");
        assert_eq!(held.pid, None);
        let why = format!("{error:#}");
        assert!(
            why.contains(&format!(
                "couldn't read pid {0}'s command line, so can't tell whether it is loopherd \
                 broker lead-h",
                std::process::id()
            )),
            "{why}"
        );
        assert!(!why.contains("isn't loopherd broker"), "{why}");
    }

    #[test]
    fn a_lock_held_with_no_record_or_pid_past_the_wait_says_how_to_find_its_holder() {
        let world = World::new();
        let _held = take_lock(&world.paths, "lead-h").unwrap().unwrap();

        let started = start_with(
            &world.paths,
            "lead-h",
            &lead_h_broker(),
            Duration::from_millis(50),
            &mut || Ok(()),
        );

        let error = started.unwrap_err();
        assert!(error.is::<LockHeld>(), "{error:#}");
        let why = format!("{error:#}");
        assert!(why.contains("recorded no pid"), "{why}");
        assert!(why.contains("pgrep -f 'loopherd broker lead-h'"), "{why}");
    }

    #[test]
    fn a_dead_brokers_lock_that_a_waiting_client_probes_still_gets_a_broker() {
        let world = World::new();
        let lock = lock_file(&world.paths, "lead-h");
        std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
        std::fs::write(&lock, "300\n").unwrap();
        let probe = std::fs::File::open(&lock).unwrap();
        probe.try_lock_shared().unwrap();

        let started = start_with(
            &world.paths,
            "lead-h",
            &lead_h_broker(),
            Duration::ZERO,
            &mut || Ok(()),
        );

        assert!(started.unwrap(), "took a probe for a serving broker");
    }

    #[test]
    fn starting_a_broker_while_one_serves_starts_none() {
        let world = World::new();
        let serving = world.serve(FakeHerdr::new(&[]));
        let mut spawned = 0;

        let started = start_with(
            &world.paths,
            "lead-h",
            &lead_h_broker(),
            START_TIMEOUT,
            &mut || {
                spawned += 1;
                Ok(())
            },
        );

        assert!(!started.unwrap());
        assert_eq!(spawned, 0);
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_broker_older_than_its_lead_s_loopherd_is_named_with_how_to_restart_it() {
        let world = World::new();
        let _held = take_lock(&world.paths, "lead-h").unwrap().unwrap();
        let requests = requests_dir(&world.paths, "lead-h");
        let replies = replies_dir(&world.paths, "lead-h");
        std::fs::create_dir_all(&requests).unwrap();
        std::fs::create_dir_all(&replies).unwrap();
        // An older broker, which has no prompt op.
        let old = std::thread::spawn(move || {
            loop {
                let name = std::fs::read_dir(&requests)
                    .unwrap()
                    .filter_map(|e| e.ok()?.file_name().into_string().ok())
                    .find(|n| n.ends_with(".json"));
                if let Some(name) = name {
                    let why = "malformed request: unknown variant `prompt`, expected `tell`";
                    let reply = serde_json::to_vec(&Reply::Refused(why.into())).unwrap();
                    write_atomically(&replies, name.trim_end_matches(".json"), &reply).unwrap();
                    return;
                }
                std::thread::sleep(POLL);
            }
        });
        let prompt = Op::Prompt {
            name: "lh-1".into(),
            force: false,
        };

        let err = world.client().call(&prompt).unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "lead-h's broker predates this loopherd, so it can't prompt; the shepherd must \
             restart it with loopherd broker-restart lead-h"
        );
        assert!(err.downcast_ref::<TooOld>().is_some());
        old.join().unwrap();
    }

    #[test]
    fn a_reply_the_client_cannot_read_names_a_stale_broker_and_its_restart() {
        let world = World::new();
        let _held = take_lock(&world.paths, "lead-h").unwrap().unwrap();
        let requests = requests_dir(&world.paths, "lead-h");
        let replies = replies_dir(&world.paths, "lead-h");
        std::fs::create_dir_all(&requests).unwrap();
        std::fs::create_dir_all(&replies).unwrap();
        // An older broker, answering in a form this loopherd doesn't know.
        let old = std::thread::spawn(move || {
            loop {
                let name = std::fs::read_dir(&requests)
                    .unwrap()
                    .filter_map(|e| e.ok()?.file_name().into_string().ok())
                    .find(|n| n.ends_with(".json"));
                if let Some(name) = name {
                    let reply = br#"{"ok":"sent"}"#;
                    write_atomically(&replies, name.trim_end_matches(".json"), reply).unwrap();
                    return;
                }
                std::thread::sleep(POLL);
            }
        });

        let err = world.client().call(&tell("lh-1", "hi")).unwrap_err();

        assert!(
            format!("{err:#}").starts_with(
                "lead-h's broker answered tell in a form this loopherd can't read, so it may run \
                 an older loopherd; the shepherd can restart it with loopherd broker-restart lead-h: "
            ),
            "{err:#}"
        );
        old.join().unwrap();
    }

    #[test]
    fn a_broker_starting_while_its_lock_is_probed_still_starts() {
        let world = World::new();
        let probing = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let probe = {
            let (paths, probing) = (world.paths.clone(), probing.clone());
            std::thread::spawn(move || {
                while probing.load(std::sync::atomic::Ordering::Relaxed) {
                    running(&paths, "lead-h");
                }
            })
        };

        let serving = world.serve(FakeHerdr::new(&[]));

        probing.store(false, std::sync::atomic::Ordering::Relaxed);
        probe.join().unwrap();
        assert!(!serving.is_finished());
        world.retire("lead-h");
        assert_eq!(serving.join().unwrap().0.unwrap(), Served::Retired);
    }

    fn feed(herd: &str) -> Op {
        Op::Feed {
            herd: herd.into(),
            dry_run: false,
            ready_timeout_secs: 60,
        }
    }

    fn add(herd: &str, template: &str, claude_args: &[&str]) -> Op {
        Op::Add {
            herd: herd.into(),
            template: template.into(),
            params: vec!["7".into()],
            claude_args: claude_args.iter().map(|a| a.to_string()).collect(),
            dry_run: true,
            ready_timeout_secs: 60,
            no_focus: false,
            host: None,
        }
    }

    #[test]
    fn feed_and_add_outside_the_herd_file_are_refused_naming_why() {
        let world = World::new();
        world.herd("g");
        let serving = world.serve(FakeHerdr::new(&[]));
        let other = "herd g isn't lead-h's; lead-h reaches only herd h";

        for (op, why) in [
            (feed("g"), other.to_string()),
            (add("g", "pr", &[]), other.to_string()),
            (
                add("h", "evil", &[]),
                "herd h has no template evil; lead-h adds only its herd's templates".into(),
            ),
            (
                Op::Feed {
                    herd: "h".into(),
                    dry_run: false,
                    ready_timeout_secs: u64::MAX,
                },
                format!(
                    "a ready timeout of {}s is over the 3600s a lead may ask for",
                    u64::MAX
                ),
            ),
            (
                add("h", "pr", &["--dangerously-skip-permissions"]),
                "a worker's claude args come only from herd h's file; lead-h adds without its own"
                    .into(),
            ),
        ] {
            let err = world.client().call(&op).unwrap_err();
            assert_eq!(
                format!("{err:#}"),
                format!("lead-h's broker refused {}: {why}", op.command())
            );
        }

        world.retire("lead-h");
        let (_, herdr) = serving.join().unwrap();
        assert_eq!(herdr.calls(), 0);
    }

    #[test]
    fn a_lead_s_add_whose_prompt_stays_unsubmitted_exits_unconfirmed_not_failed() {
        let world = World::new();
        let herdr = FakeHerdr::new(&[("w1", "main")]);
        herdr.swallow_enters(4);
        let serving = world.serve(herdr);
        let add = Op::Add {
            herd: "h".into(),
            template: "pr".into(),
            params: vec!["7".into()],
            claude_args: vec![],
            dry_run: false,
            ready_timeout_secs: 60,
            no_focus: false,
            host: None,
        };

        let (out, _, code) = world.client().call(&add).unwrap();

        assert_eq!(code, crate::spawn::UNCONFIRMED_EXIT);
        assert!(
            out.ends_with(
                "unsubmitted: pr-7's prompt is still unsubmitted in its input box after 3 \
                 more Enters: press Enter in pane w1:p1"
            ),
            "{out}"
        );
        world.retire("lead-h");
        let (_, herdr) = serving.join().unwrap();
        assert_eq!(herdr.tabs().len(), 1);
    }

    /// Points herd h at a real git repo outside the state dir whose `[template.b]`
    /// checks out branch `{n}`; the repo lasts as long as the dir.
    fn branch_herd(world: &World) -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let repo = crate::worktree::testing::repo_with_origin(root.path());
        let text = format!(
            "repo = {:?}\n\
             [template.b]\nparams = [\"n\"]\nname = \"b-{{n}}\"\nbranch = \"{{n}}\"\nprompt = \"go\"\n\
             [template.same]\nparams = [\"n\"]\nname = \"{{n}}\"\nbranch = \"{{n}}\"\nprompt = \"go\"\n\
             [queue]\ntemplate = \"b\"\nsource = \"echo lead-h\"\nmax = 2\n\
             [lead]\nprompt = \"go\"\nsandbox = \"prefer\"\n",
            repo.to_str().unwrap()
        );
        std::fs::write(world.paths.herds_dir().join("h.toml"), &text).unwrap();
        // Herd g shares the repo, so its lead's worktree sits beside h's.
        std::fs::write(world.paths.herds_dir().join("g.toml"), &text).unwrap();
        world.launch("lead-g", "g");
        (root, repo)
    }

    fn add_branch(n: &str, dry_run: bool) -> Op {
        Op::Add {
            herd: "h".into(),
            template: "b".into(),
            params: vec![n.into()],
            claude_args: vec![],
            dry_run,
            ready_timeout_secs: 60,
            no_focus: false,
            host: None,
        }
    }

    #[test]
    fn a_lead_s_add_is_refused_a_worktree_the_guard_refuses_any_member() {
        let world = World::new();
        let (_root, repo) = branch_herd(&world);
        let elsewhere = tempfile::tempdir().unwrap();
        let outside = elsewhere.path().join("outside");
        crate::worktree::testing::git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "made",
                outside.to_str().unwrap(),
            ],
        )
        .unwrap();
        let lead_worktree = crate::worktree::worktree_path(&repo, "lead-h");
        let serving = world.serve(FakeHerdr::new(&[("w1", "main")]));

        for (n, why) in [
            (
                "lead-h",
                format!(
                    "adding b-lead-h names lead lead-h's worktree {}",
                    lead_worktree.display()
                ),
            ),
            (
                "made",
                format!(
                    "adding b-made names worktree {}, which isn't beside herd h's \
                     worktrees in {}",
                    outside.display(),
                    lead_worktree.parent().unwrap().display()
                ),
            ),
        ] {
            for dry_run in [true, false] {
                let err = world.client().call(&add_branch(n, dry_run)).unwrap_err();
                assert!(format!("{err:#}").ends_with(&why), "{n}: {err:#}");
            }
        }

        let same = Op::Add {
            herd: "h".into(),
            template: "same".into(),
            params: vec!["lead-g".into()],
            claude_args: vec![],
            dry_run: true,
            ready_timeout_secs: 60,
            no_focus: false,
            host: None,
        };
        let err = world.client().call(&same).unwrap_err();
        let lead_g = crate::worktree::worktree_path(&repo, "lead-g");
        let why = format!(
            "adding lead-g names lead lead-g's worktree {}",
            lead_g.display()
        );
        assert!(format!("{err:#}").ends_with(&why), "{err:#}");

        let (out, _, code) = world.client().call(&add_branch("fine", true)).unwrap();
        assert_eq!(code, 0);
        assert!(out.lines().any(|l| l == "name b-fine"), "{out}");
        world.retire("lead-h");
        let (_, herdr) = serving.join().unwrap();
        assert!(herdr.tabs().is_empty());
    }

    /// Checks out `branch` at its usual place beside the repo's other worktrees.
    fn checked_out(repo: &Path, branch: &str) -> PathBuf {
        let path = crate::worktree::worktree_path(repo, branch);
        crate::worktree::testing::git(
            repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                branch,
                path.to_str().unwrap(),
            ],
        )
        .unwrap();
        path
    }

    fn worker_at(name: &str, herd: &str, repo: &Path, worktree: &Path) -> AgentRecord {
        let mut worker = member(name, Some(herd));
        worker.repo = repo.into();
        worker.worktree = Some(worktree.into());
        worker
    }

    #[test]
    fn a_lead_s_add_reuses_only_a_worktree_its_own_herd_s_ledger_records() {
        let world = World::new();
        let (_root, repo) = branch_herd(&world);
        let human_s = checked_out(&repo, "mine");
        let g_s = checked_out(&repo, "theirs");
        let mut g_retired = worker_at("g-theirs", "g", &repo, &g_s);
        g_retired.retired = true;
        world.add(g_retired);
        let own = checked_out(&repo, "ours");
        world.add(worker_at("b-ours", "h", &repo, &own));
        let released = checked_out(&repo, "kept");
        let mut retired = worker_at("b-kept", "h", &repo, &released);
        retired.retired = true;
        world.add(retired);
        let serving = world.serve(FakeHerdr::new(&[("w1", "main")]));

        for (n, worktree) in [("mine", &human_s), ("theirs", &g_s)] {
            for dry_run in [true, false] {
                let err = world.client().call(&add_branch(n, dry_run)).unwrap_err();
                let why = format!(
                    "adding b-{n} would reuse worktree {}, which no ledger entry \
                     of herd h records",
                    worktree.display()
                );
                assert!(format!("{err:#}").ends_with(&why), "{n}: {err:#}");
            }
        }
        for n in ["ours", "kept"] {
            let (out, _, code) = world.client().call(&add_branch(n, true)).unwrap();

            assert_eq!(code, 0, "{n}: {out}");
            assert!(out.lines().any(|l| l == format!("name b-{n}")), "{out}");
        }
        world.retire("lead-h");
        let (_, herdr) = serving.join().unwrap();
        assert!(herdr.tabs().is_empty());
    }

    #[test]
    fn a_lead_s_add_won_t_reuse_a_worktree_only_an_earlier_run_of_its_herd_records() {
        let world = World::new();
        let (_root, repo) = branch_herd(&world);
        let moved = checked_out(&repo, "moved");
        let mut released = worker_at("b-moved", "h", &repo, &moved);
        released.retired = true;
        let mut current = worker_at("b-moved", "h", &repo, &checked_out(&repo, "now"));
        current.earlier = vec![released];
        world.add(current);
        let serving = world.serve(FakeHerdr::new(&[("w1", "main")]));

        let err = world.client().call(&add_branch("moved", true)).unwrap_err();

        let why = format!(
            "adding b-moved would reuse worktree {}, which no ledger entry of herd h records",
            moved.display()
        );
        assert!(format!("{err:#}").ends_with(&why), "{err:#}");
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    /// Herd h's retired `b-earlier` and herd g's live `g-shared` both record
    /// the worktree of branch `shared`, which feeding h would start.
    fn shared_with_g(world: &World, repo: &Path) -> PathBuf {
        let herd_file = world.paths.herds_dir().join("h.toml");
        let text = std::fs::read_to_string(&herd_file).unwrap();
        std::fs::write(&herd_file, text.replace("echo lead-h", "echo shared")).unwrap();
        let shared = checked_out(repo, "shared");
        let mut retired = worker_at("b-earlier", "h", repo, &shared);
        retired.retired = true;
        world.add(retired);
        world.add(worker_at("g-shared", "g", repo, &shared));
        shared
    }

    #[test]
    fn a_lead_s_add_and_feed_won_t_reuse_a_worktree_another_herd_s_live_worker_holds() {
        let world = World::new();
        let (_root, repo) = branch_herd(&world);
        let shared = shared_with_g(&world, &repo);
        let serving = world.serve(FakeHerdr::new(&[("w1", "main")]));
        let why = format!(
            "adding b-shared would reuse worktree {}, which herd g's g-shared holds",
            shared.display()
        );

        let err = world
            .client()
            .call(&add_branch("shared", true))
            .unwrap_err();
        let (out, _, code) = world.client().call(&feed("h")).unwrap();

        assert!(format!("{err:#}").ends_with(&why), "{err:#}");
        assert_eq!(code, 1, "{out}");
        let refused = format!("error: shared: refused: {why}");
        assert!(out.lines().any(|l| l == refused), "{out}");
        world.retire("lead-h");
        let (_, herdr) = serving.join().unwrap();
        assert!(herdr.tabs().is_empty());
    }

    #[test]
    fn a_lead_s_add_reuses_its_herd_s_worktree_whoever_on_another_host_records_that_path() {
        let world = World::new();
        let (_root, repo) = branch_herd(&world);
        let shared = checked_out(&repo, "shared");
        let mut retired = worker_at("b-earlier", "h", &repo, &shared);
        retired.retired = true;
        world.add(retired);
        let mut away = worker_at("g-shared", "g", &repo, &shared);
        away.host = Some("laptop".into());
        world.add(away);
        let serving = world.serve(FakeHerdr::new(&[("w1", "main")]));

        let added = world.client().call(&add_branch("shared", true));

        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
        let (out, _, code) = added.unwrap();
        assert_eq!(code, 0, "{out}");
        assert!(out.lines().any(|l| l == "name b-shared"), "{out}");
    }

    #[test]
    fn a_lead_s_add_won_t_reuse_a_worktree_only_its_herd_s_member_on_another_host_records() {
        let world = World::new();
        let (_root, repo) = branch_herd(&world);
        let human_s = checked_out(&repo, "mine");
        let mut away = worker_at("b-away", "h", &repo, &human_s);
        away.host = Some("laptop".into());
        world.add(away);
        let serving = world.serve(FakeHerdr::new(&[("w1", "main")]));

        let added = world.client().call(&add_branch("mine", true));

        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
        let why = format!(
            "adding b-mine would reuse worktree {}, which no ledger entry of herd h records",
            human_s.display()
        );
        let err = added.unwrap_err();
        assert!(format!("{err:#}").ends_with(&why), "{err:#}");
    }

    #[test]
    fn a_lead_s_feed_won_t_start_a_task_in_a_worktree_the_human_or_another_herd_checked_out() {
        let world = World::new();
        let (_root, repo) = branch_herd(&world);
        let herd_file = world.paths.herds_dir().join("h.toml");
        let text = std::fs::read_to_string(&herd_file).unwrap();
        let source = text.replace("echo lead-h", "echo mine; echo theirs");
        std::fs::write(&herd_file, source).unwrap();
        let human_s = checked_out(&repo, "mine");
        let g_s = checked_out(&repo, "theirs");
        let mut g_retired = worker_at("g-theirs", "g", &repo, &g_s);
        g_retired.retired = true;
        world.add(g_retired);
        let serving = world.serve(FakeHerdr::new(&[("w1", "main")]));

        let (out, _, code) = world.client().call(&feed("h")).unwrap();

        assert_eq!(code, 1, "{out}");
        for (n, worktree) in [("mine", &human_s), ("theirs", &g_s)] {
            let refused = format!(
                "error: {n}: refused: adding b-{n} would reuse worktree {}, which no \
                 ledger entry of herd h records",
                worktree.display()
            );
            assert!(out.lines().any(|l| l == refused), "{n}: {out}");
        }
        world.retire("lead-h");
        let (_, herdr) = serving.join().unwrap();
        assert!(herdr.tabs().is_empty());
    }

    /// Points herd h's repo at `repo`, which need not be a git repo, with a
    /// `[template.b]` on branch `{n}`.
    fn herd_at(world: &World, repo: &Path) {
        let text = format!(
            "repo = {:?}\n\
             [template.b]\nparams = [\"n\"]\nname = \"b-{{n}}\"\nbranch = \"{{n}}\"\nprompt = \"go\"\n\
             [queue]\ntemplate = \"b\"\nsource = \"true\"\nmax = 2\n\
             [lead]\nprompt = \"go\"\nsandbox = \"prefer\"\n",
            repo.to_str().unwrap()
        );
        std::fs::write(world.paths.herds_dir().join("h.toml"), text).unwrap();
    }

    #[test]
    fn a_lead_s_add_to_a_herd_whose_repo_a_lead_can_write_is_refused_before_git_runs() {
        let world = World::new();
        let state = world.paths.state_dir().to_path_buf();
        let (_root, repo) = branch_herd(&world);
        let lead_g = crate::worktree::worktree_path(&repo, "lead-g");
        let serving = world.serve(FakeHerdr::new(&[("w1", "main")]));

        // Neither is a git repo, so git listing their worktrees would fail first.
        for (writable, inside) in [(state.join("repo"), state), (lead_g.join("repo"), lead_g)] {
            std::fs::create_dir_all(&writable).unwrap();
            herd_at(&world, &writable);

            let err = world.client().call(&add_branch("x", true)).unwrap_err();

            let why = format!(
                "adding b-x names repo {}, inside {}, which a lead can write",
                writable.display(),
                inside.display()
            );
            assert!(format!("{err:#}").ends_with(&why), "{err:#}");
        }
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    /// Adds herd h a `[template.d]` with a detached worktree slugged `{n}`,
    /// and returns the dry-run add of it with `n`.
    fn add_detached(world: &World, n: &str) -> Op {
        let herd_file = world.paths.herds_dir().join("h.toml");
        let mut text = std::fs::read_to_string(&herd_file).unwrap();
        text.push_str(
            "[template.d]\nparams = [\"n\"]\nname = \"d-{n}\"\nworktree = \"{n}\"\nprompt = \"go\"\n",
        );
        std::fs::write(&herd_file, text).unwrap();
        Op::Add {
            herd: "h".into(),
            template: "d".into(),
            params: vec![n.into()],
            claude_args: vec![],
            dry_run: true,
            ready_timeout_secs: 60,
            no_focus: false,
            host: None,
        }
    }

    #[test]
    fn a_lead_s_add_of_a_detached_worktree_named_like_its_lead_is_refused() {
        let world = World::new();
        let (_root, repo) = branch_herd(&world);
        let detached = add_detached(&world, "lead-h");
        let serving = world.serve(FakeHerdr::new(&[("w1", "main")]));

        let err = world.client().call(&detached).unwrap_err();

        let lead_worktree = crate::worktree::worktree_path(&repo, "lead-h");
        let why = format!(
            "adding d-lead-h names lead lead-h's worktree {}",
            lead_worktree.display()
        );
        assert!(format!("{err:#}").ends_with(&why), "{err:#}");
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_lead_s_add_of_a_detached_worktree_won_t_reuse_one_the_human_checked_out() {
        let world = World::new();
        let (_root, repo) = branch_herd(&world);
        let human_s = checked_out(&repo, "mine");
        let detached = add_detached(&world, "mine");
        let serving = world.serve(FakeHerdr::new(&[("w1", "main")]));

        let err = world.client().call(&detached).unwrap_err();

        let why = format!(
            "adding d-mine would reuse worktree {}, which no ledger entry of herd h records",
            human_s.display()
        );
        assert!(format!("{err:#}").ends_with(&why), "{err:#}");
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_lead_s_add_won_t_reuse_a_worktree_a_live_entry_outside_its_herd_names_any_way() {
        let links = tempfile::tempdir().unwrap();
        for (holder, herd, recorded) in [
            ("lh-loose", None, "as is"),
            ("g-shared", Some("g"), "through a symlink"),
            ("g-shared", Some("g"), "with a trailing slash"),
        ] {
            let world = World::new();
            let (_root, repo) = branch_herd(&world);
            let shared = checked_out(&repo, "shared");
            let mut retired = worker_at("b-earlier", "h", &repo, &shared);
            retired.retired = true;
            world.add(retired);
            let named = match recorded {
                "through a symlink" => {
                    let link = links.path().join("shared");
                    std::os::unix::fs::symlink(&shared, &link).unwrap();
                    link
                }
                "with a trailing slash" => PathBuf::from(format!("{}/", shared.display())),
                _ => shared.clone(),
            };
            let mut live = worker_at(holder, "g", &repo, &named);
            live.herd = herd.map(Into::into);
            world.add(live);
            let serving = world.serve(FakeHerdr::new(&[("w1", "main")]));

            let err = world
                .client()
                .call(&add_branch("shared", true))
                .unwrap_err();

            let of = herd.map_or("no herd's".into(), |h| format!("herd {h}'s"));
            let why = format!(
                "adding b-shared would reuse worktree {}, which {of} {holder} holds",
                shared.display()
            );
            assert!(format!("{err:#}").ends_with(&why), "{recorded}: {err:#}");
            world.retire("lead-h");
            serving.join().unwrap().0.unwrap();
        }
    }

    #[test]
    fn a_lead_s_feed_reports_a_task_whose_worktree_the_guard_refuses_and_starts_nothing() {
        let world = World::new();
        let (_root, repo) = branch_herd(&world);
        let serving = world.serve(FakeHerdr::new(&[("w1", "main")]));

        let (out, _, code) = world.client().call(&feed("h")).unwrap();

        let lead_worktree = crate::worktree::worktree_path(&repo, "lead-h");
        assert_eq!(code, 1, "{out}");
        assert!(
            out.lines().any(|l| l
                == format!(
                    "error: lead-h: refused: adding b-lead-h names lead lead-h's worktree {}",
                    lead_worktree.display()
                )),
            "{out}"
        );
        assert!(!lead_worktree.exists());
        world.retire("lead-h");
        let (_, herdr) = serving.join().unwrap();
        assert!(herdr.tabs().is_empty());
    }

    #[test]
    fn in_a_sandboxed_lead_s_pane_feed_and_add_go_through_its_broker_and_call_no_herdr() {
        let world = World::new();
        let serving = world.serve(FakeHerdr::new(&[("w1", "main")]));
        let own = FakeHerdr::new(&[]);
        let client = world.route_from("p-lead-h");
        assert!(client.is_some());

        let (fed, fed_out) = run_here(&own, &world, client.as_ref(), &feed("h")).unwrap();
        let (added, add_out) =
            run_here(&own, &world, client.as_ref(), &add("h", "pr", &[])).unwrap();

        assert_eq!((fed, added), (0, 0));
        assert_eq!(fed_out.out, ["h: 0 retired, 0 added, 0 skipped, 0 errors"]);
        assert!(add_out.out[0].contains("name pr-7"), "{:?}", add_out.out);
        assert_eq!(own.calls(), 0);
        world.retire("lead-h");
        let (_, herdr) = serving.join().unwrap();
        assert!(herdr.calls() > 0);
    }

    #[test]
    fn in_a_sandboxed_lead_s_pane_prompt_and_restart_go_through_its_broker_and_call_no_herdr() {
        let world = World::new();
        let mut unprompted = member("lh-1", Some("h"));
        unprompted.prompt = Some("go".into());
        unprompted.prompt_sent = false;
        world.add(unprompted);
        let serving = world.serve(telling_herdr());
        let own = FakeHerdr::new(&[]);
        let client = world.route_from("p-lead-h");
        let restart = Op::Restart {
            name: "lh-1".into(),
            force: false,
            resume_only: false,
        };
        let prompt = Op::Prompt {
            name: "lh-1".into(),
            force: false,
        };

        let (prompted, kept) = run_here(&own, &world, client.as_ref(), &prompt).unwrap();
        let err = run_here(&own, &world, client.as_ref(), &restart)
            .map(|_| ())
            .unwrap_err();

        assert_eq!((prompted, kept.out), (0, vec!["prompted lh-1".to_string()]));
        assert!(world.ledger().entries().unwrap()["lh-1"].prompt_sent);
        // The broker's restart got as far as the entry, which has no socket to follow.
        assert!(
            format!("{err:#}").contains("lh-1 was recorded without a herdr socket"),
            "{err:#}"
        );
        assert_eq!(own.calls(), 0);
        world.retire("lead-h");
        let (_, herdr) = serving.join().unwrap();
        assert_eq!(herdr.prompts(), [("lh-1".to_string(), "go".to_string())]);
    }

    /// Gives `name` a handoff file and a handoff report, as before `restart --self`.
    fn handed_off(world: &World, name: &str) {
        let state = world.paths.state_dir();
        std::fs::create_dir_all(crate::handoff::dir(state, name)).unwrap();
        std::fs::write(crate::handoff::path(state, name), "next").unwrap();
        let handoff = crate::report::Entry::new(
            SystemTime::now(),
            crate::report::Body::Handoff { text: "h".into() },
        );
        FileMailboxes::at(&state.join("reports"))
            .append(name, &handoff)
            .unwrap();
    }

    #[test]
    fn a_sandboxed_lead_s_restart_self_is_scheduled_by_its_broker_for_its_own_pane() {
        let world = World::new();
        let client = world.route_from("p-lead-h");
        handed_off(&world, "lead-h");
        let serving = world.serve(FakeHerdr::new(&[]));
        let own = FakeHerdr::new(&[]);

        let (code, kept) = run_here(&own, &world, client.as_ref(), &Op::RestartSelf).unwrap();

        assert_eq!(code, 0);
        assert!(
            kept.out[0].starts_with("lead-h restarts in this pane"),
            "{:?}",
            kept.out
        );
        assert_eq!(own.calls(), 0);
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_stale_entry_on_the_lead_s_pane_doesn_t_stop_its_restart_self() {
        let world = World::new();
        let client = world.route_from("p-lead-h");
        // A worker's stale entry, sorting first, on a reused pane id.
        let mut stale = member("a-fix", Some("h"));
        stale.pane_id = "p-lead-h".into();
        stale.socket = Some(crate::herdr::fake::FAKE_SOCKET.into());
        world.add(stale);
        handed_off(&world, "lead-h");
        let serving = world.serve(FakeHerdr::new(&[]));

        let (out, _, code) = client.unwrap().call(&Op::RestartSelf).unwrap();

        assert_eq!(code, 0);
        assert!(out.starts_with("lead-h restarts in this pane"), "{out}");
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn restart_self_is_refused_when_the_lead_s_record_names_another_herdr() {
        let world = World::new();
        let client = world.route_from("p-lead-h");
        handed_off(&world, "lead-h");
        let serving = world.serve(FakeHerdr::new(&[]));
        world
            .ledger()
            .update("lead-h", &mut |r| {
                r.socket = Some("/elsewhere.sock".into());
                Ok(())
            })
            .unwrap();

        let err = client.unwrap().call(&Op::RestartSelf).unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "lead-h runs in another herdr than its broker's"
        );
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn in_a_sandbox_a_pane_the_ledger_places_no_lead_in_is_refused_before_herdr() {
        if is_root() {
            return;
        }
        let world = World::new();
        world.add(member("lh-1", Some("h")));
        let own = FakeHerdr::new(&[("w1", "main")]);
        // herdr renamed the lead's pane; its processes keep the old id.
        let client = world.route_from("w1:p-moved");
        assert!(client.is_none());

        let refusals = world.read_only(|| {
            let ops = [
                tell("lh-1", "hi"),
                feed("h"),
                add("h", "pr", &[]),
                Op::RestartSelf,
                retire_op("lh-1", false, false),
                release_op("lh-1", false),
            ];
            let mut refusals: Vec<String> = ops
                .iter()
                .map(|op| format!("{:#}", run_here(&own, &world, None, op).err().unwrap()))
                .collect();
            let spawn = refuse_spawn(None, &world.ledger()).unwrap_err();
            refusals.push(format!("{spawn:#}"));
            refusals
        });

        for (refusal, command) in refusals.iter().zip([
            "tell",
            "feed",
            "add",
            "restart --self",
            "retire",
            "release",
            "spawn",
        ]) {
            assert!(
                refusal.starts_with(&format!(
                    "refused: this loopherd can't write the ledger (a lead's sandbox, or \
                     permissions on {}), so it can't run loopherd {command} itself",
                    world.ledger().dir().unwrap().display()
                )),
                "{refusal}"
            );
        }
        assert_eq!(own.calls(), 0);
    }

    #[test]
    fn a_lead_s_spawn_is_refused_and_the_shepherd_s_passes() {
        let world = World::new();
        let lead = world.route_from("p-lead-h");
        let shepherd = world.route_from("w1:p-shepherd");

        let refused = refuse_spawn(lead.as_ref(), &world.ledger()).unwrap_err();

        assert_eq!(
            format!("{refused:#}"),
            "a lead can't run loopherd spawn: add and feed start its herd's workers from its herd file"
        );
        assert!(shepherd.is_none());
        refuse_spawn(shepherd.as_ref(), &world.ledger()).unwrap();
    }

    #[test]
    fn a_broker_starts_workers_where_its_lead_is_and_gates_after_merge_by_the_launch_record() {
        let world = World::new();
        let repo = world.repos.path().join("h");
        let h = format!(
            "repo = {repo:?}\nargs = [\"--model\", \"opus\"]\nafter_merge = [\"scripts/install\"]\n\
             [template.pr]\nparams = [\"number\"]\nname = \"pr-{{number}}\"\nprompt = \"review {{number}}\"\n\
             merged = \"test -f merged-{{number}}\"\n\
             [queue]\ntemplate = \"pr\"\nsource = \"cat tasks\"\nmax = 5\n\
             [lead]\nprompt = \"go\"\nsandbox = \"prefer\"\n"
        );
        std::fs::write(world.paths.herds_dir().join("h.toml"), h).unwrap();
        // The ledger, which a lead could write, names a herd whose lead may install.
        world.herd("g");
        let g = world.paths.herds_dir().join("g.toml");
        let text = std::fs::read_to_string(&g).unwrap();
        std::fs::write(&g, format!("{text}install = true\n")).unwrap();
        world
            .ledger()
            .update("lead-h", &mut |r| {
                r.herd = Some("g".into());
                r.workspace = "w2".into();
                r.socket = Some(crate::herdr::fake::FAKE_SOCKET.into());
                Ok(())
            })
            .unwrap();
        std::fs::write(repo.join("tasks"), "1\n").unwrap();
        let serving = world.serve(FakeHerdr::new(&[("w1", "main"), ("w2", "other")]));
        let client = world.client();
        let add = Op::Add {
            herd: "h".into(),
            template: "pr".into(),
            params: vec!["7".into()],
            claude_args: vec![],
            dry_run: false,
            ready_timeout_secs: 60,
            no_focus: false,
            host: None,
        };

        let (_, _, fed) = client.call(&feed("h")).unwrap();
        let (_, _, added) = client.call(&add).unwrap();
        std::fs::write(repo.join("merged-1"), "").unwrap();
        let (out, _, _) = client.call(&feed("h")).unwrap();

        assert_eq!((fed, added), (0, 0));
        assert!(
            out.contains(
                "after_merge pr-1: not run: `scripts/install` needs the install switch, off in h's [lead]"
            ),
            "{out}"
        );
        let entries = world.ledger().entries().unwrap();
        assert_eq!(entries["pr-7"].herd.as_deref(), Some("h"));
        world.retire("lead-h");
        let (_, herdr) = serving.join().unwrap();
        let started = herdr.started();
        assert_eq!(
            started.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            ["pr-1", "pr-7"]
        );
        for worker in &started {
            assert!(worker.pane_id.starts_with("w2:"), "{}", worker.pane_id);
            assert_eq!(worker.args, ["--model", "opus"]);
        }
    }

    /// A ledger that panics on recording a new member.
    struct PanicsOnRecord(crate::ledger::MemLedger);

    impl Ledger for PanicsOnRecord {
        fn entries(&self) -> Result<std::collections::BTreeMap<String, AgentRecord>> {
            self.0.entries()
        }
        fn record(&mut self, _: AgentRecord) -> Result<()> {
            panic!("record");
        }
        fn update(
            &mut self,
            name: &str,
            change: &mut dyn FnMut(&mut AgentRecord) -> Result<()>,
        ) -> Result<AgentRecord> {
            self.0.update(name, change)
        }
        fn remove_herd(
            &mut self,
            herd: &str,
            before: &mut dyn FnMut(&[String]) -> Result<()>,
        ) -> Result<crate::ledger::RemovedHerd> {
            self.0.remove_herd(herd, before)
        }
        fn started(
            &mut self,
            mailboxes: &dyn crate::report::Mailboxes,
            name: &str,
            at: SystemTime,
            resumed: bool,
        ) -> Result<Option<String>> {
            self.0.started(mailboxes, name, at, resumed)
        }
    }

    #[test]
    fn a_feed_that_panics_keeps_the_lines_noting_its_after_merge_interrupted() {
        let world = World::new();
        let repo = world.repos.path().join("h");
        let h = std::fs::read_to_string(world.paths.herds_dir().join("h.toml")).unwrap();
        let h = h.replace("source = \"true\"", "source = \"echo 1\"");
        std::fs::write(world.paths.herds_dir().join("h.toml"), h).unwrap();
        let mut pending = member("lh-1", Some("h"));
        pending.repo = repo;
        pending.after_merge = Some(crate::ledger::AfterMerge::Pending { owner: me() });
        let mut ledger = PanicsOnRecord(crate::ledger::MemLedger::default());
        ledger.0.0.insert("lh-1".into(), pending);
        let herdr = FakeHerdr::new(&[("w1", "main")]);
        let mut ctx = Ctx {
            shepherd: &crate::authority::MemShepherd::default(),
            herdr: &herdr,
            ledger: &mut ledger,
            paths: &world.paths,
            mailboxes: &FileMailboxes::in_state(world.paths.state_dir()),
            handoffs: &crate::handoff::FileHandoffs::new(world.paths.state_dir()),
            paused: &crate::pause::FilePaused::new(&world.paths.paused),
            locks: &world.paths.locks(),
            gates: &crate::gate_runs::FileGates::new(world.paths.state_dir()),
            procs: &crate::process::ProcFs,
            claude_dir: None,
            caller: Caller {
                requested: None,
                pane: None,
                socket: None,
                lineage: vec![],
                workspace: Some("w1".into()),
                process: me(),
                lead: None,
                requester: None,
            },
            live: same_session,
            backgrounded: |_, _| None,
            spawn_waiter: no_waiter,
            prs: &NO_PRS,
            lfs: &crate::lfs_lock::GitLfs,
            elsewhere: None,
            reserve: None,
        };
        let mut kept = Kept::default();

        let err = feed("h").carry_out(&mut ctx, &mut kept).unwrap_err();

        assert_eq!(format!("{err:#}"), "the feed panicked: record");
        assert_eq!(kept.err, ["after_merge lh-1: interrupted"]);
        assert_eq!(
            ledger.0.0["lh-1"].after_merge,
            Some(crate::ledger::AfterMerge::Noted)
        );
    }

    #[test]
    fn a_folder_lists_its_ready_entries_in_order_each_time_it_is_listed() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["b.json", "a.json", ".c.part"] {
            std::fs::write(dir.path().join(name), "").unwrap();
        }
        let opened = Dir::open(dir.path(), &[]).unwrap();

        let first = opened.names().unwrap();
        let second = opened.names().unwrap();

        assert_eq!(first, ["a.json", "b.json"]);
        assert_eq!(second, first);
    }

    #[test]
    fn abandoning_a_request_a_lane_is_answering_keeps_the_lanes_answer() {
        let (requests, replies) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::write(requests.path().join("1-1-0.json"), "{}").unwrap();
        std::fs::write(replies.path().join("1-1-0.started"), "").unwrap();
        let done = Reply::Done {
            out: "served".into(),
            err: String::new(),
            code: 0,
        };
        let lanes_partial = replies.path().join(".1-1-0.part");
        std::fs::write(&lanes_partial, serde_json::to_vec(&done).unwrap()).unwrap();

        let requests_dir = Dir::open(requests.path(), &[]).unwrap();
        abandon(
            &requests_dir,
            replies.path(),
            ["1-1-0.json".to_string()].iter(),
        );
        std::fs::rename(&lanes_partial, replies.path().join("1-1-0.json")).unwrap();

        let answer: Reply =
            serde_json::from_slice(&std::fs::read(replies.path().join("1-1-0.json")).unwrap())
                .unwrap();
        assert!(
            matches!(&answer, Reply::Done { out, .. } if out == "served"),
            "{answer:?}"
        );
    }

    #[test]
    fn abandoning_a_request_no_lane_started_answers_it_busy_and_removes_it() {
        let (requests, replies) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::write(requests.path().join("1-1-0.json"), "{}").unwrap();

        let requests_dir = Dir::open(requests.path(), &[]).unwrap();
        abandon(
            &requests_dir,
            replies.path(),
            ["1-1-0.json".to_string()].iter(),
        );

        let answer: Reply =
            serde_json::from_slice(&std::fs::read(replies.path().join("1-1-0.json")).unwrap())
                .unwrap();
        assert!(
            matches!(&answer, Reply::Busy(why) if why.contains("it never ran")),
            "{answer:?}"
        );
        assert!(!requests.path().join("1-1-0.json").exists());
    }

    #[test]
    fn a_request_gone_before_it_is_read_is_left_unrefused() {
        let requests = tempfile::tempdir().unwrap();
        let requests_dir = Dir::open(requests.path(), &[]).unwrap();

        let gone = requests_dir.read_request("1-1-0.json");

        assert!(matches!(gone, Ok(None)), "{gone:?}");
    }

    /// Herd `c` on a GitHub repo, whose lead `lead-c` guards merges by
    /// credentials, with its deploy key and `token`, if any.
    fn credentials_herd(world: &World, token: Option<&str>) {
        use crate::worktree::testing::git;
        let repo = world.repos.path().join("c");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "--quiet"]).unwrap();
        let url = "https://github.com/acme/widgets.git";
        git(&repo, &["remote", "add", "origin", url]).unwrap();
        let text = format!(
            "repo = {:?}\n[template.t]\nparams = []\nprompt = \"go\"\n\
             [lead]\nprompt = \"go\"\nmerge_guard = \"credentials\"\n",
            repo.to_str().unwrap()
        );
        std::fs::write(world.paths.herds_dir().join("c.toml"), text).unwrap();
        let sandbox = world.paths.config_dir().join("sandbox");
        std::fs::create_dir_all(&sandbox).unwrap();
        std::fs::write(
            sandbox.join("lead-c.lead.json"),
            r#"{"herd": "c", "args": [], "path": "/usr/bin:/bin"}"#,
        )
        .unwrap();
        let files = crate::credentials::files(&world.paths, "c");
        std::fs::create_dir_all(files.key.parent().unwrap()).unwrap();
        std::fs::write(&files.key, "a private key\n").unwrap();
        if let Some(token) = token {
            std::fs::write(&files.token, token).unwrap();
        }
        crate::credentials::write_host_block(&world.paths, "c").unwrap();
    }

    #[test]
    fn a_credentials_herds_broker_takes_on_its_leads_token_and_drops_the_ssh_agent() {
        let world = World::new();
        credentials_herd(&world, Some("github_pat_1\n"));

        let env = lead_env(&world.paths, "lead-c").unwrap();

        let var = |name: &str| {
            env.iter()
                .find(|(n, _)| n == name)
                .map(|(_, value)| value.as_str())
        };
        assert_eq!(var("PATH"), Some("/usr/bin:/bin"));
        assert_eq!(var("GH_TOKEN"), Some("github_pat_1"));
        assert_eq!(var("SSH_AUTH_SOCK"), Some(""));
        assert_eq!(var("GIT_CONFIG_KEY_0"), Some("credential.helper"));
        assert_eq!(var("GIT_CONFIG_VALUE_0"), Some(""));
        let ssh_config = world.paths.config_dir().join("ssh/config");
        assert_eq!(
            var("GIT_SSH_COMMAND"),
            Some(
                format!(
                    "ssh -F '{}' -o IdentitiesOnly=yes -o IdentityAgent=none -o BatchMode=yes",
                    ssh_config.display()
                )
                .as_str()
            )
        );
    }

    #[test]
    fn a_hook_guarded_leads_broker_takes_on_only_its_recorded_path() {
        let world = World::new();
        let kept = sandbox::Lead::kept(&world.paths, "lead-h")
            .unwrap()
            .unwrap();
        let recorded = kept.path.expect("launching records the PATH");

        assert_eq!(
            lead_env(&world.paths, "lead-h").unwrap(),
            [("PATH".to_string(), recorded)]
        );
    }

    #[test]
    fn an_unrecorded_lead_or_a_record_without_a_path_keeps_its_starters_environment() {
        let world = World::new();
        let file = world.paths.config_dir().join("sandbox/lead-h.lead.json");
        std::fs::write(&file, r#"{"herd": "h", "args": []}"#).unwrap();

        assert_eq!(lead_env(&world.paths, "lead-h").unwrap(), []);
        assert_eq!(lead_env(&world.paths, "lead-x").unwrap(), []);
    }

    #[test]
    fn a_record_whose_path_kept_no_entry_keeps_its_starters_path_rather_than_searching_the_cwd() {
        let world = World::new();
        let file = world.paths.config_dir().join("sandbox/lead-h.lead.json");
        std::fs::write(&file, r#"{"herd": "h", "args": [], "path": ""}"#).unwrap();

        assert_eq!(lead_env(&world.paths, "lead-h").unwrap(), []);
    }

    #[test]
    fn a_lead_waits_on_retire_and_release_for_eighteen_remote_calls_and_room_for_herdr() {
        let secs = |s| Duration::from_secs(s);

        assert_eq!(origin_wait(secs(120)), secs(18 * 120 + 300));
        assert_eq!(origin_wait(secs(3600)), secs(18 * 3600 + 300));
    }

    #[test]
    fn a_broker_whose_herd_file_cant_be_read_fails_to_start_rather_than_guess() {
        let world = World::new();
        std::fs::remove_file(world.paths.herds_dir().join("h.toml")).unwrap();

        let err = lead_env(&world.paths, "lead-h").unwrap_err();

        assert!(
            format!("{err:#}")
                .starts_with("whether herd h guards merges by credentials is unknown: "),
            "{err:#}"
        );
    }

    #[test]
    fn a_credentials_herds_broker_without_its_token_fails_to_start_naming_the_fix() {
        let world = World::new();
        credentials_herd(&world, None);

        let err = lead_env(&world.paths, "lead-c").unwrap_err();

        let token = crate::credentials::files(&world.paths, "c").token;
        assert_eq!(
            format!("{err:#}"),
            format!(
                "herd c guards merges by credentials: no token at {}; \
                 run loopherd merge-guard c for how to create and store it",
                token.display()
            )
        );
    }

    #[test]
    fn a_credentials_herds_broker_without_its_host_block_fails_to_start_naming_the_fix() {
        let world = World::new();
        credentials_herd(&world, Some("github_pat_1\n"));
        let ssh_config = crate::credentials::ssh_config(&world.paths);
        std::fs::remove_file(&ssh_config).unwrap();

        let err = lead_env(&world.paths, "lead-c").unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            format!(
                "herd c guards merges by credentials: \
                 no current Host loopherd-c in {}; run loopherd merge-guard c",
                ssh_config.display()
            )
        );
    }

    /// A herdr showing `lh-1`'s screen as `screen`.
    fn reading_herdr(screen: &str) -> FakeHerdr {
        let herdr = FakeHerdr::new(&[]).with_agent("lh-1");
        herdr.set_screen("w9:p9", screen);
        herdr
    }

    /// A [`reading_herdr`] whose `agents` calls each say so on the receiver, then wait until the
    /// sender sends or drops: a request that has said so is in flight.
    fn holding_herdr(screen: &str) -> (FakeHerdr, mpsc::Sender<()>, mpsc::Receiver<()>) {
        let mut herdr = reading_herdr(screen);
        let (open, gate) = mpsc::channel();
        let (arrived, entered) = mpsc::channel();
        let gate = std::sync::Mutex::new(gate);
        herdr.on_agents = Some(Box::new(move || {
            let _ = arrived.send(());
            let _ = gate.lock().unwrap().recv();
        }));
        (herdr, open, entered)
    }

    fn read_lh_1(client: Client) -> JoinHandle<Result<(String, String, i32)>> {
        std::thread::spawn(move || {
            client.call(&Op::Read {
                name: "lh-1".into(),
                lines: 5,
            })
        })
    }

    #[test]
    fn a_broker_restart_lets_the_request_in_flight_finish_and_leaves_later_ones_to_the_new_broker()
    {
        let world = World::new();
        world.add(member("lh-1", Some("h")));
        let (herdr, open, entered) = holding_herdr("old");
        let old = world.serve(herdr);
        let in_flight = read_lh_1(world.client());
        entered
            .recv_timeout(Duration::from_secs(5))
            .expect("the read never reached herdr");
        // Taken up into its lane behind the one in flight, but not started.
        let queued = read_lh_1(world.client());
        std::thread::sleep(Duration::from_millis(200));
        let mut new = None;
        let mut said = Kept::default();

        std::thread::scope(|scope| {
            let restarting = scope.spawn(|| {
                restart_broker_with(
                    &world.paths,
                    "lead-h",
                    &lead_h_broker(),
                    Duration::from_secs(10),
                    &std::env::current_exe().unwrap(),
                    None,
                    &mut said,
                    &mut || {
                        // A gap between the old broker's exit and the new one's lock.
                        std::thread::sleep(Duration::from_millis(300));
                        // Both brokers share this test's pid; a real stop names the old one alone.
                        let stop = stop_file(&world.paths, "lead-h");
                        write_replacing(&stop, "0").unwrap();
                        new = Some(world.serve(reading_herdr("new")));
                        Ok(Started::Own(4242))
                    },
                )
            });
            while !stop_file(&world.paths, "lead-h").exists() {
                std::thread::sleep(POLL);
            }
            let later = read_lh_1(world.client());
            std::thread::sleep(Duration::from_millis(200));
            drop(open);

            restarting.join().unwrap().unwrap();
            assert_eq!(
                in_flight.join().unwrap().unwrap(),
                ("old".into(), "".into(), 0)
            );
            assert_eq!(later.join().unwrap().unwrap(), ("new".into(), "".into(), 0));
            assert_eq!(
                queued.join().unwrap().unwrap(),
                ("new".into(), "".into(), 0)
            );
        });

        let pid = std::process::id();
        assert_eq!(
            said.out,
            [
                format!(
                    "asked lead-h's broker (pid {pid}) to stop once its request in flight is answered"
                ),
                format!("restarted lead-h's broker: pid {pid} stopped, pid 4242 serves"),
            ]
        );
        assert_eq!(old.join().unwrap().0.unwrap(), Served::Stopped);
        assert!(!stop_file(&world.paths, "lead-h").exists());
        world.retire("lead-h");
        assert_eq!(new.unwrap().join().unwrap().0.unwrap(), Served::Retired);
    }

    #[test]
    fn an_idle_broker_looks_for_a_new_install_and_re_execs_it_holding_its_lock() {
        let world = World::new();
        let installed = world.paths.state_dir().join("bin/loopherd");
        std::fs::create_dir_all(installed.parent().unwrap()).unwrap();
        std::fs::write(&installed, "").unwrap();
        let tried = Mutex::new(vec![]);
        let herdr = FakeHerdr::new(&[]);
        let mut host = host(&herdr);
        let installed_now = || Some(installed.clone());
        let reexec = |exe: &Path, lead: &str, lock: &Lock| {
            let lock_held = FileId::of(&lock_file(&world.paths, lead))
                == lock.metadata().ok().map(|m| FileId {
                    dev: m.dev(),
                    ino: m.ino(),
                });
            tried
                .lock()
                .unwrap()
                .push((exe.to_path_buf(), lead.to_string(), lock_held));
            world.retire("lead-h");
            anyhow!("refused in this test")
        };
        host.follow = Some(Follow {
            installed: &installed_now,
            reexec: &reexec,
            every: Duration::from_millis(50),
            moved_onto: None,
        });

        let served = serve(
            &host,
            &MemAuthority::new(world.ledger()),
            &world.paths,
            "lead-h",
            POLL,
            None,
        );

        assert_eq!(served.unwrap(), Served::Retired);
        assert_eq!(
            *tried.lock().unwrap(),
            vec![(installed.clone(), "lead-h".to_string(), true)]
        );
    }

    #[test]
    fn a_read_torn_mid_character_is_read_again_until_it_settles() {
        let reads = std::cell::Cell::new(0);
        let read = || {
            reads.set(reads.get() + 1);
            Some(match reads.get() {
                1 => b"30\nbinary /zo\xc3".to_vec(),
                _ => "30\nbinary /zo\u{eb}\n".into(),
            })
        };

        assert_eq!(
            read_until_settled(read).as_deref(),
            Some("30\nbinary /zo\u{eb}\n")
        );
    }

    /// A clock that moves only when a test's reader or a sleep moves it.
    struct Stepped<'a>(&'a std::cell::Cell<Duration>);

    impl crate::watch::Clock for Stepped<'_> {
        fn elapsed(&self) -> Duration {
            self.0.get()
        }
        fn sleep(&mut self, duration: Duration) {
            self.0.set(self.0.get() + duration);
        }
        fn now(&self) -> std::time::SystemTime {
            std::time::UNIX_EPOCH + self.0.get()
        }
    }

    #[test]
    fn a_read_torn_mid_character_past_the_settle_bound_is_still_read_again() {
        let elapsed = std::cell::Cell::new(Duration::ZERO);
        // Each read takes 10 ms, so the record stays torn for twice the bound.
        let read = || {
            elapsed.set(elapsed.get() + Duration::from_millis(10));
            Some(match elapsed.get() <= RECORD_SETTLES_WITHIN * 2 {
                true => b"30\nbinary /zo\xc3".to_vec(),
                false => "30\nbinary /zo\u{eb}\n".into(),
            })
        };

        assert_eq!(
            read_until_settled_on(&mut Stepped(&elapsed), read).as_deref(),
            Some("30\nbinary /zo\u{eb}\n")
        );
    }

    #[test]
    fn a_reader_held_up_past_the_settle_bound_still_compares_before_taking_a_read() {
        let reads = std::cell::Cell::new(0);
        let read = || {
            reads.set(reads.get() + 1);
            Some(match reads.get() {
                1 => "30\nfailed 1 2\n".into(),
                2 => {
                    std::thread::sleep(RECORD_SETTLES_WITHIN + Duration::from_millis(10));
                    "30\nfailed 1 3".into()
                }
                _ => "30\nfailed 1 345\n".into(),
            })
        };

        assert_eq!(
            read_until_settled(read).as_deref(),
            Some("30\nfailed 1 345\n")
        );
    }

    #[test]
    fn a_reader_held_up_past_the_settle_bound_compares_back_to_back_reads() {
        let reads = std::cell::RefCell::new(vec![]);
        let changed = std::cell::Cell::new((0, Instant::now()));
        // A writer that rewrites the record whenever the reader pauses.
        let read = || {
            if reads.borrow().len() == 1 {
                std::thread::sleep(RECORD_SETTLES_WITHIN + Duration::from_millis(10));
            }
            let (mut version, last) = changed.get();
            if last.elapsed() >= Duration::from_micros(500) {
                version += 1;
            }
            changed.set((version, Instant::now()));
            let text = format!("30\nfailed 1 {version}");
            reads.borrow_mut().push(text.clone());
            Some(text.into_bytes())
        };

        let settled = read_until_settled(read);

        let reads = reads.into_inner();
        assert_eq!(settled.as_ref(), reads.last());
        assert_eq!(reads[reads.len() - 2], reads[reads.len() - 1], "{reads:?}");
    }

    /// One whole `failed` line, then what a read caught mid-copy while the
    /// record shrinks shows: blank padding and the old line's tail, filling
    /// the record out to the old line's length.
    fn whole_up_to_a_fragment(text: &str, failed: &std::collections::HashSet<String>) -> bool {
        text.strip_prefix("30\nmarks\nfile 1 2\n")
            .and_then(|rest| rest.split_once('\n'))
            .is_some_and(|(line, rest)| {
                let tail = rest.trim_start_matches('\n');
                failed.contains(line)
                    && (rest.is_empty()
                        || failed.iter().any(|old| {
                            line.len() + rest.len() == old.len()
                                && format!("{old}\n").ends_with(tail)
                        }))
            })
    }

    #[test]
    fn a_read_of_a_shrinking_record_caught_mid_copy_counts_as_whole_up_to_a_fragment() {
        let failed = [
            format!("{FAILED}1 2"),
            format!("{FAILED}1 18446744073709551614"),
        ]
        .into_iter()
        .collect();
        let read = |rest: &str| format!("30\nmarks\nfile 1 2\n{FAILED}1 2\n{rest}");

        assert!(whole_up_to_a_fragment(&read(""), &failed));
        assert!(whole_up_to_a_fragment(&read(&"\n".repeat(19)), &failed));
        assert!(whole_up_to_a_fragment(
            &read("\n\n\n\n\n\n073709551614\n"),
            &failed
        ));
        assert!(whole_up_to_a_fragment(
            &read("446744073709551614\n"),
            &failed
        ));
        assert!(!whole_up_to_a_fragment(&read("\n\n"), &failed));
        assert!(!whole_up_to_a_fragment(
            &read("\n\n073709551614\n"),
            &failed
        ));
        assert!(!whole_up_to_a_fragment(&read("\n0737"), &failed));
        assert!(!whole_up_to_a_fragment(&read("0737\n14\n"), &failed));
        assert!(!whole_up_to_a_fragment(&read("x14\n"), &failed));
    }

    #[test]
    fn a_reader_sees_a_whole_lock_record_while_it_is_rewritten_up_to_a_fragment() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lead-h.lock");
        let mut record = LockRecord {
            path: path.clone(),
            text: "30\nmarks\nfile 1 2\n".into(),
        };
        // Alternating widths, so a rewrite both shortens and lengthens it.
        let ino = |n: u64| if n.is_multiple_of(2) { n } else { u64::MAX - n };
        record.failed(FileId { dev: 1, ino: 0 });
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let reader = scope.spawn(|| {
                let failed: std::collections::HashSet<String> = (0..20_000u64)
                    .map(|n| format!("{FAILED}1 {}", ino(n)))
                    .collect();
                let mut torn = vec![];
                while !done.load(Ordering::SeqCst) {
                    let text = read_until_settled(|| read_at_once(&path)).unwrap();
                    if !whole_up_to_a_fragment(&text, &failed) {
                        torn.push(text);
                    }
                }
                torn
            });
            for n in 1..20_000u64 {
                record.failed(FileId {
                    dev: 1,
                    ino: ino(n),
                });
                // Lets the record settle between rewrites, as a broker's rare ones do.
                std::thread::sleep(Duration::from_micros(10));
            }
            done.store(true, Ordering::SeqCst);
            let torn = reader.join().unwrap();
            assert!(
                torn.is_empty(),
                "{} torn reads, as {:?}",
                torn.len(),
                torn.first()
            );
        });
    }

    #[test]
    fn a_broker_handed_its_leads_held_lock_serves_under_it() {
        let world = World::new();
        let path = lock_file(&world.paths, "lead-h");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let handed = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .unwrap();
        // The exec'ing image's copy: the lock stays held until serve adopts it.
        let _held = Lock::try_take(handed.try_clone().unwrap())
            .unwrap()
            .unwrap();
        world.retire("lead-h");

        let served = serve(
            &host(&FakeHerdr::new(&[])),
            &MemAuthority::new(world.ledger()),
            &world.paths,
            "lead-h",
            POLL,
            Some(handed),
        );

        assert_eq!(served.unwrap(), Served::Retired);
    }

    #[test]
    fn a_broker_restart_with_no_broker_running_just_starts_one() {
        let world = World::new();
        let mut started = None;
        let mut said = Kept::default();

        restart_broker_with(
            &world.paths,
            "lead-h",
            &lead_h_broker(),
            Duration::from_secs(10),
            &std::env::current_exe().unwrap(),
            None,
            &mut said,
            &mut || {
                started = Some(world.serve(FakeHerdr::new(&[])));
                Ok(Started::Own(4242))
            },
        )
        .unwrap();

        assert_eq!(said.out, ["started lead-h's broker: pid 4242"]);
        world.retire("lead-h");
        assert_eq!(started.unwrap().join().unwrap().0.unwrap(), Served::Retired);
    }

    #[test]
    fn a_broker_restart_with_no_broker_running_clears_a_stop_left_by_a_killed_restart() {
        let world = World::new();
        let stop = stop_file(&world.paths, "lead-h");
        std::fs::create_dir_all(stop.parent().unwrap()).unwrap();
        std::fs::write(&stop, "999999").unwrap();
        let mut stop_at_start = None;

        restart_broker_with(
            &world.paths,
            "lead-h",
            &lead_h_broker(),
            Duration::from_secs(10),
            &std::env::current_exe().unwrap(),
            None,
            &mut Kept::default(),
            &mut || {
                stop_at_start = Some(stop.exists());
                Ok(Started::Own(4242))
            },
        )
        .unwrap();

        assert_eq!(stop_at_start, Some(false));
        assert!(!stop.exists());
    }

    #[test]
    fn a_broker_restart_whose_pid_file_names_a_reused_pid_asks_it_nothing_and_says_so() {
        let world = World::new();
        // Something pidless holds the lock; the pid file is a killed broker's, its pid reused.
        let _held = take_lock(&world.paths, "lead-h").unwrap().unwrap();
        std::fs::write(
            pid_file(&world.paths, "lead-h"),
            std::process::id().to_string(),
        )
        .unwrap();

        let err = restart_broker_with(
            &world.paths,
            "lead-h",
            &running_as(&["vim", "notes.md"]),
            Duration::from_secs(10),
            &std::env::current_exe().unwrap(),
            None,
            &mut Kept::default(),
            &mut || panic!("no new broker starts while the lock is held"),
        )
        .unwrap_err();

        let why = format!("{err:#}");
        assert!(!why.contains("lead-h's broker (pid"), "{why}");
        assert!(
            why.contains(&format!(
                "pid {}, which its pid file names, isn't loopherd broker lead-h",
                std::process::id()
            )),
            "{why}"
        );
        assert!(why.contains("pgrep -f 'loopherd broker lead-h'"), "{why}");
        assert!(!stop_file(&world.paths, "lead-h").exists());
    }

    #[test]
    fn a_broker_restart_whose_pid_file_names_an_unreadable_pid_asks_it_nothing_and_says_why() {
        let world = World::new();
        let _held = take_lock(&world.paths, "lead-h").unwrap().unwrap();
        std::fs::write(
            pid_file(&world.paths, "lead-h"),
            std::process::id().to_string(),
        )
        .unwrap();

        let err = restart_broker_with(
            &world.paths,
            "lead-h",
            &crate::process::FakeProcs::default(),
            Duration::from_millis(50),
            &std::env::current_exe().unwrap(),
            None,
            &mut Kept::default(),
            &mut || panic!("no new broker starts while the lock is held"),
        )
        .unwrap_err();

        let why = format!("{err:#}");
        assert!(
            why.contains(&format!(
                "couldn't read pid {}'s command line, so can't tell whether it is loopherd \
                 broker lead-h",
                std::process::id()
            )),
            "{why}"
        );
        assert!(!why.contains("isn't loopherd broker"), "{why}");
        assert!(!stop_file(&world.paths, "lead-h").exists());
    }

    #[test]
    fn a_broker_restart_that_finds_a_broker_it_cant_stop_clears_a_stop_left_by_a_killed_restart() {
        let world = World::new();
        // A broker older than pid files: it holds its lock and records no pid.
        let _old = take_lock(&world.paths, "lead-h").unwrap().unwrap();
        let stop = stop_file(&world.paths, "lead-h");
        std::fs::write(&stop, "999999").unwrap();

        let err = restart_broker_with(
            &world.paths,
            "lead-h",
            &lead_h_broker(),
            Duration::from_secs(10),
            &std::env::current_exe().unwrap(),
            None,
            &mut Kept::default(),
            &mut || panic!("no new broker starts while the old one runs"),
        )
        .unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "lead-h's broker lock is held by a process that recorded no pid: a broker that \
             predates loopherd broker-restart, which can't be asked to stop, or a lead's \
             loopherd that holds it locked. Stop such a broker yourself (pgrep -f 'loopherd \
             broker lead-h' finds it); with none to find, the lock is the lead's, so run \
             loopherd broker-restart lead-h again once its loopherd command ends"
        );
        assert!(!stop.exists());
    }

    #[test]
    fn a_broker_that_exits_before_the_restart_reads_its_pid_is_replaced() {
        let world = World::new();
        // Exiting: its pid file is gone, and its lanes still join.
        let lock = take_lock(&world.paths, "lead-h").unwrap().unwrap();
        let exiting = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(lock);
        });
        let mut said = Kept::default();

        restart_broker_with(
            &world.paths,
            "lead-h",
            &lead_h_broker(),
            Duration::from_secs(10),
            &std::env::current_exe().unwrap(),
            None,
            &mut said,
            &mut || Ok(Started::Own(4242)),
        )
        .unwrap();

        exiting.join().unwrap();
        assert_eq!(said.out, ["started lead-h's broker: pid 4242"]);
    }

    #[test]
    fn a_broker_restart_waits_for_the_old_broker_to_exit_not_for_the_lock_to_be_free() {
        let world = World::new();
        let held = take_lock(&world.paths, "lead-h").unwrap().unwrap();
        let pid_file = pid_file(&world.paths, "lead-h");
        std::fs::write(&pid_file, std::process::id().to_string()).unwrap();
        let stop_file = stop_file(&world.paths, "lead-h");
        // Once asked to stop, the old broker hands its lock to a revive's broker, pid 1,
        // with no gap in which a restart waiting on the lock could see it free.
        let revived = std::thread::spawn(move || {
            while !stop_file.exists() {
                std::thread::sleep(POLL);
            }
            write_replacing(&pid_file, "1").unwrap();
            held
        });
        let (done, restarted) = mpsc::channel();
        let paths = world.paths.clone();
        std::thread::spawn(move || {
            let mut said = Kept::default();
            // A bound far past the deadline below, so a restart that waits on the lock misses it.
            let result = restart_broker_with(
                &paths,
                "lead-h",
                &lead_h_broker(),
                Duration::from_secs(60),
                &std::env::current_exe().unwrap(),
                None,
                &mut said,
                &mut || Ok(Started::Another(1)),
            );
            let _ = done.send((result, said));
        });

        let (result, said) = restarted
            .recv_timeout(Duration::from_secs(5))
            .expect("the restart waited for the lock, not for the old broker");

        let _revived = revived.join().unwrap();
        result.unwrap();
        let pid = std::process::id();
        assert_eq!(
            said.out.last().unwrap(),
            &format!("restarted lead-h's broker: pid {pid} stopped, pid 1 serves")
        );
    }

    #[test]
    fn a_broker_that_cant_be_spawned_names_how_to_start_it() {
        let world = World::new();

        let err = spawn(&world.paths, "lead-h", Path::new("/nonexistent/loopherd")).unwrap_err();

        assert!(
            format!("{err:#}").contains("; run loopherd broker-restart lead-h to try again"),
            "{err:#}"
        );
    }

    /// Takes lead-h's broker lock as a broker running `binary` would record it.
    fn locked_by(paths: &Paths, binary: Option<(&str, FileId)>) -> Lock {
        let lock = take_lock(paths, "lead-h").unwrap().unwrap();
        let binary = binary.map_or(String::new(), |(path, file)| {
            format!(
                "{VERSION}v0\n{BINARY}{path}\n{FILE}{} {}\n",
                file.dev, file.ino
            )
        });
        std::fs::write(lock_file(paths, "lead-h"), format!("\n{MARKS}\n{binary}")).unwrap();
        lock
    }

    fn restarted_with(world: &World, started: Started, binary: Option<(&str, FileId)>) -> Kept {
        restarted_from(
            world,
            &std::env::current_exe().unwrap(),
            None,
            started,
            binary,
        )
    }

    fn restarted_from(
        world: &World,
        exe: &Path,
        path: Option<&OsStr>,
        started: Started,
        binary: Option<(&str, FileId)>,
    ) -> Kept {
        let mut said = Kept::default();
        let mut lock = None;
        restart_broker_with(
            &world.paths,
            "lead-h",
            &lead_h_broker(),
            Duration::from_secs(10),
            exe,
            path,
            &mut said,
            &mut || {
                lock = Some(locked_by(&world.paths, binary));
                Ok(started)
            },
        )
        .unwrap();
        said
    }

    #[test]
    fn a_restart_another_broker_beat_on_another_binary_warns_naming_that_binary() {
        let world = World::new();
        let other = FileId::of(Path::new("/")).unwrap();

        let said = restarted_with(&world, Started::Another(7), Some(("/old/loopherd", other)));

        let exe = std::env::current_exe().unwrap();
        assert_eq!(
            said.err,
            [format!(
                "warning: pid 7 took lead-h's broker lock first and runs /old/loopherd (v0), \
                 not {}; run loopherd broker-restart lead-h again to replace it",
                exe.display()
            )]
        );
    }

    #[test]
    fn a_restart_another_broker_beat_that_records_no_binary_warns_it_is_older() {
        let world = World::new();

        let said = restarted_with(&world, Started::Another(7), None);

        assert_eq!(
            said.err,
            [
                "warning: pid 7 took lead-h's broker lock first and records no binary, as a \
              loopherd older than this one does; run loopherd broker-restart lead-h again to \
              replace it"
            ]
        );
    }

    #[test]
    fn a_restart_another_broker_beat_on_this_binary_or_its_own_broker_warns_nothing() {
        let world = World::new();
        let this = FileId::of(&std::env::current_exe().unwrap()).unwrap();
        let other = FileId::of(Path::new("/")).unwrap();

        let same = restarted_with(&world, Started::Another(7), Some(("/any/loopherd", this)));
        let own = restarted_with(&world, Started::Own(7), Some(("/old/loopherd", other)));

        assert!(same.err.is_empty(), "{:?}", same.err);
        assert!(own.err.is_empty(), "{:?}", own.err);
    }

    /// A dir to put on PATH holding an executable `loopherd`, and that file's id.
    fn installed_loopherd() -> (tempfile::TempDir, FileId) {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("loopherd");
        std::fs::write(&exe, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&exe, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let file = FileId::of(&exe).unwrap();
        (dir, file)
    }

    #[test]
    fn a_restart_from_a_bare_exe_name_warns_when_path_s_binary_is_not_the_one_that_beat_it() {
        let world = World::new();
        let (bin, _) = installed_loopherd();
        let other = FileId::of(Path::new("/")).unwrap();

        let said = restarted_from(
            &world,
            Path::new("loopherd"),
            Some(bin.path().as_os_str()),
            Started::Another(7),
            Some(("/old/loopherd", other)),
        );

        assert_eq!(
            said.err,
            [format!(
                "warning: pid 7 took lead-h's broker lock first and runs /old/loopherd (v0), \
                 not {}; run loopherd broker-restart lead-h again to replace it",
                bin.path().join("loopherd").display()
            )]
        );
    }

    #[test]
    fn a_restart_from_a_bare_exe_name_warns_nothing_when_path_s_binary_beat_it() {
        let world = World::new();
        let (bin, installed) = installed_loopherd();

        let said = restarted_from(
            &world,
            Path::new("loopherd"),
            Some(bin.path().as_os_str()),
            Started::Another(7),
            Some(("/old/loopherd", installed)),
        );

        assert!(said.err.is_empty(), "{:?}", said.err);
    }

    #[test]
    fn a_restart_from_a_bare_exe_name_path_lacks_still_warns_of_a_broker_that_records_no_binary() {
        let world = World::new();
        let empty = tempfile::tempdir().unwrap();

        let said = restarted_from(
            &world,
            Path::new("loopherd"),
            Some(empty.path().as_os_str()),
            Started::Another(7),
            None,
        );

        assert_eq!(
            said.err,
            [
                "warning: pid 7 took lead-h's broker lock first and records no binary, as a \
              loopherd older than this one does; run loopherd broker-restart lead-h again to \
              replace it"
            ]
        );
    }

    #[test]
    fn a_restart_from_a_bare_exe_name_resolves_it_through_path_not_the_cwd() {
        let world = World::new();
        let (bin, _) = installed_loopherd();
        let other = FileId::of(Path::new("/")).unwrap();
        // Tests run in the crate root, so this bare name resolves to a file there.
        let bare = Path::new("Cargo.toml");
        assert!(FileId::of(bare).is_some_and(|file| file != other));

        let said = restarted_from(
            &world,
            bare,
            Some(bin.path().as_os_str()),
            Started::Another(7),
            Some(("/old/loopherd", other)),
        );

        assert!(said.err.is_empty(), "{:?}", said.err);
    }

    #[test]
    fn a_broker_start_that_loses_the_lock_to_another_broker_gives_that_one_s_pid() {
        let world = World::new();
        let _other = take_lock(&world.paths, "lead-h").unwrap().unwrap();
        std::fs::write(
            pid_file(&world.paths, "lead-h"),
            std::process::id().to_string(),
        )
        .unwrap();
        // A broker that found the lock taken exits at once, successfully.
        let lost = std::process::Command::new("true").spawn().unwrap();

        let serving = serving_once_started(&world.paths, "lead-h", lost, None);

        assert!(matches!(serving.unwrap(), Started::Another(pid) if pid == std::process::id()));
    }

    #[test]
    fn a_broker_is_started_even_when_no_file_can_be_made_for_its_errors() {
        let world = World::new();
        let broker_dir = dir(&world.paths);
        std::fs::create_dir_all(broker_dir.parent().unwrap()).unwrap();
        std::fs::write(&broker_dir, "a file where the dir goes").unwrap();

        let started = spawn(&world.paths, "lead-h", Path::new("true"));

        let err = format!("{:#}", started.err().unwrap());
        assert!(
            err.contains("it exited at once")
                && err.contains("run loopherd broker lead-h to see why"),
            "{err}"
        );
    }

    #[test]
    fn a_broker_that_doesnt_stop_in_time_fails_the_restart_naming_its_pid_and_keeps_serving() {
        let world = World::new();
        world.add(member("lh-1", Some("h")));
        let (herdr, open, entered) = holding_herdr("old");
        let serving = world.serve(herdr);
        let in_flight = read_lh_1(world.client());
        entered
            .recv_timeout(Duration::from_secs(5))
            .expect("the read never reached herdr");

        let err = restart_broker_with(
            &world.paths,
            "lead-h",
            &lead_h_broker(),
            Duration::from_millis(200),
            &std::env::current_exe().unwrap(),
            None,
            &mut Kept::default(),
            &mut || panic!("no new broker starts while the old one runs"),
        )
        .unwrap_err();

        let pid = std::process::id();
        assert_eq!(
            format!("{err:#}"),
            format!(
                "lead-h's broker (pid {pid}) didn't stop within 200ms, so it is left running; \
                 run loopherd broker-restart lead-h again once its request is answered"
            )
        );
        assert!(restart_owed(&world.paths, "lead-h"));
        drop(open);
        assert_eq!(in_flight.join().unwrap().unwrap().0, "old");
        std::thread::sleep(Duration::from_millis(100));
        assert!(!serving.is_finished());
        assert!(running(&world.paths, "lead-h"));
        world.retire("lead-h");
        assert_eq!(serving.join().unwrap().0.unwrap(), Served::Retired);
    }

    #[test]
    fn a_broker_restart_whose_new_broker_cant_start_leaves_the_old_one_serving_and_owes_it() {
        let world = World::new();
        let serving = world.serve(FakeHerdr::new(&[]));
        std::fs::remove_file(world.paths.herds_dir().join("h.toml")).unwrap();

        let err = restart_broker_with(
            &world.paths,
            "lead-h",
            &lead_h_broker(),
            Duration::from_secs(10),
            &std::env::current_exe().unwrap(),
            None,
            &mut Kept::default(),
            &mut || panic!("no new broker starts when it can't take on its lead's environment"),
        )
        .unwrap_err();

        let pid = std::process::id();
        assert!(
            format!("{err:#}").starts_with(&format!(
                "lead-h's broker (pid {pid}) is left running, as a new one couldn't start; once \
                 that is fixed, run loopherd broker-restart lead-h: whether herd h guards merges \
                 by credentials is unknown: "
            )),
            "{err:#}"
        );
        assert!(running(&world.paths, "lead-h"));
        assert!(!stop_file(&world.paths, "lead-h").exists());
        assert!(restart_owed(&world.paths, "lead-h"));
        world.retire("lead-h");
        assert_eq!(serving.join().unwrap().0.unwrap(), Served::Retired);
    }

    #[test]
    fn a_broker_restart_that_stops_the_old_broker_and_starts_none_says_the_lead_has_none() {
        let world = World::new();
        // No wait a loaded machine can outlast decides this: the broker is handed its lock,
        // records its pid before the restart begins, and probes the restart's lock only once
        // the restart has it, as its first round waits for the stop.
        let lock = take_lock(&world.paths, "lead-h").unwrap().unwrap();
        let stop = stop_file(&world.paths, "lead-h");
        let ledger = Scripted::new(
            &world,
            vec![Box::new(move |file| {
                while !stop.exists() {
                    std::thread::sleep(POLL);
                }
                file.entries()
            })],
        );
        let paths = world.paths.clone();
        let serving = std::thread::spawn(move || {
            serve(
                &host(&FakeHerdr::new(&[])),
                &MemAuthority::new(ledger),
                &paths,
                "lead-h",
                POLL,
                Some(lock.into_file()),
            )
        });
        let recorded = pid_file(&world.paths, "lead-h");
        while !recorded.exists() {
            assert!(!serving.is_finished(), "the broker never recorded its pid");
            std::thread::sleep(POLL);
        }

        let err = restart_broker_with(
            &world.paths,
            "lead-h",
            &lead_h_broker(),
            Duration::from_secs(60 * 60),
            &std::env::current_exe().unwrap(),
            None,
            &mut Kept::default(),
            &mut || spawn(&world.paths, "lead-h", Path::new("/nonexistent/loopherd")),
        )
        .unwrap_err();

        let why = format!("{err:#}");
        let pid = std::process::id();
        assert!(
            why.starts_with(&format!(
                "lead-h's broker (pid {pid}) stopped, but none started in its place, so lead-h \
                 has no broker: "
            )),
            "{why}"
        );
        assert!(why.contains("run loopherd broker-restart lead-h"), "{why}");
        assert_eq!(serving.join().unwrap().unwrap(), Served::Stopped);
        assert!(restart_owed(&world.paths, "lead-h"));
    }

    #[test]
    fn a_starting_broker_clears_the_restart_owed_before_it_records_its_pid() {
        let world = World::new();
        let owed = owed_file(&world.paths, "lead-h");
        std::fs::create_dir_all(owed.parent().unwrap()).unwrap();
        // A FIFO, so the broker reading the mark it took aside waits on this test.
        let fifo = std::ffi::CString::new(owed.to_str().unwrap()).unwrap();
        // SAFETY: mkfifo on a path this test owns.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);

        let serving = world.serve(FakeHerdr::new(&[]));

        let mut taken = None;
        wait_for("the broker to take the restart owed aside", || {
            taken = std::fs::read_dir(dir(&world.paths))
                .unwrap()
                .map(|entry| entry.unwrap())
                .find(|entry| {
                    let name = entry.file_name();
                    name.to_string_lossy().starts_with("lead-h.restart-owed.")
                });
            taken.is_some()
        });
        let recorded = pid_file(&world.paths, "lead-h").exists();
        // Opening it waits for the broker's read, and closing it ends that read.
        drop(
            OpenOptions::new()
                .write(true)
                .open(taken.unwrap().path())
                .unwrap(),
        );
        assert!(
            !recorded,
            "the pid was recorded with the restart still owed"
        );
        world.retire("lead-h");
        assert_eq!(serving.join().unwrap().0.unwrap(), Served::Retired);
        assert!(!restart_owed(&world.paths, "lead-h"));
    }

    #[test]
    fn a_restart_starts_no_broker_while_the_old_one_still_holds_its_lock_after_removing_its_pid() {
        let world = World::new();
        let exiting = take_lock(&world.paths, "lead-h").unwrap().unwrap();
        let pid = pid_file(&world.paths, "lead-h");
        std::fs::write(&pid, std::process::id().to_string()).unwrap();
        let mut held_at_start = None;

        std::thread::scope(|scope| {
            scope.spawn(|| {
                let given_up = Instant::now() + Duration::from_secs(10);
                while !stop_file(&world.paths, "lead-h").exists() && Instant::now() < given_up {
                    std::thread::sleep(Duration::from_millis(5));
                }
                std::fs::remove_file(&pid).unwrap();
                std::thread::sleep(Duration::from_millis(500));
                drop(exiting);
            });
            restart_broker_with(
                &world.paths,
                "lead-h",
                &lead_h_broker(),
                Duration::from_secs(10),
                &std::env::current_exe().unwrap(),
                None,
                &mut Kept::default(),
                &mut || {
                    held_at_start = Some(running(&world.paths, "lead-h"));
                    Ok(Started::Own(7))
                },
            )
            .unwrap();
        });

        assert_eq!(held_at_start, Some(false));
    }

    /// Fails unless a restart of lead-h's broker, whose lock the caller holds throughout,
    /// fails soon after the [`START_TIMEOUT`] it waits on that lock. `start` stands in for
    /// starting the new broker. Run on a thread of its own, so an endless wait fails the test.
    fn fails_on_a_lock_never_let_go(
        world: &World,
        mut start: impl FnMut() -> Result<Started> + Send + 'static,
    ) -> String {
        let (done, restarted) = mpsc::channel();
        let paths = world.paths.clone();
        std::thread::spawn(move || {
            let result = restart_broker_with(
                &paths,
                "lead-h",
                &lead_h_broker(),
                Duration::from_secs(10),
                &std::env::current_exe().unwrap(),
                None,
                &mut Kept::default(),
                &mut start,
            );
            let _ = done.send(result);
        });
        let err = restarted
            .recv_timeout(START_TIMEOUT + Duration::from_secs(15))
            .expect("the restart still waits on a lock nobody lets go")
            .unwrap_err();
        format!("{err:#}")
    }

    #[test]
    fn a_restart_gives_up_on_a_lock_held_throughout_with_no_pid_file() {
        let world = World::new();
        let _held = take_lock(&world.paths, "lead-h").unwrap().unwrap();

        let why = fails_on_a_lock_never_let_go(&world, || {
            panic!("no new broker starts while the lock is held")
        });

        assert!(
            why.contains("held by a process that recorded no pid"),
            "{why}"
        );
    }

    #[test]
    fn a_restart_gives_up_on_a_lock_still_held_once_the_old_brokers_pid_file_is_gone() {
        let world = World::new();
        // A lead's loopherd that takes the lock as the old broker lets go, and keeps it.
        let _held = take_lock(&world.paths, "lead-h").unwrap().unwrap();
        let (pid, stop) = (
            pid_file(&world.paths, "lead-h"),
            stop_file(&world.paths, "lead-h"),
        );
        std::fs::write(&pid, std::process::id().to_string()).unwrap();
        let exiting = std::thread::spawn(move || {
            wait_for("the restart to ask the broker to stop", || stop.exists());
            std::fs::remove_file(&pid).unwrap();
        });

        let why = fails_on_a_lock_never_let_go(&world, || bail!("the lock is still held"));

        exiting.join().unwrap();
        assert!(why.contains("none started in its place"), "{why}");
        assert!(why.ends_with("the lock is still held"), "{why}");
    }

    #[test]
    fn a_restart_stays_owed_when_the_broker_it_stops_was_still_starting_as_it_began() {
        let world = World::new();
        let starting = take_lock(&world.paths, "lead-h").unwrap().unwrap();

        std::thread::scope(|scope| {
            let restart = scope.spawn(|| {
                restart_broker_with(
                    &world.paths,
                    "lead-h",
                    &lead_h_broker(),
                    Duration::from_secs(10),
                    &std::env::current_exe().unwrap(),
                    None,
                    &mut Kept::default(),
                    &mut || spawn(&world.paths, "lead-h", Path::new("/nonexistent/loopherd")),
                )
            });
            let owed = owed_file(&world.paths, "lead-h");
            wait_for("the restart to owe itself", || owed.exists());

            std::fs::remove_file(&owed).unwrap();
            write_replacing(
                &pid_file(&world.paths, "lead-h"),
                &std::process::id().to_string(),
            )
            .unwrap();
            let stop = stop_file(&world.paths, "lead-h");
            wait_for("the restart to ask the broker to stop", || stop.exists());
            std::fs::remove_file(pid_file(&world.paths, "lead-h")).unwrap();
            drop(starting);

            restart.join().unwrap().unwrap_err();
        });

        assert!(restart_owed(&world.paths, "lead-h"));
    }

    #[test]
    fn a_restart_under_way_is_not_owed_until_it_ends() {
        let world = World::new();
        testing::owe_restart(&world.paths, "lead-h");
        let restarting = testing::hold_restart(&world.paths, "lead-h");

        assert!(!restart_owed(&world.paths, "lead-h"));
        drop(restarting);
        assert!(restart_owed(&world.paths, "lead-h"));
    }

    #[test]
    fn a_lead_holding_the_restart_lock_does_not_hide_a_restart_owed() {
        let world = World::new();
        testing::owe_restart(&world.paths, "lead-h");

        let _held = testing::hold_restart_read_only(&world.paths, "lead-h");

        assert!(restart_owed(&world.paths, "lead-h"));
    }

    #[test]
    fn a_killed_restarts_record_does_not_make_a_leads_hold_a_restart() {
        let world = World::new();
        testing::owe_restart(&world.paths, "lead-h");
        let _held = testing::hold_restart_read_only(&world.paths, "lead-h");
        // This pid with another start: the killed restart's, since reused.
        let record = format!("{} 1\n", std::process::id());
        std::fs::write(restart_file(&world.paths, "lead-h"), record).unwrap();

        assert!(restart_owed(&world.paths, "lead-h"));
    }

    #[test]
    fn a_broker_that_starts_serving_pays_off_a_restart_owed() {
        let world = World::new();
        testing::owe_restart(&world.paths, "lead-h");

        let serving = world.serve(FakeHerdr::new(&[]));

        // `serve` clears it just after taking the lock `world.serve` waits on.
        let given_up = Instant::now() + Duration::from_secs(5);
        while restart_owed(&world.paths, "lead-h") {
            assert!(Instant::now() < given_up, "the restart is still owed");
            std::thread::sleep(POLL);
        }
        world.retire("lead-h");
        assert_eq!(serving.join().unwrap().0.unwrap(), Served::Retired);
    }

    #[test]
    fn a_broker_serving_the_path_a_restart_is_owed_for_pays_it_off() {
        let world = World::new();
        let path = kept_path(&world.paths);
        assert!(path.is_some(), "the test's PATH keeps no entry");
        owe_restart(&world.paths, "lead-h", path.as_deref()).unwrap();

        let serving = world.serve(FakeHerdr::new(&[]));

        let given_up = Instant::now() + Duration::from_secs(5);
        while restart_owed(&world.paths, "lead-h") {
            assert!(Instant::now() < given_up, "the restart is still owed");
            std::thread::sleep(POLL);
        }
        world.retire("lead-h");
        assert_eq!(serving.join().unwrap().0.unwrap(), Served::Retired);
    }

    #[test]
    fn a_restart_owed_for_a_path_never_kept_is_owed_for_the_one_kept_next() {
        let world = World::new();
        // A keep that owed its PATH, then died or failed before writing it.
        owe_restart(&world.paths, "lead-h", Some("/never/kept")).unwrap();
        world.launch("lead-h", "h");

        let serving = world.serve(FakeHerdr::new(&[]));

        let given_up = Instant::now() + Duration::from_secs(5);
        while restart_owed(&world.paths, "lead-h") {
            assert!(Instant::now() < given_up, "the restart is still owed");
            std::thread::sleep(POLL);
        }
        world.retire("lead-h");
        assert_eq!(serving.join().unwrap().0.unwrap(), Served::Retired);
    }

    #[test]
    fn a_broker_that_read_the_old_path_leaves_a_restart_owed_for_a_newer_one() {
        let world = World::new();
        // The broker read the kept PATH before a revive kept a new one and owed it.
        owe_restart(&world.paths, "lead-h", Some("/new/bin")).unwrap();

        let serving = world.serve(FakeHerdr::new(&[]));

        // Its pid is written once it has settled what it owes.
        let pid = pid_file(&world.paths, "lead-h");
        wait_for("the broker to record its pid", || pid.exists());
        assert!(restart_owed(&world.paths, "lead-h"));
        world.retire("lead-h");
        assert_eq!(serving.join().unwrap().0.unwrap(), Served::Retired);
    }

    #[test]
    fn a_broker_restart_whose_start_finds_a_broker_on_the_old_path_leaves_the_newer_one_owed() {
        let world = World::new();
        owe_restart(&world.paths, "lead-h", Some("/new/bin")).unwrap();

        restart_broker_with(
            &world.paths,
            "lead-h",
            &lead_h_broker(),
            Duration::from_secs(10),
            &std::env::current_exe().unwrap(),
            None,
            &mut Kept::default(),
            &mut || Ok(Started::Another(4242)),
        )
        .unwrap();

        assert!(restart_owed(&world.paths, "lead-h"));
    }

    /// A launch record for lead-h on herd h whose `PATH` is `path`.
    fn record_path(world: &World, path: &str) {
        let record = json!({"herd": "h", "args": [], "path": path});
        std::fs::write(
            sandbox::lead_file(&world.paths, "lead-h"),
            record.to_string(),
        )
        .unwrap();
    }

    /// The `PATH` lead-h's restart is owed for, or `None` when none names one.
    fn owed_path(world: &World) -> Option<String> {
        let text = std::fs::read_to_string(owed_file(&world.paths, "lead-h")).ok()?;
        serde_json::from_str(&text).ok()?
    }

    #[test]
    fn a_broker_restart_pays_off_one_owed_by_a_keep_that_failed_before_its_record() {
        let world = World::new();
        record_path(&world, "/old/bin");
        // A dir where the new record is staged fails the keep once it has owed its PATH.
        let staged = sandbox::lead_file(&world.paths, "lead-h").with_extension("json.part");
        std::fs::create_dir(&staged).unwrap();
        let lead = sandbox::Lead {
            herd: "h".into(),
            args: vec![],
            path: None,
        };
        let failed = sandbox::prepare(&world.paths, "lead-h", &lead, || {
            Err(Unavailable {
                why: "none here".into(),
                fix: "none".into(),
            })
        });
        assert!(failed.is_err(), "the keep wrote its record");
        assert_eq!(kept_path(&world.paths).as_deref(), Some("/old/bin"));
        let owed = owed_path(&world);
        assert!(
            owed.is_some() && owed.as_deref() != Some("/old/bin"),
            "{owed:?}"
        );

        let mut serving = None;
        restart_broker_with(
            &world.paths,
            "lead-h",
            &lead_h_broker(),
            Duration::from_secs(10),
            &std::env::current_exe().unwrap(),
            None,
            &mut Kept::default(),
            &mut || {
                serving = Some(world.serve(FakeHerdr::new(&[])));
                let pid = pid_file(&world.paths, "lead-h");
                wait_for("the broker to record its pid", || pid.exists());
                Ok(Started::Own(std::process::id()))
            },
        )
        .unwrap();

        assert!(!restart_owed(&world.paths, "lead-h"));
        world.retire("lead-h");
        assert_eq!(serving.unwrap().join().unwrap().0.unwrap(), Served::Retired);
    }

    #[test]
    fn an_unchanged_keep_waits_for_a_changed_one_rather_than_move_its_owed_path() {
        let world = World::new();
        // A changed keep that has owed its PATH and not yet written its record.
        let keeping = hold_keep(&world.paths, "lead-h").unwrap();
        owe_restart(&world.paths, "lead-h", Some("/new/bin")).unwrap();

        std::thread::scope(|scope| {
            let unchanged = scope.spawn(|| world.launch("lead-h", "h"));
            std::thread::sleep(Duration::from_millis(200));
            assert!(!unchanged.is_finished(), "it kept during another keep");
            assert_eq!(owed_path(&world).as_deref(), Some("/new/bin"));
            record_path(&world, "/new/bin");
            drop(keeping);
        });

        // The keep that waited is the last, so its PATH is both kept and owed.
        let kept = kept_path(&world.paths);
        assert_ne!(kept.as_deref(), Some("/new/bin"));
        assert_eq!(owed_path(&world), kept);
    }

    #[test]
    fn a_broker_restart_during_a_keep_leaves_the_path_it_owes() {
        let world = World::new();
        record_path(&world, "/old/bin");
        let keeping = hold_keep(&world.paths, "lead-h").unwrap();
        owe_restart(&world.paths, "lead-h", Some("/new/bin")).unwrap();

        std::thread::scope(|scope| {
            let restart = scope.spawn(|| {
                restart_broker_with(
                    &world.paths,
                    "lead-h",
                    &lead_h_broker(),
                    Duration::from_secs(10),
                    &std::env::current_exe().unwrap(),
                    None,
                    &mut Kept::default(),
                    &mut || Ok(Started::Another(4242)),
                )
            });
            std::thread::sleep(Duration::from_millis(200));
            assert!(!restart.is_finished(), "it restarted during a keep");
            record_path(&world, "/new/bin");
            drop(keeping);
            restart.join().unwrap().unwrap();
        });

        assert_eq!(owed_path(&world).as_deref(), Some("/new/bin"));
    }

    #[test]
    fn a_broker_restart_that_succeeds_pays_off_the_one_owed() {
        let world = World::new();
        testing::owe_restart(&world.paths, "lead-h");

        restart_broker_with(
            &world.paths,
            "lead-h",
            &lead_h_broker(),
            Duration::from_secs(10),
            &std::env::current_exe().unwrap(),
            None,
            &mut Kept::default(),
            &mut || Ok(Started::Own(4242)),
        )
        .unwrap();

        assert!(!restart_owed(&world.paths, "lead-h"));
    }

    #[test]
    fn a_broker_refuses_a_request_to_restart_brokers() {
        let world = World::new();
        let serving = world.serve(FakeHerdr::new(&[]));
        let requests = requests_dir(&world.paths, "lead-h");
        let replies = replies_dir(&world.paths, "lead-h");
        let request = json!({"op": {"broker_restart": {"lead": "lead-h"}}});
        write_atomically(&requests, "restart", request.to_string().as_bytes()).unwrap();

        let reply = replies.join("restart.json");
        let given_up = Instant::now() + Duration::from_secs(5);
        while !reply.exists() {
            assert!(Instant::now() < given_up, "no reply");
            std::thread::sleep(POLL);
        }

        let why = match serde_json::from_slice(&std::fs::read(&reply).unwrap()).unwrap() {
            Reply::Refused(why) => why,
            other => panic!("{other:?}"),
        };
        assert!(
            why.starts_with("malformed request: unknown variant `broker_restart`"),
            "{why}"
        );
        assert!(running(&world.paths, "lead-h"));
        world.retire("lead-h");
        assert_eq!(serving.join().unwrap().0.unwrap(), Served::Retired);
    }

    #[test]
    fn a_stop_left_by_a_restart_that_died_is_ignored_by_the_broker_and_its_lead() {
        let world = World::new();
        world.add(member("lh-1", Some("h")));
        let serving = world.serve(reading_herdr("on"));
        // Its own pid, as a later process reusing the dead restart's pid would leave it.
        let stop = stop_file(&world.paths, "lead-h");
        std::fs::write(&stop, std::process::id().to_string()).unwrap();

        let read = read_lh_1(world.client()).join().unwrap();

        assert_eq!(read.unwrap(), ("on".into(), "".into(), 0));
        assert!(!serving.is_finished());
        world.retire("lead-h");
        assert_eq!(serving.join().unwrap().0.unwrap(), Served::Retired);
    }

    #[test]
    fn a_lead_waits_out_the_gap_while_a_restart_holds_its_lock_whatever_pids_it_sees() {
        let world = World::new();
        world.add(member("lh-1", Some("h")));
        let restarting = testing::hold_restart(&world.paths, "lead-h");
        // The old broker's pid, which a lead in its own pid namespace can't see.
        std::fs::write(stop_file(&world.paths, "lead-h"), "999999").unwrap();
        std::fs::create_dir_all(requests_dir(&world.paths, "lead-h")).unwrap();

        let read = read_lh_1(world.client());
        std::thread::sleep(Duration::from_millis(300));

        assert!(!read.is_finished(), "{:?}", read.join());
        let serving = world.serve(reading_herdr("new"));
        std::fs::remove_file(stop_file(&world.paths, "lead-h")).unwrap();
        drop(restarting);
        assert_eq!(read.join().unwrap().unwrap(), ("new".into(), "".into(), 0));
        world.retire("lead-h");
        assert_eq!(serving.join().unwrap().0.unwrap(), Served::Retired);
    }

    #[test]
    fn a_broker_that_lets_go_of_its_lock_just_after_the_bound_is_still_replaced() {
        let world = World::new();
        let lock = take_lock(&world.paths, "lead-h").unwrap().unwrap();
        std::fs::write(
            pid_file(&world.paths, "lead-h"),
            std::process::id().to_string(),
        )
        .unwrap();
        // Still joining its lanes after it returned Stopped at the bound.
        let exiting = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(lock);
        });
        let mut said = Kept::default();

        restart_broker_with(
            &world.paths,
            "lead-h",
            &lead_h_broker(),
            Duration::from_millis(200),
            &std::env::current_exe().unwrap(),
            None,
            &mut said,
            &mut || Ok(Started::Own(4242)),
        )
        .unwrap();

        exiting.join().unwrap();
        let pid = std::process::id();
        assert_eq!(
            said.out.last().unwrap(),
            &format!("restarted lead-h's broker: pid {pid} stopped, pid 4242 serves")
        );
    }

    #[test]
    fn probes_racing_each_other_never_make_a_dead_restarts_stop_live() {
        let world = World::new();
        let restart = restart_file(&world.paths, "lead-h");
        std::fs::create_dir_all(restart.parent().unwrap()).unwrap();
        std::fs::write(&restart, "").unwrap();
        std::fs::write(
            stop_file(&world.paths, "lead-h"),
            std::process::id().to_string(),
        )
        .unwrap();
        let until = Instant::now() + Duration::from_millis(500);

        let probing: Vec<_> = (0..2)
            .map(|_| {
                let paths = world.paths.clone();
                std::thread::spawn(move || {
                    let mut live = 0;
                    while Instant::now() < until {
                        live += usize::from(asked_to_stop(&paths, "lead-h"));
                    }
                    live
                })
            })
            .collect();

        let live: usize = probing.into_iter().map(|p| p.join().unwrap()).sum();
        assert_eq!(live, 0);
    }

    /// A repo cloned from a bare origin, herd `h`'s, whose `[lead]` gates with `gate`.
    fn gating_world(gate: &[&str]) -> (World, PathBuf) {
        let world = World::new();
        let repo = crate::worktree::testing::repo_with_origin(world.repos.path());
        let text = format!(
            "repo = {repo:?}\n[lead]\nprompt = \"go\"\nsandbox = \"prefer\"\ngate = {gate:?}\n"
        );
        std::fs::write(world.paths.herds_dir().join("h.toml"), text).unwrap();
        (world, repo)
    }

    fn edit_herd(world: &World, edit: impl FnOnce(&str) -> String) {
        let file = world.paths.herds_dir().join("h.toml");
        let text = std::fs::read_to_string(&file).unwrap();
        std::fs::write(file, edit(&text)).unwrap();
    }

    fn record_account(world: &World, login: &str) {
        edit_herd(world, |text| format!("gh_account = \"{login}\"\n{text}"));
    }

    /// Gives `repo` the origin `acme/widgets` on github.com, still fetched from the local one.
    fn origin_on_github(world: &World, repo: &Path) {
        use crate::worktree::testing::git_in;
        let url = "https://github.com/acme/widgets.git";
        let local = world.repos.path().join("origin.git");
        let instead = format!("url.{}.insteadOf", local.display());
        git_in(repo, &["config", &instead, url]);
        git_in(repo, &["config", "remote.origin.url", url]);
    }

    /// Commits `file` on `branch` of the seed beside origin and pushes it there.
    fn push_file(world: &World, branch: &str, file: &str) -> String {
        push_file_on(world, branch, "main", file)
    }

    /// [`push_file`] on a `branch` cut from `from`, as a stacked PR's is.
    fn push_file_on(world: &World, branch: &str, from: &str, file: &str) -> String {
        use crate::worktree::testing::{git_in, head};
        let seed = world.repos.path().join("seed");
        let origin = world.repos.path().join("origin.git");
        git_in(&seed, &["checkout", "--quiet", "-B", branch, from]);
        std::fs::write(seed.join(file), format!("{file}\n")).unwrap();
        git_in(&seed, &["add", file]);
        crate::worktree::testing::commit(&seed, file);
        git_in(
            &seed,
            &["push", "--quiet", origin.to_str().unwrap(), branch],
        );
        let sha = head(&seed);
        git_in(&seed, &["checkout", "--quiet", "main"]);
        sha
    }

    fn gate(rev: &str) -> Op {
        Op::Gate {
            rev: rev.into(),
            base: None,
        }
    }

    fn gate_onto(rev: &str, base: &str) -> Op {
        Op::Gate {
            rev: rev.into(),
            base: Some(base.into()),
        }
    }

    /// Starts no process, keeping the claim held for the rest of the test
    /// process, as a land waiter that never finishes would.
    fn waiting_forever(_: Waiter, claim: Lock) -> Result<()> {
        std::mem::forget(claim);
        Ok(())
    }

    fn land(pr: u64, sha: &str) -> Op {
        Op::Land {
            pr,
            sha: sha.into(),
        }
    }

    #[test]
    fn a_land_answers_at_once_and_while_its_waiter_waits_other_requests_go_on() {
        let (world, repo) = gating_world(&["true"]);
        let text = format!(
            "repo = {repo:?}\n\
             [template.pr]\nparams = [\"number\"]\nname = \"pr-{{number}}\"\nprompt = \"review {{number}}\"\n\
             [queue]\ntemplate = \"pr\"\nsource = \"true\"\nmax = 2\n\
             [lead]\nprompt = \"go\"\nsandbox = \"prefer\"\ngate = [\"true\"]\n"
        );
        std::fs::write(world.paths.herds_dir().join("h.toml"), text).unwrap();
        world.add(member("lh-1", Some("h")));
        let pr = push_file(&world, "feat/x", "from-pr");
        let serving = world.serve_spawning(telling_herdr(), POLL, world.ledger(), waiting_forever);

        let (out, _, code) = world.client().call(&land(12, &pr)).unwrap();

        assert_eq!(code, 0);
        assert!(out.starts_with(&format!("landing PR 12 at {pr}")), "{out}");
        let (out, _, code) = world.client().call(&gate(&pr)).unwrap();
        assert_eq!((code, out.ends_with(": pass")), (0, true), "{out}");
        let status = Op::Status {
            all: false,
            strays: false,
            json: false,
            color: false,
        };
        world.client().call(&status).unwrap();
        let (out, _, _) = world.client().call(&tell("lh-1", "hi")).unwrap();
        assert_eq!(out, "told lh-1; it's working");
        let (out, _, code) = world.client().call(&feed("h")).unwrap();
        assert_eq!(code, 0, "{out}");
        assert!(crate::land::claim(&world.paths.state, "lead-h", 12).is_err());
        let second = world.client().call(&land(12, &pr)).unwrap_err();
        assert!(
            second.to_string().contains("a land of PR 12 already runs"),
            "{second}"
        );
        world.client().call(&land(13, &pr)).unwrap();
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_land_refuses_a_short_sha_and_runs_only_in_a_lead_s_broker() {
        let (world, _) = gating_world(&["true"]);
        let pr = push_file(&world, "feat/x", "from-pr");
        let serving = world.serve(FakeHerdr::new(&[]));

        let short = world.client().call(&land(12, &pr[..12])).unwrap_err();
        let Err(direct) = run_here(&FakeHerdr::new(&[]), &world, None, &land(12, &pr)) else {
            panic!("land ran outside a lead's broker");
        };

        assert!(
            short
                .to_string()
                .contains("is not a full 40-digit commit sha"),
            "{short}"
        );
        assert!(
            direct.to_string().contains("land runs in a lead's broker"),
            "{direct}"
        );
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_waiting_land_doesn_t_hold_up_a_broker_restart() {
        let (world, _) = gating_world(&["true"]);
        let pr = push_file(&world, "feat/x", "from-pr");
        let old = world.serve_spawning(FakeHerdr::new(&[]), POLL, world.ledger(), waiting_forever);
        world.client().call(&land(12, &pr)).unwrap();
        let mut new = None;

        restart_broker_with(
            &world.paths,
            "lead-h",
            &lead_h_broker(),
            Duration::from_secs(10),
            &std::env::current_exe().unwrap(),
            None,
            &mut Kept::default(),
            &mut || {
                // Both brokers share this test's pid; a real stop names the old one alone.
                write_replacing(&stop_file(&world.paths, "lead-h"), "0").unwrap();
                new = Some(world.serve(FakeHerdr::new(&[])));
                Ok(Started::Own(4242))
            },
        )
        .unwrap();

        assert_eq!(old.join().unwrap().0.unwrap(), Served::Stopped);
        world.retire("lead-h");
        new.unwrap().join().unwrap().0.unwrap();
    }

    /// A green PR 12 from `feat/x` at `head`, onto `main` at `base`.
    struct GreenPr {
        head: String,
        base: String,
        /// Each merged PR, with the method it merged by.
        merged: Mutex<Vec<(u64, String)>>,
    }

    impl crate::land::Github for GreenPr {
        fn view(&self, _: u64) -> Result<crate::land::View> {
            use crate::land::{Check, CheckState, PrState, View};
            Ok(View {
                state: PrState::Open,
                head: self.head.clone(),
                head_branch: "feat/x".into(),
                base: "main".into(),
                conflicting: false,
                cross_repository: false,
                checks: vec![Check {
                    name: "check (windows-2025)".into(),
                    state: CheckState::Passed,
                }],
            })
        }

        fn runs(&self, _: &str) -> Result<crate::land::Runs> {
            Ok(crate::land::Runs::default())
        }

        fn tip(&self, _: &str) -> Result<String> {
            Ok(self.base.clone())
        }

        fn merge(&self, pr: u64, _: &str, method: &str) -> Result<()> {
            self.merged.lock().unwrap().push((pr, method.into()));
            Ok(())
        }
    }

    /// Stands in for lead-h's broker, answering each request in turn with
    /// the next of `replies`; the last answers every request after it.
    fn answering(world: &World, replies: Vec<Reply>) -> (Lock, JoinHandle<()>) {
        let held = take_lock(&world.paths, "lead-h").unwrap().unwrap();
        let requests = requests_dir(&world.paths, "lead-h");
        let replies_at = replies_dir(&world.paths, "lead-h");
        std::fs::create_dir_all(&requests).unwrap();
        std::fs::create_dir_all(&replies_at).unwrap();
        let answering = std::thread::spawn(move || {
            for (n, reply) in replies.iter().enumerate() {
                let given_up = Instant::now() + Duration::from_secs(10);
                let name = loop {
                    let name = std::fs::read_dir(&requests)
                        .unwrap()
                        .filter_map(|e| e.ok()?.file_name().into_string().ok())
                        .find(|n| n.ends_with(".json"));
                    match name {
                        Some(name) => break name,
                        None if Instant::now() > given_up && n > 0 => return,
                        None => std::thread::sleep(POLL),
                    }
                };
                std::fs::remove_file(requests.join(&name)).unwrap();
                let id = name.trim_end_matches(".json");
                write_atomically(&replies_at, id, &serde_json::to_vec(reply).unwrap()).unwrap();
            }
        });
        (held, answering)
    }

    /// Takes no time to sleep, so a waiter's polls run at once.
    struct Instantly(Duration);

    impl crate::watch::Clock for Instantly {
        fn elapsed(&self) -> Duration {
            self.0
        }

        fn sleep(&mut self, duration: Duration) {
            self.0 += duration;
        }

        fn now(&self) -> SystemTime {
            SystemTime::now()
        }
    }

    #[test]
    fn a_land_whose_gate_finds_the_gate_lane_busy_asks_again_and_lands() {
        let (world, _) = gating_world(&["true"]);
        let head = push_file(&world, "feat/x", "from-pr");
        let (_held, broker) = answering(
            &world,
            vec![
                Reply::Busy(Lane::Gate.busy()),
                Reply::Done {
                    out: format!("gate {head} merged with origin/main {head}: pass"),
                    err: String::new(),
                    code: 0,
                },
                Reply::Done {
                    out: String::new(),
                    err: String::new(),
                    code: 0,
                },
            ],
        );
        let github = GreenPr {
            head: head.clone(),
            base: head.clone(),
            merged: Mutex::new(vec![]),
        };
        let ledger = world.ledger();
        let mailboxes = crate::report::FileMailboxes::in_state(world.paths.state_dir());
        let created = ledger.entries().unwrap()["lead-h"].created.clone();
        let mut lead_side = crate::land::BrokerHerd {
            paths: &world.paths,
            ledger: &ledger,
            mailboxes: &mailboxes,
            lead: "lead-h",
            created: &created,
            herd: "h",
        };

        let ending = crate::land::land(
            12,
            &head,
            &github,
            &mut lead_side,
            &mut Instantly(Duration::ZERO),
        );

        assert_eq!(
            ending,
            crate::land::Ending::Asked,
            "a busy gate lane is asked again"
        );
        let (woken, _) = mailboxes.history(&crate::land::mailbox("lead-h")).unwrap();
        assert_eq!(woken, vec![]);
        broker.join().unwrap();
    }

    #[test]
    fn a_land_with_merge_on_merges_by_the_method_its_herd_file_keeps() {
        for (declined, method) in [("[]", "--squash"), ("[\"squash-merge\"]", "--merge")] {
            let (world, _) = gating_world(&["true"]);
            edit_herd(&world, |text| {
                format!("declined = {declined}\n{text}merge = true\n")
            });
            let head = push_file(&world, "feat/x", "from-pr");
            let (_held, broker) = answering(
                &world,
                vec![Reply::Done {
                    out: format!("gate {head} merged with origin/main {head}: pass"),
                    err: String::new(),
                    code: 0,
                }],
            );
            let github = GreenPr {
                head: head.clone(),
                base: head.clone(),
                merged: Mutex::new(vec![]),
            };
            let ledger = world.ledger();
            let mut lead_side = crate::land::BrokerHerd {
                paths: &world.paths,
                ledger: &ledger,
                mailboxes: &crate::report::FileMailboxes::in_state(world.paths.state_dir()),
                lead: "lead-h",
                created: &ledger.entries().unwrap()["lead-h"].created,
                herd: "h",
            };

            let ending = crate::land::land(
                12,
                &head,
                &github,
                &mut lead_side,
                &mut Instantly(Duration::ZERO),
            );

            assert_eq!(ending, crate::land::Ending::Merged, "{declined}");
            assert_eq!(*github.merged.lock().unwrap(), [(12, method.to_string())]);
            broker.join().unwrap();
        }
    }

    #[test]
    fn a_land_whose_gate_passes_without_naming_its_base_wakes_the_lead_and_merges_nothing() {
        let (world, _) = gating_world(&["true"]);
        // With no regates nothing re-reads the tip, so a baseless pass taken as
        // a pass would merge here, not gate again and wait for a second reply.
        edit_herd(&world, |text| {
            format!("{text}merge = true\nregate_rounds = 0\n")
        });
        let head = push_file(&world, "feat/x", "from-pr");
        let (_held, broker) = answering(
            &world,
            vec![Reply::Done {
                out: format!("gate {head}: pass"),
                err: String::new(),
                code: 0,
            }],
        );
        let github = GreenPr {
            head: head.clone(),
            base: head.clone(),
            merged: Mutex::new(vec![]),
        };
        let ledger = world.ledger();
        let mailboxes = crate::report::FileMailboxes::in_state(world.paths.state_dir());
        let created = ledger.entries().unwrap()["lead-h"].created.clone();
        let mut lead_side = crate::land::BrokerHerd {
            paths: &world.paths,
            ledger: &ledger,
            mailboxes: &mailboxes,
            lead: "lead-h",
            created: &created,
            herd: "h",
        };

        let ending = crate::land::land(
            12,
            &head,
            &github,
            &mut lead_side,
            &mut Instantly(Duration::ZERO),
        );

        let why = format!(
            "PR 12 at {}: its gate passed without naming the base it merged with: \
             gate {head}: pass; not merged",
            &head[..12]
        );
        assert_eq!(ending, crate::land::Ending::Woke(why.clone()));
        assert_eq!(*github.merged.lock().unwrap(), []);
        let (woken, _) = mailboxes.history(&crate::land::mailbox("lead-h")).unwrap();
        assert_eq!(
            woken.into_iter().map(|e| e.body).collect::<Vec<_>>(),
            [Body::report(Kind::Land, &why)]
        );
        broker.join().unwrap();
    }

    #[test]
    fn a_gate_s_answer_names_the_base_commit_it_merged_with_or_none() {
        const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";
        const BASE: &str = "b000000000000000000000000000000000000000";
        let main = checked_line(HEAD, "origin/main", BASE);
        let parent = checked_line(HEAD, "origin/feat/parent", BASE);
        let no_sha = format!("gate {HEAD} merged with origin/main");
        let cases = [
            (format!("{main}: pass"), Some(BASE)),
            (format!("warning: left a: b\n{main}: pass"), Some(BASE)),
            (
                format!("{main}: failed: `cargo test` exit 101\nerror: x"),
                Some(BASE),
            ),
            (format!("{parent}: pass"), Some(BASE)),
            (main.clone(), None),
            (format!("{no_sha}: pass"), None),
            (format!("{no_sha} : pass"), None),
            (format!("gate {HEAD}: pass"), None),
            (String::new(), None),
        ];
        for (out, base) in cases {
            assert_eq!(gated_base(&out), base, "{out:?}");
        }
    }

    #[test]
    fn a_land_s_gate_a_broker_refuses_reads_as_unrun_and_one_it_fails_as_interrupted() {
        use crate::land::{Gated, Herd};
        let (world, _) = gating_world(&["true"]);
        let head = push_file(&world, "feat/x", "from-pr");
        let (_held, broker) = answering(
            &world,
            vec![
                Reply::Refused("lead-h is retired, so its broker takes no new requests".into()),
                Reply::Failed("fetch origin: Connection refused".into()),
            ],
        );
        let ledger = world.ledger();
        let mailboxes = crate::report::FileMailboxes::in_state(world.paths.state_dir());
        let mut lead_side = crate::land::BrokerHerd {
            paths: &world.paths,
            ledger: &ledger,
            mailboxes: &mailboxes,
            lead: "lead-h",
            created: "",
            herd: "h",
        };

        let refused = lead_side.gate(&head, "main").unwrap();
        let failed = lead_side.gate(&head, "main").unwrap();

        assert!(
            matches!(&refused, Gated::Unrun(why) if why == "lead-h's broker refused gate: \
                lead-h is retired, so its broker takes no new requests"),
            "{refused:?}"
        );
        assert!(
            matches!(&failed, Gated::Interrupted(why) if why == "fetch origin: Connection refused"),
            "{failed:?}"
        );
        broker.join().unwrap();
    }

    /// A broker that takes the first request handed over, marks it started
    /// when `marks`, and dies without answering it.
    fn dying_broker(world: &World, marks: bool) -> JoinHandle<()> {
        let held = take_lock(&world.paths, "lead-h").unwrap().unwrap();
        let requests = requests_dir(&world.paths, "lead-h");
        let replies = replies_dir(&world.paths, "lead-h");
        std::fs::create_dir_all(&requests).unwrap();
        std::fs::create_dir_all(&replies).unwrap();
        std::thread::spawn(move || {
            let given_up = Instant::now() + Duration::from_secs(10);
            let name = loop {
                let name = std::fs::read_dir(&requests)
                    .unwrap()
                    .filter_map(|e| e.ok()?.file_name().into_string().ok())
                    .find(|n| n.ends_with(".json"));
                match name {
                    Some(name) => break name,
                    None => {
                        assert!(Instant::now() < given_up, "no request was handed over");
                        std::thread::sleep(POLL);
                    }
                }
            };
            if marks {
                let id = name.trim_end_matches(".json");
                std::fs::write(replies.join(format!("{id}.started")), "").unwrap();
            }
            drop(held);
        })
    }

    fn gate_through_broker(world: &World, head: &str) -> Result<crate::land::Gated> {
        use crate::land::Herd;
        let ledger = world.ledger();
        let mailboxes = crate::report::FileMailboxes::in_state(world.paths.state_dir());
        crate::land::BrokerHerd {
            paths: &world.paths,
            ledger: &ledger,
            mailboxes: &mailboxes,
            lead: "lead-h",
            created: "",
            herd: "h",
        }
        .gate(head, "main")
    }

    #[test]
    fn a_land_s_gate_whose_broker_stops_after_starting_it_reads_as_interrupted() {
        let (world, _) = gating_world(&["true"]);
        let head = push_file(&world, "feat/x", "from-pr");
        let dying = dying_broker(&world, true);

        let gated = gate_through_broker(&world, &head).unwrap();

        dying.join().unwrap();
        assert!(
            matches!(&gated, crate::land::Gated::Interrupted(why)
                if why.contains("a broker that stopped") && why.contains("revive --name lead-h")),
            "{gated:?}"
        );
    }

    /// A client that calls `after_look` after each look at the lock from the first that finds it
    /// free, with that look's number from 1.
    fn client_looking(world: &World, after_look: impl Fn(usize) + Send + Sync + 'static) -> Client {
        let looks = Mutex::new(0);
        Client {
            held: Box::new(move |lock| {
                let is_held = held(lock);
                let mut looks = looks.lock().unwrap();
                if *looks > 0 || !is_held {
                    *looks += 1;
                    after_look(*looks);
                }
                is_held
            }),
            ..world.client()
        }
    }

    fn only_request(world: &World) -> String {
        let requests = files(&requests_dir(&world.paths, "lead-h"), ".json");
        let [(id, _)] = requests.as_slice() else {
            panic!("expected one request: {requests:?}");
        };
        id.clone()
    }

    fn a_gate() -> Op {
        Op::Gate {
            rev: "0123456789abcdef0123456789abcdef01234567".into(),
            base: Some("main".into()),
        }
    }

    #[test]
    fn a_gate_a_revived_broker_marks_as_its_client_gives_up_on_the_stopped_one_reads_as_failed() {
        let world = Arc::new(World::new());
        let dying = dying_broker(&world, false);
        let revived = Mutex::new(None);
        let client = client_looking(&world, {
            let world = world.clone();
            move |look| {
                // The client's last look: the lock is taken and the gate marked right after it.
                if look == 2 {
                    *revived.lock().unwrap() = take_lock(&world.paths, "lead-h").unwrap();
                    let mark = format!("{}.started", only_request(&world));
                    std::fs::write(replies_dir(&world.paths, "lead-h").join(mark), "").unwrap();
                }
            }
        });

        let err = client.call(&a_gate()).unwrap_err();

        dying.join().unwrap();
        assert!(
            matches!(err.downcast_ref(), Some(Declined::Failed(why))
                if why.contains("may be carrying it out")),
            "{err:#}"
        );
        let left = std::fs::read_dir(requests_dir(&world.paths, "lead-h")).unwrap();
        assert_eq!(left.count(), 0);
    }

    #[test]
    fn a_marked_request_whose_lock_is_held_again_is_answered_by_the_new_holder() {
        let world = Arc::new(World::new());
        let dying = dying_broker(&world, true);
        let revived = Mutex::new(None);
        let client = client_looking(&world, {
            let world = world.clone();
            move |look| match look {
                1 => *revived.lock().unwrap() = take_lock(&world.paths, "lead-h").unwrap(),
                // Only once the client looks again, so its first look can't find the reply.
                2 => write_reply(
                    &replies_dir(&world.paths, "lead-h"),
                    &only_request(&world),
                    &Reply::Done {
                        out: "gated".into(),
                        err: String::new(),
                        code: 0,
                    },
                ),
                _ => {}
            }
        });

        let answer = client.call(&a_gate());

        dying.join().unwrap();
        assert_eq!(answer.unwrap(), ("gated".into(), String::new(), 0));
    }

    #[test]
    fn a_gate_that_times_out_after_its_mark_reads_as_failed_and_one_unmarked_is_asked_again() {
        for marked in [true, false] {
            let world = Arc::new(World::new());
            let _held = take_lock(&world.paths, "lead-h").unwrap().unwrap();
            std::fs::write(lock_file(&world.paths, "lead-h"), "300\nmarks\n").unwrap();
            let replies = replies_dir(&world.paths, "lead-h");
            std::fs::create_dir_all(requests_dir(&world.paths, "lead-h")).unwrap();
            std::fs::create_dir_all(&replies).unwrap();
            let looks = Mutex::new(0);
            let client = Client {
                answer_within: Some(Duration::from_millis(50)),
                held: Box::new({
                    let world = world.clone();
                    move |lock| {
                        let mut looks = looks.lock().unwrap();
                        *looks += 1;
                        // The first look comes before the request is written.
                        if marked && *looks == 2 {
                            let mark = format!("{}.started", only_request(&world));
                            std::fs::write(replies.join(mark), "").unwrap();
                        }
                        held(lock)
                    }
                }),
                ..world.client()
            };

            let err = client.call(&a_gate()).unwrap_err();

            let failed = matches!(err.downcast_ref(), Some(Declined::Failed(why))
                if why.contains("may still be carrying it out"));
            assert_eq!(failed, marked, "{err:#}");
            assert_eq!(err.is::<Declined>(), marked, "{err:#}");
        }
    }

    #[test]
    fn a_land_s_gate_whose_broker_stops_before_starting_it_is_asked_again() {
        let (world, _) = gating_world(&["true"]);
        let head = push_file(&world, "feat/x", "from-pr");
        let dying = dying_broker(&world, false);

        let gated = gate_through_broker(&world, &head);

        dying.join().unwrap();
        let err = format!("{:#}", gated.unwrap_err());
        assert!(
            err.contains("broker stopped before answering gate"),
            "{err}"
        );
    }

    #[test]
    fn a_land_s_lead_side_retries_an_unreachable_broker_and_ends_with_its_lead() {
        use crate::land::Herd;
        let (world, _) = gating_world(&["true"]);
        let head = push_file(&world, "feat/x", "from-pr");
        let ledger = world.ledger();
        let mailboxes = crate::report::FileMailboxes::in_state(world.paths.state_dir());
        let created = ledger.entries().unwrap()["lead-h"].created.clone();
        let lead_side = |created| crate::land::BrokerHerd {
            paths: &world.paths,
            ledger: &ledger,
            mailboxes: &mailboxes,
            lead: "lead-h",
            created,
            herd: "h",
        };

        let unreachable = lead_side(&created).gate(&head, "main");
        let relaunched = lead_side("2020-01-01T00:00:00Z").retired();

        assert!(
            unreachable.is_err(),
            "no broker runs, so the gate is asked again"
        );
        assert!(!lead_side(&created).retired());
        assert!(
            relaunched,
            "a lead relaunched under its name ends the old land"
        );
    }

    #[test]
    fn a_land_gates_through_the_broker_s_gate_lane_and_with_merge_off_asks_the_human() {
        use crate::authority::Gates;
        let (world, repo) = gating_world(&["true"]);
        record_account(&world, "acme");
        origin_on_github(&world, &repo);
        let mut worker = member("lh-1", Some("h"));
        worker.branch = Some("feat/x".into());
        world.add(worker);
        let head = push_file(&world, "feat/x", "from-pr");
        let serving = world.serve(FakeHerdr::new(&[]));
        let github = GreenPr {
            head: head.clone(),
            base: crate::worktree::testing::head_of(&world.repos.path().join("seed"), "main"),
            merged: Mutex::new(vec![]),
        };
        let ledger = world.ledger();
        let mailboxes = crate::report::FileMailboxes::in_state(world.paths.state_dir());
        let mut lead_side = crate::land::BrokerHerd {
            paths: &world.paths,
            ledger: &ledger,
            mailboxes: &mailboxes,
            lead: "lead-h",
            created: &ledger.entries().unwrap()["lead-h"].created,
            herd: "h",
        };

        let ending = crate::land::land(
            12,
            &head,
            &github,
            &mut lead_side,
            &mut crate::watch::RealClock::start(),
        );

        assert_eq!(ending, crate::land::Ending::Asked);
        let (runs, _) = crate::gate_runs::FileGates::new(world.paths.state_dir()).read("h");
        assert_eq!(
            runs.iter()
                .map(|r| (r.member.as_deref(), r.head.as_str(), r.base.as_str()))
                .collect::<Vec<_>>(),
            [(Some("lh-1"), head.as_str(), "origin/main")]
        );
        assert_eq!(github.merged.lock().unwrap().len(), 0);
        let (history, _) = mailboxes.history("lead-h").unwrap();
        let asked = history.iter().find_map(|e| match &e.body {
            Body::Question { text } => Some(text.clone()),
            _ => None,
        });
        assert_eq!(
            asked.as_deref(),
            Some(
                format!(
                    "PR 12 passed its checks and gate at {head}; merge it with: \
                     ! GH_TOKEN=$(gh auth token --user acme) gh pr merge 12 \
                     --repo acme/widgets --squash --match-head-commit {head}"
                )
                .as_str()
            )
        );
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    /// What a land of `world`'s herd says to ask for PR 12's merge at `abc`.
    fn merge_ask(world: &World) -> String {
        use crate::land::Herd;
        crate::land::BrokerHerd {
            paths: &world.paths,
            ledger: &world.ledger(),
            mailboxes: &crate::report::FileMailboxes::in_state(world.paths.state_dir()),
            lead: "lead-h",
            created: "",
            herd: "h",
        }
        .merge_ask(12, "abc")
    }

    #[test]
    fn a_credentials_herd_s_land_asks_for_an_admin_merge_from_the_human_s_own_terminal() {
        let (world, repo) = gating_world(&["true"]);
        record_account(&world, "acme");
        origin_on_github(&world, &repo);
        edit_herd(&world, |text| {
            format!("{text}merge_guard = \"credentials\"\n")
        });

        assert_eq!(
            merge_ask(&world),
            "merge it from your own terminal with: gh pr merge 12 --repo acme/widgets \
             --squash --admin --match-head-commit abc"
        );
    }

    #[test]
    fn a_herd_that_declined_squash_merges_asks_for_a_merge_commit() {
        let (world, _) = gating_world(&["true"]);
        record_account(&world, "acme");
        edit_herd(&world, |text| {
            format!("declined = [\"squash-merge\"]\n{text}")
        });

        assert_eq!(
            merge_ask(&world),
            "merge it with: ! GH_TOKEN=$(gh auth token --user acme) gh pr merge 12 \
             --merge --match-head-commit abc"
        );
    }

    #[test]
    fn a_herd_with_no_account_or_github_origin_asks_with_a_merge_line_that_names_neither() {
        let (world, _) = gating_world(&["true"]);

        assert_eq!(
            merge_ask(&world),
            "merge it with: ! gh pr merge 12 --squash --match-head-commit abc"
        );
    }

    #[test]
    fn a_lead_gates_a_pushed_head_merged_with_origin_s_moved_base() {
        let (world, _) = gating_world(&["test -f from-pr", "test -f from-main"]);
        let pr = push_file(&world, "feat/x", "from-pr");
        let base = push_file(&world, "main", "from-main");
        let serving = world.serve(FakeHerdr::new(&[]));

        let (out, err, code) = world.client().call(&gate(&pr[..12])).unwrap();

        assert_eq!(
            (out.as_str(), err.as_str(), code),
            (
                format!("gate {pr} merged with origin/main {base}: pass").as_str(),
                "",
                0
            )
        );
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_failing_gate_names_its_command_and_the_output_s_tail() {
        let (world, _) =
            gating_world(&["true", "echo checking; echo broke >&2; exit 3", "touch ran"]);
        let pr = push_file(&world, "feat/x", "from-pr");
        let base = crate::worktree::testing::head_of(&world.repos.path().join("seed"), "main");
        let serving = world.serve(FakeHerdr::new(&[]));

        let (out, _, code) = world.client().call(&gate(&pr)).unwrap();

        assert_eq!(code, 1);
        assert_eq!(
            out,
            format!(
                "gate {pr} merged with origin/main {base}: failed: \
                 `echo checking; echo broke >&2; exit 3` exit 3\nchecking\nbroke"
            )
        );
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_gate_that_ran_out_of_disk_says_so_even_when_its_output_s_tail_does_not() {
        let command = "echo 'write: No space left on device'; seq 40; exit 101";
        let (world, repo) = gating_world(&[command]);
        let pr = push_file(&world, "feat/x", "from-pr");
        let serving = world.serve(FakeHerdr::new(&[]));

        let (out, _, code) = world.client().call(&gate(&pr)).unwrap();

        assert_eq!(code, 1);
        let (first, tail) = out.split_once('\n').unwrap();
        assert!(
            first.contains(&format!(
                ": failed: `{command}` exit 101; the disk is full, so this may not be \
                 the commit's fault: free some space and gate it again (free now: "
            )),
            "{out}"
        );
        let clone = crate::worktree::worktree_path(&repo, "loopherd-gate-lead-h");
        for dir in [std::env::temp_dir(), clone] {
            assert!(
                first.contains(&format!(" MiB in {}", dir.display())),
                "{out}"
            );
        }
        assert!(!tail.contains("No space left"), "{out}");
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_failed_gate_blames_a_disk_only_when_its_output_does_or_one_has_almost_no_room() {
        let disks = |tmp: Option<u64>| [(tmp, "/tmp".into()), (Some(5 << 30), "/repos/g".into())];

        assert_eq!(full_disk(false, &disks(Some(1 << 30))), None);
        assert_eq!(full_disk(false, &disks(None)), None);
        let full = full_disk(false, &disks(Some(3 << 20))).unwrap();
        assert!(
            full.ends_with("(free now: 3 MiB in /tmp, 5120 MiB in /repos/g)"),
            "{full}"
        );
        assert!(full_disk(true, &disks(Some(1 << 30))).is_some());
    }

    #[test]
    fn each_gate_run_is_recorded_for_the_herd_with_its_member_times_and_outcome() {
        use crate::authority::Gates;
        use crate::gate_runs::{FileGates, Outcome};
        let (world, _) = gating_world(&["test -f from-main"]);
        let mut worker = member("lh-1", Some("h"));
        worker.branch = Some("feat/x".into());
        world.add(worker);
        let failing = push_file(&world, "feat/x", "from-pr");
        let serving = world.serve(FakeHerdr::new(&[]));
        let before = SystemTime::now();

        world.client().call(&gate(&failing)).unwrap();
        let base = push_file(&world, "main", "from-main");
        world.client().call(&gate(&failing)).unwrap();

        let (runs, warnings) = FileGates::new(world.paths.state_dir()).read("h");
        assert_eq!(warnings, Vec::<String>::new());
        let read: Vec<_> = runs
            .iter()
            .map(|r| (r.member.as_deref(), r.head.as_str(), r.outcome.clone()))
            .collect();
        assert_eq!(
            read,
            [
                (Some("lh-1"), failing.as_str(), Outcome::Fail),
                (Some("lh-1"), failing.as_str(), Outcome::Pass),
            ]
        );
        assert_eq!(runs[1].base, "origin/main");
        assert_eq!(runs[1].base_sha, base);
        assert_ne!(runs[0].base_sha, base);
        for run in &runs {
            let at = |t: &str| humantime::parse_rfc3339_weak(t).unwrap();
            let queued = at(run.queued.as_deref().unwrap());
            let (started, ended) = (at(&run.started), at(&run.ended));
            assert!(before - Duration::from_secs(1) <= queued, "{run:?}");
            assert!(
                queued <= started + Duration::from_secs(1) && started <= ended,
                "{run:?}"
            );
        }
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_gate_is_recorded_for_the_member_that_pushed_past_its_head_and_a_conflict_as_a_fail() {
        use crate::authority::Gates;
        use crate::gate_runs::{FileGates, Outcome};
        let (world, _) = gating_world(&["true"]);
        let mut worker = member("lh-1", Some("h"));
        worker.branch = Some("feat/x".into());
        world.add(worker);
        let mut stacked = member("lh-2", Some("h"));
        stacked.branch = Some("feat/y".into());
        world.add(stacked);
        let gated = push_file(&world, "feat/x", "same");
        push_file_on(&world, "feat/x", "feat/x", "fixup");
        push_file_on(&world, "feat/y", "feat/x", "child");
        let seed = world.repos.path().join("seed");
        std::fs::write(seed.join("same"), "other\n").unwrap();
        crate::worktree::testing::git_in(&seed, &["add", "same"]);
        crate::worktree::testing::commit(&seed, "same, differently");
        let origin = world.repos.path().join("origin.git");
        crate::worktree::testing::git_in(
            &seed,
            &["push", "--quiet", origin.to_str().unwrap(), "main"],
        );
        let serving = world.serve(FakeHerdr::new(&[]));

        world.client().call(&gate(&gated)).unwrap();

        let (runs, _) = FileGates::new(world.paths.state_dir()).read("h");
        assert_eq!(
            runs.iter()
                .map(|r| (r.member.clone(), r.outcome.clone()))
                .collect::<Vec<_>>(),
            [(None, Outcome::Fail)],
            "two members' branches moved past it, so it names neither"
        );
        world.retire("lh-2");
        world.client().call(&gate(&gated)).unwrap();
        let (runs, _) = FileGates::new(world.paths.state_dir()).read("h");
        assert_eq!(runs[1].member.as_deref(), Some("lh-1"));
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_gate_of_a_head_no_member_s_branch_points_at_is_recorded_without_one() {
        use crate::authority::Gates;
        let (world, _) = gating_world(&["true"]);
        let pr = push_file(&world, "feat/stray", "from-pr");
        let serving = world.serve(FakeHerdr::new(&[]));

        world.client().call(&gate(&pr)).unwrap();

        let (runs, _) = crate::gate_runs::FileGates::new(world.paths.state_dir()).read("h");
        assert_eq!(
            runs.iter()
                .map(|r| (r.member.clone(), r.head.clone()))
                .collect::<Vec<_>>(),
            [(None, pr)]
        );
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_lead_s_add_and_gate_still_work_while_another_herd_also_claims_the_default() {
        let (world, repo) = gating_world(&["true"]);
        let herd = |lead: &str| {
            format!(
                "repo = {repo:?}\ndefault = true\n\
                 [template.pr]\nparams = [\"n\"]\nname = \"pr-{{n}}\"\nprompt = \"go\"\n{lead}"
            )
        };
        let lead = "[lead]\nprompt = \"go\"\nsandbox = \"prefer\"\ngate = [\"true\"]\n";
        std::fs::write(world.paths.herds_dir().join("h.toml"), herd(lead)).unwrap();
        std::fs::write(world.paths.herds_dir().join("g.toml"), herd("")).unwrap();
        let pr = push_file(&world, "feat/x", "from-pr");
        let serving = world.serve(FakeHerdr::new(&[("w1", "main")]));
        let add = Op::Add {
            herd: "h".into(),
            template: "pr".into(),
            params: vec!["7".into()],
            claude_args: vec![],
            dry_run: true,
            ready_timeout_secs: 60,
            no_focus: false,
            host: None,
        };

        let (added, _, add_code) = world.client().call(&add).unwrap();
        let (gated, _, gate_code) = world.client().call(&gate(&pr)).unwrap();

        assert_eq!(add_code, 0, "{added}");
        assert_eq!((gate_code, gated.ends_with(": pass")), (0, true), "{gated}");
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_head_that_conflicts_with_the_base_fails_its_gate_unrun() {
        let (world, repo) = gating_world(&["touch ran"]);
        let pr = push_file(&world, "feat/x", "same");
        let seed = world.repos.path().join("seed");
        std::fs::write(seed.join("same"), "other\n").unwrap();
        crate::worktree::testing::git_in(&seed, &["add", "same"]);
        crate::worktree::testing::commit(&seed, "same, differently");
        let origin = world.repos.path().join("origin.git");
        crate::worktree::testing::git_in(
            &seed,
            &["push", "--quiet", origin.to_str().unwrap(), "main"],
        );
        let serving = world.serve(FakeHerdr::new(&[]));

        let (out, _, code) = world.client().call(&gate(&pr)).unwrap();

        assert_eq!(code, 1);
        assert!(
            out.ends_with(": failed: it doesn't merge cleanly; conflicts in:\nsame"),
            "{out}"
        );
        let worktree = crate::worktree::worktree_path(&repo, "loopherd-gate-lead-h");
        assert!(!worktree.join("ran").exists());
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    /// A gating world whose main marks `*.psd` lockable and holds `hero.psd`, with member lh-1 on
    /// `feat/x`, keying the lock ledger as git user `t`.
    fn lockable_gating_world() -> (World, PathBuf) {
        let (world, repo) = gating_world(&["touch ran"]);
        let seed = world.repos.path().join("seed");
        std::fs::write(seed.join(".gitattributes"), "*.psd lockable\n").unwrap();
        std::fs::write(seed.join("hero.psd"), "old\n").unwrap();
        crate::worktree::testing::git_in(&seed, &["add", ".gitattributes", "hero.psd"]);
        crate::worktree::testing::commit(&seed, "lockable");
        let origin = world.repos.path().join("origin.git");
        crate::worktree::testing::git_in(
            &seed,
            &["push", "--quiet", origin.to_str().unwrap(), "main"],
        );
        crate::worktree::testing::git_in(&repo, &["config", "user.name", "t"]);
        let mut worker = member("lh-1", Some("h"));
        worker.branch = Some("feat/x".into());
        world.add(worker);
        (world, repo)
    }

    fn hold_lock(world: &World, repo: &Path, path: &str, member: &str) {
        use crate::lfs_lock::{LockServers, Taker, fake::FakeLfs};
        let origin = crate::lfs_lock::GitLfs.at(repo).origin().unwrap();
        let server = FakeLfs::new(&origin);
        let taker = Taker { herd: "h", member };
        let paths = [path.to_string()];
        crate::lfs_lock::take_all(
            &server.as_user("t"),
            world.paths.state_dir(),
            &paths,
            taker,
            SystemTime::now(),
        )
        .unwrap();
    }

    #[test]
    fn a_gate_fails_a_lockable_edit_its_member_holds_no_lock_on_naming_the_path() {
        let (world, repo) = lockable_gating_world();
        hold_lock(&world, &repo, "hero.psd", "lh-2");
        let pr = push_file(&world, "feat/x", "hero.psd");
        let serving = world.serve(FakeHerdr::new(&[]));

        let (out, _, code) = world.client().call(&gate(&pr)).unwrap();

        assert_eq!(code, 1);
        assert!(
            out.ends_with(
                ": failed: lh-1 changes lockable paths it holds no LFS lock on:\nhero.psd\n\
                 declare them in the card's locks: line, or take them with loopherd lock <path>"
            ),
            "{out}"
        );
        let worktree = crate::worktree::worktree_path(&repo, "loopherd-gate-lead-h");
        assert!(!worktree.join("ran").exists());
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_gate_passes_a_lockable_edit_its_member_holds_in_the_ledger() {
        let (world, repo) = lockable_gating_world();
        hold_lock(&world, &repo, "hero.psd", "lh-1");
        let pr = push_file(&world, "feat/x", "hero.psd");
        let serving = world.serve(FakeHerdr::new(&[]));

        let (out, _, code) = world.client().call(&gate(&pr)).unwrap();

        assert_eq!((code, out.ends_with(": pass")), (0, true), "{out}");
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_gate_passes_a_lockable_file_its_member_adds_which_nobody_can_lock_yet() {
        let (world, _) = lockable_gating_world();
        let pr = push_file(&world, "feat/x", "new.psd");
        let serving = world.serve(FakeHerdr::new(&[]));

        let (out, _, code) = world.client().call(&gate(&pr)).unwrap();

        assert_eq!((code, out.ends_with(": pass")), (0, true), "{out}");
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_gate_of_a_lockable_edit_no_member_pushed_fails_naming_the_path() {
        let (world, _) = lockable_gating_world();
        let pr = push_file(&world, "feat/stray", "hero.psd");
        let serving = world.serve(FakeHerdr::new(&[]));

        let (out, _, code) = world.client().call(&gate(&pr)).unwrap();

        assert_eq!(code, 1);
        assert!(
            out.contains(
                ": failed: no running member's branch is at it, nor that of a retired one \
                 still holding locks, so nobody holds a lock on the lockable paths it \
                 changes:\nhero.psd\n"
            ),
            "{out}"
        );
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_gate_fails_a_pr_that_unmarks_a_lockable_path_and_edits_it_with_no_lock() {
        let (world, _) = lockable_gating_world();
        let unmarked = [(".gitattributes", "*.psd binary\n"), ("hero.psd", "new\n")];
        let pr = push_files(&world, "feat/x", "main", &unmarked);
        let serving = world.serve(FakeHerdr::new(&[]));

        let (out, _, code) = world.client().call(&gate(&pr)).unwrap();

        assert_eq!(code, 1, "{out}");
        assert!(
            out.contains("lh-1 changes lockable paths it holds no LFS lock on:\nhero.psd\n"),
            "{out}"
        );
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_gate_fails_a_pr_that_marks_a_path_lockable_and_edits_it_with_no_lock() {
        let (world, _) = lockable_gating_world();
        let marked = [
            (".gitattributes", "*.psd lockable\nfrom-main lockable\n"),
            ("hero.psd", "old\n"),
            ("from-main", "new\n"),
        ];
        push_files(&world, "main", "main", &[("from-main", "old\n")]);
        let pr = push_files(&world, "feat/x", "main", &marked);
        let serving = world.serve(FakeHerdr::new(&[]));

        let (out, _, code) = world.client().call(&gate(&pr)).unwrap();

        assert_eq!(code, 1, "{out}");
        assert!(out.contains("no LFS lock on:\nfrom-main\n"), "{out}");
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_gate_finds_the_retired_member_whose_kept_lock_covers_the_branch() {
        let (world, repo) = lockable_gating_world();
        hold_lock(&world, &repo, "hero.psd", "lh-1");
        let pr = push_file(&world, "feat/x", "hero.psd");
        world.retire("lh-1");
        let serving = world.serve(FakeHerdr::new(&[]));

        let (out, _, code) = world.client().call(&gate(&pr)).unwrap();

        assert_eq!((code, out.ends_with(": pass")), (0, true), "{out}");
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_gate_prefers_a_retired_lock_holder_at_the_head_to_a_member_stacked_past_it() {
        let (world, repo) = lockable_gating_world();
        hold_lock(&world, &repo, "hero.psd", "lh-1");
        let pr = push_file(&world, "feat/x", "hero.psd");
        world.retire("lh-1");
        let mut stacked = member("lh-2", Some("h"));
        stacked.branch = Some("feat/y".into());
        world.add(stacked);
        push_file_on(&world, "feat/y", "feat/x", "child");
        let serving = world.serve(FakeHerdr::new(&[]));

        let (out, _, code) = world.client().call(&gate(&pr)).unwrap();

        assert_eq!((code, out.ends_with(": pass")), (0, true), "{out}");
        world.retire("lh-2");
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_gate_refuses_a_rev_not_on_origin_and_makes_no_worktree() {
        let (world, repo) = gating_world(&["touch ran"]);
        std::fs::write(repo.join("local"), "").unwrap();
        crate::worktree::testing::git_in(&repo, &["add", "local"]);
        crate::worktree::testing::commit(&repo, "never pushed");
        let local = crate::worktree::testing::head(&repo);
        let serving = world.serve(FakeHerdr::new(&[]));

        for rev in [local.as_str(), "deadbeefdeadbeef", "HEAD", "--help"] {
            let refused = world.client().call(&gate(rev)).unwrap_err();
            assert!(
                format!("{refused:#}").contains("refused: "),
                "{rev}: {refused:#}"
            );
        }

        let worktrees = crate::worktree::testing::worktree_list(&repo);
        assert_eq!(worktrees.matches("worktree ").count(), 1, "{worktrees}");
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_herd_with_no_gate_refuses_one() {
        let (world, _) = gating_world(&[]);
        let pr = push_file(&world, "feat/x", "from-pr");
        let serving = world.serve(FakeHerdr::new(&[]));

        let refused = world.client().call(&gate(&pr)).unwrap_err();

        assert!(
            format!("{refused:#}").contains("refused: herd h sets no [lead] gate"),
            "{refused:#}"
        );
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_refused_gate_leaves_origin_s_stale_branches_alone() {
        let (world, repo) = gating_world(&["true"]);
        let origin = world.repos.path().join("origin.git");
        crate::worktree::testing::git_in(&origin, &["branch", "-D", "feature/existing"]);
        let serving = world.serve(FakeHerdr::new(&[]));

        world.client().call(&gate("deadbeefdeadbeef")).unwrap_err();

        assert!(
            crate::worktree::testing::git(
                &repo,
                &["rev-parse", "--verify", "origin/feature/existing"]
            )
            .is_ok()
        );
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_gate_reuses_its_worktree_and_recovers_one_deleted_by_hand() {
        let (world, repo) = gating_world(&["test -f from-pr", "test ! -f stray"]);
        let failing = push_file(&world, "feat/a", "other");
        let passing = push_file(&world, "feat/b", "from-pr");
        let serving = world.serve(FakeHerdr::new(&[]));
        let worktree = crate::worktree::worktree_path(&repo, "loopherd-gate-lead-h");

        let (_, _, first) = world.client().call(&gate(&failing)).unwrap();
        std::fs::write(worktree.join("stray"), "").unwrap();
        let (_, _, second) = world.client().call(&gate(&passing)).unwrap();
        std::fs::remove_dir_all(&worktree).unwrap();
        let (out, _, third) = world.client().call(&gate(&passing)).unwrap();

        assert_eq!((first, second, third), (1, 0, 0), "{out}");
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_second_gate_keeps_the_first_s_clone_and_its_ignored_build_cache() {
        let (world, _) = gating_world(&["test ! -f second || test -f cache", "touch cache"]);
        let ignoring = (".gitignore", "cache\n");
        let first = push_files(&world, "feat/a", "main", &[ignoring]);
        let second = push_files(&world, "feat/b", "main", &[ignoring, ("second", "")]);
        let serving = world.serve(FakeHerdr::new(&[]));

        let (_, _, first) = world.client().call(&gate(&first)).unwrap();
        let (out, _, second) = world.client().call(&gate(&second)).unwrap();

        assert_eq!((first, second), (0, 0), "{out}");
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_gate_won_t_take_over_a_branch_s_worktree_at_its_path() {
        let (world, repo) = gating_world(&["true"]);
        let pr = push_file(&world, "feat/x", "from-pr");
        let worktree = crate::worktree::worktree_path(&repo, "loopherd-gate-lead-h");
        crate::worktree::testing::git_in(
            &repo,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "loopherd/gate-lead-h",
                worktree.to_str().unwrap(),
            ],
        );
        std::fs::write(worktree.join("work"), "").unwrap();
        let serving = world.serve(FakeHerdr::new(&[]));

        let refused = world.client().call(&gate(&pr)).unwrap_err();

        assert!(format!("{refused:#}").contains("refused: "), "{refused:#}");
        assert!(worktree.join("work").exists());
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    /// Pushes a commit on `branch`, cut from `from`, writing each file with its text.
    fn push_files(world: &World, branch: &str, from: &str, files: &[(&str, &str)]) -> String {
        use crate::worktree::testing::{git_in, head};
        let seed = world.repos.path().join("seed");
        let origin = world.repos.path().join("origin.git");
        git_in(&seed, &["checkout", "--quiet", "-B", branch, from]);
        for (file, text) in files {
            std::fs::write(seed.join(file), text).unwrap();
            git_in(&seed, &["add", file]);
        }
        crate::worktree::testing::commit(&seed, branch);
        git_in(
            &seed,
            &["push", "--quiet", origin.to_str().unwrap(), branch],
        );
        let sha = head(&seed);
        git_in(&seed, &["checkout", "--quiet", "main"]);
        sha
    }

    #[test]
    fn a_gate_drops_a_file_an_earlier_gate_s_checkout_ignored_and_its_own_doesn_t() {
        let (world, _) = gating_world(&["test ! -f generated", "touch generated"]);
        let ignoring = push_files(&world, "feat/a", "main", &[(".gitignore", "generated\n")]);
        let plain = push_file(&world, "feat/b", "from-pr");
        let serving = world.serve(FakeHerdr::new(&[]));

        let (_, _, first) = world.client().call(&gate(&ignoring)).unwrap();
        let (out, _, second) = world.client().call(&gate(&plain)).unwrap();

        assert_eq!((first, second), (0, 0), "{out}");
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_gate_names_what_an_older_gate_left_that_wouldnt_delete() {
        use std::os::unix::fs::PermissionsExt;
        let (world, repo) = gating_world(&["true"]);
        let pr = push_file(&world, "feat/x", "from-pr");
        let gate_path = crate::worktree::worktree_path(&repo, "loopherd-gate-lead-h");
        let making = gate_path.with_file_name(".loopherd-gate-lead-h.making");
        crate::worktree::testing::mark_as_clone_of(&making, &repo);
        let stuck = making.join("stuck");
        std::fs::create_dir_all(&stuck).unwrap();
        std::fs::write(stuck.join("held"), "").unwrap();
        std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o555)).unwrap();
        let serving = world.serve(FakeHerdr::new(&[]));

        let called = world.client().call(&gate(&pr));
        let moved = std::fs::read_dir(making.parent().unwrap())
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .find(|p| {
                p.to_string_lossy()
                    .contains(".loopherd-gate-lead-h.making.removing-")
            })
            .unwrap();
        std::fs::set_permissions(moved.join("stuck"), std::fs::Permissions::from_mode(0o755))
            .unwrap();

        let (out, _, code) = called.unwrap();
        assert_eq!(code, 0, "{out}");
        let warning = format!(
            "warning: {} was moved to {}",
            making.display(),
            moved.display()
        );
        assert!(out.contains(&warning), "{out}");
        assert!(out.contains("delete it by hand"), "{out}");
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_stacked_head_gates_against_the_base_branch_it_names() {
        let (world, _) = gating_world(&["test -f parent", "test ! -f from-main"]);
        let parent = push_file(&world, "feat/parent", "parent");
        let child = push_file_on(&world, "feat/child", "feat/parent", "child");
        push_file(&world, "main", "from-main");
        let serving = world.serve(FakeHerdr::new(&[]));

        let (out, _, code) = world
            .client()
            .call(&gate_onto(&child, "feat/parent"))
            .unwrap();

        assert_eq!(
            (out, code),
            (
                format!("gate {child} merged with origin/feat/parent {parent}: pass"),
                0
            )
        );
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_gate_refuses_a_base_origin_has_no_branch_for_and_makes_no_worktree() {
        let (world, repo) = gating_world(&["true"]);
        let pr = push_file(&world, "feat/x", "from-pr");
        let serving = world.serve(FakeHerdr::new(&[]));

        for base in ["feat/gone", "HEAD", "--help", "x"] {
            let refused = world.client().call(&gate_onto(&pr, base)).unwrap_err();
            assert!(
                format!("{refused:#}").contains(&format!("refused: origin has no branch {base}")),
                "{base}: {refused:#}"
            );
        }

        let worktrees = crate::worktree::testing::worktree_list(&repo);
        assert_eq!(worktrees.matches("worktree ").count(), 1, "{worktrees}");
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_gate_drops_a_file_its_checkout_ignored_and_the_merge_with_its_base_doesn_t() {
        let (world, _) = gating_world(&["test ! -f generated", "touch generated"]);
        push_files(&world, "main", "main", &[(".gitignore", "generated\n")]);
        let pr = push_file(&world, "feat/x", "from-pr");
        let serving = world.serve(FakeHerdr::new(&[]));

        let (_, _, first) = world.client().call(&gate(&pr)).unwrap();
        push_files(&world, "main", "main", &[(".gitignore", "other\n")]);
        let (out, _, second) = world.client().call(&gate(&pr)).unwrap();

        assert_eq!((first, second), (0, 0), "{out}");
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_gate_merges_cleanly_when_git_config_asks_to_verify_signatures() {
        let (world, repo) = gating_world(&["test -f from-pr", "test -f from-main"]);
        crate::worktree::testing::git_in(&repo, &["config", "merge.verifySignatures", "true"]);
        let pr = push_file(&world, "feat/x", "from-pr");
        push_file(&world, "main", "from-main");
        let serving = world.serve(FakeHerdr::new(&[]));

        let (out, err, code) = world.client().call(&gate(&pr)).unwrap();

        assert_eq!(code, 0, "{out}{err}");
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_gate_the_broker_answered_reads_as_passed_or_failed_with_its_full_sha() {
        let (world, _) = gating_world(&["test -f from-pr"]);
        let pr = push_file(&world, "feat/x", "from-pr");
        let other = push_file(&world, "feat/y", "elsewhere");
        let serving = world.serve(FakeHerdr::new(&[]));

        world.client().call(&gate(&pr[..12])).unwrap();
        world.client().call(&gate(&other)).unwrap();

        let read: Vec<_> = gates(&world.paths, "lead-h")
            .into_iter()
            .map(|g| (g.rev, g.state, g.started.is_some(), g.finished.is_some()))
            .collect();
        assert_eq!(
            read,
            [
                (pr, GateState::Passed, true, true),
                (other, GateState::Failed, true, true)
            ]
        );
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_gate_whose_lead_gave_up_while_it_runs_still_reads_running() {
        let release = tempfile::tempdir().unwrap();
        let wait = format!(
            "while [ ! -f {:?} ]; do sleep 0.05; done",
            release.path().join("go")
        );
        let (world, _) = gating_world(&[&wait]);
        let pr = push_file(&world, "feat/x", "from-pr");
        let serving = world.serve(FakeHerdr::new(&[]));
        let client = Client {
            answer_within: Some(Duration::from_secs(2)),
            ..world.client()
        };

        let gave_up = client.call(&gate(&pr)).unwrap_err();

        assert!(format!("{gave_up:#}").contains("may still be carrying it out"));
        let read: Vec<_> = gates(&world.paths, "lead-h")
            .into_iter()
            .map(|g| (g.rev, g.state, g.started.is_some()))
            .collect();
        assert_eq!(read, [(pr, GateState::Running, true)]);
        std::fs::write(release.path().join("go"), "").unwrap();
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_gate_that_errors_before_its_checks_reads_as_failed() {
        let (world, _) = gating_world(&["true"]);
        let pr = push_file(&world, "feat/x", "from-pr");
        let serving = world.serve(FakeHerdr::new(&[]));

        world
            .client()
            .call(&gate_onto(&pr, "feat/gone"))
            .unwrap_err();

        let read: Vec<_> = gates(&world.paths, "lead-h")
            .into_iter()
            .map(|g| (g.rev, g.state, g.finished.is_some()))
            .collect();
        assert_eq!(read, [(pr, GateState::Failed, true)]);
        world.retire("lead-h");
        serving.join().unwrap().0.unwrap();
    }

    #[test]
    fn a_started_gate_answered_with_a_refusal_reads_as_neither_running_nor_finished() {
        let world = World::new();
        let replies = replies_dir(&world.paths, "lead-h");
        std::fs::create_dir_all(&replies).unwrap();
        let id = "1700000000100000000-9";
        std::fs::write(
            replies.join(format!("{id}.started")),
            start_mark(&gate("aaa0000")),
        )
        .unwrap();
        write_reply(&replies, id, &Reply::Refused("lead-h is retired".into()));

        assert_eq!(gates(&world.paths, "lead-h"), []);
    }

    #[test]
    fn gates_read_requests_from_the_state_dir_and_replies_from_the_config_dir() {
        let (config, state) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let paths = Paths {
            state: state.path().into(),
            ..Paths::under(config.path())
        };
        let requests = state.path().join("broker/lead-h/requests");
        let replies = config.path().join("broker/lead-h/replies");
        std::fs::create_dir_all(&requests).unwrap();
        std::fs::create_dir_all(&replies).unwrap();
        let queued = serde_json::to_vec(&Request {
            op: gate("aaa0000"),
        })
        .unwrap();
        write_atomically(&requests, "1700000000100000000-9", &queued).unwrap();
        let answer = Reply::Done {
            out: "gate bbb0000 merged with main 0abc: pass".into(),
            err: String::new(),
            code: 0,
        };
        write_reply(&replies, "1700000000200000000-9", &answer);

        let read: Vec<_> = gates(&paths, "lead-h")
            .into_iter()
            .map(|g| (g.rev, g.state))
            .collect();

        assert_eq!(
            read,
            [
                ("aaa0000".into(), GateState::Queued),
                ("bbb0000".into(), GateState::Passed)
            ]
        );
    }

    #[test]
    fn gates_waiting_and_running_read_in_lane_order_and_other_requests_and_replies_are_skipped() {
        let world = World::new();
        let requests = requests_dir(&world.paths, "lead-h");
        let replies = replies_dir(&world.paths, "lead-h");
        std::fs::create_dir_all(&requests).unwrap();
        std::fs::create_dir_all(&replies).unwrap();
        let request = |id: &str, op: Op| {
            write_atomically(&requests, id, &serde_json::to_vec(&Request { op }).unwrap()).unwrap()
        };
        request("1700000000300000000-9", gate("ccc0000"));
        request("1700000000100000000-9", gate("aaa0000"));
        request("1700000000200000000-9", gate("bbb0000"));
        request("1700000000400000000-9", Op::RestartSelf);
        request("1700000000500000000-9", gate("not a sha"));
        std::fs::write(replies.join("1700000000100000000-9.started"), "").unwrap();
        let other = Reply::Done {
            out: "told b".into(),
            err: String::new(),
            code: 0,
        };
        write_reply(&replies, "1600000000000000000-9", &other);

        let read: Vec<_> = gates(&world.paths, "lead-h")
            .into_iter()
            .map(|g| (g.rev, g.state, g.queued))
            .collect();

        let at = |nanos: u64| Some(SystemTime::UNIX_EPOCH + Duration::from_nanos(nanos));
        assert_eq!(
            read,
            [
                (
                    "aaa0000".into(),
                    GateState::Running,
                    at(1700000000100000000)
                ),
                ("bbb0000".into(), GateState::Queued, at(1700000000200000000)),
                ("ccc0000".into(), GateState::Queued, at(1700000000300000000)),
            ]
        );
    }

    #[test]
    fn a_lead_without_broker_folders_has_no_gates() {
        let world = World::new();

        assert_eq!(gates(&world.paths, "nobody"), []);
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    const TELL: &str = r#"{"op":{"tell":{"name":"lh-1","text":"hi"}}}"#;

    #[test]
    fn a_junction_on_the_way_to_the_requests_folder_is_never_followed() {
        let root = tempfile::tempdir().unwrap();
        let victim = root.path().join("victim");
        std::fs::create_dir(&victim).unwrap();
        std::fs::create_dir(root.path().join("broker")).unwrap();
        crate::platform::link_dir(&victim, &root.path().join("broker/lead-h")).unwrap();

        let through = Dir::open(root.path(), &["broker", "lead-h", "requests"]);
        let onto = Dir::open(root.path(), &["broker", "lead-h"]);

        assert!(through.is_err());
        assert!(onto.is_err());
        assert_eq!(std::fs::read_dir(&victim).unwrap().count(), 0);
    }

    #[test]
    fn a_junction_and_a_hard_link_are_refused_and_removed_without_their_targets() {
        let root = tempfile::tempdir().unwrap();
        let requests = Dir::open(root.path(), &["broker", "lead-h", "requests"]).unwrap();
        let folder = root.path().join("broker/lead-h/requests");
        let secret = root.path().join("secret");
        std::fs::write(&secret, TELL).unwrap();
        let victim = root.path().join("victim");
        std::fs::create_dir(&victim).unwrap();
        std::fs::write(victim.join("kept.json"), TELL).unwrap();
        std::fs::hard_link(&secret, folder.join("hard.json")).unwrap();
        crate::platform::link_dir(&victim, &folder.join("junction.json")).unwrap();
        std::fs::write(folder.join("plain.json"), TELL).unwrap();
        std::fs::create_dir(folder.join("folder.json")).unwrap();

        let refusal = |name| format!("{:#}", requests.read_request(name).unwrap_err());

        assert_eq!(refusal("folder.json"), "not a request: not a plain file");
        assert_eq!(refusal("hard.json"), "not a request: not a plain file");
        assert_eq!(refusal("junction.json"), "not a request: not a plain file");
        assert!(matches!(requests.read_request("plain.json"), Ok(Some(_))));
        assert_eq!(
            requests.names().unwrap(),
            ["folder.json", "hard.json", "junction.json", "plain.json"]
        );
        for name in requests.names().unwrap() {
            requests.remove(&name);
            assert!(!requests.has(&name), "{name}");
        }
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 0);
        assert_eq!(std::fs::read_to_string(&secret).unwrap(), TELL);
        assert_eq!(
            std::fs::read_to_string(victim.join("kept.json")).unwrap(),
            TELL
        );
    }

    /// A requests folder under a fresh root, holding `0-001.json`, whose path comes back too.
    fn one_request() -> (tempfile::TempDir, Dir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let requests = Dir::open(root.path(), &["broker", "lead-h", "requests"]).unwrap();
        let path = root.path().join("broker/lead-h/requests/0-001.json");
        std::fs::write(&path, TELL).unwrap();
        (root, requests, path)
    }

    fn opened_to_remove(requests: &Dir, name: &str) -> std::fs::File {
        use windows_sys::Wdk::Storage::FileSystem::FILE_OPEN;
        windows_dir::open_at(&requests.0, name, windows_dir::REMOVING, FILE_OPEN, 0).unwrap()
    }

    fn held_without_sharing(path: &Path) -> std::fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(path)
            .unwrap()
    }

    #[test]
    fn a_request_held_without_sharing_is_left_for_a_later_round() {
        let (root, requests, _) = one_request();
        let name = format!("{}.json", new_id());
        let path = root.path().join("broker/lead-h/requests").join(&name);
        std::fs::write(&path, TELL).unwrap();
        let held = held_without_sharing(&path);

        let while_held = requests.read_request(&name);
        drop(held);

        assert!(matches!(while_held, Ok(None)), "{while_held:?}");
        let once_let_go = requests.read_request(&name);
        assert!(
            matches!(once_let_go, Ok(Some(Op::Tell { .. }))),
            "{once_let_go:?}"
        );
    }

    #[test]
    fn a_request_held_without_sharing_past_every_wait_is_refused() {
        let (_root, requests, path) = one_request();
        let held = held_without_sharing(&path);

        let while_held = requests.read_request("0-001.json");
        drop(held);

        let why = format!("{:#}", while_held.unwrap_err());
        assert!(
            why.starts_with(
                "not run: another process kept it open past the longest a lead waits for an answer"
            ),
            "{why}"
        );
    }

    #[test]
    fn a_tell_held_open_past_the_clients_wait_is_marked_withdrawn_and_an_older_broker_may_run_it() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::under(root.path());
        let _lock = take_lock(&paths, "lead-h").unwrap().unwrap();
        std::fs::write(lock_file(&paths, "lead-h"), format!("300\n{MARKS}\n")).unwrap();
        let client = Client {
            answer_within: Some(Duration::from_millis(500)),
            ..Client::for_lead(&paths, "lead-h")
        };
        let requests = requests_dir(&paths, "lead-h");
        let replies = replies_dir(&paths, "lead-h");
        std::fs::create_dir_all(&requests).unwrap();
        std::fs::create_dir_all(&replies).unwrap();
        let holding = std::thread::spawn(move || {
            let given_up = Instant::now() + Duration::from_secs(10);
            loop {
                assert!(
                    Instant::now() < given_up,
                    "the client never wrote its request"
                );
                let written = std::fs::read_dir(&requests).unwrap().find_map(|entry| {
                    let path = entry.unwrap().path();
                    let name = path.file_name()?.to_str()?;
                    (name.ends_with(".json") && !name.starts_with('.')).then_some(path)
                });
                if let Some(path) = written {
                    return held_without_sharing(&path);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });

        let err = format!("{:#}", client.call(&tell_op()).unwrap_err());
        drop(holding.join().unwrap());

        assert_eq!(files(&replies, ".withdrawn").len(), 1);
        assert!(
            err.starts_with(
                "lead-h's broker didn't start tell within 500ms, and it couldn't be withdrawn ("
            ),
            "{err}"
        );
        assert!(
            err.ends_with("so the broker may still run it; check before asking again"),
            "{err}"
        );
    }

    fn tell_op() -> Op {
        serde_json::from_str::<Request>(TELL).unwrap().op
    }

    const POLL: Duration = Duration::from_millis(10);

    /// Serves `lead-h` on a thread, with a herdr whose `lh-1` takes a tell.
    fn serve_telling(
        paths: &Paths,
        ledger: &crate::ledger::FileLedger,
    ) -> std::thread::JoinHandle<(Result<Served>, crate::herdr::fake::FakeHerdr)> {
        use crate::authority::{MemAuthority, MemGates, MemLocks, MemPaused, MemShepherd};
        const NO_PRS: crate::github::fake::FakePrs =
            crate::github::fake::FakePrs(Ok(crate::github::PrLookup::None));
        let (paths, ledger) = (paths.clone(), ledger.clone());
        std::thread::spawn(move || {
            let herdr = crate::herdr::fake::FakeHerdr::new(&[]).with_agent("lh-1");
            herdr.set_screen("w9:p9", crate::subagent_view::screens::MAIN_VIEW);
            let pid = std::process::id();
            let start = crate::process::ProcFs.start(pid).unwrap();
            let mailboxes = crate::report::local::dir(paths.state_dir());
            let host = Host {
                herdr: &herdr,
                procs: &crate::process::ProcFs,
                claude_dir: None,
                process: Process { pid, start },
                live: |session| session.into(),
                backgrounded: |_, _| None,
                spawn_waiter: |_, _| Ok(()),
                prs: &NO_PRS,
                lfs: &crate::lfs_lock::GitLfs,
                shepherd: &MemShepherd::default(),
                handoffs: &crate::authority::NoHandoffs,
                paused: &MemPaused::default(),
                locks: &MemLocks::default(),
                gates: &MemGates::default(),
                follow: None,
                leash: None,
                start_errors: false,
                path: None,
                elsewhere: None,
                reserve: None,
                gh: None,
            };
            let authority = MemAuthority::new(ledger).with_mailboxes(&mailboxes);
            let served = serve(&host, &authority, &paths, "lead-h", POLL, None);
            (served, herdr)
        })
    }

    fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        let given_up = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < given_up, "{what}");
            std::thread::sleep(POLL);
        }
    }

    #[test]
    fn a_request_held_without_delete_sharing_through_a_retire_and_a_restart_runs_once() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::under(root.path());
        let kept = sandbox::lead_file(&paths, "lead-h");
        std::fs::create_dir_all(kept.parent().unwrap()).unwrap();
        std::fs::write(&kept, r#"{"herd":"h","args":[]}"#).unwrap();
        let mut ledger = crate::ledger::FileLedger::new(root.path().join("ledger.json"));
        for (name, role) in [("lead-h", Some("lead")), ("lh-1", None)] {
            let record = serde_json::json!({
                "name": name, "pane_id": format!("p-{name}"), "session_id": null, "repo": "/r",
                "worktree": null, "workspace": "w1", "prompt": null, "prompt_sent": true,
                "created": "2026-11-01T00:00:00Z", "herd": "h", "role": role,
            });
            ledger
                .record(serde_json::from_value(record).unwrap())
                .unwrap();
        }
        let retired = |retired: bool| {
            ledger
                .clone()
                .update("lead-h", &mut |r| {
                    r.retired = retired;
                    Ok(())
                })
                .unwrap()
        };
        let request = requests_dir(&paths, "lead-h").join("0-001.json");
        std::fs::create_dir_all(request.parent().unwrap()).unwrap();
        std::fs::write(&request, TELL).unwrap();
        // The broker can read the request, but not remove it.
        let held = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(&request)
            .unwrap();
        let reply = replies_dir(&paths, "lead-h").join("0-001.json");

        let first = serve_telling(&paths, &ledger);
        wait_for("the request was never answered", || {
            reply.exists() || first.is_finished()
        });
        let answer = std::fs::read_to_string(&reply);
        retired(true);
        let (served, ran_first) = first.join().unwrap();
        assert_eq!(served.unwrap(), Served::Retired);
        let answer = answer.unwrap();
        assert!(request.exists());
        // Past keeping, so only the request still listed keeps it.
        std::fs::File::options()
            .write(true)
            .open(&reply)
            .unwrap()
            .set_modified(SystemTime::now() - REPLY_KEPT * 2)
            .unwrap();
        retired(false);
        let second = serve_telling(&paths, &ledger);
        wait_for("the second broker never started", || {
            running(&paths, "lead-h") || second.is_finished()
        });
        std::thread::sleep(POLL * 20);
        let kept = std::fs::read_to_string(&reply);
        let still_there = request.exists();
        drop(held);
        wait_for("the broker never removed the request", || !request.exists());
        retired(true);
        let (served, ran_second) = second.join().unwrap();

        assert_eq!(served.unwrap(), Served::Retired);
        assert!(still_there);
        assert_eq!(kept.unwrap(), answer);
        assert!(
            matches!(
                serde_json::from_str(&answer),
                Ok(Reply::Done { code: 0, .. })
            ),
            "{answer}"
        );
        assert_eq!(ran_first.prompts().len(), 1);
        assert!(ran_second.prompts().is_empty());
    }

    #[test]
    fn a_request_gone_before_it_is_read_is_left_unrefused() {
        let (_root, requests, path) = one_request();
        std::fs::remove_file(&path).unwrap();

        let gone = requests.read_request("0-001.json");

        assert!(matches!(gone, Ok(None)), "{gone:?}");
    }

    #[test]
    fn a_request_deleted_while_another_handle_is_open_is_left_unrefused() {
        let (_root, requests, path) = one_request();
        let entry = opened_to_remove(&requests, "0-001.json");
        windows_dir::mark_deleted(&entry).unwrap();

        let (listed, pending) = (
            requests.names().unwrap(),
            requests.read_request("0-001.json"),
        );
        drop(entry);

        assert_eq!(listed, ["0-001.json"]);
        assert!(matches!(pending, Ok(None)), "{pending:?}");
        assert!(!path.exists());
    }

    #[test]
    fn the_pre_posix_delete_removes_a_read_only_request() {
        let (_root, requests, path) = one_request();
        let mut read_only = std::fs::metadata(&path).unwrap().permissions();
        read_only.set_readonly(true);
        std::fs::set_permissions(&path, read_only).unwrap();

        let deleted = windows_dir::mark_deleted(&opened_to_remove(&requests, "0-001.json"));

        assert!(deleted.is_ok(), "{deleted:?}");
        assert!(!path.exists());
    }

    #[test]
    fn the_pre_posix_delete_leaves_a_read_only_hard_links_other_name_read_only() {
        let (root, requests, _) = one_request();
        let secret = root.path().join("secret");
        std::fs::write(&secret, TELL).unwrap();
        let mut read_only = std::fs::metadata(&secret).unwrap().permissions();
        read_only.set_readonly(true);
        std::fs::set_permissions(&secret, read_only).unwrap();
        let link = root.path().join("broker/lead-h/requests/hard.json");
        std::fs::hard_link(&secret, &link).unwrap();

        let deleted = windows_dir::mark_deleted(&opened_to_remove(&requests, "hard.json"));

        assert!(deleted.is_err());
        assert!(std::fs::metadata(&secret).unwrap().permissions().readonly());
    }

    #[test]
    fn a_folder_entry_is_removed_only_when_empty() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("full")).unwrap();
        std::fs::write(root.path().join("full/kept"), "").unwrap();
        std::fs::create_dir(root.path().join("empty")).unwrap();
        let dir = Dir::open(root.path(), &[]).unwrap();

        dir.remove("full");
        dir.remove("empty");

        assert!(root.path().join("full/kept").is_file());
        assert!(!root.path().join("empty").exists());
    }

    const IN_A_JOB: &str = "LOOPHERD_TEST_IN_A_JOB_WITHOUT_BREAKAWAY";

    #[test]
    fn a_job_that_refuses_breakaway_still_lets_a_detached_start_through() {
        let mut inner = std::process::Command::new(std::env::current_exe().unwrap());
        inner
            .args([
                "--exact",
                "broker::windows_tests::detached_start_inside_the_job",
                "--nocapture",
            ])
            .env(IN_A_JOB, "1");

        let out = crate::shell::run_tree_within(&mut inner, Duration::from_secs(60))
            .unwrap()
            .expect("the inner test finished");

        let said = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{said}");
        assert!(said.contains("1 passed"), "{said}");
    }

    const PIPED: &str = "LOOPHERD_TEST_STARTED_WITH_A_PIPE";

    #[test]
    fn a_detached_start_leaves_its_starters_output_pipe_to_close() {
        let started = Instant::now();

        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "broker::windows_tests::detached_start_of_a_long_child",
                "--nocapture",
            ])
            .env(PIPED, "1")
            .output()
            .unwrap();

        let said = String::from_utf8_lossy(&out.stdout);
        assert!(said.contains("1 passed"), "{said}");
        if let Some(pid) = said.lines().find_map(|l| l.strip_prefix("child pid ")) {
            let _ = process::terminate(pid.trim().parse().unwrap());
        }
        assert!(started.elapsed() < Duration::from_secs(15), "{said}");
    }

    /// Run by the test above with its stdout piped; elsewhere it has nothing to check.
    #[test]
    fn detached_start_of_a_long_child() {
        if std::env::var_os(PIPED).is_none() {
            return;
        }
        let mut ping = std::process::Command::new("ping.exe");
        ping.args(["-n", "30", "127.0.0.1"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());

        #[allow(clippy::zombie_processes)] // Left running on purpose; Windows keeps no zombies.
        let child = spawn_detached(&mut ping).unwrap();

        println!("child pid {}", child.id());
    }

    /// Runs inside the job the test above starts it in; elsewhere it has nothing to check.
    #[test]
    fn detached_start_inside_the_job() {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_BREAKAWAY_FROM_JOB;
        if std::env::var_os(IN_A_JOB).is_none() {
            return;
        }
        let exit = || {
            let mut command = std::process::Command::new("cmd.exe");
            command.args(["/c", "exit", "0"]);
            command
        };
        let breakaway = exit().creation_flags(CREATE_BREAKAWAY_FROM_JOB).spawn();
        assert_eq!(
            breakaway.unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );

        let status = spawn_detached(&mut exit()).unwrap().wait().unwrap();

        assert!(status.success());
    }

    const CONSOLE_CHECK: &str = "LOOPHERD_TEST_STARTED_BY_A_BROKER";

    #[test]
    fn a_detached_start_shares_its_hidden_console_with_its_children() {
        let mut inner = std::process::Command::new(std::env::current_exe().unwrap());
        inner
            .args([
                "--exact",
                "broker::windows_tests::console_of_a_detached_start",
                "--nocapture",
            ])
            .env(CONSOLE_CHECK, "1")
            .stdout(std::process::Stdio::piped());

        let mut child = spawn_detached(&mut inner).unwrap();
        let given_up = Instant::now() + Duration::from_secs(30);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() > given_up {
                let _ = child.kill();
                panic!("the child never exited");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let out = child.wait_with_output().unwrap();

        let said = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{said}");
        assert!(said.contains("1 passed"), "{said}");
    }

    /// Run by the test above; elsewhere it has nothing to check.
    #[test]
    fn console_of_a_detached_start() {
        if std::env::var_os(CONSOLE_CHECK).is_none() {
            return;
        }
        assert!(crate::process::alone_on_a_hidden_console_its_children_share());
    }
}
