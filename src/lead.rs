//! `loopherd lead`: start a herd's lead member (D17).

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};

use crate::broker::{LockHeld, StartBroker};
use crate::herd::{Paths, Switches, lead_config, plan};
use crate::herdr::Herdr;
use crate::ledger::{AgentRecord, Ledger, Role};
use crate::report::{Body, Entry, Mailboxes};
use crate::sandbox::{self, Probe};
use crate::spawn::{
    Checkout, MemberOf, Prompt, SHELL_TIMEOUT, SpawnRequest, Spawned, is_member_name, spawn,
};
use crate::template::Template;
use crate::trust::Trust;
use crate::worktree::{
    is_linked_worktree, remove_linked_worktree_command, remove_worktree, worktree_path,
};

pub struct LeadRequest {
    pub herd: String,
    /// Passed to claude after `[lead].args`, else the herd's.
    pub claude_args: Vec<String>,
    pub ready_timeout: Duration,
    pub sandbox: Probe,
    pub broker: StartBroker,
}

/// Spawns `lead-<herd>` in a detached clone of the same name, in its
/// sandbox, returning its name and its start's warnings: a hook-only start, or
/// what loosens its sandbox under `prefer`. Each is noted in its mailbox, and a
/// hook-only start flagged in the ledger. Refuses while the herd has an
/// unretired lead, or a linked worktree is where the clone would go.
pub fn lead(
    herdr: &dyn Herdr,
    ledger: &mut dyn Ledger,
    mailboxes: &dyn Mailboxes,
    paths: &Paths,
    req: &LeadRequest,
    inherited_workspace: Option<&str>,
) -> Result<(String, Spawned, Vec<String>)> {
    let _starting = paths.definitions.hold_start(&req.herd)?;
    let mut spawn_req = resolve(ledger, paths, req)?;
    sandbox::refuse_on_windows(paths, &spawn_req.name, &req.herd)?;
    // Spawn's refusals, before the worktree and the launch files they would leave.
    crate::spawn::preview(herdr, &spawn_req, inherited_workspace)?;
    if let Some(lead) = &mut spawn_req.member_of {
        lead.started_by = crate::requester::Requester::host(paths.config_dir()).started_by();
    }
    let kept = sandbox::Lead {
        herd: req.herd.clone(),
        args: spawn_req.claude_args.clone(),
        path: None,
    };
    // Before the sandbox, so its checks read the worktree's project settings.
    let worktree = worktree_path(&spawn_req.repo, &spawn_req.name);
    let fresh = !worktree.exists();
    // Nothing records which attempt wrote a file, so one an earlier failed
    // spawn kept counts as pre-existing here, and this attempt's failure keeps it too.
    let new_files: Vec<PathBuf> = sandbox::launch_files(paths, &spawn_req.name)
        .into_iter()
        .filter(|file| !file.exists())
        .collect();
    let checkout = spawn_req.worktree.take().context("a lead has a worktree")?;
    spawn_req.worktree = Some(
        checkout
            .ensured(&spawn_req.repo, herdr)
            .context("worktree")?,
    );
    let launch = match sandbox::prepare(paths, &spawn_req.name, &kept, || {
        (req.sandbox)(&spawn_req.repo)
    }) {
        Ok(launch) => launch,
        // A retry would reuse the worktree as it is, not as origin then has it.
        Err(e) if fresh => {
            return Err(match remove_worktree(&spawn_req.repo, &worktree) {
                Ok(None) => e.context("sandbox"),
                Ok(Some(moved_aside)) => e.context(format!("sandbox ({moved_aside})")),
                Err(left) => e.context(format!(
                    "sandbox (its new worktree {} is left: {left:#})",
                    worktree.display()
                )),
            });
        }
        Err(e) => return Err(e.context("sandbox")),
    };
    spawn_req.claude_args.extend(launch.args());
    let spawned = match spawn(
        herdr,
        ledger,
        mailboxes,
        &spawn_req,
        inherited_workspace,
        Some(&Trust::of(paths)),
    ) {
        Ok(spawned) => spawned,
        Err(e) => {
            let new = Created {
                files: new_files,
                worktree: fresh,
            };
            return Err(discard_unstarted(herdr, ledger, &spawn_req, new, e));
        }
    };
    let name = spawn_req.name;
    // The lead already runs, so what can't be noted only adds to the warning.
    let mut warnings = vec![];
    let (hook_only, sockets) = (launch.hook_only(), launch.sockets_unblocked());
    let flagged = match hook_only.or(sockets) {
        None => Ok(()),
        Some(_) => ledger
            .update(&name, &mut |r| {
                r.unsandboxed = hook_only.map(str::to_string);
                r.sockets_unblocked = sockets.map(str::to_string);
                Ok(())
            })
            .map(drop),
    };
    let flagging = match (hook_only, sockets) {
        (Some(why), _) => Some(sandbox::hook_only_warning(&name, why)),
        (None, Some(why)) => Some(sandbox::sockets_unblocked_warning(&name, why)),
        (None, None) => None,
    };
    for text in launch.warnings(&name) {
        let mut warning = text.clone();
        if let Err(e) = &flagged
            && flagging.as_ref().is_some_and(|f| text.starts_with(f))
        {
            warning += &format!("; not flagged in the ledger: {e:#}");
        }
        let note = Entry::new(SystemTime::now(), Body::Note { text });
        if let Err(e) = mailboxes.append(&name, &note) {
            warning += &format!("; not noted in its mailbox: {e:#}");
        }
        warnings.push(warning);
    }
    if let Err(e) = (req.broker)(paths, &name) {
        warnings.push(match e.downcast_ref::<LockHeld>() {
            Some(held) => format!("{name}'s broker didn't start, as {} ({e:#})", held.holder()),
            None => format!(
                "{name}'s broker didn't start ({e:#}), so its loopherd commands fail until \
                 loopherd revive --name {name} starts it"
            ),
        });
    }
    Ok((name, spawned, warnings))
}

/// What one `lead` call made before its spawn.
struct Created {
    files: Vec<PathBuf>,
    worktree: bool,
}

/// `err`, after removing the launch files and worktree this call `new`ly made
/// for a lead whose spawn failed. They stay while the ledger holds an unretired
/// entry by its name or herdr lists an agent by it, or when either can't say.
fn discard_unstarted(
    herdr: &dyn Herdr,
    ledger: &dyn Ledger,
    req: &SpawnRequest,
    new: Created,
    err: anyhow::Error,
) -> anyhow::Error {
    let recorded = ledger
        .entries()
        .map(|entries| entries.get(&req.name).is_some_and(|e| !e.retired));
    let live = herdr
        .agents()
        .map(|agents| agents.iter().any(|a| a.name.as_deref() == Some(&req.name)));
    if recorded.unwrap_or(true) || live.unwrap_or(true) {
        return err;
    }
    let mut left: Vec<String> = new
        .files
        .iter()
        .filter_map(|file| match std::fs::remove_file(file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Some(format!("{}: {e}", file.display()))
            }
            _ => None,
        })
        .collect();
    let worktree = worktree_path(&req.repo, &req.name);
    if new.worktree {
        match remove_worktree(&req.repo, &worktree) {
            Ok(moved_aside) => left.extend(moved_aside),
            Err(e) => left.push(format!("its new worktree {}: {e:#}", worktree.display())),
        }
    }
    match left.is_empty() {
        true => err,
        false => err.context(format!("left {}", left.join("; "))),
    }
}

/// `dry_run`'s plan, or `lead`'s spawn report, with the exit code.
pub fn run(
    herdr: &dyn Herdr,
    ledger: &mut dyn Ledger,
    mailboxes: &dyn Mailboxes,
    paths: &Paths,
    req: &LeadRequest,
    dry_run: bool,
    inherited_workspace: Option<&str>,
) -> Result<(String, i32)> {
    if dry_run {
        let plan = self::dry_run(herdr, ledger, paths, req, inherited_workspace)?;
        return Ok((plan, 0));
    }
    let (name, spawned, warnings) =
        lead(herdr, ledger, mailboxes, paths, req, inherited_workspace)?;
    let (report, code) = spawned.report(&name);
    let warnings: String = warnings.iter().map(|w| format!("warning: {w}\n")).collect();
    Ok((warnings + &report, code))
}

/// What `lead` would do, like `add --dry-run` with a `role` line.
pub fn dry_run(
    herdr: &dyn Herdr,
    ledger: &dyn Ledger,
    paths: &Paths,
    req: &LeadRequest,
    inherited_workspace: Option<&str>,
) -> Result<String> {
    let spawn_req = resolve(ledger, paths, req)?;
    sandbox::refuse_on_windows(paths, &spawn_req.name, &req.herd)?;
    let kept = sandbox::Lead {
        herd: req.herd.clone(),
        args: spawn_req.claude_args.clone(),
        path: None,
    };
    let warnings = sandbox::fresh_arg_warnings(paths, &spawn_req.name, &kept).context("sandbox")?;
    let (facts, prompt) = plan(herdr, &spawn_req, inherited_workspace)?;
    let warnings = warnings.into_iter().map(|w| format!("warning: {w}"));
    let rest = ["role lead".into(), "prompt".into(), prompt];
    Ok([warnings.collect(), facts, rest.into()].concat().join("\n"))
}

fn resolve(ledger: &dyn Ledger, paths: &Paths, req: &LeadRequest) -> Result<SpawnRequest> {
    let config = lead_config(paths, &req.herd)?;
    let here = ledger.host();
    let joined = ledger.joined().then(|| here.unwrap_or_default());
    let name = match joined {
        Some(host) => joined_lead_name(&req.herd, host)?,
        None => lead_name(&req.herd)?,
    };
    if let Some(host) = joined {
        crate::herd::refuse_joined_credentials_guard(paths, &req.herd, host)?;
    }
    let entries = ledger.entries().context("ledger")?;
    let existing = entries.values().find(|e| {
        !e.retired
            && e.may_be_lead()
            && e.herd.as_deref() == Some(&req.herd)
            && e.hosted_elsewhere(here).is_none()
    });
    if let Some(existing) = existing {
        let on = joined.map(|host| format!(" on {host}")).unwrap_or_default();
        bail!(
            "{} already has a lead{on}, {}; retire it first",
            req.herd,
            existing.name
        );
    }
    if let Some(held) = entries.get(&name) {
        refuse_another_herds_lead(held, &req.herd, joined.is_some())?;
    }
    if entries.get(&name).is_some_and(|e| !e.retired) {
        bail!("{name} is already in the ledger as another member; retire it first");
    }
    // Before the next check, which runs git in the repo.
    crate::spawn::refuse_clone_as_herd_repo(ledger, &config.repo).context("worktree")?;
    refuse_kept_linked_worktree(&config.repo, &name, &req.herd)?;
    Ok(SpawnRequest {
        repo: config.repo,
        worktree: Some(Checkout::Detached(name.clone())),
        name,
        workspace: config.workspace,
        prompt: Some(with_review_rounds(config.prompt)?),
        ready_timeout: req.ready_timeout,
        shell_timeout: SHELL_TIMEOUT,
        claude_args: [config.args, req.claude_args.clone()].concat(),
        shepherd: None,
        member_of: Some(MemberOf {
            herd: req.herd.clone(),
            template: None,
            params: vec![],
            values: [
                ("switches".into(), config.switches.lines()),
                ("review_rounds".into(), config.review_rounds.to_string()),
                ("shepherd".into(), config.shepherd),
            ]
            .into_iter()
            .chain(config.gh_account)
            .collect(),
            role: Some(Role::Lead),
            attended: None,
            no_slot: false,
            fold: false,
            started_by: None,
        }),
    })
}

/// Refuses a name that is or was another herd's lead's, as `lead-<herd>-<host>`
/// can equal `lead-<other herd>`: taking it would continue that lead's mailbox
/// and history, and keep that herd from starting its own lead again.
fn refuse_another_herds_lead(held: &AgentRecord, herd: &str, joined: bool) -> Result<()> {
    let Some(other) = held.herd.as_deref().filter(|other| *other != herd) else {
        return Ok(());
    };
    if !held.may_be_lead() {
        return Ok(());
    }
    let on = (held.host.as_deref())
        .map(|host| format!(" on {host}"))
        .unwrap_or_default();
    let fix = match joined {
        true => "set another `host` in config.toml and join the authority again",
        false => "give this herd another name",
    };
    bail!(
        "{} is the name of herd {other}'s lead{on}, so herd {herd}'s can't take it; {fix}",
        held.name
    )
}

fn refuse_kept_linked_worktree(repo: &Path, name: &str, herd: &str) -> Result<()> {
    let tree = worktree_path(repo, name);
    if tree.join(".git").is_file() && is_linked_worktree(repo, &tree)? {
        bail!(
            "{} is a linked worktree of {} that an earlier retire kept, and a lead starts in \
             its own clone; save any untracked files, changes or commits in it you want to \
             keep, run {}, then loopherd lead {herd} again",
            tree.display(),
            repo.display(),
            remove_linked_worktree_command(repo, &tree)
        );
    }
    Ok(())
}

/// A lead's prompt as `lead` renders it, read from its herd file now.
pub struct LeadPrompt {
    pub text: String,
    pub switches: Switches,
    pub review_rounds: u32,
}

/// The prompt `lead` would start `name` in `worktree` with, so a restart can
/// give it again after `/clear` drops it.
pub fn rendered(paths: &Paths, herd: &str, name: &str, worktree: &Path) -> Result<LeadPrompt> {
    let config = lead_config(paths, herd)?;
    let prompt = with_review_rounds(config.prompt)?;
    let switches = config.switches.lines();
    let review_rounds = config.review_rounds.to_string();
    let worktree = worktree.display().to_string();
    let values = [
        ("name", name),
        ("herd", herd),
        ("worktree", worktree.as_str()),
        ("switches", switches.as_str()),
        ("review_rounds", review_rounds.as_str()),
        ("shepherd", config.shepherd.as_str()),
    ];
    let gh_account = config.gh_account.as_ref();
    let gh_account = gh_account.map(|(key, account)| (key.as_str(), account.as_str()));
    let text = Template::parse(&prompt.text)?
        .render(&values.into_iter().chain(gh_account).collect())
        .with_context(|| prompt.source.clone())?;
    Ok(LeadPrompt {
        text: text.trim_end().to_string(),
        switches: config.switches,
        review_rounds: config.review_rounds,
    })
}

/// `prompt`, ending with the review-round limit when it doesn't place it,
/// since the skill tells a lead the limit is in its prompt.
fn with_review_rounds(mut prompt: Prompt) -> Result<Prompt> {
    if !Template::parse(&prompt.text)?.uses("review_rounds") {
        prompt.text = format!(
            "{}\n\nYour review-round limit: {{review_rounds}}.",
            prompt.text.trim_end()
        );
    }
    Ok(prompt)
}

/// `lead-<herd>`, failing unless that is a valid member name.
pub fn lead_name(herd: &str) -> Result<String> {
    let name = format!("lead-{herd}");
    if !is_member_name(&name) {
        bail!(
            "herd {herd:?} can't name a lead: lead-<herd> must match [a-z][a-z0-9_-]{{0,31}}, \
             so the herd name must be at most 27 of a-z, 0-9, _ and -"
        );
    }
    Ok(name)
}

/// The lead a machine joined to its herd's authority starts, named for
/// `host`, as the herd's host's lead holds `lead-<herd>`.
fn joined_lead_name(herd: &str, host: &str) -> Result<String> {
    if host.is_empty() {
        bail!("this host has no label to name {herd}'s lead here; set `host` in config.toml");
    }
    let name = format!("lead-{herd}-{host}");
    if !is_member_name(&name) {
        bail!(
            "this host, {host}, can't name {herd}'s lead here: {name} must match \
             [a-z][a-z0-9_-]{{0,31}}; set a shorter `host` of a-z, 0-9, _ and - in config.toml"
        );
    }
    Ok(name)
}

#[cfg(all(test, unix))]
mod tests {
    use crate::report::FileMailboxes;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::time::Duration;

    use super::*;
    use crate::herd::Paths;
    use crate::herdr::fake::{FakeHerdr, Startup};
    use crate::ledger::{AgentRecord, FileLedger, MemLedger, Role};
    use crate::sandbox::{Sockets, Unavailable};
    use crate::worktree::{ensure_detached_clone, ensure_detached_worktree, testing};

    struct Setup {
        _root: tempfile::TempDir,
        root: PathBuf,
        repo: PathBuf,
    }

    impl Setup {
        /// A repo with an origin, and herd `h` with `lead` as its `[lead]` table.
        fn with_lead(lead: &str) -> Setup {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().to_path_buf();
            Setup::at(dir, root, lead)
        }

        /// [`Setup::with_lead`] inside Claude Code's temp dir, with paths that find it there.
        fn in_claude_temp_dir(lead: &str) -> (Setup, Paths) {
            let dir = tempfile::tempdir().unwrap();
            let env = crate::test_fakes::claude_tmpdir_env(dir.path());
            let root = dir.path().join(crate::test_fakes::claude_uid_dir());
            fs::create_dir_all(&root).unwrap();
            let setup = Setup::at(dir, root, lead);
            let paths = Paths {
                env,
                ..setup.paths()
            };
            (setup, paths)
        }

        /// [`Setup::with_lead`] in the OS temp dir's `claude-<uid>`, with paths whose
        /// `CLAUDE_CODE_TMPDIR` is too long for sandboxed commands' temp dir.
        fn in_os_temp_dir_beside_a_long_claude_one(lead: &str) -> (Setup, Paths) {
            let dir = tempfile::tempdir().unwrap();
            let long = dir
                .path()
                .join("a-claude-code-temp-dir-too-long-for-commands");
            let os = dir.path().join("os");
            let env = crate::test_fakes::fake_env(&[
                ("CLAUDE_CODE_TMPDIR", long.as_path()),
                ("TMPDIR", os.as_path()),
            ]);
            let root = os.join(crate::test_fakes::claude_uid_dir());
            fs::create_dir_all(&root).unwrap();
            let setup = Setup::at(dir, root, lead);
            let paths = Paths {
                env,
                ..setup.paths()
            };
            (setup, paths)
        }

        fn at(dir: tempfile::TempDir, root: PathBuf, lead: &str) -> Setup {
            let repo = testing::repo_with_origin(&root);
            fs::create_dir_all(root.join("config/herds")).unwrap();
            let mut herd = format!(
                "repo = {:?}\nargs = [\"--model\", \"opus\"]\n\
                 [template.t]\nparams = [\"n\"]\nprompt = \"go\"\n",
                repo.display().to_string()
            );
            if !lead.is_empty() {
                herd += &format!("[lead]\n{lead}\n");
            }
            fs::write(root.join("config/herds/h.toml"), herd).unwrap();
            Setup {
                _root: dir,
                root,
                repo,
            }
        }

        fn paths(&self) -> Paths {
            Paths::configured(&self.root.join("config"), &self.root.join("state"))
        }

        fn worktree(&self) -> PathBuf {
            self.root.join("proj/worktrees/lead-h")
        }

        /// Herd `name`, a copy of `h`.
        fn copy_herd(&self, name: &str) {
            let herds = self.root.join("config/herds");
            fs::copy(herds.join("h.toml"), herds.join(format!("{name}.toml"))).unwrap();
        }
    }

    fn request_for(herd: &str) -> LeadRequest {
        LeadRequest {
            herd: herd.into(),
            ..request(&[])
        }
    }

    fn request(claude_args: &[&str]) -> LeadRequest {
        LeadRequest {
            herd: "h".into(),
            claude_args: claude_args.iter().map(|a| a.to_string()).collect(),
            ready_timeout: Duration::from_secs(60),
            sandbox: |_| Ok(Sockets::Blocked),
            broker: |_, _| Ok(true),
        }
    }

    fn herdr() -> FakeHerdr {
        FakeHerdr::new(&[("w1", "loopherd")])
    }

    /// Asserts `lead` was refused with `refused`, leaving no launch file or new worktree.
    fn assert_refused_leaving_nothing(setup: &Setup, result: Result<impl Sized>, refused: &str) {
        let err = result.err().expect("lead was refused");
        assert!(format!("{err:#}").contains(refused), "{err:#}");
        assert_left_nothing(setup);
    }

    fn assert_left_nothing(setup: &Setup) {
        for file in ["lead-h.lead.json", "lead-h.mcp.json", "lead-h.json"] {
            let file = setup.root.join("config/sandbox").join(file);
            assert!(!file.exists(), "{} was written", file.display());
        }
        assert!(!setup.worktree().exists(), "its worktree was made");
    }

    #[test]
    fn a_lead_refused_for_a_missing_workspace_leaves_nothing() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let mut ledger = MemLedger::default();

        let result = lead(
            &herdr(),
            &mut ledger,
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("nope"),
        );

