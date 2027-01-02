//! Open pull requests on GitHub, asked through the GitHub CLI (`gh`).

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::pr_link::{PrHead, PrHeads};
use crate::shell::run_within;
use crate::worktree::remote_timeout;

/// A click waits on this lookup, so it gets a short deadline of its own.
const HEAD_TIMEOUT: Duration = Duration::from_secs(5);

/// A watch's poll waits on each merge lookup.
const MERGES_TIMEOUT: Duration = Duration::from_secs(10);

/// A pull request on GitHub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pr {
    pub number: u64,
    pub url: String,
}

/// The first `http(s)://…/pull/<n>` link in `text`: a `done` report names
/// the member's own PR before any it built on.
pub fn first_pr_link(text: &str) -> Option<Pr> {
    text.split_whitespace().find_map(|word| {
        let start = word.find("https://").or_else(|| word.find("http://"))?;
        let (before, after) = word[start..].split_once("/pull/")?;
        let digits = after.len() - after.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        let number = after[..digits].parse().ok()?;
        let url = format!("{before}/pull/{number}");
        Some(Pr { number, url })
    })
}

/// The number after the first `PR` that stands as its own word, then
/// optional spaces and `#`, any case.
pub fn named_pr(description: &str) -> Option<u64> {
    let lower = description.to_ascii_lowercase();
    lower.match_indices("pr").find_map(|(at, _)| {
        let word_start = !lower[..at].ends_with(|c: char| c.is_alphanumeric());
        let rest = lower[at + 2..].trim_start_matches(' ');
        let rest = rest.strip_prefix('#').unwrap_or(rest);
        let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        match word_start {
            true => rest[..digits].parse().ok(),
            false => None,
        }
    })
}

/// A pull request merged into the default branch, with its head branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Merged {
    pub number: u64,
    pub url: String,
    pub head: String,
}

/// What GitHub said about a branch's pull requests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrLookup {
    None,
    Open(Pr),
    /// GitHub can't be asked from here, for this reason: no `gh`, no
    /// account, or an origin that isn't on GitHub.
    Unknown(String),
}

pub trait PullRequests {
    /// The open pull request whose head is `branch` in `repo`'s GitHub repo.
    /// Errs when GitHub could be asked but the asking failed.
    fn open_on(&self, repo: &Path, branch: &str) -> Result<PrLookup>;
}

/// The most pull requests [`Merges::merged_since`] lists.
pub const MERGED_LIMIT: usize = 100;

pub trait Merges {
    /// The default branch of `repo`'s GitHub repo.
    fn default_branch(&self, repo: &Path) -> Result<String>;

    /// The pull requests merged into `branch` of `repo`'s GitHub repo at or
    /// after `since`, an RFC 3339 time, most recently updated first.
    fn merged_since(&self, repo: &Path, branch: &str, since: &str) -> Result<Vec<Merged>>;
}

/// Asks GitHub through the `gh` program.
pub struct GhCli {
    program: PathBuf,
}

impl Default for GhCli {
    fn default() -> Self {
        GhCli {
            program: "gh".into(),
        }
    }
}

impl PullRequests for GhCli {
    fn open_on(&self, repo: &Path, branch: &str) -> Result<PrLookup> {
        // release runs outside a lead's sandbox, so origin is read through git pinned to the repo.
        let url = crate::worktree::git(repo, &["config", "--get", "remote.origin.url"])?
            .trim()
            .to_string();
        let Some((host, name)) = github_repo(&url) else {
            return Ok(PrLookup::Unknown("origin isn't on GitHub".into()));
        };
        if host != "github.com" {
            let Some(status) = self.run(
                repo,
                &["auth", "status", "--hostname", &host],
                remote_timeout()?,
            )?
            else {
                return Ok(no_gh());
            };
            if !status.status.success() {
                return Ok(PrLookup::Unknown(format!(
                    "origin is on {}, which the GitHub CLI isn't logged in to",
                    crate::private_names::quoted(&host)
                )));
            }
        }
        // Without -R, gh may pick another remote (an upstream, a fork's parent) as the base repo.
        let full = format!("{host}/{name}");
        let args = [
            "pr",
            "list",
            "-R",
            &full,
            "--state",
            "open",
            "--limit",
            "1",
            "--json",
            "number,url",
            "--head",
            branch,
        ];
        match self.run(repo, &args, remote_timeout()?)? {
            Some(output) => lookup_from(&output),
            None => Ok(no_gh()),
        }
    }
}

impl Merges for GhCli {
    fn default_branch(&self, repo: &Path) -> Result<String> {
        let full = full_name(repo)?;
        let default = ".defaultBranchRef.name";
        let view = [
            "repo",
            "view",
            &full,
            "--json",
            "defaultBranchRef",
            "--jq",
            default,
        ];
        Ok(self.answer(repo, &view)?.trim().to_string())
    }

    fn merged_since(&self, repo: &Path, branch: &str, since: &str) -> Result<Vec<Merged>> {
        let full = full_name(repo)?;
        let search = format!("merged:>={since} sort:updated-desc");
        let list = [
            "pr",
            "list",
            "-R",
            &full,
            "--state",
            "merged",
            "--base",
            branch,
            "--search",
            &search,
            "--limit",
            &MERGED_LIMIT.to_string(),
            "--json",
            "number,url,headRefName",
        ];
        let prs: Vec<RawMerged> =
            serde_json::from_str(&self.answer(repo, &list)?).context("read gh pr list's JSON")?;
        Ok(prs
            .into_iter()
            .map(|pr| Merged {
                number: pr.number,
                url: pr.url,
                head: pr.head_ref_name,
            })
            .collect())
    }
}

