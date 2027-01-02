//! Reopening a view pane that herdr going down killed. herdr restores the
//! pane under its ID and label, but as a bare shell, so the view records
//! itself while it runs and a startup after a restart reopens it.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::{BESIDE, Layout, SHARE, VIEW, VIEW_TITLE, views_in_tab_of};
use crate::herdr::events::PaneNotFound;
use crate::herdr::{ForegroundProcess, Herdr, Placement, wait_for_shell_prompt};
use crate::{platform, replace};

/// A view running in `pane`, in `tab` of the herdr at `socket`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenView {
    pub pane: String,
    pub tab: String,
    pub socket: PathBuf,
    /// The pane the view was split off, if it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub beside: Option<String>,
    /// Run in the plugin's view pane, not typed into a shell.
    #[serde(default)]
    pub plugin: bool,
}

/// One directory per herdr socket: pane IDs repeat across servers.
fn dir(state: &Path, socket: &Path) -> PathBuf {
    views_dir(state).join(platform::file_name(&socket.to_string_lossy()))
}

fn views_dir(state: &Path) -> PathBuf {
    state.join("views")
}

/// The directories of the herdr at `socket`: `socket`'s own, which may not
/// exist, and one per other form of its path that views recorded.
fn dirs_of(state: &Path, socket: &Path) -> Vec<PathBuf> {
    let own = dir(state, socket);
    let mut dirs: Vec<PathBuf> = fs::read_dir(views_dir(state))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|dir| {
            *dir != own
                && records_in(dir)
                    .iter()
                    .any(|(_, view)| crate::worktree::same_dir(&view.socket, socket))
        })
        .collect();
    dirs.push(own);
    dirs
}

fn records_in(dir: &Path) -> Vec<(PathBuf, OpenView)> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter_map(|path| {
            let view = serde_json::from_slice(&fs::read(&path).ok()?).ok()?;
            Some((path, view))
        })
        .collect()
}

fn path(state: &Path, socket: &Path, pane: &str) -> PathBuf {
    dir(state, socket).join(platform::file_name(&format!("{pane}.json")))
}

/// Removes the view's record under the name a version before
/// [`platform::file_name`] gave it, which Windows never took.
fn forget_earlier(state: &Path, socket: &Path, pane: &str) -> Result<()> {
    let folder = socket
        .to_string_lossy()
        .replace('%', "%25")
        .replace('/', "%2F");
    let earlier = views_dir(state).join(folder).join(format!("{pane}.json"));
    match cfg!(unix) && earlier != path(state, socket, pane) {
        true => remove_if_there(&earlier),
        false => Ok(()),
    }
}

fn remove_if_there(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// Records the view and clears its socket's gone-stamp: the herdr is back.
/// A stamp that can't be cleared fails the record, which a sweep would
/// otherwise judge by that old stamp.
pub fn record(state: &Path, view: &OpenView) -> Result<()> {
    record_racing(state, view, || {})
}

/// `before_persist` runs where another process's sweep can remove the dir.
fn record_racing(state: &Path, view: &OpenView, mut before_persist: impl FnMut()) -> Result<()> {
    let dir = dir(state, &view.socket);
    let path = path(state, &view.socket, &view.pane);
    let written = || format!("write {}", path.display());
    fs::create_dir_all(&dir).with_context(written)?;
    // Written beside the views, not among them, so a reopen never reads half a record.
    let mut temp = tempfile::NamedTempFile::new_in(state).with_context(written)?;
    serde_json::to_writer_pretty(&mut temp, view).with_context(written)?;
    let mut temp = temp.into_temp_path();
    clear_gone_stamp(&dir)?;
    // Or a restart would reopen the pane's earlier view beside this one.
    forget_earlier(state, &view.socket, &view.pane)?;
    for attempt in 1.. {
        before_persist();
        match replace::persist(temp, &path) {
            Ok(_) => break,
            // A sweep removed the emptied dir; make it again.
            Err(e) if e.error.kind() == io::ErrorKind::NotFound && attempt < 3 => {
                temp = e.path;
                fs::create_dir_all(&dir).with_context(written)?;
            }
            Err(e) => return Err(e.error).with_context(written),
        }
    }
    Ok(())
}

/// Forgets the view in `pane` on the herdr at `socket`, so no restart reopens it.
pub fn forget(state: &Path, socket: &Path, pane: &str) -> Result<()> {
    remove_if_there(&path(state, socket, pane))?;
    forget_earlier(state, socket, pane)
}

/// The panes of the views recorded on the herdr at `socket`. After a restart
/// each is a bare shell that belongs to its view's reopen, not to a member.
/// A record matches whatever form of the socket path its view saw.
pub fn recorded_panes(state: &Path, socket: &Path) -> Vec<String> {
    dirs_of(state, socket)
        .iter()
        .flat_map(|dir| records_in(dir))
        .map(|(_, view)| view.pane)
        .collect()
}

/// Reopens the views recorded on the herdr at `socket` that its restart
/// killed. `handed_off` is asked only when one is recorded: after a live
/// handoff the views kept running, so only records whose pane is gone are
/// forgotten. A view comes back when herdr restored its pane, now a bare shell: split off the pane it sat beside, else off that
/// bare pane, which is then closed. One line per view.
pub fn reopen(
    herdr: &dyn Herdr,
    state: &Path,
    socket: &Path,
    layout: Layout,
    prompt_timeout: Duration,
    handed_off: &mut dyn FnMut() -> bool,
) -> Vec<String> {
    let mut paths: Vec<PathBuf> = dirs_of(state, socket)
        .iter()
        .filter_map(|dir| fs::read_dir(dir).ok())
        .flat_map(|entries| entries.flatten().map(|e| e.path()))
        .collect();
    paths.sort();
    let mut lines = vec![];
    let mut views = vec![];
    for path in paths {
        match fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<OpenView>(&bytes).ok())
        {
            Some(view) => views.push((path, view)),
            None => lines.push(format!(
                "warning: {} isn't a view record; left as it is",
                path.display()
            )),
        }
    }
    if views.is_empty() {
        return lines;
    }
    if handed_off() {
        for (path, view) in views {
            match herdr.pane(&view.pane) {
                Ok(_) => {}
                Err(e) if e.is::<PaneNotFound>() => lines.push(match fs::remove_file(&path) {
                    Ok(()) => format!("view in {} forgotten: its pane is gone", view.pane),
                    Err(e) => format!("warning: remove {}: {e}", path.display()),
                }),
                Err(e) => lines.push(format!(
                    "warning: view in {} kept: couldn't tell whether its pane is gone: {e:#}",
                    view.pane
                )),
            }
        }
        return lines;
    }
    for (path, view) in views {
        let (line, forget) = match reopen_one(herdr, &view, layout, prompt_timeout) {
            Ok(Reopened::Done(line)) => (line, true),
            Ok(Reopened::Running) => (
                format!("view in {} still runs; left as it is", view.pane),
                false,
            ),
            Err(e) => (
                format!(
                    "view in {} not reopened yet, its record kept: {e:#}",
                    view.pane
                ),
                false,
            ),
        };
        lines.push(line);
        if forget && let Err(e) = fs::remove_file(&path) {
            lines.push(format!("warning: remove {}: {e}", path.display()));
        }
    }
    lines
}

