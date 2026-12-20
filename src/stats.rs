//! `loopherd stats`: how each herd's work flowed, read from the ledger and the
//! mailboxes (D30, D92). Writes nothing and moves no cursor.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::{Duration, SystemTime};

use anyhow::{Result, anyhow, bail};
use serde::Serialize;

use crate::gate_runs::GateRun;
use crate::ledger::{AgentRecord, Ledger, Outcome};
use crate::report::{Body, Entry, Mailboxes};
use crate::usage::{self, Usage, Window};

pub struct Query<'a> {
    pub herd: Option<&'a str>,
    /// Only members started within this.
    pub window: Window,
    pub now: SystemTime,
    /// Where Claude keeps transcripts; `None` reads none.
    pub claude_dir: Option<&'a Path>,
    /// Each herd's gate runs; `None` reads none.
    pub gates: Option<&'a dyn crate::authority::Gates>,
}

#[derive(Debug, Serialize)]
pub struct Herd {
    pub herd: String,
    /// Its retired workers; attended runs are left out.
    pub summary: Summary,
    /// `summary` again for each template's retired members, by template name,
    /// an attended template's apart.
    pub templates: Vec<TemplateSummary>,
    /// The lead's tokens within the window, its subagents' included.
    pub lead_overhead: Option<Usage>,
    pub retired: Vec<Retired>,
    pub open: Vec<Open>,
}

#[derive(Debug, Serialize)]
pub struct TemplateSummary {
    pub template: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub attended: bool,
    pub summary: Summary,
}

#[derive(Debug, Serialize)]
pub struct Retired {
    pub name: String,
    pub template: Option<String>,
    /// From an attended template: shown, but left out of the herd's summary (D273).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub attended: bool,
    pub started: String,
    pub first_done_secs: Option<u64>,
    /// `done` reports: one per review round; `None` when its mailbox is unreadable.
    pub rounds: Option<usize>,
    /// From the last `done` to retirement: waiting on merge.
    pub merge_wait_secs: Option<u64>,
    pub total_secs: Option<u64>,
    pub tokens: Option<Usage>,
    /// `None` for a run retired before retire recorded it.
    pub outcome: Option<Outcome>,
    /// The lives folded into this run; this and `waited_secs` are `None`
    /// unless its record is a fold record (D273).
    pub lives: Option<usize>,
    /// From each folded life's retirement to the next life's start, summed.
    pub waited_secs: Option<u64>,
    /// The lead's gate runs of its head. This and the three after it are
    /// `None` for a run that started before its herd's first recorded gate run.
    pub gate_runs: Option<usize>,
    /// Gate runs after its first with a new head or base.
    pub regates: Option<usize>,
    pub gate_secs: Option<u64>,
    /// From each `done` to the lead's next gate start, start of a subagent
    /// whose description names the run's PR, or merge, before any later `done`.
    pub lead_wait_secs: Option<u64>,
}

#[derive(Debug, Serialize)]
pub struct Open {
    pub name: String,
    pub template: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub attended: bool,
    pub started: String,
    pub so_far_secs: Option<u64>,
    pub tokens: Option<Usage>,
    /// As on [`Retired`], the open life counted.
    pub lives: Option<usize>,
    pub waited_secs: Option<u64>,
}

#[derive(Debug, Serialize)]
pub struct Summary {
    /// Retired members; open ones aren't summarized.
    pub members: usize,
    pub outcomes: Outcomes,
    /// The medians and maxima cover only merged runs.
    pub first_done: Spread,
    pub rounds_median: Option<f64>,
    pub merge_wait: Spread,
    pub total: Spread,
    /// Of the merged members whose tokens are known.
    pub in_median: Option<u64>,
    pub out_median: Option<u64>,
    pub gate_runs_median: Option<f64>,
    pub gate_runs_max: Option<usize>,
    pub gate_time: Spread,
    pub lead_wait: Spread,
}

/// Retired members by how their run ended.
#[derive(Debug, Default, Serialize)]
pub struct Outcomes {
    pub merged: usize,
    pub closed: usize,
    pub released: usize,
    pub retired: usize,
    /// Retired before retire recorded an outcome, or with one this version
    /// doesn't know.
    pub unrecorded: usize,
}

#[derive(Debug, Serialize)]
pub struct Spread {
    pub median_secs: Option<u64>,
    pub max_secs: Option<u64>,
}