/// What `gh` with `args` is called in errors: `gh api <endpoint>` for API
/// calls, else the subcommand.
fn shown(args: &[&str]) -> String {
    match args {
        ["api", rest @ ..] => match rest.iter().find(|a| !a.starts_with('-')) {
            Some(endpoint) => format!("gh api {endpoint}"),
            None => "gh api".into(),
        },
        _ => format!("gh {}", args[..2].join(" ")),
    }
}

impl crate::doctor::Rulesets for GhCli {
    fn loopherd_rulesets(&self, repo: &Path) -> Result<Vec<serde_json::Value>> {
        let slug = github_com_origin(repo)?.slug;
        let list = format!("repos/{slug}/rulesets?includes_parents=false");
        let listed: Vec<serde_json::Value> =
            serde_json::from_str(&self.answer(repo, &["api", "--paginate", &list])?)
                .context("read gh's list of rulesets")?;
        let ours = [
            crate::merge_guard::DEFAULT_BRANCH_RULESET,
            crate::merge_guard::FORCE_PUSH_RULESET,
        ];
        listed
            .iter()
            .filter(|r| ours.iter().any(|name| r["name"] == *name))
            .map(|r| {
                let one = format!("repos/{slug}/rulesets/{}", r["id"]);
                serde_json::from_str(&self.answer(repo, &["api", &one])?)
                    .context("read gh's ruleset")
            })
            .collect()
    }
}

/// `gh` said GitHub refused a fine-grained token a permission, as opposed to
/// an outage, a rate limit or an SSO block, which granting one can't fix.
pub fn refused_the_token(said: &str) -> bool {
    said.contains("Resource not accessible by personal access token")
}

impl crate::doctor::TokenReads for GhCli {
    fn refused(&self, repo: &Path, token: &Path) -> Result<Vec<String>> {
        let slug = github_com_origin(repo)?.slug;
        let token =
            std::fs::read_to_string(token).with_context(|| format!("read {}", token.display()))?;
        let as_token = |args: &[&str]| -> Result<std::result::Result<String, String>> {
            let Some(output) = self.run_as(repo, args, MERGES_TIMEOUT, Some(token.trim()))? else {
                bail!("no GitHub CLI (gh) on PATH");
            };
            let said = String::from_utf8_lossy(&output.stderr).trim().to_string();
            match output.status.success() {
                true => Ok(Ok(String::from_utf8_lossy(&output.stdout)
                    .trim()
                    .to_string())),
                false if refused_the_token(&said) => Ok(Err(said)),
                false => bail!("{}: {said}", shown(args)),
            }
        };
        let repo_path = format!("repos/{slug}");
        let branch = match as_token(&["api", &repo_path, "--jq", ".default_branch"])? {
            Ok(branch) => branch,
            Err(said) => bail!("gh api {repo_path}: {said}"),
        };
        let reads = [
            ("Actions", format!("{repo_path}/actions/runs?per_page=1")),
            (
                "Commit statuses",
                format!("{repo_path}/commits/{branch}/status?per_page=1"),
            ),
        ];
        let mut refused = vec![];
        for (permission, endpoint) in reads {
            if as_token(&["api", &endpoint])?.is_err() {
                refused.push(permission.to_string());
            }
        }
        Ok(refused)
    }

    fn login(&self, token: &Path) -> Result<String> {
        let token =
            std::fs::read_to_string(token).with_context(|| format!("read {}", token.display()))?;
        let args = ["api", "user", "--jq", ".login"];
        let here = Path::new(".");
        let Some(output) = self.run_as(here, &args, MERGES_TIMEOUT, Some(token.trim()))? else {
            bail!("no GitHub CLI (gh) on PATH");
        };
        if !output.status.success() {
            let failed = String::from_utf8_lossy(&output.stderr);
            bail!("{}: {}", shown(&args), failed.trim());
        }
        match String::from_utf8_lossy(&output.stdout).trim() {
            "" => bail!("{} named no login", shown(&args)),
            login => Ok(login.to_string()),
        }
    }
}

impl crate::doctor::ExpiringTokens for GhCli {
    fn expires(&self, account: Option<&str>) -> bool {
        crate::gh_renewal::expires(&self.program, account, HEAD_TIMEOUT)
    }

    fn active(&self) -> Option<String> {
        crate::gh_renewal::active(&self.program, HEAD_TIMEOUT)
    }
}

impl crate::doctor::PushAccess for GhCli {
    fn can_push(&self, slug: &str, token: &str) -> Result<bool> {
        let endpoint = format!("repos/{slug}");
        let args = ["api", &endpoint, "--jq", ".permissions.push"];
        let Some(output) = self.run_as(Path::new("."), &args, MERGES_TIMEOUT, Some(token))? else {
            bail!("no GitHub CLI (gh) on PATH");
        };
        let said = String::from_utf8_lossy(&output.stdout);
        let failed = String::from_utf8_lossy(&output.stderr);
        match (output.status.success(), said.trim()) {
            (true, "true") => Ok(true),
            (true, "false") => Ok(false),
            (true, other) => bail!("{} said {other:?}", shown(&args)),
            // GitHub hides a private repo from an account that isn't a collaborator.
            (false, _) if failed.contains("HTTP 404") => Ok(false),
            (false, _) => bail!("{}: {}", shown(&args), failed.trim()),
        }
    }
}

