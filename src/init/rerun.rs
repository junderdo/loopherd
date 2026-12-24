//! `loopherd init` in a repo whose herd exists: re-asks the settings it can
//! change in place, each changed answer shown as its own diff, then offers
//! the herd's pending migrations as `loopherd herd upgrade` does.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Result, bail};
use toml_edit::{DocumentMut, Item, value};

use super::{
    GitHub, Herd, Limit, MergeGuard, MergeMethod, Paths, Recorded, Request, account, ask,
    ask_context_limit, ask_max, asked_lead_defaults, checks, explain, gh_output, herd,
    lead_default_list, lead_defaults, lead_file, merge_guard, merge_method, parse_branch,
    prompt_file, rendered, switch_lines, tracker,
};
use crate::line_ending;

/// Re-runs init on `name`, the herd that runs `repo`.
pub(super) fn rerun(
    paths: &Paths,
    repo: PathBuf,
    name: String,
    req: Request,
    ask: &ask::Asker,
) -> Result<Vec<String>> {
    refuse_fixed_flags(&req)?;
    if let Err(invalid) = herd::checked_repo(paths, &name) {
        bail!("{invalid}; fix it, then run init again");
    }
    let herd_file = paths.definitions.location(&name)?;
    let lead_file = lead_file(paths, &name);
    let recorded = Recorded::read(paths, &name);
    let base = recorded.as_ref().and_then(|r| base(paths, &repo, &name, r));
    let mut run = Rerun {
        paths,
        name: &name,
        ask,
        herd_file: &herd_file,
        // What init would write for the herd as it stands, to find where a
        // setting's text sits; none when the herd file doesn't say enough.
        base: base.clone().map(|(herd, _)| herd),
        tracker_known: base.is_some_and(|(_, known)| known),
        checks_as_init_writes: recorded
            .as_ref()
            .is_some_and(|r| !r.checks.is_empty() && !r.checks_reworded),
        steps: vec![],
        staged: vec![],
        shown: String::new(),
    };
    run.checks(req.checks)?;
    run.max(req.max)?;
    let has_lead = run.doc()?.contains_key("lead");
    match has_lead {
        true if req.lead == Some(false) => {
            bail!("init doesn't remove a herd's lead; drop --no-lead")
        }
        true => run.merge_guard(req.merge_guard)?,
        false => run.lead(&lead_file, req.lead, req.merge_guard)?,
    }
    run.context_limit(req.context_limit)?;
    run.account(req.gh_account)?;
    run.branch()?;
    run.write_staged()?;

    // The settled branch, which GitHub or origin may not name yet.
    let branch = run.base.as_ref().map(|base| base.branch.clone());
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    let how = herd::Upgrade {
        running_leads: req.running_leads,
        now: SystemTime::now(),
        terminal: ask.terminal.then_some(&mut input as &mut dyn BufRead),
        render: &|herd, template| super::template(paths, herd, template, branch.as_deref()),
        local_tracker: &super::tracker_is_local,
        members: req.members,
        // Without a terminal a re-run asks GitHub nothing.
        lacks_wayfinding_setup: &|herd| match ask.terminal {
            true => super::lacks_wayfinding_setup(paths, herd),
            false => super::lacks_wayfinding_docs(paths, herd),
        },
        wayfinding_setup: &|herd| super::wayfinding_setup(paths, herd),
    };
    let mut out: Box<dyn Write> = match ask.terminal {
        true => Box::new(std::io::stderr()),
        false => Box::new(std::io::stdout()),
    };
    herd::upgrade(paths, Some(&name), how, &mut out)?;
    let mut lines = vec![];
    if !run.steps.is_empty() {
        lines.push("Next:".into());
        for (n, step) in run.steps.iter().enumerate() {
            lines.push(format!("  {}. {step}", n + 1));
        }
    }
    Ok(lines)
}

/// Refuses the flags for what a re-run never changes.
fn refuse_fixed_flags(req: &Request) -> Result<()> {
    let fixed = [
        (req.member_prefix.is_some(), "--member-prefix"),
        (req.tracker.is_some(), "--tracker"),
        (req.github.is_some(), "--repo"),
        (req.no_github, "--no-github"),
        (!req.with.is_empty(), "--with"),
    ];
    if let Some((_, flag)) = fixed.iter().find(|(given, _)| *given) {
        bail!(
            "{flag} sets up a new herd, and this repo's herd exists; \
             run loopherd herd upgrade for what newer init adds"
        );
    }
    Ok(())
}

/// The method the lead prompt's merge-ask line names; a missing or unreadable
/// prompt reads as squash, as a prompt without that line does.
fn written_merge_method(paths: &Paths, lead_file: &Path) -> MergeMethod {
    let lead = paths
        .definitions
        .read_prompt(prompt_file(lead_file))
        .unwrap_or_default();
    merge_ask_method(&lead)
}

/// The method `lead`'s merge-ask line names, the word after
/// `gh pr merge <n> --repo <slug>`: squash unless it is `--merge`, as for a
/// herd without a lead, whose prompt has no such line.
fn merge_ask_method(lead: &str) -> MergeMethod {
    let says_merge = lead.lines().any(|line| {
        let words: Vec<&str> = line
            .split_whitespace()
            .map(|word| word.trim_start_matches('`'))
            .collect();
        words
            .windows(7)
            .any(|w| w[..5] == ["gh", "pr", "merge", "<n>", "--repo"] && w[6] == "--merge")
    });
    match says_merge {
        true => MergeMethod::Merge,
        false => MergeMethod::Squash,
    }
}

