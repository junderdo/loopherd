//! `loopherd shepherd claim`: a shepherd session's start, which resolves its
//! name, checks no live shepherd holds it, and names its herdr pane (D336).

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::authority::ShepherdRecord;
use crate::context::{SHEPHERD, SHEPHERD_PREFIX, check_shepherd_key, shepherd_named};
use crate::herd::{Paths, Shepherded};
use crate::herdr::{Agent, Herdr, Renamed};
use crate::process::{self, Procs};
use crate::shepherd_pane::{Live, live_shepherd, named_other_than};

/// What the step reads and acts on.
pub struct Ground<'a> {
    pub paths: &'a Paths,
    pub herdr: &'a dyn Herdr,
    pub procs: &'a dyn Procs,
    /// The default shepherd's record.
    pub shepherd: &'a dyn ShepherdRecord,
    /// This session's pane; `None` outside herdr, where only a watch runs.
    pub pane: Option<&'a str>,
    pub cwd: &'a Path,
    /// Waits between polls of a pending start.
    pub sleep: &'a dyn Fn(Duration),
}

/// `--split` and `--name`.
#[derive(Default)]
pub struct Request<'a> {
    pub split: &'a [String],
    pub name: Option<&'a str>,
}

/// Exits other than 0, which a warning keeps, and clap's 1 and 2.
pub const UNTOLD: i32 = 3;
pub const HELD: i32 = 4;
pub const TAKEN: i32 = 5;
pub const UNTESTED: i32 = 6;

/// The text to print and the exit code.
pub fn claim(ground: &Ground, request: &Request) -> Result<(String, i32)> {
    if ground.pane.is_none() {
        bail!("run it in the shepherd's herdr pane: $HERDR_PANE_ID is unset");
    }
    let (herds, unknown) = crate::herd::shepherds(ground.paths)?;
    let (text, code) = claim_over(ground, request, &herds)?;
    let first = |line: &str| line.lines().next().unwrap_or_default().to_string();
    let invalid = herds.iter().filter_map(|h| h.problem.as_deref());
    let warnings = invalid
        .map(|line| format!("warning: {}\n", first(line)))
        .chain(
            unknown
                .iter()
                .map(|line| format!("warning: {}; its shepherd is unknown\n", first(line))),
        );
    Ok((warnings.chain([text]).collect(), code))
}

fn claim_over(ground: &Ground, request: &Request, herds: &[Shepherded]) -> Result<(String, i32)> {
    if !request.split.is_empty() {
        return split_off(ground, request, herds);
    }
    let resolved = match request.name {
        Some(name) => Ok(given(name)?),
        None => match resolve(ground, herds) {
            Ok(resolved) => resolved,
            Err(e) => return Ok(untested(&e)),
        },
    };
    let name = match resolved {
        Ok(name) => name,
        Err(why) => return Ok((unresolved(&why, herds), UNTOLD)),
    };
    match held(ground, &name) {
        Ok(None) => Ok(take(ground, herds, &name)),
        Ok(Some(place)) => {
            let held = format!("{name} is live in {place}, {}", over(herds, &name));
            Ok((format!("{held}\n{SPLIT_OFFER}"), HELD))
        }
        Err(e) => Ok(untested(&e)),
    }
}

/// The answer when herdr can't be read, so a live shepherd can't be ruled out
/// and nothing is claimed (D94).
fn untested(e: &anyhow::Error) -> (String, i32) {
    let why = format!("{e:#}");
    let text = format!(
        "can't tell whether a live shepherd already runs: herdr can't be read: {}; nothing was \
         claimed, so ask the human before acting as the shepherd, and run this again once herdr \
         answers",
        why.lines().next().unwrap_or_default()
    );
    (text, UNTESTED)
}

const SPLIT_OFFER: &str = "ask the human: make me shepherd-<name> over some of them (say \
     which), or close me?\n\
     to split once they say, run loopherd shepherd claim --split <herd>... [--name <name>]";

/// Gives `request.split`'s herds a new shepherd, through `herd set`, then claims it.
fn split_off(ground: &Ground, request: &Request, herds: &[Shepherded]) -> Result<(String, i32)> {
    let mut moving = Vec::new();
    for herd in request.split {
        match herds.iter().find(|h| h.herd == *herd) {
            Some(Shepherded {
                problem: Some(problem),
                ..
            }) => bail!("herd {herd} is invalid, so it can't move: {problem}"),
            Some(found) => moving.push(found),
            None => bail!("no herd {herd}"),
        }
    }
    let key = match (request.name, request.split) {
        (Some(SHEPHERD), _) => bail!("a split names a new shepherd, so --name can't be {SHEPHERD}"),
        (Some(name), _) => name.strip_prefix(SHEPHERD_PREFIX).unwrap_or(name),
        (None, [herd]) => herd.as_str(),
        (None, _) => bail!("name the new shepherd with --name when more than one herd moves"),
    };
    check_shepherd_key(key).context("pass another with --name")?;
    let name = shepherd_named(Some(key));
    match held(ground, &name) {
        Ok(None) => {}
        Ok(Some(place)) => {
            let text =
                format!("{name} is live in {place}; split to another name with --name <name>");
            return Ok((text, HELD));
        }
        Err(e) => return Ok(untested(&e)),
    }
    let mut lines = Vec::new();
    for (written, herd) in moving.iter().enumerate() {
        let value = format!("\"{key}\"");
        if let Err(e) = crate::herd::set(ground.paths, &herd.herd, "shepherd", &value) {
            if written == 0 {
                return Err(e.context("wrote no herd file"));
            }
            bail!(
                "wrote only {}: {}{}",
                lines.join("; "),
                format!("{e:#}").trim_end(),
                undo(ground, &name, &moving[..written])
            );
        }
        lines.push(format!(
            "{}: shepherd = \"{key}\" (was {})",
            herd.herd, herd.shepherd
        ));
    }
    let herds = match crate::herd::shepherds(ground.paths) {
        Ok((herds, _)) => herds,
        Err(e) => bail!(
            "wrote {}, but can't read the herds back, so this pane isn't named {name}: {}{}",
            lines.join("; "),
            format!("{e:#}").trim_end(),
            undo(ground, &name, &moving)
        ),
    };
    let (text, code) = take(ground, &herds, &name);
    lines.push(text);
    let undo = match code {
        TAKEN => undo(ground, &name, &moving),
        _ => String::new(),
    };
    Ok((lines.join("\n") + &undo, code))
}

/// How to give `moved`'s herds back the shepherds they had, on a line of its
/// own, or nothing when all were `name`'s already. A session that raced this
/// one to `name` may hold them now, so only the human can say to run it.
fn undo(ground: &Ground, name: &str, moved: &[&Shepherded]) -> String {
    let commands: String = moved
        .iter()
        .filter(|moved| moved.shepherd != name)
        .map(
            |Shepherded { herd, shepherd, .. }| match shepherd.strip_prefix(SHEPHERD_PREFIX) {
                Some(key) => format!("\n  loopherd herd set {herd} shepherd {key}"),
                None => format!("\n  loopherd herd unset {herd} shepherd"),
            },
        )
        .collect();
    if commands.is_empty() {
        return commands;
    }
    let condition = match held(ground, name) {
        Ok(Some(place)) => format!(
            "{name}, live in {place}, is now over these herds; only if the human confirms it \
             shouldn't keep them"
        ),
        _ => format!("only if the human confirms no live {name} should keep these herds"),
    };
    format!("\n{condition}, undo the split with:{commands}")
}

