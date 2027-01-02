//! `loopherd restart`: give a member that handed off a fresh session in the
//! same pane, which resumes from its handoff file (D20).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail};

use crate::authority::Handoffs;
use crate::continuation::follow_recorded;
use crate::herd::Paths;
use crate::herdr::{AgentStatus, Herdr};
use crate::lead::{LeadPrompt, rendered};
use crate::ledger::{Ledger, Process};
use crate::lock::Lock;
use crate::process::Procs;
use crate::report::{Body, Entry, Mailboxes, SinceHandoff, member_of_own_pane};
use crate::sandbox::{self, Running};
use crate::shell::quote;
use crate::subagent_view::ensure_main_view;

pub struct RestartRequest<'a> {
    /// Resolves a session to the one Claude continued it in.
    pub live: &'a dyn Fn(&str) -> String,
    /// Names a session running in the background, which `live` isn't followed into.
    pub backgrounded: &'a dyn Fn(&str, &Path) -> Option<String>,
    pub name: &'a str,
    /// Restart even if the member isn't finished since its handoff.
    pub force: bool,
    /// Skip the `/clear` and its wait, for a pane already showing a cleared session.
    pub resume_only: bool,
    /// `$HERDR_PANE_ID` of the caller; a member can't restart itself mid-turn.
    pub own_pane: Option<&'a str>,
    /// The caller and its ancestors, which carry a moved member's old pane id.
    pub own_lineage: &'a [Process],
    /// Reads a pane's shell process from herdr.
    pub pane_shell: &'a dyn Fn(&str) -> Result<Option<Process>>,
    /// loopherd's state dir, holding the `restarts/` claims.
    pub state: &'a Path,
    pub mailboxes: &'a dyn Mailboxes,
    pub handoffs: &'a dyn Handoffs,
    /// Where a lead's switches and review-round limit are read from.
    pub paths: &'a Paths,
    /// Reads a lead's live Claude, to judge the flags it runs with.
    pub procs: &'a dyn Procs,
    /// Refuses a lead any member but its own herd's.
    pub guard: &'a sandbox::Guard,
    /// How long to wait for the SessionStart hook to record the new session.
    pub settle_timeout: Duration,
    pub poll: Duration,
}

/// Sends `/clear` to the member, waits for its ledger entry to move to the
/// new session, records the session Claude continued that one in and the
/// pane and tab it runs in, marks a
/// start in its mailbox, then prompts it to read its handoff. Refuses a pane
/// showing a subagent's view, where `/clear` opens a dialog instead. Refuses,
/// without `force`, unless it reported a handoff since its last start, its
/// last stop since is `finished` with nothing in flight, and herdr shows it
/// idle or done. With `resume_only` it sends no `/clear` and keeps the
/// session the ledger has, for a pane a timed-out restart already cleared;
/// without `force` it refuses unless something shows a `/clear` came first,
/// and it warns when the ledger still has the session from before it, or the
/// member stopped again after the `/clear` was sent. An
/// attended member's ledger entry records the restart first, and nothing is
/// sent when it can't.
pub fn restart(
    herdr: &dyn Herdr,
    ledger: &mut dyn Ledger,
    req: &RestartRequest,
    now: SystemTime,
) -> Result<String> {
    restart_since(herdr, ledger, req, now, None)
}

/// [`restart`], refusing as [`Refusal::Cleared`] when a restart has counted a
/// `/clear` since the count read `clears_before`. It compares under the restart
/// lock, so no other restart's `/clear` lands between the check and its own.
fn restart_since(
    herdr: &dyn Herdr,
    ledger: &mut dyn Ledger,
    req: &RestartRequest,
    now: SystemTime,
    clears_before: Option<u64>,
) -> Result<String> {
    let name = req.name;
    let record = ledger
        .entries()?
        .remove(name)
        .ok_or_else(|| anyhow!("{name} is not in the ledger"))?;
    if record.retired {
        bail!("{name} is retired");
    }
    crate::retire::refuse_hosted_elsewhere(&record, ledger.host())?;
    if let Some(why) = req.guard.caller_refusal(&record)? {
        bail!("refused: {why}");
    }
    let socket = herdr.socket();
    match &record.socket {
        None => bail!(
            "{name} was recorded without a herdr socket, so loopherd can't follow its /clear; retire it and add it again"
        ),
        Some(theirs) if socket.as_ref().is_some_and(|ours| ours != theirs) => bail!(
            "{name} is in the herdr at {}, not this one",
            theirs.display()
        ),
        Some(_) => {}
    }
    let _running = take(req.state, name, "restart")?
        .ok_or_else(|| Refusal::Busy(format!("a restart of {name} is already running")))?;
    clear_revive_mark(req.state, name)?;
    if req
        .own_pane
        .is_some_and(|pane| record.is_own_pane(pane, req.own_lineage))
    {
        match record.is_lead() {
            true => bail!(
                "{name} can't restart itself mid-turn; run `loopherd restart --self` to restart once this turn ends"
            ),
            false => {
                bail!("{name} can't restart itself; whoever reads its handoff line restarts it")
            }
        }
    }
    let Some(handoff) = req.handoffs.find(name) else {
        return Err(Refusal::NoHandoff(req.handoffs.missing(name)).into());
    };
    if let Some(before) = clears_before
        && clears_sent(req.state, name)? != before
    {
        return Err(Refusal::Cleared(handoff_unused(name)).into());
    }
    let agent = herdr
        .agents()?
        .into_iter()
        .find(|a| a.name.as_deref() == Some(name))
        .ok_or_else(|| {
            Refusal::NotReady(format!(
                "no live agent is named {name}; run loopherd revive first"
            ))
        })?;
    if agent.status == AgentStatus::Blocked {
        return Err(Refusal::NotReady(format!(
            "{name} is blocked: answer it in pane {} first",
            agent.pane_id
        ))
        .into());
    }
    if !req.force
        && let Some(why) = unfinished(req.mailboxes, name, agent.status)?
    {
        // A lead can't force a restart; its broker refuses --force.
        let why = match req.guard.for_lead() {
            true => why,
            false => format!("{why}; pass --force to restart it anyway"),
        };
        return Err(Refusal::NotReady(why).into());
    }
    let uncleared_in = match req.resume_only {
        true => Some(check_cleared(req, record.session_id.as_deref(), &handoff)?),
        false => None,
    };
    // The record kept beside its sandbox settings, which the lead can't write, wins over the ledger.
    let herd = match sandbox::Lead::kept(req.paths, name).context("sandbox")? {
        Some(kept) => Some(kept.herd),
        None if !record.is_lead() => None,
        None => Some(
            record
                .herd
                .clone()
                .with_context(|| format!("{name} is a lead with no herd recorded"))?,
        ),
    };
    let (lead, running) = match &herd {
        None => (None, None),
        Some(herd) => {
            let worktree = record.worktree.as_ref().unwrap_or(&record.repo);
            let prompt = rendered(req.paths, herd, name, worktree)
                .with_context(|| format!("{name}'s prompt, from herd {herd}"))?;
            let running =
                sandbox::check_running(req.paths, req.procs, &record, herd).context("sandbox")?;
            (Some(prompt), Some(running))
        }
    };
    let (unsandboxed, warnings) = match running {
        None => crate::worker_sandbox::check_running(req.paths, req.procs, &record)
            .context("sandbox")?,
        Some(Running::Sandboxed(warnings)) => {
            sandbox::create_state(req.paths, name).context("sandbox")?;
            (None, warnings)
        }
        Some(Running::HookOnly(generic, mut warnings)) => {
            // /clear doesn't relaunch Claude, so the reason recorded at launch still holds.
            let why = record.unsandboxed.clone().unwrap_or(generic);
            warnings.push(sandbox::hook_only_warning(name, &why));
            (Some(why), warnings)
        }
    };
    let pane = &agent.pane_id;
    ensure_main_view(
        herdr,
        name,
        pane,
        "and /clear there doesn't reach the main conversation",
        &format!("run loopherd restart {name} again"),
    )?;
    let lead = lead.as_ref();
    // Before the /clear, since the start entry after it may fail to append.
    if record.attended.is_some() {
        ledger
            .update(name, &mut |current| {
                current.restarted_at = Some(humantime::format_rfc3339_nanos(now).to_string());
                Ok(())
            })
            .with_context(|| {
                format!(
                    "{name} is attended and its ledger entry can't record this restart, so nothing was sent to it"
                )
            })?;
    }
    let new = match req.resume_only {
        true => None,
        false => Some(clear(
            herdr,
            ledger,
            req,
            record.session_id,
            pane,
            &handoff,
        )?),
    };
    let entries = ledger.entries()?;
    let current = entries
        .get(name)
        .ok_or_else(|| anyhow!("{name} left the ledger during the restart"))?;
    let live = follow_recorded(ledger, &entries, current, req.live, req.backgrounded)?
        .unwrap_or_else(|| current.clone())
        .session_id
        .or(new)
        .unwrap_or_else(|| "unset".into());
    // Judged by the session just recorded, since a /clear can continue the old one in the new.
    let missed_clear = uncleared_in.map_or(vec![], |old| old.warnings(name, &live, req.live));
    // Moved aside once the new session is confirmed, so no later restart resumes from it.
    let aside = req.handoffs.set_aside(name, &handoff)?;
    // One left behind is older than the next handoff, so it counts for nothing.
    let _ = forget_clear(req.mailboxes, name);
    let read = aside.prev;
    let shell = (current.pane_id != agent.pane_id && current.env_pane_id.is_none())
        .then(|| (req.pane_shell)(&agent.pane_id));
    let unrecorded = ledger.update(name, &mut |current| {
        // Its agent keeps the recorded id in `$HERDR_PANE_ID`, as after a missed move hook.
        if current.pane_id != agent.pane_id {
            let recorded = std::mem::take(&mut current.pane_id);
            if current.env_pane_id.is_none() {
                current.env_pane_id = Some(recorded);
                current.env_pane_shell = shell.as_ref().and_then(|s| *s.as_ref().ok()?);
            }
        }
        current.pane_id = agent.pane_id.clone();
        current.tab_id = Some(agent.tab_id.clone());
        current.unsandboxed = unsandboxed.clone();
        Ok(())
    });
    // The handoff is already set aside, so the resume prompt is the only way back.
    let unrecorded = unrecorded
        .err()
        .map(|e| format!("its ledger entry wasn't updated with its pane: {e:#}"));
    let uncleared = ledger
        .started(req.mailboxes, name, now, false)
        .unwrap_or_else(|e| Some(format!("no start entry in its mailbox: {e:#}")));
    herdr.prompt(name, &resume_prompt(lead, &read))?;
    let unread = match shell {
        Some(Err(e)) => {
            format!("; its shell couldn't be read ({e:#}), so its old pane id matches no process")
        }
        Some(Ok(None)) => {
            "; herdr reports no shell for its pane, so its old pane id matches no process".into()
        }
        _ => String::new(),
    };
    let warning: String = warnings
        .iter()
        .chain(&aside.warning)
        .chain(&unrecorded)
        .chain(&uncleared)
        .chain(&missed_clear)
        .map(|w| format!("\nwarning: {w}"))
        .collect();
    let done = match req.resume_only {
        true => "resumed",
        false => "restarted",
    };
    Ok(format!(
        "{done} {name} in session {live}; prompted it to read {}{unread}{warning}",
        read.display()
    ))
}

/// Sends `/clear` and waits for the ledger to record the new session.
fn clear(
    herdr: &dyn Herdr,
    ledger: &dyn Ledger,
    req: &RestartRequest,
    old: Option<String>,
    pane: &str,
    handoff: &Path,
) -> Result<String> {
    let name = req.name;
    let old_live = old.as_deref().map(req.live);
    // Neither may stop a forced restart, which reads no mailbox.
    let earlier = sent_clear(req, handoff).ok().flatten();
    let stop = last_stop(req.mailboxes, name).ok();
    let sent = SentClear {
        old: old.clone(),
        old_live: old_live.clone(),
        last_stop: stop.map(|stop| stop.map_or(String::new(), |(at, _)| at)),
        at: SystemTime::now(),
    };
    count_clear(req.state, name)?;
    // Marked before it's sent, so a restart killed while it waits still leaves it.
    let marks = req.mailboxes.marks();
    marks.write(name, CLEAR_SENT, &sent.text())?;
    // An earlier restart's /clear may have landed unseen, whatever became of this one.
    let unmark = || match &earlier {
        // Gone when the member moved to another session meanwhile. Written back
        // it looks new, so a handoff finished since the earlier /clear drops it.
        Some(earlier)
            if marks.exists(name, CLEAR_SENT)
                && req
                    .handoffs
                    .written_at(handoff)
                    .is_ok_and(|written| written.is_none_or(|w| w <= earlier.at)) =>
        {
            marks.write(name, CLEAR_SENT, &earlier.text())
        }
        _ => forget_clear(req.mailboxes, name),
    };
    if let Err(e) = herdr.prompt(name, "/clear") {
        let _ = unmark();
        return Err(e);
    }
    let new = wait_for_new_session(ledger, name, old.as_deref(), old_live, req);
    if let Err(e) = &new {
        // A narrow pane wraps the dialog's text inside its box.
        let shows_dialog = herdr.visible_text(pane).is_ok_and(|t| {
            t.replace('│', " ")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .contains(CLEAR_DIALOG)
        });
        if shows_dialog {
            let _ = unmark();
            bail!(
                "{e:#}: {name}'s pane {pane} shows Claude's \"{CLEAR_DIALOG}\" dialog, so it was in a subagent's view. \
                 No handoff prompt was sent and the handoff is still at {}. Pick Cancel, switch the pane back to the \
                 main conversation, then run loopherd restart {name} again.",
                handoff.display()
            );
        }
        bail!(
            "{e:#}: the /clear may be queued behind a running turn, or loopherd's SessionStart hook isn't installed. \
             No handoff prompt was sent and the handoff is still at {}. Once {name}'s pane shows a cleared session, \
             run: loopherd restart --resume-prompt-only {}",
            handoff.display(),
            quote(name)
        );
    }
    new
}

/// What a `resume_only` restart found that its `/clear` may not have emptied;
/// empty when the SessionStart hook saw a `/clear` land since the last stop.
#[derive(Default)]
struct BeforeClear {
    /// The sessions its member had before the `/clear`.
    sessions: Vec<String>,
    /// That the member may have gone on since the `/clear` was sent.
    went_on: Option<String>,
    /// The session Claude has continued the old one in, by a `/clear` or not.
    continued: Option<String>,
}

impl BeforeClear {
    /// The warnings due once the ledger records `session` for `name`: that it's
    /// one from before the `/clear`, as it is without a SessionStart hook, or
    /// one it was continued in; and that the member went on after the `/clear`
    /// was sent.
    fn warnings(self, name: &str, session: &str, live: &dyn Fn(&str) -> String) -> Vec<String> {
        let stale = self.sessions.iter().any(|s| s == session).then(|| {
            format!(
                "{name}'s ledger session is still {session}, from before the /clear, so a later revive would resume \
                 the old conversation. If loopherd's SessionStart hook isn't installed, run loopherd \
                 install-hook; then, if loopherd doctor says that session differs from herdr's, set {name}'s \
                 session_id as it says"
            )
        });
        let continued = self
            .continued
            .filter(|c| stale.is_none() && *c == live(session))
            .map(|_| {
                format!(
                    "{name}'s ledger session {session} continues its old one, and nothing shows a \
                     /clear since it last stopped; if its pane didn't show a cleared session, the handoff prompt went into \
                     the old conversation"
                )
            });
        stale
            .into_iter()
            .chain(continued)
            .chain(self.went_on)
            .collect()
    }
}

/// Refuses a `resume_only` restart, unless forced, when nothing shows `req.name`
/// was cleared since `handoff`: no restart sent a `/clear` it didn't see land,
/// and the ledger's session isn't one the SessionStart hook saw a `/clear`
/// start since its last stop; a `/branch` or `/resume` moves it too.
fn check_cleared(
    req: &RestartRequest,
    session: Option<&str>,
    handoff: &Path,
) -> Result<BeforeClear> {
    let name = req.name;
    let sent = sent_clear(req, handoff)?;
    let in_progress = "if its pane didn't show a cleared session, the handoff prompt went into a \
                       conversation still in progress";
    let (stop, unread) = match last_stop(req.mailboxes, name) {
        Ok(stop) => (stop, None),
        Err(e) if req.force => (
            None,
            Some(format!(
                "when {name} last stopped can't be read ({e:#}); {in_progress}"
            )),
        ),
        Err(e) => return Err(e),
    };
    if unread.is_none() && landed_since(req, stop.as_ref(), session)? {
        return Ok(BeforeClear::default());
    }
    if let Some(sent) = sent {
        let went_on = stop.filter(|(at, _)| sent.stopped_since(at)).map(|(_, stopped_in)| {
            let stopped_in = stopped_in.map_or(String::new(), |s| format!(" in session {s}"));
            format!(
                "{name} stopped{stopped_in} after a restart sent it a /clear, and nothing shows a /clear \
                 since that stop; {in_progress}"
            )
        });
        return Ok(BeforeClear {
            continued: sent
                .old
                .as_deref()
                .map(req.live)
                .filter(|_| unread.is_none()),
            went_on: unread.or(went_on),
            sessions: sent.old.into_iter().chain(sent.old_live).collect(),
        });
    }
    if !req.force {
        // A lead can't force a restart; its broker refuses --force.
        let hint = match req.guard.for_lead() {
            true => "",
            false => {
                "; if its pane does show a cleared session, pass --force to send the handoff prompt anyway"
            }
        };
        return Err(Refusal::NotReady(format!(
            "nothing shows {name} was cleared since its handoff and left so: no restart has timed out since that handoff \
             was last written with a /clear that could have cleared its current session, and loopherd's \
             SessionStart hook saw no /clear since its last stop, or saw it move to another session after \
             one; run loopherd restart {}, which clears it first{hint}",
            quote(name)
        ))
        .into());
    }
    let stopped_in = stop.and_then(|(_, session)| session);
    Ok(BeforeClear {
        continued: stopped_in.as_deref().map(req.live),
        sessions: stopped_in.into_iter().collect(),
        went_on: unread,
    })
}

/// Whether the SessionStart hook saw a `/clear` start `session` after `stop`,
/// the member's last.
fn landed_since(
    req: &RestartRequest,
    stop: Option<&(String, Option<String>)>,
    session: Option<&str>,
) -> Result<bool> {
    let marks = req.mailboxes.marks();
    let (Some(landed), Some(session)) = (marks.read(req.name, CLEAR_LANDED)?, session) else {
        return Ok(false);
    };
    let live = (req.live)(&landed);
    if live != (req.live)(session) {
        return Ok(false);
    }
    let Some((at, stopped_in)) = stop else {
        return Ok(true);
    };
    if let Some(stopped_in) = stopped_in {
        if *stopped_in == landed || *stopped_in == live {
            return Ok(false);
        }
        if (req.live)(stopped_in) != live {
            return Ok(true);
        }
    }
    // The stop names no session, the /clear continued the one it names, or that one is
    // partway along the cleared session's own continuations: only the times tell.
    let stopped = humantime::parse_rfc3339(at).ok();
    let landed = marks.stamp(req.name, CLEAR_LANDED)?.map(|s| s.modified);
    Ok(stopped
        .zip(landed)
        .is_some_and(|(stopped, landed)| stopped < landed))
}

/// When `name` last stopped, and in which session if its entry says.
fn last_stop(mailboxes: &dyn Mailboxes, name: &str) -> Result<Option<(String, Option<String>)>> {
    let (entries, skipped) = mailboxes.history(name)?;
    if let Some(unreadable) = skipped.unreadable_flat_file {
        return Err(unreadable);
    }
    // An older release may still append to the flat file, which reads first.
    Ok(entries
        .into_iter()
        .filter_map(|e| match e.body {
            Body::Stop(stop) => Some((e.at, stop.session)),
            _ => None,
        })
        .max_by(|(a, _), (b, _)| a.cmp(b)))
}

/// Whether `name`'s handoff waits for a plain restart: its file is there and
/// it stopped finished since reporting it. Neither herdr's status nor its herd's pause is read.
pub fn handoff_waiting(
    mailboxes: &dyn Mailboxes,
    handoffs: &dyn Handoffs,
    name: &str,
) -> Result<bool> {
    Ok(handoffs.find(name).is_some() && not_handed_off(mailboxes, name)?.is_none())
}

/// Why `name` hasn't handed off cleanly: it must have reported a handoff
/// since its last start, then stopped finished with nothing in flight.
fn not_handed_off(mailboxes: &dyn Mailboxes, name: &str) -> Result<Option<String>> {
    Ok(match mailboxes.since_handoff(name)? {
        SinceHandoff::None => Some(format!(
            "{name} hasn't handed off since it started (after a revive, check `loopherd reports --all {name}` for its handoff)"
        )),
        SinceHandoff::NotStopped => Some(format!("{name} hasn't stopped since its handoff")),
        SinceHandoff::Stopped(stop) if stop.error.is_some() || stop.pending().is_some() => {
            Some(format!(
                "{name} isn't finished: its last stop reads `{}`",
                stop.describe()
            ))
        }
        SinceHandoff::Stopped(_) => None,
    })
}

/// Why `name` can't be restarted without `--force` yet, if anything: it must
/// have handed off cleanly and show idle or done in herdr.
fn unfinished(
    mailboxes: &dyn Mailboxes,
    name: &str,
    status: AgentStatus,
) -> Result<Option<String>> {
    if let Some(why) = not_handed_off(mailboxes, name)? {
        return Ok(Some(why));
    }
    Ok((!matches!(status, AgentStatus::Idle | AgentStatus::Done))
        .then(|| format!("{name} is {} in herdr", status.as_str())))
}

/// A restart that sent nothing, for a reason a waiter acts on.
#[derive(Debug)]
enum Refusal {
    /// Another restart of the member holds its lock.
    Busy(String),
    NoHandoff(String),
    /// Another restart may have sent `/clear` since the waiter's claim was taken.
    Cleared(String),
    /// Blocked, unfinished or missing in herdr: may pass on a later try.
    NotReady(String),
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let (Refusal::Busy(why)
        | Refusal::NoHandoff(why)
        | Refusal::Cleared(why)
        | Refusal::NotReady(why)) = self;
        f.write_str(why)
    }
}

impl std::error::Error for Refusal {}

#[derive(Debug)]
pub enum Waited {
    Restarted,
    /// Another restart got there first.
    RestartedElsewhere,
    /// Left a note in the member's mailbox naming why.
    GaveUp,
}

/// A self-restart's waiter: polls every `every` until `req.name` is finished
/// since its handoff, then runs the restart with every non-forced check. Gives
/// up after `give_up`, on a failed restart, or on any error, with a note in
/// its mailbox; exits quietly once another restart has used the handoff.
/// `clears_before` is [`Scheduled::clears`]; without one, as from an older
/// loopherd, the waiter counts from its own start.
pub fn wait_then_restart(
    herdr: &dyn Herdr,
    ledger: &mut dyn Ledger,
    req: &RestartRequest,
    clears_before: Option<u64>,
    give_up: Duration,
    every: Duration,
) -> Result<Waited> {
    let pause = || std::thread::sleep(every);
    wait_paced(herdr, ledger, req, clears_before, give_up, &pause, &|| {})
}

