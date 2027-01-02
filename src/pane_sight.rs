//! What this process sees running in an agent's pane, for `doctor` and `revive`.

use std::time::Duration;

use crate::herdr::events::PaneNotFound;
use crate::herdr::{Herdr, PanePids};
use crate::process::Procs;

/// What this process sees of the pane of an agent herdr lists.
pub enum PaneSight {
    /// herdr lists a restored agent before its pane has a runtime to run it in.
    NoRuntime,
    /// Its shell is in this process's sight, so its Claude would be too: the
    /// pids in its foreground. A pane at its prompt lists its shell, so none
    /// at all weren't read.
    Shown(Vec<u32>),
    /// Its shell isn't, as from a sandbox's own pid namespace.
    Hidden,
    /// herdr didn't name its shell, or didn't answer in time.
    Unread,
}

impl PaneSight {
    pub fn of(herdr: &dyn Herdr, procs: &dyn Procs, pane_id: &str, timeout: Duration) -> Self {
        match herdr.pane_pids_within(pane_id, timeout) {
            Err(e) if e.is::<PaneNotFound>() => PaneSight::NoRuntime,
            Ok(Some(PanePids {
                shell: Some(shell),
                foreground,
            })) => match procs.start(shell) {
                Some(_) => PaneSight::Shown(foreground),
                None => PaneSight::Hidden,
            },
            _ => PaneSight::Unread,
        }
    }
}
