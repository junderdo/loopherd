//! The checks behind a herd's `out of work` and `merged` lines, as its
//! publishing machine runs them for the watches of other machines (D514).
//! Unlike a watch's own round they write nothing and message no one.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use anyhow::Result;

use super::{
    Budget, CHECK_EVERY, REPO, Unchecked, clone_refusal, later_prs, merge_is_news, newest_member,
    open, run_member_check, run_member_merged_check, why,
};
use crate::authority::Paused;
use crate::feed::{claimable, listed, run_in_repo, run_source};
use crate::herd::{Paths, Queue, holds_slot, lead_checks};
use crate::ledger::{AgentRecord, Ledger};

/// How often a herd's loop is checked, as a watch checks it.
pub const EVERY: Duration = CHECK_EVERY;

/// A herd with nothing to feed and nothing open.
#[derive(Debug, Clone, PartialEq)]
pub struct OutOfWork {
    /// When the herd's newest member was created: another is another streak.
    pub newest_member: Option<String>,
    /// How many of its tasks feed refuses.
    pub refused: usize,
}

/// A member whose `merged` line is due.
#[derive(Debug, Clone, PartialEq)]
pub struct Merged {
    /// When the member was created, telling it from a later one of its name.
    pub created: String,
    /// The PRs merged since its after_merge last ran; none for its first merge.
    pub prs: BTreeSet<u64>,
}

/// What one check of a herd's loop found.
#[derive(Debug, Default, PartialEq)]
pub struct Loop {
    /// Whether it is out of work; `None` when that couldn't be told, as while it is paused.
    pub out_of_work: Option<Option<OutOfWork>>,
    pub merged: BTreeMap<String, Merged>,
    /// Each check that failed, and why.
    pub failed: Vec<String>,
}

/// The stores a check reads.
pub struct Ground<'a> {
    pub paths: &'a Paths,
    pub ledger: &'a dyn Ledger,
    pub paused: &'a dyn Paused,
    /// Whether a `loopherd lead` of the herd is starting its lead now.
    pub lead_starting: &'a dyn Fn(&str) -> bool,
}

impl Ground<'_> {
    /// Checks `herd`, giving each command up to `each` and all of them [`EVERY`].
    /// A led herd's lines are its lead's, so it has none. Nothing runs in a
    /// repo that is a member's clone (D445).
    pub fn check(&self, herd: &str, each: Duration) -> Result<Loop> {
        let mut found = Loop::default();
        // Before the ledger, as a start that ends between the two reads has recorded its lead.
        let starting = (self.lead_starting)(herd);
        let entries = self.ledger.entries()?;
        if starting || open(&entries, herd, AgentRecord::may_be_lead) {
            found.out_of_work = Some(None);
            return Ok(found);
        }
        let budget = Budget {
            deadline: Instant::now() + EVERY,
            each,
        };
        let (checks, queue) = lead_checks(self.paths, herd)?;
        if let Some(why) = clone_refusal(&entries, self.ledger.host(), &checks.repo) {
            found.failed.push(format!("{REPO} {why}"));
            return Ok(found);
        }
        let after_merge = queue.as_ref().is_some_and(|q| !q.after_merge.is_empty());
        // As in a watch's round, a worker hosted elsewhere is its own host's to check.
        let workers = entries.values().filter(|e| {
            !e.retired
                && e.herd.as_deref() == Some(herd)
                && e.hosted_elsewhere(self.ledger.host()).is_none()
        });
        for worker in workers {
            let merge = run_member_merged_check(&checks, worker, &budget);
            if let Some(Err(Unchecked::Failed(why))) = &merge {
                found.failed.push(format!("{} merged {why}", worker.name));
            }
            let done = || run_member_check(&checks.done, &checks, worker, &budget);
            if merge_is_news(worker, merge.as_ref(), after_merge, done) {
                let later = merge.as_ref().and_then(|merge| later_prs(worker, merge));
                let merged = Merged {
                    created: worker.created.clone(),
                    prs: later.unwrap_or_default(),
                };
                found.merged.insert(worker.name.clone(), merged);
            }
        }
        found.out_of_work = match queue {
            None => Some(None),
            Some(_) if open(&entries, herd, holds_slot) => Some(None),
            Some(_) if self.paused.read(herd).pause().is_some() => None,
            Some(queue) => self.out_of_work(herd, &queue, &budget, &mut found.failed)?,
        };
        Ok(found)
    }

    /// Whether `herd`, with no worker open, has no task to feed either.
    fn out_of_work(
        &self,
        herd: &str,
        queue: &Queue,
        budget: &Budget,
        failed: &mut Vec<String>,
    ) -> Result<Option<Option<OutOfWork>>> {
        // One that merely ran out of the round's time is tried again next round.
        let mut told = |what: &str, command: &str, timeout, error: anyhow::Error| {
            if !budget.cut(timeout) {
                failed.push(format!("{what} {}", why(command, &format!("{error:#}"))));
            }
            Ok(None)
        };
        let Some(timeout) = budget.left() else {
            return Ok(None);
        };
        let tasks = match run_source(queue, timeout) {
            Ok((tasks, _)) => tasks,
            Err(e) => return told("source", &queue.source, timeout, e),
        };
        let refused = listed(self.paths, queue, herd, &tasks).misnamed.len();
        let feedable = claimable(self.ledger, self.paths, queue, herd, &[], &tasks)?;
        if feedable.count > 0 || !feedable.held.is_empty() {
            return Ok(Some(None));
        }
        if let Some(backlog) = &queue.backlog {
            let Some(timeout) = budget.left() else {
                return Ok(None);
            };
            match run_in_repo(backlog, &queue.repo, timeout) {
                Ok((unready, _)) if unready.lines().any(|l| !l.trim().is_empty()) => {
                    return Ok(Some(None));
                }
                Ok(_) => {}
                Err(e) => return told("backlog", backlog, timeout, e),
            }
        }
        // Read again: a feed may have opened a worker while the source ran.
        let entries = self.ledger.entries()?;
        let out = !open(&entries, herd, |e| holds_slot(e) || e.may_be_lead());
        Ok(Some(out.then(|| OutOfWork {
            newest_member: newest_member(herd, &entries).map(str::to_string),
            refused,
        })))
    }
}
