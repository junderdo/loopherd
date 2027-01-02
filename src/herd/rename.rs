//! `loopherd herd rename`: give a finished herd a new name, so its next lead
//! resumes under it.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use super::Paths;
use super::remove::refuse_open;
use crate::authority::{Authority, Step};
use crate::herdr::Herdr;
use crate::lead::lead_name;
use crate::ledger::{AgentRecord, Ledger};
use crate::{herd_log, lfs_lock};

/// What a caller of [`rename`] does as the herd moves.
pub struct Steps<'a> {
    /// Run once nothing is left to refuse, before the first file moves.
    pub moving: &'a dyn Fn() -> Result<()>,
    /// Run once all of the herd is under its new name, before the rename
    /// forgets it was begun: a rerun of one interrupted here runs it again.
    pub moved: &'a dyn Fn() -> Result<()>,
}

type Undo<'a> = Box<dyn FnOnce() -> Result<()> + 'a>;

/// Renames herd `old` to `new`: its file and the prompt files named for it,
/// every run of it in `ledger`, its pause and gate runs, and its lead's
/// entry, mailbox and handoffs, so the next lead continues them. Returns a
/// line per thing renamed, then the steps left to the human. Refuses,
/// changing nothing, while any member is not retired or may still be open,
/// as [`super::remove`] does, or when `new` can't name the herd or already
/// names one; a failure partway undoes what was done, and a rerun finishes
/// one interrupted partway. Runs each of `steps` in its turn. Never touches
/// worktrees, branches, tabs or a task tracker.
pub fn rename(
    paths: &Paths,
    herdr: &dyn Herdr,
    ledger: &mut dyn Ledger,
    stores: &dyn Authority,
    old: &str,
    new: &str,
    steps: &Steps,
) -> Result<Vec<String>> {
    if !herd_log::is_name(new) {
        bail!("refused: {new:?} is not a herd name");
    }
    // A name too long for a lead is fine only for a herd that never could have one.
    let leads = match lead_name(old) {
        Ok(from) => Some((from, lead_name(new).context("refused")?)),
        Err(_) => None,
    };
    // Held to the end, so no feed starts a member of `old` meanwhile.
    let _feed = stores.locks().feed()?;
    let herds = stores.herds();
    let mut renaming = herds.renaming(old, new, &paths.home)?;
    let resumed = renaming.resumed();
    let entries = ledger.entries().context("ledger")?;
    let members: Vec<&AgentRecord> = entries
        .values()
        .filter(|r| r.herd.as_deref() == Some(old))
        .collect();
    refuse_open(herdr, old, &entries, &members, ledger.host())?;
    // `lead-<old>` may be another herd's member, whose files aren't this herd's.
    let leads = leads.filter(|(from, _)| {
        let held = entries.get(from);
        held.is_none_or(|r| r.may_be_lead() && r.herd.as_deref() == Some(old))
    });

    let (paused, gates) = (stores.paused(), stores.gates());
    let (mailboxes, handoffs) = (stores.mailboxes(), stores.handoffs());
    let mut boxes = vec![(lfs_lock::mailbox(old), lfs_lock::mailbox(new))];
    if let Some((from, to)) = &leads {
        boxes.push((from.clone(), to.clone()));
        boxes.push((crate::land::mailbox(from), crate::land::mailbox(to)));
    }
    let mut moved = vec![];
    let mut undo: Vec<Undo> = vec![];
    let mut begun = false;
    let mut move_stores = || {
        if !resumed {
            paused.copy(old, new, Step::Check)?;
            mailboxes.rename(&boxes, Step::Check)?;
            if let Some((from, to)) = &leads {
                handoffs.rename(from, to, Step::Check)?;
            }
            gates.rename(old, new, Step::Check)?;
        }
        (steps.moving)()?;
        if !resumed {
            begun = true;
            renaming.begin()?;
        }
        // `old` stays paused until nothing is left under it, so neither name
        // is ever a herd that lost its pause.
        if herds.stored(old)?.is_some()
            && let Some(copied) = paused.copy(old, new, Step::Move)?
        {
            moved.push(copied);
            undo.push(Box::new(|| paused.remove(new).map(drop)));
        }
        // First of the moves, as it waits for the readers.
        let mail = mailboxes.rename(&boxes, Step::Move)?;
        moved.extend(mail.moved);
        undo.push(mail.undo);
        if let Some((from, to)) = &leads {
            moved.extend(handoffs.rename(from, to, Step::Move)?);
            undo.push(Box::new(|| handoffs.rename(to, from, Step::Move).map(drop)));
        }
        moved.extend(gates.rename(old, new, Step::Move)?);
        undo.push(Box::new(|| gates.rename(new, old, Step::Move).map(drop)));
        moved.extend(renaming.apply()?);
        Ok(())
    };
    let lead = leads
        .as_ref()
        .map(|(from, to)| (from.as_str(), to.as_str()));
    let saved = ledger
        .rename_herd(old, new, lead, resumed, &mut move_stores)
        .context("ledger");
    let again = format!("run loopherd herd rename {old} {new} again to finish it");
    let runs = match saved {
        Ok(runs) => runs,
        Err(e) if resumed => return Err(e.context(format!("still partly renamed; {again}"))),
        Err(e) if !begun => return Err(e.context("nothing was renamed")),
        Err(e) => {
            // The definition moved last, so it goes back first.
            let first = renaming.undo().err();
            let rest = undo.into_iter().rev().filter_map(|undo| undo().err());
            let mut left: Vec<String> = first
                .into_iter()
                .chain(rest)
                .map(|e| format!("{e:#}"))
                .collect();
            if left.is_empty() {
                left.extend(renaming.finish().err().map(|e| format!("{e:#}")));
            }
            return Err(match left.is_empty() {
                true => e.context("nothing was renamed"),
                false => e.context(format!("partly renamed: {}; {again}", left.join("; "))),
            });
        }
    };
    paused
        .remove(old)
        .and_then(|_| (steps.moved)())
        .and_then(|_| renaming.finish())
        .with_context(|| format!("renamed, but not cleaned up; {again}"))?;
    let (prompts, kept) = (renaming.prompts(), renaming.kept());

    let mut out: Vec<String> = moved.iter().map(|m| format!("moved {m}")).collect();
    out.extend(kept.iter().map(|why| format!("kept {why}")));
    let entry = if runs == 1 { "entry" } else { "entries" };
    out.push(format!(
        "made {old}'s runs {new}'s in {runs} ledger {entry}"
    ));
    if let Some((from, to)) = lead.filter(|(from, _)| entries.contains_key(*from)) {
        out.push(format!("renamed ledger entry {from} to {to}"));
    }
    // Interrupted after the ledger was saved, the old lead already has its new name.
    let clone = lead
        .and_then(|(from, to)| entries.get(from).or(entries.get(to).filter(|_| resumed)))
        .and_then(|lead| lead.worktree.as_deref())
        .filter(|clone| clone.exists());
    out.push("left to you:".into());
    let mut left = left_to_human(paths, old, new, &prompts, clone);
    if let Some((_, to)) = &leads
        && stores.handoffs().find(to).is_some()
    {
        left.push(format!(
            "loopherd lead {new}, then loopherd restart {to} --force: starts it on the old lead's handoff"
        ));
    }
    out.extend(left.into_iter().map(|step| format!("  {step}")));
    Ok(out)
}