/// [`wait_then_restart`], calling `pause` between polls and `between_reads`
/// between its reports read and handoff read.
fn wait_paced(
    herdr: &dyn Herdr,
    ledger: &mut dyn Ledger,
    req: &RestartRequest,
    clears_before: Option<u64>,
    give_up: Duration,
    pause: &dyn Fn(),
    between_reads: &dyn Fn(),
) -> Result<Waited> {
    let req = RestartRequest {
        force: false,
        resume_only: false,
        own_pane: None,
        own_lineage: &[],
        ..*req
    };
    match poll_then_restart(
        herdr,
        ledger,
        &req,
        clears_before,
        give_up,
        pause,
        between_reads,
    ) {
        Ok(Ok(waited)) => Ok(waited),
        Ok(Err(why)) => gave_up(&req, why),
        Err(e) => gave_up(&req, format!("self-restart failed: {e:#}")),
    }
}

/// `Ok(Err(why))` when the waiter gives up for `why`.
fn poll_then_restart(
    herdr: &dyn Herdr,
    ledger: &mut dyn Ledger,
    req: &RestartRequest,
    clears_before: Option<u64>,
    give_up: Duration,
    pause: &dyn Fn(),
    between_reads: &dyn Fn(),
) -> Result<Result<Waited, String>> {
    let name = req.name;
    let waiting_handoff = || req.handoffs.find(name);
    let deadline = Instant::now() + give_up;
    // Room for a running restart to settle before the waiter stops on it.
    let busy_deadline = deadline + 2 * req.settle_timeout;
    let mut saw_busy = false;
    let clears_before = match clears_before {
        Some(claimed) => claimed,
        None => clears_sent(req.state, name)?,
    };
    let gave_up = |waiting: &str| {
        format!(
            "self-restart gave up after {}: {waiting}. Its handoff is still in place; run loopherd restart {name} once it's finished.",
            humantime::format_duration(give_up)
        )
    };
    loop {
        if saw_busy {
            // Locked, so the handoff check can't race the other restart's rename.
            match take(req.state, name, "restart")? {
                // A restart that sent /clear and failed may have come before the revive.
                Some(_free)
                    if last_held_by_revive(req.state, name)
                        && clears_sent(req.state, name)? == clears_before =>
                {
                    saw_busy = false;
                    continue;
                }
                Some(_free) if waiting_handoff().is_some() => {
                    return Ok(Err(handoff_unused(name)));
                }
                Some(_free) => return Ok(Ok(Waited::RestartedElsewhere)),
                None if Instant::now() >= busy_deadline => {
                    return Ok(Err(gave_up(&format!(
                        "a restart of {name} is already running"
                    ))));
                }
                None => {
                    pause();
                    continue;
                }
            }
        }
        // Reports first: a restart moves the handoff aside before it logs the
        // start, so a start seen here means the handoff is gone.
        let since = req.mailboxes.since_handoff(name)?;
        between_reads();
        let Some(handoff) = waiting_handoff() else {
            return Ok(Ok(Waited::RestartedElsewhere));
        };
        if since == SinceHandoff::None {
            return Ok(Err(format!(
                "self-restart stopped: {name} started again since its handoff (a revive?) and its handoff is \
                 still at {}. Check `loopherd reports --all {name}`; restarting it now takes --force.",
                handoff.display()
            )));
        }
        let waiting = match waiting_on(herdr, req) {
            Ok(Some(why)) => why,
            Ok(None) => {
                match restart_since(herdr, ledger, req, SystemTime::now(), Some(clears_before)) {
                    Ok(restarted) => {
                        // Nobody reads a waiter's output, so its warnings go to the mailbox.
                        if restarted.contains("\nwarning: ") {
                            let note = Entry::new(
                                SystemTime::now(),
                                Body::Note {
                                    text: format!("self-restart: {restarted}"),
                                },
                            );
                            // The restart is done; a lost note mustn't read as a failed one.
                            let _ = req.mailboxes.append(name, &note);
                        }
                        return Ok(Ok(Waited::Restarted));
                    }
                    Err(e) => match e.downcast_ref::<Refusal>() {
                        Some(Refusal::Busy(_)) => {
                            saw_busy = true;
                            continue;
                        }
                        Some(Refusal::NoHandoff(_)) => return Ok(Ok(Waited::RestartedElsewhere)),
                        Some(Refusal::Cleared(why)) => return Ok(Err(why.clone())),
                        Some(Refusal::NotReady(why)) => why.clone(),
                        None => return Ok(Err(format!("self-restart failed: {e:#}"))),
                    },
                }
            }
            Err(e) => format!("{e:#}"),
        };
        if Instant::now() >= deadline {
            return Ok(Err(gave_up(&waiting)));
        }
        pause();
    }
}

/// Why a waiter stops once another restart left `name`'s handoff in place.
fn handoff_unused(name: &str) -> String {
    let quoted = quote(name);
    format!(
        "self-restart stopped: another restart of {name} ended without using its handoff, \
         and may have sent /clear. Its handoff is still in place. If its pane shows a cleared \
         session, run loopherd restart --resume-prompt-only {quoted}; if not, run loopherd restart \
         {quoted} once it's finished."
    )
}

fn waiting_on(herdr: &dyn Herdr, req: &RestartRequest) -> Result<Option<String>> {
    let name = req.name;
    let Some(agent) = herdr
        .agents()?
        .into_iter()
        .find(|a| a.name.as_deref() == Some(name))
    else {
        return Ok(Some(format!("no live agent is named {name}")));
    };
    if agent.status == AgentStatus::Blocked {
        return Ok(Some(format!("{name} is blocked in pane {}", agent.pane_id)));
    }
    unfinished(req.mailboxes, name, agent.status)
}

fn gave_up(req: &RestartRequest, text: String) -> Result<Waited> {
    let note = Entry::new(SystemTime::now(), Body::Note { text });
    req.mailboxes.append(req.name, &note)?;
    Ok(Waited::GaveUp)
}

/// A self-restart claimed for a member, held until its waiter exits.
pub struct Scheduled {
    pub name: String,
    pub waiter: Lock,
    /// The `/clear`s counted as the claim was taken. A restart that counts one
    /// after that, even before the waiter runs, stops the waiter.
    pub clears: u64,
    pub message: String,
}

/// How long a self-restart waits for the member's `finished` stop.
pub const SELF_RESTART_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Claims a self-restart for the member in `own_pane`, which must have a
/// handoff file and a `handoff` report since its last start. Only one waiter
/// per member holds the claim; the caller hands `waiter` to it.
pub fn schedule_self(
    herdr: &dyn Herdr,
    ledger: &dyn Ledger,
    own_pane: Option<&str>,
    own_lineage: &[Process],
    state: &Path,
    mailboxes: &dyn Mailboxes,
    handoffs: &dyn Handoffs,
) -> Result<Scheduled> {
    let pane = own_pane.ok_or_else(|| {
        anyhow!(
            "loopherd restart --self runs only in a member's own pane ($HERDR_PANE_ID is unset)"
        )
    })?;
    let entries = ledger.entries()?;
    let member = member_of_own_pane(
        &entries,
        pane,
        own_lineage,
        herdr.socket().as_deref(),
        ledger.host(),
    )
        .ok_or_else(|| {
            anyhow!(
                "no member runs in pane {pane} of this herdr, and no shepherd handoff is recorded for this pane and Claude"
            )
        })?;
    schedule_member(member, state, mailboxes, handoffs)
}

/// Claims a self-restart for `member`, as [`schedule_self`] does once it has
/// found the member in its own pane.
pub fn schedule_member(
    member: &crate::ledger::AgentRecord,
    state: &Path,
    mailboxes: &dyn Mailboxes,
    handoffs: &dyn Handoffs,
) -> Result<Scheduled> {
    let name = member.name.clone();
    if !member.is_lead() {
        bail!("{name} isn't a lead; whoever reads its handoff line restarts it");
    }
    if handoffs.find(&name).is_none() {
        bail!("{}", handoffs.missing(&name));
    }
    match mailboxes.since_handoff(&name)? {
        SinceHandoff::None => bail!(
            "{name} hasn't reported --kind handoff since it started; write its handoff, report it, then run this"
        ),
        // Its waiter would take that earlier stop for this turn's end.
        SinceHandoff::Stopped(_) => bail!(
            "{name} already stopped since its handoff; report --kind handoff again, then run this in the same turn"
        ),
        SinceHandoff::NotStopped => {}
    }
    // Read first, so none counted while the claim is taken is missed.
    let clears = clears_sent(state, &name)?;
    let waiter = take(state, &name, "waiter")?
        .ok_or_else(|| anyhow!("{name} already has a restart waiting for its stop"))?;
    let message = format!(
        "{name} restarts in this pane once its stop after the handoff reads finished and herdr shows it idle or done, \
         giving up after {} minutes with a note in its mailbox. End your turn now.",
        SELF_RESTART_TIMEOUT.as_secs() / 60
    );
    Ok(Scheduled {
        name,
        waiter,
        clears,
        message,
    })
}

/// Takes over the self-restart claim for `name` that `restart --self` passed
/// down as `fd`, refusing any descriptor that isn't that held lock file.
#[cfg(unix)]
pub fn adopt_claim(state: &Path, name: &str, fd: std::os::fd::RawFd) -> Result<Lock> {
    use std::os::fd::FromRawFd;
    use std::os::unix::fs::MetadataExt;
    let not_held = || anyhow!("this process doesn't hold {name}'s self-restart claim");
    // SAFETY: fstat only reads the descriptor's metadata; a closed one fails.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut stat) } != 0 {
        return Err(not_held());
    }
    let path = state.join("restarts").join(format!("{name}.waiter.lock"));
    let lock = std::fs::metadata(&path).map_err(|_| not_held())?;
    #[allow(clippy::unnecessary_cast)] // st_dev is i32 on macOS
    let held = (stat.st_dev as u64, stat.st_ino);
    if (lock.dev(), lock.ino()) != held {
        return Err(not_held());
    }
    // SAFETY: fstat showed `fd` open, and nothing else in this process owns it.
    let file = unsafe { std::fs::File::from_raw_fd(fd) };
    let claim = Lock::adopt(file)?.ok_or_else(not_held)?;
    // Kept here, but not passed on to the herdr calls the waiter makes.
    // SAFETY: fcntl only sets close-on-exec on a descriptor `claim` owns.
    unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    Ok(claim)
}

/// Takes over the self-restart claim for `name` that `restart --self` passed
/// down as the handle `value`, refusing any handle that isn't that lock file,
/// by volume serial and file index, held by another process.
#[cfg(windows)]
pub fn adopt_claim(state: &Path, name: &str, value: i32) -> Result<Lock> {
    use std::os::windows::io::{FromRawHandle, RawHandle};
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
    let not_held = || anyhow!("this process doesn't hold {name}'s self-restart claim");
    let id = |file: &std::fs::File| {
        crate::platform::file_id(file)
            .ok()
            .map(|id| (id.volume, id.index))
    };
    let handle = value as isize as RawHandle;
    // SAFETY: not dropped, so a handle this process owns elsewhere stays open;
    // reading a value that isn't an open file handle fails.
    let passed = std::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_handle(handle) });
    // Read first: the open below could take the value of a handle that wasn't open.
    let passed_id = id(&passed).ok_or_else(not_held)?;
    let path = state.join("restarts").join(format!("{name}.waiter.lock"));
    let lock = std::fs::File::open(&path).map_err(|_| not_held())?;
    if id(&lock) != Some(passed_id) {
        return Err(not_held());
    }
    let file = std::mem::ManuallyDrop::into_inner(passed);
    // Kept here, but not passed on to the herdr calls the waiter makes.
    // SAFETY: only clears the inherit flag of a handle `file` owns.
    unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
    Lock::adopt(file)?.ok_or_else(not_held)
}

/// `name`'s `kind` lock under the state dir, or `None` while another holds it.
/// A restart claim is a liveness lock, so it stays host-local (D221).
pub fn take(state: &Path, name: &str, kind: &str) -> Result<Option<Lock>> {
    let dir = state.join("restarts");
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let path = dir.join(format!("{name}.{kind}.lock"));
    let file = crate::lock::open(&path).with_context(|| format!("open {}", path.display()))?;
    Lock::try_take(file).with_context(|| format!("lock {}", path.display()))
}

/// [`take`] of `name`'s restart lock for a revive, which sends no `/clear`,
/// marked so a waiter that found it busy knows to try its restart again.
/// The mark stays until a restart takes the lock.
pub fn take_for_revive(state: &Path, name: &str) -> Result<Option<Lock>> {
    let lock = take(state, name, "restart")?;
    if lock.is_some() {
        // Unmarked, a waiter only stops where it could have retried: no reason to drop the lock.
        let _ = crate::lock::open(&revive_mark(state, name));
    }
    Ok(lock)
}

/// Whether a revive, not a restart, last held `name`'s restart lock; read under that lock.
fn last_held_by_revive(state: &Path, name: &str) -> bool {
    std::fs::symlink_metadata(revive_mark(state, name)).is_ok_and(|m| m.is_file())
}

fn clear_revive_mark(state: &Path, name: &str) -> Result<()> {
    remove(&revive_mark(state, name))
}

