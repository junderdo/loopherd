//! `loopherd herd remove`: delete a finished herd and its members' history.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::authority::{Emptied, Gates, Handoffs, Herds, Paused, Stored};
use crate::herdr::Herdr;
use crate::ledger::{AgentRecord, Ledger, herd_runs, hosted_here};
use crate::report;
use crate::retire::open_tab;

/// Where a removed herd's records are: its definition and prompts, its
/// members' mailboxes, under `reports`, and their handoffs and the herd's
/// pause and gate runs, in their stores.
pub struct Records<'a> {
    pub herds: &'a dyn Herds,
    pub reports: &'a Path,
    pub handoffs: &'a dyn Handoffs,
    pub paused: &'a dyn Paused,
    pub gates: &'a dyn Gates,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct Removal {
    /// Print what would go and change nothing.
    pub dry_run: bool,
    /// Keep the ledger entries, mailboxes and gate runs, so `stats` still counts them.
    pub keep_history: bool,
}

/// Removes `herd`'s file, its lead's and templates' prompts, its pause, its
/// gate runs unless keeping history, every run of it in the ledger, archived ones included, and the mailboxes
/// and handoffs of names left with no run, from `records`, pushing
/// a line per thing removed or kept to `out`, including before an error. Refuses,
/// changing nothing, while any member is not retired, ran on another herdr
/// session, or herdr may still show its agent or pane, or herdr can't say.
/// Stats every file before deleting any. Never touches worktrees, branches
/// or tabs. `home` expands a leading `~` in a prompt file's name.
pub fn remove(
    home: &Path,
    herdr: &dyn Herdr,
    ledger: &mut dyn Ledger,
    records: &Records,
    herd: &str,
    how: Removal,
    out: &mut Vec<String>,
) -> Result<()> {
    let definition = records.herds.stored(herd)?;
    let entries = ledger.entries()?;
    let members: Vec<&AgentRecord> = entries
        .values()
        .filter(|r| r.herd.as_deref() == Some(herd))
        .collect();
    let runs = herd_runs(&entries, herd);
    let trimmed = runs.trimmed;
    if definition.is_none() && runs.gone.is_empty() && trimmed.is_empty() {
        bail!(
            "no herd {herd}: no {} and no ledger entries",
            records.herds.location(herd)?.display()
        );
    }
    refuse_open(herdr, herd, &entries, &members, ledger.host())?;
    if records
        .reports
        .symlink_metadata()
        .is_ok_and(|m| m.is_symlink())
    {
        bail!("refused: {} is a symlink", records.reports.display());
    }
    records.handoffs.refuse_links(&[])?;

    let known_by_entries_alone = definition.is_none() && !how.keep_history;
    let mut own = vec![];
    if let Some(definition) = definition {
        for prompt in records.herds.own_prompts(herd, home) {
            match prompt {
                Ok(prompt) => own.push(Doomed::Herd(prompt)),
                Err(kept) => out.push(format!("kept {kept}")),
            }
        }
        own.push(Doomed::Herd(definition));
    }
    let mailboxes = !how.keep_history;
    if mailboxes {
        records.gates.stored(herd)?;
    }
    let names = match mailboxes {
        true => runs.gone,
        false => members
            .iter()
            .filter(|r| !holds_another_run(r, herd))
            .map(|r| r.name.clone())
            .collect(),
    };
    for doomed in member_files(records, &names, mailboxes)? {
        if let Doomed::File(path) = doomed {
            present(&path)?;
        }
    }
    records.paused.stored(herd)?;
    records.handoffs.refuse_links(&names)?;
    for dir in mailbox_dirs(records, &names, mailboxes) {
        if dir.symlink_metadata().is_ok_and(|m| m.is_symlink()) {
            bail!("refused: {} is a symlink", dir.display());
        }
    }

    let verb = if how.dry_run {
        "would remove"
    } else {
        "removed"
    };
    let trim_line =
        |n: &String| format!("{verb} {herd}'s runs from ledger entry {n}; its other runs stay");
    let before_entries = |out: &mut Vec<String>| {
        if !how.keep_history {
            delete_gates(records, herd, verb, how, out)?;
        }
        if known_by_entries_alone {
            delete_pause(records, herd, verb, how, out)?;
        }
        Ok(())
    };
    if how.dry_run || (names.is_empty() && trimmed.is_empty()) {
        delete_members(records, &names, mailboxes, verb, how, out)?;
        before_entries(out)?;
        if mailboxes {
            out.extend(names.iter().map(|n| format!("{verb} ledger entry {n}")));
            out.extend(trimmed.iter().map(trim_line));
        }
    } else if how.keep_history {
        for name in &names {
            ledger
                .update(name, &mut |record| {
                    if record.herd.as_deref() != Some(herd)
                        || !record.retired
                        || holds_another_run(record, herd)
                    {
                        return Ok(());
                    }
                    delete_members(records, std::slice::from_ref(name), false, verb, how, out)
                })
                .context("ledger")?;
        }
    } else {
        let removed = ledger
            .remove_herd(herd, &mut |names| {
                delete_members(records, names, true, verb, how, out)?;
                before_entries(out)
            })
            .context("ledger")?;
        out.extend(
            removed
                .gone
                .iter()
                .map(|n| format!("{verb} ledger entry {n}")),
        );
        out.extend(removed.trimmed.iter().map(trim_line));
    }
    if how.keep_history {
        let kept = |n: &String| format!("kept {herd}'s runs in ledger entry {n}");
        out.extend(trimmed.iter().map(kept));
    }
    if !known_by_entries_alone {
        delete_pause(records, herd, verb, how, out)?;
    }
    delete_all(&own, records, verb, how, out)
}

/// Whether `record` keeps a run when `herd`'s go, so its name keeps its files.
fn holds_another_run(record: &AgentRecord, herd: &str) -> bool {
    record
        .earlier
        .iter()
        .any(|r| r.herd.as_deref() != Some(herd))
}

/// Fails naming each member that is not retired or that herdr shows open,
/// with the command that closes it. `host` labels this machine.
pub(super) fn refuse_open(
    herdr: &dyn Herdr,
    herd: &str,
    entries: &BTreeMap<String, AgentRecord>,
    members: &[&AgentRecord],
    host: Option<&str>,
) -> Result<()> {
    let mut open = Vec::new();
    let mut here = None;
    for member in members {
        let fix = match (member.retired, &member.socket) {
            (false, _) => Some(format!(
                "loopherd retire --close {}  # not retired",
                member.name
            )),
            (true, Some(socket)) => match here.get_or_insert_with(|| herdr.socket()) {
                None => bail!(
                    "refused: can't ask herdr whether {}'s tab is closed: \
                     herdr didn't say which session it runs",
                    member.name
                ),
                Some(here) if here != socket => Some(format!(
                    "loopherd retire --close {}  # on herdr session {}, not this one; run it there",
                    member.name,
                    socket.display()
                )),
                Some(_) => open_tab_of(herdr, member, entries, host)?,
            },
            (true, None) => open_tab_of(herdr, member, entries, host)?,
        };
        if let Some(line) = fix {
            open.push(format!("\n  {line}"));
        }
    }
    if !open.is_empty() {
        bail!(
            "refused: {herd} has members still open; close each first:{}",
            open.concat()
        );
    }
    Ok(())
}

fn open_tab_of(
    herdr: &dyn Herdr,
    member: &AgentRecord,
    entries: &BTreeMap<String, AgentRecord>,
    host: Option<&str>,
) -> Result<Option<String>> {
    let mut others = hosted_here(entries.clone(), host);
    others.remove(&member.name);
    open_tab(herdr, member, &others).with_context(|| {
        format!(
            "refused: can't ask herdr whether {}'s tab is closed",
            member.name
        )
    })
}

/// A file a removal deletes: a mailbox by its path, or a herd, prompt,
/// handoff, pause or gate file through its store.
enum Doomed {
    File(PathBuf),
    Herd(Stored),
    Handoff(Stored),
    Pause(Stored),
    Gate(Stored),
}

