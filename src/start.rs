//! `loopherd start`: finds the first setup step not yet done and offers it,
//! so each run answers "what next?".

use std::collections::BTreeSet;
use std::io::Write;
use std::path::Path;

use anyhow::Result;

use crate::authority::ShepherdRecord;
use crate::doctor::{Check, Status};
use crate::herd::Paths;
use crate::herdr::Herdr;
use crate::ledger::{AgentRecord, Ledger, Role};
use crate::process::Procs;
use crate::revive::LeadSkip;
use crate::shepherd_pane::Live;
use crate::trust::Trusted;
use crate::view_pane::Layout;

/// What `start` reads to find the next step.
pub struct Ground<'a> {
    pub paths: &'a Paths,
    /// The main checkout of the repo `start` runs in.
    pub repo: &'a Path,
    pub herdr: &'a dyn Herdr,
    pub procs: &'a dyn Procs,
    pub shepherd: &'a dyn ShepherdRecord,
    pub ledger: &'a dyn Ledger,
    /// Where a shepherd's tab opens; `None` outside herdr.
    pub tab: Option<TabAt>,
    pub layout: Layout,
    /// Asked only when a herd's `[worker] sandbox` is on.
    pub sandbox: crate::sandbox::Probe,
}

/// The herdr workspace a new tab opens in, and the environment its shell
/// needs to find loopherd's state and config.
pub struct TabAt {
    pub workspace: String,
    pub env: Vec<(String, String)>,
}

/// Runs another `loopherd` command for an accepted step.
pub trait Act {
    fn loopherd(&self, args: &[&str]) -> Result<i32>;
}

/// Asks a yes-or-no question; `None` off a terminal, where steps are only printed.
pub type Ask<'a> = Option<&'a mut dyn FnMut(&str) -> Result<bool>>;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Term {
    Herd,
    Member,
    Shepherd,
    Lead,
}

impl Term {
    fn gloss(self) -> &'static str {
        match self {
            Term::Herd => {
                "herd: a group of Claude agents working one repo's tasks, set by its herd file"
            }
            Term::Member => {
                "member (worker): one Claude agent of a herd, working one task in its own clone"
            }
            Term::Shepherd => {
                "shepherd: the Claude session you talk to, which feeds the herds, watches them and \
                 checks their work"
            }
            Term::Lead => {
                "lead: a Claude that runs one herd's routine loop for you, feeding and verifying \
                 its members"
            }
        }
    }
}

/// Writes lines, glossing each term the first time a line brings it up.
struct Say<'a> {
    out: &'a mut dyn Write,
    glossed: BTreeSet<Term>,
}

impl Say<'_> {
    fn line(&mut self, text: &str, terms: &[Term]) -> Result<()> {
        writeln!(self.out, "{text}")?;
        for &term in terms {
            if self.glossed.insert(term) {
                writeln!(self.out, "  {}", term.gloss())?;
            }
        }
        Ok(())
    }
}

/// Prints doctor's failures, each with its fix; `Some` exit code when there are any.
pub fn failures(checks: &[Check], out: &mut dyn Write) -> Result<Option<i32>> {
    let failed: Vec<&Check> = (checks.iter())
        .filter(|c| c.status == Status::Failure)
        .collect();
    if failed.is_empty() {
        return Ok(None);
    }
    writeln!(
        out,
        "loopherd isn't ready yet; fix these, then run `loopherd start` again:"
    )?;
    for check in failed {
        writeln!(out, "  {}: {}", check.name, check.detail)?;
        if let Some(fix) = &check.fix {
            writeln!(out, "    fix: {fix}")?;
        }
    }
    Ok(Some(1))
}

/// Prints doctor's failures and stops, else finds the first step not done
/// and offers it: asked through `ask` and run on a yes, printed without one.
pub fn run(
    ground: &Ground,
    checks: &[Check],
    ask: Ask,
    act: &dyn Act,
    out: &mut dyn Write,
) -> Result<i32> {
    if let Some(code) = failures(checks, out)? {
        return Ok(code);
    }
    let mut say = Say {
        out,
        glossed: BTreeSet::new(),
    };
    let mut herds = crate::init::herds_running(ground.paths, ground.repo)?;
    herds.sort_by_key(|herd| crate::init::feed_label(ground.paths, herd).is_some());
    if herds.is_empty() {
        say.line(
            &format!("No herd runs {} yet.", ground.repo.display()),
            &[Term::Herd],
        )?;
        return offer(
            &mut say,
            ask,
            act,
            &["init"],
            "writes its herd file, asking as it goes",
        );
    }
    let repo = ground.repo.display();
    let claude_json = &ground.paths.claude_json;
    if crate::doctor::hidden_or_unopenable(claude_json) {
        say.line(
            &format!(
                "Can't tell whether Claude trusts {repo}: {} is hidden from this sandbox.",
                claude_json.display()
            ),
            &[],
        )?;
        say.line("next: run `loopherd start` from your own shell", &[])?;
        return Ok(1);
    }
    let trusted = match crate::trust::Trust::of(ground.paths).trusts(ground.repo) {
        Ok(trusted) => trusted,
        Err(e) => {
            say.line(
                &format!("Can't tell whether Claude trusts {repo}: {e:#}"),
                &[],
            )?;
            say.line("Fix the file the error names (it must be valid JSON), then run `loopherd start` again.", &[])?;
            return Ok(1);
        }
    };
    if trusted != Trusted::Yes {
        say_untrusted(&mut say, ground.repo, &trusted)?;
        return Ok(0);
    }
    if live_shepherd(ground)? == Live::Gone {
        return offer_shepherd(&mut say, ground, ask);
    }
    let mut working = vec![];
    let mut idle = None;
    for herd in &herds {
        match next_for(ground, herd)? {
            Next::Working => working.push(herd.as_str()),
            Next::Idle(why) => idle = idle.or(Some((herd, why))),
            Next::Step(step) => return take(&mut say, ground, ask, act, herd, step),
        }
    }
    match idle {
        Some((herd, why)) if working.is_empty() => say_idle(&mut say, ground, herd, why),
        _ => done(&mut say, &working),
    }
}

fn say_untrusted(say: &mut Say, repo: &Path, trusted: &Trusted) -> Result<()> {
    let repo = repo.display();
    let (why, accept) = match trusted {
        Trusted::Misspelled(misspelling) => (
            format!(": {}", misspelling.detail()),
            format!("{};", misspelling.fix()),
        ),
        _ => (
            String::new(),
            format!("run `claude` in {repo} once and accept,"),
        ),
    };
    say.line(
        &format!("Claude doesn't trust {repo} yet, so a member started there would stop at its trust dialog{why}."),
        &[Term::Member],
    )?;
    say.line(
        &format!("next: {accept} then run `loopherd start` again"),
        &[],
    )
}

