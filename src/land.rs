//! `loopherd land <pr> <sha>` (D270): a detached waiter, started by a lead's
//! broker, that waits for every check reported on the PR's head, gates the
//! head through the broker's Gate lane, then merges pinned to it by the
//! herd's method, or with `[lead] merge` off asks the human to. It wakes the lead with a `land`
//! report when the land needs it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::broker::{Client, Declined, Op};
use crate::herd::Paths;
use crate::ledger::{AgentRecord, Ledger};
use crate::lock::Lock;
use crate::report::{Body, Entry, Kind, Mailboxes};
use crate::watch::Clock;

/// How often the waiter asks GitHub, and asks again after a broker it can't reach.
const POLL: Duration = Duration::from_secs(30);
/// How long the waiter waits on checks, or on a broker to take its gate or question.
const GIVE_UP_AFTER: Duration = Duration::from_secs(6 * 60 * 60);
/// GitHub reads failing in a row before the waiter gives up on the land.
const UNREAD_LIMIT: u32 = 10;
const GH_TIMEOUT: Duration = Duration::from_secs(120);

/// The mailbox a lead's land waiters write to and its watch reads. No
/// member is named so, as a name holds no `+`.
pub fn mailbox(lead: &str) -> String {
    format!("land+{lead}")
}

/// The lead whose [`mailbox`] is `name`, if it is one.
pub fn lead_of_mailbox(name: &str) -> Option<&str> {
    name.strip_prefix("land+")
}

#[cfg(unix)]
fn claim_path(state: &Path, lead: &str, pr: u64) -> PathBuf {
    state.join("lands").join(lead).join(format!("{pr}.lock"))
}

#[cfg(windows)]
pub fn claim(_: &Path, _: &str, _: u64) -> Result<Lock> {
    bail!("refused: land's waiter runs on Linux and macOS only; merge with gh pr merge")
}

/// Takes the claim one land of `pr` holds while it runs, refusing while another holds it.
#[cfg(unix)]
pub fn claim(state: &Path, lead: &str, pr: u64) -> Result<Lock> {
    let path = claim_path(state, lead, pr);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    let file = crate::lock::open(&path).with_context(|| format!("open {}", path.display()))?;
    match Lock::try_take(file).with_context(|| format!("lock {}", path.display()))? {
        Some(lock) => Ok(lock),
        None => bail!(
            "refused: a land of PR {pr} already runs; it reports when it needs you, \
             as it does once it sees a new head: land a new head after that report"
        ),
    }
}

#[cfg(windows)]
pub fn adopt_claim(_: &Path, _: &str, _: u64, _: i32) -> Result<Lock> {
    Err(crate::platform::unsupported("land's waiter").into())
}

/// Takes over the claim for `pr` that the broker passed down as `fd`,
/// refusing any descriptor that isn't that held lock file.
#[cfg(unix)]
pub fn adopt_claim(state: &Path, lead: &str, pr: u64, fd: std::os::fd::RawFd) -> Result<Lock> {
    use std::os::fd::FromRawFd;
    use std::os::unix::fs::MetadataExt;
    let not_held =
        || anyhow::anyhow!("this process doesn't hold the claim on {lead}'s land of PR {pr}");
    // SAFETY: fstat only reads the descriptor's metadata; a closed one fails.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut stat) } != 0 {
        return Err(not_held());
    }
    let lock = std::fs::metadata(claim_path(state, lead, pr)).map_err(|_| not_held())?;
    #[allow(clippy::unnecessary_cast)] // st_dev is i32 on macOS
    if (lock.dev(), lock.ino()) != (stat.st_dev as u64, stat.st_ino) {
        return Err(not_held());
    }
    // SAFETY: fstat showed `fd` open, and nothing else in this process owns it.
    let file = unsafe { std::fs::File::from_raw_fd(fd) };
    let claim = Lock::try_take(file)?.ok_or_else(not_held)?;
    // SAFETY: fcntl only sets close-on-exec on a descriptor `claim` owns.
    unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    Ok(claim)
}

/// A PR as GitHub reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
    pub state: PrState,
    pub head: String,
    pub head_branch: String,
    pub base: String,
    pub conflicting: bool,
    /// From a fork, whose branch name says nothing of which member pushed it.
    pub cross_repository: bool,
    pub checks: Vec<Check>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrState {
    Open,
    Merged,
    Closed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub name: String,
    pub state: CheckState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckState {
    Pending,
    Passed,
    /// Its conclusion, as GitHub spells it.
    Failed(String),
}

/// The workflow runs on a commit.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Runs {
    /// A run yet to finish may still add checks: a job waiting on another
    /// reports none until it starts.
    pub unfinished: bool,
    /// Each workflow whose newest run of some event failed, as `workflow (conclusion)`. A
    /// run that failed before starting a job, say on a broken workflow file,
    /// adds no check to the rollup.
    pub failed: Vec<String>,
    /// Each workflow whose newest run of some event was cancelled, as `workflow (cancelled)`.
    pub cancelled: Vec<String>,
}

pub trait Github {
    fn view(&self, pr: u64) -> Result<View>;
    fn runs(&self, sha: &str) -> Result<Runs>;
    /// The commit `branch` is at now.
    fn tip(&self, branch: &str) -> Result<String>;
    /// Merges `pr` pinned to `sha`, by [`Herd::merge_method`]'s `method`.
    fn merge(&self, pr: u64, sha: &str, method: &str) -> Result<()>;
}

/// What holds for every member on a PR's branch, so no other host's record
/// lifts a member's gate (D478).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Owner {
    /// An attended grill's PR runs no gate (D250). A retired member counts
    /// until it is released: its PR may still be open.
    pub attended: bool,
    /// Its template's `merged` check wakes the lead once the PR merges. Only
    /// unretired members count, as a watch runs no other's check.
    pub merged_check: bool,
}

#[derive(Debug)]
pub enum Gated {
    /// With the base commit the gate merged with.
    Passed {
        base: String,
    },
    /// Passed, but its answer, held here, names no base commit.
    PassedBaseless(String),
    Failed(String),
    /// The broker refused the gate.
    Unrun(String),
    /// The gate started but erred, or was given up, before it decided.
    Interrupted(String),
}

/// The lead's side of a land. `gate` and `ask` err only when no broker
/// took the request, which the waiter retries.
pub trait Herd {
    fn retired(&self) -> bool;
    /// `[lead] merge`, else `[lead_defaults]`; off when unreadable.
    fn merges(&self) -> bool;
    /// The `gh pr merge` flag for the method the herd's repo takes.
    fn merge_method(&self) -> &'static str;
    /// Whether the herd sets a `[lead] gate`.
    fn gates(&self) -> bool;
    /// How many times a land gates again when its base's tip moved while
    /// its gate ran; 0 skips the tip check.
    fn regate_rounds(&self) -> u32;
    fn owner(&self, branch: &str) -> Option<Owner>;
    /// Why another machine's lead lands `branch`, whose member that lead's
    /// feed reaps; `None` when this one does.
    fn landed_elsewhere(&self, branch: &str) -> Result<Option<String>>;
    /// Asks the human to merge `pr` at `sha`, with the merge line in the form
    /// `init` writes into the lead's prompt.
    fn merge_ask(&self, pr: u64, sha: &str) -> String;
    fn gate(&mut self, sha: &str, base: &str) -> Result<Gated>;
    /// Files a question for the human, as the lead's own.
    fn ask(&mut self, text: &str) -> Result<()>;
    /// Files a `land` report that wakes the lead.
    fn wake(&mut self, text: &str);
}

#[derive(Debug, PartialEq, Eq)]
pub enum Ending {
    Merged,
    Asked,
    /// The lead was woken with this, and nothing merged.
    Woke(String),
    /// The lead retired, or the PR merged by other means.
    Stopped,
}

/// Lands `pr` at `sha`: see the module's doc.
pub fn land(
    pr: u64,
    sha: &str,
    github: &dyn Github,
    herd: &mut dyn Herd,
    clock: &mut dyn Clock,
) -> Ending {
    let short = &sha[..sha.len().min(12)];
    let wake = |herd: &mut dyn Herd, why: String| {
        let text = format!("PR {pr} at {short}: {why}; not merged");
        herd.wake(&text);
        Ending::Woke(text)
    };
    let view = match ready(pr, sha, github, herd, clock) {
        Ok(view) => view,
        Err(Waited::Stopped) => return Ending::Stopped,
        Err(Waited::Woken(why)) => return wake(herd, why),
    };
    if !view.cross_repository {
        match herd.landed_elsewhere(&view.head_branch) {
            Ok(None) => {}
            Ok(Some(why)) => return wake(herd, why),
            Err(e) => {
                return wake(herd, format!("which machine lands it can't be read: {e:#}"));
            }
        }
    }
    let owner = match view.cross_repository {
        true => None,
        false => herd.owner(&view.head_branch),
    };
    let attended = owner.is_some_and(|o| o.attended);
    if !attended && !herd.gates() {
        return wake(
            herd,
            "its checks passed, but the herd sets no [lead] gate, so land ran none; \
             gate it as before"
                .into(),
        );
    }
    let gated = match attended {
        true => "its checks",
        false => "its checks and gate",
    };
    match gated_on_the_tip(pr, sha, &view.base, attended, github, herd, clock) {
        Ok(()) => {}
        Err(Waited::Stopped) => return Ending::Stopped,
        Err(Waited::Woken(why)) => return wake(herd, why),
    }
    if herd.retired() {
        return Ending::Stopped;
    }
    if !herd.merges() {
        let text = format!(
            "PR {pr} passed {gated} at {sha}; {}",
            herd.merge_ask(pr, sha)
        );
        return match retried(herd, clock, |h| h.ask(&text)) {
            Retried::Done(()) => Ending::Asked,
            Retried::Stopped => Ending::Stopped,
            Retried::GaveUp(e) => wake(herd, format!("no broker took its merge question: {e:#}")),
        };
    }
    if let Err(e) = github.merge(pr, sha, herd.merge_method()) {
        return wake(herd, format!("the merge failed: {e:#}"));
    }
    if !owner.is_some_and(|o| o.merged_check) {
        herd.wake(&format!("PR {pr} merged at {short}, after {gated} passed"));
    }
    Ending::Merged
}

enum Waited {
    Stopped,
    Woken(String),
}

/// Gates `sha` on `base` until the commit a passing gate merged with is
/// still the base's tip, gating again at most [`Herd::regate_rounds`] times;
/// an attended PR runs no gate, only the re-read.
fn gated_on_the_tip(
    pr: u64,
    sha: &str,
    base: &str,
    attended: bool,
    github: &dyn Github,
    herd: &mut dyn Herd,
    clock: &mut dyn Clock,
) -> Result<(), Waited> {
    if attended {
        return still_ready(pr, sha, base, None, github, herd, clock).map(drop);
    }
    let rounds = herd.regate_rounds();
    let mut regates = 0;
    loop {
        let tested = gate(sha, base, herd, clock)?;
        let checked = (rounds > 0).then_some(tested.as_str());
        let Some(tip) = still_ready(pr, sha, base, checked, github, herd, clock)? else {
            return Ok(());
        };
        if regates == rounds {
            return Err(Waited::Woken(format!(
                "its base moved from {tested} to {tip} while its gate ran; gate it again"
            )));
        }
        regates += 1;
    }
}

/// The base commit `sha`'s gate merged with, once a broker took it and it passed.
fn gate(
    sha: &str,
    base: &str,
    herd: &mut dyn Herd,
    clock: &mut dyn Clock,
) -> Result<String, Waited> {
    match retried(herd, clock, |h| h.gate(sha, base)) {
        Retried::Done(Gated::Passed { base }) => Ok(base),
        Retried::Done(Gated::PassedBaseless(out)) => Err(Waited::Woken(format!(
            "its gate passed without naming the base it merged with: {out}"
        ))),
        Retried::Done(Gated::Failed(out)) => Err(Waited::Woken(format!("its gate failed: {out}"))),
        Retried::Done(Gated::Unrun(why)) => {
            Err(Waited::Woken(format!("its gate didn't run: {why}")))
        }
        Retried::Done(Gated::Interrupted(why)) => Err(Waited::Woken(format!(
            "its gate was interrupted before it decided: {why}"
        ))),
        Retried::Stopped => Err(Waited::Stopped),
        Retried::GaveUp(e) => Err(Waited::Woken(format!("no broker took its gate: {e:#}"))),
    }
}