/// How long a herdr's socket stays gone before a sweep forgets its records.
const ABANDONED_AFTER: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// Forgets the records of other herdrs whose socket a sweep has found gone,
/// at every sweep since, for [`ABANDONED_AFTER`]: a herdr that never comes
/// back can't prune its own. The first sweep to find one gone stamps `now`
/// beside its records, and finding the socket again clears the stamp. Only a
/// socket path reported as not found is gone. One line per record forgotten.
pub fn sweep_abandoned(state: &Path, socket: &Path, now: SystemTime) -> Vec<String> {
    sweep_racing(state, socket, now, || {})
}

/// `before_remove` runs where the herdr can come back and record a view again.
fn sweep_racing(
    state: &Path,
    socket: &Path,
    now: SystemTime,
    mut before_remove: impl FnMut(),
) -> Vec<String> {
    let mut lines = vec![];
    let own = dirs_of(state, socket);
    for dir in &own {
        warn_on_err(clear_gone_stamp(dir), &mut lines);
    }
    let Ok(entries) = fs::read_dir(views_dir(state)) else {
        return lines;
    };
    for dir in entries.flatten().map(|e| e.path()) {
        if own.contains(&dir) || !dir.is_dir() {
            continue;
        }
        let records = records_in(&dir);
        let Some((_, first)) = records.first() else {
            continue;
        };
        if !still_gone(&first.socket, &dir, &mut lines) {
            continue;
        }
        let stamp = gone_stamp(&dir);
        let since = now
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default();
        let Some(gone_since) = fs::read_to_string(&stamp)
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .map(Duration::from_secs)
        else {
            if let Err(e) = fs::write(&stamp, since.as_secs().to_string()) {
                lines.push(format!("warning: write {}: {e}", stamp.display()));
            }
            continue;
        };
        if since.saturating_sub(gone_since) < ABANDONED_AFTER {
            continue;
        }
        for (path, view) in records {
            before_remove();
            if !still_gone(&view.socket, &dir, &mut lines) {
                break;
            }
            lines.push(match fs::remove_file(&path) {
                Ok(()) => format!(
                    "view in {} forgotten: its herdr at {} has been gone 30 days",
                    view.pane,
                    view.socket.display()
                ),
                Err(e) => format!("warning: remove {}: {e}", path.display()),
            });
        }
        // Fails while any file is left, which keeps the directory and its stamp.
        if fs::remove_dir(&dir).is_ok() {
            warn_on_err(clear_gone_stamp(&dir), &mut lines);
        }
    }
    lines
}

/// Whether `socket` is reported as not found. Finding it clears the stamp
/// beside its records in `dir`.
fn still_gone(socket: &Path, dir: &Path, lines: &mut Vec<String>) -> bool {
    match socket.try_exists() {
        Ok(false) => true,
        Ok(true) => {
            warn_on_err(clear_gone_stamp(dir), lines);
            false
        }
        Err(_) => false,
    }
}

fn clear_gone_stamp(dir: &Path) -> Result<()> {
    clear_stamp_within(replace::REPLACE_DENIED_WAIT, &gone_stamp(dir), |stamp| {
        fs::remove_file(stamp)
    })
}

/// Clears `stamp` with `remove`, outlasting denials for up to `bound`. Windows
/// also denies removing a directory as a file, which no wait changes.
fn clear_stamp_within(
    bound: Duration,
    stamp: &Path,
    mut remove: impl FnMut(&Path) -> io::Result<()>,
) -> Result<()> {
    let bound = match stamp.is_dir() {
        true => Duration::ZERO,
        false => bound,
    };
    match replace::retry_denied(bound, || remove(stamp)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("remove {}", stamp.display()))
        }
        _ => Ok(()),
    }
}

fn warn_on_err(outcome: Result<()>, lines: &mut Vec<String>) {
    if let Err(e) = outcome {
        lines.push(format!("warning: {e:#}"));
    }
}

/// Beside a socket's records, not among them, so a reopen never reads it.
fn gone_stamp(dir: &Path) -> PathBuf {
    let mut stamp = dir.as_os_str().to_owned();
    stamp.push(".gone");
    stamp.into()
}

const PROMPT_POLL: Duration = Duration::from_millis(100);

enum Reopened {
    /// Reopened, or not to be: the line says which.
    Done(String),
    /// The recorded view is the one running there, so herdr didn't restart under it.
    Running,
}

fn reopen_one(
    herdr: &dyn Herdr,
    view: &OpenView,
    layout: Layout,
    prompt_timeout: Duration,
) -> Result<Reopened> {
    let not_found = |e: &anyhow::Error| e.is::<PaneNotFound>();
    let restored = match herdr.pane(&view.pane) {
        Err(e) if not_found(&e) => {
            return Ok(Reopened::Done(format!(
                "view in {} not reopened: herdr didn't restore its pane, so it was closed before herdr stopped",
                view.pane
            )));
        }
        restored => restored?,
    };
    // A pane keeps its ID moving between the tabs of its workspace, so the
    // view is reopened in whichever tab herdr has it in now.
    if view.plugin && restored.label.as_deref() != Some(VIEW_TITLE) {
        return Ok(Reopened::Done(format!(
            "view in {} not reopened: its pane was renamed",
            view.pane
        )));
    }
    // Probed directly, so a failed pane listing can't read as no view running.
    if runs_view(herdr, &view.pane)? {
        return Ok(Reopened::Running);
    }
    // A shell pane is closed only once it shows nothing but its prompt.
    if !view.plugin {
        wait_for_shell_prompt(herdr, &view.pane, prompt_timeout, PROMPT_POLL)?;
    }
    let target = match view.beside.as_deref().map(|b| (b, herdr.pane(b))) {
        Some((beside, Ok(p))) if p.tab_id == restored.tab_id => beside,
        Some((_, Err(e))) if !not_found(&e) => return Err(e),
        _ => &view.pane,
    };
    let mut running = None;
    for open in views_in_tab_of(herdr, &restored)? {
        if open == view.pane {
            continue;
        }
        match runs_view(herdr, &open) {
            Ok(true) => {
                running = Some(open);
                break;
            }
            Ok(false) => {}
            // Closed since the listing, or not started yet: either way no view runs there.
            Err(e) if not_found(&e) => {}
            Err(e) => return Err(e),
        }
    }
    let line = match running {
        Some(open) => format!(
            "view in {} not reopened: a view already runs in {open}",
            view.pane
        ),
        None => {
            // Opened before the bare pane closes, so a refused open leaves it to retry.
            let placement = Placement::Split {
                pane: target.into(),
                side: layout.view_side(),
                share: SHARE,
                focus: false,
            };
            herdr.open_plugin_pane(VIEW, &placement, &[(BESIDE, target)])?;
            format!("view in {} reopened beside {target}", view.pane)
        }
    };
    Ok(Reopened::Done(match herdr.close_pane(&view.pane) {
        Ok(()) => line,
        Err(e) => format!("{line}; its bare pane stays: {e:#}"),
    }))
}