/// Where one herd of the repo stands, past the steps its herds share.
enum Next {
    Step(Step),
    /// No members, and nothing `start` could run to get one.
    Idle(Idle),
    Working,
}

enum Step {
    StartLead,
    ReviveLead(String),
    /// Revive would skip this stopped lead, for this reason.
    SkippedLead(String, LeadSkip),
    /// The herd's repo is a member's clone, which `lead` and `feed` refuse too.
    FixRepo(anyhow::Error),
    /// The queue's source failed.
    FixSource(anyhow::Error),
    /// Feed would refuse every ready task, for this reason first.
    FixRefusal(String),
    /// The members feed would start.
    Feed(Vec<String>),
}

enum Idle {
    NoQueue,
    NoTask,
}

const SOURCE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

fn next_for(ground: &Ground, herd: &str) -> Result<Next> {
    let entries = ground.ledger.entries()?;
    let repo = crate::herd::repo(ground.paths, herd)?;
    if let Err(e) = crate::spawn::refuse_clone_among(&entries, ground.ledger.host(), &repo) {
        return Ok(Next::Step(Step::FixRepo(e)));
    }
    let (leads, members): (Vec<_>, Vec<_>) = (entries.values())
        .filter(|r| !r.retired && r.herd.as_deref() == Some(herd))
        .partition(|r| r.role == Some(Role::Lead));
    if crate::herd::lead_sandbox(ground.paths, herd).is_ok()
        && let Some(step) = lead_step(ground, &leads)?
    {
        return Ok(Next::Step(step));
    }
    let resting = |idle| match members.is_empty() {
        true => Next::Idle(idle),
        false => Next::Working,
    };
    let Some(queue) = crate::herd::lead_checks(ground.paths, herd)?.1 else {
        return Ok(resting(Idle::NoQueue));
    };
    let tasks = match crate::feed::run_source(&queue, SOURCE_TIMEOUT) {
        Ok((tasks, _)) => tasks,
        Err(e) => return Ok(Next::Step(Step::FixSource(e))),
    };
    let ready = crate::feed::startable(
        ground.ledger,
        ground.paths,
        &queue,
        herd,
        &tasks,
        ground.sandbox,
    )?;
    if !ready.names.is_empty() {
        return Ok(Next::Step(Step::Feed(ready.names)));
    }
    Ok(match ready.refusals.into_iter().next() {
        Some(why) => Next::Step(Step::FixRefusal(why)),
        None => resting(Idle::NoTask),
    })
}

/// What a herd with a `[lead]` table and these unretired `leads` needs for
/// one to run.
fn lead_step(ground: &Ground, leads: &[&AgentRecord]) -> Result<Option<Step>> {
    let Some(lead) = leads.first() else {
        return Ok(Some(Step::StartLead));
    };
    let mut agents = ground.herdr.agents()?;
    crate::matching::follow_continued(ground.herdr, &mut agents, leads.iter().copied());
    let here = ground.herdr.socket();
    let runs = |lead: &AgentRecord| {
        // Only this machine's herdr can be asked, so a lead elsewhere counts as running.
        lead.hosted_elsewhere(ground.ledger.host()).is_some()
            || !lead.on_herdr(here.as_deref())
            || crate::process::live(ground.procs, lead.process).is_some()
            || crate::matching::live_agent(lead, &agents).is_some()
            || crate::matching::by_name(lead, &agents).is_some()
    };
    Ok(match leads.iter().any(|lead| runs(lead)) {
        true => None,
        false => Some(
            match crate::revive::lead_skip(ground.herdr, ground.paths, lead) {
                Some(why) => Step::SkippedLead(lead.name.clone(), why),
                None => Step::ReviveLead(lead.name.clone()),
            },
        ),
    })
}

/// Offers `herd`'s `step`, or says what to fix first.
fn take(
    say: &mut Say,
    ground: &Ground,
    ask: Ask,
    act: &dyn Act,
    herd: &str,
    step: Step,
) -> Result<i32> {
    match step {
        Step::StartLead => {
            say.line(
                &format!("Herd {herd} has a [lead] table, but no lead runs."),
                &[Term::Herd, Term::Lead],
            )?;
            let does = "starts the herd's lead in a new tab";
            offer_in_herdr(say, ground, ask, act, &["lead", herd], does)
        }
        Step::ReviveLead(lead) => {
            say.line(
                &format!(
                    "Herd {herd}'s lead {lead} isn't running, though it was never retired. To \
                     drop it instead of bringing it back, run `loopherd retire {lead}`."
                ),
                &[Term::Herd, Term::Lead],
            )?;
            let does = "resumes the lead's session";
            offer_in_herdr(say, ground, ask, act, &["revive", "--name", &lead], does)
        }
        Step::SkippedLead(lead, LeadSkip::Lost(why)) => {
            say.line(
                &format!(
                    "Herd {herd}'s lead {lead} isn't running, and `loopherd revive` can't bring \
                     it back: {why}."
                ),
                &[Term::Herd, Term::Lead],
            )?;
            let does = "drops the lead, so the next `loopherd start` can offer a new one";
            offer(say, ask, act, &["retire", &lead], does)
        }
        // Not asked: a yes to retire would drop a lead that may still resume, or runs elsewhere.
        Step::SkippedLead(lead, LeadSkip::Unproven(why)) => {
            say.line(
                &format!(
                    "Herd {herd}'s lead {lead} isn't running, and `loopherd revive` would skip \
                     it: {why}."
                ),
                &[Term::Herd, Term::Lead],
            )?;
            say.line(
                &format!(
                    "next: do that, or if the lead is gone for good, run `loopherd retire {lead}`"
                ),
                &[],
            )?;
            Ok(0)
        }
        Step::FixRepo(e) => {
            say.line(
                &format!("Herd {herd}'s repo can't be used: {e:#}"),
                &[Term::Herd],
            )?;
            say.line(
                "Set `repo` in its herd file to a main checkout, then run `loopherd start` there.",
                &[],
            )?;
            Ok(1)
        }
        Step::FixSource(e) => {
            say.line(
                &format!("Herd {herd}'s [queue] source failed: {e:#}"),
                &[Term::Herd],
            )?;
            say.line(
                &format!("Fix it (`loopherd doctor --trackers {herd}` runs it), then run `loopherd start` again."),
                &[],
            )?;
            Ok(1)
        }
        Step::FixRefusal(why) => {
            say.line(
                &format!("Herd {herd} has work ready, but feed would refuse to start a member:"),
                &[Term::Herd, Term::Member],
            )?;
            say.line(&format!("  {why}"), &[])?;
            say.line("Fix it, then run `loopherd start` again.", &[])?;
            Ok(1)
        }
        Step::Feed(ready) => {
            say.line(
                &format!(
                    "Herd {herd} has work ready for a member: {}.",
                    ready.join(", ")
                ),
                &[Term::Herd, Term::Member],
            )?;
            let does = "starts a member per ready task";
            offer_in_herdr(say, ground, ask, act, &["feed", herd], does)
        }
    }
}

