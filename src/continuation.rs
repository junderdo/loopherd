//! Claude Code can move a conversation to a new session without running a
//! SessionStart hook; the old transcript then holds a `continued-in` record
//! naming the new session (D33).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::SystemTime;

use anyhow::Result;
use serde_json::Value;

use crate::ledger::{AgentRecord, Ledger};

/// More hops than any real chain, so a runaway one still ends.
pub const MAX_HOPS: usize = 32;

/// The session `session` lives on in, found among Claude's transcripts under
/// `claude_dir`; `session` itself when its transcript isn't there.
pub fn live_session(claude_dir: &Path, session: &str) -> String {
    transcript_of(claude_dir, session)
        .map(|t| session_in(&live_transcript(&t)))
        .unwrap_or_else(|| session.to_string())
}

/// Moves `member`'s recorded session to the one [`live_for`] resolves it to,
/// unless the ledger's entry no longer records the session `member` was read
/// with; the entry as saved when it tried.
pub fn follow_recorded(
    ledger: &mut dyn Ledger,
    entries: &BTreeMap<String, AgentRecord>,
    member: &AgentRecord,
    live: &dyn Fn(&str) -> String,
    backgrounded: &dyn Fn(&str, &Path) -> Option<String>,
) -> Result<Option<AgentRecord>> {
    let Some(recorded) = &member.session_id else {
        return Ok(None);
    };
    let resolved = live_for(entries, member, recorded, live, backgrounded);
    if &resolved == recorded {
        return Ok(None);
    }
    let updated = ledger.update(&member.name, &mut |record| {
        if record.session_id == member.session_id {
            record.session_id = Some(resolved.clone());
        }
        Ok(())
    })?;
    Ok(Some(updated))
}

/// `session` as `live` resolves it, unless another live member than `member`
/// in `entries` records that one or `backgrounded` names it as running in the
/// background (D398). `backgrounded` runs only for a session that would move,
/// and one that can't tell answers `None`, so the move goes ahead.
pub fn live_for(
    entries: &BTreeMap<String, AgentRecord>,
    member: &AgentRecord,
    session: &str,
    live: &dyn Fn(&str) -> String,
    backgrounded: &dyn Fn(&str, &Path) -> Option<String>,
) -> String {
    let resolved = live(session);
    if resolved == session {
        return resolved;
    }
    let owned = entries.values().any(|e| {
        !e.retired && e.name != member.name && e.session_id.as_deref() == Some(resolved.as_str())
    });
    match owned || backgrounded(&resolved, &member.repo).is_some() {
        true => session.to_string(),
        false => resolved,
    }
}

/// Follows `transcript`'s `continued-in` records to the transcript its
/// conversation lives on in, looking in its own project first and then in the
/// others, and stopping at a missing transcript or [`MAX_HOPS`]. A cycle means
/// no continuation, so every session in it resolves to itself.
pub fn live_transcript(transcript: &Path) -> PathBuf {
    let mut current = transcript.to_path_buf();
    let mut seen = HashSet::from([session_in(&current)]);
    for _ in 0..MAX_HOPS {
        let Some(next) = continued_in(&current) else {
            break;
        };
        if !seen.insert(next.clone()) {
            return transcript.to_path_buf();
        }
        let sibling = current.with_file_name(format!("{next}.jsonl"));
        let found = match sibling.is_file() {
            true => Some(sibling),
            false => current
                .parent()
                .and_then(Path::parent)
                .and_then(|projects| in_projects(projects, &next)),
        };
        let Some(found) = found else {
            break;
        };
        current = found;
    }
    current
}

/// `projects/<project>/<session>.jsonl`, in whichever project holds it.
pub fn transcript_of(claude_dir: &Path, session: &str) -> Option<PathBuf> {
    in_projects(&claude_dir.join("projects"), session)
}

fn in_projects(projects: &Path, session: &str) -> Option<PathBuf> {
    if !is_plain_name(session) {
        return None;
    }
    let name = format!("{session}.jsonl");
    fs::read_dir(projects)
        .ok()?
        .flatten()
        .map(|project| project.path().join(&name))
        .find(|path| path.is_file())
}