impl std::fmt::Display for Doomed {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Doomed::File(path) => write!(f, "{}", path.display()),
            Doomed::Herd(stored)
            | Doomed::Handoff(stored)
            | Doomed::Pause(stored)
            | Doomed::Gate(stored) => write!(f, "{stored}"),
        }
    }
}

/// Each member's handoffs there are, after its mailbox when `mailboxes`.
fn member_files(records: &Records, names: &[String], mailboxes: bool) -> Result<Vec<Doomed>> {
    let mut files = Vec::new();
    for name in names {
        if mailboxes {
            let reports = records.reports;
            files.push(Doomed::File(report::local::mailbox(reports, name)));
            files.push(Doomed::File(report::local::flat_mailbox(reports, name)));
        }
        let handoffs = records.handoffs.stored(name)?;
        files.extend(handoffs.into_iter().map(Doomed::Handoff));
    }
    Ok(files)
}

/// Each member's mailbox dir when `mailboxes`.
fn mailbox_dirs(records: &Records, names: &[String], mailboxes: bool) -> Vec<PathBuf> {
    names
        .iter()
        .filter(|_| mailboxes)
        .map(|n| report::local::mailbox_dir(records.reports, n))
        .collect()
}

/// Deletes each member's files, then its handoff and mailbox dirs once empty.
fn delete_members(
    records: &Records,
    names: &[String],
    mailboxes: bool,
    verb: &str,
    how: Removal,
    out: &mut Vec<String>,
) -> Result<()> {
    delete_all(
        &member_files(records, names, mailboxes)?,
        records,
        verb,
        how,
        out,
    )?;
    for name in names {
        match records.handoffs.remove_dir(name, how.dry_run)? {
            Emptied::Absent => {}
            Emptied::Removed(dir) => out.push(format!("{verb} {dir}")),
            Emptied::KeptNotEmpty(dir) => out.push(format!("kept {dir}: not empty")),
        }
    }
    for dir in mailbox_dirs(records, names, mailboxes) {
        if !present(&dir)? {
            continue;
        }
        if !how.dry_run {
            match std::fs::remove_dir(&dir) {
                Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty => {
                    out.push(format!("kept {}: not empty", dir.display()));
                    continue;
                }
                removed => removed.with_context(|| format!("remove {}", dir.display()))?,
            }
        }
        out.push(format!("{verb} {}", dir.display()));
    }
    Ok(())
}

/// Deletes `herd`'s gate runs, read afresh. Call before dropping its ledger
/// entries, all a rerun may know the herd by.
fn delete_gates(
    records: &Records,
    herd: &str,
    verb: &str,
    how: Removal,
    out: &mut Vec<String>,
) -> Result<()> {
    let gates = records.gates.stored(herd)?;
    let gates: Vec<Doomed> = gates.into_iter().map(Doomed::Gate).collect();
    delete_all(&gates, records, verb, how, out)
}

/// Lifts `herd`'s pause, read afresh. While the herd file is there, call only
/// once the ledger entries are dropped, so a failure can't let `feed` start members.
fn delete_pause(
    records: &Records,
    herd: &str,
    verb: &str,
    how: Removal,
    out: &mut Vec<String>,
) -> Result<()> {
    let pause = records.paused.stored(herd)?.map(Doomed::Pause);
    delete_all(pause.as_slice(), records, verb, how, out)
}

/// Stats every path before deleting any; the stores' files were found there.
fn delete_all(
    doomed: &[Doomed],
    records: &Records,
    verb: &str,
    how: Removal,
    out: &mut Vec<String>,
) -> Result<()> {
    let mut found = vec![];
    for doomed in doomed {
        let there = match doomed {
            Doomed::File(path) => present(path)?,
            Doomed::Herd(stored) => stored.exists()?,
            Doomed::Handoff(_) | Doomed::Pause(_) | Doomed::Gate(_) => true,
        };
        if there {
            found.push(doomed);
        }
    }
    for doomed in found {
        if !how.dry_run {
            match doomed {
                Doomed::File(path) => std::fs::remove_file(path)
                    .with_context(|| format!("remove {}", path.display()))?,
                Doomed::Herd(stored) => records.herds.delete(stored)?,
                Doomed::Handoff(stored) => records.handoffs.delete(stored)?,
                Doomed::Pause(stored) => records.paused.delete(stored)?,
                Doomed::Gate(stored) => records.gates.delete(stored)?,
            }
        }
        out.push(format!("{verb} {doomed}"));
    }
    Ok(())
}