/// Herds by name, from members with a herd; leads are left out.
pub fn stats(
    ledger: &dyn Ledger,
    mailboxes: &dyn Mailboxes,
    query: &Query,
) -> Result<(Vec<Herd>, Vec<String>)> {
    let mut by_herd: BTreeMap<String, Vec<AgentRecord>> = BTreeMap::new();
    let mut leads: BTreeMap<String, Vec<AgentRecord>> = BTreeMap::new();
    let runs = ledger.entries()?.into_values().flat_map(|mut record| {
        let earlier = std::mem::take(&mut record.earlier);
        earlier.into_iter().chain([record])
    });
    for record in runs {
        let Some(herd) = record.herd.clone() else {
            continue;
        };
        if query.herd.is_some_and(|h| h != herd) {
            continue;
        }
        if record.is_lead() {
            leads.entry(herd).or_default().push(record);
            continue;
        }
        if !query.window.is_open()
            && parse_time(&record.created).is_none_or(|created| !query.window.contains(created))
        {
            continue;
        }
        by_herd.entry(herd).or_default().push(record);
    }
    // A herd with only its lead in the window is shown if the lead spent tokens.
    for herd in leads.keys() {
        by_herd.entry(herd.clone()).or_default();
    }
    let mut warnings = vec![];
    let mut herds = vec![];
    for (herd, mut records) in by_herd {
        let records_were_empty = records.is_empty();
        let gates = query.gates.map(|gates| {
            let (runs, bad) = gates.read(&herd);
            warnings.extend(bad);
            runs
        });
        let recorded_since = gates
            .iter()
            .flatten()
            .filter_map(|run| parse_time(&run.started))
            .min();
        let lead_runs = leads.get(&herd).map_or(&[][..], Vec::as_slice);
        let lead_names: BTreeSet<&str> = lead_runs.iter().map(|r| r.name.as_str()).collect();
        let mut lead_entries = vec![];
        for name in lead_names {
            match mailboxes.history(name) {
                Ok((entries, bad)) => {
                    warnings.extend(bad);
                    lead_entries.extend(entries);
                }
                Err(e) => warnings.push(format!("{e:#}")),
            }
        }
        let reviews = reviews(&lead_entries);
        records.sort_by(|a, b| (&a.created, &a.name).cmp(&(&b.created, &b.name)));
        let mut lives = vec![];
        for record in records {
            let started = parse_time(&record.created);
            let retired_at = record.retired_at.as_deref().and_then(parse_time);
            let entries = match mailboxes.history(&record.name) {
                Ok((entries, bad)) => {
                    warnings.extend(bad);
                    Some(entries)
                }
                Err(e) => {
                    warnings.push(format!("{e:#}"));
                    None
                }
            };
            // A reused name's mailbox still holds its earlier life's entries.
            let life: Option<Vec<(SystemTime, Entry)>> = entries.map(|entries| {
                entries
                    .into_iter()
                    .filter_map(|e| Some((parse_time(&e.at)?, e)))
                    .filter(|(at, _)| started.is_none_or(|s| *at >= s))
                    // retired_at has whole seconds; mailbox times have nanos.
                    .filter(|(at, _)| retired_at.is_none_or(|r| *at < r + Duration::from_secs(1)))
                    .collect()
            });
            let recorded = life
                .iter()
                .flatten()
                .rev()
                .find_map(|(_, e)| match &e.body {
                    Body::Usage { models } => Some(models.clone()),
                    _ => None,
                });
            let tokens = recorded.or_else(|| {
                let (life, dir) = life.as_ref().zip(query.claude_dir)?;
                let run =
                    usage::sessions(life.iter().map(|(_, e)| e), record.session_id.as_deref());
                usage::of_sessions(dir, &run, &Window::default())
            });
            let attended = record.attended.is_some();
            if !record.retired {
                lives.push(Life::Open(Open {
                    attended,
                    so_far_secs: started.map(|s| secs_between(s, query.now)),
                    tokens,
                    lives: record.fold.then_some(1),
                    waited_secs: record.fold.then_some(0),
                    name: record.name,
                    template: record.template,
                    started: record.created,
                }));
                continue;
            }
            let dones: Option<Vec<SystemTime>> = life.as_ref().map(|life| {
                life.iter()
                    .filter(|(_, e)| matches!(e.body, Body::Done { .. }))
                    .map(|(at, _)| *at)
                    .collect()
            });
            let dones = dones.as_deref();
            // A run started before the record began may have gated unrecorded.
            let covered = recorded_since.is_some_and(|since| started.is_some_and(|s| s >= since));
            let in_life = |at: &SystemTime| {
                started.is_none_or(|s| *at >= s)
                    && retired_at.is_none_or(|r| *at < r + Duration::from_secs(1))
            };
            let own_gates: Vec<&GateRun> = match covered {
                true => gates
                    .iter()
                    .flatten()
                    .filter(|run| run.member.as_deref() == Some(record.name.as_str()))
                    .filter(|run| parse_time(&run.started).is_some_and(|at| in_life(&at)))
                    .collect(),
                false => vec![],
            };
            let pr = life
                .iter()
                .flatten()
                .rev()
                .find_map(|(_, e)| match &e.body {
                    Body::Done { text } => crate::github::first_pr_link(text),
                    _ => None,
                });
            let merged_at = retired_at.filter(|_| record.outcome == Some(Outcome::Merged));
            let mut actions: Vec<SystemTime> = own_gates
                .iter()
                .filter_map(|run| parse_time(&run.started))
                .chain(merged_at)
                .chain(
                    reviews
                        .iter()
                        .filter(|(_, number)| pr.as_ref().is_some_and(|pr| pr.number == *number))
                        .map(|(at, _)| *at),
                )
                .filter(in_life)
                .collect();
            actions.sort_unstable();
            let run = Retired {
                gate_runs: covered.then_some(own_gates.len()),
                regates: covered.then(|| {
                    own_gates
                        .windows(2)
                        .filter(|pair| {
                            (&pair[0].head, &pair[0].base_sha) != (&pair[1].head, &pair[1].base_sha)
                        })
                        .count()
                }),
                gate_secs: covered.then(|| {
                    own_gates
                        .iter()
                        .filter_map(|run| {
                            Some(secs_between(
                                parse_time(&run.started)?,
                                parse_time(&run.ended)?,
                            ))
                        })
                        .sum()
                }),
                lead_wait_secs: dones
                    .filter(|_| covered)
                    .and_then(|dones| lead_wait(dones, &actions)),
                first_done_secs: started
                    .zip(dones.and_then(<[_]>::first))
                    .map(|(s, d)| secs_between(s, *d)),
                rounds: dones.map(<[_]>::len),
                merge_wait_secs: dones
                    .and_then(<[_]>::last)
                    .zip(retired_at)
                    .map(|(d, r)| secs_between(*d, r)),
                total_secs: started.zip(retired_at).map(|(s, r)| secs_between(s, r)),
                tokens,
                outcome: record.outcome,
                lives: record.fold.then_some(1),
                waited_secs: record.fold.then_some(0),
                attended,
                name: record.name,
                template: record.template,
                started: record.created,
            };
            lives.push(Life::Retired(run, retired_at));
        }
        let (retired, open) = fold(lives);
        let lead_overhead = query.claude_dir.and_then(|dir| {
            let mut sessions: Vec<String> = lead_runs
                .iter()
                .filter_map(|r| r.session_id.clone())
                .chain(usage::sessions(&lead_entries, None))
                .collect();
            sessions.sort_unstable();
            sessions.dedup();
            usage::of_sessions(dir, &sessions, &query.window)
        });
        let lead_was_busy = lead_overhead.as_ref().is_some_and(|u| !u.is_empty());
        if records_were_empty && !lead_was_busy {
            continue;
        }
        let mut by_template: BTreeMap<(&Option<String>, bool), Vec<&Retired>> = BTreeMap::new();
        for run in &retired {
            by_template
                .entry((&run.template, run.attended))
                .or_default()
                .push(run);
        }
        let templates = by_template
            .into_iter()
            .map(|((template, attended), runs)| TemplateSummary {
                template: template.clone(),
                attended,
                summary: summarize(&runs),
            })
            .collect();
        let workers: Vec<&Retired> = retired.iter().filter(|r| !r.attended).collect();
        herds.push(Herd {
            herd,
            summary: summarize(&workers),
            templates,
            lead_overhead,
            retired,
            open,
        });
    }
    Ok((herds, warnings))
}