/// The session a transcript records: its file name without `.jsonl`.
pub fn session_in(transcript: &Path) -> String {
    transcript
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// A transcript as read when it was file `id`, had `len` bytes and was
/// modified at `modified`: `last` covers its complete lines, the first
/// `scanned` bytes, which end in `tail`.
struct Seen {
    id: Option<FileId>,
    len: u64,
    modified: SystemTime,
    scanned: u64,
    tail: Vec<u8>,
    last: Option<Next>,
    next: Next,
}

/// How much of what was read is kept to tell an append from a rewrite.
pub const TAIL_LEN: usize = 256;

/// The last `continued-in`, `user` or `assistant` record: the session it
/// continued in, or none for a turn or an unusable record.
pub type Next = Option<String>;

/// The device and inode a path names, so a file renamed over it is told apart.
pub type FileId = (u64, u64);

#[cfg(unix)]
pub fn file_id(meta: &fs::Metadata) -> Option<FileId> {
    use std::os::unix::fs::MetadataExt;
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
pub fn file_id(_: &fs::Metadata) -> Option<FileId> {
    None
}

/// Transcripts already read. Claude only appends to them, so a watch tick
/// reads just what was added since the last one, while the file is the same
/// one, its modified time hasn't gone back and the last [`TAIL_LEN`] bytes
/// read are still in place. A rewrite of only earlier bytes goes unseen (D217).
static SEEN: LazyLock<Mutex<HashMap<PathBuf, Seen>>> = LazyLock::new(Default::default);

/// The session the last `continued-in` record names, when it is a plain file
/// name and no turn follows it: a resumed session goes on in its own transcript.
fn continued_in(transcript: &Path) -> Option<String> {
    let seen = || SEEN.lock().unwrap_or_else(|e| e.into_inner());
    let Ok(meta) = fs::metadata(transcript) else {
        seen().remove(transcript);
        return None;
    };
    let id = file_id(&meta);
    let len = meta.len();
    let Ok(modified) = meta.modified() else {
        return last_record(&read_from(transcript, 0)?).flatten();
    };
    let grown = match seen().get(transcript) {
        Some(s) if (s.id, s.len, s.modified) == (id, len, modified) => return s.next.clone(),
        Some(s) if s.id == id && s.modified <= modified && s.len < len => {
            Some((s.scanned, s.tail.clone(), s.last.clone()))
        }
        _ => None,
    };
    let appended = grown.and_then(|(scanned, tail, last)| {
        let bytes = appended_after(transcript, scanned, &tail)?;
        Some((scanned, tail, last, bytes))
    });
    let (from, mut tail, earlier, bytes) = match appended {
        Some(appended) => appended,
        None => (0, Vec::new(), None, read_from(transcript, 0)?),
    };
    let (complete, partial) = match bytes.iter().rposition(|b| *b == b'\n') {
        Some(end) => bytes.split_at(end + 1),
        None => (&[][..], &bytes[..]),
    };
    let last = last_record(complete).or(earlier);
    let next = last_record(partial).or(last.clone()).flatten();
    let scanned = from + complete.len() as u64;
    tail.extend_from_slice(&complete[complete.len().saturating_sub(TAIL_LEN)..]);
    tail.drain(..tail.len().saturating_sub(TAIL_LEN));
    seen().insert(
        transcript.to_path_buf(),
        Seen {
            id,
            len,
            modified,
            scanned,
            tail,
            last,
            next: next.clone(),
        },
    );
    next
}

/// The bytes past the first `scanned`, unless those no longer end in `tail`:
/// the file was then rewritten in place, not appended to.
fn appended_after(path: &Path, scanned: u64, tail: &[u8]) -> Option<Vec<u8>> {
    let bytes = read_from(path, scanned - tail.len() as u64)?;
    bytes.strip_prefix(tail).map(<[u8]>::to_vec)
}

fn read_from(path: &Path, offset: u64) -> Option<Vec<u8>> {
    let mut file = fs::File::open(path).ok()?;
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

fn last_record(bytes: &[u8]) -> Option<Next> {
    let text = String::from_utf8_lossy(bytes);
    text.lines()
        .rev()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find_map(|record| next_of(&record))
}

/// What a transcript's record says of where the conversation goes next;
/// `None` for one that is neither a continuation nor a turn.
pub fn next_of(record: &Value) -> Option<Next> {
    match record["type"].as_str()? {
        "continued-in" => Some(
            record["continuedInSessionId"]
                .as_str()
                .filter(|s| is_plain_name(s))
                .map(str::to_string),
        ),
        "user" | "assistant" => Some(None),
        _ => None,
    }
}

pub fn is_plain_name(session: &str) -> bool {
    !(session.is_empty() || session.contains('/') || session.starts_with('.'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::MemLedger;
    use std::cell::RefCell;

    fn member(name: &str, session: &str) -> AgentRecord {
        AgentRecord {
            started_by: None,
            host: None,
            name: name.into(),
            pane_id: "w1:p1".into(),
            env_pane_id: None,
            env_pane_shell: None,
            tab_id: None,
            session_id: Some(session.into()),
            repo: "/src/repo".into(),
            worktree: None,
            branch: None,
            workspace: "w1".into(),
            workspace_label: None,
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

    /// `stub` continued in `bg`, which runs in the background, and `old` in `new`.
    fn continued(session: &str) -> String {
        match session {
            "stub" => "bg".into(),
            "old" => "new".into(),
            other => other.into(),
        }
    }

    fn listed(session: &str, repo: &Path) -> Option<String> {
        (session == "bg" && repo == Path::new("/src/repo")).then(|| "9dcf060f".into())
    }

    #[test]
    fn a_continuation_into_a_listed_background_session_is_not_followed() {
        let m = member("lh-1", "stub");
        let entries = BTreeMap::from([("lh-1".to_string(), m.clone())]);
        assert_eq!(live_for(&entries, &m, "stub", &continued, &listed), "stub");

        let mut ledger = MemLedger(entries.clone(), vec![]);
        let followed = follow_recorded(&mut ledger, &entries, &m, &continued, &listed).unwrap();
        assert_eq!(followed, None);
        assert_eq!(ledger.0["lh-1"].session_id.as_deref(), Some("stub"));
    }

    #[test]
    fn a_continuation_the_listing_does_not_name_is_followed() {
        let m = member("lh-1", "old");
        let entries = BTreeMap::from([("lh-1".to_string(), m.clone())]);
        assert_eq!(live_for(&entries, &m, "old", &continued, &listed), "new");

        let mut ledger = MemLedger(entries.clone(), vec![]);
        follow_recorded(&mut ledger, &entries, &m, &continued, &listed).unwrap();
        assert_eq!(ledger.0["lh-1"].session_id.as_deref(), Some("new"));
    }

    #[test]
    fn a_listing_that_fails_or_times_out_lets_the_move_go_ahead() {
        let m = member("lh-1", "stub");
        let entries = BTreeMap::from([("lh-1".to_string(), m.clone())]);
        let mut ledger = MemLedger(entries.clone(), vec![]);
        follow_recorded(&mut ledger, &entries, &m, &continued, &|_, _| None).unwrap();
        assert_eq!(ledger.0["lh-1"].session_id.as_deref(), Some("bg"));
    }

    #[test]
    fn the_listing_is_asked_only_about_a_session_that_would_move() {
        let asked = RefCell::new(vec![]);
        let backgrounded = |s: &str, _: &Path| {
            asked.borrow_mut().push(s.to_string());
            None
        };
        let m = member("lh-1", "new");
        let mut owner = member("lh-2", "bg");
        owner.pane_id = "w1:p2".into();
        let entries =
            BTreeMap::from([("lh-1".to_string(), m.clone()), ("lh-2".to_string(), owner)]);

        let mut ledger = MemLedger(entries.clone(), vec![]);
        follow_recorded(&mut ledger, &entries, &m, &continued, &backgrounded).unwrap();
        assert_eq!(
            live_for(&entries, &m, "new", &continued, &backgrounded),
            "new"
        );
        assert_eq!(
            live_for(&entries, &m, "stub", &continued, &backgrounded),
            "stub"
        );
        assert!(asked.borrow().is_empty(), "{:?}", asked.borrow());

        assert_eq!(
            live_for(&entries, &m, "old", &continued, &backgrounded),
            "new"
        );
        assert_eq!(*asked.borrow(), ["new"]);
    }

    struct Claude(tempfile::TempDir);

    impl Claude {
        fn new() -> Claude {
            Claude(tempfile::tempdir().unwrap())
        }

        fn dir(&self) -> &Path {
            self.0.path()
        }

        /// A transcript for `session` in project `p`, continued in `next` if given.
        fn transcript(&self, session: &str, next: Option<&str>) -> PathBuf {
            self.transcript_in("p", session, next)
        }

        fn transcript_in(&self, project: &str, session: &str, next: Option<&str>) -> PathBuf {
            let project = self.dir().join("projects").join(project);
            std::fs::create_dir_all(&project).unwrap();
            let mut lines = vec![format!(
                r#"{{"type":"user","sessionId":"{session}","message":{{"role":"user","content":"hi"}}}}"#
            )];
            if let Some(next) = next {
                lines.push(format!(
                    r#"{{"type":"continued-in","sessionId":"{session}","continuedInSessionId":"{next}"}}"#
                ));
            }
            lines.push(format!(
                r#"{{"type":"cost-state","sessionId":"{session}"}}"#
            ));
            let path = project.join(format!("{session}.jsonl"));
            std::fs::write(&path, lines.join("\n") + "\n").unwrap();
            path
        }
    }

    #[test]
    fn a_session_without_a_continued_in_record_is_its_own_live_session() {
        let c = Claude::new();
        c.transcript("a", None);
        assert_eq!(live_session(c.dir(), "a"), "a");
    }

    #[test]
    fn a_continued_session_resolves_to_the_session_it_continued_in() {
        let c = Claude::new();
        c.transcript("a", Some("b"));
        c.transcript("b", None);
        assert_eq!(live_session(c.dir(), "a"), "b");
    }

    #[test]
    fn a_chain_of_continuations_is_followed_to_its_end() {
        let c = Claude::new();
        c.transcript("a", Some("b"));
        c.transcript("b", Some("c"));
        c.transcript("c", None);
        assert_eq!(live_session(c.dir(), "a"), "c");
    }

    #[test]
    fn a_missing_target_transcript_stops_the_chain_at_the_last_session_found() {
        let c = Claude::new();
        c.transcript("a", Some("b"));
        c.transcript("b", Some("gone"));
        assert_eq!(live_session(c.dir(), "a"), "b");
    }

    #[test]
    fn a_cycle_is_no_continuation_so_each_session_in_it_is_its_own_live_one() {
        let c = Claude::new();
        c.transcript("a", Some("b"));
        c.transcript("b", Some("a"));
        for x in ["a", "b"] {
            let live = live_session(c.dir(), x);
            assert_eq!(live, x);
            assert_eq!(live_session(c.dir(), &live), live);
        }
    }

    #[test]
    fn a_chain_is_followed_at_most_32_hops() {
        let c = Claude::new();
        for i in 0..40 {
            c.transcript(&format!("s{i}"), Some(&format!("s{}", i + 1)));
        }
        c.transcript("s40", None);
        assert_eq!(live_session(c.dir(), "s0"), "s32");
        assert_eq!(live_session(c.dir(), "s30"), "s40");
    }

    #[test]
    fn a_continuation_into_another_project_is_followed() {
        let c = Claude::new();
        c.transcript_in("p", "a", Some("b"));
        c.transcript_in("q", "b", None);
        assert_eq!(live_session(c.dir(), "a"), "b");
    }

    #[test]
    fn a_continuation_naming_a_path_is_ignored() {
        let c = Claude::new();
        let elsewhere = tempfile::tempdir().unwrap();
        let target = elsewhere.path().join("x");
        std::fs::write(target.with_extension("jsonl"), "").unwrap();
        c.transcript("a", Some(target.to_str().unwrap()));
        assert_eq!(live_session(c.dir(), "a"), "a");
    }

    #[test]
    #[cfg(unix)]
    fn a_session_naming_a_path_has_no_transcript() {
        let c = Claude::new();
        c.transcript("a", None);
        let elsewhere = tempfile::tempdir().unwrap();
        let target = elsewhere.path().join("x");
        std::fs::write(target.with_extension("jsonl"), "").unwrap();
        assert_eq!(transcript_of(c.dir(), target.to_str().unwrap()), None);
    }

    #[test]
    fn a_transcript_with_invalid_utf8_is_still_followed() {
        let c = Claude::new();
        let a = c.transcript("a", Some("b"));
        c.transcript("b", None);
        let mut bytes = b"\xff\xfe not text\n".to_vec();
        bytes.extend(std::fs::read(&a).unwrap());
        std::fs::write(&a, bytes).unwrap();
        assert_eq!(live_session(c.dir(), "a"), "b");
    }

    #[test]
    fn an_unknown_session_or_one_that_isnt_a_plain_name_is_unchanged() {
        let c = Claude::new();
        c.transcript("a", Some("../x"));
        assert_eq!(live_session(c.dir(), "nope"), "nope");
        assert_eq!(live_session(c.dir(), "a"), "a");
    }

    #[test]
    fn a_session_resumed_after_its_continued_in_record_is_still_live() {
        let c = Claude::new();
        let a = c.transcript("a", Some("b"));
        c.transcript("b", None);
        let mut text = std::fs::read_to_string(&a).unwrap();
        text.push_str(r#"{"type":"user","sessionId":"a"}"#);
        text.push('\n');
        std::fs::write(&a, text).unwrap();
        assert_eq!(live_session(c.dir(), "a"), "a");
    }

    #[test]
    fn an_unchanged_transcript_is_not_read_again() {
        let c = Claude::new();
        let a = c.transcript("a", Some("b"));
        c.transcript("b", None);
        c.transcript("c", None);
        assert_eq!(live_session(c.dir(), "a"), "b");

        let text = std::fs::read_to_string(&a).unwrap();
        rewrite_keeping_mtime(&a, &text.replace(r#":"b""#, r#":"c""#));

        assert_eq!(live_session(c.dir(), "a"), "b");
    }

    fn rewrite_keeping_mtime(path: &Path, text: &str) {
        let modified = std::fs::metadata(path).unwrap().modified().unwrap();
        std::fs::write(path, text).unwrap();
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_modified(modified).unwrap();
    }

    #[test]
    fn a_transcript_rewritten_to_the_same_length_is_read_again() {
        let c = Claude::new();
        let a = c.transcript("a", Some("b"));
        c.transcript("b", None);
        c.transcript("c", None);
        assert_eq!(live_session(c.dir(), "a"), "b");

        let text = std::fs::read_to_string(&a).unwrap();
        std::fs::write(&a, text.replace(r#":"b""#, r#":"c""#)).unwrap();
        let file = std::fs::File::options().write(true).open(&a).unwrap();
        file.set_modified(SystemTime::now() + std::time::Duration::from_secs(60))
            .unwrap();

        assert_eq!(live_session(c.dir(), "a"), "c");
    }

    #[test]
    fn a_transcript_that_grew_is_read_only_past_what_was_read() {
        let c = Claude::new();
        let a = c.transcript("a", Some("b"));
        let padding = "x".repeat(TAIL_LEN);
        let padded = std::fs::read_to_string(&a).unwrap()
            + &format!("{{\"type\":\"cost-state\",\"text\":\"{padding}\"}}\n");
        std::fs::write(&a, padded).unwrap();
        c.transcript("b", None);
        c.transcript("c", None);
        assert_eq!(live_session(c.dir(), "a"), "b");

        let text = std::fs::read_to_string(&a).unwrap();
        let text = text.replace(r#":"b""#, r#":"c""#) + r#"{"type":"cost-state"}"# + "\n";
        rewrite_keeping_mtime(&a, &text);

        assert_eq!(live_session(c.dir(), "a"), "b");
    }

    #[test]
    fn a_short_transcript_appended_to_twice_is_read_only_past_what_was_read() {
        let c = Claude::new();
        let a = c.transcript("a", Some("b"));
        c.transcript("b", None);
        c.transcript("c", None);
        assert_eq!(live_session(c.dir(), "a"), "b");

        // The kept tail covers the whole file, so no edit to the file tells an
        // append from a whole read. Only an append keeps what the cache holds.
        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        seen.get_mut(&a).unwrap().last = Some(Some("c".into()));
        drop(seen);

        for _ in 0..2 {
            let text = std::fs::read_to_string(&a).unwrap();
            assert!(text.len() < TAIL_LEN, "{} bytes", text.len());
            rewrite_keeping_mtime(&a, &(text + r#"{"type":"cost-state"}"# + "\n"));
            assert_eq!(live_session(c.dir(), "a"), "c");
        }
    }

    /// Longer than [`Claude::transcript`]'s, and its last line spans where
    /// that one ended, so a read from there starts mid-record.
    fn longer_turns(session: &str) -> String {
        let padding = "x".repeat(500);
        format!(
            "{{\"type\":\"user\",\"sessionId\":\"{session}\"}}\n\
             {{\"type\":\"assistant\",\"sessionId\":\"{session}\",\"text\":\"{padding}\"}}\n"
        )
    }

    #[test]
    #[cfg(unix)]
    fn a_transcript_renamed_over_by_a_longer_file_is_read_whole() {
        let c = Claude::new();
        let a = c.transcript("a", Some("b"));
        c.transcript("b", None);
        assert_eq!(live_session(c.dir(), "a"), "b");

        let replacement = a.with_file_name("a.jsonl.tmp");
        std::fs::write(&replacement, longer_turns("a")).unwrap();
        std::fs::rename(&replacement, &a).unwrap();

        assert_eq!(live_session(c.dir(), "a"), "a");
    }

    #[test]
    fn a_transcript_whose_modified_time_went_back_is_read_whole() {
        let c = Claude::new();
        let a = c.transcript("a", Some("b"));
        c.transcript("b", None);
        assert_eq!(live_session(c.dir(), "a"), "b");

        let modified = std::fs::metadata(&a).unwrap().modified().unwrap();
        std::fs::write(&a, longer_turns("a")).unwrap();
        let file = std::fs::File::options().write(true).open(&a).unwrap();
        file.set_modified(modified - std::time::Duration::from_secs(60))
            .unwrap();

        assert_eq!(live_session(c.dir(), "a"), "a");
    }

    #[test]
    fn a_transcript_rewritten_in_place_to_a_longer_file_is_read_whole() {
        let c = Claude::new();
        let a = c.transcript("a", Some("b"));
        c.transcript("b", None);
        assert_eq!(live_session(c.dir(), "a"), "b");

        let before = std::fs::metadata(&a).unwrap();
        std::fs::write(&a, longer_turns("a")).unwrap();
        let file = std::fs::File::options().write(true).open(&a).unwrap();
        file.set_modified(before.modified().unwrap() + std::time::Duration::from_secs(60))
            .unwrap();
        let after = std::fs::metadata(&a).unwrap();
        assert_eq!(file_id(&after), file_id(&before));
        assert!(after.len() > before.len());

        assert_eq!(live_session(c.dir(), "a"), "a");
    }

    #[test]
    fn a_turn_appended_after_a_continued_in_record_is_read() {
        let c = Claude::new();
        let a = c.transcript("a", Some("b"));
        c.transcript("b", None);
        assert_eq!(live_session(c.dir(), "a"), "b");

        let text =
            std::fs::read_to_string(&a).unwrap() + r#"{"type":"user","sessionId":"a"}"# + "\n";
        rewrite_keeping_mtime(&a, &text);

        assert_eq!(live_session(c.dir(), "a"), "a");
    }

    #[test]
    fn a_last_line_still_being_written_is_read_again_once_it_ends() {
        let c = Claude::new();
        let a = c.transcript("a", None);
        c.transcript("b", None);
        assert_eq!(live_session(c.dir(), "a"), "a");

        let text = std::fs::read_to_string(&a).unwrap()
            + r#"{"type":"continued-in","continuedInSessionId":"b"}"#;
        std::fs::write(&a, &text).unwrap();
        assert_eq!(live_session(c.dir(), "a"), "b");
        assert_eq!(live_session(c.dir(), "a"), "b");

        std::fs::write(&a, text + "\n" + r#"{"type":"cost-state"}"# + "\n").unwrap();
        assert_eq!(live_session(c.dir(), "a"), "b");
    }

    #[test]
    fn a_transcript_resolves_to_the_live_ones_path() {
        let c = Claude::new();
        let a = c.transcript("a", Some("b"));
        let b = c.transcript("b", None);
        assert_eq!(live_transcript(&a), b);
        assert_eq!(live_transcript(&b), b);
    }
}
