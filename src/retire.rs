//! `loopherd retire`: mark a ledger entry finished so revive leaves it alone.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, SystemTime};

use anyhow::{Result, anyhow, bail};

use crate::authority::ShepherdRecord;
use crate::herdr::{Agent, AgentStatus, Herdr, Pane, Server};
use crate::ledger::{AgentRecord, Ledger, Outcome, hosted_here};
use crate::matching::{by_name, follow_continued, live_agent, same_session, session_conflict};
use crate::notify::forget_marks;
use crate::process::{Procs, is_ancestor, live};
use crate::report::{Body, Mailboxes, member_in};
use crate::revive::{recorded_workspace, shown_workspace};
use crate::sandbox::Guard;
use crate::shepherd_pane::{human_on, shepherd_here};
use crate::tool_hook::Pane as OwnPane;
use crate::usage;
use crate::worktree::{Gone, Removal, remove_if_gone, remove_if_merged, same_dir};

/// Fails when `name` is a lead recorded in `pane`, the pane running loopherd,
/// or whose live recorded process is an ancestor of `me`, which no
/// environment can hide: a lead that retired itself would drop its own gates
/// (D50, D58).
pub fn refuse_own_lead(
    ledger: &dyn Ledger,
    name: &str,
    pane: Option<&OwnPane>,
    procs: &dyn Procs,
    me: u32,
) -> Result<()> {
    let Some(entry) = ledger.entries()?.remove(name).filter(|e| e.may_be_lead()) else {
        return Ok(());
    };
    let in_pane = pane.is_some_and(|pane| {
        pane.socket.is_some()
            && entry.socket.is_some()
            && entry.is_own_pane(pane.id, pane.lineage)
            && entry.on_herdr(pane.socket)
    });
    if in_pane {
        bail!(
            "{name} is the lead in this pane; retiring a lead is the shepherd's or the human's job"
        );
    }
    if live(procs, entry.process).is_some_and(|lead| is_ancestor(procs, lead.pid, me)) {
        bail!(
            "{name} is the lead running this loopherd; retiring a lead is the shepherd's or the human's job"
        );
    }
    Ok(())
}

/// Fails when `record` runs on a machine other than `here`, whose herdr and
/// worktrees are that machine's to act on.
pub fn refuse_hosted_elsewhere(record: &AgentRecord, here: Option<&str>) -> Result<()> {
    match record.hosted_elsewhere(here) {
        Some(host) => bail!("refused: {} runs on {host}; run it there", record.name),
        None => Ok(()),
    }
}

const HERDR_TIMEOUT: Duration = Duration::from_secs(5);

/// Fails when `name` isn't retired yet and herdr shows its agent working or
/// blocked, or shows it at all while its mailbox in `mailboxes` has no done,
/// question or handoff report since its last start: a retire meant for an
/// earlier run would kill this one. A revive isn't such a start, nor is a
/// restart after a handoff, but a handoff from before that restart is
/// answered and doesn't count. `for_lead` leaves out the hints to pass
/// --force or run it in another session, which a lead's broker can't take.
pub fn refuse_unfinished(
    herdr: &dyn Herdr,
    ledger: &dyn Ledger,
    name: &str,
    mailboxes: &dyn Mailboxes,
    for_lead: bool,
) -> Result<()> {
    let Some(record) = ledger.entries()?.remove(name).filter(|r| !r.retired) else {
        return Ok(());
    };
    let (force, there) = match for_lead {
        true => ("", ""),
        false => (
            "; pass --force to retire it anyway",
            "; run retire there, or pass --force to retire it anyway",
        ),
    };
    let unknown =
        |why: String| anyhow!("{why}, so whether {name} is still at work is unknown{force}");
    let (here, running) = match herdr.server(HERDR_TIMEOUT) {
        Ok(Server::Missing) => (herdr.socket(), false),
        Ok(Server::NotRunning { socket }) => (socket, false),
        Ok(Server::NoAnswer { .. }) => {
            return Err(unknown(format!(
                "herdr didn't answer within {}",
                humantime::format_duration(HERDR_TIMEOUT)
            )));
        }
        Ok(Server::Running { socket, .. }) => (socket, true),
        Err(e) => {
            return Err(e.context(format!("can't tell whether {name} is still at work{force}")));
        }
    };
    if let Some(theirs) = &record.socket {
        match &here {
            Some(here) if record.on_herdr(Some(here)) => {}
            Some(here) => bail!(
                "{name} is on herdr session {}, not this one ({}){there}",
                theirs.display(),
                crate::private_names::path(here)
            ),
            None if running => {
                return Err(unknown(
                    "herdr didn't say which session it runs".to_string(),
                ));
            }
            None => bail!(
                "{name} is on herdr session {}, and no herdr here runs it{there}",
                theirs.display()
            ),
        }
    }
    // A session that isn't running has no live panes, so nothing is at work.
    if !running {
        return Ok(());
    }
    let mut agents = match herdr.agents_within(HERDR_TIMEOUT) {
        Ok(Some(agents)) => agents,
        Ok(None) => {
            return Err(unknown(format!(
                "herdr didn't list its agents within {}",
                humantime::format_duration(HERDR_TIMEOUT)
            )));
        }
        Err(e) => {
            return Err(e.context(format!("can't tell whether {name} is still at work{force}")));
        }
    };
    follow_continued(herdr, &mut agents, [&record]);
    let Some(agent) = live_agent(&record, &agents) else {
        return Ok(());
    };
    if matches!(agent.status, AgentStatus::Working | AgentStatus::Blocked) {
        bail!(
            "herdr shows {name} {}, so it's still at work whatever it reported{force}",
            agent.status.as_str()
        );
    }
    let (entries, _) = mailboxes
        .history(name)
        .map_err(|e| e.context(format!("can't read {name}'s reports{force}")))?;
    // A revive resumes the same conversation, and a handoff's restart the same run,
    // though that restart answers any handoff before it.
    let mut restarted = false;
    let reported = entries
        .iter()
        .enumerate()
        .rev()
        .take_while(|(i, e)| {
            !matches!(e.body, Body::Start { resumed: false })
                || crate::report::handoff_restart(&entries[..*i], &record.created)
        })
        .any(|(_, e)| match e.body {
            Body::Start { resumed: false } => {
                restarted = true;
                false
            }
            Body::Done { .. } | Body::Question { .. } => true,
            Body::Handoff { .. } => !restarted,
            _ => false,
        });
    if !reported {
        bail!(
            "herdr still shows {name} ({}) and it has no done, question or handoff report since its last start{force}",
            agent.status.as_str()
        );
    }
    Ok(())
}

/// Marks `name` retired at `now`, ending as `outcome`. Touches only the ledger.
pub fn retire(
    ledger: &mut dyn Ledger,
    name: &str,
    now: SystemTime,
    outcome: Outcome,
) -> Result<AgentRecord> {
    ledger.update(name, &mut |record| {
        if record.retired {
            bail!("{name} is {}", retired_since(record));
        }
        record.retired = true;
        record.retired_at = Some(humantime::format_rfc3339_seconds(now).to_string());
        record.outcome = Some(outcome.clone());
        Ok(())
    })
}

fn retired_since(record: &AgentRecord) -> String {
    let since = record.retired_at.as_deref().unwrap_or("an unknown time");
    format!("already retired (since {since})")
}

/// The processes `pane_id`'s shell started, itself first, or why none can be told.
#[cfg(windows)]
fn pane_tree(
    herdr: &dyn Herdr,
    pane_id: &str,
) -> std::result::Result<Vec<crate::ledger::Process>, String> {
    let shell = herdr
        .shell_pid(pane_id)
        .map_err(|e| format!("{e:#}"))?
        .ok_or("herdr shows no shell pid")?;
    let tree = crate::process::tree(shell);
    if tree.is_empty() {
        return Err(format!(
            "its shell, pid {shell}, has exited or can't be read"
        ));
    }
    Ok(tree)
}

/// Retires `name` as `outcome` unless it already is, records its tokens from
/// `claude_dir`'s transcripts unless its mailbox in `mailboxes` has them,
/// removes its notify and awaiting marks there, then closes its tab and removes its
/// worktree when safe, so a failed or deferred close can be re-run. `own_pane` is the pane running
/// loopherd, whose tab is never closed, and `guard` keeps a worktree its
/// ledger entry misplaces. `confirmed_tab` is a tab the human has checked is
/// `name`'s, closed even where retire would keep it. Pushes one line per action to `out`,
/// including before an error; a mark left in place is a warning line.
#[allow(clippy::too_many_arguments)]
pub fn retire_and_close(
    herdr: &dyn Herdr,
    procs: &dyn Procs,
    ledger: &mut dyn Ledger,
    shepherd: &dyn ShepherdRecord,
    guard: &Guard,
    name: &str,
    now: SystemTime,
    outcome: Outcome,
    mailboxes: &dyn Mailboxes,
    claude_dir: Option<&Path>,
    own_pane: Option<&OwnPane>,
    confirmed_tab: Option<&str>,
    out: &mut Vec<String>,
) -> Result<()> {
    let mut others = ledger.entries()?;
    let before = others.remove(name);
    let others = hosted_here(others, ledger.host());
    if let Some(why) = before
        .as_ref()
        .map(|record| guard.caller_refusal(record))
        .transpose()?
        .flatten()
    {
        bail!("refused: {why}");
    }
    // A tab the human names is checked before anything changes, so a stale one retires nothing.
    let checked = match (confirmed_tab, &before) {
        (Some(tab), Some(record)) => {
            let fate = agent_tab(herdr, record, &others, own_pane)?;
            Some(confirmed(herdr, fate, tab, record, &others, own_pane)?)
        }
        _ => None,
    };
    let record = match before {
        Some(record) if record.retired => {
            out.push(format!("{name} is {}", retired_since(&record)));
            out.extend(usage::record_at_retire(mailboxes, claude_dir, &record, now));
            record
        }
        _ => {
            let record = retire(ledger, name, now, outcome)?;
            out.push(format!("retired {name}"));
            out.extend(usage::record_at_retire(mailboxes, claude_dir, &record, now));
            record
        }
    };
    out.extend(forget_marks(mailboxes, name));
    for pane in record.env_pane_id.iter().chain([&record.pane_id]) {
        out.extend(crate::awaiting::unmark(mailboxes, pane, name));
    }
    let fate = match checked {
        Some(fate) => fate,
        None => agent_tab(herdr, &record, &others, own_pane)?,
    };
    let tab_open = match fate {
        TabFate::Gone => {
            out.push("tab already gone".into());
            None
        }
        TabFate::Ours { tab_id, pane_id } => {
            out.extend(return_focus(herdr, procs, shepherd, &record, &pane_id));
            // On Windows what the pane started can outlive its tab, holding the clone.
            #[cfg(windows)]
            let started = pane_tree(herdr, &pane_id).unwrap_or_else(|why| {
                if confirmed_tab.is_some() {
                    out.push(format!(
                        "warning: couldn't record {pane_id}'s processes ({why}); if {name}'s \
                         clone is kept in use, end the processes its `kept` line names, then \
                         rerun loopherd retire --close {name}"
                    ));
                }
                vec![]
            });
            herdr.close_tab(&tab_id)?;
            out.push(format!("closed tab {tab_id}"));
            #[cfg(windows)]
            crate::process::stop_tree(&started);
            None
        }
        TabFate::Kept { tab_id, reason, .. } | TabFate::Taken { tab_id, reason } => {
            out.push(format!("kept tab {tab_id}: {reason}"));
            Some("its tab was kept")
        }
        TabFate::Busy { tab_id } => {
            out.push(format!("kept tab {tab_id}: {BUSY}"));
            Some("its tab was kept")
        }
        TabFate::NameHeld(tab_id) => {
            out.push(format!("kept tab {tab_id}: {NAME_HELD}"));
            Some("its tab was kept")
        }
        TabFate::Unidentified { tab_id, .. } => {
            out.push(format!("kept tab {tab_id}: {UNIDENTIFIED}"));
            Some("its tab was kept")
        }
        TabFate::Unmatched { line, .. } | TabFate::NoWorkspace { line, .. } => {
            out.push(line);
            Some("tab not confirmed closed")
        }
    };
    // Another session's herdr can't see the lead's tab, so it can't tell it has ended.
    let here = record.on_herdr(herdr.socket().as_deref());
    out.extend(guard.forget_launch(&record, here && tab_open.is_none()));
    if let Some(path) = &record.worktree {
        if let Some(other) = other_user(ledger, name, path)? {
            out.push(format!(
                "kept {}: in use by {}",
                path.display(),
                crate::private_names::member(&other)
            ));
            return Ok(());
        }
        let refusal = guard
            .path_refusal(&record)
            .unwrap_or_else(|e| Some(format!("{e:#}; remove it by hand if it's {name}'s")));
        if let Some(why) = refusal {
            out.push(format!("kept {}: {why}", path.display()));
            return Ok(());
        }
        match remove_if_gone(&record.repo, path)? {
            Some(Gone::Unlisted) => {
                out.push(format!("worktree {} already gone", path.display()));
                out.extend(revoke(guard, path));
                return Ok(());
            }
            Some(Gone::Unchecked(reason)) => {
                out.push(format!("kept {}: {reason}", path.display()));
                return Ok(());
            }
            Some(Gone::Locked { reason }) => {
                let reason = reason
                    .map(|r| format!(" ({})", crate::private_names::quoted(&r)))
                    .unwrap_or_default();
                out.push(format!("kept {}: locked{reason}", path.display()));
                return Ok(());
            }
            Some(Gone::Removed { kept_branch }) => {
                out.push(format!("removed {} (already gone)", path.display()));
                if let Some((branch, reason)) = kept_branch {
                    out.push(format!(
                        "kept branch {}: {reason}",
                        crate::private_names::quoted(&branch)
                    ));
                }
                return Ok(());
            }
            None => {}
        }
        let removal = match tab_open {
            Some(reason) => Removal::Kept(reason.into()),
            None => remove_if_merged(&record.repo, path)?,
        };
        match removal {
            Removal::Removed => {
                out.push(format!("removed {}", path.display()));
                out.extend(revoke(guard, path));
            }
            Removal::MovedAside(moved_aside) => {
                out.push(format!("removed {}", path.display()));
                out.push(format!("warning: {moved_aside}"));
                out.extend(revoke(guard, path));
            }
            Removal::Kept(reason) => out.push(format!("kept {}: {reason}", path.display())),
        }
    }
    Ok(())
}

/// Drops Claude's trust in the clone that was at `path`; a warning line
/// when it can't be.
pub fn revoke(guard: &Guard, path: &Path) -> Option<String> {
    let revoked = guard.trust().revoke(path);
    revoked.err().map(|e| {
        format!(
            "warning: Claude's trust in {} is left: {e:#}",
            path.display()
        )
    })
}

/// Focuses the live shepherd's pane, as the herd view's `s` finds it, else
/// the attended member's return pane, if the human is looking at its pane
/// `pane_id`: a reap hours after the merge mustn't pull them off other work. When neither takes focus, herdr picks the next tab, and the
/// last line warns why. A shepherd in another herdr is warned of either way.
fn return_focus(
    herdr: &dyn Herdr,
    procs: &dyn Procs,
    shepherd: &dyn ShepherdRecord,
    record: &AgentRecord,
    pane_id: &str,
) -> Vec<String> {
    let Some(attended) = record.attended.as_ref() else {
        return vec![];
    };
    match human_on(herdr, pane_id) {
        Ok(true) => {}
        Ok(false) => return vec![],
        Err(e) => return vec![format!("warning: read the focused pane: {e:#}")],
    }
    let mut why = vec![];
    let mut elsewhere = None;
    let live = match shepherd_here(herdr, procs, shepherd) {
        Ok(pane) => Some(pane),
        Err(none) => {
            if none.elsewhere {
                elsewhere = Some(format!("warning: {}", none.why));
            }
            why.push(none.why);
            None
        }
    };
    let back = attended.return_pane.clone();
    if back.is_none() {
        why.push("no return pane recorded".to_string());
    }
    let mut failed: Vec<(String, String)> = vec![];
    for pane in live.into_iter().chain(back) {
        if failed.iter().any(|(tried, _)| *tried == pane) {
            continue;
        }
        match herdr.focus(&pane) {
            Ok(()) => {
                return elsewhere
                    .into_iter()
                    .chain(
                        failed
                            .into_iter()
                            .map(|(pane, e)| format!("warning: focus {pane}: {e}")),
                    )
                    .chain([format!("focused {pane}")])
                    .collect();
            }
            Err(e) => failed.push((pane, format!("{e:#}"))),
        }
    }
    why.extend(
        failed
            .into_iter()
            .map(|(pane, e)| format!("focus {pane}: {e}")),
    );
    vec![format!("warning: left focus to herdr: {}", why.join("; "))]
}

/// The command that closes `record`'s tab, commented with why it may still
/// be open, found as `retire_and_close` finds it. `None` once herdr shows
/// neither its agent nor its pane, or shows its pane as provably another's.
/// `others` are the other ledger entries of members hosted here.
pub fn open_tab(
    herdr: &dyn Herdr,
    record: &AgentRecord,
    others: &BTreeMap<String, AgentRecord>,
) -> Result<Option<String>> {
    let name = &record.name;
    // Every tab but `Ours` is one `retire --close` keeps unless the human confirms it.
    // On Windows a tab closed by hand leaves its pane's processes running, holding the clone.
    let close_as = |confirmable: bool, tab_id: &str, why: String, unless: Option<String>| {
        let unless = unless.map(|u| format!("; if {u}")).unwrap_or_default();
        let command = match cfg!(windows) && confirmable {
            true => format!("loopherd retire --close {name} --tab {tab_id}"),
            false => format!("herdr tab close {tab_id}"),
        };
        Some(format!("{command}  # {name}: {why}{unless}"))
    };
    let close =
        |tab_id: &str, why: String, unless: Option<String>| close_as(true, tab_id, why, unless);
    let relabel = |tab_id: &str| {
        Some(format!(
            "that tab isn't {name}'s, label it otherwise: herdr tab rename {tab_id} <label>"
        ))
    };
    Ok(match agent_tab(herdr, record, others, None)? {
        TabFate::Gone | TabFate::Taken { .. } | TabFate::NoWorkspace { tab: None, .. } => None,
        TabFate::Ours { tab_id, .. } => Some(format!(
            "loopherd retire --close {name}  # tab {tab_id} is open"
        )),
        TabFate::Kept {
            tab_id,
            reason,
            pane_id,
        } => close_as(
            pane_id.is_some(),
            &tab_id,
            format!("tab {tab_id} is open: {reason}"),
            None,
        ),
        TabFate::Busy { tab_id } => close(
            &tab_id,
            format!("tab {tab_id} is open: {BUSY}"),
            relabel(&tab_id),
        ),
        // Another session's agent most likely isn't the member, so unnaming it comes first.
        TabFate::NameHeld(tab_id) => {
            // `--tab` refuses this tab, so its pane's processes outlive a hand close.
            let held = match cfg!(windows) {
                true => format!(
                    ", then rerun loopherd retire --close {name}; if it keeps {name}'s clone in \
                     use, end the processes its `kept` line names and rerun it"
                ),
                false => String::new(),
            };
            Some(format!(
                "herdr agent rename {name} --clear  # {name}: tab {tab_id} is open: {NAME_HELD}; \
                 if that agent is {name}, close its tab instead: herdr tab close {tab_id}{held}"
            ))
        }
        TabFate::Unidentified { tab_id, pane_id } => close(
            &tab_id,
            format!("tab {tab_id} is open: {UNIDENTIFIED}"),
            Some(format!(
                "that agent isn't {name}'s, name it: herdr agent rename {pane_id} <label>"
            )),
        ),
        TabFate::Unmatched { line, tab_id } => close(
            &tab_id,
            format!("not confirmed closed: {line}"),
            relabel(&tab_id),
        ),
        TabFate::NoWorkspace {
            line,
            tab: Some((label, tab_id)),
        } => close(
            &tab_id,
            format!(
                "not confirmed closed: {line}, but pane {} is in workspace {label}",
                record.pane_id
            ),
            relabel(&tab_id),
        ),
    })
}

const BUSY: &str = "pane is running a command";
const NAME_HELD: &str = "the name is held by another session";
const UNIDENTIFIED: &str = "its pane runs an agent herdr can't identify";

/// An active entry here other than `name` whose worktree is `path`.
fn other_user(ledger: &dyn Ledger, name: &str, path: &Path) -> Result<Option<String>> {
    Ok(hosted_here(ledger.entries()?, ledger.host())
        .into_values()
        .find(|r| {
            !r.retired && r.name != name && r.worktree.as_deref().is_some_and(|w| same_dir(w, path))
        })
        .map(|r| r.name))
}

enum TabFate {
    Gone,
    /// The tab to close and the member's pane in it.
    Ours {
        tab_id: String,
        pane_id: String,
    },
    /// `pane_id` is the member's pane in it, `None` for a tab never its to close.
    Kept {
        tab_id: String,
        reason: String,
        pane_id: Option<String>,
    },
    /// The recorded pane is open but another entry's or agent's now.
    Taken {
        tab_id: String,
        reason: String,
    },
    /// The recorded pane is open with no agent, running a command.
    Busy {
        tab_id: String,
    },
    /// An agent from another session goes by the entry's name.
    NameHeld(String),
    /// The recorded pane runs an agent with nothing to tell it from the
    /// entry's own.
    Unidentified {
        tab_id: String,
        pane_id: String,
    },
    /// The recorded pane is open but no tab matched, and it may still be the
    /// entry's; holds the line to print.
    Unmatched {
        line: String,
        tab_id: String,
    },
    /// The entry's workspace isn't found; holds the line to print and the
    /// label and tab of the workspace that may hold its pane.
    NoWorkspace {
        line: String,
        tab: Option<(String, String)>,
    },
}

