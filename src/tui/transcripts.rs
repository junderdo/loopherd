//! The members' live transcripts as the view reads them: each refresh reads
//! only what a transcript gained since the last one, and a first read goes
//! back from the end only as far as the last turn. Refreshes less than a
//! [`POLL`] apart share one read.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant, SystemTime};

use serde_json::Value;

use super::POLL;
use crate::context::{Turn, turn_of};
use crate::continuation::{
    FileId, MAX_HOPS, Next, TAIL_LEN, file_id, live_for, next_of, transcript_of,
};
use crate::ledger::AgentRecord;

/// How much a first read takes at a time, going back from the end.
const BLOCK: u64 = 64 * 1024;

/// The longest a transcript that isn't found goes without being searched for.
const MAX_WAIT: Duration = Duration::from_secs(16);

/// Which of some sessions run in the background (D398), from one listing run
/// in a repo. It can take seconds.
type Backgrounded = dyn Fn(&BTreeSet<String>, &Path) -> BTreeSet<String> + Send + Sync;

/// Every member's transcript as last read, kept from one refresh to the next.
pub struct Transcripts {
    listings: Listings,
    clock: Box<dyn Fn() -> Instant>,
    read_at: Option<Instant>,
    members: BTreeMap<String, Chain>,
    /// When the next refresh should come at the latest, when the last one held
    /// its read back or left a listing unanswered.
    pub due: Option<Instant>,
    pub reads: Reads,
}

/// What the reads so far took.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Reads {
    pub bytes: u64,
    /// Searches of Claude's projects for a session's transcript.
    pub lookups: u64,
}

/// The transcript of the session a member's ledger entry records, then those
/// its conversation continued in (D33).
#[derive(Default)]
struct Chain {
    recorded: String,
    links: Vec<Transcript>,
    /// A continuation [`live_for`] refused, so it isn't asked again.
    refused: Option<String>,
    /// A continuation found, but not followed until a listing answers.
    unsettled: Option<Transcript>,
    missing: Option<Missing>,
    /// The last turn as last told.
    turn: Option<Turn>,
}

/// A session whose transcript the last search didn't find, and when to search
/// again. A search looks in every project folder, and there is one per member
/// worktree, so each that finds nothing doubles the wait, up to [`MAX_WAIT`].
struct Missing {
    session: String,
    search_at: Instant,
    wait: Duration,
}

/// Asks which sessions run in the background on a thread of its own, one
/// listing at a time, so a slow one never holds a refresh up.
struct Listings {
    backgrounded: Arc<Backgrounded>,
    asked: Option<Asked>,
    /// The sessions the last listing was asked about, and those of them in
    /// the background, for the one read that follows its answer.
    answer: Option<(BTreeSet<String>, BTreeSet<String>)>,
    /// What this read would ask the next listing, and the repo to run it in.
    wanted: Option<(BTreeSet<String>, PathBuf)>,
}

/// A listing under way.
struct Asked {
    sessions: BTreeSet<String>,
    answer: Receiver<BTreeSet<String>>,
}

impl Listings {
    /// Whether `session` runs in the background; `None` until a listing asked
    /// about it has answered.
    fn in_background(&mut self, session: &str, repo: &Path) -> Option<bool> {
        if let Some((sessions, held)) = &self.answer
            && sessions.contains(session)
        {
            return Some(held.contains(session));
        }
        let (sessions, _) = self
            .wanted
            .get_or_insert_with(|| (BTreeSet::new(), repo.to_path_buf()));
        sessions.insert(session.to_string());
        None
    }

    fn take_answer(&mut self) {
        let Some(asked) = self.asked.take() else {
            return;
        };
        match asked.answer.try_recv() {
            Ok(held) => self.answer = Some((asked.sessions, held)),
            // One that can't tell names nothing, so the moves go ahead (D398).
            Err(TryRecvError::Disconnected) => {
                self.answer = Some((asked.sessions, BTreeSet::new()));
            }
            Err(TryRecvError::Empty) => self.asked = Some(asked),
        }
    }

    /// Asks what the read wanted to know, unless a listing is under way: the
    /// read after that one's answer wants it again.
    fn ask(&mut self) {
        self.answer = None;
        let Some((sessions, repo)) = self.wanted.take().filter(|_| self.asked.is_none()) else {
            return;
        };
        let (answers, answer) = mpsc::channel();
        let (backgrounded, about) = (self.backgrounded.clone(), sessions.clone());
        std::thread::spawn(move || answers.send(backgrounded(&about, &repo)));
        self.asked = Some(Asked { sessions, answer });
    }
}

struct Transcript {
    session: String,
    path: PathBuf,
    seen: Option<Seen>,
}

/// A transcript's content when it was `stamp`.
struct Seen {
    stamp: Stamp,
    /// Its last [`TAIL_LEN`] bytes, to tell an append from a rewrite. One that
    /// keeps them in place goes unseen (D217).
    tail: Vec<u8>,
    /// What follows its last newline: a record still being written.
    partial: Vec<u8>,
    found: Found,
}