/// Told apart from a bare shell by its process, as focusing it would
/// switch the human's tab. With no argv from herdr, a `loopherd` process
/// is taken for the view, sparing a live view from being closed. The
/// plugin's view runs `sh loopherd.sh view` until the wrapper execs loopherd.
fn runs_view(herdr: &dyn Herdr, pane: &str) -> Result<bool> {
    let named = |path: &str, name: &str| Path::new(path).file_name().is_some_and(|n| n == name);
    let is_view = |p: &ForegroundProcess| match p.argv.as_slice() {
        [] => p.name == "loopherd",
        [.., wrapper, view] if named(wrapper, "loopherd.sh") && view == VIEW => true,
        [bin, rest @ ..] => {
            named(bin, "loopherd") && rest.first().map(String::as_str) == Some(VIEW)
        }
    };
    Ok(herdr.foreground_processes(pane)?.iter().any(is_view))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::herdr::fake::{FAKE_SOCKET, FakeHerdr};
    use crate::herdr::{MoveTo, Placement, Side};
    use crate::view_pane::BESIDE;

    /// A tab `w1:t1` holding the shepherd's pane `w1:p1`, its Claude not yet
    /// resumed, and the bare pane `w1:p2` herdr restored the view's pane as.
    fn restarted() -> FakeHerdr {
        let herdr = FakeHerdr::new(&[("w1", "loopherd")]);
        let shepherd = herdr
            .create_tab("w1", Path::new("/src"), "shepherd", &[])
            .unwrap()
            .pane_id;
        assert_eq!(shepherd, "w1:p1");
        let husk = herdr.split("w1:t1", Path::new("/src"));
        assert_eq!(husk, "w1:p2");
        herdr.set_label(&husk, "loopherd view");
        herdr
    }

    fn view_in(pane: &str, beside: &str) -> OpenView {
        OpenView {
            pane: pane.into(),
            tab: "w1:t1".into(),
            socket: PathBuf::from(FAKE_SOCKET),
            beside: Some(beside.into()),
            plugin: true,
        }
    }

    /// A view typed into the shell of `pane`, which knows no neighbour.
    fn typed_in(pane: &str) -> OpenView {
        OpenView {
            beside: None,
            plugin: false,
            ..view_in(pane, "")
        }
    }

    fn split_off(pane: &str, side: Side) -> Placement {
        Placement::Split {
            pane: pane.into(),
            side,
            share: 0.4,
            focus: false,
        }
    }

    #[test]
    fn a_view_herdr_restored_bare_reopens_beside_the_pane_it_sat_beside() {
        let state = tempfile::tempdir().unwrap();
        let herdr = restarted();
        record(state.path(), &view_in("w1:p2", "w1:p1")).unwrap();

        let lines = reopen(
            &herdr,
            state.path(),
            Path::new(FAKE_SOCKET),
            Layout::Stacked,
            Duration::ZERO,
            &mut || false,
        );

        assert!(!herdr.has_pane("w1:p2"), "{lines:?}");
        let opened: Vec<_> = herdr
            .plugin_panes()
            .into_iter()
            .map(|(entry, placement, _)| (entry, placement))
            .collect();
        assert_eq!(
            opened,
            [("view".to_string(), split_off("w1:p1", Side::Above))]
        );
    }

    fn view_path(state: &Path, pane: &str) -> PathBuf {
        path(state, Path::new(FAKE_SOCKET), pane)
    }

    fn reopen_here(herdr: &FakeHerdr, state: &Path) -> Vec<String> {
        reopen(
            herdr,
            state,
            Path::new(FAKE_SOCKET),
            Layout::SideBySide,
            Duration::ZERO,
            &mut || false,
        )
    }

    #[test]
    fn the_reopened_view_is_told_the_pane_it_sits_beside_so_it_records_itself_again() {
        let state = tempfile::tempdir().unwrap();
        let herdr = restarted();
        record(state.path(), &view_in("w1:p2", "w1:p1")).unwrap();

        reopen_here(&herdr, state.path());

        let [(_, _, env)] = herdr.plugin_panes().try_into().unwrap();
        assert_eq!(env, [(BESIDE.to_string(), "w1:p1".to_string())]);
    }

    #[test]
    fn a_view_quit_before_the_restart_is_not_reopened() {
        let state = tempfile::tempdir().unwrap();
        let herdr = restarted();
        record(state.path(), &view_in("w1:p2", "w1:p1")).unwrap();
        forget(state.path(), Path::new(FAKE_SOCKET), "w1:p2").unwrap();

        let lines = reopen_here(&herdr, state.path());

        assert_eq!(lines, Vec::<String>::new());
        assert!(herdr.plugin_panes().is_empty());
        assert!(herdr.has_pane("w1:p2"));
    }

    #[test]
    fn a_view_whose_pane_herdr_didnt_restore_is_not_reopened_and_is_forgotten() {
        let state = tempfile::tempdir().unwrap();
        let herdr = restarted();
        record(state.path(), &view_in("w1:p9", "w1:p1")).unwrap();

        let lines = reopen_here(&herdr, state.path());

        assert!(herdr.plugin_panes().is_empty());
        assert!(lines[0].contains("didn't restore its pane"), "{lines:?}");
        assert_eq!(reopen_here(&herdr, state.path()), Vec::<String>::new());
    }

    #[test]
    fn a_pane_labelled_otherwise_is_not_taken_for_the_views() {
        let state = tempfile::tempdir().unwrap();
        let herdr = restarted();
        herdr.set_label("w1:p2", "notes");
        record(state.path(), &view_in("w1:p2", "w1:p1")).unwrap();

        reopen_here(&herdr, state.path());

        assert!(herdr.has_pane("w1:p2"));
        assert!(herdr.plugin_panes().is_empty());
    }

    #[test]
    fn a_view_whose_neighbour_left_the_tab_reopens_off_its_own_bare_pane() {
        let state = tempfile::tempdir().unwrap();
        let herdr = restarted();
        record(state.path(), &view_in("w1:p2", "w1:p7")).unwrap();

        reopen_here(&herdr, state.path());

        assert!(!herdr.has_pane("w1:p2"));
        let [(_, placement, _)] = herdr.plugin_panes().try_into().unwrap();
        assert_eq!(placement, split_off("w1:p2", Side::Right));
    }

    #[test]
    fn a_herdr_error_keeps_the_record_and_the_bare_pane() {
        let state = tempfile::tempdir().unwrap();
        let mut herdr = restarted();
        herdr.fail_pane_get = true;
        record(state.path(), &view_in("w1:p2", "w1:p1")).unwrap();

        let lines = reopen_here(&herdr, state.path());

        assert!(lines[0].contains("record kept"), "{lines:?}");
        assert!(herdr.has_pane("w1:p2"));
        assert!(view_path(state.path(), "w1:p2").exists());
    }

    #[test]
    fn a_refused_open_keeps_the_record_and_the_bare_pane() {
        let state = tempfile::tempdir().unwrap();
        let mut herdr = restarted();
        herdr.fail_swap = true;
        record(state.path(), &view_in("w1:p2", "w1:p1")).unwrap();

        let lines = reopen(
            &herdr,
            state.path(),
            Path::new(FAKE_SOCKET),
            Layout::Stacked,
            Duration::ZERO,
            &mut || false,
        );

        assert!(lines[0].contains("record kept"), "{lines:?}");
        assert!(herdr.has_pane("w1:p2"));
        assert!(herdr.plugin_panes().is_empty());
        assert!(view_path(state.path(), "w1:p2").exists());
    }

    #[test]
    fn a_view_still_running_in_its_pane_is_left_and_stays_recorded() {
        let state = tempfile::tempdir().unwrap();
        let herdr = restarted();
        herdr.close_pane("w1:p2").unwrap();
        herdr
            .open_plugin_pane("view", &split_off("w1:p1", Side::Right), &[])
            .unwrap();
        let running = herdr.plugin_pane_ids()[0].clone();
        record(state.path(), &view_in(&running, "w1:p1")).unwrap();

        let lines = reopen_here(&herdr, state.path());

        assert!(lines[0].contains("still runs"), "{lines:?}");
        assert!(herdr.has_pane(&running));
        assert_eq!(herdr.plugin_panes().len(), 1);
        assert!(view_path(state.path(), &running).exists());
    }

    /// `restarted()`, with the husk closed and a view running beside the
    /// shepherd's pane, recorded. Returns the view's pane.
    fn with_view_running(herdr: &FakeHerdr, state: &Path) -> String {
        herdr.close_pane("w1:p2").unwrap();
        herdr
            .open_plugin_pane("view", &split_off("w1:p1", Side::Right), &[])
            .unwrap();
        let running = herdr.plugin_pane_ids()[0].clone();
        record(state, &view_in(&running, "w1:p1")).unwrap();
        running
    }

    #[test]
    fn a_running_view_whose_argv_herdr_leaves_out_is_left_running() {
        let state = tempfile::tempdir().unwrap();
        let mut herdr = restarted();
        herdr.omit_argv = true;
        let running = with_view_running(&herdr, state.path());

        let lines = reopen_here(&herdr, state.path());

        assert!(lines[0].contains("still runs"), "{lines:?}");
        assert!(herdr.has_pane(&running));
        assert_eq!(herdr.plugin_panes().len(), 1);
    }

    #[test]
    fn a_running_view_is_left_running_when_herdr_cant_list_the_tabs_panes() {
        let state = tempfile::tempdir().unwrap();
        let mut herdr = restarted();
        let running = with_view_running(&herdr, state.path());
        herdr.fail_panes_in = true;

        let lines = reopen_here(&herdr, state.path());

        assert!(lines[0].contains("still runs"), "{lines:?}");
        assert!(herdr.has_pane(&running));
        assert_eq!(herdr.plugin_panes().len(), 1);
    }

    #[test]
    fn a_running_view_whose_probe_fails_keeps_its_pane_and_record() {
        let state = tempfile::tempdir().unwrap();
        let mut herdr = restarted();
        let running = with_view_running(&herdr, state.path());
        herdr.fail_process_info_of = Some(running.clone());

        let lines = reopen_here(&herdr, state.path());

        assert!(lines[0].contains("record kept"), "{lines:?}");
        assert!(herdr.has_pane(&running));
        assert_eq!(herdr.plugin_panes().len(), 1);
        assert!(view_path(state.path(), &running).exists());
    }

    /// `restarted()`, with a second pane in the tab named as the view is.
    fn with_view_named_pane(herdr: &FakeHerdr) -> String {
        let candidate = herdr.split("w1:t1", Path::new("/src"));
        herdr.set_label(&candidate, "loopherd view");
        candidate
    }

    #[test]
    fn a_view_named_pane_whose_probe_fails_keeps_the_record_and_the_bare_pane() {
        let state = tempfile::tempdir().unwrap();
        let mut herdr = restarted();
        let candidate = with_view_named_pane(&herdr);
        herdr.fail_process_info_of = Some(candidate);
        record(state.path(), &view_in("w1:p2", "w1:p1")).unwrap();

        let lines = reopen_here(&herdr, state.path());

        assert!(lines[0].contains("record kept"), "{lines:?}");
        assert!(herdr.has_pane("w1:p2"));
        assert!(herdr.plugin_panes().is_empty());
        assert!(view_path(state.path(), "w1:p2").exists());
    }

    #[test]
    fn a_view_still_in_the_plugins_wrapper_counts_as_running() {
        let state = tempfile::tempdir().unwrap();
        let herdr = restarted();
        let starting = with_view_named_pane(&herdr);
        herdr.set_foreground(&starting, "sh", &["sh", "loopherd.sh", "view"]);
        record(state.path(), &view_in("w1:p2", "w1:p1")).unwrap();

        let lines = reopen_here(&herdr, state.path());

        assert!(
            lines[0].contains(&format!("already runs in {starting}")),
            "{lines:?}"
        );
        assert!(herdr.plugin_panes().is_empty());
    }

    #[test]
    fn a_failed_pane_listing_keeps_the_record_and_opens_no_view() {
        let state = tempfile::tempdir().unwrap();
        let mut herdr = restarted();
        herdr
            .open_plugin_pane("view", &split_off("w1:p1", Side::Right), &[])
            .unwrap();
        herdr.fail_panes_in = true;
        record(state.path(), &view_in("w1:p2", "w1:p1")).unwrap();

        let lines = reopen_here(&herdr, state.path());

        assert!(lines[0].contains("record kept"), "{lines:?}");
        assert!(herdr.has_pane("w1:p2"));
        assert_eq!(herdr.plugin_panes().len(), 1);
        assert!(view_path(state.path(), "w1:p2").exists());
    }

    #[test]
    fn a_view_pane_herdr_cant_find_when_probed_doesnt_stop_the_reopen() {
        let state = tempfile::tempdir().unwrap();
        let herdr = restarted();
        let unstarted = herdr.split("w1:t1", Path::new("/src"));
        herdr.set_label(&unstarted, "loopherd view");
        herdr.resume_pending(&unstarted, None, 0);
        record(state.path(), &view_in("w1:p2", "w1:p1")).unwrap();

        let lines = reopen_here(&herdr, state.path());

        assert!(lines[0].contains("reopened beside w1:p1"), "{lines:?}");
        assert!(!herdr.has_pane("w1:p2"));
        assert_eq!(herdr.plugin_panes().len(), 1);
    }

    #[test]
    fn a_view_still_running_in_its_pane_is_found_without_switching_the_humans_tab() {
        let state = tempfile::tempdir().unwrap();
        let herdr = restarted();
        herdr.close_pane("w1:p2").unwrap();
        herdr
            .open_plugin_pane("view", &split_off("w1:p1", Side::Right), &[])
            .unwrap();
        let running = herdr.plugin_pane_ids()[0].clone();
        record(state.path(), &view_in(&running, "w1:p1")).unwrap();
        let elsewhere = herdr.add_tab("w1", "other", Path::new("/src"), true);
        herdr.show_tab_of(&elsewhere);

        let lines = reopen_here(&herdr, state.path());

        assert!(lines[0].contains("still runs"), "{lines:?}");
        assert_eq!(herdr.focused(), Vec::<String>::new());
        assert_eq!(
            herdr.visible_tab().unwrap(),
            Some(herdr.pane(&elsewhere).unwrap().tab_id)
        );
    }

    #[test]
    fn a_view_already_running_beside_the_bare_pane_is_left_unfocused() {
        let state = tempfile::tempdir().unwrap();
        let herdr = restarted();
        herdr
            .open_plugin_pane("view", &split_off("w1:p1", Side::Right), &[])
            .unwrap();
        let running = herdr.plugin_pane_ids()[0].clone();
        record(state.path(), &view_in("w1:p2", "w1:p1")).unwrap();
        let elsewhere = herdr.add_tab("w1", "other", Path::new("/src"), true);
        herdr.show_tab_of(&elsewhere);

        let lines = reopen_here(&herdr, state.path());

        assert!(
            lines[0].contains(&format!("already runs in {running}")),
            "{lines:?}"
        );
        assert!(!herdr.has_pane("w1:p2"));
        assert_eq!(herdr.plugin_panes().len(), 1);
        assert_eq!(herdr.focused(), Vec::<String>::new());
        assert_eq!(
            herdr.visible_tab().unwrap(),
            Some(herdr.pane(&elsewhere).unwrap().tab_id)
        );
    }

    #[test]
    fn a_view_reopened_in_a_tab_out_of_sight_leaves_the_humans_tab_alone() {
        let state = tempfile::tempdir().unwrap();
        let herdr = restarted();
        record(state.path(), &view_in("w1:p2", "w1:p1")).unwrap();
        let elsewhere = herdr.add_tab("w1", "other", Path::new("/src"), true);
        herdr.show_tab_of(&elsewhere);

        reopen_here(&herdr, state.path());

        let [(_, placement, _)] = herdr.plugin_panes().try_into().unwrap();
        assert_eq!(placement, split_off("w1:p1", Side::Right));
        assert_eq!(
            herdr.visible_tab().unwrap(),
            Some(herdr.pane(&elsewhere).unwrap().tab_id)
        );
    }

    #[test]
    fn a_stacked_view_reopened_in_a_tab_out_of_sight_opens_above_unfocused() {
        let state = tempfile::tempdir().unwrap();
        let herdr = restarted();
        record(state.path(), &view_in("w1:p2", "w1:p1")).unwrap();
        let elsewhere = herdr.add_tab("w1", "other", Path::new("/src"), true);
        herdr.show_tab_of(&elsewhere);

        reopen(
            &herdr,
            state.path(),
            Path::new(FAKE_SOCKET),
            Layout::Stacked,
            Duration::ZERO,
            &mut || false,
        );

        let [(_, placement, _)] = herdr.plugin_panes().try_into().unwrap();
        assert_eq!(placement, split_off("w1:p1", Side::Above));
        assert_eq!(
            herdr.visible_tab().unwrap(),
            Some(herdr.pane(&elsewhere).unwrap().tab_id)
        );
    }

    #[test]
    fn a_view_moved_to_another_tab_reopens_in_that_tab() {
        let state = tempfile::tempdir().unwrap();
        let herdr = restarted();
        record(state.path(), &view_in("w1:p2", "w1:p1")).unwrap();
        herdr.move_pane("w1:p2", MoveTo::NewTab).unwrap();
        let moved_to = herdr.pane("w1:p2").unwrap().tab_id;
        assert_ne!(moved_to, "w1:t1");

        let lines = reopen_here(&herdr, state.path());

        assert!(!herdr.has_pane("w1:p2"), "{lines:?}");
        let [(_, placement, _)] = herdr.plugin_panes().try_into().unwrap();
        assert_eq!(placement, split_off("w1:p2", Side::Right));
        assert!(!view_path(state.path(), "w1:p2").exists());
    }

    #[test]
    fn a_typed_view_moved_to_another_tab_reopens_in_that_tab() {
        let state = tempfile::tempdir().unwrap();
        let herdr = restarted_typed();
        record(state.path(), &typed_in("w1:p2")).unwrap();
        herdr.move_pane("w1:p2", MoveTo::NewTab).unwrap();

        let lines = reopen_here(&herdr, state.path());

        assert!(!herdr.has_pane("w1:p2"), "{lines:?}");
        let [(_, placement, _)] = herdr.plugin_panes().try_into().unwrap();
        assert_eq!(placement, split_off("w1:p2", Side::Right));
    }

    #[test]
    fn two_views_recorded_in_one_tab_come_back_as_one() {
        let state = tempfile::tempdir().unwrap();
        let herdr = restarted();
        let second = herdr.split("w1:t1", Path::new("/src"));
        herdr.set_label(&second, "loopherd view");
        record(state.path(), &view_in("w1:p2", "w1:p1")).unwrap();
        record(state.path(), &view_in(&second, "w1:p1")).unwrap();

        reopen_here(&herdr, state.path());

        assert_eq!(herdr.plugin_panes().len(), 1);
        assert!(!herdr.has_pane("w1:p2"));
        assert!(!herdr.has_pane(&second));
    }

    #[test]
    fn a_view_on_another_herdr_is_left_for_that_herdrs_restart() {
        let state = tempfile::tempdir().unwrap();
        let herdr = restarted();
        let elsewhere = OpenView {
            socket: PathBuf::from("/elsewhere.sock"),
            ..view_in("w1:p2", "w1:p1")
        };
        record(state.path(), &elsewhere).unwrap();

        reopen_here(&herdr, state.path());

        assert!(herdr.plugin_panes().is_empty());
        assert!(path(state.path(), Path::new("/elsewhere.sock"), "w1:p2").exists());
    }

    #[test]
    fn after_a_live_handoff_the_running_view_is_left_and_stays_recorded() {
        let state = tempfile::tempdir().unwrap();
        let herdr = restarted();
        record(state.path(), &view_in("w1:p2", "w1:p1")).unwrap();

        let lines = reopen(
            &herdr,
            state.path(),
            Path::new(FAKE_SOCKET),
            Layout::SideBySide,
            Duration::ZERO,
            &mut || true,
        );

        assert_eq!(lines, Vec::<String>::new());
        assert!(herdr.has_pane("w1:p2"));
        assert!(herdr.plugin_panes().is_empty());
        assert!(view_path(state.path(), "w1:p2").exists());
    }

    #[test]
    fn after_a_live_handoff_a_view_whose_pane_is_gone_is_forgotten() {
        let state = tempfile::tempdir().unwrap();
        let herdr = restarted();
        record(state.path(), &view_in("w1:p2", "w1:p1")).unwrap();
        record(state.path(), &view_in("w1:p9", "w1:p1")).unwrap();

        let lines = reopen(
            &herdr,
            state.path(),
            Path::new(FAKE_SOCKET),
            Layout::SideBySide,
            Duration::ZERO,
            &mut || true,
        );

        assert_eq!(
            lines,
            ["view in w1:p9 forgotten: its pane is gone"],
            "{lines:?}"
        );
        assert!(!view_path(state.path(), "w1:p9").exists());
        assert!(view_path(state.path(), "w1:p2").exists());
        assert!(herdr.has_pane("w1:p2"));
        assert!(herdr.plugin_panes().is_empty());
    }

    #[test]
    fn after_a_live_handoff_a_herdr_error_keeps_the_record() {
        let state = tempfile::tempdir().unwrap();
        let mut herdr = restarted();
        herdr.fail_pane_get = true;
        record(state.path(), &view_in("w1:p2", "w1:p1")).unwrap();

        let lines = reopen(
            &herdr,
            state.path(),
            Path::new(FAKE_SOCKET),
            Layout::SideBySide,
            Duration::ZERO,
            &mut || true,
        );

        assert!(lines[0].contains("view in w1:p2 kept"), "{lines:?}");
        assert!(view_path(state.path(), "w1:p2").exists());
    }

    const MONTH: Duration = Duration::from_secs(31 * 24 * 60 * 60);
    const DAY: Duration = Duration::from_secs(24 * 60 * 60);

    fn on_socket(socket: &Path, pane: &str) -> OpenView {
        OpenView {
            socket: socket.into(),
            ..view_in(pane, "w1:p1")
        }
    }

    /// Sweeps as a herdr starting up at `at` on the fake's socket.
    fn sweep_at(state: &Path, at: SystemTime) -> Vec<String> {
        sweep_abandoned(state, Path::new(FAKE_SOCKET), at)
    }

    #[test]
    fn a_long_open_view_whose_herdr_only_just_went_away_is_kept() {
        let (state, sockets) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let socket = sockets.path().join("named.sock");
        fs::write(&socket, "").unwrap();
        record(state.path(), &on_socket(&socket, "w1:p2")).unwrap();
        let forty_days_on = SystemTime::now() + MONTH + 9 * DAY;
        assert_eq!(sweep_at(state.path(), forty_days_on), Vec::<String>::new());

        fs::remove_file(&socket).unwrap();
        let lines = sweep_at(state.path(), forty_days_on + DAY);

        assert_eq!(lines, Vec::<String>::new());
        assert!(path(state.path(), &socket, "w1:p2").exists());
    }

    #[test]
    fn records_go_once_their_herdr_has_been_gone_a_month() {
        let state = tempfile::tempdir().unwrap();
        let gone = Path::new("/nonexistent/gone.sock");
        record(state.path(), &on_socket(gone, "w1:p2")).unwrap();
        let first_seen_gone = SystemTime::now();
        sweep_at(state.path(), first_seen_gone);
        assert!(path(state.path(), gone, "w1:p2").exists());

        let lines = sweep_at(state.path(), first_seen_gone + MONTH);

        assert!(!path(state.path(), gone, "w1:p2").exists(), "{lines:?}");
        assert!(lines[0].contains("w1:p2"), "{lines:?}");
        assert_eq!(fs::read_dir(state.path().join("views")).unwrap().count(), 0);
    }

    #[test]
    fn a_herdr_that_comes_back_restarts_the_month() {
        let (state, sockets) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let socket = sockets.path().join("named.sock");
        record(state.path(), &on_socket(&socket, "w1:p2")).unwrap();
        let t0 = SystemTime::now();
        sweep_at(state.path(), t0);
        fs::write(&socket, "").unwrap();
        sweep_at(state.path(), t0 + DAY);
        fs::remove_file(&socket).unwrap();
        sweep_at(state.path(), t0 + 2 * DAY);

        sweep_at(state.path(), t0 + MONTH);

        assert!(path(state.path(), &socket, "w1:p2").exists());
    }

    #[test]
    fn a_herdr_that_comes_back_and_records_a_view_restarts_the_month() {
        let state = tempfile::tempdir().unwrap();
        let named = Path::new("/nonexistent/named.sock");
        record(state.path(), &on_socket(named, "w1:p2")).unwrap();
        let t0 = SystemTime::now();
        sweep_at(state.path(), t0);
        record(state.path(), &on_socket(named, "w1:p3")).unwrap();

        sweep_at(state.path(), t0 + MONTH);

        assert!(path(state.path(), named, "w1:p3").exists());
    }

    #[test]
    fn a_record_whose_dir_a_sweep_removes_before_it_lands_still_lands() {
        let state = tempfile::tempdir().unwrap();
        let named = Path::new("/nonexistent/named.sock");
        let mut swept = false;

        record_racing(state.path(), &on_socket(named, "w1:p2"), || {
            if !swept {
                fs::remove_dir(dir(state.path(), named)).unwrap();
                swept = true;
            }
        })
        .unwrap();

        assert!(path(state.path(), named, "w1:p2").exists());
    }

    #[test]
    fn a_record_that_cant_land_for_another_reason_fails_at_its_first_attempt() {
        let state = tempfile::tempdir().unwrap();
        let named = Path::new("/nonexistent/named.sock");
        let taken = path(state.path(), named, "w1:p2");
        let mut attempts = 0;

        let error = record_racing(state.path(), &on_socket(named, "w1:p2"), || {
            attempts += 1;
            fs::create_dir_all(&taken).unwrap();
        })
        .unwrap_err();

        let kind = error.downcast_ref::<io::Error>().unwrap().kind();
        assert!(
            matches!(
                kind,
                io::ErrorKind::IsADirectory | io::ErrorKind::PermissionDenied
            ),
            "{error:#}"
        );
        assert_eq!(attempts, 1);
    }

    /// Puts a directory where the stamp goes, which no file removal clears.
    fn with_unclearable_stamp(state: &Path, socket: &Path) -> PathBuf {
        let stamp = gone_stamp(&dir(state, socket));
        fs::create_dir_all(&stamp).unwrap();
        stamp
    }

    #[test]
    fn a_view_whose_gone_stamp_cant_be_cleared_isnt_recorded_and_says_why() {
        let state = tempfile::tempdir().unwrap();
        let named = Path::new("/nonexistent/named.sock");
        let stamp = with_unclearable_stamp(state.path(), named);

        let error = record(state.path(), &on_socket(named, "w1:p2")).unwrap_err();

        let error = format!("{error:#}");
        assert!(error.contains(stamp.to_str().unwrap()), "{error}");
        assert!(!path(state.path(), named, "w1:p2").exists());
    }

    #[test]
    fn a_sweep_warns_of_its_own_gone_stamp_it_cant_clear() {
        let state = tempfile::tempdir().unwrap();
        let stamp = with_unclearable_stamp(state.path(), Path::new(FAKE_SOCKET));

        let lines = sweep_at(state.path(), SystemTime::now());

        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].starts_with("warning: "), "{lines:?}");
        assert!(lines[0].contains(stamp.to_str().unwrap()), "{lines:?}");
    }

    #[test]
    fn a_sweep_warns_of_a_returned_herdrs_gone_stamp_it_cant_clear() {
        let (state, sockets) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let socket = sockets.path().join("named.sock");
        fs::write(&socket, "").unwrap();
        record(state.path(), &on_socket(&socket, "w1:p2")).unwrap();
        let stamp = with_unclearable_stamp(state.path(), &socket);

        let lines = sweep_at(state.path(), SystemTime::now());

        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].starts_with("warning: "), "{lines:?}");
        assert!(lines[0].contains(stamp.to_str().unwrap()), "{lines:?}");
    }

    #[test]
    fn a_view_recorded_again_during_a_sweep_is_kept() {
        let (state, sockets) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let socket = sockets.path().join("named.sock");
        let view = on_socket(&socket, "w1:p2");
        record(state.path(), &view).unwrap();
        let t0 = SystemTime::now();
        sweep_at(state.path(), t0);

        let lines = sweep_racing(state.path(), Path::new(FAKE_SOCKET), t0 + MONTH, || {
            fs::write(&socket, "").unwrap();
            record(state.path(), &view).unwrap();
        });

        assert_eq!(lines, Vec::<String>::new());
        assert!(path(state.path(), &socket, "w1:p2").exists());
    }

    #[test]
    fn a_herdr_that_comes_back_partway_through_a_sweep_keeps_the_records_left() {
        let (state, sockets) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let socket = sockets.path().join("named.sock");
        for pane in ["w1:p2", "w1:p3"] {
            record(state.path(), &on_socket(&socket, pane)).unwrap();
        }
        let t0 = SystemTime::now();
        sweep_at(state.path(), t0);
        let mut removals = 0;

        let lines = sweep_racing(state.path(), Path::new(FAKE_SOCKET), t0 + MONTH, || {
            removals += 1;
            if removals == 2 {
                fs::write(&socket, "").unwrap();
            }
        });

        let dir = dir(state.path(), &socket);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        assert!(!gone_stamp(&dir).exists());
    }

    #[test]
    fn a_herdr_that_restarted_between_sweeps_restarts_the_month() {
        let state = tempfile::tempdir().unwrap();
        let named = Path::new("/nonexistent/named.sock");
        record(state.path(), &on_socket(named, "w1:p2")).unwrap();
        let t0 = SystemTime::now();
        sweep_at(state.path(), t0);
        sweep_abandoned(state.path(), named, t0 + 2 * DAY);

        sweep_at(state.path(), t0 + MONTH);

        assert!(path(state.path(), named, "w1:p2").exists());
    }

    #[test]
    fn a_socket_that_cant_be_checked_isnt_taken_for_gone() {
        let state = tempfile::tempdir().unwrap();
        let not_a_dir = tempfile::NamedTempFile::new().unwrap();
        let socket = not_a_dir.path().join("named.sock");
        record(state.path(), &on_socket(&socket, "w1:p2")).unwrap();
        let t0 = SystemTime::now();
        sweep_at(state.path(), t0);

        sweep_at(state.path(), t0 + MONTH);

        assert!(path(state.path(), &socket, "w1:p2").exists());
    }

    #[test]
    fn the_starting_herdrs_own_records_are_never_swept() {
        let state = tempfile::tempdir().unwrap();
        let own = Path::new("/nonexistent/own.sock");
        record(state.path(), &on_socket(own, "w1:p2")).unwrap();
        let t0 = SystemTime::now();
        sweep_abandoned(state.path(), own, t0);

        sweep_abandoned(state.path(), own, t0 + MONTH);

        assert!(path(state.path(), own, "w1:p2").exists());
    }

    #[test]
    fn with_no_view_recorded_on_this_herdr_the_handoff_isnt_asked_about() {
        let state = tempfile::tempdir().unwrap();
        let herdr = restarted();
        let elsewhere = OpenView {
            socket: PathBuf::from("/elsewhere.sock"),
            ..view_in("w1:p2", "w1:p1")
        };
        record(state.path(), &elsewhere).unwrap();

        reopen(
            &herdr,
            state.path(),
            Path::new(FAKE_SOCKET),
            Layout::SideBySide,
            Duration::ZERO,
            &mut || panic!("asked whether herdr handed off"),
        );
    }

    /// The tab after the README's flow and a restart: the shepherd's pane
    /// `w1:p1`, and `w1:p2`, where the human typed `loopherd view`, now a bare shell.
    fn restarted_typed() -> FakeHerdr {
        let herdr = FakeHerdr::new(&[("w1", "loopherd")]);
        herdr
            .create_tab("w1", Path::new("/src"), "shepherd", &[])
            .unwrap();
        assert_eq!(herdr.split("w1:t1", Path::new("/src")), "w1:p2");
        herdr
    }

    #[test]
    fn a_view_typed_into_a_pane_reopens_as_the_views_pane_in_its_place() {
        let state = tempfile::tempdir().unwrap();
        let herdr = restarted_typed();
        record(state.path(), &typed_in("w1:p2")).unwrap();

        let lines = reopen_here(&herdr, state.path());

        assert!(!herdr.has_pane("w1:p2"), "{lines:?}");
        assert!(herdr.has_pane("w1:p1"));
        let [(entry, placement, env)] = herdr.plugin_panes().try_into().unwrap();
        assert_eq!(
            (entry.as_str(), placement),
            ("view", split_off("w1:p2", Side::Right))
        );
        assert_eq!(env, [(BESIDE.to_string(), "w1:p2".to_string())]);
        assert!(!view_path(state.path(), "w1:p2").exists());
    }

    #[test]
    fn a_typed_view_whose_pane_isnt_back_at_its_prompt_is_left_and_stays_recorded() {
        let state = tempfile::tempdir().unwrap();
        let herdr = restarted_typed();
        let busy = herdr.add_tab("w1", "busy", Path::new("/src"), false);
        let view = OpenView {
            tab: herdr.pane(&busy).unwrap().tab_id,
            ..typed_in(&busy)
        };
        record(state.path(), &view).unwrap();

        let lines = reopen_here(&herdr, state.path());

        assert!(lines[0].contains("record kept"), "{lines:?}");
        assert!(herdr.has_pane(&busy));
        assert!(herdr.plugin_panes().is_empty());
        assert!(view_path(state.path(), &busy).exists());
    }

    #[test]
    fn a_typed_view_s_pane_needs_no_view_label() {
        let state = tempfile::tempdir().unwrap();
        let herdr = restarted_typed();
        herdr.set_label("w1:p2", "notes");
        record(state.path(), &typed_in("w1:p2")).unwrap();

        reopen_here(&herdr, state.path());

        assert_eq!(herdr.plugin_panes().len(), 1);
    }

    /// A socket's directory under its real path and under a symlink to it.
    fn real_and_linked_dirs(root: &Path) -> (PathBuf, PathBuf) {
        let (real, link) = (root.join("real"), root.join("link"));
        fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        (real, link)
    }

    fn reopen_on(herdr: &FakeHerdr, state: &Path, socket: &Path) -> Vec<String> {
        reopen(
            herdr,
            state,
            socket,
            Layout::SideBySide,
            Duration::ZERO,
            &mut || false,
        )
    }

    #[test]
    fn a_view_recorded_on_another_form_of_the_socket_path_reopens() {
        let (state, sockets) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (real, link) = real_and_linked_dirs(sockets.path());
        let recorded = real.join("herdr.sock");
        fs::write(&recorded, "").unwrap();
        let herdr = restarted();
        record(state.path(), &on_socket(&recorded, "w1:p2")).unwrap();

        let lines = reopen_on(&herdr, state.path(), &link.join("herdr.sock"));

        assert_eq!(lines, ["view in w1:p2 reopened beside w1:p1"]);
        assert!(!herdr.has_pane("w1:p2"));
        assert!(!path(state.path(), &recorded, "w1:p2").exists());
    }

    #[test]
    fn the_starting_herdrs_records_under_another_form_of_its_socket_path_are_never_swept() {
        let (state, sockets) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (real, link) = real_and_linked_dirs(sockets.path());
        let (recorded, own) = (real.join("herdr.sock"), link.join("herdr.sock"));
        record(state.path(), &on_socket(&recorded, "w1:p2")).unwrap();
        let t0 = SystemTime::now();
        sweep_at(state.path(), t0);
        let stamp = gone_stamp(&dir(state.path(), &recorded));
        assert!(stamp.exists());

        let lines = sweep_abandoned(state.path(), &own, t0 + MONTH);

        assert_eq!(lines, Vec::<String>::new());
        assert!(path(state.path(), &recorded, "w1:p2").exists());
        assert!(!stamp.exists());
    }

    #[test]
    fn a_starting_herdr_clears_the_gone_stamp_of_every_form_of_its_socket_path() {
        let (state, sockets) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (real, link) = real_and_linked_dirs(sockets.path());
        let forms = [real, link].map(|dir| dir.join("herdr.sock"));
        for (socket, pane) in forms.iter().zip(["w1:p2", "w1:p3"]) {
            record(state.path(), &on_socket(socket, pane)).unwrap();
        }
        let t0 = SystemTime::now();
        sweep_at(state.path(), t0);
        let stamps = forms
            .each_ref()
            .map(|socket| gone_stamp(&dir(state.path(), socket)));
        assert!(stamps.iter().all(|stamp| stamp.exists()));

        let lines = sweep_abandoned(state.path(), &forms[1], t0 + DAY);

        assert_eq!(lines, Vec::<String>::new());
        assert!(stamps.iter().all(|stamp| !stamp.exists()));
    }

    #[test]
    fn a_view_with_the_same_pane_id_on_another_existing_socket_doesnt_match() {
        let (state, sockets) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let [ours, theirs] = ["ours.sock", "theirs.sock"].map(|name| sockets.path().join(name));
        fs::write(&ours, "").unwrap();
        fs::write(&theirs, "").unwrap();
        let herdr = restarted();
        record(state.path(), &on_socket(&theirs, "w1:p2")).unwrap();

        assert_eq!(recorded_panes(state.path(), &ours), Vec::<String>::new());
        let lines = reopen_on(&herdr, state.path(), &ours);

        assert_eq!(lines, Vec::<String>::new());
        assert!(herdr.has_pane("w1:p2"));
        assert!(herdr.plugin_panes().is_empty());
        assert!(path(state.path(), &theirs, "w1:p2").exists());
    }
}

