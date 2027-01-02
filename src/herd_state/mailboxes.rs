//! How a herd's fold keeps its members' mailboxes: only the newest entries of
//! each, within the limits in `docs/protocol.md` ("Cut mailboxes").

use std::collections::BTreeMap;

use serde_json::{Value, json};

use super::{is_retired, remove};

/// How many of a member's entries the fold keeps, the newest.
const MEMBER_ENTRIES: usize = 500;
/// How large the entries kept of one member may be, as [`size`] counts them.
const MEMBER_BYTES: usize = 256 * 1024;
/// How large every member's together may be, as [`weigh`] counts them.
const HERD_BYTES: usize = 4 * 1024 * 1024;

/// The entries kept, by member.
const MAILBOXES: &str = "mailboxes";
/// Where each cut mailbox starts, and the question open there.
const CUTS: &str = "mailbox_cuts";
/// Each mailbox's `[entries, bytes]`, so an append measures only what it adds.
const SIZES: &str = "mailbox_sizes";

/// Everything the fold holds of a member's mailbox, by member.
pub const STORES: [&str; 3] = [MAILBOXES, CUTS, SIZES];

/// The index, counted from the mailbox's first entry ever, of the first entry
/// `state` keeps of `member`'s.
pub fn start(state: &Value, member: &str) -> usize {
    state[CUTS][member]["start"].as_u64().unwrap_or_default() as usize
}

/// The index, counted as [`start`] does, of the next entry of `member`'s to come to `state`.
pub fn end(state: &Value, member: &str) -> usize {
    let kept = state[MAILBOXES][member].as_array().map_or(0, Vec::len);
    start(state, member) + kept
}

/// The most that a herd's mailboxes can weigh, as [`weigh`] counts them, as
/// entries are sent to its log.
pub struct Weight {
    /// Each mailbox's size.
    sizes: BTreeMap<String, usize>,
    total: usize,
}

impl Weight {
    pub fn of(state: &Value) -> Weight {
        let mut weight = Weight {
            sizes: BTreeMap::new(),
            total: 2,
        };
        for (member, entries) in state[MAILBOXES].as_object().into_iter().flatten() {
            let bytes = match state[SIZES][member][1].as_u64() {
                Some(counted) => counted as usize,
                None => size(entries.as_array().map_or(&[], Vec::as_slice)),
            };
            weight.total += bytes + member.len() + 4;
            weight.sizes.insert(member.clone(), bytes);
        }
        weight
    }

    /// Counts in `entry`, sent to `member`'s mailbox, which is cut to its own limit.
    pub fn add(&mut self, member: &str, entry: &Value) {
        let bytes = self.sizes.entry(member.to_string()).or_insert_with(|| {
            self.total += 2 + member.len() + 4;
            2
        });
        let more = (length(entry) + 1).min(MEMBER_BYTES.saturating_sub(*bytes));
        *bytes += more;
        self.total += more;
    }

    /// Whether the herd's limit may have cut them, by the order they came in.
    pub fn over_limit(&self) -> bool {
        self.total > HERD_BYTES
    }
}

/// The question still open where `member`'s mailbox was cut, with its index.
/// An entry kept may have closed it since.
pub fn cut_question<'a>(state: &'a Value, member: &str) -> Option<(usize, &'a Value)> {
    let question = &state[CUTS][member]["question"];
    Some((question["index"].as_u64()? as usize, &question["entry"]))
}

/// What a mailbox entry does to its member's open question.
pub enum Asks {
    Opens,
    Closes,
    Neither,
}

pub fn asks(entry: &Value) -> Asks {
    match entry["kind"].as_str().unwrap_or_default() {
        "question" => Asks::Opens,
        "answered" | "start" | "done" | "note" | "handoff" | "gate" | "land" => Asks::Closes,
        _ => Asks::Neither,
    }
}

/// Puts `entry` at `index` of `member`'s mailbox, dropping what was there and
/// after it, then cuts the mailboxes to their limits. An `index` before the
/// first entry kept drops them all, so the mailbox starts there.
pub(super) fn append(state: &mut Value, member: &str, index: &Value, entry: &Value) {
    let index = index.as_u64().unwrap_or(u64::MAX) as usize;
    let mut kept = Kept::take(state, member);
    kept.truncate(index);
    kept.push(entry.clone());
    kept.put(state, member);
    cut_herd(state);
}