enum Life {
    /// With its retirement time.
    Retired(Retired, Option<SystemTime>),
    Open(Open),
}

/// The runs of `lives`, sorted by start: each released life of a fold run
/// folded into its name's next life.
fn fold(lives: Vec<Life>) -> (Vec<Retired>, Vec<Open>) {
    let mut held: BTreeMap<String, (Retired, Option<SystemTime>)> = BTreeMap::new();
    let (mut retired, mut open) = (vec![], vec![]);
    for life in lives {
        let name = match &life {
            Life::Retired(run, _) => &run.name,
            Life::Open(run) => &run.name,
        };
        let life = match held.remove(name) {
            Some((earlier, earlier_end)) => fold_into(earlier, earlier_end, life),
            None => life,
        };
        match life {
            Life::Retired(run, end)
                if run.lives.is_some() && run.outcome == Some(Outcome::Released) =>
            {
                held.insert(run.name.clone(), (run, end));
            }
            Life::Retired(run, _) => retired.push(run),
            Life::Open(run) => open.push(run),
        }
    }
    retired.extend(held.into_values().map(|(run, _)| run));
    retired.sort_by(|a, b| (&a.started, &a.name).cmp(&(&b.started, &b.name)));
    open.sort_by(|a, b| (&a.started, &a.name).cmp(&(&b.started, &b.name)));
    (retired, open)
}

