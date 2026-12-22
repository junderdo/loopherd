//! `loopherd pr`: herdr's link handler for a Ctrl-clicked GitHub PR. The
//! member that owns the PR shows in a popup; any other PR opens in the
//! browser.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Result, anyhow};
use ratatui::crossterm::event::{Event, KeyCode, KeyEventKind};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::herd_view::member as member_view;
use crate::herdr::{Herdr, Placement};
use crate::ledger::AgentRecord;
use crate::report::{Entry, Kind, Mailboxes};
use crate::status;
use crate::watch::printable;

/// The plugin's popup pane entrypoint, declared in `herdr-plugin.toml`.
pub const POPUP: &str = "pr-member";

const LAST_REPORTS: usize = 5;

/// What a click did.
#[derive(Debug, PartialEq, Eq)]
pub enum Shown {
    Popup { member: String },
    Browser,
}

/// Where a pull request is from: its head repo and branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrHead {
    /// `owner/name` on github.com.
    pub repo: String,
    pub branch: String,
}

/// Which repo and branch a pull request is from, and which repo a checkout's
/// origin is.
pub trait PrHeads {
    /// `None` when GitHub has no such PR, or can't name its head repo.
    fn head_of(&self, pr: &str) -> Result<Option<PrHead>>;
    /// The `owner/name` of `dir`'s origin on github.com, if it has one.
    fn repo_at(&self, dir: &Path) -> Option<String>;
}

/// The machine a click lands on, whose paths are the only ones it may read.
pub struct Here<'a> {
    /// This machine's host label.
    pub host: Option<&'a str>,
    /// A herd's repo as checked out on this machine.
    pub herd_repo: &'a dyn Fn(&str) -> Option<PathBuf>,
}

/// Shows `url`'s owner in the popup, or opens `url` as clicked.
pub fn click(
    url: &str,
    entries: &BTreeMap<String, AgentRecord>,
    mailboxes: &dyn Mailboxes,
    herdr: &dyn Herdr,
    heads: &dyn PrHeads,
    here: &Here,
    browser: &mut dyn FnMut(&str) -> Result<()>,
) -> Result<Shown> {
    if let Some(pr) = pr_url(url)
        && let Some(member) = owner(pr, entries, mailboxes, heads, here)
    {
        let env = [
            ("LOOPHERD_PR_MEMBER", member.as_str()),
            ("LOOPHERD_PR_URL", pr),
        ];
        match herdr.open_plugin_pane(POPUP, &Placement::Manifest, &env) {
            Ok(_) => return Ok(Shown::Popup { member }),
            Err(e) => eprintln!("loopherd pr: no popup for {member}, opening {url} instead: {e:#}"),
        }
    }
    browser(url)?;
    Ok(Shown::Browser)
}

/// The open member on `pr`'s head branch when GitHub names one of ours (none
/// when only retired ones are on it), else the worker that reported `pr` first.
fn owner(
    pr: &str,
    entries: &BTreeMap<String, AgentRecord>,
    mailboxes: &dyn Mailboxes,
    heads: &dyn PrHeads,
    here: &Here,
) -> Option<String> {
    let head = heads.head_of(pr).unwrap_or_else(|e| {
        eprintln!("loopherd pr: can't ask GitHub for {pr}'s branch: {e:#}");
        None
    });
    if let Some(head) = head {
        let branches = status::Branches::default();
        let on_head: Vec<&AgentRecord> = entries
            .values()
            .filter(|r| {
                on_branch(r, &head.branch, &branches, here) && in_repo(r, &head.repo, heads, here)
            })
            .collect();
        for refusal in branches.into_refusals() {
            eprintln!("loopherd pr: {refusal}");
        }
        if !on_head.is_empty() {
            return on_head.iter().find(|r| !r.retired).map(|r| r.name.clone());
        }
    }
    named_in_reports(pr, entries, mailboxes)
}

/// `record` is on `branch`: its recorded branch or, for a detached spawn on
/// this machine, its worktree's branch now.
fn on_branch(record: &AgentRecord, branch: &str, branches: &status::Branches, here: &Here) -> bool {
    match record.branch.as_deref() {
        Some(recorded) if !recorded.is_empty() => recorded == branch,
        _ => {
            !record.retired
                && record.hosted_elsewhere(here.host).is_none()
                && branches.of(record).is_some_and(|now| now == branch)
        }
    }
}

/// `record`'s origin is `repo` on github.com.
fn in_repo(record: &AgentRecord, repo: &str, heads: &dyn PrHeads, here: &Here) -> bool {
    let origin = match record.hosted_elsewhere(here.host) {
        Some(_) => origin_of_herd(record, heads, here),
        None => origin_of_checkout(record, heads),
    };
    origin.is_some_and(|own| own.eq_ignore_ascii_case(repo))
}