/// Unlike the tests above, these need no fake herdr, so they run on Windows too.
#[cfg(test)]
mod portable_tests {
    use super::*;

    #[test]
    fn a_denied_stamp_removal_is_retried_unless_a_directory_is_in_its_place() {
        let state = tempfile::tempdir().unwrap();
        let clear = |stamp: &Path| {
            let mut tries = 0;
            let cleared = clear_stamp_within(Duration::from_secs(2), stamp, |stamp| {
                tries += 1;
                match tries > 3 && !stamp.is_dir() {
                    true => fs::remove_file(stamp),
                    // What Windows also gives for removing a directory as a file.
                    false => Err(io::ErrorKind::PermissionDenied.into()),
                }
            });
            (cleared.is_ok(), tries)
        };
        let file = state.path().join("file.gone");
        fs::write(&file, "0").unwrap();
        let directory = state.path().join("directory.gone");
        fs::create_dir(&directory).unwrap();

        assert_eq!(clear(&file), (true, 4));
        assert!(!file.exists());
        assert_eq!(clear(&directory), (false, 1));
    }

    fn view_on(socket: &Path, pane: &str) -> OpenView {
        OpenView {
            pane: pane.into(),
            tab: "w1:t1".into(),
            socket: socket.into(),
            beside: None,
            plugin: true,
        }
    }