/// The steps a rename leaves: where `old` is still named, and what stays
/// its own. `prompts` are the prompt files renamed, and `clone` the old
/// lead's worktree, if it is still there.
fn left_to_human(
    paths: &Paths,
    old: &str,
    new: &str,
    prompts: &[PathBuf],
    clone: Option<&Path>,
) -> Vec<String> {
    let herds = &*paths.definitions;
    let mut left = vec![format!(
        "on your tracker, relabel its tasks, such as herd:{old} to herd:{new}"
    )];
    let mut still_named = |file: &Path, text: std::io::Result<String>, change: &str| {
        let lines = match text {
            Ok(text) => lines_naming(&text, old),
            Err(e) => return left.push(format!("check {} for {old}: {e}", file.display())),
        };
        if let Some((s, lines)) = lines {
            let file = file.display();
            let names = if s.is_empty() { "names" } else { "name" };
            left.push(format!(
                "{file} line{s} {lines} still {names} {old}; {change}"
            ));
        }
    };
    for herd in herds.names().unwrap_or_default() {
        if let Ok(file) = herds.location(&herd) {
            let text = std::fs::read_to_string(&file);
            still_named(&file, text, "change it if it filters by that name");
        }
    }
    for prompt in prompts {
        let text = herds.read_prompt(prompt);
        still_named(prompt, text, "change it if it should follow the herd");
    }
    let repo = super::repo(paths, new).map(|repo| repo.display().to_string());
    let repo = repo.unwrap_or_else(|_| "its repo".into());
    left.push(format!("in {repo}, change the docs that name {old}"));
    if let Some(clone) = clone {
        left.push(format!(
            "loopherd retire --close lead-{new}  # before loopherd lead {new}: removes the old lead's worktree {}",
            clone.display()
        ));
    }
    let config = super::config_file(paths);
    let local = crate::config::read(&config).unwrap_or_default();
    let tables: Vec<&str> = [
        ("[max]", local.max.contains_key(old)),
        ("[gh_accounts]", local.gh_accounts.contains_key(old)),
        ("[repos]", local.repos.contains_key(old)),
    ]
    .into_iter()
    .filter_map(|(table, names)| names.then_some(table))
    .collect();
    if !tables.is_empty() {
        let tables = tables.join(" and ");
        let config = config.display();
        left.push(format!("{config}: rename {old} to {new} under {tables}"));
    }
    let credentials = crate::credentials::files(paths, old);
    if let Some(file) = [credentials.key, credentials.token]
        .iter()
        .find(|f| f.exists())
    {
        left.push(format!(
            "loopherd merge-guard {new}  # its credentials are still {old}'s: {}",
            file.display()
        ));
    }
    match lfs_lock::recorded_for(&paths.state, old) {
        Ok(locks) => left.extend(locks.iter().map(|lock| {
            format!(
                "git lfs unlock --id {}  # {}, once {}'s work in it is merged or dropped: \
                 loopherd recorded the lock under {old} and won't free it",
                lock.id, lock.path, lock.member
            )
        })),
        Err(e) => left.push(format!("check for LFS locks {old} still holds: {e:#}")),
    }
    left
}

