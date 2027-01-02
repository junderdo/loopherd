//! A served herd's state, one JSON object keyed by sub-store, and the events
//! that change it: the fold `serve` builds each herd's log with, and what it
//! diffs the desktop's files against (D277, `docs/protocol.md` "Events").

pub mod mailboxes;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::{Duration, SystemTime};

use anyhow::Result;
use serde_json::{Map, Value, json};

use crate::authority::{Authority, Herds};
use crate::herd_log::Event;
use crate::ledger::AgentRecord;
use crate::report::{MailboxVersion, Mailboxes, MarkListing};
use crate::shepherd_mail;

/// The state of a herd that holds nothing yet.
pub fn empty() -> Value {
    json!({
        "herd": null,
        "publisher": null,
        "ledger": {},
        "mailboxes": {},
        "mailbox_cuts": {},
        "mailbox_sizes": {},
        "marks": {},
        "paused": null,
        "gates": [],
        "handoffs": {},
        "panes": {},
        "pane_sessions": {},
        "loop": {"out_of_work": null, "merged": {}},
        "hosts": {},
        "waiting": {},
        "reservations": {},
        "shepherd_messages": [],
        "shepherd_replies": [],
        "shepherd_size": null,
    })
}

/// How long a machine may take to record the member it reserved a name for:
/// until then its reservation can't be cleared, and after it no longer binds
/// that machine itself (D417).
const RESERVATION_LIFETIME: Duration = Duration::from_secs(30 * 60);

/// A name reserved with no member recorded for it since.
pub struct Reservation<'a> {
    pub member: &'a str,
    pub host: &'a str,
    pub at: &'a str,
    /// Whether `host` may still be starting the member.
    pub live: bool,
    /// Whether `at` is still to come, so a machine's clock is wrong and the
    /// reservation's age can't be told.
    pub dated_ahead: bool,
}

/// `member`'s reservation in `state`, as it stands at `now`.
pub fn reservation<'a>(
    state: &'a Value,
    member: &'a str,
    now: SystemTime,
) -> Option<Reservation<'a>> {
    let reservation = &state["reservations"][member];
    let host = reservation["host"].as_str()?;
    let at = reservation["at"].as_str().unwrap_or("an unknown time");
    Some(Reservation::new(member, host, at, now))
}

/// Whether a reservation made `at` may still be starting its member at `now`.
fn is_live(at: &str, now: SystemTime) -> bool {
    humantime::parse_rfc3339(at).is_ok_and(|at| {
        let apart = match now.duration_since(at) {
            Ok(apart) => apart,
            Err(ahead) => ahead.duration(),
        };
        apart < RESERVATION_LIFETIME
    })
}

fn is_ahead(at: &str, now: SystemTime) -> bool {
    humantime::parse_rfc3339(at).is_ok_and(|at| at > now)
}

/// Whether `body` would end a reservation still live at `now`, or dated after
/// it. The fold ends only the one whose `at` the body names, so the body
/// alone tells.
pub fn clears_too_soon(body: &Value, now: SystemTime) -> bool {
    body["kind"] == "reservation.cleared"
        && body["at"]
            .as_str()
            .is_some_and(|at| is_live(at, now) || is_ahead(at, now))
}

impl<'a> Reservation<'a> {
    /// `host`'s of `member`, made `at`, as it stands at `now`.
    pub fn new(member: &'a str, host: &'a str, at: &'a str, now: SystemTime) -> Self {
        Reservation {
            member,
            host,
            at,
            live: is_live(at, now),
            dated_ahead: is_ahead(at, now),
        }
    }

    /// Who holds the name, with how to free it once `host` looks to have
    /// given up on it.
    pub fn holder(&self) -> String {
        let Reservation {
            member, host, at, ..
        } = self;
        match self.live {
            true => host.to_string(),
            false => format!(
                "{host} since {at} with no member recorded; if it isn't running there, the \
                 shepherd or the human clears it with `loopherd release {member}`"
            ),
        }
    }
}

/// The body that ends `member`'s reservation in `state`, and no later one.
pub fn reservation_cleared(state: &Value, member: &str) -> Value {
    let reservation = &state["reservations"][member];
    json!({
        "kind": "reservation.cleared", "member": member,
        "host": reservation["host"], "at": reservation["at"],
    })
}

