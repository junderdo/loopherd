//! The shepherd restarting itself after its handoff, unless `[shepherd]
//! self_restart = false`: `restart --self` from its pane arms a detached waiter,
//! which sends `/clear` and then `go` into that pane once the turn has ended
//! and the human has left it alone for its quiet window, `[shepherd]
//! self_restart_quiet` minutes. Any prompt from the human
//! there cancels it; a restart that can't happen safely gives up and says so.

use std::path::Path;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, anyhow, bail};

use crate::authority::{Handoffs, ShepherdRecord};
use crate::handoff;
use crate::herdr::{AgentStatus, Herdr};
use crate::ledger::Process;
use crate::lock::Lock;
use crate::pane_label;
use crate::report::Mailboxes;
use crate::restart;
use crate::shepherd_resume::{Attempt, AttemptState, Place, Recorded, StopAt};
use crate::subagent_view::{TEXT_REACHES_SUBAGENT, input_box_empty, shows_subagent_view};
use crate::watch::Clock;

/// How long the waiter waits for its conditions before giving up.
pub const TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// How soon after a self-restart another is refused.
pub const GUARD: Duration = Duration::from_secs(30 * 60);
/// How long after `/clear` the resume has to mark the record used.
pub const RESUME_WAIT: Duration = Duration::from_secs(30);
pub const POLL: Duration = Duration::from_secs(2);
/// A longer gap between polls, as when the machine slept, starts the
/// human's quiet window again: nothing was seen during it.
const GAP: Duration = Duration::from_secs(30);
/// How long arming waits for a cancelled waiter to let go of its claim.
const CLAIM_WAIT: Duration = Duration::from_secs(5);
const CLAIM_POLL: Duration = Duration::from_millis(250);
/// How long after its handoff line a shepherd's stop without a handoff is reported.
const NO_HANDOFF_AFTER: Duration = Duration::from_secs(30 * 60);

const MANUAL: &str = "your handoff stays for the human's `/clear` and `go`";

/// What `restart --self` needs from config and Claude's settings.
pub struct Switches {
    pub enabled: bool,
    pub prompt_hook: bool,
    /// How long the pane must go without a prompt from the human.
    pub quiet: Duration,
}

/// The shepherd whose self-restart is armed, and where its pane is labelled.
pub struct Arming<'a> {
    pub state: &'a Path,
    pub shepherd: &'a dyn ShepherdRecord,
    /// The caller's pane, herdr and Claude, which must match the record of its handoff.
    pub place: &'a Place,
    pub switches: &'a Switches,
    pub herdr: &'a dyn Herdr,
    /// Where pane labels are marked, so the human's next prompt clears one.
    pub mailboxes: &'a dyn Mailboxes,
}

/// A pending self-restart, claimed until the waiter holding `waiter` exits.
struct Armed {
    /// When its attempt was armed, as recorded, telling it from a later one.
    at: String,
    waiter: Lock,
    message: String,
}

enum Outcome {
    Armed(Armed),
    AlreadyArmed(String),
    Off,
    Refused(String),
    /// Refused by [`GUARD`]: the one refusal `restart --self` also notifies.
    Guarded(String),
}

const NO_PROMPT_HOOK: &str = "loopherd's UserPromptSubmit hook isn't installed, so a prompt couldn't stop a self-restart \
     (fix: loopherd install-hook)";
const RE_ARM: &str =
    "or, once that no longer holds, ask the shepherd to run `loopherd restart --self`";

/// Arms a self-restart, labels the pane, and starts its waiter with
/// `spawn`, returning what to tell the shepherd. Refuses when the switch is
/// off, the UserPromptSubmit hook that cancels it is missing, no handoff
/// was written since the record, or one already ran within [`GUARD`]; that
/// last also goes to `notify`, as does a waiter that fails to start. A
/// pending attempt whose waiter still runs is left as it is.
pub fn arm(
    a: &Arming,
    clock: &mut dyn Clock,
    notify: &mut dyn FnMut(&str),
    spawn: impl FnOnce(Lock) -> Result<()>,
) -> Result<String> {
    let armed = match outcome(a, clock)? {
        Outcome::Armed(armed) => armed,
        Outcome::AlreadyArmed(message) => return Ok(message),
        Outcome::Off => bail!("[shepherd] self_restart is off in config.toml; {MANUAL}"),
        Outcome::Refused(why) => bail!("{why}; {MANUAL}"),
        Outcome::Guarded(why) => {
            notify(&format!("self-restart refused: {why}"));
            bail!("{why}; {MANUAL}")
        }
    };
    if let Some(why) = start(a, armed.at, armed.waiter, clock, spawn, notify)? {
        bail!("self-restart gave up: {why}");
    }
    Ok(armed.message)
}

/// Arms the self-restart when the shepherd's stop at its place is the first
/// since its handoff was written, starting its waiter with `spawn`. The
/// outcome goes on the pane's label, and refusals to `notify`, since a Stop
/// hook's output isn't shown. A refusal is recorded as given up before it
/// is told, so no later stop on this record arms or tells it again.
pub fn arm_at_stop(
    a: &Arming,
    clock: &mut dyn Clock,
    notify: &mut dyn FnMut(&str),
    spawn: impl FnOnce(Lock) -> Result<()>,
) -> Result<()> {
    let now = clock.now();
    let found = a.shepherd.update(a.place, |r| {
        if r.used || r.restart.self_restart.is_some() {
            None
        } else if r.handoff_written {
            Some(Found::Unarmed)
        } else {
            no_handoff_notice(r, now).map(|since| match r.handoff_skipped.take() {
                Some(why) => Found::Skipped { since, why },
                None => Found::NoHandoffSince(since),
            })
        }
    })?;
    match found.flatten() {
        Some(Found::Unarmed) => {}
        Some(Found::NoHandoffSince(since)) => {
            notify(&format!(
                "handoff asked at {since}, none written; resume by hand"
            ));
            label(a, &format!("shepherd: no handoff since {since}"));
            return Ok(());
        }
        Some(Found::Skipped { since, why }) => {
            notify(&format!("handoff asked at {since}, skipped: {why}"));
            label(a, &format!("shepherd: handoff skipped: {why}"));
            return Ok(());
        }
        None => return Ok(()),
    }
    let why = match outcome(a, clock)? {
        Outcome::Armed(armed) => {
            return start(a, armed.at, armed.waiter, clock, spawn, notify).map(drop);
        }
        Outcome::AlreadyArmed(_) => return Ok(()),
        Outcome::Off => {
            label(a, "shepherd: handoff written; /clear and send go to resume");
            return Ok(());
        }
        Outcome::Refused(why) | Outcome::Guarded(why) => why,
    };
    record_unstarted(a.shepherd, a.place, now, &why)?;
    notify(&format!("self-restart refused: {why}; {RE_ARM}"));
    label(
        a,
        &format!("shepherd: self-restart refused: {why}; /clear and send go, {RE_ARM}"),
    );
    Ok(())
}

enum Found {
    Unarmed,
    NoHandoffSince(String),
    /// A handoff is there, but older than the one last resumed from.
    Skipped {
        since: String,
        why: String,
    },
}

/// Marks the record's no-handoff notice sent, once it's due, returning the handoff line's time.
fn no_handoff_notice(r: &mut Recorded, now: SystemTime) -> Option<String> {
    let asked = r.at?;
    if r.restart.no_handoff_notice.is_some() || now < asked + NO_HANDOFF_AFTER {
        return None;
    }
    r.restart.no_handoff_notice = Some(time(now));
    Some(humantime::format_rfc3339_seconds(asked).to_string())
}

/// Records an attempt that never started, as given up, so no later stop arms this record.
fn record_unstarted(
    shepherd: &dyn ShepherdRecord,
    place: &Place,
    now: SystemTime,
    why: &str,
) -> Result<()> {
    shepherd.update(place, |r| {
        r.restart.self_restart = Some(Attempt {
            armed: time(now),
            state: AttemptState::GaveUp,
            why: Some(why.into()),
            waiter_started: false,
        });
    })?;
    Ok(())
}

/// Labels the pane armed, then starts the waiter, so a label the waiter
/// gives up with lands after ours. A start that fails gives up as the
/// waiter would, returning why, but leaves alone a restart armed since, or
/// being armed by whoever holds the claim now.
fn start(
    a: &Arming,
    armed: String,
    waiter: Lock,
    clock: &mut dyn Clock,
    spawn: impl FnOnce(Lock) -> Result<()>,
    notify: &mut dyn FnMut(&str),
) -> Result<Option<String>> {
    label(
        a,
        &format!(
            "shepherd: self-restart in {} min; any prompt here stops it",
            a.switches.quiet.as_secs() / 60
        ),
    );
    let Err(e) = spawn(waiter) else {
        // Only warned of: the waiter records it too, at its first check.
        if let Err(e) = update_attempt(a, &armed, |attempt| attempt.waiter_started = true) {
            eprintln!("loopherd: warning: record that the self-restart's waiter started: {e:#}");
        }
        return Ok(None);
    };
    let why = format!("its waiter couldn't start: {e:#}");
    // Kept to the end, so a restart armed meanwhile doesn't get this one's label.
    let claim = retake(a, &armed, clock);
    if matches!(claim, Ok(None)) {
        return Ok(Some(format!("{why}; another arm holds its claim")));
    }
    let recorded = update_attempt(a, &armed, |attempt| {
        attempt.state = AttemptState::GaveUp;
        attempt.why = Some(why.clone());
    });
    if matches!(recorded, Ok(Updated::ArmedSince)) {
        return Ok(Some(format!("{why}; another was armed since")));
    }
    // Even when the write failed, so the armed label never outlives the failed start.
    label(a, &format!("shepherd: self-restart gave up: {why}"));
    recorded.with_context(|| why.clone())?;
    notify(&format!("self-restart gave up: {why}"));
    Ok(Some(why))
}

/// The claim back from a waiter that failed to start, or `None` when another
/// arm has it. That arm takes the claim before it records its attempt, and
/// may yet be refused and let go, so this waits briefly to see which.
fn retake(a: &Arming, armed: &str, clock: &mut dyn Clock) -> Result<Option<Lock>> {
    let give_up = clock.now() + CLAIM_WAIT;
    loop {
        if let Some(lock) = restart::take(a.state, a.shepherd.name(), "waiter")? {
            return Ok(Some(lock));
        }
        let armed_since = matches!(update_attempt(a, armed, |_| {}), Ok(Updated::ArmedSince));
        if armed_since || clock.now() >= give_up {
            return Ok(None);
        }
        clock.sleep(CLAIM_POLL);
    }
}

enum Updated {
    Done,
    /// Left alone: the record's attempt is another arm's.
    ArmedSince,
}

/// Changes the attempt armed at `armed`, unless another was armed since.
fn update_attempt(a: &Arming, armed: &str, change: impl FnOnce(&mut Attempt)) -> Result<Updated> {
    let updated = a.shepherd.update(a.place, |r| {
        let Some(attempt) = r.restart.self_restart.as_mut() else {
            return Updated::Done;
        };
        if attempt.armed != armed {
            return Updated::ArmedSince;
        }
        change(attempt);
        Updated::Done
    })?;
    Ok(updated.unwrap_or(Updated::Done))
}

/// Best effort: the restart is armed or refused either way.
fn label(a: &Arming, text: &str) {
    if let Err(e) = pane_label::label_until_prompted(a.herdr, a.mailboxes, &a.place.pane, text) {
        eprintln!("loopherd: warning: label the shepherd's pane: {e:#}");
    }
}