/// `later` with `earlier`, which ended at `earlier_end`, folded in: its
/// start, and the lives' machine time and tokens summed.
fn fold_into(earlier: Retired, earlier_end: Option<SystemTime>, later: Life) -> Life {
    let lives = |later: Option<usize>| Some(earlier.lives.unwrap_or(1) + later.unwrap_or(1));
    let waited = |later_started: &str, later_waited: Option<u64>| {
        let gap = secs_between(earlier_end?, parse_time(later_started)?);
        Some(earlier.waited_secs? + gap + later_waited.unwrap_or(0))
    };
    match later {
        Life::Open(later) => Life::Open(Open {
            so_far_secs: plus(earlier.total_secs, later.so_far_secs),
            tokens: sum_usage(&earlier.tokens, &later.tokens),
            lives: lives(later.lives),
            waited_secs: waited(&later.started, later.waited_secs),
            started: earlier.started,
            ..later
        }),
        Life::Retired(later, end) => Life::Retired(
            Retired {
                first_done_secs: earlier
                    .first_done_secs
                    .or_else(|| plus(earlier.total_secs, later.first_done_secs)),
                rounds: plus(earlier.rounds, later.rounds),
                total_secs: plus(earlier.total_secs, later.total_secs),
                tokens: sum_usage(&earlier.tokens, &later.tokens),
                gate_runs: plus(earlier.gate_runs, later.gate_runs),
                regates: plus(earlier.regates, later.regates),
                gate_secs: plus(earlier.gate_secs, later.gate_secs),
                // A covered life's `None` means the lead had nothing to act on.
                lead_wait_secs: plus(earlier.gate_runs, later.gate_runs).and_then(|_| {
                    match (earlier.lead_wait_secs, later.lead_wait_secs) {
                        (None, None) => None,
                        (a, b) => Some(a.unwrap_or(0) + b.unwrap_or(0)),
                    }
                }),
                lives: lives(later.lives),
                waited_secs: waited(&later.started, later.waited_secs),
                started: earlier.started,
                ..later
            },
            end,
        ),
    }
}

/// `None` when either is unknown.
fn plus<T: std::ops::Add<Output = T>>(a: Option<T>, b: Option<T>) -> Option<T> {
    Some(a? + b?)
}

fn sum_usage(a: &Option<Usage>, b: &Option<Usage>) -> Option<Usage> {
    let (mut sum, b) = (a.clone()?, b.as_ref()?);
    for (model, tokens) in b {
        sum.entry(model.clone()).or_default().add(tokens);
    }
    Some(sum)
}

/// When the lead started each subagent whose description names a PR, and its number.
fn reviews(lead_entries: &[Entry]) -> Vec<(SystemTime, u64)> {
    lead_entries
        .iter()
        .filter_map(|e| {
            let Body::SubagentStart(subagent) = &e.body else {
                return None;
            };
            let description = subagent
                .description
                .clone()
                .or_else(|| crate::subagent_hook::description(subagent.meta.as_deref()?))?;
            Some((parse_time(&e.at)?, crate::github::named_pr(&description)?))
        })
        .collect()
}