/// Folds one event into a herd's state. A kind it doesn't know changes nothing.
pub fn fold(state: &mut Value, event: &Event) {
    if !state.is_object() {
        *state = empty();
    }
    mailboxes::cut_unlimited(state);
    let body = &event.body;
    let member = body["member"].as_str().unwrap_or_default();
    match body["kind"].as_str().unwrap_or_default() {
        "herd.defined" => {
            state["herd"] = json!({"definition": body["definition"], "prompts": body["prompts"]})
        }
        "herd.removed" => state["herd"] = Value::Null,
        "ledger.member_set" => {
            // Another member of the name: the last one's merge isn't its.
            if state["ledger"][member]["created"] != body["record"]["created"] {
                remove(&mut state["loop"]["merged"], member);
            }
            state["ledger"][member] = body["record"].clone();
            remove(&mut state["reservations"], member);
            if is_retired(state, member) {
                remove(&mut state["waiting"], member);
                remove(&mut state["loop"]["merged"], member);
                mailboxes::retired(state, member);
            }
        }
        "ledger.member_removed" => {
            let others = [
                "ledger",
                "marks",
                "handoffs",
                "panes",
                "pane_sessions",
                "waiting",
            ];
            for store in others.into_iter().chain(mailboxes::STORES) {
                remove(&mut state[store], member);
            }
            remove(&mut state["loop"]["merged"], member);
        }
        "mailbox.appended" => mailboxes::append(state, member, &body["index"], &body["entry"]),
        "marks.set" => state["marks"][member][mark_of(body)] = body["text"].clone(),
        "marks.removed" => {
            remove(&mut state["marks"][member], mark_of(body));
            if state["marks"][member]
                .as_object()
                .is_some_and(Map::is_empty)
            {
                remove(&mut state["marks"], member);
            }
        }
        "paused.set" => state["paused"] = json!({"since": body["since"], "reason": body["reason"]}),
        "paused.cleared" => state["paused"] = Value::Null,
        "gates.recorded" => put_at(&mut state["gates"], &body["index"], &body["run"]),
        "gates.trimmed" => {
            if let Some(runs) = state["gates"].as_array_mut() {
                let count = body["count"].as_u64().unwrap_or_default() as usize;
                runs.drain(..count.min(runs.len()));
            }
        }
        "handoff.written" => state["handoffs"][member] = json!({"written_at": body["written_at"]}),
        "handoff.set_aside" => remove(&mut state["handoffs"], member),
        "pane.state" => {
            state["panes"][member] = body["state"].clone();
            match &body["session"] {
                Value::Null => remove(&mut state["pane_sessions"], member),
                session => state["pane_sessions"][member] = session.clone(),
            }
        }
        LOOP_STATE => fold_loop(state, event),
        "host.state" => {
            let host = body["host"].as_str().unwrap_or_default();
            let mut link = json!({"connected": body["connected"], "since": body["since"]});
            if body["out_of_date"] == true {
                link["out_of_date"] = json!(true);
            }
            state["hosts"][host] = link
        }
        "wait.set" if !is_retired(state, member) => {
            state["waiting"][member] = json!({"step": body["step"], "host": body["host"]})
        }
        "wait.cleared" => remove(&mut state["waiting"], member),
        "reservation" => {
            state["reservations"][member] =
                json!({"card": body["card"], "host": body["host"], "at": body["at"]})
        }
        "reservation.cleared" => {
            let reservation = &state["reservations"][member];
            if reservation["host"] == body["host"] && reservation["at"] == body["at"] {
                remove(&mut state["reservations"], member);
            }
        }
        _ => {}
    }
    shepherd_mail::fold(state, event);
}

/// Folds a [`LOOP_STATE`] event, keeping its `seq` so that a watch which
/// missed it can tell. One of a `line` this doesn't know changes nothing.
fn fold_loop(state: &mut Value, event: &Event) {
    let body = &event.body;
    let member = body["member"].as_str().unwrap_or_default();
    match body["line"].as_str().unwrap_or_default() {
        "out_of_work" => {
            state["loop"]["out_of_work"] = match body["on"] == true {
                true => json!({
                    "newest_member": body["newest_member"],
                    "refused": body["refused"],
                    "seq": event.seq,
                }),
                false => Value::Null,
            }
        }
        "merged" if state["ledger"][member].is_object() && !is_retired(state, member) => {
            state["loop"]["merged"][member] = json!({"prs": body["prs"], "seq": event.seq})
        }
        _ => {}
    }
}

fn is_retired(state: &Value, member: &str) -> bool {
    state["ledger"][member]["retired"] == true
}

fn mark_of(body: &Value) -> &str {
    body["mark"].as_str().unwrap_or_default()
}

fn remove(object: &mut Value, key: &str) {
    if let Some(object) = object.as_object_mut() {
        object.remove(key);
    }
}

/// Puts `item` at `index` of `list`, dropping what was there and after it.
fn put_at(list: &mut Value, index: &Value, item: &Value) {
    if !list.is_array() {
        *list = json!([]);
    }
    let items = list.as_array_mut().expect("made an array above");
    items.truncate(index.as_u64().unwrap_or(u64::MAX) as usize);
    items.push(item.clone());
}

/// What one pass reads once, however many herds it observes: the ledger, and
/// which marks there are.
pub struct Observer<'a> {
    authority: &'a dyn Authority,
    home: &'a Path,
    members: BTreeMap<String, AgentRecord>,
    marks: MarkListing,
}

/// The mailboxes earlier passes read, each used again while its files' sizes
/// and times stay the same.
#[derive(Default)]
pub struct MailboxCache(BTreeMap<String, (MailboxVersion, Value)>);

impl MailboxCache {
    /// `name`'s entries. One whose older file couldn't be read is never kept,
    /// as its files may look the same once they can be.
    fn entries(&mut self, mailboxes: &dyn Mailboxes, name: &str) -> Result<Value> {
        let version = mailboxes.version(name).ok();
        if let Some((read_at, entries)) = self.0.get(name)
            && Some(read_at) == version.as_ref()
        {
            return Ok(entries.clone());
        }
        self.0.remove(name);
        let (entries, skipped) = mailboxes.history(name)?;
        let entries = serde_json::to_value(entries)?;
        if let Some(version) = version
            && skipped.unreadable_flat_file.is_none()
        {
            self.0.insert(name.into(), (version, entries.clone()));
        }
        Ok(entries)
    }