/// The herd as today's init would settle it from what its herd file records,
/// and whether its tracker is known. Without the repo's tracker doc, the
/// tracker is the built-in one whose `[queue] source` the herd file has; when
/// none matches it is unknown, and GitHub's herd still places other settings.
fn base(paths: &Paths, repo: &Path, name: &str, recorded: &Recorded) -> Option<(Herd, bool)> {
    let herd_with = |tracker| settled(paths, repo, name, recorded, tracker);
    if tracker::read(&repo.join(tracker::TRACKER_DOC))
        .ok()?
        .is_some()
    {
        return Some((herd_with(tracker::resolve(repo, None).ok()?)?, true));
    }
    let herd_file = paths.definitions.location(name).ok()?;
    let source = queue_source(&paths.definitions.read(name).ok()?);
    let mut herds = [super::Tracker::GitHub, super::Tracker::Local]
        .into_iter()
        .filter_map(|choice| tracker::resolve(repo, Some(choice)).ok())
        .filter_map(herd_with)
        .peekable();
    let github = herds.peek()?.clone();
    let matched = herds.find(|herd| {
        source.is_some()
            && rendered(paths, herd).is_ok_and(|r| {
                r.files
                    .iter()
                    .any(|(path, text)| *path == herd_file && queue_source(text) == source)
            })
    });
    Some(match matched {
        Some(herd) => (herd, true),
        None => (github, false),
    })
}

pub(super) fn queue_source(herd_file: &str) -> Option<String> {
    let herd: toml::Table = herd_file.parse().ok()?;
    let source = herd.get("queue")?.get("source")?.as_str()?;
    // A CRLF herd file keeps its line endings inside multi-line strings.
    Some(source.replace("\r\n", "\n"))
}

fn settled(
    paths: &Paths,
    repo: &Path,
    name: &str,
    recorded: &Recorded,
    tracker: tracker::Tracker,
) -> Option<Herd> {
    let github = recorded.github.as_ref().map(|slug| GitHub {
        slug: slug.clone(),
        account: recorded.account.clone().unwrap_or_default(),
        token: String::new(),
    });
    let defaults = lead_defaults(paths).ok()?;
    Some(Herd {
        repo: repo.to_path_buf(),
        name: name.to_string(),
        member_prefix: recorded.member_prefix.clone(),
        github,
        branch: recorded.branch.clone()?,
        checks: recorded.checks.clone(),
        max: recorded.max.unwrap_or(3),
        lead: recorded.lead,
        switches: switch_lines(&defaults),
        new_lead_defaults: vec![],
        merge_guard: herd::merge_guard(paths, name).ok().flatten(),
        merge_method: written_merge_method(paths, &lead_file(paths, name)),
        context_limit: recorded.context_limit,
        config_limit: String::new(),
        docs: vec![],
        agents_steps: vec![],
        groom: recorded.groom,
        grill: recorded.grill,
        wayfinding: recorded.wayfinding,
        grill_batch: recorded.grill_batch,
        dropped: vec![],
        default: recorded.default,
        literal_account: recorded.literal_account,
        unnamed_merges: recorded.unnamed_merges,
        tracker,
    })
}

struct Rerun<'a> {
    paths: &'a Paths,
    name: &'a str,
    ask: &'a ask::Asker,
    herd_file: &'a Path,
    base: Option<Herd>,
    /// Whether the base's tracker is the herd's, which the lead's prompt follows.
    tracker_known: bool,
    checks_as_init_writes: bool,
    steps: Vec<String>,
    /// Off a terminal, each file's edits so far, written only once every
    /// flagged setting has been placed, so a refused flag writes nothing.
    staged: Vec<Edit>,
    /// The diffs of the staged edits, shown when they are written.
    shown: String,
}

/// One file's text now and with a change made.
struct Edit {
    path: PathBuf,
    was: String,
    now: String,
}