/// Cuts the mailboxes of a state folded before they had limits.
pub(super) fn cut_unlimited(state: &mut Value) {
    if !state[SIZES].is_null() {
        return;
    }
    for store in STORES {
        if !state[store].is_object() {
            state[store] = json!({});
        }
    }
    let members: Vec<String> = match &state[MAILBOXES] {
        Value::Object(mailboxes) => mailboxes.keys().cloned().collect(),
        _ => vec![],
    };
    for member in members {
        Kept::take(state, &member).put(state, &member);
    }
    cut_herd(state);
}

/// Forgets the question open where retired `member`'s mailbox was cut, which
/// nobody will answer.
pub(super) fn retired(state: &mut Value, member: &str) {
    if let Some(cut) = state[CUTS].get_mut(member) {
        remove(cut, "question");
    }
}

/// One mailbox taken out of a state, to change and put back.
struct Kept {
    start: usize,
    question: Option<Value>,
    entries: Vec<Value>,
    bytes: usize,
}

impl Kept {
    fn take(state: &mut Value, member: &str) -> Kept {
        let entries = match state[MAILBOXES][member].take() {
            Value::Array(entries) => entries,
            _ => vec![],
        };
        // A loopherd from before the limits may have folded entries in uncounted.
        let counted = &state[SIZES][member];
        let bytes = match counted[0].as_u64() == Some(entries.len() as u64) {
            true => counted[1].as_u64().map(|bytes| bytes as usize),
            false => None,
        };
        Kept {
            start: start(state, member),
            question: match state[CUTS].get_mut(member) {
                Some(cut) => cut.get_mut("question").map(Value::take),
                None => None,
            },
            bytes: bytes.unwrap_or_else(|| size(&entries)),
            entries,
        }
    }

    /// Cuts it to a member's limits and puts it back.
    fn put(mut self, state: &mut Value, member: &str) {
        while self.entries.len() > MEMBER_ENTRIES || self.bytes > MEMBER_BYTES {
            if !self.drop_oldest() {
                break;
            }
        }
        state[SIZES][member] = json!([self.entries.len(), self.bytes]);
        state[MAILBOXES][member] = Value::Array(self.entries);
        if self.start == 0 {
            return remove(&mut state[CUTS], member);
        }
        let mut cut = json!({"start": self.start});
        if let Some(question) = self.question.filter(|_| !is_retired(state, member)) {
            cut["question"] = question;
        }
        state[CUTS][member] = cut;
    }

    /// Drops the entries from `index` on.
    fn truncate(&mut self, index: usize) {
        if index < self.start {
            self.start = index;
            self.question = self.question.take().filter(|q| {
                let asked = q["index"].as_u64();
                asked.is_some_and(|asked| asked < index as u64)
            });
        }
        let kept = index - self.start;
        if kept < self.entries.len() {
            self.entries.truncate(kept);
            self.bytes = size(&self.entries);
        }
    }

    fn push(&mut self, entry: Value) {
        let comma = usize::from(!self.entries.is_empty());
        self.bytes += length(&entry) + comma;
        self.entries.push(entry);
    }

    /// Whether there was one to drop.
    fn drop_oldest(&mut self) -> bool {
        if self.entries.is_empty() {
            return false;
        }
        let entry = self.entries.remove(0);
        let comma = usize::from(!self.entries.is_empty());
        self.bytes -= length(&entry) + comma;
        match asks(&entry) {
            Asks::Opens => self.question = Some(json!({"index": self.start, "entry": entry})),
            Asks::Closes => self.question = None,
            Asks::Neither => {}
        }
        self.start += 1;
        true
    }
}

/// Cuts the mailboxes to the herd's limit, an entry at a time.
fn cut_herd(state: &mut Value) {
    loop {
        let (mut total, next) = weigh(state);
        let Some(member) = next.filter(|_| total > HERD_BYTES) else {
            return;
        };
        total -= counted_bytes(state, &member);
        let mut kept = Kept::take(state, &member);
        kept.drop_oldest();
        kept.put(state, &member);
        if total + counted_bytes(state, &member) <= HERD_BYTES {
            return;
        }
    }
}

fn counted_bytes(state: &Value, member: &str) -> usize {
    state[SIZES][member][1].as_u64().unwrap_or_default() as usize
}