impl PrHeads for GhCli {
    fn head_of(&self, pr: &str) -> Result<Option<PrHead>> {
        let args = [
            "pr",
            "view",
            pr,
            "--json",
            "headRefName,headRepository,headRepositoryOwner",
            "--jq",
            r#".headRepositoryOwner.login + "/" + .headRepository.name + " " + .headRefName"#,
        ];
        let Some(output) = self.run(Path::new("."), &args, HEAD_TIMEOUT)? else {
            bail!("no GitHub CLI (gh) on PATH");
        };
        let said = String::from_utf8_lossy(&output.stderr);
        if output.status.success() {
            let answer = String::from_utf8_lossy(&output.stdout);
            return Ok(head_from(answer.trim()));
        }
        if said.contains("Could not resolve to a PullRequest") {
            return Ok(None);
        }
        bail!("gh pr view: {}", said.trim())
    }

    fn repo_at(&self, dir: &Path) -> Option<String> {
        let (host, repo) = github_repo(&crate::worktree::configured_origin(dir).ok()?)?;
        is_github_com(&host).then_some(repo)
    }
}

/// `host` serves github.com, whatever its case: `github.com`, or the
/// `www.` and `ssh.` names remotes are also cloned from.
pub fn is_github_com(host: &str) -> bool {
    matches!(
        host.to_ascii_lowercase().as_str(),
        "github.com" | "www.github.com" | "ssh.github.com"
    )
}

/// `owner/name branch`, as `head_of` asks gh for it; a deleted head repo
/// leaves its owner or name empty.
fn head_from(answer: &str) -> Option<PrHead> {
    let (repo, branch) = answer.split_once(' ')?;
    let (owner, name) = repo.split_once('/')?;
    if owner.is_empty() || name.is_empty() || branch.is_empty() {
        return None;
    }
    Some(PrHead {
        repo: repo.to_string(),
        branch: branch.to_string(),
    })
}

impl GhCli {
    /// Runs gh with `args` for up to `deadline`; `None` when there's no gh to run.
    fn run(&self, repo: &Path, args: &[&str], deadline: Duration) -> Result<Option<Output>> {
        self.run_as(repo, args, deadline, None)
    }

    /// As [`GhCli::run`], as `token` in place of the human's login when given.
    fn run_as(
        &self,
        repo: &Path,
        args: &[&str],
        deadline: Duration,
        token: Option<&str>,
    ) -> Result<Option<Output>> {
        let mut gh = Command::new(&self.program);
        gh.args(args)
            .current_dir(repo)
            .env("GH_PROMPT_DISABLED", "1");
        if let Some(token) = token {
            gh.env("GH_TOKEN", token);
        }
        let shown = shown(args);
        match run_within(&mut gh, deadline) {
            Err(e) if is_not_found(&e) => Ok(None),
            Err(e) => Err(e.context(format!("run {shown}"))),
            Ok(None) => bail!("{shown} didn't answer in time"),
            Ok(Some(output)) => Ok(Some(output)),
        }
    }
}

/// The token this machine's gh holds for `login`, from `gh auth token --user`;
/// `None` when gh holds none. Errs when gh can't be run or doesn't answer in time.
pub fn token_for(login: &str) -> Result<Option<String>> {
    GhCli::default().token_for(login, HEAD_TIMEOUT)
}

impl GhCli {
    fn token_for(&self, login: &str, deadline: Duration) -> Result<Option<String>> {
        let args = ["auth", "token", "--user", login];
        let dir = crate::dirs::lasting(crate::dirs::env);
        let Some(output) = self.run(&dir, &args, deadline)? else {
            bail!("no GitHub CLI (gh) on PATH");
        };
        let token = String::from_utf8_lossy(&output.stdout).trim().to_string();
        Ok((output.status.success() && !token.is_empty()).then_some(token))
    }
}

