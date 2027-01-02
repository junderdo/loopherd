//! How long each member has been in its status, as seen by this TUI: herdr
//! has no timestamps, so only changes observed while open have a time.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use crate::herd_view::{Member, Shepherd, View};
use crate::herdr::AgentStatus;
use crate::status::{ageless_label, sections};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Since {
    members: BTreeMap<String, Seen>,
    shepherds: BTreeMap<String, Seen>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Seen {
    status: String,
    /// `None` until a change is observed, and always for a retired member.
    since: Option<Instant>,
}

impl Since {
    /// The tracking after one more snapshot taken at `now`.
    pub fn observe(&self, view: &View, now: Instant) -> Since {
        if view.strays.count.is_none() {
            // herdr's agents weren't read: every status is a placeholder.
            return self.clone();
        }
        let members = sections(view).into_iter().flat_map(|(_, members)| members);
        let shepherds = view.shepherds.iter();
        Since {
            members: members
                .map(|m| {
                    let mut seen = held(self.members.get(&m.key()), ageless_label(m), now);
                    seen.since = seen.since.filter(|_| m.retired.is_none());
                    (m.key(), seen)
                })
                .collect(),
            shepherds: shepherds
                .map(|s| {
                    let status = crate::shepherds::label(s).to_string();
                    (
                        s.name.clone(),
                        held(self.shepherds.get(&s.name), status, now),
                    )
                })
                .collect(),
        }
    }

    /// How long the member keyed `member` has been in its status, if a change was observed.
    pub fn of(&self, member: &str, now: Instant) -> Option<Duration> {
        self.members.get(member)?.time(now)
    }

    /// [`Self::of`] a shepherd, blank unless it is live in this herdr.
    pub fn of_shepherd(&self, shepherd: &Shepherd, now: Instant) -> Option<Duration> {
        shepherd.pane()?;
        self.shepherds.get(&shepherd.name)?.time(now)
    }
}

impl Seen {
    fn time(&self, now: Instant) -> Option<Duration> {
        Some(now.saturating_duration_since(self.since?))
    }
}

fn held(last: Option<&Seen>, status: String, now: Instant) -> Seen {
    let since = match last {
        Some(seen) if seen.status == status => seen.since,
        Some(_) => Some(now),
        None => None,
    };
    Seen { status, since }
}

/// How long a shepherd's watch may be down before the view says so: longer
/// than it takes to act on a wake and arm the next watch.
const REARM_GRACE: Duration = Duration::from_secs(60);

/// How long the view has seen each live shepherd's watch lock held by nobody,
/// by the shepherd's pane, so one just started counts from its own start.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Unwatched(BTreeMap<String, Duration>, Option<Instant>);

impl Unwatched {
    /// The tracking after one more read at `now`. The time runs only between
    /// reads, so a watch armed since the last one is never called missing.
    pub fn observe(&self, view: &View, now: Instant) -> Unwatched {
        let passed = self
            .1
            .map_or(Duration::ZERO, |at| now.saturating_duration_since(at));
        let down = view.shepherds.iter().filter(|s| s.watched == Some(false));
        let times = down.filter_map(Shepherd::pane).map(|pane| {
            let time = self.0.get(pane).map_or(Duration::ZERO, |t| *t + passed);
            (pane.to_string(), time)
        });
        Unwatched(times.collect(), Some(now))
    }

    /// Whether `shepherd` is live here with no watch for over [`REARM_GRACE`].
    pub fn warns(&self, shepherd: &Shepherd) -> bool {
        let down = shepherd.pane().and_then(|pane| self.0.get(pane));
        down.is_some_and(|time| *time > REARM_GRACE)
    }
}

const WORKING_STALE: Duration = Duration::from_secs(30 * 60);
const WORKING_OVERDUE: Duration = Duration::from_secs(60 * 60);
const BLOCKED_OVERDUE: Duration = Duration::from_secs(5 * 60);

/// How long a member has sat in its status, against how long it should.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Staleness {
    Fresh,
    Stale,
    Overdue,
}