/// From the earliest of sorted `dones` the lead hasn't yet acted on to the first of
/// sorted `actions` at or after it, summed; `None` when it acted on none.
fn lead_wait(dones: &[SystemTime], actions: &[SystemTime]) -> Option<u64> {
    let mut waits: BTreeMap<SystemTime, SystemTime> = BTreeMap::new();
    for done in dones {
        if let Some(acted) = actions.iter().find(|at| *at >= done) {
            waits.entry(*acted).or_insert(*done);
        }
    }
    (!waits.is_empty()).then(|| {
        waits
            .iter()
            .map(|(acted, done)| secs_between(*done, *acted))
            .sum()
    })
}

fn summarize(retired: &[&Retired]) -> Summary {
    let mut outcomes = Outcomes::default();
    for run in retired {
        *match &run.outcome {
            Some(Outcome::Merged) => &mut outcomes.merged,
            Some(Outcome::Closed) => &mut outcomes.closed,
            Some(Outcome::Released) => &mut outcomes.released,
            Some(Outcome::Retired) => &mut outcomes.retired,
            None | Some(Outcome::Unknown(_)) => &mut outcomes.unrecorded,
        } += 1;
    }
    let merged = || {
        retired
            .iter()
            .filter(|r| r.outcome == Some(Outcome::Merged))
    };
    let spread = |column: fn(&Retired) -> Option<u64>| {
        let mut values: Vec<u64> = merged().filter_map(|r| column(r)).collect();
        values.sort_unstable();
        Spread {
            median_secs: median(&values).map(|m| m.round() as u64),
            max_secs: values.last().copied(),
        }
    };
    let mut gate_runs: Vec<u64> = merged()
        .filter_map(|r| r.gate_runs)
        .map(|n| n as u64)
        .collect();
    gate_runs.sort_unstable();
    let mut rounds: Vec<u64> = merged()
        .filter_map(|r| r.rounds.filter(|&n| n > 0))
        .map(|n| n as u64)
        .collect();
    rounds.sort_unstable();
    let token_median = |side: fn(&usage::Tokens) -> u64| {
        let mut values: Vec<u64> = merged()
            .filter_map(|r| r.tokens.as_ref())
            .map(|t| side(&usage::total(t)))
            .collect();
        values.sort_unstable();
        median(&values).map(|m| m.round() as u64)
    };
    Summary {
        in_median: token_median(usage::Tokens::read),
        out_median: token_median(|t| t.output),
        members: retired.len(),
        outcomes,
        first_done: spread(|r| r.first_done_secs),
        rounds_median: median(&rounds),
        merge_wait: spread(|r| r.merge_wait_secs),
        total: spread(|r| r.total_secs),
        gate_runs_median: median(&gate_runs),
        gate_runs_max: gate_runs.last().map(|&n| n as usize),
        gate_time: spread(|r| r.gate_secs),
        lead_wait: spread(|r| r.lead_wait_secs),
    }
}

/// Of sorted `values`; the mean of the middle two for an even count.
fn median(values: &[u64]) -> Option<f64> {
    let mid = values.len() / 2;
    match values.len() {
        0 => None,
        n if n % 2 == 1 => Some(values[mid] as f64),
        _ => Some((values[mid - 1] + values[mid]) as f64 / 2.0),
    }
}

fn secs_between(from: SystemTime, to: SystemTime) -> u64 {
    to.duration_since(from).unwrap_or(Duration::ZERO).as_secs()
}

fn parse_time(at: &str) -> Option<SystemTime> {
    humantime::parse_rfc3339_weak(at).ok()
}

/// `--since` and `--until`: a date, `2026-11-01`, meaning midnight UTC, or an
/// RFC 3339 time with `Z` or a `±HH:MM` offset.
pub fn parse_since(value: &str) -> Result<SystemTime> {
    parse_moment(
        value,
        "a date (2026-11-01) or RFC 3339 time (2026-11-01T12:00:00Z)",
    )
}