    fn forget_all_but(&mut self, members: &BTreeMap<String, AgentRecord>) {
        self.0.retain(|name, _| members.contains_key(name));
    }
}

impl<'a> Observer<'a> {
    pub fn new(authority: &'a dyn Authority, home: &'a Path) -> Result<Self> {
        Ok(Observer {
            authority,
            home,
            members: authority.ledger().entries()?,
            marks: authority.mailboxes().marks().listing()?,
        })
    }

    /// `herd`'s stores as they are now, in the fold's shape, without `panes`,
    /// which herdr has. Locks and the shepherd record are never read, and a
    /// handoff is only when it was written.
    pub fn observe(&self, herd: &str, cache: &mut MailboxCache) -> Result<Value> {
        cache.forget_all_but(&self.members);
        let authority = self.authority;
        let mut state = empty();
        state["herd"] = definition(authority.herds(), herd, self.home)?;
        let mailboxes = authority.mailboxes();
        let marks = mailboxes.marks();
        let members = self.members.iter();
        for (name, record) in members.filter(|(_, r)| r.herd.as_deref() == Some(herd)) {
            state["ledger"][name] = serde_json::to_value(record)?;
            let entries = cache.entries(mailboxes, name)?;
            if !items(&entries).is_empty() {
                state["mailboxes"][name] = entries;
            }
            for kind in self.marks.kinds(name) {
                if let Some(text) = marks.read(name, &kind)? {
                    state["marks"][name][kind] = text.into();
                }
            }
            let handoffs = authority.handoffs();
            let written = handoffs.find(name).map(|h| handoffs.written_at(&h));
            if let Some(at) = written.transpose()?.flatten() {
                state["handoffs"][name] = json!({"written_at": timestamp(at)});
            }
        }
        if let Some(pause) = authority.paused().read(herd).pause() {
            state["paused"] = json!({"since": pause.since, "reason": pause.reason});
        }
        state["gates"] = serde_json::to_value(authority.gates().read(herd).0)?;
        Ok(state)
    }
}

/// One herd's stores as they are now, for a caller that keeps nothing between readings.
#[cfg(test)]
pub fn observe(authority: &dyn Authority, herd: &str, home: &Path) -> Result<Value> {
    Observer::new(authority, home)?.observe(herd, &mut MailboxCache::default())
}

fn timestamp(at: SystemTime) -> String {
    humantime::format_rfc3339_nanos(at).to_string()
}

/// The definition and the prompt files its lead and templates name, each by
/// its `prompt_file` as written; `null` when `herd` has no definition.
fn definition(herds: &dyn Herds, herd: &str, home: &Path) -> Result<Value> {
    if !herds.defines(herd)? {
        return Ok(Value::Null);
    }
    let text = herds.read(herd)?;
    let mut prompts = Map::new();
    for file in prompt_files(&text) {
        let path = crate::herd::expand_home(&file, home);
        if let Ok(prompt) = herds.read_prompt(&path) {
            prompts.insert(file, prompt.into());
        }
    }
    Ok(json!({"definition": text, "prompts": prompts}))
}

/// All the text `herd`'s publisher sends of its definition and prompt files.
pub fn defined_text(herds: &dyn Herds, herd: &str, home: &Path) -> String {
    let defined = definition(herds, herd, home).unwrap_or_default();
    let prompts = defined["prompts"].as_object().into_iter().flatten();
    let prompts = prompts.flat_map(|(file, text)| [Some(file.as_str()), text.as_str()]);
    let texts = [defined["definition"].as_str()].into_iter().chain(prompts);
    texts.flatten().collect::<Vec<_>>().join("\n")
}

fn prompt_files(definition: &str) -> Vec<String> {
    let Ok(table) = definition.parse::<toml::Table>() else {
        return vec![];
    };
    let named = |t: &toml::Value| t.get("prompt_file")?.as_str().map(str::to_string);
    let templates = table.get("template").and_then(toml::Value::as_table);
    let mut files: Vec<String> = templates
        .into_iter()
        .flat_map(|t| t.values())
        .filter_map(named)
        .chain(table.get("lead").and_then(named))
        .collect();
    files.sort();
    files.dedup();
    files
}

/// The kind of a herd's loop lines, which its publishing machine's checks find (D514).
pub const LOOP_STATE: &str = "loop.state";

/// The kinds of event [`diff`] makes, which only a herd's publisher writes.
const PUBLISHED_KINDS: [&str; 15] = [
    "herd.defined",
    "herd.removed",
    "ledger.member_set",
    "ledger.member_removed",
    "mailbox.appended",
    "marks.set",
    "marks.removed",
    "paused.set",
    "paused.cleared",
    "gates.recorded",
    "gates.trimmed",
    "handoff.written",
    "handoff.set_aside",
    "pane.state",
    LOOP_STATE,
];

pub fn is_published(kind: &str) -> bool {
    PUBLISHED_KINDS.contains(&kind)
}