/// Where a live shepherd other than this session holds `name`.
fn held(ground: &Ground, name: &str) -> Result<Option<String>> {
    let (herdr, procs, record) = (ground.herdr, ground.procs, ground.shepherd);
    holder(herdr, procs, record, name, ground.pane)
}

/// Names this pane `name`, a name no live shepherd holds, and says what came of it.
fn take(ground: &Ground, herds: &[Shepherded], name: &str) -> (String, i32) {
    let claimed = format!("you are {name}, {}", over(herds, name));
    let naming = name_pane(ground, name);
    let claimed = match naming {
        Naming::Taken(_) => claimed,
        _ => match retire_others(ground, name) {
            Ok(()) => claimed,
            Err(e) => {
                format!("warning: {e:#}; its hooks may still take this pane for it\n{claimed}")
            }
        },
    };
    match naming {
        Naming::Named => (claimed, 0),
        Naming::Unnamed(why) => (
            format!(
                "warning: this pane isn't named {name}: {why}; tell the human the view's s \
                 can't find you\n{claimed}"
            ),
            0,
        ),
        Naming::Taken(why) => (
            format!(
                "herdr refused the name {name}: {why}; another shepherd already runs there, \
                 so stop and tell the human"
            ),
            TAKEN,
        ),
    }
}

/// Removes each other shepherd's record of this pane and its Claude, so the
/// hooks and the watch here go by `name` from now on.
fn retire_others(ground: &Ground, name: &str) -> Result<()> {
    let named = ground.shepherd.named();
    let records = named.iter().map(|r| &**r).chain([ground.shepherd]);
    for record in records.filter(|r| r.name() != name) {
        if recorded_here(ground, record)? {
            let other = record.name();
            record
                .forget()
                .with_context(|| format!("retire {other}'s record of this pane"))?;
        }
    }
    Ok(())
}

/// How often, and for how long, a pending start is polled before the rename is retried.
const PENDING_POLL: Duration = Duration::from_secs(3);
const PENDING_LIMIT: Duration = Duration::from_secs(60);

enum Naming {
    Named,
    /// Another agent holds the name: a second shepherd raced this one.
    Taken(String),
    /// The pane went unnamed, for this reason, and the session carries on.
    Unnamed(String),
}

/// Renames this pane `name`, waiting out a pending start (D88, D146).
fn name_pane(ground: &Ground, name: &str) -> Naming {
    let Some(pane) = ground.pane else {
        return Naming::Unnamed("this session runs in no herdr pane".into());
    };
    // None while the start is pending.
    let rename = || match ground.herdr.rename_agent(pane, name) {
        Ok(Renamed::Done) => Some(Naming::Named),
        Ok(Renamed::Taken(why)) => Some(Naming::Taken(why)),
        Ok(Renamed::LaunchPending) => None,
        Err(e) => Some(Naming::Unnamed(format!("{e:#}"))),
    };
    let own = || -> Result<Option<Agent>> {
        let agents = ground.herdr.agents()?;
        Ok(agents.into_iter().find(|a| a.pane_id == pane))
    };
    if let Some(naming) = rename() {
        return naming;
    }
    match own() {
        Ok(Some(agent)) if agent.name.as_deref() == Some(name) => return Naming::Named,
        Err(e) => return Naming::Unnamed(format!("{e:#}")),
        Ok(_) => {}
    }
    for _ in 0..PENDING_LIMIT.as_secs() / PENDING_POLL.as_secs() {
        (ground.sleep)(PENDING_POLL);
        match own() {
            Ok(Some(agent)) if agent.launch_pending => continue,
            Err(e) => return Naming::Unnamed(format!("{e:#}")),
            Ok(_) => {}
        }
        return rename()
            .unwrap_or_else(|| Naming::Unnamed("herdr still refused it as pending".into()));
    }
    Naming::Unnamed("herdr kept its start pending for a minute".into())
}

/// Where a live shepherd named `name` runs, unless in pane `own`: a herdr
/// agent of that name, or its record's Claude or recorded shell still running
/// (D94, D356). `record` is any shepherd's, beside which `name`'s is kept.
pub fn holder(
    herdr: &dyn Herdr,
    procs: &dyn Procs,
    record: &dyn ShepherdRecord,
    name: &str,
    own: Option<&str>,
) -> Result<Option<String>> {
    let others = |pane: &String| Some(pane.as_str()) != own;
    Ok(match live_shepherd(herdr, procs, &*record.of(name))? {
        Live::Here(pane) => Some(pane).filter(others),
        Live::Elsewhere(place) => Some(format!("{} on {}", place.pane, place.socket.display())),
        Live::Gone => None,
    })
}

/// The shepherd a watch or a reply runs as, resolved as a claim resolves it but never
/// asking the human. With herdr unread it is the default's while no herd
/// file names a shepherd.
pub fn watching(ground: &Ground) -> Result<String> {
    let (herds, _) = crate::herd::shepherds(ground.paths)?;
    let why = match resolve(ground, &herds) {
        Ok(Ok(name)) => return Ok(name),
        Err(_) if herds.iter().all(|h| h.shepherd == SHEPHERD) => return Ok(SHEPHERD.into()),
        Ok(Err(why)) => why,
        Err(e) => format!("herdr can't be read: {e:#}"),
    };
    bail!(
        "can't tell which shepherd this session is: {why}; run loopherd shepherd claim in the \
         shepherd's pane first"
    )
}

/// The named shepherd, `shepherd-<name>`, that herdr names the agent in `pane`.
pub fn named_shepherd(agents: &[Agent], pane: &str) -> Option<String> {
    let name = agents.iter().find(|a| a.pane_id == pane)?.name.as_deref()?;
    let key = name.strip_prefix(SHEPHERD_PREFIX)?;
    check_shepherd_key(key).is_ok().then(|| name.to_string())
}

/// A `--name`: `shepherd`, `shepherd-<name>`, or the bare `<name>` a herd file's key holds.
fn given(name: &str) -> Result<String> {
    if name == SHEPHERD {
        return Ok(name.into());
    }
    let key = name.strip_prefix(SHEPHERD_PREFIX).unwrap_or(name);
    check_shepherd_key(key)?;
    Ok(shepherd_named(Some(key)))
}