impl GhCli {
    /// What gh with `args` printed within [`MERGES_TIMEOUT`], erring when it
    /// failed or there's no gh.
    fn answer(&self, repo: &Path, args: &[&str]) -> Result<String> {
        let Some(output) = self.run(repo, args, MERGES_TIMEOUT)? else {
            bail!("no GitHub CLI (gh) on PATH");
        };
        if !output.status.success() {
            let said = String::from_utf8_lossy(&output.stderr);
            bail!(
                "{}: {}",
                shown(args),
                crate::private_names::quoted(said.trim())
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }
}

/// `host/owner/repo` of `repo`'s origin, which must be on GitHub.
fn full_name(repo: &Path) -> Result<String> {
    match github_repo(&origin_url(repo)?) {
        Some((host, name)) => Ok(format!("{host}/{name}")),
        None => bail!("origin isn't on GitHub"),
    }
}

/// A repo's origin on github.com.
pub struct Origin {
    /// As the repo's config spells it, before any `insteadOf` rewrite.
    pub url: String,
    /// `owner/repo`.
    pub slug: String,
}

/// `repo`'s origin, which must be on github.com.
pub fn github_com_origin(repo: &Path) -> Result<Origin> {
    let url = crate::worktree::git(repo, &["config", "--get", "remote.origin.url"])
        .with_context(|| format!("read origin of {}", repo.display()))?
        .trim()
        .to_string();
    match github_repo(&url) {
        Some((host, slug)) if is_github_com(&host) => Ok(Origin { url, slug }),
        _ => bail!(
            "origin {} of {} isn't a github.com repo",
            crate::private_names::quoted(&url),
            repo.display()
        ),
    }
}

fn no_gh() -> PrLookup {
    PrLookup::Unknown("no GitHub CLI (gh) on PATH".into())
}

pub fn is_not_found(err: &anyhow::Error) -> bool {
    err.downcast_ref::<std::io::Error>()
        .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

/// Origin's URL before any `insteadOf`, which a credentials lead's git
/// rewrites to its ssh `Host` alias.
fn origin_url(repo: &Path) -> Result<String> {
    let out = Command::new("git")
        .args(["config", "--get", "remote.origin.url"])
        .current_dir(repo)
        .output()
        .context("run git config --get remote.origin.url")?;
    if !out.status.success() {
        bail!(
            "git config --get remote.origin.url: {}",
            crate::private_names::output(&out.stderr)
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The host and `owner/repo` a GitHub-style remote `url` names: an https or
/// ssh URL, or scp-like `user@host:owner/repo`.
fn github_repo(url: &str) -> Option<(String, String)> {
    let (host, path) = match url.split_once("://") {
        Some((scheme, rest)) => {
            if !matches!(scheme, "https" | "http" | "ssh" | "git") {
                return None;
            }
            let (authority, path) = rest.split_once('/')?;
            let host = authority.rsplit('@').next()?;
            (host.split(':').next()?, path)
        }
        None => {
            let (user_host, path) = url.split_once(':')?;
            if user_host.contains('/') {
                return None;
            }
            (user_host.rsplit('@').next()?, path)
        }
    };
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let mut parts = path.split('/');
    let (owner, name) = (parts.next()?, parts.next()?);
    if host.is_empty() || owner.is_empty() || name.is_empty() || parts.next().is_some() {
        return None;
    }
    Some((host.to_string(), format!("{owner}/{name}")))
}

fn lookup_from(output: &Output) -> Result<PrLookup> {
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let said = stderr.trim();
        // gh's message for a non-GitHub remote also says to run `gh auth login`.
        if said.contains("known GitHub host") {
            return Ok(PrLookup::Unknown("origin isn't on GitHub".into()));
        }
        if said.contains("gh auth login") || said.contains("not logged in") {
            return Ok(PrLookup::Unknown(
                "the GitHub CLI has no account logged in".into(),
            ));
        }
        bail!("gh pr list: {}", crate::private_names::quoted(said));
    }
    let prs: Vec<RawPr> =
        serde_json::from_slice(&output.stdout).context("read gh pr list's JSON")?;
    Ok(match prs.into_iter().next() {
        Some(pr) => PrLookup::Open(Pr {
            number: pr.number,
            url: pr.url,
        }),
        None => PrLookup::None,
    })
}

#[derive(serde::Deserialize)]
struct RawPr {
    number: u64,
    url: String,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawMerged {
    number: u64,
    url: String,
    head_ref_name: String,
}

#[cfg(test)]
pub mod fake {
    use super::*;

    /// Answers every lookup with the same [`PrLookup`], or an error.
    pub struct FakePrs(pub std::result::Result<PrLookup, String>);

    impl PullRequests for FakePrs {
        fn open_on(&self, _repo: &Path, _branch: &str) -> Result<PrLookup> {
            self.0.clone().map_err(|e| anyhow::anyhow!(e))
        }
    }

    /// `repo`'s pull requests merged into `main`, each with its RFC 3339
    /// merge time and head branch `pr-<number>`, counting the lookups asked of it.
    pub struct FakeMerges {
        pub repo: PathBuf,
        pub merged: std::cell::RefCell<Vec<(&'static str, u64)>>,
        pub lookups: std::cell::Cell<u32>,
        /// Fails each default branch lookup.
        pub fail_branch: std::cell::Cell<bool>,
    }

    impl FakeMerges {
        pub fn new(repo: &Path, merged: Vec<(&'static str, u64)>) -> FakeMerges {
            FakeMerges {
                repo: repo.into(),
                merged: merged.into(),
                lookups: Default::default(),
                fail_branch: Default::default(),
            }
        }

        fn known(&self, repo: &Path) -> Result<()> {
            self.lookups.set(self.lookups.get() + 1);
            if repo != self.repo {
                bail!("no repo {}", repo.display());
            }
            Ok(())
        }
    }

    impl Merges for FakeMerges {
        fn default_branch(&self, repo: &Path) -> Result<String> {
            self.known(repo)?;
            if self.fail_branch.get() {
                bail!("no default branch");
            }
            Ok("main".into())
        }

        fn merged_since(&self, repo: &Path, branch: &str, since: &str) -> Result<Vec<Merged>> {
            self.known(repo)?;
            assert_eq!(branch, "main");
            let since = humantime::parse_rfc3339(since)?;
            let mut prs = vec![];
            for (at, number) in self.merged.borrow().iter() {
                if humantime::parse_rfc3339(at)? >= since {
                    prs.push(Merged {
                        number: *number,
                        url: format!("https://github.com/o/r/pull/{number}"),
                        head: format!("pr-{number}"),
                    });
                }
            }
            Ok(prs)
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::process::ExitStatusExt;
    use std::process::ExitStatus;

    use super::*;

    #[cfg(unix)]
    fn output(code: i32, stdout: &str, stderr: &str) -> Output {
        Output {
            status: ExitStatus::from_raw(code << 8),
            stdout: stdout.into(),
            stderr: stderr.into(),
        }
    }

    #[test]
    fn an_answer_cuts_a_private_name_from_an_origin_that_isnt_githubs() {
        let root = tempfile::tempdir().unwrap();
        let repo = crate::worktree::testing::repo_with_origin(root.path());
        let url = ["remote", "set-url", "origin", "/srv/machine/app.git"];
        crate::worktree::testing::git(&repo, &url).unwrap();
        let machine = tempfile::tempdir().unwrap();
        let answer = crate::private_names::tests::answer(machine.path(), "machine", "name", "");

        let said = crate::private_names::answering(&answer, || {
            format!("{:#}", github_com_origin(&repo).map(drop).unwrap_err())
        });

        assert!(
            said.starts_with("origin /srv/[private]/app.git of"),
            "{said}"
        );

        let url = ["remote", "set-url", "origin", "git@machine:o/r.git"];
        crate::worktree::testing::git(&repo, &url).unwrap();
        let gh = GhCli {
            program: "false".into(),
        };
        let open = || gh.open_on(&repo, "feat/x").unwrap();
        assert_eq!(
            crate::private_names::answering(&answer, open),
            PrLookup::Unknown(
                "origin is on [private], which the GitHub CLI isn't logged in to".into()
            )
        );
    }

    #[test]
    fn an_answer_cuts_a_private_name_from_what_gh_and_git_say_of_a_failure() {
        let machine = tempfile::tempdir().unwrap();
        let answer = crate::private_names::tests::answer(machine.path(), "machine", "name", "");
        let (dir, gh) = fake_gh("git@github.com:o/r.git", "");
        let script = "#!/bin/sh\necho 'no name on machine' >&2\nexit 1\n";
        crate::test_fakes::executable(&gh.program, script);
        let included = dir.path().join(".git/machine");
        std::fs::write(&included, "[").unwrap();

        let said = crate::private_names::answering(&answer, || {
            let asked = gh.answer(dir.path(), &["pr", "view"]).unwrap_err();
            let listed = lookup_from(&output(1, "", "no name on machine")).unwrap_err();
            let include = ["config", "include.path", "machine"];
            crate::worktree::testing::git(dir.path(), &include).unwrap();
            let origin = origin_url(dir.path()).unwrap_err();
            [asked, listed, origin].map(|e| format!("{e:#}"))
        });

        assert_eq!(said[0], "gh pr view: no [private] on [private]");
        assert_eq!(said[1], "gh pr list: no [private] on [private]");
        let origin = &said[2];
        assert!(
            origin.starts_with("git config --get remote.origin.url: "),
            "{origin}"
        );
        assert!(origin.contains("/[private]"), "{origin}");
        assert!(!origin.contains("machine"), "{origin}");
    }

    #[test]
    fn an_open_pr_is_named_by_number_and_url() {
        let out = output(
            0,
            r#"[{"number":42,"url":"https://github.com/o/r/pull/42"}]"#,
            "",
        );

        assert_eq!(
            lookup_from(&out).unwrap(),
            PrLookup::Open(Pr {
                number: 42,
                url: "https://github.com/o/r/pull/42".into()
            })
        );
    }

    #[test]
    fn no_open_pr_is_none() {
        assert_eq!(lookup_from(&output(0, "[]", "")).unwrap(), PrLookup::None);
    }

    #[test]
    fn no_account_is_unknown_not_an_error() {
        let out = output(
            4,
            "",
            "To get started with GitHub CLI, please run:  gh auth login\n",
        );

        assert_eq!(
            lookup_from(&out).unwrap(),
            PrLookup::Unknown("the GitHub CLI has no account logged in".into())
        );
    }

    #[test]
    fn an_origin_off_github_is_unknown_not_an_error() {
        let out = output(
            1,
            "",
            "none of the git remotes configured for this repository point to a known GitHub \
             host. To tell gh about a new GitHub host, please use `gh auth login`\n",
        );

        assert_eq!(
            lookup_from(&out).unwrap(),
            PrLookup::Unknown("origin isn't on GitHub".into())
        );
    }

    #[test]
    fn any_other_failure_is_an_error() {
        let out = output(1, "", "error connecting to api.github.com\n");

        assert_eq!(
            format!("{:#}", lookup_from(&out).unwrap_err()),
            "gh pr list: error connecting to api.github.com"
        );
    }

    #[test]
    fn reads_owner_and_repo_from_each_remote_url_shape() {
        let want = Some(("github.com".to_string(), "o/r".to_string()));
        for url in [
            "https://github.com/o/r",
            "https://github.com/o/r.git",
            "https://user@github.com/o/r/",
            "ssh://git@github.com/o/r.git",
            "ssh://git@github.com:22/o/r.git",
            "git@github.com:o/r.git",
        ] {
            assert_eq!(github_repo(url), want, "{url}");
        }
        for url in ["/srv/origin.git", "file:///srv/o/r", "https://github.com/o"] {
            assert_eq!(github_repo(url), None, "{url}");
        }
    }

    /// A repo whose origin is `url`, and a fake gh that records its
    /// arguments and lists `stdout`.
    fn fake_gh(url: &str, stdout: &str) -> (tempfile::TempDir, GhCli) {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let ok = Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?}");
        };
        git(&["init", "--quiet"]);
        git(&["remote", "add", "origin", url]);
        let program = dir.path().join("gh");
        let args = dir.path().join("args");
        let script = format!(
            "#!/bin/sh\necho \"$@\" >> '{}'\necho '{stdout}'\n",
            args.display()
        );
        crate::test_fakes::executable(&program, script);
        (dir, GhCli { program })
    }

    /// A repo whose origin is `url`, and a fake gh that records its
    /// arguments, names `main` the default branch, and lists `prs` as merged.
    fn fake_gh_merges(url: &str, prs: &str) -> (tempfile::TempDir, GhCli) {
        let (dir, gh) = fake_gh(url, "");
        let script = format!(
            "#!/bin/sh\necho \"$@\" >> '{}'\n\
             case \"$1\" in repo) echo main ;; pr) echo '{prs}' ;; esac\n",
            dir.path().join("args").display()
        );
        crate::test_fakes::executable(&gh.program, script);
        (dir, gh)
    }

    #[test]
    fn asks_for_prs_merged_into_the_default_branch_since_a_time() {
        let listed =
            r#"[{"number":7,"url":"https://github.com/o/r/pull/7","headRefName":"feat/x"}]"#;
        let (dir, gh) = fake_gh_merges("git@github.com:o/r.git", listed);

        let branch = gh.default_branch(dir.path()).unwrap();
        let merged = (gh.merged_since(dir.path(), &branch, "2026-11-01T00:00:00Z")).unwrap();

        assert_eq!(
            merged,
            [Merged {
                number: 7,
                url: "https://github.com/o/r/pull/7".into(),
                head: "feat/x".into(),
            }]
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("args")).unwrap(),
            "repo view github.com/o/r --json defaultBranchRef --jq .defaultBranchRef.name\n\
             pr list -R github.com/o/r --state merged --base main \
             --search merged:>=2026-11-01T00:00:00Z sort:updated-desc --limit 100 --json number,url,headRefName\n"
        );
    }

    #[test]
    fn merges_off_github_are_an_error_without_running_gh() {
        let (dir, gh) = fake_gh_merges("/srv/origin.git", "[]");

        let err = gh.default_branch(dir.path()).unwrap_err();

        assert_eq!(format!("{err:#}"), "origin isn't on GitHub");
        assert!(!dir.path().join("args").exists());
    }

    #[test]
    fn doctor_finds_a_loopherd_ruleset_on_a_later_page() {
        let (dir, gh) = fake_gh("git@github.com:o/r.git", "");
        let script = format!(
            "#!/bin/sh\necho \"$@\" >> '{}'\n\
             case \"$*\" in\n\
             *rulesets/7) echo '{{\"id\":7,\"name\":\"loopherd: no force-push\"}}' ;;\n\
             *) echo '[{{\"id\":1,\"name\":\"other\"}},{{\"id\":7,\"name\":\"loopherd: no force-push\"}}]' ;;\n\
             esac\n",
            dir.path().join("args").display()
        );
        crate::test_fakes::executable(&gh.program, script);

        let found = crate::doctor::Rulesets::loopherd_rulesets(&gh, dir.path()).unwrap();

        assert_eq!(
            found,
            [serde_json::json!({"id": 7, "name": "loopherd: no force-push"})]
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("args")).unwrap(),
            "api --paginate repos/o/r/rulesets?includes_parents=false\n\
             api repos/o/r/rulesets/7\n"
        );
    }

    #[test]
    fn a_token_is_asked_for_the_reads_land_needs_and_named_where_github_refuses_it() {
        let (dir, gh) = fake_gh("git@github.com:o/r.git", "");
        let script = format!(
            "#!/bin/sh\necho \"$GH_TOKEN $@\" >> '{}'\n\
             case \"$*\" in\n\
             *default_branch) echo trunk ;;\n\
             *actions/runs*) echo 'gh: Resource not accessible by personal access token (HTTP 403)' >&2; exit 1 ;;\n\
             esac\n",
            dir.path().join("args").display()
        );
        crate::test_fakes::executable(&gh.program, script);
        let token = dir.path().join("h.token");
        std::fs::write(&token, "github_pat_1\n").unwrap();

        let refused = crate::doctor::TokenReads::refused(&gh, dir.path(), &token).unwrap();

        assert_eq!(refused, ["Actions"]);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("args")).unwrap(),
            "github_pat_1 api repos/o/r --jq .default_branch\n\
             github_pat_1 api repos/o/r/actions/runs?per_page=1\n\
             github_pat_1 api repos/o/r/commits/trunk/status?per_page=1\n"
        );
    }

    #[test]
    fn a_tokens_login_is_the_user_github_answers_it_as() {
        let (dir, gh) = fake_gh("git@github.com:o/r.git", "");
        let script = "#!/bin/sh\n\
                      [ \"$GH_TOKEN $*\" = 'github_pat_1 api user --jq .login' ] && echo bob && exit 0\n\
                      echo 'gh: Bad credentials (HTTP 401)' >&2; exit 1\n";
        crate::test_fakes::executable(&gh.program, script);
        let token = dir.path().join("h.token");
        let login = |stored: &str| {
            std::fs::write(&token, stored).unwrap();
            crate::doctor::TokenReads::login(&gh, &token).map_err(|e| format!("{e:#}"))
        };

        assert_eq!(login("github_pat_1\n"), Ok("bob".into()));
        assert_eq!(
            login("revoked"),
            Err("gh api user: gh: Bad credentials (HTTP 401)".into())
        );
    }

    #[test]
    fn a_403_that_is_no_refusal_of_the_permission_is_an_error_in_ghs_words() {
        let rate_limit = "gh: API rate limit exceeded for user ID 1. (HTTP 403)";
        let sso = "gh: Resource protected by organization SAML enforcement. You must grant \
                   your Personal Access token access to this organization. (HTTP 403)";
        for said in [rate_limit, sso] {
            let (dir, gh) = fake_gh("git@github.com:o/r.git", "");
            let script = format!(
                "#!/bin/sh\n\
                 case \"$*\" in\n\
                 *default_branch) echo trunk ;;\n\
                 *) echo '{said}' >&2; exit 1 ;;\n\
                 esac\n"
            );
            crate::test_fakes::executable(&gh.program, script);
            let token = dir.path().join("h.token");
            std::fs::write(&token, "github_pat_1").unwrap();

            let answer = crate::doctor::TokenReads::refused(&gh, dir.path(), &token);

            assert_eq!(
                answer.map_err(|e| format!("{e:#}")),
                Err(format!("gh api repos/o/r/actions/runs?per_page=1: {said}"))
            );
        }
    }

    #[test]
    fn a_login_gh_holds_gives_its_token_and_one_it_lacks_none() {
        let (_dir, gh) = fake_gh("git@github.com:o/r.git", "");
        crate::test_fakes::executable(
            &gh.program,
            "#!/bin/sh\n[ \"$*\" = 'auth token --user lapuser' ] && echo gho_1 && exit 0\n\
             echo 'no oauth token found for github.com account other' >&2\nexit 1\n",
        );

        let token_for = |login| gh.token_for(login, HEAD_TIMEOUT).unwrap();
        assert_eq!(token_for("lapuser").as_deref(), Some("gho_1"));
        assert_eq!(token_for("other"), None);
    }

    #[test]
    fn a_gh_that_hangs_or_is_missing_is_an_error_and_not_a_login_it_lacks() {
        let (dir, gh) = fake_gh("git@github.com:o/r.git", "");
        crate::test_fakes::executable(&gh.program, "#!/bin/sh\nsleep 30\n");
        let missing = GhCli {
            program: dir.path().join("no-gh"),
        };

        let hung = gh.token_for("lapuser", Duration::from_millis(200));
        let absent = missing.token_for("lapuser", HEAD_TIMEOUT);

        assert_eq!(
            format!("{:#}", hung.unwrap_err()),
            "gh auth token didn't answer in time"
        );
        assert_eq!(
            format!("{:#}", absent.unwrap_err()),
            "no GitHub CLI (gh) on PATH"
        );
    }

    #[test]
    fn push_access_is_asked_as_the_token_and_read_from_the_repos_permissions() {
        let (dir, gh) = fake_gh("git@github.com:o/r.git", "");
        let script = format!(
            "#!/bin/sh\necho \"$GH_TOKEN $@\" >> '{}'\n\
             case \"$*\" in\n\
             *o/yes*) echo true ;;\n\
             *o/no*) echo false ;;\n\
             *o/hidden*) echo 'gh: Not Found (HTTP 404)' >&2; exit 1 ;;\n\
             *) echo 'gh: Server Error (HTTP 502)' >&2; exit 1 ;;\n\
             esac\n",
            dir.path().join("args").display()
        );
        crate::test_fakes::executable(&gh.program, script);
        let can_push = |slug| crate::doctor::PushAccess::can_push(&gh, slug, "gho_1");

        assert!(can_push("o/yes").unwrap());
        assert!(!can_push("o/no").unwrap());
        assert!(!can_push("o/hidden").unwrap());
        assert_eq!(
            format!("{:#}", can_push("o/down").unwrap_err()),
            "gh api repos/o/down: gh: Server Error (HTTP 502)"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("args")).unwrap(),
            "gho_1 api repos/o/yes --jq .permissions.push\n\
             gho_1 api repos/o/no --jq .permissions.push\n\
             gho_1 api repos/o/hidden --jq .permissions.push\n\
             gho_1 api repos/o/down --jq .permissions.push\n"
        );
    }

    #[test]
    fn a_token_read_failing_for_another_reason_is_an_error() {
        let (dir, gh) = fake_gh("git@github.com:o/r.git", "");
        crate::test_fakes::executable(
            &gh.program,
            "#!/bin/sh\necho 'error connecting to api.github.com' >&2\nexit 1\n",
        );
        let token = dir.path().join("h.token");
        std::fs::write(&token, "github_pat_1").unwrap();

        let err = crate::doctor::TokenReads::refused(&gh, dir.path(), &token).unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "gh api repos/o/r: error connecting to api.github.com"
        );
    }

    #[test]
    fn a_failed_ruleset_listing_names_its_endpoint() {
        let (dir, gh) = fake_gh("git@github.com:o/r.git", "");
        crate::test_fakes::executable(&gh.program, "#!/bin/sh\necho 'HTTP 403' >&2\nexit 1\n");

        let err = crate::doctor::Rulesets::loopherd_rulesets(&gh, dir.path()).unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "gh api repos/o/r/rulesets?includes_parents=false: HTTP 403"
        );
    }

    #[test]
    fn a_gh_api_call_out_of_time_names_its_endpoint() {
        let (dir, gh) = fake_gh("git@github.com:o/r.git", "");
        crate::test_fakes::executable(&gh.program, "#!/bin/sh\nexec sleep 5\n");
        let args = ["api", "--paginate", "repos/o/r/keys"];

        let err = gh
            .run(dir.path(), &args, Duration::from_millis(50))
            .unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "gh api repos/o/r/keys didn't answer in time"
        );
    }