/// The event bodies that fold `folded` into `observed`, in the order they
/// apply. A mailbox that only shrank has no event, so it stays as folded.
pub fn diff(folded: &Value, observed: &Value) -> Vec<Value> {
    let blank = empty();
    let folded = if folded.is_object() { folded } else { &blank };
    let mut bodies = vec![];
    if folded["herd"] != observed["herd"] {
        bodies.push(match &observed["herd"] {
            Value::Null => json!({"kind": "herd.removed"}),
            herd => json!({
                "kind": "herd.defined",
                "definition": herd["definition"],
                "prompts": herd["prompts"],
            }),
        });
    }
    // Before the members, so no reader sees a paused herd's members without the pause.
    if folded["paused"] != observed["paused"] {
        bodies.push(match &observed["paused"] {
            Value::Null => json!({"kind": "paused.cleared"}),
            pause => {
                json!({"kind": "paused.set", "since": pause["since"], "reason": pause["reason"]})
            }
        });
    }
    for (member, record) in entries(&observed["ledger"]) {
        if folded["ledger"][member] != *record {
            bodies.push(json!({"kind": "ledger.member_set", "member": member, "record": record}));
        }
        let appended = appended(
            mailboxes::start(folded, member),
            &folded["mailboxes"][member],
            &observed["mailboxes"][member],
        );
        bodies.extend(appended.map(|(index, entry)| {
            json!({"kind": "mailbox.appended", "member": member, "index": index, "entry": entry})
        }));
        bodies.extend(marks(
            member,
            &folded["marks"][member],
            &observed["marks"][member],
        ));
        let (was, is) = (&folded["handoffs"][member], &observed["handoffs"][member]);
        match (was == is, is) {
            (true, _) => {}
            (false, Value::Null) => {
                bodies.push(json!({"kind": "handoff.set_aside", "member": member}))
            }
            (false, handoff) => bodies.push(json!({
                "kind": "handoff.written",
                "member": member,
                "written_at": handoff["written_at"],
            })),
        }
        let pane = &observed["panes"][member];
        let session = &observed["pane_sessions"][member];
        let changed =
            folded["panes"][member] != *pane || folded["pane_sessions"][member] != *session;
        if !pane.is_null() && changed {
            let mut body = json!({"kind": "pane.state", "member": member, "state": pane});
            if !session.is_null() {
                body["session"] = session.clone();
            }
            bodies.push(body);
        }
    }
    bodies.extend(gate_runs(&folded["gates"], &observed["gates"]));
    for (member, _) in entries(&folded["ledger"]) {
        if observed["ledger"][member].is_null() {
            bodies.push(json!({"kind": "ledger.member_removed", "member": member}));
        }
    }
    // Last, so an authority that refuses the kind holds back nothing else.
    bodies.extend(loop_changes(&folded["loop"], &observed["loop"]));
    bodies
}

/// The event bodies left to send of the removal of the herd `folded`, none
/// once all of it is gone. They begin with `herd.removed`, so one stopped
/// partway has some left though its herd is `null`.
pub fn removal(folded: &Value) -> Vec<Value> {
    diff(folded, &empty())
}

/// The loop lines that began or ended. A `merged` never ends before its member does.
fn loop_changes(folded: &Value, observed: &Value) -> Vec<Value> {
    let mut bodies = vec![];
    if folded["out_of_work"] != observed["out_of_work"] {
        bodies.push(match &observed["out_of_work"] {
            Value::Null => json!({"kind": LOOP_STATE, "line": "out_of_work", "on": false}),
            out => json!({
                "kind": LOOP_STATE, "line": "out_of_work", "on": true,
                "newest_member": out["newest_member"], "refused": out["refused"],
            }),
        });
    }
    let merged = entries(&observed["merged"])
        .filter(|(member, merged)| folded["merged"][member.as_str()] != **merged);
    bodies.extend(merged.map(|(member, merged)| {
        json!({"kind": LOOP_STATE, "line": "merged", "member": member, "prs": merged["prs"]})
    }));
    bodies
}

fn entries(object: &Value) -> impl Iterator<Item = (&String, &Value)> {
    object.as_object().into_iter().flatten()
}

fn items(list: &Value) -> &[Value] {
    list.as_array().map(Vec::as_slice).unwrap_or_default()
}

/// `observed`'s entries from the first that differs from `folded`'s, with
/// their indexes. `folded` holds those from `start` on, so only they are
/// compared; an `observed` that ends before it is another mailbox, sent whole.
fn appended<'a>(
    start: usize,
    folded: &Value,
    observed: &'a Value,
) -> impl Iterator<Item = (usize, &'a Value)> {
    let (was, is) = (items(folded), items(observed));
    let same = match is.get(start..) {
        Some(is) => start + was.iter().zip(is).take_while(|(a, b)| a == b).count(),
        None => 0,
    };
    is.iter().enumerate().skip(same)
}

/// Tells which events of a [`diff`] must be the only one on its way to a log
/// that held `folded`. The others may go up together though the log may refuse
/// one and take those behind it: what then lacks is in the next diff, and the
/// state comes out the same.
pub struct Order<'a> {
    folded: &'a Value,
    /// The mailboxes an event asked about appended to.
    appended: BTreeSet<String>,
    weight: mailboxes::Weight,
    /// How many gate runs the log holds.
    gates: usize,
}