/// The re-read after the gate: a check that failed or went pending, or a
/// head or base that moved, while it ran blocks the merge. Given the
/// `gated` base commit, a base tip that moved from it is returned.
fn still_ready(
    pr: u64,
    sha: &str,
    base: &str,
    gated: Option<&str>,
    github: &dyn Github,
    herd: &dyn Herd,
    clock: &mut dyn Clock,
) -> Result<Option<String>, Waited> {
    let mut unread = 0;
    loop {
        if herd.retired() {
            return Err(Waited::Stopped);
        }
        match read(pr, sha, github) {
            Err(e) => {
                unread += 1;
                if unread >= UNREAD_LIMIT {
                    return Err(Waited::Woken(format!("GitHub can't be read: {e:#}")));
                }
                clock.sleep(POLL);
            }
            Ok(Read::Ready(view)) if view.base != base => {
                return Err(Waited::Woken(format!(
                    "its base changed from {base} to {} while its gate ran",
                    view.base
                )));
            }
            Ok(Read::Ready(_)) => {
                let Some(gated) = gated else { return Ok(None) };
                match github.tip(base) {
                    Ok(tip) if tip.eq_ignore_ascii_case(gated) => return Ok(None),
                    Ok(tip) => return Ok(Some(tip)),
                    Err(e) => {
                        unread += 1;
                        if unread >= UNREAD_LIMIT {
                            return Err(Waited::Woken(format!(
                                "its base's tip can't be read: {e:#}"
                            )));
                        }
                        clock.sleep(POLL);
                    }
                }
            }
            Ok(Read::Pending) => {
                return Err(Waited::Woken(
                    "its checks went pending again while its gate ran".into(),
                ));
            }
            Ok(Read::Over(waited)) => return Err(waited),
        }
    }
}

/// The PR's view once every check on `sha` passed and no workflow run on it is unfinished.
fn ready(
    pr: u64,
    sha: &str,
    github: &dyn Github,
    herd: &dyn Herd,
    clock: &mut dyn Clock,
) -> Result<View, Waited> {
    let mut unread = 0;
    loop {
        if herd.retired() {
            return Err(Waited::Stopped);
        }
        match read(pr, sha, github) {
            Err(e) => {
                unread += 1;
                if unread >= UNREAD_LIMIT {
                    return Err(Waited::Woken(format!("GitHub can't be read: {e:#}")));
                }
            }
            Ok(Read::Ready(view)) => return Ok(view),
            Ok(Read::Over(waited)) => return Err(waited),
            Ok(Read::Pending) => unread = 0,
        }
        if clock.elapsed() >= GIVE_UP_AFTER {
            let waited = humantime::format_duration(GIVE_UP_AFTER);
            return Err(Waited::Woken(format!(
                "its checks hadn't finished after {waited}"
            )));
        }
        clock.sleep(POLL);
    }
}

enum Read {
    Ready(View),
    Pending,
    Over(Waited),
}

fn read(pr: u64, sha: &str, github: &dyn Github) -> Result<Read> {
    let view = github.view(pr)?;
    match view.state {
        PrState::Merged => return Ok(Read::Over(Waited::Stopped)),
        PrState::Closed => return Ok(Read::Over(Waited::Woken("it was closed".into()))),
        PrState::Open => {}
    }
    if !view.head.eq_ignore_ascii_case(sha) {
        let moved = format!("its head moved to {}", view.head);
        return Ok(Read::Over(Waited::Woken(moved)));
    }
    if view.conflicting {
        let why = format!("it conflicts with {}", view.base);
        return Ok(Read::Over(Waited::Woken(why)));
    }
    let failed: Vec<String> = (view.checks.iter())
        .filter_map(|c| match &c.state {
            CheckState::Failed(conclusion) => Some(format!("{} ({})", c.name, conclusion)),
            _ => None,
        })
        .collect();
    if !failed.is_empty() {
        let why = format!("checks failed: {}", failed.join(", "));
        return Ok(Read::Over(Waited::Woken(why)));
    }
    let runs = github.runs(&view.head)?;
    if !runs.failed.is_empty() {
        let why = format!("workflow runs failed: {}", runs.failed.join(", "));
        return Ok(Read::Over(Waited::Woken(why)));
    }
    if view.checks.is_empty() && !runs.unfinished && !runs.cancelled.is_empty() {
        let why = format!(
            "workflow runs were cancelled before any check started: {}",
            runs.cancelled.join(", ")
        );
        return Ok(Read::Over(Waited::Woken(why)));
    }
    // An empty rollup is a push GitHub hasn't started checking yet.
    let pending = view.checks.is_empty()
        || view.checks.iter().any(|c| c.state == CheckState::Pending)
        || runs.unfinished;
    Ok(match pending {
        true => Read::Pending,
        false => Read::Ready(view),
    })
}

enum Retried<T> {
    Done(T),
    Stopped,
    GaveUp(anyhow::Error),
}

/// `f` once a broker takes it, asking again while none does until the
/// lead retires or [`GIVE_UP_AFTER`] passes; a broker restart takes a moment.
fn retried<T>(
    herd: &mut dyn Herd,
    clock: &mut dyn Clock,
    mut f: impl FnMut(&mut dyn Herd) -> Result<T>,
) -> Retried<T> {
    let given_up = clock.elapsed() + GIVE_UP_AFTER;
    loop {
        if herd.retired() {
            return Retried::Stopped;
        }
        match f(herd) {
            Ok(done) => return Retried::Done(done),
            Err(e) if clock.elapsed() >= given_up => return Retried::GaveUp(e),
            Err(_) => clock.sleep(POLL),
        }
    }
}

/// GitHub through gh, run in the herd's repo with the broker's environment:
/// a `credentials` lead's narrowed token, unless a token is given.
pub struct GhCli {
    repo: PathBuf,
    /// Origin's `owner/repo` on github.com, so gh never picks another remote.
    slug: Option<String>,
    program: PathBuf,
    token: Option<String>,
}

const VIEW_FIELDS: &str = "state,headRefOid,headRefName,baseRefName,mergeable,isCrossRepository";

impl GhCli {
    /// GitHub as `herd`'s lead on this machine lands on it: in the herd's
    /// repo, as the account [`crate::herd::land_token`] gives.
    pub fn for_herd(paths: &Paths, herd: &str) -> Result<GhCli> {
        let repo = crate::herd::repo(paths, herd)?;
        let token = crate::herd::land_token(paths, herd)?;
        Ok(GhCli {
            token,
            ..GhCli::in_repo(repo)
        })
    }

    fn in_repo(repo: PathBuf) -> GhCli {
        let slug = crate::github::github_com_origin(&repo).ok().map(|o| o.slug);
        GhCli {
            repo,
            slug,
            program: "gh".into(),
            token: None,
        }
    }

    fn gh(&self, args: &[&str]) -> Result<String> {
        let mut args = args.to_vec();
        if let Some(slug) = &self.slug {
            args.extend(["-R", slug]);
        }
        self.run(&args)
    }

    /// `gh api repos/<owner>/<repo>/<path>`; gh api takes no `-R`.
    fn api(&self, path: &str) -> Result<String> {
        let slug = self.slug.as_deref().unwrap_or("{owner}/{repo}");
        self.run(&["api", &format!("repos/{slug}/{path}")])
    }

    fn run(&self, args: &[&str]) -> Result<String> {
        let mut gh = Command::new(&self.program);
        gh.args(args);
        gh.current_dir(&self.repo).env("GH_PROMPT_DISABLED", "1");
        if let Some(token) = &self.token {
            gh.env("GH_TOKEN", token);
        }
        let shown = format!("gh {}", args.join(" "));
        let output = crate::shell::run_within(&mut gh, GH_TIMEOUT)
            .with_context(|| format!("run {shown}"))?
            .with_context(|| format!("{shown} didn't answer in time"))?;
        if !output.status.success() {
            let said = String::from_utf8_lossy(&output.stderr);
            bail!("{shown}: {}", said.trim());
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }
}

impl Github for GhCli {
    /// A fine-grained token can't read `statusCheckRollup` on a private
    /// repo, so then the checks come from the Actions API and commit statuses.
    fn view(&self, pr: u64) -> Result<View> {
        let pr = pr.to_string();
        let with_rollup = format!("{VIEW_FIELDS},statusCheckRollup");
        let unrolled = match self.gh(&["pr", "view", &pr, "--json", &with_rollup]) {
            Ok(json) => return parse_view(&json),
            Err(e) if crate::github::refused_the_token(&format!("{e:#}")) => e,
            Err(e) => return Err(e),
        };
        let mut view = parse_view(&self.gh(&["pr", "view", &pr, "--json", VIEW_FIELDS])?)?;
        view.checks = self.actions_checks(&view.head).with_context(|| {
            format!(
                "the token can read neither statusCheckRollup ({unrolled:#}) nor the Actions \
                 API; give it Actions: Read-only and Commit statuses: Read-only, as loopherd \
                 merge-guard says"
            )
        })?;
        Ok(view)
    }

    fn runs(&self, sha: &str) -> Result<Runs> {
        let fields = "databaseId,workflowDatabaseId,event,status,conclusion,workflowName";
        let args = [
            "run", "list", "--commit", sha, "--json", fields, "--limit", "100",
        ];
        parse_runs(&self.gh(&args)?)
    }

    fn tip(&self, branch: &str) -> Result<String> {
        parse_ref(&self.api(&format!("git/ref/heads/{}", path_escaped(branch)))?)
    }