fn outcome(a: &Arming, clock: &mut dyn Clock) -> Result<Outcome> {
    let (shepherd, place, switches) = (a.shepherd, a.place, a.switches);
    if !switches.enabled {
        return Ok(Outcome::Off);
    }
    if !switches.prompt_hook {
        return Ok(Outcome::Refused(NO_PROMPT_HOOK.into()));
    }
    let waiter = match claim(a.state, shepherd, place, clock)? {
        Claim::Taken(lock) => lock,
        Claim::Pending(armed) => {
            return Ok(Outcome::AlreadyArmed(format!(
                "already armed at {}; restarts after {} quiet minutes",
                humantime::format_rfc3339_seconds(armed),
                switches.quiet.as_secs() / 60
            )));
        }
    };
    let now = clock.now();
    let armed = shepherd
        .update(place, |r| arm_record(r, now))?
        .ok_or_else(|| {
            anyhow!(
                "no handoff of yours is recorded for pane {} and this Claude; {MANUAL}",
                place.pane
            )
        })?;
    match armed {
        Ok(()) => Ok(Outcome::Armed(Armed {
            at: time(now),
            waiter,
            message: format!(
                "Armed: you restart yourself in pane {} once this turn ends and the human sends no \
                 prompt here for {} minutes; any prompt here stops it. It gives up after {} minutes, \
                 saying why. Warn the human in your last message, then end your turn.",
                place.pane,
                switches.quiet.as_secs() / 60,
                TIMEOUT.as_secs() / 60,
            ),
        })),
        Err(Refused::Plain(why)) => bail!("{why}; {MANUAL}"),
        Err(Refused::Guard(why)) => Ok(Outcome::Guarded(why)),
    }
}

/// The record's pending attempt, if it holds one.
fn pending(shepherd: &dyn ShepherdRecord, place: &Place) -> Result<Option<Attempt>> {
    let attempt = shepherd.update(place, |r| {
        let attempt = r.restart.self_restart.clone();
        attempt.filter(|a| a.state == AttemptState::Pending && !r.used)
    })?;
    Ok(attempt.flatten())
}

enum Refused {
    Plain(String),
    Guard(String),
}

fn arm_record(r: &mut Recorded, now: SystemTime) -> Result<(), Refused> {
    if r.used {
        return Err(Refused::Plain(
            "your recorded handoff was already resumed".into(),
        ));
    }
    if !r.handoff_written {
        return Err(Refused::Plain(r.handoff_skipped.take().unwrap_or_else(
            || "no handoff was written since your handoff line; write it first".into(),
        )));
    }
    let last = r.restart.last_self_restart.as_deref().and_then(parse_time);
    if let Some(last) = last.filter(|last| now < *last + GUARD) {
        return Err(Refused::Guard(format!(
            "you last restarted yourself at {}, under {} minutes ago",
            humantime::format_rfc3339_seconds(last),
            GUARD.as_secs() / 60
        )));
    }
    r.restart.self_restart = Some(Attempt {
        armed: time(now),
        state: AttemptState::Pending,
        why: None,
        waiter_started: false,
    });
    Ok(())
}

enum Claim {
    Taken(Lock),
    /// Another waiter holds the claim for the attempt armed at this time.
    Pending(SystemTime),
}

/// The shepherd's waiter claim, waiting briefly for a cancelled waiter to
/// exit. The record is read after each miss, since a concurrent arm takes
/// the claim before it records its attempt, and holds it before its waiter
/// has started; if that start fails, the claim comes free for this arm.
fn claim(
    state: &Path,
    shepherd: &dyn ShepherdRecord,
    place: &Place,
    clock: &mut dyn Clock,
) -> Result<Claim> {
    let give_up = clock.now() + CLAIM_WAIT;
    loop {
        if let Some(lock) = restart::take(state, shepherd.name(), "waiter")? {
            return Ok(Claim::Taken(lock));
        }
        let pending = pending(shepherd, place)?;
        let started = pending.as_ref().filter(|a| a.waiter_started);
        if let Some(armed) = started.and_then(|a| parse_time(&a.armed)) {
            return Ok(Claim::Pending(armed));
        }
        if clock.now() >= give_up {
            if let Some(Attempt { armed, .. }) = pending {
                bail!(
                    "the self-restart armed at {armed} hasn't started its waiter; \
                     run `loopherd restart --self` again"
                );
            }
            bail!("a self-restart of yours is already waiting");
        }
        clock.sleep(CLAIM_POLL);
    }
}

/// What the waiter reads and acts through.
pub struct Waiter<'a> {
    pub herdr: &'a dyn Herdr,
    pub state: &'a Path,
    pub handoffs: &'a dyn Handoffs,
    /// The state dir whose handoff path is pasted to the shepherd.
    pub local: &'a Path,
    pub shepherd: &'a dyn ShepherdRecord,
    /// Where pane labels are marked, so the human's next prompt clears one.
    pub mailboxes: &'a dyn Mailboxes,
    pub place: &'a Place,
    pub alive: &'a dyn Fn(&Process) -> bool,
    /// Reads `[shepherd] self_restart` afresh, so turning it off stops the waiter.
    pub enabled: &'a dyn Fn() -> Result<bool>,
    /// How long the pane must go without a prompt from the human.
    pub quiet: Duration,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Waited {
    /// Sent `/clear`, saw the resume, then sent `go`.
    Restarted,
    /// Sent `/clear`, but no resume came, so sent the paste line.
    Fallback,
    /// A prompt cancelled it, or the human resumed by hand.
    Stopped,
    GaveUp(String),
}

enum Gate {
    Go,
    Wait(String),
    Stop,
    Cancel(String),
    GiveUp(String),
}

use Gate::GiveUp;

/// Polls every [`POLL`] until the shepherd's stop since arming reads
/// finished with nothing in flight, herdr shows its pane idle or done, the
/// human sent no prompt there for its quiet window of polls it saw, and its
/// input box is empty; then restarts it. A sleep of the machine while it
/// checked starts that window again. Stops when the switch is turned
/// off. Gives up after [`TIMEOUT`], when its pane or Claude is gone, or on
/// any failure, one to record that it started included: the reason goes in
/// the record, to `notify`, and on the pane's label.
pub fn wait(w: &Waiter, clock: &mut dyn Clock, notify: &mut dyn FnMut(&str)) -> Result<Waited> {
    let deadline = clock.now() + TIMEOUT;
    let mut quiet_from = SystemTime::UNIX_EPOCH;
    let mut polled = clock.now();
    loop {
        let now = clock.now();
        if paused(polled, now) {
            quiet_from = now;
        }
        polled = now;
        let gate = check(w, now, quiet_from).unwrap_or_else(|e| GiveUp(format!("{e:#}")));
        // The machine can sleep during the check's herdr calls, so a pass is
        // judged again on the time it ended at.
        let checked = clock.now();
        if matches!(gate, Gate::Go) && paused(now, checked) {
            continue;
        }
        match gate {
            Gate::Stop => return Ok(Waited::Stopped),
            Gate::Cancel(why) => {
                set_state(w, AttemptState::Cancelled, Some(why))?;
                // Best effort: the waiter is stopped either way.
                let _ = pane_label::clear(w.herdr, w.mailboxes, &w.place.pane);
                return Ok(Waited::Stopped);
            }
            Gate::GiveUp(why) => return give_up(w, &why, notify),
            Gate::Go | Gate::Wait(_) if checked >= deadline => {
                let why = match gate {
                    Gate::Wait(why) => why,
                    _ => "its conditions held only after that".into(),
                };
                let why = format!("waited {} minutes: {why}", TIMEOUT.as_secs() / 60);
                return give_up(w, &why, notify);
            }
            Gate::Go => {
                return match restart_now(w, clock, notify) {
                    Ok(waited) => Ok(waited),
                    Err(e) => give_up(w, &format!("{e:#}"), notify),
                };
            }
            Gate::Wait(_) => clock.sleep(POLL),
        }
    }
}

/// Whether more than [`GAP`] passed unseen between two reads of the clock.
fn paused(from: SystemTime, to: SystemTime) -> bool {
    to.duration_since(from).map_or(true, |gap| gap > GAP)
}

fn check(w: &Waiter, now: SystemTime, quiet_from: SystemTime) -> Result<Gate> {
    let read = w.shepherd.update(w.place, |r| {
        // Its arm may have failed to record this, and later arms go by it.
        let attempt = r.restart.self_restart.as_mut();
        if let Some(attempt) = attempt.filter(|a| a.state == AttemptState::Pending && !r.used) {
            attempt.waiter_started = true;
        }
        (r.used, r.restart.clone())
    })?;
    let Some((used, restart)) = read else {
        return Ok(GiveUp("its handoff record was replaced".into()));
    };
    let Some(attempt) = restart
        .self_restart
        .filter(|a| a.state == AttemptState::Pending)
    else {
        return Ok(Gate::Stop);
    };
    if used {
        return Ok(Gate::Stop);
    }
    if !(w.enabled)()? {
        return Ok(Gate::Cancel(
            "[shepherd] self_restart was turned off".into(),
        ));
    }
    if !(w.alive)(&w.place.process) {
        return Ok(GiveUp(format!(
            "its Claude (pid {}) exited",
            w.place.process.pid
        )));
    }
    let armed = parse_time(&attempt.armed).ok_or_else(|| anyhow!("unreadable arm time"))?;
    let stop = restart
        .stop
        .filter(|s| parse_time(&s.at).is_some_and(|at| at >= armed));
    let Some(StopAt { stop, .. }) = stop else {
        return Ok(Gate::Wait("its turn hasn't stopped since it armed".into()));
    };
    if stop.error.is_some() || stop.pending().is_some() {
        return Ok(Gate::Wait(format!(
            "its last stop reads `{}`",
            stop.describe()
        )));
    }
    let pane = &w.place.pane;
    let Some(agent) = w.herdr.agents()?.into_iter().find(|a| a.pane_id == *pane) else {
        return Ok(GiveUp(format!("no agent runs in pane {pane}")));
    };
    if !matches!(agent.status, AgentStatus::Idle | AgentStatus::Done) {
        return Ok(Gate::Wait(format!(
            "herdr shows it {}",
            agent.status.as_str()
        )));
    }
    // Any prompt since arming cancelled it, so these are minutes without one.
    let quiet_until = armed.max(quiet_from) + w.quiet;
    if now < quiet_until {
        let paused = match quiet_from > armed {
            true => ", counted again after a pause in its checks",
            false => "",
        };
        return Ok(Gate::Wait(format!(
            "the human's {} minutes{paused} run until {}",
            w.quiet.as_secs() / 60,
            humantime::format_rfc3339_seconds(quiet_until)
        )));
    }
    let screen = w.herdr.visible_text(pane)?;
    if shows_subagent_view(&screen) {
        return Ok(Gate::Wait(format!(
            "its pane shows a subagent's view, {TEXT_REACHES_SUBAGENT}"
        )));
    }
    if !input_box_empty(&screen) {
        return Ok(Gate::Wait("its input box isn't empty".into()));
    }
    Ok(Gate::Go)
}