impl<'a> Order<'a> {
    pub fn of(folded: &'a Value) -> Order<'a> {
        Order {
            folded,
            appended: BTreeSet::new(),
            weight: mailboxes::Weight::of(folded),
            gates: items(&folded["gates"]).len(),
        }
    }

    /// Whether `body`, the event after those asked about, goes alone.
    pub fn alone(&mut self, body: &Value) -> bool {
        let member = body["member"].as_str().unwrap_or_default();
        let index = body["index"].as_u64().unwrap_or_default() as usize;
        let alone = match body["kind"].as_str().unwrap_or_default() {
            // One put over others the log holds drops them. Those behind it
            // would stand beside what it was to drop.
            "mailbox.appended" => {
                self.weight.add(member, &body["entry"]);
                self.appended.insert(member.into()) && index < mailboxes::end(self.folded, member)
            }
            "gates.trimmed" => {
                let count = body["count"].as_u64().unwrap_or_default() as usize;
                self.gates = self.gates.saturating_sub(count);
                true
            }
            "gates.recorded" => index < std::mem::take(&mut self.gates),
            // A retired member's mailbox drops the question open where it is cut.
            "ledger.member_set" => {
                is_retired(self.folded, member) && body["record"]["retired"] != true
            }
            _ => false,
        };
        // Past the herd's limit, what the log drops hangs on the order of them all.
        alone || self.weight.over_limit()
    }
}

/// How many of the next events may go up together, by which of them go [`alone`](Order::alone).
pub fn together(alone: &[bool]) -> usize {
    let first = alone.iter().position(|alone| *alone);
    first.map_or(alone.len(), |before| before.max(1))
}

/// The gate runs rotation dropped from the front, then those recorded since,
/// or from the first that the log lacks.
fn gate_runs(folded: &Value, observed: &Value) -> Vec<Value> {
    let (was, is) = (items(folded), items(observed));
    let alike = |start: usize| {
        was[start..]
            .iter()
            .zip(is)
            .take_while(|(a, b)| a == b)
            .count()
    };
    let (kept, _, std::cmp::Reverse(dropped)) = (0..=was.len())
        .map(|start| {
            let kept = alike(start);
            (kept, start + kept == was.len(), std::cmp::Reverse(start))
        })
        // What is left of the others is dropped only as a run is put in its place.
        .filter(|(kept, all, _)| *all || *kept < is.len())
        .max()
        .expect("with all of them dropped, none is left out");
    let trimmed = (dropped > 0).then(|| json!({"kind": "gates.trimmed", "count": dropped}));
    let recorded = is
        .iter()
        .enumerate()
        .skip(kept)
        .map(|(index, run)| json!({"kind": "gates.recorded", "index": index, "run": run}));
    trimmed.into_iter().chain(recorded).collect()
}

fn marks(member: &str, folded: &Value, observed: &Value) -> Vec<Value> {
    let set = entries(observed)
        .filter(|(mark, text)| folded[mark.as_str()] != **text)
        .map(|(mark, text)| json!({"kind": "marks.set", "member": member, "mark": mark, "text": text}));
    let removed = entries(folded)
        .filter(|(mark, _)| observed[mark.as_str()].is_null())
        .map(|(mark, _)| json!({"kind": "marks.removed", "member": member, "mark": mark}));
    set.chain(removed).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folded(bodies: Vec<Value>) -> Value {
        let mut state = Value::Null;
        for (seq, body) in (1..).zip(bodies) {
            let write_id = format!("w-{seq}");
            fold(
                &mut state,
                &Event {
                    seq,
                    write_id,
                    body,
                },
            );
        }
        state
    }

    fn with_mailbox(lines: &[&str]) -> Value {
        let mut state = empty();
        state["ledger"]["ann"] = json!({"name": "ann"});
        state["mailboxes"]["ann"] = json!(lines);
        state
    }

    #[test]
    fn a_rewritten_mailbox_is_sent_from_its_first_changed_line() {
        let before = with_mailbox(&["a", "b", "c"]);
        let after = with_mailbox(&["a", "x"]);
        let bodies = diff(&before, &after);
        assert_eq!(
            bodies,
            [json!({"kind": "mailbox.appended", "member": "ann", "index": 1, "entry": "x"})]
        );
        let mut state = folded(diff(&Value::Null, &before));
        let next = Event {
            seq: 99,
            write_id: "w-99".into(),
            body: bodies[0].clone(),
        };
        fold(&mut state, &next);
        assert_eq!(mailboxes::uncounted(&state), after);
    }

    #[test]
    fn gate_runs_are_sent_from_the_first_the_log_lacks() {
        let with = |runs: &[&str]| json!({"gates": runs});
        let run =
            |index: usize, run: &str| json!({"kind": "gates.recorded", "index": index, "run": run});
        let trimmed = |count: usize| json!({"kind": "gates.trimmed", "count": count});
        for (was, is, sent) in [
            (vec!["a", "b"], vec!["a", "b", "c"], vec![run(2, "c")]),
            (
                vec!["a", "b", "c"],
                vec!["b", "c", "d"],
                vec![trimmed(1), run(2, "d")],
            ),
            // "b" was refused, and "c" and "d" taken.
            (
                vec!["a", "c", "d"],
                vec!["a", "b", "c", "d"],
                vec![run(1, "b"), run(2, "c"), run(3, "d")],
            ),
            (vec!["a", "b"], vec![], vec![trimmed(2)]),
            (vec!["a", "b"], vec!["c"], vec![trimmed(2), run(0, "c")]),
        ] {
            assert_eq!(
                gate_runs(&with(&was)["gates"], &with(&is)["gates"]),
                sent,
                "{was:?} {is:?}"
            );
        }
    }

    /// Numbers that look random and are the same each time.
    struct Dice(u64);

    impl Dice {
        fn below(&mut self, most: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % most as u64) as usize
        }
    }