impl Rerun<'_> {
    fn checks(&mut self, given: &[String]) -> Result<()> {
        let probe = |herd: &mut Herd| herd.checks = vec!["loopherd-probe".into()];
        let base = match self.checks_as_init_writes {
            true => self.placeable(probe)?,
            false => None,
        };
        let Some(base) = base else {
            return self.skip(
                !given.is_empty(),
                "checks",
                &format!("[template.issue]'s prompt in {}", self.herd_file.display()),
            );
        };
        let checks = checks(given, &base.checks, self.ask)?;
        self.carry(|herd| herd.checks = checks.clone())
    }

    fn max(&mut self, given: Option<u64>) -> Result<()> {
        let doc = self.doc()?;
        let Some(current) = doc
            .get("queue")
            .and_then(|q| q.get("max"))
            .and_then(Item::as_integer)
        else {
            return self.skip(given.is_some(), "max", "[queue] max");
        };
        let max = ask_max(self.ask, given, &current.to_string())?;
        if max as i64 == current {
            return Ok(());
        }
        if self.set_key(&["queue", "max"], Some(value(max as i64)))? {
            self.update(|herd| herd.max = max);
        }
        Ok(())
    }

    /// Asked only of a lead with merge off, which `merge_guard` guards.
    fn merge_guard(&mut self, given: Option<MergeGuard>) -> Result<()> {
        let Some(current) = herd::merge_guard(self.paths, self.name)? else {
            if given.is_some() {
                bail!("--merge-guard is for a lead with merge off, and this herd's has it on");
            }
            return Ok(());
        };
        let guard = merge_guard(self.ask, given, Some(current))?;
        if guard == current {
            return Ok(());
        }
        self.switch_guard(current, guard)
    }

    /// Credentials also change every gh command's token and require sandboxed
    /// workers, so the switch is carried as init's text; back to hook, the key
    /// alone does.
    fn switch_guard(&mut self, from: MergeGuard, to: MergeGuard) -> Result<()> {
        let carried = match &self.base {
            Some(base) => {
                let from = Herd {
                    merge_guard: Some(from),
                    ..base.clone()
                };
                let to = Herd {
                    merge_guard: Some(to),
                    ..base.clone()
                };
                self.carried(&from, &to)?
            }
            None => None,
        };
        let applied = match carried {
            Some(edits) if !edits.is_empty() => self.offer(edits)?,
            _ if to == MergeGuard::Hook => {
                self.set_key(&["lead", "merge_guard"], Some(value(to.name())))?
            }
            _ => {
                let why = format!(
                    "merge_guard: not changed, as the herd's text isn't init's own; in {} set \
                     [lead] merge_guard = \"credentials\", [worker] sandbox = \"require\" and \
                     each gh command's GH_TOKEN=${{GH_TOKEN:-$(gh auth token --user <login>)}}",
                    self.herd_file.display()
                );
                // Off a terminal only a flag asks for the switch.
                if !self.ask.terminal {
                    bail!(why);
                }
                eprintln!("{why}");
                false
            }
        };
        if applied {
            self.guarded(to);
        }
        Ok(())
    }

    fn lead(
        &mut self,
        lead_file: &Path,
        given: Option<bool>,
        guard: Option<MergeGuard>,
    ) -> Result<()> {
        let Some(base) = self.base.clone().filter(|_| self.tracker_known) else {
            return self.skip(guard.is_some(), "lead", "a [lead] table");
        };
        let question =
            "Give the herd a lead, a member that feeds, watches and verifies its workers?";
        if !self.ask.yes(question, explain::LEAD, given, false)? {
            if guard.is_some() {
                bail!(
                    "--merge-guard is for a lead, and init adds one to a herd only on a terminal"
                );
            }
            return Ok(());
        }
        let staged = self.staged.iter().any(|edit| edit.path == lead_file);
        if staged || self.paths.definitions.has_prompt(prompt_file(lead_file)) {
            eprintln!(
                "lead: not added, as {} already exists and init never replaces a lead prompt",
                lead_file.display()
            );
            return Ok(());
        }
        let (new_lead_defaults, defaults) = asked_lead_defaults(self.paths, self.ask, guard)?;
        let guard = match defaults.merge {
            true => None,
            false => Some(merge_guard(self.ask, guard, None)?),
        };
        if guard == Some(MergeGuard::Credentials) && base.github.is_none() {
            bail!(
                "merge_guard = \"credentials\" needs the herd's repo on GitHub, \
                 and its merged check names none"
            );
        }
        let merge_method = match &base.github {
            Some(github) => {
                let token = match gh_output(None, &["auth", "token", "--user", &github.account]) {
                    Ok(out) if out.status.success() => {
                        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
                    }
                    Ok(out) => Err(String::from_utf8_lossy(&out.stderr).into_owned()),
                    Err(err) => Err(err.to_string()),
                };
                let token = token.as_deref().map(str::trim).map_err(String::as_str);
                merge_method(&github.slug, token, self.ask)?
            }
            None => MergeMethod::Squash,
        };
        // Added with hook, whose [lead] table is the only text it adds;
        // credentials is then its own change.
        let led = Herd {
            lead: true,
            switches: switch_lines(&defaults),
            merge_guard: guard.map(|_| MergeGuard::Hook),
            merge_method,
            ..base.clone()
        };
        // Rendered with the lead's merge method, so the herd file's diff is only the table.
        let unled = Herd {
            merge_method,
            ..base.clone()
        };
        let (with_lead, without_lead) = (
            rendered(self.paths, &led)?.files,
            rendered(self.paths, &unled)?.files,
        );
        let text_of = |files: &[(PathBuf, String)], path: &Path| {
            files
                .iter()
                .find(|(p, _)| p == path)
                .map(|(_, text)| text.clone())
        };
        let (Some(prompt), Some(with_lead), Some(without_lead)) = (
            text_of(&with_lead, lead_file),
            text_of(&with_lead, self.herd_file),
            text_of(&without_lead, self.herd_file),
        ) else {
            bail!("init rendered no lead prompt or herd file");
        };
        let diff = similar::TextDiff::from_lines(&without_lead, &with_lead);
        if diff
            .iter_all_changes()
            .any(|change| change.tag() == similar::ChangeTag::Delete)
        {
            bail!("init's [lead] table changes more of the herd file than the table");
        }
        let table: String = diff
            .iter_all_changes()
            .filter(|change| change.tag() == similar::ChangeTag::Insert)
            .map(|change| change.value())
            .collect();
        let was = self.herd_text()?;
        let mut now = format!("{}\n{}", was.trim_end(), table.trim_end_matches('\n')) + "\n";
        if merge_method == MergeMethod::Merge {
            let mut doc: DocumentMut = now.parse()?;
            herd::add_declined(&mut doc, herd::SQUASH_MERGE);
            now = doc.to_string();
        }
        let now = line_ending::restore(&was, &now);
        let edits = vec![
            Edit {
                path: lead_file.to_path_buf(),
                was: String::new(),
                now: prompt,
            },
            Edit {
                path: self.herd_file.to_path_buf(),
                was,
                now,
            },
        ];
        if !self.offer(edits)? {
            return Ok(());
        }
        if !new_lead_defaults.is_empty() {
            let config = herd::config_file(self.paths);
            crate::config::set_lead_switches(&config, &new_lead_defaults)?;
            eprintln!(
                "set the lead defaults in {}: {}",
                config.display(),
                lead_default_list(&new_lead_defaults)
            );
        }
        self.base = Some(led);
        self.steps.push(format!("loopherd lead {}", self.name));
        if guard == Some(MergeGuard::Credentials) {
            self.switch_guard(MergeGuard::Hook, MergeGuard::Credentials)?;
        }
        Ok(())
    }

    fn context_limit(&mut self, given: Option<String>) -> Result<()> {
        let doc = self.doc()?;
        let Some(issue) = doc
            .get("template")
            .and_then(|t| t.get("issue"))
            .and_then(Item::as_table_like)
        else {
            return self.skip(given.is_some(), "context_limit", "a [template.issue] table");
        };
        let current = match issue.get("context_limit") {
            None => None,
            Some(limit) => match (limit.as_integer(), limit.as_str()) {
                (Some(tokens), _) => Some(Limit::Tokens(tokens as u64)),
                (_, Some(limit)) => Some(crate::context::limit("context_limit", limit)?),
                _ => bail!(
                    "context_limit in {} is neither tokens nor a percentage",
                    self.herd_file.display()
                ),
            },
        };
        let default = current.map(|l| l.to_string()).unwrap_or_default();
        let (limit, _) = ask_context_limit(self.paths, self.ask, given, &default)?;
        if limit == current {
            return Ok(());
        }
        let limit_value = limit.map(|limit| match limit {
            Limit::Tokens(tokens) => value(tokens as i64),
            percent => value(percent.to_string()),
        });
        if self.set_key(&["template", "issue", "context_limit"], limit_value)? {
            self.update(|herd| herd.context_limit = limit);
        }
        Ok(())
    }

    fn account(&mut self, given: Option<&str>) -> Result<()> {
        if self.base.as_ref().is_some_and(|b| b.github.is_none()) {
            if given.is_some() {
                bail!("--gh-account needs a GitHub repo, and this herd's merged check names none");
            }
            return Ok(());
        }
        let probe = |herd: &mut Herd| {
            if let Some(github) = &mut herd.github {
                github.account = "loopherd-probe".into();
            }
        };
        let Some(base) = self.placeable(probe)? else {
            return self.skip(
                given.is_some(),
                "gh account",
                &format!("{} and the lead's prompt", self.herd_file.display()),
            );
        };
        if given.is_none() && !self.ask.terminal {
            return Ok(());
        }
        let current = base.github.map(|g| g.account).unwrap_or_default();
        // Checked against gh's logins only when it changes, so Enter keeps an
        // account gh has since logged out of.
        let logged_in =
            |wanted: &str| account(&current, Some(wanted), &ask::Asker { terminal: false });
        let account = match given {
            Some(given) => logged_in(given)?,
            None => self.ask.value(
                "gh account",
                explain::GH_ACCOUNT,
                None,
                Some(&current),
                "",
                |answer| match answer == current {
                    true => Ok(current.clone()),
                    false => logged_in(answer),
                },
            )?,
        };
        self.carry(|herd| {
            if let Some(github) = &mut herd.github {
                github.account = account.clone();
            }
        })
    }

    fn branch(&mut self) -> Result<()> {
        let Some(base) = self.placeable(|herd| herd.branch = "loopherd-probe".into())? else {
            return self.skip(
                false,
                "default branch",
                &format!("{} and the lead's prompt", self.herd_file.display()),
            );
        };
        let branch = self.ask.value(
            "Default branch",
            explain::DEFAULT_BRANCH,
            None,
            Some(&base.branch),
            "",
            parse_branch,
        )?;
        self.carry(|herd| herd.branch = branch.clone())
    }

    /// The base, when a change `probe` makes to it can be carried into the
    /// herd's files: the setting's text is as init writes it.
    fn placeable(&self, probe: impl Fn(&mut Herd)) -> Result<Option<Herd>> {
        let Some(base) = &self.base else {
            return Ok(None);
        };
        let mut probed = base.clone();
        probe(&mut probed);
        Ok(self.carried(base, &probed)?.map(|_| base.clone()))
    }

    /// Offers what `change` makes of init's text, carried into the herd's files.
    fn carry(&mut self, change: impl Fn(&mut Herd)) -> Result<()> {
        let Some(base) = self.base.clone() else {
            return Ok(());
        };
        let mut changed = base.clone();
        change(&mut changed);
        match self.carried(&base, &changed)? {
            Some(edits) if edits.is_empty() => {}
            Some(edits) => {
                if self.offer(edits)? {
                    self.base = Some(changed);
                }
            }
            None => eprintln!(
                "not changed: the herd's files no longer read as init wrote them; \
                 edit {} by hand",
                self.herd_file.display()
            ),
        }
        Ok(())
    }

    /// Each of the herd's files with the text init writes for `from` changed
    /// to what it writes for `to`; none when that text isn't in a file.
    fn carried(&self, from: &Herd, to: &Herd) -> Result<Option<Vec<Edit>>> {
        let mut edits = vec![];
        for ((path, was), (_, now)) in rendered(self.paths, from)?
            .files
            .iter()
            .zip(rendered(self.paths, to)?.files.iter())
        {
            if was == now {
                continue;
            }
            let actual = self.text(path).unwrap_or_default();
            // Init renders LF; git may have checked the file out with CRLF.
            match placed(was, now, &actual.replace("\r\n", "\n")) {
                Some(placed) => edits.push(Edit {
                    path: path.clone(),
                    now: line_ending::restore(&actual, &placed),
                    was: actual,
                }),
                None => return Ok(None),
            }
        }
        Ok(Some(edits))
    }

    fn set_key(&mut self, keys: &[&str], new: Option<Item>) -> Result<bool> {
        let was = self.herd_text()?;
        let mut doc: DocumentMut = was.parse()?;
        let (last, parents) = keys.split_last().expect("a key");
        let mut table = doc.as_table_mut() as &mut dyn toml_edit::TableLike;
        for key in parents {
            table = table
                .get_mut(key)
                .and_then(Item::as_table_like_mut)
                .expect("the asker checked the table exists");
        }
        match (new, table.get_mut(last).and_then(Item::as_value_mut)) {
            (Some(Item::Value(mut new)), Some(old)) => {
                *new.decor_mut() = old.decor().clone();
                *old = new;
            }
            (Some(new), _) => {
                table.insert(last, new);
            }
            (None, _) => {
                table.remove(last);
            }
        }
        let edit = Edit {
            path: self.herd_file.to_path_buf(),
            now: line_ending::restore(&was, &doc.to_string()),
            was,
        };
        self.offer(vec![edit])
    }

    /// `path`'s text as the re-run has left it: staged, or else on disk.
    fn text(&self, path: &Path) -> Option<String> {
        if let Some(edit) = self.staged.iter().find(|edit| edit.path == path) {
            return Some(edit.now.clone());
        }
        match path == self.herd_file {
            true => self.paths.definitions.read(self.name).ok(),
            false => self.paths.definitions.read_prompt(prompt_file(path)).ok(),
        }
    }

    fn herd_text(&self) -> Result<String> {
        match self.staged.iter().find(|edit| edit.path == self.herd_file) {
            Some(edit) => Ok(edit.now.clone()),
            None => self.paths.definitions.read(self.name),
        }
    }

    fn doc(&self) -> Result<DocumentMut> {
        Ok(self.herd_text()?.parse()?)
    }

    /// Shows each edit's diff and makes them on a yes on a terminal; off one,
    /// stages them for [`write_staged`](Self::write_staged).
    fn offer(&mut self, edits: Vec<Edit>) -> Result<bool> {
        let mut shown = String::new();
        for edit in &edits {
            let path = edit.path.display().to_string();
            let old_name = match edit.was.is_empty() {
                true => "/dev/null",
                false => &path,
            };
            let diff = similar::TextDiff::from_lines(&edit.was, &edit.now);
            shown.push_str(&diff.unified_diff().header(old_name, &path).to_string());
        }
        if !self.ask.terminal {
            self.shown.push_str(&shown);
            for edit in edits {
                match self
                    .staged
                    .iter_mut()
                    .find(|staged| staged.path == edit.path)
                {
                    Some(staged) => staged.now = edit.now,
                    None => self.staged.push(edit),
                }
            }
            return Ok(true);
        }
        eprint!("{shown}");
        if !self.ask.yes("Apply?", "", None, true)? {
            return Ok(false);
        }
        self.apply(edits)?;
        Ok(true)
    }

    fn write_staged(&mut self) -> Result<()> {
        print!("{}", std::mem::take(&mut self.shown));
        let staged = std::mem::take(&mut self.staged);
        self.apply(staged.into_iter().filter(|e| e.was != e.now).collect())
    }

    /// Makes `edits` all or none: refuses if any file no longer reads as its
    /// `was`, and undoes the written ones if a later write fails.
    fn apply(&self, edits: Vec<Edit>) -> Result<()> {
        for edit in &edits {
            if !self.reads_as_was(edit) {
                bail!(
                    "{} changed while init asked; run it again",
                    edit.path.display()
                );
            }
        }
        let (new, changed): (Vec<_>, Vec<_>) =
            edits.into_iter().partition(|edit| self.is_new(edit));
        let (herd_edits, prompts): (Vec<_>, Vec<_>) = changed
            .into_iter()
            .partition(|edit| edit.path == self.herd_file);
        let mut written: Vec<&Edit> = vec![];
        for edit in new.iter().chain(&herd_edits).chain(&prompts) {
            if let Err(e) = self.write(edit) {
                let left: Vec<String> = written
                    .iter()
                    .rev()
                    .filter(|done| !self.undo(done))
                    .map(|done| done.path.display().to_string())
                    .collect();
                return match left.is_empty() {
                    true => Err(e),
                    false => bail!("{e:#}; left changed: {}", left.join(", ")),
                };
            }
            written.push(edit);
        }
        Ok(())
    }

    /// A prompt file init adds, rather than one it changes.
    fn is_new(&self, edit: &Edit) -> bool {
        edit.was.is_empty() && edit.path != self.herd_file
    }

    fn reads_as_was(&self, edit: &Edit) -> bool {
        let file = prompt_file(&edit.path);
        if self.is_new(edit) {
            return !self.paths.definitions.has_prompt(file);
        }
        let actual = match edit.path == self.herd_file {
            true => self.paths.definitions.read(self.name).ok(),
            false => self.paths.definitions.read_prompt(file).ok(),
        };
        actual.as_deref() == Some(edit.was.as_str())
    }

    fn write(&self, edit: &Edit) -> Result<()> {
        let file = prompt_file(&edit.path);
        if self.is_new(edit) {
            return self.paths.definitions.create_prompt(file, &edit.now);
        }
        if edit.path == self.herd_file {
            return herd::rewrite(self.paths, self.name, &edit.was, &edit.now);
        }
        let (was, now) = (edit.was.clone(), edit.now.clone());
        self.paths.definitions.update_prompt(
            file,
            Box::new(move |original, path| {
                if original != was {
                    bail!("{} changed while init asked; run it again", path.display());
                }
                Ok(Some(now))
            }),
        )?;
        Ok(())
    }

    /// Puts back what [`write`](Self::write) made of `edit`, unless the file
    /// no longer reads as written; whether it did.
    fn undo(&self, edit: &Edit) -> bool {
        let file = prompt_file(&edit.path);
        if self.is_new(edit) {
            return self
                .paths
                .definitions
                .remove_prompt(file, &edit.now)
                .is_ok();
        }
        let is_herd_file = edit.path == self.herd_file;
        // herd::rewrite writes the herd file in its own line ending; prompts are written as is.
        let written = match is_herd_file {
            true => line_ending::restore(&edit.was, &edit.now),
            false => edit.now.clone(),
        };
        let was = edit.was.clone();
        let restore: crate::authority::Change<'_> =
            Box::new(move |original, _| match original == written {
                true => Ok(Some(was)),
                false => bail!("changed since written"),
            });
        let restored = match is_herd_file {
            true => self.paths.definitions.update(self.name, restore),
            false => self.paths.definitions.update_prompt(file, restore),
        };
        restored.is_ok()
    }

    fn update(&mut self, change: impl FnOnce(&mut Herd)) {
        if let Some(base) = &mut self.base {
            change(base);
        }
    }

    fn guarded(&mut self, guard: MergeGuard) {
        self.update(|herd| herd.merge_guard = Some(guard));
        if guard == MergeGuard::Credentials {
            self.steps.push(format!(
                "loopherd merge-guard {}, then make and store the lead's token as it says",
                self.name
            ));
        }
    }

    /// Says on a terminal that `setting` isn't as init writes it and so is
    /// edited by hand at `place`; off one, refuses the flag that asked for it.
    fn skip(&self, flagged: bool, setting: &str, place: &str) -> Result<()> {
        if flagged && !self.ask.terminal {
            bail!(
                "{setting}: not changed, as the herd's text isn't init's own; edit it in {place}"
            );
        }
        if self.ask.terminal {
            eprintln!(
                "{setting}: not asked, as the herd's text isn't init's own; edit it in {place}"
            );
        }
        Ok(())
    }
}

