//! Keeps the expiring gh token a lead uses renewed (D512).
//!
//! gh renews such a token itself, when it has under [`LEEWAY`] left, but not
//! where it can't write its state folder, as in a lead's sandbox. So the lead's
//! broker, outside the sandbox, runs `gh auth token` often enough that one of its
//! runs renews each token. loopherd reads only what gh says on stderr, which never
//! holds the token.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::time::{Duration, SystemTime};

use crate::herd::{MergeGuard, Paths};
use crate::shell::run_within;

/// How long before its expiry gh renews a token: `refreshExpiryLeeway` in its
/// `internal/config/refreshable.go`.
const LEEWAY: Duration = Duration::from_secs(10 * 60);

/// gh waits a minute for another gh's renewal, then leaves the token as it is
/// while it has longer than this left: `lockTimeoutRefreshLeeway` there.
const LOCK_LEEWAY: Duration = Duration::from_secs(2 * 60);

/// Three runs fit in [`LEEWAY`], so one that fails leaves others before the expiry.
const EVERY: Duration = Duration::from_secs(3 * 60);

/// Longer than gh 2.108 can take up to storing a renewed token: a minute for its
/// lock, two for the exchange, and one for each of the keyring calls around it.
const LIMIT: Duration = Duration::from_secs(15 * 60);

/// What gh prints beside a token that expires.
const EXPIRES: &str = "This token will expire";

/// The most of what gh said that a report repeats.
const SAID_CHARS: usize = 600;

/// How a broker has gh renew its lead's token.
#[derive(Debug, Clone)]
pub struct Renewing {
    pub program: PathBuf,
    /// How long after a run ends the next begins, by the wall clock, so a
    /// machine that slept through it runs one on waking.
    pub every: Duration,
    /// How long a run gets before it is killed.
    pub limit: Duration,
}

impl Default for Renewing {
    fn default() -> Self {
        Renewing {
            program: "gh".into(),
            every: EVERY,
            limit: LIMIT,
        }
    }
}

/// How a broker with `leash` renews its lead's token. `None` for a leashed one,
/// which a test or a trial run started: its temp state folder is where gh keeps
/// the lock of a renewal, so its gh could spend the human's refresh token
/// beside another gh, which can log the human out.
pub fn renewing(leash: Option<u32>) -> Option<Renewing> {
    leash.is_none().then(Renewing::default)
}

/// Whose token a broker renews: a login, or gh's active account.
pub type Account = Option<String>;

/// The account whose token `herd`'s lead uses on this host. `None` when the
/// lead has a fixed token of its own, or that can't be told.
pub fn account(paths: &Paths, herd: &str) -> Option<Account> {
    match crate::herd::merge_guard(paths, herd) {
        Ok(Some(MergeGuard::Credentials)) | Err(_) => None,
        Ok(_) => {
            // An unreadable config.toml is doctor's to report.
            let local =
                crate::config::read(&paths.config_dir().join("config.toml")).unwrap_or_default();
            Some(crate::herd::gh_account::on_this_host(paths, &local, herd))
        }
    }
}

/// The renewals of one lead's token, one gh at a time.
pub struct Renewals {
    how: Renewing,
    /// When the last run ended, or was passed over.
    ended: Option<SystemTime>,
    run: Option<Receiver<Token>>,
    account: Account,
    /// Whether `account`'s token was last seen to be one that expires.
    expiring: bool,
    /// How many runs in a row failed.
    failures: u32,
    /// Whether the failure under way was reported.
    reported: bool,
}

impl Renewals {
    pub fn new(how: Renewing) -> Renewals {
        Renewals {
            how,
            ended: None,
            run: None,
            account: None,
            expiring: false,
            failures: 0,
            reported: false,
        }
    }

    pub fn running(&self) -> bool {
        self.run.is_some()
    }