/// Marks the restart under way, unless a prompt cancelled it since the
/// check, then sends `/clear` and, once the resume marks the record used,
/// `go`; without the resume, the paste line naming the handoff.
fn restart_now(w: &Waiter, clock: &mut dyn Clock, notify: &mut dyn FnMut(&str)) -> Result<Waited> {
    let started = w.shepherd.update(w.place, |r| {
        let Some(attempt) = r.restart.self_restart.as_mut() else {
            return false;
        };
        if attempt.state != AttemptState::Pending || r.used {
            return false;
        }
        attempt.state = AttemptState::Restarting;
        true
    })?;
    if started != Some(true) {
        return Ok(Waited::Stopped);
    }
    let pane = &w.place.pane;
    w.herdr.prompt(pane, "/clear")?;
    // Best effort: a stale label mustn't fail a restart already sent.
    let _ = pane_label::clear(w.herdr, w.mailboxes, pane);
    let cleared = time(clock.now());
    w.shepherd
        .update(w.place, |r| r.restart.last_self_restart = Some(cleared))?;
    let deadline = clock.now() + RESUME_WAIT;
    let resumed = loop {
        let used = w.shepherd.update(w.place, |r| r.used)?;
        if used == Some(true) {
            break true;
        }
        if clock.now() >= deadline {
            break false;
        }
        clock.sleep(Duration::from_secs(1));
    };
    let handoff = w
        .handoffs
        .find(w.shepherd.name())
        .unwrap_or_else(|| handoff::path(w.local, w.shepherd.name()));
    let paste = format!(
        "continue as the loopherd shepherd from {}",
        handoff.display()
    );
    // The human may have started typing in the cleared session; a send would join it.
    if !input_box_empty(&w.herdr.visible_text(pane)?) {
        if !resumed {
            let why = format!(
                "the human was typing after the /clear and no resume followed it, so it sent \
                 nothing; paste `{paste}`"
            );
            return give_up(w, &why, notify);
        }
        let why = "the human was typing after the /clear, so it sent nothing more";
        set_state(w, AttemptState::Restarted, Some(why.into()))?;
        return Ok(Waited::Restarted);
    }
    let (line, waited, why) = match resumed {
        true => ("go", Waited::Restarted, None),
        false => (
            paste.as_str(),
            Waited::Fallback,
            Some("no resume followed the /clear, so it sent the paste line".to_string()),
        ),
    };
    w.herdr.prompt(pane, line)?;
    set_state(w, AttemptState::Restarted, why)?;
    Ok(waited)
}

/// Records why the self-restart gave up, sends it to `notify` and puts it
/// on the pane's label.
fn give_up(w: &Waiter, why: &str, notify: &mut dyn FnMut(&str)) -> Result<Waited> {
    let recorded = set_state(w, AttemptState::GaveUp, Some(why.to_string()));
    notify(&format!("self-restart gave up: {why}"));
    let label = format!("shepherd: self-restart gave up: {why}");
    let labelled = pane_label::label_until_prompted(w.herdr, w.mailboxes, &w.place.pane, &label);
    recorded.and(labelled)?;
    Ok(Waited::GaveUp(why.to_string()))
}

/// Ends a waiter that was refused the claim `restart --self` hands over.
/// Gives up as [`give_up`] does, also when the claim can't be read, unless
/// a waiter holds that claim: its pending restart is left alone, and only
/// `notify` is told.
pub fn refused(w: &Waiter, why: &str, notify: &mut dyn FnMut(&str)) -> Result<()> {
    // Kept to the end, so a restart armed meanwhile isn't the one marked.
    let claim = restart::take(w.state, w.shepherd.name(), "waiter");
    if matches!(claim, Ok(None)) {
        notify(&format!(
            "a self-restart waiter was refused: {why}; the one already waiting carries on"
        ));
    } else {
        give_up(w, why, notify)?;
    }
    Ok(())
}

fn set_state(w: &Waiter, state: AttemptState, why: Option<String>) -> Result<()> {
    w.shepherd.update(w.place, |r| {
        if let Some(attempt) = r.restart.self_restart.as_mut() {
            attempt.state = state;
            attempt.why = why;
        }
    })?;
    Ok(())
}

/// For a UserPromptSubmit at `place`: cancels a pending self-restart,
/// returning the context that tells the shepherd so. A pending one whose
/// waiter died gives up, telling `notify` and the shepherd. A prompt Claude
/// made from a finished background task changes nothing.
pub fn prompted(
    state: &Path,
    shepherd: &dyn ShepherdRecord,
    place: &Place,
    input: &[u8],
    notify: &mut dyn FnMut(&str),
) -> Result<Option<String>> {
    let input: Option<serde_json::Value> = serde_json::from_slice(input).ok();
    let prompt = input.as_ref().and_then(|i| i["prompt"].as_str());
    if prompt.is_some_and(pane_label::is_background_event) {
        return Ok(None);
    }
    // A free claim means no waiter runs: it never started, or died.
    let waiter_runs = restart::take(state, shepherd.name(), "waiter")?.is_none();
    let ended = shepherd.update(place, |r| {
        let attempt = r.restart.self_restart.as_mut();
        let attempt = attempt.filter(|a| a.state == AttemptState::Pending && !r.used)?;
        let (state, why, told) = match waiter_runs {
            true => (
                AttemptState::Cancelled,
                "a prompt came in its pane",
                CANCELLED,
            ),
            false => (AttemptState::GaveUp, WAITER_GONE, WAITER_DIED),
        };
        attempt.state = state;
        attempt.why = Some(why.into());
        Some((state, told))
    })?;
    let Some((state, told)) = ended.flatten() else {
        return Ok(None);
    };
    if state == AttemptState::GaveUp {
        notify(&format!("self-restart gave up: {WAITER_GONE}"));
    }
    Ok(Some(format!("{told} {NEXT}")))
}

const WAITER_GONE: &str = "its waiter wasn't running";
const CANCELLED: &str = "Your self-restart is cancelled: this prompt came while it waited.";
const WAITER_DIED: &str =
    "Your self-restart had given up: its waiter wasn't running, so nothing restarted you.";
const NEXT: &str = "Your handoff is still written. Once you've answered, tell the human to run \
    `/clear` and send `go` when they're ready, or ask whether to re-arm it; on a yes, run \
    `loopherd restart --self` again, which starts its wait for no prompt here over.";

fn time(at: SystemTime) -> String {
    humantime::format_rfc3339_nanos(at).to_string()
}

fn parse_time(text: &str) -> Option<SystemTime> {
    humantime::parse_rfc3339(text).ok()
}

#[cfg(all(test, unix))]
mod tests {
    use crate::report::FileMailboxes;
    use std::cell::{Cell, RefCell};
    use std::fs;
    use std::rc::Rc;

    use serde_json::{Value, json};

    use super::*;
    use crate::context;
    use std::sync::atomic::{AtomicU32, Ordering};

    use crate::authority::{Authority, EmbeddedAuthority};
    use crate::herdr::fake::{FAKE_SOCKET, FakeHerdr};
    use crate::shepherd_resume::NewResume;
    use crate::subagent_view::screens::MAIN_VIEW;

    const PANE: &str = "w1:p1";
    const RECORDED: &str = "2026-11-19T10:00:00Z";
    const HANDOFF: &str = "2026-11-19T10:01:00Z";
    const ARMED: &str = "2026-11-19T10:02:00Z";
    const WARNING: Duration = Duration::from_secs(5 * 60);

    fn at(time: &str) -> SystemTime {
        humantime::parse_rfc3339(time).unwrap()
    }

    fn place() -> Place {
        Place {
            pane: PANE.into(),
            socket: FAKE_SOCKET.into(),
            process: Process {
                pid: 30,
                start: 300,
            },
        }
    }