/// `actual` with each run of lines that differs between `was` and `now`
/// replaced, where that run appears in `actual` as often as in `was`; none
/// when one doesn't.
fn placed(was: &str, now: &str, actual: &str) -> Option<String> {
    let lines =
        |text: &str| -> Vec<String> { text.split_inclusive('\n').map(String::from).collect() };
    let (was_lines, now_lines, actual_lines) = (lines(was), lines(now), lines(actual));
    let mut hunks: Vec<(Vec<String>, Vec<String>)> = vec![];
    for op in similar::capture_diff_slices(similar::Algorithm::Myers, &was_lines, &now_lines) {
        let (mut old, mut new) = (op.old_range(), op.new_range());
        match op.tag() {
            similar::DiffTag::Equal => continue,
            // An insert is placed after the line before it, or before the first.
            similar::DiffTag::Insert if old.start > 0 => {
                old.start -= 1;
                new.start -= 1;
            }
            similar::DiffTag::Insert => {
                old.end += 1;
                new.end += 1;
            }
            _ => {}
        }
        hunks.push((was_lines[old].to_vec(), now_lines[new].to_vec()));
    }
    let at = |lines: &[String], block: &[String]| -> Vec<usize> {
        (0..=lines.len().saturating_sub(block.len()))
            .filter(|&i| lines.len() >= block.len() && lines[i..i + block.len()] == *block)
            .collect()
    };
    let mut replacements: Vec<(usize, usize, &[String])> = vec![];
    for (old, new) in &hunks {
        let same: Vec<_> = hunks.iter().filter(|(o, _)| o == old).collect();
        if same.iter().any(|(_, n)| n != new) {
            return None;
        }
        let found = at(&actual_lines, old);
        if found.is_empty() || found.len() != at(&was_lines, old).len() || found.len() != same.len()
        {
            return None;
        }
        for start in found {
            if !replacements.iter().any(|(s, _, _)| *s == start) {
                replacements.push((start, old.len(), new));
            }
        }
    }
    replacements.sort_by_key(|(start, _, _)| *start);
    let mut out = String::new();
    let mut next = 0;
    for (start, len, new) in replacements {
        if start < next {
            return None;
        }
        out.extend(actual_lines[next..start].iter().cloned());
        out.extend(new.iter().cloned());
        next = start + len;
    }
    out.extend(actual_lines[next..].iter().cloned());
    Some(out)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn method(lead: &str) -> &'static str {
        merge_ask_method(lead).flag()
    }

    #[test]
    fn the_merge_ask_line_names_the_method() {
        let hook = "`! GH_TOKEN=$(gh auth token --user acme) gh pr merge <n> --repo acme/widgets --merge --match-head-commit <full sha>`";
        let credentials = "terminal: `gh pr merge <n> --repo acme/widgets --merge --admin --match-head-commit <full sha>`.";
        let squash = "`gh pr merge <n> --repo acme/widgets --squash --admin --match-head-commit <full sha>`.";

        assert_eq!(method(hook), "--merge");
        assert_eq!(method(credentials), "--merge");
        assert_eq!(method(squash), "--squash");
    }

    #[test]
    fn a_rebase_line_or_no_line_reads_as_squash() {
        let rebase =
            "`gh pr merge <n> --repo acme/widgets --rebase --match-head-commit <full sha>`";

        assert_eq!(method(rebase), "--squash");
        assert_eq!(
            method("A lead with merge on runs no merge line.\n"),
            "--squash"
        );
        assert_eq!(method(""), "--squash");
    }

    const HERD: &str = r#"repo = "/src/repo"