        assert_refused_leaving_nothing(&setup, result, "workspace");
    }

    #[test]
    fn a_lead_whose_herds_repo_is_an_unmarked_member_clone_is_refused_before_any_git_runs() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let mut ledger = MemLedger::default();
        let paths = setup.paths();
        let mailboxes = FileMailboxes::in_state(paths.state_dir());
        let mut start = |herd: &str| {
            lead(
                &herdr(),
                &mut ledger,
                &mailboxes,
                &paths,
                &request_for(herd),
                Some("w1"),
            )
        };
        start("h").unwrap();
        let clone = setup.worktree();
        testing::git_in(&clone, &["config", "--unset", "loopherd.checkout"]);
        let herd = format!("repo = {clone:?}\n[lead]\nprompt = \"go\"\n");
        fs::write(setup.root.join("config/herds/g.toml"), herd).unwrap();
        let before = testing::git_processes();

        let started = start("g").unwrap_err();
        let previewed =
            dry_run(&herdr(), &ledger, &paths, &request_for("g"), Some("w1")).unwrap_err();

        for err in [started, previewed] {
            assert!(
                format!("{err:#}").contains("is a member's clone, not a main checkout"),
                "{err:#}"
            );
        }
        assert_eq!(testing::git_processes(), before);
    }

    #[test]
    fn a_lead_reads_a_remote_authoritys_people_once_and_its_dry_run_never() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let paths = setup.paths();
        let remote = crate::test_fakes::HangsUp::hosting(paths.config_dir());
        let mut ledger = MemLedger::default();

        dry_run(&herdr(), &ledger, &paths, &request(&[]), Some("w1")).unwrap();
        assert_eq!(remote.reads(), 0);

        let mailboxes = FileMailboxes::in_state(paths.state_dir());
        lead(
            &herdr(),
            &mut ledger,
            &mailboxes,
            &paths,
            &request(&[]),
            Some("w1"),
        )
        .unwrap();
        assert_eq!(remote.reads(), 1);
    }

    /// Herd `g`, whose repo is herd `h`'s lead's clone, with a `.git` file
    /// where `g`'s own lead would go.
    fn herd_on_a_leads_clone(setup: &Setup, ledger: &mut MemLedger) -> PathBuf {
        let paths = setup.paths();
        let mailboxes = FileMailboxes::in_state(paths.state_dir());
        let req = request_for("h");
        lead(&herdr(), ledger, &mailboxes, &paths, &req, Some("w1")).unwrap();
        let clone = setup.worktree();
        let herd = format!("repo = {clone:?}\n[lead]\nprompt = \"go\"\n");
        fs::write(setup.root.join("config/herds/g.toml"), herd).unwrap();
        let planned = worktree_path(&clone, "lead-g");
        fs::create_dir_all(&planned).unwrap();
        fs::write(planned.join(".git"), "gitdir: /nowhere\n").unwrap();
        clone
    }

    fn assert_lead_g_refused_running_no_git(setup: &Setup, ledger: &mut MemLedger) {
        let paths = setup.paths();
        let mailboxes = FileMailboxes::in_state(paths.state_dir());
        let req = request_for("g");
        let before = testing::git_processes();

        let previewed = dry_run(&herdr(), ledger, &paths, &req, Some("w1")).unwrap_err();
        let started = lead(&herdr(), ledger, &mailboxes, &paths, &req, Some("w1")).unwrap_err();

        for err in [started, previewed] {
            assert!(
                format!("{err:#}").contains("is a member's clone, not a main checkout"),
                "{err:#}"
            );
        }
        assert_eq!(testing::git_processes(), before);
    }

    #[test]
    fn a_member_clone_as_repo_is_refused_before_git_looks_for_a_kept_linked_worktree() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let mut ledger = MemLedger::default();
        let clone = herd_on_a_leads_clone(&setup, &mut ledger);
        testing::git_in(&clone, &["config", "--unset", "loopherd.checkout"]);

        assert_lead_g_refused_running_no_git(&setup, &mut ledger);
    }

    #[test]
    fn a_marked_clone_no_ledger_records_is_refused_before_git_looks_for_a_kept_linked_worktree() {
        let setup = Setup::with_lead("prompt = \"go\"");
        herd_on_a_leads_clone(&setup, &mut MemLedger::default());

        assert_lead_g_refused_running_no_git(&setup, &mut MemLedger::default());
    }

    #[test]
    fn a_lead_refused_for_a_name_already_live_in_herdr_leaves_nothing() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let mut ledger = MemLedger::default();

        let result = lead(
            &herdr().with_agent("lead-h"),
            &mut ledger,
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        );

        assert_refused_leaving_nothing(&setup, result, "already a live agent");
    }

    #[test]
    fn a_lead_refused_for_herdr_naming_no_socket_leaves_nothing() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let mut herdr = herdr();
        herdr.socket = None;
        let mut ledger = MemLedger::default();

        let result = lead(
            &herdr,
            &mut ledger,
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        );

        assert_refused_leaving_nothing(&setup, result, "socket");
    }

    #[test]
    fn a_lead_whose_spawn_fails_before_it_runs_leaves_nothing() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let mut herdr = herdr();
        herdr.fail_create_tab = true;
        let mut ledger = MemLedger::default();

        let result = lead(
            &herdr,
            &mut ledger,
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        );

        assert_refused_leaving_nothing(&setup, result, "tab create refused");
    }

    #[test]
    fn a_lead_whose_spawn_fails_once_it_runs_keeps_its_launch_files_and_worktree() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let mut herdr = herdr();
        herdr.fail_prompt = true;
        let mut ledger = MemLedger::default();

        let err = lead(
            &herdr,
            &mut ledger,
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        )
        .unwrap_err();

        assert!(format!("{err:#}").contains("prompt refused"), "{err:#}");
        for file in ["lead-h.lead.json", "lead-h.mcp.json", "lead-h.json"] {
            let file = setup.root.join("config/sandbox").join(file);
            assert!(file.exists(), "{} was removed", file.display());
        }
        assert!(setup.worktree().exists(), "its worktree was removed");
    }

    #[test]
    fn a_lead_recorded_before_its_spawn_fails_keeps_its_files_though_it_exited() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let herdr = std::sync::Arc::new_cyclic(|me: &std::sync::Weak<FakeHerdr>| {
            let me = me.clone();
            let mut herdr = herdr();
            herdr.on_prompt = Some(Box::new(move |_| {
                me.upgrade().unwrap().remove_agent("lead-h");
            }));
            herdr
        });
        let mut ledger = MemLedger::default();

        let result = lead(
            &*herdr,
            &mut ledger,
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        );

        assert!(result.is_err(), "its prompt found no agent");
        assert!(!ledger.0["lead-h"].retired);
        for file in ["lead-h.lead.json", "lead-h.mcp.json", "lead-h.json"] {
            let file = setup.root.join("config/sandbox").join(file);
            assert!(file.exists(), "{} was removed", file.display());
        }
        assert!(setup.worktree().exists(), "its worktree was removed");
    }

    #[test]
    fn a_failed_spawn_keeps_its_launch_files_and_worktree_while_herdr_cant_list_its_agents() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let herdr = std::sync::Arc::new_cyclic(|me: &std::sync::Weak<FakeHerdr>| {
            let me = me.clone();
            let mut herdr = herdr();
            herdr.startup = Startup::Fails;
            herdr.on_start = Some(Box::new(move || {
                me.upgrade().unwrap().set_malformed(true);
            }));
            herdr
        });
        let mut ledger = MemLedger::default();

        let result = lead(
            &*herdr,
            &mut ledger,
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        );

        assert!(result.is_err(), "its start failed");
        assert!(!ledger.0.contains_key("lead-h"), "it was recorded");
        for file in ["lead-h.lead.json", "lead-h.mcp.json", "lead-h.json"] {
            let file = setup.root.join("config/sandbox").join(file);
            assert!(file.exists(), "{} was removed", file.display());
        }
        assert!(setup.worktree().exists(), "its worktree was removed");
    }

    /// A [`MemLedger`] whose entries can't be read once `unreadable` is set.
    struct GoesUnreadable {
        ledger: MemLedger,
        unreadable: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    impl Ledger for GoesUnreadable {
        fn entries(&self) -> Result<std::collections::BTreeMap<String, AgentRecord>> {
            if self.unreadable.load(std::sync::atomic::Ordering::SeqCst) {
                anyhow::bail!("ledger unreadable");
            }
            self.ledger.entries()
        }

        fn record(&mut self, record: AgentRecord) -> Result<()> {
            self.ledger.record(record)
        }

        fn update(
            &mut self,
            name: &str,
            change: &mut dyn FnMut(&mut AgentRecord) -> Result<()>,
        ) -> Result<AgentRecord> {
            self.ledger.update(name, change)
        }

        fn remove_herd(
            &mut self,
            herd: &str,
            before: &mut dyn FnMut(&[String]) -> Result<()>,
        ) -> Result<crate::ledger::RemovedHerd> {
            self.ledger.remove_herd(herd, before)
        }

        fn started(
            &mut self,
            mailboxes: &dyn crate::report::Mailboxes,
            name: &str,
            at: std::time::SystemTime,
            resumed: bool,
        ) -> Result<Option<String>> {
            self.ledger.started(mailboxes, name, at, resumed)
        }
    }

    #[test]
    fn a_failed_spawn_keeps_its_launch_files_and_worktree_while_the_ledger_cant_be_read() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let unreadable = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut herdr = herdr();
        herdr.startup = Startup::Fails;
        herdr.on_start = Some(Box::new({
            let unreadable = unreadable.clone();
            move || unreadable.store(true, std::sync::atomic::Ordering::SeqCst)
        }));
        let mut ledger = GoesUnreadable {
            ledger: MemLedger::default(),
            unreadable,
        };

        let err = lead(
            &herdr,
            &mut ledger,
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        )
        .unwrap_err();

        assert!(
            format!("{err:#}").contains("exited during startup"),
            "{err:#}"
        );
        assert!(herdr.agents().unwrap().is_empty(), "herdr lists it");
        for file in ["lead-h.lead.json", "lead-h.mcp.json", "lead-h.json"] {
            let file = setup.root.join("config/sandbox").join(file);
            assert!(file.exists(), "{} was removed", file.display());
        }
        assert!(setup.worktree().exists(), "its worktree was removed");
    }

    #[test]
    fn a_failed_spawn_keeps_the_launch_files_and_worktree_a_retired_lead_left() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let mut ledger = MemLedger::default();
        let paths = setup.paths();
        lead(
            &herdr(),
            &mut ledger,
            &FileMailboxes::in_state(paths.state_dir()),
            &paths,
            &request(&[]),
            Some("w1"),
        )
        .unwrap();
        ledger.0.get_mut("lead-h").unwrap().retired = true;
        let mut other_session = herdr();
        other_session.fail_create_tab = true;

        let err = lead(
            &other_session,
            &mut ledger,
            &FileMailboxes::in_state(paths.state_dir()),
            &paths,
            &request(&[]),
            Some("w1"),
        )
        .unwrap_err();

        assert!(format!("{err:#}").contains("tab create refused"), "{err:#}");
        for file in ["lead-h.lead.json", "lead-h.mcp.json", "lead-h.json"] {
            let file = setup.root.join("config/sandbox").join(file);
            assert!(file.exists(), "{} was removed", file.display());
        }
        assert!(setup.worktree().exists(), "its worktree was removed");
    }

    const PROMPT: &str =
        "prompt = \"{name} leads {herd} in {worktree}:\\n{switches}\"\nmerge = true";

    #[test]
    fn starts_a_lead_in_a_detached_worktree_recorded_with_its_role_and_herd() {
        let setup = Setup::with_lead(PROMPT);
        let herdr = herdr();
        let mut ledger = MemLedger::default();

        let (name, spawned, _) = lead(
            &herdr,
            &mut ledger,
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&["--effort", "max"]),
            Some("w1"),
        )
        .unwrap();

        let wt = setup.worktree();
        assert_eq!(name, "lead-h");
        assert_eq!(spawned.report(&name).1, 0);
        assert_eq!(herdr.tabs()[0].cwd, wt);
        assert_eq!(testing::current_branch(&wt), "");
        assert_eq!(
            testing::head(&wt),
            testing::head_of(&setup.repo, "origin/main")
        );
        assert_eq!(
            herdr.prompts()[0].1,
            format!(
                "lead-h leads h in {}:\nmerge on\ninstall off\nrebase off\n\
                 new_tasks off\ndesign_escalation off\nblocked_dialogs off\nfollow_ups_ready off\n\n\
                 Your review-round limit: 3.",
                wt.display()
            )
        );
        let rec = &ledger.0["lead-h"];
        assert_eq!(rec.role, Some(Role::Lead));
        assert_eq!(rec.herd.as_deref(), Some("h"));
        assert_eq!(rec.template, None);
        assert_eq!(rec.worktree.as_deref(), Some(wt.as_path()));
        assert_eq!(rec.claude_args[..4], ["--model", "opus", "--effort", "max"]);
    }

    #[test]
    fn a_leads_prompt_pings_its_herds_shepherd_at_start_and_after_a_restart() {
        let setup = Setup::with_lead("prompt = \"ping {shepherd}\"");
        let file = setup.root.join("config/herds/h.toml");
        let herd = fs::read_to_string(&file).unwrap();
        fs::write(&file, format!("shepherd = \"caelum\"\n{herd}")).unwrap();
        let herdr = herdr();

        lead(
            &herdr,
            &mut MemLedger::default(),
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        )
        .unwrap();

        assert!(herdr.prompts()[0].1.starts_with("ping shepherd-caelum\n"));
        let again = rendered(&setup.paths(), "h", "lead-h", &setup.worktree()).unwrap();
        assert!(
            again.text.starts_with("ping shepherd-caelum\n"),
            "{}",
            again.text
        );
    }

    fn trusted(paths: &Paths, dir: &Path) -> bool {
        let text = fs::read_to_string(&paths.claude_json).unwrap_or_default();
        let config: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
        let key = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        config["projects"][key.to_str().unwrap()]["hasTrustDialogAccepted"] == true
    }

    #[test]
    fn a_lead_works_in_its_own_trusted_clone_not_a_worktree_of_the_main_checkout() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let paths = setup.paths();

        lead(
            &herdr(),
            &mut MemLedger::default(),
            &FileMailboxes::in_state(paths.state_dir()),
            &paths,
            &request(&[]),
            Some("w1"),
        )
        .unwrap();

        let wt = setup.worktree();
        assert!(wt.join(".git").is_dir(), "{} isn't a clone", wt.display());
        assert!(!testing::worktree_list(&setup.repo).contains("lead-h"));
        assert!(trusted(&paths, &wt));
    }

    #[test]
    fn a_lead_is_refused_over_a_linked_worktree_a_retire_kept_until_it_is_removed() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let wt = ensure_detached_worktree(&setup.repo, "lead-h").unwrap();
        fs::write(wt.join("notes.txt"), "keep me").unwrap();
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        let mut start = |dry_run| {
            run(
                &herdr,
                &mut ledger,
                &FileMailboxes::in_state(setup.paths().state_dir()),
                &setup.paths(),
                &request(&[]),
                dry_run,
                Some("w1"),
            )
        };
        let remove = format!(
            "git -C '{}' worktree remove --force '{}'",
            setup.repo.display(),
            wt.display()
        );

        for dry_run in [true, false] {
            let err = format!("{:#}", start(dry_run).unwrap_err());

            assert_eq!(
                err,
                format!(
                    "{} is a linked worktree of {} that an earlier retire kept, and a lead \
                     starts in its own clone; save any untracked files, changes or commits in \
                     it you want to keep, run {remove}, then loopherd lead h again",
                    wt.display(),
                    setup.repo.display()
                )
            );
        }
        assert!(herdr.tabs().is_empty(), "a tab was made");
        assert!(herdr.started().is_empty(), "an agent was started");
        assert!(!setup.root.join("config/sandbox/lead-h.lead.json").exists());
        assert_eq!(fs::read_to_string(wt.join("notes.txt")).unwrap(), "keep me");

        let removed = std::process::Command::new("sh")
            .args(["-c", &remove])
            .status()
            .unwrap();
        assert!(removed.success());
        start(false).unwrap();

        assert!(wt.join(".git").is_dir(), "{} isn't a clone", wt.display());
        assert!(ledger.0.contains_key("lead-h"));
    }

    #[test]
    fn retiring_a_linked_worktree_lead_and_leading_again_moves_it_and_its_gate_tree_off_the_main_checkout()
     {
        let setup = Setup::with_lead("prompt = \"go\"");
        let paths = setup.paths();
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        let mailboxes = FileMailboxes::in_state(paths.state_dir());
        lead(
            &herdr,
            &mut ledger,
            &mailboxes,
            &paths,
            &request(&[]),
            Some("w1"),
        )
        .unwrap();
        fs::remove_dir_all(setup.worktree()).unwrap();
        let old = ensure_detached_worktree(&setup.repo, "lead-h").unwrap();
        let head = testing::head(&setup.repo);
        let gate = crate::worktree::worktree_path(&setup.repo, "loopherd-gate-lead-h");
        let add = [
            "worktree",
            "add",
            "--quiet",
            "--detach",
            gate.to_str().unwrap(),
        ];
        testing::git_in(&setup.repo, &add);

        let mut out = vec![];
        crate::retire::retire_and_close(
            &herdr,
            &crate::process::FakeProcs::default(),
            &mut ledger,
            &crate::authority::MemShepherd::default(),
            &crate::sandbox::Guard::new(paths.clone(), None),
            "lead-h",
            std::time::SystemTime::now(),
            crate::ledger::Outcome::Retired,
            &FileMailboxes::at(Path::new("/nonexistent/reports")),
            None,
            None,
            None,
            &mut out,
        )
        .unwrap();
        assert!(!old.exists(), "{out:?}");
        lead(
            &herdr,
            &mut ledger,
            &mailboxes,
            &paths,
            &request(&[]),
            Some("w1"),
        )
        .unwrap();
        crate::worktree::merge_with_base(&setup.repo, "loopherd-gate-lead-h", &head, None).unwrap();

        assert!(old.join(".git").is_dir(), "{} isn't a clone", old.display());
        assert!(
            gate.join(".git").is_dir(),
            "{} isn't a clone",
            gate.display()
        );
        assert_eq!(testing::head(&gate), head);
        let worktrees = testing::worktree_list(&setup.repo);
        assert_eq!(worktrees.matches("worktree ").count(), 1, "{worktrees}");
    }

    #[test]
    fn a_lead_start_asks_origin_for_its_worktree_once() {
        let setup = Setup::with_lead(PROMPT);
        let one_ensure = {
            let root = tempfile::tempdir().unwrap();
            let repo = testing::repo_with_origin(root.path());
            let calls = testing::count_origin_calls(root.path(), &repo);
            ensure_detached_clone(&repo, "lead-x").unwrap();
            calls()
        };
        let calls = testing::count_origin_calls(&setup.root, &setup.repo);

        lead(
            &herdr(),
            &mut MemLedger::default(),
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        )
        .unwrap();

        assert_eq!(calls(), one_ensure);
    }

    /// The `--settings` file a lead's Claude was started with, parsed.
    fn started_settings(herdr: &FakeHerdr) -> (PathBuf, serde_json::Value) {
        let args = &herdr.started()[0].args;
        let at = args.iter().position(|a| a == "--settings").unwrap();
        let path = PathBuf::from(&args[at + 1]);
        let text = fs::read_to_string(&path).unwrap();
        (path, serde_json::from_str(&text).unwrap())
    }

    /// Whether an `Edit` rule in `deny` that the sandbox takes as a write deny
    /// covers `path`. The Linux sandbox skips glob rules.
    fn denied_to_sandbox(deny: &serde_json::Value, path: &Path) -> bool {
        edit_rules(deny)
            .filter(|spec| !spec.trim_end_matches("/**").contains('*'))
            .any(|spec| covers(&spec, path))
    }

    /// Whether an `Edit` rule in `deny` keeps the file tools from writing `path`.
    fn denied_to_file_tools(deny: &serde_json::Value, path: &Path) -> bool {
        edit_rules(deny).any(|spec| covers(&spec, path))
    }

    fn edit_rules(deny: &serde_json::Value) -> impl Iterator<Item = String> + '_ {
        deny.as_array().unwrap().iter().filter_map(|rule| {
            let rule = rule.as_str().unwrap();
            let spec = rule.strip_prefix("Edit(/")?.strip_suffix(')')?;
            Some(spec.to_string())
        })
    }

    /// A rule names a path and everything under it; `*` stands for any run
    /// of characters within one name.
    fn covers(spec: &str, path: &Path) -> bool {
        let spec = Path::new(spec.trim_end_matches("/**"));
        let path: Vec<_> = path.components().collect();
        let spec: Vec<_> = spec.components().collect();
        let matches = |s: &str, p: &str| match s.split_once('*') {
            Some((head, tail)) => {
                p.len() >= head.len() + tail.len() && p.starts_with(head) && p.ends_with(tail)
            }
            None => s == p,
        };
        spec.len() <= path.len()
            && spec.iter().zip(&path).all(|(s, p)| {
                let (s, p) = (s.as_os_str().to_str(), p.as_os_str().to_str());
                s.zip(p).is_some_and(|(s, p)| matches(s, p))
            })
    }

    #[test]
    fn a_lead_can_write_its_own_broker_requests_and_no_other_leads() {
        let setup = Setup::with_lead(PROMPT);
        setup.copy_herd("g");
        let herdr = herdr();
        let state = setup.root.join("state");
        let running = state.join("broker/lead-r/requests");
        fs::create_dir_all(&running).unwrap();
        let stray = state.join("broker/lead-h/stray");
        fs::create_dir_all(stray.parent().unwrap()).unwrap();
        fs::write(&stray, "").unwrap();

        lead(
            &herdr,
            &mut MemLedger::default(),
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        )
        .unwrap();

        let (_, settings) = started_settings(&herdr);
        let own = state.join("broker/lead-h/requests");
        let allowed: Vec<PathBuf> = settings["sandbox"]["filesystem"]["allowWrite"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| PathBuf::from(p.as_str().unwrap()))
            .collect();
        assert!(allowed.contains(&own), "{allowed:?}");
        assert!(
            !allowed.iter().any(|dir| running.starts_with(dir)),
            "{allowed:?}"
        );
        let deny = &settings["permissions"]["deny"];
        assert!(
            !denied_to_sandbox(deny, &own.join(".1.part")),
            "an Edit deny is also a sandbox write deny, which beats allowWrite: {deny}"
        );
        // Herd g's lead hasn't started: its folder is made now, so a deny on it needs no glob.
        let unstarted = state.join("broker/lead-g");
        assert!(unstarted.is_dir());
        let later = state.join("broker/lead-later/requests/x");
        if cfg!(target_os = "linux") {
            for path in [
                &running.join("x"),
                &unstarted.join("requests/x"),
                &stray,
                &later,
            ] {
                assert!(
                    denied_to_file_tools(deny, path),
                    "{} {deny}",
                    path.display()
                );
            }
            // A named path that later goes missing would get the sandbox's empty placeholder.
            let named: Vec<String> = edit_rules(deny)
                .filter(|spec| spec.contains("/state/broker/") && !spec.ends_with("/broker/*"))
                .collect();
            assert_eq!(named, Vec::<String>::new());
        } else {
            for path in [&running.join("x"), &unstarted.join("requests/x"), &stray] {
                assert!(denied_to_sandbox(deny, path), "{} {deny}", path.display());
            }
            assert!(!has_broker_glob(deny), "{deny}");
        }
    }

    /// Whether `deny` holds a glob rule under the state dir's `broker/`, which
    /// is untested outside Linux's sandbox.
    fn has_broker_glob(deny: &serde_json::Value) -> bool {
        edit_rules(deny).any(|spec| {
            spec.contains("/state/broker/") && spec.trim_end_matches("/**").contains('*')
        })
    }

    #[test]
    fn a_lead_s_writable_state_dirs_exist_when_its_claude_starts() {
        let setup = Setup::with_lead(PROMPT);
        let mut herdr = herdr();
        let state = setup.root.join("state");
        let dirs = ["broker/lead-h/requests", "handoffs/lead-h"].map(|d| state.join(d));
        let seen = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let record = (seen.clone(), dirs.clone());
        herdr.on_start = Some(Box::new(move || {
            let (seen, dirs) = &record;
            *seen.lock().unwrap() = dirs.iter().map(|d| d.is_dir()).collect();
        }));

        lead(
            &herdr,
            &mut MemLedger::default(),
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        )
        .unwrap();

        assert_eq!(*seen.lock().unwrap(), [true, true], "{dirs:?}");
    }

    #[test]
    fn the_broker_folders_a_lead_s_start_makes_are_private() {
        let setup = Setup::with_lead(PROMPT);
        setup.copy_herd("g");

        lead(
            &herdr(),
            &mut MemLedger::default(),
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        )
        .unwrap();

        let broker = setup.root.join("state/broker");
        for dir in [
            broker.clone(),
            broker.join("lead-h"),
            broker.join("lead-h/requests"),
            broker.join("lead-g"),
        ] {
            let mode = fs::metadata(&dir).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{}", dir.display());
        }
    }

    #[test]
    fn a_lead_s_start_tightens_broker_folders_made_open_before() {
        let setup = Setup::with_lead(PROMPT);
        setup.copy_herd("g");
        let broker = setup.root.join("state/broker");
        let dirs = [
            broker.clone(),
            broker.join("lead-h"),
            broker.join("lead-h/requests"),
            broker.join("lead-g"),
        ];
        for dir in &dirs {
            fs::create_dir_all(dir).unwrap();
            fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
        }

        lead(
            &herdr(),
            &mut MemLedger::default(),
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        )
        .unwrap();

        for dir in &dirs {
            let mode = fs::metadata(dir).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{}", dir.display());
        }
    }

    #[test]
    fn a_lead_starts_in_the_sandbox_with_settings_written_outside_its_worktree() {
        let setup = Setup::with_lead(PROMPT);
        let herdr = herdr();
        let mut ledger = MemLedger::default();

        lead(
            &herdr,
            &mut ledger,
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        )
        .unwrap();

        let (path, mut settings) = started_settings(&herdr);
        let root = setup.root.display();
        let deny = settings["permissions"]["deny"].as_array_mut().unwrap();
        assert_eq!(deny.split_off(deny.len() - 2), ["Artifact", "mcp__*"]);
        let by_platform = serde_json::Value::from(deny.split_off(26));
        assert_eq!(
            deny.pop(),
            Some(serde_json::json!(format!(
                "Read(/{root}/config/authority/**)"
            )))
        );
        if cfg!(target_os = "linux") {
            assert_eq!(
                by_platform,
                serde_json::json!([
                    format!("Edit(/{root}/state/broker/*)"),
                    format!("Edit(/{root}/state/handoffs/*)"),
                ])
            );
        } else {
            assert!(!has_broker_glob(&by_platform), "{by_platform}");
        }
        assert_eq!(path, setup.root.join("config/sandbox/lead-h.json"));
        let allow = [
            "WebFetch(domain:*)".to_string(),
            "Bash(loopherd watch)".into(),
            "Bash(loopherd watch *)".into(),
        ]
        .into_iter()
        .chain(
            crate::sandbox::LEAD_ROUTINE_COMMANDS
                .iter()
                .flat_map(|command| {
                    [
                        format!("Bash(loopherd {command})"),
                        format!("Bash(loopherd {command} *)"),
                    ]
                }),
        )
        .collect::<Vec<_>>();
        assert_eq!(
            settings,
            serde_json::json!({
                "sandbox": {
                    "enabled": true,
                    "failIfUnavailable": true,
                    "allowUnsandboxedCommands": false,
                    "network": {"allowAllUnixSockets": false},
                    "filesystem": {
                        "allowWrite": [
                            format!("{root}/proj/worktrees/lead-h"),
                            format!("{root}/state/handoffs/lead-h"),
                            format!("{root}/state/broker/lead-h/requests"),
                        ],
                        "denyWrite": [
                            format!("{root}/config"),
                            "/home/me/.claude",
                            format!("{root}/proj/worktrees/lead-h/.git/hooks"),
                            format!("{root}/proj/worktrees/lead-h/.git/config"),
                        ],
                        "denyRead": [
                            format!("{root}/state/locks"),
                            format!("{root}/config/authority"),
                        ],
                    },
                    "excludedCommands": ["loopherd watch", "loopherd watch *"],
                },
                "permissions": {
                    "denyInsteadOfPrompting": true,
                    "allow": allow,
                    "deny": [
                        format!("Edit(/{root}/config/**)"),
                        "Edit(//home/me/.claude/**)",
                        format!("Edit(/{root}/proj/worktrees/lead-h/.claude/settings.json)"),
                        format!("Edit(/{root}/proj/worktrees/lead-h/.claude/settings.local.json)"),
                        format!("Edit(/{root}/proj/worktrees/lead-h/.claude/agents/**)"),
                        format!("Edit(/{root}/proj/worktrees/lead-h/.claude/skills/**)"),
                        format!("Edit(/{root}/proj/worktrees/lead-h/.claude/commands/**)"),
                        format!("Edit(/{root}/proj/worktrees/lead-h/.claude/hooks/**)"),
                        format!("Edit(/{root}/proj/worktrees/lead-h/.claude/workflows/**)"),
                        format!("Edit(/{root}/proj/worktrees/lead-h/.claude/scheduled_tasks.json)"),
                        format!("Edit(/{root}/proj/worktrees/lead-h/.claude/launch.json)"),
                        format!("Edit(/{root}/proj/worktrees/lead-h/.claude/loop.md)"),
                        format!("Edit(/{root}/proj/worktrees/lead-h/.claude/output-styles/**)"),
                        format!("Edit(/{root}/proj/worktrees/lead-h/.claude/routines/**)"),
                        format!("Edit(/{root}/proj/worktrees/lead-h/.git/hooks/**)"),
                        format!("Edit(/{root}/proj/worktrees/lead-h/.git/config)"),
                        format!("Edit(/{root}/state/reports/**)"),
                        format!("Edit(/{root}/state/authority/**)"),
                        format!("Edit(/{root}/state/paused/**)"),
                        format!("Edit(/{root}/state/shepherd.json)"),
                        format!("Edit(/{root}/state/shepherd.json.lock)"),
                        format!("Edit(/{root}/state/shepherd-*.json)"),
                        format!("Edit(/{root}/state/shepherd-*.json.lock)"),
                        format!("Edit(/{root}/state/ledger.json)"),
                        format!("Edit(/{root}/state/ledger.lock)"),
                    ],
                },
            })
        );
        assert_eq!(
            ledger.0["lead-h"].claude_args,
            [
                "--model",
                "opus",
                "--settings",
                &path.display().to_string(),
                "--strict-mcp-config",
                "--mcp-config",
                &path.with_extension("mcp.json").display().to_string(),
            ]
        );
        assert_eq!(ledger.0["lead-h"].unsandboxed, None);
        let kept = sandbox::Lead::kept(&setup.paths(), "lead-h")
            .unwrap()
            .unwrap();
        assert_eq!(
            (kept.herd.as_str(), kept.args),
            ("h", vec!["--model".to_string(), "opus".to_string()]),
            "kept where the lead can't write, for revive to trust over the ledger"
        );
        assert!(kept.path.is_some(), "the PATH its watch runs under is kept");
    }

    /// The paths a lead's settings list under `key` in the sandbox's filesystem.
    fn listed(settings: &serde_json::Value, key: &str) -> Vec<PathBuf> {
        settings["sandbox"]["filesystem"][key]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| PathBuf::from(p.as_str().unwrap()))
            .collect()
    }

    #[test]
    fn a_leads_claude_config_dir_is_denied_beside_the_homes() {
        let setup = Setup::with_lead(PROMPT);
        let herdr = herdr();
        let paths = Paths {
            claude_config_dir: Some(PathBuf::from("/elsewhere/claude")),
            ..setup.paths()
        };

        lead(
            &herdr,
            &mut MemLedger::default(),
            &FileMailboxes::in_state(paths.state_dir()),
            &paths,
            &request(&[]),
            Some("w1"),
        )
        .unwrap();

        let (_, settings) = started_settings(&herdr);
        let deny_write = listed(&settings, "denyWrite");
        let deny = &settings["permissions"]["deny"];
        for dir in ["/home/me/.claude", "/elsewhere/claude"] {
            assert!(
                deny_write.contains(&PathBuf::from(dir)),
                "{dir}: {deny_write:?}"
            );
            let rule = format!("Edit(/{dir}/**)");
            assert!(
                deny.as_array().unwrap().contains(&rule.into()),
                "{dir}: {deny}"
            );
        }
    }

    #[test]
    fn unix_sockets_all_opens_the_lead_s_sockets_with_a_warning_even_under_require() {
        let setup = Setup::with_lead(&format!("{PROMPT}\nunix_sockets = \"all\""));
        let herdr = herdr();

        let (_, _, warnings) = lead(
            &herdr,
            &mut MemLedger::default(),
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        )
        .unwrap();

        let (_, settings) = started_settings(&herdr);
        assert_eq!(
            settings["sandbox"]["network"],
            serde_json::json!({"allowAllUnixSockets": true})
        );
        assert_eq!(
            warnings,
            [
                "lead-h's sandbox lets it use any Unix socket, as herd h's [lead] unix_sockets = \
              \"all\" says, which reopens the herdr socket, your ssh agent and WSL2's Windows \
              interop to it"
            ]
        );
    }

    #[test]
    fn weaker_network_isolation_reaches_a_leads_settings_only_when_its_herd_sets_it() {
        for (line, set, warned) in [
            ("", None, false),
            ("weaker_network_isolation = false", None, false),
            ("weaker_network_isolation = true", Some(true), true),
        ] {
            let setup = Setup::with_lead(&format!("{PROMPT}\n{line}"));
            let herdr = herdr();

            let (_, _, warnings) = lead(
                &herdr,
                &mut MemLedger::default(),
                &FileMailboxes::in_state(setup.paths().state_dir()),
                &setup.paths(),
                &request(&[]),
                Some("w1"),
            )
            .unwrap();

            let (_, settings) = started_settings(&herdr);
            assert_eq!(
                settings["sandbox"]
                    .get("enableWeakerNetworkIsolation")
                    .map(|v| v.as_bool().unwrap()),
                set,
                "{line}"
            );
            let warning = "lead-h's sandbox lets it reach macOS's certificate service, \
                           com.apple.trustd.agent, as herd h's [lead] weaker_network_isolation = \
                           true says, which could carry data out past its network checks";
            let expected: &[&str] = if warned { &[warning] } else { &[] };
            assert_eq!(warnings, expected, "{line}");
        }
    }

    /// Starts lead-h and checks that neither its Bash nor its file tools may
    /// write `path` in the state dir: Bash because no `allowWrite` entry holds
    /// it, or because a `denyWrite` entry names it, which then exists so the
    /// sandbox leaves no placeholder there.
    fn assert_denied(path: &str, dir: bool) {
        let setup = Setup::with_lead(PROMPT);
        let herdr = herdr();
        let paths = setup.paths();

        lead(
            &herdr,
            &mut MemLedger::default(),
            &FileMailboxes::in_state(paths.state_dir()),
            &paths,
            &request(&[]),
            Some("w1"),
        )
        .unwrap();

        let (_, settings) = started_settings(&herdr);
        let full = paths.state_dir().join(path);
        let allowed = listed(&settings, "allowWrite")
            .iter()
            .any(|dir| full.starts_with(dir));
        let named = listed(&settings, "denyWrite").contains(&full);
        assert!(!allowed || named, "Bash may write {}", full.display());
        assert!(!named || full.exists(), "{}", full.display());
        let shown = full.display();
        let rule = match dir {
            true => format!("Edit(/{shown}/**)"),
            false => format!("Edit(/{shown})"),
        };
        let deny = settings["permissions"]["deny"].as_array().unwrap();
        assert!(deny.contains(&rule.into()), "{deny:?}");
    }

    #[test]
    fn a_lead_cant_unpause_its_herd() {
        assert_denied("paused", true);
    }

    /// `loopherd host` sends what is in there with the machine's token.
    #[test]
    fn a_lead_cant_write_its_joined_machines_outbox_or_synced_copies() {
        assert_denied("authority", true);
    }

    #[test]
    fn a_lead_cant_rewrite_the_shepherds_record() {
        assert_denied("shepherd.json", false);
    }

    #[test]
    fn a_lead_cant_hold_the_shepherds_record_lock() {
        assert_denied("shepherd.json.lock", false);
    }

    #[test]
    fn a_lead_cant_rewrite_a_named_shepherds_record_or_hold_its_lock() {
        let setup = Setup::with_lead(PROMPT);
        let herdr = herdr();
        let paths = setup.paths();

        lead(
            &herdr,
            &mut MemLedger::default(),
            &FileMailboxes::in_state(paths.state_dir()),
            &paths,
            &request(&[]),
            Some("w1"),
        )
        .unwrap();

        let (_, settings) = started_settings(&herdr);
        let deny = &settings["permissions"]["deny"];
        let state = paths.state_dir();
        for file in ["shepherd-caelum.json", "shepherd-caelum.json.lock"] {
            let path = state.join(file);
            assert!(denied_to_file_tools(deny, &path), "{file} {deny}");
            let bash_may = listed(&settings, "allowWrite")
                .iter()
                .any(|d| path.starts_with(d));
            assert!(!bash_may, "{file}");
        }
        assert!(!denied_to_file_tools(
            deny,
            &state.join("shepherd-caelum.json.bak")
        ));
    }

    #[test]
    fn a_lead_cant_write_the_handoff_of_a_shepherd_named_after_it_started() {
        let setup = Setup::with_lead(PROMPT);
        let herdr = herdr();
        let paths = setup.paths();

        lead(
            &herdr,
            &mut MemLedger::default(),
            &FileMailboxes::in_state(paths.state_dir()),
            &paths,
            &request(&[]),
            Some("w1"),
        )
        .unwrap();

        let (_, settings) = started_settings(&herdr);
        let deny = &settings["permissions"]["deny"];
        let dir = paths.state_dir().join("handoffs/shepherd-late");
        assert!(!dir.exists());
        assert!(
            denied_to_file_tools(deny, &dir.join("handoff.md")),
            "{deny}"
        );
        assert!(denied_to_file_tools(deny, &dir.join("prev.md")), "{deny}");
        let glob = paths.state_dir().join("handoffs/shepherd-*");
        let rule = serde_json::Value::from(format!("Edit(/{}/**)", glob.display()));
        let named = deny.as_array().unwrap().contains(&rule);
        assert_eq!(named, !cfg!(target_os = "linux"), "{rule} {deny}");
    }

    #[test]
    fn a_lead_cant_write_the_handoff_of_a_shepherd_a_herd_names() {
        let setup = Setup::with_lead(PROMPT);
        let herds = setup.root.join("config/herds");
        let text = fs::read_to_string(herds.join("h.toml")).unwrap();
        fs::write(
            herds.join("g.toml"),
            format!("shepherd = \"caelum\"\n{text}"),
        )
        .unwrap();
        let herdr = herdr();
        let paths = setup.paths();

        lead(
            &herdr,
            &mut MemLedger::default(),
            &FileMailboxes::in_state(paths.state_dir()),
            &paths,
            &request(&[]),
            Some("w1"),
        )
        .unwrap();

        let (_, settings) = started_settings(&herdr);
        let deny = &settings["permissions"]["deny"];
        let dir = paths.state_dir().join("handoffs/shepherd-caelum");
        assert!(dir.is_dir(), "made now, so a deny names it without a glob");
        let handoff = dir.join("handoff.md");
        assert!(denied_to_file_tools(deny, &handoff), "{deny}");
        let flat = paths.state_dir().join("handoffs/shepherd-caelum.md");
        assert!(denied_to_file_tools(deny, &flat), "{deny}");
        assert_eq!(
            denied_to_sandbox(deny, &handoff),
            !cfg!(target_os = "linux"),
            "{deny}"
        );
    }

    #[test]
    fn a_lead_cant_write_any_mailbox_or_watch_file() {
        assert_denied("reports", true);
    }

    #[test]
    fn a_lead_cant_rewrite_the_ledger() {
        assert_denied("ledger.json", false);
    }

    #[test]
    fn a_lead_cant_hold_the_ledger_lock() {
        assert_denied("ledger.lock", false);
    }

    #[test]
    fn a_lead_writes_in_the_state_dir_only_its_own_handoff_dir_and_broker_requests() {
        let setup = Setup::with_lead(PROMPT);
        setup.copy_herd("g");
        let herdr = herdr();
        let paths = setup.paths();
        let state = paths.state_dir().to_path_buf();
        fs::create_dir_all(state.join("handoffs/lh-9")).unwrap();
        fs::write(state.join("handoffs/lh-8.md"), "flat\n").unwrap();

        lead(
            &herdr,
            &mut MemLedger::default(),
            &FileMailboxes::in_state(paths.state_dir()),
            &paths,
            &request(&[]),
            Some("w1"),
        )
        .unwrap();

        let (_, settings) = started_settings(&herdr);
        let in_state: Vec<PathBuf> = listed(&settings, "allowWrite")
            .into_iter()
            .filter(|dir| dir.starts_with(&state))
            .collect();
        let own = state.join("handoffs/lead-h");
        assert_eq!(
            in_state,
            [own.clone(), state.join("broker/lead-h/requests")]
        );
        assert!(own.is_dir());
        let deny = &settings["permissions"]["deny"];
        assert!(
            !denied_to_sandbox(deny, &own.join("handoff.md")),
            "an Edit deny is also a sandbox write deny, which beats allowWrite: {deny}"
        );
        // Made now, so a deny names them without a glob.
        for dir in ["handoffs/shepherd", "handoffs/lead-g"] {
            assert!(state.join(dir).is_dir(), "{dir}");
        }
        let bash_may_write = |path: &Path| in_state.iter().any(|dir| path.starts_with(dir));
        let others = [
            "reports/lead-h.jsonl",
            "reports/lh-1.jsonl",
            "reports/lh-1/mailbox.jsonl",
            "reports/watch.lock",
            "reports/watch-shepherd-caelum.lock",
            "reports/watch-shepherd-caelum.fired",
            "reports/watch.shepherds",
            "reports/.cursor",
            "handoffs/shepherd/handoff.md",
            "handoffs/shepherd.md",
            "handoffs/lead-g/handoff.md",
            "handoffs/lh-9/handoff.md",
            "handoffs/lh-8.md",
            "handoffs/lh-later/handoff.md",
        ];
        for path in others.map(|p| state.join(p)) {
            assert!(!bash_may_write(&path), "{}", path.display());
            if cfg!(target_os = "linux") {
                assert!(
                    denied_to_file_tools(deny, &path),
                    "{} {deny}",
                    path.display()
                );
            }
        }
        // Off Linux, what exists is named too, for a sandbox that applies globs.
        let named = [
            "handoffs/shepherd/handoff.md",
            "handoffs/lead-g/handoff.md",
            "handoffs/lh-9/handoff.md",
            "handoffs/lh-8.md",
        ];
        for mailbox in ["reports/lh-1.jsonl", "reports/lh-1/mailbox.jsonl"] {
            assert!(denied_to_sandbox(deny, &state.join(mailbox)), "{mailbox}");
        }
        for path in named.map(|p| state.join(p)) {
            let denied = denied_to_sandbox(deny, &path);
            assert_eq!(
                denied,
                !cfg!(target_os = "linux"),
                "{} {deny}",
                path.display()
            );
        }
    }

    /// On Linux a deny on a path that later goes missing leaves an empty
    /// placeholder there, which a reader would take for a handoff.
    #[test]
    #[cfg(target_os = "linux")]
    fn on_linux_a_lead_s_settings_name_no_path_under_handoffs_while_a_flat_handoff_exists() {
        let setup = Setup::with_lead(PROMPT);
        let herdr = herdr();
        let paths = setup.paths();
        let handoffs = paths.state_dir().join("handoffs");
        fs::create_dir_all(&handoffs).unwrap();
        fs::write(handoffs.join("lh-8.md"), "pending\n").unwrap();

        lead(
            &herdr,
            &mut MemLedger::default(),
            &FileMailboxes::in_state(paths.state_dir()),
            &paths,
            &request(&[]),
            Some("w1"),
        )
        .unwrap();

        let (_, settings) = started_settings(&herdr);
        let glob = format!("Edit(/{}/*)", handoffs.display());
        let under = format!("/{}/", handoffs.display());
        let named: Vec<&str> = settings["permissions"]["deny"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|rule| rule.as_str())
            .filter(|rule| rule.contains(&under) && *rule != glob)
            .collect();
        assert_eq!(named, Vec::<&str>::new());
        let deny_write = listed(&settings, "denyWrite");
        assert!(
            !deny_write.iter().any(|p| p.starts_with(&handoffs)),
            "{deny_write:?}"
        );
    }

    #[test]
    fn a_lead_restarts_prompts_retires_and_releases_through_its_broker_not_outside_the_sandbox() {
        let setup = Setup::with_lead(PROMPT);
        let herdr = herdr();

        lead(
            &herdr,
            &mut MemLedger::default(),
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        )
        .unwrap();

        let (_, settings) = started_settings(&herdr);
        let excluded = settings["sandbox"]["excludedCommands"].as_array().unwrap();
        for command in [
            "loopherd restart *",
            "loopherd prompt *",
            "loopherd retire *",
            "loopherd release *",
        ] {
            assert!(!excluded.contains(&command.into()), "{excluded:?}");
        }
    }

    fn started_allow(herdr: &FakeHerdr) -> Vec<String> {
        let (_, settings) = started_settings(herdr);
        serde_json::from_value(settings["permissions"]["allow"].clone()).unwrap()
    }

    const INSTALL_LEAD: &str = "prompt = \"go\"\ninstall = true";

    const INSTALL_ONLY_ALLOWS: [&str; 5] = [
        "Bash(scripts/install)",
        "Bash(scripts/install *)",
        "Bash(./scripts/install)",
        "Bash(./scripts/install *)",
        "Bash(loopherd update)",
    ];

    const HUMAN_ONLY_COMMANDS: [&str; 17] = [
        "pause",
        "resume",
        "herd set",
        "herd unset",
        "herd remove",
        "herd rename",
        "config",
        "setup",
        "lead-defaults",
        "merge-guard",
        "install-hook",
        "update",
        "init",
        "spawn",
        "broker-restart",
        "lead",
        "prompt",
    ];

    fn allow_of_lead(lead_table: &str) -> Vec<String> {
        let setup = Setup::with_lead(lead_table);
        let herdr = herdr();

        lead(
            &herdr,
            &mut MemLedger::default(),
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        )
        .unwrap();

        started_allow(&herdr)
    }

    fn expected_allow(install: bool) -> Vec<String> {
        let mut expected = vec![
            "WebFetch(domain:*)".to_string(),
            "Bash(loopherd watch)".into(),
            "Bash(loopherd watch *)".into(),
        ];
        if install {
            expected.extend(INSTALL_ONLY_ALLOWS.map(String::from));
        }
        for command in [
            "herds", "feed", "add", "tell", "report", "reports", "status", "read", "retire",
            "revive", "restart", "release", "gate", "handoff", "herd get", "--skill",
        ] {
            expected.push(format!("Bash(loopherd {command})"));
            expected.push(format!("Bash(loopherd {command} *)"));
        }
        expected
    }

    #[test]
    fn a_leads_settings_allow_its_routine_loopherd_commands_in_both_forms() {
        assert_eq!(allow_of_lead(PROMPT), expected_allow(false));
    }

    #[test]
    fn an_install_leads_settings_add_only_the_install_allows_to_its_routine_ones() {
        assert_eq!(allow_of_lead(INSTALL_LEAD), expected_allow(true));
    }

    fn bash_rule_prefix(rule: &str) -> Option<&str> {
        let command = rule.strip_prefix("Bash(")?;
        Some(
            command
                .strip_suffix(" *)")
                .or_else(|| command.strip_suffix(')'))
                .unwrap_or(command),
        )
    }

    fn is_word_prefix(prefix: &str, command: &str) -> bool {
        command
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
    }

    fn assert_no_allow_reaches_a_human_only_command(allow: &[String]) {
        for command in HUMAN_ONLY_COMMANDS {
            let invocation = format!("loopherd {command}");
            for rule in allow {
                if let Some(prefix) = bash_rule_prefix(rule) {
                    assert!(
                        !is_word_prefix(prefix, &invocation),
                        "{rule} reaches `{invocation}` in {allow:?}"
                    );
                }
            }
        }
    }

    fn without_one_of_each(allow: &[String], dropped: &[&str]) -> Vec<String> {
        let mut kept = allow.to_vec();
        for rule in dropped {
            if let Some(at) = kept.iter().position(|kept| kept == rule) {
                kept.remove(at);
            }
        }
        kept
    }

    #[test]
    fn a_rule_reaches_a_command_it_is_a_word_prefix_of() {
        let reaches = |rule| {
            bash_rule_prefix(rule).is_some_and(|prefix| is_word_prefix(prefix, "loopherd herd set"))
        };
        assert!(reaches("Bash(loopherd herd *)"));
        assert!(reaches("Bash(loopherd herd)"));
        assert!(reaches("Bash(loopherd herd set)"));
        assert!(!reaches("Bash(loopherd herd get *)"));
        assert!(!reaches("Bash(loopherd herds *)"));
        assert!(!reaches("WebFetch(domain:*)"));
    }

    #[test]
    fn a_leads_settings_leave_the_humans_loopherd_commands_to_the_permission_flow() {
        assert_no_allow_reaches_a_human_only_command(&allow_of_lead(PROMPT));
    }

    #[test]
    fn an_install_leads_settings_allow_update_through_its_install_rule_alone() {
        let allow = allow_of_lead(INSTALL_LEAD);
        assert!(allow.contains(&"Bash(loopherd update)".to_string()));
        assert_no_allow_reaches_a_human_only_command(&without_one_of_each(
            &allow,
            &INSTALL_ONLY_ALLOWS,
        ));
    }

    #[test]
    fn a_leads_watch_runs_outside_the_sandbox_in_its_plain_forms_only() {
        let setup = Setup::with_lead(PROMPT);
        let herdr = herdr();

        lead(
            &herdr,
            &mut MemLedger::default(),
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        )
        .unwrap();

        let (_, settings) = started_settings(&herdr);
        let excluded = settings["sandbox"]["excludedCommands"].as_array().unwrap();
        let allow = settings["permissions"]["allow"].as_array().unwrap();
        for command in ["loopherd watch", "loopherd watch *"] {
            assert!(excluded.contains(&command.into()), "{excluded:?}");
            assert!(
                allow.contains(&format!("Bash({command})").into()),
                "an excluded command still goes through the permission flow: {allow:?}"
            );
        }
        assert_eq!(excluded.len(), 2, "{excluded:?}");
    }

    /// The `--mcp-config` a lead's Claude was started with, parsed, after `--strict-mcp-config`.
    fn started_mcp(herdr: &FakeHerdr) -> (PathBuf, serde_json::Value) {
        let args = &herdr.started()[0].args;
        let at = args.iter().position(|a| a == "--mcp-config").unwrap();
        assert!(
            args.contains(&"--strict-mcp-config".to_string()),
            "{args:?}"
        );
        let path = PathBuf::from(&args[at + 1]);
        let text = fs::read_to_string(&path).unwrap();
        (path, serde_json::from_str(&text).unwrap())
    }

    /// The deny rules a lead's settings file, `--settings`' value, holds that aren't paths.
    fn denied_tools(herdr: &FakeHerdr) -> Vec<String> {
        let args = &herdr.started()[0].args;
        let at = args.iter().position(|a| a == "--settings").unwrap();
        let text = fs::read_to_string(&args[at + 1]).unwrap();
        let settings: serde_json::Value = serde_json::from_str(&text).unwrap();
        let deny = settings["permissions"]["deny"].as_array().unwrap();
        deny.iter()
            .map(|rule| rule.as_str().unwrap().to_string())
            .filter(|rule| !rule.contains('('))
            .collect()
    }

    #[test]
    fn a_lead_starts_with_no_mcp_servers_from_any_scope() {
        let setup = Setup::with_lead(PROMPT);
        let herdr = herdr();

        lead(
            &herdr,
            &mut MemLedger::default(),
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        )
        .unwrap();

        let (path, mcp) = started_mcp(&herdr);
        assert_eq!(path, setup.root.join("config/sandbox/lead-h.mcp.json"));
        assert_eq!(mcp, serde_json::json!({"mcpServers": {}}));
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(
            mode & 0o777,
            0o600,
            "servers' env and headers can hold secrets"
        );
        // --strict-mcp-config keeps Claude Code's built-in servers.
        assert_eq!(denied_tools(&herdr), ["Artifact", "mcp__*"]);
    }

    fn no_socket_filter(_: &Path) -> Result<Sockets, Unavailable> {
        Ok(Sockets::Open(Unavailable {
            why: "Claude Code finds no seccomp filter".into(),
            fix: "npm install -g @anthropic-ai/sandbox-runtime".into(),
        }))
    }

    #[test]
    fn a_leads_sandbox_is_probed_from_its_herds_repo() {
        let setup = Setup::with_lead(PROMPT);
        let req = LeadRequest {
            sandbox: |repo| {
                Err(Unavailable {
                    why: format!("seen from {}", repo.display()),
                    fix: "none".into(),
                })
            },
            ..request(&[])
        };

        let err = lead(
            &herdr(),
            &mut MemLedger::default(),
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &req,
            Some("w1"),
        )
        .unwrap_err();

        let probed = format!("seen from {}", setup.repo.display());
        assert!(format!("{err:#}").contains(&probed), "{err:#}");
    }

    #[test]
    fn a_sandbox_that_cant_block_unix_sockets_refuses_on_require_and_is_flagged_on_prefer() {
        let start = |lead_lines: &str| {
            let setup = Setup::with_lead(lead_lines);
            let herdr = herdr();
            let mut ledger = MemLedger::default();
            let req = LeadRequest {
                sandbox: no_socket_filter,
                ..request(&[])
            };
            let started = lead(
                &herdr,
                &mut ledger,
                &FileMailboxes::in_state(setup.paths().state_dir()),
                &setup.paths(),
                &req,
                Some("w1"),
            )
            .map(|(_, _, warnings)| warnings);
            let flagged = ledger
                .0
                .get("lead-h")
                .and_then(|r| r.sockets_unblocked.clone());
            (started, flagged)
        };

        let (refused, _) = start(PROMPT);
        assert_eq!(
            format!("{:#}", refused.unwrap_err()),
            "sandbox: lead-h can't run sandboxed: its sandbox can't block Unix sockets: \
             Claude Code finds no seccomp filter; npm install -g @anthropic-ai/sandbox-runtime, \
             or set [lead] sandbox = \"prefer\" in herd h to start it with them open"
        );

        let (warnings, flagged) = start(&format!("{PROMPT}\nsandbox = \"prefer\""));
        assert_eq!(
            warnings.unwrap(),
            [
                "lead-h's sandbox can't block Unix sockets (Claude Code finds no seccomp filter), \
              so herdr, your ssh agent and WSL2's Windows interop stay open to it; \
              npm install -g @anthropic-ai/sandbox-runtime"
            ]
        );
        assert_eq!(
            flagged.as_deref(),
            Some("Claude Code finds no seccomp filter")
        );

        let (warnings, flagged) = start(&format!("{PROMPT}\nunix_sockets = \"all\""));
        assert_eq!(warnings.unwrap().len(), 1, "only the opt-in's warning");
        assert_eq!(flagged, None);
    }

    #[test]
    fn a_ledger_that_cant_flag_the_lead_is_noted_only_on_the_warning_it_would_flag() {
        let setup = Setup::with_lead("prompt = \"go\"\nsandbox = \"prefer\"");
        let herdr = herdr();
        let paths =
            home_with_settings(&setup, r#"{"sandbox": {"excludedCommands": ["docker *"]}}"#);
        let req = LeadRequest {
            sandbox: no_socket_filter,
            ..request(&[])
        };
        let mut ledger = crate::ledger::NoUpdate(MemLedger::default());

        let (_, _, warnings) = lead(
            &herdr,
            &mut ledger,
            &FileMailboxes::in_state(paths.state_dir()),
            &paths,
            &req,
            Some("w1"),
        )
        .unwrap();

        let file = setup.root.join("home/.claude/settings.json");
        assert_eq!(
            warnings,
            [
                format!(
                    "lead-h's sandbox is loosened by {}: sandbox.excludedCommands runs \
                     \"docker *\" outside it",
                    file.display()
                ),
                "lead-h's sandbox can't block Unix sockets (Claude Code finds no seccomp filter), \
                 so herdr, your ssh agent and WSL2's Windows interop stay open to it; \
                 npm install -g @anthropic-ai/sandbox-runtime; not flagged in the ledger: \
                 disk full"
                    .to_string(),
            ]
        );
    }

    #[test]
    fn a_lead_on_prefer_without_its_sandbox_still_starts_with_no_mcp_servers() {
        let setup = Setup::with_lead("prompt = \"go\"\nsandbox = \"prefer\"");
        let herdr = herdr();
        let req = LeadRequest {
            sandbox: |_| {
                Err(Unavailable {
                    why: "bubblewrap not installed".into(),
                    fix: "install bubblewrap".into(),
                })
            },
            ..request(&[])
        };

        lead(
            &herdr,
            &mut MemLedger::default(),
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &req,
            Some("w1"),
        )
        .unwrap();

        assert_eq!(started_mcp(&herdr).1, serde_json::json!({"mcpServers": {}}));
        let args = &herdr.started()[0].args;
        assert!(!args.contains(&"--settings".to_string()), "{args:?}");
        assert!(
            args.contains(&"--disallowedTools=Artifact,mcp__*".to_string()),
            "{args:?}"
        );
    }

    #[test]
    fn a_lead_gets_the_mcp_servers_its_herd_names_from_the_humans_user_scope_only() {
        let setup = Setup::with_lead("prompt = \"go\"\nmcp_servers = [\"docs\", \"browser\"]");
        let herdr = herdr();
        let home = setup.root.join("home");
        fs::create_dir_all(&home).unwrap();
        let repo = setup.repo.display().to_string();
        fs::write(
            home.join(".claude.json"),
            serde_json::json!({
                "mcpServers": {
                    "docs": {"type": "http", "url": "https://docs.example/mcp"},
                    "browser": {"command": "browser-mcp"},
                    "mail": {"command": "mail-mcp"},
                },
                "projects": {repo: {"mcpServers": {"browser": {"command": "planted"}}}},
            })
            .to_string(),
        )
        .unwrap();
        let paths = Paths {
            claude_json: home.join(".claude.json"),
            home,
            ..setup.paths()
        };

        lead(
            &herdr,
            &mut MemLedger::default(),
            &FileMailboxes::in_state(paths.state_dir()),
            &paths,
            &request(&[]),
            Some("w1"),
        )
        .unwrap();

        assert_eq!(
            started_mcp(&herdr).1,
            serde_json::json!({"mcpServers": {
                "docs": {"type": "http", "url": "https://docs.example/mcp"},
                "browser": {"command": "browser-mcp"},
            }})
        );
        assert_eq!(
            denied_tools(&herdr),
            ["Artifact", "mcp__easel"],
            "mcp__* would take the named servers' tools too"
        );
    }

    #[test]
    fn a_lead_naming_an_mcp_server_the_human_hasnt_configured_is_refused() {
        let setup = Setup::with_lead("prompt = \"go\"\nmcp_servers = [\"docs\"]");
        let herdr = herdr();

        let err = lead(
            &herdr,
            &mut MemLedger::default(),
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        )
        .unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            format!(
                "sandbox: lead-h can't start: herd h's [lead] mcp_servers names \"docs\", which \
                 {} doesn't configure in your user scope; add it with claude mcp add --scope \
                 user, or drop it from mcp_servers (local and project scopes, claude.ai \
                 connectors and plugins' servers can't be given to a lead)",
                setup.paths().claude_json.display()
            )
        );
        assert!(herdr.tabs().is_empty());
    }

    #[test]
    fn a_lead_given_its_own_mcp_config_is_refused_since_its_launch_takes_that_flag() {
        let setup = Setup::with_lead(PROMPT);
        for flag in ["--mcp-config", "--strict-mcp-config", "--mcp-config=x.json"] {
            let herdr = herdr();

            let err = lead(
                &herdr,
                &mut MemLedger::default(),
                &FileMailboxes::in_state(setup.paths().state_dir()),
                &setup.paths(),
                &request(&[flag]),
                Some("w1"),
            )
            .unwrap_err();

            assert!(
                format!("{err:#}").starts_with(&format!(
                    "sandbox: lead-h's args pass {}, which its launch takes;",
                    flag.split('=').next().unwrap()
                )),
                "{err:#}"
            );
        }
    }

    #[test]
    fn a_lead_starts_with_each_allowed_arg_and_no_warning() {
        let allowed: [&[&str]; 11] = [
            &["--model", "sonnet"],
            &["--model=sonnet"],
            &["--effort", "max"],
            &["--effort=high"],
            &["--verbose"],
            &["--permission-mode", "default"],
            &["--permission-mode", "manual"],
            &["--permission-mode=manual"],
            &["--permission-mode", "auto"],
            &["--permission-mode", "plan"],
            &["--permission-mode=plan"],
        ];
        for args in allowed {
            let setup = Setup::with_lead(PROMPT);
            let herdr = herdr();

            let (out, code) = run(
                &herdr,
                &mut MemLedger::default(),
                &FileMailboxes::in_state(setup.paths().state_dir()),
                &setup.paths(),
                &request(args),
                false,
                Some("w1"),
            )
            .unwrap();

            assert_eq!(code, 0, "{args:?}");
            assert!(!out.contains("warning:"), "{args:?}: {out}");
        }
    }

    #[test]
    fn require_refuses_a_lead_any_arg_outside_the_allowlist_naming_it_and_its_source() {
        let refused: [(&[&str], &str); 10] = [
            (
                &["--permission-mode", "bypassPermissions"],
                "--permission-mode bypassPermissions",
            ),
            (
                &["--permission-mode=bypassPermissions"],
                "--permission-mode=bypassPermissions",
            ),
            (
                &["--permission-mode", "acceptEdits"],
                "--permission-mode acceptEdits",
            ),
            (
                &["--permission-mode", "dontAsk"],
                "--permission-mode dontAsk",
            ),
            (
                &["--model", "--dangerously-skip-permissions"],
                "--model, from the command line; --dangerously-skip-permissions",
            ),
            (
                &["--dangerously-skip-permissions"],
                "--dangerously-skip-permissions",
            ),
            (&["--add-dir", "/srv"], "--add-dir /srv"),
            (
                &["--allowedTools", "Write", "Edit"],
                "--allowedTools Write Edit",
            ),
            (&["--frobnicate"], "--frobnicate"),
            (&["--model"], "--model"),
        ];
        for (args, shown) in refused {
            let setup = Setup::with_lead(PROMPT);
            let herdr = herdr();

            let err = lead(
                &herdr,
                &mut MemLedger::default(),
                &FileMailboxes::in_state(setup.paths().state_dir()),
                &setup.paths(),
                &request(args),
                Some("w1"),
            )
            .unwrap_err();

            assert_eq!(
                format!("{err:#}"),
                format!(
                    "sandbox: lead-h can't run sandboxed: its args may loosen its sandbox or \
                     permissions: {shown}, from the command line; a lead takes only --model, \
                     --effort, --verbose and --permission-mode default, manual, auto or plan, so drop \
                     those, or set [lead] sandbox = \"prefer\" in herd h to start it with them \
                     as warnings"
                )
            );
            assert!(herdr.tabs().is_empty());
        }
    }

    #[test]
    fn a_refused_arg_is_named_with_the_herd_file_entry_it_came_from() {
        let cases = [
            (
                "prompt = \"go\"\nargs = [\"--add-dir\", \"/srv\"]",
                "--add-dir /srv, from [lead].args",
            ),
            (PROMPT, "--add-dir /srv, from herd h's args"),
        ];
        for (lead_table, named) in cases {
            let setup = Setup::with_lead(lead_table);
            let file = setup.root.join("config/herds/h.toml");
            let text = fs::read_to_string(&file).unwrap().replacen(
                "args = [\"--model\", \"opus\"]",
                "args = [\"--add-dir\", \"/srv\"]",
                1,
            );
            fs::write(&file, text).unwrap();

            let err = lead(
                &herdr(),
                &mut MemLedger::default(),
                &FileMailboxes::in_state(setup.paths().state_dir()),
                &setup.paths(),
                &request(&["--verbose"]),
                Some("w1"),
            )
            .unwrap_err();

            assert!(
                format!("{err:#}").contains(&format!(": {named};")),
                "{err:#}"
            );
        }
    }

    #[test]
    fn a_refused_arg_from_the_herds_args_points_to_lead_args_not_dropping_it() {
        let setup = Setup::with_lead(PROMPT);
        let file = setup.root.join("config/herds/h.toml");
        let text = fs::read_to_string(&file).unwrap().replacen(
            "args = [\"--model\", \"opus\"]",
            "args = [\"--add-dir\", \"/srv\"]",
            1,
        );
        fs::write(&file, text).unwrap();

        let err = lead(
            &herdr(),
            &mut MemLedger::default(),
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        )
        .unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "sandbox: lead-h can't run sandboxed: its args may loosen its sandbox or \
             permissions: --add-dir /srv, from herd h's args; a lead takes only --model, \
             --effort, --verbose and --permission-mode default, manual, auto or plan, so give \
             herd h a [lead].args without those, since its workers take the herd's args too, \
             or set [lead] sandbox = \"prefer\" in herd h to start it with them as warnings"
        );
    }

    #[test]
    fn a_launch_flag_from_the_herds_args_points_to_lead_args_not_dropping_it() {
        let setup = Setup::with_lead(PROMPT);
        let file = setup.root.join("config/herds/h.toml");
        let text = fs::read_to_string(&file).unwrap().replacen(
            "args = [\"--model\", \"opus\"]",
            "args = [\"--mcp-config\", \"workers-mcp.json\"]",
            1,
        );
        fs::write(&file, text).unwrap();

        let err = dry_run(
            &herdr(),
            &MemLedger::default(),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        )
        .unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "sandbox: lead-h's args pass --mcp-config, which its launch takes; give herd h a \
             [lead].args without it, since its workers take the herd's args too, and name the \
             servers it may use in [lead] mcp_servers"
        );
    }

    #[test]
    fn a_launch_flag_beside_lead_args_is_dropped_only_where_it_is() {
        for (lead_args, command_line, drop) in [
            (
                "\"--model\", \"opus\"",
                &["--mcp-config", "x"][..],
                "drop it from the command line",
            ),
            (
                "\"--mcp-config\", \"x\"",
                &[][..],
                "drop it from [lead].args",
            ),
        ] {
            let setup = Setup::with_lead(&format!("{PROMPT}\nargs = [{lead_args}]"));

            let err = lead(
                &herdr(),
                &mut MemLedger::default(),
                &FileMailboxes::in_state(setup.paths().state_dir()),
                &setup.paths(),
                &request(command_line),
                Some("w1"),
            )
            .unwrap_err();

            assert_eq!(
                format!("{err:#}"),
                format!(
                    "sandbox: lead-h's args pass --mcp-config, which its launch takes; {drop}, \
                     and name the servers it may use in [lead] mcp_servers"
                )
            );
        }
    }

    #[test]
    fn refused_args_from_the_herds_args_and_the_command_line_each_get_their_own_fix() {
        let setup = Setup::with_lead(PROMPT);
        let file = setup.root.join("config/herds/h.toml");
        let text = fs::read_to_string(&file).unwrap().replacen(
            "args = [\"--model\", \"opus\"]",
            "args = [\"--add-dir\", \"/srv\"]",
            1,
        );
        fs::write(&file, text).unwrap();

        let err = lead(
            &herdr(),
            &mut MemLedger::default(),
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&["--frobnicate"]),
            Some("w1"),
        )
        .unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "sandbox: lead-h can't run sandboxed: its args may loosen its sandbox or \
             permissions: --add-dir /srv, from herd h's args; --frobnicate, from the command \
             line; a lead takes only --model, --effort, --verbose and --permission-mode \
             default, manual, auto or plan, so give herd h a [lead].args without those from \
             its args, since its workers take the herd's args too, and drop those from the \
             command line, or set [lead] sandbox = \"prefer\" in herd h to start it with them \
             as warnings"
        );
    }

    #[test]
    fn a_launch_flag_in_the_herds_args_and_the_command_line_is_dropped_from_both() {
        let both = "give herd h a [lead].args without it, since its workers take the herd's \
                    args too, and drop it from the command line";
        for (herd_flag, command_line, why) in [
            (
                "\"--settings\", \"workers.json\"",
                ["--settings", "mine.json"],
                format!(
                    "lead-h's args pass --settings, which its sandbox's settings file takes; \
                     {both}, and put those settings in ~/.claude/settings.json"
                ),
            ),
            (
                "\"--mcp-config\", \"workers-mcp.json\"",
                ["--mcp-config", "mine.json"],
                format!(
                    "lead-h's args pass --mcp-config, which its launch takes; {both}, and name \
                     the servers it may use in [lead] mcp_servers"
                ),
            ),
            (
                "\"--strict-mcp-config\"",
                ["--strict-mcp-config", "--verbose"],
                format!(
                    "lead-h's args pass --strict-mcp-config, which its launch takes; {both}, \
                     and name the servers it may use in [lead] mcp_servers"
                ),
            ),
        ] {
            let setup = Setup::with_lead(PROMPT);
            let file = setup.root.join("config/herds/h.toml");
            let text = fs::read_to_string(&file).unwrap().replacen(
                "args = [\"--model\", \"opus\"]",
                &format!("args = [{herd_flag}]"),
                1,
            );
            fs::write(&file, text).unwrap();

            let err = dry_run(
                &herdr(),
                &MemLedger::default(),
                &setup.paths(),
                &request(&command_line),
                Some("w1"),
            )
            .unwrap_err();

            assert_eq!(format!("{err:#}"), format!("sandbox: {why}"));
        }
    }

    #[test]
    fn a_launch_flag_only_on_the_command_line_is_dropped_from_the_command_line() {
        let setup = Setup::with_lead(PROMPT);

        let err = dry_run(
            &herdr(),
            &MemLedger::default(),
            &setup.paths(),
            &request(&["--mcp-config", "mine.json"]),
            Some("w1"),
        )
        .unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "sandbox: lead-h's args pass --mcp-config, which its launch takes; drop it from \
             the command line, and name the servers it may use in [lead] mcp_servers"
        );
    }

    #[test]
    fn dry_run_refuses_a_disallowed_arg_under_require_and_warns_under_prefer() {
        let setup = Setup::with_lead(PROMPT);
        let err = dry_run(
            &herdr(),
            &MemLedger::default(),
            &setup.paths(),
            &request(&["--add-dir", "/srv"]),
            Some("w1"),
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").starts_with(
                "sandbox: lead-h can't run sandboxed: its args may loosen its sandbox or \
                 permissions: --add-dir /srv, from the command line;"
            ),
            "{err:#}"
        );

        let setup = Setup::with_lead("prompt = \"go\"\nsandbox = \"prefer\"");
        let plan = dry_run(
            &herdr(),
            &MemLedger::default(),
            &setup.paths(),
            &request(&["--add-dir", "/srv"]),
            Some("w1"),
        )
        .unwrap();
        assert!(
            plan.starts_with(
                "warning: lead-h starts with an arg that may loosen its sandbox or \
                 permissions: --add-dir /srv, from the command line\nname lead-h\n"
            ),
            "{plan}"
        );
        assert!(!setup.worktree().exists());
    }

    #[test]
    fn prefer_starts_a_lead_with_a_disallowed_arg_warning_of_it_in_its_mailbox() {
        let setup = Setup::with_lead("prompt = \"go\"\nsandbox = \"prefer\"");
        let herdr = herdr();

        let (out, code) = run(
            &herdr,
            &mut MemLedger::default(),
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&["--add-dir", "/srv"]),
            false,
            Some("w1"),
        )
        .unwrap();

        let warning = "lead-h starts with an arg that may loosen its sandbox or permissions: \
                       --add-dir /srv, from the command line";
        assert_eq!(code, 0);
        assert!(out.starts_with(&format!("warning: {warning}\n")), "{out}");
        let (mailbox, _) = FileMailboxes::at(&setup.root.join("state/reports"))
            .history("lead-h")
            .unwrap();
        assert!(
            mailbox.iter().any(|e| e.body
                == Body::Note {
                    text: warning.into()
                }),
            "{mailbox:?}"
        );
    }

    fn exposed(setup: &Setup) -> String {
        format!(
            "its worktree {} is inside {}, which Claude Code's sandbox opens to writes, so the \
             herd's other worktrees and main checkout there are writable; move herd h's repo \
             out of it",
            setup.worktree().display(),
            setup.root.display()
        )
    }

    #[test]
    fn require_refuses_a_lead_whose_worktree_is_inside_claudes_temp_dir() {
        let (setup, paths) = Setup::in_claude_temp_dir(PROMPT);
        let herdr = herdr();

        let err = lead(
            &herdr,
            &mut MemLedger::default(),
            &FileMailboxes::in_state(paths.state_dir()),
            &paths,
            &request(&[]),
            Some("w1"),
        )
        .unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            format!(
                "sandbox: lead-h can't run sandboxed: {}, or set [lead] sandbox = \"prefer\" \
                 in herd h to start it with them as warnings",
                exposed(&setup)
            )
        );
        assert!(herdr.tabs().is_empty());
        assert_left_nothing(&setup);
    }

    #[test]
    fn a_long_claude_temp_dir_also_judges_the_os_one_its_commands_get_and_pins_it() {
        let (setup, paths) = Setup::in_os_temp_dir_beside_a_long_claude_one(PROMPT);

        let err = lead(
            &herdr(),
            &mut MemLedger::default(),
            &FileMailboxes::in_state(paths.state_dir()),
            &paths,
            &request(&[]),
            Some("w1"),
        )
        .unwrap_err();

        assert!(format!("{err:#}").contains(&exposed(&setup)), "{err:#}");
        assert_left_nothing(&setup);

        let (setup, paths) =
            Setup::in_os_temp_dir_beside_a_long_claude_one("prompt = \"go\"\nsandbox = \"prefer\"");
        run(
            &herdr(),
            &mut MemLedger::default(),
            &FileMailboxes::in_state(paths.state_dir()),
            &paths,
            &request(&[]),
            false,
            Some("w1"),
        )
        .unwrap();
        let settings: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(setup.root.join("config/sandbox/lead-h.json")).unwrap(),
        )
        .unwrap();
        let os = setup.root.parent().unwrap();
        let long = os.with_file_name("a-claude-code-temp-dir-too-long-for-commands");
        assert_eq!(
            settings["env"],
            serde_json::json!({
                "CLAUDE_CODE_TMPDIR": long.display().to_string(),
                "TMPDIR": os.display().to_string(),
            })
        );
    }

    #[test]
    fn a_credentials_lead_inside_claudes_temp_dir_isnt_started_even_under_prefer() {
        let (setup, paths) = Setup::in_claude_temp_dir(&credentials("sandbox = \"prefer\""));
        origin_on_github(&setup, "https://github.com/acme/widgets.git");
        store_credentials(&setup, true, Some("github_pat_1\n"));
        let herdr = herdr();

        let err = lead(
            &herdr,
            &mut MemLedger::default(),
            &FileMailboxes::in_state(paths.state_dir()),
            &paths,
            &request(&[]),
            Some("w1"),
        )
        .unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            format!(
                "sandbox: lead-h can't start with merge_guard = \"credentials\": {}, or set \
                 [lead] merge_guard = \"hook\" in herd h",
                exposed(&setup)
            )
        );
        assert!(herdr.tabs().is_empty());
    }

    #[test]
    fn prefer_starts_a_lead_inside_claudes_temp_dir_warning_in_its_mailbox_and_pinning_the_dir() {
        let (setup, paths) = Setup::in_claude_temp_dir("prompt = \"go\"\nsandbox = \"prefer\"");
        let herdr = herdr();

        let (out, code) = run(
            &herdr,
            &mut MemLedger::default(),
            &FileMailboxes::in_state(paths.state_dir()),
            &paths,
            &request(&[]),
            false,
            Some("w1"),
        )
        .unwrap();

        let warning = format!(
            "lead-h's sandbox can't keep it out of herd h's other worktrees: its worktree {} is \
             inside {}, which Claude Code's sandbox opens to writes, so the herd's other \
             worktrees and main checkout there are writable; move the repo out of it",
            setup.worktree().display(),
            setup.root.display()
        );
        assert_eq!(code, 0);
        assert!(out.starts_with(&format!("warning: {warning}\n")), "{out}");
        let (mailbox, _) = FileMailboxes::at(&setup.root.join("state/reports"))
            .history("lead-h")
            .unwrap();
        assert!(
            mailbox.iter().any(|e| e.body
                == Body::Note {
                    text: warning.clone()
                }),
            "{mailbox:?}"
        );
        let settings: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(setup.root.join("config/sandbox/lead-h.json")).unwrap(),
        )
        .unwrap();
        let base = setup.root.parent().unwrap().display().to_string();
        assert_eq!(settings["env"]["CLAUDE_CODE_TMPDIR"], base.as_str());
    }

    #[test]
    fn a_credentials_lead_with_a_disallowed_arg_isnt_started_even_under_prefer() {
        let setup = Setup::with_lead(&credentials("sandbox = \"prefer\""));
        let herdr = herdr();

        let err = lead(
            &herdr,
            &mut MemLedger::default(),
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&["--dangerously-skip-permissions"]),
            Some("w1"),
        )
        .unwrap_err();

        assert!(
            format!("{err:#}").contains("--dangerously-skip-permissions, from the command line"),
            "{err:#}"
        );
        assert!(
            format!("{err:#}").contains("merge_guard = \"hook\""),
            "{err:#}"
        );
        assert!(herdr.tabs().is_empty());
    }

    #[test]
    fn a_lead_given_its_own_settings_is_refused_since_its_sandbox_takes_that_flag() {
        let setup = Setup::with_lead(PROMPT);
        let herdr = herdr();

        let err = lead(
            &herdr,
            &mut MemLedger::default(),
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&["--settings", "/mine.json"]),
            Some("w1"),
        )
        .unwrap_err();

        assert!(
            format!("{err:#}").starts_with(
                "sandbox: lead-h's args pass --settings, which its sandbox's settings file takes;"
            ),
            "{err:#}"
        );
        assert!(herdr.tabs().is_empty());
    }

    #[test]
    fn install_on_lets_the_lead_write_the_binary_and_run_the_installer_outside_the_sandbox() {
        let setup = Setup::with_lead("prompt = \"go\"\ninstall = true");
        let herdr = herdr();

        lead(
            &herdr,
            &mut MemLedger::default(),
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        )
        .unwrap();

        let (_, settings) = started_settings(&herdr);
        let sandbox = &settings["sandbox"];
        assert_eq!(
            sandbox["filesystem"]["allowWrite"][3],
            "/home/me/.local/bin"
        );
        assert_eq!(
            sandbox["excludedCommands"],
            serde_json::json!([
                "loopherd watch",
                "loopherd watch *",
                "scripts/install",
                "scripts/install *",
                "./scripts/install",
                "./scripts/install *",
                "loopherd update",
            ])
        );
        assert_eq!(
            settings["permissions"]["allow"][3], "Bash(scripts/install)",
            "an excluded command still goes through the permission flow"
        );
        assert_eq!(
            sandbox["filesystem"]["denyWrite"][1], "/home/me/.claude",
            "the file tools stay out of ~/.claude"
        );
    }

    /// A credentials `[lead]` with `lead` lines added, in a herd whose workers
    /// are required sandboxed.
    fn credentials(lead: &str) -> String {
        format!(
            "prompt = \"go\"\nmerge_guard = \"credentials\"\n{lead}\n[worker]\nsandbox = \"require\""
        )
    }

    /// Points origin at GitHub by name while git still fetches the local one.
    fn origin_on_github(setup: &Setup, url: &str) {
        let local = setup.root.join("origin.git").display().to_string();
        testing::git(&setup.repo, &["remote", "set-url", "origin", url]).unwrap();
        let rewrite = format!("url.{local}.insteadOf");
        testing::git(&setup.repo, &["config", &rewrite, url]).unwrap();
    }

    fn store_credentials(setup: &Setup, key: bool, token: Option<&str>) {
        let dir = setup.root.join("config/credentials");
        fs::create_dir_all(&dir).unwrap();
        if key {
            fs::write(dir.join("h.key"), "a private key\n").unwrap();
        }
        if let Some(token) = token {
            fs::write(dir.join("h.token"), token).unwrap();
        }
    }

    #[test]
    fn a_credentials_lead_gets_its_deploy_key_and_token_and_cant_read_the_humans() {
        let setup = Setup::with_lead(&credentials(""));
        origin_on_github(&setup, "https://github.com/acme/widgets.git");
        store_credentials(&setup, true, Some("github_pat_1\n"));
        let herdr = herdr();

        lead(
            &herdr,
            &mut MemLedger::default(),
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        )
        .unwrap();

        let (path, settings) = started_settings(&herdr);
        let fetch = "url.git@loopherd-h:acme/widgets.git.insteadOf";
        let push = "url.git@loopherd-h:acme/widgets.git.pushInsteadOf";
        assert_eq!(
            settings["env"],
            serde_json::json!({
                "GH_TOKEN": "github_pat_1",
                "SSH_AUTH_SOCK": "",
                "GITHUB_TOKEN": "",
                "GH_ENTERPRISE_TOKEN": "",
                "GITHUB_ENTERPRISE_TOKEN": "",
                "GITHUB_PERSONAL_ACCESS_TOKEN": "",
                "GITHUB_PAT": "",
                "GH_PAT": "",
                "GITHUB_API_TOKEN": "",
                "HOMEBREW_GITHUB_API_TOKEN": "",
                "GIT_CONFIG_COUNT": "5",
                "GIT_CONFIG_KEY_0": "credential.helper",
                "GIT_CONFIG_VALUE_0": "",
                "GIT_CONFIG_KEY_1": fetch,
                "GIT_CONFIG_VALUE_1": "https://github.com/acme/widgets.git",
                "GIT_CONFIG_KEY_2": push,
                "GIT_CONFIG_VALUE_2": "https://github.com/acme/widgets.git",
                "GIT_CONFIG_KEY_3": fetch,
                "GIT_CONFIG_VALUE_3": "git@github.com:acme/widgets.git",
                "GIT_CONFIG_KEY_4": push,
                "GIT_CONFIG_VALUE_4": "git@github.com:acme/widgets.git",
            })
        );
        let config = setup.root.join("config").display().to_string();
        let under = |path: &str| format!("{config}/{path}");
        assert_eq!(
            settings["sandbox"]["filesystem"]["allowRead"],
            serde_json::json!([
                "/home/me/.ssh/config",
                "/home/me/.ssh/known_hosts",
                under("herds"),
                under("config.toml"),
                under("trello.env"),
                under("ssh/config"),
                under("credentials/h.key"),
                under("broker"),
            ])
        );
        let deny_read = settings["sandbox"]["filesystem"]["denyRead"]
            .as_array()
            .unwrap();
        assert_eq!(
            deny_read[..12],
            serde_json::json!([
                "/home/me/.ssh",
                "/home/me/.netrc",
                "/home/me/.config/gh",
                "/home/me/.git-credentials",
                "/home/me/.config/git/credentials",
                "/home/me/.cache/git/credential",
                "/home/me/.claude.json",
                "/home/me/.docker/config.json",
                "/home/me/.npmrc",
                "/home/me/.config/github-copilot",
                "/home/me/.claude/backups",
                config,
            ])
            .as_array()
            .unwrap()[..]
        );
        let locks = setup.paths().locks_dir().display().to_string();
        let authority = setup.paths().config_dir().join("authority");
        assert_eq!(
            deny_read[deny_read.len() - 2..],
            serde_json::json!([locks, authority.display().to_string()])
                .as_array()
                .unwrap()[..]
        );
        let deny = settings["permissions"]["deny"].as_array().unwrap();
        let reads: Vec<&serde_json::Value> = deny
            .iter()
            .filter(|rule| rule.as_str().is_some_and(|r| r.starts_with("Read(")))
            .collect();
        assert_eq!(
            reads[0],
            &serde_json::json!(format!("Read(/{}/**)", authority.display()))
        );
        assert_eq!(
            reads[1..13],
            serde_json::json!([
                "Read(//home/me/.ssh/**)",
                "Read(//home/me/.netrc)",
                "Read(//home/me/.config/gh/**)",
                "Read(//home/me/.git-credentials)",
                "Read(//home/me/.config/git/credentials)",
                "Read(//home/me/.cache/git/credential/**)",
                "Read(//home/me/.claude.json)",
                "Read(//home/me/.docker/config.json)",
                "Read(//home/me/.npmrc)",
                "Read(//home/me/.config/github-copilot/**)",
                "Read(//home/me/.claude/backups/**)",
                format!("Read(/{config}/**)"),
            ])
            .as_array()
            .unwrap()
            .iter()
            .collect::<Vec<_>>()[..]
        );
        // The rest are this machine's drvfs mounts, each denied to both.
        assert_eq!(reads.len() - 12, deny_read.len() - 13, "{deny_read:?}");
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "the settings hold the token");
    }

    #[test]
    fn a_sandboxed_lead_cant_read_the_locks_its_broker_waits_on() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let herdr = herdr();

        lead(
            &herdr,
            &mut MemLedger::default(),
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        )
        .unwrap();

        let (_, settings) = started_settings(&herdr);
        let locks = setup.paths().locks_dir();
        let after_merge = locks.join("after-merge.lock");
        let denied: Vec<PathBuf> = settings["sandbox"]["filesystem"]["denyRead"]
            .as_array()
            .unwrap()
            .iter()
            .map(|path| PathBuf::from(path.as_str().unwrap()))
            .collect();
        assert!(
            denied.iter().any(|path| after_merge.starts_with(path)),
            "{denied:?}"
        );
        assert!(locks.is_dir(), "a missing dir isn't denied on Linux");
        let allowed = settings["sandbox"]["filesystem"]["allowRead"].to_string();
        assert!(!allowed.contains("locks"), "{allowed}");
    }

    #[test]
    fn a_hook_or_merging_lead_keeps_the_humans_credentials() {
        for lead_table in [
            "prompt = \"go\"",
            "prompt = \"go\"\nmerge = true\nmerge_guard = \"credentials\"",
        ] {
            let setup = Setup::with_lead(lead_table);
            let herdr = herdr();

            lead(
                &herdr,
                &mut MemLedger::default(),
                &FileMailboxes::in_state(setup.paths().state_dir()),
                &setup.paths(),
                &request(&[]),
                Some("w1"),
            )
            .unwrap();

            let (_, settings) = started_settings(&herdr);
            assert_eq!(settings.get("env"), None, "{lead_table}");
            let locks = setup.paths().locks_dir().display().to_string();
            let authority = setup.paths().config_dir().join("authority");
            assert_eq!(
                settings["sandbox"]["filesystem"]["denyRead"],
                serde_json::json!([locks, authority.display().to_string()]),
                "{lead_table}"
            );
            let reads: Vec<String> = settings["permissions"]["deny"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|rule| rule.as_str().filter(|r| r.starts_with("Read(")))
                .map(str::to_string)
                .collect();
            let authority = format!("Read(/{}/**)", authority.display());
            assert_eq!(reads, [authority], "{lead_table}");
        }
    }

    #[test]
    fn a_credentials_lead_without_its_key_or_token_isnt_started_and_is_told_the_fix() {
        let config = |setup: &Setup, file: &str| {
            setup
                .root
                .join("config/credentials")
                .join(file)
                .display()
                .to_string()
        };
        let no_key = Setup::with_lead(&credentials(""));
        store_credentials(&no_key, false, Some("github_pat_1"));
        let no_token = Setup::with_lead(&credentials(""));
        store_credentials(&no_token, true, None);
        let empty_token = Setup::with_lead(&credentials(""));
        store_credentials(&empty_token, true, Some("\n"));
        let cases = [
            (
                &no_key,
                format!(
                    "sandbox: lead-h can't start with merge_guard = \"credentials\": no deploy \
                     key at {}; run loopherd merge-guard h",
                    config(&no_key, "h.key")
                ),
            ),
            (
                &no_token,
                format!(
                    "sandbox: lead-h can't start with merge_guard = \"credentials\": no token \
                     at {}; run loopherd merge-guard h for how to create and store it",
                    config(&no_token, "h.token")
                ),
            ),
            (
                &empty_token,
                format!(
                    "sandbox: lead-h can't start with merge_guard = \"credentials\": no token \
                     at {}; run loopherd merge-guard h for how to create and store it",
                    config(&empty_token, "h.token")
                ),
            ),
        ];
        for (setup, refusal) in cases {
            origin_on_github(setup, "https://github.com/acme/widgets.git");
            let herdr = herdr();

            let err = lead(
                &herdr,
                &mut MemLedger::default(),
                &FileMailboxes::in_state(setup.paths().state_dir()),
                &setup.paths(),
                &request(&[]),
                Some("w1"),
            )
            .unwrap_err();

            assert_eq!(format!("{err:#}"), refusal);
            assert!(herdr.tabs().is_empty());
            assert_left_nothing(setup);
        }
    }

    #[test]
    fn a_credentials_lead_isnt_started_without_its_sandbox_even_under_prefer() {
        let setup = Setup::with_lead(&credentials("sandbox = \"prefer\""));
        origin_on_github(&setup, "https://github.com/acme/widgets.git");
        store_credentials(&setup, true, Some("github_pat_1"));
        let herdr = herdr();
        let req = LeadRequest {
            sandbox: |_| {
                Err(Unavailable {
                    why: "bubblewrap not installed".into(),
                    fix: "install bubblewrap".into(),
                })
            },
            ..request(&[])
        };

        let err = lead(
            &herdr,
            &mut MemLedger::default(),
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &req,
            Some("w1"),
        )
        .unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "sandbox: lead-h can't start with merge_guard = \"credentials\": its sandbox \
             can't start (bubblewrap not installed), and without it the lead could read your \
             GitHub credentials; install bubblewrap, or set [lead] merge_guard = \"hook\" in \
             herd h"
        );
        assert!(herdr.tabs().is_empty());
    }

    #[test]
    fn a_credentials_lead_that_may_install_isnt_started() {
        let setup = Setup::with_lead(&credentials("install = true"));
        origin_on_github(&setup, "https://github.com/acme/widgets.git");
        store_credentials(&setup, true, Some("github_pat_1"));
        let herdr = herdr();

        let err = lead(
            &herdr,
            &mut MemLedger::default(),
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        )
        .unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "sandbox: lead-h can't start with merge_guard = \"credentials\": install = true \
             runs scripts/install outside the sandbox, from a worktree the lead can edit; set \
             [lead] install = false, or merge_guard = \"hook\", in herd h"
        );
        assert!(herdr.tabs().is_empty());
        assert_left_nothing(&setup);
    }

    #[test]
    fn a_credentials_lead_with_every_unix_socket_open_isnt_started_under_either_mode() {
        for mode in ["require", "prefer"] {
            let setup = Setup::with_lead(&credentials(&format!(
                "sandbox = \"{mode}\"\nunix_sockets = \"all\""
            )));
            origin_on_github(&setup, "https://github.com/acme/widgets.git");
            store_credentials(&setup, true, Some("github_pat_1"));
            let herdr = herdr();

            let err = lead(
                &herdr,
                &mut MemLedger::default(),
                &FileMailboxes::in_state(setup.paths().state_dir()),
                &setup.paths(),
                &request(&[]),
                Some("w1"),
            )
            .unwrap_err();

            assert_eq!(
                format!("{err:#}"),
                "sandbox: lead-h can't start with merge_guard = \"credentials\": \
                 unix_sockets = \"all\" opens your ssh agent, Git Credential Manager through \
                 WSL2 interop and the Secret Service keyring to it, each of which acts as you; \
                 run loopherd herd unset h lead.unix_sockets, or loopherd herd set h \
                 lead.merge_guard '\"hook\"'",
                "{mode}"
            );
            assert!(herdr.tabs().is_empty(), "{mode}");
            assert_left_nothing(&setup);
        }
    }

    #[test]
    fn a_credentials_lead_may_have_weaker_network_isolation_with_its_warning() {
        let setup = Setup::with_lead(&credentials("weaker_network_isolation = true"));
        origin_on_github(&setup, "https://github.com/acme/widgets.git");
        store_credentials(&setup, true, Some("github_pat_1"));
        let herdr = herdr();

        let (_, _, warnings) = lead(
            &herdr,
            &mut MemLedger::default(),
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        )
        .unwrap();

        let (_, settings) = started_settings(&herdr);
        assert_eq!(settings["sandbox"]["enableWeakerNetworkIsolation"], true);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("weaker_network_isolation = true"),
            "{warnings:?}"
        );
    }

    #[test]
    fn a_credentials_lead_whose_workers_sandbox_isnt_required_isnt_started_under_either_mode() {
        for worker in [
            "",
            "[worker]\nsandbox = \"off\"",
            "[worker]\nsandbox = \"prefer\"",
        ] {
            for mode in ["require", "prefer"] {
                let setup = Setup::with_lead(&format!(
                    "prompt = \"go\"\nmerge_guard = \"credentials\"\nsandbox = \"{mode}\"\n{worker}"
                ));
                origin_on_github(&setup, "https://github.com/acme/widgets.git");
                store_credentials(&setup, true, Some("github_pat_1"));
                let herdr = herdr();

                let err = lead(
                    &herdr,
                    &mut MemLedger::default(),
                    &FileMailboxes::in_state(setup.paths().state_dir()),
                    &setup.paths(),
                    &request(&[]),
                    Some("w1"),
                )
                .unwrap_err();

                let shown = if worker.contains("prefer") {
                    "prefer"
                } else {
                    "off"
                };
                assert_eq!(
                    format!("{err:#}"),
                    format!(
                        "sandbox: lead-h can't start with merge_guard = \"credentials\": its \
                         workers must run sandboxed, or it could have one merge or force-push as \
                         you, and [worker] sandbox is \"{shown}\", not \"require\"; run loopherd \
                         herd set h worker.sandbox '\"require\"', or loopherd herd set h \
                         lead.merge_guard '\"hook\"'"
                    ),
                    "{worker} {mode}"
                );
                assert!(herdr.tabs().is_empty(), "{worker} {mode}");
                assert_left_nothing(&setup);
            }
        }
    }

    #[test]
    fn a_credentials_lead_whose_workers_sandbox_is_required_starts_unwarned() {
        let setup = Setup::with_lead(&credentials(""));
        origin_on_github(&setup, "https://github.com/acme/widgets.git");
        store_credentials(&setup, true, Some("github_pat_1"));
        let herdr = herdr();

        let (_, _, warnings) = lead(
            &herdr,
            &mut MemLedger::default(),
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        )
        .unwrap();

        assert_eq!(warnings, Vec::<String>::new());
    }

    #[test]
    fn require_refuses_a_lead_whose_sandbox_cant_start_and_says_why() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let herdr = herdr();
        let req = LeadRequest {
            sandbox: |_| {
                Err(Unavailable {
                    why: "bubblewrap not installed".into(),
                    fix: "install bubblewrap".into(),
                })
            },
            ..request(&[])
        };

        let err = lead(
            &herdr,
            &mut MemLedger::default(),
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &req,
            Some("w1"),
        )
        .unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "sandbox: lead-h can't run sandboxed: its sandbox can't start: bubblewrap not \
             installed; install bubblewrap, or set [lead] sandbox = \"prefer\" in herd h \
             to run it guarded by its tool hook alone"
        );
        assert!(herdr.tabs().is_empty());
    }

    /// `setup`'s paths with a home whose `~/.claude/settings.json` is `settings`.
    fn home_with_settings(setup: &Setup, settings: &str) -> Paths {
        let home = setup.root.join("home");
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::write(home.join(".claude/settings.json"), settings).unwrap();
        Paths {
            home,
            ..setup.paths()
        }
    }

    #[test]
    fn require_refuses_a_lead_whose_user_settings_loosen_its_sandbox_naming_each_key() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let herdr = herdr();
        let paths = home_with_settings(
            &setup,
            r#"{"sandbox": {"excludedCommands": ["docker *"],
                "filesystem": {"allowWrite": ["/srv", "~/notes"], "disabled": true}}}"#,
        );

        let err = lead(
            &herdr,
            &mut MemLedger::default(),
            &FileMailboxes::in_state(paths.state_dir()),
            &paths,
            &request(&[]),
            Some("w1"),
        )
        .unwrap_err();

        let file = setup.root.join("home/.claude/settings.json");
        let file = file.display();
        assert_eq!(
            format!("{err:#}"),
            format!(
                "sandbox: lead-h can't run sandboxed: your Claude settings loosen its sandbox: \
                 {file}: sandbox.excludedCommands runs \"docker *\" outside it; \
                 {file}: sandbox.filesystem.allowWrite opens /srv to writes; \
                 {file}: sandbox.filesystem.allowWrite opens ~/notes to writes; \
                 {file}: sandbox.filesystem.disabled turns its filesystem rules off; \
                 remove those, or set [lead] sandbox = \"prefer\" in herd h to start it with \
                 them as warnings"
            )
        );
        assert!(herdr.tabs().is_empty());
        assert_left_nothing(&setup);
    }

    #[test]
    fn require_refuses_a_lead_whose_claude_config_dirs_settings_loosen_its_sandbox() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let config_dir = setup.root.join("cfg");
        fs::create_dir_all(&config_dir).unwrap();
        let file = config_dir.join("settings.json");
        fs::write(&file, r#"{"sandbox": {"excludedCommands": ["docker *"]}}"#).unwrap();
        let paths = Paths {
            claude_config_dir: Some(config_dir),
            ..home_with_settings(&setup, "{}")
        };

        let err = lead(
            &herdr(),
            &mut MemLedger::default(),
            &FileMailboxes::in_state(paths.state_dir()),
            &paths,
            &request(&[]),
            Some("w1"),
        )
        .unwrap_err();

        let shown = format!("{err:#}");
        assert!(
            shown.contains(&format!(
                "{}: sandbox.excludedCommands runs \"docker *\" outside it",
                file.display()
            )),
            "{shown}"
        );
    }

    #[test]
    fn prefer_starts_a_lead_in_its_loosened_sandbox_warning_of_each_key() {
        let setup = Setup::with_lead("prompt = \"go\"\nsandbox = \"prefer\"");
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        let paths =
            home_with_settings(&setup, r#"{"sandbox": {"excludedCommands": ["docker *"]}}"#);

        let (out, code) = run(
            &herdr,
            &mut ledger,
            &FileMailboxes::in_state(paths.state_dir()),
            &paths,
            &request(&[]),
            false,
            Some("w1"),
        )
        .unwrap();

        let file = setup.root.join("home/.claude/settings.json");
        let warning = format!(
            "lead-h's sandbox is loosened by {}: sandbox.excludedCommands runs \"docker *\" \
             outside it",
            file.display()
        );
        assert_eq!(code, 0);
        assert!(out.starts_with(&format!("warning: {warning}\n")), "{out}");
        assert!(herdr.started()[0].args.contains(&"--settings".to_string()));
        assert_eq!(ledger.0["lead-h"].unsandboxed, None);
        let (mailbox, _) = FileMailboxes::at(&setup.root.join("state/reports"))
            .history("lead-h")
            .unwrap();
        assert!(
            mailbox.iter().any(|e| e.body
                == Body::Note {
                    text: warning.clone()
                }),
            "{mailbox:?}"
        );
    }

    #[test]
    fn a_user_allow_read_that_may_reach_the_locks_counts_and_an_ancestor_relative_or_elsewhere_doesnt()
     {
        let setup = Setup::with_lead("prompt = \"go\"");
        let state = setup.root.join("state");
        let locks = state.join("locks/after-merge.lock");
        let climbs = state.join("x/../locks");
        // Relative to ~/.claude, which is <root>/home/.claude here.
        let climbs_from_claude = "../../state/locks";
        let paths = home_with_settings(
            &setup,
            &format!(
                r#"{{"sandbox": {{"filesystem": {{"allowRead":
                    ["/srv", {state:?}, "notes", {locks:?}, {climbs:?},
                    {climbs_from_claude:?}]}}}}}}"#
            ),
        );

        let started = lead(
            &herdr(),
            &mut MemLedger::default(),
            &FileMailboxes::in_state(paths.state_dir()),
            &paths,
            &request(&[]),
            Some("w1"),
        );

        let refused = format!("{:#}", started.unwrap_err());
        let opens = |path: &str| format!("allowRead opens {path} to reads");
        assert!(
            refused.contains(&opens(&locks.display().to_string())),
            "{refused}"
        );
        assert!(
            refused.contains(&opens(&climbs.display().to_string())),
            "{refused}"
        );
        assert!(refused.contains(&opens(climbs_from_claude)), "{refused}");
        assert!(
            !refused.contains(&opens(&state.display().to_string())),
            "{refused}"
        );
        assert!(!refused.contains(&opens("notes")), "{refused}");
        assert!(!refused.contains("/srv"), "{refused}");
    }

    #[test]
    fn user_settings_that_the_leads_own_settings_already_set_dont_count() {
        let setup = Setup::with_lead("prompt = \"go\"\ninstall = true");
        let worktree = setup.worktree();
        let paths = home_with_settings(
            &setup,
            &format!(
                r#"{{"sandbox": {{"enabled": false, "allowUnsandboxedCommands": true,
                    "excludedCommands": ["scripts/install *"],
                    "enableWeakerNestedSandbox": false,
                    "filesystem": {{"allowWrite": [{worktree:?}], "allowRead": ["/srv"]}}}},
                    "permissions": {{"allow": ["Bash(*)", "Read(//srv/**)"]}}}}"#
            ),
        );

        let started = lead(
            &herdr(),
            &mut MemLedger::default(),
            &FileMailboxes::in_state(paths.state_dir()),
            &paths,
            &request(&[]),
            Some("w1"),
        );

        assert!(
            started.as_ref().is_ok_and(|(_, _, w)| w.is_empty()),
            "{started:?}"
        );
    }

    #[test]
    fn a_humans_own_weaker_network_isolation_counts_only_while_the_herds_is_off() {
        let start = |lines: &str| {
            let setup = Setup::with_lead(&format!("prompt = \"go\"\n{lines}"));
            let paths = home_with_settings(
                &setup,
                r#"{"sandbox": {"enableWeakerNetworkIsolation": true}}"#,
            );
            lead(
                &herdr(),
                &mut MemLedger::default(),
                &FileMailboxes::in_state(paths.state_dir()),
                &paths,
                &request(&[]),
                Some("w1"),
            )
            .map(|(_, _, warnings)| warnings)
        };
        let finding = "sandbox.enableWeakerNetworkIsolation weakens it";

        let refused = format!("{:#}", start("").unwrap_err());
        assert!(refused.contains(finding), "{refused}");
        let warned = start("sandbox = \"prefer\"").unwrap();
        assert_eq!(warned.len(), 1, "{warned:?}");
        assert!(warned[0].contains(finding), "{warned:?}");

        let opened = start("weaker_network_isolation = true").unwrap();
        assert_eq!(opened.len(), 1, "{opened:?}");
        assert!(!opened[0].contains(finding), "{opened:?}");
    }

    #[test]
    fn user_permissions_that_open_writes_count_even_beneath_what_the_lead_may_write() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let beneath = setup.worktree().join("link").display().to_string();
        let paths = home_with_settings(
            &setup,
            &format!(
                r#"{{"sandbox": {{"filesystem": {{"allowWrite": [{beneath:?}]}}}},
                    "permissions": {{"additionalDirectories": ["~/notes"],
                    "allow": ["Edit(//srv/**)", "Edit"]}}}}"#
            ),
        );

        let err = lead(
            &herdr(),
            &mut MemLedger::default(),
            &FileMailboxes::in_state(paths.state_dir()),
            &paths,
            &request(&[]),
            Some("w1"),
        )
        .unwrap_err();

        let file = setup.root.join("home/.claude/settings.json");
        let file = file.display();
        assert_eq!(
            format!("{err:#}"),
            format!(
                "sandbox: lead-h can't run sandboxed: your Claude settings loosen its sandbox: \
                 {file}: sandbox.filesystem.allowWrite opens {beneath} to writes; \
                 {file}: permissions.additionalDirectories opens ~/notes to writes; \
                 {file}: permissions.allow opens Edit(//srv/**) to writes; \
                 {file}: permissions.allow opens Edit to writes; \
                 remove those, or set [lead] sandbox = \"prefer\" in herd h to start it with \
                 them as warnings"
            )
        );
    }

    #[test]
    fn a_credentials_lead_whose_user_settings_loosen_its_sandbox_isnt_started_even_under_prefer() {
        let setup = Setup::with_lead(&credentials("sandbox = \"prefer\""));
        origin_on_github(&setup, "https://github.com/acme/widgets.git");
        store_credentials(&setup, true, Some("github_pat_1"));
        let paths =
            home_with_settings(&setup, r#"{"sandbox": {"excludedCommands": ["docker *"]}}"#);

        let err = lead(
            &herdr(),
            &mut MemLedger::default(),
            &FileMailboxes::in_state(paths.state_dir()),
            &paths,
            &request(&[]),
            Some("w1"),
        )
        .unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            format!(
                "sandbox: lead-h can't start with merge_guard = \"credentials\": your Claude \
                 settings loosen its sandbox: {}: sandbox.excludedCommands runs \"docker *\" \
                 outside it; remove those, or set [lead] merge_guard = \"hook\" in herd h",
                setup.root.join("home/.claude/settings.json").display()
            )
        );
    }

    #[test]
    fn unparseable_user_settings_count_as_a_loosening() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let paths = home_with_settings(&setup, "{ not json");

        let err = lead(
            &herdr(),
            &mut MemLedger::default(),
            &FileMailboxes::in_state(paths.state_dir()),
            &paths,
            &request(&[]),
            Some("w1"),
        )
        .unwrap_err();

        let file = setup.root.join("home/.claude/settings.json");
        let shown = format!("{err:#}");
        assert!(
            shown.contains(&format!("{}: can't parse it: ", file.display())),
            "{shown}"
        );
    }

    #[test]
    fn unreadable_user_settings_count_as_a_loosening() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let paths = Paths {
            home: setup.root.join("home"),
            ..setup.paths()
        };
        let file = setup.root.join("home/.claude/settings.json");
        fs::create_dir_all(&file).unwrap();

        let err = lead(
            &herdr(),
            &mut MemLedger::default(),
            &FileMailboxes::in_state(paths.state_dir()),
            &paths,
            &request(&[]),
            Some("w1"),
        )
        .unwrap_err();

        let shown = format!("{err:#}");
        assert!(
            shown.contains(&format!("{}: can't read it: ", file.display())),
            "{shown}"
        );
    }

    #[test]
    fn user_rules_that_write_anywhere_a_bypass_default_and_network_keys_count() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let paths = home_with_settings(
            &setup,
            r#"{"permissions": {"allow": ["Write", "NotebookEdit(//srv/**)", "MultiEdit(*)",
                "Read(//srv/**)", "Edit(//**)", "Edit(//*)", "Edit(~/notes/*.md)"],
                "defaultMode": "bypassPermissions"},
                "sandbox": {"network": {"httpProxyPort": 8080, "socksProxyPort": 1080,
                "allowLocalBinding": true, "allowMachLookup": ["com.apple.x"],
                "allowUnixSockets": ["/var/run/docker.sock"]}}}"#,
        );

        let err = lead(
            &herdr(),
            &mut MemLedger::default(),
            &FileMailboxes::in_state(paths.state_dir()),
            &paths,
            &request(&[]),
            Some("w1"),
        )
        .unwrap_err();

        let file = setup.root.join("home/.claude/settings.json");
        let file = file.display();
        assert_eq!(
            format!("{err:#}"),
            format!(
                "sandbox: lead-h can't run sandboxed: your Claude settings loosen its sandbox: \
                 {file}: sandbox.network.httpProxyPort hands its network to your proxy, past \
                 its own checks on local addresses; \
                 {file}: sandbox.network.socksProxyPort hands its network to your proxy, past \
                 its own checks on local addresses; \
                 {file}: sandbox.network.allowLocalBinding lets it bind local ports on macOS; \
                 {file}: sandbox.network.allowMachLookup opens macOS services to it; \
                 {file}: sandbox.network.allowUnixSockets reopens those socket paths on \
                 macOS; \
                 {file}: permissions.allow opens Write to writes; \
                 {file}: permissions.allow opens MultiEdit(*) to writes; \
                 {file}: permissions.allow opens Edit(//**) to writes; \
                 {file}: permissions.allow opens Edit(//*) to writes; \
                 {file}: permissions.allow opens Edit(~/notes/*.md) to writes; \
                 {file}: permissions.defaultMode bypassPermissions lets its file tools write \
                 anywhere; \
                 remove those, or set [lead] sandbox = \"prefer\" in herd h to start it with \
                 them as warnings"
            )
        );
    }

    #[test]
    fn project_rules_that_reach_past_a_new_lead_worktree_count_and_its_worktree_is_removed() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let seed = setup.root.join("seed");
        fs::create_dir_all(seed.join(".claude")).unwrap();
        fs::write(
            seed.join(".claude/settings.json"),
            r#"{"permissions": {"additionalDirectories": ["~/.local/bin"],
                "allow": ["Edit(/src/**)", "Edit(/)", "Edit(src/**/*.rs)", "Edit(//**)",
                "Edit(/../x/**)", "Write(//srv/**)"]},
                "sandbox": {"excludedCommands": ["docker *"]}}"#,
        )
        .unwrap();
        testing::git_in(&seed, &["add", ".claude"]);
        testing::commit(&seed, "project settings");
        let origin = setup.root.join("origin.git");
        testing::git_in(
            &seed,
            &["push", "--quiet", origin.to_str().unwrap(), "main"],
        );
        let herdr = herdr();

        let err = lead(
            &herdr,
            &mut MemLedger::default(),
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        )
        .unwrap_err();

        let file = setup.worktree().join(".claude/settings.json");
        let file = file.display();
        assert_eq!(
            format!("{err:#}"),
            format!(
                "sandbox: lead-h can't run sandboxed: your Claude settings loosen its sandbox: \
                 {file}: permissions.additionalDirectories opens ~/.local/bin to writes; \
                 {file}: permissions.allow opens Edit(//**) to writes; \
                 {file}: permissions.allow opens Edit(/../x/**) to writes; \
                 remove those, or set [lead] sandbox = \"prefer\" in herd h to start it with \
                 them as warnings"
            )
        );
        assert!(herdr.tabs().is_empty());
        assert!(
            !setup.worktree().exists(),
            "a refused lead's new worktree is removed"
        );
    }

    #[test]
    fn the_local_settings_in_a_kept_lead_worktree_count_for_their_permissions() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let worktree = ensure_detached_clone(&setup.repo, "lead-h").unwrap();
        fs::create_dir_all(worktree.join(".claude")).unwrap();
        let file = worktree.join(".claude/settings.local.json");
        fs::write(&file, r#"{"permissions": {"allow": ["Edit(//*)"]}}"#).unwrap();

        let err = lead(
            &herdr(),
            &mut MemLedger::default(),
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        )
        .unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            format!(
                "sandbox: lead-h can't run sandboxed: your Claude settings loosen its sandbox: \
                 {}: permissions.allow opens Edit(//*) to writes; remove those, or set \
                 [lead] sandbox = \"prefer\" in herd h to start it with them as warnings",
                file.display()
            )
        );
        assert!(file.exists(), "a kept worktree stays");
    }

    #[test]
    fn the_main_checkouts_local_settings_dont_count_for_a_lead_in_a_clone() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let file = setup.repo.join(".claude/settings.local.json");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, r#"{"permissions": {"allow": ["Write"]}}"#).unwrap();

        let before = sandbox::loosened(&setup.paths(), "lead-h", "h").unwrap();
        lead(
            &herdr(),
            &mut MemLedger::default(),
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        )
        .unwrap();

        assert_eq!(before, Vec::<String>::new());
        assert_eq!(
            sandbox::loosened(&setup.paths(), "lead-h", "h").unwrap(),
            Vec::<String>::new()
        );
    }

    #[test]
    fn the_main_checkouts_local_settings_count_for_a_lead_in_a_linked_worktree() {
        let setup = Setup::with_lead("prompt = \"go\"");
        ensure_detached_worktree(&setup.repo, "lead-h").unwrap();
        let file = setup.repo.join(".claude/settings.local.json");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, r#"{"permissions": {"allow": ["Write"]}}"#).unwrap();

        assert_eq!(
            sandbox::loosened(&setup.paths(), "lead-h", "h").unwrap(),
            [format!(
                "{}: permissions.allow opens Write to writes",
                file.display()
            )]
        );
    }

    #[test]
    fn empty_placeholder_settings_in_a_kept_lead_worktree_count_as_none() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let worktree = ensure_detached_clone(&setup.repo, "lead-h").unwrap();
        fs::create_dir_all(worktree.join(".claude")).unwrap();
        for name in ["settings.json", "settings.local.json"] {
            fs::write(worktree.join(".claude").join(name), "").unwrap();
        }

        lead(
            &herdr(),
            &mut MemLedger::default(),
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        )
        .unwrap();
    }

    #[test]
    fn malformed_settings_in_a_kept_lead_worktree_still_refuse_under_require() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let worktree = ensure_detached_clone(&setup.repo, "lead-h").unwrap();
        fs::create_dir_all(worktree.join(".claude")).unwrap();
        let file = worktree.join(".claude/settings.json");
        fs::write(&file, "{ not json").unwrap();

        let err = lead(
            &herdr(),
            &mut MemLedger::default(),
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        )
        .unwrap_err();

        let shown = format!("{err:#}");
        assert!(
            shown.contains(&format!("{}: can't parse it: ", file.display())),
            "{shown}"
        );
    }

    #[test]
    fn prefer_starts_a_lead_whose_sandbox_cant_start_with_a_warning_in_its_mailbox() {
        let setup = Setup::with_lead("prompt = \"go\"\nsandbox = \"prefer\"");
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        let req = LeadRequest {
            sandbox: |_| {
                Err(Unavailable {
                    why: "bubblewrap not installed".into(),
                    fix: "install bubblewrap".into(),
                })
            },
            ..request(&[])
        };

        let (out, code) = run(
            &herdr,
            &mut ledger,
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &req,
            false,
            Some("w1"),
        )
        .unwrap();

        let warning = "lead-h runs without its sandbox (bubblewrap not installed), \
                       guarded by its tool hook alone";
        assert_eq!(code, 0);
        assert!(out.starts_with(&format!("warning: {warning}\n")), "{out}");
        assert!(!herdr.started()[0].args.contains(&"--settings".to_string()));
        assert_eq!(
            ledger.0["lead-h"].unsandboxed.as_deref(),
            Some("bubblewrap not installed")
        );
        let (mailbox, _) = FileMailboxes::at(&setup.root.join("state/reports"))
            .history("lead-h")
            .unwrap();
        assert!(
            mailbox.iter().any(|e| e.body
                == Body::Note {
                    text: warning.into()
                }),
            "{mailbox:?}"
        );
    }

    fn on_windows(setup: &Setup) -> Paths {
        Paths {
            native_windows: true,
            ..setup.paths()
        }
    }

    /// A request whose probe fails the test: native Windows has no sandbox to probe.
    fn unprobed() -> LeadRequest {
        LeadRequest {
            sandbox: |_| panic!("the sandbox was probed"),
            broker: |paths, lead| {
                let dir = paths.state_dir();
                fs::create_dir_all(dir)?;
                fs::write(dir.join("broker-started"), lead)?;
                Ok(true)
            },
            ..request(&[])
        }
    }

    fn lead_on_windows(setup: &Setup, herdr: &FakeHerdr, ledger: &mut MemLedger) -> Result<String> {
        let paths = on_windows(setup);
        let mailboxes = FileMailboxes::in_state(paths.state_dir());
        let (out, code) = run(
            herdr,
            ledger,
            &mailboxes,
            &paths,
            &unprobed(),
            false,
            Some("w1"),
        )?;
        assert_eq!(code, 0, "{out}");
        Ok(out)
    }

    #[test]
    fn on_windows_prefer_starts_a_hook_only_lead_with_its_settings_and_broker() {
        let setup = Setup::with_lead("prompt = \"go\"\nsandbox = \"prefer\"");
        let herdr = herdr();
        let mut ledger = MemLedger::default();

        let out = lead_on_windows(&setup, &herdr, &mut ledger).unwrap();

        let why = "Claude Code has no sandbox on native Windows";
        let warning =
            format!("lead-h runs without its sandbox ({why}), guarded by its tool hook alone");
        assert!(out.starts_with(&format!("warning: {warning}\n")), "{out}");
        let sandbox = setup.root.join("config/sandbox");
        assert!(sandbox.join("lead-h.lead.json").is_file());
        let settings = sandbox.join("lead-h.json");
        let args = &herdr.started()[0].args;
        let at = args
            .iter()
            .position(|a| a == "--settings")
            .expect("--settings passed");
        assert_eq!(args[at + 1], settings.display().to_string());
        assert_eq!(ledger.0["lead-h"].unsandboxed.as_deref(), Some(why));
        assert_eq!(ledger.0["lead-h"].sockets_unblocked, None);
        let (mailbox, _) = FileMailboxes::at(&setup.root.join("state/reports"))
            .history("lead-h")
            .unwrap();
        assert!(
            mailbox.iter().any(|e| e.body
                == Body::Note {
                    text: warning.clone()
                }),
            "{mailbox:?}"
        );
        assert_eq!(
            fs::read_to_string(setup.root.join("state/broker-started")).unwrap(),
            "lead-h"
        );
    }

    #[test]
    fn a_windows_lead_s_settings_deny_powershell_and_carry_no_sandbox_block() {
        let setup = Setup::with_lead("prompt = \"go\"\nsandbox = \"prefer\"");

        lead_on_windows(&setup, &herdr(), &mut MemLedger::default()).unwrap();

        let text = fs::read_to_string(setup.root.join("config/sandbox/lead-h.json")).unwrap();
        let settings: serde_json::Value = serde_json::from_str(&text).unwrap();
        // Claude Code exits at start on native Windows with failIfUnavailable on.
        assert_eq!(settings.get("sandbox"), None, "{settings}");
        let deny = settings["permissions"]["deny"].as_array().unwrap();
        assert!(deny.contains(&serde_json::json!("PowerShell")), "{deny:?}");
        assert_eq!(settings["permissions"]["denyInsteadOfPrompting"], true);
    }

    #[test]
    fn a_windows_lead_s_settings_pin_no_sandbox_temp_dirs() {
        let (setup, paths) = Setup::in_claude_temp_dir("prompt = \"go\"\nsandbox = \"prefer\"");
        let paths = Paths {
            native_windows: true,
            ..paths
        };

        run(
            &herdr(),
            &mut MemLedger::default(),
            &FileMailboxes::in_state(paths.state_dir()),
            &paths,
            &unprobed(),
            false,
            Some("w1"),
        )
        .unwrap();

        let text = fs::read_to_string(setup.root.join("config/sandbox/lead-h.json")).unwrap();
        let settings: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(settings.get("env"), None, "{settings}");
    }

    #[test]
    fn a_unix_lead_s_settings_leave_powershell_alone() {
        let setup = Setup::with_lead("prompt = \"go\"");

        run(
            &herdr(),
            &mut MemLedger::default(),
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            false,
            Some("w1"),
        )
        .unwrap();

        let text = fs::read_to_string(setup.root.join("config/sandbox/lead-h.json")).unwrap();
        assert!(!text.contains("PowerShell"), "{text}");
    }

    #[test]
    fn on_windows_require_refuses_a_lead_naming_wsl2_and_prefer() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let herdr = herdr();

        let result = lead_on_windows(&setup, &herdr, &mut MemLedger::default());

        let err = format!("{:#}", result.unwrap_err());
        assert!(err.contains("WSL2"), "{err}");
        assert!(
            err.contains("loopherd herd set h lead.sandbox '\"prefer\"'"),
            "{err}"
        );
        assert!(herdr.started().is_empty());
        assert_left_nothing(&setup);
    }

    #[test]
    fn on_windows_install_true_refuses_a_lead_naming_the_source_install() {
        let setup = Setup::with_lead("prompt = \"go\"\nsandbox = \"prefer\"\ninstall = true");
        let herdr = herdr();

        let result = lead_on_windows(&setup, &herdr, &mut MemLedger::default());

        let err = format!("{:#}", result.unwrap_err());
        assert!(err.contains("source install"), "{err}");
        assert!(
            err.contains("loopherd herd set h lead.install false"),
            "{err}"
        );
        assert!(herdr.started().is_empty());
        assert_left_nothing(&setup);
    }

    #[test]
    fn on_windows_a_credentials_lead_refuses_naming_the_hook_guard() {
        let setup = Setup::with_lead(&credentials("sandbox = \"prefer\""));
        origin_on_github(&setup, "git@github.com:me/repo.git");
        store_credentials(&setup, true, Some("a token"));
        let herdr = herdr();

        let result = lead_on_windows(&setup, &herdr, &mut MemLedger::default());

        let err = format!("{:#}", result.unwrap_err());
        assert!(err.contains("GitHub credentials"), "{err}");
        assert!(
            err.contains("loopherd herd set h lead.merge_guard '\"hook\"'"),
            "{err}"
        );
        assert!(herdr.started().is_empty());
        assert!(!setup.root.join("config/sandbox/lead-h.json").exists());
    }

    #[test]
    fn on_windows_unix_sockets_are_ignored() {
        let setup =
            Setup::with_lead("prompt = \"go\"\nsandbox = \"prefer\"\nunix_sockets = \"all\"");
        let mut ledger = MemLedger::default();

        let out = lead_on_windows(&setup, &herdr(), &mut ledger).unwrap();

        assert!(!out.contains("Unix socket"), "{out}");
        assert_eq!(ledger.0["lead-h"].sockets_unblocked, None);
    }

    #[test]
    fn on_windows_weaker_network_isolation_is_ignored() {
        let setup = Setup::with_lead(
            "prompt = \"go\"\nsandbox = \"prefer\"\nweaker_network_isolation = true",
        );

        let out = lead_on_windows(&setup, &herdr(), &mut MemLedger::default()).unwrap();

        assert!(!out.contains("weaker_network_isolation"), "{out}");
    }

    #[test]
    fn a_started_lead_gets_its_broker_started() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let req = LeadRequest {
            broker: |paths, lead| {
                let dir = paths.state_dir();
                fs::create_dir_all(dir)?;
                fs::write(dir.join("broker-started"), lead)?;
                Ok(true)
            },
            ..request(&[])
        };

        let (_, code) = run(
            &herdr(),
            &mut MemLedger::default(),
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &req,
            false,
            Some("w1"),
        )
        .unwrap();

        assert_eq!(code, 0);
        let started = fs::read_to_string(setup.root.join("state/broker-started")).unwrap();
        assert_eq!(started, "lead-h");
    }

    #[test]
    fn a_lead_whose_prompt_stays_unsubmitted_still_gets_its_broker_and_exits_unconfirmed() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let req = LeadRequest {
            broker: |paths, lead| {
                let dir = paths.state_dir();
                fs::create_dir_all(dir)?;
                fs::write(dir.join("broker-started"), lead)?;
                Ok(true)
            },
            ..request(&[])
        };
        let herdr = herdr();
        herdr.swallow_enters(4);

        let (report, code) = run(
            &herdr,
            &mut MemLedger::default(),
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &req,
            false,
            Some("w1"),
        )
        .unwrap();

        assert_eq!(code, crate::spawn::UNCONFIRMED_EXIT);
        assert!(
            report.ends_with(
                "unsubmitted: lead-h's prompt is still unsubmitted in its input box after 3 \
                 more Enters: press Enter in pane w1:p1"
            ),
            "{report}"
        );
        let started = fs::read_to_string(setup.root.join("state/broker-started")).unwrap();
        assert_eq!(started, "lead-h");
    }

    #[test]
    fn a_broker_that_does_not_start_is_a_warning_naming_revive() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let req = LeadRequest {
            broker: |_, _| anyhow::bail!("no binary"),
            ..request(&[])
        };

        let (out, code) = run(
            &herdr(),
            &mut MemLedger::default(),
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &req,
            false,
            Some("w1"),
        )
        .unwrap();

        assert_eq!(code, 0);
        assert!(
            out.starts_with(
                "warning: lead-h's broker didn't start (no binary), so its loopherd commands \
                 fail until loopherd revive --name lead-h starts it\n"
            ),
            "{out}"
        );
    }

    #[test]
    fn a_broker_whose_lock_a_recorded_pid_keeps_is_a_warning_naming_the_pid() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let req = LeadRequest {
            broker: |_, _| {
                Err(LockHeld {
                    pid: Some(7),
                    why: "held by pid 7".into(),
                }
                .into())
            },
            ..request(&[])
        };

        let (out, code) = run(
            &herdr(),
            &mut MemLedger::default(),
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &req,
            false,
            Some("w1"),
        )
        .unwrap();

        assert_eq!(code, 0);
        assert!(
            out.starts_with(
                "warning: lead-h's broker didn't start, as a broker (pid 7) still holds its lock \
                 with nothing recorded (held by pid 7)\n"
            ),
            "{out}"
        );
    }

    #[test]
    fn a_broker_whose_lock_a_pidless_holder_keeps_is_a_warning_claiming_no_broker() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let req = LeadRequest {
            broker: |_, _| {
                Err(LockHeld {
                    pid: None,
                    why: "held by a process that recorded no pid".into(),
                }
                .into())
            },
            ..request(&[])
        };

        let (out, _) = run(
            &herdr(),
            &mut MemLedger::default(),
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &req,
            false,
            Some("w1"),
        )
        .unwrap();

        assert!(
            out.starts_with(
                "warning: lead-h's broker didn't start, as something that recorded no pid still \
                 holds its lock (held by a process that recorded no pid)\n"
            ),
            "{out}"
        );
    }

    #[test]
    fn the_leads_prompt_gets_its_review_round_limit() {
        let setup =
            Setup::with_lead("prompt = \"stop after round {review_rounds}\"\nreview_rounds = 4");
        let herdr = herdr();
        lead(
            &herdr,
            &mut MemLedger::default(),
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        )
        .unwrap();
        assert_eq!(herdr.prompts()[0].1, "stop after round 4");
    }

    #[test]
    fn a_prompt_without_the_review_round_placeholder_gets_the_limit_appended() {
        let setup = Setup::with_lead("prompt = \"go\\n\"\nreview_rounds = 4");
        let herdr = herdr();
        lead(
            &herdr,
            &mut MemLedger::default(),
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        )
        .unwrap();
        assert_eq!(herdr.prompts()[0].1, "go\n\nYour review-round limit: 4.");
    }

    #[test]
    fn the_leads_own_args_replace_the_herds() {
        let setup = Setup::with_lead("prompt = \"go\"\nargs = [\"--model\", \"sonnet\"]");
        let mut ledger = MemLedger::default();
        lead(
            &herdr(),
            &mut ledger,
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&["--verbose"]),
            Some("w1"),
        )
        .unwrap();
        assert_eq!(
            ledger.0["lead-h"].claude_args[..3],
            ["--model", "sonnet", "--verbose"]
        );
    }

    fn lead_err(setup: &Setup, ledger: &mut MemLedger) -> String {
        let herdr = herdr();
        let err = lead(
            &herdr,
            ledger,
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        )
        .unwrap_err();
        assert!(herdr.tabs().is_empty());
        format!("{err:#}")
    }

    #[test]
    fn a_herd_without_a_lead_table_is_refused() {
        let setup = Setup::with_lead("");
        assert_eq!(
            lead_err(&setup, &mut MemLedger::default()),
            "herd: h has no [lead]"
        );
        assert!(!setup.worktree().exists());
    }

    #[test]
    fn a_lead_is_refused_while_a_member_with_a_role_from_another_version_holds_the_herd() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let mut ledger = MemLedger::default();
        lead(
            &herdr(),
            &mut ledger,
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        )
        .unwrap();
        ledger.0.get_mut("lead-h").unwrap().role =
            Some(crate::ledger::Role::Unknown("reviewer".into()));

        assert_eq!(
            lead_err(&setup, &mut ledger),
            "h already has a lead, lead-h; retire it first"
        );
    }

    #[test]
    fn a_second_lead_for_a_herd_is_refused_until_the_first_is_retired() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let mut ledger = MemLedger::default();
        lead(
            &herdr(),
            &mut ledger,
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        )
        .unwrap();

        assert_eq!(
            lead_err(&setup, &mut ledger),
            "h already has a lead, lead-h; retire it first"
        );

        ledger.0.get_mut("lead-h").unwrap().retired = true;
        lead(
            &herdr(),
            &mut ledger,
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        )
        .unwrap();
        assert!(!ledger.0["lead-h"].retired);
    }

    #[test]
    fn dry_run_prints_the_lead_and_creates_nothing() {
        let setup = Setup::with_lead(PROMPT);
        let herdr = herdr();

        let report = dry_run(
            &herdr,
            &MemLedger::default(),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        )
        .unwrap();

        let wt = setup.worktree();
        assert_eq!(
            report,
            format!(
                "name lead-h\nbranch none\nworktree {wt}\nworkspace loopherd\n\
                 args --model opus\nrole lead\nprompt\n\
                 lead-h leads h in {wt}:\nmerge on\ninstall off\nrebase off\n\
                 new_tasks off\ndesign_escalation off\nblocked_dialogs off\nfollow_ups_ready off\n\n\
                 Your review-round limit: 3.",
                wt = wt.display()
            )
        );
        assert!(!setup.worktree().exists());
        assert!(herdr.tabs().is_empty());
    }

    #[test]
    fn dry_run_refuses_like_lead() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let mut ledger = MemLedger::default();
        lead(
            &herdr(),
            &mut ledger,
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        )
        .unwrap();
        let err =
            dry_run(&herdr(), &ledger, &setup.paths(), &request(&[]), Some("w1")).unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "h already has a lead, lead-h; retire it first"
        );
    }

    #[test]
    fn retire_close_retires_a_lead_and_removes_its_clone_and_its_trust() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        lead(
            &herdr,
            &mut ledger,
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        )
        .unwrap();
        assert!(trusted(&setup.paths(), &setup.worktree()));

        let mut out = vec![];
        let now = std::time::SystemTime::now();
        crate::retire::retire_and_close(
            &herdr,
            &crate::process::FakeProcs::default(),
            &mut ledger,
            &crate::authority::MemShepherd::default(),
            &crate::sandbox::Guard::new(setup.paths(), None),
            "lead-h",
            now,
            crate::ledger::Outcome::Retired,
            &FileMailboxes::at(std::path::Path::new("/nonexistent/reports")),
            None,
            None,
            None,
            &mut out,
        )
        .unwrap();

        assert!(ledger.0["lead-h"].retired);
        assert!(herdr.tabs().is_empty(), "{out:?}");
        assert!(!setup.worktree().exists(), "{out:?}");
        assert!(!trusted(&setup.paths(), &setup.worktree()), "{out:?}");
        let sandbox = setup.root.join("config/sandbox");
        assert!(!sandbox.join("lead-h.mcp.json").exists(), "{out:?}");
        assert!(!sandbox.join("lead-h.json").exists(), "{out:?}");
        assert!(
            sandbox.join("lead-h.lead.json").exists(),
            "revive and guards read it"
        );
    }

    #[test]
    fn retire_close_from_another_herdr_session_keeps_a_retired_leads_settings() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let mut ledger = MemLedger::default();
        lead(
            &herdr(),
            &mut ledger,
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        )
        .unwrap();
        ledger.0.get_mut("lead-h").unwrap().retired = true;
        let mut elsewhere = herdr();
        elsewhere.socket = Some("/run/other.sock".into());

        let mut out = vec![];
        crate::retire::retire_and_close(
            &elsewhere,
            &crate::process::FakeProcs::default(),
            &mut ledger,
            &crate::authority::MemShepherd::default(),
            &crate::sandbox::Guard::new(setup.paths(), None),
            "lead-h",
            std::time::SystemTime::now(),
            crate::ledger::Outcome::Retired,
            &FileMailboxes::at(std::path::Path::new("/nonexistent/reports")),
            None,
            None,
            None,
            &mut out,
        )
        .unwrap();

        let sandbox = setup.root.join("config/sandbox");
        assert!(out.contains(&"tab already gone".to_string()), "{out:?}");
        assert!(!sandbox.join("lead-h.mcp.json").exists(), "{out:?}");
        assert!(sandbox.join("lead-h.json").exists(), "{out:?}");
    }

    #[test]
    fn retire_close_keeping_a_leads_tab_keeps_the_settings_its_claude_still_runs_on() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let herdr = herdr();
        let mut ledger = MemLedger::default();
        lead(
            &herdr,
            &mut ledger,
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        )
        .unwrap();
        let pane_id = ledger.0["lead-h"].pane_id.clone();
        let own_pane = crate::tool_hook::Pane {
            id: &pane_id,
            socket: None,
            lineage: &[],
        };

        let mut out = vec![];
        crate::retire::retire_and_close(
            &herdr,
            &crate::process::FakeProcs::default(),
            &mut ledger,
            &crate::authority::MemShepherd::default(),
            &crate::sandbox::Guard::new(setup.paths(), None),
            "lead-h",
            std::time::SystemTime::now(),
            crate::ledger::Outcome::Retired,
            &FileMailboxes::at(std::path::Path::new("/nonexistent/reports")),
            None,
            Some(&own_pane),
            None,
            &mut out,
        )
        .unwrap();

        let sandbox = setup.root.join("config/sandbox");
        assert!(
            out.iter().any(|line| line.starts_with("kept tab")),
            "{out:?}"
        );
        assert!(!sandbox.join("lead-h.mcp.json").exists(), "{out:?}");
        assert!(sandbox.join("lead-h.json").exists(), "{out:?}");
    }

    /// Output of `loopherd retire [--close] --force lead-h`, run outside any pane.
    fn retire_lead(
        herdr: &FakeHerdr,
        ledger: &mut MemLedger,
        setup: &Setup,
        close: bool,
    ) -> Vec<String> {
        use crate::broker::{Caller, Ctx, Op, Sink};
        use crate::process::Procs;
        struct Lines(Vec<String>);
        impl Sink for Lines {
            fn out(&mut self, text: &str) {
                self.0.push(text.into());
            }
            fn err(&mut self, text: &str) {
                self.0.push(text.into());
            }
        }
        let pid = std::process::id();
        let paths = setup.paths();
        let mut ctx = Ctx {
            shepherd: &crate::authority::MemShepherd::default(),
            herdr,
            ledger,
            paths: &paths,
            mailboxes: &FileMailboxes::in_state(paths.state_dir()),
            handoffs: &crate::handoff::FileHandoffs::new(paths.state_dir()),
            paused: &crate::pause::FilePaused::new(&paths.paused),
            locks: &paths.locks(),
            gates: &crate::authority::MemGates::default(),
            procs: &crate::process::ProcFs,
            claude_dir: None,
            caller: Caller {
                requested: None,
                pane: None,
                socket: None,
                lineage: vec![],
                workspace: None,
                process: crate::ledger::Process {
                    pid,
                    start: crate::process::ProcFs.start(pid).unwrap(),
                },
                lead: None,
                requester: None,
            },
            live: |session| session.into(),
            backgrounded: |_, _| None,
            spawn_waiter: |_, _| Ok(()),
            prs: &crate::github::fake::FakePrs(Ok(crate::github::PrLookup::None)),
            lfs: &crate::lfs_lock::GitLfs,
            elsewhere: None,
            reserve: None,
        };
        let op = Op::Retire {
            name: "lead-h".into(),
            close,
            force: true,
            tab: None,
        };
        let mut lines = Lines(vec![]);
        crate::broker::run(&mut ctx, None, &op, &mut lines).unwrap();
        lines.0
    }

    fn launched_lead(herdr: &FakeHerdr, setup: &Setup) -> MemLedger {
        let mut ledger = MemLedger::default();
        lead(
            herdr,
            &mut ledger,
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        )
        .unwrap();
        ledger
    }

    #[test]
    fn retire_close_finding_a_leads_tab_gone_removes_its_settings() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let herdr = herdr();
        let mut ledger = launched_lead(&herdr, &setup);
        herdr.close_tab(&herdr.tabs()[0].id).unwrap();

        let out = retire_lead(&herdr, &mut ledger, &setup, true);

        let sandbox = setup.root.join("config/sandbox");
        assert!(out.contains(&"tab already gone".to_string()), "{out:?}");
        assert!(!sandbox.join("lead-h.mcp.json").exists(), "{out:?}");
        assert!(!sandbox.join("lead-h.json").exists(), "{out:?}");
        assert!(sandbox.join("lead-h.lead.json").exists(), "{out:?}");
    }

    #[test]
    fn a_plain_retire_keeps_a_leads_settings_until_a_later_close() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let herdr = herdr();
        let mut ledger = launched_lead(&herdr, &setup);
        let sandbox = setup.root.join("config/sandbox");

        let retired = retire_lead(&herdr, &mut ledger, &setup, false);

        assert!(ledger.0["lead-h"].retired);
        assert!(!sandbox.join("lead-h.mcp.json").exists(), "{retired:?}");
        assert!(sandbox.join("lead-h.json").exists(), "{retired:?}");

        let closed = retire_lead(&herdr, &mut ledger, &setup, true);

        assert!(
            closed[0].starts_with("lead-h is already retired"),
            "{closed:?}"
        );
        assert!(herdr.tabs().is_empty(), "{closed:?}");
        assert!(!sandbox.join("lead-h.mcp.json").exists(), "{closed:?}");
        assert!(!sandbox.join("lead-h.json").exists(), "{closed:?}");
        assert!(sandbox.join("lead-h.lead.json").exists(), "{closed:?}");
    }

    #[test]
    fn a_lead_file_retire_cannot_remove_is_kept_with_a_warning() {
        // Root writes past file modes, so nothing is read-only to it.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let setup = Setup::with_lead("prompt = \"go\"");
        let herdr = herdr();
        let mut ledger = launched_lead(&herdr, &setup);
        let sandbox = setup.root.join("config/sandbox");
        let mode = |mode| fs::set_permissions(&sandbox, fs::Permissions::from_mode(mode)).unwrap();

        mode(0o555);
        let out = retire_lead(&herdr, &mut ledger, &setup, false);
        mode(0o755);

        let mcp = sandbox.join("lead-h.mcp.json");
        let warning = format!("warning: kept {}: ", mcp.display());
        assert!(out.iter().any(|line| line.starts_with(&warning)), "{out:?}");
        assert!(mcp.exists(), "{out:?}");
    }

    #[test]
    fn leading_over_a_retired_lead_keeps_its_run_as_an_earlier_one() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let mut ledger = MemLedger::default();
        let req = request(&[]);
        lead(
            &herdr(),
            &mut ledger,
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &req,
            Some("w1"),
        )
        .unwrap();
        let first = ledger.0.get_mut("lead-h").unwrap();
        first.created = "2026-11-01T00:00:00Z".into();
        first.retired = true;
        let first = first.clone();

        let (name, _, _) = lead(
            &herdr(),
            &mut ledger,
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &req,
            Some("w1"),
        )
        .unwrap();

        assert_eq!(name, "lead-h");
        let entry = &ledger.0["lead-h"];
        assert!(!entry.retired);
        assert!(entry.is_lead());
        assert_eq!(entry.earlier, [first]);
    }

    #[test]
    fn only_an_unretired_lead_of_the_same_herd_blocks_a_new_lead() {
        let setup = Setup::with_lead("prompt = \"go\"");
        setup.copy_herd("a");
        setup.copy_herd("b");
        let mut ledger = MemLedger::default();
        let paths = setup.paths();
        lead(
            &herdr(),
            &mut ledger,
            &FileMailboxes::in_state(paths.state_dir()),
            &paths,
            &request_for("a"),
            Some("w1"),
        )
        .unwrap();
        let worker = AgentRecord {
            name: "b-worker".into(),
            herd: Some("b".into()),
            role: None,
            after_merge: None,
            merged_prs: Default::default(),
            unsandboxed: None,
            sockets_unblocked: None,
            claude_config_dir: None,
            earlier: vec![],
            ..ledger.0["lead-a"].clone()
        };
        ledger.0.insert(worker.name.clone(), worker);

        lead(
            &herdr(),
            &mut ledger,
            &FileMailboxes::in_state(paths.state_dir()),
            &paths,
            &request_for("b"),
            Some("w1"),
        )
        .unwrap();
        assert!(ledger.0["lead-b"].is_lead());

        let err = lead(
            &herdr(),
            &mut ledger,
            &FileMailboxes::in_state(paths.state_dir()),
            &paths,
            &request_for("a"),
            Some("w1"),
        )
        .unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "a already has a lead, lead-a; retire it first"
        );
    }

    /// A lead of herd `h` on `host`.
    fn lead_on(host: &str, name: &str, setup: &Setup) -> AgentRecord {
        let mut ledger = MemLedger::default();
        let paths = setup.paths();
        let mailboxes = FileMailboxes::in_state(paths.state_dir());
        lead(
            &herdr(),
            &mut ledger,
            &mailboxes,
            &paths,
            &request(&[]),
            Some("w1"),
        )
        .unwrap();
        let mut record = ledger.0.remove("lead-h").unwrap();
        record.name = name.into();
        record.host = Some(host.into());
        record
    }

    /// The ledger of a machine labelled `host`, joined to the authority whose
    /// records of other hosts' members are `others`.
    fn joined_ledger(setup: &Setup, host: &str, others: &[AgentRecord]) -> FileLedger {
        let others = others.iter().map(|r| (r.name.clone(), r.clone())).collect();
        let path = setup.root.join("joined-state/ledger.json");
        FileLedger::beside(path, host.into(), others)
    }

    fn lead_in(setup: &Setup, ledger: &mut dyn Ledger) -> Result<String> {
        let paths = setup.paths();
        let mailboxes = FileMailboxes::in_state(paths.state_dir());
        let (name, _, _) = lead(
            &herdr(),
            ledger,
            &mailboxes,
            &paths,
            &request(&[]),
            Some("w1"),
        )?;
        Ok(name)
    }

    #[test]
    fn a_lead_on_a_joined_machine_is_named_for_its_host_beside_the_herd_hosts_lead() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let desktop_lead = lead_on("desktop", "lead-h", &setup);
        let mut ledger = joined_ledger(&setup, "laptop", &[desktop_lead]);

        let name = lead_in(&setup, &mut ledger).unwrap();

        assert_eq!(name, "lead-h-laptop");
        let record = &ledger.entries().unwrap()[&name];
        assert!(record.is_lead());
        assert_eq!(record.herd.as_deref(), Some("h"));
        assert_eq!(record.host.as_deref(), Some("laptop"));
    }

    #[test]
    fn a_second_lead_on_one_host_is_refused_naming_the_first() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let mut ledger = joined_ledger(&setup, "laptop", &[]);
        lead_in(&setup, &mut ledger).unwrap();

        let err = lead_in(&setup, &mut ledger).unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "h already has a lead on laptop, lead-h-laptop; retire it first"
        );
    }

    fn paired_with(setup: &Setup, url: &str) {
        let authority = setup.root.join("config/authority");
        fs::create_dir_all(&authority).unwrap();
        let client = format!(r#"{{"url": "{url}", "device": "laptop", "token": "t"}}"#);
        fs::write(authority.join("client.json"), client).unwrap();
    }

    #[test]
    fn a_joined_lead_refuses_a_credentials_guarded_herd_whose_token_stays_on_its_host() {
        let setup = Setup::with_lead(&credentials(""));
        paired_with(&setup, "https://desk.lan:7443");
        let mut ledger = joined_ledger(&setup, "laptop", &[]);

        let err = lead_in(&setup, &mut ledger).unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "a lead on laptop can't merge for a credentials-guarded herd (D114); \
             its token stays on desk.lan"
        );
        assert!(ledger.entries().unwrap().is_empty());
    }

    #[test]
    fn a_joined_lead_refuses_a_credentials_guarded_herd_even_where_merge_is_on() {
        let setup = Setup::with_lead(&credentials("merge = true"));
        paired_with(&setup, "https://desk.lan:7443");
        let mut ledger = joined_ledger(&setup, "laptop", &[]);

        let err = lead_in(&setup, &mut ledger).unwrap_err();

        assert!(
            format!("{err:#}").contains("credentials-guarded herd"),
            "{err:#}"
        );
        assert!(ledger.entries().unwrap().is_empty());
    }

    #[test]
    fn a_joined_lead_refuses_a_credentials_guarded_herd_whose_host_defaults_merge_on() {
        let setup = Setup::with_lead(&credentials(""));
        paired_with(&setup, "https://desk.lan:7443");
        fs::write(
            setup.root.join("config/config.toml"),
            "[lead_defaults]\nmerge = true\n",
        )
        .unwrap();
        let mut ledger = joined_ledger(&setup, "laptop", &[]);

        let err = lead_in(&setup, &mut ledger).unwrap_err();

        assert!(
            format!("{err:#}").contains("credentials-guarded herd"),
            "{err:#}"
        );
    }

    #[test]
    fn another_hosts_lead_leaves_the_herd_hosts_lead_free_to_start() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let laptop_lead = lead_on("laptop", "lead-h-laptop", &setup);
        let mut ledger = MemLedger::default();
        ledger.0.insert(laptop_lead.name.clone(), laptop_lead);

        assert_eq!(lead_in(&setup, &mut ledger).unwrap(), "lead-h");
    }

    #[test]
    fn a_lead_name_another_herds_lead_held_on_another_host_is_refused_even_once_retired() {
        let setup = Setup::with_lead("prompt = \"go\"");
        setup.copy_herd("h-laptop");
        let mut laptop_lead = lead_on("laptop", "lead-h-laptop", &setup);
        laptop_lead.retired = true;
        let mut ledger = MemLedger::default();
        ledger
            .0
            .insert(laptop_lead.name.clone(), laptop_lead.clone());
        let paths = setup.paths();

        let started = lead(
            &herdr(),
            &mut ledger,
            &FileMailboxes::in_state(paths.state_dir()),
            &paths,
            &request_for("h-laptop"),
            Some("w1"),
        )
        .unwrap_err();
        let planned = dry_run(
            &herdr(),
            &ledger,
            &paths,
            &request_for("h-laptop"),
            Some("w1"),
        )
        .unwrap_err();

        for err in [started, planned] {
            assert_eq!(
                format!("{err:#}"),
                "lead-h-laptop is the name of herd h's lead on laptop, so herd h-laptop's \
                 can't take it; give this herd another name"
            );
        }
        assert_eq!(ledger.0["lead-h-laptop"], laptop_lead);
    }

    #[test]
    fn a_joined_lead_is_refused_the_name_of_another_herds_lead_on_the_herds_host() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let mut desktop_lead = lead_on("desktop", "lead-h-laptop", &setup);
        desktop_lead.herd = Some("h-laptop".into());
        desktop_lead.retired = true;
        let mut ledger = joined_ledger(&setup, "laptop", &[desktop_lead]);

        let err = lead_in(&setup, &mut ledger).unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "lead-h-laptop is the name of herd h-laptop's lead on desktop, so herd h's can't \
             take it; set another `host` in config.toml and join the authority again"
        );
    }

    #[test]
    fn a_joined_host_with_an_empty_label_is_refused_a_lead() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let mut ledger = joined_ledger(&setup, "", &[]);

        let err = lead_in(&setup, &mut ledger).unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "this host has no label to name h's lead here; set `host` in config.toml"
        );
        assert!(ledger.entries().unwrap().is_empty());
    }

    #[test]
    fn a_joined_host_whose_label_cant_name_a_lead_is_refused() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let mut ledger = joined_ledger(&setup, "Laptop.lan", &[]);

        let err = lead_in(&setup, &mut ledger).unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "this host, Laptop.lan, can't name h's lead here: lead-h-Laptop.lan must match \
             [a-z][a-z0-9_-]{0,31}; set a shorter `host` of a-z, 0-9, _ and - in config.toml"
        );
        assert!(ledger.entries().unwrap().is_empty());
    }

    #[test]
    fn an_unretired_non_lead_entry_holding_the_leads_name_is_refused_not_overwritten() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let mut ledger = MemLedger::default();
        lead(
            &herdr(),
            &mut ledger,
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        )
        .unwrap();
        let squatter = AgentRecord {
            herd: None,
            role: None,
            after_merge: None,
            merged_prs: Default::default(),
            unsandboxed: None,
            sockets_unblocked: None,
            claude_config_dir: None,
            earlier: vec![],
            prompt: Some("a plain spawn".into()),
            ..ledger.0["lead-h"].clone()
        };
        ledger.0.insert(squatter.name.clone(), squatter.clone());

        assert_eq!(
            lead_err(&setup, &mut ledger),
            "lead-h is already in the ledger as another member; retire it first"
        );
        assert_eq!(ledger.0["lead-h"], squatter);

        ledger.0.get_mut("lead-h").unwrap().retired = true;
        lead(
            &herdr(),
            &mut ledger,
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            Some("w1"),
        )
        .unwrap();
        assert!(ledger.0["lead-h"].is_lead());
    }

    #[test]
    fn a_herd_name_that_cannot_make_a_member_name_is_refused_naming_the_rule() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let long = "h".repeat(28);
        for herd in ["Cards", long.as_str()] {
            setup.copy_herd(herd);
            let herdr = herdr();
            let err = lead(
                &herdr,
                &mut MemLedger::default(),
                &FileMailboxes::in_state(setup.paths().state_dir()),
                &setup.paths(),
                &request_for(herd),
                Some("w1"),
            )
            .unwrap_err();
            assert_eq!(
                format!("{err:#}"),
                format!(
                    "herd {herd:?} can't name a lead: lead-<herd> must match \
                     [a-z][a-z0-9_-]{{0,31}}, so the herd name must be at most 27 \
                     of a-z, 0-9, _ and -"
                )
            );
            assert!(herdr.tabs().is_empty());
        }
        setup.copy_herd(&"h".repeat(27));
        lead(
            &herdr(),
            &mut MemLedger::default(),
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request_for(&"h".repeat(27)),
            Some("w1"),
        )
        .unwrap();
    }

    #[test]
    fn run_prints_the_plan_on_a_dry_run_and_the_spawn_report_otherwise() {
        let setup = Setup::with_lead("prompt = \"go\"");
        let herdr = herdr();
        let mut ledger = MemLedger::default();

        let (plan, code) = run(
            &herdr,
            &mut ledger,
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            true,
            Some("w1"),
        )
        .unwrap();
        assert!(plan.starts_with("name lead-h\n"), "{plan}");
        assert!(plan.contains("\nrole lead\n"), "{plan}");
        assert_eq!(code, 0);
        assert!(herdr.tabs().is_empty());
        assert!(ledger.0.is_empty());

        let (report, code) = run(
            &herdr,
            &mut ledger,
            &FileMailboxes::in_state(setup.paths().state_dir()),
            &setup.paths(),
            &request(&[]),
            false,
            Some("w1"),
        )
        .unwrap();
        assert!(report.starts_with("tab "), "{report}");
        assert_eq!(code, 0);
        assert!(ledger.0["lead-h"].is_lead());
    }
}