    /// A herd's log, which refuses one write in `refuses`, or none, and takes those behind it.
    struct Hasty {
        state: Value,
        seq: u64,
        refuses: Option<usize>,
        refused: usize,
    }

    impl Hasty {
        fn new(refuses: Option<usize>) -> Hasty {
            Hasty {
                state: Value::Null,
                seq: 0,
                refuses,
                refused: 0,
            }
        }

        /// Sends what it lacks of `observed`, as a host does, until it has all of it.
        fn bring_in_step(&mut self, observed: &Value, dice: &mut Dice) {
            for _ in 0..1000 {
                let bodies = diff(&self.state, observed);
                if bodies.is_empty() {
                    return;
                }
                let held = self.state.clone();
                let mut order = Order::of(&held);
                let alone: Vec<bool> = bodies.iter().map(|body| order.alone(body)).collect();
                let (mut sent, mut all) = (0, true);
                while all && sent < bodies.len() {
                    let batch = together(&alone[sent..]).min(20);
                    for body in &bodies[sent..][..batch] {
                        if self.refuses.is_some_and(|one_in| dice.below(one_in) == 0) {
                            self.refused += 1;
                            all = false;
                            continue;
                        }
                        self.seq += 1;
                        let (seq, write_id) = (self.seq, format!("w-{}", self.seq));
                        fold(
                            &mut self.state,
                            &Event {
                                seq,
                                write_id,
                                body: body.clone(),
                            },
                        );
                    }
                    sent += batch;
                }
            }
            panic!("never in step");
        }
    }

    /// Changes `observed` in one way a herd's stores do.
    fn change(observed: &mut Value, dice: &mut Dice, members: usize, bytes: usize, n: usize) {
        let member = format!("m-{}", dice.below(members));
        let retired = observed["ledger"][&member]["retired"] == true;
        match dice.below(12) {
            0 => observed["ledger"][&member] = json!({"name": member, "retired": !retired}),
            1 => {
                for store in ["ledger", "mailboxes", "marks", "handoffs", "panes"] {
                    remove(&mut observed[store], &member);
                }
            }
            2 => {
                let gates = observed["gates"].as_array_mut().unwrap();
                gates.extend((0..1 + dice.below(5)).map(|more| json!(format!("run {n} {more}"))));
                let old = gates.len().saturating_sub(6);
                gates.drain(..old);
            }
            3 => observed["paused"] = json!({"since": n.to_string(), "reason": null}),
            4 => observed["paused"] = Value::Null,
            5 => observed["marks"][&member] = json!({"read": n.to_string()}),
            6 => observed["handoffs"][&member] = json!({"written_at": n.to_string()}),
            what => {
                if observed["ledger"][&member].is_null() {
                    observed["ledger"][&member] = json!({"name": member, "retired": false});
                }
                if !observed["mailboxes"][&member].is_array() {
                    observed["mailboxes"][&member] = json!([]);
                }
                let entries = observed["mailboxes"][&member].as_array_mut().unwrap();
                if what == 7 {
                    // Written anew from somewhere on.
                    let kept = dice.below(entries.len() + 1);
                    entries.truncate(kept);
                }
                for more in 0..1 + dice.below(25) {
                    let kind = ["question", "answered", "done", "stop"][dice.below(4)];
                    let text = format!("{n} {more} {}", "x".repeat(dice.below(bytes)));
                    entries.push(json!({"kind": kind, "text": text}));
                }
            }
        }
    }