pub fn staleness(member: &Member, time: Duration) -> Staleness {
    match (member.gone, member.status) {
        (false, _) if member.shows_blocked() && time >= BLOCKED_OVERDUE => Staleness::Overdue,
        (false, AgentStatus::Working) if time >= WORKING_OVERDUE => Staleness::Overdue,
        (false, AgentStatus::Working) if time >= WORKING_STALE => Staleness::Stale,
        _ => Staleness::Fresh,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::herd_view::Strays;

    fn member(name: &str, status: AgentStatus, gone: bool) -> Member {
        Member {
            name: name.into(),
            created: "2026-11-01T00:00:00Z".into(),
            followed: false,
            status,
            gone,
            session_mismatch: false,
            branch: None,
            worktree: None,
            worktree_path: None,
            pane: format!("w1:p{name}"),
            tab: None,
            lead: false,
            attended: false,
            started_by: None,
            host: None,
            unreachable_since: None,
            host_out_of_date: false,
            unsandboxed: None,
            sockets_unblocked: None,
            template: None,
            released: false,
            retired: None,
            subagents: vec![],
            stalled: None,
            waiting: None,
            in_review: false,
            trust_dialog: false,
            holds_slot: false,
            done_at: None,
        }
    }

    fn snapshot(members: Vec<Member>) -> View {
        View {
            herdr_reachable: true,
            shepherds: vec![],
            herds: vec![],
            ungrouped: members,
            hosted_elsewhere: vec![],
            retired: None,
            strays: Strays {
                count: Some(0),
                agents: None,
            },
        }
    }

    fn unread(members: Vec<Member>) -> View {
        View {
            herdr_reachable: false,
            strays: Strays {
                count: None,
                agents: None,
            },
            ..snapshot(members)
        }
    }

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    fn mins(n: u64) -> Duration {
        secs(n * 60)
    }

    #[test]
    fn working_turns_stale_at_30_minutes_and_overdue_at_60() {
        let working = member("a", AgentStatus::Working, false);
        for (time, expected) in [
            (mins(30) - secs(1), Staleness::Fresh),
            (mins(30), Staleness::Stale),
            (mins(60) - secs(1), Staleness::Stale),
            (mins(60), Staleness::Overdue),
        ] {
            assert_eq!(staleness(&working, time), expected, "{time:?}");
        }
    }

    #[test]
    fn blocked_turns_overdue_at_5_minutes() {
        let blocked = member("a", AgentStatus::Blocked, false);
        assert_eq!(staleness(&blocked, mins(5) - secs(1)), Staleness::Fresh);
        assert_eq!(staleness(&blocked, mins(5)), Staleness::Overdue);
    }

    #[test]
    fn other_statuses_and_gone_members_never_go_stale() {
        for m in [
            member("a", AgentStatus::Idle, false),
            member("a", AgentStatus::Done, false),
            member("a", AgentStatus::Unknown, false),
            member("a", AgentStatus::Working, true),
            member("a", AgentStatus::Blocked, true),
        ] {
            assert_eq!(staleness(&m, mins(600)), Staleness::Fresh, "{m:?}");
        }
    }

    #[test]
    fn a_status_first_seen_has_no_time() {
        let t0 = Instant::now();
        let since = Since::default().observe(
            &snapshot(vec![member("a", AgentStatus::Working, false)]),
            t0,
        );
        assert_eq!(since.of("a", t0 + secs(30)), None);
    }

    #[test]
    fn a_change_starts_the_clock_and_an_unchanged_status_keeps_it() {
        let t0 = Instant::now();
        let since = Since::default()
            .observe(
                &snapshot(vec![member("a", AgentStatus::Working, false)]),
                t0,
            )
            .observe(
                &snapshot(vec![member("a", AgentStatus::Blocked, false)]),
                t0 + secs(2),
            )
            .observe(
                &snapshot(vec![member("a", AgentStatus::Blocked, false)]),
                t0 + secs(4),
            );
        assert_eq!(since.of("a", t0 + secs(182)), Some(secs(180)));
    }

    #[test]
    fn going_gone_is_a_change() {
        let t0 = Instant::now();
        let since = Since::default()
            .observe(&snapshot(vec![member("a", AgentStatus::Idle, false)]), t0)
            .observe(
                &snapshot(vec![member("a", AgentStatus::Unknown, true)]),
                t0 + secs(2),
            );
        assert_eq!(since.of("a", t0 + secs(5)), Some(secs(3)));
    }

    #[test]
    fn a_member_that_leaves_and_returns_starts_over_without_a_time() {
        let t0 = Instant::now();
        let since = Since::default()
            .observe(&snapshot(vec![member("a", AgentStatus::Idle, false)]), t0)
            .observe(
                &snapshot(vec![member("a", AgentStatus::Working, false)]),
                t0 + secs(2),
            )
            .observe(&snapshot(vec![]), t0 + secs(4))
            .observe(
                &snapshot(vec![member("a", AgentStatus::Working, false)]),
                t0 + secs(6),
            );
        assert_eq!(since.of("a", t0 + secs(8)), None);
    }

    #[test]
    fn a_snapshot_without_herdrs_agents_changes_nothing() {
        let t0 = Instant::now();
        let before = Since::default()
            .observe(&snapshot(vec![member("a", AgentStatus::Idle, false)]), t0)
            .observe(
                &snapshot(vec![member("a", AgentStatus::Working, false)]),
                t0 + secs(2),
            );
        let after = before.observe(
            &unread(vec![member("a", AgentStatus::Unknown, false)]),
            t0 + secs(4),
        );
        assert_eq!(after, before);
    }

    #[test]
    fn a_retired_member_has_no_time_whatever_its_pane_does() {
        let t0 = Instant::now();
        let retired = |status| Member {
            retired: Some("2026-11-17T08:00:00Z".into()),
            ..member("r", status, false)
        };
        let since = Since::default()
            .observe(&snapshot(vec![member("r", AgentStatus::Idle, false)]), t0)
            .observe(&snapshot(vec![retired(AgentStatus::Idle)]), t0 + secs(1))
            .observe(&snapshot(vec![retired(AgentStatus::Working)]), t0 + secs(2));
        assert_eq!(since.of("r", t0 + secs(60)), None);
    }

    #[test]
    fn tracks_herd_and_retired_section_members_too() {
        let t0 = Instant::now();
        let view = |status| View {
            herds: vec![crate::herd_view::Herd {
                name: "prs".into(),
                paused: None,
                members: vec![member("h", status, false)],
                slots: 1,
                lead_wait: None,
                tasks: Default::default(),
                waiting: vec![],
                stale_since: None,
                sharing: None,
            }],
            retired: Some(vec![member("r", status, false)]),
            ..snapshot(vec![])
        };
        let since = Since::default()
            .observe(&view(AgentStatus::Idle), t0)
            .observe(&view(AgentStatus::Done), t0 + secs(1));
        assert_eq!(since.of("h", t0 + secs(2)), Some(secs(1)));
        assert_eq!(since.of("r", t0 + secs(2)), Some(secs(1)));
    }

    #[test]
    fn a_wait_or_stall_growing_older_keeps_the_clock() {
        let t0 = Instant::now();
        let waiting = |minutes| Member {
            lead: true,
            waiting: Some(crate::herd_view::Waiting {
                kind: crate::report::Kind::Gate,
                minutes,
                question: None,
            }),
            ..member("l", AgentStatus::Working, false)
        };
        let stalled = |minutes| Member {
            stalled: Some(minutes),
            ..member("s", AgentStatus::Idle, false)
        };
        let since = Since::default()
            .observe(
                &snapshot(vec![
                    member("l", AgentStatus::Idle, false),
                    member("s", AgentStatus::Working, false),
                ]),
                t0,
            )
            .observe(&snapshot(vec![waiting(0), stalled(10)]), t0 + secs(2))
            .observe(&snapshot(vec![waiting(1), stalled(11)]), t0 + secs(62));
        assert_eq!(since.of("l", t0 + secs(2) + mins(31)), Some(mins(31)));
        assert_eq!(since.of("s", t0 + secs(2) + mins(31)), Some(mins(31)));
    }
}