/// The origin of `record`'s worktree or, when that can't be read (a removed
/// worktree), of the repo it was spawned from.
fn origin_of_checkout(record: &AgentRecord, heads: &dyn PrHeads) -> Option<String> {
    record
        .worktree
        .as_deref()
        .and_then(|wt| heads.repo_at(wt))
        .or_else(|| heads.repo_at(&record.repo))
}

/// The origin of this machine's checkout of `record`'s herd's repo, for a
/// member whose recorded paths are another machine's.
fn origin_of_herd(record: &AgentRecord, heads: &dyn PrHeads, here: &Here) -> Option<String> {
    let checkout = (here.herd_repo)(record.herd.as_deref()?)?;
    heads.repo_at(&checkout)
}

/// `https://github.com/<owner>/<repo>/pull/<n>` at the start of `url`.
fn pr_url(url: &str) -> Option<&str> {
    let rest = url.strip_prefix("https://github.com/")?;
    let mut parts = rest.splitn(4, '/');
    let (owner, repo, pull) = (parts.next()?, parts.next()?, parts.next()?);
    let digits = parts.next()?;
    let n = digits
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(digits.len());
    if owner.is_empty() || repo.is_empty() || pull != "pull" || n == 0 {
        return None;
    }
    let len = "https://github.com/".len() + owner.len() + repo.len() + "/pull/".len() + 1 + n;
    Some(&url[..len])
}

/// The open worker whose current run reported `pr` first: the one that opened
/// it, not a lead or reviewer that named it after. Skips an unreadable mailbox.
fn named_in_reports(
    pr: &str,
    entries: &BTreeMap<String, AgentRecord>,
    mailboxes: &dyn Mailboxes,
) -> Option<String> {
    let mut first: Option<(SystemTime, &str)> = None;
    for record in entries.values().filter(|r| !r.retired && !r.is_lead()) {
        let history = match mailboxes.history(&record.name) {
            Ok((history, _)) => history,
            Err(e) => {
                eprintln!("loopherd pr: skipping {}'s reports: {e:#}", record.name);
                continue;
            }
        };
        let naming = current_run(&history, record)
            .filter(|e| e.report().is_some_and(|(_, text)| names(text, pr)))
            .filter_map(|e| humantime::parse_rfc3339_weak(&e.at).ok())
            .min();
        if let Some(at) = naming
            && first.is_none_or(|(best, _)| at < best)
        {
            first = Some((at, &record.name));
        }
    }
    first.map(|(_, name)| name.to_string())
}

/// The entries since `record` was spawned; a name fed again keeps its mailbox.
fn current_run<'a>(
    history: &'a [Entry],
    record: &AgentRecord,
) -> impl Iterator<Item = &'a Entry> + use<'a> {
    let since = humantime::parse_rfc3339_weak(&record.created).ok();
    history.iter().filter(
        move |e| match (since, humantime::parse_rfc3339_weak(&e.at)) {
            (Some(since), Ok(at)) => at >= since,
            _ => true,
        },
    )
}

/// The popup's text for `member`, the owner of `pr`, each report cut to
/// `width` columns so the card fits the popup without scrolling.
pub fn card(
    member: &str,
    pr: &str,
    entries: &BTreeMap<String, AgentRecord>,
    mailboxes: &dyn Mailboxes,
    herdr: &dyn Herdr,
    here: Option<&str>,
    width: usize,
) -> Result<String> {
    let record = entries
        .get(member)
        .ok_or_else(|| anyhow!("{member} is not in the ledger"))?;
    let status = match herdr.agents() {
        Ok(mut agents) => {
            crate::matching::follow_continued(herdr, &mut agents, entries.values());
            let live = member_view(record, Some(&agents), here, |_| None);
            match (&live.host, live.gone) {
                (Some(host), _) => format!("on {host}"),
                (None, true) => "gone".to_string(),
                (None, false) => live.status.as_str().to_string(),
            }
        }
        Err(_) => "unknown (herdr unreachable)".to_string(),
    };
    let (history, _) = mailboxes.history(member)?;
    let reports: Vec<(&Entry, Kind, &str)> = current_run(&history, record)
        .filter_map(|e| e.report().map(|(kind, text)| (e, kind, text)))
        .collect();
    let rounds = reports.iter().filter(|(_, k, _)| *k == Kind::Done).count();
    let review = match rounds {
        0 => "no done report yet".to_string(),
        n => format!("round {n}"),
    };
    let dash = |v: &Option<String>| v.clone().unwrap_or_else(|| "-".into());
    let mut text = format!(
        "{pr}\n\nmember    {member}\nherd      {}\nstatus    {status}\ntemplate  {}\nreview    {review}\n\nlast reports\n",
        dash(&record.herd),
        dash(&record.template),
    );
    let last = &reports[reports.len().saturating_sub(LAST_REPORTS)..];
    for (entry, kind, said) in last {
        let said = printable(&said.split_whitespace().collect::<Vec<_>>().join(" "));
        let line = format!("{}  {}  {said}", entry.when(), kind.as_str());
        text.push_str(&cut(&line, width));
        text.push('\n');
    }
    if last.is_empty() {
        text.push_str("none\n");
    }
    text.push_str("\nq or Esc to close\n");
    Ok(text)
}