/// Finds the entry's tab through its live agent, else its recorded pane, and
/// checks its workspace and cwd as revive does (D8). A recorded pane
/// that `others` or another agent now holds is kept.
fn agent_tab(
    herdr: &dyn Herdr,
    record: &AgentRecord,
    others: &BTreeMap<String, AgentRecord>,
    own_pane: Option<&OwnPane>,
) -> Result<TabFate> {
    let mut agents = herdr.agents()?;
    follow_continued(
        herdr,
        &mut agents,
        std::iter::once(record).chain(others.values()),
    );
    let live = by_name(record, &agents);
    let kept = |tab_id: &str, reason: String, pane_id: Option<&str>| {
        Ok(TabFate::Kept {
            tab_id: tab_id.to_string(),
            reason,
            pane_id: pane_id.map(str::to_string),
        })
    };
    if let Some(live) = live
        && session_conflict(live, record)
    {
        return Ok(TabFate::NameHeld(live.tab_id.clone()));
    }
    // Feed may be spawning the released name before it records the new run.
    if let Some(live) = live
        && record.released_at.is_some()
        && !same_session(live, record)
    {
        return kept(
            &live.tab_id,
            "a new member holds the released name".into(),
            None,
        );
    }
    let pane_id = live.map_or(&record.pane_id, |a| &a.pane_id);
    let workspace = recorded_workspace(herdr, record)?;
    let shown = shown_workspace(record);
    let panes = match (&workspace, live) {
        (Some(ws), _) => herdr.panes_in(&ws.id)?,
        (None, Some(_)) => vec![],
        (None, None) => {
            let line = format!("no matching tab: workspace {shown} not found");
            let tab = match pane_elsewhere(herdr, record, &agents, others)? {
                Elsewhere::Nowhere => None,
                Elsewhere::NotIts { tab_id, reason } => {
                    return Ok(TabFate::Taken { tab_id, reason });
                }
                Elsewhere::Unidentified { tab_id } => {
                    let pane_id = record.pane_id.clone();
                    return Ok(TabFate::Unidentified { tab_id, pane_id });
                }
                Elsewhere::Maybe { label, tab_id } => Some((label, tab_id)),
            };
            return Ok(TabFate::NoWorkspace { line, tab });
        }
    };
    let pane = panes.iter().find(|p| &p.id == pane_id).cloned();
    let own_panes = own_panes(herdr, record, others, own_pane);
    if let Some(pane) = &pane
        && panes
            .iter()
            .any(|p| own_panes.contains(&p.id) && p.tab_id == pane.tab_id)
    {
        return kept(&pane.tab_id, "it is running this command".into(), None);
    }
    if live.is_none()
        && let Some(pane) = &pane
    {
        let tab_id = pane.tab_id.clone();
        let ws_id = &workspace.as_ref().expect("panes came from it").id;
        match pane_use(herdr, record, ws_id, pane, &agents, others)? {
            PaneUse::Free => {}
            PaneUse::Held(reason) => return Ok(TabFate::Taken { tab_id, reason }),
            PaneUse::Busy => return Ok(TabFate::Busy { tab_id }),
            PaneUse::Unidentified => {
                let pane_id = pane.id.clone();
                return Ok(TabFate::Unidentified { tab_id, pane_id });
            }
        }
    }
    let cwd = record.worktree.as_ref().unwrap_or(&record.repo);
    match (pane, live) {
        (None, None) => Ok(match pane_elsewhere(herdr, record, &agents, others)? {
            Elsewhere::Nowhere => TabFate::Gone,
            Elsewhere::NotIts { tab_id, reason } => TabFate::Taken { tab_id, reason },
            Elsewhere::Unidentified { tab_id } => TabFate::Unidentified {
                tab_id,
                pane_id: record.pane_id.clone(),
            },
            Elsewhere::Maybe { label, tab_id } => TabFate::Unmatched {
                line: format!("no matching tab (pane {pane_id} is in workspace {label})"),
                tab_id,
            },
        }),
        (None, Some(live)) => kept(
            &live.tab_id,
            format!("not in workspace {shown}"),
            Some(&live.pane_id),
        ),
        (Some(pane), _) if pane.is_in(cwd) => {
            // Closing a tab closes every pane in it, not just the agent's.
            match panes.iter().filter(|p| p.tab_id == pane.tab_id).count() {
                1 => Ok(TabFate::Ours {
                    tab_id: pane.tab_id,
                    pane_id: pane.id,
                }),
                n => kept(&pane.tab_id, format!("it has {n} panes"), Some(&pane.id)),
            }
        }
        (Some(pane), None) => Ok(TabFate::Unmatched {
            line: format!(
                "no matching tab (pane {} is in {})",
                pane.id,
                shown_cwd(&pane)
            ),
            tab_id: pane.tab_id,
        }),
        (Some(pane), Some(_)) => {
            let actual = shown_cwd(&pane);
            kept(
                &pane.tab_id,
                format!("its cwd is {actual}, not {}", cwd.display()),
                Some(&pane.id),
            )
        }
    }
}

/// The panes running this command: `own_pane`, and any entry's pane it is,
/// since a moved member's processes keep its old id, which herdr no longer lists.
fn own_panes(
    herdr: &dyn Herdr,
    record: &AgentRecord,
    others: &BTreeMap<String, AgentRecord>,
    own_pane: Option<&OwnPane>,
) -> Vec<String> {
    let socket = herdr.socket();
    std::iter::once(record)
        .chain(others.values())
        .filter(|e| own_pane.is_some_and(|p| e.is_own_pane(p.id, p.lineage)))
        .filter(|e| e.socket.is_some() == socket.is_some() && e.on_herdr(socket.as_deref()))
        .map(|e| e.pane_id.clone())
        .chain(own_pane.map(|p| p.id.to_string()))
        .collect()
}

/// `fate` once the human has confirmed `tab` is `record`'s, which makes it
/// `Ours` to close, its pane's tree recorded first. Refuses a tab other than
/// the one herdr shows it in, one that is never its to close, and one with
/// a pane running this command, another entry's pane, or another agent.
fn confirmed(
    herdr: &dyn Herdr,
    fate: TabFate,
    tab: &str,
    record: &AgentRecord,
    others: &BTreeMap<String, AgentRecord>,
    own_pane: Option<&OwnPane>,
) -> Result<TabFate> {
    let name = &record.name;
    let not_its = |tab_id: &str, reason: &str| {
        anyhow::anyhow!("refused: tab {tab_id} isn't {name}'s to close: {reason}")
    };
    // Every fate but `Unidentified` and `Kept` judged the recorded pane.
    let (tab_id, pane_id) = match fate {
        TabFate::Gone => return Ok(fate),
        TabFate::NoWorkspace { line, tab: None } => {
            bail!("refused: herdr shows {name} in no tab, not {tab}: {line}")
        }
        TabFate::Ours { tab_id, pane_id }
        | TabFate::Unidentified { tab_id, pane_id }
        | TabFate::Kept {
            tab_id,
            pane_id: Some(pane_id),
            ..
        } => (tab_id, pane_id),
        TabFate::Busy { tab_id }
        | TabFate::Unmatched { tab_id, .. }
        | TabFate::NoWorkspace {
            tab: Some((_, tab_id)),
            ..
        } => (tab_id, record.pane_id.clone()),
        TabFate::Kept {
            tab_id,
            reason,
            pane_id: None,
        }
        | TabFate::Taken { tab_id, reason } => return Err(not_its(&tab_id, &reason)),
        TabFate::NameHeld(tab_id) => return Err(not_its(&tab_id, NAME_HELD)),
    };
    if tab_id != tab {
        bail!("refused: herdr shows {name} in tab {tab_id}, not {tab}");
    }
    // Closing the tab closes every pane in it, so each other pane must be no one's.
    let own = own_panes(herdr, record, others, own_pane);
    let agents = herdr.agents()?;
    let socket = herdr.socket();
    for ws in herdr.workspaces()? {
        for pane in herdr.panes_in(&ws.id)? {
            if pane.tab_id != tab_id {
                continue;
            }
            if own.contains(&pane.id) {
                return Err(not_its(&tab_id, "it is running this command"));
            }
            if pane.id == pane_id {
                continue;
            }
            // A member is retired only on its own host, so its host names here.
            let here = record.host.as_deref();
            if let Some(other) = member_in(others, &pane.id, socket.as_deref(), here) {
                let why = format!(
                    "pane {} belongs to {}",
                    pane.id,
                    crate::private_names::member(&other.name)
                );
                return Err(not_its(&tab_id, &why));
            }
            let agent = agents.iter().find(|a| a.pane_id == pane.id);
            if agent.is_some_and(|a| same_session(a, record)) {
                bail!(
                    "refused: herdr shows {name}'s session in pane {} of tab {tab_id}, \
                     not in its pane {pane_id}",
                    pane.id
                );
            }
            if agent.is_some() {
                let why = format!("pane {} hosts another agent", pane.id);
                return Err(not_its(&tab_id, &why));
            }
        }
    }
    Ok(TabFate::Ours { tab_id, pane_id })
}

/// Where `record`'s pane is when it isn't in the entry's workspace.
enum Elsewhere {
    Nowhere,
    NotIts { tab_id: String, reason: String },
    Unidentified { tab_id: String },
    Maybe { label: String, tab_id: String },
}

fn pane_elsewhere(
    herdr: &dyn Herdr,
    record: &AgentRecord,
    agents: &[Agent],
    others: &BTreeMap<String, AgentRecord>,
) -> Result<Elsewhere> {
    for ws in herdr.workspaces()? {
        let panes = herdr.panes_in(&ws.id)?;
        let Some(pane) = panes.iter().find(|p| p.id == record.pane_id) else {
            continue;
        };
        let tab_id = pane.tab_id.clone();
        return Ok(
            match pane_use(herdr, record, &ws.id, pane, agents, others)? {
                PaneUse::Held(reason) => Elsewhere::NotIts { tab_id, reason },
                PaneUse::Unidentified => Elsewhere::Unidentified { tab_id },
                PaneUse::Free | PaneUse::Busy => Elsewhere::Maybe {
                    label: crate::private_names::quoted(&ws.label).into_owned(),
                    tab_id,
                },
            },
        );
    }
    Ok(Elsewhere::Nowhere)
}

fn shown_cwd(pane: &Pane) -> String {
    pane.cwd
        .as_ref()
        .map_or("unknown".into(), |c| crate::private_names::path(c))
}

/// Whether the recorded pane may be someone else's after a restart reused
/// its id.
enum PaneUse {
    /// Safe to treat as the entry's.
    Free,
    /// Another entry recorded it or its session, it runs an agent with another
    /// name or session, or its tab isn't labeled with the entry's name as spawn and
    /// revive label it.
    Held(String),
    /// It runs an agent with no name and no session to tell it from the
    /// entry's own.
    Unidentified,
    /// Its shell is running a command.
    Busy,
}

/// Checks `pane` in workspace `ws_id`. The entry's own session vetoes the
/// label check, so a renamed tab it still runs in stays its.
fn pane_use(
    herdr: &dyn Herdr,
    record: &AgentRecord,
    ws_id: &str,
    pane: &Pane,
    agents: &[Agent],
    others: &BTreeMap<String, AgentRecord>,
) -> Result<PaneUse> {
    let pane_id = pane.id.as_str();
    if let Some(other) = member_in(
        others,
        pane_id,
        herdr.socket().as_deref(),
        record.host.as_deref(),
    ) {
        return Ok(PaneUse::Held(format!(
            "pane belongs to {}",
            crate::private_names::member(&other.name)
        )));
    }
    if let Some(agent) = agents.iter().find(|a| a.pane_id == pane_id) {
        let session_of =
            |e: &&AgentRecord| e.session_id.is_some() && e.session_id == agent.session_id;
        return Ok(match &agent.name {
            _ if same_session(agent, record) => PaneUse::Free,
            _ if let Some(other) = others.values().find(session_of) => PaneUse::Held(format!(
                "pane hosts {}'s session",
                crate::private_names::member(&other.name)
            )),
            Some(name) => PaneUse::Held(format!(
                "pane hosts agent {}",
                crate::private_names::quoted(name)
            )),
            None if session_conflict(agent, record) => {
                PaneUse::Held("pane hosts another agent".into())
            }
            None => PaneUse::Unidentified,
        });
    }
    let tabs = herdr.tabs_in(ws_id)?;
    if let Some(tab) = tabs.iter().find(|t| t.id == pane.tab_id)
        && tab.label != record.name
    {
        return Ok(PaneUse::Held(format!(
            "it is labeled {}, not {}",
            crate::private_names::quoted(&tab.label),
            record.name
        )));
    }
    Ok(match herdr.at_shell_prompt(pane_id)? {
        true => PaneUse::Free,
        false => PaneUse::Busy,
    })
}

#[cfg(all(test, unix))]
mod tests {
    use crate::report::FileMailboxes;
    use std::path::PathBuf;
    use std::time::Duration;

    use super::*;
    use crate::authority::{Authority, EmbeddedAuthority};
    use crate::herdr::fake::{FAKE_SOCKET, FakeHerdr};
    use crate::ledger::{Attended, FileLedger, MemLedger, Process, Role};
    use crate::process::{CLAUDE, FakeProcs};
    use crate::spawn::{Checkout, SpawnRequest, spawn};
    use crate::worktree::testing::{
        commit, current_branch, git_in, has_branch, head, head_of, linked_worktree,
        merge_on_origin, move_origin_default, push_head, repo_with_origin, worktree_list,
    };

