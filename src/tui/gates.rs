//! Each herd's gate lane as its lead's broker holds it, each gate matched to
//! the worker whose branch head it checks.

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};

use ratatui::text::Line;

use super::age;
use crate::broker::{self, Gate, GateState};
use crate::herd::Paths;
use crate::herd_view::{Herd, Member, View};
use crate::herdr::AgentStatus;

#[derive(Debug, Default)]
pub struct Gates {
    /// By herd, in lane order; only herds whose lead's broker holds gates.
    lanes: BTreeMap<String, Vec<Run>>,
    /// Each member of those herds, to its herd.
    herds: BTreeMap<String, String>,
    read_at: Option<SystemTime>,
}

#[derive(Debug)]
struct Run {
    gate: Gate,
    /// The worker whose branch head is the gated commit.
    member: Option<String>,
}

impl Run {
    fn open(&self) -> bool {
        matches!(self.gate.state, GateState::Queued | GateState::Running)
    }

    fn short(&self) -> &str {
        self.gate.rev.get(..7).unwrap_or(&self.gate.rev)
    }
}

impl Gates {
    /// `heads` gives a worker's branch heads, asked only of herds with gates.
    pub fn read(
        paths: &Paths,
        view: &View,
        heads: &dyn Fn(&Member) -> Vec<String>,
        now: SystemTime,
    ) -> Gates {
        let mut lanes = BTreeMap::new();
        let mut herds = BTreeMap::new();
        for herd in &view.herds {
            let Some(lead) = herd.members.iter().find(|m| m.lead) else {
                continue;
            };
            let gates = broker::gates(paths, &lead.name);
            if gates.is_empty() {
                continue;
            }
            let workers: Vec<(&str, Vec<String>)> = herd
                .members
                .iter()
                .filter(|m| !m.lead)
                .map(|m| (m.name.as_str(), heads(m)))
                .collect();
            let runs = gates
                .into_iter()
                .map(|gate| {
                    let member = workers
                        .iter()
                        .find(|(_, heads)| heads.iter().any(|h| checks(&gate.rev, h)))
                        .map(|(name, _)| name.to_string());
                    Run { gate, member }
                })
                .collect();
            lanes.insert(herd.name.clone(), runs);
            for member in &herd.members {
                herds.insert(member.name.clone(), herd.name.clone());
            }
        }
        Gates {
            lanes,
            herds,
            read_at: Some(now),
        }
    }

    /// What a member's status cell adds: a worker's own gate, or a lead's lane.
    pub fn status(&self, member: &Member) -> Option<String> {
        let runs = self.lane_of(member)?;
        if member.lead {
            return self.lane_summary(runs);
        }
        let (run, place) = self.open_run_of(runs, &member.name)?;
        Some(format!("gate {}", self.progress(run, place)))
    }

