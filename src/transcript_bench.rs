//! Synthetic transcripts, and the timings of reading them whole. The view's
//! own reads of the same transcripts are timed in `tui::transcripts`. Both run with
//! `cargo test --release --bin loopherd _transcript_reads -- --ignored --nocapture --test-threads 1`.

use std::fs::{self, File};
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::json;

use crate::context::{last_turn, last_turn_in};

pub const MB: u64 = 1_000_000;
/// The transcripts of the ten members a pass reads.
const TEN_MEMBERS: [u64; 10] = [1, 1, 1, 1, 10, 10, 10, 50, 50, 50];
const RUNS: usize = 20;

/// One main-thread turn's records as Claude Code writes them, `tokens` in its
/// context: the user's tool result, the bookkeeping, then the assistant.
pub fn turn_records(session: &str, at: &str, tokens: u64) -> String {
    let common = json!({
        "parentUuid": "5f0c6e0e-8a43-4f0c-9a53-0f2a4f1c9b11", "isSidechain": false,
        "uuid": "0b8f6c1e-54c8-4d0e-b7f7-6c1f0a2d3e4f", "timestamp": at, "userType": "external",
        "entrypoint": "cli", "cwd": "/src/repo", "sessionId": session, "version": "2.3.0",
        "gitBranch": "main",
    });
    let record = |own: serde_json::Value| {
        let mut record = common.clone();
        let fields = record.as_object_mut().unwrap();
        fields.extend(own.as_object().unwrap().clone());
        record.to_string()
    };
    let output = "    let entries = ledger.entries()?; // \"quoted\"\n".repeat(400);
    let user = record(json!({
        "type": "user",
        "message": {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "toolu_01", "content": output},
        ]},
        "toolUseResult": {"stdout": "ok", "stderr": "", "interrupted": false},
    }));
    let mode = json!({"type": "mode", "mode": "normal", "sessionId": session}).to_string();
    let attachment = record(json!({
        "type": "attachment",
        "attachment": {"type": "task_reminder", "content": "x".repeat(2_000)},
    }));
    let assistant = record(json!({
        "type": "assistant", "requestId": "req_01",
        "message": {
            "id": "msg_01", "type": "message", "role": "assistant", "model": "claude-opus-5-6",
            "content": [{"type": "tool_use", "id": "toolu_01", "name": "Bash",
                "input": {"command": "cargo test ".repeat(200)}}],
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 2, "cache_creation_input_tokens": 1_000,
                "cache_read_input_tokens": tokens - 1_002, "output_tokens": 250},
        },
    }));
    [user, mode, attachment, assistant, String::new()].join("\n")
}

/// A transcript for `session` of at least `bytes`, ending in a turn.
pub fn write_transcript(path: &Path, session: &str, bytes: u64) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut file = BufWriter::new(File::create(path).unwrap());
    let records = turn_records(session, "2026-12-01T00:00:00.000Z", 50_000);
    for _ in 0..bytes.div_ceil(records.len() as u64) {
        file.write_all(records.as_bytes()).unwrap();
    }
    file.flush().unwrap();
}

/// Counts the bytes read through it.
struct Counted<R>(R, u64);

impl<R: Read> Read for Counted<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.0.read(buf)?;
        self.1 += n as u64;
        Ok(n)
    }
}

/// The median and the slowest of [`RUNS`] runs, after one to warm the cache.
pub fn timed(mut run: impl FnMut()) -> (Duration, Duration) {
    timed_after(|| {}, &mut run)
}

/// [`timed`], with an untimed `prepare` before each run.
pub fn timed_after(mut prepare: impl FnMut(), mut run: impl FnMut()) -> (Duration, Duration) {
    prepare();
    run();
    let mut times: Vec<Duration> = (0..RUNS)
        .map(|_| {
            prepare();
            let start = Instant::now();
            run();
            start.elapsed()
        })
        .collect();
    times.sort();
    (times[RUNS / 2], times[RUNS - 1])
}

pub fn report(what: &str, (median, slowest): (Duration, Duration), bytes: u64) {
    println!("{what:<58} median {median:>10.1?}  max {slowest:>10.1?}  {bytes:>11} bytes read");
}

/// The transcripts of ten members under Claude's dir `dir`, `s0` to `s9`.
pub fn ten_members(dir: &Path) -> Vec<PathBuf> {
    (TEN_MEMBERS.iter().enumerate())
        .map(|(i, mb)| {
            let path = dir.join(format!("projects/p/s{i}.jsonl"));
            write_transcript(&path, &format!("s{i}"), mb * MB);
            path
        })
        .collect()
}

#[test]
#[ignore = "a benchmark, for a release build"]
fn whole_transcript_reads() {
    let bytes_of = |path: &Path| {
        let mut reader = Counted(File::open(path).unwrap(), 0);
        let mut text = String::new();
        reader.read_to_string(&mut text).unwrap();
        assert!(last_turn_in(&text).is_some());
        reader.1
    };
    let dir = tempfile::tempdir().unwrap();
    for mb in [1, 10, 50] {
        let path = dir.path().join(format!("{mb}.jsonl"));
        write_transcript(&path, "s", mb * MB);
        let times = timed(|| assert!(last_turn(&path).is_some()));
        report(&format!("last_turn, {mb} MB"), times, bytes_of(&path));
    }
    let paths = ten_members(dir.path());
    let times = timed(|| assert!(paths.iter().all(|p| last_turn(p).is_some())));
    let bytes = paths.iter().map(|p| bytes_of(p)).sum();
    report("last_turn, a pass over 10 members", times, bytes);
}
