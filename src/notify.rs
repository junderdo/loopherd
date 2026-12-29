//! Telling the human, outside the shepherd's pane, that something waits on
//! them: a `question` report or a `blocked` member, or that a lead's repo saw
//! a merge only the human should make, per `config.toml`'s `[notify]` table.

use std::collections::HashMap;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::pane_event::{BLOCK_REASON, BLOCK_RECORDED};
use crate::report::{Body, Entry, Mailboxes, Stamp};
use crate::shell;
use crate::template::Template;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Question,
    Blocked,
    #[serde(rename = "merge_alert")]
    MergeAlert,
    /// The shepherd's self-restart was refused or gave up.
    #[serde(rename = "self_restart")]
    SelfRestart,
    /// A lead with no broker running, so its loopherd commands fail.
    #[serde(rename = "no_broker")]
    NoBroker,
    /// A card or member waiting on a Git LFS lock held elsewhere (D299).
    #[serde(rename = "lock_wait")]
    LockWait,
    /// The shepherd answered a message from the phone page (D409); sent only when `kinds` names it.
    #[serde(rename = "shepherd_reply")]
    ShepherdReply,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Question => "question",
            Kind::Blocked => "blocked",
            Kind::MergeAlert => "merge_alert",
            Kind::SelfRestart => "self_restart",
            Kind::NoBroker => "no_broker",
            Kind::LockWait => "lock_wait",
            Kind::ShepherdReply => "shepherd_reply",
        }
    }
}

const KEYS: [&str; 4] = ["herd", "member", "kind", "text"];

#[derive(Deserialize)]
struct File {
    notify: Option<toml::Table>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Table {
    #[serde(default)]
    enabled: bool,
    kinds: Option<Vec<Kind>>,
    herdr: Option<bool>,
    command: Option<CommandLine>,
    #[serde(default)]
    pane_label: bool,
}

/// Words split on whitespace, or an exact argument list.
#[derive(Deserialize)]
#[serde(untagged)]
enum CommandLine {
    Line(String),
    Args(Vec<String>),
}

#[derive(Debug)]
pub struct Config {
    kinds: Vec<Kind>,
    herdr: bool,
    command: Vec<String>,
    pane_label: bool,
}

impl Config {
    /// Enabled with herdr's toast off, no command and no pane label.
    pub fn sends_nothing(&self) -> bool {
        !self.herdr && self.command.is_empty() && !self.pane_label
    }

    pub fn sends(&self, kind: Kind) -> bool {
        self.kinds.contains(&kind)
    }

    /// Whether to label the pane that must relay or answer a question; see `pane_label`.
    pub fn labels_panes(&self) -> bool {
        self.pane_label
    }
}

/// `config`'s `[notify] pane_label`; a broken table labels nothing, as it sends nothing.
pub fn labels_panes(config: &Path) -> bool {
    load(config).is_ok_and(|c| c.is_some_and(|c| c.labels_panes()))
}

/// `config`'s `[notify]` table; `None` when it is missing or not enabled.
/// A table with an unknown key, kind or placeholder is an error, enabled or not.
pub fn load(config: &Path) -> Result<Option<Config>> {
    let text = match fs::read_to_string(config) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("read {}", config.display())),
    };
    let file: File = toml::from_str(&text).with_context(|| config.display().to_string())?;
    let Some(table) = file.notify else {
        return Ok(None);
    };
    Table::deserialize(table)
        .map_err(anyhow::Error::from)
        .and_then(check)
        .with_context(|| format!("{}: [notify]", config.display()))
}

fn check(table: Table) -> Result<Option<Config>> {
    let given = table.command.is_some();
    let command: Vec<String> = match table.command {
        None => vec![],
        Some(CommandLine::Line(line)) if line.contains(['\'', '"', '\\']) => {
            bail!("command: quotes are not parsed; give arguments as an array")
        }
        Some(CommandLine::Line(line)) => line.split_whitespace().map(str::to_string).collect(),
        Some(CommandLine::Args(args)) => args,
    };
    if given
        && command
            .first()
            .is_none_or(|program| program.trim().is_empty())
    {
        bail!("command is empty");
    }
    for word in &command {
        Template::parse(word)
            .and_then(|t| t.check(KEYS))
            .context("command")?;
    }
    Ok(table.enabled.then(|| Config {
        kinds: (table.kinds).unwrap_or(vec![
            Kind::Question,
            Kind::Blocked,
            Kind::MergeAlert,
            Kind::SelfRestart,
            Kind::NoBroker,
            Kind::LockWait,
        ]),
        herdr: table.herdr.unwrap_or(true),
        command,
        pane_label: table.pane_label,
    }))
}

/// Something waiting on the human that a watch just read.
#[derive(Debug, Clone, PartialEq)]
pub struct Waiting {
    pub herd: Option<String>,
    pub member: String,
    pub kind: Kind,
    /// The question, the merged PR's number and URL, or the reason a member
    /// is `blocked`, empty when none was recorded.
    pub text: String,
    /// The question's mailbox time or the merged PR's URL, telling it from
    /// the member's others.
    pub at: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Sender {
    Herdr,
    Command,
}

/// One notification to run detached: `args[0]` with the rest as its arguments.
#[derive(Debug, PartialEq, Eq)]
pub struct Launch {
    pub sender: Sender,
    /// Whose mailbox gets the note if it fails.
    pub member: String,
    pub args: Vec<String>,
}

/// Hands `launch` herdr's toast and the command for each event `config`
/// covers, skipping a question already marked notified in `mailboxes` and
/// marking it first. A question that can't be marked is skipped; every
/// other launch is tried, and the first failure is returned.
pub fn send(
    config: &Config,
    mailboxes: &dyn Mailboxes,
    events: &[Waiting],
    launch: &mut dyn FnMut(Launch) -> Result<()>,
) -> Result<()> {
    let mut failed = None;
    for event in events.iter().filter(|e| config.kinds.contains(&e.kind)) {
        // Before the mark, so a text that can't be built never leaves a question marked.
        let text = match event.kind {
            Kind::Question => summary(&event.text),
            Kind::Blocked if event.text.is_empty() => Kind::Blocked.as_str().to_string(),
            Kind::Blocked => format!("blocked: {}", summary(&event.text)),
            Kind::NoBroker => "no broker".to_string(),
            Kind::MergeAlert | Kind::SelfRestart | Kind::LockWait | Kind::ShepherdReply => {
                event.text.clone()
            }
        };
        let marked = match &event.at {
            Some(at) => first_to_notify(mailboxes, &event.member, event.kind, at),
            // Until a watch sees it unblocked, or its broker running.
            None if event.kind == Kind::NoBroker => {
                mailboxes.marks().create_new(&event.member, NO_BROKER)
            }
            None => mailboxes.marks().create_new(&event.member, "blocked"),
        };
        match marked {
            Ok(true) => {}
            Ok(false) => continue,
            Err(e) => {
                failed.get_or_insert(e);
                continue;
            }
        }
        let herd = event.herd.as_deref().unwrap_or_default();
        let mut launches = vec![];
        if config.herdr {
            let title = match herd {
                "" => event.member.clone(),
                herd => format!("{herd}: {}", event.member),
            };
            // herdr takes the word after `--body` as the text, even one starting with `-`.
            let toast = ["herdr", "notification", "show", &title, "--body", &text];
            let args = toast.iter().chain(&["--sound", "request"]);
            launches.push((Sender::Herdr, args.map(|a| a.to_string()).collect()));
        }
        if !config.command.is_empty() {
            let values = HashMap::from([
                ("herd", herd),
                ("member", event.member.as_str()),
                ("kind", event.kind.as_str()),
                ("text", text.as_str()),
            ]);
            let args = config.command.iter().map(|word| {
                Template::parse(word)
                    .and_then(|t| t.render(&values))
                    .expect("load checked the command's placeholders")
            });
            launches.push((Sender::Command, args.collect()));
        }
        for (sender, args) in launches {
            let member = event.member.clone();
            if let Err(e) = launch(Launch {
                sender,
                member,
                args,
            }) {
                failed.get_or_insert(e);
            }
        }
    }
    failed.map_or(Ok(()), Err)
}

/// How long one notification may run.
pub const TIMEOUT: Duration = Duration::from_secs(30);

/// Runs `launch` within `timeout`. A failure appends a note to its member's
/// mailbox, once until that sender next succeeds.
pub fn run(
    launch: &Launch,
    mailboxes: &dyn Mailboxes,
    timeout: Duration,
    now: SystemTime,
) -> Result<()> {
    let (program, args) = launch.args.split_first().context("no program")?;
    let mut command = Command::new(program);
    command.args(args);
    let problem = match shell::run_within(&mut command, timeout) {
        Err(e) => Some(format!("could not start {program}: {e}")),
        Ok(None) => Some(format!(
            "timed out after {}",
            humantime::format_duration(timeout)
        )),
        Ok(Some(out)) if !out.status.success() => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let code = out.status.code().map_or("signal".into(), |c| c.to_string());
            Some(match stderr.lines().next().map(str::trim) {
                Some(line) if !line.is_empty() => format!("exit {code}: {}", summary(line)),
                _ => format!("exit {code}"),
            })
        }
        Ok(Some(_)) => None,
    };
    match problem {
        Some(problem) => failed(launch, mailboxes, &problem, now),
        None => mailboxes
            .marks()
            .remove("", failure_mark(launch.sender))
            .context("clear the failure mark"),
    }
}

/// The store-wide mark a sender's failure leaves: `.notify-<sender>.failed`.
fn failure_mark(sender: Sender) -> &'static str {
    match sender {
        Sender::Herdr => "notify-herdr.failed",
        Sender::Command => "notify-command.failed",
    }
}

/// How each note [`failed`] leaves ends, telling it from any other.
const FAILURE_NOTE_END: &str = "; further failures go unnoted until it next succeeds";

/// Notes in its member's mailbox that `launch` failed with `problem`, unless
/// its sender failed since it last succeeded.
pub fn failed(
    launch: &Launch,
    mailboxes: &dyn Mailboxes,
    problem: &str,
    now: SystemTime,
) -> Result<()> {
    let what = match launch.sender {
        Sender::Herdr => "herdr's toast",
        Sender::Command => "notify command",
    };
    let marks = mailboxes.marks();
    let mark = failure_mark(launch.sender);
    if !marks.create_new("", mark)? {
        return Ok(());
    }
    let text = format!("{what} failed ({problem}){FAILURE_NOTE_END}");
    let noted = mailboxes.append(&launch.member, &Entry::new(now, Body::Note { text }));
    if noted.is_err() {
        // Unmarked, so the next failure tries the note again.
        let _ = marks.remove("", mark);
    }
    noted
}

/// The mark holding the time of the last failure [`untold_failure`] gave and a watch said.
const FAILURE_TOLD: &str = "notify-failure-told";

/// The note [`failed`] left `name` of a sender that hasn't succeeded since,
/// unless a watch said it, as [`failure_told`] notes.
pub fn untold_failure(mailboxes: &dyn Mailboxes, name: &str) -> Result<Option<Entry>> {
    let marks = mailboxes.marks();
    let failing = [Sender::Herdr, Sender::Command].map(failure_mark);
    if !failing.iter().any(|mark| marks.exists("", mark)) {
        return Ok(None);
    }
    let (entries, _) = mailboxes.history(name)?;
    let mut newest_first = entries.into_iter().rev();
    let last = newest_first
        .find(|e| matches!(&e.body, Body::Note { text } if text.ends_with(FAILURE_NOTE_END)));
    let told = marks.read(name, FAILURE_TOLD)?;
    Ok(last.filter(|note| told.as_ref() != Some(&note.at)))
}

/// Notes that a watch said the failure noted `at`.
pub fn failure_told(mailboxes: &dyn Mailboxes, name: &str, at: &str) -> Result<()> {
    mailboxes.marks().write(name, FAILURE_TOLD, at)
}

/// The mark a lead's `no_broker` notification leaves until a watch sees its broker running.
const NO_BROKER: &str = "no-broker";

/// Removes `lead`'s `no_broker` mark, as a watch saw its broker running, so
/// its next outage is sent.
pub fn broker_running(mailboxes: &dyn Mailboxes, lead: &str) -> Result<()> {
    mailboxes.marks().remove(lead, NO_BROKER)
}