/// Tells whether a file has changed, and whether it may only have grown.
#[derive(PartialEq)]
struct Stamp {
    id: Option<FileId>,
    len: u64,
    modified: Option<SystemTime>,
}

impl Stamp {
    fn of(meta: &fs::Metadata) -> Stamp {
        Stamp {
            id: file_id(meta),
            len: meta.len(),
            modified: meta.modified().ok(),
        }
    }

    fn grew_from(&self, earlier: &Stamp) -> bool {
        self.id == earlier.id && self.len > earlier.len && self.modified >= earlier.modified
    }
}

/// The last of each in the lines looked at, which are taken last first.
#[derive(Default)]
struct Found {
    turn: Option<Turn>,
    next: Option<Next>,
}

impl Found {
    fn all(&self) -> bool {
        self.turn.is_some() && self.next.is_some()
    }

    fn look_at(&mut self, line: &[u8]) {
        let Ok(record) = serde_json::from_slice::<Value>(line) else {
            return;
        };
        if self.next.is_none() {
            self.next = next_of(&record);
        }
        if self.turn.is_none() {
            self.turn = turn_of(&record);
        }
    }
}

impl Transcripts {
    pub fn new(
        backgrounded: impl Fn(&BTreeSet<String>, &Path) -> BTreeSet<String> + Send + Sync + 'static,
        clock: impl Fn() -> Instant + 'static,
    ) -> Transcripts {
        Transcripts {
            listings: Listings {
                backgrounded: Arc::new(backgrounded),
                asked: None,
                answer: None,
                wanted: None,
            },
            clock: Box::new(clock),
            read_at: None,
            members: BTreeMap::new(),
            due: None,
            reads: Reads::default(),
        }
    }

    /// The last turn of each of `names`' live transcripts, for those with one;
    /// forgets every other member. `claude_dir` is where a member whose entry
    /// names no other keeps its sessions. Within a [`POLL`] of the last read it
    /// touches no file and gives the turns that one found.
    pub fn turns<'a>(
        &mut self,
        entries: &BTreeMap<String, AgentRecord>,
        names: impl Iterator<Item = &'a str>,
        claude_dir: &Path,
    ) -> BTreeMap<String, Turn> {
        let recorded = names.filter_map(|name| {
            let record = entries.get(name)?;
            Some((name, record, record.session_id.as_ref()?))
        });
        let now = (self.clock)();
        if let Some(next) = self.read_at.map(|at| at + POLL).filter(|next| now < *next) {
            let mut turns = BTreeMap::new();
            self.due = None;
            for (name, _, session) in recorded {
                self.due = Some(next);
                let chain = self.members.get(name).filter(|c| &c.recorded == session);
                let turn = chain.and_then(|chain| chain.turn.clone());
                turns.extend(turn.map(|turn| (name.to_string(), turn)));
            }
            return turns;
        }
        self.read_at = Some(now);
        self.listings.take_answer();
        let mut earlier = std::mem::take(&mut self.members);
        let mut turns = BTreeMap::new();
        for (name, record, session) in recorded {
            let mut chain = earlier
                .remove(name)
                .filter(|chain| &chain.recorded == session)
                .unwrap_or_else(|| Chain {
                    recorded: session.clone(),
                    ..Chain::default()
                });
            let claude_dir = record.claude_config_dir.as_deref().unwrap_or(claude_dir);
            chain.turn = self.last_turn(&mut chain, entries, record, claude_dir, now);
            turns.extend(chain.turn.clone().map(|turn| (name.to_string(), turn)));
            self.members.insert(name.to_string(), chain);
        }
        self.listings.ask();
        self.due = self.listings.asked.is_some().then(|| now + POLL);
        turns
    }

    /// The last turn in the transcript `chain`'s conversation lives on in; the
    /// one last told while a listing has yet to say which that is.
    fn last_turn(
        &mut self,
        chain: &mut Chain,
        entries: &BTreeMap<String, AgentRecord>,
        record: &AgentRecord,
        claude_dir: &Path,
        now: Instant,
    ) -> Option<Turn> {
        if chain.links.is_empty() {
            let found = self.find(claude_dir, &chain.recorded, &mut chain.missing, now)?;
            chain.links.push(found);
        }
        let mut at = 0;
        loop {
            let link = &mut chain.links[at];
            if link.refresh(&mut self.reads).is_err() {
                // Looked for again next time: it may have moved.
                chain.links.truncate(at);
                break;
            }
            let Some(next) = link.next().filter(|_| at < MAX_HOPS) else {
                chain.links.truncate(at + 1);
                break;
            };
            if chain.links[..=at].iter().any(|l| l.session == next) {
                // A cycle is no continuation.
                return chain.links[0].turn();
            }
            if chain.links.get(at + 1).is_none_or(|l| l.session != next) {
                chain.links.truncate(at + 1);
                if chain.refused.as_ref() == Some(&next) {
                    break;
                }
                let unsettled = chain.unsettled.take().filter(|t| t.session == next);
                let find = || self.find(claude_dir, &next, &mut chain.missing, now);
                let Some(found) = unsettled.or_else(find) else {
                    break;
                };
                let from = &chain.links[at].session;
                let live = |_: &str| next.clone();
                let owned = &live_for(entries, record, from, &live, &|_, _| None) == from;
                let refused = match owned {
                    true => Some(true),
                    false => self.listings.in_background(&next, &record.repo),
                };
                match refused {
                    None => {
                        chain.unsettled = Some(found);
                        return chain.turn.clone();
                    }
                    Some(true) => {
                        chain.refused = Some(next);
                        break;
                    }
                    Some(false) => chain.links.push(found),
                }
            }
            at += 1;
        }
        chain.links.last()?.turn()
    }

    /// Searches for `session`'s transcript, unless `missing` says it is too
    /// soon to search again.
    fn find(
        &mut self,
        claude_dir: &Path,
        session: &str,
        missing: &mut Option<Missing>,
        now: Instant,
    ) -> Option<Transcript> {
        let earlier = missing.as_ref().filter(|m| m.session == session);
        if earlier.is_some_and(|m| now < m.search_at) {
            return None;
        }
        let wait = earlier.map_or(POLL, |m| (m.wait * 2).min(MAX_WAIT));
        self.reads.lookups += 1;
        let path = transcript_of(claude_dir, session);
        *missing = path.is_none().then(|| Missing {
            session: session.to_string(),
            search_at: now + wait,
            wait,
        });
        Some(Transcript {
            session: session.to_string(),
            path: path?,
            seen: None,
        })
    }
}