/// The session's name, first match wins; else why none can be told.
fn resolve(ground: &Ground, herds: &[Shepherded]) -> Result<Result<String, String>> {
    let agents = ground.herdr.agents()?;
    let own = agents
        .iter()
        .find(|a| Some(a.pane_id.as_str()) == ground.pane);
    let named = ground.shepherd.named();
    let records = named.iter().map(|r| &**r).chain([ground.shepherd]);
    for record in records {
        let stale = ground
            .pane
            .is_some_and(|pane| named_other_than(&agents, pane, record.name()));
        if !stale && recorded_here(ground, record)? {
            return Ok(Ok(record.name().into()));
        }
    }
    if let Some(name) = own
        .and_then(|a| a.name.as_deref())
        .filter(|name| given(name).is_ok_and(|given| given == *name))
    {
        return Ok(Ok(name.into()));
    }
    if herds.iter().all(|h| h.shepherd == SHEPHERD) {
        return Ok(Ok(SHEPHERD.into()));
    }
    Ok(shepherd_of_cwd(herds, ground.cwd))
}

/// The shepherd the herds whose repo holds `cwd` all name; else why none.
pub fn shepherd_of_cwd(herds: &[Shepherded], cwd: &Path) -> Result<String, String> {
    let named: BTreeSet<&str> = herds
        .iter()
        .filter(|h| holds(&h.repo, cwd))
        .map(|h| h.shepherd.as_str())
        .collect();
    let mut named = named.into_iter();
    match (named.next(), named.next()) {
        (Some(one), None) => Ok(one.into()),
        (None, _) => Err(format!("no herd's repo holds {}", cwd.display())),
        (Some(_), Some(_)) => Err(format!(
            "the herds whose repo holds {} name different shepherds",
            cwd.display()
        )),
    }
}

/// `record` names this pane, and its Claude, or the shell it ran in, is still there.
fn recorded_here(ground: &Ground, record: &dyn ShepherdRecord) -> Result<bool> {
    let (Some((place, shell)), Some(pane)) = (record.place(), ground.pane) else {
        return Ok(false);
    };
    let socket = ground.herdr.socket();
    if place.pane != pane || socket.as_deref() != Some(place.socket.as_path()) {
        return Ok(false);
    }
    if process::live(ground.procs, Some(place.process)).is_some() {
        return Ok(true);
    }
    Ok(match process::live(ground.procs, shell) {
        Some(shell) => ground.herdr.shell_pid(pane)? == Some(shell.pid),
        None => false,
    })
}

fn holds(repo: &Path, cwd: &Path) -> bool {
    let real = |p: &Path| std::fs::canonicalize(p).ok();
    cwd.starts_with(repo)
        || real(cwd)
            .zip(real(repo))
            .is_some_and(|(c, r)| c.starts_with(r))
}

fn unresolved(why: &str, herds: &[Shepherded]) -> String {
    let names: BTreeSet<&str> = herds.iter().map(|h| h.shepherd.as_str()).collect();
    let choices: String = names
        .iter()
        .map(|name| format!("\n  {name}: {}", over(herds, name)))
        .collect();
    format!(
        "can't tell which shepherd this session is: {why}{choices}\n\
         ask the human which, then run loopherd shepherd claim --name <name>"
    )
}