/// The bytes `state`'s mailboxes take together: 2, and for each its size, its
/// name's length and 4 more. With them, the member whose mailbox is cut next:
/// the largest of a retired one's, else the largest; of equally large ones,
/// the first by name.
fn weigh(state: &Value) -> (usize, Option<String>) {
    type Largest<'a> = Option<(usize, &'a String)>;
    let larger = |(bytes, name): (usize, &String), than: Largest| {
        than.is_none_or(|(most, first)| bytes > most || (bytes == most && name < first))
    };
    let mut total = 2;
    let (mut of_retired, mut of_live): (Largest, Largest) = (None, None);
    let Value::Object(sizes) = &state[SIZES] else {
        return (total, None);
    };
    for (name, counted) in sizes {
        let bytes = counted[1].as_u64().unwrap_or_default() as usize;
        total += bytes + name.len() + 4;
        // An empty one takes 2 and has nothing left to cut.
        if bytes <= 2 || !larger((bytes, name), of_retired) {
            continue;
        }
        if is_retired(state, name) {
            of_retired = Some((bytes, name));
        } else if larger((bytes, name), of_live) {
            of_live = Some((bytes, name));
        }
    }
    let next = of_retired.or(of_live);
    (total, next.map(|(_, name)| name.clone()))
}

/// The bytes a mailbox's entries take as one compact JSON array.
fn size(entries: &[Value]) -> usize {
    let commas = entries.len().saturating_sub(1);
    2 + commas + entries.iter().map(length).sum::<usize>()
}