/// Whether `path` exists, itself and not a symlink's target; an error other
/// than not-found is passed on rather than read as absent.
fn present(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("stat {}", path.display())),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use super::*;
    use crate::herdr::fake::FakeHerdr;
    use crate::ledger::MemLedger;

    struct Setup {
        dir: tempfile::TempDir,
        ledger: MemLedger,
        herdr: FakeHerdr,
    }

    impl Setup {
        fn new() -> Setup {
            let dir = tempfile::tempdir().unwrap();
            fs::create_dir(dir.path().join("herds")).unwrap();
            Setup {
                dir,
                ledger: MemLedger::default(),
                herdr: FakeHerdr::new(&[("w1", "loopherd")]),
            }
        }

        fn path(&self, rel: &str) -> PathBuf {
            self.dir.path().join(rel)
        }

        fn write(&self, rel: &str, text: &str) {
            let path = self.path(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }

        fn member(&mut self, name: &str, herd: &str, retired: bool, lead: bool) {
            let record: AgentRecord = serde_json::from_value(serde_json::json!({
                "name": name, "pane_id": "w1:p1", "session_id": null, "repo": "/r",
                "worktree": null, "workspace": "w1", "prompt": null, "prompt_sent": true,
                "created": "2026-11-01T00:00:00Z", "herd": herd, "retired": retired,
                "role": if lead { Some("lead") } else { None },
            }))
            .unwrap();
            self.ledger.0.insert(name.into(), record);
        }

        fn remove(&mut self, herd: &str, how: Removal) -> Result<String> {
            let (out, result) = self.remove_partly(herd, how);
            result.map(|()| out)
        }

        /// The lines pushed, even before an error.
        fn remove_partly(&mut self, herd: &str, how: Removal) -> (String, Result<()>) {
            let records = self.records();
            let mut out = vec![];
            let result = remove(
                Path::new("/home/me"),
                &self.herdr,
                &mut self.ledger,
                &records,
                herd,
                how,
                &mut out,
            );
            (out.iter().map(|l| format!("{l}\n")).collect(), result)
        }

        /// Mailboxes and handoffs under `state/`, pauses under `paused/`,
        /// gate runs under `gates/`.
        fn records(&self) -> Records<'static> {
            let state = self.path("state");
            Records {
                herds: Box::leak(Box::new(crate::herd::FileHerds::new(self.dir.path()))),
                reports: Box::leak(Box::new(state.join("reports"))),
                handoffs: Box::leak(Box::new(crate::handoff::FileHandoffs::new(&state))),
                paused: Box::leak(Box::new(crate::pause::FilePaused::new(
                    &self.path("paused"),
                ))),
                gates: Box::leak(Box::new(crate::gate_runs::FileGates::new(self.dir.path()))),
            }
        }

        fn names(&self) -> Vec<String> {
            self.ledger.0.keys().cloned().collect()
        }
    }

    #[test]
    fn refuses_naming_each_member_not_retired_lead_included_and_changes_nothing() {
        let mut s = Setup::new();
        s.write("herds/old.toml", "repo = \"/r\"\n");
        s.member("lead-old", "old", false, true);
        s.member("a", "old", true, false);
        s.member("b", "old", false, false);
        s.write("state/reports/a.jsonl", "{}\n");

        let err = s.remove("old", Removal::default()).unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "refused: old has members still open; close each first:\n  \
             loopherd retire --close b  # not retired\n  \
             loopherd retire --close lead-old  # not retired"
        );
        assert!(s.path("herds/old.toml").exists());
        assert!(s.path("state/reports/a.jsonl").exists());
        assert_eq!(s.names(), ["a", "b", "lead-old"]);
    }

    const LED: &str = "repo = \"/r\"\n[lead]\nprompt_file = \"old-lead.md\"\n";

    fn finished_herd(s: &mut Setup) {
        s.write("herds/old.toml", LED);
        s.write("herds/old-lead.md", "lead the herd\n");
        s.write("paused/old", "{}");
        s.member("lead-old", "old", true, true);
        s.member("a", "old", true, false);
        s.write("state/reports/a/mailbox.jsonl", "{}\n");
        s.write("state/reports/lead-old.jsonl", "{}\n");
        s.write("state/handoffs/a/handoff.md", "now\n");
        s.write("state/handoffs/a/prev.md", "before\n");
        // Flat, as an older release left them.
        s.write("state/handoffs/lead-old.md", "now\n");
        s.write("state/handoffs/lead-old.prev.md", "before\n");
        s.member("other", "live", false, false);
        s.write("state/reports/other.jsonl", "{}\n");
        s.write("state/handoffs/other.md", "x\n");
        s.write("herds/live.toml", "repo = \"/r\"\n");
    }

    fn exists(s: &Setup, rels: &[&str]) -> Vec<bool> {
        rels.iter().map(|r| s.path(r).exists()).collect()
    }

    const OLD_FILES: [&str; 8] = [
        "herds/old.toml",
        "herds/old-lead.md",
        "paused/old",
        "state/reports/a",
        "state/reports/lead-old.jsonl",
        "state/handoffs/a",
        "state/handoffs/lead-old.md",
        "state/handoffs/lead-old.prev.md",
    ];

    #[test]
    fn removes_the_herd_file_lead_prompt_pause_entries_and_members_mailboxes_and_handoffs() {
        let mut s = Setup::new();
        finished_herd(&mut s);

        let out = s.remove("old", Removal::default()).unwrap();

        assert_eq!(exists(&s, &OLD_FILES), [false; 8], "{out}");
        assert_eq!(s.names(), ["other"]);
        assert_eq!(
            exists(
                &s,
                &[
                    "herds/live.toml",
                    "state/reports/other.jsonl",
                    "state/handoffs/other.md"
                ]
            ),
            [true; 3]
        );
        let root = s.dir.path().display();
        assert_eq!(
            out,
            format!(
                "removed {root}/state/reports/a/mailbox.jsonl\n\
                 removed {root}/state/handoffs/a/handoff.md\n\
                 removed {root}/state/handoffs/a/prev.md\n\
                 removed {root}/state/reports/lead-old.jsonl\n\
                 removed {root}/state/handoffs/lead-old.md\n\
                 removed {root}/state/handoffs/lead-old.prev.md\n\
                 removed {root}/state/handoffs/a\n\
                 removed {root}/state/reports/a\n\
                 removed ledger entry a\n\
                 removed ledger entry lead-old\n\
                 removed {root}/paused/old\n\
                 removed {root}/herds/old-lead.md\n\
                 removed {root}/herds/old.toml\n"
            )
        );
    }

    #[test]
    fn removes_the_herd_s_gate_runs_unless_keeping_history() {
        let gates = ["gates/old.jsonl.1", "gates/old.jsonl", "gates/old.lock"];
        let others = ["gates/live.jsonl", "gates/old.1.jsonl", "gates/old.1.lock"];
        let mut s = Setup::new();
        s.write("herds/old.toml", "repo = \"/r\"\n");
        for rel in gates.iter().chain(&others) {
            s.write(rel, "{}\n");
        }
        let keep = Removal {
            keep_history: true,
            ..Removal::default()
        };

        let kept = s.remove("old", keep).unwrap();
        assert_eq!(exists(&s, &gates), [true; 3], "{kept}");
        s.write("herds/old.toml", "repo = \"/r\"\n");
        let out = s.remove("old", Removal::default()).unwrap();

        assert_eq!(exists(&s, &gates), [false; 3], "{out}");
        assert_eq!(exists(&s, &others), [true; 3], "{out}");
        let root = s.dir.path().display();
        assert!(
            out.contains(&format!("removed {root}/gates/old.jsonl\n")),
            "{out}"
        );
    }

    #[test]
    fn removes_the_herd_s_gate_runs_in_whatever_store_holds_them() {
        let mut s = Setup::new();
        s.write("herds/old.toml", "repo = \"/r\"\n");
        let gates = crate::authority::MemGates::default();
        let run: crate::gate_runs::GateRun = serde_json::from_value(serde_json::json!({
            "head": "a1", "base": "origin/main", "base_sha": "b2",
            "started": "2026-12-09T10:00:00Z", "ended": "2026-12-09T10:05:00Z",
            "outcome": "pass",
        }))
        .unwrap();
        gates.record("old", &run).unwrap();
        gates.record("old", &run).unwrap();
        gates.record("live", &run).unwrap();
        let records = Records {
            gates: &gates,
            ..s.records()
        };
        let mut remove_old = |how: Removal| {
            let mut out = vec![];
            remove(
                Path::new("/home/me"),
                &s.herdr,
                &mut s.ledger,
                &records,
                "old",
                how,
                &mut out,
            )
            .unwrap();
            out
        };

        let dry = remove_old(Removal {
            dry_run: true,
            ..Removal::default()
        });
        assert_eq!(gates.read("old").0.len(), 2, "{dry:?}");
        let out = remove_old(Removal::default());

        assert_eq!(gates.read("old"), (vec![], vec![]), "{out:?}");
        assert_eq!(gates.read("live"), (vec![run], vec![]));
        assert!(out.contains(&"removed old".to_string()), "{out:?}");
    }

    /// Gate runs in files, whose first delete fails.
    struct FailsOnce {
        inner: crate::gate_runs::FileGates,
        failed: std::sync::atomic::AtomicBool,
    }

    impl Gates for FailsOnce {
        fn record(&self, herd: &str, run: &crate::gate_runs::GateRun) -> Result<()> {
            self.inner.record(herd, run)
        }
        fn read(&self, herd: &str) -> (Vec<crate::gate_runs::GateRun>, Vec<String>) {
            self.inner.read(herd)
        }
        fn stored(&self, herd: &str) -> Result<Vec<Stored>> {
            self.inner.stored(herd)
        }
        fn delete(&self, stored: &Stored) -> Result<()> {
            if !self.failed.swap(true, std::sync::atomic::Ordering::SeqCst) {
                bail!("remove {stored}: device busy");
            }
            self.inner.delete(stored)
        }
    }

    #[test]
    fn a_gate_file_that_fails_to_go_keeps_the_herd_file_for_a_rerun() {
        let mut s = Setup::new();
        s.write(
            "herds/old.toml",
            "repo = \"/r\"\n[lead]\nprompt_file = \"lead.md\"\n",
        );
        s.write("herds/lead.md", "lead\n");
        s.write("paused/old", "{}");
        s.write("gates/old.jsonl", "{}\n");
        s.member("a", "old", true, false);
        s.write("state/reports/a.jsonl", "{}\n");
        let gates = FailsOnce {
            inner: crate::gate_runs::FileGates::new(s.dir.path()),
            failed: Default::default(),
        };
        let records = Records {
            gates: &gates,
            ..s.records()
        };
        let herd_file = s.path("herds/old.toml");
        let mut remove_old = || {
            let mut out = vec![];
            let result = remove(
                Path::new("/home/me"),
                &s.herdr,
                &mut s.ledger,
                &records,
                "old",
                Removal::default(),
                &mut out,
            );
            (out, result)
        };

        let (out, first) = remove_old();
        assert!(first.is_err(), "{out:?}");
        assert!(herd_file.exists(), "{out:?}");
        let (out, rerun) = remove_old();

        rerun.unwrap();
        let rels = [
            "herds/old.toml",
            "herds/lead.md",
            "paused/old",
            "gates/old.jsonl",
            "state/reports/a.jsonl",
        ];
        assert_eq!(exists(&s, &rels), [false; 5], "{out:?}");
        assert_eq!(s.names(), Vec::<String>::new());
    }

    #[test]
    fn a_gate_file_that_fails_to_go_keeps_a_file_less_herds_entries_for_a_rerun() {
        let mut s = Setup::new();
        s.write("gates/old.jsonl", "{}\n");
        s.member("a", "old", true, false);
        let gates = FailsOnce {
            inner: crate::gate_runs::FileGates::new(s.dir.path()),
            failed: Default::default(),
        };
        let records = Records {
            gates: &gates,
            ..s.records()
        };
        let mut remove_old = || {
            let how = Removal::default();
            let home = Path::new("/home/me");
            let mut out = vec![];
            remove(
                home,
                &s.herdr,
                &mut s.ledger,
                &records,
                "old",
                how,
                &mut out,
            )
        };

        let first = remove_old();
        assert!(format!("{:#}", first.unwrap_err()).contains("device busy"));
        remove_old().unwrap();

        assert!(!s.path("gates/old.jsonl").exists());
        assert_eq!(s.names(), Vec::<String>::new());
    }

    #[test]
    fn a_pause_that_fails_to_go_keeps_a_file_less_herds_entries_for_a_rerun() {
        let mut s = Setup::new();
        fs::create_dir_all(s.path("paused/old")).unwrap();
        s.member("a", "old", true, false);

        let (out, first) = s.remove_partly("old", Removal::default());
        assert!(first.is_err(), "{out}");
        assert_eq!(s.names(), ["a"], "{out}");
        fs::remove_dir(s.path("paused/old")).unwrap();
        s.write("paused/old", "{}");
        s.remove("old", Removal::default()).unwrap();

        assert!(!s.path("paused/old").exists());
        assert_eq!(s.names(), Vec::<String>::new());
    }

    #[test]
    fn keeps_a_lead_prompt_another_herd_file_names() {
        let mut s = Setup::new();
        s.write("herds/old.toml", LED);
        s.write("herds/old-lead.md", "lead\n");
        s.write(
            "herds/twin.toml",
            "repo = \"/r\"\n[template.t]\nprompt_file = \"./old-lead.md\"\n",
        );

        let out = s.remove("old", Removal::default()).unwrap();

        assert_eq!(
            exists(&s, &["herds/old.toml", "herds/old-lead.md"]),
            [false, true]
        );
        let prompt = s.path("herds/old-lead.md");
        let twin = s.path("herds/twin.toml");
        assert!(
            out.contains(&format!(
                "kept {}: {} names it",
                prompt.display(),
                twin.display()
            )),
            "{out}"
        );
    }

    #[test]
    fn removes_a_template_prompt_in_the_herds_dir_once_when_the_lead_shares_it() {
        let mut s = Setup::new();
        s.write(
            "herds/old.toml",
            "repo = \"/r\"\n[lead]\nprompt_file = \"old-lead.md\"\n\
             [template.grill]\nprompt_file = \"old-grill.md\"\n\
             [template.again]\nprompt_file = \"./old-lead.md\"\n",
        );
        s.write("herds/old-lead.md", "lead\n");
        s.write("herds/old-grill.md", "grill\n");

        let out = s.remove("old", Removal::default()).unwrap();

        assert_eq!(
            exists(
                &s,
                &["herds/old.toml", "herds/old-lead.md", "herds/old-grill.md"]
            ),
            [false; 3],
            "{out}"
        );
        assert_eq!(out.matches("old-lead.md").count(), 1, "{out}");
    }

    #[test]
    fn removes_a_prompt_named_through_a_parent_dir_once() {
        let mut s = Setup::new();
        s.write(
            "herds/old.toml",
            "repo = \"/r\"\n[lead]\nprompt_file = \"old-lead.md\"\n\
             [template.again]\nprompt_file = \"sub/../old-lead.md\"\n",
        );
        s.write("herds/old-lead.md", "lead\n");
        s.write("herds/sub/keep.md", "keep\n");

        let out = s.remove("old", Removal::default()).unwrap();

        assert_eq!(
            exists(&s, &["herds/old.toml", "herds/old-lead.md"]),
            [false; 2],
            "{out}"
        );
        assert_eq!(out.matches("old-lead.md").count(), 1, "{out}");
    }

    #[test]
    fn removes_a_herd_file_its_own_template_names_as_a_prompt_once() {
        let mut s = Setup::new();
        s.write(
            "herds/old.toml",
            "repo = \"/r\"\n[template.self]\nprompt_file = \"old.toml\"\n",
        );

        let out = s.remove("old", Removal::default()).unwrap();

        assert!(!s.path("herds/old.toml").exists(), "{out}");
        assert_eq!(out.matches("old.toml").count(), 1, "{out}");
    }

    #[test]
    fn keeps_a_lead_prompt_outside_the_herds_dir() {
        let mut s = Setup::new();
        let outside = s.path("prompts/lead.md");
        s.write("prompts/lead.md", "lead\n");
        let file = format!(
            "repo = \"/r\"\n[lead]\nprompt_file = \"{}\"\n",
            outside.display()
        );
        s.write("herds/old.toml", &file);

        let out = s.remove("old", Removal::default()).unwrap();

        assert!(outside.exists(), "{out}");
        assert!(!s.path("herds/old.toml").exists());
        assert!(
            out.contains(&format!("kept {}: outside", outside.display())),
            "{out}"
        );
    }

    #[test]
    fn removes_a_herd_with_ledger_entries_but_no_herd_file() {
        let mut s = Setup::new();
        s.member("zpr-1050", "my-app-prs", true, false);
        s.write("state/reports/zpr-1050.jsonl", "{}\n");

        let out = s.remove("my-app-prs", Removal::default()).unwrap();

        assert!(s.names().is_empty(), "{out}");
        assert!(!s.path("state/reports/zpr-1050.jsonl").exists());
    }

    #[test]
    fn removes_a_herd_file_with_no_ledger_entries() {
        let mut s = Setup::new();
        s.write("herds/new.toml", "repo = \"/r\"\n");
        s.member("other", "live", false, false);

        let out = s.remove("new", Removal::default()).unwrap();

        let root = s.dir.path().display();
        assert_eq!(out, format!("removed {root}/herds/new.toml\n"));
        assert_eq!(s.names(), ["other"]);
    }

    #[test]
    fn lifts_the_herds_pause_in_whatever_store_holds_it() {
        let mut s = Setup::new();
        s.write("herds/new.toml", "repo = \"/r\"\n");
        let paused = crate::authority::MemPaused::default();
        paused.write("new", "2026-12-07T09:00:00Z", None).unwrap();
        let records = Records {
            paused: &paused,
            ..s.records()
        };
        let mut out = vec![];
        let how = Removal::default();
        remove(
            Path::new("/home/me"),
            &s.herdr,
            &mut s.ledger,
            &records,
            "new",
            how,
            &mut out,
        )
        .unwrap();

        assert_eq!(paused.read("new").pause(), None);
        assert_eq!(out[0], "removed new");
    }

    #[test]
    fn an_unknown_herd_is_an_error() {
        let mut s = Setup::new();
        s.member("other", "live", true, false);

        let err = s.remove("nope", Removal::default()).unwrap_err();

        let file = s.path("herds/nope.toml");
        assert_eq!(
            format!("{err:#}"),
            format!("no herd nope: no {} and no ledger entries", file.display())
        );
        assert_eq!(s.names(), ["other"]);
    }

    /// Records a run of `name`, as a spawn over its last one does.
    fn spawn(s: &mut Setup, name: &str, herd: Option<&str>, created: &str, retired: bool) {
        let record: AgentRecord = serde_json::from_value(serde_json::json!({
            "name": name, "pane_id": "w1:p1", "session_id": null, "repo": "/r",
            "worktree": null, "workspace": "w1", "prompt": null, "prompt_sent": true,
            "created": created, "herd": herd, "retired": retired,
            "retired_at": if retired { Some(created) } else { None },
        }))
        .unwrap();
        s.ledger.record(record).unwrap();
    }

    fn herds_in_stats(s: &Setup) -> Vec<(String, Vec<String>)> {
        let query = crate::stats::Query {
            herd: None,
            gates: None,
            window: crate::usage::Window::default(),
            now: std::time::SystemTime::now(),
            claude_dir: None,
        };
        let (herds, _) = crate::stats::stats(
            &s.ledger,
            &crate::report::FileMailboxes::at(&s.path("state/reports")),
            &query,
        )
        .unwrap();
        herds
            .into_iter()
            .map(|h| (h.herd, h.retired.into_iter().map(|r| r.started).collect()))
            .collect()
    }

    #[test]
    fn removes_a_herds_run_archived_under_an_entry_of_no_herd() {
        let mut s = Setup::new();
        s.write("herds/h.toml", "repo = \"/r\"\n");
        spawn(&mut s, "a", Some("h"), "2026-11-01T00:00:00Z", true);
        spawn(&mut s, "a", None, "2026-11-03T00:00:00Z", false);
        s.write("state/reports/a.jsonl", "{}\n");

        let out = s.remove("h", Removal::default()).unwrap();

        assert_eq!(herds_in_stats(&s), [], "{out}");
        assert_eq!(s.ledger.0["a"].herd, None);
        assert_eq!(s.ledger.0["a"].earlier, []);
        assert!(s.path("state/reports/a.jsonl").exists());
        assert!(
            out.contains("removed h's runs from ledger entry a; its other runs stay\n"),
            "{out}"
        );
    }

    #[test]
    fn keeps_another_herds_runs_archived_under_a_removed_entry_as_their_own_entry() {
        let mut s = Setup::new();
        spawn(&mut s, "a", Some("h"), "2026-11-01T00:00:00Z", true);
        spawn(&mut s, "a", Some("h"), "2026-11-02T00:00:00Z", true);
        spawn(&mut s, "a", Some("g"), "2026-11-03T00:00:00Z", true);
        s.write("state/reports/a.jsonl", "{}\n");

        let out = s.remove("g", Removal::default()).unwrap();

        let h_runs = vec!["2026-11-01T00:00:00Z".into(), "2026-11-02T00:00:00Z".into()];
        assert_eq!(herds_in_stats(&s), [("h".to_string(), h_runs)], "{out}");
        let a = &s.ledger.0["a"];
        assert_eq!(a.herd.as_deref(), Some("h"));
        assert!(a.retired);
        assert_eq!(a.created, "2026-11-02T00:00:00Z");
        assert_eq!(a.earlier.len(), 1);
        assert!(s.path("state/reports/a.jsonl").exists());
        assert!(!out.contains("ledger entry a\n"), "{out}");
    }

    #[test]
    fn keep_history_keeps_the_handoffs_of_a_member_holding_another_herds_run() {
        let mut s = Setup::new();
        spawn(&mut s, "a", Some("g"), "2026-11-01T00:00:00Z", true);
        spawn(&mut s, "a", Some("h"), "2026-11-03T00:00:00Z", true);
        spawn(&mut s, "b", Some("h"), "2026-11-03T00:00:00Z", true);
        for name in ["a", "b"] {
            s.write(&format!("state/handoffs/{name}.md"), "now\n");
        }
        let how = Removal {
            keep_history: true,
            ..Removal::default()
        };

        let out = s.remove("h", how).unwrap();

        assert!(s.path("state/handoffs/a.md").exists(), "{out}");
        assert!(!s.path("state/handoffs/b.md").exists(), "{out}");
        assert!(out.contains("kept h's runs in ledger entry a\n"), "{out}");
    }

    #[test]
    fn keep_history_names_an_entry_holding_an_archived_run() {
        let mut s = Setup::new();
        spawn(&mut s, "a", Some("h"), "2026-11-01T00:00:00Z", true);
        spawn(&mut s, "a", None, "2026-11-03T00:00:00Z", false);
        let how = Removal {
            keep_history: true,
            ..Removal::default()
        };

        let out = s.remove("h", how).unwrap();

        assert_eq!(out, "kept h's runs in ledger entry a\n");
        assert_eq!(s.ledger.0["a"].earlier.len(), 1);
    }

    #[test]
    fn dry_run_names_an_entry_it_would_only_trim() {
        let mut s = Setup::new();
        spawn(&mut s, "a", Some("h"), "2026-11-01T00:00:00Z", true);
        spawn(&mut s, "a", Some("g"), "2026-11-03T00:00:00Z", true);
        let how = Removal {
            dry_run: true,
            ..Removal::default()
        };

        let out = s.remove("g", how).unwrap();

        assert_eq!(
            out,
            "would remove g's runs from ledger entry a; its other runs stay\n"
        );
        assert_eq!(s.ledger.0["a"].herd.as_deref(), Some("g"));
    }

    #[test]
    fn dry_run_prints_everything_it_would_remove_and_changes_nothing() {
        let mut s = Setup::new();
        finished_herd(&mut s);

        let out = s
            .remove(
                "old",
                Removal {
                    dry_run: true,
                    ..Removal::default()
                },
            )
            .unwrap();

        assert_eq!(exists(&s, &OLD_FILES), [true; 8]);
        assert_eq!(s.names(), ["a", "lead-old", "other"]);
        for rel in OLD_FILES {
            let line = format!("would remove {}\n", s.path(rel).display());
            assert!(out.contains(&line), "{rel}: {out}");
        }
        for name in ["a", "lead-old"] {
            assert!(
                out.contains(&format!("would remove ledger entry {name}\n")),
                "{out}"
            );
        }
        assert!(!out.contains("removed"), "{out}");
    }

    #[test]
    fn keep_history_keeps_the_ledger_entries_and_mailboxes_and_removes_the_rest() {
        let mut s = Setup::new();
        finished_herd(&mut s);

        let out = s
            .remove(
                "old",
                Removal {
                    keep_history: true,
                    ..Removal::default()
                },
            )
            .unwrap();

        assert_eq!(
            exists(&s, &OLD_FILES),
            [false, false, false, true, true, false, false, false],
            "{out}"
        );
        assert_eq!(s.names(), ["a", "lead-old", "other"]);
        assert!(!out.contains("ledger entry"), "{out}");
    }

    #[test]
    fn a_members_leftover_worktree_survives() {
        let mut s = Setup::new();
        s.write("herds/old.toml", "repo = \"/r\"\n");
        s.write("worktrees/a/README.md", "work\n");
        s.member("a", "old", true, false);
        s.ledger.0.get_mut("a").unwrap().worktree = Some(s.path("worktrees/a"));

        s.remove("old", Removal::default()).unwrap();

        assert!(s.path("worktrees/a/README.md").exists());
        assert!(s.names().is_empty());
    }

    #[test]
    fn refuses_a_retired_member_whose_tab_herdr_still_shows_and_changes_nothing() {
        let mut s = Setup::new();
        s.write("herds/old.toml", "repo = \"/r\"\n");
        let cwd = s.path("work");
        fs::create_dir(&cwd).unwrap();
        let pane = s.herdr.add_tab("w1", "a", &cwd, true);
        s.member("a", "old", true, false);
        let a = s.ledger.0.get_mut("a").unwrap();
        a.pane_id = pane;
        a.repo = cwd;

        let err = s.remove("old", Removal::default()).unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "refused: old has members still open; close each first:\n  \
             loopherd retire --close a  # tab w1:t1 is open"
        );
        assert_eq!(s.names(), ["a"]);
        assert!(s.path("herds/old.toml").exists());
        assert_eq!(s.herdr.mutations(), 0);
    }

    #[test]
    fn refuses_a_retired_lead_whose_agent_is_still_running() {
        let mut s = Setup::new();
        s.herdr = FakeHerdr::new(&[("w1", "loopherd")]).with_agent("lead-old");
        s.write("herds/old.toml", "repo = \"/r\"\n");
        s.member("lead-old", "old", true, true);

        let err = s.remove("old", Removal::default()).unwrap_err();

        let msg = format!("{err:#}");
        assert!(
            msg.contains(
                "herdr tab close w9:t9  # lead-old: tab w9:t9 is open: not in workspace w1"
            ),
            "{msg}"
        );
        assert_eq!(s.names(), ["lead-old"]);
    }

    #[test]
    fn refuses_when_herdr_cant_be_reached_and_changes_nothing() {
        let mut s = Setup::new();
        s.write("herds/old.toml", "repo = \"/r\"\n");
        s.member("a", "old", true, false);
        s.herdr.set_unreachable(true);

        let err = s
            .remove(
                "old",
                Removal {
                    dry_run: true,
                    ..Removal::default()
                },
            )
            .unwrap_err();

        let msg = format!("{err:#}");
        assert!(
            msg.starts_with("refused: can't ask herdr whether a's tab is closed: "),
            "{msg}"
        );
        assert_eq!(s.names(), ["a"]);
        assert!(s.path("herds/old.toml").exists());
    }

    #[test]
    fn refuses_a_socketed_member_as_unaskable_when_herdr_cant_be_reached() {
        let mut s = Setup::new();
        s.write("herds/old.toml", "repo = \"/r\"\n");
        s.member("a", "old", true, false);
        s.ledger.0.get_mut("a").unwrap().socket = Some("/run/other/herdr.sock".into());
        s.herdr.set_unreachable(true);
        s.herdr.socket = None;

        let err = s.remove("old", Removal::default()).unwrap_err();

        let msg = format!("{err:#}");
        assert!(
            msg.starts_with("refused: can't ask herdr whether a's tab is closed: "),
            "{msg}"
        );
        assert_eq!(s.names(), ["a"]);
        assert!(s.path("herds/old.toml").exists());
    }

    #[test]
    fn a_herd_file_with_no_members_needs_no_herdr() {
        let mut s = Setup::new();
        s.write("herds/new.toml", "repo = \"/r\"\n");
        s.herdr.set_unreachable(true);

        assert!(s.remove("new", Removal::default()).is_ok());
        assert!(!s.path("herds/new.toml").exists());
    }

    #[test]
    fn a_mailbox_it_cant_stat_is_an_error_and_keeps_the_ledger_entry() {
        use std::os::unix::fs::PermissionsExt;
        let mut s = Setup::new();
        s.write("herds/old.toml", "repo = \"/r\"\n");
        s.member("a", "old", true, false);
        s.write("state/reports/a.jsonl", "{}\n");
        let reports = s.path("state/reports");
        fs::set_permissions(&reports, fs::Permissions::from_mode(0o000)).unwrap();

        let (_, result) = s.remove_partly("old", Removal::default());

        fs::set_permissions(&reports, fs::Permissions::from_mode(0o755)).unwrap();
        let msg = format!("{:#}", result.unwrap_err());
        assert!(msg.contains("stat "), "{msg}");
        assert_eq!(s.names(), ["a"]);
        assert!(s.path("state/reports/a.jsonl").exists());
        assert!(s.path("herds/old.toml").exists());
    }

    #[test]
    fn a_failure_partway_still_reports_what_was_removed() {
        let mut s = Setup::new();
        s.write("herds/old.toml", "repo = \"/r\"\n");
        s.write("state/handoffs/a.md", "now\n");
        fs::create_dir_all(s.path("paused/old")).unwrap();
        s.member("a", "old", true, false);

        let (out, result) = s.remove_partly("old", Removal::default());

        let root = s.dir.path().display();
        assert_eq!(
            out,
            format!("removed {root}/state/handoffs/a.md\nremoved ledger entry a\n")
        );
        let msg = format!("{:#}", result.unwrap_err());
        assert!(
            msg.starts_with(&format!("remove {root}/paused/old")),
            "{msg}"
        );
    }

    #[test]
    fn keeps_a_lead_prompt_file_that_is_not_a_regular_file() {
        let mut s = Setup::new();
        s.write("herds/old.toml", LED);
        fs::create_dir(s.path("herds/old-lead.md")).unwrap();

        let out = s.remove("old", Removal::default()).unwrap();

        let prompt = s.path("herds/old-lead.md");
        assert!(prompt.is_dir());
        assert!(!s.path("herds/old.toml").exists());
        assert!(
            out.contains(&format!("kept {}: not a regular file", prompt.display())),
            "{out}"
        );
    }

    #[test]
    fn refuses_a_symlinked_handoffs_dir_and_changes_nothing() {
        let mut s = Setup::new();
        s.write("herds/old.toml", "repo = \"/r\"\n");
        s.write("elsewhere/a.md", "not ours\n");
        fs::create_dir(s.path("state")).unwrap();
        std::os::unix::fs::symlink(s.path("elsewhere"), s.path("state/handoffs")).unwrap();
        s.member("a", "old", true, false);

        let err = s.remove("old", Removal::default()).unwrap_err();

        let handoffs = s.path("state/handoffs");
        assert_eq!(
            format!("{err:#}"),
            format!("refused: {} is a symlink", handoffs.display())
        );
        assert!(s.path("elsewhere/a.md").exists());
        assert_eq!(s.names(), ["a"]);
    }

    #[test]
    fn refuses_a_symlinked_member_handoff_dir_and_changes_nothing() {
        let mut s = Setup::new();
        s.write("herds/old.toml", "repo = \"/r\"\n");
        s.write("elsewhere/handoff.md", "not ours\n");
        fs::create_dir_all(s.path("state/handoffs")).unwrap();
        std::os::unix::fs::symlink(s.path("elsewhere"), s.path("state/handoffs/a")).unwrap();
        s.member("a", "old", true, false);

        let err = s.remove("old", Removal::default()).unwrap_err();

        let dir = s.path("state/handoffs/a");
        assert_eq!(
            format!("{err:#}"),
            format!("refused: {} is a symlink", dir.display())
        );
        assert!(s.path("elsewhere/handoff.md").exists());
        assert_eq!(s.names(), ["a"]);
    }

    #[test]
    fn keep_history_keeps_the_handoffs_of_a_name_reused_before_the_ledger_lock() {
        let mut s = Setup::new();
        s.write("herds/old.toml", "repo = \"/r\"\n");
        s.member("a", "old", true, false);
        s.write("state/handoffs/a.md", "the new a's\n");
        let mut ledger = Racing {
            inner: std::mem::take(&mut s.ledger),
            race: respawn_a,
        };
        let mut out = vec![];
        let how = Removal {
            keep_history: true,
            ..Removal::default()
        };

        remove(
            Path::new("/home/me"),
            &s.herdr,
            &mut ledger,
            &s.records(),
            "old",
            how,
            &mut out,
        )
        .unwrap();

        assert!(s.path("state/handoffs/a.md").exists(), "{out:?}");
        assert!(!s.path("herds/old.toml").exists());
    }

    #[test]
    fn keep_history_fails_keeping_the_herd_file_when_an_entry_vanishes_before_the_ledger_lock() {
        let mut s = Setup::new();
        s.write("herds/old.toml", "repo = \"/r\"\n");
        s.member("a", "old", true, false);
        let mut ledger = Racing {
            inner: std::mem::take(&mut s.ledger),
            race: drop_a,
        };
        let mut out = vec![];
        let how = Removal {
            keep_history: true,
            ..Removal::default()
        };

        let err = remove(
            Path::new("/home/me"),
            &s.herdr,
            &mut ledger,
            &s.records(),
            "old",
            how,
            &mut out,
        )
        .unwrap_err();

        assert!(
            format!("{err:#}").contains("a is not in the ledger"),
            "{err:#}"
        );
        assert!(s.path("herds/old.toml").exists());
        s.ledger = ledger.inner;
        s.remove("old", how).unwrap();
        assert!(!s.path("herds/old.toml").exists());
    }

    #[test]
    fn keeps_the_files_of_a_name_reused_before_the_ledger_lock() {
        let mut s = Setup::new();
        s.write("herds/old.toml", "repo = \"/r\"\n");
        s.member("a", "old", true, false);
        s.write("state/reports/a.jsonl", "{}\n");
        let mut ledger = Racing {
            inner: std::mem::take(&mut s.ledger),
            race: respawn_a,
        };
        let mut out = vec![];

        remove(
            Path::new("/home/me"),
            &s.herdr,
            &mut ledger,
            &s.records(),
            "old",
            Removal::default(),
            &mut out,
        )
        .unwrap();

        assert!(s.path("state/reports/a.jsonl").exists(), "{out:?}");
        assert_eq!(ledger.inner.0["a"].herd.as_deref(), Some("new"));
        assert!(!s.path("herds/old.toml").exists());
    }

    /// A retired member `a` of herd `old` in workspace `w1`, recorded at
    /// `pane` with its repo at `work/`.
    fn retired_in(s: &mut Setup, pane: &str) {
        s.write("herds/old.toml", "repo = \"/r\"\n");
        fs::create_dir_all(s.path("work")).unwrap();
        s.member("a", "old", true, false);
        let work = s.path("work");
        let a = s.ledger.0.get_mut("a").unwrap();
        a.pane_id = pane.into();
        a.repo = work;
    }

    fn refusal(s: &mut Setup) -> String {
        let err = s.remove("old", Removal::default()).unwrap_err();
        assert_eq!(s.names(), ["a"]);
        assert!(s.path("herds/old.toml").exists());
        format!("{err:#}")
    }

    #[test]
    fn refuses_a_member_recorded_on_another_herdr_session() {
        let mut s = Setup::new();
        retired_in(&mut s, "w1:p1");
        s.ledger.0.get_mut("a").unwrap().socket = Some("/run/other/herdr.sock".into());

        assert_eq!(
            refusal(&mut s),
            "refused: old has members still open; close each first:\n  \
             loopherd retire --close a  # on herdr session /run/other/herdr.sock, \
             not this one; run it there"
        );
    }

    #[test]
    fn removes_a_member_recorded_on_this_herdr_session_whose_tab_is_gone() {
        let mut s = Setup::new();
        retired_in(&mut s, "w1:p1");
        s.ledger.0.get_mut("a").unwrap().socket = s.herdr.socket();

        s.remove("old", Removal::default()).unwrap();

        assert!(s.names().is_empty());
    }

    #[test]
    fn refuses_a_pane_at_its_prompt_whose_cwd_moved() {
        let mut s = Setup::new();
        let moved = s.path("moved");
        fs::create_dir(&moved).unwrap();
        let pane = s.herdr.add_tab("w1", "a", &moved, true);
        retired_in(&mut s, &pane);

        let msg = refusal(&mut s);

        assert!(
            msg.ends_with(&format!(
                "herdr tab close w1:t1  # a: not confirmed closed: \
                 no matching tab (pane {pane} is in {}); \
                 if that tab isn't a's, label it otherwise: herdr tab rename w1:t1 <label>",
                moved.display()
            )),
            "{msg}"
        );
    }

    #[test]
    fn refuses_a_pane_running_a_command() {
        let mut s = Setup::new();
        let pane = s.herdr.add_tab("w1", "a", &s.path("work"), false);
        retired_in(&mut s, &pane);

        let msg = refusal(&mut s);

        assert!(
            msg.ends_with(
                "herdr tab close w1:t1  # a: tab w1:t1 is open: pane is running a command; \
                 if that tab isn't a's, label it otherwise: herdr tab rename w1:t1 <label>"
            ),
            "{msg}"
        );
    }

    #[test]
    fn refuses_a_pane_still_open_outside_its_gone_workspace() {
        let mut s = Setup::new();
        let pane = s.herdr.add_tab("w1", "a", &s.path("work"), true);
        retired_in(&mut s, &pane);
        let a = s.ledger.0.get_mut("a").unwrap();
        a.workspace = "w9".into();
        a.workspace_label = Some("before".into());

        let msg = refusal(&mut s);

        assert!(
            msg.ends_with(&format!(
                "herdr tab close w1:t1  # a: not confirmed closed: no matching tab: \
                 workspace w9 (before) not found, but pane {pane} is in workspace loopherd; \
                 if that tab isn't a's, label it otherwise: herdr tab rename w1:t1 <label>"
            )),
            "{msg}"
        );
    }

    #[test]
    fn removes_a_member_whose_pane_id_a_restart_gave_another_workspaces_tab() {
        let mut s = Setup::new();
        let pane = s.herdr.add_tab("w1", "1", &s.path("work"), true);
        retired_in(&mut s, &pane);
        let a = s.ledger.0.get_mut("a").unwrap();
        a.workspace = "w9".into();
        a.workspace_label = Some("my-app".into());

        s.remove("old", Removal::default()).unwrap();

        assert!(s.names().is_empty());
    }

    #[test]
    fn removes_a_member_whose_pane_id_another_tab_reused_at_its_cwd() {
        let mut s = Setup::new();
        let pane = s.herdr.add_tab("w1", "1", &s.path("work"), true);
        retired_in(&mut s, &pane);

        s.remove("old", Removal::default()).unwrap();

        assert!(s.names().is_empty());
    }

    #[test]
    fn removes_a_member_whose_pane_id_another_tab_reused_to_run_a_command() {
        let mut s = Setup::new();
        let elsewhere = s.path("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        let pane = s.herdr.add_tab("w1", "1", &elsewhere, false);
        retired_in(&mut s, &pane);

        s.remove("old", Removal::default()).unwrap();

        assert!(s.names().is_empty());
    }

    #[test]
    fn refuses_a_renamed_tab_still_running_the_members_own_session() {
        let mut s = Setup::new();
        let moved = s.path("moved");
        fs::create_dir(&moved).unwrap();
        let pane = s.herdr.add_tab("w1", "a-renamed", &moved, false);
        s.herdr = std::mem::replace(&mut s.herdr, FakeHerdr::new(&[])).with_live_agent(
            None,
            Some("ours"),
            &pane,
        );
        retired_in(&mut s, &pane);
        s.ledger.0.get_mut("a").unwrap().session_id = Some("ours".into());

        let msg = refusal(&mut s);

        assert!(
            msg.contains("herdr tab close w1:t1  # a: not confirmed closed"),
            "{msg}"
        );
    }

    #[test]
    fn refuses_a_members_tab_split_with_another_pane_naming_a_tab_close() {
        let mut s = Setup::new();
        let pane = s.herdr.add_tab("w1", "a", &s.path("work"), true);
        s.herdr.split("w1:t1", &s.path("work"));
        retired_in(&mut s, &pane);

        assert!(
            refusal(&mut s)
                .ends_with("herdr tab close w1:t1  # a: tab w1:t1 is open: it has 2 panes")
        );
    }

    #[test]
    fn refuses_a_name_held_by_another_session_naming_how_to_unname_it() {
        let mut s = Setup::new();
        let pane = s.herdr.add_tab("w1", "a", &s.path("work"), false);
        s.herdr = std::mem::replace(&mut s.herdr, FakeHerdr::new(&[])).with_live_agent(
            Some("a"),
            Some("theirs"),
            &pane,
        );
        retired_in(&mut s, &pane);
        s.ledger.0.get_mut("a").unwrap().session_id = Some("ours".into());

        let msg = refusal(&mut s);

        assert!(
            msg.ends_with(
                "herdr agent rename a --clear  # a: tab w1:t1 is open: the name is held by \
                 another session; if that agent is a, close its tab instead: herdr tab close w1:t1"
            ),
            "{msg}"
        );
    }

    #[test]
    fn removes_a_member_whose_pane_id_is_reused_in_its_workspace_by_another_tab() {
        let mut s = Setup::new();
        let elsewhere = s.path("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        let pane = s.herdr.add_tab("w1", "notes", &elsewhere, true);
        retired_in(&mut s, &pane);

        s.remove("old", Removal::default()).unwrap();

        assert!(s.names().is_empty());
    }

    #[test]
    fn removes_a_member_whose_pane_id_now_runs_an_agent_from_another_session() {
        let mut s = Setup::new();
        let pane = s.herdr.add_tab("w1", "a", &s.path("work"), true);
        s.herdr = std::mem::replace(&mut s.herdr, FakeHerdr::new(&[])).with_live_agent(
            None,
            Some("theirs"),
            &pane,
        );
        retired_in(&mut s, &pane);
        let a = s.ledger.0.get_mut("a").unwrap();
        a.session_id = Some("ours".into());
        a.workspace = "w9".into();
        a.workspace_label = Some("my-app".into());

        s.remove("old", Removal::default()).unwrap();

        assert!(s.names().is_empty());
    }

    fn with_agent_in(s: &mut Setup, pane: &str, session: Option<&str>) {
        s.herdr = std::mem::replace(&mut s.herdr, FakeHerdr::new(&[]))
            .with_live_agent(None, session, pane);
    }

    #[test]
    fn refuses_a_member_whose_pane_runs_an_agent_neither_side_can_identify() {
        let mut s = Setup::new();
        let pane = s.herdr.add_tab("w1", "a", &s.path("work"), true);
        with_agent_in(&mut s, &pane, None);
        retired_in(&mut s, &pane);

        let msg = refusal(&mut s);

        assert!(
            msg.ends_with(
                "herdr tab close w1:t1  # a: tab w1:t1 is open: its pane runs an agent \
                 herdr can't identify; if that agent isn't a's, name it: \
                 herdr agent rename w1:p1 <label>"
            ),
            "{msg}"
        );
    }

    #[test]
    fn refuses_a_member_whose_pane_runs_an_agent_with_no_session_yet() {
        let mut s = Setup::new();
        let pane = s.herdr.add_tab("w1", "a", &s.path("work"), true);
        with_agent_in(&mut s, &pane, None);
        retired_in(&mut s, &pane);
        s.ledger.0.get_mut("a").unwrap().session_id = Some("ours".into());

        refusal(&mut s);
    }

    #[test]
    fn refuses_a_member_with_no_session_whose_pane_runs_an_unnamed_agent() {
        let mut s = Setup::new();
        let pane = s.herdr.add_tab("w1", "a", &s.path("work"), true);
        with_agent_in(&mut s, &pane, Some("theirs"));
        retired_in(&mut s, &pane);

        refusal(&mut s);
    }

    #[test]
    fn removes_a_member_whose_pane_runs_another_entrys_unnamed_session() {
        let mut s = Setup::new();
        let pane = s.herdr.add_tab("w1", "a", &s.path("work"), true);
        with_agent_in(&mut s, &pane, Some("sess-b"));
        retired_in(&mut s, &pane);
        s.member("b", "live", true, false);
        let b = s.ledger.0.get_mut("b").unwrap();
        b.pane_id = "w1:p9".into();
        b.session_id = Some("sess-b".into());

        s.remove("old", Removal::default()).unwrap();

        assert_eq!(s.names(), ["b"]);
    }

    #[test]
    fn removes_a_member_whose_workspace_and_pane_are_gone() {
        let mut s = Setup::new();
        retired_in(&mut s, "w9:p1");
        let a = s.ledger.0.get_mut("a").unwrap();
        a.workspace = "w9".into();
        a.workspace_label = Some("before".into());

        s.remove("old", Removal::default()).unwrap();

        assert!(s.names().is_empty());
    }

    #[test]
    fn removes_a_member_whose_recorded_pane_another_entry_now_holds() {
        let mut s = Setup::new();
        let pane = s.herdr.add_tab("w1", "b", &s.path("work"), true);
        retired_in(&mut s, &pane);
        s.member("b", "live", false, false);
        let b = s.ledger.0.get_mut("b").unwrap();
        b.pane_id = pane;
        b.socket = s.herdr.socket();

        s.remove("old", Removal::default()).unwrap();

        assert_eq!(s.names(), ["b"]);
    }

    #[test]
    fn stats_every_file_before_deleting_any() {
        use std::os::unix::fs::PermissionsExt;
        let mut s = Setup::new();
        s.write("herds/old.toml", "repo = \"/r\"\n");
        s.member("a", "old", true, false);
        s.write("state/reports/a.jsonl", "{}\n");
        s.write("state/handoffs/a.md", "now\n");
        let handoffs = s.path("state/handoffs");
        fs::set_permissions(&handoffs, fs::Permissions::from_mode(0o000)).unwrap();

        let (out, result) = s.remove_partly("old", Removal::default());

        fs::set_permissions(&handoffs, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(format!("{:#}", result.unwrap_err()).contains("stat "));
        assert_eq!(out, "");
        assert!(s.path("state/reports/a.jsonl").exists());
        assert_eq!(s.names(), ["a"]);
    }

    #[test]
    fn a_pause_it_cant_stat_keeps_the_members_files_and_entries() {
        use std::os::unix::fs::PermissionsExt;
        let mut s = Setup::new();
        s.write("herds/old.toml", "repo = \"/r\"\n");
        s.write("paused/old", "{}");
        s.member("a", "old", true, false);
        s.write("state/reports/a.jsonl", "{}\n");
        let paused = s.path("paused");
        fs::set_permissions(&paused, fs::Permissions::from_mode(0o000)).unwrap();

        let (out, result) = s.remove_partly("old", Removal::default());

        fs::set_permissions(&paused, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(format!("{:#}", result.unwrap_err()).contains("stat "));
        assert_eq!(out, "");
        assert!(s.path("state/reports/a.jsonl").exists());
        assert_eq!(s.names(), ["a"]);
    }

    /// A ledger whose removals run in full but are never saved.
    struct FailsToSave(MemLedger);

    impl Ledger for FailsToSave {
        fn entries(&self) -> Result<BTreeMap<String, AgentRecord>> {
            self.0.entries()
        }
        fn record(&mut self, r: AgentRecord) -> Result<()> {
            self.0.record(r)
        }
        fn update(
            &mut self,
            name: &str,
            change: &mut dyn FnMut(&mut AgentRecord) -> Result<()>,
        ) -> Result<AgentRecord> {
            self.0.update(name, change)
        }
        fn remove_herd(
            &mut self,
            herd: &str,
            before: &mut dyn FnMut(&[String]) -> Result<()>,
        ) -> Result<crate::ledger::RemovedHerd> {
            self.0.clone().remove_herd(herd, before)?;
            bail!("disk full")
        }
        fn started(
            &mut self,
            mailboxes: &dyn crate::report::Mailboxes,
            name: &str,
            at: std::time::SystemTime,
            resumed: bool,
        ) -> Result<Option<String>> {
            self.0.started(mailboxes, name, at, resumed)
        }
    }

    #[test]
    fn a_failed_ledger_save_leaves_a_herd_with_its_file_paused() {
        let mut s = Setup::new();
        s.write("herds/old.toml", "repo = \"/r\"\n");
        s.write("paused/old", "{}");
        s.member("a", "old", true, false);
        let mut ledger = FailsToSave(std::mem::take(&mut s.ledger));
        let mut out = vec![];

        let result = remove(
            Path::new("/home/me"),
            &s.herdr,
            &mut ledger,
            &s.records(),
            "old",
            Removal::default(),
            &mut out,
        );

        assert!(format!("{:#}", result.unwrap_err()).contains("disk full"));
        let left = exists(&s, &["paused/old", "herds/old.toml"]);
        assert_eq!(left, [true; 2], "{out:?}");
    }

    /// Runs `race` on the ledger as each locked change starts, standing in
    /// for another process that got there between the snapshot and the lock.
    struct Racing {
        inner: MemLedger,
        race: fn(&mut MemLedger),
    }

    fn respawn_a(ledger: &mut MemLedger) {
        let a = ledger.0.get_mut("a").unwrap();
        a.herd = Some("new".into());
        a.retired = false;
    }

    fn drop_a(ledger: &mut MemLedger) {
        ledger.0.remove("a");
    }

    impl Ledger for Racing {
        fn entries(&self) -> Result<BTreeMap<String, AgentRecord>> {
            self.inner.entries()
        }
        fn record(&mut self, r: AgentRecord) -> Result<()> {
            self.inner.record(r)
        }
        fn update(
            &mut self,
            name: &str,
            change: &mut dyn FnMut(&mut AgentRecord) -> Result<()>,
        ) -> Result<AgentRecord> {
            (self.race)(&mut self.inner);
            self.inner.update(name, change)
        }
        fn remove_herd(
            &mut self,
            herd: &str,
            before: &mut dyn FnMut(&[String]) -> Result<()>,
        ) -> Result<crate::ledger::RemovedHerd> {
            (self.race)(&mut self.inner);
            self.inner.remove_herd(herd, before)
        }
        fn started(
            &mut self,
            mailboxes: &dyn crate::report::Mailboxes,
            name: &str,
            at: std::time::SystemTime,
            resumed: bool,
        ) -> Result<Option<String>> {
            self.inner.started(mailboxes, name, at, resumed)
        }
    }
}