    /// Begins a run when one is due, for the account `whose` gives, and takes
    /// in one that ended. Never waits on gh. Returns why the token couldn't be
    /// renewed, once until it is, and from the second failure in a row: the
    /// first may only be a machine that woke before its network did. A hung gh
    /// and a login GitHub rejected are reported at once.
    pub fn tick(&mut self, whose: impl FnOnce() -> Option<Account>) -> Option<String> {
        let Some(run) = &self.run else {
            if self.due() {
                self.begin(whose());
            }
            return None;
        };
        let token = match run.try_recv() {
            Ok(token) => token,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Token::Unasked,
        };
        self.run = None;
        self.ended = Some(SystemTime::now());
        let why = self.judge(token)?;
        let whose = match &self.account {
            Some(login) => format!("gh's token for {login}"),
            None => "the token of gh's active account".into(),
        };
        let expires = if self.expiring { ", which expires" } else { "" };
        let why = why.trim_end_matches('.');
        Some(format!("{whose}{expires}: {why}."))
    }

    fn due(&self) -> bool {
        self.ended.is_none_or(|at| {
            // Err when the clock was set back since.
            at.elapsed().map_or(true, |since| since >= self.how.every)
        })
    }

    fn begin(&mut self, whose: Option<Account>) {
        let Some(account) = whose else {
            self.ended = Some(SystemTime::now());
            return;
        };
        if account != self.account {
            (self.expiring, self.failures, self.reported) = (false, 0, false);
            self.account = account.clone();
        }
        let (done, run) = channel();
        let how = self.how.clone();
        // On a thread nobody joins, so a broker that stops leaves gh to finish its renewal.
        let started = std::thread::Builder::new().spawn(move || {
            let _ = done.send(renew(&how, account.as_deref()));
        });
        match started {
            Ok(_) => self.run = Some(run),
            Err(_) => self.ended = Some(SystemTime::now()),
        }
    }

    /// Why `token` is a failure to report, if it is one not reported yet.
    fn judge(&mut self, token: Token) -> Option<String> {
        let why = match token {
            Token::Unasked => return None,
            Token::Lasting | Token::Fresh => {
                self.expiring = matches!(token, Token::Fresh);
                (self.failures, self.reported) = (0, false);
                return None;
            }
            Token::Unknown(_) if !self.expiring => return None,
            // Only a failure if the token goes on unrenewed, which a later run tells.
            Token::Due => {
                self.expiring = true;
                self.failures += 1;
                return None;
            }
            // Its limit outlasts any wait for a network, so one is enough.
            Token::Hung(why) => {
                self.failures += 1;
                why
            }
            // GitHub answered, and the next run finds no login to say this of.
            Token::Rejected(why) => {
                self.expiring = true;
                self.failures += 1;
                why
            }
            Token::Stale(why) => {
                self.expiring = true;
                why
            }
            Token::Unknown(why) => why,
        };
        self.failures += 1;
        (self.failures > 1 && !std::mem::replace(&mut self.reported, true)).then_some(why)
    }
}

/// What a run of `gh auth token` shows of the token.
#[derive(Debug, PartialEq, Eq)]
enum Token {
    /// There's no gh to run.
    Unasked,
    /// One that doesn't expire.
    Lasting,
    /// An expiring one that needs no renewal now.
    Fresh,
    /// An expiring one gh should have renewed, and didn't say why not: another gh
    /// may be renewing it.
    Due,
    /// An expiring one gh couldn't renew, and why.
    Stale(String),
    /// One whose renewal GitHub refused for good, as gh said. gh drops the login.
    Rejected(String),
    /// gh was killed at its limit, which doesn't tell whether the token expires.
    Hung(String),
    /// gh gave none, and said why, which doesn't tell whether it had one that
    /// expires: it is older than `--user`, say, or not logged in.
    Unknown(String),
}

fn renew(how: &Renewing, account: Option<&str>) -> Token {
    match ask(&how.program, account, &[], how.limit) {
        Ok(Some(output)) => token_in(&output, SystemTime::now()),
        Ok(None) => Token::Hung(format!(
            "gh auth token didn't finish within {}",
            humantime::format_duration(how.limit)
        )),
        Err(e) if crate::github::is_not_found(&e) => Token::Unasked,
        Err(e) => Token::Unknown(format!("gh auth token didn't run: {e:#}")),
    }
}

/// Whether `program`, a gh, holds a token that expires for `account`, asked
/// without renewing it, so it is safe to kill at `limit`. An older gh, which
/// doesn't know the flag, has none.
pub fn expires(program: &Path, account: Option<&str>, limit: Duration) -> bool {
    let asked = ask(program, account, &["--no-refresh"], limit);
    matches!(asked, Ok(Some(output)) if output.status.success()
        && String::from_utf8_lossy(&output.stderr).contains(EXPIRES))
}