/// The numbers of `text`'s lines naming `herd`, as `14, 26`, after a plural
/// `s` when there are several; `None` when none does. `herd:old` and
/// `old-lead.md` name `old`; `older` doesn't.
fn lines_naming(text: &str, herd: &str) -> Option<(&'static str, String)> {
    let in_name = |c: char| c.is_alphanumeric() || c == '_';
    let names = |line: &str| {
        line.match_indices(herd).any(|(at, _)| {
            !line[..at].ends_with(in_name) && !line[at + herd.len()..].starts_with(in_name)
        })
    };
    let lines = text.lines().zip(1..).filter(|(line, _)| names(line));
    let lines: Vec<String> = lines.map(|(_, n)| n.to_string()).collect();
    let s = if lines.len() == 1 { "" } else { "s" };
    (!lines.is_empty()).then(|| (s, lines.join(", ")))
}

#[cfg(all(test, unix))]
mod tests {
    const NO_STEPS: Steps = Steps {
        moving: &|| Ok(()),
        moved: &|| Ok(()),
    };

    use std::fs;

    use super::*;
    use crate::authority::EmbeddedAuthority;
    use crate::herdr::fake::FakeHerdr;

    struct Setup {
        dir: tempfile::TempDir,
        herdr: FakeHerdr,
        ledger: serde_json::Map<String, serde_json::Value>,
    }