    fn merge(&self, pr: u64, sha: &str, method: &str) -> Result<()> {
        let pr = pr.to_string();
        let args = ["pr", "merge", &pr, method, "--match-head-commit", sha];
        self.gh(&args).map(drop)
    }
}

impl GhCli {
    /// Each job of the workflow runs that count on `sha`, then each commit status on it.
    fn actions_checks(&self, sha: &str) -> Result<Vec<Check>> {
        let runs = self.api(&format!("actions/runs?head_sha={sha}&per_page=100"))?;
        let mut checks = vec![];
        for id in parse_counted_run_ids(&runs)? {
            checks.extend(parse_jobs(
                &self.api(&format!("actions/runs/{id}/jobs?per_page=100"))?,
            )?);
        }
        checks.extend(parse_statuses(
            &self.api(&format!("commits/{sha}/status?per_page=100"))?,
        )?);
        Ok(checks)
    }
}

/// Each workflow's newest run per event, and its newest uncancelled one when that differs:
/// a cancelled run neither clears an older failure nor passes itself.
fn parse_counted_run_ids(json: &str) -> Result<BTreeSet<u64>> {
    #[derive(Deserialize)]
    struct Runs {
        workflow_runs: Vec<Run>,
    }
    let runs: Runs = serde_json::from_str(json).context("read the Actions API's runs")?;
    let newest = newest_per_workflow_and_event(runs.workflow_runs.iter());
    let uncancelled = newest_uncancelled_per_workflow_and_event(&runs.workflow_runs);
    Ok((newest.values().chain(uncancelled.values()))
        .map(|run| run.id)
        .collect())
}

/// A run's jobs as the Actions API spells them, read as rollup check runs.
fn parse_jobs(json: &str) -> Result<Vec<Check>> {
    #[derive(Deserialize)]
    struct Jobs {
        jobs: Vec<Job>,
    }
    #[derive(Deserialize)]
    struct Job {
        name: String,
        status: String,
        conclusion: Option<String>,
    }
    let jobs: Jobs = serde_json::from_str(json).context("read the Actions API's jobs")?;
    Ok((jobs.jobs.into_iter())
        .map(|job| {
            check(RollupJson {
                name: job.name,
                context: String::new(),
                status: job.status.to_uppercase(),
                conclusion: job.conclusion.unwrap_or_default().to_uppercase(),
                state: String::new(),
            })
        })
        .collect())
}

/// A commit's statuses as the REST API spells them, read as rollup status contexts.
fn parse_statuses(json: &str) -> Result<Vec<Check>> {
    #[derive(Deserialize)]
    struct Combined {
        statuses: Vec<Status>,
    }
    #[derive(Deserialize)]
    struct Status {
        context: String,
        state: String,
    }
    let combined: Combined = serde_json::from_str(json).context("read the commit's statuses")?;
    Ok((combined.statuses.into_iter())
        .map(|status| {
            check(RollupJson {
                name: String::new(),
                context: status.context,
                status: String::new(),
                conclusion: String::new(),
                state: status.state.to_uppercase(),
            })
        })
        .collect())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ViewJson {
    state: String,
    head_ref_oid: String,
    head_ref_name: String,
    base_ref_name: String,
    mergeable: String,
    #[serde(default)]
    is_cross_repository: bool,
    #[serde(default)]
    status_check_rollup: Vec<RollupJson>,
}

/// A check run's or a commit status's entry in `statusCheckRollup`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RollupJson {
    #[serde(default)]
    name: String,
    #[serde(default)]
    context: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    conclusion: String,
    #[serde(default)]
    state: String,
}

fn parse_view(json: &str) -> Result<View> {
    let view: ViewJson = serde_json::from_str(json).context("read gh pr view's answer")?;
    Ok(View {
        state: match view.state.as_str() {
            "MERGED" => PrState::Merged,
            "CLOSED" => PrState::Closed,
            _ => PrState::Open,
        },
        head: view.head_ref_oid,
        head_branch: view.head_ref_name,
        base: view.base_ref_name,
        conflicting: view.mergeable == "CONFLICTING",
        cross_repository: view.is_cross_repository,
        checks: view.status_check_rollup.into_iter().map(check).collect(),
    })
}

fn check(entry: RollupJson) -> Check {
    let state = match (entry.status.as_str(), entry.state.as_str()) {
        // A commit status carries a state and no status.
        ("", "SUCCESS") => CheckState::Passed,
        ("", "PENDING" | "EXPECTED") => CheckState::Pending,
        ("", state) => CheckState::Failed(state.to_lowercase()),
        ("COMPLETED", _) => match entry.conclusion.as_str() {
            // A job skipped by its `if`, say on a docs-only change, passes.
            "SUCCESS" | "SKIPPED" | "NEUTRAL" => CheckState::Passed,
            conclusion => CheckState::Failed(conclusion.to_lowercase()),
        },
        _ => CheckState::Pending,
    };
    let name = match entry.name.is_empty() {
        true => entry.context,
        false => entry.name,
    };
    Check { name, state }
}

/// `branch` with every byte a URL path can't hold as is percent-encoded,
/// its `/` kept, so a `#` or `%` in it reaches GitHub.
fn path_escaped(branch: &str) -> String {
    branch
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                (b as char).to_string()
            }
            b => format!("%{b:02X}"),
        })
        .collect()
}

fn parse_ref(json: &str) -> Result<String> {
    #[derive(Deserialize)]
    struct Ref {
        object: Object,
    }
    #[derive(Deserialize)]
    struct Object {
        sha: String,
    }
    let read: Ref = serde_json::from_str(json).context("read the branch's ref")?;
    Ok(read.object.sha)
}

/// A workflow run as the Actions API spells it, or `gh run list` by the aliases.
#[derive(Deserialize)]
struct Run {
    #[serde(alias = "databaseId")]
    id: u64,
    #[serde(alias = "workflowDatabaseId")]
    workflow_id: u64,
    /// What started it, such as `push` or `pull_request`.
    event: String,
    status: String,
    conclusion: Option<String>,
    #[serde(default, rename = "workflowName")]
    workflow_name: String,
}

impl Run {
    fn conclusion(&self) -> &str {
        self.conclusion.as_deref().unwrap_or_default()
    }
}

/// The newest run of each workflow and event, by workflow id and event.
type NewestRuns<'a> = BTreeMap<(u64, &'a str), &'a Run>;

fn newest_per_workflow_and_event<'a>(runs: impl Iterator<Item = &'a Run>) -> NewestRuns<'a> {
    let mut newest = NewestRuns::new();
    for run in runs {
        let kept = newest.entry((run.workflow_id, &run.event)).or_insert(run);
        if run.id > kept.id {
            *kept = run;
        }
    }
    newest
}

fn newest_uncancelled_per_workflow_and_event(runs: &[Run]) -> NewestRuns<'_> {
    newest_per_workflow_and_event(runs.iter().filter(|r| r.conclusion() != "cancelled"))
}

fn parse_runs(json: &str) -> Result<Runs> {
    let runs: Vec<Run> = serde_json::from_str(json).context("read gh run list's answer")?;
    let newest = newest_per_workflow_and_event(runs.iter());
    let newest_uncancelled = newest_uncancelled_per_workflow_and_event(&runs);
    let concluded = |newest: &NewestRuns, conclusions: &[&str]| -> Vec<String> {
        let mut named: Vec<String> = (newest.values())
            .filter(|r| r.status == "completed" && conclusions.contains(&r.conclusion()))
            .map(|r| format!("{} ({})", r.workflow_name, r.conclusion()))
            .collect();
        named.dedup();
        named
    };
    Ok(Runs {
        unfinished: runs.iter().any(|r| r.status != "completed"),
        failed: concluded(
            &newest_uncancelled,
            &["failure", "startup_failure", "timed_out", "action_required"],
        ),
        cancelled: concluded(&newest, &["cancelled"]),
    })
}

/// A lead's side of its land, through its broker and the state dir.
pub struct BrokerHerd<'a> {
    pub paths: &'a Paths,
    pub ledger: &'a dyn Ledger,
    pub mailboxes: &'a dyn Mailboxes,
    pub lead: &'a str,
    /// The lead's ledger `created` when the land began: a lead relaunched
    /// under its name since is another lead, so this land's ended.
    pub created: &'a str,
    pub herd: &'a str,
}

impl BrokerHerd<'_> {
    /// Whether `record` is a member of the herd on `branch`, retired or not.
    fn has_branch(&self, record: &AgentRecord, branch: &str) -> bool {
        record.herd.as_deref() == Some(self.herd) && record.branch.as_deref() == Some(branch)
    }

    /// `op`'s answer from the lead's broker, or why it refused or failed
    /// it; a busy or unreachable broker, or one that stopped before starting
    /// it, errs, to be asked again.
    fn call(&self, op: &Op) -> Result<Result<(String, String, i32), Declined>> {
        match Client::for_lead(self.paths, self.lead).call(op) {
            Ok(answer) => Ok(Ok(answer)),
            Err(e) => match e.downcast::<Declined>() {
                Ok(declined @ (Declined::Refused(_) | Declined::Failed(_))) => Ok(Err(declined)),
                Ok(busy @ Declined::Busy(_)) => Err(busy.into()),
                Err(e) => Err(e),
            },
        }
    }
}