[queue]
template = "card"
source = "scripts/trello ready"
max = 2

[template.card]
params = ["key"]
prompt = "work {key}"
"#;

    fn herd_with_lead(lead: &str) -> (tempfile::TempDir, Paths) {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        std::fs::create_dir(paths.herds_dir()).unwrap();
        std::fs::write(paths.herds_dir().join("h.toml"), HERD).unwrap();
        std::fs::write(paths.herds_dir().join("h-lead.md"), lead).unwrap();
        (dir, paths)
    }

    #[test]
    fn a_missing_or_unreadable_lead_prompt_reads_as_squash() {
        let merge = "`gh pr merge <n> --repo acme/widgets --merge --match-head-commit <full sha>`";
        let (_dir, paths) = herd_with_lead(merge);
        let lead = paths.herds_dir().join("h-lead.md");
        assert_eq!(written_merge_method(&paths, &lead).flag(), "--merge");

        std::fs::remove_file(&lead).unwrap();
        assert_eq!(written_merge_method(&paths, &lead).flag(), "--squash");

        std::fs::create_dir(&lead).unwrap();
        assert_eq!(written_merge_method(&paths, &lead).flag(), "--squash");
    }

    fn apply(paths: &Paths, edits: Vec<Edit>) -> Result<()> {
        let herd_file = paths.herds_dir().join("h.toml");
        let run = Rerun {
            paths,
            name: "h",
            ask: &ask::Asker { terminal: false },
            herd_file: &herd_file,
            base: None,
            tracker_known: false,
            checks_as_init_writes: false,
            steps: vec![],
            staged: vec![],
            shown: String::new(),
        };
        run.apply(edits)
    }

    #[test]
    fn a_prompt_changed_since_it_was_read_leaves_the_herd_file_unchanged() {
        let (_dir, paths) = herd_with_lead("on main, edited by hand\n");
        let edits = vec![
            Edit {
                path: paths.herds_dir().join("h.toml"),
                was: HERD.into(),
                now: HERD.replace("max = 2", "max = 3"),
            },
            Edit {
                path: paths.herds_dir().join("h-lead.md"),
                was: "on main\n".into(),
                now: "on trunk\n".into(),
            },
        ];

        let err = apply(&paths, edits).unwrap_err().to_string();

        assert!(err.contains("changed while init asked"), "{err}");
        let read = |file: &str| std::fs::read_to_string(paths.herds_dir().join(file)).unwrap();
        assert_eq!(read("h.toml"), HERD);
        assert_eq!(read("h-lead.md"), "on main, edited by hand\n");
    }

    /// Puts prompt `name` behind a symlink into a read-only folder, so it
    /// reads as `text` but can't be written; returns that folder.
    fn unwritable_prompt(root: &Path, paths: &Paths, name: &str, text: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let locked = root.join("locked");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(locked.join(name), text).unwrap();
        let prompt = paths.herds_dir().join(name);
        let _ = std::fs::remove_file(&prompt);
        std::os::unix::fs::symlink(locked.join(name), &prompt).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        locked
    }

    fn unlock(locked: &Path) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn herd_edit(paths: &Paths) -> Edit {
        Edit {
            path: paths.herds_dir().join("h.toml"),
            was: HERD.into(),
            now: HERD.replace("max = 2", "max = 3"),
        }
    }

    fn read(paths: &Paths, file: &str) -> String {
        std::fs::read_to_string(paths.herds_dir().join(file)).unwrap()
    }

    #[test]
    fn a_prompt_that_cant_be_written_undoes_the_herd_file_and_new_prompts() {
        let (dir, paths) = herd_with_lead("");
        let locked = unwritable_prompt(dir.path(), &paths, "h-lead.md", "on main\n");
        let edits = vec![
            Edit {
                path: paths.herds_dir().join("h-grill.md"),
                was: String::new(),
                now: "grill on trunk\n".into(),
            },
            herd_edit(&paths),
            Edit {
                path: paths.herds_dir().join("h-lead.md"),
                was: "on main\n".into(),
                now: "on trunk\n".into(),
            },
        ];

        let result = apply(&paths, edits);

        unlock(&locked);
        assert!(result.is_err());
        assert_eq!(read(&paths, "h.toml"), HERD);
        assert_eq!(read(&paths, "h-lead.md"), "on main\n");
        assert!(!paths.herds_dir().join("h-grill.md").exists());
    }

    #[test]
    fn a_changed_prompt_with_mixed_line_endings_is_undone() {
        let (dir, paths) = herd_with_lead("on main\nextra\r\n");
        let locked = unwritable_prompt(dir.path(), &paths, "h-grill.md", "grill on main\n");
        let edits = vec![
            herd_edit(&paths),
            Edit {
                path: paths.herds_dir().join("h-lead.md"),
                was: "on main\nextra\r\n".into(),
                now: "on trunk\nextra\r\n".into(),
            },
            Edit {
                path: paths.herds_dir().join("h-grill.md"),
                was: "grill on main\n".into(),
                now: "grill on trunk\n".into(),
            },
        ];

        let err = apply(&paths, edits).unwrap_err();

        unlock(&locked);
        assert!(!format!("{err:#}").contains("left changed"), "{err:#}");
        assert_eq!(read(&paths, "h.toml"), HERD);
        assert_eq!(read(&paths, "h-lead.md"), "on main\nextra\r\n");
    }

    /// The file store, meddled with as [`Meddle`] says.
    struct Meddled(crate::herd::FileHerds, Meddle);

    enum Meddle {
        /// A prompt file is never removed.
        KeepsPrompts,
        /// A new prompt file is edited by hand the moment it is written.
        EditsNewPrompts,
    }

    impl crate::authority::Herds for Meddled {
        fn names(&self) -> Result<Vec<String>> {
            self.0.names()
        }
        fn read(&self, herd: &str) -> Result<String> {
            self.0.read(herd)
        }
        fn defines(&self, herd: &str) -> Result<bool> {
            self.0.defines(herd)
        }
        fn present(&self, herd: &str) -> Result<bool> {
            self.0.present(herd)
        }
        fn location(&self, herd: &str) -> Result<PathBuf> {
            self.0.location(herd)
        }
        fn folder(&self) -> &Path {
            self.0.folder()
        }
        fn prompt_location(&self, file: &Path) -> PathBuf {
            self.0.prompt_location(file)
        }
        fn read_prompt(&self, file: &Path) -> std::io::Result<String> {
            self.0.read_prompt(file)
        }
        fn update(&self, herd: &str, change: crate::authority::Change<'_>) -> Result<bool> {
            self.0.update(herd, change)
        }
        fn update_prompt(&self, file: &Path, change: crate::authority::Change<'_>) -> Result<bool> {
            self.0.update_prompt(file, change)
        }
        fn create(
            &self,
            herd: &str,
            definition: &str,
            prompts: &[(&Path, &str)],
            check: crate::authority::NewHerdCheck<'_>,
        ) -> Result<crate::authority::Created> {
            self.0.create(herd, definition, prompts, check)
        }
        fn create_prompt(&self, file: &Path, text: &str) -> Result<()> {
            self.0.create_prompt(file, text)?;
            if let Meddle::EditsNewPrompts = self.1 {
                let edited = format!("{text}edited by hand\n");
                std::fs::write(self.0.prompt_location(file), edited).unwrap();
            }
            Ok(())
        }
        fn remove_prompt(&self, file: &Path, written: &str) -> Result<()> {
            match self.1 {
                Meddle::KeepsPrompts => bail!("kept {}", file.display()),
                Meddle::EditsNewPrompts => self.0.remove_prompt(file, written),
            }
        }
        fn has_prompt(&self, file: &Path) -> bool {
            self.0.has_prompt(file)
        }
        fn same_prompt(&self, a: &Path, b: &Path) -> bool {
            self.0.same_prompt(a, b)
        }
        fn back_up(
            &self,
            file: crate::authority::Backed<'_>,
            backups: &mut crate::authority::Backups,
        ) -> Result<()> {
            self.0.back_up(file, backups)
        }
        fn prompt_name(&self, herd: &str, prompt: crate::authority::HerdPrompt) -> String {
            self.0.prompt_name(herd, prompt)
        }
        fn stored(&self, herd: &str) -> Result<Option<crate::authority::Stored>> {
            self.0.stored(herd)
        }
        fn own_prompts(
            &self,
            herd: &str,
            home: &Path,
        ) -> Vec<Result<crate::authority::Stored, String>> {
            self.0.own_prompts(herd, home)
        }
        fn delete(&self, stored: &crate::authority::Stored) -> Result<()> {
            self.0.delete(stored)
        }
    }

    fn meddled(meddle: Meddle) -> (tempfile::TempDir, Paths) {
        let (dir, mut paths) = herd_with_lead("");
        let files = crate::herd::FileHerds::new(dir.path());
        paths.definitions = std::sync::Arc::new(Meddled(files, meddle));
        (dir, paths)
    }

    #[test]
    fn an_undo_that_fails_is_named_in_the_error() {
        let (dir, paths) = meddled(Meddle::KeepsPrompts);
        let locked = unwritable_prompt(dir.path(), &paths, "h-lead.md", "on main\n");
        let edits = vec![
            Edit {
                path: paths.herds_dir().join("h-grill.md"),
                was: String::new(),
                now: "grill on trunk\n".into(),
            },
            herd_edit(&paths),
            Edit {
                path: paths.herds_dir().join("h-lead.md"),
                was: "on main\n".into(),
                now: "on trunk\n".into(),
            },
        ];

        let err = format!("{:#}", apply(&paths, edits).unwrap_err());

        unlock(&locked);
        let lead = locked.canonicalize().unwrap().join("h-lead.md");
        let grill = paths.herds_dir().join("h-grill.md").display().to_string();
        let (failed, left) = err.split_once("; left changed: ").expect(&err);
        let write = format!("write {}: ", lead.display());
        assert!(failed.starts_with(&write), "{err}");
        assert!(failed.contains("Permission denied"), "{err}");
        assert_eq!(left, grill);
        assert!(!err.contains("h.toml"), "{err}");
        assert_eq!(read(&paths, "h.toml"), HERD);
    }

    #[test]
    fn a_new_prompt_edited_since_init_wrote_it_is_kept_by_the_undo() {
        let (dir, paths) = meddled(Meddle::EditsNewPrompts);
        let locked = unwritable_prompt(dir.path(), &paths, "h-lead.md", "on main\n");
        let edits = vec![
            Edit {
                path: paths.herds_dir().join("h-grill.md"),
                was: String::new(),
                now: "grill on trunk\n".into(),
            },
            herd_edit(&paths),
            Edit {
                path: paths.herds_dir().join("h-lead.md"),
                was: "on main\n".into(),
                now: "on trunk\n".into(),
            },
        ];

        let err = format!("{:#}", apply(&paths, edits).unwrap_err());

        unlock(&locked);
        assert!(err.contains("left changed: "), "{err}");
        assert!(err.contains("h-grill.md"), "{err}");
        assert_eq!(
            read(&paths, "h-grill.md"),
            "grill on trunk\nedited by hand\n"
        );
        assert_eq!(read(&paths, "h.toml"), HERD);
    }

    #[test]
    fn prose_mentioning_gh_pr_merge_with_merge_is_not_the_line() {
        let lead = "Never run gh pr merge with --merge here: this repo squashes.\n\
                    `gh pr merge <n> --repo acme/widgets --squash --match-head-commit <full sha>`\n\
                    Or `gh pr merge ... --merge` by hand.\n";

        assert_eq!(method(lead), "--squash");
    }
}