    fn open_guard() -> Guard {
        Guard::new(crate::herd::Paths::under(Path::new("/nonexistent")), None)
    }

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
            branch: None,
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
            herd: None,
            shepherd: None,
            template: None,
            params: None,
            socket: None,
            process: None,
            role: None,
            attended: None,
            restarted_at: None,
            no_slot: false,
            fold: false,
            after_merge: None,
            merged_prs: Default::default(),
            unsandboxed: None,
            sockets_unblocked: None,
            claude_config_dir: None,
            earlier: vec![],
            unknown: Default::default(),
        }
    }

    fn ledger_with(names: &[&str]) -> MemLedger {
        MemLedger(
            names.iter().map(|n| (n.to_string(), record(n))).collect(),
            vec![],
        )
    }

    fn halloween_noon() -> SystemTime {
        humantime::parse_rfc3339("2026-10-31T12:00:00Z").unwrap()
    }

    fn lead_running_as(pid: u32, start: u64) -> MemLedger {
        let mut ledger = ledger_with(&["lead-k"]);
        let lead = ledger.0.get_mut("lead-k").unwrap();
        lead.role = Some(crate::ledger::Role::Lead);
        lead.socket = Some(FAKE_SOCKET.into());
        lead.process = Some(crate::ledger::Process { pid, start });
        ledger
    }

    /// The pane's Claude 30 → shell 35 → loopherd 40.
    fn loopherd_under_the_pane_claude() -> FakeProcs {
        let mut procs = FakeProcs::pane();
        procs.add(35, "/bin/bash", 30, 350);
        procs.add(40, "/usr/bin/loopherd", 35, 400);
        procs
    }

    const LOOPHERD: u32 = 40;

    #[test]
    fn a_lead_retiring_itself_with_the_pane_env_unset_is_refused() {
        let ledger = lead_running_as(30, 300);

        let err = refuse_own_lead(
            &ledger,
            "lead-k",
            None,
            &loopherd_under_the_pane_claude(),
            LOOPHERD,
        )
        .unwrap_err();

        assert!(format!("{err:#}").contains("lead-k is the lead running this loopherd"));
    }

    #[test]
    fn a_member_whose_role_is_from_another_version_retiring_itself_is_refused() {
        let mut ledger = lead_running_as(30, 300);
        ledger.0.get_mut("lead-k").unwrap().role =
            Some(crate::ledger::Role::Unknown("reviewer".into()));

        let err = refuse_own_lead(
            &ledger,
            "lead-k",
            None,
            &loopherd_under_the_pane_claude(),
            LOOPHERD,
        )
        .unwrap_err();

        assert!(format!("{err:#}").contains("lead-k is the lead running this loopherd"));
    }

    fn another_pane() -> OwnPane<'static> {
        OwnPane {
            id: "w9:p9",
            socket: Some(Path::new(FAKE_SOCKET)),
            lineage: &[],
        }
    }

    #[test]
    fn a_lead_retiring_itself_with_the_pane_env_naming_another_pane_is_refused() {
        let ledger = lead_running_as(30, 300);

        let err = refuse_own_lead(
            &ledger,
            "lead-k",
            Some(&another_pane()),
            &loopherd_under_the_pane_claude(),
            LOOPHERD,
        )
        .unwrap_err();

        assert!(format!("{err:#}").contains("lead-k is the lead running this loopherd"));
    }

    /// The shepherd's Claude 50 → shell 55 → loopherd 60, beside the lead's.
    fn loopherd_under_the_shepherd() -> FakeProcs {
        let mut procs = FakeProcs::pane();
        procs.add(50, CLAUDE, 20, 500);
        procs.add(55, "/bin/bash", 50, 550);
        procs.add(60, "/usr/bin/loopherd", 55, 600);
        procs
    }

    fn the_lead_pane() -> OwnPane<'static> {
        OwnPane {
            id: "w1:p1",
            socket: Some(Path::new(FAKE_SOCKET)),
            lineage: &[],
        }
    }

    #[test]
    fn the_shepherd_may_retire_a_live_lead_it_does_not_run_under() {
        let ledger = lead_running_as(30, 300);

        let shepherd = refuse_own_lead(
            &ledger,
            "lead-k",
            Some(&another_pane()),
            &loopherd_under_the_shepherd(),
            60,
        );

        assert!(shepherd.is_ok());
    }

    #[test]
    fn a_reused_pid_with_another_start_time_leaves_only_the_pane_check() {
        let ledger = lead_running_as(30, 299);

        let procs = loopherd_under_the_pane_claude();

        let reused = refuse_own_lead(&ledger, "lead-k", None, &procs, LOOPHERD);
        let err = refuse_own_lead(&ledger, "lead-k", Some(&the_lead_pane()), &procs, LOOPHERD)
            .unwrap_err();

        assert!(reused.is_ok());
        assert!(format!("{err:#}").contains("lead-k is the lead in this pane"));
    }

    #[test]
    fn a_lead_with_no_recorded_process_is_refused_only_by_its_pane() {
        let mut ledger = lead_running_as(30, 300);
        ledger.0.get_mut("lead-k").unwrap().process = None;
        let procs = loopherd_under_the_pane_claude();

        let err = refuse_own_lead(&ledger, "lead-k", Some(&the_lead_pane()), &procs, LOOPHERD)
            .unwrap_err();
        let env_unset = refuse_own_lead(&ledger, "lead-k", None, &procs, LOOPHERD);
        let other_pane =
            refuse_own_lead(&ledger, "lead-k", Some(&another_pane()), &procs, LOOPHERD);

        assert!(format!("{err:#}").contains("lead-k is the lead in this pane"));
        assert!(env_unset.is_ok());
        assert!(other_pane.is_ok());
    }

    #[test]
    fn a_live_lead_detached_from_loopherd_is_still_refused_by_its_pane() {
        let ledger = lead_running_as(30, 300);

        let err = refuse_own_lead(
            &ledger,
            "lead-k",
            Some(&the_lead_pane()),
            &loopherd_under_the_shepherd(),
            60,
        )
        .unwrap_err();

        assert!(format!("{err:#}").contains("lead-k is the lead in this pane"));
    }

    #[test]
    fn a_worker_running_loopherd_may_be_retired_by_it() {
        let mut ledger = lead_running_as(30, 300);
        ledger.0.get_mut("lead-k").unwrap().role = None;

        let worker = refuse_own_lead(
            &ledger,
            "lead-k",
            Some(&the_lead_pane()),
            &loopherd_under_the_pane_claude(),
            LOOPHERD,
        );

        assert!(worker.is_ok());
    }

    #[test]
    fn marks_the_entry_retired_with_the_time() {
        let mut ledger = ledger_with(&["a", "b"]);
        retire(&mut ledger, "a", halloween_noon(), Outcome::Retired).unwrap();
        let a = &ledger.0["a"];
        assert!(a.retired);
        assert_eq!(a.retired_at.as_deref(), Some("2026-10-31T12:00:00Z"));
        assert_eq!(ledger.0["b"], record("b"));
    }

    #[test]
    fn records_how_the_run_ended() {
        let mut ledger = ledger_with(&["a", "b"]);
        retire(&mut ledger, "a", halloween_noon(), Outcome::Retired).unwrap();
        retire(&mut ledger, "b", halloween_noon(), Outcome::Merged).unwrap();
        assert_eq!(ledger.0["a"].outcome, Some(Outcome::Retired));
        assert_eq!(ledger.0["b"].outcome, Some(Outcome::Merged));
    }

    #[test]
    fn an_unknown_name_fails_and_leaves_the_ledger_untouched() {
        let mut ledger = ledger_with(&["a"]);
        let err = retire(&mut ledger, "ghost", halloween_noon(), Outcome::Retired).unwrap_err();
        assert_eq!(format!("{err:#}"), "ghost is not in the ledger");
        assert_eq!(ledger.0, ledger_with(&["a"]).0);
    }

    #[test]
    fn an_already_retired_name_fails_and_keeps_its_first_retirement() {
        let mut ledger = ledger_with(&["a"]);
        retire(&mut ledger, "a", halloween_noon(), Outcome::Retired).unwrap();
        let before = ledger.0.clone();
        let later = halloween_noon() + Duration::from_secs(3600);
        let err = retire(&mut ledger, "a", later, Outcome::Retired).unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "a is already retired (since 2026-10-31T12:00:00Z)"
        );
        assert_eq!(ledger.0, before);
    }

    #[test]
    fn retiring_a_spawned_agent_leaves_its_tab_agent_and_worktree_alone() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let herdr = FakeHerdr::new(&[("w1", "loopherd")]);
        let mut ledger = MemLedger::default();
        let req = SpawnRequest {
            repo,
            name: "a".into(),
            worktree: Some("feature/existing".into()),
            workspace: None,
            prompt: None,
            ready_timeout: Duration::from_secs(60),
            shell_timeout: crate::spawn::SHELL_TIMEOUT,
            claude_args: vec![],
            member_of: None,
            shepherd: None,
        };
        spawn(
            &herdr,
            &mut ledger,
            &FileMailboxes::at(std::path::Path::new("/nonexistent/reports")),
            &req,
            Some("w1"),
            Some(&trust_beside(&req.repo)),
        )
        .unwrap();
        let (tabs, agents) = (herdr.tabs(), herdr.agents().unwrap());

        retire(&mut ledger, "a", halloween_noon(), Outcome::Retired).unwrap();

        assert!(ledger.0["a"].retired);
        assert_eq!(herdr.tabs(), tabs);
        assert_eq!(herdr.agents().unwrap(), agents);
        let wt = root.path().join("proj/worktrees/feature-existing");
        assert_eq!(current_branch(&wt), "feature/existing");
    }

    fn spawned_in_worktree(root: &Path, branch: &str) -> (FakeHerdr, MemLedger, PathBuf) {
        spawned_in(repo_with_origin(root), branch)
    }

    fn spawned_in(repo: PathBuf, branch: &str) -> (FakeHerdr, MemLedger, PathBuf) {
        spawned_in_checkout(repo, branch.into())
    }

    fn spawned_in_checkout(repo: PathBuf, checkout: Checkout) -> (FakeHerdr, MemLedger, PathBuf) {
        let herdr = FakeHerdr::new(&[("w1", "loopherd")]);
        let mut ledger = MemLedger::default();
        let req = SpawnRequest {
            repo: repo.clone(),
            name: "a".into(),
            worktree: Some(checkout),
            workspace: None,
            prompt: None,
            ready_timeout: Duration::from_secs(60),
            shell_timeout: crate::spawn::SHELL_TIMEOUT,
            claude_args: vec![],
            member_of: None,
            shepherd: None,
        };
        spawn(
            &herdr,
            &mut ledger,
            &FileMailboxes::at(std::path::Path::new("/nonexistent/reports")),
            &req,
            Some("w1"),
            Some(&trust_beside(&req.repo)),
        )
        .unwrap();
        (herdr, ledger, repo)
    }

    /// [`spawned_in_worktree`] for a member spawned before members got clones.
    fn spawned_in_linked_worktree(root: &Path, branch: &str) -> (FakeHerdr, MemLedger, PathBuf) {
        let repo = repo_with_origin(root);
        linked_worktree(&repo, branch);
        let (herdr, ledger, _) = spawned_in(repo.clone(), branch);
        (herdr, ledger, repo)
    }

    /// Where a test keeps Claude's trust: beside `repo`'s project dir, in the test's temp dir.
    fn trust_dir(repo: &Path) -> PathBuf {
        repo.parent().unwrap().with_file_name("trust")
    }

    fn trust_beside(repo: &Path) -> crate::trust::Trust {
        crate::trust::Trust::under(&trust_dir(repo))
    }

    fn close(herdr: &FakeHerdr, ledger: &mut dyn Ledger) -> Vec<String> {
        let mut out = vec![];
        retire_and_close(
            herdr,
            &FakeProcs::default(),
            ledger,
            &crate::authority::MemShepherd::default(),
            &open_guard(),
            "a",
            halloween_noon(),
            Outcome::Retired,
            &FileMailboxes::at(Path::new("/nonexistent/reports")),
            None,
            None,
            None,
            &mut out,
        )
        .unwrap();
        out
    }

    /// An attended `a` whose return pane is the `shepherd` agent's.
    fn spawned_attended() -> (FakeHerdr, MemLedger, String) {
        let herdr = FakeHerdr::new(&[("w1", "loopherd")]).with_agent("shepherd");
        let shepherd = herdr.agents().unwrap()[0].pane_id.clone();
        let ledger = attended_member(&herdr, Some(&shepherd));
        (herdr, ledger, shepherd)
    }

    /// Spawns `a` in `herdr` as an attended member returning to `return_pane`.
    fn attended_member(herdr: &FakeHerdr, return_pane: Option<&str>) -> MemLedger {
        let mut ledger = MemLedger::default();
        let req = SpawnRequest {
            repo: "/src/repo".into(),
            name: "a".into(),
            worktree: None,
            workspace: None,
            prompt: None,
            ready_timeout: Duration::from_secs(60),
            shell_timeout: crate::spawn::SHELL_TIMEOUT,
            claude_args: vec![],
            member_of: None,
            shepherd: None,
        };
        spawn(
            herdr,
            &mut ledger,
            &FileMailboxes::at(std::path::Path::new("/nonexistent/reports")),
            &req,
            Some("w1"),
            Some(&trust_beside(&req.repo)),
        )
        .unwrap();
        ledger
            .update("a", &mut |r| {
                r.attended = Some(Attended {
                    return_pane: return_pane.map(String::from),
                });
                Ok(())
            })
            .unwrap();
        ledger
    }

    /// Closes the focused attended `a`, returning its pane and the output.
    fn close_focused(herdr: &FakeHerdr, ledger: &mut MemLedger) -> (String, Vec<String>) {
        let pane = ledger.0["a"].pane_id.clone();
        herdr.focus(&pane).unwrap();
        let out = close(herdr, ledger);
        assert!(herdr.tabs().iter().all(|t| t.id != "w1:t2"), "{out:?}");
        (pane, out)
    }

    #[test]
    fn close_of_a_focused_attended_member_focuses_the_live_shepherd_over_its_return_pane() {
        let herdr = FakeHerdr::new(&[("w1", "loopherd")])
            .with_live_agent(Some("lead"), None, "w8:p8")
            .with_agent("shepherd");
        let mut ledger = attended_member(&herdr, Some("w8:p8"));

        let (pane, out) = close_focused(&herdr, &mut ledger);

        assert_eq!(herdr.focused(), [pane, "w9:p9".to_string()]);
        assert!(out.contains(&"focused w9:p9".to_string()), "{out:?}");
    }

    #[test]
    fn close_of_a_focused_attended_member_focuses_an_unnamed_shepherd_found_by_its_record() {
        let state = tempfile::tempdir().unwrap();
        let place = crate::shepherd_resume::Place {
            pane: "w7:p7".into(),
            socket: FAKE_SOCKET.into(),
            process: Process {
                pid: 4242,
                start: 7,
            },
        };
        EmbeddedAuthority::at(state.path())
            .shepherd()
            .record(&place, None, "s1", halloween_noon())
            .unwrap();
        let mut procs = FakeProcs::default();
        procs.add(4242, CLAUDE, 1, 7);
        let herdr = FakeHerdr::new(&[("w1", "loopherd")])
            .with_live_agent(Some("lead"), None, "w8:p8")
            .with_live_agent(None, None, "w7:p7");
        let mut ledger = attended_member(&herdr, Some("w8:p8"));
        let pane = ledger.0["a"].pane_id.clone();
        herdr.focus(&pane).unwrap();

        let mut out = vec![];
        retire_and_close(
            &herdr,
            &procs,
            &mut ledger,
            EmbeddedAuthority::at(state.path()).shepherd(),
            &Guard::new(crate::herd::Paths::under(state.path()), None),
            "a",
            halloween_noon(),
            Outcome::Retired,
            &FileMailboxes::at(Path::new("/nonexistent/reports")),
            None,
            None,
            None,
            &mut out,
        )
        .unwrap();

        assert_eq!(herdr.focused(), [pane, "w7:p7".to_string()]);
        assert!(out.contains(&"focused w7:p7".to_string()), "{out:?}");
    }

    #[test]
    fn close_of_a_focused_attended_member_whose_shepherd_runs_elsewhere_never_focuses_its_pane_id()
    {
        for return_pane_focuses in [true, false] {
            let state = tempfile::tempdir().unwrap();
            let place = crate::shepherd_resume::Place {
                pane: "w7:p7".into(),
                socket: "/run/other/herdr.sock".into(),
                process: Process {
                    pid: 4242,
                    start: 7,
                },
            };
            EmbeddedAuthority::at(state.path())
                .shepherd()
                .record(&place, None, "s1", halloween_noon())
                .unwrap();
            let mut procs = FakeProcs::default();
            procs.add(4242, CLAUDE, 1, 7);
            // This herdr has its own w7:p7, so focusing the shepherd's pane id would succeed.
            let mut herdr = FakeHerdr::new(&[("w1", "loopherd")])
                .with_live_agent(Some("lead"), None, "w8:p8")
                .with_live_agent(None, None, "w7:p7");
            if !return_pane_focuses {
                herdr.fail_focus_of = Some("w8:p8".into());
            }
            let mut ledger = attended_member(&herdr, Some("w8:p8"));
            let pane = ledger.0["a"].pane_id.clone();
            herdr.focus(&pane).unwrap();

            let mut out = vec![];
            retire_and_close(
                &herdr,
                &procs,
                &mut ledger,
                EmbeddedAuthority::at(state.path()).shepherd(),
                &Guard::new(crate::herd::Paths::under(state.path()), None),
                "a",
                halloween_noon(),
                Outcome::Retired,
                &FileMailboxes::at(Path::new("/nonexistent/reports")),
                None,
                None,
                None,
                &mut out,
            )
            .unwrap();

            if return_pane_focuses {
                assert_eq!(herdr.focused(), [pane, "w8:p8".to_string()]);
                assert!(out.contains(&"focused w8:p8".to_string()), "{out:?}");
                assert!(
                    out.contains(
                        &"warning: the shepherd runs outside this herdr, in pane w7:p7".to_string()
                    ),
                    "{out:?}"
                );
            } else {
                assert_eq!(herdr.focused(), [pane]);
                let warning = out
                    .iter()
                    .find(|l| l.starts_with("warning: left focus to herdr"))
                    .unwrap_or_else(|| panic!("{out:?}"));
                assert!(
                    warning.contains("the shepherd runs outside this herdr, in pane w7:p7"),
                    "{warning}"
                );
                assert!(warning.contains("focus w8:p8"), "{warning}");
            }
        }
    }

    #[test]
    fn close_of_a_focused_attended_member_with_no_shepherd_focuses_its_return_pane() {
        let herdr =
            FakeHerdr::new(&[("w1", "loopherd")]).with_live_agent(Some("lead"), None, "w8:p8");
        let mut ledger = attended_member(&herdr, Some("w8:p8"));

        let (pane, out) = close_focused(&herdr, &mut ledger);

        assert_eq!(herdr.focused(), [pane, "w8:p8".to_string()]);
        assert!(out.contains(&"focused w8:p8".to_string()), "{out:?}");
    }

    #[test]
    fn close_of_a_focused_attended_member_with_no_shepherd_or_return_pane_warns_and_closes() {
        let herdr = FakeHerdr::new(&[("w1", "loopherd")]);
        let mut ledger = attended_member(&herdr, Some("w8:p8"));

        let (pane, out) = close_focused(&herdr, &mut ledger);

        assert_eq!(herdr.focused(), [pane]);
        let warning = out
            .iter()
            .find(|l| l.starts_with("warning: left focus to herdr"))
            .unwrap_or_else(|| panic!("{out:?}"));
        assert!(warning.contains("no live shepherd"), "{warning}");
        assert!(warning.contains("focus w8:p8"), "{warning}");
    }

    #[test]
    fn close_of_a_focused_attended_member_with_neither_recorded_warns_why() {
        let herdr = FakeHerdr::new(&[("w1", "loopherd")]);
        let mut ledger = attended_member(&herdr, None);

        let (pane, out) = close_focused(&herdr, &mut ledger);

        assert_eq!(herdr.focused(), [pane]);
        assert!(
            out.contains(
                &"warning: left focus to herdr: no live shepherd; no return pane recorded"
                    .to_string()
            ),
            "{out:?}"
        );
    }

    #[test]
    fn close_of_a_focused_attended_member_falls_through_when_the_shepherd_wont_focus() {
        let mut herdr = FakeHerdr::new(&[("w1", "loopherd")])
            .with_live_agent(Some("lead"), None, "w8:p8")
            .with_agent("shepherd");
        herdr.fail_focus_of = Some("w9:p9".into());
        let mut ledger = attended_member(&herdr, Some("w8:p8"));

        let (pane, out) = close_focused(&herdr, &mut ledger);

        assert_eq!(herdr.focused(), [pane, "w8:p8".to_string()]);
        assert!(
            out.iter().any(|l| l.starts_with("warning: focus w9:p9")),
            "{out:?}"
        );
        assert!(out.contains(&"focused w8:p8".to_string()), "{out:?}");
    }

    #[test]
    fn close_of_a_non_attended_member_makes_no_focus_call() {
        let herdr = FakeHerdr::new(&[("w1", "loopherd")]).with_agent("shepherd");
        let mut ledger = attended_member(&herdr, None);
        ledger.0.get_mut("a").unwrap().attended = None;

        let (pane, _) = close_focused(&herdr, &mut ledger);

        assert_eq!(herdr.focused(), [pane]);
    }

    #[test]
    fn close_of_a_focused_attended_member_focuses_its_return_pane() {
        let (herdr, mut ledger, shepherd) = spawned_attended();
        let pane = ledger.0["a"].pane_id.clone();
        herdr.focus(&pane).unwrap();

        let out = close(&herdr, &mut ledger);

        assert_eq!(herdr.focused(), [pane, shepherd.clone()]);
        assert!(out.contains(&format!("focused {shepherd}")), "{out:?}");
        assert!(herdr.tabs().iter().all(|t| t.id != "w1:t2"), "{out:?}");
    }

    #[test]
    fn close_of_a_focused_attended_member_whose_pane_moved_focuses_its_return_pane() {
        let (herdr, mut ledger, shepherd) = spawned_attended();
        let pane = ledger.0["a"].pane_id.clone();
        ledger.0.get_mut("a").unwrap().pane_id = "w1:p9".into();
        herdr.focus(&pane).unwrap();

        let out = close(&herdr, &mut ledger);

        assert_eq!(herdr.focused(), [pane, shepherd.clone()]);
        assert!(out.contains(&format!("focused {shepherd}")), "{out:?}");
    }

    #[test]
    fn close_of_an_attended_member_leaves_focus_on_another_pane() {
        let (herdr, mut ledger, shepherd) = spawned_attended();
        herdr.focus(&shepherd).unwrap();

        close(&herdr, &mut ledger);

        assert_eq!(herdr.focused(), [shepherd]);
    }

    #[test]
    fn close_closes_the_tab_and_removes_a_clean_merged_worktree_and_its_branch() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, repo) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");

        let out = close(&herdr, &mut ledger);

        assert_eq!(
            out,
            [
                "retired a".to_string(),
                "closed tab w1:t1".into(),
                format!("removed {}", wt.display()),
            ]
        );
        assert!(ledger.0["a"].retired);
        assert!(herdr.tabs().is_empty());
        assert!(!wt.exists());
        assert!(!has_branch(&repo, "feat/new"));
        assert_eq!(current_branch(&repo), "main");
    }

    #[test]
    fn close_removes_a_worktree_merged_on_origin_while_the_repo_checkout_is_behind() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, repo) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        commit(&wt, "work");
        push_head(&wt, "feat/new");
        merge_on_origin(root.path(), "feat/new");
        assert_ne!(head_of(&repo, "origin/main"), head(&wt));

        let out = close(&herdr, &mut ledger);

        assert_eq!(out.last().unwrap(), &format!("removed {}", wt.display()));
        assert!(!wt.exists());
        assert!(!has_branch(&repo, "feat/new"));
    }

    #[test]
    fn close_judges_merged_against_origins_current_default_not_a_stale_origin_head() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _repo) = spawned_in_linked_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        move_origin_default(root.path(), "staging");
        commit_file(&wt, "f", "work");
        push_head(&wt, "main");

        let out = close(&herdr, &mut ledger);

        kept_line(&out, &wt, "feat/new's changes aren't all in origin/staging");
    }

    fn kept_line(out: &[String], wt: &Path, reason: &str) {
        assert_eq!(
            out.last().unwrap(),
            &format!("kept {}: {reason}", wt.display())
        );
        assert!(wt.is_dir());
    }

    #[test]
    fn close_keeps_an_unmerged_worktree_and_its_branch() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        commit_file(&wt, "f", "unpushed");

        let out = close(&herdr, &mut ledger);

        kept_line(&out, &wt, "feat/new's changes aren't all in origin/main");
        assert!(has_branch(&wt, "feat/new"));
        assert!(herdr.tabs().is_empty());
    }

    #[test]
    fn close_keeps_a_worktree_with_uncommitted_changes() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        std::fs::write(wt.join("f"), "x").unwrap();
        git_in(&wt, &["add", "f"]);

        let out = close(&herdr, &mut ledger);

        kept_line(&out, &wt, "uncommitted or untracked changes");
        assert!(has_branch(&wt, "feat/new"));
    }

    #[test]
    fn close_keeps_a_worktree_with_untracked_files() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        std::fs::write(wt.join("notes.txt"), "x").unwrap();

        let out = close(&herdr, &mut ledger);

        kept_line(&out, &wt, "uncommitted or untracked changes");
        assert!(wt.join("notes.txt").exists());
    }

    #[test]
    fn close_removes_a_clean_detached_linked_worktree_even_when_unmerged() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, repo) = spawned_in_linked_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        commit(&wt, "unpushed");
        git_in(&wt, &["checkout", "--quiet", "--detach"]);

        let out = close(&herdr, &mut ledger);

        assert_eq!(out.last().unwrap(), &format!("removed {}", wt.display()));
        assert!(!wt.exists());
        assert!(has_branch(&repo, "feat/new"));
    }

    #[test]
    fn close_keeps_a_detached_clone_whose_branch_is_unmerged() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        commit_file(&wt, "f", "unpushed");
        git_in(&wt, &["checkout", "--quiet", "--detach"]);

        let out = close(&herdr, &mut ledger);

        kept_line(&out, &wt, "feat/new's changes aren't all in origin/main");
    }

    #[test]
    fn close_keeps_a_detached_clone_on_a_commit_no_branch_holds() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        git_in(&wt, &["checkout", "--quiet", "--detach"]);
        commit_file(&wt, "detached", "work no branch holds");

        let out = close(&herdr, &mut ledger);

        kept_line(
            &out,
            &wt,
            "its detached HEAD's changes aren't all in origin/main",
        );
    }

    #[test]
    fn close_removes_a_clean_detached_clone_whose_commits_are_all_merged() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        git_in(&wt, &["checkout", "--quiet", "--detach"]);

        let out = close(&herdr, &mut ledger);

        assert_eq!(out.last().unwrap(), &format!("removed {}", wt.display()));
        assert!(!wt.exists());
    }

    /// `close`, with Claude's trust kept where `spawned_in_worktree` gave it.
    fn close_trusting(herdr: &FakeHerdr, ledger: &mut MemLedger, repo: &Path) -> Vec<String> {
        let paths = crate::herd::Paths::under(&trust_dir(repo));
        let mut out = vec![];
        retire_and_close(
            herdr,
            &FakeProcs::default(),
            ledger,
            &crate::authority::MemShepherd::default(),
            &Guard::new(paths, None),
            "a",
            halloween_noon(),
            Outcome::Retired,
            &FileMailboxes::at(Path::new("/nonexistent/reports")),
            None,
            None,
            None,
            &mut out,
        )
        .unwrap();
        out
    }

    fn trusted_projects(repo: &Path) -> serde_json::Value {
        let file = trust_dir(repo).join("claude.json");
        let config: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
        config["projects"].clone()
    }

    #[test]
    fn close_removes_a_detached_worker_clone_and_its_trust() {
        let root = tempfile::tempdir().unwrap();
        let repo = crate::worktree::testing::repo_with_origin(root.path());
        let (herdr, mut ledger, repo) =
            spawned_in_checkout(repo, Checkout::Detached("review-a".into()));
        let wt = root.path().join("proj/worktrees/review-a");
        let key = wt.to_str().unwrap();
        assert!(wt.join(".git").is_dir(), "{} isn't a clone", wt.display());
        assert_eq!(trusted_projects(&repo)[key]["hasTrustDialogAccepted"], true);

        let out = close_trusting(&herdr, &mut ledger, &repo);

        assert_eq!(out.last().unwrap(), &format!("removed {}", wt.display()));
        assert!(!wt.exists());
        assert!(trusted_projects(&repo).get(key).is_none());
    }

    #[test]
    fn close_removing_a_clone_removes_its_trust_and_keeping_one_keeps_it() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, repo) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        let key = wt.to_str().unwrap();
        assert_eq!(trusted_projects(&repo)[key]["hasTrustDialogAccepted"], true);
        commit_file(&wt, "f", "unpushed");

        close_trusting(&herdr, &mut ledger, &repo);
        assert_eq!(trusted_projects(&repo)[key]["hasTrustDialogAccepted"], true);

        git_in(&wt, &["reset", "--quiet", "--hard", "origin/main"]);
        ledger.0.get_mut("a").unwrap().retired = false;
        let out = close_trusting(&herdr, &mut ledger, &repo);

        assert_eq!(out.last().unwrap(), &format!("removed {}", wt.display()));
        assert!(trusted_projects(&repo).get(key).is_none());
        // Its record waits for a feed, which removes the entry again if an
        // exiting Claude puts it back.
        let record = trust_dir(&repo).join("trusted.json");
        let recorded = || std::fs::read_to_string(&record).unwrap();
        assert!(recorded().contains(key), "{}", recorded());
        trust_beside(&repo).forget_gone().unwrap();
        assert_eq!(recorded().trim(), "[]");
    }

    #[test]
    fn close_keeps_a_worktree_stopped_mid_rebase() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        commit(&wt, "one");
        commit(&wt, "two");
        git_in(
            &wt,
            &[
                "-c",
                "sequence.editor=sed -i 1s/^pick/edit/",
                "rebase",
                "--quiet",
                "-i",
                "HEAD~2",
            ],
        );

        let out = close(&herdr, &mut ledger);

        kept_line(&out, &wt, "rebase in progress");
    }

    #[test]
    fn close_keeps_a_worktree_mid_bisect() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        for message in ["one", "two", "three"] {
            commit(&wt, message);
        }
        git_in(&wt, &["bisect", "start", "HEAD", "HEAD~3"]);

        let out = close(&herdr, &mut ledger);

        kept_line(&out, &wt, "bisect in progress");
    }

    #[test]
    fn close_keeps_a_worktree_with_only_a_sequencer_left() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(&wt)
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .output()
                .unwrap()
        };
        let commit_file = |name: &str, body: &str| {
            std::fs::write(wt.join(name), body).unwrap();
            git(&["add", name]);
            git(&["commit", "--quiet", "-m", name]);
        };
        git(&["checkout", "--quiet", "-b", "side"]);
        commit_file("f", "side");
        commit_file("g", "side");
        git(&["checkout", "--quiet", "--detach", "feat/new"]);
        commit_file("f", "here");
        let picked = git(&["cherry-pick", "side~1", "side"]);
        assert!(!picked.status.success(), "the first pick should conflict");
        git(&["reset", "--quiet", "--merge"]);
        let git_dir = wt.join(".git");
        assert!(git_dir.join("sequencer").is_dir());
        assert!(!git_dir.join("CHERRY_PICK_HEAD").exists());

        let out = close(&herdr, &mut ledger);

        kept_line(&out, &wt, "cherry-pick or revert in progress");
    }

    /// Runs git in `wt` as a committer, returning the output whether or not it failed.
    fn try_git(wt: &Path, args: &[&str]) -> std::process::Output {
        std::process::Command::new("git")
            .arg("-C")
            .arg(wt)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .unwrap()
    }

    fn commit_file(wt: &Path, name: &str, body: &str) {
        std::fs::write(wt.join(name), body).unwrap();
        try_git(wt, &["add", name]);
        try_git(wt, &["commit", "--quiet", "-m", body]);
    }

    /// Leaves `wt` on its branch with `f` committed as "here", and a `side`
    /// branch whose one commit adds `f` as "side".
    fn diverge(wt: &Path) {
        try_git(wt, &["checkout", "--quiet", "-b", "side"]);
        commit_file(wt, "f", "side");
        try_git(wt, &["checkout", "--quiet", "-"]);
        commit_file(wt, "f", "here");
    }

    fn assert_conflicts(wt: &Path, args: &[&str]) {
        let out = try_git(wt, args);
        assert!(!out.status.success(), "git {args:?} should conflict");
    }

    #[test]
    fn close_reports_a_conflicted_merge_rather_than_its_uncommitted_changes() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        diverge(&wt);
        assert_conflicts(&wt, &["merge", "--quiet", "side"]);

        let out = close(&herdr, &mut ledger);

        kept_line(&out, &wt, "merge in progress");
    }

    #[test]
    fn close_keeps_a_worktree_with_a_conflicted_cherry_pick() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        diverge(&wt);
        assert_conflicts(&wt, &["cherry-pick", "side"]);

        let out = close(&herdr, &mut ledger);

        kept_line(&out, &wt, "cherry-pick in progress");
    }

    #[test]
    fn close_keeps_a_worktree_with_a_conflicted_revert() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        commit_file(&wt, "f", "one");
        commit_file(&wt, "f", "two");
        assert_conflicts(&wt, &["revert", "--no-edit", "HEAD~1"]);

        let out = close(&herdr, &mut ledger);

        kept_line(&out, &wt, "revert in progress");
    }

    #[test]
    fn close_names_a_conflicted_am_as_am_not_rebase() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        diverge(&wt);
        let patch = root.path().join("side.patch");
        let formatted = try_git(&wt, &["format-patch", "-1", "--stdout", "side"]);
        std::fs::write(&patch, formatted.stdout).unwrap();
        assert_conflicts(&wt, &["am", "--quiet", patch.to_str().unwrap()]);

        let out = close(&herdr, &mut ledger);

        kept_line(&out, &wt, "am in progress");
    }

    #[test]
    fn close_keeps_a_worktree_with_a_conflicted_apply_rebase() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        diverge(&wt);
        assert_conflicts(&wt, &["rebase", "--quiet", "--apply", "side"]);

        let out = close(&herdr, &mut ledger);

        kept_line(&out, &wt, "rebase in progress");
    }

    #[test]
    fn close_never_removes_the_repo_checkout_even_if_the_ledger_names_it() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, repo) = spawned_in_worktree(root.path(), "feat/new");
        herdr.close_tab("w1:t1").unwrap();
        ledger.0.get_mut("a").unwrap().worktree = Some(repo.clone());

        let out = close(&herdr, &mut ledger);

        kept_line(
            &out,
            &repo,
            &format!("not a clone or linked worktree of {}", repo.display()),
        );
        assert_eq!(current_branch(&repo), "main");
    }

    #[test]
    fn close_without_a_worktree_leaves_the_repo_alone() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let herdr = FakeHerdr::new(&[("w1", "loopherd")]);
        let mut ledger = MemLedger::default();
        let req = SpawnRequest {
            repo: repo.clone(),
            name: "a".into(),
            worktree: None,
            workspace: None,
            prompt: None,
            ready_timeout: Duration::from_secs(60),
            shell_timeout: crate::spawn::SHELL_TIMEOUT,
            claude_args: vec![],
            member_of: None,
            shepherd: None,
        };
        spawn(
            &herdr,
            &mut ledger,
            &FileMailboxes::at(std::path::Path::new("/nonexistent/reports")),
            &req,
            Some("w1"),
            Some(&trust_beside(&req.repo)),
        )
        .unwrap();

        let out = close(&herdr, &mut ledger);

        assert_eq!(out, ["retired a", "closed tab w1:t1"]);
        assert!(repo.join(".git").is_dir());
    }

    #[test]
    fn close_with_the_tab_already_gone_still_removes_the_worktree() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        herdr.close_tab("w1:t1").unwrap();
        let wt = root.path().join("proj/worktrees/feat-new");

        let out = close(&herdr, &mut ledger);

        assert_eq!(
            out,
            [
                "retired a".to_string(),
                "tab already gone".into(),
                format!("removed {}", wt.display()),
            ]
        );
        assert!(!wt.exists());
    }

    #[test]
    fn close_keeps_a_worktree_and_branch_another_active_entry_uses() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, repo) = spawned_in_worktree(root.path(), "feat/new");
        retire(&mut ledger, "a", halloween_noon(), Outcome::Retired).unwrap();
        let req = SpawnRequest {
            repo: repo.clone(),
            name: "b".into(),
            worktree: Some("feat/new".into()),
            workspace: None,
            prompt: None,
            ready_timeout: Duration::from_secs(60),
            shell_timeout: crate::spawn::SHELL_TIMEOUT,
            claude_args: vec![],
            member_of: None,
            shepherd: None,
        };
        spawn(
            &herdr,
            &mut ledger,
            &FileMailboxes::at(std::path::Path::new("/nonexistent/reports")),
            &req,
            Some("w1"),
            Some(&trust_beside(&req.repo)),
        )
        .unwrap();
        let wt = root.path().join("proj/worktrees/feat-new");
        let alias = root.path().join("alias");
        std::os::unix::fs::symlink(root.path().join("proj/worktrees"), &alias).unwrap();
        ledger.0.get_mut("b").unwrap().worktree = Some(alias.join("feat-new"));

        let out = close(&herdr, &mut ledger);

        assert_eq!(
            out,
            [
                "a is already retired (since 2026-10-31T12:00:00Z)".to_string(),
                "closed tab w1:t1".into(),
                format!("kept {}: in use by b", wt.display()),
            ]
        );
        assert_eq!(current_branch(&wt), "feat/new");
        assert!(has_branch(&wt, "feat/new"));
    }

    /// Spawns `b` onto `a`'s linked worktree after retiring `a`; returns the
    /// repo and the worktree's real path.
    fn shared_with_b(root: &Path) -> (FakeHerdr, MemLedger, PathBuf, PathBuf) {
        let (herdr, mut ledger, repo) = spawned_in_linked_worktree(root, "feat/new");
        retire(&mut ledger, "a", halloween_noon(), Outcome::Retired).unwrap();
        let req = SpawnRequest {
            repo: repo.clone(),
            name: "b".into(),
            worktree: Some("feat/new".into()),
            workspace: None,
            prompt: None,
            ready_timeout: Duration::from_secs(60),
            shell_timeout: crate::spawn::SHELL_TIMEOUT,
            claude_args: vec![],
            member_of: None,
            shepherd: None,
        };
        spawn(
            &herdr,
            &mut ledger,
            &FileMailboxes::at(std::path::Path::new("/nonexistent/reports")),
            &req,
            Some("w1"),
            Some(&trust_beside(&req.repo)),
        )
        .unwrap();
        (herdr, ledger, repo, root.join("proj/worktrees/feat-new"))
    }

    #[test]
    fn close_removes_a_worktree_only_another_hosts_member_records_at_its_path() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _repo, wt) = shared_with_b(root.path());
        ledger.0.get_mut("b").unwrap().host = Some("laptop".into());

        let out = close(&herdr, &mut ledger);

        assert_eq!(out.last().unwrap(), &format!("removed {}", wt.display()));
        assert!(!wt.exists());
    }

    #[test]
    fn close_keeps_a_missing_shared_worktree_recorded_under_two_spellings() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, repo, wt) = shared_with_b(root.path());
        let alias = root.path().join("alias");
        std::os::unix::fs::symlink(root.path().join("proj/worktrees"), &alias).unwrap();
        let aliased = alias.join("feat-new");
        ledger.0.get_mut("a").unwrap().worktree = Some(aliased.clone());
        std::fs::remove_dir_all(&wt).unwrap();

        let out = close(&herdr, &mut ledger);

        assert_eq!(
            out.last().unwrap(),
            &format!("kept {}: in use by b", aliased.display())
        );
        assert!(worktree_list(&repo).contains("feat-new"));
        assert!(has_branch(&repo, "feat/new"));
    }

    #[test]
    fn close_keeps_a_worktree_shared_with_an_entry_recorded_under_another_repo() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, repo, wt) = shared_with_b(root.path());
        ledger.0.get_mut("b").unwrap().repo = root.path().join("elsewhere");
        std::fs::remove_dir_all(&wt).unwrap();

        let out = close(&herdr, &mut ledger);

        assert_eq!(
            out.last().unwrap(),
            &format!("kept {}: in use by b", wt.display())
        );
        assert!(has_branch(&repo, "feat/new"));
    }

    /// `a` spawned in a worktree of `root`'s repo and recorded as a member of
    /// herd `h`, whose herd file names that repo; and the guard that checks it.
    fn herd_member(root: &Path, caller: Option<&str>) -> (FakeHerdr, MemLedger, PathBuf, Guard) {
        let (herdr, mut ledger, repo) = spawned_in_worktree(root, "feat/new");
        ledger.0.get_mut("a").unwrap().herd = Some("h".into());
        let config = root.join("loopherd");
        std::fs::create_dir_all(config.join("herds")).unwrap();
        std::fs::write(config.join("herds/h.toml"), format!("repo = {repo:?}\n")).unwrap();
        let guard = Guard::new(crate::herd::Paths::under(&config), caller.map(String::from));
        (herdr, ledger, repo, guard)
    }

    fn keep_lead(root: &Path, lead: &str, herd: &str) {
        let sandbox = root.join("loopherd/sandbox");
        std::fs::create_dir_all(&sandbox).unwrap();
        let record = format!("{{\"herd\": {herd:?}, \"args\": []}}");
        std::fs::write(sandbox.join(format!("{lead}.lead.json")), record).unwrap();
    }

    fn close_guarded(herdr: &FakeHerdr, ledger: &mut MemLedger, guard: &Guard) -> Vec<String> {
        let mut out = vec![];
        retire_and_close(
            herdr,
            &FakeProcs::default(),
            ledger,
            &crate::authority::MemShepherd::default(),
            guard,
            "a",
            halloween_noon(),
            Outcome::Retired,
            &FileMailboxes::at(Path::new("/nonexistent/reports")),
            None,
            None,
            None,
            &mut out,
        )
        .unwrap();
        out
    }

    #[test]
    fn close_runs_no_git_in_a_repo_the_entry_names_but_its_herd_file_doesnt() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, repo, guard) = herd_member(root.path(), None);
        let forged = root.path().join("forged");
        let ran = root.path().join("ssh-command-ran");
        git_in(root.path(), &["init", "--quiet", forged.to_str().unwrap()]);
        let ssh = format!("touch {}", ran.display());
        git_in(&forged, &["config", "core.sshCommand", &ssh]);
        git_in(
            &forged,
            &["remote", "add", "origin", "ssh://example.invalid/x.git"],
        );
        let wt = root.path().join("proj/worktrees/feat-new");
        ledger.0.get_mut("a").unwrap().repo = forged.clone();
        std::fs::remove_dir_all(&wt).unwrap();

        let out = close_guarded(&herdr, &mut ledger, &guard);

        assert_eq!(
            out.last().unwrap(),
            &format!(
                "kept {}: a's ledger entry names repo {}, not herd h's {}",
                wt.display(),
                forged.display(),
                repo.display()
            )
        );
        assert!(!ran.exists());
        assert!(ledger.0["a"].retired);
    }

    #[test]
    fn the_humans_close_removes_a_reused_worktree_away_from_its_herds_worktrees() {
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let elsewhere = root.path().join("elsewhere/feat-new");
        let path = elsewhere.to_str().unwrap();
        git_in(
            &repo,
            &["worktree", "add", "--quiet", "-b", "feat/new", path],
        );
        let herdr = FakeHerdr::new(&[("w1", "loopherd")]);
        let mut ledger = MemLedger::default();
        let req = SpawnRequest {
            repo: repo.clone(),
            name: "a".into(),
            worktree: Some("feat/new".into()),
            workspace: None,
            prompt: None,
            ready_timeout: Duration::from_secs(60),
            shell_timeout: crate::spawn::SHELL_TIMEOUT,
            claude_args: vec![],
            member_of: None,
            shepherd: None,
        };
        spawn(
            &herdr,
            &mut ledger,
            &FileMailboxes::at(std::path::Path::new("/nonexistent/reports")),
            &req,
            Some("w1"),
            Some(&trust_beside(&req.repo)),
        )
        .unwrap();
        ledger.0.get_mut("a").unwrap().herd = Some("h".into());
        let config = root.path().join("loopherd");
        std::fs::create_dir_all(config.join("herds")).unwrap();
        std::fs::write(config.join("herds/h.toml"), format!("repo = {repo:?}\n")).unwrap();
        let guard = Guard::new(crate::herd::Paths::under(&config), None);
        assert_eq!(ledger.0["a"].worktree.as_deref(), Some(elsewhere.as_path()));

        let out = close_guarded(&herdr, &mut ledger, &guard);

        assert!(!elsewhere.exists(), "{out:?}");
    }

    #[test]
    fn a_leads_close_keeps_a_worktree_the_entry_places_away_from_its_herds_worktrees() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _, guard) = herd_member(root.path(), Some("lead-h"));
        keep_lead(root.path(), "lead-h", "h");
        let elsewhere = root.path().join("elsewhere/feat-new");
        ledger.0.get_mut("a").unwrap().worktree = Some(elsewhere.clone());

        let out = close_guarded(&herdr, &mut ledger, &guard);

        assert!(
            out.last().unwrap().starts_with(&format!(
                "kept {}: a's ledger entry names worktree {}, which isn't beside herd h's",
                elsewhere.display(),
                elsewhere.display()
            )),
            "{out:?}"
        );
        assert!(has_branch(
            &root.path().join("proj/worktrees/feat-new"),
            "feat/new"
        ));
    }

    #[test]
    fn close_keeps_a_leads_worktree_another_entry_names() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, repo, guard) = herd_member(root.path(), None);
        keep_lead(root.path(), "lead-h", "h");
        let lead_wt = root.path().join("proj/worktrees/lead-h");
        git_in(
            &repo,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "lead-h",
                lead_wt.to_str().unwrap(),
            ],
        );
        ledger.0.get_mut("a").unwrap().worktree = Some(lead_wt.clone());

        let out = close_guarded(&herdr, &mut ledger, &guard);

        assert_eq!(
            out.last().unwrap(),
            &format!(
                "kept {}: a's ledger entry names lead lead-h's worktree {}",
                lead_wt.display(),
                lead_wt.display()
            )
        );
        assert!(lead_wt.exists());
    }

    #[test]
    fn a_name_another_host_took_while_this_one_was_offline_is_refused_before_its_tab_closes() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, spawned, _repo) = spawned_in_worktree(root.path(), "feat/new");
        let on = |host: &str| AgentRecord {
            host: Some(host.into()),
            ..spawned.0["a"].clone()
        };
        let path = root.path().join("ledger.json");
        let laptop = |others| FileLedger::beside(path.clone(), "laptop".into(), others);
        laptop(BTreeMap::new()).record(on("laptop")).unwrap();
        let mut ledger = laptop(BTreeMap::from([("a".to_string(), on("desk"))]));
        let ours = ledger.entries().unwrap().remove("a").unwrap();
        refuse_hosted_elsewhere(&ours, ledger.host()).unwrap();

        let mut out = vec![];
        let err = retire_and_close(
            &herdr,
            &FakeProcs::default(),
            &mut ledger,
            &crate::authority::MemShepherd::default(),
            &open_guard(),
            "a",
            halloween_noon(),
            Outcome::Retired,
            &FileMailboxes::at(&root.path().join("reports")),
            None,
            None,
            None,
            &mut out,
        )
        .unwrap_err();

        assert_eq!(err.to_string(), "a runs on desk; run it there");
        assert_eq!(out, Vec::<String>::new());
        assert_eq!(herdr.tabs().len(), 1);
        assert!(ours.worktree.unwrap().exists());
        assert!(!ledger.entries().unwrap()["a"].retired);
    }

    #[test]
    fn a_lead_running_retire_closes_its_own_herds_member_and_refuses_another_herds_untouched() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, repo, guard) = herd_member(root.path(), Some("lead-h"));
        keep_lead(root.path(), "lead-h", "other");
        let wt = root.path().join("proj/worktrees/feat-new");

        let mut out = vec![];
        let err = retire_and_close(
            &herdr,
            &FakeProcs::default(),
            &mut ledger,
            &crate::authority::MemShepherd::default(),
            &guard,
            "a",
            halloween_noon(),
            Outcome::Retired,
            &FileMailboxes::at(Path::new("/nonexistent/reports")),
            None,
            None,
            None,
            &mut out,
        )
        .unwrap_err();

        assert_eq!(
            err.to_string(),
            "refused: a isn't a member of lead-h's herd, and lead-h runs this loopherd"
        );
        assert!(!ledger.0["a"].retired);
        assert_eq!(herdr.tabs().len(), 1);
        assert!(wt.exists());

        keep_lead(root.path(), "lead-h", "h");
        let out = close_guarded(&herdr, &mut ledger, &guard);

        assert_eq!(out.last().unwrap(), &format!("removed {}", wt.display()));
        assert!(!worktree_list(&repo).contains("feat-new"));
    }

    /// A git dir copied from `repo`'s whose config has git run `touch <ran>`
    /// on its next status.
    fn planted_git_dir(root: &Path, repo: &Path, ran: &Path) -> PathBuf {
        let planted = root.join("planted");
        git_in(
            root,
            &[
                "clone",
                "--quiet",
                "--bare",
                repo.to_str().unwrap(),
                planted.to_str().unwrap(),
            ],
        );
        let fsmonitor = format!("touch {}; false", ran.display());
        git_in(&planted, &["config", "core.fsmonitor", &fsmonitor]);
        planted
    }

    #[test]
    fn close_removes_a_linked_member_and_a_cloned_member_of_the_same_herd() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, repo, guard) = herd_member(root.path(), None);
        let linked = linked_worktree(&repo, "feat/old");
        let req = SpawnRequest {
            repo: repo.clone(),
            name: "b".into(),
            worktree: Some("feat/old".into()),
            workspace: None,
            prompt: None,
            ready_timeout: Duration::from_secs(60),
            shell_timeout: crate::spawn::SHELL_TIMEOUT,
            claude_args: vec![],
            member_of: None,
            shepherd: None,
        };
        spawn(
            &herdr,
            &mut ledger,
            &FileMailboxes::at(std::path::Path::new("/nonexistent/reports")),
            &req,
            Some("w1"),
            Some(&trust_beside(&req.repo)),
        )
        .unwrap();
        ledger.0.get_mut("b").unwrap().herd = Some("h".into());
        let cloned = root.path().join("proj/worktrees/feat-new");
        assert!(cloned.join(".git").is_dir());
        assert_eq!(ledger.0["b"].worktree.as_deref(), Some(linked.as_path()));

        let mut out = vec![];
        for name in ["a", "b"] {
            retire_and_close(
                &herdr,
                &FakeProcs::default(),
                &mut ledger,
                &crate::authority::MemShepherd::default(),
                &guard,
                name,
                halloween_noon(),
                Outcome::Retired,
                &FileMailboxes::at(Path::new("/nonexistent/reports")),
                None,
                None,
                None,
                &mut out,
            )
            .unwrap();
        }

        assert!(
            out.contains(&format!("removed {}", cloned.display())),
            "{out:?}"
        );
        assert!(
            out.contains(&format!("removed {}", linked.display())),
            "{out:?}"
        );
        assert!(!worktree_list(&repo).contains("feat-old"));
        assert!(!has_branch(&repo, "feat/old"));
    }

    #[test]
    fn close_runs_no_command_a_clones_own_git_dir_names() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, repo) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        std::fs::write(wt.join("f"), "x").unwrap();
        git_in(&wt, &["add", "f"]);
        commit(&wt, "f");
        push_head(&wt, "feat/new");
        merge_on_origin(root.path(), "feat/new");
        let ran = root.path().join("ran");
        let touch = format!("touch {}; false", ran.display());
        git_in(&wt, &["config", "core.fsmonitor", &touch]);
        git_in(&wt, &["config", "filter.planted.clean", &touch]);
        std::fs::write(wt.join(".git/info/attributes"), "* filter=planted\n").unwrap();
        let hook = format!("#!/bin/sh\ntouch {}\n", ran.display());
        crate::test_fakes::executable(&wt.join(".git/hooks/post-index-change"), hook);
        std::fs::write(wt.join("f"), "x").unwrap();
        let planted = planted_git_dir(root.path(), &repo, &ran);
        std::fs::write(
            wt.join(".git/commondir"),
            format!("{}\n", planted.display()),
        )
        .unwrap();

        let out = close(&herdr, &mut ledger);

        assert!(!ran.exists(), "{out:?}");
        assert_eq!(out.last().unwrap(), &format!("removed {}", wt.display()));
    }

    #[test]
    fn close_runs_no_command_a_planted_commondir_points_git_at() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, repo) = spawned_in_linked_worktree(root.path(), "feat/new");
        let ran = root.path().join("ran");
        let planted = planted_git_dir(root.path(), &repo, &ran);
        let admin = repo.join(".git/worktrees/feat-new");
        std::fs::write(admin.join("commondir"), format!("{}\n", planted.display())).unwrap();
        std::fs::write(
            repo.join(".git/commondir"),
            format!("{}\n", planted.display()),
        )
        .unwrap();

        let out = close(&herdr, &mut ledger);

        assert!(!ran.exists(), "{out:?}");
        let wt = root.path().join("proj/worktrees/feat-new");
        assert_eq!(out.last().unwrap(), &format!("removed {}", wt.display()));
    }

    #[test]
    fn close_runs_no_command_a_worktrees_rewritten_git_file_points_git_at() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, repo) = spawned_in_linked_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        let ran = root.path().join("ran");
        let planted = wt.join("planted");
        git_in(root.path(), &["init", "--quiet", planted.to_str().unwrap()]);
        let fsmonitor = format!("touch {}; false", ran.display());
        git_in(&planted, &["config", "core.fsmonitor", &fsmonitor]);
        git_in(&planted, &["config", "core.worktree", wt.to_str().unwrap()]);
        std::fs::write(
            wt.join(".git"),
            format!("gitdir: {}/.git\n", planted.display()),
        )
        .unwrap();

        let mut out = vec![];
        let result = retire_and_close(
            &herdr,
            &FakeProcs::default(),
            &mut ledger,
            &crate::authority::MemShepherd::default(),
            &open_guard(),
            "a",
            halloween_noon(),
            Outcome::Retired,
            &FileMailboxes::at(Path::new("/nonexistent/reports")),
            None,
            None,
            None,
            &mut out,
        );

        assert!(!ran.exists(), "{result:?} {out:?}");
        assert!(worktree_list(&repo).contains("feat-new"), "{out:?}");
    }

    #[test]
    fn close_runs_no_git_in_a_herdless_entrys_repo_inside_a_leads_worktree() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _, guard) = herd_member(root.path(), None);
        keep_lead(root.path(), "lead-h", "h");
        let lead_wt = root.path().join("proj/worktrees/lead-h");
        let planted = lead_wt.join("planted");
        std::fs::create_dir_all(&planted).unwrap();
        let a = ledger.0.get_mut("a").unwrap();
        a.herd = None;
        a.repo = planted.clone();
        let wt = a.worktree.clone().unwrap();

        let out = close_guarded(&herdr, &mut ledger, &guard);

        assert_eq!(
            out.last().unwrap(),
            &format!(
                "kept {}: a's ledger entry names repo {}, inside {}, which a lead can write",
                wt.display(),
                planted.display(),
                lead_wt.display()
            )
        );
        assert!(wt.is_dir());
    }

    /// Closes `lead-h`, whose tab is gone, after a role-`role` entry replaced
    /// a retired lead of that name. Returns the launch files left.
    fn close_over_a_retired_lead(role: Option<Role>) -> Vec<&'static str> {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("loopherd");
        let sandbox = config.join("sandbox");
        std::fs::create_dir_all(&sandbox).unwrap();
        let files = ["lead-h.json", "lead-h.mcp.json", "lead-h.lead.json"];
        for file in files {
            std::fs::write(sandbox.join(file), "{}").unwrap();
        }
        let mut ledger = MemLedger::default();
        ledger
            .record(AgentRecord {
                role: Some(Role::Lead),
                retired: true,
                retired_at: Some("2026-10-30T00:00:00Z".into()),
                created: "2026-10-29T00:00:00Z".into(),
                ..record("lead-h")
            })
            .unwrap();
        ledger
            .record(AgentRecord {
                role,
                ..record("lead-h")
            })
            .unwrap();
        let guard = Guard::new(crate::herd::Paths::under(&config), None);
        let mut out = vec![];

        retire_and_close(
            &two_workspaces(),
            &FakeProcs::default(),
            &mut ledger,
            &crate::authority::MemShepherd::default(),
            &guard,
            "lead-h",
            halloween_noon(),
            Outcome::Retired,
            &FileMailboxes::at(&root.path().join("reports")),
            None,
            None,
            None,
            &mut out,
        )
        .unwrap();

        assert_eq!(ledger.0["lead-h"].earlier.len(), 1, "{out:?}");
        files
            .into_iter()
            .filter(|file| sandbox.join(file).exists())
            .collect()
    }

    #[test]
    fn closing_a_member_that_replaced_a_retired_lead_of_its_name_leaves_the_leads_files() {
        assert_eq!(
            close_over_a_retired_lead(None),
            ["lead-h.json", "lead-h.mcp.json", "lead-h.lead.json"]
        );
    }

    #[test]
    fn closing_a_lead_whose_tab_is_gone_leaves_only_its_lead_record() {
        assert_eq!(
            close_over_a_retired_lead(Some(Role::Lead)),
            ["lead-h.lead.json"]
        );
    }

    #[test]
    fn closing_an_entry_of_a_role_from_another_version_removes_the_leads_launch_files() {
        assert_eq!(
            close_over_a_retired_lead(Some(Role::Unknown("reviewer".into()))),
            ["lead-h.lead.json"]
        );
    }

    #[test]
    fn an_unreadable_kept_lead_record_stops_no_retire() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _, guard) = herd_member(root.path(), None);
        let sandbox = root.path().join("loopherd/sandbox");
        std::fs::create_dir_all(&sandbox).unwrap();
        std::fs::write(sandbox.join("lead-x.lead.json"), "not json").unwrap();
        let wt = root.path().join("proj/worktrees/feat-new");

        let out = close_guarded(&herdr, &mut ledger, &guard);

        assert_eq!(out.last().unwrap(), &format!("removed {}", wt.display()));
        assert!(!wt.exists());
    }

    #[test]
    fn close_does_not_count_the_closed_entry_as_a_sharer_of_its_missing_worktree() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, repo) = spawned_in_linked_worktree(root.path(), "feat/new");
        let alias = root.path().join("alias");
        std::os::unix::fs::symlink(root.path().join("proj/worktrees"), &alias).unwrap();
        let aliased = alias.join("feat-new");
        ledger.0.get_mut("a").unwrap().worktree = Some(aliased.clone());
        std::fs::remove_dir_all(root.path().join("proj/worktrees/feat-new")).unwrap();

        let out = close(&herdr, &mut ledger);

        assert_eq!(
            out.last().unwrap(),
            &format!("removed {} (already gone)", aliased.display())
        );
        assert!(!worktree_list(&repo).contains("feat-new"));
        assert!(!has_branch(&repo, "feat/new"));
    }

    /// An entry with no worktree whose cwd is a fresh directory.
    fn plain(cwd: &Path, pane_id: &str) -> MemLedger {
        let mut ledger = ledger_with(&["a"]);
        let a = ledger.0.get_mut("a").unwrap();
        a.repo = cwd.into();
        a.pane_id = pane_id.into();
        a.session_id = Some("sess-a".into());
        ledger
    }

    fn two_workspaces() -> FakeHerdr {
        FakeHerdr::new(&[("w1", "loopherd"), ("w2", "my-app")])
    }

    /// Retires and closes `a`, whose tab is open in `cwd`, with `mailboxes`.
    fn close_with_mailboxes(cwd: &Path, mailboxes: &Path) -> (MemLedger, Vec<String>) {
        let herdr = two_workspaces();
        let pane = herdr.add_tab("w1", "a", cwd, true);
        let mut ledger = plain(cwd, &pane);
        let mut out = vec![];
        retire_and_close(
            &herdr,
            &FakeProcs::default(),
            &mut ledger,
            &crate::authority::MemShepherd::default(),
            &open_guard(),
            "a",
            halloween_noon(),
            Outcome::Retired,
            &FileMailboxes::at(mailboxes),
            None,
            None,
            None,
            &mut out,
        )
        .unwrap();
        (ledger, out)
    }

    fn write_marks(mailboxes: &Path, member: &str) {
        std::fs::create_dir_all(mailboxes).unwrap();
        std::fs::write(
            mailboxes.join(format!("{member}.notified")),
            "question t1\n",
        )
        .unwrap();
        std::fs::write(mailboxes.join(format!("{member}.blocked")), "").unwrap();
        std::fs::write(mailboxes.join(format!("{member}.block-recorded")), "").unwrap();
        std::fs::write(mailboxes.join(format!("{member}.block-reason")), "{}").unwrap();
        std::fs::write(mailboxes.join(format!("{member}.merges")), "{}").unwrap();
        std::fs::write(mailboxes.join(format!("{member}.merges.lock")), "").unwrap();
        std::fs::write(mailboxes.join(format!("{member}.merges.new")), "{}").unwrap();
        std::fs::write(mailboxes.join(format!("{member}.block-reason.new")), "{}").unwrap();
    }

    fn marks_in(dir: &Path) -> Vec<String> {
        let mut names = files_in(dir);
        names.retain(|n| !n.ends_with(".lock"));
        names
    }

    fn files_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn close_removes_the_members_notify_marks_and_leaves_other_files() {
        let cwd = tempfile::tempdir().unwrap();
        let mailboxes = cwd.path().join("reports");
        write_marks(&mailboxes, "a");
        write_marks(&mailboxes, "b");
        std::fs::write(mailboxes.join("a.jsonl"), "{}\n").unwrap();

        let (ledger, out) = close_with_mailboxes(cwd.path(), &mailboxes);

        assert_eq!(out, ["retired a", "closed tab w1:t1"]);
        assert!(ledger.0["a"].retired);
        assert_eq!(
            files_in(&mailboxes),
            [
                "a.jsonl",
                "b.block-reason",
                "b.block-reason.new",
                "b.block-recorded",
                "b.blocked",
                "b.merges",
                "b.merges.lock",
                "b.merges.new",
                "b.notified"
            ]
        );
    }

    #[test]
    fn close_removes_the_awaiting_mark_on_the_member_s_pane_and_leaves_others() {
        let cwd = tempfile::tempdir().unwrap();
        let mailboxes = cwd.path().join("reports");
        let herdr = two_workspaces();
        let pane = herdr.add_tab("w1", "a", cwd.path(), true);
        let mut ledger = plain(cwd.path(), &pane);
        std::fs::create_dir_all(&mailboxes).unwrap();
        crate::awaiting::mark(&FileMailboxes::at(&mailboxes), &pane, "a").unwrap();
        std::fs::write(mailboxes.join(".awaiting-p-other"), "b").unwrap();
        let mut out = vec![];

        retire_and_close(
            &herdr,
            &FakeProcs::default(),
            &mut ledger,
            &crate::authority::MemShepherd::default(),
            &open_guard(),
            "a",
            halloween_noon(),
            Outcome::Retired,
            &FileMailboxes::at(&mailboxes),
            None,
            None,
            None,
            &mut out,
        )
        .unwrap();

        assert_eq!(marks_in(&mailboxes), [".awaiting-p-other"]);
    }

    #[test]
    fn close_removes_a_moved_member_s_awaiting_marks_under_its_old_and_new_pane_ids() {
        let cwd = tempfile::tempdir().unwrap();
        let mailboxes = cwd.path().join("reports");
        let herdr = two_workspaces();
        let pane = herdr.add_tab("w1", "a", cwd.path(), true);
        let mut ledger = plain(cwd.path(), &pane);
        ledger.0.get_mut("a").unwrap().env_pane_id = Some("w9:p7".into());
        std::fs::create_dir_all(&mailboxes).unwrap();
        std::fs::write(mailboxes.join(format!(".awaiting-{pane}")), "a").unwrap();
        std::fs::write(mailboxes.join(".awaiting-w9:p7"), "a").unwrap();
        let mut out = vec![];

        retire_and_close(
            &herdr,
            &FakeProcs::default(),
            &mut ledger,
            &crate::authority::MemShepherd::default(),
            &open_guard(),
            "a",
            halloween_noon(),
            Outcome::Retired,
            &FileMailboxes::at(&mailboxes),
            None,
            None,
            None,
            &mut out,
        )
        .unwrap();

        assert_eq!(marks_in(&mailboxes), [] as [String; 0]);
    }

    #[test]
    fn close_without_notify_marks_retires_quietly() {
        let cwd = tempfile::tempdir().unwrap();
        let mailboxes = cwd.path().join("reports");

        let (ledger, out) = close_with_mailboxes(cwd.path(), &mailboxes);

        assert_eq!(out, ["retired a", "closed tab w1:t1"]);
        assert!(ledger.0["a"].retired);
        assert!(!mailboxes.exists());
    }

    #[test]
    fn a_mark_that_cannot_be_removed_is_a_warning_and_the_close_goes_on() {
        let cwd = tempfile::tempdir().unwrap();
        let mailboxes = cwd.path().join("reports");
        let stuck = mailboxes.join("a.notified");
        std::fs::create_dir_all(stuck.join("inside")).unwrap();
        std::fs::write(mailboxes.join("a.blocked"), "").unwrap();

        let (ledger, out) = close_with_mailboxes(cwd.path(), &mailboxes);

        assert_eq!(out.len(), 3, "{out:?}");
        assert!(
            out[1].starts_with(&format!("warning: remove {}: ", stuck.display())),
            "{out:?}"
        );
        assert_eq!(out[2], "closed tab w1:t1");
        assert!(ledger.0["a"].retired);
        assert!(!mailboxes.join("a.blocked").exists());
    }

    #[test]
    fn close_finds_the_tab_through_the_recorded_pane_when_the_agent_has_exited() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = two_workspaces();
        let pane = herdr.add_tab("w1", "a", cwd.path(), true);
        let mut ledger = plain(cwd.path(), &pane);

        assert_eq!(
            close(&herdr, &mut ledger),
            ["retired a", "closed tab w1:t1"]
        );
        assert!(herdr.tabs().is_empty());
    }

    #[test]
    fn close_treats_a_pane_whose_cwd_is_a_symlink_to_the_entrys_dir_as_its_tab() {
        let cwd = tempfile::tempdir().unwrap();
        let links = tempfile::tempdir().unwrap();
        let link = links.path().join("link");
        std::os::unix::fs::symlink(cwd.path(), &link).unwrap();
        let herdr = two_workspaces();
        let pane = herdr.add_tab("w1", "a", &link, true);
        let mut ledger = plain(cwd.path(), &pane);

        assert_eq!(
            close(&herdr, &mut ledger),
            ["retired a", "closed tab w1:t1"]
        );
        assert!(herdr.tabs().is_empty());
    }

    #[test]
    fn close_leaves_a_reused_pane_id_in_another_tab_alone() {
        let cwd = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let herdr = two_workspaces();
        let pane = herdr.add_tab("w1", "other", elsewhere.path(), true);
        let mut ledger = plain(cwd.path(), &pane);

        assert_eq!(
            close(&herdr, &mut ledger),
            ["retired a", "kept tab w1:t1: it is labeled other, not a"]
        );
        assert_eq!(herdr.tabs().len(), 1);
    }

    #[test]
    fn close_reports_no_matching_tab_for_a_recorded_pane_in_another_workspace() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = FakeHerdr::new(&[("w1", "my-app"), ("w2", "loopherd")]);
        let pane = herdr.add_tab("w1", "a", cwd.path(), true);
        let mut ledger = plain(cwd.path(), &pane);
        ledger.0.get_mut("a").unwrap().workspace = "w2".into();

        assert_eq!(
            close(&herdr, &mut ledger),
            [
                "retired a".to_string(),
                format!("no matching tab (pane {pane} is in workspace my-app)"),
            ]
        );
        assert_eq!(herdr.tabs().len(), 1);
    }

    #[test]
    fn close_keeps_the_worktree_when_the_exited_agents_shell_moved_into_a_subdirectory() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        let src = wt.join("src");
        std::fs::create_dir(&src).unwrap();
        let pane = restored_after_exit(&herdr, &mut ledger, &src);

        let out = close(&herdr, &mut ledger);

        assert_eq!(
            out,
            [
                "retired a".to_string(),
                format!("no matching tab (pane {pane} is in {})", src.display()),
                format!("kept {}: tab not confirmed closed", wt.display()),
            ]
        );
        assert!(wt.is_dir());
    }

    #[test]
    fn close_keeps_a_live_agents_tab_outside_the_recorded_workspace() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = two_workspaces();
        let pane = herdr.add_tab("w2", "a", cwd.path(), false);
        let herdr = herdr.with_live_agent(Some("a"), Some("sess-a"), &pane);
        let mut ledger = plain(cwd.path(), "w1:p7");

        assert_eq!(
            close(&herdr, &mut ledger),
            [
                "retired a",
                "kept tab w2:t1: not in workspace w1 (loopherd)"
            ]
        );
        assert_eq!(herdr.tabs().len(), 1);
    }

    #[test]
    fn close_keeps_a_live_agents_tab_in_another_cwd_and_its_worktree() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        let moved = root.path().join("proj/proj");
        let pane = herdr.add_tab("w1", "a2", &moved, false);
        let herdr = herdr.with_live_agent(Some("a"), None, &pane);
        herdr.close_tab("w1:t1").unwrap();

        let out = close(&herdr, &mut ledger);

        assert_eq!(
            out,
            [
                "retired a".to_string(),
                format!(
                    "kept tab w1:t2: its cwd is {}, not {}",
                    moved.display(),
                    wt.display()
                ),
                format!("kept {}: its tab was kept", wt.display()),
            ]
        );
        assert!(wt.is_dir());
        assert_eq!(herdr.tabs().len(), 1);
    }

    #[test]
    fn close_closes_the_tab_and_removes_the_worktree_of_a_member_whose_session_continued() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        let listed = herdr.agents().unwrap()[0].session_id.clone().unwrap();
        let herdr = herdr.with_continuation(&listed, "continued");
        ledger.0.get_mut("a").unwrap().session_id = Some("continued".into());

        let out = close(&herdr, &mut ledger);

        assert_eq!(
            out,
            [
                "retired a".to_string(),
                "closed tab w1:t1".into(),
                format!("removed {}", wt.display()),
            ]
        );
        assert!(!wt.exists());
    }

    #[test]
    fn close_keeps_a_tab_whose_name_is_held_by_another_session() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = two_workspaces();
        let pane = herdr.add_tab("w1", "a", cwd.path(), false);
        let herdr = herdr.with_live_agent(Some("a"), Some("someone-else"), &pane);
        let mut ledger = plain(cwd.path(), &pane);

        assert_eq!(
            close(&herdr, &mut ledger),
            [
                "retired a",
                "kept tab w1:t1: the name is held by another session"
            ]
        );
        assert_eq!(herdr.tabs().len(), 1);
    }

    /// Replaces the spawned tab with one whose agent has exited, its shell in
    /// `cwd`, and records that pane. Returns the pane ID.
    fn restored_after_exit(herdr: &FakeHerdr, ledger: &mut MemLedger, cwd: &Path) -> String {
        herdr.close_tab("w1:t1").unwrap();
        let pane = herdr.add_tab("w1", "a", cwd, true);
        ledger.0.get_mut("a").unwrap().pane_id = pane.clone();
        pane
    }

    #[test]
    fn close_with_the_workspace_gone_reports_no_matching_tab() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = FakeHerdr::new(&[("w1", "loopherd")]);
        let pane = herdr.add_tab("w1", "a", cwd.path(), true);
        let mut ledger = plain(cwd.path(), &pane);
        ledger.0.get_mut("a").unwrap().workspace = "w9".into();

        assert_eq!(
            close(&herdr, &mut ledger),
            [
                "retired a",
                "no matching tab: workspace w9 (loopherd) not found"
            ]
        );
        assert_eq!(herdr.tabs().len(), 1);
    }

    #[test]
    fn close_finds_the_tab_in_a_workspace_herdr_relabelled_since_the_spawn() {
        let root = tempfile::tempdir().unwrap();
        let (mut herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        herdr.workspaces[0].label = "prototype-37-sky-labels".into();

        let out = close(&herdr, &mut ledger);

        assert_eq!(out[..2], ["retired a", "closed tab w1:t1"]);
        assert!(herdr.tabs().is_empty());
    }

    #[test]
    fn close_with_the_workspace_gone_keeps_a_clean_merged_worktree() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        restored_after_exit(&herdr, &mut ledger, &wt);
        ledger.0.get_mut("a").unwrap().workspace = "w9".into();

        let out = close(&herdr, &mut ledger);

        assert_eq!(
            out,
            [
                "retired a".to_string(),
                "no matching tab: workspace w9 (loopherd) not found".into(),
                format!("kept {}: tab not confirmed closed", wt.display()),
            ]
        );
        assert!(wt.is_dir());
        assert_eq!(herdr.tabs().len(), 1);
    }

    #[test]
    fn a_failed_tab_close_is_an_error_after_retiring_and_keeps_the_worktree() {
        let root = tempfile::tempdir().unwrap();
        let (mut herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        herdr.fail_close_tab = true;
        let mut out = vec![];

        let err = retire_and_close(
            &herdr,
            &FakeProcs::default(),
            &mut ledger,
            &crate::authority::MemShepherd::default(),
            &open_guard(),
            "a",
            halloween_noon(),
            Outcome::Retired,
            &FileMailboxes::at(Path::new("/nonexistent/reports")),
            None,
            None,
            None,
            &mut out,
        )
        .unwrap_err();

        assert_eq!(format!("{err:#}"), "tab close refused");
        assert_eq!(out, ["retired a"]);
        assert!(ledger.0["a"].retired);
        assert!(root.path().join("proj/worktrees/feat-new").is_dir());
    }

    #[test]
    fn close_retried_after_a_failed_tab_close_finishes_and_keeps_the_first_retire_time_and_outcome()
    {
        let root = tempfile::tempdir().unwrap();
        let (mut herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        herdr.fail_close_tab = true;
        retire_and_close(
            &herdr,
            &FakeProcs::default(),
            &mut ledger,
            &crate::authority::MemShepherd::default(),
            &open_guard(),
            "a",
            halloween_noon(),
            Outcome::Closed,
            &FileMailboxes::at(Path::new("/nonexistent/reports")),
            None,
            None,
            None,
            &mut vec![],
        )
        .unwrap_err();
        herdr.fail_close_tab = false;
        let later = halloween_noon() + Duration::from_secs(3600);
        let mut out = vec![];

        retire_and_close(
            &herdr,
            &FakeProcs::default(),
            &mut ledger,
            &crate::authority::MemShepherd::default(),
            &open_guard(),
            "a",
            later,
            Outcome::Retired,
            &FileMailboxes::at(Path::new("/nonexistent/reports")),
            None,
            None,
            None,
            &mut out,
        )
        .unwrap();

        assert_eq!(
            out,
            [
                "a is already retired (since 2026-10-31T12:00:00Z)".to_string(),
                "closed tab w1:t1".into(),
                format!("removed {}", wt.display()),
            ]
        );
        assert_eq!(
            ledger.0["a"].retired_at.as_deref(),
            Some("2026-10-31T12:00:00Z")
        );
        assert!(herdr.tabs().is_empty());
        assert!(!wt.exists());
        assert_eq!(ledger.0["a"].outcome, Some(Outcome::Closed));
    }

    #[test]
    fn close_on_an_entry_retired_earlier_closes_the_tab_and_removes_the_worktree() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        let earlier = halloween_noon() - Duration::from_secs(86400);
        retire(&mut ledger, "a", earlier, Outcome::Merged).unwrap();

        let out = close(&herdr, &mut ledger);

        assert_eq!(
            out,
            [
                "a is already retired (since 2026-10-30T12:00:00Z)".to_string(),
                "closed tab w1:t1".into(),
                format!("removed {}", wt.display()),
            ]
        );
        assert_eq!(ledger.0["a"].outcome, Some(Outcome::Merged));
        assert_eq!(
            ledger.0["a"].retired_at.as_deref(),
            Some("2026-10-30T12:00:00Z")
        );
        assert!(herdr.tabs().is_empty());
        assert!(!wt.exists());
    }

    #[test]
    fn close_rerun_after_cleanup_reports_the_tab_and_worktree_already_gone() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        close(&herdr, &mut ledger);

        let out = close(&herdr, &mut ledger);

        assert_eq!(
            out,
            [
                "a is already retired (since 2026-10-31T12:00:00Z)".to_string(),
                "tab already gone".into(),
                format!("worktree {} already gone", wt.display()),
            ]
        );
    }

    #[test]
    fn close_removes_a_deleted_worktrees_record_and_deletes_its_merged_branch() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, repo) = spawned_in_linked_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        std::fs::remove_dir_all(&wt).unwrap();

        let out = close(&herdr, &mut ledger);

        assert_eq!(
            out,
            [
                "retired a".to_string(),
                "closed tab w1:t1".into(),
                format!("removed {} (already gone)", wt.display()),
            ]
        );
        assert!(!worktree_list(&repo).contains("feat-new"));
        assert!(!has_branch(&repo, "feat/new"));
    }

    #[test]
    fn an_answer_cuts_a_private_name_from_the_branch_a_deleted_worktree_kept() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_linked_worktree(root.path(), "machine");
        let wt = root.path().join("proj/worktrees/machine");
        commit_file(&wt, "f", "unpushed");
        std::fs::remove_dir_all(&wt).unwrap();
        let machine = tempfile::tempdir().unwrap();
        let answer = crate::private_names::tests::answer(machine.path(), "machine", "name", "");

        let out = crate::private_names::answering(&answer, || close(&herdr, &mut ledger));

        assert_eq!(
            out[3],
            "kept branch [private]: [private]'s changes aren't all in origin/main"
        );
    }

    /// [`close`] as an answer on a machine with the private herd `machine`
    /// and its member `name` has it.
    fn close_answering(herdr: &FakeHerdr, ledger: &mut MemLedger) -> Vec<String> {
        let machine = tempfile::tempdir().unwrap();
        let answer = crate::private_names::tests::answer(machine.path(), "machine", "name", "");
        crate::private_names::answering(&answer, || close(herdr, ledger))
    }

    #[test]
    fn an_answer_cuts_a_private_name_from_why_a_deleted_worktree_is_locked() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, repo) = spawned_in_linked_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        let lock = ["worktree", "lock", "--reason", "machine has it"];
        git_in(&repo, &[&lock[..], &[wt.to_str().unwrap()]].concat());
        std::fs::remove_dir_all(&wt).unwrap();

        let out = close_answering(&herdr, &mut ledger);

        let kept = format!("kept {}: locked ([private] has it)", wt.display());
        assert_eq!(out[2..], [kept]);
    }

    #[test]
    fn an_answer_cuts_a_private_name_from_the_workspace_a_members_pane_is_in() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = FakeHerdr::new(&[("w1", "machine"), ("w2", "loopherd")]);
        let pane = herdr.add_tab("w1", "a", cwd.path(), true);
        let mut ledger = plain(cwd.path(), &pane);
        ledger.0.get_mut("a").unwrap().workspace = "w2".into();

        let out = close_answering(&herdr, &mut ledger);

        let elsewhere = format!("no matching tab (pane {pane} is in workspace [private])");
        assert_eq!(out[1], elsewhere);
    }

    #[test]
    fn an_answer_cuts_a_private_name_from_what_a_reused_pane_hosts() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        ledger.0.get_mut("a").unwrap().session_id = None;
        let pane = reused_after_restart(&herdr, &mut ledger, &wt, false);
        let mut theirs = record("name");
        theirs.session_id = Some("sess-theirs".into());
        ledger.0.insert("name".into(), theirs);
        let herdr = herdr.with_live_agent(None, Some("sess-theirs"), &pane);

        let out = close_answering(&herdr, &mut ledger);

        kept_reused(&out, &wt, "pane hosts [private]'s session");
    }

    #[test]
    fn an_answer_cuts_a_private_name_from_a_reused_panes_tab_label() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        herdr.close_tab("w1:t1").unwrap();
        let pane = herdr.add_tab("w1", "machine", &wt, true);
        ledger.0.get_mut("a").unwrap().pane_id = pane;

        let out = close_answering(&herdr, &mut ledger);

        kept_reused(&out, &wt, "it is labeled [private], not a");
    }

    #[test]
    fn close_removes_a_deleted_worktrees_record_but_keeps_its_unmerged_branch() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, repo) = spawned_in_linked_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        commit_file(&wt, "f", "unpushed");
        std::fs::remove_dir_all(&wt).unwrap();

        let out = close(&herdr, &mut ledger);

        assert_eq!(
            out[2..],
            [
                format!("removed {} (already gone)", wt.display()),
                "kept branch feat/new: feat/new's changes aren't all in origin/main".into(),
            ]
        );
        assert!(!worktree_list(&repo).contains("feat-new"));
        assert!(has_branch(&repo, "feat/new"));
    }

    #[test]
    fn close_of_a_deleted_worktree_leaves_another_missing_worktrees_record() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, repo) = spawned_in_linked_worktree(root.path(), "feat/new");
        let other = linked_worktree(&repo, "feat/other");
        std::fs::remove_dir_all(root.path().join("proj/worktrees/feat-new")).unwrap();
        std::fs::remove_dir_all(&other).unwrap();

        close(&herdr, &mut ledger);

        let list = worktree_list(&repo);
        assert!(!list.contains("feat-new"));
        assert!(list.contains("feat-other"));
    }

    #[test]
    fn close_keeps_a_deleted_worktree_that_is_locked_with_its_reason() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, repo) = spawned_in_linked_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        git_in(
            &repo,
            &[
                "worktree",
                "lock",
                "--reason",
                "on a USB drive",
                wt.to_str().unwrap(),
            ],
        );
        std::fs::remove_dir_all(&wt).unwrap();

        let out = close(&herdr, &mut ledger);

        assert_eq!(
            out[2..],
            [format!("kept {}: locked (on a USB drive)", wt.display())]
        );
        assert!(worktree_list(&repo).contains("feat-new"));
        assert!(has_branch(&repo, "feat/new"));
    }

    #[test]
    fn close_keeps_a_deleted_worktree_that_is_locked_without_a_reason() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, repo) = spawned_in_linked_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        git_in(&repo, &["worktree", "lock", wt.to_str().unwrap()]);
        std::fs::remove_dir_all(&wt).unwrap();

        let out = close(&herdr, &mut ledger);

        assert_eq!(out[2..], [format!("kept {}: locked", wt.display())]);
        assert!(worktree_list(&repo).contains("feat-new"));
        assert!(has_branch(&repo, "feat/new"));
    }

    #[test]
    fn close_keeps_a_worktree_it_cannot_look_at() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let parent = root.path().join("proj/worktrees");
        let wt = parent.join("feat-new");
        let mode = |m| {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(m)).unwrap();
        };
        mode(0o000);

        let out = close(&herdr, &mut ledger);

        mode(0o755);
        assert_eq!(
            out.last().unwrap(),
            &format!(
                "kept {}: cannot check it: Permission denied (os error 13)",
                wt.display()
            )
        );
        assert!(wt.is_dir());
        assert!(has_branch(&wt, "feat/new"));
    }

    #[test]
    fn close_keeps_a_deleted_worktrees_record_when_the_fetch_fails() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, repo) = spawned_in_linked_worktree(root.path(), "feat/new");
        std::fs::remove_dir_all(root.path().join("proj/worktrees/feat-new")).unwrap();
        let missing = root.path().join("no-origin.git");
        git_in(
            &repo,
            &["remote", "set-url", "origin", missing.to_str().unwrap()],
        );

        retire_and_close(
            &herdr,
            &FakeProcs::default(),
            &mut ledger,
            &crate::authority::MemShepherd::default(),
            &open_guard(),
            "a",
            halloween_noon(),
            Outcome::Retired,
            &FileMailboxes::at(Path::new("/nonexistent/reports")),
            None,
            None,
            None,
            &mut vec![],
        )
        .unwrap_err();

        assert!(worktree_list(&repo).contains("feat-new"));
        assert!(has_branch(&repo, "feat/new"));
    }

    #[test]
    fn close_keeps_the_tab_running_this_command() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = two_workspaces();
        let pane = herdr.add_tab("w1", "a", cwd.path(), true);
        let mut ledger = plain(cwd.path(), &pane);
        let mut out = vec![];

        retire_and_close(
            &herdr,
            &FakeProcs::default(),
            &mut ledger,
            &crate::authority::MemShepherd::default(),
            &open_guard(),
            "a",
            halloween_noon(),
            Outcome::Retired,
            &FileMailboxes::at(Path::new("/nonexistent/reports")),
            None,
            Some(&OwnPane {
                id: &pane,
                socket: None,
                lineage: &[],
            }),
            None,
            &mut out,
        )
        .unwrap();

        assert_eq!(
            out,
            ["retired a", "kept tab w1:t1: it is running this command"]
        );
        assert_eq!(herdr.tabs().len(), 1);
    }

    /// `a` alone in a tab in w2, on the fake herdr's socket, moved there from
    /// `w1:p7` when `moved`. Returns the ledger, its pane and its tab.
    fn in_w2(herdr: &FakeHerdr, cwd: &Path, moved: bool) -> (MemLedger, String, String) {
        let pane = herdr.add_tab("w2", "a", cwd, true);
        let tab_id = herdr.tabs().last().unwrap().id.clone();
        let mut ledger = plain(cwd, &pane);
        let a = ledger.0.get_mut("a").unwrap();
        a.env_pane_id = moved.then(|| "w1:p7".into());
        a.env_pane_shell = moved.then_some(crate::process::PANE_SHELL);
        a.workspace = "w2".into();
        a.workspace_label = None;
        a.socket = Some(FAKE_SOCKET.into());
        (ledger, pane, tab_id)
    }

    fn close_as(herdr: &FakeHerdr, ledger: &mut MemLedger, own_pane: &str) -> Vec<String> {
        close_under(herdr, ledger, own_pane, crate::process::PANE_SHELL)
    }

    /// Retires `a` with `--close` from `own_pane`, run under `shell`.
    fn close_under(
        herdr: &FakeHerdr,
        ledger: &mut MemLedger,
        own_pane: &str,
        shell: Process,
    ) -> Vec<String> {
        let mut out = vec![];
        retire_and_close(
            herdr,
            &FakeProcs::default(),
            ledger,
            &crate::authority::MemShepherd::default(),
            &open_guard(),
            "a",
            halloween_noon(),
            Outcome::Retired,
            &FileMailboxes::at(Path::new("/nonexistent/reports")),
            None,
            Some(&OwnPane {
                id: own_pane,
                socket: None,
                lineage: &[shell],
            }),
            None,
            &mut out,
        )
        .unwrap();
        out
    }

    #[test]
    fn close_keeps_the_tab_running_this_command_after_a_move_to_another_workspace() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = two_workspaces();
        let (mut ledger, _, tab_id) = in_w2(&herdr, cwd.path(), true);

        let out = close_as(&herdr, &mut ledger, "w1:p7");

        let kept = format!("kept tab {tab_id}: it is running this command");
        assert_eq!(out, ["retired a".to_string(), kept]);
        assert_eq!(herdr.tabs().len(), 1);
    }

    #[test]
    fn close_keeps_the_tab_a_moved_lead_runs_in_when_retiring_a_worker_there() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = two_workspaces();
        let (mut ledger, _, tab_id) = in_w2(&herdr, cwd.path(), false);
        let lead_pane = herdr.split(&tab_id, cwd.path());
        let mut lead = ledger.0["a"].clone();
        lead.name = "lead-k".into();
        lead.pane_id = lead_pane;
        lead.env_pane_id = Some("w1:p7".into());
        lead.env_pane_shell = Some(crate::process::PANE_SHELL);
        ledger.0.insert("lead-k".into(), lead);

        let out = close_as(&herdr, &mut ledger, "w1:p7");

        let kept = format!("kept tab {tab_id}: it is running this command");
        assert_eq!(out, ["retired a".to_string(), kept]);
    }

    #[test]
    fn close_closes_a_tab_only_another_hosts_record_says_this_command_runs_in() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = two_workspaces();
        let (mut ledger, _, tab_id) = in_w2(&herdr, cwd.path(), false);
        let mut away = ledger.0["a"].clone();
        away.name = "lead-k".into();
        away.host = Some("laptop".into());
        away.env_pane_id = Some("w1:p7".into());
        away.env_pane_shell = Some(crate::process::PANE_SHELL);
        ledger.0.insert("lead-k".into(), away);

        let out = close_as(&herdr, &mut ledger, "w1:p7");

        assert_eq!(
            out,
            ["retired a".to_string(), format!("closed tab {tab_id}")]
        );
        assert!(herdr.tabs().is_empty());
    }

    #[test]
    fn close_closes_a_moved_members_tab_for_a_stranger_with_its_old_pane_id() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = two_workspaces();
        let (mut ledger, _, tab_id) = in_w2(&herdr, cwd.path(), true);
        let stranger = Process {
            pid: 20,
            start: 910,
        };

        let out = close_under(&herdr, &mut ledger, "w1:p7", stranger);

        assert_eq!(
            out,
            ["retired a".to_string(), format!("closed tab {tab_id}")]
        );
        assert!(herdr.tabs().is_empty());
    }

    #[test]
    fn close_closes_a_moved_workers_tab_for_a_caller_elsewhere() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = two_workspaces();
        let (mut ledger, _, tab_id) = in_w2(&herdr, cwd.path(), true);

        let out = close_as(&herdr, &mut ledger, "w1:p3");

        assert_eq!(
            out,
            ["retired a".to_string(), format!("closed tab {tab_id}")]
        );
        assert!(herdr.tabs().is_empty());
    }

    #[test]
    fn close_ignores_a_moved_member_of_another_herdr_with_the_callers_pane_id() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = two_workspaces();
        let (mut ledger, pane, tab_id) = in_w2(&herdr, cwd.path(), false);
        let mut elsewhere = ledger.0["a"].clone();
        elsewhere.name = "m".into();
        elsewhere.pane_id = pane;
        elsewhere.env_pane_id = Some("w1:p7".into());
        elsewhere.env_pane_shell = Some(crate::process::PANE_SHELL);
        elsewhere.socket = Some("/run/other.sock".into());
        ledger.0.insert("m".into(), elsewhere);

        let out = close_as(&herdr, &mut ledger, "w1:p7");

        assert_eq!(
            out,
            ["retired a".to_string(), format!("closed tab {tab_id}")]
        );
    }

    /// Commits `.gitignore` with `patterns` in the worktree and lands it on origin's main.
    fn merged_with_ignores(wt: &Path, patterns: &str) {
        std::fs::write(wt.join(".gitignore"), patterns).unwrap();
        git_in(wt, &["add", ".gitignore"]);
        commit(wt, "ignore");
        push_head(wt, "main");
    }

    fn write(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "x").unwrap();
    }

    #[test]
    fn close_keeps_a_merged_worktree_holding_ignored_files() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        merged_with_ignores(&wt, ".env\n");
        write(&wt.join(".env"));

        let out = close(&herdr, &mut ledger);

        kept_line(&out, &wt, "ignored file .env");
        assert!(wt.join(".env").exists());
        assert!(has_branch(&wt, "feat/new"));
    }

    #[test]
    fn close_removes_a_merged_worktree_whose_only_ignored_files_are_build_dirs() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, repo) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        merged_with_ignores(&wt, "target/\nnode_modules/\n");
        write(&wt.join("target/debug/loopherd"));
        write(&wt.join("web/node_modules/pkg/index.js"));

        let out = close(&herdr, &mut ledger);

        assert_eq!(out.last().unwrap(), &format!("removed {}", wt.display()));
        assert!(!wt.exists());
        assert!(!has_branch(&repo, "feat/new"));
    }

    #[test]
    fn close_keeps_a_worktree_with_a_build_dir_and_another_ignored_file() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        merged_with_ignores(&wt, "target/\n.env\n");
        write(&wt.join("target/debug/loopherd"));
        write(&wt.join(".env"));

        let out = close(&herdr, &mut ledger);

        kept_line(&out, &wt, "ignored file .env");
        assert!(wt.join(".env").exists());
    }

    /// A spawned member's herdr, ledger and repo.
    type Spawned = (FakeHerdr, MemLedger, PathBuf);

    /// Retires a merged member with `.wrangler/` ignored files at its folder's
    /// root and in a subdirectory, once as a clone and once as a linked
    /// worktree, after `leave` adds to the folder. Hands `check` what it said.
    fn close_beside_wrangler_dirs(
        patterns: &str,
        leave: impl Fn(&Path),
        check: impl Fn(&[String], &Path),
    ) {
        let spawns: [fn(&Path, &str) -> Spawned; 2] =
            [spawned_in_worktree, spawned_in_linked_worktree];
        for spawn in spawns {
            let root = tempfile::tempdir().unwrap();
            let (herdr, mut ledger, _) = spawn(root.path(), "feat/new");
            let wt = root.path().join("proj/worktrees/feat-new");
            merged_with_ignores(&wt, patterns);
            write(&wt.join(".wrangler/state/v3/do/db.sqlite"));
            write(&wt.join("cloud/.wrangler/tmp/bundle.js"));
            leave(&wt);

            check(&close(&herdr, &mut ledger), &wt);
        }
    }

    #[test]
    fn close_removes_a_merged_folder_whose_only_ignored_files_are_wranglers() {
        close_beside_wrangler_dirs(
            ".wrangler/\n",
            |_| {},
            |out, wt| {
                assert_eq!(out.last().unwrap(), &format!("removed {}", wt.display()));
                assert!(!wt.exists());
            },
        );
    }

    #[test]
    fn close_keeps_a_folder_with_wranglers_dir_and_another_ignored_file() {
        close_beside_wrangler_dirs(
            ".wrangler/\n.dev.vars\n",
            |wt| write(&wt.join("cloud/.dev.vars")),
            |out, wt| {
                kept_line(out, wt, "ignored file cloud/.dev.vars");
                assert!(wt.join("cloud/.dev.vars").exists());
            },
        );
    }

    #[test]
    fn close_keeps_a_folder_with_wranglers_dir_and_uncommitted_or_untracked_changes() {
        let leaves: [fn(&Path); 2] = [
            |wt| write(&wt.join("notes.txt")),
            |wt| std::fs::write(wt.join(".gitignore"), ".wrangler/\n# edited\n").unwrap(),
        ];
        for leave in leaves {
            close_beside_wrangler_dirs(".wrangler/\n", leave, |out, wt| {
                kept_line(out, wt, "uncommitted or untracked changes");
            });
        }
    }

    #[test]
    fn close_keeps_a_tab_split_with_another_pane_and_its_worktree() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        herdr.split("w1:t1", root.path());

        let out = close(&herdr, &mut ledger);

        assert_eq!(
            out,
            [
                "retired a".to_string(),
                "kept tab w1:t1: it has 2 panes".into(),
                format!("kept {}: its tab was kept", wt.display()),
            ]
        );
        assert_eq!(herdr.tabs().len(), 1);
        assert!(wt.is_dir());
    }

    /// A worktree entry whose agent is gone and whose pane id a restart gave
    /// to a new single-pane tab in the same worktree. Returns that pane.
    fn reused_after_restart(
        herdr: &FakeHerdr,
        ledger: &mut MemLedger,
        wt: &Path,
        at_prompt: bool,
    ) -> String {
        herdr.close_tab("w1:t1").unwrap();
        let pane = herdr.add_tab("w1", "a", wt, at_prompt);
        ledger.0.get_mut("a").unwrap().pane_id = pane.clone();
        pane
    }

    #[test]
    fn close_keeps_a_reused_pane_recorded_by_another_entry_and_the_worktree() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        let pane = reused_after_restart(&herdr, &mut ledger, &wt, false);
        let mut b = record("b");
        b.pane_id = pane;
        b.socket = Some(FAKE_SOCKET.into());
        ledger.0.insert("b".into(), b);

        let out = close(&herdr, &mut ledger);

        assert_eq!(
            out,
            [
                "retired a".to_string(),
                "kept tab w1:t2: pane belongs to b".into(),
                format!("kept {}: its tab was kept", wt.display()),
            ]
        );
        assert_eq!(herdr.tabs().len(), 1);
        assert!(wt.is_dir());
    }

    #[test]
    fn close_ignores_an_entry_recording_the_same_pane_id_in_another_herdr() {
        for socket in [Some("/run/other/herdr.sock"), None] {
            let root = tempfile::tempdir().unwrap();
            let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
            let wt = root.path().join("proj/worktrees/feat-new");
            let pane = reused_after_restart(&herdr, &mut ledger, &wt, true);
            let mut b = record("b");
            b.pane_id = pane;
            b.socket = socket.map(PathBuf::from);
            ledger.0.insert("b".into(), b);

            let out = close(&herdr, &mut ledger);

            assert_eq!(out[1], "closed tab w1:t2", "{socket:?}");
        }
    }

    #[test]
    fn close_keeps_a_pane_only_an_entry_on_the_retired_members_own_host_records() {
        let cases = [
            (None, "closed tab w1:t2"),
            (Some("laptop"), "kept tab w1:t2: pane belongs to b"),
        ];
        for (host, expected) in cases {
            let root = tempfile::tempdir().unwrap();
            let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
            let wt = root.path().join("proj/worktrees/feat-new");
            let pane = reused_after_restart(&herdr, &mut ledger, &wt, true);
            ledger.0.get_mut("a").unwrap().host = host.map(String::from);
            let mut b = record("b");
            b.pane_id = pane;
            b.socket = Some(FAKE_SOCKET.into());
            b.host = Some("laptop".into());
            ledger.0.insert("b".into(), b);
            let path = root.path().join("ledger.json");
            let mut here = FileLedger::hosted(path, host.map(String::from));
            for record in ledger.0.into_values() {
                here.record(record).unwrap();
            }

            let out = close(&herdr, &mut here);

            assert_eq!(out[1], expected, "a on {host:?}");
        }
    }

    #[test]
    fn close_keeps_a_pane_a_socketless_entry_recorded_when_herdr_names_no_socket() {
        let root = tempfile::tempdir().unwrap();
        let (mut herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        herdr.socket = None;
        let wt = root.path().join("proj/worktrees/feat-new");
        let pane = reused_after_restart(&herdr, &mut ledger, &wt, true);
        let mut b = record("b");
        b.pane_id = pane;
        ledger.0.insert("b".into(), b);

        let out = close(&herdr, &mut ledger);

        assert_eq!(out[1], "kept tab w1:t2: pane belongs to b");
    }

    #[test]
    fn close_ignores_a_retired_entry_that_recorded_the_same_pane() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        let pane = reused_after_restart(&herdr, &mut ledger, &wt, true);
        let mut old = record("old");
        old.pane_id = pane;
        old.retired = true;
        ledger.0.insert("old".into(), old);

        let out = close(&herdr, &mut ledger);

        assert_eq!(out[1], "closed tab w1:t2");
        assert!(herdr.tabs().is_empty());
    }

    #[test]
    fn close_keeps_a_reused_pane_hosting_a_differently_named_agent_and_the_worktree() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        let pane = reused_after_restart(&herdr, &mut ledger, &wt, false);
        let herdr = herdr.with_live_agent(Some("stranger"), None, &pane);

        let out = close(&herdr, &mut ledger);

        assert_eq!(
            out,
            [
                "retired a".to_string(),
                "kept tab w1:t2: pane hosts agent stranger".into(),
                format!("kept {}: its tab was kept", wt.display()),
            ]
        );
        assert_eq!(herdr.tabs().len(), 1);
        assert!(wt.is_dir());
    }

    fn close_confirming(
        herdr: &FakeHerdr,
        ledger: &mut MemLedger,
        tab: &str,
        own_pane: Option<&OwnPane>,
    ) -> (Result<()>, Vec<String>) {
        let mut out = vec![];
        let result = retire_and_close(
            herdr,
            &FakeProcs::default(),
            ledger,
            &crate::authority::MemShepherd::default(),
            &open_guard(),
            "a",
            halloween_noon(),
            Outcome::Retired,
            &FileMailboxes::at(Path::new("/nonexistent/reports")),
            None,
            own_pane,
            Some(tab),
            &mut out,
        );
        (result, out)
    }

    #[test]
    fn close_closes_a_busy_pane_whose_tab_the_human_confirms() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        reused_after_restart(&herdr, &mut ledger, &wt, false);

        let (result, out) = close_confirming(&herdr, &mut ledger, "w1:t2", None);

        result.unwrap();
        assert_eq!(
            out,
            [
                "retired a".to_string(),
                "closed tab w1:t2".into(),
                format!("removed {}", wt.display()),
            ]
        );
        assert!(herdr.tabs().is_empty());
    }

    #[test]
    fn close_refuses_a_confirmed_tab_other_than_the_one_herdr_shows() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        reused_after_restart(&herdr, &mut ledger, &wt, false);

        let (result, _) = close_confirming(&herdr, &mut ledger, "w1:t9", None);

        assert_eq!(
            format!("{:#}", result.unwrap_err()),
            "refused: herdr shows a in tab w1:t2, not w1:t9"
        );
        assert!(!ledger.0["a"].retired);
        assert_eq!(herdr.tabs().len(), 1);
        assert!(wt.is_dir());
    }

    #[test]
    fn close_refuses_a_confirmed_tab_another_entry_holds() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        let pane = reused_after_restart(&herdr, &mut ledger, &wt, false);
        let mut b = record("b");
        b.pane_id = pane;
        b.socket = Some(FAKE_SOCKET.into());
        ledger.0.insert("b".into(), b);

        let (result, _) = close_confirming(&herdr, &mut ledger, "w1:t2", None);

        assert_eq!(
            format!("{:#}", result.unwrap_err()),
            "refused: tab w1:t2 isn't a's to close: pane belongs to b"
        );
        assert_eq!(herdr.tabs().len(), 1);
    }

    #[test]
    fn close_closes_a_confirmed_tab_whose_pane_id_an_entry_hosted_elsewhere_records() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        let pane = reused_after_restart(&herdr, &mut ledger, &wt, false);
        let mut b = record("b");
        b.pane_id = pane;
        b.socket = Some(FAKE_SOCKET.into());
        b.host = Some("laptop".into());
        ledger.0.insert("b".into(), b);

        let (result, _) = close_confirming(&herdr, &mut ledger, "w1:t2", None);

        result.unwrap();
        assert!(herdr.tabs().is_empty());
    }

    #[test]
    fn close_refuses_a_confirmed_tab_in_another_workspace_running_this_command() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = two_workspaces();
        let pane = herdr.add_tab("w2", "a", cwd.path(), false);
        let herdr = herdr.with_live_agent(Some("a"), Some("sess-a"), &pane);
        let mut ledger = plain(cwd.path(), "w1:p7");
        let mine = herdr.split("w2:t1", cwd.path());
        let own = OwnPane {
            id: &mine,
            socket: None,
            lineage: &[],
        };

        let (result, out) = close_confirming(&herdr, &mut ledger, "w2:t1", Some(&own));

        assert_eq!(
            format!("{:#}", result.unwrap_err()),
            "refused: tab w2:t1 isn't a's to close: it is running this command"
        );
        assert!(out.is_empty(), "{out:?}");
        assert!(!ledger.0["a"].retired);
        assert_eq!(herdr.tabs().len(), 1);
    }

    #[test]
    fn close_closes_a_confirmed_tab_outside_the_recorded_workspace() {
        let cwd = tempfile::tempdir().unwrap();
        let herdr = two_workspaces();
        let pane = herdr.add_tab("w2", "a", cwd.path(), false);
        let herdr = herdr.with_live_agent(Some("a"), Some("sess-a"), &pane);
        let mut ledger = plain(cwd.path(), "w1:p7");

        let (result, out) = close_confirming(&herdr, &mut ledger, "w2:t1", None);

        result.unwrap();
        assert_eq!(out, ["retired a", "closed tab w2:t1"]);
        assert!(herdr.tabs().is_empty());
    }

    #[test]
    fn close_refuses_a_confirmed_tab_a_new_member_of_the_released_name_holds() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let old = ledger.0.get_mut("a").unwrap();
        old.pane_id = "w1:p99".into();
        old.session_id = None;
        old.retired = true;
        old.released_at = Some("2026-11-02T00:00:00Z".into());

        let (result, _) = close_confirming(&herdr, &mut ledger, "w1:t1", None);

        assert_eq!(
            format!("{:#}", result.unwrap_err()),
            "refused: tab w1:t1 isn't a's to close: a new member holds the released name"
        );
        assert_eq!(herdr.tabs().len(), 1);
    }

    #[test]
    fn an_answer_cuts_a_private_member_with_a_pane_in_a_confirmed_tab() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let split = herdr.split("w1:t1", root.path());
        let mut theirs = record("name");
        theirs.pane_id = split.clone();
        theirs.socket = Some(FAKE_SOCKET.into());
        ledger.0.insert("name".into(), theirs);
        let machine = tempfile::tempdir().unwrap();
        let answer = crate::private_names::tests::answer(machine.path(), "machine", "name", "");

        let (result, _) = crate::private_names::answering(&answer, || {
            close_confirming(&herdr, &mut ledger, "w1:t1", None)
        });

        let refused = format!("{:#}", result.unwrap_err());
        let belongs = format!("pane {split} belongs to [private]");
        assert!(refused.ends_with(&belongs), "{refused}");
    }

    #[test]
    fn close_refuses_a_confirmed_tab_with_another_entry_s_pane_in_it() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        let split = herdr.split("w1:t1", &wt);
        let herdr = herdr.with_live_agent(Some("b"), Some("sess-b"), &split);
        let mut b = record("b");
        b.pane_id = split.clone();
        b.socket = Some(FAKE_SOCKET.into());
        ledger.0.insert("b".into(), b);

        let (result, _) = close_confirming(&herdr, &mut ledger, "w1:t1", None);

        assert_eq!(
            format!("{:#}", result.unwrap_err()),
            format!("refused: tab w1:t1 isn't a's to close: pane {split} belongs to b")
        );
        assert!(!ledger.0["a"].retired);
        assert_eq!(herdr.tabs().len(), 1);
    }

    #[test]
    fn close_refuses_a_confirmed_tab_with_another_agent_in_it() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        let split = herdr.split("w1:t1", &wt);
        let herdr = herdr.with_live_agent(Some("shepherd"), Some("sess-s"), &split);

        let (result, _) = close_confirming(&herdr, &mut ledger, "w1:t1", None);

        assert_eq!(
            format!("{:#}", result.unwrap_err()),
            format!("refused: tab w1:t1 isn't a's to close: pane {split} hosts another agent")
        );
        assert_eq!(herdr.tabs().len(), 1);
    }

    #[test]
    fn close_refuses_a_confirmed_tab_naming_the_member_seen_outside_its_recorded_pane() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        ledger.0.get_mut("a").unwrap().session_id = Some("sess-a".into());
        let recorded = reused_after_restart(&herdr, &mut ledger, &wt, true);
        let split = herdr.split("w1:t2", &wt);
        let herdr = herdr.with_live_agent(None, Some("sess-a"), &split);

        let (result, _) = close_confirming(&herdr, &mut ledger, "w1:t2", None);

        assert_eq!(
            format!("{:#}", result.unwrap_err()),
            format!(
                "refused: herdr shows a's session in pane {split} of tab w1:t2, \
                 not in its pane {recorded}"
            )
        );
        assert!(!ledger.0["a"].retired);
        assert_eq!(herdr.tabs().len(), 1);
    }

    #[test]
    fn close_closes_a_confirmed_tab_whose_other_pane_is_a_plain_shell() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        herdr.split("w1:t1", &wt);

        let (result, out) = close_confirming(&herdr, &mut ledger, "w1:t1", None);

        result.unwrap();
        assert_eq!(
            out,
            [
                "retired a".to_string(),
                "closed tab w1:t1".into(),
                format!("removed {}", wt.display()),
            ]
        );
        assert!(herdr.tabs().is_empty());
    }

    #[test]
    fn close_with_a_confirmed_tab_already_gone_finishes_cleanup() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        herdr.close_tab("w1:t1").unwrap();

        let (result, out) = close_confirming(&herdr, &mut ledger, "w1:t1", None);

        result.unwrap();
        assert_eq!(
            out,
            [
                "retired a".to_string(),
                "tab already gone".into(),
                format!("removed {}", wt.display()),
            ]
        );
    }

    fn kept_reused(out: &[String], wt: &Path, reason: &str) {
        assert_eq!(
            out,
            [
                "retired a".to_string(),
                format!("kept tab w1:t2: {reason}"),
                format!("kept {}: its tab was kept", wt.display()),
            ]
        );
    }

    #[test]
    fn close_keeps_a_reused_pane_hosting_an_unnamed_agent_from_another_session() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        ledger.0.get_mut("a").unwrap().session_id = Some("sess-a".into());
        let pane = reused_after_restart(&herdr, &mut ledger, &wt, false);
        let herdr = herdr.with_live_agent(None, Some("sess-user"), &pane);

        kept_reused(&close(&herdr, &mut ledger), &wt, "pane hosts another agent");
        assert_eq!(herdr.tabs().len(), 1);
        assert!(wt.is_dir());
    }

    #[test]
    fn close_keeps_a_reused_pane_hosting_an_agent_it_cant_identify() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        ledger.0.get_mut("a").unwrap().session_id = None;
        let pane = reused_after_restart(&herdr, &mut ledger, &wt, false);
        let herdr = herdr.with_live_agent(None, None, &pane);

        kept_reused(&close(&herdr, &mut ledger), &wt, UNIDENTIFIED);
        assert_eq!(herdr.tabs().len(), 1);
    }

    #[test]
    fn close_never_takes_an_agent_here_for_another_hosts_member_by_its_session() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        ledger.0.get_mut("a").unwrap().session_id = None;
        let pane = reused_after_restart(&herdr, &mut ledger, &wt, false);
        let mut away = record("b");
        away.host = Some("laptop".into());
        away.session_id = Some("sess-b".into());
        ledger.0.insert("b".into(), away);
        let herdr = herdr.with_live_agent(None, Some("sess-b"), &pane);

        kept_reused(&close(&herdr, &mut ledger), &wt, UNIDENTIFIED);
    }

    #[test]
    fn close_closes_the_recorded_pane_hosting_its_own_unnamed_session() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        ledger.0.get_mut("a").unwrap().session_id = Some("sess-a".into());
        let pane = reused_after_restart(&herdr, &mut ledger, &wt, false);
        let herdr = herdr.with_live_agent(None, Some("sess-a"), &pane);

        let out = close(&herdr, &mut ledger);

        assert_eq!(
            out,
            [
                "retired a".to_string(),
                "closed tab w1:t2".into(),
                format!("removed {}", wt.display()),
            ]
        );
        assert!(herdr.tabs().is_empty());
    }

    #[test]
    fn close_keeps_a_reused_pane_whose_shell_is_running_a_command() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        reused_after_restart(&herdr, &mut ledger, &wt, false);

        kept_reused(
            &close(&herdr, &mut ledger),
            &wt,
            "pane is running a command",
        );
        assert_eq!(herdr.tabs().len(), 1);
        assert!(wt.is_dir());
    }

    #[test]
    fn close_closes_the_recorded_pane_idle_at_a_shell_prompt() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        reused_after_restart(&herdr, &mut ledger, &wt, true);

        let out = close(&herdr, &mut ledger);

        assert_eq!(
            out,
            [
                "retired a".to_string(),
                "closed tab w1:t2".into(),
                format!("removed {}", wt.display()),
            ]
        );
        assert!(herdr.tabs().is_empty());
    }

    #[test]
    fn close_leaves_another_tab_alone_that_reused_the_pane_id_at_the_entrys_cwd() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        herdr.close_tab("w1:t1").unwrap();
        let pane = herdr.add_tab("w1", "1", &wt, true);
        ledger.0.get_mut("a").unwrap().pane_id = pane;

        kept_reused(&close(&herdr, &mut ledger), &wt, "it is labeled 1, not a");
        assert_eq!(herdr.tabs().len(), 1);
    }

    fn mailbox(dir: &Path, name: &str, bodies: Vec<crate::report::Body>) {
        for body in bodies {
            FileMailboxes::at(dir)
                .append(name, &crate::report::Entry::new(halloween_noon(), body))
                .unwrap();
        }
    }

    fn started() -> crate::report::Body {
        crate::report::Body::Start { resumed: false }
    }

    fn done() -> crate::report::Body {
        crate::report::Body::Done {
            text: "PR #1".into(),
        }
    }

    #[test]
    fn a_working_member_is_refused_even_with_a_report_since_its_start() {
        let root = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        let (herdr, ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        herdr.set_status("a", crate::herdr::AgentStatus::Working);
        mailbox(reports.path(), "a", vec![started(), done()]);

        let err = refuse_unfinished(
            &herdr,
            &ledger,
            "a",
            &FileMailboxes::at(reports.path()),
            false,
        )
        .unwrap_err();

        assert_eq!(
            err.to_string(),
            "herdr shows a working, so it's still at work whatever it reported; pass --force to retire it anyway"
        );
    }

    #[test]
    fn a_blocked_member_is_refused_even_with_a_report_since_its_start() {
        let root = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        let (herdr, ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        herdr.set_status("a", crate::herdr::AgentStatus::Blocked);
        mailbox(reports.path(), "a", vec![started(), done()]);

        let err = refuse_unfinished(
            &herdr,
            &ledger,
            "a",
            &FileMailboxes::at(reports.path()),
            false,
        )
        .unwrap_err();

        assert_eq!(
            err.to_string(),
            "herdr shows a blocked, so it's still at work whatever it reported; pass --force to retire it anyway"
        );
    }

    #[test]
    fn an_idle_member_with_no_report_since_its_start_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        let (herdr, ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        herdr.set_status("a", crate::herdr::AgentStatus::Idle);
        mailbox(reports.path(), "a", vec![done(), started()]);

        let err = refuse_unfinished(
            &herdr,
            &ledger,
            "a",
            &FileMailboxes::at(reports.path()),
            false,
        )
        .unwrap_err();

        assert_eq!(
            err.to_string(),
            "herdr still shows a (idle) and it has no done, question or handoff report since its last start; pass --force to retire it anyway"
        );
    }

    #[test]
    fn an_idle_member_that_reported_since_its_start_retires_without_force() {
        let root = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        let (herdr, ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        herdr.set_status("a", crate::herdr::AgentStatus::Idle);
        for report in [
            done(),
            crate::report::Body::Question { text: "?".into() },
            crate::report::Body::Handoff { text: "h".into() },
        ] {
            let _ = std::fs::remove_file(reports.path().join("a.jsonl"));
            mailbox(reports.path(), "a", vec![started(), report]);

            refuse_unfinished(
                &herdr,
                &ledger,
                "a",
                &FileMailboxes::at(reports.path()),
                false,
            )
            .unwrap();
        }
    }

    #[test]
    fn a_note_is_not_a_report_that_it_finished() {
        let root = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        let (herdr, ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        herdr.set_status("a", crate::herdr::AgentStatus::Idle);
        let note = crate::report::Body::Note { text: "n".into() };
        mailbox(reports.path(), "a", vec![started(), note]);

        let err = refuse_unfinished(
            &herdr,
            &ledger,
            "a",
            &FileMailboxes::at(reports.path()),
            false,
        )
        .unwrap_err();

        assert!(
            err.to_string()
                .starts_with("herdr still shows a (idle) and it has no"),
            "{err}"
        );
    }

    #[test]
    fn a_member_herdr_no_longer_shows_retires_without_a_report() {
        let root = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        let (herdr, ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        herdr.remove_agent("a");

        refuse_unfinished(
            &herdr,
            &ledger,
            "a",
            &FileMailboxes::at(reports.path()),
            false,
        )
        .unwrap();
    }

    #[test]
    fn a_report_before_a_revive_still_counts_since_the_revive_resumes_the_run() {
        let root = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        let (herdr, ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        herdr.set_status("a", crate::herdr::AgentStatus::Idle);
        let revived = crate::report::Body::Start { resumed: true };
        mailbox(reports.path(), "a", vec![started(), done(), revived]);

        refuse_unfinished(
            &herdr,
            &ledger,
            "a",
            &FileMailboxes::at(reports.path()),
            false,
        )
        .unwrap();
    }

    fn post(dir: &Path, name: &str, at: &str, body: crate::report::Body) {
        let at = humantime::parse_rfc3339(at).unwrap();
        FileMailboxes::at(dir)
            .append(name, &crate::report::Entry::new(at, body))
            .unwrap();
    }

    fn handoff() -> crate::report::Body {
        crate::report::Body::Handoff {
            text: "context limit".into(),
        }
    }

    #[test]
    fn a_done_or_question_before_a_restart_that_followed_its_handoff_still_counts() {
        let question = crate::report::Body::Question { text: "?".into() };
        for before_handoff in [done(), question] {
            let root = tempfile::tempdir().unwrap();
            let reports = tempfile::tempdir().unwrap();
            let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
            ledger.0.get_mut("a").unwrap().created = "2026-10-31T09:00:00Z".into();
            herdr.set_status("a", crate::herdr::AgentStatus::Idle);
            let m = reports.path();
            post(m, "a", "2026-10-31T09:00:01Z", started());
            post(m, "a", "2026-10-31T10:00:00Z", before_handoff.clone());
            post(m, "a", "2026-10-31T10:01:00Z", handoff());
            post(m, "a", "2026-10-31T10:02:00Z", started());

            refuse_unfinished(&herdr, &ledger, "a", &FileMailboxes::at(m), false)
                .unwrap_or_else(|e| panic!("{before_handoff:?}: {e}"));
        }
    }

    #[test]
    fn a_handoff_its_restart_answered_does_not_count_until_the_member_reports_again() {
        let revived = crate::report::Body::Start { resumed: true };
        for before_restart in [
            vec![handoff()],
            vec![handoff(), handoff()],
            vec![handoff(), revived],
            vec![handoff(), started(), handoff()],
        ] {
            let root = tempfile::tempdir().unwrap();
            let reports = tempfile::tempdir().unwrap();
            let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
            ledger.0.get_mut("a").unwrap().created = "2026-10-31T09:00:00Z".into();
            herdr.set_status("a", crate::herdr::AgentStatus::Idle);
            let m = reports.path();
            post(m, "a", "2026-10-31T09:00:01Z", started());
            for (i, body) in before_restart.iter().enumerate() {
                post(m, "a", &format!("2026-10-31T10:0{i}:00Z"), body.clone());
            }
            post(m, "a", "2026-10-31T10:05:00Z", started());
            let refuse = || refuse_unfinished(&herdr, &ledger, "a", &FileMailboxes::at(m), false);

            let err = refuse().expect_err(&format!("{before_restart:?}"));

            assert!(
                err.to_string()
                    .starts_with("herdr still shows a (idle) and it has no"),
                "{before_restart:?}: {err}"
            );
            post(m, "a", "2026-10-31T10:06:00Z", handoff());
            refuse().unwrap_or_else(|e| panic!("{before_restart:?}: {e}"));
        }
    }

    #[test]
    fn a_report_still_counts_after_a_revive_between_its_handoff_and_the_restart() {
        let root = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        ledger.0.get_mut("a").unwrap().created = "2026-10-31T09:00:00Z".into();
        herdr.set_status("a", crate::herdr::AgentStatus::Idle);
        let m = reports.path();
        post(m, "a", "2026-10-31T09:00:01Z", started());
        post(m, "a", "2026-10-31T10:00:00Z", done());
        post(m, "a", "2026-10-31T10:01:00Z", handoff());
        let revived = crate::report::Body::Start { resumed: true };
        post(m, "a", "2026-10-31T10:02:00Z", revived);
        let note = crate::report::Body::Note {
            text: "revived".into(),
        };
        post(m, "a", "2026-10-31T10:02:01Z", note);
        post(m, "a", "2026-10-31T10:03:00Z", started());

        refuse_unfinished(&herdr, &ledger, "a", &FileMailboxes::at(m), false).unwrap();
    }

    #[test]
    fn a_respawn_after_release_resets_it_though_its_last_run_handed_off() {
        let root = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        ledger.0.get_mut("a").unwrap().created = "2026-10-31T12:00:00Z".into();
        herdr.set_status("a", crate::herdr::AgentStatus::Idle);
        let m = reports.path();
        post(m, "a", "2026-10-31T09:00:00Z", started());
        post(m, "a", "2026-10-31T10:00:00Z", done());
        post(m, "a", "2026-10-31T10:01:00Z", handoff());
        post(m, "a", "2026-10-31T12:00:01Z", started());

        let err =
            refuse_unfinished(&herdr, &ledger, "a", &FileMailboxes::at(m), false).unwrap_err();

        assert!(
            err.to_string()
                .starts_with("herdr still shows a (idle) and it has no"),
            "{err}"
        );
    }

    #[test]
    fn a_herdr_server_that_never_answers_refuses_and_names_force() {
        let root = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        let (mut herdr, ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        herdr.server = Some(crate::herdr::Server::NoAnswer { socket: None });

        let err = refuse_unfinished(
            &herdr,
            &ledger,
            "a",
            &FileMailboxes::at(reports.path()),
            false,
        )
        .unwrap_err();

        assert_eq!(
            err.to_string(),
            "herdr didn't answer within 5s, so whether a is still at work is unknown; pass --force to retire it anyway"
        );
    }

    #[test]
    fn an_agent_list_error_from_a_running_herdr_refuses_and_names_force() {
        let root = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        let (mut herdr, ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        herdr.server = Some(crate::herdr::Server::Running {
            socket: Some(FAKE_SOCKET.into()),
            version: None,
        });
        herdr.set_unreachable(true);

        let err = refuse_unfinished(
            &herdr,
            &ledger,
            "a",
            &FileMailboxes::at(reports.path()),
            false,
        )
        .unwrap_err();

        assert!(
            err.to_string()
                .starts_with("can't tell whether a is still at work; pass --force"),
            "{err}"
        );
    }

    /// `herdr` on a real socket file, and `a` recorded on it through a symlinked dir.
    fn on_a_symlinked_spelling_of_the_socket(
        run: &Path,
        herdr: &mut FakeHerdr,
        ledger: &mut MemLedger,
    ) {
        let socket = run.join("herdr.sock");
        std::fs::write(&socket, "").unwrap();
        std::os::unix::fs::symlink(run, run.join("link")).unwrap();
        herdr.socket = Some(socket);
        ledger.0.get_mut("a").unwrap().socket = Some(run.join("link/herdr.sock"));
    }

    #[test]
    fn a_lead_on_another_spelling_of_this_herdrs_socket_retiring_itself_is_refused_by_its_pane() {
        let run = tempfile::tempdir().unwrap();
        let socket = run.path().join("herdr.sock");
        std::fs::write(&socket, "").unwrap();
        std::os::unix::fs::symlink(run.path(), run.path().join("link")).unwrap();
        let mut ledger = lead_running_as(30, 300);
        let lead = ledger.0.get_mut("lead-k").unwrap();
        lead.process = None;
        lead.socket = Some(run.path().join("link/herdr.sock"));
        let pane = OwnPane {
            id: "w1:p1",
            socket: Some(&socket),
            lineage: &[],
        };

        let err = refuse_own_lead(
            &ledger,
            "lead-k",
            Some(&pane),
            &loopherd_under_the_pane_claude(),
            LOOPHERD,
        )
        .unwrap_err();

        assert!(format!("{err:#}").contains("lead-k is the lead in this pane"));
    }

    #[test]
    fn close_keeps_the_tab_a_moved_member_on_another_spelling_of_the_socket_runs_this_command_in() {
        let cwd = tempfile::tempdir().unwrap();
        let run = tempfile::tempdir().unwrap();
        let mut herdr = two_workspaces();
        let (mut ledger, _, tab_id) = in_w2(&herdr, cwd.path(), true);
        on_a_symlinked_spelling_of_the_socket(run.path(), &mut herdr, &mut ledger);

        let out = close_as(&herdr, &mut ledger, "w1:p7");

        let kept = format!("kept tab {tab_id}: it is running this command");
        assert_eq!(out, ["retired a".to_string(), kept]);
        assert_eq!(herdr.tabs().len(), 1);
    }

    #[test]
    fn close_keeps_a_reused_pane_another_entry_recorded_on_another_spelling_of_the_socket() {
        let root = tempfile::tempdir().unwrap();
        let run = tempfile::tempdir().unwrap();
        let (mut herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        on_a_symlinked_spelling_of_the_socket(run.path(), &mut herdr, &mut ledger);
        let wt = root.path().join("proj/worktrees/feat-new");
        let pane = reused_after_restart(&herdr, &mut ledger, &wt, true);
        let mut b = record("b");
        b.pane_id = pane;
        b.socket = Some(run.path().join("link/herdr.sock"));
        ledger.0.insert("b".into(), b);

        let out = close(&herdr, &mut ledger);

        assert_eq!(out[1], "kept tab w1:t2: pane belongs to b");
    }

    #[test]
    fn a_member_on_another_spelling_of_this_herdrs_socket_is_not_refused_as_elsewhere() {
        let root = tempfile::tempdir().unwrap();
        let run = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        let (mut herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        on_a_symlinked_spelling_of_the_socket(run.path(), &mut herdr, &mut ledger);
        mailbox(reports.path(), "a", vec![started(), done()]);

        refuse_unfinished(
            &herdr,
            &ledger,
            "a",
            &FileMailboxes::at(reports.path()),
            false,
        )
        .unwrap();
    }

    #[test]
    fn a_member_on_another_spelling_of_a_stopped_herdrs_removed_socket_is_not_refused() {
        let root = tempfile::tempdir().unwrap();
        let run = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        let (mut herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        on_a_symlinked_spelling_of_the_socket(run.path(), &mut herdr, &mut ledger);
        std::fs::remove_file(run.path().join("herdr.sock")).unwrap();
        herdr.set_unreachable(true);

        refuse_unfinished(
            &herdr,
            &ledger,
            "a",
            &FileMailboxes::at(reports.path()),
            false,
        )
        .unwrap();
    }

    #[test]
    fn close_removes_the_sandbox_files_of_a_member_on_another_spelling_of_this_herdrs_socket() {
        let root = tempfile::tempdir().unwrap();
        let run = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let (mut herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        on_a_symlinked_spelling_of_the_socket(run.path(), &mut herdr, &mut ledger);
        let paths = crate::herd::Paths::under(config.path());
        let member = crate::worker_sandbox::member_file(&paths, "a");
        std::fs::create_dir_all(member.parent().unwrap()).unwrap();
        std::fs::write(&member, "{}").unwrap();

        let mut out = vec![];
        retire_and_close(
            &herdr,
            &FakeProcs::default(),
            &mut ledger,
            &crate::authority::MemShepherd::default(),
            &Guard::new(paths, None),
            "a",
            halloween_noon(),
            Outcome::Retired,
            &FileMailboxes::at(Path::new("/nonexistent/reports")),
            None,
            None,
            None,
            &mut out,
        )
        .unwrap();

        assert!(!member.exists(), "{out:?}");
    }

    #[test]
    fn a_member_on_another_herdr_session_is_refused_and_named_there() {
        let root = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        let (mut herdr, ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        herdr.socket = Some("/run/other.sock".into());

        let err = refuse_unfinished(
            &herdr,
            &ledger,
            "a",
            &FileMailboxes::at(reports.path()),
            false,
        )
        .unwrap_err();

        assert_eq!(
            err.to_string(),
            format!(
                "a is on herdr session {FAKE_SOCKET}, not this one (/run/other.sock); run retire there, or pass --force to retire it anyway"
            )
        );
    }

    #[test]
    fn a_lead_isn_t_told_to_pass_force_or_run_retire_elsewhere_which_its_broker_can_t() {
        let root = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        let (mut herdr, ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        herdr.set_status("a", crate::herdr::AgentStatus::Working);

        let working = refuse_unfinished(
            &herdr,
            &ledger,
            "a",
            &FileMailboxes::at(reports.path()),
            true,
        )
        .unwrap_err();
        herdr.socket = Some("/run/other.sock".into());
        let elsewhere = refuse_unfinished(
            &herdr,
            &ledger,
            "a",
            &FileMailboxes::at(reports.path()),
            true,
        )
        .unwrap_err();

        assert_eq!(
            working.to_string(),
            "herdr shows a working, so it's still at work whatever it reported"
        );
        assert_eq!(
            elsewhere.to_string(),
            format!("a is on herdr session {FAKE_SOCKET}, not this one (/run/other.sock)")
        );
    }

    #[test]
    fn a_member_on_another_session_is_refused_while_this_herdr_is_down() {
        let root = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        let (mut herdr, ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        herdr.socket = Some("/run/other.sock".into());
        herdr.set_unreachable(true);

        let err = refuse_unfinished(
            &herdr,
            &ledger,
            "a",
            &FileMailboxes::at(reports.path()),
            false,
        )
        .unwrap_err();

        assert_eq!(
            err.to_string(),
            format!(
                "a is on herdr session {FAKE_SOCKET}, not this one (/run/other.sock); run retire there, or pass --force to retire it anyway"
            )
        );
    }

    #[test]
    fn a_member_on_a_session_is_refused_where_herdr_is_missing() {
        let root = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        let (mut herdr, ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        herdr.server = Some(crate::herdr::Server::Missing);
        herdr.socket = None;

        let err = refuse_unfinished(
            &herdr,
            &ledger,
            "a",
            &FileMailboxes::at(reports.path()),
            false,
        )
        .unwrap_err();

        assert_eq!(
            err.to_string(),
            format!(
                "a is on herdr session {FAKE_SOCKET}, and no herdr here runs it; run retire there, or pass --force to retire it anyway"
            )
        );
    }

    #[test]
    fn a_herdr_that_cant_be_reached_has_no_member_at_work() {
        let root = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        let (herdr, ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        herdr.set_unreachable(true);

        refuse_unfinished(
            &herdr,
            &ledger,
            "a",
            &FileMailboxes::at(reports.path()),
            false,
        )
        .unwrap();
    }

    #[test]
    fn a_herdr_reply_it_cant_read_refuses_and_names_force() {
        let root = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        let (herdr, ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        herdr.set_malformed(true);

        let err = refuse_unfinished(
            &herdr,
            &ledger,
            "a",
            &FileMailboxes::at(reports.path()),
            false,
        )
        .unwrap_err();

        assert!(
            err.to_string()
                .starts_with("can't tell whether a is still at work; pass --force"),
            "{err}"
        );
    }

    #[test]
    fn an_already_retired_live_member_is_still_closed() {
        let root = tempfile::tempdir().unwrap();
        let reports = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        herdr.set_status("a", crate::herdr::AgentStatus::Working);
        retire(&mut ledger, "a", halloween_noon(), Outcome::Retired).unwrap();

        refuse_unfinished(
            &herdr,
            &ledger,
            "a",
            &FileMailboxes::at(reports.path()),
            false,
        )
        .unwrap();
        close(&herdr, &mut ledger);

        assert!(herdr.tabs().is_empty());
    }

    #[test]
    fn close_on_a_released_name_keeps_a_new_member_mid_spawn_and_its_worktree() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = spawned_in_worktree(root.path(), "feat/new");
        let wt = root.path().join("proj/worktrees/feat-new");
        let old = ledger.0.get_mut("a").unwrap();
        old.pane_id = "w1:p99".into();
        old.tab_id = Some("w1:t99".into());
        old.session_id = None;
        old.retired = true;
        old.retired_at = Some("2026-11-01T00:00:00Z".into());
        old.released_at = Some("2026-11-02T00:00:00Z".into());

        let out = close(&herdr, &mut ledger);

        assert_eq!(
            out,
            [
                "a is already retired (since 2026-11-01T00:00:00Z)".to_string(),
                "kept tab w1:t1: a new member holds the released name".into(),
                format!("kept {}: its tab was kept", wt.display()),
            ]
        );
        assert_eq!(herdr.tabs().len(), 1);
        assert!(wt.is_dir());
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use crate::report::FileMailboxes;
    use std::path::Path;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::authority::MemShepherd;
    use crate::github::{PrLookup, fake::FakePrs};
    use crate::herd::Paths;
    use crate::herdr::fake::FakeHerdr;
    use crate::ledger::MemLedger;
    use crate::process::{FakeProcs, ProcFs, Procs};
    use crate::worktree::Fate;

    /// A retired `a` on `branch` in `clone`, if any, in tab w1:t1, whose pane
    /// is running a command.
    fn retired_in_a_busy_pane(
        repo: &Path,
        clone: Option<(&Path, &str)>,
    ) -> (FakeHerdr, MemLedger, String) {
        let herdr = FakeHerdr::new(&[("w1", "loopherd")]);
        let pane = herdr.add_tab("w1", "a", clone.map_or(repo, |(c, _)| c), false);
        let record: AgentRecord = serde_json::from_value(serde_json::json!({
            "name": "a",
            "pane_id": pane,
            "session_id": "sess-a",
            "repo": repo,
            "worktree": clone.map(|(c, _)| c),
            "branch": clone.map(|(_, b)| b),
            "workspace": "w1",
            "workspace_label": "loopherd",
            "prompt": null,
            "prompt_sent": true,
            "created": "2026-10-31T00:00:00Z",
            "retired": true,
        }))
        .unwrap();
        let ledger = MemLedger([("a".to_string(), record)].into(), vec![]);
        (herdr, ledger, pane)
    }

    fn guard(root: &Path) -> Guard {
        Guard::new(Paths::under(root), None)
    }

    fn noon() -> SystemTime {
        humantime::parse_rfc3339("2026-10-31T12:00:00Z").unwrap()
    }

    #[test]
    fn release_names_retire_with_the_tab_so_the_pane_s_processes_are_stopped() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, _) = retired_in_a_busy_pane(root.path(), None);

        let err = crate::release::release(
            &herdr,
            &FakePrs(Ok(PrLookup::None)),
            &mut ledger,
            &guard(root.path()),
            "a",
            Fate::Clear,
            noon(),
            &FileMailboxes::at(&root.path().join("reports")),
            &mut vec![],
        )
        .unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "refused: a's tab may still be open; close it first:\n  \
             loopherd retire --close a --tab w1:t1  # a: tab w1:t1 is open: \
             pane is running a command; if that tab isn't a's, label it otherwise: \
             herdr tab rename w1:t1 <label>"
        );
    }

    #[test]
    fn closing_a_confirmed_tab_stops_its_pane_s_tree_and_removes_the_clone_it_held() {
        let root = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let repo = crate::worktree::testing::repo_with_origin(root.path());
        let clone = crate::worktree::ensure_worktree(&repo, "feat/held", None).unwrap();
        let (herdr, mut ledger, pane) = retired_in_a_busy_pane(&repo, Some((&clone, "feat/held")));
        let mut shell = std::process::Command::new("cmd")
            .args(["/c", "ping -n 60 127.0.0.1 >NUL"])
            .current_dir(&clone)
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut started = crate::process::tree(shell.id());
        while started.len() < 2 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
            started = crate::process::tree(shell.id());
        }
        assert!(started.len() >= 2, "{started:?}");
        herdr.set_shell_pid(&pane, Some(shell.id()));
        let mut out = vec![];

        let result = retire_and_close(
            &herdr,
            &FakeProcs::default(),
            &mut ledger,
            &MemShepherd::default(),
            &guard(state.path()),
            "a",
            noon(),
            Outcome::Retired,
            &FileMailboxes::at(&state.path().join("reports")),
            None,
            None,
            Some("w1:t1"),
            &mut out,
        );

        // Far under ping's 60s, so only stopping the tree ends the shell in time.
        let deadline = Instant::now() + Duration::from_secs(10);
        while shell.try_wait().unwrap().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        let ended = shell.try_wait().unwrap().is_some();
        if !ended {
            let _ = shell.kill();
        }
        result.unwrap();
        assert!(ended, "the pane's shell still runs: {out:?}");
        assert!(out.contains(&"closed tab w1:t1".to_string()), "{out:?}");
        assert!(
            out.contains(&format!("removed {}", clone.display())),
            "{out:?}"
        );
        assert!(!clone.exists());
        for process in &started {
            assert_eq!(
                ProcFs.start(process.pid),
                None,
                "{} still runs",
                process.pid
            );
        }
    }

    /// `retire --close a --tab w1:t1`'s output, `state` holding its reports and launches.
    fn close_confirmed(herdr: &FakeHerdr, ledger: &mut MemLedger, state: &Path) -> Vec<String> {
        let mut out = vec![];
        retire_and_close(
            herdr,
            &FakeProcs::default(),
            ledger,
            &MemShepherd::default(),
            &guard(state),
            "a",
            noon(),
            Outcome::Retired,
            &FileMailboxes::at(&state.join("reports")),
            None,
            None,
            Some("w1:t1"),
            &mut out,
        )
        .unwrap();
        out
    }

    /// The line of `out` after the one saying `clone` was removed.
    fn after_removed<'a>(out: &'a [String], clone: &Path) -> &'a str {
        let removed = format!("removed {}", clone.display());
        let at = out.iter().position(|l| l.starts_with(&removed));
        at.and_then(|at| out.get(at + 1))
            .unwrap_or_else(|| panic!("{out:?}"))
    }

    fn moved_aside_warning(clone: &Path) -> String {
        format!("warning: {} was moved to ", clone.display())
    }

    #[test]
    fn retire_warns_of_a_clone_s_moved_aside_copy_that_wont_delete() {
        let root = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let repo = crate::worktree::testing::repo_with_origin(root.path());
        let clone = crate::worktree::ensure_worktree(&repo, "feat/x", None).unwrap();
        let (herdr, mut ledger, _) = retired_in_a_busy_pane(&repo, Some((&clone, "feat/x")));

        let _refused = crate::worktree::testing::refuse_copy_deletes();
        let out = close_confirmed(&herdr, &mut ledger, state.path());

        let warning = after_removed(&out, &clone);
        assert!(warning.starts_with(&moved_aside_warning(&clone)), "{out:?}");
        assert!(!clone.exists());
    }

    #[test]
    fn release_warns_of_a_clone_s_moved_aside_copy_that_wont_delete() {
        let root = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let repo = crate::worktree::testing::repo_with_origin(root.path());
        let clone = crate::worktree::ensure_worktree(&repo, "feat/x", None).unwrap();
        let (_, mut ledger, _) = retired_in_a_busy_pane(&repo, Some((&clone, "feat/x")));
        let tab_closed = FakeHerdr::new(&[("w1", "loopherd")]);
        let mut out = vec![];

        let _refused = crate::worktree::testing::refuse_copy_deletes();
        crate::release::release(
            &tab_closed,
            &FakePrs(Ok(PrLookup::None)),
            &mut ledger,
            &guard(state.path()),
            "a",
            Fate::Clear,
            noon(),
            &FileMailboxes::at(&state.path().join("reports")),
            &mut out,
        )
        .unwrap();

        let warning = after_removed(&out, &clone);
        assert!(warning.starts_with(&moved_aside_warning(&clone)), "{out:?}");
        assert!(!clone.exists());
    }

    fn warned_before_closing(out: &[String], warning: &str) {
        let closed = out.iter().position(|l| l == "closed tab w1:t1");
        let before = closed
            .and_then(|at| at.checked_sub(1))
            .map(|at| out[at].as_str());
        assert_eq!(before, Some(warning), "{out:?}");
    }

    #[test]
    fn closing_a_confirmed_tab_warns_when_herdr_shows_no_shell_for_its_pane() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, pane) = retired_in_a_busy_pane(root.path(), None);

        let out = close_confirmed(&herdr, &mut ledger, root.path());

        warned_before_closing(
            &out,
            &format!(
                "warning: couldn't record {pane}'s processes (herdr shows no shell pid); \
                 if a's clone is kept in use, end the processes its `kept` line names, then \
                 rerun loopherd retire --close a"
            ),
        );
    }

    #[test]
    fn closing_a_confirmed_tab_warns_when_herdr_fails_to_give_its_pane_s_shell() {
        let root = tempfile::tempdir().unwrap();
        let (mut herdr, mut ledger, pane) = retired_in_a_busy_pane(root.path(), None);
        herdr.fail_shell_pid_of = Some((pane.clone(), 0));

        let out = close_confirmed(&herdr, &mut ledger, root.path());

        warned_before_closing(
            &out,
            &format!(
                "warning: couldn't record {pane}'s processes (herdr pane process-info failed); \
                 if a's clone is kept in use, end the processes its `kept` line names, then \
                 rerun loopherd retire --close a"
            ),
        );
    }

    #[test]
    fn closing_a_confirmed_tab_warns_when_its_pane_s_shell_has_exited() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, mut ledger, pane) = retired_in_a_busy_pane(root.path(), None);
        let mut shell = std::process::Command::new("cmd")
            .args(["/c", "exit"])
            .spawn()
            .unwrap();
        shell.wait().unwrap();
        let pid = shell.id();
        herdr.set_shell_pid(&pane, Some(pid));

        let out = close_confirmed(&herdr, &mut ledger, root.path());

        warned_before_closing(
            &out,
            &format!(
                "warning: couldn't record {pane}'s processes (its shell, pid {pid}, has exited \
                 or can't be read); if a's clone is kept in use, end the processes its `kept` \
                 line names, then rerun loopherd retire --close a"
            ),
        );
    }

    #[test]
    fn the_fix_for_a_name_another_session_holds_says_to_end_what_holds_the_clone() {
        let root = tempfile::tempdir().unwrap();
        let (herdr, ledger, pane) = retired_in_a_busy_pane(root.path(), None);
        let herdr = herdr.with_live_agent(Some("a"), Some("theirs"), &pane);

        let fix = open_tab(&herdr, &ledger.0["a"], &BTreeMap::new()).unwrap();

        assert_eq!(
            fix.as_deref(),
            Some(
                "herdr agent rename a --clear  # a: tab w1:t1 is open: the name is held by \
                 another session; if that agent is a, close its tab instead: herdr tab close \
                 w1:t1, then rerun loopherd retire --close a; if it keeps a's clone in use, end \
                 the processes its `kept` line names and rerun it"
            )
        );
    }
}