fn say_idle(say: &mut Say, ground: &Ground, herd: &str, idle: Idle) -> Result<i32> {
    let (why, next) = match idle {
        Idle::NoQueue => (
            format!("Herd {herd} has no [queue] to feed members from."),
            format!(
                "next: inside herdr, start one with `loopherd add {herd} <template> <params>`, or add a [queue] (`loopherd docs herd-file`)"
            ),
        ),
        Idle::NoTask => {
            let label = crate::init::feed_label(ground.paths, herd);
            let ready = crate::init::making_ready(ground.repo, label.as_deref())?;
            (
                format!("Herd {herd} has no task ready for a member."),
                format!("next: {ready}, then run `loopherd start` again"),
            )
        }
    };
    say.line(&why, &[Term::Herd, Term::Member])?;
    say.line(&next, &[])?;
    Ok(0)
}

fn done(say: &mut Say, herds: &[&str]) -> Result<i32> {
    let subject = match herds {
        [herd] => format!("Herd {herd} is set up and working, its"),
        _ => format!("Herds {} are set up and working, their", herds.join(", ")),
    };
    say.line(
        &format!("{subject} members fed and watched by the shepherd."),
        &[Term::Herd, Term::Member, Term::Shepherd],
    )?;
    say.line("From here on, three commands:", &[])?;
    say.line(
        "  loopherd view        watch the herds and their members, and bring up the shepherd",
        &[Term::Herd, Term::Member, Term::Shepherd],
    )?;
    say.line(
        "  loopherd start       check the setup again and say what's next",
        &[],
    )?;
    say.line(
        "  loopherd docs tour   a walk through loopherd's ideas and commands",
        &[],
    )?;
    Ok(0)
}

fn live_shepherd(ground: &Ground) -> Result<Live> {
    crate::shepherd_pane::live_shepherd(ground.herdr, ground.procs, ground.shepherd)
}

fn offer_shepherd(say: &mut Say, ground: &Ground, ask: Ask) -> Result<i32> {
    say.line("No shepherd runs yet.", &[Term::Shepherd])?;
    let Some(tab) = &ground.tab else {
        say.line(
            "next: inside herdr, run `loopherd view` and press `s` to bring up the shepherd \
             beside the herd view",
            &[Term::Herd],
        )?;
        return Ok(0);
    };
    let Some(ask) = ask else {
        say.line(
            "next: run `loopherd start` on a terminal to open `loopherd view` in a new herdr tab \
             with the shepherd beside it, or run `loopherd view` and press `s`",
            &[Term::Herd],
        )?;
        return Ok(0);
    };
    if !ask("Open `loopherd view` in a new herdr tab with the shepherd beside it?")? {
        say.line(
            "Not now; run `loopherd view` and press `s` when you're ready.",
            &[],
        )?;
        return Ok(0);
    }
    let env: Vec<(&str, &str)> = (tab.env.iter())
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let (pane, unprompted) = crate::shepherd_pane::start_in_tab(
        ground.herdr,
        ground.shepherd,
        &tab.workspace,
        ground.repo,
        &env,
    )?;
    say.line(&format!("Started the shepherd in pane {pane}."), &[])?;
    if let Some(why) = unprompted {
        say.line(&format!("warning: {why}"), &[])?;
    }
    let shepherd = ground.shepherd;
    let opened = crate::view_pane::open(
        ground.herdr,
        ground.procs,
        shepherd,
        Some(&pane),
        ground.layout,
        &env,
    )?;
    if let crate::view_pane::Opened::Popup { why } = opened {
        say.line(
            &format!("Opened the herd view in the popup: {why}"),
            &[Term::Herd],
        )?;
    }
    say.line("Then run `loopherd start` again for the next step.", &[])?;
    Ok(0)
}

/// A warning per failed check, for a command that goes on regardless.
pub fn warnings(checks: &[Check]) -> Vec<String> {
    (checks.iter())
        .filter(|c| c.status == Status::Failure)
        .map(|c| {
            let fix = c
                .fix
                .as_ref()
                .map_or(String::new(), |fix| format!("; fix: {fix}"));
            format!(
                "warning: {}: {}{fix} (`loopherd start` walks you through setup)",
                c.name, c.detail
            )
        })
        .collect()
}

/// [`offer`] for a command that opens herdr tabs, so only runs inside herdr.
fn offer_in_herdr(
    say: &mut Say,
    ground: &Ground,
    ask: Ask,
    act: &dyn Act,
    args: &[&str],
    does: &str,
) -> Result<i32> {
    if ground.tab.is_none() {
        let command = format!("loopherd {}", args.join(" "));
        say.line(&format!("next: inside herdr, run {command} ({does})"), &[])?;
        return Ok(0);
    }
    offer(say, ask, act, args, does)
}