/// The marks a block leaves in a mailboxes directory, as they stood before a
/// watch read statuses: `<member>.blocked` once it is notified, and
/// `<member>.block-recorded` once its mailbox has its `blocked` entry.
pub struct BlockMarks(HashMap<(String, &'static str), Stamp>);

const BLOCK_MARKS: [&str; 2] = ["blocked", BLOCK_RECORDED];

impl BlockMarks {
    pub fn read(mailboxes: &dyn Mailboxes) -> Result<BlockMarks> {
        let mut marks = HashMap::new();
        for kind in BLOCK_MARKS {
            for (member, stamp) in mailboxes.marks().list(kind)? {
                marks.insert((member, kind), stamp);
            }
        }
        Ok(BlockMarks(marks))
    }

    /// Clears `member`'s block marks, as a watch saw it not blocked, so its
    /// next block is sent and recorded. A mark made since
    /// [`BlockMarks::read`] stays: it is for a block that status read predates.
    pub fn unblocked(&self, mailboxes: &dyn Mailboxes, member: &str) -> Result<()> {
        let marks = mailboxes.marks();
        for kind in BLOCK_MARKS {
            let Some(seen) = self.0.get(&(member.to_string(), kind)) else {
                continue;
            };
            if marks.stamp(member, kind)?.as_ref() == Some(seen) {
                marks.remove(member, kind)?;
            }
        }
        Ok(())
    }
}

/// Removes `member`'s block marks, as herdr reported it not blocked, so its
/// next block is recorded and sent.
pub fn forget_block(mailboxes: &dyn Mailboxes, member: &str) -> Result<()> {
    for kind in BLOCK_MARKS {
        mailboxes.marks().remove(member, kind)?;
    }
    Ok(())
}

/// Removes `member`'s notify marks and a lead's merge-alert state, for a member that will never wake a watch
/// again. Returns a warning naming each mark that couldn't be removed.
pub fn forget_marks(mailboxes: &dyn Mailboxes, member: &str) -> Vec<String> {
    [
        "notified",
        "blocked",
        NO_BROKER,
        BLOCK_RECORDED,
        BLOCK_REASON,
        "block-reason.lock",
        "block-reason.new",
        "merges",
        "merges.lock",
        "merges.new",
        crate::restart::CLEAR_SENT,
        "clear-sent.lock",
        "clear-sent.new",
        crate::restart::CLEAR_LANDED,
        "clear-landed.lock",
        "clear-landed.new",
    ]
    .iter()
    .filter_map(|kind| mailboxes.marks().remove(member, kind).err())
    .map(|e| format!("warning: {e:#}"))
    .collect()
}

/// Marks `member`'s `kind` event at `at` notified unless a watch already did,
/// returning whether this call marked it.
pub fn first_to_notify(
    mailboxes: &dyn Mailboxes,
    member: &str,
    kind: Kind,
    at: &str,
) -> Result<bool> {
    Ok(first_to_notify_each(mailboxes, member, kind, &[at])? == 1)
}

/// Marks each of `member`'s `kind` events at `ats` notified unless a watch
/// already did, returning how many this call marked. One lock covers them
/// all, so two calls never split a set of marks between them.
pub fn first_to_notify_each(
    mailboxes: &dyn Mailboxes,
    member: &str,
    kind: Kind,
    ats: &[&str],
) -> Result<usize> {
    if ats.is_empty() {
        return Ok(0);
    }
    let lines: Vec<String> = ats
        .iter()
        .map(|at| format!("{} {at}", kind.as_str()))
        .collect();
    mailboxes.marks().add_lines(member, "notified", &lines)
}

const MAX_TEXT: usize = 200;

/// The question's first non-blank line, cut to [`MAX_TEXT`] characters, with each word
/// that looks like a token, carries one (`token=abc`) or is a key's value replaced by
/// `[redacted]`. A URL that holds its own credentials keeps the rest
/// ([`url_without_credentials`]). A key with a separator (`password:`,
/// `password =`, `--password`) hides its value outright, to the end of its clause; any
/// other mention of a key hides the next word only if it [looks like a
/// secret](looks_like_a_secret), so a merge question naming `GITHUB_TOKEN` or "the auth
/// flow" survives. Best-effort: a secret in a shape it doesn't know gets through.
///
/// The line is read twice, as written and with its non-ASCII quotes read as ASCII
/// ones, and a word either reading hides stays hidden. The line stops where the
/// as-written reading's own line is cut, so reading the quotes never shows a word,
/// or more of one, that the first reading hides or cuts off.
pub fn summary(question: &str) -> String {
    let first = question
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or_default();
    let words: Vec<&str> = first.split_whitespace().collect();
    let (as_written, either) = both_readings(&words, Names::Hidden);
    let mut line = String::new();
    let mut room = MAX_TEXT;
    let mut cut = false;
    for (i, word) in words.iter().enumerate() {
        let space = if i == 0 { "" } else { " " };
        let written = piece(space, word, as_written[i], Names::Hidden);
        let shown = piece(space, word, either[i], Names::Hidden);
        let length = written.chars().count();
        if length > room {
            match written == shown {
                true => line.extend(written.chars().take(room)),
                false => line.push_str(&shown),
            }
            cut = true;
            break;
        }
        room -= length;
        line.push_str(&shown);
    }
    match line.char_indices().nth(MAX_TEXT) {
        Some((at, _)) => format!("{}…", &line[..at]),
        None if cut => format!("{line}…"),
        None => line,
    }
}

/// `text` whole, spacing and line breaks kept, with what [`summary`] hides hidden
/// in each line, except two things that only look like a token. A [plain
/// name](is_plain_name), such as a branch, is shown unless a key makes it a value; a
/// word that [holds an id](holds_only_an_id), such as a commit, is shown unless `text`
/// [mentions a key](mentions_a_key) anywhere, as an id can be looked up and a shown
/// secret can't be taken back.
pub fn without_secrets(text: &str) -> String {
    let names = match mentions_a_key(text) {
        true => Names::Plain,
        false => Names::PlainAndIds,
    };
    let lines: Vec<String> = text
        .split('\n')
        .map(|line| line_without_secrets(line, names))
        .collect();
    lines.join("\n")
}

fn line_without_secrets(line: &str, names: Names) -> String {
    let words: Vec<&str> = line.split_whitespace().collect();
    let (_, shown) = both_readings(&words, names);
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    for (word, shown) in words.iter().zip(shown) {
        let (space, from_word) = rest.split_at(rest.len() - rest.trim_start().len());
        out.push_str(&piece(space, word, shown, names));
        rest = &from_word[word.len()..];
    }
    out + rest
}

/// How each of `words` is shown as written, and with what reading its non-ASCII
/// quotes as ASCII ones hides hidden too.
fn both_readings(words: &[&str], names: Names) -> (Vec<Shown>, Vec<Shown>) {
    let as_written = redacted(words, names);
    let ascii_quoted: Vec<String> = words.iter().map(|word| ascii_quoted(word)).collect();
    let ascii_quoted: Vec<&str> = ascii_quoted.iter().map(String::as_str).collect();
    let either = as_written
        .iter()
        .zip(redacted(&ascii_quoted, names))
        .map(|pair| match pair {
            (Shown::Word, shown) => shown,
            (Shown::OwnSecret, Shown::Redacted(_) | Shown::Glued(_)) => Shown::redacted(),
            (&shown, _) => shown,
        })
        .collect();
    (as_written, either)
}

/// The word as it adds to the line, with the `space` before it.
fn piece(space: &str, word: &str, shown: Shown, names: Names) -> String {
    match shown {
        Shown::Word => format!("{space}{}", without_userinfo(word)),
        Shown::OwnSecret => {
            let url = url_without_credentials(word, names);
            format!("{space}{}", url.as_deref().unwrap_or("[redacted]"))
        }
        Shown::Redacted(end) => format!("{space}[redacted]{}", last_chars(word, end)),
        Shown::Glued(end) => last_chars(word, end).to_string(),
    }
}

/// `word` with each non-ASCII quote mark as its ASCII equivalent, one char for one.
fn ascii_quoted(word: &str) -> String {
    word.chars()
        .map(|c| match c {
            '“' | '”' | '„' | '‟' | '«' | '»' | '＂' => '"',
            '‘' | '’' | '‚' | '‛' | '‹' | '›' | '＇' => '\'',
            c => c,
        })
        .collect()
}

fn last_chars(word: &str, count: usize) -> &str {
    let start = match count {
        0 => word.len(),
        n => word.char_indices().rev().nth(n - 1).map_or(0, |(at, _)| at),
    };
    &word[start..]
}

/// How each of `words` is shown, by the key and value rules.
fn redacted(words: &[&str], names: Names) -> Vec<Shown> {
    let mut next = Next::Free;
    let mut runs: Vec<RunOn> = Vec::new();
    let mut shown_words = Vec::with_capacity(words.len());
    for (i, &word) in words.iter().enumerate() {
        let names_a_session = i > 0 && names.show_the_session(words[i - 1], word);
        let mut starts = None;
        let shown;
        (shown, next) = match next {
            Next::Clause => match clause_end(word) {
                Some(end) => (Shown::Glued(end), Next::Free),
                None => (Shown::Glued(0), Next::Clause),
            },
            Next::ClauseStart => clause_start(word),
            Next::Closing(closer) => (Shown::redacted(), Next::closed_by(word, closer)),
            Next::Value if is_separator(word) => (Shown::Word, Next::ClauseStart),
            Next::Value if FILLERS.contains(&normalized(word).as_str()) => (Shown::Word, next),
            Next::Value => {
                starts = RunOn::clause_after(word);
                (Shown::redacted(), value_then(word))
            }
            Next::Key(key) if is_separator(word) => (Shown::Word, key.value()),
            Next::Key(_) if FILLERS.contains(&normalized(word).as_str()) => (Shown::Word, next),
            Next::Key(_) | Next::MaybeValue if looks_like_a_secret(word) && !names_a_session => {
                starts = RunOn::clause_after(word);
                (Shown::redacted(), Next::after_value(word))
            }
            Next::Free | Next::Key(_) | Next::MaybeValue => match carried_value(word) {
                Some((true, value)) => {
                    starts = RunOn::after_pair(word, value);
                    clause_start(value)
                }
                Some((false, value)) => (Shown::OwnSecret, value_then(value)),
                None if names.is_token(word) => (Shown::OwnSecret, key_named_by(word)),
                None => (Shown::Word, key_named_by(word)),
            },
        };
        let shown = match (starts, shown) {
            (Some(_), _) => Shown::redacted(),
            (None, Shown::Word) if runs.contains(&RunOn::Clause) => {
                Shown::Glued(clause_end(word).unwrap_or(0))
            }
            (None, Shown::Word | Shown::OwnSecret) if !runs.is_empty() => Shown::redacted(),
            _ => shown,
        };
        runs = runs.into_iter().filter_map(|run| run.after(word)).collect();
        runs.extend(starts.filter(|run| !runs.contains(run)));
        shown_words.push(shown);
    }
    shown_words
}

/// Words hidden on top of what the key and value rules hide, after a strong `key=value`
/// word that opens a quote (up to its close) or ends in `;` (the next word, and on while
/// each ends in `;`), or that the rules hide as a value and whose clause runs on. A run
/// inside another leaves the outer one open; a run already open isn't added twice, so
/// the list stays short on a long line. Only adding hiding, never changing [`Next`],
/// keeps every word those rules hide hidden.
#[derive(Clone, Copy, PartialEq)]
enum RunOn {
    Quote(char),
    Pair,
    Clause,
}

impl RunOn {
    fn after_pair(word: &str, value: &str) -> Option<RunOn> {
        if value.starts_with(OPENERS) {
            return None;
        }
        match Next::after_value(word) {
            Next::Closing(closer) => Some(RunOn::Quote(closer)),
            _ if value.ends_with(';') => Some(RunOn::Pair),
            _ => None,
        }
    }

    /// A `key=value` word read as a value, so not by [`clause_start`], whose quote, or
    /// for a strong key whose clause, runs past it.
    fn clause_after(word: &str) -> Option<RunOn> {
        let (strong, value) = carried_value(word)?;
        if !value.starts_with(OPENERS) {
            return (strong && clause_end(value).is_none()).then_some(RunOn::Clause);
        }
        match Next::after_value(value) {
            Next::Closing(closer) => Some(RunOn::Quote(closer)),
            _ => None,
        }
    }

    /// What is left of the run once `word`, which it hides, is read.
    fn after(self, word: &str) -> Option<RunOn> {
        match self {
            RunOn::Quote(closer) => match Next::closed_by(word, closer) {
                Next::Free => None,
                _ => Some(self),
            },
            RunOn::Pair if word.ends_with(';') => Some(self),
            RunOn::Pair => None,
            RunOn::Clause => clause_end(word).is_none().then_some(self),
        }
    }
}

/// A word as [`summary`] shows it: whole, without the secret it holds itself (a URL
/// [keeps the rest](url_without_credentials), any other word is `[redacted]`), as
/// `[redacted]` followed by its last `n` chars, or only its last `n` chars glued to
/// the `[redacted]` before it.
#[derive(Clone, Copy)]
enum Shown {
    Word,
    OwnSecret,
    Redacted(usize),
    Glued(usize),
}

impl Shown {
    fn redacted() -> Self {
        Shown::Redacted(0)
    }
}

/// Trimmed from after a key: `"password":`, `‘token’=`.
const QUOTES: [char; 7] = ['"', '\'', '“', '”', '‘', '’', '»'];
/// Open a quoted or bracketed value, and are trimmed from before a key. `”` and `’`
/// open as well as close, as some languages quote.
const OPENERS: [char; 12] = ['"', '\'', '“', '‘', '”', '’', '„', '‚', '«', '[', '(', '{'];

/// The first word of a separated strong key's value, hidden with the rest of its
/// clause unless it opens a quote or bracket.
fn clause_start(value: &str) -> (Shown, Next) {
    if value.starts_with(OPENERS) {
        return (Shown::redacted(), Next::after_value(value));
    }
    match clause_end(value) {
        Some(end) => (Shown::Redacted(end), Next::Free),
        None => (Shown::redacted(), Next::Clause),
    }
}

/// How many chars of punctuation end `word`'s clause (`,` `;` `?` `!` `.` or a closing
/// quote or bracket), if it ends one. A cookie's `a=b;` doesn't, so its next pair is hidden.
fn clause_end(word: &str) -> Option<usize> {
    let value = word.trim_end_matches(|c: char| ",;?!.)]}\"'“”‘’»".contains(c));
    let end = &word[value.len()..];
    let cookie_pair = end.starts_with(';') && value.contains('=');
    (!end.is_empty() && !cookie_pair).then_some(end.chars().count())
}

/// What the next word is to [`summary`].
#[derive(Clone, Copy)]
enum Next {
    Free,
    /// Hidden outright, unless it is a separator or filler, which is shown.
    Value,
    /// A separated strong key's value: hidden to the end of its clause.
    ClauseStart,
    /// Inside a [`ClauseStart`](Next::ClauseStart) value, already shown as `[redacted]`.
    Clause,
    /// Hidden if it looks like a secret.
    MaybeValue,
    /// After a key with no separator yet: `password`, `the token is`.
    Key(Key),
    /// Inside a quoted or bracketed value, until the word that closes it.
    Closing(char),
}

#[derive(Clone, Copy, PartialEq)]
enum Key {
    /// `password`, `GITHUB_TOKEN`, `privateKey`.
    Strong,
    /// A short key alone (`key`, `auth`, `session`): `Auth: merge #107 now?`.
    Weak,
}

impl Key {
    /// The next word, once a separator follows this key.
    fn value(self) -> Next {
        match self {
            Key::Strong => Next::ClauseStart,
            Key::Weak => Next::MaybeValue,
        }
    }
}

impl Next {
    /// After a hidden `value`: the rest of an unclosed quote or bracket, or the
    /// next `a=b;` pair.
    fn after_value(value: &str) -> Next {
        let opener = value.chars().next().unwrap_or_default();
        let closer = match opener {
            '"' => Some('"'),
            '\'' => Some('\''),
            '“' => Some('”'),
            '‘' | '’' => Some('’'),
            '”' => Some('”'),
            '„' => Some('“'),
            '‚' => Some('‘'),
            '«' => Some('»'),
            '[' => Some(']'),
            '(' => Some(')'),
            '{' => Some('}'),
            _ => None,
        };
        match closer {
            Some(closer) => Next::closed_by(&value[opener.len_utf8()..], closer),
            None if value.ends_with(';') => Next::Value,
            None => Next::Free,
        }
    }

    /// A closer followed by a letter or digit is an apostrophe (`it’s`), not a close.
    fn closed_by(word: &str, closer: char) -> Next {
        let closes = word.match_indices(closer).any(|(at, _)| {
            !word[at + closer.len_utf8()..].starts_with(|c: char| c.is_alphanumeric())
        });
        match closes {
            true => Next::Free,
            false => Next::Closing(closer),
        }
    }
}

/// Matched at the end of a key, so `accessToken`, `PGPASSWORD` and `x-api-key` count.
const SECRET_KEYS: [&str; 10] = [
    "token",
    "secret",
    "password",
    "passwd",
    "passphrase",
    "apikey",
    "authorization",
    "bearer",
    "credential",
    "cookie",
];
/// Matched only whole or after a `_`/`-`/case boundary, so `monkey` and `hotkey` don't.
const SHORT_KEYS: [&str; 4] = ["key", "auth", "pwd", "session"];
/// Keys only whole and right before `:` or `=`, so "pass the test" and "pwd shows" stay.
const PASSWORD_SHORTHANDS: [&str; 3] = ["pwd", "pw", "pass"];
/// Kept between a key and its value: `the password is hunter2`.
const FILLERS: [&str; 3] = ["is", "was", "to"];
const TOKEN_PREFIXES: [&str; 11] = [
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "glpat-",
    "xoxb-",
    "xoxp-",
    "sk-",
    "AKIA",
];

/// Lowercase, with `-` and a lower-to-upper case change spelled `_`, so
/// `X-Api-Key` and `privateKey` read as `x_api_key` and `private_key`.
fn normalized(word: &str) -> String {
    let mut out = String::with_capacity(word.len());
    let mut lower_before = false;
    for c in word.chars() {
        if lower_before && c.is_ascii_uppercase() {
            out.push('_');
        }
        lower_before = c.is_ascii_lowercase();
        out.push(match c {
            '-' => '_',
            c => c.to_ascii_lowercase(),
        });
    }
    out
}

/// `name` as a secret key, if it is one; `separated` when `:` or `=` follows it.
fn secret_key(name: &str, separated: bool) -> Option<Key> {
    let name = normalized(name);
    if PASSWORD_SHORTHANDS.contains(&name.as_str()) {
        return separated.then_some(Key::Strong);
    }
    if SHORT_KEYS.contains(&name.as_str()) {
        return Some(Key::Weak);
    }
    let short = SHORT_KEYS
        .iter()
        .any(|key| name.ends_with(&format!("_{key}")));
    (short || SECRET_KEYS.iter().any(|key| name.ends_with(key))).then_some(Key::Strong)
}

/// `:`, `=`, or a filler carrying one: `password = x`, `the token is: x`.
fn is_separator(word: &str) -> bool {
    word.strip_suffix([':', '='])
        .is_some_and(|rest| rest.is_empty() || FILLERS.contains(&normalized(rest).as_str()))
}

/// What follows a hidden `value`: the rest of a quote it opens, else what it names as a
/// key (`auth=Bearer x` hides `x`).
fn value_then(value: &str) -> Next {
    match Next::after_value(value) {
        Next::Free => key_named_by(value),
        next => next,
    }
}

/// What `word` makes the next one: a value after `password:`, `"token":` or
/// `--password`; one after a whole capitalised key (`TOKEN`), read as a label;
/// else a key awaiting its separator.
fn key_named_by(word: &str) -> Next {
    let word = word.trim_start_matches(OPENERS);
    let flag = word.trim_start_matches('-');
    let (name, separated) = match flag.strip_suffix([':', '=']) {
        Some(name) => (name, true),
        None => (flag, false),
    };
    let name = name.trim_end_matches(QUOTES);
    let Some(key) = secret_key(name, separated) else {
        return Next::Free;
    };
    let label = name.chars().all(|c| c.is_ascii_uppercase()) && key == Key::Strong;
    match () {
        _ if separated || flag.len() < word.len() => key.value(),
        _ if label => Next::Value,
        _ => Next::Key(key),
    }
}

/// Six or more characters with a digit, or eight or more with no vowel:
/// `hunter2`, `xkcdqwrtz`, but not `v2`, `#107`, `flow` or `reset`.
fn looks_like_a_secret(word: &str) -> bool {
    let word = word.trim_matches(|c: char| !c.is_ascii_alphanumeric());
    (word.len() >= 6 && word.contains(|c: char| c.is_ascii_digit()))
        || (word.len() >= 8 && !word.contains(|c: char| "aeiouAEIOU".contains(c)))
}

/// The value in a `key=value` or `key:value` word whose key is a secret key, quoted
/// or not (`token=abc`, `{"token":"abc"}`, `Authorization:Bearer`), and whether it
/// runs to the end of its clause: a strong key starting the word, not in a URL's query.
fn carried_value(word: &str) -> Option<(bool, &str)> {
    word.match_indices([':', '=']).find_map(|(at, _)| {
        let left = word[..at].trim_end_matches(QUOTES);
        let key_start = left
            .char_indices()
            .rev()
            .find(|&(_, c)| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
            .map_or(0, |(i, c)| i + c.len_utf8());
        let value = &word[at + 1..];
        let key = secret_key(&left[key_start..], true)?;
        let starts_word = left[..key_start]
            .trim_start_matches(|c| OPENERS.contains(&c) || c == '-')
            .is_empty();
        (!value.is_empty()).then_some((starts_word && key == Key::Strong, value))
    })
}

/// `word` with the `user:password@` of a URL in it replaced.
fn without_userinfo(word: &str) -> String {
    let Some((scheme, rest)) = word.split_once("://") else {
        return word.to_string();
    };
    let authority = rest.split('/').next().unwrap_or_default();
    match authority.rsplit_once('@') {
        Some((_, host)) => format!("{scheme}://[redacted]@{host}{}", &rest[authority.len()..]),
        None => word.to_string(),
    }
}

/// The URL in `word`, which holds a credential, without what may be one: its userinfo,
/// each query or fragment parameter that isn't [plain](parameter_without_secret), and
/// what stands around the URL in the same word. `None` when a secret may sit in its
/// scheme, host or path, or when an `@` leaves unclear where a password ends.
fn url_without_credentials(word: &str, names: Names) -> Option<String> {
    let (before, rest) = word.split_once("://")?;
    let (lead, scheme) = before.split_at(
        before
            .trim_end_matches(|c: char| c.is_ascii_alphanumeric() || c == '+')
            .len(),
    );
    let url_char = |c: char| c.is_ascii_alphanumeric() || "-._~:/?#[]@!$&*+;=%".contains(c);
    let (rest, tail) = rest.split_at(rest.find(|c| !url_char(c)).unwrap_or(rest.len()));
    let (authority, after) = rest.split_at(rest.find(['/', '?', '#']).unwrap_or(rest.len()));
    if tail.contains('@') || (authority.contains([':', '@']) && after.contains('@')) {
        return None;
    }
    let (userinfo, host) = match authority.rsplit_once('@') {
        Some((_, host)) => ("[redacted]@", host),
        None => ("", authority),
    };
    let (path, query) = after.split_at(after.find(['?', '#']).unwrap_or(after.len()));
    let kept = format!("{scheme}://{host}{path}");
    if looks_like_a_secret(scheme)
        || !is_host_and_port(host)
        || path.contains("://")
        || path.contains([';', '='])
        || names.find_a_secret(&kept)
        // An escape cuts a token into runs too short to look like one.
        || names.find_a_secret(&kept.replace('%', "_"))
    {
        return None;
    }
    let (mark, params) = query.split_at(query.len().min(1));
    let params: Vec<String> = params.split('&').map(parameter_without_secret).collect();
    let punctuation = |text: &str| {
        text.chars()
            .all(|c| OPENERS.contains(&c) || QUOTES.contains(&c) || "<>)]},;:.!?".contains(c))
    };
    let lead = if punctuation(lead) {
        lead
    } else {
        "[redacted]"
    };
    let mut url = format!(
        "{lead}{scheme}://{userinfo}{host}{path}{mark}{}",
        params.join("&")
    );
    if punctuation(tail) {
        url.push_str(tail);
    } else if !url.ends_with("[redacted]") {
        url.push_str("[redacted]");
    }
    Some(url)
}

/// Whether what follows `host`'s name, or its bracketed IPv6 address, is only a port, if
/// anything: `x.example`, `x.example:8080`, `[::1]:8080`.
fn is_host_and_port(host: &str) -> bool {
    let after = match host.strip_prefix('[') {
        Some(rest) => match rest.split_once(']') {
            Some((address, after)) if address.chars().all(is_ipv6_char) => after,
            _ => return false,
        },
        None => &host[host.find(':').unwrap_or(host.len())..],
    };
    after.is_empty()
        || after
            .strip_prefix(':')
            .is_some_and(|port| port.len() <= 5 && port.chars().all(|c| c.is_ascii_digit()))
}

fn is_ipv6_char(c: char) -> bool {
    c.is_ascii_hexdigit() || c == ':' || c == '.'
}

/// `param` of a URL that holds a credential, whole only when its value is plain: a
/// short word or number under a name that is no key's. Any other may be a credential
/// (a signature, an authorization code). One with no value, or a name no parameter has,
/// may be the rest of one with an `&`.
fn parameter_without_secret(param: &str) -> String {
    let Some(at) = param.find([':', '=']) else {
        return if param.is_empty() { "" } else { "[redacted]" }.to_string();
    };
    let (name, value) = (&param[..at], &param[at + 1..]);
    let is_key = mentions_a_key(name)
        || name
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|part| part.eq_ignore_ascii_case("code") || secret_key(part, true).is_some());
    let odd_name = name.contains(|c: char| c == '%' || c.is_ascii_digit())
        || looks_like_a_secret(name)
        || Names::Hidden.is_token(name);
    if odd_name || (value.is_empty() && !is_key) {
        return "[redacted]".to_string();
    }
    let plain = value.len() <= 8 && is_word_or_number(value) && !looks_like_a_secret(value);
    match value.is_empty() || (plain && !is_key) {
        true => param.to_string(),
        false => format!("{}[redacted]", &param[..=at]),
    }
}

/// Which words that look like a token are shown.
#[derive(Clone, Copy, PartialEq)]
enum Names {
    Hidden,
    /// [`is_plain_name`].
    Plain,
    /// [`holds_only_an_id`] too.
    PlainAndIds,
}

impl Names {
    /// Whether `word` holds a [token](token_shaped) that isn't a name or id to show.
    fn is_token(self, word: &str) -> bool {
        token_shaped(word)
            && !(self != Names::Hidden && is_plain_name(word))
            && !(self == Names::PlainAndIds && holds_only_an_id(word))
    }

    /// Whether `text`, in either reading of its quotes, holds a token or a key's value.
    fn find_a_secret(self, text: &str) -> bool {
        self.is_token(text)
            || carried_value(text).is_some()
            || carried_value(&ascii_quoted(text)).is_some()
    }

    /// Whether `word` is the UUID in `in session <uuid>`, as a restart's answer names
    /// it, though `session` is a key. `session: <uuid>` may be a cookie's.
    fn show_the_session(self, before: &str, word: &str) -> bool {
        self == Names::PlainAndIds
            && before == "session"
            && is_uuid(word.trim_matches(|c: char| !c.is_ascii_alphanumeric()))
    }
}

/// Words that, beside [`SECRET_KEYS`], say a text is about a credential.
const KEY_MENTIONS: [&str; 10] = [
    "pwd",
    "pgpass",
    "passcode",
    "creds",
    "login",
    "sig",
    "signature",
    "pin",
    "otp",
    "sid",
];

/// Whether `text` names a credential anywhere, in any spelling: `Invalid API keys`,
/// `Unauthorized`, `DB_PASS`, `curl -u`. `pass`, `pw` and `session` count only right
/// before `:` or `=`: tests pass, and Claude's sessions are named by `in session <uuid>`.
fn mentions_a_key(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let normalized = normalized(text);
    let separated_key = normalized.match_indices([':', '=']).any(|(at, _)| {
        let left = normalized[..at].trim_end_matches(|c| {
            c == ' ' || c == '\t' || c == '`' || c == '*' || QUOTES.contains(&c)
        });
        let name = left.rsplit(|c: char| !c.is_ascii_alphanumeric()).next();
        name.is_some_and(|name| name == "session" || PASSWORD_SHORTHANDS.contains(&name))
    });
    let words = |c: char| !(c.is_ascii_alphanumeric() || c == '_');
    separated_key
        || normalized
            .split(words)
            .any(|name| name.ends_with("_pass") || name.ends_with("_pw"))
        || SECRET_KEYS.iter().any(|key| lower.contains(key))
        || text.split_whitespace().any(|w| w == "-u" || w == "--user")
        || normalized
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|part| {
                let author = part.starts_with("author") && !part.starts_with("authoriz");
                KEY_MENTIONS.contains(&part)
                    || part.ends_with("key")
                    || part.ends_with("keys")
                    || (part.contains("auth") && !author)
            })
}

/// A known token prefix, or a long run mixing letters and digits.
fn token_shaped(word: &str) -> bool {
    let token_char = |c: char| c.is_ascii_alphanumeric() || "_-+=".contains(c);
    word.split(|c| !token_char(c)).any(|part| {
        let random = part.len() >= 24
            && part.contains(|c: char| c.is_ascii_digit())
            && part.contains(|c: char| c.is_ascii_alphabetic());
        has_token_prefix(part) || random
    })
}

fn has_token_prefix(part: &str) -> bool {
    TOKEN_PREFIXES.iter().any(|p| part.starts_with(p)) && part.len() >= 12
}

/// Whether `word` holds no token prefix and, between its punctuation, only whole
/// words and whole numbers, which a random token all but never does.
fn is_plain_name(word: &str) -> bool {
    let separated = |c: char| !(c.is_ascii_alphanumeric() || "_-+=".contains(c));
    !word.split(separated).any(has_token_prefix)
        && word
            .split(|c: char| !c.is_ascii_alphanumeric())
            .all(is_word_or_number)
}

/// Extensions of the files an id names, such as a session's transcript.
const ID_FILES: [&str; 6] = ["jsonl", "json", "log", "toml", "patch", "diff"];

/// Whether what looks like a token in `word` is only an [id](is_id), alone or as a
/// whole part of a path, URL or commit range whose other parts hold nothing that may
/// be a secret. One joined to anything else (`<uuid>:x`, `<uuid>.x`) may be a login.
fn holds_only_an_id(word: &str) -> bool {
    word.trim_matches(|c: char| !c.is_ascii_alphanumeric())
        .replacen("://", "/", 1)
        .replace("..", "/")
        .split('/')
        .map(|part| part.trim_matches('.'))
        .all(|part| {
            let stem = match part.rsplit_once('.') {
                Some((stem, end)) if ID_FILES.contains(&end) => stem,
                _ => part,
            };
            is_id(stem)
                || (part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_.+~".contains(c))
                    && (!token_shaped(part) || is_plain_name(part))
                    && !part
                        .split(['-', '_', '.', '+', '~'])
                        .any(looks_like_a_secret))
        })
}

/// Whether `part` is a full commit SHA, a UUID or a write ID. A SHA cut to fewer than
/// 24 digits never looks like a token; one of 24 to 39 is taken for a key, as a Trello
/// API key is 32 hex digits.
fn is_id(part: &str) -> bool {
    !has_token_prefix(part)
        && ((part.len() == 40 && is_lower_hex(part)) || is_uuid(part) || is_write_id(part))
}

fn is_word_or_number(chunk: &str) -> bool {
    chunk.chars().all(|c| c.is_ascii_digit()) || chunk.chars().all(|c| c.is_ascii_alphabetic())
}

fn is_lower_hex(text: &str) -> bool {
    text.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f'))
}

fn is_uuid(text: &str) -> bool {
    let groups: Vec<&str> = text.split('-').collect();
    groups.iter().map(|g| g.len()).eq([8, 4, 4, 4, 12])
        && groups
            .iter()
            .all(|g| g.chars().all(|c| c.is_ascii_hexdigit()))
}

/// What a host names its own events by in their write IDs, `<device>-<name>-<n>`.
const EVENT_NAMES: [&str; 10] = [
    "adopt",
    "sync",
    "done",
    "pane",
    "handoff",
    "reservation",
    "shepherd-message",
    "shepherd-withdrawn",
    "shepherd-claimed",
    "shepherd-replied",
];

/// `<device>-<8 hex digits>-<n>`, a request's or an outbox's write ID, or a host's own
/// `<device>-<name>-<n>`. A device is named by words, numbers and short mixes of both
/// (`jeffs-mbp-m3`).
fn is_write_id(part: &str) -> bool {
    let Some((named, count)) = part.rsplit_once('-') else {
        return false;
    };
    let device = match named.rsplit_once('-') {
        Some((device, random)) if random.len() == 8 && is_lower_hex(random) => Some(device),
        _ => EVENT_NAMES
            .iter()
            .find_map(|name| named.strip_suffix(name)?.strip_suffix('-')),
    };
    !count.is_empty()
        && count.chars().all(|c| c.is_ascii_digit())
        && device.is_some_and(|device| {
            device.split(['-', '_']).all(|chunk| {
                chunk.chars().all(|c| c.is_ascii_alphanumeric())
                    && (chunk.len() <= 8 || is_word_or_number(chunk))
            })
        })
}

#[cfg(test)]
mod fuzz;

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::report::FileMailboxes;

    fn enabled(extra: &str) -> Config {
        load_text(&format!("[notify]\nenabled = true\n{extra}"))
            .unwrap()
            .unwrap()
    }

    fn question(member: &str, text: &str, at: &str) -> Waiting {
        Waiting {
            herd: Some("cards".into()),
            member: member.into(),
            kind: Kind::Question,
            text: text.into(),
            at: Some(at.into()),
        }
    }

    fn blocked(member: &str) -> Waiting {
        Waiting {
            herd: Some("cards".into()),
            member: member.into(),
            kind: Kind::Blocked,
            text: String::new(),
            at: None,
        }
    }

    fn sent(config: &Config, mailboxes: &Path, events: &[Waiting]) -> Vec<Launch> {
        let mut launched = vec![];
        send(config, &FileMailboxes::at(mailboxes), events, &mut |l| {
            launched.push(l);
            Ok(())
        })
        .unwrap();
        launched
    }

    fn args(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| w.to_string()).collect()
    }

    fn stub(script: &str) -> Launch {
        Launch {
            sender: Sender::Command,
            member: "lh-3".into(),
            args: args(&["sh", "-c", script, "stub", "Which way?"]),
        }
    }

    fn mailbox(dir: &Path) -> Vec<crate::report::Body> {
        let text = fs::read_to_string(dir.join("lh-3/mailbox.jsonl")).unwrap_or_default();
        text.lines()
            .map(|l| {
                serde_json::from_str::<crate::report::Entry>(l)
                    .unwrap()
                    .body
            })
            .collect()
    }

    fn note(text: &str) -> crate::report::Body {
        crate::report::Body::Note { text: text.into() }
    }

    const SOON: Duration = Duration::from_secs(10);

    #[test]
    fn a_command_that_succeeds_gets_each_argument_whole_and_leaves_no_note() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        let script = format!("printf '%s|' \"$@\" > {}", out.display());

        run(
            &stub(&script),
            &FileMailboxes::at(dir.path()),
            SOON,
            SystemTime::now(),
        )
        .unwrap();

        assert_eq!(fs::read_to_string(out).unwrap(), "Which way?|");
        assert!(mailbox(dir.path()).is_empty());
    }

    #[test]
    fn failures_are_noted_once_until_the_sender_next_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let fail = stub("echo nope >&2; exit 3");

        run(
            &fail,
            &FileMailboxes::at(dir.path()),
            SOON,
            SystemTime::now(),
        )
        .unwrap();
        run(
            &fail,
            &FileMailboxes::at(dir.path()),
            SOON,
            SystemTime::now(),
        )
        .unwrap();
        run(
            &stub("true"),
            &FileMailboxes::at(dir.path()),
            SOON,
            SystemTime::now(),
        )
        .unwrap();
        run(
            &fail,
            &FileMailboxes::at(dir.path()),
            SOON,
            SystemTime::now(),
        )
        .unwrap();

        let failed = note(
            "notify command failed (exit 3: nope); \
             further failures go unnoted until it next succeeds",
        );
        assert_eq!(mailbox(dir.path()), [failed.clone(), failed]);
    }

    #[test]
    fn a_hung_command_is_killed_at_the_timeout_and_noted() {
        let dir = tempfile::tempdir().unwrap();
        let started = std::time::Instant::now();

        let hung = stub("sleep 30");
        run(
            &hung,
            &FileMailboxes::at(dir.path()),
            Duration::from_millis(200),
            SystemTime::now(),
        )
        .unwrap();

        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(
            mailbox(dir.path()),
            [note(
                "notify command failed (timed out after 200ms); \
                 further failures go unnoted until it next succeeds"
            )]
        );
    }

    #[test]
    fn a_missing_program_is_noted_per_sender() {
        let dir = tempfile::tempdir().unwrap();
        let missing = |sender| Launch {
            sender,
            member: "lh-3".into(),
            args: args(&["/nonexistent/herdr"]),
        };

        run(
            &missing(Sender::Herdr),
            &FileMailboxes::at(dir.path()),
            SOON,
            SystemTime::now(),
        )
        .unwrap();
        run(
            &missing(Sender::Command),
            &FileMailboxes::at(dir.path()),
            SOON,
            SystemTime::now(),
        )
        .unwrap();

        let notes = mailbox(dir.path());
        assert_eq!(notes.len(), 2);
        assert!(format!("{:?}", notes[0]).contains("herdr's toast failed (could not start"));
        assert!(format!("{:?}", notes[1]).contains("notify command failed (could not start"));
    }

    #[test]
    fn a_question_goes_to_herdrs_toast_and_the_command_each_placeholder_one_argument() {
        let dir = tempfile::tempdir().unwrap();
        let config = enabled("command = 'notify {herd} {member} {kind} {text}'\n");

        let launched = sent(
            &config,
            dir.path(),
            &[question("lh-3", "Merge PR #107?\nIt adds [notify].", "t1")],
        );

        assert_eq!(
            launched,
            [
                Launch {
                    sender: Sender::Herdr,
                    member: "lh-3".into(),
                    args: args(&[
                        "herdr",
                        "notification",
                        "show",
                        "cards: lh-3",
                        "--body",
                        "Merge PR #107?",
                        "--sound",
                        "request",
                    ]),
                },
                Launch {
                    sender: Sender::Command,
                    member: "lh-3".into(),
                    args: args(&["notify", "cards", "lh-3", "question", "Merge PR #107?"]),
                },
            ]
        );
    }

    #[test]
    fn a_blocked_member_is_sent_with_blocked_as_its_text() {
        let dir = tempfile::tempdir().unwrap();
        let config = enabled("herdr = false\ncommand = ['say', '{member} is {text}']\n");

        let launched = sent(&config, dir.path(), &[blocked("lh-4")]);

        assert_eq!(launched.len(), 1);
        assert_eq!(launched[0].args, args(&["say", "lh-4 is blocked"]));
    }

    #[test]
    fn a_blocked_member_with_a_recorded_reason_is_sent_with_it_after_blocked() {
        let dir = tempfile::tempdir().unwrap();
        let config = enabled("herdr = false\ncommand = ['say', '{member} is {text}']\n");
        let event = Waiting {
            text: "permission: Bash rm -rf build".into(),
            ..blocked("lh-4")
        };

        let launched = sent(&config, dir.path(), &[event]);

        assert_eq!(
            launched[0].args,
            args(&["say", "lh-4 is blocked: permission: Bash rm -rf build"])
        );
    }

    #[test]
    fn a_block_marked_after_a_watchs_status_read_outlives_that_watch_seeing_it_unblocked() {
        let dir = tempfile::tempdir().unwrap();
        let config = enabled("herdr = false\ncommand = ['n']\n");
        let stale = BlockMarks::read(&FileMailboxes::at(dir.path())).unwrap();
        assert_eq!(sent(&config, dir.path(), &[blocked("lh-4")]).len(), 1);

        stale
            .unblocked(&FileMailboxes::at(dir.path()), "lh-4")
            .unwrap();
        assert!(sent(&config, dir.path(), &[blocked("lh-4")]).is_empty());

        let fresh = BlockMarks::read(&FileMailboxes::at(dir.path())).unwrap();
        fresh
            .unblocked(&FileMailboxes::at(dir.path()), "lh-4")
            .unwrap();
        assert_eq!(sent(&config, dir.path(), &[blocked("lh-4")]).len(), 1);
    }

    #[test]
    fn a_mark_made_again_since_the_read_outlives_unblocked() {
        let dir = tempfile::tempdir().unwrap();
        let config = enabled("herdr = false\ncommand = ['n']\n");
        let mark = dir.path().join("lh-4.blocked");
        sent(&config, dir.path(), &[blocked("lh-4")]);
        let before = BlockMarks::read(&FileMailboxes::at(dir.path())).unwrap();

        // Made again on top, so it has another inode.
        let again = dir.path().join("lh-4.blocked.new");
        fs::write(&again, "").unwrap();
        fs::rename(&again, &mark).unwrap();
        before
            .unblocked(&FileMailboxes::at(dir.path()), "lh-4")
            .unwrap();
        assert!(mark.exists());

        // An inode reused by a mark made again reads as new by its mtime.
        let before = BlockMarks::read(&FileMailboxes::at(dir.path())).unwrap();
        let later = fs::metadata(&mark).unwrap().modified().unwrap() + Duration::from_secs(5);
        fs::File::options()
            .write(true)
            .open(&mark)
            .unwrap()
            .set_modified(later)
            .unwrap();
        before
            .unblocked(&FileMailboxes::at(dir.path()), "lh-4")
            .unwrap();
        assert!(mark.exists());
    }

    #[test]
    fn a_question_is_sent_once_however_many_watches_read_it() {
        let dir = tempfile::tempdir().unwrap();
        let config = enabled("");
        let first = question("lh-3", "Which way?", "t1");

        assert_eq!(sent(&config, dir.path(), &[first]).len(), 1);
        let again = question("lh-3", "Which way?", "t1");
        let next = question("lh-3", "Which way now?", "t2");
        let launched = sent(&config, dir.path(), &[again, next]);

        assert_eq!(launched.len(), 1);
        assert_eq!(launched[0].args[4..6], ["--body", "Which way now?"]);
    }

    #[test]
    fn a_self_restart_is_sent_by_default_with_its_text() {
        let dir = tempfile::tempdir().unwrap();
        let config = enabled("command = ['n', '{kind}', '{member}', '{text}']\n");
        let gave_up = Waiting {
            herd: None,
            member: "shepherd".into(),
            kind: Kind::SelfRestart,
            text: "self-restart gave up: its pane is gone".into(),
            at: Some("2026-11-19T10:00:00Z".into()),
        };

        let launched = sent(&config, dir.path(), &[gave_up]);

        assert_eq!(
            launched[1].args,
            args(&[
                "n",
                "self_restart",
                "shepherd",
                "self-restart gave up: its pane is gone"
            ])
        );
        let narrowed = enabled("kinds = ['question']\n");
        assert!(!narrowed.sends(Kind::SelfRestart));
    }

    #[test]
    fn a_lock_wait_is_sent_by_default_once_per_wait() {
        let dir = tempfile::tempdir().unwrap();
        let config = enabled("command = ['n', '{kind}', '{member}', '{text}']\n");
        let wait = || Waiting {
            herd: Some("art".into()),
            member: "zpr-1".into(),
            kind: Kind::LockWait,
            text: "waiting-lock a.psd held by them since 2026-12-17T10:00:01Z".into(),
            at: Some("2026-12-17T10:00:05Z".into()),
        };

        let first = sent(&config, dir.path(), &[wait()]);
        let again = sent(&config, dir.path(), &[wait()]);

        assert_eq!(
            first[1].args,
            args(&[
                "n",
                "lock_wait",
                "zpr-1",
                "waiting-lock a.psd held by them since 2026-12-17T10:00:01Z"
            ])
        );
        assert_eq!(again, []);
        let toml: Table = toml::from_str("kinds = ['lock_wait']").unwrap();
        assert_eq!(toml.kinds, Some(vec![Kind::LockWait]));
    }

    #[test]
    fn a_shepherds_reply_is_sent_only_when_kinds_names_it() {
        let dir = tempfile::tempdir().unwrap();
        let reply = |herd: Option<&str>| Waiting {
            herd: herd.map(str::to_string),
            member: "shepherd-caelum".into(),
            kind: Kind::ShepherdReply,
            text: "replied on the phone page".into(),
            at: Some("alpha/12".into()),
        };
        let by_default = enabled("command = ['n', '{kind}', '{herd}', '{member}', '{text}']\n");
        assert_eq!(sent(&by_default, dir.path(), &[reply(Some("beta"))]), []);

        let named = enabled(
            "kinds = ['shepherd_reply']\ncommand = ['n', '{kind}', '{herd}', '{member}', '{text}']\n",
        );
        let launched = sent(&named, dir.path(), &[reply(Some("beta"))]);
        assert_eq!(launched[0].args[3], "beta: shepherd-caelum");
        let text = "replied on the phone page";
        assert_eq!(
            launched[1].args,
            args(&["n", "shepherd_reply", "beta", "shepherd-caelum", text])
        );
        assert_eq!(sent(&named, dir.path(), &[reply(Some("beta"))]), []);
    }

    #[test]
    fn kinds_narrow_what_is_sent() {
        let dir = tempfile::tempdir().unwrap();
        let config = enabled("kinds = ['blocked']\n");

        let launched = sent(
            &config,
            dir.path(),
            &[question("lh-3", "Which way?", "t1"), blocked("lh-4")],
        );

        assert_eq!(launched.len(), 1);
        assert_eq!(launched[0].args[3], "cards: lh-4");
    }

    #[test]
    fn a_member_in_no_herd_is_titled_by_name_alone() {
        let dir = tempfile::tempdir().unwrap();
        let config = enabled("command = ['n', '{herd}', '{member}']\n");
        let stray = Waiting {
            herd: None,
            ..blocked("solo")
        };

        let launched = sent(&config, dir.path(), &[stray]);

        assert_eq!(launched[0].args[3], "solo");
        assert_eq!(launched[1].args, args(&["n", "", "solo"]));
    }

    #[test]
    fn the_text_carries_no_token_from_the_question() {
        let dir = tempfile::tempdir().unwrap();
        let config = enabled("herdr = false\ncommand = ['n', '{text}']\n");
        let text = "Use ghp_abcdefghijklmnopqrstuvwxyz0123456789 or \
                    https://x.example/hook?token=s3cr3t for https://github.com/o/r/pull/107?";

        let launched = sent(&config, dir.path(), &[question("lh-3", text, "t1")]);

        assert_eq!(
            launched[0].args[1],
            "Use [redacted] or https://x.example/hook?token=[redacted] for \
             https://github.com/o/r/pull/107?"
        );
    }

    #[test]
    fn a_failed_launch_still_marks_the_question_and_sends_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let config = enabled("command = ['n']\n");
        let mut tried = 0;

        let result = send(
            &config,
            &FileMailboxes::at(dir.path()),
            &[question("lh-3", "Which way?", "t1"), blocked("lh-4")],
            &mut |_| {
                tried += 1;
                anyhow::bail!("no exe")
            },
        );

        assert!(result.is_err());
        assert_eq!(tried, 4);
        assert!(sent(&config, dir.path(), &[question("lh-3", "Which way?", "t1")]).is_empty());
    }

    #[test]
    fn a_question_starting_with_a_dash_stays_the_toasts_body() {
        let dir = tempfile::tempdir().unwrap();
        let config = enabled("");

        let launched = sent(
            &config,
            dir.path(),
            &[question("lh-3", "-- merge it?", "t1")],
        );

        assert_eq!(launched[0].args[4..6], ["--body", "-- merge it?"]);
    }

    #[test]
    fn a_text_without_secrets_keeps_its_lines_spacing_and_long_names() {
        let text = "error:  released fix/LH-1294-pr-1024-follow-up-serve\n\n\
                    \tGET https://me:pw@x.example/a failed \n\
                    ghp_abcdefghijklmnopqrstuvwxyz0123456789, a1b2c3d4e5f6a7b8c9d0e1f2\n\
                    API_TOKEN=correct-horse-battery-staple-42";

        assert_eq!(
            without_secrets(text),
            "error:  released fix/LH-1294-pr-1024-follow-up-serve\n\n\
             \tGET https://[redacted]@x.example/a failed \n\
             [redacted] [redacted]\n\
             [redacted]"
        );
    }

    #[test]
    fn a_text_without_secrets_keeps_commits_uuids_and_write_ids() {
        for text in [
            "merged 60f2deb5a1c94e7d8b3f60f2deb5a1c94e7d03cf into main",
            "merged 60f2deb, 60f2deb5a1c94e7d8b3f into main",
            "see https://github.com/o/r2d2/commit/60f2deb5a1c94e7d8b3f60f2deb5a1c94e7d03cf.",
            "restarted lh-1294 in session 3f2a8b1c-9d4e-4f60-8a7b-1c2d3e4f5a6b; prompted it",
            "no transcript 3F2A8B1C-9D4E-4F60-8A7B-1C2D3E4F5A6B.jsonl",
            "write \"laptop-3f2a8b1c-0001\" refused",
            "write jeffs-macbook-pro-m3-max-3f2a8b1c-0001 refused",
            "write jeffs-macbook-pro-m3-max-3f2a8b1c-12 refused",
            "wrote jeffs-macbook-pro-m3-max-sync-4, jeffs-macbook-pro-m3-max-shepherd-claimed-31",
            "wrote authority:done-1",
        ] {
            assert_eq!(without_secrets(text), text);
        }
    }

    #[test]
    fn a_secret_shaped_like_an_id_or_named_by_a_key_is_still_redacted() {
        const SHA: &str = "60f2deb5a1c94e7d8b3f60f2deb5a1c94e7d03cf";
        const UUID: &str = "3f2a8b1c-9d4e-4f60-8a7b-1c2d3e4f5a6b";
        for (text, shown) in [
            (format!("token: {SHA}"), "token: [redacted]"),
            (format!("TOKEN {SHA} ok"), "TOKEN [redacted] ok"),
            (format!("the key {SHA} ok"), "the key [redacted] ok"),
            (format!("sig={SHA} ok"), "[redacted] ok"),
            (format!("the token {UUID} ok"), "the token [redacted] ok"),
            (format!("auth {UUID} ok"), "auth [redacted] ok"),
            (format!("session: {UUID} ok"), "session: [redacted] ok"),
            (format!("session={UUID} ok"), "[redacted] ok"),
            (format!("session {SHA} ok"), "session [redacted] ok"),
            (
                "api 0123456789abcdef0123456789abcdef ok".into(),
                "api [redacted] ok",
            ),
            (
                format!("sha256 {SHA}{} ok", &SHA[..24]),
                "sha256 [redacted] ok",
            ),
            (format!("{} ok", SHA.to_uppercase()), "[redacted] ok"),
            ("xoxb-123456789012-3f2a8b1c-0001 ok".into(), "[redacted] ok"),
            (
                "Zk3v9QxT7bLm2RpW8sYd-3f2a8b1c-0001 ok".into(),
                "[redacted] ok",
            ),
            ("a1b2c3d4-e5f6a7b8-frobnicate-1 ok".into(), "[redacted] ok"),
        ] {
            assert_eq!(without_secrets(&text), shown, "{text}");
        }
    }

    #[test]
    fn a_url_with_credentials_keeps_its_scheme_host_and_path() {
        for (text, shown) in [
            (
                "GET https://api.example/1/cards?key=abc&board=5&token=s3cr3t failed",
                "GET https://api.example/1/cards?key=[redacted]&board=5&token=[redacted] failed",
            ),
            (
                "GET https://ci:hunter2@x.example/a?token=s3cr3t failed",
                "GET https://[redacted]@x.example/a?token=[redacted] failed",
            ),
            (
                "clone https://ghp_abcdefghijklmnopqrstuvwxyz0123456789@github.com/o/r.git failed",
                "clone https://[redacted]@github.com/o/r.git failed",
            ),
            (
                "clone https://x-access-token:abc@github.com/o/r.git failed",
                "clone https://[redacted]@github.com/o/r.git failed",
            ),
            (
                "for url (https://x.example:8080/a?sig=a1b2c3d4e5f6a7b8c9d0e1f2): 401",
                "for url (https://x.example:8080/a?sig=[redacted]): 401",
            ),
            (
                "open https://x.example/cb#access_token=abc&state=1 now",
                "open https://x.example/cb#access_token=[redacted]&state=1 now",
            ),
            (
                "open https://x.example/cb?a=1#access_token=abc now",
                "open https://x.example/cb?a=[redacted] now",
            ),
            (
                "open https://x.example/@me?token=abc now",
                "open https://x.example/@me?token=[redacted] now",
            ),
            (
                "open https://x.example/?next=https://u:pw@y.example/&token=abc now",
                "open https://x.example/?next=[redacted]&token=[redacted] now",
            ),
            (
                "GET https://[::1]:8080/a?token=abc failed",
                "GET https://[::1]:8080/a?token=[redacted] failed",
            ),
            (
                "GET https://[2001:db8::1]/api/v1?token=abc failed",
                "GET https://[2001:db8::1]/api/v1?token=[redacted] failed",
            ),
            (
                "GET http://u:pw@[fd7a:115c:a1e0::1]:7777/v1/herds?token=abc failed",
                "GET http://[redacted]@[fd7a:115c:a1e0::1]:7777/v1/herds?token=[redacted] failed",
            ),
        ] {
            assert_eq!(without_secrets(text), shown, "{text}");
            assert_eq!(text_sent(text), shown, "{text}");
        }
    }

    #[test]
    fn a_value_beside_a_urls_credential_is_shown_only_if_it_is_plain() {
        const SKOID: &str = "skoid=3f2a8b1c-9d4e-4f60-8a7b-1c2d3e4f5a6b&sv=2022-11-02";
        const SIG: &str = "sig=Zk3v9QxT7b%2FLm2RpW8sYdQe41k%2BuT9sWq2Zx7Lm%3D";
        let azure = format!("{SKOID}&{SIG}");
        for (query, shown) in [
            (
                "AWSAccessKeyId=AKIAIOSFODNN7EXAMPLE&Expires=1141889120&Signature=vjbyPxybdZaNmGa%2ByT272YEAiv4%3D",
                "AWSAccessKeyId=[redacted]&Expires=[redacted]&Signature=[redacted]",
            ),
            (&azure, "skoid=[redacted]&sv=[redacted]&sig=[redacted]"),
            (
                "client_id=1&client_secret=abc&code=s3cr3tc0de",
                "client_id=1&client_secret=[redacted]&code=[redacted]",
            ),
            (
                "token=abc&code=abc&pin=1234",
                "token=[redacted]&code=[redacted]&pin=[redacted]",
            ),
            (
                "token=abc&x[password]=abc",
                "token=[redacted]&x[password]=[redacted]",
            ),
            (
                "token=abc&redirect=https%3A%2F%2Fu%3Ahunter2%40h%2F",
                "token=[redacted]&redirect=[redacted]",
            ),
            (
                "user=bob&password=hun&ter22&x=1",
                "user=bob&password=[redacted]&[redacted]&x=1",
            ),
            ("password=&hunter22", "password=&[redacted]"),
            (
                "password=hun&ter22=1&hunter=&ter:",
                "password=[redacted]&[redacted]&[redacted]&[redacted]",
            ),
            ("token=abc&q=correcthorse", "token=[redacted]&q=[redacted]"),
            (
                "board=5&token=abc&state=closed",
                "board=5&token=[redacted]&state=closed",
            ),
        ] {
            let text = format!("GET https://x.example/k?{query} failed");
            let shown = format!("GET https://x.example/k?{shown} failed");
            assert_eq!(without_secrets(&text), shown, "{text}");
            assert_eq!(text_sent(&text), shown, "{text}");
        }
    }

    #[test]
    fn text_around_a_url_with_credentials_in_the_same_word_is_hidden() {
        for (text, shown) in [
            (
                r#"got {"url":"https://x.example/?token=abc&b=1","pin":"hunter22"} ok"#,
                "got [redacted]https://x.example/?token=[redacted]&b=1[redacted] ok",
            ),
            (
                "got pin=hunter22,https://x.example/?token=abc ok",
                "got [redacted]https://x.example/?token=[redacted] ok",
            ),
            (
                "got https://x.example/a”pin:hunter22?token=abc ok",
                "got https://x.example/a[redacted] ok",
            ),
            (
                r#"got <"https://x.example/?token=abc&b=1">, ok"#,
                r#"got <"https://x.example/?token=[redacted]&b=1">, ok"#,
            ),
        ] {
            assert_eq!(without_secrets(text), shown, "{text}");
            assert_eq!(text_sent(text), shown, "{text}");
        }
    }

    #[test]
    fn an_id_in_a_text_that_mentions_a_key_is_hidden() {
        const SHA: &str = "60f2deb5a1c94e7d8b3f60f2deb5a1c94e7d03cf";
        const UUID: &str = "3f2a8b1c-9d4e-4f60-8a7b-1c2d3e4f5a6b";
        for text in [
            "credentials: ID",
            "Invalid API key provided: ID",
            "invalid API key:\nID",
            "invalid API key:\n\n  value:\n  ID",
            "ID is not a valid token",
            "bad accessKeys, got ID",
            "401 Unauthorized: ID",
            "gh auth refused ID",
            "wrong passWord given, ID",
            "curl -u ID: failed",
            "curl -u ID:x-oauth-basic failed",
            "login ID:hunter22",
            "session ID, its cookie expired",
            "the pass:\nID",
            "db pw:\nID",
            "pass = \nID",
            "{\"pass\":\nID",
            "session:\nID",
            "session =\nID",
            "DB_PASS: ID",
            "DB_PASS\nID",
            "PGPASS: ID",
            "passcode: ID",
        ] {
            for id in [SHA, UUID, "jeffs-macbook-pro-m3-max-3f2a8b1c-0001"] {
                let shown = without_secrets(&text.replace("ID", id));
                assert!(!shown.contains(id), "{shown}");
            }
        }
        for text in [
            "the author of ID, by monk",
            "authority: wrote ID in session 3",
            "ID: tests pass",
            "tests pass at ID\n=== done",
        ] {
            let text = text.replace("ID", SHA);
            assert_eq!(without_secrets(&text), text);
        }
    }

    #[test]
    fn an_id_joined_to_what_may_be_a_secret_is_hidden_with_it() {
        const SHA: &str = "60f2deb5a1c94e7d8b3f60f2deb5a1c94e7d03cf";
        const UUID: &str = "3f2a8b1c-9d4e-4f60-8a7b-1c2d3e4f5a6b";
        for word in [
            "ID:hunter22",
            "ID.hunter22",
            "ID-hunter22",
            "ID/hunter22",
            "ID,hunter22",
            "ID:x-basic",
            "ID.correct",
            "jeff:ID",
            "hunter22/ID",
            "fix-LH-1294-serve-request-runner:hunter22",
        ] {
            for id in [SHA, UUID] {
                let text = format!("with {} ok", word.replace("ID", id));
                assert_eq!(without_secrets(&text), "with [redacted] ok", "{text}");
            }
        }
        for word in [
            "/home/j/.claude/projects/-home-j-fix-LH-1638-pr-1303-follow-up-answers/ID.jsonl",
            "https://github.com/o/r/compare/ID...ID",
            "(ID),",
        ] {
            let text = format!("at {} ok", word.replace("ID", SHA));
            assert_eq!(without_secrets(&text), text);
        }
        let text = format!("GET https://{SHA}@x.example/a failed");
        assert_eq!(
            without_secrets(&text),
            "GET https://[redacted]@x.example/a failed"
        );
    }

    #[test]
    fn a_url_whose_credentials_cannot_be_told_from_the_rest_is_hidden_whole() {
        for url in [
            "https://hooks.example/services/a1b2c3d4e5f6a7b8c9d0e1f2",
            "https://u:pa/ss@x.example/a?token=abc",
            "https://u:12?34@x.example/a?token=abc",
            "https://u:p@x/y@x.example/a?token=abc",
            "https://x.example/token:abc/a?token=abc",
            "https://u:pa,ss@x.example/a?token=abc",
            "https://to,ken@x.example/a?token=abc",
            "https://x.example:hunter22/a?token=abc",
            "https://[::1]:hunter22/a?token=abc",
            "https://[::1]hunter22/a?token=abc",
            "https://[hunter22]/a?token=abc",
            "https://[::1/a?token=abc",
            "https://x.example/a;pin=1234?token=abc",
            "https://x.example/Zk3v9QxT7b%2FLm2RpW8sYd%2BuT9sWq2?token=abc",
            "https://x.example/a,https://u:pw@y.example/?token=abc",
        ] {
            let text = format!("GET {url} failed");
            assert_eq!(without_secrets(&text), "GET [redacted] failed", "{url}");
            assert_eq!(text_sent(&text), "GET [redacted] failed", "{url}");
        }
        for (text, shown) in [
            (
                "GET https://x.example/?ghp_abcdefghijklmnop=1 failed",
                "GET https://x.example/?[redacted] failed",
            ),
            (
                "GET https://x.example/?token:abc=d failed",
                "GET https://x.example/?token:[redacted] failed",
            ),
            (
                "GET https://x.example/?token=a&password›=b failed",
                "GET https://x.example/?token=[redacted]&[redacted] failed",
            ),
            (
                "password: https://x.example/?token=abc failed, ok",
                "password: [redacted], ok",
            ),
            (
                r#"Set "x_token=abc, https://x.example/?token=abc" then"#,
                "Set [redacted] [redacted] then",
            ),
        ] {
            assert_eq!(without_secrets(text), shown, "{text}");
            assert_eq!(text_sent(text), shown, "{text}");
        }
    }

    fn text_sent(question_text: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        let config = enabled("herdr = false\ncommand = ['n', '{text}']\n");
        let launched = sent(
            &config,
            dir.path(),
            &[question("lh-3", question_text, "t1")],
        );
        launched[0].args[1].clone()
    }

    #[test]
    fn secrets_after_a_key_in_a_url_or_in_an_authorization_header_are_redacted() {
        for (question, text) in [
            ("password: hunter2 ok?", "password: [redacted]?"),
            ("token:abc ok?", "[redacted]?"),
            ("--password pw2 ok?", "--password [redacted]?"),
            ("auth=q ok?", "[redacted] ok?"),
            ("credential: c1 ok?", "credential: [redacted]?"),
            ("Bearer abc123def ok?", "Bearer [redacted] ok?"),
            (
                "Authorization: Bearer xyz ok?",
                "Authorization: [redacted]?",
            ),
            (
                "Authorization: Basic dXNlcjpwYXNz ok?",
                "Authorization: [redacted]?",
            ),
            (
                "clone https://ci:hunter2pass@git.example.com/r.git ok?",
                "clone https://[redacted]@git.example.com/r.git ok?",
            ),
            (
                "use postgres://admin:s3cretpw@db/x ok?",
                "use postgres://[redacted]@db/x ok?",
            ),
            ("x-api-key: abc123def ok?", "x-api-key: [redacted]?"),
            ("api-key=abc ok?", "[redacted]?"),
            (
                "the password is hunter2 ok?",
                "the password is [redacted] ok?",
            ),
            ("PASSWORD hunter2 ok?", "PASSWORD [redacted] ok?"),
            ("key=AIzaSyA1 ok?", "[redacted] ok?"),
            ("Authorization:Bearer xyz ok?", "[redacted]?"),
            ("Authorization=Bearer xyz ok?", "[redacted]?"),
            (
                "Authorization: Token abc123 ok?",
                "Authorization: [redacted]?",
            ),
            ("Authorization: Token hunter", "Authorization: [redacted]"),
            (
                r#""password": "hunter2" ok?"#,
                r#""password": [redacted] ok?"#,
            ),
            (r#"{"token":"abc"} ok?"#, "[redacted] ok?"),
            ("GITHUB_TOKEN abc123 ok?", "GITHUB_TOKEN [redacted] ok?"),
            ("API-KEY abc123 ok?", "API-KEY [redacted] ok?"),
            (
                r#"password: "hunter 2" ok?"#,
                "password: [redacted] [redacted] ok?",
            ),
            ("passphrase=abc ok?", "[redacted]?"),
            ("session=abc ok?", "[redacted] ok?"),
            ("Cookie: sid=abc ok?", "Cookie: [redacted]?"),
            ("the secret xkcdqwrtz ok?", "the secret [redacted] ok?"),
            ("accessToken=abc ok?", "[redacted]?"),
            ("clientSecret: abc ok?", "clientSecret: [redacted]?"),
            ("PGPASSWORD=abc ok?", "[redacted]?"),
            ("secretKey=hunter ok?", "[redacted]?"),
            ("privateKey: hunter ok?", "privateKey: [redacted]?"),
            ("dbPassword: hunter ok?", "dbPassword: [redacted]?"),
            ("password = hunter ok?", "password = [redacted]?"),
            ("password : x ok?", "password : [redacted]?"),
            (r#"password = "hunter" ok?"#, "password = [redacted] ok?"),
            (
                r#""password" : "hunter" ok?"#,
                r#""password" : [redacted] ok?"#,
            ),
            (
                r#""password" = "hunter" ok?"#,
                r#""password" = [redacted] ok?"#,
            ),
            ("the token is: hunter ok?", "the token is: [redacted]?"),
            ("Cookie: sid=abc; other=def ok?", "Cookie: [redacted]?"),
            ("password=[abc def] ok?", "[redacted] [redacted] ok?"),
            ("TOKEN hunter ok?", "TOKEN [redacted] ok?"),
            ("PASSWORD hunter ok?", "PASSWORD [redacted] ok?"),
        ] {
            assert_eq!(text_sent(question), text, "{question}");
        }
    }

    #[test]
    fn a_separated_strong_keys_value_is_hidden_to_the_end_of_its_clause() {
        for (question, text) in [
            (
                "password: correct horse battery staple",
                "password: [redacted]",
            ),
            ("passphrase=correct horse battery staple", "[redacted]"),
            (
                "passphrase: correct horse battery staple, ok?",
                "passphrase: [redacted], ok?",
            ),
            (
                "password: two words; merge?",
                "password: [redacted]; merge?",
            ),
            (
                r#"curl -H "Authorization: Bearer abc" now and later?"#,
                r#"curl -H "Authorization: [redacted]" now and later?"#,
            ),
            (
                "password: two words. Merge?",
                "password: [redacted]. Merge?",
            ),
            (
                "password: two words! Merge?",
                "password: [redacted]! Merge?",
            ),
            (
                "(password: two words) merge?",
                "(password: [redacted]) merge?",
            ),
            ("--password two words, ok?", "--password [redacted], ok?"),
            ("--auth abc123 ok?", "--auth [redacted] ok?"),
            ("password: a.b,c d, ok?", "password: [redacted], ok?"),
            ("password: hunter2, ok?", "password: [redacted], ok?"),
            (
                r#"Is "passphrase=correct horse battery staple" right?"#,
                r#"Is [redacted]" right?"#,
            ),
            (
                "Is ('password=correct horse battery') right?",
                "Is [redacted]') right?",
            ),
            (
                r#"password: "two words" ok?"#,
                "password: [redacted] [redacted] ok?",
            ),
        ] {
            assert_eq!(text_sent(question), text, "{question}");
        }
    }

    #[test]
    fn pwd_pw_and_pass_are_keys_only_right_before_a_separator() {
        for (question, text) in [
            ("pwd: hunter", "pwd: [redacted]"),
            ("pw: hunter2", "pw: [redacted]"),
            ("pw: Summer2024!", "pw: [redacted]!"),
            ("pw=Summer2024!", "[redacted]!"),
            ("pass: Summer2024!", "pass: [redacted]!"),
            ("pass=hunter", "[redacted]"),
            ("Did the tests pass?", "Did the tests pass?"),
            ("pass the flag through", "pass the flag through"),
            ("PASS the build?", "PASS the build?"),
            ("pw hunter2 ok?", "pw hunter2 ok?"),
            ("pwd shows the worktree?", "pwd shows the worktree?"),
            ("Is db_pwd hunter2 ok?", "Is db_pwd [redacted] ok?"),
        ] {
            assert_eq!(text_sent(question), text, "{question}");
        }
    }

    #[test]
    fn ordinary_words_after_a_key_word_or_inside_one_stay() {
        for question in [
            "press any key to go on?",
            "see https://github.com/o/r/pull/107 ok?",
            "Merge #107, which fixes the auth flow?",
            "Rotate the token now or after merge?",
            "Should the password reset ship?",
            "Which hotkey: ctrl or alt?",
            "Merge #12 (monkey=patch fix)?",
            "Is the session over?",
            "Merge #107, the auth-token refresh fix?",
            "Merge #107 (x-api-key header)?",
            "Merge #110 that renames GITHUB_TOKEN handling?",
            "Merge the session-cookie fix?",
            "Auth: merge #107 now?",
            "Key: which of #107 or #108 first?",
            "Update auth to v2?",
            "Is the token 2 days old?",
            "Is the bearer token flow done?",
            "Rotate the token by Fri?",
            "Run it with --auth disabled?",
            "Is AUTH broken?",
            "KEY rotation next?",
        ] {
            assert_eq!(text_sent(question), question);
        }
    }

    #[test]
    fn a_question_that_cannot_be_marked_is_skipped_and_the_rest_are_sent() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("lh-3.notified")).unwrap();
        let config = enabled("herdr = false\ncommand = ['n', '{member}']\n");
        let mut launched = vec![];

        let result = send(
            &config,
            &FileMailboxes::at(dir.path()),
            &[question("lh-3", "Which way?", "t1"), blocked("lh-4")],
            &mut |l| {
                launched.push(l.args);
                Ok(())
            },
        );

        assert!(format!("{:#}", result.unwrap_err()).contains("lh-3.notified"));
        assert_eq!(launched, [args(&["n", "lh-4"])]);
    }

    #[test]
    fn a_launch_that_never_ran_is_noted_like_a_failed_run() {
        let dir = tempfile::tempdir().unwrap();

        failed(
            &stub("true"),
            &FileMailboxes::at(dir.path()),
            "could not start loopherd",
            SystemTime::now(),
        )
        .unwrap();
        failed(
            &stub("true"),
            &FileMailboxes::at(dir.path()),
            "could not start loopherd",
            SystemTime::now(),
        )
        .unwrap();

        assert_eq!(
            mailbox(dir.path()),
            [note(
                "notify command failed (could not start loopherd); \
                 further failures go unnoted until it next succeeds"
            )]
        );
    }

    #[test]
    fn a_question_with_non_ascii_text_is_sent() {
        for (question, text) in [
            (
                "Reviewer said “done”: merge?",
                "Reviewer said “done”: merge?",
            ),
            ("Is the café: open?", "Is the café: open?"),
            ("Run git rev-parse …: fatal?", "Run git rev-parse …: fatal?"),
            (
                "Docs say “token: abc” ok?",
                "Docs say “token: [redacted]” ok?",
            ),
            ("Merge? naïve=ok", "Merge? naïve=ok"),
        ] {
            assert_eq!(text_sent(question), text, "{question}");
        }
    }

    #[test]
    fn curly_quotes_are_read_like_straight_ones() {
        for (question, text) in [
            (
                "Set “password”: hunter2 then merge?",
                "Set “password”: [redacted]?",
            ),
            (
                "Is “GITHUB_TOKEN”: s3cretvalue right?",
                "Is “GITHUB_TOKEN”: [redacted]?",
            ),
            ("Use ‘token’=abc123xyz ok?", "Use [redacted]?"),
            ("{“password”:“hunter2”} ok?", "[redacted] ok?"),
            ("“password”:hunter2 ok?", "[redacted]?"),
            (
                "session: “abc123 def456” ok?",
                "session: [redacted] [redacted] ok?",
            ),
            (
                "auth=“abc123 def456 ghi789” ok?",
                "[redacted] [redacted] [redacted] ok?",
            ),
            (
                "password: ‘two words’ ok?",
                "password: [redacted] [redacted] ok?",
            ),
            (
                "password: ”two words” ok?",
                "password: [redacted] [redacted] ok?",
            ),
            ("Set “pwd”: hunter2 then merge?", "Set “pwd”: [redacted]?"),
            ("“--password” correct horse ok?", "“--password” [redacted]?"),
        ] {
            assert_eq!(text_sent(question), text, "{question}");
        }
    }

    #[test]
    fn any_quote_before_a_key_or_a_value_is_read_like_a_straight_one() {
        for (question, text) in [
            ("Set ”token”:Bearer abc123def456 ok?", "Set [redacted]?"),
            (
                "Set „Authorization“:Bearer abc123def456 ok?",
                "Set [redacted]?",
            ),
            (
                "Set ”password”:correct horse battery staple ok?",
                "Set [redacted]?",
            ),
            ("Set ”pwd”: hunter2 then merge?", "Set ”pwd”: [redacted]?"),
            ("Set ’pwd’: hunter2 then merge?", "Set ’pwd’: [redacted]?"),
            ("Set ‚pwd‘: hunter2 then merge?", "Set ‚pwd‘: [redacted]?"),
            ("Set «pwd»: hunter2 then merge?", "Set «pwd»: [redacted]?"),
            ("Set ”key”: abc123 then?", "Set ”key”: [redacted] then?"),
            (
                "Set «password»: hunter2 then merge?",
                "Set «password»: [redacted]?",
            ),
            (
                "session: ”abc123 def456” ok?",
                "session: [redacted] [redacted] ok?",
            ),
            (
                "auth=”abc123 def456 ghi789” ok?",
                "[redacted] [redacted] [redacted] ok?",
            ),
            (
                "session: „abc123 def456“ ok?",
                "session: [redacted] [redacted] ok?",
            ),
            (
                "session: «abc123 def456» ok?",
                "session: [redacted] [redacted] ok?",
            ),
            (
                "session: ’abc123 def456’ ok?",
                "session: [redacted] [redacted] ok?",
            ),
            (
                "session: ‚abc123 def456‘ ok?",
                "session: [redacted] [redacted] ok?",
            ),
            (
                "Docs say „token: abc“ ok?",
                "Docs say „token: [redacted]“ ok?",
            ),
            (
                "Docs say «token: abc» ok?",
                "Docs say «token: [redacted]» ok?",
            ),
        ] {
            assert_eq!(text_sent(question), text, "{question}");
        }
    }

    #[test]
    fn a_separator_or_filler_after_a_capitalised_key_is_kept_and_its_value_hidden() {
        for (question, text) in [
            (
                "Set ”TOKEN” = hunter22 then merge?",
                "Set ”TOKEN” = [redacted]?",
            ),
            (
                "Set „PASSWORD“ is hunter22 then merge?",
                "Set „PASSWORD“ is [redacted] then merge?",
            ),
            (
                "Set «TOKEN» = hunter22 then merge?",
                "Set «TOKEN» = [redacted]?",
            ),
            (
                "The PASSWORD is hunter22, merge #107?",
                "The PASSWORD is [redacted] merge #107?",
            ),
            (
                "PGPASSWORD = hunter22 then merge #107?",
                "PGPASSWORD = [redacted]?",
            ),
            ("Is SECRET = abc123def456 right?", "Is SECRET = [redacted]?"),
            ("TOKEN abc123 ok?", "TOKEN [redacted] ok?"),
            (
                "The TOKEN is Bearer abc123def456 then merge #107?",
                "The TOKEN is [redacted] [redacted] then merge #107?",
            ),
            (
                r#"Set "TOKEN" is Bearer abc123def456 then merge?"#,
                r#"Set "TOKEN" is [redacted] [redacted] then merge?"#,
            ),
            (
                "The SECRET was token abc123def456 then merge?",
                "The SECRET was [redacted] [redacted] then merge?",
            ),
            (
                "TOKEN Bearer abc123def456 then merge?",
                "TOKEN [redacted] [redacted] then merge?",
            ),
        ] {
            assert_eq!(text_sent(question), text, "{question}");
        }
    }

    #[test]
    fn a_key_value_word_that_opens_a_quote_or_ends_in_a_semicolon_hides_past_its_clause() {
        for (question, text) in [
            (
                r#"Set "x_token=abc123, correct horse" then merge?"#,
                "Set [redacted] [redacted] [redacted] then merge?",
            ),
            (
                r#"Set "password=abc, def123 ghi456" then merge?"#,
                "Set [redacted] [redacted] [redacted] then merge?",
            ),
            (
                "Set password=hunter2; csrf=s3cr3tval then merge?",
                "Set [redacted] [redacted] then merge?",
            ),
            (
                r#"Set "password=abc123" then merge?"#,
                r#"Set [redacted]" then merge?"#,
            ),
            (
                r#"Set "x_token=abc, pw=def; correct horse" then merge?"#,
                "Set [redacted] [redacted] [redacted] [redacted] then merge?",
            ),
            (
                r#"Set "x_token=abc, 'password=def, ghi' jkl mno" then merge?"#,
                "Set [redacted] [redacted] [redacted] [redacted] [redacted] then merge?",
            ),
            (
                r#"Set "x_token=abc, (password=def, ghi) jkl mno" then merge?"#,
                "Set [redacted] [redacted] [redacted] [redacted] [redacted] then merge?",
            ),
            (
                "Set password=hunter2; csrf=abc; sid=xyz then merge?",
                "Set [redacted] [redacted] [redacted] then merge?",
            ),
            (
                "Set password=hunter2; ; csrf=abc then merge?",
                "Set [redacted] [redacted] [redacted] then merge?",
            ),
        ] {
            assert_eq!(text_sent(question), text, "{question}");
        }
    }

    #[test]
    fn a_long_line_of_semicolon_chained_pairs_is_summarised_in_linear_time() {
        let short = "password=a; ".repeat(125);
        let long = "password=a; ".repeat(16_000);
        // Timing the short line on both sides of each long run, and taking the median
        // round, keeps load that comes and goes from landing on one size only.
        let mut growths: Vec<f64> = (0..5)
            .map(|_| {
                let before = time_per_summary(&short, 16);
                let long_time = time_per_summary(&long, 1);
                let after = time_per_summary(&short, 16);
                long_time.as_secs_f64() / ((before + after) / 2).as_secs_f64()
            })
            .collect();
        growths.sort_by(f64::total_cmp);
        let growth = growths[2];
        assert!(
            growth < 450.0,
            "128x the pairs took {growth:.1}x the time: linear is ~128x, quadratic over 5,000x"
        );
    }

    fn time_per_summary(line: &str, times: u32) -> std::time::Duration {
        let started = std::time::Instant::now();
        for _ in 0..times {
            std::hint::black_box(summary(line));
        }
        started.elapsed() / times
    }

    #[test]
    fn a_key_carried_as_a_value_hides_the_word_after_it() {
        for (question, text) in [
            (
                "Set «auth»=Bearer abc123def456 then merge?",
                "Set [redacted] [redacted] then merge?",
            ),
            (
                "Set «session»:Bearer abc123def456 then merge?",
                "Set [redacted] [redacted] then merge?",
            ),
            (
                "Set «key»=Bearer abc123def456 then merge?",
                "Set [redacted] [redacted] then merge?",
            ),
            (
                "Set auth=Bearer abc123def456 then merge?",
                "Set [redacted] [redacted] then merge?",
            ),
            (
                r#"Set "auth":Bearer abc123def456 then merge?"#,
                "Set [redacted] [redacted] then merge?",
            ),
            (
                "Open https://x.io/?token=Bearer then merge #107?",
                "Open https://x.io/?token=[redacted] then merge #107?",
            ),
            (
                r#"Set auth="Bearer correct-horse-battery-staple" then merge #107?"#,
                "Set [redacted] [redacted] then merge #107?",
            ),
            (
                "Set auth='Bearer xyz.abc.def' then merge #107?",
                "Set [redacted] [redacted] then merge #107?",
            ),
            (
                r#"Set session="token correct horse battery" then merge #107?"#,
                "Set [redacted] [redacted] [redacted] [redacted] then merge #107?",
            ),
            (
                "Set auth=(Bearer correct horse) then merge #107?",
                "Set [redacted] [redacted] [redacted] then merge #107?",
            ),
            (
                r#"Use {"headers":{"Authorization":"Bearer correct-horse-battery"}} then merge #107?"#,
                "Use [redacted] [redacted] then merge #107?",
            ),
        ] {
            assert_eq!(text_sent(question), text, "{question}");
        }
    }

    #[test]
    fn a_strong_key_value_word_after_a_key_or_label_hides_to_its_clause_end() {
        for (question, text) in [
            (
                "TOKEN auth passphrase=hunter22 horse battery, then merge?",
                "TOKEN [redacted] [redacted], then merge?",
            ),
            (
                "TOKEN session password=hunter22 correct horse, then merge?",
                "TOKEN [redacted] [redacted], then merge?",
            ),
            (
                "Set auth=Bearer passphrase=hunter22 horse battery, then merge?",
                "Set [redacted] [redacted], then merge?",
            ),
            (
                "Use token passphrase=hunter22 horse battery, then merge?",
                "Use token [redacted], then merge?",
            ),
            (
                "TOKEN passphrase=hunter22 horse battery, then merge?",
                "TOKEN [redacted], then merge?",
            ),
        ] {
            assert_eq!(text_sent(question), text, "{question}");
        }
    }

    #[test]
    fn a_strong_key_value_word_opening_a_quote_after_a_key_or_label_hides_to_its_close() {
        for (question, text) in [
            (
                r#"Check the passphrase="hunter22 horse battery", then merge?"#,
                "Check the [redacted] [redacted] [redacted] then merge?",
            ),
            (
                r#"TOKEN passphrase="hunter22 horse battery", then merge?"#,
                "TOKEN [redacted] [redacted] [redacted] then merge?",
            ),
            (
                r#"Use token passphrase="hunter22 horse battery", then merge?"#,
                "Use token [redacted] [redacted] [redacted] then merge?",
            ),
            (
                "TOKEN passphrase=“hunter22 horse battery”, then merge?",
                "TOKEN [redacted] [redacted] [redacted] then merge?",
            ),
        ] {
            assert_eq!(text_sent(question), text, "{question}");
        }
    }

    #[test]
    fn a_weak_or_mid_word_key_value_word_opening_a_quote_after_a_key_or_label_hides_to_its_close() {
        for (question, text) in [
            (
                r#"Use auth key="hunter22 horse battery", then merge?"#,
                "Use auth [redacted] [redacted] [redacted] then merge?",
            ),
            (
                r#"TOKEN key="hunter22 horse battery", then merge?"#,
                "TOKEN [redacted] [redacted] [redacted] then merge?",
            ),
            (
                r#"TOKEN x.passphrase="hunter22 horse battery", then merge?"#,
                "TOKEN [redacted] [redacted] [redacted] then merge?",
            ),
            (
                "Use token passphrase='hunter22 horse battery', then merge?",
                "Use token [redacted] [redacted] [redacted] then merge?",
            ),
            (
                "TOKEN key='hunter22 horse battery', then merge?",
                "TOKEN [redacted] [redacted] [redacted] then merge?",
            ),
            (
                "Use auth passphrase=[hunter22 horse battery], then merge?",
                "Use auth [redacted] [redacted] [redacted] then merge?",
            ),
            (
                "TOKEN key=(hunter22 horse battery), then merge?",
                "TOKEN [redacted] [redacted] [redacted] then merge?",
            ),
            (
                "Use auth key=[hunter22 horse battery], then merge?",
                "Use auth [redacted] [redacted] [redacted] then merge?",
            ),
            (
                "Use auth key='hunter22 horse battery', then merge?",
                "Use auth [redacted] [redacted] [redacted] then merge?",
            ),
            (
                r#"Use token x.passphrase="hunter22 horse battery", then merge?"#,
                "Use token [redacted] [redacted] [redacted] then merge?",
            ),
        ] {
            assert_eq!(text_sent(question), text, "{question}");
        }
    }

    #[test]
    fn an_apostrophe_inside_a_quoted_value_does_not_close_it() {
        for (question, text) in [
            (
                "passphrase: ‘it’s a long passphrase’ ok?",
                "passphrase: [redacted] [redacted] [redacted] [redacted] ok?",
            ),
            (
                "pw: ‘don’t panic2 now’",
                "pw: [redacted] [redacted] [redacted]",
            ),
            (
                "Use ‘password’: ‘don’t tell anyone’ ok?",
                "Use ‘password’: [redacted] [redacted] [redacted] ok?",
            ),
            (
                "Use 'password': 'don't tell anyone' ok?",
                "Use 'password': [redacted] [redacted] [redacted] ok?",
            ),
            (
                r#"{"token":"abc","x":1} then merge?"#,
                "[redacted] then merge?",
            ),
        ] {
            assert_eq!(text_sent(question), text, "{question}");
        }
    }

    #[test]
    fn an_in_word_apostrophe_in_cyrillic_keeps_a_quoted_value_open() {
        for (question, text) in [
            (
                "password: ‘п’ять hunter22’ ok?",
                "password: [redacted] [redacted] ok?",
            ),
            (
                "password: ‘м’ясо hunter22’ ok?",
                "password: [redacted] [redacted] ok?",
            ),
            (
                "password: ‘hunter22’ так, merge?",
                "password: [redacted] так, merge?",
            ),
        ] {
            assert_eq!(text_sent(question), text, "{question}");
        }
    }

    #[test]
    fn a_key_in_any_quote_mark_is_read_like_one_in_straight_quotes() {
        for (question, text) in [
            (
                "Set »TOKEN« = hunter22 then merge?",
                "Set »TOKEN« = [redacted]?",
            ),
            (
                "Set »password«: hunter22 then merge?",
                "Set »password«: [redacted]?",
            ),
            ("Use »token«=abc123xyz ok?", "Use [redacted]?"),
            (
                "Set »auth«=Bearer abc123def456 then merge?",
                "Set [redacted] [redacted] then merge?",
            ),
            ("{»password«:»hunter2«} ok?", "[redacted] ok?"),
            (
                "»password« hunter22 Bearer merge!",
                "»password« [redacted] Bearer merge!",
            ),
            (
                "Set ‹password›: hunter22 then merge?",
                "Set ‹password›: [redacted]?",
            ),
            ("Set ＂token＂=abc123xyz ok?", "Set [redacted]?"),
        ] {
            assert_eq!(text_sent(question), text, "{question}");
        }
    }

    #[test]
    fn reading_non_ascii_quotes_never_shows_a_value_hidden_without_them() {
        for (question, text) in [
            (
                "TOKEN passphrase=Bearer” abc123def456 then merge?",
                "TOKEN [redacted] [redacted] then merge?",
            ),
            (
                r#"TOKEN passphrase="Bearer" abc123def456 then merge?"#,
                "TOKEN [redacted] [redacted] then merge?",
            ),
            (
                "password: „abc” then merge #107?",
                "password: [redacted] [redacted] [redacted] [redacted]",
            ),
            (
                "password: “abc123”是吗？ Then merge #107?",
                "password: [redacted] [redacted] [redacted] [redacted]",
            ),
            (
                "password passphrase=hunter22 auth=password” abc123def456 ok",
                "password [redacted] [redacted] [redacted] ok",
            ),
            (
                "«password»: ‚password‘: auth abc123; sid=abc123;",
                "«password»: [redacted] auth [redacted] [redacted]",
            ),
            (
                "--password ’password’: password=\"abc abc” abc123;",
                "--password [redacted] [redacted] [redacted] [redacted]",
            ),
            (
                "”password”= «password»: password=\"abc x] s3cr3tval",
                "”password”= [redacted] [redacted] [redacted] [redacted]",
            ),
            (
                "‚password‘: «password»: «abc «TOKEN» s3cr3tval",
                "‚password‘: [redacted] «abc «TOKEN» [redacted]",
            ),
            (
                r#"token : "Bearer" : "token"= abc hunter22;"#,
                r#"token : [redacted] : "token"= [redacted];"#,
            ),
            (
                "«token» : «Bearer» : «token»: abc hunter22;",
                "«token» : [redacted] : «token»: [redacted];",
            ),
            (
                "passphrase=Bearer’ : «password»: l’été abc123;",
                "[redacted]’ : «password»: [redacted];",
            ),
            (
                "abc’s passphrase=«Bearer» : “password”: it’s hunter22 session=abc123 Cookie:",
                "abc’s [redacted] : “password”: [redacted]",
            ),
            (
                "password: ‘п’ять hunter22’ ok?",
                "password: [redacted] [redacted] ok?",
            ),
        ] {
            assert_eq!(text_sent(question), text, "{question}");
        }
        for letter in ["ꭓ", "ɐ", "ﬁ", "ｂ", "ᴀ", "ấ", "ḍ"] {
            let question = format!("password: ‘a’{letter}b hunter22 xyz’ ok?");
            assert_eq!(
                text_sent(&question),
                "password: [redacted] [redacted] [redacted] ok?",
                "{question}"
            );
        }
    }

    #[test]
    fn hiding_a_long_clause_shows_nothing_past_where_the_line_as_written_is_cut() {
        let filler = |c: &str, n| c.repeat(n);
        let question = format!(
            "Set »password«: {} {} {} {}, then abc123def456 hunter22 xkcdqwrtz",
            filler("a", 40),
            filler("b", 44),
            filler("c", 44),
            filler("d", 38),
        );
        assert_eq!(
            text_sent(&question),
            "Set »password«: [redacted], then abc123de…"
        );
        let question = format!(
            "x »token« = {}, then the deploy key xyz123abc is live",
            filler("a", 170)
        );
        assert_eq!(
            text_sent(&question),
            "x »token« = [redacted], then the deploy …"
        );
    }

    #[test]
    fn a_failing_commands_non_ascii_stderr_is_noted() {
        let dir = tempfile::tempdir().unwrap();

        run(
            &stub("echo 'naïve=ok: café' >&2; exit 3"),
            &FileMailboxes::at(dir.path()),
            SOON,
            SystemTime::now(),
        )
        .unwrap();

        assert_eq!(
            mailbox(dir.path()),
            [note(
                "notify command failed (exit 3: naïve=ok: café); \
                 further failures go unnoted until it next succeeds"
            )]
        );
    }

    #[test]
    fn the_text_is_the_first_line_that_isnt_blank() {
        assert_eq!(text_sent("\n  \nWhich way?\nMore."), "Which way?");
    }

    #[test]
    fn a_note_that_cannot_be_written_leaves_the_next_failure_noted() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("lh-3/mailbox.jsonl")).unwrap();
        let fail = stub("exit 3");

        assert!(
            run(
                &fail,
                &FileMailboxes::at(dir.path()),
                SOON,
                SystemTime::now()
            )
            .is_err()
        );
        fs::remove_dir(dir.path().join("lh-3/mailbox.jsonl")).unwrap();
        run(
            &fail,
            &FileMailboxes::at(dir.path()),
            SOON,
            SystemTime::now(),
        )
        .unwrap();

        assert_eq!(
            mailbox(dir.path()),
            [note(
                "notify command failed (exit 3); \
                 further failures go unnoted until it next succeeds"
            )]
        );
    }

    #[test]
    fn watches_marking_the_same_question_at_once_send_it_once() {
        let dir = tempfile::tempdir().unwrap();
        let config = enabled("");
        let start = std::sync::Barrier::new(16);

        let sends: usize = std::thread::scope(|scope| {
            let watches: Vec<_> = (0..16)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        sent(&config, dir.path(), &[question("lh-3", "Which way?", "t1")]).len()
                    })
                })
                .collect();
            watches.into_iter().map(|w| w.join().unwrap()).sum()
        });

        assert_eq!(sends, 1);
    }

    #[test]
    fn placeholders_inside_the_question_stay_literal() {
        let dir = tempfile::tempdir().unwrap();
        let config = enabled("command = ['n', '{text}', '{member}']\n");

        let launched = sent(
            &config,
            dir.path(),
            &[question("lh-3", "say {member} and {{x}} {text}", "t1")],
        );

        assert_eq!(
            launched[0].args[4..6],
            ["--body", "say {member} and {{x}} {text}"]
        );
        assert_eq!(
            launched[1].args,
            args(&["n", "say {member} and {{x}} {text}", "lh-3"])
        );
    }

    fn load_text(text: &str) -> Result<Option<Config>> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, text).unwrap();
        load(&path)
    }

    fn error(text: &str) -> String {
        format!("{:#}", load_text(text).expect_err("an error"))
    }

    #[test]
    fn no_file_no_table_or_enabled_false_sends_nothing() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load(&dir.path().join("config.toml")).unwrap().is_none());
        assert!(load_text("context_window = 200000\n").unwrap().is_none());
        assert!(load_text("[notify]\n").unwrap().is_none());
        assert!(
            load_text("[notify]\nenabled = false\ncommand = 'x {text}'\n")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn unknown_keys_kinds_and_placeholders_are_errors() {
        assert!(error("[notify]\nenabled = true\nsound = 1\n").contains("sound"));
        assert!(error("[notify]\nenabled = true\nkinds = ['done']\n").contains("done"));
        assert!(error("[notify]\nenabled = true\ncommand = 'x {who}'\n").contains("{who}"));
        assert!(error("[notify]\nenabled = true\ncommand = ''\n").contains("command"));
    }

    #[test]
    fn pane_label_is_off_unless_set_true() {
        let load = |text: &str| load_text(text).unwrap().unwrap().labels_panes();
        assert!(!load("[notify]\nenabled = true\n"));
        assert!(load("[notify]\nenabled = true\npane_label = true\n"));
        assert!(error("[notify]\nenabled = true\npane_label = 'yes'\n").contains("pane_label"));
        assert!(
            load_text("[notify]\nenabled = false\npane_label = true\n")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn another_members_failure_tells_no_older_note_as_untold() {
        let dir = tempfile::tempdir().unwrap();
        let mailboxes = crate::report::FileMailboxes::at(dir.path());
        let text = "self-restart gave up".to_string();
        let old = Entry::new(SystemTime::UNIX_EPOCH, Body::Note { text });
        mailboxes.append("shepherd", &old).unwrap();
        let failing = |member: &str| {
            let launch = Launch {
                sender: Sender::Command,
                member: member.into(),
                args: vec![],
            };
            failed(&launch, &mailboxes, "exit 3", SystemTime::now()).unwrap();
        };

        failing("own-1");
        assert_eq!(untold_failure(&mailboxes, "shepherd").unwrap(), None);
        let marks = mailboxes.marks();
        marks.remove("", failure_mark(Sender::Command)).unwrap();
        failing("shepherd");
        assert!(untold_failure(&mailboxes, "shepherd").unwrap().is_some());
    }

    #[test]
    fn a_broken_table_is_an_error_even_when_disabled() {
        assert!(error("[notify]\nenabled = false\nkinds = ['nope']\n").contains("nope"));
    }
}