    /// Every file and folder name under `dir`.
    fn names_under(dir: &Path) -> Vec<String> {
        let mut names = vec![];
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            names.push(entry.file_name().into_string().unwrap());
            if entry.file_type().unwrap().is_dir() {
                names.extend(names_under(&entry.path()));
            }
        }
        names
    }

    #[test]
    fn a_view_is_recorded_read_back_and_forgotten_under_names_ntfs_takes() {
        let state = tempfile::tempdir().unwrap();
        let socket = Path::new(r"C:\Users\me\AppData\Roaming\herdr\herdr.sock");

        record(state.path(), &view_on(socket, "w1:p1")).unwrap();

        assert_eq!(recorded_panes(state.path(), socket), ["w1:p1"]);
        let names = names_under(state.path());
        assert_eq!(names.len(), 3, "{names:?}");
        for name in &names {
            assert!(!name.contains([':', '\\', '/']), "{names:?}");
        }

        forget(state.path(), socket, "w1:p1").unwrap();

        assert_eq!(recorded_panes(state.path(), socket), [""; 0]);
    }

    /// Records a view as the version before percent-encoded names did.
    #[cfg(unix)]
    fn recorded_earlier(state: &Path, view: &OpenView) -> PathBuf {
        let socket = view.socket.to_str().unwrap().replace('/', "%2F");
        let dir = state.join("views").join(socket);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{}.json", view.pane));
        fs::write(&path, serde_json::to_vec(view).unwrap()).unwrap();
        path
    }

    #[cfg(unix)]
    #[test]
    fn a_record_an_earlier_version_left_is_reopened_and_removed() {
        use crate::herdr::fake::FakeHerdr;
        for socket in ["/run/herdr.sock", "/run/a:b/herdr.sock"].map(Path::new) {
            let state = tempfile::tempdir().unwrap();
            let herdr = FakeHerdr::new(&[("w1", "loopherd")]);
            let created = herdr.create_tab("w1", Path::new("/src"), "shepherd", &[]);
            let pane = created.unwrap().pane_id;
            herdr.set_label(&pane, VIEW_TITLE);
            let earlier = recorded_earlier(state.path(), &view_on(socket, &pane));

            let lines = reopen(
                &herdr,
                state.path(),
                socket,
                Layout::Stacked,
                Duration::ZERO,
                &mut || false,
            );

            assert_eq!(lines, [format!("view in {pane} reopened beside {pane}")]);
            assert!(!earlier.exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn recording_or_forgetting_a_view_removes_an_earlier_versions_record_of_its_pane() {
        for socket in ["/run/herdr.sock", "/run/a:b/herdr.sock"].map(Path::new) {
            let state = tempfile::tempdir().unwrap();
            let view = view_on(socket, "w1:p1");

            let earlier = recorded_earlier(state.path(), &view);
            record(state.path(), &view).unwrap();
            assert!(!earlier.exists());
            assert_eq!(recorded_panes(state.path(), socket), ["w1:p1"]);

            let earlier = recorded_earlier(state.path(), &view);
            forget(state.path(), socket, "w1:p1").unwrap();
            assert!(!earlier.exists());
            assert_eq!(recorded_panes(state.path(), socket), [""; 0]);
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_directory_in_a_gone_stamps_place_fails_a_record_and_a_sweep_without_the_denied_wait() {
        let state = tempfile::tempdir().unwrap();
        let view = view_on(Path::new("/nonexistent/named.sock"), "w1:p2");
        fs::create_dir_all(gone_stamp(&dir(state.path(), &view.socket))).unwrap();
        let started = std::time::Instant::now();

        let error = record(state.path(), &view).unwrap_err();
        let lines = sweep_abandoned(state.path(), &view.socket, SystemTime::now());

        let took = started.elapsed();
        let kind = error.downcast_ref::<io::Error>().unwrap().kind();
        assert_eq!(kind, io::ErrorKind::PermissionDenied);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].starts_with("warning: "), "{lines:?}");
        assert!(took < replace::REPLACE_DENIED_WAIT, "{took:?}");
    }
}