impl Transcript {
    fn turn(&self) -> Option<Turn> {
        self.seen.as_ref()?.found.turn.clone()
    }

    /// The session it continued in, when no turn follows the record of it.
    fn next(&self) -> Option<String> {
        self.seen.as_ref()?.found.next.clone().flatten()
    }

    /// Reads what the file gained since the last read, or finds its last turn
    /// afresh when it was rewritten; nothing when it is unchanged.
    fn refresh(&mut self, reads: &mut Reads) -> io::Result<()> {
        let meta = fs::metadata(&self.path)?;
        if !meta.is_file() {
            // Opening a FIFO would hang the refresh.
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let stamp = Stamp::of(&meta);
        if self.seen.as_ref().is_some_and(|s| s.stamp == stamp) {
            return Ok(());
        }
        let mut file = File::open(&self.path)?;
        let stamp = Stamp::of(&file.metadata()?);
        let grown = self.seen.take().filter(|s| stamp.grew_from(&s.stamp));
        self.seen = Some(match grown {
            Some(seen) if seen.tail_is_in(&mut file, reads)? => {
                seen.appended(&mut file, stamp, reads)?
            }
            _ => Seen::from_end(&mut file, stamp, reads)?,
        });
        Ok(())
    }
}

impl Seen {
    /// Whether the last bytes read are still in place, so the file was
    /// appended to, not rewritten.
    fn tail_is_in(&self, file: &mut File, reads: &mut Reads) -> io::Result<bool> {
        let end = self.stamp.len;
        let mut tail = vec![];
        read_at(file, end - self.tail.len() as u64..end, &mut tail, reads)?;
        Ok(tail == self.tail)
    }

    fn appended(self, file: &mut File, stamp: Stamp, reads: &mut Reads) -> io::Result<Seen> {
        let mut lines = self.partial;
        let known = lines.len();
        read_at(file, self.stamp.len..stamp.len, &mut lines, reads)?;
        let mut tail = self.tail;
        tail.extend_from_slice(last_bytes(&lines[known..]));
        let tail = last_bytes(&tail).to_vec();
        let mut found = Found::default();
        for line in lines.rsplit(|b| *b == b'\n') {
            found.look_at(line);
            if found.all() {
                break;
            }
        }
        let complete = (lines.iter().rposition(|b| *b == b'\n')).map_or(0, |end| end + 1);
        Ok(Seen {
            stamp,
            tail,
            partial: lines.split_off(complete),
            found: Found {
                turn: found.turn.or(self.found.turn),
                next: found.next.or(self.found.next),
            },
        })
    }