/// Offers `loopherd <args>`, which `does` what it says.
fn offer(say: &mut Say, ask: Ask, act: &dyn Act, args: &[&str], does: &str) -> Result<i32> {
    let command = format!("loopherd {}", args.join(" "));
    let Some(ask) = ask else {
        say.line(&format!("next: {command} ({does})"), &[])?;
        return Ok(0);
    };
    if !ask(&format!("Run `{command}` now? It {does}."))? {
        say.line(&format!("Not now; run `{command}` when you're ready."), &[])?;
        return Ok(0);
    }
    let code = act.loopherd(args)?;
    if code == 0 {
        say.line("Then run `loopherd start` again for the next step.", &[])?;
    }
    Ok(code)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::fs;
    use std::path::PathBuf;

    use crate::authority::{Authority, EmbeddedAuthority};
    use crate::herdr::fake::{FAKE_SOCKET, FakeHerdr};
    use crate::ledger::{MemLedger, Process};
    use crate::process::FakeProcs;
    use crate::shepherd_resume::Place;
    use crate::worktree::testing::repo_with_origin;

    struct Machine {
        _dir: tempfile::TempDir,
        in_herdr: std::cell::Cell<bool>,
        repo: PathBuf,
        paths: Paths,
        authority: EmbeddedAuthority,
    }

    fn machine() -> Machine {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let repo = repo_with_origin(&root);
        let paths = Paths::configured(&root.join("config"), &root.join("state"));
        fs::create_dir_all(paths.herds_dir()).unwrap();
        Machine {
            authority: EmbeddedAuthority::at(&root.join("state")),
            _dir: dir,
            in_herdr: std::cell::Cell::new(true),
            repo,
            paths,
        }
    }

    #[derive(Default)]
    struct Acts(RefCell<Vec<Vec<String>>>);

    impl Act for Acts {
        fn loopherd(&self, args: &[&str]) -> Result<i32> {
            self.0
                .borrow_mut()
                .push(args.iter().map(|a| a.to_string()).collect());
            Ok(0)
        }
    }

    struct Run {
        out: String,
        code: i32,
        asked: Vec<String>,
        acts: Vec<Vec<String>>,
    }

    /// `start` on `m` answering `answer` to every question; `None` is off a terminal.
    fn start(m: &Machine, herdr: &FakeHerdr, checks: &[Check], answer: Option<bool>) -> Run {
        start_with(m, herdr, &MemLedger::default(), checks, answer)
    }

    fn start_with(
        m: &Machine,
        herdr: &FakeHerdr,
        ledger: &MemLedger,
        checks: &[Check],
        answer: Option<bool>,
    ) -> Run {
        start_among(m, herdr, &FakeProcs::default(), ledger, checks, answer)
    }

    fn start_among(
        m: &Machine,
        herdr: &FakeHerdr,
        procs: &FakeProcs,
        ledger: &MemLedger,
        checks: &[Check],
        answer: Option<bool>,
    ) -> Run {
        let ground = Ground {
            paths: &m.paths,
            repo: &m.repo,
            herdr,
            procs,
            shepherd: m.authority.shepherd(),
            ledger,
            tab: m.in_herdr.get().then(|| TabAt {
                workspace: "w1".into(),
                env: vec![("XDG_STATE_HOME".into(), "/state".into())],
            }),
            layout: Layout::Stacked,
            sandbox: |_| {
                Err(crate::sandbox::Unavailable {
                    why: "bwrap isn't installed".into(),
                    fix: "install bubblewrap".into(),
                })
            },
        };
        let acts = Acts::default();
        let mut asked = vec![];
        let mut reply = |question: &str| {
            asked.push(question.to_string());
            Ok(answer.unwrap())
        };
        let ask: Ask = match answer {
            Some(_) => Some(&mut reply),
            None => None,
        };
        let mut out = vec![];
        let code = run(&ground, checks, ask, &acts, &mut out).unwrap();
        Run {
            out: String::from_utf8(out).unwrap(),
            code,
            asked,
            acts: acts.0.into_inner(),
        }
    }

    fn herdr() -> FakeHerdr {
        FakeHerdr::new(&[("w1", "main")])
    }

    #[test]
    fn with_no_herd_for_the_repo_it_offers_init_and_runs_it_on_a_yes() {
        let m = machine();

        let run = start(&m, &herdr(), &[], Some(true));

        assert_eq!(run.code, 0);
        assert!(run.out.contains("No herd runs"), "{}", run.out);
        assert_eq!(run.asked.len(), 1, "{:?}", run.asked);
        assert!(run.asked[0].starts_with("Run `loopherd init` now?"));
        assert_eq!(run.acts, vec![vec!["init".to_string()]]);
    }

    fn check(name: &str, status: Status, fix: Option<&str>) -> Check {
        Check {
            name: name.into(),
            status,
            detail: format!("{name} detail"),
            fix: fix.map(String::from),
        }
    }

    #[test]
    fn a_doctor_failure_is_printed_with_its_fix_and_stops_with_exit_1() {
        let m = machine();
        let checks = [
            check(
                "claude login",
                Status::Failure,
                Some("run `claude`, then /login"),
            ),
            check("herdr", Status::Warning, Some("upgrade herdr")),
        ];

        let run = start(&m, &herdr(), &checks, Some(true));

        assert_eq!(run.code, 1);
        assert!(
            run.out.contains(
                "  claude login: claude login detail\n    fix: run `claude`, then /login\n"
            ),
            "{}",
            run.out
        );
        assert!(!run.out.contains("herdr"), "{}", run.out);
        assert!(run.asked.is_empty() && run.acts.is_empty());
    }

    #[test]
    fn a_failed_check_becomes_a_warning_naming_its_fix_and_loopherd_start() {
        let checks = [
            check("herdr", Status::Failure, Some("start herdr")),
            check("hook", Status::Ok, None),
            check("skill", Status::Warning, Some("install-hook")),
        ];

        assert_eq!(
            warnings(&checks),
            [
                "warning: herdr: herdr detail; fix: start herdr (`loopherd start` walks you through setup)"
            ]
        );
    }

    #[test]
    fn off_a_terminal_a_step_is_printed_and_nothing_runs() {
        let m = machine();

        let run = start(&m, &herdr(), &[], None);

        assert_eq!(run.code, 0);
        assert!(run.out.contains("next: loopherd init"), "{}", run.out);
        assert!(run.acts.is_empty());
    }

    #[test]
    fn a_no_leaves_the_step_undone_and_runs_nothing() {
        let m = machine();

        let run = start(&m, &herdr(), &[], Some(false));

        assert!(
            run.out.contains("run `loopherd init` when you're ready"),
            "{}",
            run.out
        );
        assert!(run.acts.is_empty());
    }

    /// Herd `h` running `m`'s repo, its file `extra` added.
    fn herd(m: &Machine, extra: &str) {
        let file = format!(
            "repo = {:?}\n[template.t]\nparams = [\"n\"]\nprompt = \"go\"\n{extra}",
            m.repo.display().to_string()
        );
        fs::write(m.paths.herds_dir().join("h.toml"), file).unwrap();
    }

    #[test]
    fn an_untrusted_main_checkout_says_to_run_claude_there_and_accept() {
        let m = machine();
        herd(&m, "");

        let run = start(&m, &herdr(), &[], Some(true));

        assert!(
            run.out.contains(&format!(
                "run `claude` in {} once and accept",
                m.repo.display()
            )),
            "{}",
            run.out
        );
        assert!(run.asked.is_empty() && run.acts.is_empty());
    }

    #[test]
    fn a_misspelled_trust_is_named_with_the_exact_key_claude_must_hold() {
        let m = machine();
        let repo = fs::canonicalize(&m.repo).unwrap();
        let key = repo.to_str().unwrap();
        let cwd = key.replace('/', r"\");
        let config = serde_json::json!({"projects": { &cwd: {"hasTrustDialogAccepted": true} }});
        fs::create_dir_all(m.paths.claude_json.parent().unwrap()).unwrap();
        fs::write(&m.paths.claude_json, config.to_string()).unwrap();
        let trust = crate::trust::Trust::of(&m.paths).with_windows_keys();
        let mut out = vec![];
        let mut say = Say {
            out: &mut out,
            glossed: BTreeSet::new(),
        };

        say_untrusted(&mut say, &repo, &trust.trusts(&repo).unwrap()).unwrap();

        let out = String::from_utf8(out).unwrap();
        assert!(
            out.starts_with(&format!(
                "Claude doesn't trust {key} yet, so a member started there would stop at its \
                 trust dialog: it is trusted only as {cwd:?}, a spelling Claude doesn't look up.\n"
            )),
            "{out}"
        );
        assert!(
            out.ends_with(&format!(
                "next: from PowerShell or cmd, not VS Code, run `claude` in {cwd}, spelled \
                 exactly so, and accept: Claude must hold the key {key:?}; then run `loopherd \
                 start` again\n"
            )),
            "{out}"
        );
    }

    fn trust(m: &Machine) {
        crate::trust::Trust::of(&m.paths).grant(&m.repo).unwrap();
    }

    /// Herd `h`, valid, on a trusted repo.
    fn trusted_herd(m: &Machine, extra: &str) {
        herd(m, extra);
        trust(m);
    }

    #[test]
    fn with_no_shepherd_it_opens_the_view_in_a_new_tab_with_the_shepherd_beside_it() {
        let m = machine();
        trusted_herd(&m, "");
        let herdr = herdr();

        let run = start(&m, &herdr, &[], Some(true));

        assert_eq!(run.code, 0, "{}", run.out);
        let [tab] = herdr.tabs().try_into().unwrap();
        assert_eq!(
            (tab.label.as_str(), tab.cwd.as_path()),
            ("shepherd", m.repo.as_path())
        );
        let [started] = herdr.started().try_into().unwrap();
        assert_eq!(started.name, "shepherd");
        let [(entrypoint, placement, env)] = herdr.plugin_panes().try_into().unwrap();
        assert_eq!(entrypoint, "view");
        assert!(
            env.contains(&("XDG_STATE_HOME".into(), "/state".into())),
            "{env:?}"
        );
        assert!(
            matches!(placement, crate::herdr::Placement::Split { pane, .. } if pane == started.pane_id)
        );
        assert!(
            run.out.contains("shepherd: the Claude session"),
            "{}",
            run.out
        );
    }

    #[test]
    fn a_no_to_the_shepherd_opens_nothing_in_herdr() {
        let m = machine();
        trusted_herd(&m, "");
        let herdr = herdr();

        let run = start(&m, &herdr, &[], Some(false));

        assert!(run.out.contains("Not now"), "{}", run.out);
        assert_eq!(herdr.mutations(), 0);
    }

    #[test]
    fn with_a_live_shepherd_the_shepherd_step_is_done() {
        let m = machine();
        trusted_herd(&m, "");
        let herdr = herdr().with_agent("shepherd");

        let run = start(&m, &herdr, &[], Some(true));

        assert!(!run.out.contains("No shepherd"), "{}", run.out);
        assert!(herdr.tabs().is_empty());
    }

    #[test]
    fn a_recorded_shepherd_pane_is_live_unless_herdr_names_another_shepherd_there() {
        for (name, offered) in [(None, false), (Some("shepherd-caelum"), true)] {
            let m = machine();
            trusted_herd(&m, "");
            let (pid, start) = (4242, 7);
            let place = Place {
                pane: "w1:p7".into(),
                socket: FAKE_SOCKET.into(),
                process: Process { pid, start },
            };
            let shepherd = m.authority.shepherd();
            let at = std::time::SystemTime::UNIX_EPOCH;
            shepherd.record(&place, None, "s1", at).unwrap();
            let herdr = herdr().with_live_agent(name, None, "w1:p7");
            let mut procs = FakeProcs::default();
            procs.add(pid, "/usr/bin/claude", 1, start);

            let ledger = MemLedger::default();
            let run = start_among(&m, &herdr, &procs, &ledger, &[], Some(false));

            let out = &run.out;
            assert_eq!(out.contains("No shepherd runs yet."), offered, "{out}");
            assert_eq!(run.asked.len(), usize::from(offered), "{:?}", run.asked);
        }
    }

    fn record(name: &str, role: Option<Role>) -> AgentRecord {
        let mut record: AgentRecord = serde_json::from_value(serde_json::json!({
            "name": name, "pane_id": "w1:p5", "session_id": null, "repo": "/r",
            "worktree": null, "workspace": "w1", "prompt": null, "prompt_sent": true,
            "created": "2026-11-01T00:00:00Z", "herd": "h",
        }))
        .unwrap();
        record.role = role;
        record
    }

    fn ledger(records: &[AgentRecord]) -> MemLedger {
        let mut ledger = MemLedger::default();
        for record in records {
            ledger.record(record.clone()).unwrap();
        }
        ledger
    }

    const LEAD: &str = "[lead]\nprompt = \"go\"\n";

    #[test]
    fn a_lead_table_with_no_lead_offers_loopherd_lead() {
        let m = machine();
        trusted_herd(&m, LEAD);

        let run = start(&m, &herdr().with_agent("shepherd"), &[], Some(true));

        assert!(
            run.asked[0].starts_with("Run `loopherd lead h` now?"),
            "{:?}",
            run.asked
        );
        assert_eq!(run.acts, vec![vec!["lead".to_string(), "h".into()]]);
        assert!(run.out.contains("lead: a Claude that runs"), "{}", run.out);
    }

    #[test]
    fn a_running_lead_is_the_lead_step_done() {
        let m = machine();
        trusted_herd(&m, LEAD);
        let ledger = ledger(&[record("lead-h", Some(Role::Lead))]);

        let run = start_with(
            &m,
            &herdr().with_agent("shepherd").with_agent("lead-h"),
            &ledger,
            &[],
            Some(true),
        );

        assert!(!run.out.contains("no lead runs"), "{}", run.out);
        assert!(run.out.contains("Herd h has no [queue]"), "{}", run.out);
    }

    fn queue(source: &str) -> String {
        format!("[queue]\ntemplate = \"t\"\nsource = {source:?}\nmax = 2\n")
    }

    #[test]
    fn with_no_task_ready_it_says_how_to_make_one_for_a_github_tracker_and_stops() {
        let m = machine();
        trusted_herd(&m, &queue("true"));
        fs::create_dir_all(m.repo.join("docs/agents")).unwrap();
        fs::write(
            m.repo.join("docs/agents/issue-tracker.md"),
            "# Issue tracker: GitHub\n",
        )
        .unwrap();

        let run = start(&m, &herdr().with_agent("shepherd"), &[], Some(true));

        assert_eq!(run.code, 0);
        assert!(
            run.out.contains("no task ready for a member"),
            "{}",
            run.out
        );
        assert!(
            run.out
                .contains("add the `ready-for-agent` label to an open GitHub issue"),
            "{}",
            run.out
        );
        assert!(run.asked.is_empty() && run.acts.is_empty());
    }

    #[test]
    fn a_local_tracker_says_to_mark_an_issue_file_ready() {
        let m = machine();
        trusted_herd(&m, &queue("true"));
        fs::create_dir_all(m.repo.join("docs/agents")).unwrap();
        fs::write(
            m.repo.join("docs/agents/issue-tracker.md"),
            "# Issue tracker: Local Markdown\n",
        )
        .unwrap();

        let run = start(&m, &herdr().with_agent("shepherd"), &[], Some(true));

        assert!(
            run.out.contains("write an issue file under .scratch/"),
            "{}",
            run.out
        );
    }

    #[test]
    fn another_tracker_says_to_follow_its_doc() {
        let m = machine();
        trusted_herd(&m, &queue("true"));

        let run = start(&m, &herdr().with_agent("shepherd"), &[], Some(true));

        assert!(
            run.out.contains("as docs/agents/issue-tracker.md says"),
            "{}",
            run.out
        );
    }

    #[test]
    fn claimable_work_offers_loopherd_feed() {
        let m = machine();
        trusted_herd(&m, &queue("echo 7"));

        let run = start(&m, &herdr().with_agent("shepherd"), &[], Some(true));

        assert!(
            run.out.contains("Herd h has work ready for a member: "),
            "{}",
            run.out
        );
        assert!(run.out.contains("\n  member (worker): "), "{}", run.out);
        assert_eq!(run.acts, vec![vec!["feed".to_string(), "h".into()]]);
    }

    #[test]
    fn outside_herdr_feed_and_lead_are_printed_to_run_inside_it() {
        let m = machine();
        m.in_herdr.set(false);
        trusted_herd(&m, &format!("{LEAD}{}", queue("echo 7")));
        let herdr = herdr().with_agent("shepherd").with_agent("lead-h");

        let led = start(&m, &herdr, &[], Some(true));
        let ledger = ledger(&[record("lead-h", Some(Role::Lead))]);
        let fed = start_with(&m, &herdr, &ledger, &[], Some(true));

        assert!(
            led.out.contains("next: inside herdr, run loopherd lead h"),
            "{}",
            led.out
        );
        assert!(
            fed.out.contains("next: inside herdr, run loopherd feed h"),
            "{}",
            fed.out
        );
        assert!(led.acts.is_empty() && fed.acts.is_empty());
    }

    #[test]
    fn a_failing_source_is_reported_naming_doctor_trackers_and_exits_1() {
        let m = machine();
        trusted_herd(&m, &queue("exit 3"));

        let run = start(&m, &herdr().with_agent("shepherd"), &[], Some(true));

        assert_eq!(run.code, 1, "{}", run.out);
        assert!(
            run.out.contains("Herd h's [queue] source failed: "),
            "{}",
            run.out
        );
        assert!(
            run.out.contains("loopherd doctor --trackers h"),
            "{}",
            run.out
        );
    }

    #[test]
    fn a_herd_whose_repo_is_a_member_clone_is_told_to_move_it_and_its_source_never_runs() {
        let mut m = machine();
        m.repo = crate::worktree::ensure_worktree(&m.repo, "feat/x", None).unwrap();
        for lead in ["", "[lead]\nprompt = \"go\"\n"] {
            trusted_herd(&m, &format!("{}{lead}", queue("touch ran-source; echo 7")));

            let run = start(&m, &herdr().with_agent("shepherd"), &[], Some(true));

            assert_eq!(run.code, 1, "{}", run.out);
            assert!(
                run.out.contains("is a member's clone, not a main checkout"),
                "{}",
                run.out
            );
            assert!(run.acts.is_empty(), "{:?}", run.acts);
            assert!(!m.repo.join("ran-source").exists());
        }
    }

    #[test]
    fn a_herd_with_no_queue_and_no_members_says_how_to_add_one() {
        let m = machine();
        trusted_herd(&m, "");

        let run = start(&m, &herdr().with_agent("shepherd"), &[], Some(true));

        assert!(
            run.out
                .contains("Herd h has no [queue] to feed members from."),
            "{}",
            run.out
        );
        assert!(
            run.out.contains("loopherd add h <template> <params>"),
            "{}",
            run.out
        );
        assert!(!run.out.contains("set up and working"), "{}", run.out);
    }

    #[test]
    fn with_every_step_done_it_prints_the_three_commands() {
        let m = machine();
        trusted_herd(&m, &queue("true"));
        let ledger = ledger(&[record("h-7", None)]);

        let run = start_with(
            &m,
            &herdr().with_agent("shepherd"),
            &ledger,
            &[],
            Some(true),
        );

        assert_eq!(run.code, 0);
        let ending: Vec<&str> = run.out.lines().rev().take(3).collect();
        assert!(ending[2].starts_with("  loopherd view "), "{}", run.out);
        assert!(ending[1].starts_with("  loopherd start "), "{}", run.out);
        assert!(
            ending[0].starts_with("  loopherd docs tour "),
            "{}",
            run.out
        );
        assert!(run.asked.is_empty() && run.acts.is_empty());
    }

    #[test]
    fn a_term_is_glossed_once_in_a_run_however_often_it_comes_up() {
        let m = machine();
        trusted_herd(&m, &queue("true"));
        let ledger = ledger(&[record("h-7", None)]);

        let run = start_with(&m, &herdr().with_agent("shepherd"), &ledger, &[], None);

        assert!(run.out.contains("Herd h is set up") && run.out.contains("watch the herds"));
        assert_eq!(run.out.matches("\n  herd: ").count(), 1, "{}", run.out);
        assert_eq!(
            run.out.matches("\n  member (worker): ").count(),
            1,
            "{}",
            run.out
        );
    }

    /// A stopped lead of herd `h` that revive would resume: its folder and
    /// workspace are there, and its session and socket are recorded. Another
    /// folder sits beside its own.
    fn stopped_lead(m: &Machine) -> AgentRecord {
        let mut lead = record("lead-h", Some(Role::Lead));
        lead.session_id = Some("s1".into());
        lead.workspace_label = Some("main".into());
        lead.socket = Some(FAKE_SOCKET.into());
        fs::create_dir_all(lead_folder(m)).unwrap();
        fs::create_dir_all(lead_folder(m).with_file_name("h-7")).unwrap();
        lead
    }

    fn lead_folder(m: &Machine) -> PathBuf {
        crate::worktree::worktree_path(&m.repo, "lead-h")
    }

    #[test]
    fn a_lead_herdr_no_longer_lists_offers_to_revive_it() {
        let m = machine();
        trusted_herd(&m, LEAD);
        let ledger = ledger(&[stopped_lead(&m)]);

        let run = start_with(
            &m,
            &herdr().with_agent("shepherd"),
            &ledger,
            &[],
            Some(true),
        );

        assert!(run.out.contains("lead lead-h isn't running"), "{}", run.out);
        assert!(run.out.contains("loopherd retire lead-h"), "{}", run.out);
        assert_eq!(run.acts, [["revive", "--name", "lead-h"]]);
    }

    #[test]
    fn a_stopped_lead_revive_could_never_resume_is_offered_retire_with_the_reason() {
        let m = machine();
        trusted_herd(&m, LEAD);
        let mut no_workspace = stopped_lead(&m);
        no_workspace.workspace = "w7".into();
        let mut no_session = stopped_lead(&m);
        no_session.session_id = None;
        let no_folder = stopped_lead(&m);
        let folder_gone = format!("cwd {} is gone", lead_folder(&m).display());

        for (lead, why) in [
            (no_workspace, "workspace w7 (main) gone"),
            (no_session, "no session ID recorded"),
            (no_folder, folder_gone.as_str()),
        ] {
            if why == folder_gone {
                fs::remove_dir(lead_folder(&m)).unwrap();
            }
            let run = start_with(
                &m,
                &herdr().with_agent("shepherd"),
                &ledger(&[lead]),
                &[],
                Some(true),
            );

            assert!(run.out.contains(why), "{why}: {}", run.out);
            assert_eq!(run.acts, [["retire", "lead-h"]], "{why}");
        }
    }

    /// `start` on a stopped `lead` that revive would skip but that may still
    /// resume: says `why`, names retire, and asks nothing.
    fn assert_told_unasked(m: &Machine, lead: &AgentRecord, why: &str) {
        let run = start_with(
            m,
            &herdr().with_agent("shepherd"),
            &ledger(std::slice::from_ref(lead)),
            &[],
            Some(true),
        );

        assert!(
            run.asked.is_empty() && run.acts.is_empty(),
            "{why}: {:?}",
            run.asked
        );
        assert!(run.out.contains(why), "{why}: {}", run.out);
        assert!(run.out.contains("`loopherd retire lead-h`"), "{}", run.out);
    }

    #[test]
    fn a_stopped_lead_whose_workspace_revive_cant_vouch_for_is_told_both_ways_on_unasked() {
        let m = machine();
        trusted_herd(&m, LEAD);
        let mut lead = stopped_lead(&m);
        lead.socket = None;
        lead.workspace_label = None;

        assert_told_unasked(&m, &lead, "loopherd revive --name lead-h --same-workspace");
    }

    #[test]
    fn a_stopped_lead_with_no_socket_isnt_offered_retire_for_what_another_herdr_may_have() {
        let m = machine();
        trusted_herd(&m, LEAD);
        let mut unsure = stopped_lead(&m);
        unsure.socket = None;
        let mut no_workspace = unsure.clone();
        no_workspace.workspace = "w7".into();
        let mut relabeled = unsure.clone();
        relabeled.workspace = String::new();
        relabeled.workspace_label = Some("old".into());
        let mut no_session = unsure;
        no_session.session_id = None;

        for (lead, why) in [
            (no_workspace, "workspace w7 (main) gone"),
            (relabeled, "label its workspace old again"),
            (no_session, "no session ID recorded"),
        ] {
            assert_told_unasked(&m, &lead, why);
            assert_told_unasked(&m, &lead, "no herdr socket is recorded");
        }
    }

    #[test]
    fn a_stopped_lead_whose_folder_isnt_shown_to_be_gone_isnt_offered_retire() {
        let m = machine();
        trusted_herd(&m, LEAD);
        let lead = stopped_lead(&m);
        let folders = lead_folder(&m).parent().unwrap().to_path_buf();

        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            use std::os::unix::fs::PermissionsExt;
            let mode = |mode| fs::set_permissions(&folders, fs::Permissions::from_mode(mode));
            mode(0o000).unwrap();
            let told = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                assert_told_unasked(&m, &lead, "can't be read: Permission denied")
            }));
            mode(0o755).unwrap();
            told.unwrap();
        }

        // What an unmounted disk leaves: its mount point, empty, or not even that.
        fs::remove_dir_all(&folders).unwrap();
        assert_told_unasked(&m, &lead, "mount it");
        fs::create_dir(&folders).unwrap();
        assert_told_unasked(&m, &lead, "mount it");

        fs::write(lead_folder(&m), "").unwrap();
        assert_told_unasked(&m, &lead, "isn't a folder");

        // Moved to a disk that isn't mounted, and linked back.
        fs::remove_file(lead_folder(&m)).unwrap();
        std::os::unix::fs::symlink(folders.join("unmounted/lead-h"), lead_folder(&m)).unwrap();
        assert_told_unasked(&m, &lead, "links to");

        fs::remove_dir_all(&folders).unwrap();
        fs::write(&folders, "").unwrap();
        assert_told_unasked(&m, &lead, "make it a readable folder again");
    }

    #[test]
    fn another_herds_stopped_lead_is_not_offered_revive() {
        let m = machine();
        trusted_herd(&m, LEAD);
        let mut other = stopped_lead(&m);
        other.herd = Some("other".into());

        let run = start_with(
            &m,
            &herdr().with_agent("shepherd"),
            &ledger(&[other]),
            &[],
            Some(true),
        );

        assert_eq!(run.acts, [["lead", "h"]], "{}", run.out);
    }

    #[test]
    fn a_lead_with_a_live_process_herdr_doesnt_list_counts_as_running() {
        let m = machine();
        trusted_herd(&m, LEAD);
        let mut lead = stopped_lead(&m);
        lead.process = Some(crate::ledger::Process {
            pid: 30,
            start: 300,
        });

        let run = start_among(
            &m,
            &herdr().with_agent("shepherd"),
            &FakeProcs::pane(),
            &ledger(&[lead]),
            &[],
            Some(true),
        );

        assert!(run.out.contains("Herd h has no [queue]"), "{}", run.out);
        assert!(run.acts.is_empty(), "{:?}", run.acts);
    }

    #[test]
    fn a_lead_on_another_host_or_herdr_counts_as_running() {
        let m = machine();
        trusted_herd(&m, LEAD);
        let mut on_a_host = record("lead-h", Some(Role::Lead));
        on_a_host.host = Some("laptop".into());
        let mut on_a_herdr = record("lead-h", Some(Role::Lead));
        on_a_herdr.socket = Some("/run/other/herdr.sock".into());

        for lead in [on_a_host, on_a_herdr] {
            let run = start_with(
                &m,
                &herdr().with_agent("shepherd"),
                &ledger(&[lead]),
                &[],
                Some(true),
            );

            assert!(run.out.contains("Herd h has no [queue]"), "{}", run.out);
            assert!(run.acts.is_empty(), "{:?}", run.acts);
        }
    }

    #[test]
    fn a_claude_json_hidden_by_a_sandbox_says_to_run_start_outside_it() {
        let m = machine();
        trusted_herd(&m, "");
        fs::remove_file(&m.paths.claude_json).unwrap();
        std::os::unix::fs::symlink("/dev/null", &m.paths.claude_json).unwrap();

        let run = start(&m, &herdr(), &[], Some(true));

        assert_eq!(run.code, 1);
        assert!(
            run.out.contains("is hidden from this sandbox"),
            "{}",
            run.out
        );
        assert!(
            run.out.contains("run `loopherd start` from your own shell"),
            "{}",
            run.out
        );
        assert!(!run.out.contains("JSON"), "{}", run.out);
    }

    #[test]
    fn work_feed_would_refuse_says_why_instead_of_offering_feed() {
        let m = machine();
        trusted_herd(
            &m,
            &format!(
                "branch = \"fix/{{n}}\"\n{}[worker]\nsandbox = \"require\"\n",
                queue("echo 7")
            ),
        );

        let run = start(&m, &herdr().with_agent("shepherd"), &[], Some(true));

        assert_eq!(run.code, 1, "{}", run.out);
        assert!(run.acts.is_empty(), "{:?}", run.acts);
        assert!(
            run.out.contains("feed would refuse") && run.out.contains("bwrap isn't installed"),
            "{}",
            run.out
        );
    }

    /// Herd `name` running `m`'s repo, its queue printing `source`'s output.
    fn queued_herd(m: &Machine, name: &str, default: &str, source: &str) {
        let file = format!(
            "repo = {:?}\n{default}\n[template.t]\nparams = [\"n\"]\nprompt = \"go\"\n{}",
            m.repo.display().to_string(),
            queue(source)
        );
        fs::write(m.paths.herds_dir().join(format!("{name}.toml")), file).unwrap();
    }

    fn github_tracker(m: &Machine) {
        fs::create_dir_all(m.repo.join("docs/agents")).unwrap();
        fs::write(
            m.repo.join("docs/agents/issue-tracker.md"),
            "# Issue tracker: GitHub\n",
        )
        .unwrap();
    }

    #[test]
    fn a_non_default_herds_ready_task_needs_its_herd_label_too() {
        let m = machine();
        trust(&m);
        let hint = |tracker: &str| {
            let run = start(&m, &herdr().with_agent("shepherd"), &[], Some(true));
            assert!(run.out.contains(tracker), "{}", run.out);
            run.out
        };

        queued_herd(&m, "web", "default = false", "true");
        hint("labelled `herd:web`");
        github_tracker(&m);
        hint("add the `ready-for-agent` and `herd:web` labels to an open GitHub issue");

        queued_herd(&m, "web", "default = true", "true");
        assert!(!hint("add the `ready-for-agent` label to").contains("herd:web"));

        queued_herd(&m, "web", "", "true");
        assert!(!hint("add the `ready-for-agent` label to").contains("herd:web"));
    }

    #[test]
    fn a_prose_triage_label_is_named_as_the_doc_error_before_a_task_is_made_ready() {
        for (tracker, named) in [("GitHub", "GitHub"), ("Local Markdown", "local")] {
            for (role, cell) in [
                ("ready-for-agent", "Ready list"),
                ("needs-info", "A comment"),
            ] {
                let m = machine();
                trusted_herd(&m, &queue("true"));
                let docs = m.repo.join("docs/agents");
                fs::create_dir_all(&docs).unwrap();
                fs::write(
                    docs.join("issue-tracker.md"),
                    format!("# Issue tracker: {tracker}\n"),
                )
                .unwrap();
                fs::write(
                    docs.join("triage-labels.md"),
                    format!("| `{role}` | {cell} |\n"),
                )
                .unwrap();

                let run = start(&m, &herdr().with_agent("shepherd"), &[], Some(true));

                assert_eq!(run.code, 0, "{}", run.out);
                let next = format!(
                    "next: docs/agents/triage-labels.md maps {role} to {cell:?}, which isn't \
                     one label, and a {named} tracker's commands need its label; name one label \
                     there, then run `loopherd start` again"
                );
                assert!(run.out.contains(&next), "{}", run.out);
                assert!(!run.out.contains("(fill in)"), "{}", run.out);
            }
        }
    }

    #[test]
    fn an_unset_default_beside_the_repos_default_herd_needs_the_herd_label() {
        let m = machine();
        trust(&m);
        github_tracker(&m);
        queued_herd(&m, "app", "", "true");
        queued_herd(&m, "main", "default = true", "true");

        assert_eq!(
            crate::init::feed_label(&m.paths, "app").as_deref(),
            Some("herd:app")
        );
        let run = start(&m, &herdr().with_agent("shepherd"), &[], Some(true));
        assert!(
            run.out.contains("Herd main has no task ready"),
            "{}",
            run.out
        );
    }

    #[test]
    fn a_second_herds_ready_work_is_offered_when_the_first_has_none() {
        let m = machine();
        trust(&m);
        queued_herd(&m, "app", "default = true", "true");
        queued_herd(&m, "web", "default = false", "echo 7");

        let run = start(&m, &herdr().with_agent("shepherd"), &[], Some(true));

        assert_eq!(run.acts, [["feed", "web"]]);
    }

    #[test]
    fn one_herd_at_work_is_enough_when_another_has_no_task_ready() {
        let m = machine();
        trust(&m);
        queued_herd(&m, "app", "default = true", "true");
        queued_herd(&m, "h", "default = false", "true");
        let ledger = ledger(&[record("h-7", None)]);

        let run = start_with(
            &m,
            &herdr().with_agent("shepherd"),
            &ledger,
            &[],
            Some(true),
        );

        assert!(
            run.out.contains("Herd h is set up and working"),
            "{}",
            run.out
        );
    }
}