/// Reads `next` until the human presses q or Escape.
pub fn wait_to_close(next: &mut dyn FnMut() -> std::io::Result<Event>) -> Result<()> {
    loop {
        if let Event::Key(key) = next()?
            && key.kind == KeyEventKind::Press
            && matches!(key.code, KeyCode::Char('q') | KeyCode::Esc)
        {
            return Ok(());
        }
    }
}

/// The popup's text when its card can't be built: herdr closes a popup when
/// its command exits, so the error waits to be read like a card.
pub fn failed_card(error: &anyhow::Error, width: usize) -> String {
    let mut text = String::new();
    for line in format!("loopherd pr: {error:#}").lines() {
        text.push_str(&cut(&printable(line), width));
        text.push('\n');
    }
    text.push_str("\nq or Esc to close\n");
    text
}

/// `line` in at most `width` terminal columns, ending in `…` when cut.
fn cut(line: &str, width: usize) -> String {
    if line.width() <= width {
        return line.to_string();
    }
    let mut kept = String::new();
    let mut used = 0;
    for c in line.chars() {
        let w = c.width().unwrap_or(0);
        if used + w + 1 > width {
            break;
        }
        kept.push(c);
        used += w;
    }
    kept.push('…');
    kept
}

/// `text` holds `url`, ignoring case as GitHub does, not running on into a
/// longer PR number.
fn names(text: &str, url: &str) -> bool {
    let (text, url) = (text.to_ascii_lowercase(), url.to_ascii_lowercase());
    text.match_indices(&url)
        .any(|(i, _)| !text[i + url.len()..].starts_with(|c: char| c.is_ascii_digit()))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::herdr::fake::FakeHerdr;
    use crate::report::Body;
    use crate::report::FileMailboxes;
    use ratatui::crossterm::event::{KeyEvent, KeyModifiers};
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::time::Duration;

    const PR: &str = "https://github.com/o/r/pull/12";

    fn record(name: &str) -> AgentRecord {
        AgentRecord {
            started_by: None,
            host: None,
            name: name.into(),
            pane_id: "w1:p1".into(),
            env_pane_id: None,
            env_pane_shell: None,
            tab_id: None,
            session_id: Some("abc".into()),
            repo: "/src/repo".into(),
            worktree: None,
            branch: Some(format!("feat/{name}")),
            workspace: "w1".into(),
            workspace_label: Some("loopherd".into()),
            claude_args: vec![],
            prompt: None,
            prompt_sent: true,
            created: "2026-10-31T00:00:00Z".into(),
            retired: false,
            retired_at: None,
            outcome: None,
            released_at: None,
            herd: Some("loopherd".into()),
            shepherd: None,
            template: Some("impl".into()),
            params: None,
            socket: None,
            process: None,
            role: None,
            attended: None,
            no_slot: false,
            fold: false,
            after_merge: None,
            unsandboxed: None,
            sockets_unblocked: None,
            claude_config_dir: None,
            earlier: vec![],
            unknown: Default::default(),
        }
    }

    fn entries(records: impl IntoIterator<Item = AgentRecord>) -> BTreeMap<String, AgentRecord> {
        records.into_iter().map(|r| (r.name.clone(), r)).collect()
    }

    fn at(minutes: u64) -> SystemTime {
        humantime::parse_rfc3339("2026-11-01T00:00:00Z").unwrap()
            + Duration::from_secs(minutes * 60)
    }

    fn done(dir: &Path, name: &str, minutes: u64, text: &str) {
        let body = Body::Done { text: text.into() };
        FileMailboxes::at(dir)
            .append(name, &Entry::new(at(minutes), body))
            .unwrap();
    }

    struct Clicked {
        shown: Shown,
        herdr: FakeHerdr,
        opened: Vec<String>,
    }

    /// GitHub's answer to which branch and repo a PR is from, and which repo
    /// each checkout's origin is: `o/r` unless `origins` says otherwise.
    struct Heads {
        head: Result<Option<PrHead>, &'static str>,
        origins: Vec<(PathBuf, Option<&'static str>)>,
        asked: Rc<RefCell<Vec<PathBuf>>>,
    }

    impl Heads {
        fn on(branch: &str) -> Heads {
            let head = PrHead {
                repo: "o/r".into(),
                branch: branch.into(),
            };
            Heads {
                head: Ok(Some(head)),
                origins: vec![],
                asked: Rc::default(),
            }
        }

        fn none() -> Heads {
            Heads {
                head: Ok(None),
                origins: vec![],
                asked: Rc::default(),
            }
        }

        fn failing(err: &'static str) -> Heads {
            Heads {
                head: Err(err),
                origins: vec![],
                asked: Rc::default(),
            }
        }

        fn in_repo(mut self, repo: &str) -> Heads {
            if let Ok(Some(head)) = &mut self.head {
                head.repo = repo.into();
            }
            self
        }

        fn origin(mut self, dir: impl Into<PathBuf>, repo: Option<&'static str>) -> Heads {
            self.origins.push((dir.into(), repo));
            self
        }
    }

    impl PrHeads for Heads {
        fn head_of(&self, pr: &str) -> Result<Option<PrHead>> {
            assert_eq!(pr, PR, "asked about another PR");
            match &self.head {
                Ok(head) => Ok(head.clone()),
                Err(e) => Err(anyhow::anyhow!("{e}")),
            }
        }

        fn repo_at(&self, dir: &Path) -> Option<String> {
            self.asked.borrow_mut().push(dir.into());
            match self.origins.iter().find(|(d, _)| d == dir) {
                Some((_, repo)) => repo.map(str::to_string),
                None => Some("o/r".into()),
            }
        }
    }

    fn click_on(url: &str, records: Vec<AgentRecord>, dir: &Path) -> Clicked {
        click_with(url, records, dir, Heads::none(), FakeHerdr::new(&[]))
    }

    fn click_with(
        url: &str,
        records: Vec<AgentRecord>,
        dir: &Path,
        heads: Heads,
        herdr: FakeHerdr,
    ) -> Clicked {
        let here = Here {
            host: Some("desktop"),
            herd_repo: &|herd| (herd == "loopherd").then(|| "/here/repo".into()),
        };
        let mut opened = vec![];
        let shown = click(
            url,
            &entries(records),
            &FileMailboxes::at(dir),
            &herdr,
            &heads,
            &here,
            &mut |url| {
                opened.push(url.to_string());
                Ok(())
            },
        )
        .unwrap();
        Clicked {
            shown,
            herdr,
            opened,
        }
    }

    #[test]
    fn a_member_whose_report_names_the_pr_gets_the_popup() {
        let dir = tempfile::tempdir().unwrap();
        done(dir.path(), "lh-1", 5, &format!("{PR} adds the thing"));

        let c = click_on(PR, vec![record("lh-1"), record("lh-2")], dir.path());

        assert_eq!(
            c.shown,
            Shown::Popup {
                member: "lh-1".into()
            }
        );
        assert_eq!(
            c.herdr.popups(),
            [(
                POPUP.to_string(),
                vec![
                    ("LOOPHERD_PR_MEMBER".to_string(), "lh-1".to_string()),
                    ("LOOPHERD_PR_URL".to_string(), PR.to_string()),
                ]
            )]
        );
        assert!(c.opened.is_empty());
    }

    fn retired(name: &str) -> AgentRecord {
        AgentRecord {
            retired: true,
            retired_at: Some("2026-11-02T00:00:00Z".into()),
            outcome: None,
            ..record(name)
        }
    }

    fn assert_browser(c: &Clicked, url: &str) {
        assert_eq!(c.shown, Shown::Browser);
        assert_eq!(c.opened, [url]);
        assert!(c.herdr.popups().is_empty());
    }

    #[test]
    fn a_pr_no_open_member_reported_opens_in_the_browser() {
        let dir = tempfile::tempdir().unwrap();
        done(dir.path(), "lh-1", 5, &format!("{PR}3 is a longer number"));
        done(dir.path(), "lh-2", 5, &format!("{PR} merged"));

        let c = click_on(PR, vec![record("lh-1"), retired("lh-2")], dir.path());

        assert_browser(&c, PR);
    }

    #[test]
    fn a_name_fed_again_owns_only_what_its_current_run_reported() {
        let dir = tempfile::tempdir().unwrap();
        done(dir.path(), "lh-1", 5, &format!("{PR} from the first run"));
        let refed = AgentRecord {
            created: "2026-11-01T01:00:00Z".into(),
            claude_config_dir: None,
            earlier: vec![retired("lh-1")],
            ..record("lh-1")
        };

        let c = click_on(PR, vec![refed], dir.path());

        assert_browser(&c, PR);
    }

    #[test]
    fn the_worker_that_reported_the_pr_first_owns_it() {
        let dir = tempfile::tempdir().unwrap();
        done(dir.path(), "lh-1", 5, &format!("{PR} opened"));
        done(dir.path(), "lh-2", 9, &format!("reviewed {PR}"));
        done(dir.path(), "lead", 3, &format!("merge {PR}?"));
        let lead = AgentRecord {
            role: Some(crate::ledger::Role::Lead),
            ..record("lead")
        };

        let c = click_on(PR, vec![record("lh-1"), record("lh-2"), lead], dir.path());

        assert_eq!(
            c.shown,
            Shown::Popup {
                member: "lh-1".into()
            }
        );
    }

    #[test]
    fn a_report_naming_the_pr_in_other_case_still_names_it() {
        let dir = tempfile::tempdir().unwrap();
        done(
            dir.path(),
            "lh-1",
            5,
            "https://github.com/O/R/pull/12 opened",
        );

        let c = click_on(PR, vec![record("lh-1")], dir.path());

        assert_eq!(
            c.shown,
            Shown::Popup {
                member: "lh-1".into()
            }
        );
    }

    #[test]
    fn the_member_on_the_head_branch_beats_a_worker_that_reported_the_pr() {
        let dir = tempfile::tempdir().unwrap();
        done(dir.path(), "lh-1", 5, &format!("reviewed {PR}"));

        let c = click_with(
            PR,
            vec![record("lh-1"), record("lh-2")],
            dir.path(),
            Heads::on("feat/lh-2"),
            FakeHerdr::new(&[]),
        );

        assert_eq!(
            c.shown,
            Shown::Popup {
                member: "lh-2".into()
            }
        );
    }

    #[test]
    fn a_retired_owner_on_the_head_branch_leaves_the_pr_to_the_browser() {
        let dir = tempfile::tempdir().unwrap();
        done(dir.path(), "lh-1", 5, &format!("reviewed {PR}"));

        let c = click_with(
            PR,
            vec![record("lh-1"), retired("lh-2")],
            dir.path(),
            Heads::on("feat/lh-2"),
            FakeHerdr::new(&[]),
        );

        assert_browser(&c, PR);
    }

    #[test]
    fn an_open_member_that_took_over_a_retired_members_branch_gets_the_popup() {
        let dir = tempfile::tempdir().unwrap();
        let mut successor = record("lh-227b");
        successor.branch = Some("feat/lh-227".into());

        let c = click_with(
            PR,
            vec![retired("lh-227"), successor],
            dir.path(),
            Heads::on("feat/lh-227"),
            FakeHerdr::new(&[]),
        );

        assert_eq!(
            c.shown,
            Shown::Popup {
                member: "lh-227b".into()
            }
        );
    }

    #[test]
    fn a_worker_that_reported_the_pr_owns_it_when_github_cant_be_asked() {
        let dir = tempfile::tempdir().unwrap();
        done(dir.path(), "lh-1", 5, &format!("opened {PR}"));

        let c = click_with(
            PR,
            vec![record("lh-1")],
            dir.path(),
            Heads::failing("gh: offline"),
            FakeHerdr::new(&[]),
        );

        assert_eq!(
            c.shown,
            Shown::Popup {
                member: "lh-1".into()
            }
        );
    }

    #[test]
    fn a_link_into_a_pr_no_member_owns_opens_as_clicked() {
        let dir = tempfile::tempdir().unwrap();
        let link = format!("{PR}/files#diff-abc");

        let c = click_on(&link, vec![record("lh-1")], dir.path());

        assert_browser(&c, &link);
    }

    #[test]
    fn an_unreadable_mailbox_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("lh-1.jsonl")).unwrap();
        done(dir.path(), "lh-2", 5, PR);

        let c = click_on(PR, vec![record("lh-1"), record("lh-2")], dir.path());

        assert_eq!(
            c.shown,
            Shown::Popup {
                member: "lh-2".into()
            }
        );
    }

    fn checkout_on(dir: &Path, branch: &str) -> PathBuf {
        let worktree = dir.join("wt");
        std::fs::create_dir(&worktree).unwrap();
        let ok = std::process::Command::new("git")
            .args(["init", "--quiet", "-b", branch])
            .current_dir(&worktree)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .status()
            .unwrap()
            .success();
        assert!(ok, "git init");
        worktree
    }

    /// A member on `laptop`, whose recorded paths are that machine's.
    fn on_laptop(name: &str) -> AgentRecord {
        AgentRecord {
            host: Some("laptop".into()),
            repo: "/laptop/repo".into(),
            worktree: Some("/laptop/wt".into()),
            ..record(name)
        }
    }

    #[test]
    fn a_detached_spawn_hosted_elsewhere_never_matches_by_a_checkout_at_its_path_here() {
        let dir = tempfile::tempdir().unwrap();
        let away = AgentRecord {
            branch: None,
            worktree: Some(checkout_on(dir.path(), "feat/own-branch")),
            ..on_laptop("lh-1")
        };

        let c = click_with(
            PR,
            vec![away],
            dir.path(),
            Heads::on("feat/own-branch"),
            FakeHerdr::new(&[]),
        );

        assert_browser(&c, PR);
    }

    #[test]
    fn a_member_hosted_elsewhere_matches_by_its_recorded_branch_reading_only_the_herds_repo_here() {
        let dir = tempfile::tempdir().unwrap();
        let heads = Heads::on("feat/lh-1");
        let asked = heads.asked.clone();

        let c = click_with(
            PR,
            vec![on_laptop("lh-1")],
            dir.path(),
            heads,
            FakeHerdr::new(&[]),
        );

        assert_eq!(
            c.shown,
            Shown::Popup {
                member: "lh-1".into()
            }
        );
        assert_eq!(*asked.borrow(), [PathBuf::from("/here/repo")]);
    }

    #[test]
    fn a_pr_from_another_repo_isnt_a_member_hosted_elsewheres() {
        let dir = tempfile::tempdir().unwrap();

        let c = click_with(
            PR,
            vec![on_laptop("lh-1")],
            dir.path(),
            Heads::on("feat/lh-1").origin("/here/repo", Some("someone/else")),
            FakeHerdr::new(&[]),
        );

        assert_browser(&c, PR);
    }

    #[test]
    fn a_member_hosted_elsewhere_whose_herds_repo_isnt_known_here_never_matches_by_branch() {
        let dir = tempfile::tempdir().unwrap();
        let away = AgentRecord {
            herd: Some("unknown".into()),
            ..on_laptop("lh-1")
        };

        let c = click_with(
            PR,
            vec![away],
            dir.path(),
            Heads::on("feat/lh-1"),
            FakeHerdr::new(&[]),
        );

        assert_browser(&c, PR);
    }

    #[test]
    fn a_detached_spawn_matches_by_its_worktrees_branch_now() {
        let dir = tempfile::tempdir().unwrap();
        let worktree = checkout_on(dir.path(), "feat/own-branch");
        let detached = AgentRecord {
            branch: Some(String::new()),
            repo: worktree.clone(),
            worktree: Some(worktree),
            ..record("lh-1")
        };

        let c = click_with(
            PR,
            vec![detached],
            dir.path(),
            Heads::on("feat/own-branch"),
            FakeHerdr::new(&[]),
        );

        assert_eq!(
            c.shown,
            Shown::Popup {
                member: "lh-1".into()
            }
        );
    }

    #[test]
    fn a_member_on_the_prs_head_branch_gets_the_popup() {
        let dir = tempfile::tempdir().unwrap();

        let c = click_with(
            PR,
            vec![record("lh-1"), record("lh-2")],
            dir.path(),
            Heads::on("feat/lh-2"),
            FakeHerdr::new(&[]),
        );

        assert_eq!(
            c.shown,
            Shown::Popup {
                member: "lh-2".into()
            }
        );
    }

    #[test]
    fn a_pr_from_another_repo_on_a_members_branch_name_opens_in_the_browser() {
        let dir = tempfile::tempdir().unwrap();

        let c = click_with(
            PR,
            vec![record("lh-1")],
            dir.path(),
            Heads::on("feat/lh-1").in_repo("someone/fork"),
            FakeHerdr::new(&[]),
        );

        assert_browser(&c, PR);
    }

    #[test]
    fn a_pr_from_another_repo_leaves_the_pr_to_the_worker_that_reported_it() {
        let dir = tempfile::tempdir().unwrap();
        done(dir.path(), "lh-1", 5, &format!("opened {PR}"));

        let c = click_with(
            PR,
            vec![record("lh-1"), record("lh-2")],
            dir.path(),
            Heads::on("feat/lh-2").origin("/src/repo", Some("someone/else")),
            FakeHerdr::new(&[]),
        );

        assert_eq!(
            c.shown,
            Shown::Popup {
                member: "lh-1".into()
            }
        );
    }

    #[test]
    fn the_repo_is_compared_ignoring_case() {
        let dir = tempfile::tempdir().unwrap();

        let c = click_with(
            PR,
            vec![record("lh-1")],
            dir.path(),
            Heads::on("feat/lh-1").in_repo("O/R"),
            FakeHerdr::new(&[]),
        );

        assert_eq!(
            c.shown,
            Shown::Popup {
                member: "lh-1".into()
            }
        );
    }

    #[test]
    fn a_members_repo_is_its_worktrees_origin() {
        let dir = tempfile::tempdir().unwrap();
        let in_worktree = AgentRecord {
            worktree: Some("/wt/lh-1".into()),
            ..record("lh-1")
        };

        let c = click_with(
            PR,
            vec![in_worktree],
            dir.path(),
            Heads::on("feat/lh-1")
                .origin("/wt/lh-1", Some("someone/fork"))
                .origin("/src/repo", Some("o/r")),
            FakeHerdr::new(&[]),
        );

        assert_browser(&c, PR);
    }

    #[test]
    fn a_worktree_without_an_origin_falls_back_to_the_members_repo() {
        let dir = tempfile::tempdir().unwrap();
        let gone = AgentRecord {
            worktree: Some("/wt/lh-1".into()),
            ..record("lh-1")
        };

        let c = click_with(
            PR,
            vec![gone],
            dir.path(),
            Heads::on("feat/lh-1").origin("/wt/lh-1", None),
            FakeHerdr::new(&[]),
        );

        assert_eq!(
            c.shown,
            Shown::Popup {
                member: "lh-1".into()
            }
        );
    }

    #[test]
    fn a_member_whose_origin_cant_be_read_never_matches() {
        let dir = tempfile::tempdir().unwrap();
        let unreadable = AgentRecord {
            worktree: Some("/wt/lh-1".into()),
            ..record("lh-1")
        };

        let c = click_with(
            PR,
            vec![unreadable],
            dir.path(),
            Heads::on("feat/lh-1")
                .origin("/wt/lh-1", None)
                .origin("/src/repo", None),
            FakeHerdr::new(&[]),
        );

        assert_browser(&c, PR);
    }

    #[test]
    fn a_retired_member_on_the_head_branch_leaves_it_to_the_browser() {
        let dir = tempfile::tempdir().unwrap();

        let c = click_with(
            PR,
            vec![retired("lh-2")],
            dir.path(),
            Heads::on("feat/lh-2"),
            FakeHerdr::new(&[]),
        );

        assert_browser(&c, PR);
    }

    #[test]
    fn a_pr_github_cant_be_asked_about_opens_in_the_browser() {
        let dir = tempfile::tempdir().unwrap();

        let c = click_with(
            PR,
            vec![record("lh-1")],
            dir.path(),
            Heads::failing("gh: not logged in"),
            FakeHerdr::new(&[]),
        );

        assert_browser(&c, PR);
    }

    #[test]
    fn a_link_into_a_prs_page_finds_the_pr_and_names_it_in_the_popup() {
        let dir = tempfile::tempdir().unwrap();
        done(dir.path(), "lh-1", 5, PR);
        let link = format!("{PR}/files#diff-1");

        let c = click_on(&link, vec![record("lh-1")], dir.path());

        assert_eq!(
            c.shown,
            Shown::Popup {
                member: "lh-1".into()
            }
        );
        assert!(
            c.herdr.popups()[0]
                .1
                .contains(&("LOOPHERD_PR_URL".into(), PR.into()))
        );
    }

    #[test]
    fn a_link_that_isnt_a_pr_opens_as_clicked() {
        let dir = tempfile::tempdir().unwrap();
        let link = "https://github.com/o/r/pulls";

        let c = click_on(link, vec![record("lh-1")], dir.path());

        assert_browser(&c, link);
    }

    #[test]
    fn a_refused_popup_falls_back_to_the_browser() {
        let dir = tempfile::tempdir().unwrap();
        done(dir.path(), "lh-1", 5, PR);
        let herdr = FakeHerdr::new(&[]);
        herdr.refuse_popups();

        let link = format!("{PR}#issuecomment-1");

        let c = click_with(
            &link,
            vec![record("lh-1")],
            dir.path(),
            Heads::none(),
            herdr,
        );

        assert_browser(&c, &link);
    }

    fn note(dir: &Path, name: &str, minutes: u64, text: &str) {
        let body = Body::Note { text: text.into() };
        FileMailboxes::at(dir)
            .append(name, &Entry::new(at(minutes), body))
            .unwrap();
    }

    #[test]
    fn the_card_shows_the_member_its_status_round_and_last_reports() {
        let dir = tempfile::tempdir().unwrap();
        for (minute, text) in [(1, "one"), (2, "two"), (3, "three"), (4, "four")] {
            note(dir.path(), "lh-1", minute, text);
        }
        done(dir.path(), "lh-1", 5, &format!("{PR} first round"));
        done(dir.path(), "lh-1", 9, "fixed the review\nsecond line");
        let start = Entry::new(at(10), Body::Start { resumed: true });
        FileMailboxes::at(dir.path())
            .append("lh-1", &start)
            .unwrap();
        let herdr = FakeHerdr::new(&[]).with_raw_agent(crate::herdr::Agent {
            name: Some("lh-1".into()),
            pane_id: "w1:p1".into(),
            tab_id: "w1:t1".into(),
            status: crate::herdr::AgentStatus::Working,
            session_id: Some("abc".into()),
            launch_pending: false,
            cwd: None,
            title: None,
            display_agent: None,
        });

        let text = card(
            "lh-1",
            PR,
            &entries([record("lh-1")]),
            &FileMailboxes::at(dir.path()),
            &herdr,
            None,
            80,
        )
        .unwrap();

        assert_eq!(
            text,
            format!(
                "{PR}\n\
                 \n\
                 member    lh-1\n\
                 herd      loopherd\n\
                 status    working\n\
                 template  impl\n\
                 review    round 2\n\
                 \n\
                 last reports\n\
                 2026-11-01 00:02  note  two\n\
                 2026-11-01 00:03  note  three\n\
                 2026-11-01 00:04  note  four\n\
                 2026-11-01 00:05  done  {PR} first round\n\
                 2026-11-01 00:09  done  fixed the review second line\n\
                 \n\
                 q or Esc to close\n"
            )
        );
    }

    #[test]
    fn the_card_shows_a_member_whose_session_continued_from_the_one_herdr_lists_as_live() {
        let dir = tempfile::tempdir().unwrap();
        let herdr = FakeHerdr::new(&[])
            .with_live_agent(Some("lh-1"), Some("old"), "w1:p1")
            .with_continuation("old", "abc");

        let text = card(
            "lh-1",
            PR,
            &entries([record("lh-1")]),
            &FileMailboxes::at(dir.path()),
            &herdr,
            None,
            80,
        )
        .unwrap();

        assert!(text.contains("status    idle\n"), "{text}");
    }

    #[test]
    fn the_card_says_what_it_cant_know() {
        let dir = tempfile::tempdir().unwrap();
        let bare = AgentRecord {
            herd: None,
            template: None,
            ..record("lh-1")
        };
        let herdr = FakeHerdr::new(&[]);
        herdr.set_unreachable(true);

        let text = card(
            "lh-1",
            PR,
            &entries([bare]),
            &FileMailboxes::at(dir.path()),
            &herdr,
            None,
            80,
        )
        .unwrap();

        assert_eq!(
            text,
            format!(
                "{PR}\n\
                 \n\
                 member    lh-1\n\
                 herd      -\n\
                 status    unknown (herdr unreachable)\n\
                 template  -\n\
                 review    no done report yet\n\
                 \n\
                 last reports\n\
                 none\n\
                 \n\
                 q or Esc to close\n"
            )
        );
    }

    #[test]
    fn a_member_no_longer_in_herdr_shows_as_gone() {
        let dir = tempfile::tempdir().unwrap();

        let text = card(
            "lh-1",
            PR,
            &entries([record("lh-1")]),
            &FileMailboxes::at(dir.path()),
            &FakeHerdr::new(&[]),
            None,
            80,
        )
        .unwrap();

        assert!(text.contains("\nstatus    gone\n"), "{text}");
    }

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[test]
    fn the_popup_waits_for_q_or_escape() {
        for close in [KeyCode::Char('q'), KeyCode::Esc] {
            let mut events = vec![
                key(KeyCode::Char('x')),
                key(KeyCode::Enter),
                Event::Resize(80, 24),
                key(close),
                key(KeyCode::Char('z')),
            ]
            .into_iter();

            wait_to_close(&mut || Ok(events.next().unwrap())).unwrap();

            assert_eq!(events.next(), Some(key(KeyCode::Char('z'))), "{close:?}");
        }
    }

    #[test]
    fn a_long_report_is_cut_to_the_popup_width() {
        let dir = tempfile::tempdir().unwrap();
        done(dir.path(), "lh-1", 5, &format!("{PR} {}", "x".repeat(200)));

        let text = card(
            "lh-1",
            PR,
            &entries([record("lh-1")]),
            &FileMailboxes::at(dir.path()),
            &FakeHerdr::new(&[]),
            None,
            40,
        )
        .unwrap();

        assert!(
            text.contains("\n2026-11-01 00:05  done  https://github.…\n"),
            "{text}"
        );
    }

    #[test]
    fn wide_characters_are_cut_by_the_columns_they_take() {
        let dir = tempfile::tempdir().unwrap();
        done(dir.path(), "lh-1", 5, &"界".repeat(20));

        let text = card(
            "lh-1",
            PR,
            &entries([record("lh-1")]),
            &FileMailboxes::at(dir.path()),
            &FakeHerdr::new(&[]),
            None,
            30,
        )
        .unwrap();

        assert!(text.contains("\n2026-11-01 00:05  done  界界…\n"), "{text}");
    }

    #[test]
    fn a_card_that_failed_shows_the_error_cut_to_the_width() {
        let error = anyhow!("{} is not in the ledger\nsecond line", "x".repeat(30));

        assert_eq!(
            failed_card(&error, 20),
            "loopherd pr: xxxxxx…\nsecond line\n\nq or Esc to close\n"
        );
    }

    #[test]
    fn a_card_that_failed_strips_escapes_from_the_error() {
        let error = anyhow!("gh: \x1b[31mnot logged in\x1b[0m\x07\nmailbox \x1b]0;x");

        let text = failed_card(&error, 80);

        assert!(
            !text.chars().any(|c| c.is_control() && c != '\n'),
            "{text:?}"
        );
        assert!(
            text.starts_with("loopherd pr: gh: not logged in\nmailbox ]0;x\n"),
            "{text:?}"
        );
    }
}