/// [`parse_since`], erring that `value` is not `accepted`.
pub fn parse_moment(value: &str, accepted: &str) -> Result<SystemTime> {
    let invalid = || anyhow!("{value:?} is not {accepted}");
    if value.len() == 10 {
        return humantime::parse_rfc3339(&format!("{value}T00:00:00Z")).map_err(|_| invalid());
    }
    if is_zoneless_time(value) {
        bail!("{value:?} has no zone; add Z or an offset such as +05:00");
    }
    let (local, offset) = split_offset(value).ok_or_else(invalid)?;
    // The weak parser would also take, and ignore, a zone left on `local`.
    if !is_zoneless_time(local) {
        return Err(invalid());
    }
    let at = humantime::parse_rfc3339_weak(local).map_err(|_| invalid())?;
    match offset < 0 {
        true => Ok(at + Duration::from_secs(offset.unsigned_abs())),
        false => Ok(at - Duration::from_secs(offset as u64)),
    }
}

/// `YYYY-MM-DD[T ]hh:mm:ss`, with an optional `.d+` fraction.
fn is_zoneless_time(value: &str) -> bool {
    let b = value.as_bytes();
    let digits = |from: usize, to: usize| b[from..to].iter().all(u8::is_ascii_digit);
    b.len() >= 19
        && digits(0, 4)
        && b[4] == b'-'
        && digits(5, 7)
        && b[7] == b'-'
        && digits(8, 10)
        && matches!(b[10], b'T' | b' ')
        && digits(11, 13)
        && b[13] == b':'
        && digits(14, 16)
        && b[16] == b':'
        && digits(17, 19)
        && match &b[19..] {
            [] => true,
            [b'.', fraction @ ..] => {
                !fraction.is_empty() && fraction.iter().all(u8::is_ascii_digit)
            }
            _ => false,
        }
}

/// The time without its `Z` or `±HH:MM`, and the offset east of UTC in seconds.
fn split_offset(value: &str) -> Option<(&str, i64)> {
    if let Some(local) = value.strip_suffix(['Z', 'z']) {
        return Some((local, 0));
    }
    let split = value.len().checked_sub(6)?;
    let (local, offset) = (value.get(..split)?, value.get(split..)?.as_bytes());
    let sign = match offset[0] {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let two_digits = |at: usize| {
        let pair = &offset[at..at + 2];
        pair.iter()
            .all(u8::is_ascii_digit)
            .then(|| i64::from((pair[0] - b'0') * 10 + pair[1] - b'0'))
    };
    let (hours, minutes) = (two_digits(1)?, two_digits(4)?);
    if offset[3] != b':' || hours > 23 || minutes > 59 {
        return None;
    }
    Some((local, sign * (hours * 3600 + minutes * 60)))
}

pub fn render(herds: &[Herd]) -> String {
    let mut out = String::new();
    for (i, herd) in herds.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.push_str(&format!("herd {}\n", herd.herd));
        if !herd.retired.is_empty() {
            let mut rows = vec![cells(&[
                "member",
                "template",
                "started (UTC)",
                "first done",
                "rounds",
                "merge wait",
                "total",
                "gates",
                "re-gates",
                "gate time",
                "lead wait",
                "in",
                "out",
                "lives",
                "waited",
                "outcome",
            ])];
            rows.extend(herd.retired.iter().map(|r| {
                vec![
                    marked(&r.name, r.attended),
                    template(&r.template),
                    minute(&r.started),
                    duration(r.first_done_secs),
                    number(r.rounds),
                    duration(r.merge_wait_secs),
                    duration(r.total_secs),
                    number(r.gate_runs),
                    number(r.regates),
                    duration(r.gate_secs),
                    duration(r.lead_wait_secs),
                    count(r.tokens.as_ref().map(|t| usage::total(t).read())),
                    count(r.tokens.as_ref().map(|t| usage::total(t).output)),
                    number(r.lives),
                    duration(r.waited_secs),
                    r.outcome.as_ref().map_or("-", Outcome::as_str).to_string(),
                ]
            }));
            out.push_str(&table(&rows));
        }
        out.push_str(&format!("  summary: {}\n", summary_line(&herd.summary)));
        for t in &herd.templates {
            out.push_str(&format!(
                "  template {}: {}\n",
                marked(&template(&t.template), t.attended),
                summary_line(&t.summary)
            ));
        }
        let lead = herd.lead_overhead.as_ref().map(usage::total);
        out.push_str(&format!(
            "  lead overhead: in {}, out {}\n",
            count(lead.map(|t| t.read())),
            count(lead.map(|t| t.output)),
        ));
        if !herd.open.is_empty() {
            let mut rows = vec![cells(&[
                "open",
                "template",
                "started (UTC)",
                "so far",
                "in",
                "out",
                "lives",
                "waited",
            ])];
            rows.extend(herd.open.iter().map(|o| {
                vec![
                    marked(&o.name, o.attended),
                    template(&o.template),
                    minute(&o.started),
                    duration(o.so_far_secs),
                    count(o.tokens.as_ref().map(|t| usage::total(t).read())),
                    count(o.tokens.as_ref().map(|t| usage::total(t).output)),
                    number(o.lives),
                    duration(o.waited_secs),
                ]
            }));
            out.push_str(&table(&rows));
        }
    }
    out
}