/// The herds `name` is over, as the claim names them.
fn over(herds: &[Shepherded], name: &str) -> String {
    let scope: Vec<&str> = herds
        .iter()
        .filter(|h| h.shepherd == name)
        .map(|h| h.herd.as_str())
        .collect();
    match scope.as_slice() {
        [] => "over no herds".into(),
        [herd] => format!("over herd {herd}"),
        _ => format!("over herds {}", scope.join(", ")),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::authority::{Authority, EmbeddedAuthority};
    use crate::herdr::fake::FakeHerdr;
    use crate::ledger::Process;
    use crate::process::{FakeProcs, PANE_SHELL};
    use std::fs;

    struct World {
        _dir: tempfile::TempDir,
        paths: Paths,
        state: EmbeddedAuthority,
        herdr: FakeHerdr,
        procs: FakeProcs,
    }

    impl World {
        /// This session runs an unnamed Claude in `w1:p1`.
        fn new() -> World {
            let dir = tempfile::tempdir().unwrap();
            let paths = Paths::under(dir.path());
            fs::create_dir(paths.herds_dir()).unwrap();
            let state = EmbeddedAuthority::at(&dir.path().join("state"));
            World {
                paths,
                state,
                herdr: FakeHerdr::new(&[("w1", "main")]).with_live_agent(None, None, "w1:p1"),
                procs: FakeProcs::default(),
                _dir: dir,
            }
        }

        fn herd(&self, herd: &str, text: &str) {
            fs::write(self.paths.herds_dir().join(format!("{herd}.toml")), text).unwrap();
        }

        fn ground<'a>(&'a self, cwd: &'a str) -> Ground<'a> {
            Ground {
                paths: &self.paths,
                herdr: &self.herdr,
                procs: &self.procs,
                shepherd: self.state.shepherd(),
                pane: Some("w1:p1"),
                cwd: Path::new(cwd),
                sleep: &|_| {},
            }
        }

        fn claim_in(&self, cwd: &str, request: &Request) -> (String, i32) {
            claim(&self.ground(cwd), request).unwrap()
        }

        fn own_name(&self) -> Option<String> {
            let agents = self.herdr.agents().unwrap();
            agents.into_iter().find(|a| a.pane_id == "w1:p1")?.name
        }
    }

    #[test]
    fn with_no_shepherd_key_in_any_herd_file_a_session_is_the_default_shepherd_over_every_herd() {
        let w = World::new();
        w.herd("cards", "repo = \"/src/cards\"\n");
        w.herd("docs", "repo = \"/src/docs\"\n");

        let (text, code) = w.claim_in("/elsewhere", &Request::default());

        assert_eq!(text, "you are shepherd, over herds cards, docs");
        assert_eq!(code, 0);
        assert_eq!(w.own_name().as_deref(), Some("shepherd"));
    }

    /// Herd `cards` is the default shepherd's, `caelum` and `wise` are
    /// `shepherd-caelum`'s, and `cards` and `wise` share one repo.
    fn two_shepherds() -> World {
        let w = World::new();
        w.herd("cards", "repo = \"/src/cards\"\n");
        w.herd("caelum", "repo = \"/src/caelum\"\nshepherd = \"caelum\"\n");
        w.herd("wise", "repo = \"/src/cards\"\nshepherd = \"caelum\"\n");
        w
    }

    #[test]
    fn the_cwd_names_the_shepherd_its_herds_all_name() {
        let w = two_shepherds();

        let (text, code) = w.claim_in("/src/caelum/crates/x", &Request::default());

        assert_eq!(text, "you are shepherd-caelum, over herds caelum, wise");
        assert_eq!(code, 0);
        assert_eq!(w.own_name().as_deref(), Some("shepherd-caelum"));
    }

    #[test]
    fn the_panes_herdr_name_comes_before_the_cwd() {
        let mut w = two_shepherds();
        w.herdr = FakeHerdr::new(&[("w1", "main")]).with_live_agent(
            Some("shepherd-caelum"),
            None,
            "w1:p1",
        );

        let (text, code) = w.claim_in("/src/elsewhere", &Request::default());

        assert_eq!(text, "you are shepherd-caelum, over herds caelum, wise");
        assert_eq!(code, 0);
    }

    #[test]
    fn a_record_of_the_default_shepherd_in_this_unnamed_pane_comes_before_the_cwd() {
        let mut w = two_shepherds();
        record_in(&w, "w1:p1");
        w.procs.add(4242, "/usr/bin/claude", 1, 7);

        let (text, code) = w.claim_in("/src/caelum", &Request::default());

        assert_eq!(text, "you are shepherd, over herd cards");
        assert_eq!(code, 0);
        assert_eq!(w.own_name().as_deref(), Some("shepherd"));
    }

    #[test]
    fn a_named_shepherds_record_in_this_unnamed_pane_comes_before_the_cwd() {
        let mut w = two_shepherds();
        record_as(&w, "shepherd-caelum", "w1:p1");
        w.procs.add(4242, "/usr/bin/claude", 1, 7);

        let (text, code) = w.claim_in("/src/cards", &Request::default());

        assert_eq!(text, "you are shepherd-caelum, over herds caelum, wise");
        assert_eq!(code, 0);
        assert_eq!(w.own_name().as_deref(), Some("shepherd-caelum"));
    }

    #[test]
    fn a_named_shepherds_record_comes_before_the_defaults_naming_the_same_pane() {
        let mut w = two_shepherds();
        record_in(&w, "w1:p1");
        record_as(&w, "shepherd-caelum", "w1:p1");
        w.procs.add(4242, "/usr/bin/claude", 1, 7);

        let (text, _) = w.claim_in("/src/cards", &Request::default());

        assert_eq!(text, "you are shepherd-caelum, over herds caelum, wise");
    }

    #[test]
    fn a_named_record_of_a_pane_since_named_another_shepherd_names_nothing() {
        let mut w = two_shepherds();
        record_as(&w, "shepherd-caelum", "w1:p1");
        w.procs.add(4242, "/usr/bin/claude", 1, 7);
        w.herdr =
            FakeHerdr::new(&[("w1", "main")]).with_live_agent(Some("shepherd"), None, "w1:p1");

        let (text, _) = w.claim_in("/tmp", &Request::default());

        assert_eq!(text, "you are shepherd, over herd cards");
        assert_eq!(w.own_name().as_deref(), Some("shepherd"));
    }

    #[test]
    fn claiming_a_name_retires_another_shepherds_record_of_this_pane_and_claude() {
        let mut w = two_shepherds();
        record_in(&w, "w1:p1");
        w.procs.add(4242, "/usr/bin/claude", 1, 7);
        let state = w.state.local_paths().state.to_path_buf();
        let request = Request {
            name: Some("caelum"),
            ..Request::default()
        };

        let (text, code) = w.claim_in("/tmp", &request);

        assert_eq!(text, "you are shepherd-caelum, over herds caelum, wise");
        assert_eq!(code, 0);
        assert!(!state.join("shepherd.json").exists());
        assert_eq!(w.state.shepherd().place(), None);
    }

    #[test]
    fn claiming_a_name_keeps_another_shepherds_record_of_another_pane() {
        let mut w = two_shepherds();
        record_in(&w, "w1:p7");
        w.procs.add(4242, "/usr/bin/claude", 1, 7);
        let request = Request {
            name: Some("caelum"),
            ..Request::default()
        };

        w.claim_in("/tmp", &request);

        assert!(w.state.shepherd().place().is_some());
    }

    #[test]
    fn a_record_whose_claude_and_shell_are_gone_names_nothing() {
        let w = two_shepherds();
        record_in(&w, "w1:p1");

        let (text, _) = w.claim_in("/src/caelum", &Request::default());

        assert_eq!(text, "you are shepherd-caelum, over herds caelum, wise");
    }

    #[test]
    fn a_cwd_whose_herds_disagree_or_no_herd_holds_asks_the_human_and_claims_nothing() {
        let w = two_shepherds();
        for (cwd, why) in [
            (
                "/src/cards",
                "the herds whose repo holds /src/cards name different shepherds",
            ),
            ("/tmp", "no herd's repo holds /tmp"),
        ] {
            let (text, code) = w.claim_in(cwd, &Request::default());

            assert_eq!(
                text,
                format!(
                    "can't tell which shepherd this session is: {why}\n  \
                     shepherd: over herd cards\n  \
                     shepherd-caelum: over herds caelum, wise\n\
                     ask the human which, then run loopherd shepherd claim --name <name>"
                ),
                "{cwd}"
            );
            assert_eq!(code, 3, "{cwd}");
            assert!(w.herdr.renames().is_empty(), "{cwd}");
        }
    }

    #[test]
    fn a_name_given_is_claimed_whatever_the_cwd() {
        let w = two_shepherds();
        for (name, expected) in [
            ("caelum", "you are shepherd-caelum, over herds caelum, wise"),
            (
                "shepherd-caelum",
                "you are shepherd-caelum, over herds caelum, wise",
            ),
            ("shepherd", "you are shepherd, over herd cards"),
            ("unused", "you are shepherd-unused, over no herds"),
        ] {
            let request = Request {
                name: Some(name),
                ..Request::default()
            };
            assert_eq!(w.claim_in("/tmp", &request), (expected.into(), 0), "{name}");
        }
    }

    #[test]
    fn a_name_that_cant_name_a_shepherd_is_refused() {
        let w = two_shepherds();
        let ground = w.ground("/tmp");
        let request = Request {
            name: Some("Bad"),
            ..Request::default()
        };

        let err = format!("{:#}", claim(&ground, &request).unwrap_err());

        assert!(err.contains("shepherd-<name> must match"), "{err}");
        assert!(w.herdr.renames().is_empty());
    }

    #[test]
    fn a_name_a_live_agent_holds_claims_nothing_and_offers_the_split() {
        let mut w = two_shepherds();
        w.herdr = FakeHerdr::new(&[("w1", "main")])
            .with_live_agent(None, None, "w1:p1")
            .with_live_agent(Some("shepherd-caelum"), None, "w8:p5");

        let (text, code) = w.claim_in("/src/caelum", &Request::default());

        assert_eq!(
            text,
            format!("shepherd-caelum is live in w8:p5, over herds caelum, wise\n{SPLIT_OFFER}")
        );
        assert_eq!(code, 4);
        assert!(w.herdr.renames().is_empty());
    }

    #[test]
    fn the_default_shepherds_record_of_a_claude_still_running_elsewhere_holds_its_name() {
        let mut w = World::new();
        w.herd("cards", "repo = \"/src/cards\"\n");
        record_in(&w, "w5:p2");
        w.procs.add(4242, "/usr/bin/claude", 1, 7);
        w.herdr.socket = Some("/run/other/herdr.sock".into());

        let (text, code) = w.claim_in("/src/cards", &Request::default());

        assert_eq!(
            text,
            format!(
                "shepherd is live in w5:p2 on {}, over herd cards\n{SPLIT_OFFER}",
                crate::herdr::fake::FAKE_SOCKET
            )
        );
        assert_eq!(code, 4);
    }

    fn caelum() -> Request<'static> {
        Request {
            name: Some("shepherd-caelum"),
            ..Request::default()
        }
    }

    #[test]
    fn a_named_shepherds_record_of_a_claude_running_in_another_unnamed_pane_holds_its_name() {
        let mut w = two_shepherds();
        record_as(&w, "shepherd-caelum", "w1:p7");
        w.procs.add(4242, "/usr/bin/claude", 1, 7);
        w.herdr = FakeHerdr::new(&[("w1", "main")])
            .with_live_agent(None, None, "w1:p1")
            .with_live_agent(None, None, "w1:p7");

        let (text, code) = w.claim_in("/tmp", &caelum());

        assert_eq!(
            text,
            format!("shepherd-caelum is live in w1:p7, over herds caelum, wise\n{SPLIT_OFFER}")
        );
        assert_eq!(code, HELD);
        assert_eq!(w.own_name(), None);
    }

    #[test]
    fn a_named_shepherd_whose_pane_went_unnamed_claims_its_name_again_by_its_record() {
        let mut w = two_shepherds();
        w.herdr = FakeHerdr::new(&[("w1", "main")]);
        let (text, code) = w.claim_in("/tmp", &caelum());
        assert!(text.contains("isn't named shepherd-caelum"), "{text}");
        assert_eq!(code, 0);
        record_as(&w, "shepherd-caelum", "w1:p1");
        w.procs.add(4242, "/usr/bin/claude", 1, 7);
        w.herdr = FakeHerdr::new(&[("w1", "main")]).with_live_agent(None, None, "w1:p1");

        let (text, code) = w.claim_in("/tmp", &caelum());

        assert_eq!(text, "you are shepherd-caelum, over herds caelum, wise");
        assert_eq!(code, 0);
        assert_eq!(w.own_name().as_deref(), Some("shepherd-caelum"));
    }

    #[test]
    fn a_named_shepherds_record_whose_claude_is_gone_holds_nothing() {
        let mut w = two_shepherds();
        record_as(&w, "shepherd-caelum", "w1:p7");
        w.herdr = FakeHerdr::new(&[("w1", "main")])
            .with_live_agent(None, None, "w1:p1")
            .with_live_agent(None, None, "w1:p7");

        let (_, code) = w.claim_in("/tmp", &caelum());

        assert_eq!(code, 0);
        assert_eq!(w.own_name().as_deref(), Some("shepherd-caelum"));
    }

    #[test]
    fn a_named_shepherds_record_of_a_pane_since_named_another_shepherd_holds_nothing() {
        let mut w = two_shepherds();
        record_as(&w, "shepherd-caelum", "w1:p7");
        w.procs.add(4242, "/usr/bin/claude", 1, 7);
        w.herdr = FakeHerdr::new(&[("w1", "main")])
            .with_live_agent(None, None, "w1:p1")
            .with_live_agent(Some("shepherd"), None, "w1:p7");

        let (_, code) = w.claim_in("/tmp", &caelum());

        assert_eq!(code, 0);
        assert_eq!(w.own_name().as_deref(), Some("shepherd-caelum"));
    }

    #[test]
    fn a_name_this_pane_already_holds_is_claimed() {
        let mut w = World::new();
        w.herd("cards", "repo = \"/src/cards\"\n");
        w.herdr =
            FakeHerdr::new(&[("w1", "main")]).with_live_agent(Some("shepherd"), None, "w1:p1");

        let (text, code) = w.claim_in("/src/cards", &Request::default());

        assert_eq!(
            (text.as_str(), code),
            ("you are shepherd, over herd cards", 0)
        );
    }

    #[test]
    fn a_record_of_another_pane_whose_claude_is_gone_holds_nothing() {
        let mut w = World::new();
        w.herd("cards", "repo = \"/src/cards\"\n");
        record_in(&w, "w1:p7");
        w.herdr = FakeHerdr::new(&[("w1", "main")])
            .with_live_agent(None, None, "w1:p1")
            .with_live_agent(None, None, "w1:p7");

        let (text, code) = w.claim_in("/src/cards", &Request::default());

        assert_eq!(
            (text.as_str(), code),
            ("you are shepherd, over herd cards", 0)
        );
    }

    #[test]
    fn the_default_shepherds_record_of_a_pane_since_named_another_shepherd_is_not_the_default() {
        let mut w = two_shepherds();
        record_in(&w, "w1:p1");
        w.procs.add(4242, "/usr/bin/claude", 1, 7);
        w.herdr = FakeHerdr::new(&[("w1", "main")]).with_live_agent(
            Some("shepherd-caelum"),
            None,
            "w1:p1",
        );

        let (text, _) = w.claim_in("/tmp", &Request::default());
        assert_eq!(text, "you are shepherd-caelum, over herds caelum, wise");

        let mut other = two_shepherds();
        record_in(&other, "w1:p7");
        other.procs.add(4242, "/usr/bin/claude", 1, 7);
        other.herdr = FakeHerdr::new(&[("w1", "main")])
            .with_live_agent(None, None, "w1:p1")
            .with_live_agent(Some("shepherd-caelum"), None, "w1:p7");
        let request = Request {
            name: Some("shepherd"),
            ..Request::default()
        };
        let (text, code) = other.claim_in("/src/cards/x", &request);
        assert_eq!(
            (text.as_str(), code),
            ("you are shepherd, over herd cards", 0)
        );
    }

    fn untested(why: &str) -> String {
        format!(
            "can't tell whether a live shepherd already runs: herdr can't be read: {why}; \
             nothing was claimed, so ask the human before acting as the shepherd, and run this \
             again once herdr answers"
        )
    }

    #[test]
    fn an_unreadable_herdr_claims_nothing_and_exits_6() {
        let w = World::new();
        w.herd("cards", "repo = \"/src/cards\"\n");
        w.herdr.set_unreachable(true);
        let named = Request {
            name: Some("shepherd"),
            ..Request::default()
        };

        for request in [Request::default(), named, split(&["cards".into()], None)] {
            let (text, code) = w.claim_in("/src/cards", &request);

            assert_eq!(text, untested("herdr server not running"));
            assert_eq!(code, 6);
        }
        assert_eq!(file(&w, "cards"), "repo = \"/src/cards\"\n");
    }

    #[test]
    fn a_failed_read_of_the_recorded_shell_claims_nothing_and_exits_6() {
        for recorded in ["w1:p1", "w1:p2"] {
            let mut w = World::new();
            w.herd("cards", "repo = \"/src/cards\"\n");
            restarted_in_its_shell(&mut w, recorded);
            w.herdr.fail_shell_pid = true;

            let (text, code) = w.claim_in("/src/cards", &Request::default());

            assert_eq!(text, untested("herdr pane process-info failed"));
            assert_eq!(code, 6, "{recorded}");
            assert!(w.herdr.renames().is_empty(), "{recorded}");
        }
    }

    #[test]
    fn a_recorded_shell_still_in_this_pane_names_the_session_after_a_claude_restart() {
        let mut w = two_shepherds();
        restarted_in_its_shell(&mut w, "w1:p1");

        let (text, code) = w.claim_in("/src/caelum", &Request::default());

        assert_eq!(text, "you are shepherd, over herd cards");
        assert_eq!(code, 0);
    }

    #[test]
    fn a_recorded_shell_still_in_another_pane_holds_the_default_name() {
        let mut w = World::new();
        w.herd("cards", "repo = \"/src/cards\"\n");
        restarted_in_its_shell(&mut w, "w1:p2");

        let (text, code) = w.claim_in("/src/cards", &Request::default());

        assert_eq!(
            text,
            format!("shepherd is live in w1:p2, over herd cards\n{SPLIT_OFFER}")
        );
        assert_eq!(code, 4);
    }

    #[test]
    fn a_pid_reused_since_the_record_names_and_holds_nothing() {
        let reused = PANE_SHELL.start + 1;
        let mut w = two_shepherds();
        restarted_in_its_shell(&mut w, "w1:p1");
        w.procs.add(PANE_SHELL.pid, "/bin/bash", 1, reused);
        w.procs.add(4242, "/usr/bin/claude", 1, 8);

        let (text, _) = w.claim_in("/src/caelum", &Request::default());

        assert_eq!(text, "you are shepherd-caelum, over herds caelum, wise");

        let mut w = World::new();
        w.herd("cards", "repo = \"/src/cards\"\n");
        restarted_in_its_shell(&mut w, "w1:p2");
        w.procs.add(PANE_SHELL.pid, "/bin/bash", 1, reused);
        w.procs.add(4242, "/usr/bin/claude", 1, 8);

        let (text, code) = w.claim_in("/src/cards", &Request::default());

        assert_eq!(text, "you are shepherd, over herd cards");
        assert_eq!(code, 0);
    }

    const CANT_FIND: &str = "tell the human the view's s can't find you";

    #[test]
    fn a_pending_start_already_under_the_name_is_claimed_without_a_wait() {
        let mut w = World::new();
        w.herd("cards", "repo = \"/src/cards\"\n");
        w.herdr = FakeHerdr::new(&[("w1", "main")]).with_starting_agent("shepherd", "w1:p1");
        w.herdr.resume_settles_after = None;
        let slept = std::cell::Cell::new(0);
        let sleep = |_| slept.set(slept.get() + 1);
        let mut ground = w.ground("/src/cards");
        ground.sleep = &sleep;

        let claimed = claim(&ground, &Request::default()).unwrap();

        assert_eq!(claimed, ("you are shepherd, over herd cards".into(), 0));
        assert_eq!(slept.get(), 0);
    }

    #[test]
    fn a_pending_start_under_another_name_is_renamed_once_it_clears() {
        let mut w = World::new();
        w.herd("cards", "repo = \"/src/cards\"\n");
        w.herdr = FakeHerdr::new(&[("w1", "main")]).with_starting_agent("lh-1", "w1:p1");
        w.herdr.resume_settles_after = None;
        let sleep = |_| w.herdr.settle();
        let mut ground = w.ground("/src/cards");
        ground.sleep = &sleep;

        let claimed = claim(&ground, &Request::default()).unwrap();

        assert_eq!(claimed, ("you are shepherd, over herd cards".into(), 0));
        assert_eq!(w.herdr.renames().len(), 2);
        assert_eq!(w.own_name().as_deref(), Some("shepherd"));
    }

    #[test]
    fn a_start_still_pending_after_a_minute_warns_and_carries_on() {
        let mut w = World::new();
        w.herd("cards", "repo = \"/src/cards\"\n");
        w.herdr = FakeHerdr::new(&[("w1", "main")]).with_starting_agent("lh-1", "w1:p1");
        w.herdr.resume_settles_after = None;
        let slept = std::cell::Cell::new(Duration::ZERO);
        let sleep = |d| slept.set(slept.get() + d);
        let mut ground = w.ground("/src/cards");
        ground.sleep = &sleep;

        let (text, code) = claim(&ground, &Request::default()).unwrap();

        assert_eq!(
            text,
            format!(
                "warning: this pane isn't named shepherd: herdr kept its start pending for a \
                 minute; {CANT_FIND}\nyou are shepherd, over herd cards"
            )
        );
        assert_eq!(code, 0);
        assert_eq!(slept.get(), Duration::from_secs(60));
        assert_eq!(w.herdr.renames().len(), 1);
    }

    #[test]
    fn a_name_taken_while_the_start_was_pending_stops_the_session() {
        let mut w = World::new();
        w.herd("cards", "repo = \"/src/cards\"\n");
        w.herdr = FakeHerdr::new(&[("w1", "main")]).with_starting_agent("lh-1", "w1:p1");
        w.herdr.resume_settles_after = None;
        let sleep = |_| {
            w.herdr.resume_agent("shepherd", "s2", "w8:p5");
            w.herdr.settle();
        };
        let mut ground = w.ground("/src/cards");
        ground.sleep = &sleep;

        let (text, code) = claim(&ground, &Request::default()).unwrap();

        assert_eq!(
            text,
            "herdr refused the name shepherd: agent name shepherd is already used by pane \
             w8:p5; another shepherd already runs there, so stop and tell the human"
        );
        assert_eq!(code, 5);
    }

    #[test]
    fn any_other_rename_failure_warns_and_carries_on() {
        let mut w = World::new();
        w.herd("cards", "repo = \"/src/cards\"\n");
        w.herdr = FakeHerdr::new(&[("w1", "main")]);

        let (text, code) = w.claim_in("/src/cards", &Request::default());

        assert_eq!(
            text,
            format!(
                "warning: this pane isn't named shepherd: herdr agent rename: agent w1:p1 not \
                 found (agent_not_found); {CANT_FIND}\nyou are shepherd, over herd cards"
            )
        );
        assert_eq!(code, 0);
    }

    /// The default shepherd is live in `w8:p5` over herds `cards` and `docs`.
    fn a_live_default() -> World {
        let mut w = World::new();
        w.herd("cards", "repo = \"/src/cards\"\n");
        w.herd("docs", "repo = \"/src/docs\"\n");
        w.herdr = FakeHerdr::new(&[("w1", "main")])
            .with_live_agent(None, None, "w1:p1")
            .with_live_agent(Some("shepherd"), None, "w8:p5");
        w
    }

    fn split<'a>(herds: &'a [String], name: Option<&'a str>) -> Request<'a> {
        Request { split: herds, name }
    }

    fn file(w: &World, herd: &str) -> String {
        fs::read_to_string(w.paths.herds_dir().join(format!("{herd}.toml"))).unwrap()
    }

    #[test]
    fn a_split_of_one_herd_names_its_shepherd_after_it_and_claims_that() {
        let w = a_live_default();

        let (text, code) = w.claim_in("/src/docs", &split(&["docs".into()], None));

        assert_eq!(
            text,
            "docs: shepherd = \"docs\" (was shepherd)\nyou are shepherd-docs, over herd docs"
        );
        assert_eq!(code, 0);
        assert_eq!(
            file(&w, "docs"),
            "repo = \"/src/docs\"\nshepherd = \"docs\"\n"
        );
        assert_eq!(file(&w, "cards"), "repo = \"/src/cards\"\n");
        assert_eq!(w.own_name().as_deref(), Some("shepherd-docs"));
    }

    #[test]
    fn a_split_of_several_herds_takes_the_name_given() {
        let w = a_live_default();
        let herds = ["cards".to_string(), "docs".to_string()];

        let (text, code) = w.claim_in("/src/docs", &split(&herds, Some("both")));

        assert_eq!(
            text,
            "cards: shepherd = \"both\" (was shepherd)\n\
             docs: shepherd = \"both\" (was shepherd)\n\
             you are shepherd-both, over herds cards, docs"
        );
        assert_eq!(code, 0);
    }

    #[test]
    fn a_split_it_cant_make_writes_nothing() {
        let w = a_live_default();
        w.herdr.resume_agent("shepherd-docs", "s3", "w2:p2");
        w.herdr.settle();
        let both = ["cards".to_string(), "docs".to_string()];
        for (herds, name, expected) in [
            (
                &both[..],
                None,
                "name the new shepherd with --name when more than one herd moves",
            ),
            (&["nope".to_string()][..], None, "no herd nope"),
            (
                &both[..],
                Some("shepherd"),
                "a split names a new shepherd, so --name can't be shepherd",
            ),
            (&both[..], Some("Bad"), "shepherd-<name> must match"),
        ] {
            let ground = w.ground("/src/docs");
            let err = format!("{:#}", claim(&ground, &split(herds, name)).unwrap_err());
            assert!(err.contains(expected), "{herds:?} {name:?}: {err}");
        }
        let (text, code) = w.claim_in("/src/docs", &split(&["docs".into()], None));
        assert_eq!(
            text,
            "shepherd-docs is live in w2:p2; split to another name with --name <name>"
        );
        assert_eq!(code, 4);
        assert_eq!(file(&w, "docs"), "repo = \"/src/docs\"\n");
        assert_eq!(file(&w, "cards"), "repo = \"/src/cards\"\n");
        assert!(w.herdr.renames().is_empty());
    }

    #[test]
    fn a_split_whose_name_is_taken_at_the_rename_prints_how_to_undo_its_keys() {
        let mut w = two_shepherds();
        w.herdr = FakeHerdr::new(&[("w1", "main")]).with_starting_agent("lh-1", "w1:p1");
        w.herdr.resume_settles_after = None;
        let sleep = |_| {
            w.herdr.resume_agent("shepherd-both", "s2", "w8:p5");
            w.herdr.settle();
        };
        let mut ground = w.ground("/src/cards");
        ground.sleep = &sleep;
        let herds = ["cards".to_string(), "wise".to_string()];

        let (text, code) = claim(&ground, &split(&herds, Some("both"))).unwrap();

        assert_eq!(
            text,
            "cards: shepherd = \"both\" (was shepherd)\n\
             wise: shepherd = \"both\" (was shepherd-caelum)\n\
             herdr refused the name shepherd-both: agent name shepherd-both is already used by \
             pane w8:p5; another shepherd already runs there, so stop and tell the human\n\
             shepherd-both, live in w8:p5, is now over these herds; only if the human confirms it \
             shouldn't keep them, undo the split with:\n  \
             loopherd herd unset cards shepherd\n  \
             loopherd herd set wise shepherd caelum"
        );
        assert_eq!(code, 5);
    }

    #[test]
    fn a_split_that_loses_to_the_same_split_leaves_its_herds_to_the_winner_unless_the_human_says() {
        let mut w = two_shepherds();
        w.herdr = FakeHerdr::new(&[("w1", "main")])
            .with_starting_agent("lh-1", "w1:p1")
            .with_live_agent(None, None, "w8:p5");
        w.herdr.resume_settles_after = None;
        let herds = ["cards".to_string()];
        let rival = Ground {
            pane: Some("w8:p5"),
            ..w.ground("/src/cards")
        };
        let sleep = |_| {
            let (text, code) = claim(&rival, &split(&herds, Some("both"))).unwrap();
            assert_eq!(code, 0, "{text}");
            w.herdr.settle();
        };
        let mut ground = w.ground("/src/cards");
        ground.sleep = &sleep;

        let (text, code) = claim(&ground, &split(&herds, Some("both"))).unwrap();

        assert!(
            text.ends_with(
                "\nshepherd-both, live in w8:p5, is now over these herds; only if the human \
                 confirms it shouldn't keep them, undo the split with:\n  \
                 loopherd herd unset cards shepherd"
            ),
            "{text}"
        );
        assert_eq!(code, 5);
        assert_eq!(
            file(&w, "cards"),
            "repo = \"/src/cards\"\nshepherd = \"both\"\n"
        );
    }

    #[test]
    fn undoing_a_split_leaves_out_a_herd_that_already_named_the_new_shepherd() {
        for (herds, undone) in [
            (vec!["cards".to_string(), "caelum".into()], &["cards"][..]),
            (vec!["caelum".to_string()], &[]),
        ] {
            let mut w = two_shepherds();
            w.herdr = FakeHerdr::new(&[("w1", "main")]).with_starting_agent("lh-1", "w1:p1");
            w.herdr.resume_settles_after = None;
            let sleep = |_| {
                w.herdr.resume_agent("shepherd-caelum", "s2", "w8:p5");
                w.herdr.settle();
            };
            let mut ground = w.ground("/src/cards");
            ground.sleep = &sleep;

            let (text, code) = claim(&ground, &split(&herds, Some("caelum"))).unwrap();

            let commands: Vec<&str> = text
                .lines()
                .filter_map(|l| l.strip_prefix("  loopherd herd unset "))
                .filter_map(|l| l.strip_suffix(" shepherd"))
                .collect();
            assert_eq!(commands, undone, "{text}");
            assert_eq!(
                text.contains("undo the split"),
                !undone.is_empty(),
                "{text}"
            );
            assert!(!text.contains("loopherd herd set"), "{text}");
            assert_eq!(code, 5);
        }
    }

    #[test]
    fn a_split_that_fails_partway_names_what_it_wrote_and_how_to_undo_it() {
        let w = a_live_default();
        fs::create_dir(w.paths.herds_dir().join(".docs.toml.lock")).unwrap();
        let herds = ["cards".to_string(), "docs".to_string()];
        let ground = w.ground("/src/docs");

        let err = format!(
            "{:#}",
            claim(&ground, &split(&herds, Some("both"))).unwrap_err()
        );

        assert!(
            err.starts_with("wrote only cards: shepherd = \"both\" (was shepherd): "),
            "{err}"
        );
        assert!(err.contains(".docs.toml.lock"), "{err}");
        assert!(
            err.ends_with(
                "\nonly if the human confirms no live shepherd-both should keep these herds, \
                 undo the split with:\n  loopherd herd unset cards shepherd"
            ),
            "{err}"
        );
        assert_eq!(
            file(&w, "cards"),
            "repo = \"/src/cards\"\nshepherd = \"both\"\n"
        );
        assert_eq!(file(&w, "docs"), "repo = \"/src/docs\"\n");
        assert!(w.herdr.renames().is_empty());
    }

    #[test]
    fn a_split_that_cant_read_the_herds_back_names_what_it_wrote_and_how_to_undo_it() {
        use std::os::unix::fs::PermissionsExt;
        let w = a_live_default();
        let (herds, _) = crate::herd::shepherds(&w.paths).unwrap();
        let dir = w.paths.herds_dir();
        let mode = |mode| fs::set_permissions(&dir, fs::Permissions::from_mode(mode)).unwrap();
        // Its files can still be read and written, but not listed.
        mode(0o300);
        let moved = ["docs".to_string()];

        let split = split_off(&w.ground("/src/docs"), &split(&moved, None), &herds);
        mode(0o700);

        let err = format!("{:#}", split.unwrap_err());
        assert!(
            err.starts_with(
                "wrote docs: shepherd = \"docs\" (was shepherd), but can't read the herds back, \
                 so this pane isn't named shepherd-docs: "
            ),
            "{err}"
        );
        assert!(err.contains(&dir.display().to_string()), "{err}");
        assert!(
            err.ends_with(
                "\nonly if the human confirms no live shepherd-docs should keep these herds, \
                 undo the split with:\n  loopherd herd unset docs shepherd"
            ),
            "{err}"
        );
        assert_eq!(
            file(&w, "docs"),
            "repo = \"/src/docs\"\nshepherd = \"docs\"\n"
        );
        assert!(w.herdr.renames().is_empty());
    }

    #[test]
    fn a_herd_file_that_isnt_toml_is_warned_of_and_left_out() {
        let w = World::new();
        w.herd("cards", "repo = \"/src/cards\"\n");
        w.herd("broken", "repo = ");

        let (text, code) = w.claim_in("/src/cards", &Request::default());

        let (warning, claimed) = text.split_once('\n').unwrap();
        assert!(
            warning.starts_with("warning: invalid broken.toml: "),
            "{warning}"
        );
        assert!(warning.ends_with("; its shepherd is unknown"), "{warning}");
        assert_eq!(claimed, "you are shepherd, over herd cards");
        assert_eq!(code, 0);
    }

    #[test]
    fn an_invalid_herd_files_shepherd_still_counts_but_it_cant_be_split_off() {
        let w = World::new();
        w.herd("cards", "repo = \"/src/cards\"\n");
        let broken = "repo = \"/src/caelum\"\nshepherd = \"caelum\"\nstalled_after = 0\n";
        w.herd("caelum", broken);

        let (text, code) = w.claim_in("/src/caelum", &Request::default());

        let (warning, claimed) = text.split_once('\n').unwrap();
        assert!(
            warning.starts_with("warning: invalid caelum.toml: "),
            "{warning}"
        );
        assert_eq!(claimed, "you are shepherd-caelum, over herd caelum");
        assert_eq!(code, 0);

        let ground = w.ground("/src/caelum");
        let herds = ["cards".to_string(), "caelum".to_string()];
        let err = format!(
            "{:#}",
            claim(&ground, &split(&herds, Some("both"))).unwrap_err()
        );
        assert!(
            err.starts_with("herd caelum is invalid, so it can't move: "),
            "{err}"
        );
        assert_eq!(file(&w, "cards"), "repo = \"/src/cards\"\n");
    }

    /// The default shepherd's record: its Claude, pid 4242 started at 7, in `pane`.
    fn record_in(w: &World, pane: &str) {
        record_as(w, SHEPHERD, pane);
    }

    /// The default shepherd's record in `pane`, whose Claude is gone but whose
    /// shell runs on under a new, unnamed Claude.
    fn restarted_in_its_shell(w: &mut World, pane: &str) {
        let herdr = FakeHerdr::new(&[("w1", "main")]).with_live_agent(None, None, "w1:p1");
        w.herdr = match pane {
            "w1:p1" => herdr,
            _ => herdr.with_live_agent(None, None, pane),
        };
        while w.herdr.add_tab("w1", "main", Path::new("/src"), true) != pane {}
        w.herdr.set_shell_pid(pane, Some(PANE_SHELL.pid));
        w.procs
            .add(PANE_SHELL.pid, "/bin/bash", 1, PANE_SHELL.start);
        record_with_shell(w, SHEPHERD, pane, Some(PANE_SHELL));
    }

    /// `name`'s record: its Claude, pid 4242 started at 7, in `pane`.
    fn record_as(w: &World, name: &str, pane: &str) {
        record_with_shell(w, name, pane, None);
    }

    fn record_with_shell(w: &World, name: &str, pane: &str, shell: Option<Process>) {
        let place = crate::shepherd_resume::Place {
            pane: pane.into(),
            socket: crate::herdr::fake::FAKE_SOCKET.into(),
            process: crate::ledger::Process {
                pid: 4242,
                start: 7,
            },
        };
        let at = humantime::parse_rfc3339("2026-12-18T09:00:00Z").unwrap();
        let state = w.state.as_shepherd(name);
        state.shepherd().record(&place, shell, "s1", at).unwrap();
    }

    #[test]
    fn a_watch_resolves_its_name_as_a_claim_does_and_renames_nothing() {
        let mut w = two_shepherds();
        let in_pane = w.ground("/src/caelum");
        assert_eq!(watching(&in_pane).unwrap(), "shepherd-caelum");

        w.herdr = FakeHerdr::new(&[("w1", "main")]).with_live_agent(
            Some("shepherd-caelum"),
            None,
            "w1:p1",
        );
        assert_eq!(
            watching(&w.ground("/src/elsewhere")).unwrap(),
            "shepherd-caelum"
        );
        let outside_herdr = Ground {
            pane: None,
            ..w.ground("/src/cards/sub")
        };
        let refused = watching(&outside_herdr).err().unwrap();

        assert_eq!(
            format!("{refused:#}"),
            "can't tell which shepherd this session is: the herds whose repo holds \
             /src/cards/sub name different shepherds; run loopherd shepherd claim in \
             the shepherd's pane first"
        );
        assert!(w.herdr.renames().is_empty());
    }

    #[test]
    fn a_watch_with_herdr_unread_is_the_default_until_a_herd_file_names_a_shepherd() {
        let w = World::new();
        w.herd("cards", "repo = \"/src/cards\"\n");
        w.herdr.set_unreachable(true);
        assert_eq!(watching(&w.ground("/src/cards")).unwrap(), "shepherd");

        w.herd("caelum", "repo = \"/src/caelum\"\nshepherd = \"caelum\"\n");
        let refused = watching(&w.ground("/src/caelum")).err().unwrap();
        assert!(
            format!("{refused:#}").starts_with("can't tell which shepherd this session is: "),
            "{refused:#}"
        );
    }

    #[test]
    fn a_pane_is_a_named_shepherds_only_while_herdr_names_it_one() {
        let herdr = FakeHerdr::new(&[("w1", "main")])
            .with_live_agent(Some("shepherd-caelum"), None, "w1:p1")
            .with_live_agent(Some("shepherd"), None, "w1:p2")
            .with_live_agent(Some("shepherd-NOT"), None, "w1:p3")
            .with_live_agent(Some("lh-7"), None, "w1:p4");
        let agents = herdr.agents().unwrap();

        let named: Vec<Option<String>> = ["w1:p1", "w1:p2", "w1:p3", "w1:p4", "w1:p9"]
            .into_iter()
            .map(|pane| named_shepherd(&agents, pane))
            .collect();

        assert_eq!(
            named,
            [Some("shepherd-caelum".to_string()), None, None, None, None]
        );
    }
}