    /// The detail pane's lines: a worker's gate and its last result, a lead's lane.
    pub fn detail(&self, member: &Member) -> Vec<Line<'static>> {
        let Some(runs) = self.lane_of(member) else {
            return vec![];
        };
        let mut lines = vec![];
        if member.lead {
            let open: Vec<_> = runs.iter().filter(|r| r.open()).collect();
            if !open.is_empty() {
                lines.push(Line::raw("gates"));
            }
            for (place, run) in queue_places(&open) {
                let name = run
                    .member
                    .as_deref()
                    .map(|n| format!("{n} "))
                    .unwrap_or_default();
                lines.push(Line::raw(format!(
                    "{name}{} {}",
                    run.short(),
                    self.progress(run, place)
                )));
            }
            return lines;
        }
        if let Some((run, place)) = self.open_run_of(runs, &member.name) {
            lines.push(Line::raw(format!(
                "gate {} {}",
                run.short(),
                self.progress(run, place)
            )));
            let times = [("queued", run.gate.queued), ("started", run.gate.started)];
            let times: Vec<String> = times
                .into_iter()
                .filter_map(|(what, at)| Some(format!("{what} {}", clock(at?))))
                .collect();
            if !times.is_empty() {
                lines.push(Line::raw(times.join(" · ")));
            }
        }
        let finished = runs
            .iter()
            .filter(|r| !r.open() && r.member.as_deref() == Some(&member.name))
            .max_by_key(|r| r.gate.finished);
        if let Some(run) = finished {
            let result = match run.gate.state {
                GateState::Passed => "passed",
                _ => "failed",
            };
            let when = run.gate.finished.map(|at| format!(" {}", clock(at)));
            lines.push(Line::raw(format!(
                "last gate {} {result}{}",
                run.short(),
                when.unwrap_or_default()
            )));
        }
        lines
    }

    /// Whether `herd` has gates open and no member doing anything else.
    pub fn waited_on(&self, herd: &Herd) -> bool {
        let open = self
            .lanes
            .get(&herd.name)
            .is_some_and(|runs| runs.iter().any(Run::open));
        // A blocked member waits on the human, not the gates.
        let waiting =
            |m: &Member| m.gone || matches!(m.status, AgentStatus::Idle | AgentStatus::Done);
        open && herd.members.iter().all(waiting)
    }

    /// `gates: 1 running 2m, 4 queued, oldest 11m`, naming any gate no worker's head matches.
    fn lane_summary(&self, runs: &[Run]) -> Option<String> {
        let running: Vec<_> = runs
            .iter()
            .filter(|r| r.gate.state == GateState::Running)
            .collect();
        let queued: Vec<_> = runs
            .iter()
            .filter(|r| r.gate.state == GateState::Queued)
            .collect();
        let mut parts = vec![];
        if let Some(run) = running.first() {
            parts.push(format!(
                "{} running {}",
                running.len(),
                self.since(run.gate.started.or(run.gate.queued))
            ));
        }
        if let Some(oldest) = queued.first() {
            parts.push(format!("{} queued", queued.len()));
            parts.push(format!("oldest {}", self.since(oldest.gate.queued)));
        }
        if parts.is_empty() {
            return None;
        }
        let unmatched: Vec<&str> = runs
            .iter()
            .filter(|r| r.open() && r.member.is_none())
            .map(Run::short)
            .collect();
        if !unmatched.is_empty() {
            parts.push(format!("unmatched {}", unmatched.join(" ")));
        }
        Some(format!("gates: {}", parts.join(", ")))
    }

    fn lane_of(&self, member: &Member) -> Option<&[Run]> {
        // Only this machine's own herds' gates are read, by their members' names.
        let herd = self.herds.get(&member.key())?;
        self.lanes.get(herd).map(Vec::as_slice)
    }

    /// The member's first open gate and its place in the queue.
    fn open_run_of<'a>(&self, runs: &'a [Run], name: &str) -> Option<(&'a Run, usize)> {
        let open: Vec<_> = runs.iter().filter(|r| r.open()).collect();
        queue_places(&open)
            .into_iter()
            .find(|(_, r)| r.member.as_deref() == Some(name))
            .map(|(place, run)| (run, place))
    }

    /// `running 2m` or `queued (3rd), 6m`.
    fn progress(&self, run: &Run, place: usize) -> String {
        match run.gate.state {
            GateState::Running => {
                format!(
                    "running {}",
                    self.since(run.gate.started.or(run.gate.queued))
                )
            }
            _ => format!(
                "queued ({}), {}",
                ordinal(place),
                self.since(run.gate.queued)
            ),
        }
    }

    fn since(&self, at: Option<SystemTime>) -> String {
        let elapsed = self
            .read_at
            .zip(at)
            .and_then(|(now, at)| now.duration_since(at).ok());
        age(elapsed.unwrap_or(Duration::ZERO))
    }
}

/// Whether gate `rev`, a sha as the lead spelled it, names commit `head`.
fn checks(rev: &str, head: &str) -> bool {
    head.starts_with(&rev.to_ascii_lowercase())
}

/// Each open run with its place among the queued ones, counting from 1; 0 for a running one.
fn queue_places<'a>(open: &[&'a Run]) -> Vec<(usize, &'a Run)> {
    let mut place = 0;
    open.iter()
        .map(|&run| {
            if run.gate.state == GateState::Queued {
                place += 1;
                (place, run)
            } else {
                (0, run)
            }
        })
        .collect()
}

fn ordinal(n: usize) -> String {
    let suffix = match (n % 10, n % 100) {
        (_, 11..=13) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    };
    format!("{n}{suffix}")
}

/// `2026-12-05 14:03`, in UTC as mailbox times are shown.
fn clock(at: SystemTime) -> String {
    let stamp = humantime::format_rfc3339_seconds(at).to_string();
    match (stamp.get(..10), stamp.get(11..16)) {
        (Some(day), Some(minute)) => format!("{day} {minute}"),
        _ => stamp,
    }
}