    /// A clock at `start` whose every sleep first runs `step` with the time it
    /// wakes at; the sleep numbered by `gap` lasts its duration longer, and
    /// `suspended` is time the machine slept outside any sleep.
    struct Steps<'a> {
        now: SystemTime,
        suspended: Rc<Cell<Duration>>,
        sleeps: u32,
        gap: Option<(u32, Duration)>,
        step: Box<dyn FnMut(SystemTime) + 'a>,
    }

    impl Clock for Steps<'_> {
        fn elapsed(&self) -> Duration {
            unreachable!()
        }
        fn sleep(&mut self, duration: Duration) {
            self.sleeps += 1;
            assert!(self.sleeps < 2000, "never woke");
            self.now += duration;
            if let Some((_, gap)) = self.gap.filter(|(at, _)| *at == self.sleeps) {
                self.now += gap;
            }
            let woke = self.now();
            (self.step)(woke);
        }
        fn now(&self) -> SystemTime {
            self.now + self.suspended.get()
        }
    }

    fn clock_at<'a>(start: &str, step: impl FnMut(SystemTime) + 'a) -> Steps<'a> {
        Steps {
            now: at(start),
            suspended: Rc::default(),
            sleeps: 0,
            gap: None,
            step: Box::new(step),
        }
    }

    struct World {
        state: tempfile::TempDir,
        name: &'static str,
        herdr: FakeHerdr,
        alive: Cell<bool>,
        enabled: Cell<bool>,
        quiet: Cell<Duration>,
        /// How long the machine sleeps during the waiter's next check.
        suspend_in_check: Cell<Option<Duration>>,
        suspended: Rc<Cell<Duration>>,
        notified: RefCell<Vec<String>>,
        /// The claims of the waiters armed, held as a running waiter holds its own.
        claims: RefCell<Vec<Lock>>,
        spawn_fails: Cell<bool>,
    }

    impl World {
        /// A shepherd that wrote its handoff after its handoff line, idle in
        /// [`PANE`] with an empty input box, with the switch on and the hook in.
        fn new() -> World {
            World::named(context::SHEPHERD)
        }

        /// [`World::new`] for shepherd `name`.
        fn named(name: &'static str) -> World {
            let state = tempfile::tempdir().unwrap();
            EmbeddedAuthority::at(state.path())
                .as_shepherd(name)
                .shepherd()
                .record(&place(), None, "s-old", at(RECORDED))
                .unwrap();
            let handoff = handoff::path(state.path(), name);
            fs::create_dir_all(handoff.parent().unwrap()).unwrap();
            fs::write(&handoff, "## Next steps\n").unwrap();
            fs::File::options()
                .write(true)
                .open(&handoff)
                .unwrap()
                .set_modified(at(HANDOFF))
                .unwrap();
            let herdr =
                FakeHerdr::new(&[("w1", "dev")]).with_live_agent(Some(name), Some("s-old"), PANE);
            herdr.set_screen(PANE, MAIN_VIEW);
            World {
                state,
                name,
                herdr,
                alive: Cell::new(true),
                enabled: Cell::new(true),
                quiet: Cell::new(WARNING),
                suspend_in_check: Cell::default(),
                suspended: Rc::default(),
                notified: RefCell::default(),
                claims: RefCell::default(),
                spawn_fails: Cell::default(),
            }
        }

        fn path(&self) -> &Path {
            self.state.path()
        }

        fn authority(&self) -> EmbeddedAuthority {
            EmbeddedAuthority::at(self.path()).as_shepherd(self.name)
        }

        fn arm_at(&self, now: &str, switches: Switches) -> Result<String> {
            self.arm_on(&place(), &mut clock_at(now, |_| {}), switches)
        }

        fn arm_on(
            &self,
            place: &Place,
            clock: &mut dyn Clock,
            switches: Switches,
        ) -> Result<String> {
            self.arm_spawning(place, clock, switches, |waiter| self.start(waiter))
        }

        fn arm_spawning(
            &self,
            place: &Place,
            clock: &mut dyn Clock,
            switches: Switches,
            spawn: impl FnOnce(Lock) -> Result<()>,
        ) -> Result<String> {
            let authority = self.authority();
            let mailboxes = self.mailboxes();
            let arming = Arming {
                state: self.path(),
                shepherd: authority.shepherd(),
                place,
                switches: &switches,
                herdr: &self.herdr,
                mailboxes: &mailboxes,
            };
            let mut notify = |text: &str| self.notified.borrow_mut().push(text.into());
            arm(&arming, clock, &mut notify, spawn)
        }

        fn arm(&self) -> String {
            self.arm_with(on())
        }

        fn arm_with(&self, switches: Switches) -> String {
            let message = self.arm_at(ARMED, switches).unwrap();
            assert!(message.starts_with("Armed:"), "{message}");
            message
        }

        /// Starts a waiter as a detached one would, holding its claim.
        fn start(&self, waiter: Lock) -> Result<()> {
            if self.spawn_fails.get() {
                bail!("no spawn here");
            }
            self.claims.borrow_mut().push(waiter);
            Ok(())
        }

        fn arm_at_stop_with(&self, switches: Switches) -> Option<String> {
            self.arm_at_stop_at(ARMED, switches)
        }

        /// Leaves `prev` a minute newer than the handoff.
        fn skip_handoff_for(&self, prev: &Path) {
            fs::write(prev, "resumed").unwrap();
            fs::File::options()
                .write(true)
                .open(prev)
                .unwrap()
                .set_modified(at(HANDOFF) + Duration::from_secs(60))
                .unwrap();
        }

        /// The label a shepherd's stop at `now` left on its pane, if it labelled it.
        fn arm_at_stop_at(&self, now: &str, switches: Switches) -> Option<String> {
            let authority = self.authority();
            self.arm_at_stop_on(authority.shepherd(), now, switches, |waiter| {
                self.start(waiter)
            })
            .unwrap()
        }

        fn arm_at_stop_on(
            &self,
            shepherd: &dyn ShepherdRecord,
            now: &str,
            switches: Switches,
            spawn: impl FnOnce(Lock) -> Result<()>,
        ) -> Result<Option<String>> {
            let mailboxes = self.mailboxes();
            let arming = Arming {
                state: self.path(),
                shepherd,
                place: &place(),
                switches: &switches,
                herdr: &self.herdr,
                mailboxes: &mailboxes,
            };
            let labelled = self.herdr.label_calls();
            let mut notify = |text: &str| self.notified.borrow_mut().push(text.into());
            arm_at_stop(&arming, &mut clock_at(now, |_| {}), &mut notify, spawn)?;
            Ok((self.herdr.label_calls() > labelled).then(|| self.herdr.label(PANE).unwrap()))
        }

        fn mailboxes(&self) -> FileMailboxes {
            FileMailboxes::at(&self.path().join("reports"))
        }

        fn stop(&self, now: SystemTime, shells: usize) {
            let tasks: Vec<Value> = (0..shells).map(|_| json!({"type": "shell"})).collect();
            let input =
                json!({"hook_event_name": "Stop", "background_tasks": tasks, "session_crons": []});
            crate::stop_hook::shepherd_stopped(
                self.authority().shepherd(),
                &place(),
                input.to_string().as_bytes(),
                now,
            )
            .unwrap();
        }

        fn prompt(&self, prompt: &str) -> Option<String> {
            let input = json!({"hook_event_name": "UserPromptSubmit", "prompt": prompt});
            let mut notify = |text: &str| self.notified.borrow_mut().push(text.into());
            prompted(
                self.path(),
                self.authority().shepherd(),
                &place(),
                input.to_string().as_bytes(),
                &mut notify,
            )
            .unwrap()
        }

        /// What the SessionStart hook does on the `/clear` the waiter sends.
        fn resume_on_clear(&self) {
            let cleared = self
                .herdr
                .prompts()
                .iter()
                .any(|(_, text)| text == "/clear");
            if cleared {
                let input = br#"{"source":"clear","session_id":"s-new"}"#;
                self.authority()
                    .shepherd()
                    .session_started(&place(), input, &|s| s.into())
                    .unwrap();
            }
        }

        /// Runs the waiter from [`ARMED`], calling `step` at each wake.
        fn wait(&self, step: impl FnMut(SystemTime)) -> Waited {
            self.wait_on(clock_at(ARMED, step))
        }

        fn wait_on(&self, mut clock: Steps) -> Waited {
            clock.suspended = self.suspended.clone();
            self.with_waiter(|waiter, notify| wait(waiter, &mut clock, notify).unwrap())
        }

        fn with_waiter<T>(&self, run: impl FnOnce(&Waiter, &mut dyn FnMut(&str)) -> T) -> T {
            self.with_waiter_on(self.authority().shepherd(), run)
        }

        fn with_waiter_on<T>(
            &self,
            shepherd: &dyn ShepherdRecord,
            run: impl FnOnce(&Waiter, &mut dyn FnMut(&str)) -> T,
        ) -> T {
            let alive = |_: &Process| self.alive.get();
            let enabled = || {
                if let Some(slept) = self.suspend_in_check.take() {
                    self.suspended.set(self.suspended.get() + slept);
                }
                Ok(self.enabled.get())
            };
            let mailboxes = self.mailboxes();
            let authority = self.authority();
            let waiter = Waiter {
                herdr: &self.herdr,
                state: self.path(),
                handoffs: authority.handoffs(),
                local: self.path(),
                shepherd,
                mailboxes: &mailboxes,
                place: &place(),
                alive: &alive,
                enabled: &enabled,
                quiet: self.quiet.get(),
            };
            let mut notify = |text: &str| self.notified.borrow_mut().push(text.into());
            run(&waiter, &mut notify)
        }

        fn saved(&self) -> Value {
            serde_json::from_str(
                &fs::read_to_string(self.path().join(format!("{}.json", self.name))).unwrap(),
            )
            .unwrap()
        }

        fn sent(&self) -> Vec<String> {
            self.herdr.prompts().into_iter().map(|(_, t)| t).collect()
        }
    }

    fn on() -> Switches {
        Switches {
            enabled: true,
            prompt_hook: true,
            quiet: WARNING,
        }
    }

    fn minutes(n: u64) -> Duration {
        Duration::from_secs(n * 60)
    }

    #[test]
    fn an_armed_shepherd_restarts_with_clear_then_go_once_its_turn_ends_and_the_pane_is_quiet() {
        let w = World::new();
        let message = w.arm();
        assert!(message.contains("any prompt here stops it"), "{message}");
        assert_eq!(w.saved()["self_restart"]["state"], "pending");
        assert_eq!(w.herdr.label(PANE).as_deref(), Some(ARMED_LABEL));
        w.stop(at(ARMED) + Duration::from_secs(5), 0);

        let mut sent_at = None;
        let waited = w.wait(|now| {
            if sent_at.is_none() && !w.herdr.prompts().is_empty() {
                sent_at = Some(now);
            }
            w.resume_on_clear();
        });

        assert_eq!(waited, Waited::Restarted);
        assert_eq!(w.sent(), ["/clear", "go"]);
        assert!(sent_at.unwrap() >= at(ARMED) + WARNING);
        let saved = w.saved();
        assert_eq!(saved["self_restart"]["state"], "restarted");
        assert_eq!(saved["used"], true);
        assert!(saved["last_self_restart"].is_string(), "{saved}");
        assert!(w.path().join("handoffs/shepherd/prev.md").is_file());
        assert!(w.notified.borrow().is_empty());
        assert_eq!(w.herdr.label(PANE), None);
    }

    #[test]
    fn a_named_shepherd_restarts_from_its_own_record_handoff_and_claim() {
        let w = World::named("shepherd-caelum");
        w.arm();
        assert!(
            restart::take(w.path(), "shepherd-caelum", "waiter")
                .unwrap()
                .is_none()
        );
        assert!(
            restart::take(w.path(), context::SHEPHERD, "waiter")
                .unwrap()
                .is_some()
        );
        w.stop(at(ARMED), 0);

        let waited = w.wait(|_| w.resume_on_clear());

        assert_eq!(waited, Waited::Restarted);
        assert_eq!(w.sent(), ["/clear", "go"]);
        assert_eq!(w.saved()["self_restart"]["state"], "restarted");
        assert!(!w.path().join("shepherd.json").exists());
        assert!(w.path().join("handoffs/shepherd-caelum/prev.md").is_file());
    }

    #[test]
    fn a_named_shepherds_paste_line_names_its_own_handoff() {
        let w = World::named("shepherd-caelum");
        w.arm();
        w.stop(at(ARMED), 0);

        assert_eq!(w.wait(|_| {}), Waited::Fallback);

        let handoff = w.path().join("handoffs/shepherd-caelum/handoff.md");
        let line = format!(
            "continue as the loopherd shepherd from {}",
            handoff.display()
        );
        assert_eq!(w.sent(), ["/clear".to_string(), line]);
    }

    const ARMED_LABEL: &str = "shepherd: self-restart in 5 min; any prompt here stops it";

    #[test]
    fn the_first_stop_after_the_handoff_arms_a_restart_that_a_later_stop_completes() {
        let w = World::new();
        assert_eq!(w.arm_at_stop_with(on()).as_deref(), Some(ARMED_LABEL));
        assert_eq!(w.claims.borrow().len(), 1);
        assert_eq!(w.saved()["self_restart"]["state"], "pending");
        w.stop(at(ARMED) + Duration::from_secs(5), 0);

        assert_eq!(w.wait(|_| w.resume_on_clear()), Waited::Restarted);
        assert_eq!(w.sent(), ["/clear", "go"]);
        assert_eq!(w.herdr.label(PANE), None);
    }

    #[test]
    fn a_stop_leaves_a_record_with_an_attempt_alone_even_after_a_cancel() {
        let w = World::new();
        w.arm();
        assert!(w.prompt("wait, one more thing").is_some());
        assert_eq!(w.saved()["self_restart"]["state"], "cancelled");

        assert_eq!(w.arm_at_stop_with(on()), None);
        assert_eq!(w.saved()["self_restart"]["state"], "cancelled");
    }

    #[test]
    fn a_stop_with_no_handoff_written_arms_nothing() {
        let w = World::new();
        fs::remove_file(w.path().join("handoffs/shepherd/handoff.md")).unwrap();

        assert_eq!(w.arm_at_stop_with(on()), None);
        assert!(w.saved().get("self_restart").is_none());
        assert!(w.notified.borrow().is_empty());
    }

    const NO_HANDOFF: &str = "handoff asked at 2026-11-19T10:00:00Z, none written; resume by hand";

    fn without_handoff() -> World {
        let w = World::new();
        fs::remove_file(w.path().join("handoffs/shepherd/handoff.md")).unwrap();
        w
    }

    fn no_handoff_since(since: &str) -> Option<String> {
        Some(format!("shepherd: no handoff since {since}"))
    }

    #[test]
    fn a_stop_30_minutes_after_the_handoff_line_with_no_handoff_notifies_once() {
        let w = without_handoff();

        let label = w.arm_at_stop_at("2026-11-19T10:30:00Z", on());

        assert_eq!(label, no_handoff_since("2026-11-19T10:00:00Z"));
        assert_eq!(*w.notified.borrow(), [NO_HANDOFF]);
        assert!(w.saved()["no_handoff_notice"].is_string(), "{}", w.saved());
        assert!(w.saved().get("self_restart").is_none());
        assert_eq!(w.arm_at_stop_at("2026-11-19T11:30:00Z", on()), None);
        assert_eq!(w.notified.borrow().len(), 1);
    }

    #[test]
    fn a_stop_30_minutes_after_the_handoff_line_with_a_skipped_handoff_names_its_file_once() {
        let w = World::new();
        let handoff = handoff::path(w.path(), context::SHEPHERD);
        let prev = handoff::prev(w.path(), context::SHEPHERD);
        w.skip_handoff_for(&prev);

        let label = w.arm_at_stop_at("2026-11-19T10:30:00Z", on()).unwrap();

        let skipped = format!(
            "shepherd's handoff {} is older than {}, which it resumed from; rewrite the handoff first",
            handoff.display(),
            prev.display()
        );
        let notified = w.notified.borrow().clone();
        assert_eq!(notified.len(), 1);
        assert!(
            notified[0].starts_with(&format!(
                "handoff asked at 2026-11-19T10:00:00Z, skipped: {skipped}"
            )),
            "{notified:?}"
        );
        assert!(
            label.starts_with(&format!("shepherd: handoff skipped: {skipped}")),
            "{label}"
        );
        assert!(w.saved().get("self_restart").is_none(), "{}", w.saved());
        assert_eq!(w.arm_at_stop_at("2026-11-19T11:30:00Z", on()), None);
        assert_eq!(*w.notified.borrow(), notified);
        assert!(w.saved().get("self_restart").is_none(), "{}", w.saved());
    }

    #[test]
    fn a_stop_under_30_minutes_after_the_handoff_line_says_nothing() {
        let w = without_handoff();

        assert_eq!(w.arm_at_stop_at("2026-11-19T10:29:59Z", on()), None);
        assert!(w.notified.borrow().is_empty());
        assert!(w.saved().get("no_handoff_notice").is_none());
    }

    #[test]
    fn a_used_record_with_no_handoff_says_nothing() {
        let w = without_handoff();
        fs::write(w.path().join("shepherd.json"), {
            let mut saved = w.saved();
            saved["used"] = json!(true);
            saved.to_string()
        })
        .unwrap();

        assert_eq!(w.arm_at_stop_at("2026-11-19T10:30:00Z", on()), None);
        assert!(w.notified.borrow().is_empty());
    }

    #[test]
    fn a_new_handoff_line_gets_its_own_no_handoff_notice() {
        let w = without_handoff();
        w.arm_at_stop_at("2026-11-19T10:30:00Z", on()).unwrap();
        EmbeddedAuthority::at(w.path())
            .shepherd()
            .record(&place(), None, "s-next", at("2026-11-19T11:00:00Z"))
            .unwrap();
        assert!(w.saved().get("no_handoff_notice").is_none());

        let label = w.arm_at_stop_at("2026-11-19T11:30:00Z", on());

        assert_eq!(label, no_handoff_since("2026-11-19T11:00:00Z"));
        assert_eq!(w.notified.borrow().len(), 2);
    }

    #[test]
    fn a_handoff_written_after_the_no_handoff_notice_still_arms() {
        let w = without_handoff();
        w.arm_at_stop_at("2026-11-19T10:30:00Z", on()).unwrap();
        let handoff = handoff::path(w.path(), context::SHEPHERD);
        fs::write(&handoff, "## Next steps\n").unwrap();
        fs::File::options()
            .write(true)
            .open(&handoff)
            .unwrap()
            .set_modified(at("2026-11-19T10:40:00Z"))
            .unwrap();

        let label = w.arm_at_stop_at("2026-11-19T10:41:00Z", on());

        assert_eq!(label.as_deref(), Some(ARMED_LABEL));
        assert_eq!(w.saved()["self_restart"]["state"], "pending");
    }

    #[test]
    fn a_stop_with_the_switch_off_arms_nothing_and_notifies_nobody() {
        let w = World::new();
        let off = Switches {
            enabled: false,
            ..on()
        };

        assert_eq!(
            w.arm_at_stop_with(off).as_deref(),
            Some("shepherd: handoff written; /clear and send go to resume")
        );
        assert!(w.saved().get("self_restart").is_none());
        assert!(w.notified.borrow().is_empty());
    }

    const HOOK_MISSING: &str = "loopherd's UserPromptSubmit hook isn't installed, so a prompt \
        couldn't stop a self-restart (fix: loopherd install-hook)";
    const ASK_TO_RE_ARM: &str =
        "or, once that no longer holds, ask the shepherd to run `loopherd restart --self`";

    fn no_hook() -> Switches {
        Switches {
            prompt_hook: false,
            ..on()
        }
    }

    #[test]
    fn a_stop_without_the_prompt_hook_refuses_naming_how_to_re_arm() {
        let w = World::new();

        let label = w.arm_at_stop_with(no_hook());

        assert_eq!(
            label,
            Some(format!(
                "shepherd: self-restart refused: {HOOK_MISSING}; /clear and send go, {ASK_TO_RE_ARM}"
            ))
        );
        assert_eq!(
            *w.notified.borrow(),
            [format!(
                "self-restart refused: {HOOK_MISSING}; {ASK_TO_RE_ARM}"
            )]
        );
        assert_eq!(w.saved()["self_restart"]["state"], "gave_up");
        assert!(w.claims.borrow().is_empty());
    }

    #[test]
    fn a_refused_stop_is_not_armed_again_by_later_stops_once_the_guard_lapses() {
        let w = World::new();
        EmbeddedAuthority::at(w.path())
            .shepherd()
            .update(&place(), |r| {
                r.restart.last_self_restart = Some("2026-11-19T09:40:00Z".into())
            })
            .unwrap();
        let label = w.arm_at_stop_with(on()).unwrap();
        assert!(
            label.starts_with("shepherd: self-restart refused: "),
            "{label}"
        );
        assert_eq!(w.notified.borrow().len(), 1);

        assert_eq!(w.arm_at_stop_at("2026-11-19T10:11:00Z", on()), None);
        assert_eq!(w.notified.borrow().len(), 1);
        assert_eq!(w.saved()["self_restart"]["state"], "gave_up");
    }

    #[test]
    fn a_stop_without_the_prompt_hook_notifies_once_for_its_record() {
        let w = World::new();
        assert!(w.arm_at_stop_with(no_hook()).is_some());
        assert_eq!(w.arm_at_stop_with(no_hook()), None);
        assert_eq!(w.notified.borrow().len(), 1);
    }

    /// The record, still read but with its writes failing from the `nth` on.
    struct FailsFrom<'a> {
        record: &'a dyn ShepherdRecord,
        writes: AtomicU32,
        nth: u32,
    }

    impl ShepherdRecord for FailsFrom<'_> {
        fn name(&self) -> &str {
            self.record.name()
        }
        fn named(&self) -> Vec<Box<dyn ShepherdRecord>> {
            unreachable!()
        }
        fn forget(&self) -> Result<()> {
            unreachable!()
        }
        fn of(&self, _: &str) -> Box<dyn ShepherdRecord> {
            unreachable!()
        }
        fn record(&self, _: &Place, _: Option<Process>, _: &str, _: SystemTime) -> Result<()> {
            unreachable!()
        }
        fn update_with(
            &self,
            place: &Place,
            change: &mut dyn FnMut(&mut Recorded),
        ) -> Result<bool> {
            let mut failed = false;
            let found = self.record.update_with(place, &mut |r| {
                let before = r.restart.clone();
                change(r);
                if r.restart != before && self.writes.fetch_add(1, Ordering::SeqCst) + 1 >= self.nth
                {
                    r.restart = before;
                    failed = true;
                }
            })?;
            if failed {
                bail!("disk full");
            }
            Ok(found)
        }
        fn recorded_place(&self) -> Result<Option<(Place, Option<Process>)>> {
            unreachable!()
        }
        fn session_started(
            &self,
            _: &Place,
            _: &[u8],
            _: &dyn Fn(&str) -> String,
        ) -> Result<Option<String>> {
            unreachable!()
        }
        fn new_resume(&self, _: Option<&Path>) -> Result<Option<NewResume>> {
            unreachable!()
        }
        fn undo_resume(&self, _: NewResume) -> Result<()> {
            unreachable!()
        }
    }

    #[test]
    fn a_refusal_whose_record_isnt_written_tells_nobody_until_a_stop_writes_it() {
        let w = World::new();
        let authority = EmbeddedAuthority::at(w.path());
        let failing = FailsFrom {
            record: authority.shepherd(),
            writes: AtomicU32::new(0),
            nth: 1,
        };

        let e = w
            .arm_at_stop_on(&failing, ARMED, no_hook(), |_| unreachable!())
            .unwrap_err();

        assert!(format!("{e:#}").contains("disk full"), "{e:#}");
        assert!(w.notified.borrow().is_empty());
        assert_eq!(w.herdr.label(PANE), None);
        assert!(w.arm_at_stop_with(no_hook()).is_some());
        assert_eq!(w.notified.borrow().len(), 1);
        assert_eq!(w.saved()["self_restart"]["state"], "gave_up");
    }

    #[test]
    fn a_guard_refusal_whose_record_isnt_written_tells_nobody() {
        let w = World::new();
        let authority = EmbeddedAuthority::at(w.path());
        authority
            .shepherd()
            .update(&place(), |r| {
                r.restart.last_self_restart = Some("2026-11-19T09:40:00Z".into())
            })
            .unwrap();
        let failing = FailsFrom {
            record: authority.shepherd(),
            writes: AtomicU32::new(0),
            nth: 1,
        };

        let e = w
            .arm_at_stop_on(&failing, ARMED, on(), |_| unreachable!())
            .unwrap_err();

        assert!(format!("{e:#}").contains("disk full"), "{e:#}");
        assert!(w.notified.borrow().is_empty());
        assert_eq!(w.herdr.label(PANE), None);
    }

    const NO_SPAWN: &str = "its waiter couldn't start: no spawn here";

    #[test]
    fn a_failed_start_whose_record_isnt_written_still_gives_up_on_the_label() {
        let w = World::new();
        w.spawn_fails.set(true);
        let authority = EmbeddedAuthority::at(w.path());
        // The arming passes; the give-up's write fails.
        let failing = FailsFrom {
            record: authority.shepherd(),
            writes: AtomicU32::new(0),
            nth: 2,
        };

        let e = w
            .arm_at_stop_on(&failing, ARMED, on(), |waiter| w.start(waiter))
            .unwrap_err();

        let e = format!("{e:#}");
        assert!(
            e.contains("disk full") && e.contains("no spawn here"),
            "{e}"
        );
        assert_eq!(
            w.herdr.label(PANE),
            Some(format!("shepherd: self-restart gave up: {NO_SPAWN}"))
        );
        assert!(w.notified.borrow().is_empty());
    }

    #[test]
    fn a_waiter_that_fails_to_start_at_a_stop_gives_up_on_the_label() {
        let w = World::new();
        w.spawn_fails.set(true);

        let label = w.arm_at_stop_with(on());

        assert_eq!(
            label,
            Some(format!("shepherd: self-restart gave up: {NO_SPAWN}"))
        );
        assert_eq!(
            *w.notified.borrow(),
            [format!("self-restart gave up: {NO_SPAWN}")]
        );
        assert_eq!(w.saved()["self_restart"]["state"], "gave_up");
        assert_eq!(w.arm_at_stop_with(on()), None);
    }

    #[test]
    fn a_waiter_that_fails_to_start_on_restart_self_errs_and_gives_up_on_the_label() {
        let w = World::new();
        w.spawn_fails.set(true);

        let e = w.arm_at(ARMED, on()).unwrap_err();

        assert_eq!(
            format!("{e:#}"),
            format!("self-restart gave up: {NO_SPAWN}")
        );
        assert_eq!(w.saved()["self_restart"]["state"], "gave_up");
        assert_eq!(
            w.herdr.label(PANE),
            Some(format!("shepherd: self-restart gave up: {NO_SPAWN}"))
        );
        assert_eq!(
            *w.notified.borrow(),
            [format!("self-restart gave up: {NO_SPAWN}")]
        );
    }

    #[test]
    fn a_waiter_that_gives_up_on_its_first_check_keeps_its_label_over_the_arming_one() {
        let w = World::new();
        w.alive.set(false);
        let authority = EmbeddedAuthority::at(w.path());

        let label = w
            .arm_at_stop_on(authority.shepherd(), ARMED, on(), |waiter| {
                w.claims.borrow_mut().push(waiter);
                w.wait(|_| {});
                Ok(())
            })
            .unwrap();

        assert_eq!(
            label.as_deref(),
            Some("shepherd: self-restart gave up: its Claude (pid 30) exited")
        );
    }

    #[test]
    fn a_stop_within_30_minutes_of_the_last_self_restart_refuses_and_notifies() {
        let w = World::new();
        EmbeddedAuthority::at(w.path())
            .shepherd()
            .update(&place(), |r| {
                r.restart.last_self_restart = Some("2026-11-19T09:40:00Z".into())
            })
            .unwrap();

        let label = w.arm_at_stop_with(on()).unwrap();

        assert!(label.contains("09:40:00"), "{label}");
        assert!(label.ends_with(ASK_TO_RE_ARM), "{label}");
        assert_eq!(w.notified.borrow().len(), 1);
        assert_eq!(w.saved()["self_restart"]["state"], "gave_up");
    }

    #[test]
    fn a_2_minute_window_restarts_at_2_minutes_and_not_at_1() {
        let w = World::new();
        w.quiet.set(minutes(2));
        let message = w.arm_with(Switches {
            quiet: minutes(2),
            ..on()
        });
        assert!(message.contains("for 2 minutes"), "{message}");
        w.stop(at(ARMED), 0);

        let mut sent_at = None;
        let waited = w.wait(|now| {
            if sent_at.is_none() && !w.herdr.prompts().is_empty() {
                sent_at = Some(now);
            }
            w.resume_on_clear();
        });

        assert_eq!(waited, Waited::Restarted);
        let sent_at = sent_at.unwrap();
        assert!(sent_at >= at(ARMED) + minutes(2), "{sent_at:?}");
        assert!(sent_at <= at(ARMED) + minutes(2) + POLL, "{sent_at:?}");
    }

    #[test]
    fn a_gap_in_its_checks_starts_a_2_minute_window_again() {
        let w = World::new();
        w.quiet.set(minutes(2));
        w.arm_with(Switches {
            quiet: minutes(2),
            ..on()
        });
        w.stop(at(ARMED), 0);
        let mut sent_at = None;
        let paused = Steps {
            gap: Some((1, minutes(10))),
            ..clock_at(ARMED, |now| {
                if sent_at.is_none() && !w.herdr.prompts().is_empty() {
                    sent_at = Some(now);
                }
                w.resume_on_clear();
            })
        };

        assert_eq!(w.wait_on(paused), Waited::Restarted);

        let woke = at(ARMED) + POLL + minutes(10);
        let sent_at = sent_at.unwrap();
        assert!(sent_at >= woke + minutes(2), "{sent_at:?}");
        assert!(sent_at <= woke + minutes(2) + POLL, "{sent_at:?}");
    }

    #[test]
    fn the_resumed_session_is_told_it_restarted_itself() {
        let w = World::new();
        w.arm();
        w.stop(at(ARMED), 0);
        let told = RefCell::new(None);
        w.wait(|_| {
            let cleared = w.herdr.prompts().iter().any(|(_, t)| t == "/clear");
            if cleared && told.borrow().is_none() {
                let input = br#"{"source":"clear","session_id":"s-new"}"#;
                *told.borrow_mut() = EmbeddedAuthority::at(w.path())
                    .shepherd()
                    .session_started(&place(), input, &|s| s.into())
                    .unwrap();
            }
        });
        let told = told.into_inner().unwrap();
        assert!(told.contains("You restarted yourself"), "{told}");
    }

    #[test]
    fn with_no_resume_after_the_clear_it_sends_the_paste_line() {
        let w = World::new();
        w.arm();
        w.stop(at(ARMED), 0);

        assert_eq!(w.wait(|_| {}), Waited::Fallback);

        let handoff = w.path().join("handoffs/shepherd/handoff.md");
        let line = format!(
            "continue as the loopherd shepherd from {}",
            handoff.display()
        );
        assert_eq!(w.sent(), ["/clear".to_string(), line]);
        let saved = w.saved();
        assert_eq!(saved["self_restart"]["state"], "restarted");
        assert!(
            saved["self_restart"]["why"]
                .as_str()
                .unwrap()
                .contains("paste line")
        );
    }

    #[test]
    fn a_flat_handoff_is_the_one_the_paste_line_names() {
        let w = World::new();
        let flat = w.path().join("handoffs/shepherd.md");
        fs::rename(w.path().join("handoffs/shepherd/handoff.md"), &flat).unwrap();
        w.arm();
        w.stop(at(ARMED), 0);

        assert_eq!(w.wait(|_| {}), Waited::Fallback);

        let line = format!("continue as the loopherd shepherd from {}", flat.display());
        assert_eq!(w.sent(), ["/clear".to_string(), line]);
    }

    /// Runs the waiter while `hold` keeps one condition false until `until`,
    /// returning when `/clear` went out.
    fn cleared_at(w: &World, mut hold: impl FnMut(SystemTime, &World)) -> SystemTime {
        let mut sent_at = None;
        w.wait(|now| {
            hold(now, w);
            if sent_at.is_none() && !w.herdr.prompts().is_empty() {
                sent_at = Some(now);
            }
            w.resume_on_clear();
        });
        sent_at.expect("never cleared")
    }

    #[test]
    fn it_waits_for_a_finished_stop_since_it_armed() {
        let w = World::new();
        w.stop(at(ARMED) - Duration::from_secs(30), 0);
        w.arm();
        let late = at(ARMED) + minutes(9);

        let sent = cleared_at(&w, |now, w| {
            if now == late {
                w.stop(now, 0);
            }
        });

        assert!(sent >= late, "{sent:?}");
    }

    #[test]
    fn it_waits_out_a_stop_with_work_in_flight() {
        let w = World::new();
        w.arm();
        w.stop(at(ARMED), 1);
        let late = at(ARMED) + minutes(8);

        let sent = cleared_at(&w, |now, w| {
            if now == late {
                w.stop(now, 0);
            }
        });

        assert!(sent >= late, "{sent:?}");
    }

    #[test]
    fn it_waits_while_herdr_shows_the_pane_working() {
        let w = World::new();
        w.arm();
        w.stop(at(ARMED), 0);
        w.herdr.set_status("shepherd", AgentStatus::Working);
        let late = at(ARMED) + minutes(7);

        let sent = cleared_at(&w, |now, w| {
            if now == late {
                w.herdr.set_status("shepherd", AgentStatus::Done);
            }
        });

        assert!(sent >= late, "{sent:?}");
    }

    #[test]
    fn it_waits_while_text_is_typed_in_the_input_box() {
        let w = World::new();
        w.arm();
        w.stop(at(ARMED), 0);
        w.herdr
            .set_screen(PANE, &MAIN_VIEW.replace("❯ \n", "❯ half a thou\n"));
        let late = at(ARMED) + minutes(11);

        let sent = cleared_at(&w, |now, w| {
            if now == late {
                w.herdr.set_screen(PANE, MAIN_VIEW);
            }
        });

        assert!(sent >= late, "{sent:?}");
    }

    #[test]
    fn a_prompt_while_it_waits_cancels_it_and_tells_the_shepherd() {
        let w = World::new();
        w.arm();
        w.stop(at(ARMED), 0);
        let typed = at(ARMED) + minutes(2);
        let told = RefCell::new(None);

        let waited = w.wait(|now| {
            if now == typed {
                *told.borrow_mut() = w.prompt("wait, one more thing");
            }
        });

        assert_eq!(waited, Waited::Stopped);
        assert!(w.sent().is_empty());
        let told = told.into_inner().unwrap();
        for part in [
            "cancelled",
            "`/clear`",
            "`go`",
            "re-arm",
            "loopherd restart --self",
        ] {
            assert!(told.contains(part), "{part}: {told}");
        }
        let saved = w.saved();
        assert_eq!(saved["self_restart"]["state"], "cancelled");
        assert!(saved.get("last_self_restart").is_none(), "{saved}");
    }

    #[test]
    fn a_task_notification_doesnt_cancel_it() {
        let w = World::new();
        w.arm();
        let notification =
            "<task-notification>\n<summary>watch exited</summary>\n</task-notification>";
        assert_eq!(w.prompt(notification), None);
        assert_eq!(w.saved()["self_restart"]["state"], "pending");
    }

    #[test]
    fn a_one_line_task_notification_doesnt_cancel_it() {
        let w = World::new();
        w.arm();
        let notification = "<task-notification><summary>watch exited</summary></task-notification>";
        assert_eq!(w.prompt(notification), None);
        assert_eq!(w.saved()["self_restart"]["state"], "pending");
    }

    #[test]
    #[cfg(unix)]
    fn human_text_between_two_finished_subagents_cancels_it() {
        let w = World::new();
        w.arm();
        let done = crate::pane_label::tests::subagent_finished();
        assert!(
            w.prompt(&format!("{done}\n\nuse postgres\n\n{done}"))
                .is_some()
        );
        assert_eq!(w.saved()["self_restart"]["state"], "cancelled");
    }

    #[test]
    fn a_subagents_hand_back_doesnt_cancel_it() {
        let w = World::new();
        w.arm();
        let fixture: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/prompt-hook/subagent-handback.json"
        ))
        .unwrap();
        assert_eq!(w.prompt(fixture["prompt"].as_str().unwrap()), None);
        assert_eq!(w.saved()["self_restart"]["state"], "pending");
    }

    #[test]
    #[cfg(unix)]
    fn a_captured_hand_back_doesnt_cancel_it_but_human_text_after_it_does() {
        let w = World::new();
        w.arm();
        let handback = crate::pane_label::tests::captured_handback();
        assert_eq!(w.prompt(&handback), None);
        assert_eq!(w.saved()["self_restart"]["state"], "pending");
        let between = format!("{handback} hold on\n{handback}");
        assert!(w.prompt(&between).is_some());
        assert_eq!(w.saved()["self_restart"]["state"], "cancelled");
    }

    #[test]
    fn a_cancelled_restart_can_be_re_armed_and_doesnt_count_toward_the_guard() {
        let w = World::new();
        w.arm();
        w.prompt("hold on");
        w.claims.borrow_mut().clear();

        let again = "2026-11-19T10:04:00Z";
        w.arm_at(again, on()).unwrap();

        assert_eq!(w.saved()["self_restart"]["state"], "pending");
        assert_eq!(
            w.saved()["self_restart"]["armed"],
            "2026-11-19T10:04:00.000000000Z"
        );
        assert!(w.notified.borrow().is_empty());
    }

    #[test]
    fn a_second_arm_while_one_is_pending_names_it_and_changes_nothing() {
        let w = World::new();
        w.arm();

        let message = w.arm_at("2026-11-19T10:04:00Z", on()).unwrap();

        assert_eq!(
            message,
            format!(
                "already armed at {}; restarts after {} quiet minutes",
                ARMED,
                WARNING.as_secs() / 60
            )
        );
        assert_eq!(w.saved()["self_restart"]["state"], "pending");
        assert_eq!(
            w.saved()["self_restart"]["armed"],
            "2026-11-19T10:02:00.000000000Z"
        );
        assert!(w.notified.borrow().is_empty());
        assert_eq!(w.claims.borrow().len(), 1);
    }

    /// The deterministic guard for this race: the concurrent test in
    /// `tests/restart.rs` rarely hits it, so doesn't replace this one.
    #[test]
    fn an_arm_racing_one_that_holds_the_claim_but_has_not_recorded_names_it_once_recorded() {
        let w = World::new();
        let _other = restart::take(w.path(), context::SHEPHERD, "waiter")
            .unwrap()
            .unwrap();
        let shepherd = EmbeddedAuthority::at(w.path());
        let mut other_records = |_| {
            shepherd
                .shepherd()
                .update(&place(), |r| {
                    arm_record(r, at(ARMED)).ok();
                    r.restart.self_restart.as_mut().unwrap().waiter_started = true;
                })
                .unwrap();
        };

        let message = w
            .arm_on(
                &place(),
                &mut clock_at("2026-11-19T10:02:01Z", &mut other_records),
                on(),
            )
            .unwrap();

        assert!(
            message.starts_with(&format!("already armed at {ARMED}")),
            "{message}"
        );
        assert_eq!(
            w.saved()["self_restart"]["armed"],
            "2026-11-19T10:02:00.000000000Z"
        );
    }

    #[test]
    fn an_arm_racing_one_whose_waiter_never_starts_arms_its_own() {
        let w = World::new();
        let mut other = restart::take(w.path(), context::SHEPHERD, "waiter").unwrap();
        assert!(other.is_some());
        let shepherd = EmbeddedAuthority::at(w.path());
        shepherd
            .shepherd()
            .update(&place(), |r| arm_record(r, at(ARMED)).ok())
            .unwrap();
        let mut other_fails_to_spawn = |_| drop(other.take());

        let message = w
            .arm_on(
                &place(),
                &mut clock_at("2026-11-19T10:02:01Z", &mut other_fails_to_spawn),
                on(),
            )
            .unwrap();

        assert!(message.starts_with("Armed:"), "{message}");
        assert_eq!(w.claims.borrow().len(), 1);
        assert_eq!(w.saved()["self_restart"]["state"], "pending");
    }

    #[test]
    fn an_arm_racing_one_that_never_shows_its_waiter_started_errs() {
        let w = World::new();
        let _other = restart::take(w.path(), context::SHEPHERD, "waiter")
            .unwrap()
            .unwrap();
        let shepherd = EmbeddedAuthority::at(w.path());
        shepherd
            .shepherd()
            .update(&place(), |r| arm_record(r, at(ARMED)).ok())
            .unwrap();

        let e = w.arm_at("2026-11-19T10:02:01Z", on()).unwrap_err();

        assert!(
            format!("{e:#}").contains("hasn't started its waiter"),
            "{e:#}"
        );
    }

    #[test]
    fn a_failed_start_leaves_a_restart_armed_since_pending() {
        let w = World::new();
        let authority = EmbeddedAuthority::at(w.path());

        w.arm_at_stop_on(authority.shepherd(), ARMED, on(), |waiter| {
            drop(waiter);
            w.arm_at("2026-11-19T10:02:01Z", on())?;
            bail!("no spawn here")
        })
        .unwrap();

        assert_eq!(w.saved()["self_restart"]["state"], "pending");
        assert_eq!(w.herdr.label(PANE).as_deref(), Some(ARMED_LABEL));
        assert!(w.notified.borrow().is_empty());
    }

    /// Arms with a waiter that fails to start just as another arm takes the
    /// freed claim, which `then` is handed at each of the first arm's waits.
    fn fail_to_start_as_another_arm_claims(
        w: &World,
        mut then: impl FnMut(&mut Option<Lock>),
    ) -> String {
        let other = RefCell::new(None);
        let mut clock = clock_at(ARMED, |_| then(&mut other.borrow_mut()));
        let e = w
            .arm_spawning(&place(), &mut clock, on(), |waiter| {
                drop(waiter);
                *other.borrow_mut() = restart::take(w.path(), w.name, "waiter")?;
                assert!(other.borrow().is_some());
                bail!("no spawn here")
            })
            .unwrap_err();
        format!("{e:#}")
    }

    #[test]
    fn a_failed_start_gives_nothing_up_while_another_arm_holds_the_claim_unrecorded() {
        let w = World::new();
        let since = "2026-11-19T10:02:01Z";

        let e = fail_to_start_as_another_arm_claims(&w, |_| {
            w.authority()
                .shepherd()
                .update(&place(), |r| arm_record(r, at(since)).ok())
                .unwrap();
        });

        assert!(e.contains(NO_SPAWN) && e.contains("another"), "{e}");
        assert_eq!(w.saved()["self_restart"]["state"], "pending");
        assert_eq!(
            w.saved()["self_restart"]["armed"],
            "2026-11-19T10:02:01.000000000Z"
        );
        assert_eq!(w.herdr.label(PANE).as_deref(), Some(ARMED_LABEL));
        assert!(w.notified.borrow().is_empty());
    }

    #[test]
    fn a_failed_start_gives_nothing_up_while_the_claim_stays_anothers() {
        let w = World::new();

        let e = fail_to_start_as_another_arm_claims(&w, |_| {});

        assert!(e.contains(NO_SPAWN) && e.contains("another"), "{e}");
        assert_eq!(w.saved()["self_restart"]["state"], "pending");
        assert_eq!(w.herdr.label(PANE).as_deref(), Some(ARMED_LABEL));
        assert!(w.notified.borrow().is_empty());
    }

    #[test]
    fn a_failed_start_gives_up_once_another_arm_lets_go_of_the_claim_unarmed() {
        let w = World::new();

        let e = fail_to_start_as_another_arm_claims(&w, |other| drop(other.take()));

        assert_eq!(e, format!("self-restart gave up: {NO_SPAWN}"));
        assert_eq!(w.saved()["self_restart"]["state"], "gave_up");
        assert_eq!(
            w.herdr.label(PANE),
            Some(format!("shepherd: self-restart gave up: {NO_SPAWN}"))
        );
        assert_eq!(
            *w.notified.borrow(),
            [format!("self-restart gave up: {NO_SPAWN}")]
        );
    }

    #[test]
    fn a_waiter_its_arm_couldnt_record_as_started_is_still_named_by_later_arms() {
        let w = World::new();
        let authority = w.authority();
        // The arming passes; recording that its waiter started fails.
        let failing = FailsFrom {
            record: authority.shepherd(),
            writes: AtomicU32::new(0),
            nth: 2,
        };
        w.arm_at_stop_on(&failing, ARMED, on(), |waiter| w.start(waiter))
            .unwrap();
        assert_eq!(w.saved()["self_restart"]["waiter_started"], Value::Null);
        let mut again = None;

        let waited = w.wait(|now| {
            let now = humantime::format_rfc3339(now).to_string();
            again.get_or_insert_with(|| w.arm_at(&now, on()));
            w.prompt("stop");
        });

        assert_eq!(waited, Waited::Stopped);
        let again = again.unwrap().unwrap();
        assert!(
            again.starts_with(&format!("already armed at {ARMED}")),
            "{again}"
        );
    }

    #[test]
    fn a_waiter_that_cant_be_recorded_as_started_gives_up() {
        let w = World::new();
        let authority = w.authority();
        let failing = FailsFrom {
            record: authority.shepherd(),
            writes: AtomicU32::new(0),
            nth: 2,
        };
        w.arm_at_stop_on(&failing, ARMED, on(), |waiter| w.start(waiter))
            .unwrap();
        let mut clock = clock_at(ARMED, |_| panic!("waited on, unrecorded"));

        let e = w
            .with_waiter_on(&failing, |waiter, notify| wait(waiter, &mut clock, notify))
            .unwrap_err();

        assert!(format!("{e:#}").contains("disk full"), "{e:#}");
        let told = w.notified.borrow();
        assert_eq!(told.len(), 1);
        assert!(told[0].starts_with("self-restart gave up:"), "{told:?}");
        assert_eq!(w.herdr.label(PANE), Some(format!("shepherd: {}", told[0])));
        assert!(w.sent().is_empty());
    }

    #[test]
    fn a_pending_attempt_whose_waiter_is_gone_arms_afresh() {
        let w = World::new();
        w.arm();
        w.claims.borrow_mut().clear();

        let again = "2026-11-19T10:04:00Z";
        let message = w.arm_at(again, on()).unwrap();

        assert!(message.starts_with("Armed:"), "{message}");

        assert_eq!(
            w.saved()["self_restart"]["armed"],
            "2026-11-19T10:04:00.000000000Z"
        );
    }

    #[test]
    fn a_second_arm_is_refused_while_a_cancelled_waiter_holds_the_claim() {
        let w = World::new();
        w.arm();
        w.prompt("hold on");
        let e = w.arm_at(ARMED, on()).err().unwrap();
        assert!(format!("{e:#}").contains("already waiting"), "{e:#}");
    }

    #[test]
    fn arming_is_refused_with_the_reason_and_nothing_pending() {
        let off = Switches {
            enabled: false,
            ..on()
        };
        let no_hook = Switches {
            prompt_hook: false,
            ..on()
        };
        for (switches, why) in [
            (off, "self_restart is off"),
            (no_hook, "UserPromptSubmit hook isn't installed"),
        ] {
            let w = World::new();
            let e = w.arm_at(ARMED, switches).err().unwrap();
            let e = format!("{e:#}");
            assert!(e.contains(why), "{e}");
            assert!(e.contains("`/clear` and `go`"), "{e}");
            assert!(w.saved().get("self_restart").is_none());
        }

        let w = World::new();
        fs::remove_file(w.path().join("handoffs/shepherd/handoff.md")).unwrap();
        let e = w.arm_at(ARMED, on()).err().unwrap();
        assert!(format!("{e:#}").contains("no handoff was written"), "{e:#}");
        assert!(w.saved().get("self_restart").is_none());

        let w = World::new();
        let handoff = w.path().join("handoffs/shepherd/handoff.md");
        let prev = w.path().join("handoffs/shepherd/prev.md");
        w.skip_handoff_for(&prev);
        let e = format!("{:#}", w.arm_at(ARMED, on()).err().unwrap());
        assert!(
            e.starts_with(&format!(
                "shepherd's handoff {} is older than {}, which it resumed from; rewrite the handoff first",
                handoff.display(),
                prev.display()
            )),
            "{e}"
        );
        assert!(w.saved().get("self_restart").is_none());

        let w = World::new();
        let elsewhere = Place {
            pane: "w1:p2".into(),
            ..place()
        };
        let e = w
            .arm_on(&elsewhere, &mut clock_at(ARMED, |_| {}), on())
            .unwrap_err();
        assert!(format!("{e:#}").contains("no handoff of yours"), "{e:#}");
    }

    #[test]
    fn arming_within_30_minutes_of_the_last_self_restart_is_refused_and_notified() {
        let w = World::new();
        EmbeddedAuthority::at(w.path())
            .shepherd()
            .update(&place(), |r| {
                r.restart.last_self_restart = Some("2026-11-19T09:40:00Z".into())
            })
            .unwrap();

        let e = w.arm_at(ARMED, on()).err().unwrap();

        assert!(format!("{e:#}").contains("09:40:00"), "{e:#}");
        assert_eq!(w.notified.borrow().len(), 1);
        assert!(w.notified.borrow()[0].starts_with("self-restart refused: "));
        assert!(w.saved().get("self_restart").is_none());

        w.arm_at("2026-11-19T10:10:01Z", on()).unwrap();
    }

    #[test]
    fn the_last_self_restart_carries_into_the_next_handoff_record() {
        let w = World::new();
        w.arm();
        w.stop(at(ARMED), 0);
        w.wait(|_| w.resume_on_clear());
        let last = w.saved()["last_self_restart"].clone();

        EmbeddedAuthority::at(w.path())
            .shepherd()
            .record(&place(), None, "s-new", at("2026-11-19T10:20:00Z"))
            .unwrap();

        assert_eq!(w.saved()["last_self_restart"], last);
        assert!(w.saved().get("self_restart").is_none());
    }

    fn assert_gave_up(w: &World, waited: Waited, why: &str) {
        let Waited::GaveUp(said) = waited else {
            panic!("{waited:?}");
        };
        assert!(said.contains(why), "{said}");
        assert!(w.sent().is_empty(), "{:?}", w.sent());
        let saved = w.saved();
        assert_eq!(saved["self_restart"]["state"], "gave_up");
        assert_eq!(saved["self_restart"]["why"], said.as_str());
        assert_eq!(
            *w.notified.borrow(),
            [format!("self-restart gave up: {said}")]
        );
        assert_eq!(
            w.herdr.label(PANE),
            Some(format!("shepherd: self-restart gave up: {said}"))
        );
        assert!(w.path().join("handoffs/shepherd/handoff.md").is_file());
    }

    #[test]
    fn it_gives_up_after_30_minutes_naming_what_it_waited_on() {
        let w = World::new();
        w.arm();
        w.stop(at(ARMED), 1);

        let waited = w.wait(|_| {});

        assert_gave_up(
            &w,
            waited,
            "waited 30 minutes: its last stop reads `paused: 1 shell`",
        );
    }

    #[test]
    fn it_gives_up_when_the_pane_or_its_claude_is_gone() {
        let w = World::new();
        w.arm();
        w.stop(at(ARMED), 0);
        let waited = w.wait(|_| w.herdr.remove_agent("shepherd"));
        assert_gave_up(&w, waited, "no agent runs in pane w1:p1");

        let w = World::new();
        w.arm();
        let waited = w.wait(|_| w.alive.set(false));
        assert_gave_up(&w, waited, "its Claude (pid 30) exited");
    }

    #[test]
    fn it_gives_up_when_sending_fails() {
        let mut w = World::new();
        w.herdr.fail_prompt = true;
        w.arm();
        w.stop(at(ARMED), 0);

        let waited = w.wait(|_| {});

        let Waited::GaveUp(why) = waited else {
            panic!("{waited:?}");
        };
        assert!(why.contains("prompt refused"), "{why}");
        assert_eq!(w.saved()["self_restart"]["state"], "gave_up");
        assert!(w.saved().get("last_self_restart").is_none());
        w.claims.borrow_mut().clear();
        w.arm_at("2026-11-19T10:10:00Z", on()).unwrap();
    }

    #[test]
    fn a_label_it_gave_up_with_clears_on_the_humans_next_prompt() {
        let w = World::new();
        w.arm();
        w.wait(|_| w.alive.set(false));
        assert!(w.herdr.label(PANE).is_some());

        let input = br#"{"prompt":"ok, I'll do it"}"#;
        pane_label::prompted(
            &w.herdr,
            &FileMailboxes::at(&w.path().join("reports")),
            PANE,
            input,
        )
        .unwrap();

        assert_eq!(w.herdr.label(PANE), None);
    }

    #[test]
    fn a_resume_by_hand_while_it_waits_ends_it_quietly() {
        let w = World::new();
        w.arm();
        let waited = w.wait(|_| {
            let input = br#"{"source":"clear","session_id":"s-new"}"#;
            EmbeddedAuthority::at(w.path())
                .shepherd()
                .session_started(&place(), input, &|s| s.into())
                .unwrap();
        });
        assert_eq!(waited, Waited::Stopped);
        assert!(w.sent().is_empty());
        assert!(w.notified.borrow().is_empty());
    }

    #[test]
    fn it_waits_while_the_pane_shows_a_subagents_view() {
        use crate::subagent_view::screens::SUBAGENT_PICKER;
        let w = World::new();
        w.arm();
        w.stop(at(ARMED), 0);
        w.herdr.set_screen(PANE, SUBAGENT_PICKER);
        let late = at(ARMED) + minutes(12);

        let sent = cleared_at(&w, |now, w| {
            if now == late {
                w.herdr.set_screen(PANE, MAIN_VIEW);
            }
        });

        assert!(sent >= late, "{sent:?}");
    }

    #[test]
    fn it_sends_no_go_into_text_the_human_typed_after_the_clear() {
        let w = World::new();
        w.arm();
        w.stop(at(ARMED), 0);
        w.herdr
            .set_screen_on_prompt(PANE, &MAIN_VIEW.replace("❯ \n", "❯ what happ\n"));

        let waited = w.wait(|_| w.resume_on_clear());

        assert_eq!(waited, Waited::Restarted);
        assert_eq!(w.sent(), ["/clear"]);
        let why = w.saved()["self_restart"]["why"].clone();
        assert!(why.as_str().unwrap().contains("typing"), "{why}");
    }

    #[test]
    fn a_prompt_with_no_waiter_running_gives_up_and_says_so() {
        let w = World::new();
        w.arm();
        w.claims.borrow_mut().clear();

        let told = w.prompt("hello").unwrap();

        assert!(told.contains("waiter wasn't running"), "{told}");
        assert!(told.contains("loopherd restart --self"), "{told}");
        let saved = w.saved();
        assert_eq!(saved["self_restart"]["state"], "gave_up");
        assert_eq!(saved["self_restart"]["why"], "its waiter wasn't running");
        assert_eq!(
            *w.notified.borrow(),
            ["self-restart gave up: its waiter wasn't running"]
        );
    }

    #[test]
    fn a_waiter_that_wakes_past_its_30_minutes_gives_up_instead_of_clearing() {
        let w = World::new();
        w.arm();
        w.stop(at(ARMED), 0);
        let slept = Steps {
            gap: Some((1, Duration::from_secs(8 * 60 * 60))),
            ..clock_at(ARMED, |_| {})
        };

        let waited = w.wait_on(slept);

        assert_gave_up(&w, waited, "waited 30 minutes: the human's 5 minutes");
    }

    #[test]
    fn a_pause_in_its_checks_starts_the_humans_5_minutes_again() {
        let w = World::new();
        w.arm();
        w.stop(at(ARMED), 0);
        let mut sent_at = None;
        let paused = Steps {
            gap: Some((1, minutes(10))),
            ..clock_at(ARMED, |now| {
                if sent_at.is_none() && !w.herdr.prompts().is_empty() {
                    sent_at = Some(now);
                }
                w.resume_on_clear();
            })
        };

        assert_eq!(w.wait_on(paused), Waited::Restarted);

        let woke = at(ARMED) + POLL + minutes(10);
        assert!(sent_at.unwrap() >= woke + WARNING, "{sent_at:?}");
    }

    #[test]
    fn a_suspend_during_the_check_that_passes_starts_the_humans_5_minutes_again() {
        let w = World::new();
        w.arm();
        w.stop(at(ARMED), 0);
        let holds = at(ARMED) + WARNING;
        let mut sent_at = None;

        let waited = w.wait(|now| {
            if now == holds {
                w.suspend_in_check.set(Some(minutes(10)));
            }
            if sent_at.is_none() && !w.herdr.prompts().is_empty() {
                sent_at = Some(now);
            }
            w.resume_on_clear();
        });

        assert_eq!(waited, Waited::Restarted);
        let woke = holds + minutes(10);
        assert!(sent_at.unwrap() >= woke + WARNING, "{sent_at:?}");
    }

    #[test]
    fn a_suspend_past_its_30_minutes_during_the_check_that_passes_gives_up() {
        let w = World::new();
        w.arm();
        w.stop(at(ARMED), 0);
        let holds = at(ARMED) + WARNING;

        let waited = w.wait(|now| {
            if now == holds {
                w.suspend_in_check
                    .set(Some(Duration::from_secs(8 * 60 * 60)));
            }
        });

        assert_gave_up(&w, waited, "waited 30 minutes: the human's 5 minutes");
    }

    #[test]
    fn a_check_that_passes_only_as_its_30_minutes_run_out_gives_up() {
        let w = World::new();
        w.arm();
        w.stop(at(ARMED), 1);
        let last_poll = at(ARMED) + TIMEOUT - POLL;

        let waited = w.wait(|now| {
            if now == last_poll {
                w.stop(now, 0);
                w.suspend_in_check.set(Some(Duration::from_secs(20)));
            }
        });

        assert_gave_up(
            &w,
            waited,
            "waited 30 minutes: its conditions held only after that",
        );
    }

    #[test]
    fn a_wait_refused_its_claim_leaves_a_running_waiters_restart_pending() {
        let w = World::new();
        w.arm();

        w.with_waiter(|waiter, notify| refused(waiter, "no claim", notify).unwrap());

        assert_eq!(w.saved()["self_restart"]["state"], "pending");
        assert_eq!(w.herdr.label(PANE).as_deref(), Some(ARMED_LABEL));
        assert_eq!(
            *w.notified.borrow(),
            ["a self-restart waiter was refused: no claim; the one already waiting carries on"]
        );
    }

    #[test]
    fn a_wait_refused_its_claim_gives_up_when_no_waiter_runs() {
        let w = World::new();
        w.arm();
        w.claims.borrow_mut().clear();

        w.with_waiter(|waiter, notify| refused(waiter, "no claim", notify).unwrap());

        assert_gave_up(&w, Waited::GaveUp("no claim".into()), "no claim");
    }

    #[test]
    fn a_wait_refused_its_claim_holds_it_while_it_gives_up() {
        let w = World::new();
        w.arm();
        w.claims.borrow_mut().clear();
        let mut free_while_giving_up = None;

        w.with_waiter(|waiter, _| {
            let mut notify = |_: &str| {
                let claim = restart::take(w.path(), context::SHEPHERD, "waiter").unwrap();
                free_while_giving_up = Some(claim.is_some());
            };
            refused(waiter, "no claim", &mut notify).unwrap()
        });

        assert_eq!(free_while_giving_up, Some(false));
    }

    #[test]
    fn a_wait_refused_its_claim_gives_up_when_the_claim_cant_be_read() {
        let w = World::new();
        w.arm();
        w.claims.borrow_mut().clear();
        fs::remove_dir_all(w.path().join("restarts")).unwrap();
        fs::write(w.path().join("restarts"), "").unwrap();

        w.with_waiter(|waiter, notify| refused(waiter, "no claim", notify).unwrap());

        assert_gave_up(&w, Waited::GaveUp("no claim".into()), "no claim");
    }

    #[test]
    fn turning_the_switch_off_stops_a_waiting_restart_and_clears_its_label() {
        let w = World::new();
        w.arm();
        assert_eq!(w.herdr.label(PANE).as_deref(), Some(ARMED_LABEL));
        w.stop(at(ARMED), 0);
        let off = at(ARMED) + minutes(1);

        let waited = w.wait(|now| {
            if now >= off {
                w.enabled.set(false);
            }
        });

        assert_eq!(waited, Waited::Stopped);
        assert!(w.sent().is_empty());
        let saved = w.saved();
        assert_eq!(saved["self_restart"]["state"], "cancelled");
        assert_eq!(
            saved["self_restart"]["why"],
            "[shepherd] self_restart was turned off"
        );
        assert!(w.notified.borrow().is_empty());
        assert_eq!(w.herdr.label(PANE), None);
    }

    #[test]
    fn typing_after_a_clear_no_resume_followed_gives_up_naming_the_paste_line() {
        let w = World::new();
        w.arm();
        w.stop(at(ARMED), 0);
        w.herdr
            .set_screen_on_prompt(PANE, &MAIN_VIEW.replace("❯ \n", "❯ what happ\n"));

        let waited = w.wait(|_| {});

        let Waited::GaveUp(why) = waited else {
            panic!("{waited:?}");
        };
        assert!(
            why.contains("continue as the loopherd shepherd from"),
            "{why}"
        );
        assert_eq!(w.sent(), ["/clear"]);
        assert_eq!(w.saved()["self_restart"]["state"], "gave_up");
        assert!(w.saved()["last_self_restart"].is_string());
        assert_eq!(
            *w.notified.borrow(),
            [format!("self-restart gave up: {why}")]
        );
    }
}