fn summary_line(s: &Summary) -> String {
    let spread = |label: &str, spread: &Spread| {
        format!(
            "{label} median {}, max {}",
            duration(spread.median_secs),
            duration(spread.max_secs)
        )
    };
    let rounds = s.rounds_median.map_or("-".to_string(), |m| format!("{m}"));
    let gates = s
        .gate_runs_median
        .map_or("-".to_string(), |m| format!("{m}"));
    let others = [
        ("closed", s.outcomes.closed),
        ("released", s.outcomes.released),
        ("retired", s.outcomes.retired),
        ("unrecorded", s.outcomes.unrecorded),
    ];
    let outcomes: String = others
        .iter()
        .filter(|(_, count)| *count > 0)
        .map(|(label, count)| format!(", {count} {label}"))
        .collect();
    format!(
        "{} members: {} merged{outcomes}; {}; rounds median {rounds}; {}; {}; in median {}; out median {}; \
         gates median {gates}, max {}; {}; {}",
        s.members,
        s.outcomes.merged,
        spread("first done", &s.first_done),
        spread("merge wait", &s.merge_wait),
        spread("total", &s.total),
        count(s.in_median),
        count(s.out_median),
        number(s.gate_runs_max),
        spread("gate time", &s.gate_time),
        spread("lead wait", &s.lead_wait),
    )
}

fn cells(texts: &[&str]) -> Vec<String> {
    texts.iter().map(|t| t.to_string()).collect()
}

/// Two-space indented, columns padded to their widest cell.
fn table(rows: &[Vec<String>]) -> String {
    let columns = rows.first().map_or(0, Vec::len);
    let widths: Vec<usize> = (0..columns)
        .map(|c| rows.iter().map(|r| r[c].chars().count()).max().unwrap_or(0))
        .collect();
    let mut out = String::new();
    for row in rows {
        let line: Vec<String> = row
            .iter()
            .zip(&widths)
            .map(|(cell, width)| format!("{cell:width$}"))
            .collect();
        out.push_str(&format!("  {}\n", line.join("  ").trim_end()));
    }
    out
}

/// `<name> (attended)` for an attended run or template.
fn marked(name: &str, attended: bool) -> String {
    match attended {
        true => format!("{name} (attended)"),
        false => name.to_string(),
    }
}

fn template(template: &Option<String>) -> String {
    template.clone().unwrap_or_else(|| "-".into())
}

/// `2026-11-01 00:00` from an RFC 3339 time.
fn minute(at: &str) -> String {
    match (at.get(..10), at.get(11..16)) {
        (Some(day), Some(minute)) => format!("{day} {minute}"),
        _ => at.to_string(),
    }
}

/// `1d03h`, `2h05m` or `7m`; `-` when unknown.
fn duration(secs: Option<u64>) -> String {
    let Some(secs) = secs else {
        return "-".into();
    };
    let (days, hours, minutes) = (secs / 86_400, secs / 3_600 % 24, secs / 60 % 60);
    match (days, hours) {
        (0, 0) => format!("{minutes}m"),
        (0, _) => format!("{hours}h{minutes:02}m"),
        _ => format!("{days}d{hours:02}h"),
    }
}

fn number(n: Option<usize>) -> String {
    n.map_or("-".to_string(), |n| n.to_string())
}

/// `950`, `12.3k` or `4.5M` tokens; `-` when unknown.
fn count(tokens: Option<u64>) -> String {
    match tokens {
        None => "-".into(),
        Some(n) if n < 1_000 => n.to_string(),
        Some(n) if n < 999_950 => format!("{:.1}k", n as f64 / 1e3),
        Some(n) => format!("{:.1}M", n as f64 / 1e6),
    }
}