fn ask(
    program: &Path,
    account: Option<&str>,
    flags: &[&str],
    limit: Duration,
) -> anyhow::Result<Option<Output>> {
    let mut gh = Command::new(program);
    gh.args(["auth", "token"]).args(flags);
    if let Some(login) = account {
        gh.args(["--user", login]);
    }
    gh.current_dir(crate::dirs::lasting(crate::dirs::env))
        .env("GH_PROMPT_DISABLED", "1")
        // gh would answer with these in place of the stored token.
        .env_remove("GH_TOKEN")
        .env_remove("GITHUB_TOKEN");
    let output = run_within(&mut gh, limit)?;
    // The token goes no further than this.
    Ok(output.map(|output| Output {
        stdout: vec![],
        ..output
    }))
}

/// What `gh auth token` ending at `now` with `output` shows. A renewal that
/// failed for a passing reason still ends well, printing the old token.
fn token_in(output: &Output, now: SystemTime) -> Token {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let (expiry, said): (Vec<&str>, Vec<&str>) = (stderr.lines())
        .map(|line| line.trim_start_matches(|c: char| !c.is_alphanumeric()))
        .filter(|line| !line.is_empty())
        .partition(|line| line.starts_with(EXPIRES));
    let said: String = said.join("; ").chars().take(SAID_CHARS).collect();
    if !output.status.success() {
        let rejected = stderr.contains("has expired") || stderr.contains("rejected");
        return match rejected {
            // gh couldn't tell whether another gh had just renewed it.
            true if stderr.contains("kept the stored credential") => Token::Stale(said),
            true => Token::Rejected(said),
            false => Token::Unknown(said),
        };
    }
    let Some(expiry) = expiry.first() else {
        return Token::Lasting;
    };
    let at = (expiry.split_once(" on ")).and_then(|(_, rest)| rest.split(',').next());
    let Some(at) = at.and_then(|at| humantime::parse_rfc3339(at).ok()) else {
        return match said.is_empty() {
            true => Token::Fresh,
            false => Token::Stale(said),
        };
    };
    let left = at.duration_since(now).unwrap_or_default();
    match said.is_empty() {
        _ if left > LEEWAY => Token::Fresh,
        false => Token::Stale(said),
        // gh from before 2.107 doesn't say that asking GitHub failed.
        true if left <= LOCK_LEEWAY => Token::Stale(format!(
            "gh left it to expire at {}",
            humantime::format_rfc3339_seconds(at)
        )),
        true => Token::Due,
    }
}

#[cfg(all(test, unix))]
pub mod testing {
    use super::*;

    /// A stand-in gh in `dir` that notes its arguments in `args`, a line per
    /// run, then runs `script`.
    pub fn gh(dir: &Path, script: &str) -> PathBuf {
        let program = dir.join("gh");
        let script = format!(
            "#!/bin/sh\necho \"$@\" >> '{}'\n{script}\n",
            dir.join("args").display()
        );
        crate::test_fakes::executable(&program, script);
        program
    }

    /// The arguments of each run of [`gh`] so far.
    pub fn runs(dir: &Path) -> Vec<String> {
        let args = std::fs::read_to_string(dir.join("args")).unwrap_or_default();
        args.lines().map(str::to_string).collect()
    }