/// Removes the file at `path`; one that isn't there is already removed.
fn remove(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

fn revive_mark(state: &Path, name: &str) -> PathBuf {
    state.join("restarts").join(format!("{name}.revive"))
}

/// Counts a `/clear` about to be sent to `name`, under its restart lock. A
/// later revive's mark doesn't hide it from a waiter.
fn count_clear(state: &Path, name: &str) -> Result<()> {
    let path = clears(state, name);
    crate::lock::open(&path)
        .and_then(|file| file.set_len(file.metadata()?.len() + 1))
        .with_context(|| format!("count a /clear in {}", path.display()))
}

/// How many `/clear`s restarts have sent `name`: its count file's length.
fn clears_sent(state: &Path, name: &str) -> Result<u64> {
    let path = clears(state, name);
    match std::fs::symlink_metadata(&path) {
        Ok(count) => Ok(count.len()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

fn clears(state: &Path, name: &str) -> PathBuf {
    state.join("restarts").join(format!("{name}.clears"))
}

/// The mark holding what a member had when a restart sent it a `/clear`, as
/// [`SentClear::text`] writes it, until the restart resumes it.
pub const CLEAR_SENT: &str = "clear-sent";
/// The mark holding the session a `/clear` the SessionStart hook saw started,
/// until the member stops or moves to another.
pub const CLEAR_LANDED: &str = "clear-landed";

/// Starts the third line of a mark that holds no last stop.
const SENT_AT: &str = "sent ";

/// What a member had when a restart sent it a `/clear`.
struct SentClear {
    /// Its ledger session, if one was recorded.
    old: Option<String>,
    /// The session Claude had continued `old` in by then.
    old_live: Option<String>,
    /// When it last stopped, empty if it never had; `None` when that
    /// couldn't be read, or in an older release's mark.
    last_stop: Option<String>,
    /// When it was sent.
    at: SystemTime,
}

impl SentClear {
    /// A line for each session, then the last stop or, without it, when this
    /// was sent, which writing the mark back would lose. An older release
    /// wrote only the first.
    fn text(&self) -> String {
        let (old, old_live) = (self.old.as_deref(), self.old_live.as_deref());
        let sessions = format!(
            "{}\n{}",
            old.unwrap_or_default(),
            old_live.unwrap_or_default()
        );
        match &self.last_stop {
            Some(at) => format!("{sessions}\n{at}\n"),
            None => format!(
                "{sessions}\n{SENT_AT}{}\n",
                humantime::format_rfc3339_nanos(self.at)
            ),
        }
    }

    /// Reads [`SentClear::text`] from a mark written at `written`.
    fn parse(text: &str, written: SystemTime) -> SentClear {
        let mut lines = text.lines().map(String::from);
        let mut session = || lines.next().filter(|s| !s.is_empty());
        let (old, old_live) = (session(), session());
        let last = lines.next();
        let sent_at = last.as_deref().and_then(|l| l.strip_prefix(SENT_AT));
        let at = sent_at.and_then(|at| humantime::parse_rfc3339(at).ok());
        SentClear {
            old,
            old_live,
            at: at.unwrap_or(written),
            last_stop: last.filter(|l| !l.starts_with(SENT_AT)),
        }
    }

    /// Whether a stop at `at` came after this `/clear` was sent.
    fn stopped_since(&self, at: &str) -> bool {
        match &self.last_stop {
            Some(last) => last != at,
            None => humantime::parse_rfc3339(at).map_or(true, |at| at > self.at),
        }
    }
}

/// The `/clear` a restart sent `req.name` and didn't see land, if one has
/// since `handoff` was written.
fn sent_clear(req: &RestartRequest, handoff: &Path) -> Result<Option<SentClear>> {
    let marks = req.mailboxes.marks();
    let Some(sent) = marks.stamp(req.name, CLEAR_SENT)? else {
        return Ok(None);
    };
    let written = req.handoffs.written_at(handoff)?;
    if written.is_some_and(|written| written > sent.modified) {
        return Ok(None);
    }
    let text = marks.read(req.name, CLEAR_SENT)?;
    Ok(text.map(|text| SentClear::parse(&text, sent.modified)))
}

/// Drops the mark of a `/clear` sent to `name`, whose session was resumed or
/// handed on since, or which never ran it.
pub fn forget_clear(mailboxes: &dyn Mailboxes, name: &str) -> Result<()> {
    mailboxes.marks().remove(name, CLEAR_SENT)
}

/// Marks what a SessionStart hook's `input`, adopted for `name`, says of its
/// context: a `/clear` emptied it, while after a `/branch`, a `/resume` or a
/// new Claude, a `/clear` sent earlier says nothing of the session it shows.
/// Only a resume of the session a `/clear` started, or of the one `live`
/// resolves that to, leaves that one marked; once left, resuming it later
/// doesn't clear it. A resume of the session before it isn't one, though the
/// `/clear` may have continued that in the one it started.
pub fn session_started(
    mailboxes: &dyn Mailboxes,
    name: &str,
    input: &[u8],
    live: &dyn Fn(&str) -> String,
) -> Result<()> {
    let Some((source, session)) = crate::session_hook::parse(input) else {
        return Ok(());
    };
    match source.as_str() {
        "clear" => mailboxes.marks().write(name, CLEAR_LANDED, &session),
        "compact" => Ok(()),
        _ => {
            // First, so a failure on the other mark never leaves this one behind.
            let forgotten = forget_clear(mailboxes, name);
            let marks = mailboxes.marks();
            let same = source == "resume"
                && marks
                    .read(name, CLEAR_LANDED)?
                    .is_some_and(|landed| session == landed || session == live(&landed));
            if !same {
                marks.remove(name, CLEAR_LANDED)?;
            }
            forgotten
        }
    }
}

const CLEAR_DIALOG: &str = "/clear acts on the main conversation";

/// A lead stopped its watch to hand off, so it's told to re-arm it. `/clear`
/// dropped its original prompt, so that is given again, then its switches and
/// limit, which the prompt may not place.
fn resume_prompt(lead: Option<&LeadPrompt>, handoff: &Path) -> String {
    let resume = format!(
        "Read your handoff at {}, then continue from it.",
        handoff.display()
    );
    match lead {
        Some(lead) => format!(
            "{}\n\n{resume} Your switches: {}. Your review-round limit: {}. {LEAD_REARM}",
            lead.text,
            lead.switches.lines().replace('\n', ", "),
            lead.review_rounds
        ),
        None => resume,
    }
}

const LEAD_REARM: &str = "Your `loopherd watch` is no longer running: \
    run `loopherd status` and `loopherd reports --all --tail 40` (for a fuller history, \
    `--since <time>` or plain `--all`), then read the skill's Lead section \
    (`loopherd --skill --section lead`, not the whole skill) and re-arm your \
    watch as it says.";

/// `old_live` is the session Claude continued `old` in before the `/clear`; a
/// hook moving the ledger there isn't the clear.
fn wait_for_new_session(
    ledger: &dyn Ledger,
    name: &str,
    old: Option<&str>,
    old_live: Option<String>,
    req: &RestartRequest,
) -> Result<String> {
    let deadline = Instant::now() + req.settle_timeout;
    loop {
        let session = ledger.entries()?.remove(name).and_then(|r| r.session_id);
        if let Some(new) = session
            .as_ref()
            .filter(|s| Some(s.as_str()) != old && Some(*s) != old_live.as_ref())
        {
            return Ok(new.clone());
        }
        if Instant::now() >= deadline {
            bail!(
                "sent /clear, but {name}'s ledger session is still {} after {:?}",
                session.as_deref().unwrap_or("unset"),
                req.settle_timeout
            );
        }
        std::thread::sleep(req.poll);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use crate::report::FileMailboxes;
    use std::collections::BTreeMap;
    use std::fs;

    use super::*;
    use crate::herdr::fake::{FAKE_SOCKET, FakeHerdr};
    use crate::ledger::{AgentRecord, FileLedger, MemLedger};
    use crate::report::{Background, Body, Entry, Stop, Tally};
    use crate::subagent_view::screens::{MAIN_VIEW, SUBAGENT_PICKER, SUBAGENT_PROMPT};
    use std::path::{Path, PathBuf};

    fn record(name: &str) -> AgentRecord {
        AgentRecord {
            started_by: None,
            host: None,
            name: name.into(),
            pane_id: "w1:p1".into(),
            env_pane_id: None,
            env_pane_shell: None,
            tab_id: None,
            session_id: Some("old".into()),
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
            herd: None,
            shepherd: None,
            template: None,
            params: None,
            socket: Some(FAKE_SOCKET.into()),
            process: None,
            role: None,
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

    /// A ledger whose member moves to session `new` once `/clear` was sent,
    /// as loopherd's SessionStart hook does.
    struct Clearing<'a> {
        ledger: MemLedger,
        herdr: &'a FakeHerdr,
        follows: bool,
        clears_before: usize,
        /// Where a hook moves the recorded session as the `/clear` lands,
        /// when no new session follows.
        continued: Option<&'static str>,
        recorded: Option<String>,
        fails_update: bool,
        fails_start: bool,
        /// The state dir whose reports `started` writes, as the file ledger there would.
        state: &'a Path,
        /// Runs at restart's first ledger read, after a waiter's own checks.
        before_restart: std::cell::Cell<Option<&'a dyn Fn()>>,
        /// Runs at the first ledger read after this restart's `/clear`.
        on_clear: std::cell::Cell<Option<&'a dyn Fn()>>,
    }

    impl Ledger for Clearing<'_> {
        fn entries(&self) -> Result<BTreeMap<String, AgentRecord>> {
            if let Some(hook) = self.before_restart.take() {
                hook();
            }
            let mut entries = self.ledger.entries()?;
            let clears = self
                .herdr
                .prompts()
                .iter()
                .filter(|(_, t)| t == "/clear")
                .count();
            let cleared = clears > self.clears_before;
            if cleared && let Some(hook) = self.on_clear.take() {
                hook();
            }
            let session = match cleared {
                true if self.follows => Some("new"),
                true => self.continued,
                false => None,
            };
            // Leaves alone a session restart has written since.
            let untouched = |r: &AgentRecord| r.session_id == self.recorded;
            if let Some(session) = session {
                for record in entries.values_mut().filter(|r| untouched(r)) {
                    record.session_id = Some(session.into());
                }
            }
            Ok(entries)
        }
        fn record(&mut self, r: AgentRecord) -> Result<()> {
            self.ledger.record(r)
        }
        fn update(
            &mut self,
            n: &str,
            c: &mut dyn FnMut(&mut AgentRecord) -> Result<()>,
        ) -> Result<AgentRecord> {
            if self.fails_update {
                bail!("the ledger is read-only");
            }
            // Sees the session the hook wrote, as a real ledger's fresh read would.
            if let Some(seen) = self.entries()?.remove(n) {
                self.ledger.record(seen)?;
            }
            self.ledger.update(n, c)
        }
        fn remove_herd(
            &mut self,
            _: &str,
            _: &mut dyn FnMut(&[String]) -> anyhow::Result<()>,
        ) -> anyhow::Result<crate::ledger::RemovedHerd> {
            unreachable!()
        }
        fn started(
            &mut self,
            mailboxes: &dyn crate::report::Mailboxes,
            n: &str,
            at: SystemTime,
            resumed: bool,
        ) -> Result<Option<String>> {
            if self.fails_start {
                bail!("disk full");
            }
            self.ledger.started(mailboxes, n, at, resumed)?;
            FileLedger::new(self.state.join("ledger.json")).started(mailboxes, n, at, resumed)
        }
    }

    struct World {
        state: tempfile::TempDir,
        herdr: FakeHerdr,
        /// The lead whose sandboxed Claude runs the restart, if one does.
        caller: Option<&'static str>,
        /// Whether the ledger refuses every update, as a read-only ledger.json does.
        fails_update: bool,
        /// Whether a start can't be appended to the mailbox.
        fails_start: bool,
        native_windows: bool,
        procs: crate::process::FakeProcs,
        resume_only: std::sync::atomic::AtomicBool,
        /// The `/clear` count `restart --self` hands its waiter, if it does.
        claimed_clears: Option<u64>,
        /// The session `claude agents` lists as running in the background.
        background: Option<&'static str>,
        /// Runs while a restart waits for its `/clear` to land.
        on_clear: Option<Box<dyn Fn() + Send + Sync>>,
    }

    impl World {
        fn new() -> World {
            let state = tempfile::tempdir().unwrap();
            fs::create_dir_all(state.path().join("handoffs/lh-1")).unwrap();
            fs::write(state.path().join("handoffs/lh-1/handoff.md"), "## State\n").unwrap();
            fs::create_dir_all(state.path().join("config/herds")).unwrap();
            fs::write(
                state.path().join("config/herds/h.toml"),
                "repo = \"/src/repo\"\n[lead]\nprompt = \"go\"\nmerge = true\nreview_rounds = 5\n",
            )
            .unwrap();
            World {
                state,
                herdr: FakeHerdr::new(&[("w1", "loopherd")]).with_agent("lh-1"),
                caller: None,
                fails_update: false,
                fails_start: false,
                native_windows: false,
                procs: crate::process::FakeProcs::pane(),
                resume_only: Default::default(),
                claimed_clears: None,
                background: None,
                on_clear: None,
            }
        }

        /// Keeps lead `name` of `herd` in the config dir, as `lead` does.
        fn kept_lead(&self, name: &str, herd: &str) {
            let dir = self.paths().config_dir().join("sandbox");
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join(format!("{name}.lead.json")),
                format!("{{\"herd\": \"{herd}\", \"args\": []}}"),
            )
            .unwrap();
        }

        fn stop(&self, shells: u32, error: Option<&str>) {
            let stop = Stop {
                background: Tally::Known(Background {
                    shells,
                    ..Background::default()
                }),
                crons: Tally::Known(0),
                error: error.map(str::to_string),
                context: None,
                limit: None,
                window: None,
                session: None,
            };
            self.put(Body::Stop(stop));
        }

        /// Leaves lh-1's handoff only at the flat path an older release wrote.
        fn flat_handoff(&self) {
            let handoffs = self.state.path().join("handoffs");
            fs::rename(handoffs.join("lh-1/handoff.md"), handoffs.join("lh-1.md")).unwrap();
        }

        fn put(&self, body: Body) {
            self.put_at("2026-11-02T09:00:00Z", body);
        }

        fn put_at(&self, at: &str, body: Body) {
            let at = humantime::parse_rfc3339(at).unwrap();
            FileMailboxes::at(&self.state.path().join("reports"))
                .append("lh-1", &Entry::new(at, body))
                .unwrap();
        }

        /// A finished stop after a handoff report.
        fn handed_off(&self) {
            self.put(Body::Handoff {
                text: "at step 3".into(),
            });
            self.stop(0, None);
        }

        fn restart(&self, force: bool, follows: bool) -> (Result<String>, MemLedger) {
            self.restart_as(force, follows, None, &|_| {})
        }

        fn restart_as(
            &self,
            force: bool,
            follows: bool,
            own_pane: Option<&str>,
            edit: &dyn Fn(&mut AgentRecord),
        ) -> (Result<String>, MemLedger) {
            self.restart_continued(force, follows, own_pane, edit, None, &|s| s.to_string())
        }

        fn restart_continued(
            &self,
            force: bool,
            follows: bool,
            own_pane: Option<&str>,
            edit: &dyn Fn(&mut AgentRecord),
            continued: Option<&'static str>,
            live: &dyn Fn(&str) -> String,
        ) -> (Result<String>, MemLedger) {
            let mut member = record("lh-1");
            member.claude_args = self.sandboxed_args();
            edit(&mut member);
            let mut ledger = Clearing {
                recorded: member.session_id.clone(),
                ledger: MemLedger([("lh-1".to_string(), member)].into(), vec![]),
                herdr: &self.herdr,
                follows,
                continued,
                fails_update: self.fails_update,
                fails_start: self.fails_start,
                state: self.state.path(),
                before_restart: Default::default(),
                on_clear: self.on_clear.as_deref().map(|f| f as &dyn Fn()).into(),
                clears_before: self
                    .herdr
                    .prompts()
                    .iter()
                    .filter(|(_, t)| t == "/clear")
                    .count(),
            };
            let req = RestartRequest {
                own_lineage: &[crate::process::PANE_SHELL],
                pane_shell: &|_| Ok(Some(crate::process::PANE_SHELL)),
                name: "lh-1",
                force,
                resume_only: self.resume_only.load(std::sync::atomic::Ordering::Relaxed),
                own_pane,
                state: self.state.path(),
                mailboxes: &FileMailboxes::in_state(self.state.path()),
                handoffs: &crate::handoff::FileHandoffs::new(self.state.path()),
                paths: &self.paths(),
                procs: &self.procs,
                guard: &sandbox::Guard::new(self.paths(), self.caller.map(String::from)),
                settle_timeout: Duration::from_millis(50),
                poll: Duration::from_millis(1),
                live,
                backgrounded: &|s, _| (Some(s) == self.background).then(|| "9dcf060f".into()),
            };
            let result = restart(
                &self.herdr,
                &mut ledger,
                &req,
                humantime::parse_rfc3339("2026-11-02T10:00:00Z").unwrap(),
            );
            let mut after = ledger.ledger.clone();
            after.0 = ledger.entries().unwrap();
            (result, after)
        }

        fn sandboxed_args(&self) -> Vec<String> {
            vec![
                "--settings".into(),
                self.settings().display().to_string(),
                "--strict-mcp-config".into(),
                "--mcp-config".into(),
                self.settings()
                    .with_extension("mcp.json")
                    .display()
                    .to_string(),
            ]
        }

        /// Runs a self-restart's waiter for lh-1, polling every millisecond.
        fn wait(&self, give_up: Duration) -> Result<Waited> {
            self.wait_with(give_up, false, None)
        }

        fn wait_with(
            &self,
            give_up: Duration,
            fails_update: bool,
            before_restart: Option<&dyn Fn()>,
        ) -> Result<Waited> {
            let pause = || std::thread::sleep(Duration::from_millis(1));
            self.wait_paced(give_up, fails_update, before_restart, &pause, &|| {})
        }

        /// [`World::wait`] for a sandboxed lh-1 whose ledger entry `edit` shapes.
        fn wait_as(&self, give_up: Duration, edit: &dyn Fn(&mut AgentRecord)) -> Result<Waited> {
            let pause = || std::thread::sleep(Duration::from_millis(1));
            let mut member = record("lh-1");
            member.claude_args = self.sandboxed_args();
            edit(&mut member);
            self.wait_for(member, give_up, false, None, &pause, &|| {})
        }

        /// Runs the waiter with `pause` between its polls and `between_reads`
        /// between its reports read and handoff read.
        fn wait_paced(
            &self,
            give_up: Duration,
            fails_update: bool,
            before_restart: Option<&dyn Fn()>,
            pause: &dyn Fn(),
            between_reads: &dyn Fn(),
        ) -> Result<Waited> {
            let member = record("lh-1");
            self.wait_for(
                member,
                give_up,
                fails_update,
                before_restart,
                pause,
                between_reads,
            )
        }

        fn wait_for(
            &self,
            member: AgentRecord,
            give_up: Duration,
            fails_update: bool,
            before_restart: Option<&dyn Fn()>,
            pause: &dyn Fn(),
            between_reads: &dyn Fn(),
        ) -> Result<Waited> {
            let mut ledger = Clearing {
                recorded: member.session_id.clone(),
                ledger: MemLedger([("lh-1".to_string(), member)].into(), vec![]),
                herdr: &self.herdr,
                follows: true,
                continued: None,
                clears_before: 0,
                fails_update,
                fails_start: self.fails_start,
                state: self.state.path(),
                before_restart: before_restart.into(),
                on_clear: Default::default(),
            };
            let req = RestartRequest {
                name: "lh-1",
                force: false,
                resume_only: false,
                own_pane: None,
                own_lineage: &[],
                pane_shell: &|_| Ok(Some(crate::process::PANE_SHELL)),
                state: self.state.path(),
                mailboxes: &FileMailboxes::in_state(self.state.path()),
                handoffs: &crate::handoff::FileHandoffs::new(self.state.path()),
                paths: &self.paths(),
                procs: &self.procs,
                guard: &sandbox::Guard::new(self.paths(), None),
                settle_timeout: Duration::from_millis(50),
                poll: Duration::from_millis(1),
                live: &|s| s.to_string(),
                backgrounded: &|_, _| None,
            };
            wait_paced(
                &self.herdr,
                &mut ledger,
                &req,
                self.claimed_clears,
                give_up,
                pause,
                between_reads,
            )
        }

        fn notes(&self) -> Vec<String> {
            FileMailboxes::at(&self.state.path().join("reports"))
                .history("lh-1")
                .unwrap()
                .0
                .into_iter()
                .filter_map(|e| match e.body {
                    Body::Note { text } => Some(text),
                    _ => None,
                })
                .collect()
        }

        /// Writes the human's `~/.claude/settings.json`, returning its path.
        fn user_settings(&self, text: &str) -> PathBuf {
            let dir = self.paths().home.join(".claude");
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("settings.json"), text).unwrap();
            dir.join("settings.json")
        }

        /// Where a lead's sandbox settings are written.
        fn settings(&self) -> PathBuf {
            self.state.path().join("config/sandbox/lh-1.json")
        }

        /// Starts lh-1 as herd `h`'s lead would: its record kept and its settings written.
        fn prepared(&self) {
            let lead = sandbox::Lead {
                herd: "h".into(),
                args: vec![],
                path: None,
            };
            sandbox::prepare(&self.paths(), "lh-1", &lead, || {
                Ok(crate::sandbox::Sockets::Blocked)
            })
            .unwrap();
        }

        fn paths(&self) -> Paths {
            let config = self.state.path().join("config");
            Paths {
                home: self.state.path().join("home"),
                native_windows: self.native_windows,
                ..Paths::under(&config)
            }
        }

        fn handoff(&self) -> String {
            self.state
                .path()
                .join("handoffs/lh-1/prev.md")
                .display()
                .to_string()
        }
    }

    #[test]
    fn a_flat_handoff_an_older_release_wrote_is_restarted_from_and_moved_to_prev() {
        let w = World::new();
        let handoffs = w.state.path().join("handoffs");
        fs::rename(handoffs.join("lh-1/handoff.md"), handoffs.join("lh-1.md")).unwrap();
        w.handed_off();

        let (result, _) = w.restart(false, true);

        assert_eq!(
            result.unwrap(),
            format!(
                "restarted lh-1 in session new; prompted it to read {}",
                w.handoff()
            )
        );
        assert_eq!(fs::read_to_string(w.handoff()).unwrap(), "## State\n");
        assert!(!handoffs.join("lh-1.md").exists());
    }

    #[test]
    fn a_finished_member_is_cleared_then_prompted_to_read_its_handoff() {
        let w = World::new();
        w.handed_off();
        let (result, ledger) = w.restart(false, true);
        assert_eq!(
            result.unwrap(),
            format!(
                "restarted lh-1 in session new; prompted it to read {}",
                w.handoff()
            )
        );
        assert_eq!(
            w.herdr.prompts(),
            [
                ("lh-1".to_string(), "/clear".to_string()),
                (
                    "lh-1".to_string(),
                    format!(
                        "Read your handoff at {}, then continue from it.",
                        w.handoff()
                    )
                ),
            ]
        );
        assert_eq!(ledger.0["lh-1"].session_id.as_deref(), Some("new"));
        assert_eq!(
            (
                ledger.0["lh-1"].pane_id.as_str(),
                ledger.0["lh-1"].tab_id.as_deref()
            ),
            ("w9:p9", Some("w9:t9"))
        );
        assert_eq!(ledger.0["lh-1"].env_pane_id.as_deref(), Some("w1:p1"));
        assert_eq!(
            ledger.0["lh-1"].env_pane_shell,
            Some(crate::process::PANE_SHELL)
        );
        assert_eq!(ledger.1, ["lh-1"]);
    }

    #[test]
    fn a_mark_its_start_couldn_t_clear_is_warned_of_after_the_handoff_prompt() {
        let w = World::new();
        w.handed_off();
        let reports = w.state.path().join("reports");
        crate::awaiting::mark(&FileMailboxes::at(&reports), "p-stuck", "lh-1").unwrap();
        fs::remove_file(reports.join(".awaiting-p-stuck.lock")).unwrap();
        fs::create_dir(reports.join(".awaiting-p-stuck.lock")).unwrap();

        let (result, ledger) = w.restart(false, true);

        let out = result.unwrap();
        assert!(
            out.starts_with(&format!(
                "restarted lh-1 in session new; prompted it to read {}\n\
                 warning: its awaiting marks weren't all cleared: ",
                w.handoff()
            )),
            "{out}"
        );
        assert!(out.contains(".awaiting-p-stuck.lock"), "{out}");
        assert_eq!(w.herdr.prompts().len(), 2);
        assert_eq!(ledger.1, ["lh-1"]);
    }

    #[test]
    fn a_start_its_mailbox_can_t_record_is_warned_of_after_the_handoff_prompt() {
        let w = World::new();
        let mailbox = w.state.path().join("reports/lh-1/mailbox.jsonl");
        fs::create_dir_all(&mailbox).unwrap();

        let (result, _) = w.restart(true, true);

        let out = result.unwrap();
        assert!(
            out.starts_with(&format!(
                "restarted lh-1 in session new; prompted it to read {}\n\
                 warning: no start entry in its mailbox: ",
                w.handoff()
            )),
            "{out}"
        );
        assert!(out.contains("mailbox.jsonl"), "{out}");
        assert_eq!(w.herdr.prompts().len(), 2);
        assert!(!w.state.path().join("handoffs/lh-1/handoff.md").exists());
    }

    #[test]
    fn a_ledger_update_that_fails_after_the_set_aside_is_warned_of_after_the_handoff_prompt() {
        let mut w = World::new();
        w.fails_update = true;

        let (result, _) = w.restart(true, true);

        let out = result.unwrap();
        assert_eq!(
            out,
            format!(
                "restarted lh-1 in session new; prompted it to read {}\n\
                 warning: its ledger entry wasn't updated with its pane: the ledger is read-only",
                w.handoff()
            )
        );
        assert_eq!(w.herdr.prompts().len(), 2);
        assert!(!w.state.path().join("handoffs/lh-1/handoff.md").exists());
    }

    fn attend(r: &mut AgentRecord) {
        r.attended = Some(Default::default());
    }

    #[test]
    fn an_attended_member_s_done_from_before_a_restart_doesn_t_count_when_its_start_append_fails() {
        for resume_only in [false, true] {
            let mut w = World::new();
            w.fails_start = true;
            w.resume_only = resume_only.into();
            w.put(Body::report(crate::report::Kind::Done, "PR 7 is up"));
            w.handed_off();

            let (result, ledger) = w.restart_as(true, true, None, &attend);

            let out = result.unwrap();
            assert!(
                out.contains("warning: no start entry in its mailbox: disk full"),
                "{out}"
            );
            let mailboxes = FileMailboxes::in_state(w.state.path());
            let done = || crate::report::any_done_since_start(&mailboxes, &ledger.0["lh-1"]);
            assert!(!done(), "resume_only: {resume_only}");
            w.put_at(
                "2026-11-02T10:01:00Z",
                Body::report(crate::report::Kind::Done, "PR 7 is up"),
            );
            assert!(done(), "resume_only: {resume_only}");
        }
    }

    #[test]
    fn an_attended_member_whose_restart_the_ledger_can_t_record_isn_t_cleared() {
        let mut w = World::new();
        w.fails_update = true;
        w.handed_off();

        let (result, _) = w.restart_as(false, true, None, &attend);

        assert_eq!(
            format!("{:#}", result.unwrap_err()),
            "lh-1 is attended and its ledger entry can't record this restart, so nothing was sent \
             to it: the ledger is read-only"
        );
        assert!(w.herdr.prompts().is_empty());
        assert!(w.state.path().join("handoffs/lh-1/handoff.md").exists());
    }

    #[test]
    fn a_lead_restarts_a_member_of_its_own_herd() {
        let mut w = World::new();
        w.kept_lead("lead-h", "h");
        w.caller = Some("lead-h");
        w.handed_off();

        let (result, _) = w.restart_as(false, true, None, &|r| r.herd = Some("h".into()));

        result.unwrap();
    }

    #[test]
    fn a_lead_isn_t_told_to_pass_force_which_its_broker_refuses() {
        let mut w = World::new();
        w.kept_lead("lead-h", "h");
        w.caller = Some("lead-h");
        w.handed_off();
        w.herdr.set_status("lh-1", AgentStatus::Working);

        let (result, _) = w.restart_as(false, true, None, &|r| r.herd = Some("h".into()));

        assert_eq!(
            format!("{:#}", result.unwrap_err()),
            "lh-1 is working in herdr"
        );
    }

    #[test]
    fn a_lead_cant_restart_a_member_of_another_herd_and_nothing_is_cleared() {
        let mut w = World::new();
        w.kept_lead("lead-o", "o");
        w.caller = Some("lead-o");
        w.handed_off();

        let (result, ledger) = w.restart_as(false, true, None, &|r| r.herd = Some("h".into()));

        assert_eq!(
            format!("{:#}", result.unwrap_err()),
            "refused: lh-1 isn't a member of lead-o's herd, and lead-o runs this loopherd"
        );
        assert!(w.herdr.prompts().is_empty());
        assert!(w.state.path().join("handoffs/lh-1/handoff.md").exists());
        assert_eq!(ledger.0["lh-1"].session_id, record("lh-1").session_id);
    }

    #[test]
    fn a_restart_in_the_recorded_pane_sets_no_env_pane_id() {
        let w = World::new();
        w.handed_off();
        let (result, ledger) = w.restart_as(false, true, None, &|r| r.pane_id = "w9:p9".into());
        result.unwrap();
        let lh1 = &ledger.0["lh-1"];
        assert_eq!(
            (lh1.pane_id.as_str(), lh1.env_pane_id.as_deref()),
            ("w9:p9", None)
        );
    }

    #[test]
    fn a_restart_keeps_the_pane_id_the_agent_was_started_with() {
        let w = World::new();
        w.handed_off();
        let (result, ledger) = w.restart_as(false, true, None, &|r| {
            r.env_pane_id = Some("w1:p1".into());
            r.pane_id = "w3:p2".into();
        });
        result.unwrap();
        let lh1 = &ledger.0["lh-1"];
        assert_eq!(
            (lh1.pane_id.as_str(), lh1.env_pane_id.as_deref()),
            ("w9:p9", Some("w1:p1"))
        );
    }

    fn continued(session: &str) -> String {
        match session {
            "stub" => "old".into(),
            "new" => "newer".into(),
            other => other.into(),
        }
    }

    #[test]
    fn a_cleared_session_that_continued_is_restarted_in_and_recorded_as_the_live_one() {
        let w = World::new();
        w.handed_off();
        let (result, ledger) = w.restart_continued(false, true, None, &|_| {}, None, &continued);
        assert!(
            result
                .unwrap()
                .starts_with("restarted lh-1 in session newer;"),
        );
        assert_eq!(ledger.0["lh-1"].session_id.as_deref(), Some("newer"));
    }

    #[test]
    fn a_cleared_session_that_continued_into_a_background_session_is_recorded_as_itself() {
        let mut w = World::new();
        w.background = Some("newer");
        w.handed_off();
        let (result, ledger) = w.restart_continued(false, true, None, &|_| {}, None, &continued);
        assert!(
            result
                .unwrap()
                .starts_with("restarted lh-1 in session new;"),
        );
        assert_eq!(ledger.0["lh-1"].session_id.as_deref(), Some("new"));
    }

    #[test]
    fn a_clear_that_continues_the_old_session_into_the_new_one_is_confirmed() {
        let w = World::new();
        w.handed_off();
        let cleared = || w.herdr.prompts().iter().any(|(_, t)| t == "/clear");
        let live = |s: &str| match s {
            "old" if cleared() => "new".to_string(),
            other => other.to_string(),
        };
        let (result, _) = w.restart_continued(false, true, None, &|_| {}, None, &live);
        assert!(
            result
                .unwrap()
                .starts_with("restarted lh-1 in session new;")
        );
    }

    #[test]
    fn a_recorded_stub_moving_to_its_live_session_is_not_taken_for_the_clear() {
        let w = World::new();
        w.handed_off();
        let stub = |m: &mut AgentRecord| m.session_id = Some("stub".into());
        let (result, _) = w.restart_continued(false, false, None, &stub, Some("old"), &continued);
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains("ledger session is still old after"),
            "{error}"
        );
        assert_eq!(
            w.herdr.prompts(),
            [("lh-1".to_string(), "/clear".to_string())]
        );
    }

    #[test]
    fn a_clear_that_never_lands_names_the_session_the_ledger_still_records() {
        let w = World::new();
        w.handed_off();
        let stub = |m: &mut AgentRecord| m.session_id = Some("stub".into());
        let (result, _) = w.restart_continued(false, false, None, &stub, None, &continued);
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains("ledger session is still stub after"),
            "{error}"
        );
    }

    #[test]
    fn a_member_not_finished_since_its_handoff_is_refused_without_force_and_sent_nothing() {
        let handoff = || Body::Handoff { text: "x".into() };
        type Setup<'a> = &'a dyn Fn(&World);
        let cases: [(Setup, &str); 9] = [
            (
                &|w| {
                    w.put(handoff());
                    w.stop(1, None);
                },
                "lh-1 isn't finished: its last stop reads `paused: 1 shell`",
            ),
            (
                &|w| {
                    w.put(handoff());
                    w.stop(0, Some("rate_limit"));
                },
                "lh-1 isn't finished: its last stop reads `error rate_limit; finished`",
            ),
            (
                &|w| {
                    w.stop(0, None);
                    w.put(handoff());
                },
                "lh-1 hasn't stopped since its handoff",
            ),
            (
                &|w| {
                    w.handed_off();
                    w.put(Body::Start { resumed: false });
                    w.stop(0, None);
                },
                "lh-1 hasn't handed off since it started (after a revive, check `loopherd reports --all lh-1` for its handoff)",
            ),
            (
                &|w| {
                    w.handed_off();
                    w.put(Body::Start { resumed: true });
                    w.stop(0, None);
                },
                "lh-1 hasn't handed off since it started (after a revive, check `loopherd reports --all lh-1` for its handoff)",
            ),
            (
                &|w| {
                    w.put(handoff());
                    w.put(Body::Start { resumed: true });
                },
                "lh-1 hasn't handed off since it started (after a revive, check `loopherd reports --all lh-1` for its handoff)",
            ),
            (
                &|w| w.stop(0, None),
                "lh-1 hasn't handed off since it started (after a revive, check `loopherd reports --all lh-1` for its handoff)",
            ),
            (
                &|_| {},
                "lh-1 hasn't handed off since it started (after a revive, check `loopherd reports --all lh-1` for its handoff)",
            ),
            (
                &|w| {
                    w.handed_off();
                    w.herdr.set_status("lh-1", AgentStatus::Working);
                },
                "lh-1 is working in herdr",
            ),
        ];
        for (setup, message) in cases {
            let w = World::new();
            setup(&w);
            let (result, _) = w.restart(false, true);
            assert_eq!(
                format!("{:#}", result.unwrap_err()),
                format!("{message}; pass --force to restart it anyway")
            );
            assert!(w.herdr.prompts().is_empty());

            let (result, _) = w.restart(true, true);
            assert!(result.is_ok(), "{message}");
        }
    }

    #[test]
    fn a_member_it_cant_follow_or_its_own_pane_is_refused_even_with_force() {
        type Edit<'a> = &'a dyn Fn(&mut AgentRecord);
        let cases: [(Option<&str>, Edit, &str); 5] = [
            (
                Some("w1:p1"),
                &|r| r.host = Some("laptop".into()),
                "refused: lh-1 runs on laptop; run it there",
            ),
            (
                None,
                &|r| r.socket = None,
                "lh-1 was recorded without a herdr socket",
            ),
            (
                None,
                &|r| r.socket = Some("/run/other.sock".into()),
                "lh-1 is in the herdr at /run/other.sock, not this one",
            ),
            (Some("w1:p1"), &|_| {}, "lh-1 can't restart itself"),
            (
                Some("w1:p1"),
                &|r| {
                    r.env_pane_id = Some("w1:p1".into());
                    r.env_pane_shell = Some(crate::process::PANE_SHELL);
                    r.pane_id = "w3:p2".into();
                },
                "lh-1 can't restart itself",
            ),
        ];
        for (own_pane, edit, message) in cases {
            let w = World::new();
            w.handed_off();
            let (result, _) = w.restart_as(true, true, own_pane, edit);
            let err = format!("{:#}", result.unwrap_err());
            assert!(err.starts_with(message), "{err}");
            assert!(w.herdr.prompts().is_empty());
        }
    }

    #[test]
    fn a_stranger_with_a_moved_members_old_pane_id_under_another_shell_restarts_it() {
        let w = World::new();
        w.handed_off();
        let moved_away = |r: &mut AgentRecord| {
            r.env_pane_id = Some("w1:p9".into());
            r.env_pane_shell = Some(Process {
                pid: 20,
                start: 910,
            });
        };

        let (result, _) = w.restart_as(true, true, Some("w1:p9"), &moved_away);

        result.unwrap();
        assert!(!w.herdr.prompts().is_empty());
    }

    #[test]
    fn a_handoff_is_used_once_even_by_a_forced_restart() {
        let w = World::new();
        w.handed_off();
        assert!(w.restart(false, true).0.is_ok());
        let (again, _) = w.restart(true, true);
        assert!(format!("{:#}", again.unwrap_err()).starts_with("lh-1 has no handoff at "),);
        assert_eq!(w.herdr.prompts().len(), 2);
    }

    /// The member's Stop hook asks for a handoff in `session`, past its limit.
    fn asked(w: &World, session: &str) -> String {
        let transcript = w.state.path().join("t.jsonl");
        fs::write(
            &transcript,
            r#"{"type":"assistant","isSidechain":false,"message":{"usage":{"input_tokens":1,"cache_read_input_tokens":200}}}"#,
        )
        .unwrap();
        let stop = format!(
            r#"{{"hook_event_name":"Stop","session_id":"{session}","transcript_path":"{}"}}"#,
            transcript.display()
        );
        crate::context::handoff_block(
            &record("lh-1"),
            stop.as_bytes(),
            &crate::context::fixed_limit(100),
            w.state.path(),
            &FileMailboxes::in_state(w.state.path()),
            &crate::handoff::FileHandoffs::new(w.state.path()),
            w.state.path(),
            &|_| Ok(()),
        )
        .reason
        .unwrap()
        .expect("asked")
    }

    fn handoff_written_at(w: &World, at: &str) {
        fs::File::options()
            .write(true)
            .open(w.state.path().join("handoffs/lh-1/handoff.md"))
            .unwrap()
            .set_modified(humantime::parse_rfc3339(at).unwrap())
            .unwrap();
    }

    #[test]
    fn a_handoff_written_before_the_context_ask_is_still_there_to_restart_from() {
        let w = World::new();
        w.put_at("2026-11-02T08:00:00Z", Body::Start { resumed: false });
        handoff_written_at(&w, "2026-11-02T08:30:00Z");
        asked(&w, "old");
        w.handed_off();

        let (result, _) = w.restart(false, true);

        assert!(result.is_ok(), "{result:?}");
        assert_eq!(fs::read_to_string(w.handoff()).unwrap(), "## State\n");
    }

    #[test]
    fn a_member_revived_after_its_handoff_and_untouched_since_restarts_without_force() {
        let w = World::new();
        w.handed_off();
        w.put(Body::Start { resumed: true });
        w.put(Body::Note {
            text: "herdr's startup revive: lh-1 revived".into(),
        });

        let (result, _) = w.restart(false, true);

        assert_eq!(
            result.unwrap(),
            format!(
                "restarted lh-1 in session new; prompted it to read {}",
                w.handoff()
            )
        );
    }

    #[test]
    fn a_handoff_written_before_a_revive_is_still_there_to_restart_from() {
        let w = World::new();
        w.put_at("2026-11-02T08:00:00Z", Body::Start { resumed: false });
        handoff_written_at(&w, "2026-11-02T08:30:00Z");
        w.put_at("2026-11-02T08:45:00Z", Body::Start { resumed: true });
        asked(&w, "old");
        w.handed_off();

        let (result, _) = w.restart(false, true);

        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn after_a_restart_that_timed_out_the_next_ask_moves_the_consumed_handoff() {
        let w = World::new();
        w.put_at("2026-11-02T08:00:00Z", Body::Start { resumed: false });
        handoff_written_at(&w, "2026-11-02T08:30:00Z");
        w.handed_off();
        let (timed_out, _) = w.restart(false, false);
        assert!(timed_out.is_err());

        let reason = asked(&w, "new");
        w.put_at(
            "2026-11-02T10:00:00Z",
            Body::Handoff {
                text: "again".into(),
            },
        );
        w.stop(0, None);
        let (result, _) = w.restart(false, true);

        assert!(reason.contains("write a new one"), "{reason}");
        assert!(format!("{:#}", result.unwrap_err()).starts_with("lh-1 has no handoff at "),);
    }

    #[test]
    fn without_a_handoff_file_nothing_is_sent() {
        let w = World::new();
        w.stop(0, None);
        fs::remove_file(w.state.path().join("handoffs/lh-1/handoff.md")).unwrap();
        let (result, _) = w.restart(true, true);
        assert!(format!("{:#}", result.unwrap_err()).starts_with("lh-1 has no handoff at "),);
        assert!(w.herdr.prompts().is_empty());
    }

    #[test]
    fn a_handoff_older_than_the_resumed_one_is_named_in_the_refusal() {
        let w = World::new();
        w.stop(0, None);
        let state = w.state.path();
        let handoff = state.join("handoffs/lh-1/handoff.md");
        let prev = state.join("handoffs/lh-1/prev.md");
        fs::write(&prev, "resumed").unwrap();
        let older = fs::metadata(&prev).unwrap().modified().unwrap() - Duration::from_secs(60);
        fs::File::options()
            .write(true)
            .open(&handoff)
            .unwrap()
            .set_modified(older)
            .unwrap();

        let (result, _) = w.restart(true, true);

        let err = format!("{:#}", result.unwrap_err());
        assert!(
            err.starts_with(&format!(
                "lh-1's handoff {} is older than {}, which it resumed from",
                handoff.display(),
                prev.display()
            )),
            "{err}"
        );
        assert!(err.contains("rewrite the handoff"), "{err}");
        assert!(w.herdr.prompts().is_empty());
    }

    #[test]
    fn a_session_that_never_moves_fails_before_the_handoff_prompt_and_keeps_the_handoff() {
        let w = World::new();
        w.handed_off();
        let (result, ledger) = w.restart(false, false);
        let md = w
            .state
            .path()
            .join("handoffs/lh-1/handoff.md")
            .display()
            .to_string();
        assert_eq!(
            format!("{:#}", result.unwrap_err()),
            format!(
                "sent /clear, but lh-1's ledger session is still old after 50ms: the /clear may be \
                 queued behind a running turn, or loopherd's SessionStart hook isn't installed. No \
                 handoff prompt was sent and the handoff is still at {md}. Once lh-1's pane shows a \
                 cleared session, run: loopherd restart --resume-prompt-only 'lh-1'"
            )
        );
        assert_eq!(w.herdr.prompts().len(), 1);
        assert!(ledger.1.is_empty());

        let (retry, _) = w.restart(false, true);
        assert!(retry.is_ok(), "{retry:?}");
    }

    #[test]
    fn after_a_timed_out_restart_the_resume_prompt_only_route_sets_the_handoff_aside() {
        let w = World::new();
        w.handed_off();
        let (timed_out, _) = w.restart(false, false);
        assert!(timed_out.is_err());
        let handoffs = w.state.path().join("handoffs/lh-1");

        w.resume_only
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let (resumed, _) = w.restart(false, false);

        assert_eq!(
            resumed.unwrap(),
            format!(
                "resumed lh-1 in session old; prompted it to read {}\nwarning: {STALE}",
                handoffs.join("prev.md").display()
            )
        );
        let prompts: Vec<_> = w.herdr.prompts().into_iter().map(|(_, t)| t).collect();
        assert_eq!(
            prompts,
            [
                "/clear".to_string(),
                format!(
                    "Read your handoff at {}, then continue from it.",
                    handoffs.join("prev.md").display()
                )
            ]
        );
        assert!(!handoffs.join("handoff.md").exists());
        let mailboxes = FileMailboxes::in_state(w.state.path());
        let files = crate::handoff::FileHandoffs::new(w.state.path());
        assert!(!handoff_waiting(&mailboxes, &files, "lh-1").unwrap());

        w.resume_only
            .store(false, std::sync::atomic::Ordering::Relaxed);
        let (again, _) = w.restart(false, true);
        assert!(format!("{:#}", again.unwrap_err()).starts_with("lh-1 has no handoff at "));
        fs::write(handoffs.join("handoff.md"), "## State\n").unwrap();
        let (stale, _) = w.restart(false, true);
        let stale = format!("{:#}", stale.unwrap_err());
        assert!(
            stale.starts_with("lh-1 hasn't handed off since it started"),
            "{stale}"
        );
        assert_eq!(w.herdr.prompts().len(), 2);
    }

    /// The warning for a resumed lh-1 whose ledger entry missed the `/clear`.
    const STALE: &str = "lh-1's ledger session is still old, from before the /clear, so a later \
                         revive would resume the old conversation. If loopherd's SessionStart hook \
                         isn't installed, run loopherd install-hook; then, if loopherd doctor says \
                         that session differs from herdr's, set lh-1's session_id as it says";

    fn resume_only(w: &World, force: bool, session: &str) -> Result<String> {
        w.resume_only
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let (result, _) = w.restart_as(force, false, None, &|r| {
            r.session_id = Some(session.into());
        });
        w.resume_only
            .store(false, std::sync::atomic::Ordering::Relaxed);
        result
    }

    /// A finished stop after a handoff report, both in session `old`.
    fn handed_off_in_old(w: &World) {
        w.put(Body::Handoff { text: "h".into() });
        w.put(Body::Stop(Stop {
            background: Tally::Known(Background::default()),
            crons: Tally::Known(0),
            error: None,
            context: None,
            limit: None,
            window: None,
            session: Some("old".into()),
        }));
    }

    #[test]
    fn resume_prompt_only_refuses_a_member_nothing_shows_was_cleared_unless_forced() {
        let refusal = "nothing shows lh-1 was cleared since its handoff and left so: no restart has timed out since \
                       that handoff was last written with a /clear that could have cleared its current \
                       session, and loopherd's SessionStart hook saw no /clear since its last stop, or \
                       saw it move to another session after one; run loopherd restart 'lh-1', which clears it first";
        for (caller, hint) in [
            (
                None,
                "; if its pane does show a cleared session, pass --force to send the handoff prompt anyway",
            ),
            (Some("lead-h"), ""),
        ] {
            let mut w = World::new();
            handed_off_in_old(&w);
            if let Some(lead) = caller {
                w.kept_lead(lead, "h");
                w.caller = caller;
            }
            w.resume_only
                .store(true, std::sync::atomic::Ordering::Relaxed);
            let (refused, ledger) =
                w.restart_as(false, false, None, &|r| r.herd = Some("h".into()));

            assert_eq!(
                format!("{:#}", refused.unwrap_err()),
                format!("{refusal}{hint}")
            );
            assert!(w.herdr.prompts().is_empty());
            assert!(ledger.1.is_empty());
            assert!(w.state.path().join("handoffs/lh-1/handoff.md").exists());
        }

        let w = World::new();
        handed_off_in_old(&w);
        let forced = resume_only(&w, true, "old").unwrap();
        assert!(forced.ends_with(&format!("\nwarning: {STALE}")), "{forced}");
        assert_eq!(w.herdr.prompts().len(), 1);
    }

    /// What the SessionStart hook notes as lh-1 moves to `session`.
    fn session_starts(w: &World, source: &str, session: &str) {
        let input = format!(r#"{{"source": "{source}", "session_id": "{session}"}}"#);
        session_started(
            &FileMailboxes::in_state(w.state.path()),
            "lh-1",
            input.as_bytes(),
            &|s| match s {
                "new" => "new-continued".to_string(),
                other => other.to_string(),
            },
        )
        .unwrap();
    }

    #[test]
    fn resume_prompt_only_accepts_a_clear_by_hand_the_session_hook_saw() {
        let w = World::new();
        handed_off_in_old(&w);
        session_starts(&w, "clear", "new");
        let resumed = resume_only(&w, false, "new").unwrap();
        assert!(
            resumed.starts_with("resumed lh-1 in session new;"),
            "{resumed}"
        );
        assert!(!resumed.contains("warning"), "{resumed}");
    }

    fn refuses_as_never_cleared(w: &World, session: &str) {
        let before = w.herdr.prompts().len();
        let refused = format!("{:#}", resume_only(w, false, session).unwrap_err());
        assert!(
            refused.starts_with("nothing shows lh-1 was cleared"),
            "{refused}"
        );
        assert_eq!(w.herdr.prompts().len(), before);
        assert!(w.state.path().join("handoffs/lh-1/handoff.md").exists());
    }

    #[test]
    fn resume_prompt_only_refuses_a_member_branched_by_hand_since_its_handoff() {
        let w = World::new();
        // The /clear that began the session it handed off in says nothing of the branch.
        session_starts(&w, "clear", "old");
        handed_off_in_old(&w);
        refuses_as_never_cleared(&w, "old");
        session_starts(&w, "fork", "branched");
        refuses_as_never_cleared(&w, "branched");
    }

    #[test]
    fn resume_prompt_only_refuses_a_member_resumed_by_hand_since_its_handoff() {
        let w = World::new();
        handed_off_in_old(&w);
        session_starts(&w, "resume", "earlier");
        refuses_as_never_cleared(&w, "earlier");
        // Nor does a /clear since undone by resuming the old conversation.
        session_starts(&w, "clear", "new");
        session_starts(&w, "resume", "old");
        refuses_as_never_cleared(&w, "old");
    }

    #[test]
    fn resume_prompt_only_refuses_a_member_resumed_into_a_cleared_session_it_had_left() {
        for (source, left_for) in [("fork", "old"), ("resume", "old"), ("startup", "old")] {
            let w = World::new();
            session_starts(&w, "clear", "new");
            session_starts(&w, source, left_for);
            handed_off_in_old(&w);
            session_starts(&w, "resume", "new");
            refuses_as_never_cleared(&w, "new");
        }
    }

    #[test]
    fn resume_prompt_only_accepts_a_cleared_session_a_revive_resumed() {
        for resumed in ["new", "new-continued"] {
            let w = World::new();
            handed_off_in_old(&w);
            session_starts(&w, "clear", "new");
            session_starts(&w, "resume", resumed);
            resume_only(&w, false, "new").unwrap();
        }
    }

    #[test]
    fn a_branch_or_resume_after_a_timed_out_restart_has_resume_prompt_only_refuse() {
        for (source, session) in [("fork", "branched"), ("resume", "old")] {
            let w = World::new();
            handed_off_in_old(&w);
            w.restart(false, false).0.unwrap_err();
            session_starts(&w, source, session);
            refuses_as_never_cleared(&w, session);
        }
    }

    #[test]
    fn resume_prompt_only_after_a_timed_out_restart_whose_clear_landed_late_warns_nothing() {
        let w = World::new();
        w.handed_off();
        w.restart(false, false).0.unwrap_err();
        session_starts(&w, "clear", "new");
        let resumed = resume_only(&w, false, "new").unwrap();
        assert!(!resumed.contains("warning"), "{resumed}");
    }

    #[test]
    fn a_timed_out_restart_counts_for_neither_a_later_handoff_nor_a_member_resumed_since() {
        let resumed: &dyn Fn(&World) =
            &|w| forget_clear(&FileMailboxes::in_state(w.state.path()), "lh-1").unwrap();
        let rewritten: &dyn Fn(&World) = &|w| {
            fs::File::options()
                .write(true)
                .open(w.state.path().join("handoffs/lh-1/handoff.md"))
                .unwrap()
                .set_modified(SystemTime::now() + Duration::from_secs(60))
                .unwrap();
        };
        for since in [resumed, rewritten] {
            let w = World::new();
            handed_off_in_old(&w);
            w.restart(false, false).0.unwrap_err();
            since(&w);
            let refused = format!("{:#}", resume_only(&w, false, "old").unwrap_err());
            assert!(
                refused.starts_with("nothing shows lh-1 was cleared"),
                "{refused}"
            );
            assert_eq!(w.herdr.prompts().len(), 1);
        }
    }

    /// A finished stop in `session` at `at`.
    fn stopped_at(w: &World, at: &str, session: &str) {
        w.put_at(
            at,
            Body::Stop(Stop {
                background: Tally::Known(Background::default()),
                crons: Tally::Known(0),
                error: None,
                context: None,
                limit: None,
                window: None,
                session: Some(session.into()),
            }),
        );
    }

    /// [`resume_only`] once Claude continued `old` in `new`.
    fn resume_only_continued(w: &World, session: &str) -> (Result<String>, MemLedger) {
        w.resume_only
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let edit = |r: &mut AgentRecord| r.session_id = Some(session.into());
        let resumed = w.restart_continued(false, false, None, &edit, None, &old_in_new);
        w.resume_only
            .store(false, std::sync::atomic::Ordering::Relaxed);
        resumed
    }

    fn old_in_new(session: &str) -> String {
        match session {
            "old" => "new".into(),
            other => other.into(),
        }
    }

    #[test]
    fn resume_prompt_only_warns_of_a_member_that_stopped_again_since_the_clear_was_sent() {
        let warning = "lh-1 stopped in session old after a restart sent it a /clear";
        let w = World::new();
        handed_off_in_old(&w);
        w.restart(false, false).0.unwrap_err();
        stopped_at(&w, "2026-11-02T09:30:00Z", "old");
        let resumed = resume_only(&w, false, "old").unwrap();
        assert!(resumed.contains(warning), "{resumed}");

        // The queued /clear landed after that stop.
        let w = World::new();
        handed_off_in_old(&w);
        w.restart(false, false).0.unwrap_err();
        stopped_at(&w, "2026-11-02T09:30:00Z", "old");
        session_starts(&w, "clear", "new");
        let resumed = resume_only(&w, false, "new").unwrap();
        assert!(!resumed.contains("warning"), "{resumed}");
    }

    #[test]
    fn resume_prompt_only_says_only_what_it_knows_of_an_old_session_continued_since_the_clear_was_sent()
     {
        for recorded in ["new", "old"] {
            let w = World::new();
            handed_off_in_old(&w);
            w.restart(false, false).0.unwrap_err();
            let (resumed, ledger) = resume_only_continued(&w, recorded);
            let resumed = resumed.unwrap();
            assert!(
                resumed.starts_with("resumed lh-1 in session new;"),
                "{resumed}"
            );
            // Claude may have continued it with the /clear still queued.
            let warnings: Vec<_> = resumed.lines().skip(1).collect();
            assert_eq!(
                warnings,
                [
                    "warning: lh-1's ledger session new continues its old one, and nothing shows a \
                  /clear since it last stopped; if its pane didn't show a cleared session, the handoff prompt \
                  went into the old conversation"
                ],
                "{recorded}"
            );
            assert_eq!(ledger.0["lh-1"].session_id.as_deref(), Some("new"));
        }
    }

    #[test]
    fn resume_prompt_only_refuses_an_old_session_resumed_by_hand_after_a_clear_continued_it() {
        for timed_out in [false, true] {
            let w = World::new();
            handed_off_in_old(&w);
            if timed_out {
                w.restart(false, false).0.unwrap_err();
            }
            for (source, session) in [("clear", "new"), ("resume", "old")] {
                let input = format!(r#"{{"source": "{source}", "session_id": "{session}"}}"#);
                let mailboxes = FileMailboxes::in_state(w.state.path());
                session_started(&mailboxes, "lh-1", input.as_bytes(), &old_in_new).unwrap();
            }
            let refused = format!("{:#}", resume_only_continued(&w, "new").0.unwrap_err());
            assert!(
                refused.starts_with("nothing shows lh-1 was cleared"),
                "{refused}"
            );
        }
    }

    #[test]
    fn resume_prompt_only_warns_of_a_member_that_stopped_where_its_old_session_continued() {
        let w = World::new();
        handed_off_in_old(&w);
        w.restart(false, false).0.unwrap_err();
        stopped_at(&w, "2026-11-02T09:30:00Z", "new");
        let resumed = resume_only_continued(&w, "new").0.unwrap();
        assert!(
            resumed.contains("warning: lh-1 stopped in session new after a restart"),
            "{resumed}"
        );
    }

    #[test]
    fn resume_prompt_only_warns_of_a_member_that_went_on_in_its_cleared_session() {
        for second_restart_fails in [false, true] {
            let mut w = World::new();
            handed_off_in_old(&w);
            w.restart(false, false).0.unwrap_err();
            session_starts(&w, "clear", "s1");
            stopped_at(&w, "2026-11-02T09:30:00Z", "s1");
            if second_restart_fails {
                w.herdr.fail_prompt = true;
                let in_s1 = |r: &mut AgentRecord| r.session_id = Some("s1".into());
                w.restart_as(false, false, None, &in_s1).0.unwrap_err();
                w.herdr.fail_prompt = false;
            }
            let resumed = resume_only(&w, false, "s1").unwrap();
            assert!(
                resumed.contains("warning: lh-1 stopped in session s1 after a restart"),
                "{resumed}"
            );
        }
    }

    #[test]
    fn an_older_release_s_clear_sent_mark_still_warns_of_a_stop_after_it() {
        for (later, warned) in [(60, true), (-60, false)] {
            let w = World::new();
            handed_off_in_old(&w);
            let mailboxes = FileMailboxes::in_state(w.state.path());
            mailboxes.marks().write("lh-1", CLEAR_SENT, "old").unwrap();
            let now = SystemTime::now();
            let at = match later {
                60 => now + Duration::from_secs(60),
                _ => now - Duration::from_secs(60),
            };
            stopped_at(&w, &humantime::format_rfc3339(at).to_string(), "s1");
            let resumed = resume_only(&w, false, "s1").unwrap();
            assert_eq!(resumed.contains("warning"), warned, "{resumed}");
        }
    }

    #[test]
    fn a_restored_mark_without_a_last_stop_still_warns_of_a_stop_since_it_was_sent() {
        // An older release's mark, then one whose sender couldn't read the mailbox.
        let sent = SystemTime::now() - Duration::from_secs(60);
        let unread = format!("old\nold\n{SENT_AT}{}\n", humantime::format_rfc3339(sent));
        for text in ["old", &unread] {
            let mut w = World::new();
            handed_off_in_old(&w);
            let handoff = w.state.path().join("handoffs/lh-1/handoff.md");
            let mailboxes = FileMailboxes::in_state(w.state.path());
            mailboxes.marks().write("lh-1", CLEAR_SENT, text).unwrap();
            for (path, at) in [
                (w.state.path().join("reports/lh-1.clear-sent"), sent),
                (handoff, sent - Duration::from_secs(60)),
            ] {
                let file = fs::File::options().write(true).open(path).unwrap();
                file.set_modified(at).unwrap();
            }
            let stopped = humantime::format_rfc3339(sent + Duration::from_secs(30));
            stopped_at(&w, &stopped.to_string(), "s1");
            w.herdr.fail_prompt = true;
            let in_s1 = |r: &mut AgentRecord| r.session_id = Some("s1".into());
            for _ in 0..2 {
                w.restart_as(false, false, None, &in_s1).0.unwrap_err();
            }
            w.herdr.fail_prompt = false;
            let resumed = resume_only(&w, false, "s1").unwrap();
            assert!(
                resumed.contains("warning: lh-1 stopped in session s1 after a restart"),
                "{resumed}"
            );
        }
    }

    #[test]
    fn a_warning_of_a_stop_after_a_clear_the_hook_saw_doesn_t_deny_that_clear() {
        let w = World::new();
        handed_off_in_old(&w);
        w.restart(false, false).0.unwrap_err();
        session_starts(&w, "clear", "new");
        stopped_at(&w, "2026-11-02T09:30:00Z", "new");
        let resumed = resume_only_continued(&w, "new").0.unwrap();
        let end = "the handoff prompt went into";
        assert_eq!(
            resumed.lines().skip(1).collect::<Vec<_>>(),
            [
                format!(
                    "warning: lh-1's ledger session new continues its old one, and nothing shows a /clear \
                     since it last stopped; if its pane didn't show a cleared session, {end} the old \
                     conversation"
                ),
                format!(
                    "warning: lh-1 stopped in session new after a restart sent it a /clear, and nothing \
                     shows a /clear since that stop; if its pane didn't show a cleared session, {end} a \
                     conversation still in progress"
                ),
            ]
        );
    }

    #[test]
    fn a_clear_the_hook_saw_after_a_stop_that_names_no_session_is_accepted_without_a_warning() {
        for timed_out in [true, false] {
            let w = World::new();
            w.handed_off();
            if timed_out {
                w.restart(false, false).0.unwrap_err();
            }
            session_starts(&w, "clear", "new");
            let resumed = resume_only_continued(&w, "new").0.unwrap();
            assert!(!resumed.contains("warning"), "{resumed}");
        }
    }

    #[test]
    fn a_forced_resume_prompt_warns_of_a_mailbox_it_can_t_read() {
        for timed_out in [true, false] {
            let w = World::new();
            fs::create_dir_all(w.state.path().join("reports/lh-1/mailbox.jsonl")).unwrap();
            if timed_out {
                w.restart(true, false).0.unwrap_err();
            }
            let resumed = resume_only(&w, true, "new").unwrap();
            assert!(
                resumed.contains("warning: when lh-1 last stopped can't be read ("),
                "{resumed}"
            );
            assert!(!resumed.contains("nothing shows"), "{resumed}");
        }
    }

    #[test]
    fn a_forced_resume_prompt_warns_of_a_ledger_session_that_continues_the_last_stop_s() {
        let w = World::new();
        handed_off_in_old(&w);
        w.resume_only
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let in_new = |r: &mut AgentRecord| r.session_id = Some("new".into());
        let (forced, _) = w.restart_continued(true, false, None, &in_new, None, &old_in_new);
        let forced = forced.unwrap();
        assert!(
            forced.contains("warning: lh-1's ledger session new continues its old one"),
            "{forced}"
        );
    }

    #[test]
    fn a_restart_ending_on_a_dialog_restores_no_mark_its_wait_made_stale() {
        // Either the member branched during the wait, or finished a handoff.
        for branched in [true, false] {
            let mut w = World::new();
            handed_off_in_old(&w);
            w.restart(false, false).0.unwrap_err();
            w.herdr.set_screen_on_prompt(PANE, CLEAR_DIALOG);
            let state = w.state.path().to_path_buf();
            w.on_clear = Some(Box::new(move || match branched {
                true => session_started(
                    &FileMailboxes::in_state(&state),
                    "lh-1",
                    br#"{"source": "fork", "session_id": "branched"}"#,
                    &|s| s.to_string(),
                )
                .unwrap(),
                false => fs::File::options()
                    .write(true)
                    .open(state.join("handoffs/lh-1/handoff.md"))
                    .unwrap()
                    .set_modified(SystemTime::now() + Duration::from_secs(1))
                    .unwrap(),
            }));
            w.restart(true, false).0.unwrap_err();
            assert!(!w.state.path().join("reports/lh-1.clear-sent").exists());
        }
    }

    #[test]
    fn resume_prompt_only_after_a_late_clear_the_hook_saw_continue_the_old_session_warns_nothing() {
        let w = World::new();
        handed_off_in_old(&w);
        w.restart(false, false).0.unwrap_err();
        session_starts(&w, "clear", "new");
        let resumed = resume_only_continued(&w, "new").0.unwrap();
        assert!(!resumed.contains("warning"), "{resumed}");
    }

    #[test]
    fn resume_prompt_only_accepts_a_clear_by_hand_that_continued_the_old_session() {
        let w = World::new();
        handed_off_in_old(&w);
        session_starts(&w, "clear", "new");
        let resumed = resume_only_continued(&w, "new").0.unwrap();
        assert!(!resumed.contains("warning"), "{resumed}");
    }

    #[test]
    fn resume_prompt_only_refuses_a_cleared_session_its_member_stopped_in_since() {
        // `new` continued in `mid`, then in `newer`, with the last stop in each.
        let live = |s: &str| match s {
            "new" | "mid" => "newer".to_string(),
            other => other.to_string(),
        };
        for stopped_in in ["new", "mid", "newer"] {
            let w = World::new();
            session_starts(&w, "clear", "new");
            let later = humantime::format_rfc3339(SystemTime::now() + Duration::from_secs(60));
            let later = later.to_string();
            w.put_at(&later, Body::Handoff { text: "h".into() });
            stopped_at(&w, &later, stopped_in);
            w.resume_only
                .store(true, std::sync::atomic::Ordering::Relaxed);
            let edit = |r: &mut AgentRecord| r.session_id = Some("newer".into());
            let (refused, _) = w.restart_continued(false, false, None, &edit, None, &live);
            let refused = format!("{:#}", refused.unwrap_err());
            assert!(
                refused.starts_with("nothing shows lh-1 was cleared"),
                "{stopped_in}: {refused}"
            );
        }
    }

    #[test]
    fn a_later_restart_that_sends_no_clear_leaves_an_earlier_one_s_to_resume_from() {
        let refused: &dyn Fn(&mut World) = &|w| {
            w.herdr.fail_prompt = true;
            w.restart(false, false).0.unwrap_err();
            w.herdr.fail_prompt = false;
        };
        let dialog: &dyn Fn(&mut World) = &|w| {
            w.herdr.set_screen_on_prompt(PANE, CLEAR_DIALOG);
            w.restart(false, false).0.unwrap_err();
            w.herdr.set_screen(PANE, MAIN_VIEW);
        };
        for fails in [refused, dialog] {
            let mut w = World::new();
            handed_off_in_old(&w);
            w.restart(false, false).0.unwrap_err();
            fails(&mut w);
            resume_only(&w, false, "old").unwrap();
        }
    }

    #[test]
    fn a_clear_herdr_failed_on_has_resume_prompt_only_refuse_without_denying_it() {
        let mut w = World::new();
        handed_off_in_old(&w);
        w.herdr.fail_prompt_after_delivery = true;
        w.restart(false, false).0.unwrap_err();
        w.herdr.fail_prompt_after_delivery = false;
        refuses_as_never_cleared(&w, "old");
    }

    #[test]
    fn a_handoff_finished_after_the_clear_was_queued_is_named_in_the_refusal() {
        let w = World::new();
        w.restart(true, false).0.unwrap_err();
        fs::File::options()
            .write(true)
            .open(w.state.path().join("handoffs/lh-1/handoff.md"))
            .unwrap()
            .set_modified(SystemTime::now() + Duration::from_secs(60))
            .unwrap();
        handed_off_in_old(&w);
        let refused = format!("{:#}", resume_only(&w, false, "old").unwrap_err());
        assert!(
            refused.contains("no restart has timed out since that handoff was last written"),
            "{refused}"
        );
    }

    #[test]
    fn a_clear_landed_mark_that_can_t_be_read_or_removed_still_drops_the_clear_sent_one() {
        for source in ["fork", "resume"] {
            let w = World::new();
            handed_off_in_old(&w);
            w.restart(false, false).0.unwrap_err();
            let reports = w.state.path().join("reports");
            fs::create_dir(reports.join("lh-1.clear-landed")).unwrap();
            let input = format!(r#"{{"source": "{source}", "session_id": "branched"}}"#);
            let mailboxes = FileMailboxes::in_state(w.state.path());
            session_started(&mailboxes, "lh-1", input.as_bytes(), &|s| s.to_string()).unwrap_err();
            assert!(!reports.join("lh-1.clear-sent").exists());
        }
    }

    #[test]
    fn a_restart_whose_clear_opened_a_dialog_leaves_resume_prompt_only_refusing() {
        let w = World::new();
        w.handed_off();
        w.herdr.set_screen_on_prompt(PANE, CLEAR_DIALOG);
        w.restart(false, false).0.unwrap_err();
        w.herdr.set_screen(PANE, MAIN_VIEW);
        let refused = format!("{:#}", resume_only(&w, false, "old").unwrap_err());
        assert!(
            refused.starts_with("nothing shows lh-1 was cleared"),
            "{refused}"
        );
    }

    #[test]
    fn a_leads_resume_prompt_has_it_re_arm_its_watch_and_a_workers_doesnt() {
        let rearm = "Your `loopherd watch` is no longer running: run `loopherd status` and \
                     `loopherd reports --all --tail 40` (for a fuller history, `--since <time>` \
                     or plain `--all`), then read the skill's Lead section \
                     (`loopherd --skill --section lead`, not the whole skill) and re-arm \
                     your watch as it says.";
        for (lead, wants) in [(true, true), (false, false)] {
            let w = World::new();
            w.handed_off();
            let (result, _) = w.restart_as(false, true, None, &|r| {
                r.role = lead.then_some(crate::ledger::Role::Lead);
                r.herd = Some("h".into());
            });
            result.unwrap();
            let resume = &w.herdr.prompts()[1].1;
            assert!(
                resume.contains(&format!(
                    "Read your handoff at {}, then continue from it.",
                    w.handoff()
                )),
                "{resume}"
            );
            assert_eq!(resume.contains(rearm), wants, "{resume}");
        }
    }

    #[test]
    fn a_leads_resume_prompt_carries_its_resolved_switches_and_review_round_limit() {
        let w = World::new();
        w.handed_off();
        fs::write(
            w.paths().config_dir().join("config.toml"),
            "[lead_defaults]\nnew_tasks = true\n",
        )
        .unwrap();
        let (result, _) = w.restart_as(false, true, None, &|r| {
            r.role = Some(crate::ledger::Role::Lead);
            r.herd = Some("h".into());
        });
        result.unwrap();
        let resume = &w.herdr.prompts()[1].1;
        assert!(
            resume.contains(
                "Your switches: merge on, install off, rebase off, new_tasks on, \
                 design_escalation off, blocked_dialogs off, follow_ups_ready off. Your review-round limit: 5."
            ),
            "{resume}"
        );
    }

    #[test]
    fn a_leads_resume_prompt_re_renders_its_prompt_file_ahead_of_the_handoff_line() {
        let w = World::new();
        w.handed_off();
        let herds = w.paths().herds_dir();
        fs::write(
            herds.join("lead.md"),
            "{name} leads {herd} in {worktree}.\n\
             Merge with GH_TOKEN=$(gh auth token --user me) gh pr merge.\n\
             {switches}\n",
        )
        .unwrap();
        fs::write(
            herds.join("h.toml"),
            "repo = \"/src/repo\"\n[lead]\nprompt_file = \"lead.md\"\nmerge = true\nreview_rounds = 5\n",
        )
        .unwrap();
        let (result, _) = w.restart_as(false, true, None, &|r| {
            r.role = Some(crate::ledger::Role::Lead);
            r.herd = Some("h".into());
            r.worktree = Some("/src/worktrees/lead-h".into());
        });
        result.unwrap();
        let resume = &w.herdr.prompts()[1].1;
        let prompt = "lh-1 leads h in /src/worktrees/lead-h.\n\
                      Merge with GH_TOKEN=$(gh auth token --user me) gh pr merge.\n\
                      merge on\ninstall off\nrebase off\nnew_tasks off\n\
                      design_escalation off\nblocked_dialogs off\nfollow_ups_ready off\n\n\
                      Your review-round limit: 5.";
        assert!(
            resume.starts_with(&format!(
                "{prompt}\n\nRead your handoff at {}, then continue from it.",
                w.handoff()
            )),
            "{resume}"
        );
    }

    fn as_lead(r: &mut AgentRecord) {
        r.role = Some(crate::ledger::Role::Lead);
        r.herd = Some("h".into());
        r.worktree = Some("/src/worktrees/lh-1".into());
    }

    /// lh-1 as a worker of herd `h`, whose `[worker]` is `worker`, kept by
    /// its sandbox; `launched` says whether its Claude got its settings.
    fn as_worker(w: &World, worker: &str, launched: bool) -> impl Fn(&mut AgentRecord) {
        fs::write(
            w.paths().herds_dir().join("h.toml"),
            format!(
                "repo = \"/src/repo\"\n[template.t]\nparams = []\nprompt = \"go\"\n\
                 [worker]\n{worker}\n"
            ),
        )
        .unwrap();
        let dir = w.paths().config_dir().join("sandbox");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("lh-1.member.json"),
            r#"{"herd": "h", "template": "t", "args": []}"#,
        )
        .unwrap();
        let settings = w.settings().display().to_string();
        move |r: &mut AgentRecord| {
            r.herd = Some("h".into());
            r.template = Some("t".into());
            r.claude_args = match launched {
                true => vec![
                    "--settings".into(),
                    settings.clone(),
                    "--strict-mcp-config".into(),
                    "--mcp-config".into(),
                    "w1.mcp.json".into(),
                ],
                false => vec![],
            };
        }
    }

    /// [`as_worker`] started while its herd's sandbox was off, so with no kept record.
    fn as_unkept_worker(w: &World, worker: &str) -> impl Fn(&mut AgentRecord) {
        let edit = as_worker(w, worker, false);
        fs::remove_file(w.paths().config_dir().join("sandbox/lh-1.member.json")).unwrap();
        edit
    }

    /// A worker running in its sandbox, kept with `args`, in a worktree whose
    /// local settings hold `local`.
    fn as_worker_in_worktree(
        w: &World,
        worker: &str,
        args: &[&str],
        local: &str,
    ) -> impl Fn(&mut AgentRecord) {
        let launched = as_worker(w, worker, true);
        let worktree = w.paths().config_dir().join("wt-lh-1");
        fs::create_dir_all(worktree.join(".claude")).unwrap();
        fs::write(worktree.join(".claude/settings.local.json"), local).unwrap();
        let dir = w.paths().config_dir().join("sandbox");
        fs::write(
            dir.join("lh-1.member.json"),
            serde_json::json!({
                "herd": "h",
                "template": "t",
                "args": args,
                "worktree": worktree,
            })
            .to_string(),
        )
        .unwrap();
        launched
    }

    #[test]
    fn a_required_worker_whose_kept_args_or_settings_loosen_its_sandbox_is_refused() {
        let w = World::new();
        w.handed_off();
        let worker =
            as_worker_in_worktree(&w, "sandbox = \"require\"", &["--add-dir", "/tmp"], "{}");

        let (result, _) = w.restart_as(false, true, None, &worker);

        let err = format!("{:#}", result.unwrap_err());
        assert!(
            err.contains(
                "lh-1 can't run sandboxed: its args may loosen its sandbox or permissions: \
                 --add-dir /tmp, from the args it was started with;"
            ),
            "{err}"
        );
        assert!(w.herdr.prompts().is_empty());
    }

    #[test]
    fn a_required_worker_whose_worktree_settings_loosen_its_sandbox_is_refused() {
        let w = World::new();
        w.handed_off();
        let local = r#"{"permissions": {"allow": ["Write"]}}"#;
        let worker = as_worker_in_worktree(&w, "sandbox = \"require\"", &[], local);

        let (result, _) = w.restart_as(false, true, None, &worker);

        let file = (w.paths().config_dir()).join("wt-lh-1/.claude/settings.local.json");
        assert_eq!(
            format!("{:#}", result.unwrap_err()),
            format!(
                "sandbox: lh-1 can't run sandboxed: your Claude settings loosen its sandbox: {}: \
                 permissions.allow opens Write to writes; remove those, or set [worker] sandbox \
                 = \"prefer\" in herd h to run it with them as warnings",
                file.display()
            )
        );
        assert!(w.herdr.prompts().is_empty());
    }

    #[test]
    fn a_worker_running_sandboxed_without_its_mcp_lock_is_restarted_with_a_warning() {
        let w = World::new();
        w.handed_off();
        let launched = as_worker(&w, "sandbox = \"require\"", true);
        let worker = |r: &mut AgentRecord| {
            launched(r);
            r.claude_args.retain(|a| a != "--strict-mcp-config");
        };

        let (result, _) = w.restart_as(false, true, None, &worker);

        let out = result.unwrap();
        assert!(
            out.ends_with(
                "\nwarning: lh-1 was started with every MCP server you configure, not only its \
                 herd's [worker] mcp_servers; quit its Claude and run loopherd revive --name lh-1"
            ),
            "{out}"
        );
        assert!(!out.contains("unsandboxed"), "{out}");
    }

    #[test]
    fn a_preferred_worker_whose_worktree_settings_loosen_its_sandbox_is_restarted_with_warnings() {
        let w = World::new();
        w.handed_off();
        let local = r#"{"permissions": {"allow": ["Write"]}}"#;
        let worker =
            as_worker_in_worktree(&w, "sandbox = \"prefer\"", &["--add-dir", "/tmp"], local);

        let (result, _) = w.restart_as(false, true, None, &worker);

        let out = result.unwrap();
        let worktree = w.paths().config_dir().join("wt-lh-1");
        let file = worktree.join(".claude/settings.local.json");
        assert!(
            out.contains(&format!(
                "warning: lh-1's sandbox is loosened by {}: permissions.allow opens Write to \
                 writes",
                file.display()
            )),
            "{out}"
        );
        assert!(
            out.contains(
                "warning: lh-1 starts with an arg that may loosen its sandbox or permissions: \
                 --add-dir /tmp, from the args it was started with"
            ),
            "{out}"
        );
    }

    #[test]
    fn a_worker_running_in_its_sandbox_is_restarted() {
        let w = World::new();
        w.handed_off();
        let worker = as_worker(&w, "sandbox = \"require\"", true);

        let (result, _) = w.restart_as(false, true, None, &worker);

        assert!(!result.unwrap().contains("warning"));
        assert!(!w.settings().exists(), "restart writes no settings");
    }

    #[test]
    fn a_required_worker_started_without_its_sandbox_is_refused_and_nothing_is_cleared() {
        let w = World::new();
        w.handed_off();
        let worker = as_worker(&w, "sandbox = \"require\"", false);

        let (result, _) = w.restart_as(false, true, None, &worker);

        assert_eq!(
            format!("{:#}", result.unwrap_err()),
            "sandbox: lh-1 can't run sandboxed: it was started without its sandbox; quit its \
             Claude and run loopherd revive --name lh-1 to resume it sandboxed, or set [worker] \
             sandbox = \"prefer\" in herd h to run it unsandboxed"
        );
        assert!(w.herdr.prompts().is_empty());
    }

    #[test]
    fn a_sandboxed_worker_whose_herd_is_gone_is_refused_naming_the_herd() {
        let w = World::new();
        w.handed_off();
        let worker = as_worker(&w, "sandbox = \"require\"", true);
        fs::remove_file(w.paths().herds_dir().join("h.toml")).unwrap();

        let (result, _) = w.restart_as(false, true, None, &worker);

        assert_eq!(
            format!("{:#}", result.unwrap_err()),
            "sandbox: lh-1 was started in herd h's worker sandbox, and herd h is gone; restore \
             its herd file, or run loopherd retire lh-1"
        );
        assert!(w.herdr.prompts().is_empty());
    }

    #[test]
    fn a_preferred_worker_started_without_its_sandbox_is_restarted_with_a_warning() {
        let w = World::new();
        w.handed_off();
        let worker = as_worker(&w, "sandbox = \"prefer\"", false);

        let (result, _) = w.restart_as(false, true, None, &worker);

        assert!(
            result.as_ref().unwrap().ends_with(
                "\nwarning: lh-1 runs unsandboxed (it was started without its sandbox)\n\
                     warning: lh-1 was started with every MCP server you configure, not only its \
                     herd's [worker] mcp_servers; quit its Claude and run loopherd revive --name \
                     lh-1"
            ),
            "{result:?}"
        );
    }

    #[test]
    fn a_preferred_worker_started_without_its_sandbox_is_warned_of_its_kept_args() {
        let w = World::new();
        w.handed_off();
        let worker = as_worker(&w, "sandbox = \"prefer\"", false);
        fs::write(
            w.paths().config_dir().join("sandbox/lh-1.member.json"),
            r#"{"herd": "h", "template": "t", "args": ["--add-dir", "/x"]}"#,
        )
        .unwrap();

        let (result, _) = w.restart_as(false, true, None, &worker);

        let out = result.unwrap();
        assert!(
            out.contains(
                "warning: lh-1 starts with an arg that may loosen its sandbox or permissions: \
                 --add-dir /x, from the args it was started with"
            ),
            "{out}"
        );
    }

    #[test]
    fn a_credentials_herds_worker_started_without_its_sandbox_is_refused_even_under_prefer() {
        let w = World::new();
        w.handed_off();
        let worker = as_worker(
            &w,
            "sandbox = \"prefer\"\n[lead]\nprompt = \"go\"\nmerge_guard = \"credentials\"",
            false,
        );

        let (result, _) = w.restart_as(false, true, None, &worker);

        assert_eq!(
            format!("{:#}", result.unwrap_err()),
            "sandbox: lh-1 can't run sandboxed: it was started without its sandbox; quit its \
             Claude and run loopherd revive --name lh-1 to resume it sandboxed, or set [lead] \
             merge_guard = \"hook\" in herd h to run it unsandboxed with your GitHub \
             credentials"
        );
        assert!(w.herdr.prompts().is_empty());
    }

    #[test]
    fn a_credentials_herds_worker_with_its_sandbox_off_is_not_restarted_kept_or_not() {
        for kept in [false, true] {
            let w = World::new();
            w.handed_off();
            let worker =
                "sandbox = \"off\"\n[lead]\nprompt = \"go\"\nmerge_guard = \"credentials\"";
            let edit: Box<dyn Fn(&mut AgentRecord)> = match kept {
                true => Box::new(as_worker(&w, worker, false)),
                false => Box::new(as_unkept_worker(&w, worker)),
            };

            let (result, _) = w.restart_as(false, true, None, &edit);

            assert_eq!(
                format!("{:#}", result.unwrap_err()),
                "sandbox: lh-1 can't start with merge_guard = \"credentials\": its workers must \
                 run sandboxed, or it could have one merge or force-push as you, and [worker] \
                 sandbox is \"off\", not \"require\"; run loopherd herd set h worker.sandbox \
                 '\"require\"', or loopherd herd set h lead.merge_guard '\"hook\"'",
                "{kept}"
            );
            assert!(w.herdr.prompts().is_empty(), "{kept}");
        }
    }

    #[test]
    fn a_credentials_herds_attended_member_with_its_sandbox_off_is_not_restarted() {
        let w = World::new();
        w.handed_off();
        let worker = as_unkept_worker(
            &w,
            "sandbox = \"off\"\n[lead]\nprompt = \"go\"\nmerge_guard = \"credentials\"",
        );
        let grill = |r: &mut AgentRecord| {
            worker(r);
            r.attended = Some(Default::default());
        };

        let (result, _) = w.restart_as(false, true, None, &grill);

        let err = format!("{:#}", result.unwrap_err());
        assert!(
            err.starts_with(
                "sandbox: lh-1 can't start with merge_guard = \"credentials\": its workers must \
                 run sandboxed"
            ),
            "{err}"
        );
        assert!(w.herdr.prompts().is_empty());
    }

    #[test]
    fn an_unkept_worker_whose_herd_file_is_broken_is_not_restarted() {
        let w = World::new();
        w.handed_off();
        let worker = as_unkept_worker(
            &w,
            "sandbox = \"off\"\n[lead]\nprompt = \"go\"\nmerge_guard = \"credentials",
        );

        let (result, _) = w.restart_as(false, true, None, &worker);

        let err = format!("{:#}", result.unwrap_err());
        assert!(err.starts_with("sandbox: herd: "), "{err}");
        assert!(err.contains("h.toml"), "{err}");
        assert!(w.herdr.prompts().is_empty());
    }

    #[test]
    fn an_unkept_worker_whose_herd_is_gone_is_restarted() {
        let w = World::new();
        w.handed_off();
        let worker = as_unkept_worker(&w, "");
        fs::remove_file(w.paths().herds_dir().join("h.toml")).unwrap();

        let (result, _) = w.restart_as(false, true, None, &worker);

        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn a_lead_running_in_its_sandbox_is_restarted() {
        let w = World::new();
        w.handed_off();
        w.prepared();

        let (result, ledger) = w.restart_as(false, true, None, &as_lead);

        assert!(!result.unwrap().contains("warning"));
        assert_eq!(ledger.0["lh-1"].unsandboxed, None);
    }

    #[test]
    fn a_leads_restart_leaves_its_launch_record_and_its_path_as_they_were() {
        let w = World::new();
        w.handed_off();
        w.prepared();
        let record = w.paths().config_dir().join("sandbox/lh-1.lead.json");
        let kept = r#"{"herd": "h", "args": [], "path": "/recorded/bin"}"#;
        fs::write(&record, kept).unwrap();

        let (result, _) = w.restart_as(false, true, None, &as_lead);

        assert!(result.is_ok(), "{result:?}");
        assert_eq!(
            w.herdr.prompts().first().map(|p| p.1.as_str()),
            Some("/clear")
        );
        assert_eq!(fs::read_to_string(&record).unwrap(), kept);
    }

    /// Plants the zero-byte, read-only files Claude's sandbox leaves in a
    /// lead worktree's `.claude/` for protected paths that didn't exist.
    fn plant_sandbox_placeholders(worktree: &Path) -> Vec<PathBuf> {
        use std::os::unix::fs::PermissionsExt;
        let dir = worktree.join(".claude");
        fs::create_dir_all(&dir).unwrap();
        [
            "settings.json",
            "settings.local.json",
            "agents",
            "hooks",
            "launch.json",
        ]
        .iter()
        .map(|name| {
            let file = dir.join(name);
            fs::write(&file, "").unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
            file
        })
        .collect()
    }

    #[test]
    fn a_lead_whose_worktree_holds_sandbox_placeholders_is_restarted_and_they_stay() {
        let w = World::new();
        w.handed_off();
        let repo = w.state.path().join("repo");
        fs::write(
            w.paths().herds_dir().join("h.toml"),
            format!("repo = \"{}\"\n[lead]\nprompt = \"go\"\n", repo.display()),
        )
        .unwrap();
        w.prepared();
        let worktree = crate::worktree::worktree_path(&repo, "lh-1");
        let placeholders = plant_sandbox_placeholders(&worktree);

        let (result, _) = w.restart_as(false, true, None, &|r| {
            as_lead(r);
            r.worktree = Some(worktree.clone());
        });

        let out = result.unwrap();
        assert!(!out.contains("warning"), "{out}");
        for file in placeholders {
            assert_eq!(fs::read(&file).unwrap(), b"", "{} stays", file.display());
        }
    }

    #[test]
    fn a_lead_whose_herd_switches_changed_since_it_started_is_restarted_with_a_warning() {
        let w = World::new();
        w.handed_off();
        w.prepared();
        fs::write(
            w.paths().herds_dir().join("h.toml"),
            "repo = \"/src/repo\"\n[lead]\nprompt = \"go\"\ninstall = true\n",
        )
        .unwrap();

        let (result, _) = w.restart_as(false, true, None, &as_lead);

        assert!(
            result.as_ref().unwrap().ends_with(
                "\nwarning: lh-1's sandbox was set before herd h's current switches, which reach \
                 it only when its Claude starts again; quit its Claude and run loopherd revive \
                 --name lh-1"
            ),
            "{result:?}"
        );
    }

    #[test]
    fn a_lead_started_by_an_older_loopherd_without_its_routine_allows_is_told_so_on_restart() {
        let w = World::new();
        w.handed_off();
        w.prepared();
        let mut settings: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(w.settings()).unwrap()).unwrap();
        settings["permissions"]["allow"]
            .as_array_mut()
            .unwrap()
            .retain(|rule| !rule.as_str().unwrap().starts_with("Bash(loopherd feed"));
        fs::write(w.settings(), settings.to_string()).unwrap();

        let (result, _) = w.restart_as(false, true, None, &as_lead);

        assert!(
            result.as_ref().unwrap().ends_with(
                "\nwarning: lh-1's settings were written by an older loopherd, without the \
                 allows its routine loopherd commands now get, which reach it only when its \
                 Claude starts again; quit its Claude and run loopherd revive --name lh-1"
            ),
            "{result:?}"
        );
        assert!(
            !fs::read_to_string(w.settings())
                .unwrap()
                .contains("loopherd feed"),
            "restart checks the running lead's settings and doesn't rewrite them"
        );
    }

    #[test]
    fn a_lead_started_before_the_built_in_mcp_tools_were_denied_is_told_so_on_restart() {
        let w = World::new();
        w.handed_off();
        w.prepared();
        let mut settings: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(w.settings()).unwrap()).unwrap();
        settings["permissions"]["deny"]
            .as_array_mut()
            .unwrap()
            .retain(|rule| !["Artifact", "mcp__*"].contains(&rule.as_str().unwrap()));
        fs::write(w.settings(), settings.to_string()).unwrap();

        let (result, _) = w.restart_as(false, true, None, &as_lead);

        assert!(
            result.as_ref().unwrap().ends_with(
                "\nwarning: lh-1's settings were written by an older loopherd, without the \
                 denies that keep Claude Code's built-in MCP tools from it, which reach it only \
                 when its Claude starts again; quit its Claude and run loopherd revive --name lh-1"
            ),
            "{result:?}"
        );
    }

    #[test]
    fn a_lead_started_before_its_machines_token_was_hidden_is_told_so_on_restart() {
        let w = World::new();
        w.handed_off();
        let config = w.paths().config_dir().to_path_buf();
        let hosts = "[authority]\nurl = \"https://desk:7443\"\n";
        fs::write(config.join("config.toml"), hosts).unwrap();
        w.prepared();
        let private = config.join("authority/private").display().to_string();
        let mut settings: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(w.settings()).unwrap()).unwrap();
        for list in ["/permissions/deny", "/sandbox/filesystem/denyRead"] {
            let list = settings.pointer_mut(list).unwrap().as_array_mut().unwrap();
            let all = list.len();
            list.retain(|entry| !entry.as_str().unwrap().contains(&private));
            assert_eq!(list.len(), all - 1);
        }
        fs::write(w.settings(), settings.to_string()).unwrap();

        let (result, _) = w.restart_as(false, true, None, &as_lead);

        assert!(
            result.as_ref().unwrap().ends_with(
                "\nwarning: lh-1's settings were written by an older loopherd, without the \
                 denies that keep the authority's token from it, which reach it only when its \
                 Claude starts again; quit its Claude and run loopherd revive --name lh-1"
            ),
            "{result:?}"
        );
    }

    #[test]
    fn a_lead_started_before_the_outbox_was_denied_its_file_tools_is_told_so_on_restart() {
        let w = World::new();
        w.handed_off();
        w.prepared();
        let rule = format!(
            "Edit(/{}/**)",
            w.paths().state_dir().join("authority").display()
        );
        let mut settings: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(w.settings()).unwrap()).unwrap();
        let deny = settings["permissions"]["deny"].as_array_mut().unwrap();
        let all = deny.len();
        deny.retain(|denied| *denied != rule.as_str());
        assert_eq!(deny.len(), all - 1);
        fs::write(w.settings(), settings.to_string()).unwrap();

        let (result, _) = w.restart_as(false, true, None, &as_lead);

        assert!(
            result.as_ref().unwrap().ends_with(
                "\nwarning: lh-1's settings were written by an older loopherd, without the deny \
                 that keeps its file tools from what loopherd host sends, which reach it only \
                 when its Claude starts again; quit its Claude and run loopherd revive --name lh-1"
            ),
            "{result:?}"
        );
    }

    #[test]
    fn a_lead_s_writable_state_dirs_exist_when_it_is_cleared() {
        let mut w = World::new();
        w.handed_off();
        w.prepared();
        let state = w.paths().state_dir().to_path_buf();
        fs::remove_dir_all(state.join("broker")).unwrap();
        let dirs = ["broker/lh-1/requests", "handoffs/lh-1"].map(|d| state.join(d));
        let seen = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let record = (seen.clone(), dirs.clone());
        w.herdr.on_prompt = Some(Box::new(move |text| {
            let (seen, dirs) = &record;
            if text == "/clear" {
                *seen.lock().unwrap() = dirs.iter().map(|d| d.is_dir()).collect();
            }
        }));

        let (result, _) = w.restart_as(false, true, None, &as_lead);

        result.unwrap();
        assert_eq!(*seen.lock().unwrap(), [true, true], "{dirs:?}");
    }

    #[test]
    fn a_lead_s_writable_state_dir_that_can_t_be_made_refuses_the_restart_naming_it() {
        let w = World::new();
        w.handed_off();
        w.prepared();
        let broker = w.paths().state_dir().join("broker");
        fs::remove_dir_all(&broker).unwrap();
        fs::write(&broker, "").unwrap();

        let (result, _) = w.restart_as(false, true, None, &as_lead);

        let error = format!("{:#}", result.unwrap_err());
        assert!(
            error.contains(&format!("create {}: ", broker.display())),
            "{error}"
        );
        assert!(w.herdr.prompts().is_empty());
    }

    #[test]
    fn another_lead_starting_doesn_t_tell_a_running_lead_its_sandbox_is_stale() {
        let w = World::new();
        w.handed_off();
        w.prepared();
        fs::create_dir_all(w.paths().state_dir().join("broker/lead-g/requests")).unwrap();

        let (result, _) = w.restart_as(false, true, None, &as_lead);

        assert!(!result.as_ref().unwrap().contains("warning"), "{result:?}");
    }

    #[test]
    fn a_lead_started_with_all_of_broker_denied_is_told_its_sandbox_is_stale() {
        let w = World::new();
        w.handed_off();
        w.prepared();
        let mut settings: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(w.settings()).unwrap()).unwrap();
        let blanket = format!("Edit(/{}/broker/**)", w.paths().state_dir().display());
        settings["permissions"]["deny"]
            .as_array_mut()
            .unwrap()
            .push(blanket.into());
        fs::write(w.settings(), settings.to_string()).unwrap();

        let (result, _) = w.restart_as(false, true, None, &as_lead);

        assert!(
            result
                .as_ref()
                .unwrap()
                .contains("lh-1's sandbox was set before herd h's current switches"),
            "{result:?}"
        );
    }

    #[test]
    fn a_lead_the_ledger_calls_a_worker_is_still_checked_as_the_lead_loopherd_kept() {
        let w = World::new();
        w.handed_off();
        w.prepared();

        let (result, _) = w.restart_as(false, true, None, &|r| {
            r.claude_args = vec![];
        });

        assert!(
            format!("{:#}", result.unwrap_err()).starts_with(
                "sandbox: lh-1 can't run sandboxed: it was started without its sandbox;"
            )
        );
        assert!(w.herdr.prompts().is_empty());
    }

    #[test]
    fn a_lead_whose_user_settings_loosen_its_sandbox_is_not_cleared_under_require() {
        let w = World::new();
        w.handed_off();
        w.prepared();
        let settings = w.user_settings(r#"{"sandbox": {"excludedCommands": ["docker *"]}}"#);

        let (result, _) = w.restart_as(false, true, None, &as_lead);

        assert_eq!(
            format!("{:#}", result.unwrap_err()),
            format!(
                "sandbox: lh-1 can't run sandboxed: your Claude settings loosen its sandbox: \
                 {}: sandbox.excludedCommands runs \"docker *\" outside it; remove those, or set \
                 [lead] sandbox = \"prefer\" in herd h to start it with them as warnings",
                settings.display()
            )
        );
        assert!(w.herdr.prompts().is_empty());
    }

    #[test]
    fn a_running_lead_whose_claude_config_dirs_settings_loosen_its_sandbox_is_refused() {
        let w = World::new();
        w.prepared();
        let config_dir = w.state.path().join("cfg");
        fs::create_dir_all(&config_dir).unwrap();
        let file = config_dir.join("settings.json");
        fs::write(&file, r#"{"sandbox": {"excludedCommands": ["docker *"]}}"#).unwrap();
        let paths = Paths {
            claude_config_dir: Some(config_dir),
            ..w.paths()
        };
        let mut running = record("lh-1");
        running.claude_args = w.sandboxed_args();
        as_lead(&mut running);

        let checked = sandbox::check_running(&paths, &w.procs, &running, "h");

        let shown = format!("{:#}", checked.err().unwrap());
        assert!(
            shown.contains(&format!(
                "{}: sandbox.excludedCommands runs \"docker *\" outside it",
                file.display()
            )),
            "{shown}"
        );
    }

    #[test]
    fn a_lead_on_prefer_whose_user_settings_loosen_its_sandbox_is_restarted_with_a_warning() {
        let w = World::new();
        w.handed_off();
        fs::write(
            w.paths().herds_dir().join("h.toml"),
            "repo = \"/src/repo\"\n[lead]\nprompt = \"go\"\nsandbox = \"prefer\"\n",
        )
        .unwrap();
        w.prepared();
        let settings = w.user_settings(r#"{"sandbox": {"excludedCommands": ["docker *"]}}"#);

        let (result, ledger) = w.restart_as(false, true, None, &as_lead);

        let out = result.unwrap();
        assert!(
            out.ends_with(&format!(
                "\nwarning: lh-1's sandbox is loosened by {}: sandbox.excludedCommands runs \
                 \"docker *\" outside it",
                settings.display()
            )),
            "{out}"
        );
        assert_eq!(ledger.0["lh-1"].unsandboxed, None);
    }

    #[test]
    fn a_lead_started_with_an_arg_outside_the_allowlist_is_not_cleared_under_require() {
        let w = World::new();
        w.handed_off();
        let herd = w.paths().herds_dir().join("h.toml");
        let require = fs::read_to_string(&herd).unwrap();
        fs::write(&herd, format!("{require}sandbox = \"prefer\"\n")).unwrap();
        let lead = sandbox::Lead {
            herd: "h".into(),
            args: vec!["--add-dir".into(), "/srv".into()],
            path: None,
        };
        sandbox::prepare(&w.paths(), "lh-1", &lead, || {
            Ok(crate::sandbox::Sockets::Blocked)
        })
        .unwrap();
        fs::write(&herd, require).unwrap();

        let (result, _) = w.restart_as(false, true, None, &as_lead);

        assert!(format!("{:#}", result.unwrap_err()).starts_with(
            "sandbox: lh-1 can't run sandboxed: its args may loosen its sandbox or \
                 permissions: --add-dir /srv, from the args it was started with; a lead takes \
                 only --model, --effort, --verbose and --permission-mode default, manual, auto or plan, \
                 so retire it and start it again with loopherd lead h, without those,"
        ));
        assert!(w.herdr.prompts().is_empty());
    }

    #[test]
    fn a_lead_on_prefer_started_with_an_arg_outside_the_allowlist_is_restarted_with_a_warning() {
        let w = World::new();
        w.handed_off();
        fs::write(
            w.paths().herds_dir().join("h.toml"),
            "repo = \"/src/repo\"\n[lead]\nprompt = \"go\"\nsandbox = \"prefer\"\n",
        )
        .unwrap();
        let lead = sandbox::Lead {
            herd: "h".into(),
            args: vec!["--permission-mode".into(), "bypassPermissions".into()],
            path: None,
        };
        sandbox::prepare(&w.paths(), "lh-1", &lead, || {
            Ok(crate::sandbox::Sockets::Blocked)
        })
        .unwrap();

        let (result, _) = w.restart_as(false, true, None, &as_lead);

        let out = result.unwrap();
        assert!(
            out.contains(
                "\nwarning: lh-1 starts with an arg that may loosen its sandbox or permissions: \
                 --permission-mode bypassPermissions, from the args it was started with"
            ),
            "{out}"
        );
    }

    #[test]
    fn a_lead_kept_with_loopherds_own_mcp_flags_from_before_is_cleared_under_require() {
        let w = World::new();
        w.handed_off();
        w.prepared();
        fs::write(
            w.paths().config_dir().join("sandbox/lh-1.lead.json"),
            r#"{"herd": "h", "args": ["--mcp-config", "a.json", "--strict-mcp-config",
                "--model", "opus"]}"#,
        )
        .unwrap();

        let (result, _) = w.restart_as(false, true, None, &as_lead);

        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn a_lead_started_with_every_mcp_server_is_restarted_with_a_warning() {
        let w = World::new();
        w.handed_off();
        w.prepared();

        let (result, _) = w.restart_as(false, true, None, &|r| {
            as_lead(r);
            r.claude_args.truncate(2);
        });

        let out = result.unwrap();
        assert!(
            out.ends_with(
                "\nwarning: lh-1 was started with every MCP server you configure, not only its \
                 herd's [lead] mcp_servers; quit its Claude and run loopherd revive --name lh-1"
            ),
            "{out}"
        );
    }

    fn unsandboxed(r: &mut AgentRecord) {
        as_lead(r);
        r.claude_args = vec!["--model".into(), "opus".into()];
    }

    #[test]
    fn a_lead_running_without_its_sandbox_is_not_cleared_under_require() {
        let w = World::new();
        w.handed_off();

        let (result, _) = w.restart_as(false, true, None, &unsandboxed);

        assert_eq!(
            format!("{:#}", result.unwrap_err()),
            "sandbox: lh-1 can't run sandboxed: it was started without its sandbox; quit its \
             Claude and run loopherd revive --name lh-1 to resume it sandboxed, or set [lead] \
             sandbox = \"prefer\" in herd h to run it guarded by its tool hook alone"
        );
        assert!(w.herdr.prompts().is_empty());
    }

    /// lh-1 as a lead whose ledger records its sandboxed launch, claiming the
    /// Claude `FakeProcs::pane` runs as pid 30.
    fn claimed_lead(r: &mut AgentRecord) {
        as_lead(r);
        r.process = Some(crate::ledger::Process {
            pid: 30,
            start: 300,
        });
    }

    #[test]
    fn a_lead_relaunched_without_its_settings_is_not_cleared_under_require_whatever_its_ledger_says()
     {
        let mut w = World::new();
        w.handed_off();
        w.prepared();
        w.procs.set_cmdline(30, &["claude", "--resume", "abc"]);

        let (result, _) = w.restart_as(false, true, None, &claimed_lead);

        assert_eq!(
            format!("{:#}", result.unwrap_err()),
            "sandbox: lh-1 can't run sandboxed: it was started without its sandbox; quit its \
             Claude and run loopherd revive --name lh-1 to resume it sandboxed, or set [lead] \
             sandbox = \"prefer\" in herd h to run it guarded by its tool hook alone"
        );
        assert!(w.herdr.prompts().is_empty());
    }

    #[test]
    fn a_lead_whose_live_claude_runs_with_its_launch_flags_is_restarted() {
        let mut w = World::new();
        w.handed_off();
        w.prepared();
        let args = w.sandboxed_args();
        let live: Vec<&str> = ["claude"]
            .into_iter()
            .chain(args.iter().map(String::as_str))
            .collect();
        w.procs.set_cmdline(30, &live);

        let (result, _) = w.restart_as(false, true, None, &claimed_lead);

        assert!(!result.unwrap().contains("warning"));
    }

    #[test]
    fn a_lead_with_no_kept_record_whose_live_claude_has_its_launch_flags_is_restarted() {
        let mut w = World::new();
        w.handed_off();
        w.prepared();
        fs::remove_file(w.paths().config_dir().join("sandbox/lh-1.lead.json")).unwrap();
        let args = w.sandboxed_args();
        let live: Vec<&str> = [crate::process::NODE, crate::process::NPM_CLI]
            .into_iter()
            .chain(args.iter().map(String::as_str))
            .collect();
        w.procs.set_cmdline(30, &live);

        let (result, _) = w.restart_as(false, true, None, &claimed_lead);

        let out = result.unwrap();
        assert!(!out.contains("warning"), "{out}");
    }

    #[test]
    fn a_lead_on_prefer_running_without_its_sandbox_is_restarted_with_a_warning() {
        let w = World::new();
        w.handed_off();
        fs::write(
            w.paths().herds_dir().join("h.toml"),
            "repo = \"/src/repo\"\n[lead]\nprompt = \"go\"\nsandbox = \"prefer\"\n",
        )
        .unwrap();

        let (result, ledger) = w.restart_as(false, true, None, &unsandboxed);

        let out = result.unwrap();
        assert!(
            out.ends_with(
                "\nwarning: lh-1 was started with every MCP server you configure, not only its \
                 herd's [lead] mcp_servers; quit its Claude and run loopherd revive --name lh-1\n\
                 warning: lh-1 runs without its sandbox (it was started without its sandbox), \
                 guarded by its tool hook alone"
            ),
            "{out}"
        );
        assert_eq!(
            ledger.0["lh-1"].unsandboxed.as_deref(),
            Some("it was started without its sandbox")
        );
    }

    #[test]
    fn a_windows_lead_on_prefer_launched_with_its_settings_stays_flagged_unsandboxed() {
        let w = World {
            native_windows: true,
            ..World::new()
        };
        w.handed_off();
        fs::write(
            w.paths().herds_dir().join("h.toml"),
            "repo = \"/src/repo\"\n[lead]\nprompt = \"go\"\nsandbox = \"prefer\"\n",
        )
        .unwrap();

        let (result, ledger) = w.restart_as(false, true, None, &as_lead);

        let out = result.unwrap();
        let why = "Claude Code has no sandbox on native Windows";
        assert!(
            out.ends_with(&format!(
                "\nwarning: lh-1 runs without its sandbox ({why}), guarded by its tool hook alone"
            )),
            "{out}"
        );
        assert_eq!(ledger.0["lh-1"].unsandboxed.as_deref(), Some(why));
    }

    #[test]
    fn a_windows_lead_started_without_its_settings_is_restarted_with_a_warning() {
        let w = World {
            native_windows: true,
            ..World::new()
        };
        w.handed_off();
        fs::write(
            w.paths().herds_dir().join("h.toml"),
            "repo = \"/src/repo\"\n[lead]\nprompt = \"go\"\nsandbox = \"prefer\"\n",
        )
        .unwrap();

        let (result, _) = w.restart_as(false, true, None, &unsandboxed);

        let out = result.unwrap();
        assert!(
            out.contains(
                "warning: lh-1 was started without its settings, so its permission rules don't \
                 hold and its loopherd commands skip its broker; quit its Claude and run loopherd \
                 revive --name lh-1"
            ),
            "{out}"
        );
    }

    #[test]
    fn a_windows_lead_under_require_is_not_cleared() {
        let w = World {
            native_windows: true,
            ..World::new()
        };
        w.handed_off();

        let (result, _) = w.restart_as(false, true, None, &as_lead);

        let err = format!("{:#}", result.unwrap_err());
        assert!(err.contains("WSL2"), "{err}");
        assert!(
            err.contains("loopherd herd set h lead.sandbox '\"prefer\"'"),
            "{err}"
        );
        assert!(w.herdr.prompts().is_empty());
    }

    #[test]
    fn a_windows_credentials_lead_on_prefer_is_not_cleared() {
        let w = World {
            native_windows: true,
            ..World::new()
        };
        w.handed_off();
        fs::write(
            w.paths().herds_dir().join("h.toml"),
            "repo = \"/src/repo\"\n[lead]\nprompt = \"go\"\nsandbox = \"prefer\"\n\
             merge_guard = \"credentials\"\n[worker]\nsandbox = \"require\"\n",
        )
        .unwrap();

        let (result, _) = w.restart_as(false, true, None, &as_lead);

        let err = format!("{:#}", result.unwrap_err());
        assert!(err.contains("GitHub credentials"), "{err}");
        assert!(
            err.contains("loopherd herd set h lead.merge_guard '\"hook\"'"),
            "{err}"
        );
        assert!(w.herdr.prompts().is_empty());
    }

    #[test]
    fn a_lead_on_prefer_keeps_its_recorded_reason_for_running_without_its_sandbox() {
        let w = World::new();
        w.handed_off();
        fs::write(
            w.paths().herds_dir().join("h.toml"),
            "repo = \"/src/repo\"\n[lead]\nprompt = \"go\"\nsandbox = \"prefer\"\n",
        )
        .unwrap();

        let (result, ledger) = w.restart_as(false, true, None, &|r| {
            unsandboxed(r);
            r.unsandboxed = Some("bubblewrap not installed".into());
        });

        let out = result.unwrap();
        assert!(
            out.ends_with(
                "\nwarning: lh-1 runs without its sandbox (bubblewrap not installed), \
                 guarded by its tool hook alone"
            ),
            "{out}"
        );
        assert_eq!(
            ledger.0["lh-1"].unsandboxed.as_deref(),
            Some("bubblewrap not installed")
        );
    }

    #[test]
    fn a_credentials_lead_running_without_its_sandbox_is_not_cleared_even_under_prefer() {
        let w = World::new();
        w.handed_off();
        fs::write(
            w.paths().herds_dir().join("h.toml"),
            "repo = \"/src/repo\"\n[lead]\nprompt = \"go\"\nsandbox = \"prefer\"\n\
             merge_guard = \"credentials\"\n",
        )
        .unwrap();

        let (result, _) = w.restart_as(false, true, None, &unsandboxed);

        assert_eq!(
            format!("{:#}", result.unwrap_err()),
            "sandbox: lh-1 can't start with merge_guard = \"credentials\": it was started \
             without its sandbox, so it can read your GitHub credentials; quit its Claude and \
             run loopherd revive --name lh-1 to resume it sandboxed"
        );
        assert!(w.herdr.prompts().is_empty());
    }

    fn sockets_unblocked(r: &mut AgentRecord) {
        as_lead(r);
        r.sockets_unblocked = Some("Claude Code finds no seccomp filter".into());
    }

    fn herd_file(w: &World, lead: &str) {
        fs::write(
            w.paths().herds_dir().join("h.toml"),
            format!("repo = \"/src/repo\"\n[lead]\nprompt = \"go\"\n{lead}"),
        )
        .unwrap();
    }

    #[test]
    fn a_lead_started_with_sockets_open_is_not_cleared_under_require() {
        let w = World::new();
        w.handed_off();
        w.prepared();

        let (result, _) = w.restart_as(false, true, None, &sockets_unblocked);

        assert_eq!(
            format!("{:#}", result.unwrap_err()),
            "sandbox: lh-1 can't run sandboxed: it was started with a sandbox that can't block \
             Unix sockets (Claude Code finds no seccomp filter); quit its Claude and run \
             loopherd revive --name lh-1 to resume it with them blocked, or set [lead] sandbox = \
             \"prefer\" in herd h to run it with them open"
        );
        assert!(w.herdr.prompts().is_empty());
    }

    #[test]
    fn a_credentials_lead_started_with_sockets_open_is_not_cleared_even_under_prefer() {
        let w = World::new();
        w.handed_off();
        herd_file(&w, "sandbox = \"prefer\"\n");
        w.prepared();
        herd_file(&w, "sandbox = \"prefer\"\nmerge_guard = \"credentials\"\n");

        let (result, _) = w.restart_as(false, true, None, &sockets_unblocked);

        assert_eq!(
            format!("{:#}", result.unwrap_err()),
            "sandbox: lh-1 can't start with merge_guard = \"credentials\": it was started with \
             a sandbox that can't block Unix sockets (Claude Code finds no seccomp filter), so \
             it could use your ssh agent; quit its Claude and run loopherd revive --name lh-1 \
             to resume it with them blocked, or set [lead] merge_guard = \"hook\" in herd h"
        );
        assert!(w.herdr.prompts().is_empty());
    }

    #[test]
    fn a_lead_whose_herd_now_pairs_credentials_with_every_socket_open_is_not_cleared() {
        let w = World::new();
        w.handed_off();
        herd_file(&w, "");
        w.prepared();
        herd_file(
            &w,
            "merge_guard = \"credentials\"\nunix_sockets = \"all\"\n\
             [worker]\nsandbox = \"require\"\n",
        );

        let (result, _) = w.restart_as(false, true, None, &as_lead);

        assert_eq!(
            format!("{:#}", result.unwrap_err()),
            "sandbox: lh-1 can't start with merge_guard = \"credentials\": unix_sockets = \
             \"all\" opens your ssh agent, Git Credential Manager through WSL2 interop and the \
             Secret Service keyring to it, each of which acts as you; run loopherd herd unset h \
             lead.unix_sockets, or loopherd herd set h lead.merge_guard '\"hook\"'"
        );
        assert!(w.herdr.prompts().is_empty());
    }

    #[test]
    fn a_lead_on_prefer_started_with_sockets_open_is_restarted_with_a_warning() {
        let w = World::new();
        w.handed_off();
        herd_file(&w, "sandbox = \"prefer\"\n");
        w.prepared();

        let (result, ledger) = w.restart_as(false, true, None, &sockets_unblocked);

        let out = result.unwrap();
        assert!(
            out.ends_with(
                "\nwarning: lh-1's sandbox can't block Unix sockets (Claude Code finds no \
                 seccomp filter), so herdr, your ssh agent and WSL2's Windows interop stay open \
                 to it; fix the sandbox check's cause, then quit its Claude and run loopherd \
                 revive --name lh-1 to resume it with them blocked"
            ),
            "{out}"
        );
        assert_eq!(
            ledger.0["lh-1"].sockets_unblocked.as_deref(),
            Some("Claude Code finds no seccomp filter")
        );
    }

    #[test]
    fn a_lead_started_with_sockets_open_is_restarted_under_require_when_its_herd_opens_them() {
        let w = World::new();
        w.handed_off();
        herd_file(&w, "unix_sockets = \"all\"\n");
        w.prepared();

        let (result, _) = w.restart_as(false, true, None, &sockets_unblocked);

        let out = result.unwrap();
        assert!(!out.contains("can't block Unix sockets"), "{out}");
    }

    #[test]
    fn a_lead_whose_prompt_file_is_gone_is_not_cleared() {
        let w = World::new();
        w.handed_off();
        fs::write(
            w.paths().herds_dir().join("h.toml"),
            "repo = \"/src/repo\"\n[lead]\nprompt_file = \"gone.md\"\n",
        )
        .unwrap();
        let (result, _) = w.restart_as(false, true, None, &|r| {
            r.role = Some(crate::ledger::Role::Lead);
            r.herd = Some("h".into());
        });
        let err = format!("{:#}", result.unwrap_err());
        assert!(err.contains("gone.md"), "{err}");
        assert!(w.herdr.prompts().is_empty());
    }

    #[test]
    fn a_lead_whose_herd_file_cant_be_read_is_not_cleared() {
        let w = World::new();
        w.handed_off();
        let (result, _) = w.restart_as(false, true, None, &|r| {
            r.role = Some(crate::ledger::Role::Lead);
            r.herd = Some("gone".into());
        });
        let err = format!("{:#}", result.unwrap_err());
        assert!(err.contains("lh-1's prompt"), "{err}");
        assert!(w.herdr.prompts().is_empty());
    }

    const PANE: &str = "w9:p9";

    const MAIN_VIEW_QUOTING_A_SUBAGENT_VIEW: &str = "\
● Bash(cat src/restart.rs)
  ⎿  ────────────────────────────────────────
     ❯ Message @reviewer…
     ────────────────────────────────────────
       ◯ main
       ● local_agent · Review PR #97 …
● Next up:
  ◯ main loop rewrite
  ● local_agent cleanup

────────────────────────────────────────
❯ 
────────────────────────────────────────
  ? for shortcuts
";

    const SUBAGENT_ROUNDED_BOX: &str = "\
● Reviewing PR #97 against the card.

╭──────────────────────────────────────╮
│ ❯ Message @reviewer…                 │
╰──────────────────────────────────────╯
  ← 1 agent
";

    const SUBAGENT_LABELLED_RULE: &str = "\
● Reviewing PR #97 against the card.

──────────────── reviewer ──────────────
❯ Message @reviewer…
────────────────────────────────────────
  ← 1 agent
";

    const SUBAGENT_PICKER_NO_RULES: &str = "\
● Reviewing PR #97 against the card.

❯ 
  ◯ main
  ● local_agent · Review PR #97 …
";

    const MAIN_VIEW_WITH_A_STATUS_BULLET: &str = "\
● Handoff written; finished.

────────────────────────────────────────
❯ 
────────────────────────────────────────
  ● 1 background task
  ⏵⏵ auto mode on · ← 1 agent
  ◯ local_agent · Review PR #97 …
  ● main
";

    const BOXED_WRAPPED_CLEAR_DIALOG: &str = "\
╭──────────────────────────╮
│ /clear acts on the main  │
│ conversation, not this   │
│ agent                    │
│                          │
│ ❯ Cancel                 │
╰──────────────────────────╯
";

    const WRAPPED_CLEAR_DIALOG: &str = "\
 /clear acts on the main
 conversation, not this agent

 ❯ Cancel
   Run /clear on the main
   conversation
";

    const CLEAR_DIALOG: &str = "\
 /clear acts on the main conversation, not this agent

 ❯ Cancel
   Run /clear on the main conversation
";

    #[test]
    fn a_pane_showing_a_subagent_view_is_refused_even_with_force_and_sent_nothing() {
        for screen in [
            SUBAGENT_PROMPT,
            SUBAGENT_PICKER,
            SUBAGENT_ROUNDED_BOX,
            SUBAGENT_LABELLED_RULE,
            SUBAGENT_PICKER_NO_RULES,
        ] {
            for force in [false, true] {
                let w = World::new();
                w.handed_off();
                w.herdr.set_screen(PANE, screen);
                let (result, ledger) = w.restart(force, true);
                assert_eq!(
                    format!("{:#}", result.unwrap_err()),
                    "lh-1's pane w9:p9 is showing a subagent's view, and /clear there doesn't reach \
                     the main conversation: switch the pane back to the main conversation, then run \
                     loopherd restart lh-1 again"
                );
                assert!(w.herdr.prompts().is_empty());
                assert!(w.state.path().join("handoffs/lh-1/handoff.md").is_file());
                assert!(ledger.1.is_empty());
            }
        }
    }

    #[test]
    fn a_pane_showing_the_main_conversation_restarts() {
        for screen in [
            MAIN_VIEW,
            MAIN_VIEW_QUOTING_A_SUBAGENT_VIEW,
            MAIN_VIEW_WITH_A_STATUS_BULLET,
        ] {
            let w = World::new();
            w.handed_off();
            w.herdr.set_screen(PANE, screen);
            let (result, _) = w.restart(false, true);
            assert!(result.is_ok(), "{screen}: {result:?}");
            assert_eq!(w.herdr.prompts().len(), 2);
        }
    }

    #[test]
    fn a_clear_dialog_in_the_pane_after_a_timeout_is_named() {
        for dialog in [
            CLEAR_DIALOG,
            WRAPPED_CLEAR_DIALOG,
            BOXED_WRAPPED_CLEAR_DIALOG,
        ] {
            a_clear_dialog_after_a_timeout_is_named(dialog);
        }
    }

    fn a_clear_dialog_after_a_timeout_is_named(dialog: &str) {
        let w = World::new();
        w.handed_off();
        w.herdr.set_screen_on_prompt(PANE, dialog);
        let (result, _) = w.restart(false, false);
        let md = w
            .state
            .path()
            .join("handoffs/lh-1/handoff.md")
            .display()
            .to_string();
        assert_eq!(
            format!("{:#}", result.unwrap_err()),
            format!(
                "sent /clear, but lh-1's ledger session is still old after 50ms: lh-1's pane w9:p9 \
                 shows Claude's \"/clear acts on the main conversation\" dialog, so it was in a \
                 subagent's view. No handoff prompt was sent and the handoff is still at {md}. Pick \
                 Cancel, switch the pane back to the main conversation, then run loopherd restart \
                 lh-1 again."
            )
        );
        assert_eq!(w.herdr.prompts().len(), 1);
    }

    #[test]
    fn a_blocked_or_missing_agent_is_refused() {
        let w = World::new();
        w.handed_off();
        w.herdr.set_status("lh-1", AgentStatus::Blocked);
        let (result, _) = w.restart(false, true);
        assert!(format!("{:#}", result.unwrap_err()).starts_with("lh-1 is blocked"));
        w.herdr.remove_agent("lh-1");
        let (result, _) = w.restart(false, true);
        assert!(format!("{:#}", result.unwrap_err()).starts_with("no live agent is named lh-1"));
        assert!(w.herdr.prompts().is_empty());
    }

    fn schedule(w: &World, own_pane: Option<&str>) -> Result<Scheduled> {
        let mut lead = record("lh-1");
        lead.role = Some(crate::ledger::Role::Lead);
        lead.herd = Some("h".into());
        let ledger = MemLedger([("lh-1".to_string(), lead)].into(), vec![]);
        schedule_self(
            &w.herdr,
            &ledger,
            own_pane,
            &[],
            w.state.path(),
            &FileMailboxes::in_state(w.state.path()),
            &crate::handoff::FileHandoffs::new(w.state.path()),
        )
    }

    #[test]
    fn a_member_that_reported_its_handoff_schedules_its_own_restart() {
        let w = World::new();
        w.put(Body::Handoff {
            text: "at step 3".into(),
        });
        let scheduled = schedule(&w, Some("w1:p1")).unwrap();
        assert_eq!(scheduled.name, "lh-1");
        assert!(
            scheduled
                .message
                .starts_with("lh-1 restarts in this pane once"),
            "{}",
            scheduled.message
        );
    }

    #[test]
    fn self_restart_is_refused_with_nothing_scheduled() {
        type Setup<'a> = &'a dyn Fn(&World);
        let cases: [(Option<&str>, Setup, &str); 5] = [
            (
                None,
                &|w| w.put(Body::Handoff { text: "x".into() }),
                "loopherd restart --self runs only in a member's own pane",
            ),
            (
                Some("w7:p7"),
                &|w| w.put(Body::Handoff { text: "x".into() }),
                "no member runs in pane w7:p7",
            ),
            (
                Some("w1:p1"),
                &|w| {
                    w.put(Body::Handoff { text: "x".into() });
                    fs::remove_file(w.state.path().join("handoffs/lh-1/handoff.md")).unwrap();
                },
                "lh-1 has no handoff at ",
            ),
            (
                Some("w1:p1"),
                &|_| {},
                "lh-1 hasn't reported --kind handoff since it started",
            ),
            (
                Some("w1:p1"),
                &|w| {
                    w.put(Body::Handoff { text: "x".into() });
                    w.put(Body::Start { resumed: false });
                },
                "lh-1 hasn't reported --kind handoff since it started",
            ),
        ];
        for (own_pane, setup, message) in cases {
            let w = World::new();
            setup(&w);
            let err = format!("{:#}", schedule(&w, own_pane).err().expect(message));
            assert!(err.starts_with(message), "{err}");
            w.put(Body::Handoff { text: "x".into() });
            if fs::write(
                w.state.path().join("handoffs/lh-1/handoff.md"),
                "## State\n",
            )
            .is_ok()
            {
                assert!(
                    schedule(&w, Some("w1:p1")).is_ok(),
                    "{message}: a waiter was left behind"
                );
            }
        }
    }

    #[test]
    fn a_flat_handoff_schedules_a_self_restart_whose_waiter_resumes_from_it() {
        let w = World::new();
        w.put(Body::Handoff { text: "x".into() });
        w.flat_handoff();
        let scheduled = schedule(&w, Some("w1:p1")).unwrap();
        let waited = std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(30));
                w.stop(0, None);
            });
            w.wait(Duration::from_secs(5))
        });
        drop(scheduled);
        assert!(matches!(waited.unwrap(), Waited::Restarted));
        let handoffs = w.state.path().join("handoffs");
        assert!(w.herdr.prompts()[1].1.contains("handoffs/lh-1/prev.md"));
        assert_eq!(
            fs::read_to_string(handoffs.join("lh-1/prev.md")).unwrap(),
            "## State\n"
        );
        assert!(!handoffs.join("lh-1.md").exists());
    }

    #[test]
    fn a_self_restarts_waiter_leaves_a_leads_launch_record_and_its_path_as_they_were() {
        let w = World::new();
        w.put(Body::Handoff { text: "x".into() });
        w.flat_handoff();
        w.prepared();
        let record = w.paths().config_dir().join("sandbox/lh-1.lead.json");
        let kept = r#"{"herd": "h", "args": [], "path": "/recorded/bin"}"#;
        fs::write(&record, kept).unwrap();
        let scheduled = schedule(&w, Some("w1:p1")).unwrap();

        let waited = std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(30));
                w.stop(0, None);
            });
            w.wait_as(Duration::from_secs(5), &as_lead)
        });

        drop(scheduled);
        assert!(matches!(waited.unwrap(), Waited::Restarted));
        assert_eq!(fs::read_to_string(&record).unwrap(), kept);
    }

    #[test]
    fn a_self_restart_notes_the_older_handoff_it_couldnt_move_aside() {
        let w = World::new();
        w.put(Body::Handoff { text: "x".into() });
        let handoffs = w.state.path().join("handoffs");
        fs::write(handoffs.join("lh-1.md"), "older").unwrap();
        fs::File::options()
            .write(true)
            .open(handoffs.join("lh-1.md"))
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH)
            .unwrap();
        fs::create_dir_all(handoffs.join("lh-1.prev.md/x")).unwrap();
        let waited = std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(30));
                w.stop(0, None);
            });
            w.wait(Duration::from_secs(5))
        });
        assert!(matches!(waited.unwrap(), Waited::Restarted));
        let notes = w.notes();
        let [note] = notes.as_slice() else {
            panic!("{notes:?}");
        };
        let unmoved = format!(
            "\nwarning: couldn't move the older {} to {}",
            handoffs.join("lh-1.md").display(),
            handoffs.join("lh-1.prev.md").display()
        );
        assert!(
            note.starts_with("self-restart: restarted lh-1 in session "),
            "{note}"
        );
        assert!(note.contains(&unmoved), "{note}");
    }

    #[test]
    fn a_second_self_restart_is_refused_while_the_first_waits() {
        let w = World::new();
        w.put(Body::Handoff { text: "x".into() });
        let first = schedule(&w, Some("w1:p1")).unwrap();
        let err = format!("{:#}", schedule(&w, Some("w1:p1")).err().unwrap());
        assert_eq!(err, "lh-1 already has a restart waiting for its stop");
        drop(first);
        assert!(schedule(&w, Some("w1:p1")).is_ok());
    }

    #[test]
    fn a_waiting_self_restart_restarts_once_the_stop_after_its_handoff_is_finished() {
        let w = World::new();
        w.put(Body::Handoff { text: "x".into() });
        let waited = std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(30));
                assert!(w.herdr.prompts().is_empty(), "restarted before its stop");
                w.stop(0, None);
            });
            w.wait(Duration::from_secs(5))
        });
        assert!(matches!(waited.unwrap(), Waited::Restarted));
        let prompts = w.herdr.prompts();
        assert_eq!(prompts.len(), 2);
        assert_eq!(prompts[0].1, "/clear");
        assert!(w.notes().is_empty());
    }

    #[test]
    fn a_self_restart_waits_for_a_stop_with_nothing_in_flight_and_herdr_idle() {
        let w = World::new();
        w.put(Body::Handoff { text: "x".into() });
        w.stop(1, None);
        w.herdr.set_status("lh-1", AgentStatus::Working);
        let waited = std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(20));
                w.stop(0, None);
                std::thread::sleep(Duration::from_millis(20));
                assert!(w.herdr.prompts().is_empty(), "restarted while working");
                w.herdr.set_status("lh-1", AgentStatus::Idle);
            });
            w.wait(Duration::from_secs(5))
        });
        assert!(matches!(waited.unwrap(), Waited::Restarted));
    }

    #[test]
    fn a_self_restart_that_times_out_leaves_the_handoff_and_a_note_naming_why() {
        let w = World::new();
        w.put(Body::Handoff { text: "x".into() });
        w.stop(1, None);
        let waited = w.wait(Duration::from_millis(30)).unwrap();
        assert!(matches!(waited, Waited::GaveUp));
        assert!(w.herdr.prompts().is_empty());
        assert!(w.state.path().join("handoffs/lh-1/handoff.md").is_file());
        assert_eq!(
            w.notes(),
            [
                "self-restart gave up after 30ms: lh-1 isn't finished: its last stop reads \
              `paused: 1 shell`. Its handoff is still in place; run loopherd restart lh-1 once it's finished."
            ]
        );
    }

    #[test]
    fn a_self_restart_overtaken_by_another_restart_exits_without_clearing() {
        let w = World::new();
        w.put(Body::Handoff { text: "x".into() });
        let waited = std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(20));
                fs::rename(
                    w.state.path().join("handoffs/lh-1/handoff.md"),
                    w.state.path().join("handoffs/lh-1/prev.md"),
                )
                .unwrap();
                w.put(Body::Start { resumed: false });
            });
            w.wait(Duration::from_secs(5))
        });
        assert!(matches!(waited.unwrap(), Waited::RestartedElsewhere));
        assert!(w.herdr.prompts().is_empty());
        assert!(w.notes().is_empty());
    }

    #[test]
    fn a_revive_while_a_self_restart_waits_ends_it_with_a_note() {
        let w = World::new();
        w.put(Body::Handoff { text: "x".into() });
        let waited = std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(20));
                w.put(Body::Start { resumed: true });
            });
            w.wait(Duration::from_secs(5))
        });
        assert!(matches!(waited.unwrap(), Waited::GaveUp));
        assert!(w.herdr.prompts().is_empty());
        let notes = w.notes();
        assert_eq!(notes.len(), 1);
        assert!(
            notes[0].starts_with("self-restart stopped: lh-1 started again since its handoff"),
            "{notes:?}"
        );
    }

    #[test]
    fn a_waiting_self_restart_restarts_a_member_revived_and_untouched_since_its_stop() {
        let w = World::new();
        w.handed_off();
        w.put(Body::Start { resumed: true });

        let waited = w.wait(Duration::from_secs(5));

        assert!(matches!(waited.unwrap(), Waited::Restarted));
        assert!(w.notes().is_empty());
    }

    #[test]
    fn a_self_restart_after_a_revive_with_no_stop_since_its_handoff_is_refused() {
        let w = World::new();
        w.put(Body::Handoff { text: "x".into() });
        w.put(Body::Start { resumed: true });

        let err = format!("{:#}", schedule(&w, Some("w1:p1")).err().unwrap());

        assert!(
            err.starts_with("lh-1 hasn't reported --kind handoff since it started"),
            "{err}"
        );
    }

    #[test]
    fn a_self_restart_is_refused_once_the_member_stopped_since_its_handoff() {
        let w = World::new();
        w.handed_off();
        let err = format!("{:#}", schedule(&w, Some("w1:p1")).err().unwrap());
        assert!(
            err.starts_with("lh-1 already stopped since its handoff"),
            "{err}"
        );
    }

    #[test]
    fn a_restart_refuses_while_another_restart_of_the_same_member_runs() {
        let w = World::new();
        w.handed_off();
        let _running = take(w.state.path(), "lh-1", "restart").unwrap().unwrap();
        let (result, _) = w.restart(true, true);
        assert_eq!(
            format!("{:#}", result.unwrap_err()),
            "a restart of lh-1 is already running"
        );
        assert!(w.herdr.prompts().is_empty());
    }

    #[test]
    fn a_self_restart_that_saw_another_restart_leave_the_handoff_stops_with_a_note() {
        let w = World::new();
        w.handed_off();
        let running = take(w.state.path(), "lh-1", "restart").unwrap().unwrap();
        // The first pause follows the waiter's own restart refusing as busy.
        let running = std::cell::Cell::new(Some(running));
        let other_restart_ends = || drop(running.take());
        let waited = w.wait_paced(
            Duration::from_secs(5),
            false,
            None,
            &other_restart_ends,
            &|| {},
        );
        assert!(matches!(waited.unwrap(), Waited::GaveUp));
        assert!(w.herdr.prompts().is_empty());
        let notes = w.notes();
        assert!(
            notes[0].starts_with(
                "self-restart stopped: another restart of lh-1 ended without using its handoff"
            ),
            "{notes:?}"
        );
    }

    #[test]
    fn a_self_restart_that_found_its_lock_held_by_a_revive_restarts_once_revive_lets_go() {
        let w = World::new();
        w.handed_off();
        let revive = take_for_revive(w.state.path(), "lh-1").unwrap().unwrap();
        let revive = std::cell::Cell::new(Some(revive));
        let revive_lets_go = || drop(revive.take());
        let waited = w.wait_paced(Duration::from_secs(5), false, None, &revive_lets_go, &|| {});
        assert!(matches!(waited.unwrap(), Waited::Restarted));
        assert_eq!(w.herdr.prompts().len(), 2);
        assert!(w.notes().is_empty(), "{:?}", w.notes());
    }

    #[test]
    fn a_restart_since_a_revive_held_the_lock_leaves_the_waiter_stopping_on_it() {
        let w = World::new();
        drop(take_for_revive(w.state.path(), "lh-1").unwrap().unwrap());
        let (refused, _) = w.restart(false, true);
        let refusal = refused.unwrap_err();
        assert!(
            matches!(
                refusal.downcast_ref(),
                Some(Refusal::NoHandoff(_) | Refusal::NotReady(_))
            ),
            "{refusal:#}"
        );
        w.handed_off();
        let running = take(w.state.path(), "lh-1", "restart").unwrap().unwrap();
        let running = std::cell::Cell::new(Some(running));
        let other_restart_ends = || drop(running.take());
        let waited = w.wait_paced(
            Duration::from_secs(5),
            false,
            None,
            &other_restart_ends,
            &|| {},
        );
        assert!(matches!(waited.unwrap(), Waited::GaveUp));
        assert!(w.herdr.prompts().is_empty());
        let notes = w.notes();
        assert!(
            notes[0].starts_with(
                "self-restart stopped: another restart of lh-1 ended without using its handoff"
            ),
            "{notes:?}"
        );
    }

    #[test]
    fn a_revive_after_a_restart_that_sent_clear_and_failed_leaves_the_waiter_stopping_on_it() {
        let w = World::new();
        w.handed_off();
        let running = take(w.state.path(), "lh-1", "restart").unwrap().unwrap();
        let running = std::cell::Cell::new(Some(running));
        let restart_fails_then_revive_runs = || {
            if let Some(running) = running.take() {
                drop(running);
                let (timed_out, _) = w.restart(false, false);
                timed_out.unwrap_err();
                drop(take_for_revive(w.state.path(), "lh-1").unwrap().unwrap());
            }
        };
        let waited = w.wait_paced(
            Duration::from_secs(5),
            false,
            None,
            &restart_fails_then_revive_runs,
            &|| {},
        );
        assert_eq!(w.herdr.prompts(), [("lh-1".into(), "/clear".into())]);
        assert!(matches!(waited.unwrap(), Waited::GaveUp));
        let notes = w.notes();
        assert!(
            notes[0].starts_with(
                "self-restart stopped: another restart of lh-1 ended without using its handoff"
            ),
            "{notes:?}"
        );
    }

    #[test]
    fn a_clear_sent_before_the_waiter_began_doesnt_stop_its_retry_after_a_revive() {
        let w = World::new();
        w.handed_off();
        let (timed_out, _) = w.restart(false, false);
        timed_out.unwrap_err();
        let revive = take_for_revive(w.state.path(), "lh-1").unwrap().unwrap();
        let revive = std::cell::Cell::new(Some(revive));
        let revive_lets_go = || drop(revive.take());
        // The waiter's ledger counts the earlier /clear as landed, so its own times out.
        let waited = w.wait_paced(Duration::from_secs(5), false, None, &revive_lets_go, &|| {});
        assert!(matches!(waited.unwrap(), Waited::GaveUp));
        let clears = w
            .herdr
            .prompts()
            .iter()
            .filter(|(_, t)| t == "/clear")
            .count();
        assert_eq!(clears, 2, "the waiter didn't retry: {:?}", w.notes());
    }

    /// Asserts the waiter left the other restart's `/clear` as the only prompt.
    fn assert_stopped_on_the_other_clear(w: &World, waited: Result<Waited>) {
        assert_eq!(w.herdr.prompts(), [("lh-1".into(), "/clear".into())]);
        assert!(matches!(waited.unwrap(), Waited::GaveUp));
        let notes = w.notes();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(
            notes[0].starts_with(
                "self-restart stopped: another restart of lh-1 ended without using its handoff"
            ),
            "{notes:?}"
        );
        assert!(w.state.path().join("handoffs/lh-1/handoff.md").is_file());
    }

    #[test]
    fn a_forced_restart_that_timed_out_unseen_leaves_the_waiter_sending_no_second_clear() {
        let w = World::new();
        w.handed_off();
        w.herdr.set_status("lh-1", AgentStatus::Working);
        let forced = std::cell::Cell::new(false);
        // Holds and frees the lock within one pause, so the waiter never finds it busy.
        let forced_then_idle = || {
            if !forced.replace(true) {
                let (timed_out, _) = w.restart(true, false);
                timed_out.unwrap_err();
                w.herdr.set_status("lh-1", AgentStatus::Idle);
            }
        };
        let waited = w.wait_paced(
            Duration::from_secs(5),
            false,
            None,
            &forced_then_idle,
            &|| {},
        );
        assert_stopped_on_the_other_clear(&w, waited);
    }

    #[test]
    fn a_restart_that_timed_out_just_before_the_waiter_s_own_leaves_it_sending_no_second_clear() {
        let w = World::new();
        w.handed_off();
        // Past the waiter's own checks, before its restart takes the lock.
        let forced = || {
            let (timed_out, _) = w.restart(true, false);
            timed_out.unwrap_err();
        };
        let waited = w.wait_with(Duration::from_secs(5), false, Some(&forced));
        assert_stopped_on_the_other_clear(&w, waited);
    }

    #[test]
    fn a_clear_counted_between_the_claim_and_the_waiter_s_start_leaves_it_sending_no_second() {
        let mut w = World::new();
        w.put(Body::Handoff { text: "h".into() });
        let scheduled = schedule(&w, Some("w1:p1")).unwrap();
        let (timed_out, _) = w.restart(true, false);
        timed_out.unwrap_err();
        w.stop(0, None);
        w.claimed_clears = Some(scheduled.clears);

        let waited = w.wait(Duration::from_secs(5));

        assert_stopped_on_the_other_clear(&w, waited);
    }

    #[test]
    fn a_clear_counted_before_the_claim_doesnt_stop_the_waiter() {
        let mut w = World::new();
        drop(take(w.state.path(), "lh-1", "restart").unwrap());
        count_clear(w.state.path(), "lh-1").unwrap();
        w.put(Body::Handoff { text: "h".into() });
        w.claimed_clears = Some(schedule(&w, Some("w1:p1")).unwrap().clears);
        w.stop(0, None);

        let waited = w.wait(Duration::from_secs(5));

        assert!(matches!(waited.unwrap(), Waited::Restarted));
    }

    #[test]
    fn a_restart_that_worked_just_before_the_waiter_s_own_leaves_it_exiting_without_a_note() {
        let w = World::new();
        w.handed_off();
        // Past the waiter's own checks, so it never finds the lock busy or the handoff gone.
        let other = || {
            let (restarted, _) = w.restart(false, true);
            restarted.unwrap();
        };

        let waited = w.wait_with(Duration::from_secs(5), false, Some(&other));

        assert!(matches!(waited.unwrap(), Waited::RestartedElsewhere));
        assert_eq!(w.herdr.prompts().len(), 2);
        assert!(w.notes().is_empty(), "{:?}", w.notes());
    }

    #[test]
    fn the_note_on_an_unused_handoff_names_steps_that_work_however_that_restart_ended() {
        let timed_out = |w: &mut World| {
            w.restart(false, false).0.unwrap_err();
        };
        // Killed once its /clear was sent, while it waited for the new session.
        let killed = |w: &mut World| {
            drop(take(w.state.path(), "lh-1", "restart").unwrap());
            count_clear(w.state.path(), "lh-1").unwrap();
            FileMailboxes::in_state(w.state.path())
                .marks()
                .write("lh-1", CLEAR_SENT, "old")
                .unwrap();
        };
        let prompt_failed = |w: &mut World| {
            w.herdr.fail_prompt = true;
            w.restart(false, true).0.unwrap_err();
            w.herdr.fail_prompt = false;
        };
        type Ended<'a> = &'a dyn Fn(&mut World);
        let cases: [(&str, Ended); 3] = [
            ("timed out", &timed_out),
            ("killed", &killed),
            ("prompt failed", &prompt_failed),
        ];
        for (case, ended) in cases {
            for cleared in [true, false] {
                let mut w = World::new();
                handed_off_in_old(&w);
                w.claimed_clears = Some(0);
                ended(&mut w);
                let waited = w.wait(Duration::from_secs(5)).unwrap();
                assert!(matches!(waited, Waited::GaveUp), "{case}");
                assert_eq!(
                    w.notes(),
                    [
                        "self-restart stopped: another restart of lh-1 ended without using its \
                         handoff, and may have sent /clear. Its handoff is still in place. If its \
                         pane shows a cleared session, run loopherd restart --resume-prompt-only \
                         'lh-1'; if not, run loopherd restart 'lh-1' once it's finished."
                    ],
                    "{case}"
                );

                let step = match cleared {
                    true => {
                        session_starts(&w, "clear", "new");
                        resume_only(&w, false, "new")
                    }
                    false => w.restart(false, true).0,
                };

                assert!(step.is_ok(), "{case}, cleared {cleared}: {step:?}");
            }
        }
    }

    #[test]
    fn a_clear_whose_prompt_fails_is_still_counted() {
        let mut w = World::new();
        w.herdr.fail_prompt = true;
        w.handed_off();
        let (failed, _) = w.restart(false, true);
        failed.unwrap_err();
        assert_eq!(clears_sent(w.state.path(), "lh-1").unwrap(), 1);
    }

    #[test]
    fn a_self_restart_stops_waiting_on_a_restart_that_never_ends() {
        let w = World::new();
        w.handed_off();
        let _running = take(w.state.path(), "lh-1", "restart").unwrap().unwrap();
        let started = Instant::now();
        let waited = w.wait(Duration::from_millis(10)).unwrap();
        assert!(matches!(waited, Waited::GaveUp));
        assert!(started.elapsed() < Duration::from_secs(2));
        let notes = w.notes();
        assert!(
            notes[0].starts_with(
                "self-restart gave up after 10ms: a restart of lh-1 is already running"
            ),
            "{notes:?}"
        );
    }

    #[test]
    fn a_self_restart_whose_ledger_update_fails_after_using_the_handoff_notes_the_warning() {
        let w = World::new();
        w.handed_off();
        let waited = w.wait_with(Duration::from_secs(5), true, None).unwrap();
        assert!(matches!(waited, Waited::Restarted));
        assert!(!w.state.path().join("handoffs/lh-1/handoff.md").exists());
        assert_eq!(w.herdr.prompts().len(), 2);
        let notes = w.notes();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(
            notes[0].contains(
                "\nwarning: its ledger entry wasn't updated with its pane: the ledger is read-only"
            ),
            "{notes:?}"
        );
    }

    #[test]
    fn a_self_restart_keeps_waiting_when_the_restart_finds_the_member_busy_again() {
        let w = World::new();
        w.handed_off();
        let woken = || w.herdr.set_status("lh-1", AgentStatus::Working);
        let paused = std::cell::Cell::new(false);
        let idles = || {
            assert!(w.herdr.prompts().is_empty(), "restarted while working");
            paused.set(true);
            w.herdr.set_status("lh-1", AgentStatus::Idle);
        };
        let waited = w.wait_paced(Duration::from_secs(5), false, Some(&woken), &idles, &|| {});
        assert!(
            paused.get(),
            "restarted without waiting out the busy member"
        );
        assert!(matches!(waited.unwrap(), Waited::Restarted));
        assert!(w.notes().is_empty());
    }

    #[test]
    fn a_self_restart_reads_the_reports_before_the_handoff_so_another_restarts_start_isnt_a_revive()
    {
        let w = World::new();
        w.put(Body::Handoff { text: "x".into() });
        w.stop(1, None);
        let another_restart = || {
            if w.state.path().join("handoffs/lh-1/handoff.md").exists() {
                fs::rename(
                    w.state.path().join("handoffs/lh-1/handoff.md"),
                    w.state.path().join("handoffs/lh-1/prev.md"),
                )
                .unwrap();
                w.put(Body::Start { resumed: false });
            }
        };
        let waited = w.wait_paced(
            Duration::from_secs(5),
            false,
            None,
            &|| {},
            &another_restart,
        );
        assert!(matches!(waited.unwrap(), Waited::RestartedElsewhere));
        assert!(w.notes().is_empty());
    }

    #[test]
    fn a_lead_hosted_elsewhere_in_this_pane_schedules_no_restart() {
        let w = World::new();
        w.put(Body::Handoff { text: "x".into() });
        let mut lead = record("lh-1");
        lead.role = Some(crate::ledger::Role::Lead);
        lead.host = Some("laptop".into());
        let ledger = MemLedger([("lh-1".to_string(), lead)].into(), vec![]);
        let err = schedule_self(
            &w.herdr,
            &ledger,
            Some("w1:p1"),
            &[],
            w.state.path(),
            &FileMailboxes::in_state(w.state.path()),
            &crate::handoff::FileHandoffs::new(w.state.path()),
        )
        .err()
        .unwrap();
        assert!(
            format!("{err:#}").starts_with("no member runs in pane w1:p1 of this herdr"),
            "{err:#}"
        );
    }

    #[test]
    fn only_a_lead_schedules_its_own_restart() {
        let w = World::new();
        w.put(Body::Handoff { text: "x".into() });
        let ledger = MemLedger([("lh-1".to_string(), record("lh-1"))].into(), vec![]);
        let err = format!(
            "{:#}",
            schedule_self(
                &w.herdr,
                &ledger,
                Some("w1:p1"),
                &[],
                w.state.path(),
                &FileMailboxes::in_state(w.state.path()),
                &crate::handoff::FileHandoffs::new(w.state.path())
            )
            .err()
            .unwrap()
        );
        assert_eq!(
            err,
            "lh-1 isn't a lead; whoever reads its handoff line restarts it"
        );
    }

    #[test]
    fn a_waiter_adopts_only_the_claim_its_self_restart_took() {
        let passed = |file: fs::File| std::os::fd::IntoRawFd::into_raw_fd(file);
        let w = World::new();
        w.put(Body::Handoff { text: "x".into() });
        let scheduled = schedule(&w, Some("w1:p1")).unwrap();
        let shared = passed(scheduled.waiter.try_clone().unwrap());
        assert!(adopt_claim(w.state.path(), "lh-1", shared).is_ok());
        let other = passed(fs::File::create(w.state.path().join("other")).unwrap());
        let err = format!(
            "{:#}",
            adopt_claim(w.state.path(), "lh-1", other).unwrap_err()
        );
        assert!(
            err.starts_with("this process doesn't hold lh-1's self-restart claim"),
            "{err}"
        );
    }

    #[test]
    fn the_own_pane_refusal_points_only_a_lead_at_self() {
        let w = World::new();
        w.handed_off();
        let (worker, _) = w.restart_as(false, true, Some("w1:p1"), &|_| {});
        assert_eq!(
            format!("{:#}", worker.unwrap_err()),
            "lh-1 can't restart itself; whoever reads its handoff line restarts it"
        );
        let (lead, _) = w.restart_as(false, true, Some("w1:p1"), &|r| {
            r.role = Some(crate::ledger::Role::Lead);
            r.herd = Some("h".into());
        });
        assert_eq!(
            format!("{:#}", lead.unwrap_err()),
            "lh-1 can't restart itself mid-turn; run `loopherd restart --self` to restart once this turn ends"
        );
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use std::os::windows::io::IntoRawHandle;

    fn passed(file: std::fs::File) -> i32 {
        file.into_raw_handle() as i32
    }

    #[test]
    fn a_waiter_adopts_its_held_claim_and_refuses_another_held_lock_file() {
        let state = tempfile::tempdir().unwrap();
        let claim = take(state.path(), "lh-1", "waiter").unwrap().unwrap();
        let other = take(state.path(), "lh-2", "waiter").unwrap().unwrap();

        let refused = adopt_claim(state.path(), "lh-1", passed(other.try_clone().unwrap()));
        let adopted = adopt_claim(state.path(), "lh-1", passed(claim.try_clone().unwrap()));

        assert_eq!(
            format!("{:#}", refused.unwrap_err()),
            "this process doesn't hold lh-1's self-restart claim"
        );
        assert!(adopted.is_ok());
    }
}