    /// Asserts that a log that refuses one write in `one_in`, while later ones
    /// land, ends each of `steps` with the state of one that refuses none.
    /// Returns the last state, and the most bytes its mailboxes ever took.
    fn assert_refusals_leave_no_trace(
        (seeds, steps): (std::ops::Range<u64>, usize),
        (members, bytes, full): (usize, usize, bool),
        one_in: usize,
    ) -> (Value, usize) {
        let (mut last, mut heaviest) = (Value::Null, 0);
        for seed in seeds {
            let mut dice = Dice((seed + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let (mut clean, mut hasty) = (Hasty::new(None), Hasty::new(Some(one_in)));
            let mut observed = empty();
            observed["herd"] = json!({"definition": "d", "prompts": {}});
            for member in (0..members).filter(|_| full) {
                let name = format!("m-{member}");
                let entry = |n: usize| json!({"kind": "done", "text": format!("{n} {}", "x".repeat(bytes))});
                observed["ledger"][&name] = json!({"name": name, "retired": member % 5 == 0});
                observed["mailboxes"][&name] = (0..5).map(entry).collect();
            }
            for n in 0..steps {
                for _ in 0..1 + dice.below(4) {
                    change(&mut observed, &mut dice, members, bytes, n);
                }
                clean.bring_in_step(&observed, &mut dice);
                hasty.bring_in_step(&observed, &mut dice);
                let differs = differing(&clean.state, &hasty.state);
                assert!(differs.is_empty(), "seed {seed}, step {n}: {differs:?}");
                heaviest = heaviest.max(hasty.state["mailboxes"].to_string().len());
            }
            assert!(hasty.refused > 0, "seed {seed}");
            last = hasty.state;
        }
        (last, heaviest)
    }

    /// Where two states differ, in few words.
    fn differing(one: &Value, other: &Value) -> Vec<String> {
        let keys = one.as_object().unwrap().keys();
        let stores = keys.filter(|key| one[*key] != other[*key]);
        stores
            .map(|key| {
                format!(
                    "{key}: {:.300} / {:.300}",
                    one[key].to_string(),
                    other[key].to_string()
                )
            })
            .collect()
    }

    #[test]
    fn a_state_comes_out_the_same_whichever_events_are_refused_while_later_ones_land() {
        for one_in in [2, 5, 20] {
            assert_refusals_leave_no_trace((0..40, 12), (4, 40, false), one_in);
        }
    }

    #[test]
    fn a_state_past_a_mailboxs_limit_comes_out_the_same_whichever_events_are_refused() {
        let (state, _) = assert_refusals_leave_no_trace((0..4, 25), (2, 12_000, false), 8);
        assert_ne!(state["mailbox_cuts"], json!({}));
    }

    #[test]
    fn a_state_past_the_herds_limit_comes_out_the_same_whichever_events_are_refused() {
        let (_, heaviest) = assert_refusals_leave_no_trace((0..2, 6), (20, 50_000, true), 8);
        // Of 5 MB, all that fits in 4 MiB.
        assert!(heaviest > 4_100_000, "{heaviest}");
    }

    #[test]
    fn every_kind_a_diff_makes_is_a_published_one_and_the_list_names_no_other() {
        let full = |text: &str| {
            let mut state = empty();
            state["herd"] = json!({"definition": text, "prompts": {}});
            state["ledger"]["ann"] = json!({"name": text});
            state["ledger"][text] = json!({"name": text});
            state["mailboxes"]["ann"] = json!([text]);
            state["marks"]["ann"] = json!({text: text});
            state["paused"] = json!({"since": text, "reason": null});
            state["gates"] = json!([text]);
            state["handoffs"]["ann"] = json!({"written_at": text});
            state["panes"]["ann"] = json!(text);
            state["loop"]["out_of_work"] = json!({"newest_member": text, "refused": 0});
            state
        };
        let mut bare = empty();
        bare["ledger"]["ann"] = json!({"name": "ann"});
        let bodies = [diff(&full("a"), &full("b")), diff(&full("a"), &bare)].concat();

        let made: std::collections::BTreeSet<&str> =
            bodies.iter().map(|b| b["kind"].as_str().unwrap()).collect();

        assert_eq!(made, PUBLISHED_KINDS.into_iter().collect());
    }

    fn merged(member: &str, prs: &[u64]) -> Value {
        json!({"kind": LOOP_STATE, "line": "merged", "member": member, "prs": prs})
    }

    fn set(member: &str, retired: bool) -> Value {
        let record = json!({"name": member, "retired": retired});
        json!({"kind": "ledger.member_set", "member": member, "record": record})
    }

    #[test]
    fn a_loop_state_folds_with_its_seq_until_it_ends_or_its_member_does() {
        let out = json!({
            "kind": LOOP_STATE, "line": "out_of_work", "on": true,
            "newest_member": "2026-12-29T10:00:00Z", "refused": 2,
        });
        let mut told = vec![set("ann", false), set("bob", false), out];
        told.extend([merged("ann", &[]), merged("bob", &[7])]);
        let state = folded(told.clone());
        assert_eq!(
            state["loop"],
            json!({
                "out_of_work": {"newest_member": "2026-12-29T10:00:00Z", "refused": 2, "seq": 3},
                "merged": {"ann": {"prs": [], "seq": 4}, "bob": {"prs": [7], "seq": 5}},
            })
        );

        told.push(json!({"kind": LOOP_STATE, "line": "out_of_work", "on": false}));
        told.push(set("ann", true));
        told.push(json!({"kind": "ledger.member_removed", "member": "bob"}));
        assert_eq!(folded(told.clone())["loop"], empty()["loop"]);

        // One found before its member retired, and a line a later loopherd may add.
        told.extend([merged("ann", &[]), merged("zed", &[])]);
        told.push(json!({"kind": LOOP_STATE, "line": "saturated", "on": true}));
        assert_eq!(folded(told)["loop"], empty()["loop"]);
    }

    #[test]
    fn a_removed_members_pane_session_goes_with_it() {
        let pane = json!({"kind": "pane.state", "member": "ann", "state": "idle", "session": "s"});
        let mut told = vec![set("ann", false), pane];
        assert_eq!(folded(told.clone())["pane_sessions"], json!({"ann": "s"}));

        told.push(json!({"kind": "ledger.member_removed", "member": "ann"}));
        assert_eq!(folded(told)["pane_sessions"], json!({}));
    }

    #[test]
    fn a_loop_line_in_a_state_from_before_the_kind_folds_and_diffs_as_in_a_new_one() {
        let mut before = folded(vec![set("ann", false)]);
        before.as_object_mut().unwrap().remove("loop");
        let mut after = before.clone();
        after["loop"] = json!({"out_of_work": null, "merged": {"ann": {"prs": []}}});

        assert_eq!(diff(&before, &after), [merged("ann", &[])]);
        let event = Event {
            seq: 9,
            write_id: "w-9".into(),
            body: merged("ann", &[]),
        };
        fold(&mut before, &event);
        assert_eq!(
            before["loop"]["merged"]["ann"],
            json!({"prs": [], "seq": 9})
        );
    }

    fn reserving(member: &str, host: &str, at: &str) -> Value {
        json!({"kind": "reservation", "member": member, "card": "1475", "host": host, "at": at})
    }

    fn at(time: &str) -> SystemTime {
        humantime::parse_rfc3339(time).unwrap()
    }

    #[test]
    fn a_reservation_folds_in_and_its_members_member_set_ends_it() {
        let reserved = folded(vec![
            reserving("pr-7", "laptop", "2026-12-19T10:00:00Z"),
            reserving("pr-8", "desk", "2026-12-19T10:00:00Z"),
        ]);
        let set =
            json!({"kind": "ledger.member_set", "member": "pr-7", "record": {"name": "pr-7"}});
        let started = folded(vec![
            reserving("pr-7", "laptop", "2026-12-19T10:00:00Z"),
            set,
        ]);

        assert_eq!(
            reserved["reservations"]["pr-7"],
            json!({"card": "1475", "host": "laptop", "at": "2026-12-19T10:00:00Z"})
        );
        let now = at("2026-12-19T10:10:00Z");
        assert_eq!(reservation(&reserved, "pr-7", now).unwrap().host, "laptop");
        assert_eq!(reservation(&reserved, "pr-8", now).unwrap().host, "desk");
        assert_eq!(started["reservations"], json!({}));
        assert!(reservation(&started, "pr-7", now).is_none());
    }

    #[test]
    fn a_clearing_ends_the_reservation_it_names_and_not_a_later_one() {
        let first = reserving("pr-7", "laptop", "2026-12-19T10:00:00Z");
        let cleared = reservation_cleared(&folded(vec![first.clone()]), "pr-7");
        let later = reserving("pr-7", "laptop", "2026-12-19T11:00:00Z");

        let ended = folded(vec![first.clone(), cleared.clone()]);
        let kept = folded(vec![first, later, cleared]);

        assert_eq!(ended["reservations"], json!({}));
        assert_eq!(
            kept["reservations"]["pr-7"]["at"],
            json!("2026-12-19T11:00:00Z")
        );
    }

    #[test]
    fn a_reservation_is_live_for_30_minutes_either_side_of_the_readers_clock() {
        let state = folded(vec![reserving("pr-7", "laptop", "2026-12-19T10:00:00Z")]);

        for (now, live) in [
            ("2026-12-19T09:30:00Z", false),
            ("2026-12-19T09:30:01Z", true),
            ("2026-12-19T10:29:59Z", true),
            ("2026-12-19T10:30:00Z", false),
        ] {
            assert_eq!(
                reservation(&state, "pr-7", at(now)).unwrap().live,
                live,
                "{now}"
            );
        }
    }

    #[test]
    fn a_reservation_with_no_time_it_can_read_still_names_its_host() {
        let state = folded(vec![reserving("pr-7", "laptop", "soon")]);

        let reserved = reservation(&state, "pr-7", at("2026-12-19T10:00:00Z")).unwrap();

        assert_eq!((reserved.host, reserved.live), ("laptop", false));
    }

    #[test]
    fn a_hosts_latest_state_is_kept_by_its_label() {
        let state = folded(vec![
            json!({"kind": "host.state", "host": "laptop", "connected": true, "since": "T1"}),
            json!({"kind": "host.state", "host": "laptop", "connected": false, "since": "T2"}),
            json!({"kind": "host.state", "host": "cloud", "connected": true, "since": "T3"}),
        ]);
        assert_eq!(
            state["hosts"],
            json!({
                "laptop": {"connected": false, "since": "T2"},
                "cloud": {"connected": true, "since": "T3"},
            })
        );
    }

    #[test]
    fn a_wait_is_set_cleared_and_leaves_with_its_member() {
        let set = |member: &str| json!({"kind": "wait.set", "member": member, "step": "after_merge", "host": "laptop"});
        let state = folded(vec![
            json!({"kind": "ledger.member_set", "member": "ann", "record": {"name": "ann"}}),
            json!({"kind": "ledger.member_set", "member": "bob", "record": {"name": "bob"}}),
            set("ann"),
            set("bob"),
            json!({"kind": "wait.cleared", "member": "ann"}),
        ]);
        assert_eq!(
            state["waiting"],
            json!({"bob": {"step": "after_merge", "host": "laptop"}})
        );
        let mut state = state;
        let removed = Event {
            seq: 9,
            write_id: "w-9".into(),
            body: json!({"kind": "ledger.member_removed", "member": "bob"}),
        };
        fold(&mut state, &removed);
        assert_eq!(state["waiting"], json!({}));
    }

    #[test]
    fn a_retired_member_holds_no_wait_set_before_or_after_it_retired() {
        let wait = |step: &str| json!({"kind": "wait.set", "member": "ann", "step": step, "host": "laptop"});
        let recorded = |retired: bool| {
            let record = json!({"name": "ann", "retired": retired});
            json!({"kind": "ledger.member_set", "member": "ann", "record": record})
        };

        let updated = folded(vec![recorded(false), wait("retire"), recorded(false)]);
        let retired = folded(vec![recorded(false), wait("retire"), recorded(true)]);
        let released = folded(vec![recorded(true), wait("release")]);

        assert_eq!(updated["waiting"]["ann"]["step"], "retire");
        assert_eq!(retired["waiting"], json!({}));
        assert_eq!(released["waiting"], json!({}));
    }

    #[test]
    fn an_unknown_kind_folds_to_an_empty_herd() {
        assert_eq!(
            folded(vec![json!({"kind": "request", "verb": "tell"})]),
            empty()
        );
    }
}