    #[test]
    fn asks_about_origins_repo_by_name() {
        let (dir, gh) = fake_gh("git@github.com:o/r.git", "[]");

        assert_eq!(gh.open_on(dir.path(), "feat/x").unwrap(), PrLookup::None);

        assert_eq!(
            std::fs::read_to_string(dir.path().join("args")).unwrap(),
            "pr list -R github.com/o/r --state open --limit 1 --json number,url --head feat/x\n"
        );
    }

    #[test]
    fn origin_is_read_as_configured_not_as_insteadof_rewrites_it() {
        let (dir, gh) = fake_gh("https://github.com/o/r.git", "[]");
        let rewrite = Command::new("git")
            .args(["config", "url.git@loopherd-h:o/r.git.insteadOf"])
            .arg("https://github.com/o/r.git")
            .current_dir(dir.path())
            .status()
            .unwrap();
        assert!(rewrite.success());

        assert_eq!(gh.open_on(dir.path(), "feat/x").unwrap(), PrLookup::None);
        assert_eq!(gh.repo_at(dir.path()), Some("o/r".into()));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("args")).unwrap(),
            "pr list -R github.com/o/r --state open --limit 1 --json number,url --head feat/x\n"
        );
    }

    #[test]
    fn an_origin_off_github_never_runs_gh() {
        let (dir, gh) = fake_gh("/srv/origin.git", "[]");

        assert_eq!(
            gh.open_on(dir.path(), "feat/x").unwrap(),
            PrLookup::Unknown("origin isn't on GitHub".into())
        );
        assert!(!dir.path().join("args").exists());
    }

    #[test]
    fn a_missing_gh_is_unknown() {
        let (dir, mut gh) = fake_gh("https://github.com/o/r", "[]");
        gh.program = dir.path().join("no-such-gh");

        assert_eq!(gh.open_on(dir.path(), "feat/x").unwrap(), no_gh());
    }

    /// A fake gh that records its arguments and answers `pr view` with
    /// `stdout`, or fails with `stderr`.
    fn fake_gh_view(answer: Result<&str, &str>) -> (tempfile::TempDir, GhCli) {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("gh");
        let args = dir.path().join("args");
        let say = match answer {
            Ok(stdout) => format!("echo '{stdout}'"),
            Err(stderr) => format!("echo '{stderr}' >&2; exit 1"),
        };
        let script = format!("#!/bin/sh\necho \"$@\" >> '{}'\n{say}\n", args.display());
        crate::test_fakes::executable(&program, script);
        (dir, GhCli { program })
    }

    const PR: &str = "https://github.com/o/r/pull/12";

    const HEAD_QUERY: &str =
        r#".headRepositoryOwner.login + "/" + .headRepository.name + " " + .headRefName"#;

    #[test]
    fn asks_gh_for_a_prs_head_repo_and_branch() {
        let (dir, gh) = fake_gh_view(Ok("o/r feat/LH-1-x"));

        assert_eq!(
            gh.head_of(PR).unwrap(),
            Some(PrHead {
                repo: "o/r".into(),
                branch: "feat/LH-1-x".into()
            })
        );

        assert_eq!(
            std::fs::read_to_string(dir.path().join("args")).unwrap(),
            format!(
                "pr view {PR} --json headRefName,headRepository,headRepositoryOwner --jq {HEAD_QUERY}\n"
            )
        );
    }

    #[test]
    fn a_pr_whose_head_repo_is_gone_has_no_head() {
        for answer in ["/ feat/x", "o/ feat/x", "o/r"] {
            let (_dir, gh) = fake_gh_view(Ok(answer));

            assert_eq!(gh.head_of(PR).unwrap(), None, "{answer}");
        }
    }

    #[test]
    fn a_checkouts_repo_is_its_origin_on_github() {
        for url in [
            "git@github.com:O/R.git",
            "ssh://git@ssh.github.com:443/O/R.git",
            "git@GitHub.com:O/R.git",
            "https://www.github.com/O/R",
        ] {
            let (dir, gh) = fake_gh(url, "");

            assert_eq!(gh.repo_at(dir.path()), Some("O/R".into()), "{url}");
        }
    }

    #[test]
    fn a_checkout_with_an_origin_off_github_or_none_has_no_repo() {
        let (dir, gh) = fake_gh("https://ghe.example.com/o/r", "");
        let bare = tempfile::tempdir().unwrap();

        assert_eq!(gh.repo_at(dir.path()), None);
        assert_eq!(gh.repo_at(bare.path()), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_checkout_with_a_fifo_for_its_head_or_config_never_blocks_reading_its_repo() {
        for (fifo, repo) in [("HEAD", Some("o/r")), ("config", None)] {
            let (dir, gh) = fake_gh("https://github.com/o/r", "");
            let file = dir.path().join(".git").join(fifo);
            std::fs::remove_file(&file).unwrap();
            let path = std::ffi::CString::new(file.to_str().unwrap()).unwrap();
            // SAFETY: mkfifo on a path this test owns.
            assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
            let (sent, answer) = std::sync::mpsc::channel();
            let checkout = dir.path().to_path_buf();
            std::thread::spawn(move || sent.send(gh.repo_at(&checkout)));

            let read = answer
                .recv_timeout(Duration::from_secs(10))
                .unwrap_or_else(|_| panic!("blocked on a FIFO {fifo}"));

            assert_eq!(read.as_deref(), repo, "{fifo}");
        }
    }

    #[test]
    fn a_linked_worktrees_repo_is_its_main_checkouts_origin() {
        use crate::worktree::testing::{commit, git_in};
        let (dir, gh) = fake_gh("https://github.com/o/r", "");
        commit(dir.path(), "one");
        let linked = dir.path().join("linked");
        let at = linked.to_str().unwrap();
        git_in(dir.path(), &["worktree", "add", "--quiet", "--detach", at]);

        assert_eq!(gh.repo_at(&linked), Some("o/r".into()));
    }

    #[test]
    fn a_pr_github_doesnt_have_has_no_head() {
        let (_dir, gh) = fake_gh_view(Err(
            "GraphQL: Could not resolve to a PullRequest with the number of 12. (repository.pullRequest)",
        ));

        assert_eq!(gh.head_of(PR).unwrap(), None);
    }

    #[test]
    fn a_gh_that_fails_otherwise_is_an_error() {
        let (_dir, gh) = fake_gh_view(Err(
            "To get started with GitHub CLI, please run:  gh auth login",
        ));

        let err = gh.head_of(PR).unwrap_err();

        assert!(format!("{err:#}").contains("gh auth login"), "{err:#}");
    }

    #[test]
    fn no_gh_to_ask_is_an_error() {
        let (dir, mut gh) = fake_gh_view(Ok("o/r feat/x"));
        gh.program = dir.path().join("no-such-gh");

        let err = gh.head_of(PR).unwrap_err();

        assert!(
            format!("{err:#}").contains("no GitHub CLI (gh) on PATH"),
            "{err:#}"
        );
    }
}