    /// Reads back from the end until both the last turn and what the
    /// conversation did last are found.
    fn from_end(file: &mut File, stamp: Stamp, reads: &mut Reads) -> io::Result<Seen> {
        let mut found = Found::default();
        let mut partial = None;
        let mut tail = None;
        // The blocks of the line being put together, its end first.
        let mut pieces: Vec<Vec<u8>> = vec![];
        let mut whole = |pieces: &mut Vec<Vec<u8>>| {
            let line: Vec<u8> = pieces.drain(..).rev().flatten().collect();
            found.look_at(&line);
            partial.get_or_insert(line);
            found.all()
        };
        let mut end = stamp.len;
        let mut done = false;
        while end > 0 && !done {
            let start = end.saturating_sub(BLOCK);
            let mut block = vec![];
            read_at(file, start..end, &mut block, reads)?;
            tail.get_or_insert_with(|| last_bytes(&block).to_vec());
            while let Some(newline) = block.iter().rposition(|b| *b == b'\n') {
                pieces.push(block.split_off(newline + 1));
                block.pop();
                done = whole(&mut pieces);
                if done {
                    break;
                }
            }
            pieces.push(block);
            end = start;
        }
        if !done {
            whole(&mut pieces);
        }
        Ok(Seen {
            stamp,
            tail: tail.unwrap_or_default(),
            partial: partial.unwrap_or_default(),
            found,
        })
    }
}

fn last_bytes(bytes: &[u8]) -> &[u8] {
    &bytes[bytes.len().saturating_sub(TAIL_LEN)..]
}

fn read_at(
    file: &mut File,
    range: std::ops::Range<u64>,
    into: &mut Vec<u8>,
    reads: &mut Reads,
) -> io::Result<()> {
    file.seek(SeekFrom::Start(range.start))?;
    reads.bytes += file.take(range.end - range.start).read_to_end(into)? as u64;
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use std::cell::Cell;
    use std::io::Write;
    use std::rc::Rc;
    use std::sync::Mutex;
    use std::sync::mpsc::Sender;
    use std::time::Duration;

    use super::super::mail::Mail;
    use super::super::tests::{dirs, entry, none_backgrounded, serve_whole};
    use super::super::{Dirs, Request, Response, read_turns};
    use super::*;
    use crate::authority::MemAuthority;
    use crate::herd_view::Options;
    use crate::herdr::fake::FakeHerdr;
    use crate::ledger::{FileLedger, Ledger, MemLedger};
    use crate::report::{Body, Entry, FileMailboxes, Mailboxes};
    use crate::transcript_bench::{
        report, ten_members, timed, timed_after, turn_records, write_transcript,
    };

    const AT: &str = "2026-12-01T00:00:00.000Z";

    /// Claude's dir, and the members recorded with a session each.
    struct World {
        claude: tempfile::TempDir,
        entries: BTreeMap<String, AgentRecord>,
        now: Rc<Cell<Instant>>,
        transcripts: Transcripts,
    }

    /// What each listing was asked, and where to send its answer.
    type Asking = Receiver<(BTreeSet<String>, Sender<BTreeSet<String>>)>;

    impl World {
        fn new(members: &[(&str, &str)]) -> World {
            let entries = members.iter().map(|(name, session)| {
                let mut member = entry(name, None);
                member.session_id = Some(session.to_string());
                (name.to_string(), member)
            });
            let now = Rc::new(Cell::new(Instant::now()));
            let clock = now.clone();
            World {
                claude: tempfile::tempdir().unwrap(),
                entries: entries.collect(),
                now,
                transcripts: Transcripts::new(none_backgrounded, move || clock.get()),
            }
        }

        /// Has each listing wait for the test to answer it.
        fn listings_answered_here(&mut self) -> Asking {
            let (asked, asking) = mpsc::channel();
            let asked = Mutex::new(asked);
            let clock = self.now.clone();
            let listing = move |sessions: &BTreeSet<String>, _: &Path| {
                let (answer, answered) = mpsc::channel();
                let asked = asked.lock().unwrap().send((sessions.clone(), answer));
                asked.map_or_else(|_| BTreeSet::new(), |_| answered.recv().unwrap_or_default())
            };
            self.transcripts = Transcripts::new(listing, move || clock.get());
            asking
        }

        /// Waits for the listing under way to have answered.
        fn listed(&mut self) {
            let listings = &mut self.transcripts.listings;
            while listings.answer.is_none() {
                assert!(listings.asked.is_some(), "no listing under way");
                std::thread::sleep(Duration::from_millis(1));
                listings.take_answer();
            }
        }

        fn path(&self, session: &str) -> PathBuf {
            self.claude
                .path()
                .join(format!("projects/p/{session}.jsonl"))
        }

        fn append(&self, session: &str, text: &str) -> u64 {
            let path = self.path(session);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let mut file = File::options()
                .create(true)
                .append(true)
                .open(path)
                .unwrap();
            file.write_all(text.as_bytes()).unwrap();
            text.len() as u64
        }

        fn turn(&self, session: &str, tokens: u64) -> u64 {
            self.append(session, &turn_records(session, AT, tokens))
        }

        /// [`World::read_now`], a [`POLL`] after the last.
        fn read(&mut self, name: &str) -> (Option<u64>, Reads) {
            self.now.set(self.now.get() + POLL);
            self.read_now(name)
        }

        /// The tokens of `name`'s last turn, and what finding it took.
        fn read_now(&mut self, name: &str) -> (Option<u64>, Reads) {
            let before = self.transcripts.reads;
            let names = self.entries.keys().map(String::as_str);
            let turns = self
                .transcripts
                .turns(&self.entries, names, self.claude.path());
            let after = self.transcripts.reads;
            let reads = Reads {
                bytes: after.bytes - before.bytes,
                lookups: after.lookups - before.lookups,
            };
            (turns.get(name).map(|t| t.tokens), reads)
        }

        fn tokens(&mut self, name: &str) -> Option<u64> {
            self.read(name).0
        }
    }

    const NOTHING: Reads = Reads {
        bytes: 0,
        lookups: 0,
    };

    fn bytes(bytes: u64) -> Reads {
        Reads { bytes, lookups: 0 }
    }

    /// A read of `appended` bytes, and of the tail before them.
    fn gained(appended: u64) -> Reads {
        bytes(appended + TAIL_LEN as u64)
    }

    /// A record that is no turn and no continuation, `len` bytes with its newline.
    fn filler(len: usize) -> String {
        let empty = r#"{"type":"attachment","text":""}"#.len() + 1;
        let text = "x".repeat(len - empty);
        format!("{{\"type\":\"attachment\",\"text\":\"{text}\"}}\n")
    }

    fn continued_in(next: &str) -> String {
        format!("{{\"type\":\"continued-in\",\"continuedInSessionId\":\"{next}\"}}\n")
    }

    #[test]
    fn an_unchanged_transcript_is_neither_read_nor_looked_for_again() {
        let mut w = World::new(&[("a", "s")]);
        w.turn("s", 70_000);
        let (tokens, first) = w.read("a");
        assert_eq!((tokens, first.lookups), (Some(70_000), 1));
        assert_eq!(w.read("a"), (Some(70_000), NOTHING));
        assert_eq!(w.read("a"), (Some(70_000), NOTHING));
    }

    #[test]
    fn only_the_bytes_appended_to_a_transcript_are_read() {
        let mut w = World::new(&[("a", "s")]);
        for _ in 0..20 {
            w.turn("s", 70_000);
        }
        w.read("a");
        let appended = w.turn("s", 80_000);
        assert_eq!(w.read("a"), (Some(80_000), gained(appended)));
        let appended = w.append("s", &filler(10_000));
        assert_eq!(w.read("a"), (Some(80_000), gained(appended)));
    }

    #[test]
    fn a_record_caught_half_written_is_read_once_it_ends() {
        let mut w = World::new(&[("a", "s")]);
        w.turn("s", 70_000);
        let next = turn_records("s", AT, 80_000);
        let (start, rest) = next.split_at(next.len() - 100);
        w.append("s", start);
        assert_eq!(w.tokens("a"), Some(70_000));
        assert_eq!(w.read("a"), (Some(70_000), NOTHING));
        w.append("s", rest);
        assert_eq!(w.read("a"), (Some(80_000), gained(100)));
    }

    #[test]
    fn a_first_read_of_50_mb_reads_only_the_tail_that_holds_the_last_turn() {
        let mut w = World::new(&[("a", "s")]);
        write_transcript(&w.path("s"), "s", 50_000_000);
        let last = turn_records("s", AT, 123_000);
        let assistant = last.lines().last().unwrap().to_string() + "\n";
        let tail = 64 * 1024;
        w.append("s", &assistant);
        w.append("s", &filler(tail - assistant.len()));
        let (tokens, reads) = w.read("a");
        assert_eq!(tokens, Some(123_000));
        assert!(reads.bytes <= tail as u64 + BLOCK, "{reads:?}");
    }

    #[test]
    fn a_first_read_goes_back_past_long_records_to_the_last_main_thread_turn_with_usage() {
        let mut w = World::new(&[("a", "s")]);
        w.turn("s", 60_000);
        w.turn("s", 70_000);
        let turn = turn_records("s", AT, 90_000);
        w.append(
            "s",
            &turn.replace("\"isSidechain\":false", "\"isSidechain\":true"),
        );
        w.append(
            "s",
            "{\"type\":\"assistant\",\"message\":{\"usage\":{\"input_tokens\":0}}}\n",
        );
        w.append("s", &filler(3 * BLOCK as usize + 17));
        w.append("s", &filler(BLOCK as usize));
        assert_eq!(w.tokens("a"), Some(70_000));
        assert_eq!(
            crate::context::last_turn(&w.path("s")).map(|t| t.tokens),
            Some(70_000)
        );
    }

    #[test]
    fn a_transcript_without_a_turn_yet_gives_none_until_it_has_one() {
        let mut w = World::new(&[("a", "s")]);
        assert_eq!(w.tokens("a"), None);
        let whole = w.append("s", &filler(100));
        assert_eq!(w.tokens("a"), None);
        let appended = w.turn("s", 70_000);
        assert_eq!(w.read("a"), (Some(70_000), bytes(whole + appended)));
    }

    #[test]
    fn a_transcript_rewritten_shorter_is_read_afresh() {
        let mut w = World::new(&[("a", "s")]);
        w.turn("s", 70_000);
        w.turn("s", 80_000);
        assert_eq!(w.tokens("a"), Some(80_000));
        fs::write(w.path("s"), turn_records("s", AT, 30_000)).unwrap();
        assert_eq!(w.tokens("a"), Some(30_000));
    }

    #[test]
    fn a_transcript_rewritten_in_place_to_a_longer_file_is_read_afresh() {
        let mut w = World::new(&[("a", "s")]);
        w.turn("s", 800_000);
        assert_eq!(w.tokens("a"), Some(800_000));
        // Its last turn ends before what was already read does.
        let old = fs::metadata(w.path("s")).unwrap().len() as usize;
        let rewritten = turn_records("s", AT, 30_000) + &filler(old);
        fs::write(w.path("s"), rewritten).unwrap();
        assert_eq!(w.tokens("a"), Some(30_000));
        let appended = w.turn("s", 40_000);
        assert_eq!(w.read("a"), (Some(40_000), gained(appended)));
    }

    /// How many of `polls` reads, a [`POLL`] apart, searched for a transcript.
    fn searches(w: &mut World, polls: u32, tokens: Option<u64>) -> u64 {
        let reads = (0..polls).map(|_| w.read("a"));
        let searched = reads.map(|(found, reads)| {
            assert_eq!(found, tokens);
            reads.lookups
        });
        searched.sum()
    }

    /// Reads a [`POLL`] apart until `a`'s last turn has `tokens`, for at most
    /// [`MAX_WAIT`].
    fn found_soon(w: &mut World, tokens: u64) {
        let polls = MAX_WAIT.as_secs() / POLL.as_secs();
        assert!((0..polls).any(|_| w.tokens("a") == Some(tokens)));
    }

    #[test]
    fn a_missing_transcript_is_searched_for_ever_less_often_and_found_soon_after_it_appears() {
        let mut w = World::new(&[("a", "s")]);
        // At 0, 2, 6, 14, 30 and 46 seconds.
        assert_eq!(searches(&mut w, 30, None), 6);
        w.turn("s", 70_000);
        found_soon(&mut w, 70_000);
        assert_eq!(w.read("a"), (Some(70_000), NOTHING));
    }

    #[test]
    fn a_missing_continuation_is_searched_for_ever_less_often_and_found_soon_after_it_appears() {
        for polls_until_answered in [0, 10] {
            let mut w = World::new(&[("a", "s")]);
            let asking = w.listings_answered_here();
            w.turn("s", 70_000);
            w.append("s", &continued_in("t"));
            // One search more, for `s`.
            assert_eq!(searches(&mut w, 30, Some(70_000)), 7);
            w.turn("t", 20_000);
            let polls = MAX_WAIT.as_secs() / POLL.as_secs();
            assert!((0..polls).any(|_| searches(&mut w, 1, Some(70_000)) == 1));

            // Found, it isn't searched for again while its listing runs.
            let (asked, answer) = asking.recv().unwrap();
            assert_eq!(asked, sessions(&["t"]));
            assert_eq!(searches(&mut w, polls_until_answered, Some(70_000)), 0);
            answer.send(sessions(&[])).unwrap();
            w.listed();
            assert_eq!(w.read("a").0, Some(20_000));
            assert_eq!(w.read("a"), (Some(20_000), NOTHING));
        }
    }

    #[test]
    fn a_new_session_is_looked_for_at_once_while_the_last_ones_transcript_is_missing() {
        let mut w = World::new(&[("a", "s")]);
        searches(&mut w, 30, None);
        w.turn("t", 20_000);
        w.entries.get_mut("a").unwrap().session_id = Some("t".into());
        assert_eq!(w.tokens("a"), Some(20_000));
    }

    #[test]
    fn a_changed_session_id_is_looked_for_once_and_a_vanished_transcript_again() {
        let mut w = World::new(&[("a", "s")]);
        w.turn("s", 70_000);
        w.turn("t", 20_000);
        w.read("a");

        w.entries.get_mut("a").unwrap().session_id = Some("t".into());
        let (tokens, reads) = w.read("a");
        assert_eq!((tokens, reads.lookups), (Some(20_000), 1));
        assert_eq!(w.read("a"), (Some(20_000), NOTHING));

        let elsewhere = w.claude.path().join("projects/q");
        fs::create_dir(&elsewhere).unwrap();
        fs::rename(w.path("t"), elsewhere.join("t.jsonl")).unwrap();
        assert_eq!(w.tokens("a"), None);
        assert_eq!(w.tokens("a"), Some(20_000));
    }

    #[test]
    fn a_fifo_in_a_transcripts_place_doesnt_hang_the_refresh() {
        let mut w = World::new(&[("a", "s")]);
        w.turn("s", 70_000);
        w.read("a");
        fs::remove_file(w.path("s")).unwrap();
        let made = std::process::Command::new("mkfifo")
            .arg(w.path("s"))
            .status();
        assert!(made.unwrap().success());
        assert_eq!(w.tokens("a"), None);
        assert_eq!(w.tokens("a"), None);
    }

    #[test]
    fn a_conversation_continued_in_another_session_is_read_there() {
        let mut w = World::new(&[("a", "s")]);
        w.turn("s", 70_000);
        assert_eq!(w.tokens("a"), Some(70_000));
        w.append("s", &continued_in("t"));
        w.turn("t", 20_000);
        w.read("a");
        w.listed();
        assert_eq!(w.tokens("a"), Some(20_000));
        assert_eq!(w.read("a"), (Some(20_000), NOTHING));
        let appended = w.turn("t", 30_000);
        assert_eq!(w.read("a"), (Some(30_000), gained(appended)));

        // Resumed, it goes on in its own transcript.
        w.turn("s", 75_000);
        assert_eq!(w.tokens("a"), Some(75_000));
    }

    #[test]
    fn a_cycle_of_continuations_is_no_continuation() {
        let mut w = World::new(&[("a", "s")]);
        for (session, next, tokens) in [("s", "t", 70_000), ("t", "s", 20_000)] {
            w.turn(session, tokens);
            w.append(session, &continued_in(next));
        }
        w.read("a");
        w.listed();
        assert_eq!(w.tokens("a"), Some(70_000));
    }

    fn sessions(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_read_within_a_poll_of_the_last_touches_no_file_and_is_due_at_the_next_poll() {
        let mut w = World::new(&[("a", "s")]);
        w.turn("s", 70_000);
        w.read("a");
        assert_eq!(w.transcripts.due, None);
        let next_poll = w.now.get() + POLL;

        w.turn("s", 80_000);
        for _ in 0..19 {
            w.now.set(w.now.get() + POLL / 20);
            assert_eq!(w.read_now("a"), (Some(70_000), NOTHING));
            assert_eq!(w.transcripts.due, Some(next_poll));
        }

        w.now.set(next_poll);
        assert_eq!(w.read_now("a").0, Some(80_000));
        assert_eq!(w.transcripts.due, None);
    }

    #[test]
    fn a_read_held_back_gives_no_turn_of_a_session_since_replaced() {
        let mut w = World::new(&[("a", "s")]);
        w.turn("s", 70_000);
        w.turn("t", 20_000);
        w.read("a");
        w.entries.get_mut("a").unwrap().session_id = Some("t".into());
        assert_eq!(w.read_now("a"), (None, NOTHING));
        assert_eq!(w.tokens("a"), Some(20_000));
    }

    #[test]
    fn one_listing_at_a_time_covers_every_member_and_each_keeps_its_turn_until_it_answers() {
        let mut w = World::new(&[("a", "s"), ("b", "u"), ("c", "v")]);
        let asking = w.listings_answered_here();
        for session in ["s", "u", "v"] {
            w.turn(session, 70_000);
        }
        w.read("a");
        assert!(asking.try_recv().is_err(), "nothing to ask yet");

        for (session, next) in [("s", "t"), ("u", "background")] {
            w.append(session, &continued_in(next));
            w.turn(next, 20_000);
        }
        assert_eq!(w.tokens("a"), Some(70_000));
        let (asked, answer) = asking.recv().unwrap();
        assert_eq!(asked, sessions(&["t", "background"]));

        // `v` continues while that listing runs, so the next one is asked of it.
        w.append("v", &continued_in("x"));
        w.turn("x", 30_000);
        for name in ["a", "b", "c"] {
            assert_eq!(w.tokens(name), Some(70_000));
            assert_eq!(w.read(name), (Some(70_000), NOTHING), "looked for once");
            assert_eq!(w.transcripts.due, Some(w.now.get() + POLL));
        }
        assert!(asking.try_recv().is_err(), "one listing at a time");

        answer.send(sessions(&["background"])).unwrap();
        w.listed();
        assert_eq!(w.tokens("a"), Some(20_000));
        let (asked, answer) = asking.recv().unwrap();
        assert_eq!(asked, sessions(&["x"]));
        answer.send(sessions(&[])).unwrap();
        w.listed();
        assert_eq!(w.tokens("c"), Some(30_000));
        assert_eq!(w.tokens("b"), Some(70_000));
        assert_eq!(w.transcripts.due, None);
        assert!(asking.try_recv().is_err(), "nothing left to ask");
    }

    #[test]
    fn a_listing_that_fails_lets_the_move_go_ahead() {
        let mut w = World::new(&[("a", "s")]);
        let asking = w.listings_answered_here();
        w.append("s", &continued_in("t"));
        w.turn("t", 20_000);
        assert_eq!(w.tokens("a"), None);
        drop(asking.recv().unwrap());
        w.listed();
        assert_eq!(w.tokens("a"), Some(20_000));
    }

    #[test]
    fn a_continuation_in_the_background_or_anothers_session_is_not_followed_and_asked_of_once() {
        let mut w = World::new(&[("a", "s"), ("b", "u"), ("c", "theirs")]);
        let asking = w.listings_answered_here();
        for (session, next) in [("s", "background"), ("u", "theirs")] {
            w.turn(session, 70_000);
            w.append(session, &continued_in(next));
            w.turn(next, 20_000);
        }
        assert_eq!(w.tokens("b"), Some(70_000));
        let (asked, answer) = asking.recv().unwrap();
        assert_eq!(asked, sessions(&["background"]));
        answer.send(asked).unwrap();
        w.listed();
        assert_eq!(w.tokens("a"), Some(70_000));
        assert_eq!(w.tokens("b"), Some(70_000));
        assert_eq!(w.read("b"), (Some(70_000), NOTHING));
        assert!(asking.try_recv().is_err(), "asked of once");
    }

    #[test]
    fn a_member_no_longer_named_is_forgotten() {
        let mut w = World::new(&[("a", "s")]);
        w.turn("s", 70_000);
        w.read("a");
        w.now.set(w.now.get() + POLL);
        let none = std::iter::empty();
        w.transcripts.turns(&w.entries, none, w.claude.path());
        assert!(w.transcripts.members.is_empty());
    }

    /// Ten members of a herd with a template's own limit, as a refresh reads
    /// them: their ledger, mailboxes and herd file under `root`, and their
    /// transcripts in its `claude`.
    fn ten_members_under(root: &Path) -> MemLedger {
        ten_members(&root.join("claude"));
        fs::create_dir_all(root.join("config/herds")).unwrap();
        let herd =
            "repo = \"/r\"\n[template.t]\nparams = []\nprompt = \"p\"\ncontext_limit = \"60%\"\n";
        fs::write(root.join("config/herds/bench.toml"), herd).unwrap();
        let state = root.join("state/loopherd");
        fs::create_dir_all(&state).unwrap();
        let mut ledger = FileLedger::new(state.join("ledger.json"));
        let mailboxes = FileMailboxes::at(&crate::report::local::dir(&state));
        for i in 0..10 {
            let mut member = entry(&format!("m{i}"), Some("bench"));
            member.session_id = Some(format!("s{i}"));
            member.template = Some("t".into());
            member.claude_config_dir = Some(root.join("claude"));
            let start = Entry::new(SystemTime::now(), Body::Start { resumed: true });
            mailboxes.append(&member.name, &start).unwrap();
            ledger.record(member).unwrap();
        }
        MemLedger(ledger.entries().unwrap(), vec![])
    }

    /// 64 KiB of a turn's records with a long tool result after the turn.
    fn grown_by_64_kib() -> String {
        let turn = turn_records("s", "2100-01-01T00:00:00.000Z", 123_000);
        let rest = 64 * 1024 - turn.len();
        turn + &filler(rest)
    }

    #[test]
    #[ignore = "a benchmark, for a release build"]
    fn view_transcript_reads() {
        let root = tempfile::tempdir().unwrap();
        let ledger = ten_members_under(root.path());
        let paths: Vec<PathBuf> = (0..10)
            .map(|i| root.path().join(format!("claude/projects/p/s{i}.jsonl")))
            .collect();
        let dirs = Dirs {
            herds: crate::herd::Paths::under(&root.path().join("config")),
            ..dirs(&root.path().join("mail"))
        };
        let request = Request::Read(Options::default());
        let authority = MemAuthority::new(ledger);
        let Response::Read(_, Ok(read)) =
            serve_whole(request, &FakeHerdr::new(&[]), authority, &dirs)
        else {
            unreachable!()
        };
        let read = &read.0;
        // What the change adds to a refresh: the reads and the limits.
        let pass = |transcripts: &mut Transcripts| {
            let mut mail = Mail::default();
            read_turns(&mut mail, read, &dirs.herds, transcripts);
            assert!((0..10).all(|i| mail.context_use(&format!("m{i}")).is_some()));
        };
        // Each pass comes a poll after the last, so none is held back.
        let new = || {
            let now = Cell::new(Instant::now());
            Transcripts::new(none_backgrounded, move || {
                now.set(now.get() + POLL);
                now.get()
            })
        };
        let reads_of = |pass: &mut dyn FnMut(&mut Transcripts), t: &mut Transcripts| {
            let before = t.reads.bytes;
            pass(t);
            t.reads.bytes - before
        };

        for (i, mb) in [(0, 1), (4, 10), (7, 50)] {
            let path = &paths[i];
            let first = |reads: &mut Reads| {
                let mut transcript = Transcript {
                    session: "s".into(),
                    path: path.clone(),
                    seen: None,
                };
                transcript.refresh(reads).unwrap();
                assert!(transcript.turn().is_some());
            };
            let mut reads = Reads::default();
            first(&mut reads);
            let times = timed(|| first(&mut Reads::default()));
            report(&format!("first read, {mb} MB"), times, reads.bytes);
        }
        let times = timed(|| pass(&mut new()));
        let bytes = reads_of(&mut |t| pass(t), &mut new());
        report("a pass over 10 members, first reads", times, bytes);

        let mut kept = new();
        pass(&mut kept);
        let bytes = reads_of(&mut |t| pass(t), &mut kept);
        let times = timed(|| pass(&mut kept));
        report("a pass over 10 members, unchanged", times, bytes);

        let more = grown_by_64_kib();
        let grow = || {
            for path in &paths {
                let mut file = File::options().append(true).open(path).unwrap();
                file.write_all(more.as_bytes()).unwrap();
            }
        };
        grow();
        let bytes = reads_of(&mut |t| pass(t), &mut kept);
        let times = timed_after(grow, || pass(&mut kept));
        report("a pass over 10 members, each grown 64 KiB", times, bytes);
    }

    /// Lays out a state, config and Claude dir for a real `loopherd view` of
    /// ten members, and `more.jsonl` to append to their transcripts, under
    /// `$LOOPHERD_BENCH_DIR`.
    #[test]
    #[ignore = "writes 184 MB where LOOPHERD_BENCH_DIR says"]
    fn lay_out_ten_members_for_a_view() {
        let root = PathBuf::from(std::env::var_os("LOOPHERD_BENCH_DIR").unwrap());
        ten_members_under(&root);
        fs::write(root.join("more.jsonl"), grown_by_64_kib()).unwrap();
    }
}