    /// The script of a gh whose expiring token has `left` to go, that says
    /// `warning` too.
    pub fn expiring(left: Duration, warning: &str) -> String {
        let at = humantime::format_rfc3339_seconds(SystemTime::now() + left);
        let warn = match warning {
            "" => String::new(),
            warning => format!("echo '! {warning}' >&2\n"),
        };
        format!(
            "echo '! {EXPIRES} on {at}, or may be revoked before that time as a result of an \
             expected refresh.' >&2\necho gho_secret\n{warn}"
        )
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::time::Instant;

    use super::testing::{expiring, gh, runs};
    use super::*;

    const HOUR: Duration = Duration::from_secs(60 * 60);
    const MINUTE: Duration = Duration::from_secs(60);
    const COULDNT: &str = "Could not refresh the token of account acme on github.com: timeout.";

    fn renewals(program: PathBuf) -> Renewals {
        Renewals::new(Renewing {
            program,
            every: Duration::ZERO,
            limit: MINUTE,
        })
    }

    /// Runs gh once as `account` and gives what it leaves to report.
    fn run_once(renewals: &mut Renewals, account: Option<&str>) -> Option<String> {
        assert_eq!(renewals.tick(|| Some(account.map(str::to_string))), None);
        assert!(renewals.running(), "no run began");
        let given_up = Instant::now() + MINUTE;
        while renewals.running() {
            assert!(Instant::now() < given_up, "the run never ended");
            let report = renewals.tick(|| unreachable!("a run is under way"));
            if report.is_some() {
                return report;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        None
    }

    #[test]
    fn gh_is_asked_for_the_herds_account_or_its_active_one() {
        let dir = tempfile::tempdir().unwrap();
        let mut renewals = renewals(gh(dir.path(), &expiring(8 * HOUR, "")));

        assert_eq!(run_once(&mut renewals, Some("acme")), None);
        assert_eq!(run_once(&mut renewals, None), None);

        assert_eq!(runs(dir.path()), ["auth token --user acme", "auth token"]);
    }

    #[test]
    fn a_failing_renewal_is_reported_once_until_one_works() {
        let dir = tempfile::tempdir().unwrap();
        let failing = expiring(5 * MINUTE, COULDNT);
        let mut renewals = renewals(gh(dir.path(), &failing));

        assert_eq!(run_once(&mut renewals, Some("acme")), None, "one may pass");
        let report = run_once(&mut renewals, Some("acme"));

        assert_eq!(
            report.as_deref(),
            Some(
                "gh's token for acme, which expires: Could not refresh the token of account acme \
                 on github.com: timeout."
            )
        );
        assert_eq!(run_once(&mut renewals, Some("acme")), None);
        gh(dir.path(), &expiring(8 * HOUR, ""));
        assert_eq!(run_once(&mut renewals, Some("acme")), None);
        gh(dir.path(), &failing);
        assert_eq!(run_once(&mut renewals, Some("acme")), None);
        assert_eq!(run_once(&mut renewals, Some("acme")), report);
    }

    #[test]
    fn a_login_gh_dropped_is_reported_though_gh_then_says_only_that_it_has_none() {
        let dir = tempfile::tempdir().unwrap();
        let none = "echo 'no oauth token found for github.com account acme' >&2; exit 1";
        let mut renewals = renewals(gh(dir.path(), none));

        assert_eq!(run_once(&mut renewals, Some("acme")), None, "never had one");
        gh(dir.path(), &expiring(8 * HOUR, ""));
        assert_eq!(run_once(&mut renewals, Some("acme")), None);
        gh(dir.path(), none);
        assert_eq!(run_once(&mut renewals, Some("acme")), None);
        let report = run_once(&mut renewals, Some("acme")).unwrap();

        assert!(report.ends_with("no oauth token found for github.com account acme."));
        assert_eq!(run_once(&mut renewals, Some("acme")), None);
    }

    #[test]
    fn a_login_github_rejects_is_reported_at_once_with_its_reason() {
        let dir = tempfile::tempdir().unwrap();
        // As gh 2.108 says it, dropping the login, so that its next run finds none.
        let rejected = "echo '! The refresh token of account acme on github.com was rejected, so \
                        gh removed the stored credential.' >&2\n\
                        echo 'the token for github.com has expired for account acme' >&2; exit 1";
        let mut renewals = renewals(gh(dir.path(), rejected));

        let report = run_once(&mut renewals, Some("acme")).unwrap();

        assert!(report.contains("was rejected, so gh removed"), "{report}");
        let none = "echo 'no oauth token found for github.com account acme' >&2; exit 1";
        gh(dir.path(), none);
        assert_eq!(run_once(&mut renewals, Some("acme")), None);
        assert_eq!(run_once(&mut renewals, Some("acme")), None);
    }

    #[test]
    fn a_gh_that_doesnt_say_a_renewal_failed_is_reported_before_the_token_ends() {
        let dir = tempfile::tempdir().unwrap();
        let mut renewals = renewals(gh(dir.path(), &expiring(5 * MINUTE, "")));
        assert_eq!(run_once(&mut renewals, Some("acme")), None);

        gh(dir.path(), &expiring(MINUTE, ""));
        let report = run_once(&mut renewals, Some("acme")).unwrap();

        assert!(report.contains("gh left it to expire at"), "{report}");
    }

    #[test]
    fn no_gh_an_older_gh_and_a_lasting_token_report_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut missing = renewals(dir.path().join("gh"));
        assert_eq!(run_once(&mut missing, Some("acme")), None);

        for script in [
            "echo 'unknown flag: --user' >&2; exit 1",
            "echo gho_secret",
            "echo 'gh: warning about something else' >&2; echo gho_secret",
        ] {
            let mut renewals = renewals(gh(dir.path(), script));
            assert_eq!(run_once(&mut renewals, Some("acme")), None, "{script}");
        }
    }

    #[test]
    fn a_gh_that_hangs_is_reported_once_its_time_is_up() {
        let dir = tempfile::tempdir().unwrap();
        let mut renewals = Renewals::new(Renewing {
            program: gh(dir.path(), "exec sleep 600"),
            every: Duration::ZERO,
            limit: Duration::from_millis(100),
        });

        let report = run_once(&mut renewals, None);

        assert_eq!(
            report.as_deref(),
            Some("the token of gh's active account: gh auth token didn't finish within 100ms.")
        );
    }

    #[test]
    fn a_leashed_broker_renews_nothing() {
        assert!(renewing(None).is_some());
        assert!(renewing(Some(1)).is_none());
    }

    #[test]
    fn a_lead_left_alone_has_no_gh_run() {
        let dir = tempfile::tempdir().unwrap();
        let mut renewals = renewals(gh(dir.path(), "echo gho_secret"));

        assert_eq!(renewals.tick(|| None), None);

        assert!(!renewals.running());
    }

    #[test]
    fn what_gh_says_tells_a_token_it_couldnt_renew_from_one_it_left_for_now() {
        let now = SystemTime::now();
        let said = |code: i32, stderr: String| {
            use std::os::unix::process::ExitStatusExt;
            let output = Output {
                status: std::process::ExitStatus::from_raw(code << 8),
                stdout: vec![],
                stderr: stderr.into_bytes(),
            };
            token_in(&output, now)
        };
        let expiry = |left: Duration| {
            let at = humantime::format_rfc3339_seconds(now + left);
            format!("! {EXPIRES} on {at}, or may be revoked before that time.\n")
        };

        assert_eq!(said(0, expiry(HOUR)), Token::Fresh);
        assert_eq!(said(0, expiry(HOUR) + "! other\n"), Token::Fresh);
        assert_eq!(said(0, expiry(5 * MINUTE)), Token::Due, "another gh's");
        assert!(matches!(said(0, expiry(MINUTE)), Token::Stale(_)));
        assert_eq!(
            said(0, expiry(5 * MINUTE) + "! Skipped refreshing\n"),
            Token::Stale("Skipped refreshing".into())
        );
        let undated = format!("! {EXPIRES}, or may be revoked at any time.\n");
        assert_eq!(said(0, undated.clone()), Token::Fresh);
        assert_eq!(said(0, undated + "! no\n"), Token::Stale("no".into()));
        let refused = "the token for github.com has expired; please run 'gh auth login'";
        assert_eq!(said(1, refused.into()), Token::Rejected(refused.into()));
        let kept =
            format!("! The refresh token was rejected. gh kept the stored credential.\n{refused}");
        assert!(matches!(said(1, kept), Token::Stale(_)), "another gh's");
    }

    #[test]
    fn a_token_is_seen_to_expire_without_being_renewed() {
        let dir = tempfile::tempdir().unwrap();
        let expires = |script: &str| super::expires(&gh(dir.path(), script), Some("acme"), MINUTE);

        assert!(expires(&expiring(HOUR, "")));
        assert!(!expires("echo gho_secret"));
        assert!(!expires("echo 'unknown flag: --no-refresh' >&2; exit 1"));

        assert_eq!(
            runs(dir.path())[0],
            "auth token --no-refresh --user acme",
            "gh never renews under --no-refresh"
        );
        assert!(!super::expires(&dir.path().join("none"), None, MINUTE));
    }
}