/// The bytes `entry` takes as compact JSON.
pub fn length(entry: &Value) -> usize {
    struct Counted(usize);
    impl std::io::Write for Counted {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counted = Counted(0);
    serde_json::to_writer(&mut counted, entry).expect("a JSON value is written to a counter");
    counted.0
}

/// `state` without the sizes the fold counts, which no store holds.
#[cfg(test)]
pub fn uncounted(state: &Value) -> Value {
    let mut state = state.clone();
    state[SIZES] = json!({});
    state
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::super::{diff, empty, fold};
    use crate::herd_log::Event;

    /// 256 KiB and 4 MiB, as `docs/protocol.md` gives them.
    const MEMBER_LIMIT: usize = 262_144;
    const HERD_LIMIT: usize = 4_194_304;

    fn apply(state: &mut Value, body: Value) {
        let write_id = "authority:sync-1".to_string();
        let seq = 1;
        fold(
            state,
            &Event {
                seq,
                write_id,
                body,
            },
        );
    }

    fn append(state: &mut Value, member: &str, index: usize, entry: Value) {
        let body =
            json!({"kind": "mailbox.appended", "member": member, "index": index, "entry": entry});
        apply(state, body);
    }

    fn member(state: &mut Value, name: &str, retired: bool) {
        let record = json!({"name": name, "retired": retired});
        apply(
            state,
            json!({"kind": "ledger.member_set", "member": name, "record": record}),
        );
    }

    fn note(text: &str) -> Value {
        json!({"at": "2026-12-26T10:00:00Z", "kind": "note", "text": text})
    }

    fn texts(state: &Value, member: &str) -> Vec<String> {
        let kept = state["mailboxes"][member].as_array().unwrap();
        let text = |e: &Value| e["text"].as_str().unwrap().to_string();
        kept.iter().map(text).collect()
    }

    fn size(value: &Value) -> usize {
        value.to_string().len()
    }

    #[test]
    fn a_member_keeps_its_newest_500_entries_and_the_state_says_where_they_start() {
        let mut state = Value::Null;
        for n in 0..500 {
            append(&mut state, "ann", n, note(&n.to_string()));
        }
        assert_eq!(texts(&state, "ann").len(), 500);
        assert_eq!(state["mailbox_cuts"], json!({}));

        append(&mut state, "ann", 500, note("500"));
        append(&mut state, "ann", 501, note("501"));

        let kept = texts(&state, "ann");
        assert_eq!((kept.len(), &*kept[0], &*kept[499]), (500, "2", "501"));
        assert_eq!(state["mailbox_cuts"], json!({"ann": {"start": 2}}));
    }

    #[test]
    fn a_member_keeps_at_most_256_kib_of_entries_as_one_json_array() {
        let mut state = Value::Null;
        for n in 0..5 {
            append(&mut state, "ann", n, note(&"x".repeat(64 * 1024)));
        }

        // Each is 65,536 bytes of text in 53 more of JSON, so a fourth would
        // take the array past 262,144.
        assert_eq!(size(&state["mailboxes"]["ann"]), 3 * 65_589 + 2 + 2);
        assert_eq!(state["mailbox_cuts"]["ann"]["start"], 2);

        append(&mut state, "ann", 5, note("small"));
        assert_eq!(texts(&state, "ann").len(), 4);
    }

    #[test]
    fn a_member_fills_its_256_kib_to_the_last_byte() {
        let filling = MEMBER_LIMIT - size(&json!([note("first"), note("")]));
        let kept_after = |text: String| {
            let mut state = Value::Null;
            append(&mut state, "ann", 0, note("first"));
            append(&mut state, "ann", 1, note(&text));
            texts(&state, "ann").len()
        };

        assert_eq!(kept_after("x".repeat(filling)), 2);
        assert_eq!(kept_after("x".repeat(filling + 1)), 1);
    }

    #[test]
    fn an_entry_larger_than_the_limit_is_not_kept_and_the_next_one_is() {
        let mut state = Value::Null;
        append(&mut state, "ann", 0, note(&"x".repeat(MEMBER_LIMIT)));
        assert_eq!(state["mailboxes"]["ann"], json!([]));
        assert_eq!(state["mailbox_cuts"]["ann"]["start"], 1);

        append(&mut state, "ann", 1, note("next"));
        assert_eq!(texts(&state, "ann"), ["next"]);
    }

    #[test]
    fn text_counts_as_its_utf_8_bytes_and_json_escapes_as_written() {
        for (character, bytes) in [
            ("é", 2),
            ("羊", 3),
            ("🐑", 4),
            ("\"", 2),
            ("\n", 2),
            ("\u{1}", 6),
        ] {
            let mut state = Value::Null;
            append(&mut state, "ann", 0, note(&character.repeat(100)));
            let counted = state["mailbox_sizes"]["ann"][1].as_u64().unwrap() as usize;
            // An empty note is 53 bytes, in an array of 2 more.
            assert_eq!(counted, 55 + 100 * bytes, "{character:?}");
            assert_eq!(counted, size(&state["mailboxes"]["ann"]), "{character:?}");
        }
    }

    /// `members` with `each` notes of 1,000 characters.
    fn filled(members: &[(&str, bool)], each: usize) -> Value {
        let mut state = Value::Null;
        for (name, retired) in members {
            member(&mut state, name, *retired);
            for n in 0..each {
                append(&mut state, name, n, note(&"x".repeat(1000)));
            }
        }
        state
    }

    fn kept(state: &Value, member: &str) -> usize {
        texts(state, member).len()
    }

    #[test]
    fn past_4_mib_retired_members_mailboxes_are_cut_first_the_largest_of_them_down_to_the_others() {
        // 200 notes each, 1,054 bytes with their commas: 20 members stay just past 4 MiB.
        let names: Vec<String> = (0..20).map(|n| format!("m-{n:02}")).collect();
        let members: Vec<(&str, bool)> = (names.iter().enumerate())
            .map(|(n, name)| (name.as_str(), n < 2))
            .collect();
        let state = filled(&members, 200);

        assert!(size(&state["mailboxes"]) <= HERD_LIMIT);
        assert!(size(&state["mailboxes"]) > HERD_LIMIT - 1100);
        for name in &names[2..] {
            assert_eq!(kept(&state, name), 200, "{name} isn't retired");
        }
        // 4,194,304 leaves room for 3,979 notes, so 379 in the two retired.
        assert_eq!((kept(&state, "m-00"), kept(&state, "m-01")), (189, 190));
        assert_eq!(state["mailbox_cuts"]["m-00"], json!({"start": 11}));
    }

    #[test]
    fn with_no_retired_entry_left_the_largest_mailbox_is_cut() {
        let names: Vec<String> = (0..21).map(|n| format!("m-{n:02}")).collect();
        let mut members: Vec<(&str, bool)> = names.iter().map(|n| (n.as_str(), false)).collect();
        members[0].1 = true;
        let mut state = filled(&members, 200);
        assert_eq!(kept(&state, "m-00"), 0);
        assert!(size(&state["mailboxes"]) <= HERD_LIMIT);

        let largest = "m-20";
        assert!(kept(&state, largest) >= kept(&state, "m-01"));
        let before: Vec<usize> = names.iter().map(|n| kept(&state, n)).collect();
        append(&mut state, "m-05", 200, note(&"y".repeat(30_000)));
        assert!(size(&state["mailboxes"]) <= HERD_LIMIT);
        assert_eq!(texts(&state, "m-05").last().unwrap().len(), 30_000);
        assert!(kept(&state, "m-05") < before[5], "the largest gave way");
    }

    #[test]
    fn an_index_before_the_start_drops_what_is_kept_and_starts_the_mailbox_there() {
        let mut state = Value::Null;
        for n in 0..600 {
            append(&mut state, "ann", n, note(&n.to_string()));
        }
        assert_eq!(state["mailbox_cuts"]["ann"]["start"], 100);

        append(&mut state, "ann", 300, note("rewritten"));
        assert_eq!(texts(&state, "ann").len(), 201);
        assert_eq!(state["mailbox_cuts"]["ann"]["start"], 100);

        append(&mut state, "ann", 40, note("earlier"));
        assert_eq!(texts(&state, "ann"), ["earlier"]);
        assert_eq!(state["mailbox_cuts"]["ann"]["start"], 40);

        append(&mut state, "ann", 0, note("anew"));
        assert_eq!(texts(&state, "ann"), ["anew"]);
        assert_eq!(state["mailbox_cuts"], json!({}));
        let counted = state["mailbox_sizes"]["ann"][1].as_u64().unwrap() as usize;
        assert_eq!(counted, size(&state["mailboxes"]["ann"]));
    }

    fn entry(kind: &str, text: &str) -> Value {
        json!({"at": "2026-12-26T10:00:00Z", "kind": kind, "text": text})
    }

    /// `ann`'s state after `first`, then 500 stops, which cut it.
    fn cut_after(first: Vec<Value>) -> Value {
        let mut state = Value::Null;
        member(&mut state, "ann", false);
        let stops = std::iter::repeat_n(json!({"at": "T", "kind": "stop"}), 500);
        for (n, entry) in first.into_iter().chain(stops).enumerate() {
            append(&mut state, "ann", n, entry);
        }
        state
    }

    #[test]
    fn a_question_open_where_its_mailbox_is_cut_is_held_until_an_entry_cut_after_it_closes_it() {
        let asked = entry("question", "merge or rebase?");
        let open = cut_after(vec![note("a"), asked.clone()]);
        let answered = cut_after(vec![asked.clone(), json!({"at": "T", "kind": "answered"})]);
        let reported = cut_after(vec![asked.clone(), entry("done", "merged")]);
        let asked_again = cut_after(vec![asked.clone(), entry("question", "squash?")]);

        let held = json!({"index": 1, "entry": asked});
        assert_eq!(
            open["mailbox_cuts"]["ann"],
            json!({"start": 2, "question": held})
        );
        assert_eq!(answered["mailbox_cuts"]["ann"], json!({"start": 2}));
        assert_eq!(reported["mailbox_cuts"]["ann"], json!({"start": 2}));
        assert_eq!(
            asked_again["mailbox_cuts"]["ann"]["question"]["entry"]["text"],
            "squash?"
        );
    }

    #[test]
    fn a_retired_member_holds_no_question_and_a_removed_one_leaves_nothing() {
        let mut state = cut_after(vec![entry("question", "merge or rebase?")]);
        assert!(state["mailbox_cuts"]["ann"]["question"].is_object());

        member(&mut state, "ann", true);
        assert_eq!(state["mailbox_cuts"]["ann"], json!({"start": 1}));
        append(&mut state, "ann", 501, note("retired"));
        assert_eq!(state["mailbox_cuts"]["ann"], json!({"start": 2}));

        apply(
            &mut state,
            json!({"kind": "ledger.member_removed", "member": "ann"}),
        );
        assert_eq!(state, empty());
    }

    /// A state holding `lines` in each member's mailbox, as loopherd folded it before the limits.
    fn unlimited(members: &[&str], lines: usize) -> Value {
        let mut state = empty();
        for name in members {
            state["ledger"][*name] = json!({"name": name});
            let entries: Vec<Value> = (0..lines).map(|n| note(&n.to_string())).collect();
            state["mailboxes"][*name] = json!(entries);
        }
        let stores = state.as_object_mut().unwrap();
        stores.remove("mailbox_cuts");
        stores.remove("mailbox_sizes");
        state
    }

    #[test]
    fn a_state_from_before_the_limits_is_cut_by_the_next_event_whatever_its_kind() {
        let mut state = unlimited(&["ann", "bob"], 600);

        apply(&mut state, json!({"kind": "paused.cleared"}));

        for member in ["ann", "bob"] {
            assert_eq!(texts(&state, member)[0], "100");
            assert_eq!(texts(&state, member).len(), 500);
            assert_eq!(state["mailbox_cuts"][member]["start"], 100);
        }
        append(&mut state, "ann", 600, note("600"));
        assert_eq!(state["mailbox_cuts"]["ann"]["start"], 101);
    }

    #[test]
    fn entries_an_older_loopherd_folded_in_uncounted_are_counted_at_the_members_next() {
        let mut state = Value::Null;
        append(&mut state, "ann", 0, note("0"));
        let uncounted = state["mailboxes"]["ann"].as_array_mut().unwrap();
        uncounted.extend((1..600).map(|n| note(&n.to_string())));

        append(&mut state, "ann", 600, note("600"));

        assert_eq!(texts(&state, "ann").len(), 500);
        assert_eq!(state["mailbox_cuts"]["ann"]["start"], 101);
        let counted = state["mailbox_sizes"]["ann"][1].as_u64().unwrap() as usize;
        assert_eq!(counted, size(&state["mailboxes"]["ann"]));
    }

    /// `ann` as her host's files have her, with `lines` entries.
    fn observed(lines: std::ops::Range<usize>) -> Value {
        let mut state = empty();
        state["ledger"]["ann"] = json!({"name": "ann", "retired": false});
        let entries: Vec<Value> = lines.map(|n| note(&n.to_string())).collect();
        state["mailboxes"]["ann"] = json!(entries);
        state
    }

    fn folding(state: &mut Value, bodies: &[Value]) {
        bodies.iter().for_each(|body| apply(state, body.clone()));
    }

    #[test]
    fn an_unchanged_cut_mailbox_has_no_difference_and_one_new_entry_is_one_event() {
        let mut state = Value::Null;
        folding(&mut state, &diff(&Value::Null, &observed(0..700)));
        assert_eq!(state["mailbox_cuts"]["ann"]["start"], 200);

        assert_eq!(diff(&state, &observed(0..700)), Vec::<Value>::new());
        let one_more = diff(&state, &observed(0..701));

        assert_eq!(
            one_more,
            [
                json!({"kind": "mailbox.appended", "member": "ann", "index": 700, "entry": note("700")})
            ]
        );
    }

    #[test]
    fn a_mailbox_cut_to_nothing_has_no_difference_either() {
        let mut state = Value::Null;
        let mut whole = observed(0..0);
        whole["mailboxes"]["ann"] = json!([note(&"x".repeat(MEMBER_LIMIT))]);
        folding(&mut state, &diff(&Value::Null, &whole));
        assert_eq!(state["mailboxes"]["ann"], json!([]));

        assert_eq!(diff(&state, &whole), Vec::<Value>::new());
    }

    #[test]
    fn a_mailbox_that_now_ends_before_its_start_is_sent_whole_once() {
        let mut state = Value::Null;
        folding(&mut state, &diff(&Value::Null, &observed(0..700)));
        let anew = observed(300..303);

        let bodies = diff(&state, &anew);
        folding(&mut state, &bodies);

        assert_eq!(bodies.len(), 3);
        assert_eq!(texts(&state, "ann"), ["300", "301", "302"]);
        assert_eq!(state["mailbox_cuts"], json!({}));
        assert_eq!(diff(&state, &anew), Vec::<Value>::new());
    }

    #[test]
    fn a_hundred_thousand_entries_of_a_thousand_members_stay_within_4_mib() {
        let mut state = Value::Null;
        let names: Vec<String> = (0..1000).map(|n| format!("lh-{n}")).collect();
        for (n, name) in names.iter().enumerate() {
            member(&mut state, name, n >= 10);
        }
        for index in 0..100 {
            for name in &names {
                append(&mut state, name, index, note(&"x".repeat(240)));
            }
        }

        let bytes = size(&state["mailboxes"]);
        assert!(bytes <= HERD_LIMIT, "{bytes}");
        assert!(bytes > HERD_LIMIT - 1000, "{bytes}");
        assert!(names[..10].iter().all(|name| kept(&state, name) == 100));
        let retired: Vec<usize> = names[10..].iter().map(|name| kept(&state, name)).collect();
        assert!(retired.iter().all(|&n| n == 13 || n == 14), "{retired:?}");
    }
}
