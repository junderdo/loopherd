//! How many of a herd's messages to its shepherd its fold keeps, each with its
//! replies, within the limits in `docs/protocol.md` ("Kept messages").

use std::collections::HashSet;

use serde_json::{Value, json};

use super::{MESSAGES, REPLIES};
use crate::herd_state::mailboxes::length;

/// How many messages the fold keeps, the newest.
const MOST: usize = 1000;
/// How large they and their replies may be together, as [`weight`] counts them.
const MOST_BYTES: usize = 9 * 1024 * 1024;
/// `[messages, replies, bytes]` as last counted, so an event measures only what it changes.
pub(super) const SIZE: &str = "shepherd_size";

/// Adds `message`, waiting, and drops the oldest past the limits.
pub(super) fn add_message(state: &mut Value, message: Value) {
    let mut kept = Kept::take(state);
    let spared = Spared {
        message: message["seq"].clone(),
        reply: Value::Null,
    };
    let added = weight(&message);
    kept.messages.push(message);
    kept.resize(0, added);
    kept.cut(&spared);
    kept.put(state);
}

/// Adds `reply` to a message kept, and drops the oldest past the limits.
pub(super) fn add_reply(state: &mut Value, reply: Value) {
    let mut kept = Kept::take(state);
    let spared = Spared {
        message: reply["message"].clone(),
        reply: reply["seq"].clone(),
    };
    let added = weight(&reply);
    kept.replies.push(reply);
    kept.resize(0, added);
    kept.cut(&spared);
    kept.put(state);
}

/// Makes `change` to the message numbered `seq` if it is in one of the states
/// `from`, and drops the oldest past the limits; returns whether it was.
pub(super) fn settle(
    state: &mut Value,
    seq: &Value,
    from: &[&str],
    change: impl FnOnce(&mut Value),
) -> bool {
    let Some(at) = position(&state[MESSAGES], seq) else {
        return false;
    };
    if !from.iter().any(|s| state[MESSAGES][at]["state"] == *s) {
        return false;
    }
    let mut kept = Kept::take(state);
    let spared = Spared {
        message: seq.clone(),
        reply: Value::Null,
    };
    let message = &mut kept.messages[at];
    let before = weight(message);
    change(message);
    let after = weight(message);
    kept.resize(before, after);
    kept.cut(&spared);
    kept.put(state);
    true
}

/// Makes `change` to the reply numbered `seq`, if it is kept, and drops the
/// oldest past the limits.
pub(super) fn change_reply(state: &mut Value, seq: &Value, change: impl FnOnce(&mut Value)) {
    let Some(at) = position(&state[REPLIES], seq) else {
        return;
    };
    let mut kept = Kept::take(state);
    let reply = &mut kept.replies[at];
    let spared = Spared {
        message: reply["message"].clone(),
        reply: seq.clone(),
    };
    let before = weight(reply);
    change(reply);
    let after = weight(reply);
    kept.resize(before, after);
    kept.cut(&spared);
    kept.put(state);
}

/// Where in `list` the entry numbered `seq` is.
fn position(list: &Value, seq: &Value) -> Option<usize> {
    list.as_array()?.iter().position(|e| e["seq"] == *seq)
}

/// What the event being folded is about, which it never drops.
struct Spared {
    message: Value,
    reply: Value,
}

/// The messages and replies taken out of a state, to change and put back.
struct Kept {
    messages: Vec<Value>,
    replies: Vec<Value>,
    bytes: usize,
    /// Whether `bytes` was measured for this event, rather than taken from the state.
    measured: bool,
}

impl Kept {
    fn take(state: &mut Value) -> Kept {
        let mut list = |key: &str| match state[key].take() {
            Value::Array(entries) => entries,
            _ => vec![],
        };
        let (messages, replies) = (list(MESSAGES), list(REPLIES));
        // A loopherd from before the count may have folded some in uncounted.
        let counted = &state[SIZE];
        let holds = |at: usize, list: &[Value]| counted[at].as_u64() == Some(list.len() as u64);
        let bytes = match holds(0, &messages) && holds(1, &replies) {
            true => counted[2].as_u64().map(|bytes| bytes as usize),
            false => None,
        };
        let mut kept = Kept {
            messages,
            replies,
            bytes: bytes.unwrap_or_default(),
            measured: false,
        };
        if bytes.is_none() {
            kept.measure();
        }
        kept
    }

    fn measure(&mut self) {
        self.bytes = self.messages.iter().chain(&self.replies).map(weight).sum();
        self.measured = true;
    }

