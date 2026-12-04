//! Reopening a view pane that herdr going down killed. herdr restores the
//! pane under its ID and label, but as a bare shell, so the view records
//! itself while it runs and a startup after a restart reopens it.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::{How, Layout, VIEW_TITLE, beside};
use crate::herdr::Herdr;

/// A view running in a pane split off `beside`, in `tab` of the herdr at `socket`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenView {
    pub pane: String,
    pub tab: String,
    pub socket: PathBuf,
    pub beside: String,
}

fn dir(state: &Path) -> PathBuf {
    state.join("views")
}

fn path(state: &Path, pane: &str) -> PathBuf {
    dir(state).join(format!("{pane}.json"))
}

pub fn record(state: &Path, view: &OpenView) -> Result<()> {
    let path = path(state, &view.pane);
    let written = || format!("write {}", path.display());
    fs::create_dir_all(dir(state)).with_context(written)?;
    fs::write(&path, serde_json::to_vec_pretty(view)?).with_context(written)
}

/// Forgets the view in `pane`, quit by the human, so no restart reopens it.
pub fn forget(state: &Path, pane: &str) -> Result<()> {
    let path = path(state, pane);
    match fs::remove_file(&path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// When herdr at `socket` started after a restart, not after a live handoff,
/// which `handed_off` says, asked only when a view is recorded on it: reopens
/// each such view whose pane herdr restored, closing that bare pane and
/// splitting a new view off the pane it sat beside, on `layout`'s side. One
/// line per view.
pub fn reopen(
    herdr: &dyn Herdr,
    state: &Path,
    socket: &Path,
    layout: Layout,
    handed_off: &mut dyn FnMut() -> bool,
) -> Vec<String> {
    let Ok(entries) = fs::read_dir(dir(state)) else {
        return vec![];
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    let mut lines = vec![];
    let mut views = vec![];
    for path in paths {
        match fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<OpenView>(&bytes).ok())
        {
            Some(view) if view.socket == socket => views.push((path, view)),
            Some(_) => {}
            None => lines.push(format!(
                "warning: {} isn't a view record; left as it is",
                path.display()
            )),
        }
    }
    if views.is_empty() || handed_off() {
        return lines;
    }
    for (path, view) in views {
        // Read once: the reopened view records itself afresh.
        if let Err(e) = fs::remove_file(&path) {
            lines.push(format!("warning: remove {}: {e}", path.display()));
            continue;
        }
        lines.push(match reopen_one(herdr, &view, layout) {
            Ok(line) => line,
            Err(e) => format!("view in {} not reopened: {e:#}", view.pane),
        });
    }
    lines
}

fn reopen_one(herdr: &dyn Herdr, view: &OpenView, layout: Layout) -> Result<String> {
    let in_tab = |pane: &str| herdr.pane(pane).ok().filter(|p| p.tab_id == view.tab);
    let restored = in_tab(&view.pane).is_some_and(|p| p.label.as_deref() == Some(VIEW_TITLE));
    if !restored {
        return Ok(format!(
            "view in {} not reopened: herdr didn't restore its pane, so it was closed before herdr stopped",
            view.pane
        ));
    }
    if in_tab(&view.beside).is_none() {
        return Ok(format!(
            "view in {} not reopened: {}, the pane it sat beside, is no longer in tab {}",
            view.pane, view.beside, view.tab
        ));
    }
    herdr
        .close_pane(&view.pane)
        .with_context(|| format!("close its restored pane {}", view.pane))?;
    Ok(
        match beside(herdr, &view.beside, layout.view_side(), &[])? {
            How::Focused { view: open } => format!(
                "view in {} not reopened: focused the view already open in {open}",
                view.pane
            ),
            _ => format!("view in {} reopened beside {}", view.pane, view.beside),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::herdr::fake::{FAKE_SOCKET, FakeHerdr};
    use crate::herdr::{Placement, Side};
    use crate::view_pane::BESIDE;

    /// A tab `w1:t1` holding the shepherd's pane `w1:p1`, its Claude not yet
    /// resumed, and the bare pane `w1:p2` herdr restored the view's pane as.
    fn restarted() -> FakeHerdr {
        let herdr = FakeHerdr::new(&[("w1", "loopherd")]);
        let shepherd = herdr
            .create_tab("w1", Path::new("/src"), "shepherd")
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
            beside: beside.into(),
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

    fn reopen_here(herdr: &FakeHerdr, state: &Path) -> Vec<String> {
        reopen(
            herdr,
            state,
            Path::new(FAKE_SOCKET),
            Layout::SideBySide,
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
        forget(state.path(), "w1:p2").unwrap();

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
    fn a_view_whose_neighbour_left_the_tab_is_not_reopened() {
        let state = tempfile::tempdir().unwrap();
        let herdr = restarted();
        record(state.path(), &view_in("w1:p2", "w1:p7")).unwrap();

        let lines = reopen_here(&herdr, state.path());

        assert!(herdr.has_pane("w1:p2"));
        assert!(herdr.plugin_panes().is_empty());
        assert!(lines[0].contains("no longer in tab"), "{lines:?}");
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
        assert!(path(state.path(), "w1:p2").exists());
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
            &mut || true,
        );

        assert_eq!(lines, Vec::<String>::new());
        assert!(herdr.has_pane("w1:p2"));
        assert!(herdr.plugin_panes().is_empty());
        assert!(path(state.path(), "w1:p2").exists());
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
            &mut || panic!("asked whether herdr handed off"),
        );
    }
}