impl Herd for BrokerHerd<'_> {
    fn retired(&self) -> bool {
        match self.ledger.entries() {
            Ok(mut entries) => {
                (entries.remove(self.lead)).is_none_or(|r| r.retired || r.created != self.created)
            }
            // A ledger mid-write reads again on the next poll.
            Err(_) => false,
        }
    }

    fn merges(&self) -> bool {
        crate::herd::lead_switches(self.paths, self.herd).is_ok_and(|s| s.merge)
    }

    fn merge_method(&self) -> &'static str {
        match crate::herd::declines_squash_merges(self.paths, self.herd) {
            true => "--merge",
            false => "--squash",
        }
    }

    fn gates(&self) -> bool {
        crate::herd::lead_gate(self.paths, self.herd).is_ok_and(|gate| !gate.is_empty())
    }

    /// The built-in rounds when unreadable, keeping the tip check.
    fn regate_rounds(&self) -> u32 {
        crate::herd::lead_regate_rounds(self.paths, self.herd)
            .unwrap_or(crate::herd::DEFAULT_REGATE_ROUNDS)
    }

    fn owner(&self, branch: &str) -> Option<Owner> {
        let entries = self.ledger.entries().ok()?;
        // A retired member whose name was spawned again is in `earlier`.
        let on_branch: Vec<&AgentRecord> = (entries.values())
            .flat_map(|r| r.earlier.iter().chain([r]))
            .filter(|r| r.released_at.is_none() && self.has_branch(r, branch))
            .collect();
        if on_branch.is_empty() {
            return None;
        }
        let merged = crate::herd::member_checks(self.paths, self.herd)
            .ok()?
            .merged;
        let has_merged_check =
            |r: &AgentRecord| (r.template.as_ref()).is_some_and(|t| merged.contains_key(t));
        let mut unretired = on_branch.iter().filter(|r| !r.retired).peekable();
        Some(Owner {
            attended: on_branch.iter().all(|r| r.attended.is_some()),
            merged_check: unretired.peek().is_some() && unretired.all(|r| has_merged_check(r)),
        })
    }

    fn landed_elsewhere(&self, branch: &str) -> Result<Option<String>> {
        let entries = self.ledger.entries().context("ledger")?;
        let here = self.ledger.host();
        let on_branch = || (entries.values()).filter(|r| !r.retired && self.has_branch(r, branch));
        if on_branch().any(|r| r.hosted_elsewhere(here).is_none()) {
            return Ok(None);
        }
        let Some((name, host)) =
            on_branch().find_map(|r| Some((r.name.as_str(), r.hosted_elsewhere(here)?)))
        else {
            return Ok(None);
        };
        let leads = crate::ledger::leads_elsewhere(entries.values(), self.herd, here);
        // On a host with no lead of its own, the herd's host's lands and reaps.
        let herds_host_lead = || {
            let main = crate::lead::lead_name(self.herd).ok()?;
            leads.values().copied().find(|lead| *lead == main)
        };
        let lander = match leads.get(host).copied() {
            Some(lead) => Some(lead),
            None if self.ledger.joined() => herds_host_lead(),
            None => return Ok(None),
        };
        Ok(Some(match lander {
            Some(lead) => format!(
                "it is from {name} on {host}, whose PRs {lead} lands, so after_merge runs where \
                 it merged"
            ),
            None => format!(
                "it is from {name} on {host}, whose PRs the herd's host's lead lands, but the \
                 herd's host has none now"
            ),
        }))
    }

    fn merge_ask(&self, pr: u64, sha: &str) -> String {
        let slug = crate::herd::repo(self.paths, self.herd)
            .and_then(|repo| crate::github::github_com_origin(&repo))
            .map(|origin| origin.slug);
        let repo = slug.map_or(String::new(), |slug| format!(" --repo {slug}"));
        let method = self.merge_method();
        let merge = format!("gh pr merge {pr}{repo} {method}");
        let pinned = format!("--match-head-commit {sha}");
        if crate::herd::guards_by_credentials(self.paths, self.herd).unwrap_or(false) {
            return format!("merge it from your own terminal with: {merge} --admin {pinned}");
        }
        let token = crate::herd::account_on_this_host(self.paths, self.herd)
            .map_or(String::new(), |account| {
                format!("GH_TOKEN=$(gh auth token --user {account}) ")
            });
        format!("merge it with: ! {token}{merge} {pinned}")
    }

    fn gate(&mut self, sha: &str, base: &str) -> Result<Gated> {
        let op = Op::Gate {
            rev: sha.into(),
            base: Some(base.into()),
        };
        Ok(match self.call(&op)? {
            Ok((out, _, 0)) => match crate::broker::gated_base(&out) {
                Some(base) => Gated::Passed { base: base.into() },
                None => Gated::PassedBaseless(out.trim().to_string()),
            },
            Ok((out, err, _)) => Gated::Failed([out, err].join("\n").trim().to_string()),
            Err(Declined::Failed(why)) => Gated::Interrupted(why),
            Err(refused) => Gated::Unrun(refused.to_string()),
        })
    }

    fn ask(&mut self, text: &str) -> Result<()> {
        let op = Op::Report {
            kind: Kind::Question,
            text: text.into(),
        };
        match self.call(&op)? {
            Ok(_) => Ok(()),
            // Refused, the question still reaches the human through the lead.
            Err(refused) => {
                self.wake(&format!("{text}; its broker refused to ask: {refused}"));
                Ok(())
            }
        }
    }

    fn wake(&mut self, text: &str) {
        let entry = Entry::new(SystemTime::now(), Body::report(Kind::Land, text));
        let _ = self.mailboxes.append(&mailbox(self.lead), &entry);
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
    const BASE: &str = "b000000000000000000000000000000000000000";

    fn passed(base: &str) -> Gated {
        Gated::Passed { base: base.into() }
    }

    /// GitHub answering each `view` with the next of `views`, then the last
    /// again; a `None` fails the read.
    struct FakeGithub {
        views: RefCell<Vec<Option<View>>>,
        runs: RefCell<Vec<Runs>>,
        /// Each `tip` read's answer in turn, then the last again; a `None` fails the read.
        tips: RefCell<Vec<Option<String>>>,
        tips_read: RefCell<Vec<String>>,
        merged: RefCell<Vec<(u64, String)>>,
        merge_fails: bool,
    }

    impl FakeGithub {
        fn answering(views: Vec<View>) -> FakeGithub {
            FakeGithub::reading(views.into_iter().map(Some).collect())
        }

        fn reading(views: Vec<Option<View>>) -> FakeGithub {
            FakeGithub {
                views: RefCell::new(views),
                runs: RefCell::new(vec![Runs::default()]),
                tips: RefCell::new(vec![Some(BASE.into())]),
                tips_read: RefCell::new(vec![]),
                merged: RefCell::new(vec![]),
                merge_fails: false,
            }
        }

        fn merges(&self) -> Vec<(u64, String)> {
            self.merged.borrow().clone()
        }

        fn with_tips(self, tips: &[&str]) -> FakeGithub {
            *self.tips.borrow_mut() = tips.iter().map(|t| Some(t.to_string())).collect();
            self
        }
    }

    fn next<T: Clone>(answers: &RefCell<Vec<T>>) -> T {
        let mut answers = answers.borrow_mut();
        match answers.len() {
            1 => answers[0].clone(),
            _ => answers.remove(0),
        }
    }

    impl Github for FakeGithub {
        fn view(&self, _: u64) -> Result<View> {
            next(&self.views).context("gh pr view: HTTP 502")
        }

        fn runs(&self, _: &str) -> Result<Runs> {
            Ok(next(&self.runs))
        }

        fn tip(&self, branch: &str) -> Result<String> {
            self.tips_read.borrow_mut().push(branch.into());
            next(&self.tips).context("gh api: HTTP 502")
        }

        fn merge(&self, pr: u64, sha: &str, _: &str) -> Result<()> {
            if self.merge_fails {
                bail!("gh pr merge: Head branch was modified");
            }
            self.merged.borrow_mut().push((pr, sha.into()));
            Ok(())
        }
    }

    struct FakeHerd {
        merges: bool,
        gates: bool,
        regate_rounds: u32,
        owner: Option<Owner>,
        landed_elsewhere: Option<String>,
        /// Each gate's answer in turn; `None` is no broker to take it.
        gate_answers: Vec<Option<Gated>>,
        gated: Vec<(String, String)>,
        asked: Vec<String>,
        woken: Vec<String>,
        /// Polls left before the lead retires.
        retires_after: Option<RefCell<u32>>,
    }

    impl FakeHerd {
        fn merging() -> FakeHerd {
            FakeHerd {
                merges: true,
                gates: true,
                regate_rounds: 2,
                owner: Some(Owner {
                    attended: false,
                    merged_check: true,
                }),
                landed_elsewhere: None,
                gate_answers: vec![],
                gated: vec![],
                asked: vec![],
                woken: vec![],
                retires_after: None,
            }
        }
    }

    impl Herd for FakeHerd {
        fn retired(&self) -> bool {
            let Some(left) = &self.retires_after else {
                return false;
            };
            let mut left = left.borrow_mut();
            *left = left.saturating_sub(1);
            *left == 0
        }

        fn merges(&self) -> bool {
            self.merges
        }

        fn merge_method(&self) -> &'static str {
            "--squash"
        }

        fn gates(&self) -> bool {
            self.gates
        }

        fn regate_rounds(&self) -> u32 {
            self.regate_rounds
        }

        fn owner(&self, _: &str) -> Option<Owner> {
            self.owner
        }

        fn landed_elsewhere(&self, _: &str) -> Result<Option<String>> {
            Ok(self.landed_elsewhere.clone())
        }

        fn merge_ask(&self, pr: u64, sha: &str) -> String {
            format!("merge {pr} at {sha} as the herd's account")
        }

        fn gate(&mut self, sha: &str, base: &str) -> Result<Gated> {
            self.gated.push((sha.into(), base.into()));
            match self.gate_answers.is_empty() {
                true => Ok(passed(BASE)),
                false => self.gate_answers.remove(0).context("no broker is running"),
            }
        }

        fn ask(&mut self, text: &str) -> Result<()> {
            self.asked.push(text.into());
            Ok(())
        }

        fn wake(&mut self, text: &str) {
            self.woken.push(text.into());
        }
    }

    struct FakeClock(Duration);

    impl Clock for FakeClock {
        fn elapsed(&self) -> Duration {
            self.0
        }

        fn sleep(&mut self, duration: Duration) {
            self.0 += duration;
        }

        fn now(&self) -> SystemTime {
            SystemTime::UNIX_EPOCH + self.0
        }
    }

    fn checked(name: &str, state: CheckState) -> Check {
        Check {
            name: name.into(),
            state,
        }
    }

    fn view(checks: Vec<Check>) -> View {
        View {
            state: PrState::Open,
            head: SHA.into(),
            head_branch: "feat/x".into(),
            base: "main".into(),
            conflicting: false,
            cross_repository: false,
            checks,
        }
    }

    fn green() -> View {
        view(vec![
            checked("check (ubuntu-latest)", CheckState::Passed),
            checked("check (windows-2025)", CheckState::Passed),
        ])
    }

    fn windows(state: CheckState) -> View {
        view(vec![
            checked("check (ubuntu-latest)", CheckState::Passed),
            checked("check (windows-2025)", state),
        ])
    }

    fn run(github: &FakeGithub, herd: &mut FakeHerd) -> Ending {
        land(12, SHA, github, herd, &mut FakeClock(Duration::ZERO))
    }

    #[test]
    fn a_green_pr_whose_gate_passes_merges_once_pinned_to_its_head() {
        let github = FakeGithub::answering(vec![green()]);
        let mut herd = FakeHerd::merging();

        let ending = run(&github, &mut herd);

        assert_eq!(ending, Ending::Merged);
        assert_eq!(github.merges(), [(12, SHA.to_string())]);
        assert_eq!(herd.gated, [(SHA.to_string(), "main".to_string())]);
        assert_eq!(herd.woken, Vec::<String>::new());
    }

    #[test]
    fn a_pending_windows_check_holds_the_merge_until_it_passes() {
        let github = FakeGithub::answering(vec![
            windows(CheckState::Pending),
            windows(CheckState::Pending),
            windows(CheckState::Passed),
        ]);
        let mut herd = FakeHerd::merging();
        let mut clock = FakeClock(Duration::ZERO);

        let ending = land(12, SHA, &github, &mut herd, &mut clock);

        assert_eq!(ending, Ending::Merged);
        assert_eq!(
            clock.0,
            POLL * 2,
            "it merged on the first read with windows passed"
        );
        assert_eq!(github.merges().len(), 1);
    }

    #[test]
    fn a_failed_windows_check_wakes_the_lead_and_merges_nothing() {
        let github = FakeGithub::answering(vec![windows(CheckState::Failed("failure".into()))]);
        let mut herd = FakeHerd::merging();

        let ending = run(&github, &mut herd);

        let text =
            "PR 12 at 0123456789ab: checks failed: check (windows-2025) (failure); not merged";
        assert_eq!(ending, Ending::Woke(text.into()));
        assert_eq!(herd.woken, [text]);
        assert_eq!(herd.gated, Vec::<(String, String)>::new());
        assert_eq!(github.merges(), Vec::<(u64, String)>::new());
    }

    #[test]
    fn a_check_that_fails_while_the_gate_runs_wakes_the_lead_and_merges_nothing() {
        let github =
            FakeGithub::answering(vec![green(), windows(CheckState::Failed("failure".into()))]);
        let mut herd = FakeHerd::merging();

        let ending = run(&github, &mut herd);

        let text =
            "PR 12 at 0123456789ab: checks failed: check (windows-2025) (failure); not merged";
        assert_eq!(ending, Ending::Woke(text.into()));
        assert_eq!(herd.gated.len(), 1, "the gate ran before the re-read");
        assert_eq!(github.merges(), Vec::<(u64, String)>::new());
    }

    #[test]
    fn a_pending_check_a_moved_head_or_a_new_base_after_the_gate_wakes_the_lead_unmerged() {
        let moved = View {
            head: "fedcba9876543210fedcba9876543210fedcba98".into(),
            ..green()
        };
        let retargeted = View {
            base: "stack/base".into(),
            ..green()
        };
        let cases = [
            (
                windows(CheckState::Pending),
                "its checks went pending again while its gate ran",
            ),
            (
                moved,
                "its head moved to fedcba9876543210fedcba9876543210fedcba98",
            ),
            (
                retargeted,
                "its base changed from main to stack/base while its gate ran",
            ),
        ];
        for (reread, why) in cases {
            let github = FakeGithub::answering(vec![green(), reread]);
            let mut herd = FakeHerd::merging();

            let ending = run(&github, &mut herd);

            let text = format!("PR 12 at 0123456789ab: {why}; not merged");
            assert_eq!(ending, Ending::Woke(text.clone()));
            assert_eq!(herd.woken, [text]);
            assert_eq!(herd.gated, [(SHA.to_string(), "main".to_string())]);
            assert_eq!(github.merges(), Vec::<(u64, String)>::new(), "{why}");
        }
    }

    const MOVED: [&str; 4] = [
        "b100000000000000000000000000000000000000",
        "b200000000000000000000000000000000000000",
        "b300000000000000000000000000000000000000",
        "b400000000000000000000000000000000000000",
    ];

    #[test]
    fn a_base_tip_still_at_the_gated_commit_merges_after_one_gate() {
        let github = FakeGithub::answering(vec![green()]).with_tips(&[BASE]);
        let mut herd = FakeHerd {
            gate_answers: vec![Some(passed(BASE))],
            ..FakeHerd::merging()
        };

        let ending = run(&github, &mut herd);

        assert_eq!(ending, Ending::Merged);
        assert_eq!(herd.gated.len(), 1);
        assert_eq!(*github.tips_read.borrow(), ["main"]);
        assert_eq!(github.merges(), [(12, SHA.to_string())]);
    }

    #[test]
    fn a_base_tip_that_moved_once_while_the_gate_ran_is_gated_again_then_merges() {
        let github = FakeGithub::answering(vec![green()]).with_tips(&[MOVED[1]]);
        let mut herd = FakeHerd {
            gate_answers: vec![Some(passed(MOVED[0])), Some(passed(MOVED[1]))],
            ..FakeHerd::merging()
        };

        let ending = run(&github, &mut herd);

        assert_eq!(ending, Ending::Merged);
        let gate = (SHA.to_string(), "main".to_string());
        assert_eq!(herd.gated, [gate.clone(), gate]);
        assert_eq!(github.merges(), [(12, SHA.to_string())]);
        assert_eq!(herd.woken, Vec::<String>::new());
    }

    #[test]
    fn a_base_tip_moving_under_every_gate_wakes_the_lead_after_the_last_regate() {
        let github =
            FakeGithub::answering(vec![green()]).with_tips(&[MOVED[1], MOVED[2], MOVED[3]]);
        let mut herd = FakeHerd {
            gate_answers: (MOVED[..3].iter()).map(|b| Some(passed(b))).collect(),
            ..FakeHerd::merging()
        };

        let ending = run(&github, &mut herd);

        let text = format!(
            "PR 12 at 0123456789ab: its base moved from {} to {} while its gate ran; \
             gate it again; not merged",
            MOVED[2], MOVED[3]
        );
        assert_eq!(ending, Ending::Woke(text.clone()));
        assert_eq!(herd.woken, [text]);
        assert_eq!(herd.gated.len(), 3, "the gate and two regates");
        assert_eq!(github.merges(), Vec::<(u64, String)>::new());
    }

    #[test]
    fn regate_rounds_set_the_regates_and_zero_merges_with_the_base_moved_unread() {
        let github = FakeGithub::answering(vec![green()]).with_tips(&[MOVED[1]]);
        let mut herd = FakeHerd {
            regate_rounds: 0,
            gate_answers: vec![Some(passed(MOVED[0]))],
            ..FakeHerd::merging()
        };

        assert_eq!(run(&github, &mut herd), Ending::Merged);
        assert_eq!(herd.gated.len(), 1);
        assert_eq!(*github.tips_read.borrow(), Vec::<String>::new());

        let github = FakeGithub::answering(vec![green()]).with_tips(&[MOVED[1], MOVED[2]]);
        let mut herd = FakeHerd {
            regate_rounds: 1,
            gate_answers: vec![Some(passed(MOVED[0])), Some(passed(MOVED[1]))],
            ..FakeHerd::merging()
        };

        let ending = run(&github, &mut herd);

        let why = format!("its base moved from {} to {}", MOVED[1], MOVED[2]);
        assert!(
            matches!(&ending, Ending::Woke(text) if text.contains(&why)),
            "{ending:?}"
        );
        assert_eq!(herd.gated.len(), 2);
        assert_eq!(github.merges(), Vec::<(u64, String)>::new());
    }

    #[test]
    fn an_unreadable_base_tip_is_read_again_then_merges() {
        let github = FakeGithub::answering(vec![green()]);
        *github.tips.borrow_mut() = vec![None, None, Some(BASE.into())];
        let mut herd = FakeHerd::merging();

        let ending = run(&github, &mut herd);

        assert_eq!(ending, Ending::Merged);
        assert_eq!(herd.gated.len(), 1);
        assert_eq!(github.tips_read.borrow().len(), 3);
    }

    #[test]
    fn a_re_read_github_keeps_failing_wakes_the_lead_after_retries() {
        let github = FakeGithub::reading(vec![Some(green()), None]);
        let mut herd = FakeHerd::merging();
        let mut clock = FakeClock(Duration::ZERO);

        let ending = land(12, SHA, &github, &mut herd, &mut clock);

        let text = "PR 12 at 0123456789ab: GitHub can't be read: gh pr view: HTTP 502; not merged";
        assert_eq!(ending, Ending::Woke(text.into()));
        assert_eq!(herd.woken, [text]);
        assert_eq!(
            clock.0,
            POLL * (UNREAD_LIMIT - 1),
            "it read {UNREAD_LIMIT} times"
        );
        assert_eq!(github.merges(), Vec::<(u64, String)>::new());
    }

    #[test]
    fn a_lead_retiring_while_the_re_read_retries_stops_without_a_wake() {
        let github = FakeGithub::reading(vec![Some(green()), None]);
        let mut herd = FakeHerd {
            retires_after: Some(RefCell::new(4)),
            ..FakeHerd::merging()
        };
        let mut clock = FakeClock(Duration::ZERO);

        let ending = land(12, SHA, &github, &mut herd, &mut clock);

        assert_eq!(ending, Ending::Stopped);
        assert_eq!(herd.woken, Vec::<String>::new());
        assert_eq!(clock.0, POLL, "it stopped after one failed re-read");
        assert_eq!(github.merges(), Vec::<(u64, String)>::new());
    }

    #[test]
    fn a_re_read_that_fails_then_reads_green_merges() {
        let github = FakeGithub::reading(vec![Some(green()), None, None, Some(green())]);
        let mut herd = FakeHerd::merging();
        let mut clock = FakeClock(Duration::ZERO);

        let ending = land(12, SHA, &github, &mut herd, &mut clock);

        assert_eq!(ending, Ending::Merged);
        assert_eq!(clock.0, POLL * 2);
        assert_eq!(github.merges(), [(12, SHA.to_string())]);
    }

    #[test]
    fn an_empty_rollup_or_an_unfinished_run_waits_rather_than_reads_as_green() {
        let github = FakeGithub::answering(vec![view(vec![]), green()]);
        let unfinished = Runs {
            unfinished: true,
            ..Runs::default()
        };
        github
            .runs
            .replace(vec![Runs::default(), unfinished, Runs::default()]);
        let mut herd = FakeHerd::merging();
        let mut clock = FakeClock(Duration::ZERO);

        land(12, SHA, &github, &mut herd, &mut clock);

        assert_eq!(
            clock.0,
            POLL * 2,
            "empty, then green with a run unfinished, then green"
        );
        assert_eq!(github.merges().len(), 1);
    }

    #[test]
    fn a_failed_run_with_no_checks_wakes_the_lead_rather_than_waiting() {
        let github = FakeGithub::answering(vec![view(vec![])]);
        github.runs.replace(vec![Runs {
            failed: vec!["ci (startup_failure)".into()],
            ..Runs::default()
        }]);
        let mut herd = FakeHerd::merging();

        let ending = run(&github, &mut herd);

        let text = "PR 12 at 0123456789ab: workflow runs failed: ci (startup_failure); not merged";
        assert_eq!(ending, Ending::Woke(text.into()));
        assert_eq!(herd.gated, Vec::<(String, String)>::new());
    }

    #[test]
    fn a_run_cancelled_before_any_check_started_wakes_the_lead_rather_than_waiting() {
        let github = FakeGithub::answering(vec![view(vec![])]);
        github.runs.replace(vec![Runs {
            cancelled: vec!["ci (cancelled)".into()],
            ..Runs::default()
        }]);
        let mut herd = FakeHerd::merging();

        let ending = run(&github, &mut herd);

        let text = "PR 12 at 0123456789ab: workflow runs were cancelled before any check \
                    started: ci (cancelled); not merged";
        assert_eq!(ending, Ending::Woke(text.into()));
        assert_eq!(herd.gated, Vec::<(String, String)>::new());
    }

    #[test]
    fn a_cancelled_run_beside_checks_or_an_unfinished_run_waits() {
        let cancelled = Runs {
            cancelled: vec!["ci (cancelled)".into()],
            ..Runs::default()
        };
        let github = FakeGithub::answering(vec![view(vec![]), green()]);
        github.runs.replace(vec![
            Runs {
                unfinished: true,
                ..cancelled.clone()
            },
            cancelled,
        ]);
        let mut herd = FakeHerd::merging();
        let mut clock = FakeClock(Duration::ZERO);

        let ending = land(12, SHA, &github, &mut herd, &mut clock);

        assert_eq!(ending, Ending::Merged);
        assert_eq!(clock.0, POLL);
    }

    #[test]
    fn a_gate_interrupted_before_it_decided_wakes_the_lead_saying_so() {
        let github = FakeGithub::answering(vec![green()]);
        let mut herd = FakeHerd {
            gate_answers: vec![Some(Gated::Interrupted("the broker gave it up".into()))],
            ..FakeHerd::merging()
        };

        let ending = run(&github, &mut herd);

        let text = "PR 12 at 0123456789ab: its gate was interrupted before it decided: \
                    the broker gave it up; not merged";
        assert_eq!(ending, Ending::Woke(text.into()));
        assert_eq!(github.merges(), Vec::<(u64, String)>::new());
    }

    #[test]
    fn a_moved_head_a_conflict_a_closed_pr_or_a_failed_gate_wakes_the_lead_without_a_merge() {
        let moved = View {
            head: "fedcba9876543210fedcba9876543210fedcba98".into(),
            ..green()
        };
        let conflicting = View {
            conflicting: true,
            ..green()
        };
        let closed = View {
            state: PrState::Closed,
            ..green()
        };
        let cases = [
            (
                moved,
                None,
                "its head moved to fedcba9876543210fedcba9876543210fedcba98",
            ),
            (conflicting, None, "it conflicts with main"),
            (closed, None, "it was closed"),
            (
                green(),
                Some("`cargo test` exit 101"),
                "its gate failed: `cargo test` exit 101",
            ),
        ];
        for (view, gate, why) in cases {
            let github = FakeGithub::answering(vec![view]);
            let mut herd = FakeHerd::merging();
            herd.gate_answers = gate
                .map(|out| Some(Gated::Failed(out.into())))
                .into_iter()
                .collect();

            let ending = run(&github, &mut herd);

            let text = format!("PR 12 at 0123456789ab: {why}; not merged");
            assert_eq!(ending, Ending::Woke(text.clone()));
            assert_eq!(herd.woken, [text]);
            assert_eq!(github.merges(), Vec::<(u64, String)>::new(), "{why}");
        }
    }

    #[test]
    fn a_merge_gh_refuses_wakes_the_lead() {
        let mut github = FakeGithub::answering(vec![green()]);
        github.merge_fails = true;
        let mut herd = FakeHerd::merging();

        let ending = run(&github, &mut herd);

        let text = "PR 12 at 0123456789ab: the merge failed: \
                    gh pr merge: Head branch was modified; not merged";
        assert_eq!(ending, Ending::Woke(text.into()));
    }

    #[test]
    fn with_merge_off_it_asks_with_the_pinned_merge_line_and_merges_nothing() {
        let github = FakeGithub::answering(vec![green()]);
        let mut herd = FakeHerd {
            merges: false,
            ..FakeHerd::merging()
        };

        let ending = run(&github, &mut herd);

        assert_eq!(ending, Ending::Asked);
        assert_eq!(
            herd.asked,
            [format!(
                "PR 12 passed its checks and gate at {SHA}; \
                 merge 12 at {SHA} as the herd's account"
            )]
        );
        assert_eq!(github.merges(), Vec::<(u64, String)>::new());
        assert_eq!(herd.woken, Vec::<String>::new());
    }

    #[test]
    fn a_grill_s_pr_runs_no_gate() {
        let github = FakeGithub::answering(vec![green()]);
        let mut herd = FakeHerd {
            owner: Some(Owner {
                attended: true,
                merged_check: true,
            }),
            ..FakeHerd::merging()
        };

        assert_eq!(run(&github, &mut herd), Ending::Merged);
        assert_eq!(herd.gated, Vec::<(String, String)>::new());
    }

    #[test]
    fn a_fork_s_pr_is_gated_even_from_a_grill_s_branch_name() {
        let github = FakeGithub::answering(vec![View {
            cross_repository: true,
            ..green()
        }]);
        let mut herd = FakeHerd {
            owner: Some(Owner {
                attended: true,
                merged_check: true,
            }),
            ..FakeHerd::merging()
        };

        assert_eq!(run(&github, &mut herd), Ending::Merged);
        assert_eq!(herd.gated, [(SHA.to_string(), "main".to_string())]);
        assert_eq!(
            herd.woken,
            ["PR 12 merged at 0123456789ab, after its checks and gate passed"],
            "no member's merged check reports a fork's merge"
        );
    }

    #[test]
    fn a_herd_with_no_gate_hands_the_gate_back_rather_than_failing_it() {
        let github = FakeGithub::answering(vec![green()]);
        let mut herd = FakeHerd {
            gates: false,
            ..FakeHerd::merging()
        };

        run(&github, &mut herd);

        assert_eq!(
            herd.woken,
            [
                "PR 12 at 0123456789ab: its checks passed, but the herd sets no [lead] gate, \
              so land ran none; gate it as before; not merged"
            ]
        );
        assert_eq!(github.merges(), Vec::<(u64, String)>::new());
    }

    #[test]
    fn a_merge_no_merged_check_will_report_wakes_the_lead() {
        for owner in [
            None,
            Some(Owner {
                attended: false,
                merged_check: false,
            }),
        ] {
            let github = FakeGithub::answering(vec![green()]);
            let mut herd = FakeHerd {
                owner,
                ..FakeHerd::merging()
            };

            assert_eq!(run(&github, &mut herd), Ending::Merged);
            assert_eq!(
                herd.woken,
                ["PR 12 merged at 0123456789ab, after its checks and gate passed"]
            );
        }
    }

    #[test]
    fn a_pr_another_machines_lead_lands_wakes_the_lead_without_a_gate_or_merge() {
        let github = FakeGithub::answering(vec![green()]);
        let mut herd = FakeHerd {
            landed_elsewhere: Some("it is lead-h-laptop's".into()),
            ..FakeHerd::merging()
        };

        assert_eq!(
            run(&github, &mut herd),
            Ending::Woke("PR 12 at 0123456789ab: it is lead-h-laptop's; not merged".into())
        );
        assert!(herd.gated.is_empty());
        assert!(github.merges().is_empty());
    }

    #[test]
    fn a_forks_pr_on_a_branch_named_like_another_machines_lands_here() {
        let fork = View {
            cross_repository: true,
            ..green()
        };
        let github = FakeGithub::answering(vec![fork]);
        let mut herd = FakeHerd {
            landed_elsewhere: Some("it is lead-h-laptop's".into()),
            ..FakeHerd::merging()
        };

        assert_eq!(run(&github, &mut herd), Ending::Merged);
    }

    fn on(host: Option<&str>, name: &str, role: Option<crate::ledger::Role>) -> AgentRecord {
        AgentRecord {
            herd: Some("h".into()),
            branch: Some(match role {
                Some(_) => String::new(),
                None => format!("feat/{name}"),
            }),
            host: host.map(str::to_string),
            role,
            ..serde_json::from_value(serde_json::json!({
                "name": name, "pane_id": "p1", "session_id": null, "repo": "/r",
                "worktree": null, "workspace": "w1", "prompt": null, "prompt_sent": false,
                "created": "2026-12-20T00:00:00Z",
            }))
            .unwrap()
        }
    }

    fn why_landed_elsewhere(ledger: &dyn Ledger, branch: &str) -> Option<String> {
        let dir = tempfile::tempdir().unwrap();
        let herd = BrokerHerd {
            paths: &Paths::under(dir.path()),
            ledger,
            mailboxes: &crate::report::FileMailboxes::in_state(dir.path()),
            lead: "lead-h",
            created: "",
            herd: "h",
        };
        herd.landed_elsewhere(branch).unwrap()
    }

    fn records(records: Vec<AgentRecord>) -> BTreeMap<String, AgentRecord> {
        (records.into_iter()).map(|r| (r.name.clone(), r)).collect()
    }

    #[test]
    fn the_herds_hosts_lead_leaves_a_members_pr_to_its_own_hosts_lead_until_that_retires() {
        let lead = Some(crate::ledger::Role::Lead);
        let laptop_lead = on(Some("laptop"), "lead-h-laptop", lead);
        let members = vec![
            laptop_lead.clone(),
            on(None, "desk-1", None),
            on(Some("laptop"), "lap-1", None),
            on(Some("tower"), "tow-1", None),
        ];
        let mut ledger = crate::ledger::MemLedger(records(members), vec![]);

        assert_eq!(
            why_landed_elsewhere(&ledger, "feat/lap-1").as_deref(),
            Some(
                "it is from lap-1 on laptop, whose PRs lead-h-laptop lands, so after_merge \
                 runs where it merged"
            )
        );
        assert_eq!(why_landed_elsewhere(&ledger, "feat/desk-1"), None);
        assert_eq!(why_landed_elsewhere(&ledger, "feat/tow-1"), None);
        assert_eq!(why_landed_elsewhere(&ledger, "feat/nobodys"), None);

        ledger.0.get_mut("lead-h-laptop").unwrap().retired = true;
        assert_eq!(why_landed_elsewhere(&ledger, "feat/lap-1"), None);
    }

    #[test]
    fn a_joined_lead_lands_only_its_own_machines_members_prs() {
        let dir = tempfile::tempdir().unwrap();
        let others = records(vec![
            on(Some("desk"), "desk-1", None),
            on(Some("tower"), "tow-1", None),
            on(
                Some("tower"),
                "lead-h-tower",
                Some(crate::ledger::Role::Lead),
            ),
        ]);
        let mut ledger = crate::ledger::FileLedger::beside(
            dir.path().join("ledger.json"),
            "laptop".into(),
            others,
        );
        ledger.record(on(None, "lap-1", None)).unwrap();

        assert_eq!(why_landed_elsewhere(&ledger, "feat/lap-1"), None);
        assert_eq!(
            why_landed_elsewhere(&ledger, "feat/desk-1").as_deref(),
            Some(
                "it is from desk-1 on desk, whose PRs the herd's host's lead lands, but the herd's \
                 host has none now"
            )
        );
        assert_eq!(
            why_landed_elsewhere(&ledger, "feat/tow-1").as_deref(),
            Some(
                "it is from tow-1 on tower, whose PRs lead-h-tower lands, so after_merge \
                 runs where it merged"
            )
        );
    }

    #[test]
    fn a_joined_lead_leaves_a_leadless_hosts_pr_to_the_herds_hosts_lead_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let lead = |retired| AgentRecord {
            retired,
            ..on(Some("desk"), "lead-h", Some(crate::ledger::Role::Lead))
        };
        let why = |retired| {
            let others = records(vec![lead(retired), on(Some("tower"), "tow-1", None)]);
            let ledger = crate::ledger::FileLedger::beside(
                dir.path().join("ledger.json"),
                "laptop".into(),
                others,
            );
            why_landed_elsewhere(&ledger, "feat/tow-1")
        };

        assert_eq!(
            why(false).as_deref(),
            Some(
                "it is from tow-1 on tower, whose PRs lead-h lands, so after_merge runs \
                 where it merged"
            )
        );
        assert_eq!(
            why(true).as_deref(),
            Some(
                "it is from tow-1 on tower, whose PRs the herd's host's lead lands, but the \
                 herd's host has none now"
            )
        );
    }

    fn attended(record: AgentRecord) -> AgentRecord {
        AgentRecord {
            attended: Some(Default::default()),
            ..record
        }
    }

    fn retired(record: AgentRecord) -> AgentRecord {
        AgentRecord {
            retired: true,
            ..record
        }
    }

    /// A member here of `template`, on the branch [`green`]'s PR is from.
    fn on_the_prs_branch(name: &str, template: &str) -> AgentRecord {
        AgentRecord {
            branch: Some(green().head_branch),
            template: Some(template.into()),
            ..on(None, name, None)
        }
    }

    /// Who owns `branch` in herd `h`, whose template `checked` alone has a
    /// `merged` check, when its ledger holds `members`.
    fn owner_among(members: Vec<AgentRecord>, branch: &str) -> Option<Owner> {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        std::fs::create_dir_all(paths.config_dir().join("herds")).unwrap();
        std::fs::write(
            paths.config_dir().join("herds/h.toml"),
            "repo = \"/r\"\n\
             [template.checked]\nname = \"c-{n}\"\nparams = [\"n\"]\nprompt = \"p\"\n\
             merged = \"true\"\n\
             [template.unchecked]\nname = \"u-{n}\"\nparams = [\"n\"]\nprompt = \"p\"\n",
        )
        .unwrap();
        // Unreadable, every branch would have no owner.
        crate::herd::member_checks(&paths, "h").unwrap();
        let herd = BrokerHerd {
            paths: &paths,
            ledger: &crate::ledger::MemLedger(records(members), vec![]),
            mailboxes: &crate::report::FileMailboxes::in_state(dir.path()),
            lead: "lead-h",
            created: "",
            herd: "h",
        };
        herd.owner(branch)
    }

    /// The herd after it merged [`green`]'s PR with `members` in its ledger.
    fn landed_among(members: Vec<AgentRecord>) -> FakeHerd {
        let mut herd = FakeHerd {
            owner: owner_among(members, &green().head_branch),
            ..FakeHerd::merging()
        };
        let github = FakeGithub::answering(vec![green()]);
        assert_eq!(run(&github, &mut herd), Ending::Merged);
        herd
    }

    #[test]
    fn another_hosts_attended_record_on_a_workers_branch_leaves_its_pr_gated() {
        let attended_on = |host, name: &str, branch: &str| AgentRecord {
            branch: Some(branch.into()),
            ..attended(on(host, name, None))
        };
        let attended = |branch: &str| {
            let members = vec![
                attended_on(Some("laptop"), "a-made-up", "feat/desk-1"),
                attended_on(Some("laptop"), "b-made-up", "feat/tow-1"),
                on(None, "desk-1", None),
                on(Some("tower"), "tow-1", None),
                attended_on(None, "grill-1", "docs/grill-1"),
            ];
            owner_among(members, branch).map(|owner| owner.attended)
        };

        assert_eq!(attended("feat/desk-1"), Some(false));
        assert_eq!(attended("feat/tow-1"), Some(false));
        assert_eq!(attended("docs/grill-1"), Some(true));
        assert_eq!(attended("feat/nobodys"), None);
    }

    #[test]
    fn a_retired_workers_pr_is_gated_beside_an_attended_member() {
        let worker = || retired(on_the_prs_branch("lh-1", "checked"));
        let grill = |name: &str| attended(on_the_prs_branch(name, "checked"));
        let respawned_as_a_grill = AgentRecord {
            created: "2026-12-21T00:00:00Z".into(),
            earlier: vec![worker()],
            ..grill("lh-1")
        };
        for (what, members) in [
            ("an attended member", vec![worker(), grill("grill-1")]),
            (
                "another host's attended record",
                vec![
                    worker(),
                    AgentRecord {
                        host: Some("laptop".into()),
                        ..grill("a-made-up")
                    },
                ],
            ),
            (
                "a retired attended member",
                vec![worker(), retired(grill("grill-1"))],
            ),
            (
                "an attended member of its own name",
                vec![respawned_as_a_grill],
            ),
        ] {
            let herd = landed_among(members);

            assert_eq!(
                herd.gated,
                [(SHA.to_string(), "main".to_string())],
                "{what}"
            );
        }
    }

    #[test]
    fn a_pr_whose_members_are_all_attended_runs_no_gate_retired_or_not() {
        let grill = |name: &str| attended(on_the_prs_branch(name, "checked"));
        for (what, members) in [
            ("unretired", vec![grill("grill-1"), grill("grill-2")]),
            (
                "one retired",
                vec![retired(grill("grill-1")), grill("grill-2")],
            ),
            ("all retired", vec![retired(grill("grill-1"))]),
        ] {
            let herd = landed_among(members);

            assert_eq!(herd.gated, Vec::<(String, String)>::new(), "{what}");
        }
    }

    #[test]
    fn a_released_workers_record_leaves_a_grills_pr_ungated() {
        let released = || AgentRecord {
            released_at: Some("2026-12-20T12:00:00Z".into()),
            ..retired(on_the_prs_branch("lh-1", "checked"))
        };
        let grill = |name: &str| attended(on_the_prs_branch(name, "checked"));
        let respawned_as_a_grill = AgentRecord {
            created: "2026-12-21T00:00:00Z".into(),
            earlier: vec![released()],
            ..grill("lh-1")
        };

        for members in [
            vec![released(), grill("grill-1")],
            vec![respawned_as_a_grill],
        ] {
            let herd = landed_among(members);

            assert_eq!(herd.gated, Vec::<(String, String)>::new());
        }
        assert_eq!(owner_among(vec![released()], &green().head_branch), None);
    }

    #[test]
    fn a_merge_goes_unannounced_only_when_every_unretired_member_has_a_merged_check() {
        let checked = |name: &str| on_the_prs_branch(name, "checked");
        let unchecked = |name: &str| on_the_prs_branch(name, "unchecked");
        let after_gate = "PR 12 merged at 0123456789ab, after its checks and gate passed";
        let after_checks = "PR 12 merged at 0123456789ab, after its checks passed";
        for (what, members, woken) in [
            ("all checked", vec![checked("a"), checked("b")], vec![]),
            (
                "one unchecked",
                vec![checked("a"), unchecked("b")],
                vec![after_gate],
            ),
            (
                "a retired one unchecked",
                vec![checked("a"), retired(unchecked("b"))],
                vec![],
            ),
            (
                "only a retired one checked",
                vec![retired(checked("a")), unchecked("b")],
                vec![after_gate],
            ),
            (
                "all retired",
                vec![retired(checked("a")), retired(checked("b"))],
                vec![after_gate],
            ),
            (
                "a retired grill alone",
                vec![retired(attended(checked("a")))],
                vec![after_checks],
            ),
        ] {
            assert_eq!(landed_among(members).woken, woken, "{what}");
        }
    }

    #[test]
    fn a_joined_leads_github_runs_gh_with_its_accounts_token() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config");
        std::fs::create_dir_all(config.join("herds")).unwrap();
        std::fs::write(
            config.join("config.toml"),
            "authority = \"https://desk.lan:7443\"\nhost = \"laptop\"\n\
             [gh_accounts]\nh = \"lapuser\"\n",
        )
        .unwrap();
        std::fs::write(
            config.join("herds/h.toml"),
            format!("repo = {:?}\n", dir.path()),
        )
        .unwrap();
        let paths = Paths {
            gh_token: |account| Ok(Some(format!("token-of-{account}"))),
            ..Paths::configured(&config, dir.path())
        };

        let github = GhCli::for_herd(&paths, "h").unwrap();

        assert_eq!(github.token.as_deref(), Some("token-of-lapuser"));
        assert_eq!(github.repo, dir.path());
    }

    #[test]
    fn a_gate_waits_out_a_restarting_broker_then_merges() {
        let github = FakeGithub::answering(vec![green()]);
        let mut herd = FakeHerd {
            gate_answers: vec![None, None, Some(passed(BASE))],
            ..FakeHerd::merging()
        };

        assert_eq!(run(&github, &mut herd), Ending::Merged);
        assert_eq!(herd.gated.len(), 3);
    }

    #[test]
    fn a_retiring_lead_stops_the_wait_without_a_merge_or_a_wake() {
        let github = FakeGithub::answering(vec![windows(CheckState::Pending)]);
        let mut herd = FakeHerd {
            retires_after: Some(RefCell::new(3)),
            ..FakeHerd::merging()
        };

        assert_eq!(run(&github, &mut herd), Ending::Stopped);
        assert_eq!(github.merges(), Vec::<(u64, String)>::new());
        assert_eq!(herd.woken, Vec::<String>::new());
    }

    #[test]
    fn checks_that_never_finish_wake_the_lead_once_it_gives_up() {
        let github = FakeGithub::answering(vec![windows(CheckState::Pending)]);
        let mut herd = FakeHerd::merging();

        let ending = run(&github, &mut herd);

        assert_eq!(
            ending,
            Ending::Woke(
                "PR 12 at 0123456789ab: its checks hadn't finished after 6h; not merged".into()
            )
        );
    }

    #[test]
    fn gh_s_rollup_reads_skipped_as_passing_and_names_commit_statuses() {
        let json = r#"{"state":"OPEN","headRefOid":"abc","headRefName":"feat/x",
            "baseRefName":"stack/base","mergeable":"MERGEABLE","isCrossRepository":true,
            "statusCheckRollup":[
            {"__typename":"CheckRun","name":"check (windows-2025)","status":"COMPLETED","conclusion":"SKIPPED"},
            {"__typename":"CheckRun","name":"check (ubuntu-latest)","status":"IN_PROGRESS","conclusion":""},
            {"__typename":"CheckRun","name":"changes","status":"COMPLETED","conclusion":"CANCELLED"},
            {"__typename":"StatusContext","context":"ci/external","state":"ERROR"}]}"#;

        let view = parse_view(json).unwrap();

        assert_eq!(
            view.checks,
            [
                checked("check (windows-2025)", CheckState::Passed),
                checked("check (ubuntu-latest)", CheckState::Pending),
                checked("changes", CheckState::Failed("cancelled".into())),
                checked("ci/external", CheckState::Failed("error".into())),
            ]
        );
        assert_eq!(
            (view.base.as_str(), view.conflicting, view.cross_repository),
            ("stack/base", false, true)
        );
    }

    #[cfg(unix)]
    fn fake_gh(dir: &Path, script: &str) -> GhCli {
        let program = dir.join("gh");
        let script = format!(
            "#!/bin/sh\necho \"$@\" >> '{}'\n{script}",
            dir.join("args").display()
        );
        crate::test_fakes::executable(&program, script);
        GhCli {
            repo: dir.into(),
            slug: Some("o/r".into()),
            program,
            token: None,
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_token_given_runs_every_gh_call_as_its_account() {
        let dir = tempfile::tempdir().unwrap();
        let gh = GhCli {
            token: Some("lapuser-token".into()),
            ..fake_gh(
                dir.path(),
                "echo \"$GH_TOKEN\" >> \"$(dirname \"$0\")/tokens\"\n",
            )
        };

        gh.merge(12, "abc", "--squash").unwrap();
        gh.api("pulls/12").unwrap();

        assert_eq!(
            std::fs::read_to_string(dir.path().join("tokens")).unwrap(),
            "lapuser-token\nlapuser-token\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_merge_runs_gh_with_the_method_given_pinned_to_the_head() {
        for method in ["--squash", "--merge"] {
            let dir = tempfile::tempdir().unwrap();

            (fake_gh(dir.path(), "").merge(12, "abc", method)).unwrap();

            assert_eq!(
                std::fs::read_to_string(dir.path().join("args")).unwrap(),
                format!("pr merge 12 {method} --match-head-commit abc -R o/r\n")
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_rollup_the_token_can_t_read_is_read_from_actions_jobs_and_commit_statuses() {
        let dir = tempfile::tempdir().unwrap();
        let gh = fake_gh(
            dir.path(),
            r#"case "$*" in
*statusCheckRollup*) echo 'GraphQL: Resource not accessible by personal access token (repository.pullRequest.statusCheckRollup)' >&2; exit 1 ;;
"pr view"*) echo '{"state":"OPEN","headRefOid":"abc","headRefName":"feat/x","baseRefName":"main","mergeable":"MERGEABLE"}' ;;
*"runs?head_sha=abc"*) echo '{"workflow_runs":[{"id":5,"workflow_id":1,"event":"pull_request","status":"in_progress","conclusion":null},{"id":6,"workflow_id":2,"event":"pull_request","status":"completed","conclusion":"failure"}]}' ;;
*runs/5/jobs*) echo '{"jobs":[{"name":"check (ubuntu-latest)","status":"completed","conclusion":"success"},{"name":"check (windows-2025)","status":"in_progress","conclusion":null}]}' ;;
*runs/6/jobs*) echo '{"jobs":[{"name":"docs","status":"completed","conclusion":"skipped"},{"name":"lint","status":"completed","conclusion":"failure"}]}' ;;
*commits/abc/status*) echo '{"statuses":[{"context":"ci/external","state":"pending"},{"context":"ci/other","state":"error"}]}' ;;
esac
"#,
        );

        let view = gh.view(12).unwrap();

        assert_eq!(
            view.checks,
            [
                checked("check (ubuntu-latest)", CheckState::Passed),
                checked("check (windows-2025)", CheckState::Pending),
                checked("docs", CheckState::Passed),
                checked("lint", CheckState::Failed("failure".into())),
                checked("ci/external", CheckState::Pending),
                checked("ci/other", CheckState::Failed("error".into())),
            ]
        );
        assert_eq!((view.head.as_str(), view.base.as_str()), ("abc", "main"));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("args")).unwrap(),
            "pr view 12 --json state,headRefOid,headRefName,baseRefName,mergeable,\
             isCrossRepository,statusCheckRollup -R o/r\n\
             pr view 12 --json state,headRefOid,headRefName,baseRefName,mergeable,\
             isCrossRepository -R o/r\n\
             api repos/o/r/actions/runs?head_sha=abc&per_page=100\n\
             api repos/o/r/actions/runs/5/jobs?per_page=100\n\
             api repos/o/r/actions/runs/6/jobs?per_page=100\n\
             api repos/o/r/commits/abc/status?per_page=100\n"
        );
    }

    /// gh for a token refused the rollup, with "ci" run as 5 then 6 on one sha,
    /// each an `(event, conclusion)`.
    #[cfg(unix)]
    fn two_ci_runs_without_a_rollup(dir: &Path, older: (&str, &str), newer: (&str, &str)) -> GhCli {
        let run = |id: u64, (event, conclusion): (&str, &str)| {
            format!(
                r#"{{"id":{id},"workflow_id":1,"event":"{event}","status":"completed","conclusion":"{conclusion}"}}"#
            )
        };
        let jobs = |conclusion: &str| {
            format!(
                r#"{{"jobs":[{{"name":"test","status":"completed","conclusion":"{conclusion}"}}]}}"#
            )
        };
        fake_gh(
            dir,
            &format!(
                r#"case "$*" in
*statusCheckRollup*) echo 'Resource not accessible by personal access token' >&2; exit 1 ;;
"pr view"*) echo '{{"state":"OPEN","headRefOid":"abc","headRefName":"feat/x","baseRefName":"main","mergeable":"MERGEABLE"}}' ;;
*"runs?head_sha=abc"*) echo '{{"workflow_runs":[{},{}]}}' ;;
*runs/5/jobs*) echo '{}' ;;
*runs/6/jobs*) echo '{}' ;;
*commits/abc/status*) echo '{{"statuses":[]}}' ;;
esac
"#,
                run(6, newer),
                run(5, older),
                jobs(older.1),
                jobs(newer.1),
            ),
        )
    }

    #[cfg(unix)]
    #[test]
    fn without_a_rollup_a_failed_job_a_newer_run_passed_no_longer_counts() {
        let dir = tempfile::tempdir().unwrap();
        let gh = two_ci_runs_without_a_rollup(
            dir.path(),
            ("pull_request", "failure"),
            ("pull_request", "success"),
        );

        let view = gh.view(12).unwrap();

        assert_eq!(view.checks, [checked("test", CheckState::Passed)]);
    }

    #[cfg(unix)]
    #[test]
    fn without_a_rollup_a_cancelled_newer_run_leaves_an_older_failed_job_counting() {
        let dir = tempfile::tempdir().unwrap();
        let gh = two_ci_runs_without_a_rollup(
            dir.path(),
            ("pull_request", "failure"),
            ("pull_request", "cancelled"),
        );

        let view = gh.view(12).unwrap();

        assert_eq!(
            view.checks,
            [
                checked("test", CheckState::Failed("failure".into())),
                checked("test", CheckState::Failed("cancelled".into())),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn without_a_rollup_a_cancelled_newest_run_s_jobs_still_hold_the_merge() {
        let dir = tempfile::tempdir().unwrap();
        let gh = two_ci_runs_without_a_rollup(
            dir.path(),
            ("pull_request", "success"),
            ("pull_request", "cancelled"),
        );

        let view = gh.view(12).unwrap();

        assert_eq!(
            view.checks,
            [
                checked("test", CheckState::Passed),
                checked("test", CheckState::Failed("cancelled".into())),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn without_a_rollup_a_passing_push_run_leaves_a_failed_pull_request_job_counting() {
        let dir = tempfile::tempdir().unwrap();
        let gh = two_ci_runs_without_a_rollup(
            dir.path(),
            ("pull_request", "failure"),
            ("push", "success"),
        );

        let view = gh.view(12).unwrap();

        assert_eq!(
            view.checks,
            [
                checked("test", CheckState::Failed("failure".into())),
                checked("test", CheckState::Passed),
            ]
        );
    }

    /// Lands PR 12 with a gh answering every read as mergeable but for `answers`, its
    /// first case arms: the ending, and each call gh got.
    #[cfg(unix)]
    fn land_on_gh(answers: &str) -> (Ending, String) {
        let dir = tempfile::tempdir().unwrap();
        let pr = format!(
            r#""state":"OPEN","headRefOid":"{SHA}","headRefName":"feat/x","baseRefName":"main","mergeable":"MERGEABLE""#
        );
        let gh = fake_gh(
            dir.path(),
            &format!(
                r#"case "$*" in
{answers}
*statusCheckRollup*) echo '{{{pr},"statusCheckRollup":[{{"name":"test","status":"COMPLETED","conclusion":"SUCCESS"}}]}}' ;;
"pr view"*) echo '{{{pr}}}' ;;
"run list"*) echo '[]' ;;
*git/ref/heads/main*) echo '{{"object":{{"sha":"{BASE}"}}}}' ;;
esac
"#
            ),
        );
        let mut herd = FakeHerd::merging();
        let ending = land(12, SHA, &gh, &mut herd, &mut FakeClock(Duration::ZERO));
        let asked = std::fs::read_to_string(dir.path().join("args")).unwrap();
        (ending, asked)
    }

    #[cfg(unix)]
    #[track_caller]
    fn assert_held_for_a_missing_event((ending, asked): (Ending, String)) {
        let Ending::Woke(text) = ending else {
            panic!("it ended {ending:?}, not waking the lead");
        };
        assert!(
            text.contains("GitHub can't be read") && text.contains("missing field `event`"),
            "{text}"
        );
        assert!(!asked.contains("pr merge"), "{asked}");
    }

    /// Read as sharing one event, the passing run would hide the failed one.
    #[cfg(unix)]
    #[test]
    fn a_run_gh_lists_without_its_event_holds_the_land_and_wakes_the_lead() {
        let landed = land_on_gh(
            r#""run list"*) echo '[{"databaseId":6,"workflowDatabaseId":1,"status":"completed","conclusion":"success","workflowName":"ci"},{"databaseId":5,"workflowDatabaseId":1,"status":"completed","conclusion":"failure","workflowName":"ci"}]' ;;"#,
        );

        assert_held_for_a_missing_event(landed);
    }

    /// Read as sharing one event, the passing run would hide the failed one.
    #[cfg(unix)]
    #[test]
    fn without_a_rollup_a_run_without_its_event_holds_the_land_and_wakes_the_lead() {
        let landed = land_on_gh(
            r#"*statusCheckRollup*) echo 'Resource not accessible by personal access token' >&2; exit 1 ;;
*"runs?head_sha="*) echo '{"workflow_runs":[{"id":6,"workflow_id":1,"status":"completed","conclusion":"success"},{"id":5,"workflow_id":1,"status":"completed","conclusion":"failure"}]}' ;;
*runs/6/jobs*) echo '{"jobs":[{"name":"test","status":"completed","conclusion":"success"}]}' ;;
*runs/5/jobs*) echo '{"jobs":[{"name":"test","status":"completed","conclusion":"failure"}]}' ;;
*/status*) echo '{"statuses":[]}' ;;"#,
        );

        assert_held_for_a_missing_event(landed);
    }

    #[cfg(unix)]
    #[test]
    fn gh_reads_a_branch_s_tip_from_its_ref() {
        let dir = tempfile::tempdir().unwrap();
        let gh = fake_gh(
            dir.path(),
            r#"echo '{"ref":"refs/heads/stack/base","object":{"sha":"abc","type":"commit"}}'
"#,
        );

        assert_eq!(gh.tip("stack/base").unwrap(), "abc");
        gh.tip("fix#12 100%").unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("args")).unwrap(),
            "api repos/o/r/git/ref/heads/stack/base\n\
             api repos/o/r/git/ref/heads/fix%2312%20100%25\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_readable_rollup_asks_nothing_more() {
        let dir = tempfile::tempdir().unwrap();
        let gh = fake_gh(
            dir.path(),
            r#"echo '{"state":"OPEN","headRefOid":"abc","headRefName":"feat/x","baseRefName":"main","mergeable":"MERGEABLE","statusCheckRollup":[{"name":"c","status":"COMPLETED","conclusion":"SUCCESS"}]}'
"#,
        );

        let view = gh.view(12).unwrap();

        assert_eq!(view.checks, [checked("c", CheckState::Passed)]);
        let asked = std::fs::read_to_string(dir.path().join("args")).unwrap();
        assert_eq!(asked.lines().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_rollup_read_failing_for_another_reason_errs_without_the_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let gh = fake_gh(
            dir.path(),
            r#"case "$*" in
*statusCheckRollup*) echo 'GraphQL: Something went wrong while executing your query (HTTP 502)' >&2; exit 1 ;;
"pr view"*) echo '{"state":"OPEN","headRefOid":"abc","headRefName":"feat/x","baseRefName":"main","mergeable":"MERGEABLE"}' ;;
*) echo '{"workflow_runs":[],"statuses":[]}' ;;
esac
"#,
        );

        let err = gh.view(12).unwrap_err();

        assert!(format!("{err:#}").ends_with("(HTTP 502)"), "{err:#}");
        let asked = std::fs::read_to_string(dir.path().join("args")).unwrap();
        assert_eq!(asked.lines().count(), 1, "{asked}");
    }

    #[cfg(unix)]
    #[test]
    fn checks_unreadable_both_ways_name_both_refusals() {
        let dir = tempfile::tempdir().unwrap();
        let gh = fake_gh(
            dir.path(),
            r#"case "$*" in
*statusCheckRollup*) echo 'GraphQL: Resource not accessible by personal access token' >&2; exit 1 ;;
"pr view"*) echo '{"state":"OPEN","headRefOid":"abc","headRefName":"feat/x","baseRefName":"main","mergeable":"MERGEABLE"}' ;;
*) echo 'HTTP 403: Resource not accessible by personal access token' >&2; exit 1 ;;
esac
"#,
        );

        let err = gh.view(12).unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "the token can read neither statusCheckRollup (gh pr view 12 --json \
             state,headRefOid,headRefName,baseRefName,mergeable,isCrossRepository,\
             statusCheckRollup -R o/r: GraphQL: Resource not accessible by personal access \
             token) \
             nor the Actions API; give it Actions: Read-only and Commit statuses: Read-only, \
             as loopherd merge-guard says: gh api repos/o/r/actions/runs?head_sha=abc&per_page=100: \
             HTTP 403: Resource not accessible by personal access token"
        );
    }

    #[test]
    fn gh_s_runs_read_unfinished_and_failing_runs() {
        let json = r#"[
            {"databaseId":5,"workflowDatabaseId":1,"event":"pull_request","status":"queued","conclusion":"","workflowName":"docs"},
            {"databaseId":4,"workflowDatabaseId":2,"event":"pull_request","status":"completed","conclusion":"success","workflowName":"ci"},
            {"databaseId":3,"workflowDatabaseId":2,"event":"pull_request","status":"completed","conclusion":"cancelled","workflowName":"ci"},
            {"databaseId":2,"workflowDatabaseId":3,"event":"pull_request","status":"completed","conclusion":"startup_failure","workflowName":"lint"},
            {"databaseId":1,"workflowDatabaseId":4,"event":"pull_request","status":"completed","conclusion":"failure","workflowName":"release"}]"#;

        let runs = parse_runs(json).unwrap();

        assert_eq!(
            runs,
            Runs {
                unfinished: true,
                failed: vec!["lint (startup_failure)".into(), "release (failure)".into()],
                ..Runs::default()
            }
        );
        let done = parse_runs(r#"[{"databaseId":1,"workflowDatabaseId":1,"event":"pull_request","status":"completed","conclusion":"success"}]"#).unwrap();
        assert_eq!(done, Runs::default());
    }

    #[test]
    fn a_failed_run_a_newer_run_of_its_workflow_passed_no_longer_counts() {
        let json = r#"[
            {"databaseId":30,"workflowDatabaseId":1,"event":"pull_request","status":"completed","conclusion":"success","workflowName":"ci"},
            {"databaseId":20,"workflowDatabaseId":1,"event":"pull_request","status":"completed","conclusion":"failure","workflowName":"ci"},
            {"databaseId":10,"workflowDatabaseId":2,"event":"pull_request","status":"completed","conclusion":"success","workflowName":"lint"},
            {"databaseId":11,"workflowDatabaseId":2,"event":"pull_request","status":"completed","conclusion":"failure","workflowName":"lint"}]"#;

        let runs = parse_runs(json).unwrap();

        assert_eq!(runs.failed, ["lint (failure)"]);
    }

    #[test]
    fn a_passing_push_run_leaves_its_workflow_s_failed_pull_request_run_counting() {
        let json = r#"[
            {"databaseId":101,"workflowDatabaseId":1,"event":"push","status":"completed","conclusion":"success","workflowName":"ci"},
            {"databaseId":100,"workflowDatabaseId":1,"event":"pull_request","status":"completed","conclusion":"failure","workflowName":"ci"}]"#;

        let runs = parse_runs(json).unwrap();

        assert_eq!(runs.failed, ["ci (failure)"]);
    }

    #[test]
    fn a_workflow_failing_on_both_events_is_named_once() {
        let json = r#"[
            {"databaseId":101,"workflowDatabaseId":1,"event":"push","status":"completed","conclusion":"failure","workflowName":"ci"},
            {"databaseId":100,"workflowDatabaseId":1,"event":"pull_request","status":"completed","conclusion":"failure","workflowName":"ci"}]"#;

        let runs = parse_runs(json).unwrap();

        assert_eq!(runs.failed, ["ci (failure)"]);
    }

    #[test]
    fn a_cancelled_newer_run_leaves_an_older_failure_counting() {
        let json = r#"[
            {"databaseId":20,"workflowDatabaseId":1,"event":"pull_request","status":"completed","conclusion":"cancelled","workflowName":"ci"},
            {"databaseId":10,"workflowDatabaseId":1,"event":"pull_request","status":"completed","conclusion":"failure","workflowName":"ci"},
            {"databaseId":15,"workflowDatabaseId":2,"event":"pull_request","status":"completed","conclusion":"success","workflowName":"lint"}]"#;

        let runs = parse_runs(json).unwrap();

        assert_eq!(runs.failed, ["ci (failure)"]);
    }

    #[test]
    fn a_workflow_whose_newest_run_was_cancelled_reads_as_cancelled() {
        let json = r#"[
            {"databaseId":20,"workflowDatabaseId":1,"event":"pull_request","status":"completed","conclusion":"cancelled","workflowName":"ci"},
            {"databaseId":10,"workflowDatabaseId":1,"event":"pull_request","status":"completed","conclusion":"success","workflowName":"ci"},
            {"databaseId":12,"workflowDatabaseId":2,"event":"pull_request","status":"completed","conclusion":"cancelled","workflowName":"lint"},
            {"databaseId":13,"workflowDatabaseId":2,"event":"pull_request","status":"completed","conclusion":"success","workflowName":"lint"}]"#;

        let runs = parse_runs(json).unwrap();

        assert_eq!(
            runs,
            Runs {
                cancelled: vec!["ci (cancelled)".into()],
                ..Runs::default()
            }
        );
    }

    #[cfg(windows)]
    #[test]
    fn on_windows_a_land_is_refused_saying_where_it_runs() {
        let state = tempfile::tempdir().unwrap();

        let refused = claim(state.path(), "lead-h", 12).unwrap_err();

        assert_eq!(
            refused.to_string(),
            "refused: land's waiter runs on Linux and macOS only; merge with gh pr merge"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_second_claim_on_a_pr_is_refused_while_the_first_is_held() {
        let state = tempfile::tempdir().unwrap();
        let held = claim(state.path(), "lead-h", 12).unwrap();

        let second = claim(state.path(), "lead-h", 12).unwrap_err();

        assert_eq!(
            second.to_string(),
            "refused: a land of PR 12 already runs; it reports when it needs you, \
             as it does once it sees a new head: land a new head after that report"
        );
        claim(state.path(), "lead-h", 13).unwrap();
        drop(held);
        claim(state.path(), "lead-h", 12).unwrap();
    }
}