    /// Counts entries that took `before` bytes and now take `after`, once
    /// they are changed, added or dropped. A size that can't have held them
    /// is wrong, so all is measured instead.
    fn resize(&mut self, before: usize, after: usize) {
        let rest = self.bytes.checked_sub(before);
        match rest.and_then(|rest| rest.checked_add(after)) {
            Some(bytes) => self.bytes = bytes,
            None => self.measure(),
        }
    }

    fn put(self, state: &mut Value) {
        state[SIZE] = json!([self.messages.len(), self.replies.len(), self.bytes]);
        state[MESSAGES] = Value::Array(self.messages);
        state[REPLIES] = Value::Array(self.replies);
    }

    fn cut(&mut self, spared: &Spared) {
        while self.messages.len() > MOST || self.too_large() {
            if !self.drop_oldest(spared) {
                return;
            }
        }
    }

    /// Whether the size is over the limit, measured first, so that a stored
    /// one that is too high drops nothing.
    fn too_large(&mut self) -> bool {
        if self.bytes > MOST_BYTES && !self.measured {
            self.measure();
        }
        self.bytes > MOST_BYTES
    }

    /// Drops the oldest message that isn't waiting, with its replies; with
    /// none, the oldest reply, then the oldest message of all. Returns whether
    /// there was one to drop.
    fn drop_oldest(&mut self, spared: &Spared) -> bool {
        let other = |m: &Value| m["seq"] != spared.message;
        let settled = |m: &Value| other(m) && m["state"] != "waiting";
        if let Some(at) = self.messages.iter().position(settled) {
            self.drop_message(at, spared);
        } else if let Some(at) = self.replies.iter().position(|r| r["seq"] != spared.reply) {
            let dropped = self.replies.remove(at);
            self.resize(weight(&dropped), 0);
        } else if let Some(at) = self.messages.iter().position(other) {
            self.drop_message(at, spared);
        } else {
            return false;
        }
        true
    }

    /// Drops the message at `at`, and every reply to one no longer held but the spared.
    fn drop_message(&mut self, at: usize, spared: &Spared) {
        let mut dropped = weight(&self.messages.remove(at));
        let held: HashSet<Option<u64>> = self.messages.iter().map(|m| m["seq"].as_u64()).collect();
        self.replies.retain(|reply| {
            let stays = reply["seq"] == spared.reply || held.contains(&reply["message"].as_u64());
            if !stays {
                dropped += weight(reply);
            }
            stays
        });
        self.resize(dropped, 0);
    }
}