    impl Setup {
        fn new() -> Setup {
            let dir = tempfile::tempdir().unwrap();
            fs::create_dir(dir.path().join("herds")).unwrap();
            Setup {
                dir,
                herdr: FakeHerdr::new(&[("w1", "loopherd")]),
                ledger: Default::default(),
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

        fn read(&self, rel: &str) -> String {
            fs::read_to_string(self.path(rel)).unwrap()
        }

        fn run(name: &str, herd: &str, retired: bool) -> serde_json::Value {
            serde_json::json!({
                "name": name, "pane_id": "w1:p1", "session_id": null, "repo": "/r",
                "worktree": null, "workspace": "w1", "prompt": null, "prompt_sent": true,
                "created": "2026-11-01T00:00:00Z", "herd": herd, "retired": retired,
                "role": if name.starts_with("lead-") { Some("lead") } else { None },
            })
        }

        fn member(&mut self, record: serde_json::Value) {
            let name = record["name"].as_str().unwrap().to_string();
            self.ledger.insert(name, record);
            let text = serde_json::Value::Object(self.ledger.clone()).to_string();
            self.write("ledger.json", &text);
        }

        fn authority(&self) -> EmbeddedAuthority {
            EmbeddedAuthority::at(self.dir.path())
        }

        fn rename(&self, old: &str, new: &str) -> Result<Vec<String>> {
            let stores = self.authority();
            let mut authority = stores.clone();
            let paths = Paths::under(self.dir.path());
            rename(
                &paths,
                &self.herdr,
                authority.ledger_mut(),
                &stores,
                old,
                new,
                &NO_STEPS,
            )
        }

        /// Every file under the root but the locks, with its text.
        fn files(&self) -> Vec<(String, String)> {
            fn walk(root: &Path, dir: &Path, found: &mut Vec<(String, String)>) {
                for entry in fs::read_dir(dir).unwrap() {
                    let path = entry.unwrap().path();
                    let rel = path.strip_prefix(root).unwrap().display().to_string();
                    match path.is_dir() {
                        true => walk(root, &path, found),
                        false if rel.ends_with(".lock") => {}
                        false => found.push((rel, fs::read_to_string(&path).unwrap())),
                    }
                }
            }
            let mut found = vec![];
            walk(self.dir.path(), self.dir.path(), &mut found);
            found.sort();
            found
        }
    }

    #[test]
    fn renames_the_herd_file_and_the_prompt_files_only_it_names_with_its_references_to_them() {
        let s = Setup::new();
        s.write(
            "herds/old.toml",
            "# old's herd\nrepo = \"/r\"\n\n[template.grill]\nprompt_file = \"old-grill.md\" # live\n\n\
             [template.shared]\nprompt_file = \"old-shared.md\"\n\n\
             [template.repo]\nprompt_file = \"/r/docs/old-task.md\"\n\n\
             [lead]\nprompt_file = \"./old-lead.md\"\n",
        );
        s.write("herds/old-lead.md", "lead\n");
        s.write("herds/old-grill.md", "grill\n");
        s.write("herds/old-shared.md", "shared\n");
        s.write(
            "herds/live.toml",
            "repo = \"/r\"\n[template.x]\nprompt_file = \"old-shared.md\"\n",
        );

        s.rename("old", "new").unwrap();

        assert_eq!(
            s.read("herds/new.toml"),
            "# old's herd\nrepo = \"/r\"\n\n[template.grill]\nprompt_file = \"new-grill.md\" # live\n\n\
             [template.shared]\nprompt_file = \"old-shared.md\"\n\n\
             [template.repo]\nprompt_file = \"/r/docs/old-task.md\"\n\n\
             [lead]\nprompt_file = \"./new-lead.md\"\n"
        );
        assert_eq!(s.read("herds/new-lead.md"), "lead\n");
        assert_eq!(s.read("herds/new-grill.md"), "grill\n");
        assert_eq!(s.read("herds/old-shared.md"), "shared\n");
        for gone in ["herds/old.toml", "herds/old-lead.md", "herds/old-grill.md"] {
            assert!(!s.path(gone).exists(), "{gone}");
        }
    }

    /// Herd `old`, finished: a led herd with a pause, gate runs, a worker
    /// whose name an earlier run of another herd had, and one of `old`'s
    /// archived under a live member of another.
    fn finished() -> Setup {
        let mut s = Setup::new();
        s.write(
            "herds/old.toml",
            "repo = \"/r\"\n[lead]\nprompt_file = \"old-lead.md\"\n",
        );
        s.write("herds/old-lead.md", "lead\n");
        s.write("herds/live.toml", "repo = \"/r\"\n");
        s.write(
            "paused/old",
            r#"{"since":"2026-12-01T00:00:00Z","reason":"moving"}"#,
        );
        s.write("gates/old.jsonl", "live\n");
        s.write("gates/old.jsonl.1", "rotated\n");
        s.write("gates/older.jsonl", "another herd's\n");
        s.member(Setup::run("lead-old", "old", true));
        let mut worker = Setup::run("a", "old", true);
        worker["earlier"] = serde_json::json!([Setup::run("a", "live", true)]);
        s.member(worker);
        let mut other = Setup::run("b", "live", false);
        other["earlier"] = serde_json::json!([Setup::run("b", "old", true)]);
        s.member(other);
        s.write("reports/lead-old/mailbox.jsonl", REPORTS);
        s.write("reports/lead-old.jsonl", "");
        s.write("handoffs/lead-old/prev.md", "before\n");
        s.write("handoffs/lead-old/handoff.md", "carry on\n");
        s
    }

    const REPORTS: &str =
        "{\"at\":\"2026-12-01T00:00:00Z\",\"kind\":\"handoff\",\"text\":\"drained\"}\n";

    /// Each entry's herds, its own then its archived runs', by name.
    fn herds_by_name(s: &Setup) -> Vec<(String, Vec<String>)> {
        let entries = s.authority().ledger().entries().unwrap();
        let herds = |r: &AgentRecord| -> Vec<String> {
            let runs = std::iter::once(r).chain(&r.earlier);
            runs.map(|r| r.herd.clone().unwrap()).collect()
        };
        entries.iter().map(|(n, r)| (n.clone(), herds(r))).collect()
    }

    #[test]
    fn the_herds_runs_pause_and_gate_runs_become_the_new_herds() {
        let s = finished();

        s.rename("old", "new").unwrap();

        let of = |name: &str, herds: &[&str]| {
            let herds: Vec<String> = herds.iter().map(|h| h.to_string()).collect();
            (name.to_string(), herds)
        };
        assert_eq!(
            herds_by_name(&s),
            [
                of("a", &["new", "live"]),
                of("b", &["live", "new"]),
                of("lead-new", &["new"]),
            ]
        );
        let lead = &s.authority().ledger().entries().unwrap()["lead-new"];
        assert_eq!(lead.name, "lead-new");
        let pauses = s.authority().paused().all().unwrap();
        let pauses: Vec<_> = pauses
            .iter()
            .map(|(herd, reading)| (herd.as_str(), reading.pause().unwrap().reason.unwrap()))
            .collect();
        assert_eq!(pauses, [("new", "moving".to_string())]);
        assert_eq!(s.read("gates/new.jsonl"), "live\n");
        assert_eq!(s.read("gates/new.jsonl.1"), "rotated\n");
        assert_eq!(s.read("gates/older.jsonl"), "another herd's\n");
        assert!(!s.path("gates/old.jsonl").exists());
    }

    #[test]
    fn the_leads_handoff_and_mailbox_move_with_what_was_read_still_read() {
        use crate::report::Filter;
        let s = finished();
        let unread = |of: &EmbeddedAuthority| {
            let filter = Filter {
                names: &[],
                herd: None,
                all: false,
                since: None,
                tail: None,
            };
            let read = of.mailboxes().reports(of.ledger(), &filter).unwrap();
            read.entries.len()
        };
        assert_eq!(unread(&s.authority()), 1);

        s.rename("old", "new").unwrap();

        let after = s.authority();
        let handoff = after.handoffs().find("lead-new").unwrap();
        assert_eq!(fs::read_to_string(handoff).unwrap(), "carry on\n");
        assert_eq!(s.read("handoffs/lead-new/prev.md"), "before\n");
        assert_eq!(after.handoffs().find("lead-old"), None);
        assert!(!after.mailboxes().has("lead-old"));
        assert_eq!(after.mailboxes().history("lead-new").unwrap().0.len(), 1);
        assert_eq!(unread(&after), 0, "read reports came back as new");
    }

    /// What `loopherd reports` would print now, and marks as read.
    fn unread(s: &Setup) -> usize {
        let filter = crate::report::Filter {
            names: &[],
            herd: None,
            all: false,
            since: None,
            tail: None,
        };
        let stores = s.authority();
        let read = stores.mailboxes().reports(stores.ledger(), &filter);
        read.unwrap().entries.len()
    }

    /// Where each reader of the mailboxes keeps how far it has read.
    const CURSORS: [&str; 3] = [
        "reports/.cursor",
        "reports/.watch-cursor",
        "reports/.done-cursor",
    ];

    #[test]
    fn a_removed_herds_read_position_doesnt_hide_the_moved_leads_unread_reports() {
        let s = finished();
        // As `herd remove new` leaves it: lead-new's mailbox gone, its offsets not.
        for cursor in CURSORS {
            s.write(cursor, r#"{"lead-new":9,"lead-new/mailbox.jsonl":64}"#);
        }

        s.rename("old", "new").unwrap();

        for cursor in CURSORS {
            assert_eq!(s.read(cursor), "{}", "{cursor}");
        }
        assert_eq!(unread(&s), 1);
    }

    #[test]
    fn a_failed_rename_puts_every_read_position_back() {
        let s = finished();
        for cursor in CURSORS {
            s.write(cursor, r#"{"lead-new/mailbox.jsonl":64}"#);
        }
        let before = s.files();

        fails_to_save(&s);

        assert_eq!(s.files(), before);
        assert_eq!(unread(&s), 1);
    }

    #[test]
    fn questions_and_land_words_waiting_for_the_lead_wait_for_the_new_one() {
        let s = finished();
        s.write("reports/locks+old/mailbox.jsonl", REPORTS);
        s.write("reports/land+lead-old/mailbox.jsonl", REPORTS);

        s.rename("old", "new").unwrap();

        assert_eq!(s.read("reports/locks+new/mailbox.jsonl"), REPORTS);
        assert_eq!(s.read("reports/land+lead-new/mailbox.jsonl"), REPORTS);
    }

    /// That renaming `old` to `new` is refused with `why`, changing nothing.
    fn refused(s: &Setup, new: &str, why: &str) {
        let before = s.files();
        let err = format!("{:#}", s.rename("old", new).unwrap_err());
        assert!(err.contains(why), "{err}");
        assert_eq!(s.files(), before, "{err}");
    }

    #[test]
    fn refuses_while_a_worker_or_the_lead_is_not_retired() {
        for open in ["a", "lead-old"] {
            let mut s = finished();
            s.member(Setup::run(open, "old", false));

            refused(
                &s,
                "new",
                &format!("loopherd retire --close {open}  # not retired"),
            );
        }
    }

    #[test]
    fn refuses_a_name_no_herd_or_lead_can_have() {
        let s = finished();
        for name in ["", ".new", "a/b", "New", "a-name-too-long-to-start-a-lead"] {
            refused(&s, name, "refused");
        }
    }

    #[test]
    fn refuses_a_name_that_has_a_herd_file_even_its_own() {
        let s = finished();
        refused(&s, "live", "live already has a herd file");
        refused(&s, "old", "old already has a herd file");
    }

    #[test]
    fn refuses_a_name_that_still_has_a_removed_herds_history() {
        let mut s = finished();
        s.member(Setup::run("c", "new", true));
        refused(&s, "new", "c still holds a run of an earlier herd new");

        for left in [
            "paused/new",
            "gates/new.jsonl",
            "herds/new-lead.md",
            "reports/lead-new/mailbox.jsonl",
            "handoffs/lead-new/handoff.md",
        ] {
            let s = finished();
            s.write(left, "left over\n");
            refused(&s, "new", "already exists");
        }
    }

    #[test]
    fn refuses_when_herdr_cant_be_reached() {
        let s = finished();
        s.herdr.set_unreachable(true);
        refused(
            &s,
            "new",
            "refused: can't ask herdr whether a's tab is closed",
        );
    }

    #[test]
    fn refuses_a_herd_with_no_file() {
        let s = finished();
        let err = s.rename("gone", "new").unwrap_err().to_string();
        assert!(err.starts_with("no herd gone: no "), "{err}");
    }

    /// The files' ledger, whose rename runs in full but is never saved.
    struct FailsToSave(crate::ledger::MemLedger);

    impl Ledger for FailsToSave {
        fn entries(&self) -> Result<std::collections::BTreeMap<String, AgentRecord>> {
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
            self.0.remove_herd(herd, before)
        }
        fn rename_herd(
            &mut self,
            old: &str,
            new: &str,
            lead: Option<(&str, &str)>,
            resumed: bool,
            before: &mut dyn FnMut() -> Result<()>,
        ) -> Result<usize> {
            self.0
                .clone()
                .rename_herd(old, new, lead, resumed, before)?;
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

    /// Renames `old` to `new` with a ledger whose save fails once everything has moved.
    fn fails_to_save(s: &Setup) {
        let stores = s.authority();
        let entries = stores.ledger().entries().unwrap();
        let mut ledger = FailsToSave(crate::ledger::MemLedger(entries, vec![]));
        let paths = Paths::under(s.dir.path());
        let err = rename(
            &paths,
            &s.herdr,
            &mut ledger,
            &stores,
            "old",
            "new",
            &NO_STEPS,
        )
        .unwrap_err();
        assert_eq!(format!("{err:#}"), "nothing was renamed: ledger: disk full");
    }

    #[test]
    fn a_ledger_that_cant_be_saved_puts_every_file_back() {
        let s = finished();
        s.write("reports/.cursor", "{\"lead-old/mailbox.jsonl\":5}");
        let before = s.files();
        fails_to_save(&s);
        assert_eq!(s.files(), before);
    }

    /// Where a rename is killed, leaving everything as it was then.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Killed {
        /// The herd file still `old`'s, some of its records moved.
        AtTheGateRuns,
        BeforeTheLedgerIsSaved,
        AfterTheLedgerIsSaved,
    }

    /// The files' stores, whose rename is killed at `at`.
    struct Interrupted {
        files: EmbeddedAuthority,
        gates: KilledGates,
        at: Killed,
    }

    struct KilledGates(EmbeddedAuthority, Killed);

    impl crate::authority::Gates for KilledGates {
        fn record(&self, herd: &str, run: &crate::gate_runs::GateRun) -> Result<()> {
            self.0.gates().record(herd, run)
        }
        fn read(&self, herd: &str) -> (Vec<crate::gate_runs::GateRun>, Vec<String>) {
            self.0.gates().read(herd)
        }
        fn rename(&self, old: &str, new: &str, step: Step) -> Result<Vec<crate::authority::Moved>> {
            assert!(
                (self.1, step) != (Killed::AtTheGateRuns, Step::Move),
                "killed"
            );
            self.0.gates().rename(old, new, step)
        }
        fn stored(&self, herd: &str) -> Result<Vec<crate::authority::Stored>> {
            self.0.gates().stored(herd)
        }
        fn delete(&self, stored: &crate::authority::Stored) -> Result<()> {
            self.0.gates().delete(stored)
        }
    }

    impl Authority for Interrupted {
        fn ledger(&self) -> &dyn Ledger {
            self.files.ledger()
        }
        fn ledger_mut(&mut self) -> &mut dyn Ledger {
            self
        }
        fn shepherd(&self) -> &dyn crate::authority::ShepherdRecord {
            self.files.shepherd()
        }
        fn mailboxes(&self) -> &dyn crate::report::Mailboxes {
            self.files.mailboxes()
        }
        fn handoffs(&self) -> &dyn crate::authority::Handoffs {
            self.files.handoffs()
        }
        fn paused(&self) -> &dyn crate::authority::Paused {
            self.files.paused()
        }
        fn herds(&self) -> &dyn crate::authority::Herds {
            self.files.herds()
        }
        fn locks(&self) -> &dyn crate::authority::Locks {
            self.files.locks()
        }
        fn gates(&self) -> &dyn crate::authority::Gates {
            &self.gates
        }
    }

    impl Ledger for Interrupted {
        fn entries(&self) -> Result<std::collections::BTreeMap<String, AgentRecord>> {
            self.files.ledger().entries()
        }
        fn record(&mut self, r: AgentRecord) -> Result<()> {
            self.files.ledger_mut().record(r)
        }
        fn update(
            &mut self,
            name: &str,
            change: &mut dyn FnMut(&mut AgentRecord) -> Result<()>,
        ) -> Result<AgentRecord> {
            self.files.ledger_mut().update(name, change)
        }
        fn remove_herd(
            &mut self,
            herd: &str,
            before: &mut dyn FnMut(&[String]) -> Result<()>,
        ) -> Result<crate::ledger::RemovedHerd> {
            self.files.ledger_mut().remove_herd(herd, before)
        }
        fn rename_herd(
            &mut self,
            old: &str,
            new: &str,
            lead: Option<(&str, &str)>,
            resumed: bool,
            before: &mut dyn FnMut() -> Result<()>,
        ) -> Result<usize> {
            let at = self.at;
            let ledger = self.files.ledger_mut();
            let renamed = ledger.rename_herd(old, new, lead, resumed, &mut || {
                before()?;
                assert!(at != Killed::BeforeTheLedgerIsSaved, "killed");
                Ok(())
            });
            assert!(at != Killed::AfterTheLedgerIsSaved, "killed");
            renamed
        }
        fn started(
            &mut self,
            mailboxes: &dyn crate::report::Mailboxes,
            name: &str,
            at: std::time::SystemTime,
            resumed: bool,
        ) -> Result<Option<String>> {
            self.files
                .ledger_mut()
                .started(mailboxes, name, at, resumed)
        }
    }

    impl Setup {
        /// Renames `old` to `new`, killed at `at`.
        fn killed(&self, at: Killed) {
            let interrupted = || Interrupted {
                files: self.authority(),
                gates: KilledGates(self.authority(), at),
                at,
            };
            let (stores, mut ledger) = (interrupted(), interrupted());
            let paths = Paths::under(self.dir.path());
            let run = std::panic::AssertUnwindSafe(|| {
                rename(
                    &paths,
                    &self.herdr,
                    &mut ledger,
                    &stores,
                    "old",
                    "new",
                    &NO_STEPS,
                )
            });
            assert!(std::panic::catch_unwind(run).is_err(), "{at:?}");
        }
    }

    const KILLS: [Killed; 3] = [
        Killed::AtTheGateRuns,
        Killed::BeforeTheLedgerIsSaved,
        Killed::AfterTheLedgerIsSaved,
    ];

    #[test]
    fn a_paused_herd_stays_paused_under_whichever_name_has_its_file_when_killed_partway() {
        for at in KILLS {
            let s = finished();
            s.killed(at);

            let stores = s.authority();
            let names = stores.herds().names().unwrap();
            let named: Vec<_> = names.iter().filter(|h| *h != "live").collect();
            assert_eq!(named.len(), 1, "{at:?}: {named:?}");
            let pause = stores.paused().read(named[0]).pause();
            assert!(pause.is_some(), "{at:?}: {} isn't paused", named[0]);
        }
    }

    #[test]
    fn a_rerun_finishes_a_rename_killed_partway() {
        let whole = |s: &Setup| {
            s.write(
                "reports/.cursor",
                r#"{"lead-old/mailbox.jsonl":5,"lead-new":9}"#,
            );
        };
        let expected = finished();
        whole(&expected);
        expected.rename("old", "new").unwrap();
        let root = |s: &Setup| s.dir.path().display().to_string();
        for at in KILLS {
            let s = finished();
            whole(&s);
            s.killed(at);

            s.rename("old", "new")
                .unwrap_or_else(|e| panic!("{at:?}: {e:#}"));

            assert_eq!(s.files(), expected.files(), "{at:?} in {}", root(&s));
        }
    }

    #[test]
    fn a_rerun_that_fails_leaves_the_rename_to_finish_and_says_how() {
        let s = finished();
        s.killed(Killed::BeforeTheLedgerIsSaved);
        let stores = s.authority();
        let entries = stores.ledger().entries().unwrap();
        let mut ledger = FailsToSave(crate::ledger::MemLedger(entries, vec![]));
        let paths = Paths::under(s.dir.path());

        let err = rename(
            &paths,
            &s.herdr,
            &mut ledger,
            &stores,
            "old",
            "new",
            &NO_STEPS,
        )
        .unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "still partly renamed; run loopherd herd rename old new again to finish it: \
             ledger: disk full"
        );
        s.rename("old", "new").unwrap();
        assert_eq!(s.read("handoffs/lead-new/handoff.md"), "carry on\n");
    }

    #[test]
    fn a_rerun_still_says_where_the_old_leads_worktree_is() {
        for at in KILLS {
            let mut s = finished();
            let clone = s.path("worktrees/lead-old");
            fs::create_dir_all(&clone).unwrap();
            let mut lead = Setup::run("lead-old", "old", true);
            lead["worktree"] = serde_json::json!(clone);
            s.member(lead);
            s.killed(at);

            let out = s.rename("old", "new").unwrap().join("\n");

            assert!(out.contains(&clone.display().to_string()), "{at:?}: {out}");
        }
    }

    #[test]
    fn an_interrupted_rename_is_finished_before_any_other() {
        for at in KILLS {
            let mut s = finished();
            s.member(Setup::run("b", "live", true));
            s.killed(at);
            for (old, new) in [("new", "old"), ("old", "third"), ("live", "third")] {
                let before = s.files();
                let err = format!("{:#}", s.rename(old, new).unwrap_err());
                assert_eq!(
                    err,
                    "refused: renaming old to new was interrupted; finish it first: \
                     loopherd herd rename old new",
                    "{at:?}"
                );
                assert_eq!(s.files(), before);
            }
        }
    }

    #[test]
    fn removing_a_partly_renamed_herd_forgets_the_rename() {
        for (at, holds) in [
            (Killed::AtTheGateRuns, "old"),
            (Killed::BeforeTheLedgerIsSaved, "new"),
        ] {
            let s = finished();
            s.killed(at);
            let stores = s.authority();
            let file = stores.herds().stored(holds).unwrap().unwrap();
            stores.herds().delete(&file).unwrap();

            // A herd made since under the other names is no part of it.
            s.write("herds/new.toml", "repo = \"/r\"\n");
            s.write("herds/third.toml", "repo = \"/r\"\n");
            s.rename("third", "fourth").unwrap();
            assert!(s.path("herds/new.toml").exists(), "{at:?}");
        }
    }

    /// Deletes `old`'s file after a kill and writes an unrelated `new` by hand.
    fn replace_by_hand(s: &Setup) {
        fs::remove_file(s.path("herds/old.toml")).unwrap();
        s.write("herds/new.toml", "repo = \"/private\"\n");
    }

    #[test]
    fn a_herd_written_by_hand_under_the_new_name_isnt_taken_for_the_renamed_one() {
        let s = finished();
        s.killed(Killed::AtTheGateRuns);
        replace_by_hand(&s);

        refused(&s, "new", "no herd old");

        let herds = s.authority();
        assert_eq!(herds.herds().unfinished_rename("old").unwrap(), None);
        // Nor does what is left of it hold up another.
        s.write("herds/third.toml", "repo = \"/r\"\n");
        s.rename("third", "fourth").unwrap();
        assert_eq!(s.read("herds/new.toml"), "repo = \"/private\"\n");
    }

    #[test]
    fn a_rename_killed_as_its_definition_moves_goes_by_what_that_read() {
        let killed = |definition: &str| {
            let s = Setup::new();
            s.write("herds/new.toml", definition);
            let note = serde_json::json!({
                "old": "old", "new": "new", "prompts": [],
                "definition": {"moving": "repo = \"/r\"\n"},
            });
            s.write("herds/.renaming.json", &note.to_string());
            s
        };
        killed("repo = \"/r\"\n").rename("old", "new").unwrap();
        refused(&killed("repo = \"/private\"\n"), "new", "no herd old");
    }

    #[test]
    fn a_herd_with_no_members_or_lead_is_renamed() {
        let s = Setup::new();
        s.write("herds/old.toml", "repo = \"/r\"\n");
        s.rename("old", "new").unwrap();
        assert_eq!(s.read("herds/new.toml"), "repo = \"/r\"\n");
        assert!(!s.path("herds/old.toml").exists());
    }

    #[test]
    fn prints_what_it_renamed_then_the_steps_left_to_the_human() {
        let mut s = finished();
        let clone = s.path("worktrees/lead-old");
        fs::create_dir_all(&clone).unwrap();
        let mut lead = Setup::run("lead-old", "old", true);
        lead["worktree"] = serde_json::json!(clone);
        s.member(lead);
        s.write(
            "herds/old.toml",
            "repo = \"/r\"\n[lead]\nprompt_file = \"old-lead.md\"\n[queue]\ntemplate = \"t\"\n\
             source = \"\"\"\nready --label herd:old\nready --label herd:older\n\"\"\"\n\
             max = 1\n[template.t]\nparams = [\"k\"]\nprompt = \"go\"\n",
        );
        s.write(
            "herds/old-lead.md",
            "You lead a herd.\nFile cards as herd:old.\n",
        );
        s.write("herds/live.toml", "repo = \"/r\"\n# not herd:old's cards\n");
        s.write(
            "config.toml",
            "[max]\nold = 2\n\n[gh_accounts]\nold = \"me\"\n",
        );
        s.write("credentials/old.key", "k\n");
        s.write(
            "lfs-locks/1.json",
            r#"{"origin":"o","user":"u","locks":[{"id":"7","path":"a.bin","herd":"old","member":"a","taken":"t"}]}"#,
        );

        let out = s.rename("old", "new").unwrap();

        let root = s.dir.path().display();
        let expected = format!(
            "moved {root}/paused/old to {root}/paused/new\n\
                 moved {root}/reports/lead-old to {root}/reports/lead-new\n\
                 moved {root}/reports/lead-old.jsonl to {root}/reports/lead-new.jsonl\n\
                 moved {root}/handoffs/lead-old to {root}/handoffs/lead-new\n\
                 moved {root}/gates/old.jsonl.1 to {root}/gates/new.jsonl.1\n\
                 moved {root}/gates/old.jsonl to {root}/gates/new.jsonl\n\
                 moved {root}/herds/old-lead.md to {root}/herds/new-lead.md\n\
                 moved {root}/herds/old.toml to {root}/herds/new.toml\n\
                 made old's runs new's in 3 ledger entries\n\
                 renamed ledger entry lead-old to lead-new\n\
                 left to you:\n\
                 \x20 on your tracker, relabel its tasks, such as herd:old to herd:new\n\
                 \x20 {root}/herds/live.toml line 2 still names old; change it if it filters by that name\n\
                 \x20 {root}/herds/new.toml line 7 still names old; change it if it filters by that name\n\
                 \x20 {root}/herds/new-lead.md line 2 still names old; change it if it should follow the herd\n\
                 \x20 in /r, change the docs that name old\n\
                 \x20 loopherd retire --close lead-new  # before loopherd lead new: removes the old lead's worktree {clone}\n\
                 \x20 {root}/config.toml: rename old to new under [max] and [gh_accounts]\n\
                 \x20 loopherd merge-guard new  # its credentials are still old's: {root}/credentials/old.key\n\
                 \x20 git lfs unlock --id 7  # a.bin, once a's work in it is merged or dropped: loopherd recorded the lock under old and won't free it\n\
                 \x20 loopherd lead new, then loopherd restart lead-new --force: starts it on the old lead's handoff",
            clone = clone.display()
        );
        assert_eq!(out, expected.lines().collect::<Vec<_>>());
    }

    #[test]
    fn each_step_runs_once_its_files_are_where_it_says_and_the_last_again_in_a_rerun() {
        let s = Setup::new();
        s.write("herds/old.toml", "repo = \"/r\"\n");
        let places = || {
            ["herds/old.toml", "herds/new.toml", "herds/.renaming.json"]
                .map(|file| s.path(file).exists())
        };
        let ran = std::cell::RefCell::new(vec![]);
        let run = |fails: bool| {
            let moving = || {
                ran.borrow_mut().push(("moving", places()));
                Ok(())
            };
            let moved = || {
                ran.borrow_mut().push(("moved", places()));
                match fails {
                    true => bail!("killed"),
                    false => Ok(()),
                }
            };
            let steps = Steps {
                moving: &moving,
                moved: &moved,
            };
            let stores = s.authority();
            let mut authority = stores.clone();
            let paths = Paths::under(s.dir.path());
            let ledger = authority.ledger_mut();
            rename(&paths, &s.herdr, ledger, &stores, "old", "new", &steps)
        };

        let err = format!("{:#}", run(true).unwrap_err());
        assert!(
            err.contains("run loopherd herd rename old new again"),
            "{err}"
        );
        run(false).unwrap();

        assert_eq!(
            *ran.borrow(),
            [
                ("moving", [true, false, false]),
                ("moved", [false, true, true]),
                ("moving", [false, true, true]),
                ("moved", [false, true, true]),
            ]
        );
    }
}