/// The bytes `entry` counts for: its length as compact JSON, and 1 for its comma.
fn weight(entry: &Value) -> usize {
    length(entry) + 1
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use crate::herd_log::Event;
    use crate::herd_state::fold;

    /// 1,000 messages and 9 MiB, as `docs/protocol.md` gives them.
    const MESSAGES: usize = 1000;
    const BYTES: usize = 9_437_184;

    /// A herd whose authority writes every event.
    #[derive(Clone, Default)]
    struct Herd {
        state: Value,
        seq: u64,
    }

    impl Herd {
        fn write(&mut self, body: Value) -> u64 {
            self.seq += 1;
            let write_id = format!("authority:shepherd-{}", self.seq);
            let seq = self.seq;
            fold(
                &mut self.state,
                &Event {
                    seq,
                    write_id,
                    body,
                },
            );
            seq
        }

        fn send(&mut self, text: &str) -> u64 {
            self.write(json!({
                "kind": "shepherd.message", "from": "olive", "at": "2026-12-29T10:00:00Z",
                "about": null, "text": text,
            }))
        }

        fn claim(&mut self, message: u64) {
            self.write(json!({
                "kind": "shepherd.claimed", "message": message, "host": "desk",
                "at": "2026-12-29T10:01:00Z",
            }));
        }

        fn reply(&mut self, message: u64, text: &str) -> u64 {
            self.write(json!({
                "kind": "shepherd.replied", "message": message, "from": "shepherd",
                "host": "desk", "at": "2026-12-29T10:02:00Z", "text": text,
            }))
        }

        /// `kind`, `shepherd.working` or `shepherd.stopped`, on `message`.
        fn work(&mut self, kind: &str, message: u64) {
            self.write(json!({"kind": kind, "message": message, "at": "2026-12-29T10:01:30Z"}));
        }

        fn seen(&mut self, reply: u64, person: usize) {
            self.write(json!({
                "kind": "shepherd.seen", "reply": reply, "person": format!("p-{person:034}"),
                "name": format!("{person:030}"), "at": "2026-12-29T10:03:00Z",
            }));
        }

        /// Sends and answers `text` until one more would pass 9 MiB, then
        /// brings the size to exactly that with a last, short message, claimed.
        fn fill(&mut self) -> u64 {
            let wide = "\u{1f411}".repeat(4000);
            self.answered(&wide);
            while self.size() + 40_000 < BYTES {
                self.answered(&wide);
            }
            let probe = self.send("");
            self.claim(probe);
            while BYTES - self.size() > 4300 {
                self.send(&"x".repeat(4000));
            }
            let before = self.measured();
            self.send("");
            let empty = self.measured() - before;
            self.send(&"x".repeat(BYTES - self.measured() - empty));
            assert_eq!(self.measured(), BYTES);
            probe
        }

        /// A message sent, claimed and replied to; its `seq` and its reply's.
        fn answered(&mut self, text: &str) -> (u64, u64) {
            let message = self.send(text);
            self.claim(message);
            (message, self.reply(message, text))
        }

        fn seqs(&self, list: &str) -> Vec<u64> {
            let kept = self.state[list].as_array().unwrap();
            kept.iter().map(|e| e["seq"].as_u64().unwrap()).collect()
        }

        fn messages(&self) -> Vec<u64> {
            self.seqs("shepherd_messages")
        }

        fn replies(&self) -> Vec<u64> {
            self.seqs("shepherd_replies")
        }

        /// What the kept entries take, measured from the state alone.
        fn measured(&self) -> usize {
            let lists = ["shepherd_messages", "shepherd_replies"];
            let entries = lists.iter().flat_map(|l| self.state[l].as_array().unwrap());
            entries.map(|e| e.to_string().len() + 1).sum()
        }

        /// What the fold counts them for, which `assert_counted` checks.
        fn size(&self) -> usize {
            self.state["shepherd_size"][2].as_u64().unwrap() as usize
        }

        fn assert_counted(&self) {
            assert_eq!(
                self.state["shepherd_size"],
                json!([self.messages().len(), self.replies().len(), self.measured()])
            );
        }
    }

    #[test]
    fn the_newest_1000_messages_are_kept_and_a_dropped_one_takes_its_replies() {
        let mut herd = Herd::default();
        let (first, _) = herd.answered("first");
        herd.reply(first, "and again");
        let (second, second_reply) = herd.answered("second");
        for _ in 2..MESSAGES {
            herd.answered("more");
        }
        assert_eq!(herd.messages().len(), MESSAGES);
        assert_eq!(herd.messages()[0], first);
        assert_eq!(herd.replies().len(), MESSAGES + 1);

        herd.send("one more");

        assert_eq!(herd.messages().len(), MESSAGES);
        assert_eq!(herd.messages()[0], second);
        assert_eq!(herd.replies()[0], second_reply);
        assert_eq!(herd.replies().len(), MESSAGES - 1);
        herd.assert_counted();
    }

    #[test]
    fn a_waiting_message_stays_while_later_ones_go() {
        let mut herd = Herd::default();
        let waiting = herd.send("still unread");
        let (second, _) = herd.answered("second");
        for _ in 2..=MESSAGES {
            herd.answered("more");
        }
        assert_eq!(herd.messages().len(), MESSAGES);
        assert_eq!(herd.messages()[0], waiting);
        assert!(!herd.messages().contains(&second));
    }

    #[test]
    fn a_thousand_of_the_longest_messages_fit_with_a_longest_reply_each() {
        let mut herd = Herd::default();
        let longest = "x".repeat(4000);
        for _ in 0..MESSAGES {
            herd.answered(&longest);
        }
        assert_eq!(herd.messages().len(), MESSAGES);
        assert_eq!(herd.replies().len(), MESSAGES);
        herd.assert_counted();
    }

    #[test]
    fn past_9_mib_the_oldest_messages_go_with_their_replies() {
        let mut herd = Herd::default();
        // 16,000 bytes of text in 4,000 characters.
        let wide = "\u{1f411}".repeat(4000);
        for _ in 0..300 {
            herd.answered(&wide);
        }
        herd.assert_counted();
        assert!(herd.measured() <= BYTES);
        assert!(herd.measured() > BYTES - 2 * 17_000);
        let (messages, replies) = (herd.messages(), herd.replies());
        assert_eq!(messages.len(), replies.len());
        assert_eq!(replies[0], messages[0] + 2);
        assert_eq!(*messages.last().unwrap(), herd.seq - 2);
    }

    #[test]
    fn a_reply_to_the_oldest_message_keeps_it_and_drops_the_next() {
        let mut herd = Herd::default();
        let wide = "\u{1f411}".repeat(4000);
        let (oldest, _) = herd.answered("oldest");
        let (next, _) = herd.answered(&wide);
        while herd.size() + 40_000 < BYTES {
            herd.answered(&wide);
        }
        assert_eq!(herd.messages()[..2], [oldest, next]);
        let mut late = 0;
        // 16,000 bytes each, so the third is past the limit.
        for _ in 0..3 {
            late = herd.reply(oldest, &wide);
        }
        assert!(!herd.messages().contains(&next));
        assert_eq!(herd.messages()[0], oldest);
        assert_eq!(herd.replies().last(), Some(&late));
        herd.assert_counted();
    }

    #[test]
    fn replies_to_one_message_past_9_mib_lose_their_oldest() {
        let mut herd = Herd::default();
        let wide = "\u{1f411}".repeat(4000);
        let (only, first) = herd.answered("only");
        let mut last = first;
        for _ in 0..600 {
            last = herd.reply(only, &wide);
        }
        assert_eq!(herd.messages(), [only]);
        assert!(!herd.replies().contains(&first));
        assert_eq!(herd.replies().last(), Some(&last));
        assert!(herd.measured() <= BYTES);
        herd.assert_counted();
    }

    #[test]
    fn text_counts_for_its_length_as_sent_escapes_included() {
        for (text, sent) in [
            ("\"", 2),
            ("\\", 2),
            ("\n", 2),
            ("\u{1}", 6),
            ("\u{1f411}", 4),
        ] {
            let mut herd = Herd::default();
            herd.send("");
            let empty = herd.measured();
            herd.send(&text.repeat(4000));
            assert_eq!(herd.measured(), 2 * empty + 4000 * sent, "{text:?}");
            herd.assert_counted();
        }
    }

    #[test]
    fn past_9_mib_of_escapes_the_oldest_go() {
        let mut herd = Herd::default();
        // 24,000 bytes as sent.
        let escaped = "\u{1}".repeat(4000);
        for _ in 0..205 {
            herd.answered(&escaped);
        }
        assert!(herd.measured() <= BYTES);
        assert!(herd.measured() > BYTES - 2 * 25_000);
        herd.assert_counted();
    }

    #[test]
    fn with_only_waiting_messages_left_the_oldest_goes() {
        let mut herd = Herd::default();
        let escaped = "\u{1}".repeat(4000);
        let sent: Vec<u64> = (0..400).map(|_| herd.send(&escaped)).collect();
        let kept = herd.messages();
        assert!(kept.len() < sent.len());
        assert_eq!(kept, sent[sent.len() - kept.len()..]);
        assert!(herd.measured() <= BYTES);
        herd.assert_counted();
    }

    #[test]
    fn a_thousand_of_the_longest_have_room_for_replies_that_10_people_saw() {
        // As far into its log as a herd is that has written them all.
        let mut herd = Herd {
            seq: 13 * MESSAGES as u64,
            ..Herd::default()
        };
        let (_, reply) = herd.answered(&"x".repeat(4000));
        for person in 0..10 {
            herd.seen(reply, person);
        }
        herd.assert_counted();
        assert!(herd.measured() * MESSAGES <= BYTES, "{}", herd.measured());
    }

    #[test]
    fn work_and_a_receipt_past_9_mib_drop_the_oldest_and_never_their_own() {
        let mut full = Herd::default();
        let read = full.fill();
        for kind in ["shepherd.working", "shepherd.stopped"] {
            let mut herd = full.clone();
            let oldest = herd.messages()[0];
            herd.work(kind, read);
            assert!(!herd.messages().contains(&oldest), "{kind}");
            assert!(herd.messages().contains(&read), "{kind}");
            herd.assert_counted();
        }

        let mut herd = full;
        let (oldest, next) = (herd.messages()[0], herd.messages()[1]);
        let reply = herd.replies()[0];
        herd.seen(reply, 1);
        assert_eq!(herd.messages()[0], oldest);
        assert_eq!(herd.replies()[0], reply);
        assert_eq!(
            herd.state["shepherd_replies"][0]["seen"][0]["at"],
            "2026-12-29T10:03:00Z"
        );
        assert!(!herd.messages().contains(&next));
        herd.assert_counted();
    }

    #[test]
    fn a_dropped_message_takes_its_work_along_and_a_dropped_reply_its_seen() {
        let mut herd = Herd::default();
        let worked = herd.send("worked on");
        herd.claim(worked);
        herd.work("shepherd.working", worked);
        let (seen, reply) = herd.answered("seen");
        herd.seen(reply, 1);
        assert!(herd.state.to_string().contains("\"work\""));
        assert!(herd.state.to_string().contains("\"seen\""));

        for _ in 0..MESSAGES {
            herd.answered("more");
        }

        assert!(!herd.messages().contains(&worked) && !herd.messages().contains(&seen));
        assert!(!herd.state.to_string().contains("\"work\""));
        assert!(!herd.state.to_string().contains("\"seen\""));
        herd.assert_counted();
    }

    #[test]
    fn work_and_receipts_for_what_is_no_longer_kept_change_nothing() {
        let mut herd = Herd::default();
        let read = herd.send("read");
        herd.claim(read);
        let (_, reply) = herd.answered("answered");
        for _ in 0..MESSAGES {
            herd.answered("more");
        }
        assert!(!herd.messages().contains(&read) && !herd.replies().contains(&reply));
        let before = herd.state.clone();

        herd.work("shepherd.working", read);
        assert_eq!(herd.state, before);
        herd.work("shepherd.stopped", read);
        assert_eq!(herd.state, before);
        herd.seen(reply, 1);
        assert_eq!(herd.state, before);
    }

    #[test]
    fn a_state_from_before_the_count_is_measured_at_its_next_message() {
        let mut herd = Herd::default();
        let (dropped, orphan) = herd.answered("one that a 50-message fold dropped");
        let (kept, _) = herd.answered("kept");
        let state = herd.state.as_object_mut().unwrap();
        state.remove("shepherd_size");
        let messages = state["shepherd_messages"].as_array_mut().unwrap();
        messages.retain(|m| m["seq"] != dropped);

        let new = herd.send("new");

        assert_eq!(herd.messages(), [kept, new]);
        assert!(herd.replies().contains(&orphan));
        herd.assert_counted();
    }

    #[test]
    fn a_wrong_stored_size_loses_nothing_and_is_measured_once_it_shows() {
        let mut herd = Herd::default();
        let (_, reply) = herd.answered("answered");
        let read = herd.send("read");
        herd.claim(read);
        let waiting = herd.send("waiting");
        let (messages, replies) = (herd.messages(), herd.replies());
        type Write = fn(&mut Herd, u64);
        let shows: [(u64, Write, u64); 5] = [
            (0, Herd::claim, waiting),
            (1, |herd, on| herd.work("shepherd.stopped", on), read),
            (1, |herd, on| _ = herd.reply(on, "ok"), read),
            (1, |herd, on| herd.seen(on, 1), reply),
            (u64::MAX, |herd, _| _ = herd.send("more"), 0),
        ];
        for (n, (bytes, write, on)) in shows.into_iter().enumerate() {
            let mut herd = herd.clone();
            herd.state["shepherd_size"][2] = json!(bytes);
            write(&mut herd, on);
            assert!(herd.messages().starts_with(&messages), "{n}");
            assert!(herd.replies().starts_with(&replies), "{n}");
            herd.assert_counted();
        }
    }

    #[test]
    fn a_size_too_low_for_a_message_dropped_drops_no_other() {
        let mut herd = Herd::default();
        herd.answered("oldest");
        for _ in 1..MESSAGES {
            herd.send("more");
        }
        let kept = herd.messages()[1..].to_vec();
        herd.state["shepherd_size"][2] = json!(1);
        let new = herd.send("");
        assert_eq!(herd.messages(), [kept, vec![new]].concat());
        assert_eq!(herd.replies(), Vec::<u64>::new());
        herd.assert_counted();
    }

    #[test]
    fn a_reply_left_without_its_message_outlasts_its_own_receipt_and_goes_with_the_next_drop() {
        let mut herd = Herd::default();
        let (gone, orphan) = herd.answered("one that a 50-message fold dropped");
        herd.fill();
        let oldest = herd.messages()[1];
        let list = herd.state["shepherd_messages"].as_array_mut().unwrap();
        list.retain(|m| m["seq"] != gone);
        let room = BYTES - herd.measured();
        herd.state["shepherd_size"] = Value::Null;
        herd.send(&"x".repeat(room - 150));

        herd.seen(orphan, 1);

        assert!(!herd.messages().contains(&oldest));
        assert_eq!(herd.replies()[0], orphan);
        assert_eq!(
            herd.state["shepherd_replies"][0]["seen"][0]["person"],
            format!("p-{:034}", 1)
        );
        herd.assert_counted();

        herd.send(&"\u{1f411}".repeat(4000));
        herd.send(&"\u{1f411}".repeat(4000));
        herd.send(&"\u{1f411}".repeat(4000));
        assert!(!herd.replies().contains(&orphan));
        herd.assert_counted();
    }
}
