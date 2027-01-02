//! The `request` events the host loop runs, and the `request.done` it answers each with (D277).

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};

use crate::authority::{Authority, EmbeddedAuthority};
use crate::broker::{self, LiveSession, SpawnWaiter};
use crate::config::Share;
use crate::feed::{CheckedBy, ForLead, Reserved};
use crate::grants::{Asks, Grants};
use crate::herd::Paths;
use crate::herd_log::{Appended, Event, Follow, Followed, HerdLog, LogError};
use crate::herdr::Herdr;
use crate::keeper::Roster;
use crate::ledger::{AgentRecord, MixedRuns, Outcome, Process};
use crate::lock::Lock;
use crate::notify::{self, Waiting, without_secrets};
use crate::pause;
use crate::private_names::{self, Answer};
use crate::process::Procs;
use crate::report::{Entry, Mailboxes};
use crate::requester::{Asker, Requester};
use crate::serve::{Person, Role, Trust};
use crate::share::Sharing;
use crate::shepherd_mail::{self, State};

/// The exit code of a request refused without running anything.
pub const REFUSED: i32 = 2;

/// What the host loop runs requests with: this machine's own stores, herdr and credentials.
pub struct Desk<'a> {
    pub authority: EmbeddedAuthority,
    pub paths: &'a Paths,
    pub herdr: &'a (dyn Herdr + Sync),
    pub procs: &'a (dyn Procs + Sync),
    pub process: Process,
    pub claude_dir: Option<PathBuf>,
    pub live: LiveSession,
    pub backgrounded: crate::broker::Backgrounded,
    pub spawn_waiter: SpawnWaiter,
    pub prs: &'a (dyn crate::github::PullRequests + Sync),
    pub lfs: &'a (dyn crate::lfs_lock::LockServers + Sync),
    pub people: People,
    pub notify: Notify,
}

/// Sends what `config.toml`, the path given, asks for of each event, marking it sent in the mailboxes.
pub type Notify = fn(&[Waiting], &Path, &dyn Mailboxes);

/// Who a request's `actor` can name.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum People {
    /// The people in this host's `authority/devices.json`, as `serve` keeps them.
    Local,
    /// A remote authority's. A request runs in the role stamped on its `actor`,
    /// under the name its people list gives the sender, or this host's when it
    /// names no one (D496).
    Remote,
}

/// A request a client may send, as `docs/protocol.md` ("Requests") gives its body.
#[derive(Debug, Clone, PartialEq)]
pub enum Request {
    Tell {
        member: String,
        text: String,
    },
    Feed {
        dry_run: bool,
        ready_timeout: u64,
    },
    Pause {
        reason: Option<String>,
    },
    Resume,
    MarkRead,
    HerdGet {
        key: String,
    },
    MemberSet {
        member: String,
        record: Box<AgentRecord>,
    },
    MemberRemoved {
        member: String,
    },
    MailboxAppend {
        member: String,
        index: usize,
        entry: Entry,
    },
    MarkSet {
        member: String,
        mark: String,
        text: String,
    },
    MarkRemoved {
        member: String,
        mark: String,
    },
    HandoffWritten {
        member: String,
        written_at: String,
    },
    HandoffSetAside {
        member: String,
    },
    PaneState {
        member: String,
        state: String,
        /// The session in the pane, when it isn't the one the ledger records.
        session: Option<String>,
    },
    Add {
        template: String,
        params: Vec<String>,
        dry_run: bool,
        ready_timeout: u64,
    },
    Retire {
        member: String,
        close: bool,
        force: bool,
        /// The lead whose broker sent it, held here to the checks its own broker makes.
        lead: Option<String>,
    },
    Release {
        member: String,
        keep_branch: bool,
        drop_branch: bool,
        lead: Option<String>,
    },
    Restart {
        member: String,
        force: bool,
        resume_only: bool,
        lead: Option<String>,
    },
    Note {
        member: String,
        /// The `created` of the run it is for; `None` from a loopherd that sends none.
        created: Option<String>,
        text: String,
    },
    Reap {
        member: String,
        /// As a `Note`'s.
        created: Option<String>,
        outcome: Outcome,
        /// The feed that sent it started a worker, which this host may not have read of yet.
        spawned: bool,
    },
    Reserve {
        member: String,
        card: String,
    },
    ShepherdTell {
        text: String,
        about: Option<String>,
    },
    ShepherdWithdraw {
        message: u64,
    },
    ShepherdClaim {
        message: u64,
        /// The shepherd the claiming watch runs as.
        shepherd: String,
    },
    ShepherdReply {
        message: u64,
        /// The shepherd replying.
        shepherd: String,
        text: String,
    },
}

/// The verbs of the messages between the phone page and a shepherd (D409), whose answers are news only to their sender.
pub const SHEPHERD_VERBS: [&str; 4] = [
    "shepherd_tell",
    "shepherd_withdraw",
    "shepherd_claim",
    "shepherd_reply",
];

/// The verb that reads a value of the herd's file, whose answer is news only to its sender.
pub const HERD_GET: &str = "herd_get";

/// The verbs a member's host sends to write that member's stores here.
pub const HOST_VERBS: [&str; 8] = [
    "member_set",
    "member_removed",
    "mailbox_append",
    "mark_set",
    "mark_removed",
    "handoff_written",
    "handoff_set_aside",
    "pane_state",
];

impl Request {
    pub fn verb(&self) -> &'static str {
        match self {
            Request::Tell { .. } => "tell",
            Request::Feed { .. } => "feed",
            Request::Pause { .. } => "pause",
            Request::Resume => "resume",
            Request::MarkRead => "mark_read",
            Request::HerdGet { .. } => HERD_GET,
            Request::MemberSet { .. } => "member_set",
            Request::MemberRemoved { .. } => "member_removed",
            Request::MailboxAppend { .. } => "mailbox_append",
            Request::MarkSet { .. } => "mark_set",
            Request::MarkRemoved { .. } => "mark_removed",
            Request::HandoffWritten { .. } => "handoff_written",
            Request::HandoffSetAside { .. } => "handoff_set_aside",
            Request::PaneState { .. } => "pane_state",
            Request::Add { .. } => "add",
            Request::Retire { .. } => "retire",
            Request::Release { .. } => "release",
            Request::Restart { .. } => "restart",
            Request::Note { .. } => "note",
            Request::Reap { .. } => "reap",
            Request::Reserve { .. } => "reserve",
            Request::ShepherdTell { .. } => "shepherd_tell",
            Request::ShepherdWithdraw { .. } => "shepherd_withdraw",
            Request::ShepherdClaim { .. } => "shepherd_claim",
            Request::ShepherdReply { .. } => "shepherd_reply",
        }
    }

    /// Whether this request's answer may quote what another program printed.
    /// The others' answers are loopherd's own lines, which clients read names
    /// from, or a value of the herd file, which the herd's log already holds.
    fn may_quote_a_command(&self) -> bool {
        !matches!(
            self,
            Request::HerdGet { .. }
                | Request::Reserve { .. }
                | Request::ShepherdTell { .. }
                | Request::ShepherdWithdraw { .. }
                | Request::ShepherdClaim { .. }
                | Request::ShepherdReply { .. }
        )
    }

    /// The member a host verb writes; `None` for the other verbs.
    fn host_member(&self) -> Option<&str> {
        match self {
            Request::MemberSet { member, .. }
            | Request::MemberRemoved { member }
            | Request::MailboxAppend { member, .. }
            | Request::MarkSet { member, .. }
            | Request::MarkRemoved { member, .. }
            | Request::HandoffWritten { member, .. }
            | Request::HandoffSetAside { member }
            | Request::PaneState { member, .. } => Some(member),
            Request::Tell { .. }
            | Request::Feed { .. }
            | Request::Pause { .. }
            | Request::Resume
            | Request::MarkRead
            | Request::HerdGet { .. }
            | Request::Add { .. }
            | Request::Retire { .. }
            | Request::Release { .. }
            | Request::Restart { .. }
            | Request::Note { .. }
            | Request::Reap { .. }
            | Request::Reserve { .. }
            | Request::ShepherdTell { .. }
            | Request::ShepherdWithdraw { .. }
            | Request::ShepherdClaim { .. }
            | Request::ShepherdReply { .. } => None,
        }
    }

    /// What its sender typed that an answer may repeat: a private name in it
    /// stays there, as cutting it would tell the sender that it is one. Only
    /// what the verb reads, so a request can't list words to try.
    fn typed(&self) -> Vec<&str> {
        match self {
            Request::Add {
                template, params, ..
            } => [template].into_iter().chain(params).map(|s| &**s).collect(),
            Request::Tell { member, text } | Request::Note { member, text, .. } => {
                vec![member, text]
            }
            Request::HerdGet { key } => vec![key],
            Request::MemberSet { member, record } => [member.as_str(), &record.name]
                .into_iter()
                .chain(record.host.as_deref())
                .collect(),
            Request::MarkSet { member, mark, .. } | Request::MarkRemoved { member, mark } => {
                vec![member, mark]
            }
            Request::Reserve { member, card } => vec![member, card],
            Request::ShepherdClaim { shepherd, .. } | Request::ShepherdReply { shepherd, .. } => {
                vec![shepherd]
            }
            Request::Retire { member, .. }
            | Request::Release { member, .. }
            | Request::Restart { member, .. }
            | Request::Reap { member, .. }
            | Request::MemberRemoved { member }
            | Request::MailboxAppend { member, .. }
            | Request::HandoffWritten { member, .. }
            | Request::HandoffSetAside { member }
            | Request::PaneState { member, .. } => vec![member],
            // A pause's reason is published once it holds, and no answer repeats
            // what the shepherd is told.
            Request::Feed { .. }
            | Request::Pause { .. }
            | Request::Resume
            | Request::MarkRead
            | Request::ShepherdTell { .. }
            | Request::ShepherdWithdraw { .. } => vec![],
        }
    }

    pub fn body(&self) -> Value {
        fn set_lead(body: &mut Value, lead: &Option<String>) {
            if let Some(lead) = lead {
                body["lead"] = json!(lead);
            }
        }
        let mut body = json!({"kind": "request", "verb": self.verb()});
        match self {
            Request::Tell { member, text } => {
                body["member"] = json!(member);
                body["text"] = json!(text);
            }
            Request::Feed {
                dry_run,
                ready_timeout,
            } => {
                body["dry_run"] = json!(dry_run);
                body["ready_timeout"] = json!(ready_timeout);
            }
            Request::Pause { reason } => body["reason"] = json!(reason),
            Request::Resume | Request::MarkRead => {}
            Request::HerdGet { key } => body["key"] = json!(key),
            Request::MemberSet { record, .. } => body["record"] = json!(record),
            Request::MemberRemoved { .. } | Request::HandoffSetAside { .. } => {}
            Request::MailboxAppend { index, entry, .. } => {
                body["index"] = json!(index);
                body["entry"] = json!(entry);
            }
            Request::MarkSet { mark, text, .. } => {
                body["mark"] = json!(mark);
                body["text"] = json!(text);
            }
            Request::MarkRemoved { mark, .. } => body["mark"] = json!(mark),
            Request::HandoffWritten { written_at, .. } => body["written_at"] = json!(written_at),
            Request::PaneState { state, session, .. } => {
                body["state"] = json!(state);
                if let Some(session) = session {
                    body["session"] = json!(session);
                }
            }
            Request::Add {
                template,
                params,
                dry_run,
                ready_timeout,
            } => {
                body["template"] = json!(template);
                body["params"] = json!(params);
                body["dry_run"] = json!(dry_run);
                body["ready_timeout"] = json!(ready_timeout);
            }
            Request::Retire {
                member,
                close,
                force,
                lead,
            } => {
                body["member"] = json!(member);
                body["close"] = json!(close);
                body["force"] = json!(force);
                set_lead(&mut body, lead);
            }
            Request::Release {
                member,
                keep_branch,
                drop_branch,
                lead,
            } => {
                body["member"] = json!(member);
                body["keep_branch"] = json!(keep_branch);
                body["drop_branch"] = json!(drop_branch);
                set_lead(&mut body, lead);
            }
            Request::Restart {
                member,
                force,
                resume_only,
                lead,
            } => {
                body["member"] = json!(member);
                body["force"] = json!(force);
                if *resume_only {
                    body["resume_only"] = json!(true);
                }
                set_lead(&mut body, lead);
            }
            Request::Note {
                member,
                created,
                text,
            } => {
                body["member"] = json!(member);
                if let Some(created) = created {
                    body["created"] = json!(created);
                }
                body["text"] = json!(text);
            }
            Request::Reap {
                member,
                created,
                outcome,
                spawned,
            } => {
                body["member"] = json!(member);
                if *spawned {
                    body["spawned"] = json!(true);
                }
                if let Some(created) = created {
                    body["created"] = json!(created);
                }
                body["outcome"] = json!(outcome);
            }
            Request::Reserve { member, card } => {
                body["member"] = json!(member);
                body["card"] = json!(card);
            }
            Request::ShepherdTell { text, about } => {
                body["text"] = json!(text);
                if let Some(about) = about {
                    body["about"] = json!(about);
                }
            }
            Request::ShepherdWithdraw { message } => body["seq"] = json!(message),
            Request::ShepherdClaim { message, shepherd } => {
                body["seq"] = json!(message);
                body["shepherd"] = json!(shepherd);
            }
            Request::ShepherdReply {
                message,
                shepherd,
                text,
            } => {
                body["seq"] = json!(message);
                body["shepherd"] = json!(shepherd);
                body["text"] = json!(text);
            }
        }
        if let Some(member) = self.host_member() {
            body["member"] = json!(member);
        }
        body
    }

    /// The request `body` holds, or why it can't be run.
    pub fn parse(body: &Value) -> Result<Request, String> {
        fn needed<T: serde::de::DeserializeOwned>(
            body: &Value,
            key: &str,
            what: &str,
        ) -> Result<T, String> {
            T::deserialize(&body[key])
                .map_err(|_| format!("refused: a {} request needs {key}, {what}", body["verb"]))
        }
        fn parsed<T: serde::de::DeserializeOwned>(body: &Value, key: &str) -> Result<T, String> {
            T::deserialize(&body[key])
                .map_err(|e| format!("refused: a {} request's {key}: {e}", body["verb"]))
        }
        let text = |key: &str| needed::<String>(body, key, "a string");
        let flag = |key: &str| needed::<bool>(body, key, "true or false");
        let number = |key: &str| needed::<u64>(body, key, "a whole number");
        let lead = || needed::<Option<String>>(body, "lead", "a lead's name, when one sent it");
        let ready_timeout = || match number("ready_timeout")? {
            secs if secs <= broker::MAX_READY_TIMEOUT_SECS => Ok(secs),
            secs => Err(format!(
                "refused: a {} request's ready_timeout of {secs}s is over the {}s a request may ask for",
                body["verb"],
                broker::MAX_READY_TIMEOUT_SECS
            )),
        };
        needed::<Option<String>>(body, "host", "a host label, when it has one")?;
        match body["verb"].as_str() {
            Some("tell") => Ok(Request::Tell {
                member: text("member")?,
                text: text("text")?,
            }),
            Some("feed") => Ok(Request::Feed {
                dry_run: flag("dry_run")?,
                ready_timeout: ready_timeout()?,
            }),
            Some("pause") => Ok(Request::Pause {
                reason: needed(body, "reason", "a string or null")?,
            }),
            Some("resume") => Ok(Request::Resume),
            Some("mark_read") => Ok(Request::MarkRead),
            Some(HERD_GET) => Ok(Request::HerdGet { key: text("key")? }),
            Some("member_set") => Ok(Request::MemberSet {
                member: text("member")?,
                record: parsed(body, "record")?,
            }),
            Some("member_removed") => Ok(Request::MemberRemoved {
                member: text("member")?,
            }),
            Some("mailbox_append") => Ok(Request::MailboxAppend {
                member: text("member")?,
                index: number("index")? as usize,
                entry: parsed(body, "entry")?,
            }),
            Some("mark_set") => Ok(Request::MarkSet {
                member: text("member")?,
                mark: text("mark")?,
                text: text("text")?,
            }),
            Some("mark_removed") => Ok(Request::MarkRemoved {
                member: text("member")?,
                mark: text("mark")?,
            }),
            Some("handoff_written") => Ok(Request::HandoffWritten {
                member: text("member")?,
                written_at: text("written_at")?,
            }),
            Some("handoff_set_aside") => Ok(Request::HandoffSetAside {
                member: text("member")?,
            }),
            Some("pane_state") => Ok(Request::PaneState {
                member: text("member")?,
                state: text("state")?,
                session: needed(body, "session", "a string, when it has one")?,
            }),
            Some("add") => Ok(Request::Add {
                template: text("template")?,
                params: needed(body, "params", "a list of strings")?,
                dry_run: flag("dry_run")?,
                ready_timeout: ready_timeout()?,
            }),
            Some("retire") => Ok(Request::Retire {
                member: text("member")?,
                close: flag("close")?,
                force: flag("force")?,
                lead: lead()?,
            }),
            Some("release") => Ok(Request::Release {
                member: text("member")?,
                keep_branch: flag("keep_branch")?,
                drop_branch: flag("drop_branch")?,
                lead: lead()?,
            }),
            Some("restart") => Ok(Request::Restart {
                member: text("member")?,
                force: flag("force")?,
                resume_only: needed::<Option<bool>>(body, "resume_only", "true or false")?
                    .unwrap_or(false),
                lead: lead()?,
            }),
            Some("note") => Ok(Request::Note {
                member: text("member")?,
                created: needed(body, "created", "a string")?,
                text: text("text")?,
            }),
            Some("reap") => Ok(Request::Reap {
                member: text("member")?,
                created: needed(body, "created", "a string")?,
                outcome: match body["outcome"].as_str() {
                    Some("merged") => Outcome::Merged,
                    Some("closed") => Outcome::Closed,
                    _ => {
                        return Err(format!(
                            "refused: a reap request's outcome is merged or closed, not {}",
                            body["outcome"]
                        ));
                    }
                },
                spawned: needed::<Option<bool>>(body, "spawned", "true or false")?.unwrap_or(false),
            }),
            Some("reserve") => Ok(Request::Reserve {
                member: text("member")?,
                card: text("card")?,
            }),
            Some("shepherd_tell") => Ok(Request::ShepherdTell {
                text: shepherd_mail::checked_text("a message to the shepherd", &text("text")?)?,
                about: match &body["about"] {
                    Value::Null => None,
                    Value::String(herd) => Some(herd.clone()),
                    _ => return Err("refused: a shepherd_tell request's about is a herd".into()),
                },
            }),
            Some("shepherd_withdraw") => Ok(Request::ShepherdWithdraw {
                message: number("seq")?,
            }),
            Some("shepherd_claim") => Ok(Request::ShepherdClaim {
                message: number("seq")?,
                shepherd: text("shepherd")?,
            }),
            Some("shepherd_reply") => Ok(Request::ShepherdReply {
                message: number("seq")?,
                shepherd: text("shepherd")?,
                text: shepherd_mail::checked_text("a shepherd's reply", &text("text")?)?,
            }),
            _ => Err(format!(
                "refused: the host runs only tell, feed, pause, resume, mark_read, herd_get, reserve, {}, the member verbs \
                 {} and the host verbs {}, not {}",
                SHEPHERD_VERBS.join(", "),
                MEMBER_VERBS.join(", "),
                HOST_VERBS.join(", "),
                body["verb"]
            )),
        }
    }
}

/// How a request ended, as its `request.done` carries it.
#[derive(Debug, Clone, PartialEq)]
pub struct Done {
    pub code: i32,
    pub message: String,
    /// The authority refused the request at once, as its host wasn't connected, so nothing ran.
    pub unreached: bool,
}

impl Done {
    fn told_by(answer: &Event) -> Done {
        Done {
            code: answer.body["code"].as_i64().unwrap_or(1) as i32,
            message: answer.body["message"].as_str().unwrap_or_default().into(),
            unreached: false,
        }
    }

    /// The answer to a request the authority refused with `refusal`, as its host isn't connected.
    fn unreached(refusal: &LogError) -> Done {
        Done {
            code: REFUSED,
            message: format!("refused: {refusal}"),
            unreached: true,
        }
    }

    /// The answer to a request refused as `host` isn't connected.
    pub fn not_connected(host: &str) -> Done {
        Done::unreached(&LogError::HostNotConnected(host.into()))
    }
}

/// Who writes a host's events, as their write IDs show: `serve`, which is
/// the authority, or a device publishing its herds to a remote authority.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Writer {
    Authority,
    Device(String),
}

impl Writer {
    /// The write ID of this writer's event `name`, such as `sync-4` or `done-12`.
    pub fn id(&self, name: &str) -> String {
        match self {
            Writer::Authority => format!("authority:{name}"),
            Writer::Device(device) => format!("{device}-{name}"),
        }
    }

    /// Whether `write_id` is one this writer puts a herd's `kind` of state
    /// under: its mirror's `adopt-<n>` and `sync-<n>` for any kind, or its
    /// runner's `pane-<seq>` for `pane.state` and `handoff-<seq>` for
    /// `handoff.` kinds, for a member on another machine.
    pub fn writes_state_as(&self, write_id: &str, kind: &str) -> bool {
        if let Some(prefix) = publisher(write_id) {
            return prefix == self.id("");
        }
        let numbered = write_id.trim_end_matches(|c: char| c.is_ascii_digit());
        numbered.len() < write_id.len()
            && [
                ("pane-", kind == "pane.state"),
                ("handoff-", kind.starts_with("handoff.")),
            ]
            .iter()
            .any(|(name, allowed)| *allowed && self.id(name) == numbered)
    }

    /// Why this writer may not write an event of `kind` as `write_id`, if the
    /// ID ends as a publisher's: a herd's publisher is read from write IDs
    /// alone, so only its own state events go under one (D505).
    pub fn refused_as_publisher(&self, write_id: &str, kind: &str) -> Option<&'static str> {
        let own_state =
            || crate::herd_state::is_published(kind) && self.writes_state_as(write_id, kind);
        (publisher(write_id).is_some() && !own_state()).then_some(
            "only a herd's state is written as adopt-<n> or sync-<n>, under its publisher's own name",
        )
    }

    /// The writer that published the event written as `write_id`, `None` for any other event.
    pub fn publishing(write_id: &str) -> Option<Writer> {
        let prefix = publisher(write_id)?;
        match prefix.strip_suffix('-') {
            Some(device) => Some(Writer::Device(device.into())),
            None => (prefix == "authority:").then_some(Writer::Authority),
        }
    }
}

/// The writer's prefix of `write_id` when it names a published event, `<prefix>adopt-<n>` or `<prefix>sync-<n>`.
fn publisher(write_id: &str) -> Option<&str> {
    let numbered = write_id.trim_end_matches(|c: char| c.is_ascii_digit());
    if numbered.len() == write_id.len() {
        return None;
    }
    numbered
        .strip_suffix("adopt-")
        .or_else(|| numbered.strip_suffix("sync-"))
}

/// Whether `write_id` names an event of a herd's first publish, `<prefix>adopt-<n>`.
pub fn adopts(write_id: &str) -> bool {
    let numbered = write_id.trim_end_matches(|c: char| c.is_ascii_digit());
    numbered.len() < write_id.len() && numbered.ends_with("adopt-")
}

/// The verbs that start or end a member, an owner's alone.
const MEMBER_VERBS: [&str; 6] = ["add", "retire", "release", "restart", "note", "reap"];

/// The verbs a joined machine runs when addressed; the rest are the herd's host's.
pub(super) const MEMBER_HOST_VERBS: [&str; 7] = [
    "tell", "add", "retire", "release", "restart", "note", "reap",
];

/// Finds the requests with no `request.done` yet of each herd defined here
/// or no other writer publishes, and runs each once, in `seq` order.
pub struct Requests {
    writer: Writer,
    /// Runs the requests addressed to no host too, as the herd's host does; a joined machine runs only its own.
    unaddressed: bool,
    /// This machine's label, the one requests are addressed to, as first read: it never changes mid-run.
    label: Option<Option<String>>,
    publishers: LastPublishers,
    /// Where each herd's place is kept between runs, `<herd>.json`; `None` rereads every log from its start.
    store: Option<PathBuf>,
    /// Once set, no request is started; the one running finishes and is answered.
    stop: Arc<AtomicBool>,
    read: BTreeMap<String, u64>,
    /// Who published each herd up to `read`, whose answers count beside this writer's own.
    published: BTreeMap<String, History>,
    waiting: BTreeMap<String, BTreeMap<u64, Asked>>,
    /// Requests run whose `request.done` couldn't be appended yet, so they are never run again.
    unsent: BTreeMap<String, BTreeMap<u64, Value>>,
    /// The event a request logs, until it lands: its answer in `unsent` goes after it.
    unlogged: BTreeMap<String, BTreeMap<u64, Unlogged>>,
    /// Which herds this machine follows; a request in any other's log is
    /// refused (D508), and no answer names a private one. `None` on the
    /// herds' own host.
    followed: Option<crate::joined::Place>,
    /// The herds this machine shares, the only ones whose requests run; `None` runs every one's.
    sharing: Option<Sharing>,
    /// What `[shared]` held for each herd as of `read`.
    shared: BTreeMap<String, Share>,
    /// The herds whose reservations, as of `read`, [`Grants`] holds as their logs do.
    settled: BTreeSet<String>,
    /// How far each private herd's log on a `serve` machine was passed over,
    /// since no request from before it is shared runs; `None` until read.
    passed_over: Option<BTreeMap<String, u64>>,
    /// Whether `passed_over` holds what its file doesn't, a write having failed.
    passed_over_unsaved: bool,
}

/// An event to log, kept as first made so sending it again repeats nothing.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Unlogged {
    write_id: String,
    body: Value,
}

/// A request waiting to run, and the answers to it that don't count so far:
/// one does once its writer publishes the herd.
struct Asked {
    body: Value,
    answers: Vec<Event>,
}

/// A herd's place in its log as [`Requests::new`] keeps it: every request
/// up to `cursor` is answered or in `unsent`.
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Place {
    cursor: u64,
    /// Who published the herd as of `cursor`; `None` in a joined machine's
    /// place, which needs none, and in one an earlier loopherd kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    publisher: Option<Writer>,
    unsent: BTreeMap<u64, Value>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    unlogged: BTreeMap<u64, Unlogged>,
    /// What `[shared]` held for the herd, whose earlier requests never run;
    /// `None` in a place kept before herds were shared one by one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    shared: Option<Share>,
}

/// Has the requests runner that keeps its places in `store` skip what `herd`'s
/// log holds now, written while the herd wasn't shared, once it is as `share`.
pub(crate) fn start_from_now(
    store: &Path,
    log: &dyn HerdLog,
    herd: &str,
    share: Share,
) -> Result<()> {
    let place = Place::from_now(log, herd, share)?;
    let path = store.join(format!("{herd}.json"));
    crate::joined::write_replacing(&path, &serde_json::to_string(&place)?)
}

/// Forgets the place kept in `store` for `herd`, which isn't shared after all.
pub(crate) fn forget_place(store: &Path, herd: &str) -> Result<()> {
    let path = store.join(format!("{herd}.json"));
    match std::fs::remove_file(&path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

impl Place {
    /// The end of `herd`'s log, for a herd just shared as `share`.
    fn from_now(log: &dyn HerdLog, herd: &str, share: Share) -> Result<Place> {
        let cursor = match log.snapshot(herd) {
            Ok(snapshot) => snapshot.cursor,
            Err(LogError::UnknownHerd(_)) => 0,
            Err(e) => return Err(anyhow!(e)),
        };
        Ok(Place {
            cursor,
            shared: Some(share),
            ..Place::default()
        })
    }
}

impl Requests {
    /// Answers as `writer`. Kept under `store`, each herd's place survives a
    /// restart, which then neither skips nor repeats a request.
    pub(crate) fn new(writer: Writer, store: Option<PathBuf>) -> Self {
        Requests {
            writer,
            unaddressed: true,
            label: None,
            publishers: LastPublishers::default(),
            store,
            stop: Arc::default(),
            read: BTreeMap::new(),
            published: BTreeMap::new(),
            waiting: BTreeMap::new(),
            unsent: BTreeMap::new(),
            unlogged: BTreeMap::new(),
            followed: None,
            sharing: None,
            shared: BTreeMap::new(),
            settled: BTreeSet::new(),
            passed_over: None,
            passed_over_unsaved: false,
        }
    }

    /// Runs only the requests written to the herds of `sharing` since each was shared.
    pub(super) fn sharing(self, sharing: Option<Sharing>) -> Self {
        Requests { sharing, ..self }
    }

    /// Whether `herd`'s requests still run and get answers here, by
    /// `config.toml` read again; the publisher says why when it can't be read.
    fn answers_for(&self, herd: &str) -> bool {
        match &self.sharing {
            Some(sharing) => {
                let shares = sharing.now().unwrap_or_default();
                match shares.get(herd) {
                    Some(share) => Some(share) == self.shared.get(herd),
                    None => sharing.outlived(herd),
                }
            }
            None => true,
        }
    }

    /// Refuses the requests in the logs of herds `place` doesn't follow.
    pub(super) fn follow(&mut self, place: crate::joined::Place) {
        self.followed = Some(place);
    }

    /// Answers as `writer` only the requests addressed to this machine's
    /// label, in every herd: a joined machine's, for its own members.
    pub(super) fn addressed(writer: Writer, store: Option<PathBuf>) -> Self {
        let label = match &writer {
            Writer::Device(device) => Some(Some(device.clone())),
            Writer::Authority => None,
        };
        Requests {
            unaddressed: false,
            label,
            ..Requests::new(writer, store)
        }
    }

    /// Stops starting requests once `stop` is set, so a stop never cuts one short.
    pub fn stopping(self, stop: Arc<AtomicBool>) -> Self {
        Requests { stop, ..self }
    }

    /// Runs what is waiting; returns each herd that failed, and why.
    pub fn pass(&mut self, log: &dyn HerdLog, desk: &Desk) -> Vec<String> {
        if let Some(sharing) = self.sharing.clone() {
            return self.pass_shared(log, desk, &sharing);
        }
        let herds = match log.herds() {
            Ok(herds) => herds,
            Err(e) => return vec![format!("the logs: {e}")],
        };
        let mut failed = vec![];
        let defined = desk.authority.herds().names().unwrap_or_else(|e| {
            failed.push(format!("the herd definitions: {e:#}"));
            vec![]
        });
        if self.unaddressed {
            defined.iter().for_each(|herd| self.publishers.forget(herd));
        }
        let stop = self.stop.clone();
        for herd in herds.iter().take_while(|_| !stop.load(Ordering::SeqCst)) {
            let place = self.followed.as_ref();
            // Its requests, and its place, are the publishing loop's.
            if place.is_some_and(|place| place.may_publish(herd)) {
                self.forget(herd);
                continue;
            }
            if place.is_some_and(|place| place.is_own(herd)) {
                let listed = || {
                    let (held, mut shares) = crate::share::listed_now(desk.paths)?;
                    Ok((Some(held), shares.remove(herd)))
                };
                if let Err(e) = self.unshared(herd, None, &listed) {
                    failed.push(format!("{herd}: {e:#}"));
                }
                // The log of a herd this machine shared before gets no answer.
                match self.published_here(log, herd) {
                    Ok(true) => continue,
                    Ok(false) => {}
                    Err(e) => {
                        failed.push(format!("{herd}: {e}"));
                        continue;
                    }
                }
            }
            let theirs = match self.unaddressed && !defined.contains(herd) {
                true => self.publishers.others(&self.writer, log, herd),
                false => Ok(false),
            };
            let theirs = theirs.map_err(|e| anyhow!(e));
            let ran = theirs.and_then(|theirs| match theirs {
                true => self.send_left(log, desk, herd),
                false => self.herd(log, desk, herd),
            });
            match ran {
                Ok(dropped) => failed.extend(dropped.iter().map(|e| format!("{herd}: {e}"))),
                Err(e) => failed.push(format!("{herd}: {e:#}")),
            }
        }
        failed
    }

    /// Whether this machine was the last to publish `herd`.
    fn published_here(&self, log: &dyn HerdLog, herd: &str) -> Result<bool, LogError> {
        let known = self.publishers.known_own(&self.writer, herd);
        Ok(known || !self.publishers.others(&self.writer, log, herd)?)
    }

    /// As [`Requests::pass`], for the herds of `sharing` alone. The log of any
    /// other herd gets nothing, not even an answer to what waited in it.
    fn pass_shared(&mut self, log: &dyn HerdLog, desk: &Desk, sharing: &Sharing) -> Vec<String> {
        let serves = sharing.serving.is_some();
        // Taken before `[shared]` is read, so nothing sent once a herd is shared counts.
        let mut ends = match serves.then(|| self.ends_unshared(log, desk)).transpose() {
            Ok(ends) => ends.unwrap_or_default(),
            Err(e) => return vec![format!("the logs: {e:#}")],
        };
        // The publisher says why `[shared]` can't be told.
        let Ok(shares) = sharing.now() else {
            return vec![];
        };
        let defined = match desk.authority.herds().names() {
            Ok(names) => names,
            Err(e) => return vec![format!("the herd definitions: {e:#}")],
        };
        let mut failed = vec![];
        let grants = Grants::new(&sharing.state, &sharing.url);
        let listed = match log.herds() {
            Ok(herds) => herds,
            Err(e) => return vec![format!("the logs: {e}")],
        };
        for herd in defined
            .iter()
            .filter(|h| serves && !shares.contains_key(*h))
        {
            if self.shared.contains_key(herd) && listed.contains(herd) {
                match log.snapshot(herd) {
                    Ok(snapshot) => drop(ends.insert(herd.clone(), snapshot.cursor)),
                    Err(e) => failed.push(format!("{herd}: {e}")),
                }
            }
            // No command keeps a place for this machine's own `serve`.
            if let Err(e) = self.unshared(herd, None, &|| Ok((None, None))) {
                failed.push(format!("{herd}: {e:#}"));
            }
        }
        let private = (ends.into_iter()).filter(|(herd, _)| !shares.contains_key(herd));
        if let Err(e) = self.pass_over(&sharing.state, private.collect()) {
            failed.push(format!(
                "keep how far private herds' logs were passed over: {e:#}"
            ));
        }
        let place = sharing.place();
        for herd in defined.iter().filter(|_| !serves) {
            let share = shares.get(herd);
            // While it isn't shared from here, another machine may publish it.
            if share.is_none()
                && let Err(e) = grants.doubt(herd)
            {
                failed.push(format!("{herd}: {e:#}"));
            }
            // A followed herd of that name is used instead, and the place kept
            // for it is the members' runner's.
            if share.is_none() && place.follows(herd) {
                self.forget(herd);
                continue;
            }
            let listed = || {
                let held = sharing.publishing()?;
                Ok((Some(held), sharing.now()?.remove(herd)))
            };
            if (share.is_none() || share != self.shared.get(herd))
                && let Err(e) = self.unshared(herd, share, &listed)
            {
                failed.push(format!("{herd}: {e:#}"));
            }
        }
        // A name a followed herd's member had here isn't given to one of a shared
        // herd's. This machine's own `serve` follows nobody's.
        let joined = (!serves).then(|| desk.on(desk.authority.joined_at(&place), desk.paths));
        let desk = joined.as_ref().unwrap_or(desk);
        self.followed = Some(place);
        let stop = self.stop.clone();
        let here = |herd: &&String| serves || defined.contains(herd);
        let shared = listed.iter().filter(here);
        for herd in shared.take_while(|_| !stop.load(Ordering::SeqCst)) {
            match shares.get(herd) {
                Some(share) => drop(self.shared.insert(herd.clone(), *share)),
                // One gone here still gets its answers, from this machine's own `serve` alone.
                None if !defined.contains(herd) => {}
                None => continue,
            }
            // An earlier herd's request may have run long enough for the table to change.
            if !self.answers_for(herd) {
                self.shared.remove(herd);
                continue;
            }
            let ran = match self.publishers.others(&self.writer, log, herd) {
                Ok(false) => self.herd(log, desk, herd),
                // Whoever publishes it answers, until this machine takes it over.
                Ok(true) if !defined.contains(herd) => self.send_left(log, desk, herd),
                Ok(true) => {
                    self.publishers.forget(herd);
                    let doubted = grants.doubt(herd);
                    doubted.and_then(|()| self.send_left(log, desk, herd))
                }
                Err(e) => Err(anyhow!(e)),
            };
            match ran {
                Ok(dropped) => failed.extend(dropped.iter().map(|e| format!("{herd}: {e}"))),
                Err(e) => failed.push(format!("{herd}: {e:#}")),
            }
        }
        failed
    }

    /// How far the log of each herd defined here goes that wasn't shared at the last pass.
    fn ends_unshared(&self, log: &dyn HerdLog, desk: &Desk) -> Result<BTreeMap<String, u64>> {
        let defined = desk.authority.herds().names()?;
        let mut ends = BTreeMap::new();
        for herd in log.herds().map_err(|e| anyhow!(e))? {
            if defined.contains(&herd) && !self.shared.contains_key(&herd) {
                let end = log.snapshot(&herd).map_err(|e| anyhow!(e))?.cursor;
                ends.insert(herd, end);
            }
        }
        Ok(ends)
    }

    fn passed_over_file(state: &Path) -> PathBuf {
        state.join("authority").join("passed-over.json")
    }

    /// What was passed over as of the last stop, or since.
    fn passed_over(&mut self, state: &Path) -> Result<&mut BTreeMap<String, u64>> {
        if self.passed_over.is_none() {
            let file = Requests::passed_over_file(state);
            let kept = match std::fs::read_to_string(&file) {
                Ok(text) => serde_json::from_str(&text)
                    .with_context(|| format!("read {}", file.display()))?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
                Err(e) => return Err(e).with_context(|| format!("read {}", file.display())),
            };
            self.passed_over = Some(kept);
        }
        Ok(self.passed_over.get_or_insert_default())
    }

    /// Takes every request up to each of `ends`, in a private herd's log, as
    /// not this machine's to run, now and after a restart. A failed write
    /// still counts in this process, and the next pass tries it again.
    fn pass_over(&mut self, state: &Path, ends: BTreeMap<String, u64>) -> Result<()> {
        let kept = self.passed_over(state)?;
        let news = ends.iter().any(|(herd, end)| kept.get(herd) != Some(end));
        kept.extend(ends);
        let text = serde_json::to_string(kept)?;
        if !news && !self.passed_over_unsaved {
            return Ok(());
        }
        self.passed_over_unsaved = true;
        crate::joined::write_replacing(&Requests::passed_over_file(state), &text)?;
        self.passed_over_unsaved = false;
        Ok(())
    }

    /// Where the requests of `herd`, published by this machine's own `serve`,
    /// begin: after what was passed over while it was private, and where the
    /// authority took the name over from a device that published it before.
    fn served_from(&mut self, state: &Path, log: &dyn HerdLog, herd: &str) -> Result<u64> {
        let passed = self.passed_over(state)?.get(herd).copied().unwrap_or(0);
        let events = match log.read_after(herd, 0) {
            Err(LogError::CursorCompacted { compacted, .. }) => log.read_after(herd, compacted),
            read => read,
        };
        let events = events.map_err(|e| anyhow!(e))?;
        // A log begun again is another's than the one passed over.
        let end = log.snapshot(herd).map_err(|e| anyhow!(e))?.cursor;
        let passed = if passed > end { 0 } else { passed };
        let mut taken_over = None;
        let mut devices = false;
        for event in &events {
            match Writer::publishing(&event.write_id) {
                Some(Writer::Device(_)) => (devices, taken_over) = (true, None),
                Some(Writer::Authority) if devices && taken_over.is_none() => {
                    taken_over = Some(event.seq);
                }
                _ => {}
            }
        }
        Ok(passed.max(taken_over.unwrap_or(0)))
    }

    /// Forgets `herd`'s place unless it was kept while the herd was shared as
    /// `share`, what this pass read, or as `listed` says it is now. A command
    /// that shares a herd keeps its place, then lists it, so `listed` also
    /// returns what holds such a command off meanwhile.
    fn unshared(
        &mut self,
        herd: &str,
        share: Option<&Share>,
        listed: &dyn Fn() -> Result<(Option<Lock>, Option<Share>)>,
    ) -> Result<()> {
        self.forget(herd);
        let Some(path) = self.place_file(herd).filter(|path| path.exists()) else {
            return Ok(());
        };
        let kept_as = || {
            let text = std::fs::read_to_string(&path).ok()?;
            let kept: Place = serde_json::from_str(&text).ok()?;
            // Before herds were shared one by one, every herd was shared whole.
            Some(kept.shared.unwrap_or(Share::Whole))
        };
        if kept_as().as_ref() == share {
            return Ok(());
        }
        let (_held, now) = listed()?;
        if now.is_some() && kept_as() == now {
            return Ok(());
        }
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(e).with_context(|| format!("remove {}", path.display()))
            }
            _ => Ok(()),
        }
    }

    /// Forgets what this runner read of `herd`, but not the place kept for it.
    fn forget(&mut self, herd: &str) {
        self.shared.remove(herd);
        self.read.remove(herd);
        self.settled.remove(herd);
        self.waiting.remove(herd);
        self.unsent.remove(herd);
        self.unlogged.remove(herd);
        self.publishers.forget(herd);
    }

    /// Runs `herd`'s waiting requests; returns why each answer refused for good was dropped.
    fn herd(&mut self, log: &dyn HerdLog, desk: &Desk, herd: &str) -> Result<Vec<String>> {
        if !self.read.contains_key(herd) {
            self.load(log, herd)?;
        }
        let caught_up = self.catch_up(log, desk, herd);
        self.save(herd)?;
        caught_up
    }

    /// Sends what this runner answered in `herd` before another writer took it
    /// over and couldn't send: left here, the new host would run it again.
    fn send_left(&mut self, log: &dyn HerdLog, desk: &Desk, herd: &str) -> Result<Vec<String>> {
        if !self.read.contains_key(herd) {
            if !self.place_file(herd).is_some_and(|path| path.exists()) {
                return Ok(vec![]);
            }
            self.load(log, herd)?;
        }
        if self.unsent.get(herd).is_none_or(BTreeMap::is_empty) {
            return Ok(vec![]);
        }
        let sent = self.send_unsent(log, desk, herd);
        self.save(herd)?;
        sent
    }

    fn catch_up(&mut self, log: &dyn HerdLog, desk: &Desk, herd: &str) -> Result<Vec<String>> {
        let label = self
            .label
            .get_or_insert_with(|| desk.authority.ledger().host().map(str::to_string))
            .clone();
        self.read_new(log, desk, herd, label.as_deref())?;
        let mut dropped = self.send_unsent(log, desk, herd)?;
        dropped.extend(self.settle(log, desk, herd)?);
        // Again before each, as the one before may have run for long.
        while !self.stop.load(Ordering::SeqCst)
            && self.answers_for(herd)
            && let Some((seq, asked)) = self.waiting.entry(herd.into()).or_default().pop_first()
        {
            let body = asked.body;
            let verb = body["verb"].as_str().unwrap_or_default();
            let follows = self.sharing.is_some()
                || (self.followed.as_ref()).is_none_or(|place| place.follows(herd));
            let refusal = match self.unaddressed || MEMBER_HOST_VERBS.contains(&verb) {
                // Says nothing of whether it has a herd of that name of its own.
                _ if !follows => Some(format!("refused: this machine doesn't follow herd {herd}")),
                true => None,
                false => Some(format!(
                    "refused: a member's host runs only {} of the requests addressed to it, not {verb}",
                    MEMBER_HOST_VERBS.join(", ")
                )),
            };
            let (done, logged) = match refusal {
                None => {
                    let run = || desk.run_caught(log, herd, &body);
                    match &self.followed {
                        Some(place) => desk.naming_nothing_private(place, herd, &body, run),
                        None => run(),
                    }
                }
                Some(message) => {
                    let refused = Done {
                        code: REFUSED,
                        message,
                        unreached: false,
                    };
                    (refused, None)
                }
            };
            if let Some(Logged { name, body }) = logged {
                let write_id = self.writer.id(&format!("{name}-{seq}"));
                let unlogged = self.unlogged.entry(herd.into()).or_default();
                unlogged.insert(seq, Unlogged { write_id, body });
            }
            let done = done_body(seq, &body, &done);
            self.unsent
                .entry(herd.into())
                .or_default()
                .insert(seq, done);
            self.save(herd)?;
            let settled = self.settled.contains(herd);
            dropped.extend(self.send_unsent(log, desk, herd)?);
            if settled && !self.settled.contains(herd) {
                dropped.extend(self.settle(log, desk, herd)?);
            }
        }
        Ok(dropped)
    }

    /// Brings this machine's record of the names granted in `herd` in step
    /// with its log, and publishes those its feed took by itself. Returns why
    /// each the authority refused stays unpublished.
    fn settle(&mut self, log: &dyn HerdLog, desk: &Desk, herd: &str) -> Result<Vec<String>> {
        if !self.unaddressed || !self.answers_for(herd) {
            return Ok(vec![]);
        }
        let Some(grants) = Grants::of(desk.paths)? else {
            return Ok(vec![]);
        };
        let publisher = self.published.get(herd).and_then(History::last);
        if let Some(Writer::Device(_)) = publisher
            && publisher != Some(&self.writer)
        {
            grants.doubt(herd)?;
            return Ok(vec![]);
        }
        // What this runner granted and couldn't log yet isn't in the log.
        let unlogged = self.unlogged.get(herd).is_some_and(|u| !u.is_empty());
        if unlogged || self.settled.contains(herd) && !grants.unsettled(herd)? {
            return Ok(vec![]);
        }
        let read = self.read.get(herd).copied().unwrap_or(0);
        let refused = grants.settle(log, herd, desk.authority.ledger(), &self.writer, read)?;
        self.settled.insert(herd.into());
        Ok(refused)
    }

    /// Reads `herd`'s new events, keeping as waiting each request this runner
    /// runs: one addressed to `label`, or to no host when it runs those. An
    /// answer of this writer's own ends the wait, as does, for a request
    /// addressed to no host, one [`History::counts`]: another host may have
    /// run the herd meanwhile.
    fn read_new(
        &mut self,
        log: &dyn HerdLog,
        desk: &Desk,
        herd: &str,
        label: Option<&str>,
    ) -> Result<()> {
        let cursor = self.read.get(herd).copied().unwrap_or(0);
        let events = match log.read_after(herd, cursor) {
            Err(LogError::CursorCompacted { compacted, .. }) => {
                self.settled.remove(herd);
                log.read_after(herd, compacted)
            }
            read => read,
        }
        .map_err(|e| anyhow!(e))?;
        let reserves = |event: &Event| {
            let kind = event.body["kind"].as_str().unwrap_or_default();
            kind.starts_with("reservation") || kind.starts_with("ledger.")
        };
        if events.iter().any(reserves) {
            self.settled.remove(herd);
        }
        // Before the cursor passes them, so a failure reads them again.
        if self.unaddressed
            && events.iter().any(reserves)
            && let Some(grants) = Grants::of(desk.paths)?
        {
            grants.end_cleared(herd, &events)?;
        }
        let waiting = self.waiting.entry(herd.into()).or_default();
        let unsent = self.unsent.entry(herd.into()).or_default();
        let published = self.published.entry(herd.into()).or_default();
        for event in events {
            published.read(&event);
            let ours = match addressee(&event.body) {
                Some(host) => Some(host) == label,
                None => self.unaddressed,
            };
            if event.body["kind"] == "request.done"
                && let Some(seq) = event.body["request"].as_u64()
                && let Some(asked) = waiting.get_mut(&seq)
            {
                self.read.insert(herd.into(), event.seq);
                asked.answers.push(event);
                continue;
            } else if event.body["kind"] == "request" && ours && !unsent.contains_key(&event.seq) {
                let asked = Asked {
                    body: event.body,
                    answers: vec![],
                };
                waiting.insert(event.seq, asked);
            }
            self.read.insert(herd.into(), event.seq);
        }
        // Once all are read, as a host may answer before it first publishes the herd.
        let own = Answerer::Publisher(self.writer.clone());
        waiting.retain(|&seq, asked| {
            let unaddressed = addressee(&asked.body).is_none();
            !(asked.answers.iter())
                .any(|e| answers(e, seq, &own) || unaddressed && published.counts(e, seq, None))
        });
        Ok(())
    }

    /// Sends the answers not yet sent, each after the event its request logs,
    /// stopping at a write that may yet land. An answer refused for good is
    /// dropped, so it can't hold up the rest, and returned; an event refused
    /// for good, or one that changed nothing, turns its answer into a failure.
    /// None is sent, but each kept, while the herd gets none from here. An event
    /// refused for good leaves the herd to be settled, its place saved.
    fn send_unsent(&mut self, log: &dyn HerdLog, desk: &Desk, herd: &str) -> Result<Vec<String>> {
        let mut unsent = self.unsent.remove(herd).unwrap_or_default();
        let mut unlogged = self.unlogged.remove(herd).unwrap_or_default();
        let mut refused = false;
        let sent = self.send_each(log, desk, herd, &mut unsent, &mut unlogged, &mut refused);
        self.unsent.insert(herd.into(), unsent);
        self.unlogged.insert(herd.into(), unlogged);
        if refused {
            // The name it grants is still in [`Grants`], though not in the log.
            self.settled.remove(herd);
            // Before that name is freed, so a restart doesn't try to log the grant again.
            self.save(herd)?;
        }
        sent
    }

    fn send_each(
        &self,
        log: &dyn HerdLog,
        desk: &Desk,
        herd: &str,
        unsent: &mut BTreeMap<u64, Value>,
        unlogged: &mut BTreeMap<u64, Unlogged>,
        refused: &mut bool,
    ) -> Result<Vec<String>> {
        let mut dropped = vec![];
        while let Some(mut first) = unsent.first_entry() {
            if !self.answers_for(herd) {
                break;
            }
            let seq = *first.key();
            let done = first.get_mut();
            if let Some(Unlogged { write_id, body }) = unlogged.get(&seq) {
                let logged = match log.append(herd, write_id, body.clone()) {
                    Ok(Appended::New(at) | Appended::Duplicate(at)) => {
                        desk.took_effect(log, herd, at, write_id, body)?
                    }
                    Err(e) if may_yet_land(&e) => {
                        return Err(anyhow!(e).context(format!("log {write_id}")));
                    }
                    Err(e) => {
                        *refused = true;
                        Err((1, format!("append {write_id}: {e}")))
                    }
                };
                match logged {
                    Ok(()) => desk.notify_of_reply(log, herd, seq, body),
                    Err((code, why)) => {
                        done["code"] = json!(code);
                        done["message"] = json!(why);
                    }
                }
                unlogged.remove(&seq);
            }
            match log.append(herd, &self.writer.id(&format!("done-{seq}")), done.clone()) {
                Ok(_) => {}
                Err(e) if may_yet_land(&e) => {
                    return Err(anyhow!(e).context(format!("answer request {seq}")));
                }
                Err(e) => dropped.push(format!("answer request {seq}, dropped: {e}")),
            }
            first.remove();
        }
        Ok(dropped)
    }

    fn place_file(&self, herd: &str) -> Option<PathBuf> {
        Some(self.store.as_ref()?.join(format!("{herd}.json")))
    }

    fn load(&mut self, log: &dyn HerdLog, herd: &str) -> Result<()> {
        let place = match self.place_file(herd) {
            Some(path) if path.exists() => {
                let text = std::fs::read_to_string(&path)
                    .with_context(|| format!("read {}", path.display()))?;
                serde_json::from_str(&text).with_context(|| format!("read {}", path.display()))?
            }
            _ => match (self.sharing.clone(), self.shared.get(herd)) {
                // What it left unanswered at its last stop still runs.
                (Some(sharing), _) if sharing.serving.is_some() => Place {
                    cursor: self.served_from(&sharing.state, log, herd)?,
                    ..Place::default()
                },
                (sharing, Some(share)) => {
                    if let Some(sharing) = sharing {
                        // What this passes over may have cleared a name.
                        Grants::new(&sharing.state, &sharing.url).doubt(herd)?;
                    }
                    Place::from_now(log, herd, *share)?
                }
                _ => Place::default(),
            },
        };
        let publisher = match place.publisher {
            None if self.unaddressed && place.cursor > 0 => {
                last_publisher_through(log, herd, place.cursor).map_err(|e| anyhow!(e))?
            }
            kept => kept,
        };
        let publisher = publisher.unwrap_or(Writer::Authority);
        (self.published).insert(herd.into(), History::from(publisher, place.cursor));
        self.read.insert(herd.into(), place.cursor);
        self.unsent.insert(herd.into(), place.unsent);
        self.unlogged.insert(herd.into(), place.unlogged);
        Ok(())
    }

    fn save(&self, herd: &str) -> Result<()> {
        let Some(path) = self.place_file(herd) else {
            return Ok(());
        };
        let read = self.read.get(herd).copied().unwrap_or(0);
        let first_waiting = (self.waiting.get(herd)).and_then(|w| w.first_key_value());
        let as_of = first_waiting.map_or(read, |(seq, _)| *seq);
        let publisher = (self.published.get(herd)).map(|published| published.at(as_of));
        let place = Place {
            cursor: first_waiting.map_or(read, |(seq, _)| seq - 1),
            publisher: publisher.filter(|_| self.unaddressed),
            unsent: self.unsent.get(herd).cloned().unwrap_or_default(),
            unlogged: self.unlogged.get(herd).cloned().unwrap_or_default(),
            shared: self.shared.get(herd).copied(),
        };
        crate::joined::write_replacing(&path, &serde_json::to_string(&place)?)
    }
}

/// Writes `request` to `herd`'s log as `write_id`, addressed to the machine
/// labelled `to` if given, again under the same ID when the write may not
/// have landed, and waits up to `wait` for that machine's `request.done`, or
/// the herd's host's. A request sent before under `write_id` isn't run
/// again: its answer comes back. A follow that compaction overtakes goes on,
/// after looking for the answer among the events compaction left. A look that
/// fails is taken again while the follow goes on, or ends the wait at once if
/// its error can't clear.
pub fn send(
    log: &dyn HerdLog,
    follow: &dyn Fn(&str, u64) -> Box<dyn Follow>,
    herd: &str,
    write_id: &str,
    request: &Request,
    to: Option<&str>,
    wait: Duration,
) -> Result<Done> {
    let mut body = request.body();
    if let Some(to) = to {
        body["host"] = json!(to);
    }
    let seq = match append_retrying(log, herd, write_id, body) {
        Err(e) => match e.downcast_ref() {
            Some(refusal @ (LogError::HostNotConnected(_) | LogError::HostOutOfDate(_))) => {
                return Ok(Done::unreached(refusal));
            }
            _ => return Err(e),
        },
        Ok(seq) => seq,
    };
    let published = match to {
        Some(_) => History::default(),
        None => LastPublishers::default()
            .history(log, herd)
            .map_err(|e| unheard(e, seq, format!("read herd {herd}")))?,
    };
    let mut awaited = Awaited::new(seq, to, published);
    let deadline = Instant::now() + wait;
    let mut compacted = false;
    let mut next_look: Option<Instant> = None;
    let mut failed_look: Option<LogError> = None;
    let (sent, received) = mpsc::channel();
    let mut follow = follow(herd, seq);
    let mut listening = awaited.clone();
    // Detached: a socket's follow blocks until its next event, which mustn't hold up giving up.
    std::thread::spawn(move || {
        loop {
            let next = follow.next();
            let last = next.is_err();
            let answered = matches!(&next, Ok(Followed::Event(e)) if listening.hear(e).is_some());
            if sent.send(next).is_err() || last || answered {
                return;
            }
        }
    });
    loop {
        if next_look.is_some_and(|at| at <= Instant::now()) {
            next_look = match events_left_after(log, herd, seq) {
                Ok(left) => {
                    if let Some(answer) = left.iter().find_map(|e| awaited.hear(e)) {
                        return Ok(Done::told_by(&answer));
                    }
                    failed_look = None;
                    None
                }
                Err(e) if may_clear(&e) => {
                    failed_look = Some(e);
                    Some(Instant::now() + LOOK_AGAIN_AFTER)
                }
                Err(e) => return Err(unheard(e, seq, format!("read herd {herd}"))),
            };
        }
        let until = next_look.map_or(deadline, |at| at.min(deadline));
        match received.recv_timeout(until.saturating_duration_since(Instant::now())) {
            Ok(Ok(Followed::Event(event))) => {
                if let Some(answer) = awaited.hear(&event) {
                    return Ok(Done::told_by(&answer));
                }
            }
            Ok(Ok(Followed::Restarted(_))) => {
                compacted = true;
                next_look = Some(Instant::now());
            }
            Ok(Ok(_)) => {}
            Ok(Err(e)) => return Err(unheard(e, seq, format!("follow herd {herd}"))),
            Err(RecvTimeoutError::Timeout) if Instant::now() < deadline => {}
            Err(_) => return Err(unanswered(herd, seq, compacted, failed_look).into()),
        }
    }
}

/// Sends `reply` as [`send`] does, but gives up after `wait` in all, even
/// while the authority itself is slow to answer. An error that leaves the
/// reply possibly sent says so, since running the command again would log it twice.
pub fn send_reply(
    log: Arc<dyn HerdLog>,
    follow: impl Fn(&str, u64) -> Box<dyn Follow> + Send + 'static,
    herd: &str,
    write_id: &str,
    reply: Request,
    wait: Duration,
) -> Result<Done> {
    let (sender, answer) = mpsc::channel();
    let (to, id) = (herd.to_string(), write_id.to_string());
    std::thread::spawn(move || {
        let _ = sender.send(send(&*log, &follow, &to, &id, &reply, None, wait));
    });
    let why = match answer.recv_timeout(wait) {
        Ok(Err(e)) if !refused_for_good(&e) => format!("{e:#}"),
        Ok(answered) => return answered,
        Err(_) => format!("no answer from herd {herd}'s host in {}s", wait.as_secs()),
    };
    Err(Unanswered(format!(
        "the reply may still be sent, so don't send it again; the phone page shows it once it is: {why}"
    ))
    .into())
}

fn refused_for_good(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<LogError>()
        .is_some_and(|e| !may_not_have_landed(e))
}

/// `herd`'s events after `cursor`, less any that compaction dropped.
fn events_left_after(log: &dyn HerdLog, herd: &str, cursor: u64) -> Result<Vec<Event>, LogError> {
    match log.read_after(herd, cursor) {
        Err(LogError::CursorCompacted { compacted, .. }) => log.read_after(herd, compacted),
        read => read,
    }
}

/// The error of a sender that failed with `error` at `what`, after its request
/// landed as `seq`. It is no [`LogError`] any more, since its readers take a
/// refusal as the request itself refused.
fn unheard(error: LogError, seq: u64, what: String) -> anyhow::Error {
    anyhow!(
        "{what}: request {seq} was sent and the host runs it once, but its answer can't be read: {error}"
    )
}

/// `failed_look` is the error of the last look for the answer, if that failed.
fn unanswered(herd: &str, seq: u64, compacted: bool, failed_look: Option<LogError>) -> Unanswered {
    let failed_look = failed_look.map_or(String::new(), |e| {
        format!(", and the last read of what is left of it failed ({e})")
    });
    Unanswered(match compacted {
        true => format!(
            "no answer to request {seq} in herd {herd} could be read: the herd's log was \
             compacted meanwhile, which may have dropped it{failed_look}; the host runs the \
             request once, and `loopherd status` shows the herd as it is now"
        ),
        false => format!(
            "the host hasn't answered request {seq} in herd {herd} yet; \
             it runs it once, and `loopherd watch` shows when it's done"
        ),
    })
}

/// The error of a request its host left unanswered for as long as its sender waits.
#[derive(Debug)]
pub struct Unanswered(pub String);

impl std::fmt::Display for Unanswered {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Unanswered {}

/// Makes this run's write IDs: the device's name, a random part and a counter (`docs/protocol.md`, "Write IDs").
pub struct WriteIds {
    prefix: String,
    count: u32,
}

impl WriteIds {
    pub fn new(device: &str) -> Self {
        let mut bytes = [0u8; 4];
        getrandom::fill(&mut bytes).expect("the system's random source");
        WriteIds {
            prefix: format!("{device}-{}", crate::serve::hex(&bytes)),
            count: 0,
        }
    }

    pub fn next_id(&mut self) -> String {
        self.count += 1;
        format!("{}-{:04}", self.prefix, self.count)
    }
}

/// Whose `request.done` answers a request: the machine it is addressed to,
/// whose device its authority stamps on the answer, else the herd's publisher.
#[derive(Debug, Clone)]
pub(crate) enum Answerer {
    Host(String),
    Publisher(Writer),
}

/// Whether `event` is the host's answer to request `seq`.
pub(crate) fn answers(event: &Event, seq: u64, host: &Answerer) -> bool {
    answered(event, host) == Some(seq)
}

/// The request `event` answers, if it is a `request.done` from `host`: one
/// another device wrote answers nothing.
pub(super) fn answered(event: &Event, host: &Answerer) -> Option<u64> {
    let body = &event.body;
    let device = &body["actor"]["device"];
    let by_host = match host {
        Answerer::Host(label) => device == label.as_str(),
        Answerer::Publisher(Writer::Authority) => event.write_id.starts_with("authority:"),
        Answerer::Publisher(Writer::Device(publisher)) => {
            !event.write_id.starts_with("authority:") && device == publisher.as_str()
        }
    };
    match body["kind"] == "request.done" && by_host {
        true => body["request"].as_u64(),
        false => None,
    }
}

/// The `host` request `seq` of `herd`'s log is addressed to, `Some(None)`
/// for none; `None` when it can't be read: compacted, never written, or the
/// read failed.
pub(crate) fn request_host(log: &dyn HerdLog, herd: &str, seq: u64) -> Option<Option<String>> {
    let events = log.read_after(herd, seq.saturating_sub(1)).ok()?;
    let request = events.into_iter().next();
    let request = request.filter(|e| e.seq == seq && e.body["kind"] == "request")?;
    Some(addressee(&request.body).map(str::to_string))
}

/// Who published a herd, and from which event on, as far as its log was read.
#[derive(Debug, Clone, Default)]
pub(crate) struct History {
    through: u64,
    /// The writer that published each event at which the publisher changed.
    changes: BTreeMap<u64, Writer>,
    /// Whether compaction dropped events before they were read and none since
    /// names a publisher, so that the last one may be another's by now.
    unnamed: bool,
}

impl History {
    /// Of a log read on from `cursor`, as of which `publisher` published the herd.
    fn from(publisher: Writer, cursor: u64) -> History {
        History {
            through: cursor,
            changes: BTreeMap::from([(cursor, publisher)]),
            unnamed: false,
        }
    }

    /// Takes in `event`, unless it was read already.
    fn read(&mut self, event: &Event) {
        if event.seq <= self.through {
            return;
        }
        self.through = event.seq;
        if let Some(writer) = Writer::publishing(&event.write_id) {
            self.unnamed = false;
            if self.last() != Some(&writer) {
                self.changes.insert(event.seq, writer);
            }
        }
    }

    fn last(&self) -> Option<&Writer> {
        self.changes.values().next_back()
    }

    /// The herd's publisher as of event `seq`, the authority before anyone's first event.
    fn at(&self, seq: u64) -> Writer {
        let last = self.changes.range(..=seq).next_back();
        last.map_or(Writer::Authority, |(_, writer)| writer.clone())
    }

    /// Whether `done` answers request `seq`, addressed to `host`: it is that
    /// host's or, for a request addressed to none, of any writer that has
    /// published the herd since the request was sent. That may be after it
    /// answered, as a host's runner can be ahead of its mirror (D334).
    pub(crate) fn counts(&self, done: &Event, seq: u64, host: Option<&str>) -> bool {
        if let Some(host) = host {
            return answers(done, seq, &Answerer::Host(host.into()));
        }
        let since = self.changes.range(seq.saturating_add(1)..);
        std::iter::once(self.at(seq))
            .chain(since.map(|(_, writer)| writer.clone()))
            .any(|writer| answers(done, seq, &Answerer::Publisher(writer)))
    }
}

/// A request sent, and what was heard since of who answers it.
#[derive(Clone)]
pub(crate) struct Awaited {
    seq: u64,
    host: Option<String>,
    published: History,
    /// The answers that don't count so far.
    answers: Vec<Event>,
}

impl Awaited {
    /// Request `seq`, addressed to `host`, in a herd published as `published` says.
    pub(crate) fn new(seq: u64, host: Option<&str>, published: History) -> Awaited {
        Awaited {
            seq,
            host: host.map(str::to_string),
            published,
            answers: vec![],
        }
    }

    /// Takes in `event`, the next after the request; returns the request's
    /// answer once one counts, which may be an earlier event's.
    pub(crate) fn hear(&mut self, event: &Event) -> Option<Event> {
        self.published.read(event);
        if event.body["kind"] == "request.done" && event.body["request"] == self.seq {
            self.answers.push(event.clone());
        }
        let counts = |e: &&Event| self.published.counts(e, self.seq, self.host.as_deref());
        self.answers.iter().find(counts).cloned()
    }
}

/// The last writer whose `adopt-<n>` or `sync-<n>` events `herd`'s log holds:
/// its publisher, which is the authority itself when this is `None`.
pub fn last_publisher(log: &dyn HerdLog, herd: &str) -> Result<Option<Writer>, LogError> {
    last_publisher_through(log, herd, u64::MAX)
}

/// Whose a herd of some name is on an authority, to a writer that has one.
#[derive(Debug, Clone, PartialEq)]
pub enum Whose {
    /// The writer publishes it already.
    Own,
    /// Another writer, the one named, does.
    Another(String),
    /// Nobody does, or it was removed since, as a herd made under its name
    /// then is another.
    Nobodys,
    /// Somebody does, but compaction dropped every event that would name them.
    CantTell,
}

/// Why nothing is done to `herd` that depends on [`Whose`] it is.
pub fn cant_tell(herd: &str) -> anyhow::Error {
    anyhow!(
        "can't tell who publishes {herd}, as its log was compacted and no longer says; if \
         this stays so, write in config.toml yourself which herds are shared \
         (docs/authority.md)"
    )
}

/// Whose `herd` is to `writer` on an authority that lists the herds `listed`
/// (D508 item 14). Asks about none by name that isn't listed. Reads each log
/// on from where `publishers` did.
pub fn whose(
    writer: &Writer,
    log: &dyn HerdLog,
    publishers: &LastPublishers,
    listed: &[String],
    herd: &str,
) -> Result<Whose, LogError> {
    if !listed.iter().any(|name| name == herd) {
        return Ok(Whose::Nobodys);
    }
    let known = publishers.history(log, herd)?;
    if known.last().is_none() && !known.unnamed {
        return Ok(Whose::Nobodys);
    }
    if log.snapshot(herd)?.state["herd"].is_null() {
        return Ok(Whose::Nobodys);
    }
    Ok(match known.last() {
        _ if known.unnamed => Whose::CantTell,
        None => Whose::Nobodys,
        Some(publisher) if publisher == writer => Whose::Own,
        Some(Writer::Device(device)) => Whose::Another(device.clone()),
        Some(Writer::Authority) => Whose::Another("the authority itself".into()),
    })
}

/// Whether `writer` began publishing the removal of `herd`, which an
/// authority lists, and stopped partway: to [`whose`] it is nobody's.
pub fn half_removed(
    writer: &Writer,
    log: &dyn HerdLog,
    publishers: &LastPublishers,
    herd: &str,
) -> Result<bool, LogError> {
    let state = log.snapshot(herd)?.state;
    if !state["herd"].is_null() || crate::herd_state::removal(&state).is_empty() {
        return Ok(false);
    }
    let known = publishers.history(log, herd)?;
    Ok(!known.unnamed && known.last() == Some(writer))
}

/// As [`last_publisher`], as of the event `through`.
fn last_publisher_through(
    log: &dyn HerdLog,
    herd: &str,
    through: u64,
) -> Result<Option<Writer>, LogError> {
    let events = match log.read_after(herd, 0) {
        Err(LogError::CursorCompacted { compacted, .. }) => log.read_after(herd, compacted),
        Err(LogError::UnknownHerd(_)) => Ok(vec![]),
        read => read,
    }?;
    let mut newest_first = events.iter().rev().filter(|e| e.seq <= through);
    Ok(newest_first.find_map(|e| Writer::publishing(&e.write_id)))
}

/// Each herd's publishers, kept with how far its log was read for them, so
/// asking again reads only what came since. A compaction that dropped the
/// events naming them keeps those known. A clone shares what it knows.
#[derive(Clone)]
pub struct LastPublishers {
    known: Arc<Mutex<BTreeMap<String, Known>>>,
    /// How long a herd found to be another's is left unread.
    reread_after: Duration,
}

struct Known {
    published: History,
    read_at: Instant,
}

impl Default for LastPublishers {
    fn default() -> Self {
        LastPublishers {
            known: Arc::default(),
            reread_after: Duration::from_secs(60),
        }
    }
}

impl LastPublishers {
    /// Who published `herd`, as its log says now.
    pub(crate) fn history(&self, log: &dyn HerdLog, herd: &str) -> Result<History, LogError> {
        self.history_through(log, herd, u64::MAX)
    }

    /// As [`Self::history`], reading the log only when it wasn't read through event `seq` yet.
    pub(crate) fn history_through(
        &self,
        log: &dyn HerdLog,
        herd: &str,
        seq: u64,
    ) -> Result<History, LogError> {
        let mut known = self.known.lock().unwrap();
        let kept = known.get(herd).map(|known| known.published.clone());
        let mut published = kept.unwrap_or_default();
        if published.through >= seq {
            return Ok(published);
        }
        let mut events = log.read_after(herd, published.through);
        if let Err(LogError::CursorAhead { .. }) = events {
            // Another log than the one read before, as of a herd erased since.
            published = History::default();
            events = log.read_after(herd, 0);
        }
        let events = match events {
            Err(LogError::CursorCompacted { compacted, .. }) => {
                published.unnamed = true;
                published.through = compacted;
                log.read_after(herd, compacted)
            }
            Err(LogError::UnknownHerd(_)) => {
                known.remove(herd);
                return Ok(History::default());
            }
            read => read,
        }?;
        events.iter().for_each(|event| published.read(event));
        let read = Known {
            published: published.clone(),
            read_at: Instant::now(),
        };
        known.insert(herd.into(), read);
        Ok(published)
    }

    /// Takes in `event` of `herd`'s log, followed elsewhere, when it is the next unread one.
    pub(crate) fn followed(&self, herd: &str, event: &Event) {
        if let Some(known) = self.known.lock().unwrap().get_mut(herd)
            && event.seq == known.published.through + 1
        {
            known.published.read(event);
        }
    }

    /// As [`last_publisher`], but still the one last known once compaction drops its events.
    fn last(&self, log: &dyn HerdLog, herd: &str) -> Result<Option<Writer>, LogError> {
        Ok(self.history(log, herd)?.last().cloned())
    }

    /// The device that publishes `herd` to `log`, `None` when the authority
    /// itself does or nobody has yet.
    pub fn device(&self, log: &dyn HerdLog, herd: &str) -> Result<Option<String>, LogError> {
        Ok(match self.last(log, herd)? {
            Some(Writer::Device(device)) => Some(device),
            Some(Writer::Authority) | None => None,
        })
    }

    /// Whether `herd` is another writer's than `writer`, who leaves it to
    /// them: by [`last_publisher`]'s rule, so whoever runs its requests is the
    /// one whose answers count. A herd found to be another's is read again only
    /// once a minute or after [`Self::forget`], since each read of a remote
    /// log is a connection. The minute catches one that was this writer's in
    /// between, defined and removed faster than its caller looks.
    pub fn others(&self, writer: &Writer, log: &dyn HerdLog, herd: &str) -> Result<bool, LogError> {
        let anothers = |known: &Known| {
            let publisher = known.published.last();
            publisher.is_some_and(|publisher| publisher != writer)
                && known.read_at.elapsed() < self.reread_after
        };
        if self.known.lock().unwrap().get(herd).is_some_and(anothers) {
            return Ok(true);
        }
        let publisher = self.last(log, herd)?.unwrap_or(Writer::Authority);
        Ok(publisher != *writer)
    }

    /// Reads `herd`'s log again from its start when next asked: for a herd
    /// defined here, which turns from another's into this writer's.
    pub fn forget(&self, herd: &str) {
        self.known.lock().unwrap().remove(herd);
    }

    /// Whether `herd`, as last read, had a publisher that another may have
    /// replaced since, in events compaction dropped before they were read.
    pub fn may_have_moved(&self, herd: &str) -> bool {
        let known = self.known.lock().unwrap();
        let published = known.get(herd).map(|known| &known.published);
        published.is_some_and(|published| published.unnamed && published.last().is_some())
    }

    /// Whether `writer` was the last to publish `herd` when last asked.
    pub fn known_own(&self, writer: &Writer, herd: &str) -> bool {
        let known = self.known.lock().unwrap();
        known.get(herd).and_then(|known| known.published.last()) == Some(writer)
    }
}

/// How long a sender waits to look again for its answer after a failed look.
const LOOK_AGAIN_AFTER: Duration = Duration::from_secs(1);

/// Retries of a write that may not have landed, and of one refused as `rate_limited`.
const UNSURE_RETRIES: u32 = 2;
const RATE_LIMITED_RETRIES: u32 = 4;
/// A missing `retry_after_ms` still waits the least; one over the most fails the command rather than hang it or resend early.
pub(super) const RATE_LIMITED_MIN_WAIT: Duration = Duration::from_millis(100);
pub(crate) const RATE_LIMITED_MAX_WAIT: Duration = Duration::from_secs(30);

/// How long to wait before sending a `rate_limited` write again; `None` when it's too long to wait.
pub(crate) fn rate_limited_wait(retry_after_ms: u64) -> Option<Duration> {
    let wait = Duration::from_millis(retry_after_ms);
    (wait <= RATE_LIMITED_MAX_WAIT).then(|| wait.max(RATE_LIMITED_MIN_WAIT))
}

/// Sends the write again under `write_id` while it may not have landed, and
/// after each `rate_limited` once its `retry_after_ms` has passed, never sooner.
fn append_retrying(log: &dyn HerdLog, herd: &str, write_id: &str, body: Value) -> Result<u64> {
    let (mut unsure, mut rate_limited) = (0, 0);
    loop {
        match log.append(herd, write_id, body.clone()) {
            Ok(Appended::New(seq) | Appended::Duplicate(seq)) => return Ok(seq),
            Err(LogError::RateLimited { retry_after_ms, .. })
                if rate_limited < RATE_LIMITED_RETRIES
                    && let Some(wait) = rate_limited_wait(retry_after_ms) =>
            {
                rate_limited += 1;
                std::thread::sleep(wait);
            }
            Err(e) if unsure < UNSURE_RETRIES && may_not_have_landed(&e) => {
                unsure += 1;
                std::thread::sleep(Duration::from_millis(200) * unsure);
            }
            // No [`LogError`], since its readers take that as nothing was sent.
            Err(e) if unsure > 0 && e.turned_away() => bail!(
                "the request to herd {herd} may have been sent, as an earlier try of it got no answer; \
                 if it was, the host runs it once, so check `loopherd status` before sending it again: {e}"
            ),
            Err(e) => return Err(anyhow!(e).context(format!("send the request to herd {herd}"))),
        }
    }
}

/// Whether a write that failed with `error` may land when sent again.
pub(crate) fn may_yet_land(error: &LogError) -> bool {
    may_not_have_landed(error)
        || error.turned_away()
        || matches!(error, LogError::RateLimited { .. })
}

/// A failure after which the write may or may not be in the log; a refusal is neither.
pub(super) fn may_not_have_landed(error: &LogError) -> bool {
    match error {
        LogError::Internal(_) | LogError::Undecodable(_) => true,
        LogError::Transport(message) => !["forbidden:", "unauthorized:"]
            .iter()
            .any(|code| message.starts_with(code)),
        _ => false,
    }
}

/// Whether a read that failed with `error` may succeed if tried again soon.
fn may_clear(error: &LogError) -> bool {
    match error {
        LogError::CursorCompacted { .. } | LogError::RateLimited { .. } => true,
        LogError::Undecodable(_) => false,
        _ => may_not_have_landed(error),
    }
}

/// The host a request is addressed to, if any.
fn addressee(request: &Value) -> Option<&str> {
    request["host"].as_str()
}

/// An addressed request's answer names its host as `actor.device`, which
/// readers check; an authority stamps the same over a device's own.
fn done_body(seq: u64, request: &Value, done: &Done) -> Value {
    let mut body = json!({
        "kind": "request.done",
        "request": seq,
        "verb": request["verb"],
        "code": done.code,
        "message": done.message,
    });
    if let Some(host) = addressee(request) {
        body["actor"] = json!({"device": host});
    }
    body
}

/// What a caught `panic` said.
pub fn panic_message(panic: &(dyn Any + Send)) -> &str {
    match (panic.downcast_ref::<&str>(), panic.downcast_ref::<String>()) {
        (Some(why), _) => why,
        (_, Some(why)) => why,
        _ => "no reason given",
    }
}

/// An event a host verb with no file on this host adds to the log itself,
/// under the write ID `<name>-<seq>` of its request's `seq`.
struct Logged {
    name: &'static str,
    body: Value,
}

impl Desk<'_> {
    /// This desk's herdr, processes and credentials, on `authority`'s stores laid out as `paths`.
    pub fn on<'b>(&'b self, authority: EmbeddedAuthority, paths: &'b Paths) -> Desk<'b> {
        Desk {
            authority,
            paths,
            herdr: self.herdr,
            procs: self.procs,
            process: self.process,
            claude_dir: self.claude_dir.clone(),
            live: self.live,
            backgrounded: self.backgrounded,
            spawn_waiter: self.spawn_waiter,
            prs: self.prs,
            lfs: self.lfs,
            people: self.people,
            notify: self.notify,
        }
    }

    /// Runs `body` as [`Desk::run`] does; one that panics is answered as
    /// failed, so the requests behind it still run.
    fn run_caught(&self, log: &dyn HerdLog, herd: &str, body: &Value) -> (Done, Option<Logged>) {
        catch_unwind(AssertUnwindSafe(|| self.run(log, herd, body))).unwrap_or_else(|panic| {
            // Nothing tells which words of it are names, and this machine's stderr has it.
            let why = match private_names::is_answering() {
                true => "the machine's stderr says why".into(),
                false => without_secrets(panic_message(&*panic)),
            };
            let done = Done {
                code: 1,
                message: format!(
                    "loopherd panicked running this request, which may have half run: {why}"
                ),
                unreached: false,
            };
            (done, None)
        })
    }

    /// What `run` answers to `body`, naming none of this machine's private
    /// herds and their members but those the sender typed, since every
    /// device that reads the herd's log would see it (D508).
    fn naming_nothing_private(
        &self,
        place: &crate::joined::Place,
        herd: &str,
        body: &Value,
        run: impl FnOnce() -> (Done, Option<Logged>),
    ) -> (Done, Option<Logged>) {
        // The refusal of one that can't be parsed holds only its sender's words.
        let Ok(request) = Request::parse(body) else {
            return run();
        };
        let typed = request.typed().into_iter().map(str::to_string).collect();
        let mut folders = vec![
            self.paths.state.clone(),
            self.paths.config_dir().to_path_buf(),
        ];
        folders.extend(crate::herd::published_repos(self.paths, place));
        let mut own = crate::herd::local_repos(self.paths);
        own.extend(self.paths.user_claude_dirs());
        own.push(self.paths.claude_json.clone());
        let answer = Rc::new(Answer::new(&self.authority, place, folders, own, typed));
        let (mut done, logged) = private_names::answering(&answer, || {
            // The herd's log has who sent it, and its definition.
            private_names::public(body["actor"]["device"].as_str().unwrap_or_default());
            private_names::public(&crate::herd_state::defined_text(
                self.authority.herds(),
                herd,
                &self.paths.home,
            ));
            run()
        });
        // The value stands in the herd's file, which its log holds, and its reader parses it.
        let is_value = matches!(request, Request::HerdGet { .. }) && done.code == 0;
        if !is_value {
            done.message = answer.told(&done.message);
        }
        (done, logged)
    }

    /// Runs `body`, a request in `herd`'s log, on this host.
    fn run(&self, log: &dyn HerdLog, herd: &str, body: &Value) -> (Done, Option<Logged>) {
        let request = match Request::parse(body) {
            Ok(request) => request,
            Err(why) => {
                let done = Done {
                    code: REFUSED,
                    message: why,
                    unreached: false,
                };
                return (done, None);
            }
        };
        let mut kept = Kept::default();
        let actor = match self.actor(body) {
            Ok(actor) => actor,
            Err(e) => {
                let done = Done {
                    code: 1,
                    message: format!("{e:#}"),
                    unreached: false,
                };
                return (done, None);
            }
        };
        let mut logged = None;
        let may_quote_a_command = request.may_quote_a_command();
        let ran = match request {
            Request::Tell { member, text } => self.tell(herd, &member, text, &actor, &mut kept),
            Request::Feed {
                dry_run,
                ready_timeout,
            } => {
                let op = broker::Op::Feed {
                    herd: herd.into(),
                    dry_run,
                    ready_timeout_secs: ready_timeout,
                };
                let arbiter = Arbiter { desk: self, log };
                self.op(&op, Some(actor.requester), Some(&arbiter), &mut kept)
            }
            Request::Reserve { member, card } => self
                .reserve(log, herd, &member, &card, &actor, &mut kept)
                .map(|(code, event)| {
                    logged = event;
                    code
                }),
            mail @ (Request::ShepherdTell { .. }
            | Request::ShepherdWithdraw { .. }
            | Request::ShepherdClaim { .. }
            | Request::ShepherdReply { .. }) => {
                self.shepherd_mail(log, herd, mail, &actor)
                    .map(|ran| match ran {
                        Ok((said, event)) => {
                            kept.0.push(said);
                            logged = Some(event);
                            0
                        }
                        Err(why) => {
                            kept.0.push(format!("refused: {why}"));
                            REFUSED
                        }
                    })
            }
            Request::Pause { reason } => self.pause(herd, reason.as_deref(), &mut kept),
            Request::Resume => self.resume(herd, &mut kept),
            Request::MarkRead => {
                kept.0.push(
                    "nothing to change on the host: each device keeps its own read place (D277)"
                        .into(),
                );
                Ok(0)
            }
            Request::HerdGet { key } => crate::herd::get(self.paths, herd, &key).map(|value| {
                kept.0.push(value);
                0
            }),
            member_verb @ (Request::Add { .. }
            | Request::Retire { .. }
            | Request::Release { .. }
            | Request::Restart { .. }
            | Request::Note { .. }
            | Request::Reap { .. }) => self.member_verb(herd, member_verb, &actor, &mut kept),
            host_verb => self
                .host_verb(herd, host_verb, &actor, &mut kept)
                .map(|(code, event)| {
                    logged = event;
                    code
                }),
        };
        let code = ran.unwrap_or_else(|e| match e.is::<MixedRuns>() {
            // Whose the name was is this machine's alone to know.
            true => {
                kept.0.push(format!(
                    "refused: this machine can't give a member of herd {herd} that name; pick \
                     another name, or another host"
                ));
                REFUSED
            }
            false => {
                kept.0.push(format!("{e:#}"));
                1
            }
        });
        let said = kept.0.join("\n");
        let done = Done {
            code,
            message: match may_quote_a_command {
                true => without_secrets(&said),
                false => said,
            },
            unreached: false,
        };
        (done, logged)
    }

    /// Writes a member's host's change to this machine's stores, or returns
    /// the event to log for one this machine keeps no file of.
    fn host_verb(
        &self,
        herd: &str,
        request: Request,
        actor: &Actor,
        kept: &mut Kept,
    ) -> Result<(i32, Option<Logged>)> {
        let entries = self.authority.ledger().entries()?;
        if let Some(why) = self.refusal(herd, &request, actor, &entries) {
            kept.0.push(format!("refused: {why}"));
            return Ok((REFUSED, None));
        }
        let mut authority = self.authority.clone();
        let marks = self.authority.mailboxes().marks();
        let event = |name, body: Value| Some(Logged { name, body });
        let logged = match request {
            Request::MemberSet { member, record } => {
                let ledger = authority.ledger_mut();
                match entries.contains_key(&member) {
                    true => drop(ledger.update(&member, &mut |r| {
                        // Feed records after_merge here, which the member's host never reads.
                        let same_run = r.created == record.created;
                        let merged_prs = match same_run && record.merged_prs.is_empty() {
                            true => std::mem::take(&mut r.merged_prs),
                            false => record.merged_prs.clone(),
                        };
                        let kept = r.after_merge.take().filter(|_| same_run);
                        let after_merge = record.after_merge.clone().or(kept);
                        *r = (*record).clone();
                        r.after_merge = after_merge;
                        r.merged_prs = merged_prs;
                        Ok(())
                    })?),
                    false => ledger.record(*record)?,
                }
                None
            }
            Request::MemberRemoved { member } => {
                // Another herd's of that name stays; this one's is gone already.
                if (entries.get(&member)).is_some_and(|r| r.herd.as_deref() == Some(herd)) {
                    authority.ledger_mut().remove(&member)?;
                }
                None
            }
            Request::MailboxAppend {
                member,
                index,
                entry,
            } => {
                let mailboxes = self.authority.mailboxes();
                if !mailboxes.append_unless(&member, &entry, &|held| held.len() != index)? {
                    let (held, _) = mailboxes.history(&member)?;
                    if held.get(index) != Some(&entry) {
                        bail!(
                            "{member}'s mailbox holds {} entries, so entry {index} can't be appended",
                            held.len()
                        );
                    }
                }
                None
            }
            Request::MarkSet { member, mark, text } => {
                marks.write(&member, &mark, &text)?;
                None
            }
            Request::MarkRemoved { member, mark } => {
                marks.remove(&member, &mark)?;
                None
            }
            Request::HandoffWritten { member, written_at } => event(
                "handoff",
                json!({"kind": "handoff.written", "member": member, "written_at": written_at, "actor": "host"}),
            ),
            Request::HandoffSetAside { member } => event(
                "handoff",
                json!({"kind": "handoff.set_aside", "member": member, "actor": "host"}),
            ),
            Request::PaneState {
                member,
                state,
                session,
            } => {
                let mut body = json!({"kind": "pane.state", "member": member, "state": state, "actor": "host"});
                if let Some(session) = session {
                    body["session"] = json!(session);
                }
                event("pane", body)
            }
            other => bail!("{} isn't a host verb", other.verb()),
        };
        Ok((0, logged))
    }

    /// Why `request`, a host verb, may not write here: only the device a
    /// member runs on writes it, whoever's device that is, and never as this machine.
    fn refusal(
        &self,
        herd: &str,
        request: &Request,
        actor: &Actor,
        entries: &BTreeMap<String, AgentRecord>,
    ) -> Option<String> {
        let verb = request.verb();
        let member = request.host_member()?;
        let Some(device) = actor.device.as_deref() else {
            return Some(format!(
                "a {verb} request must come from a member's host device"
            ));
        };
        let here = self.authority.ledger().host();
        if Some(device) == here {
            return Some(format!(
                "{device} is this machine; its members' stores are written here directly"
            ));
        }
        if let Request::MarkSet { mark, .. } | Request::MarkRemoved { mark, .. } = request
            && !is_mark_name(mark)
        {
            return Some(format!("{mark:?} isn't a mark name"));
        }
        let runs_on = |record: &AgentRecord| record.host.clone().or(here.map(str::to_string));
        if let Request::MemberSet { record, .. } = request {
            if let Err(e) = crate::spawn::validate_name(member) {
                return Some(format!("{e:#}"));
            }
            if record.name != member {
                return Some(format!("the record names {}, not {member}", record.name));
            }
            if record.herd.as_deref() != Some(herd) {
                return Some(format!("{member}'s record isn't of herd {herd}"));
            }
            if record.host.as_deref() != Some(device) {
                let host = runs_on(record).unwrap_or_else(|| "this machine".into());
                return Some(format!("{member}'s record runs on {host}, not {device}"));
            }
        }
        // Another herd's member is answered as one nobody has, as that herd may be private.
        let Some(stored) = entries
            .get(member)
            .filter(|r| r.herd.as_deref() == Some(herd))
        else {
            let takes_name =
                matches!(request, Request::MemberSet { .. }) && !entries.contains_key(member);
            return match takes_name || matches!(request, Request::MemberRemoved { .. }) {
                true => None,
                false => Some(format!("{member} isn't a member of herd {herd}")),
            };
        };
        if stored.host.as_deref() != Some(device) {
            let host = runs_on(stored).unwrap_or_else(|| "this machine".into());
            return Some(format!("{member} runs on {host}, not {device}"));
        }
        None
    }

    /// Runs `request`, which starts or ends a member, for an owner alone.
    fn member_verb(
        &self,
        herd: &str,
        request: Request,
        actor: &Actor,
        kept: &mut Kept,
    ) -> Result<i32> {
        if actor.role != Role::Owner {
            kept.0
                .push(format!("refused: only an owner may {}", request.verb()));
            return Ok(REFUSED);
        }
        let lead = match &request {
            Request::Retire { lead, .. }
            | Request::Release { lead, .. }
            | Request::Restart { lead, .. } => lead.clone(),
            _ => None,
        };
        let lead = lead.map(|name| ForLead {
            name,
            herd: herd.into(),
            elsewhere: true,
        });
        let member = match &request {
            Request::Retire { member, .. }
            | Request::Release { member, .. }
            | Request::Restart { member, .. }
            | Request::Note { member, .. }
            | Request::Reap { member, .. } => Some(member),
            _ => None,
        };
        let record = match member {
            Some(member) => match self.hosted_here(herd, member, kept)? {
                Some(record) => Some(record),
                None => return Ok(REFUSED),
            },
            None => None,
        };
        if let Request::Note { created, .. } | Request::Reap { created, .. } = &request
            && let (Some(meant), Some(record)) = (created, &record)
            && *meant != record.created
        {
            kept.0.push(format!(
                "refused: {} is a newer run, created {}, than the one created {meant}",
                record.name, record.created
            ));
            return Ok(REFUSED);
        }
        let op = match (request, record) {
            (Request::Note { member, text, .. }, _) => {
                let entry = Entry::new(SystemTime::now(), crate::report::Body::Note { text });
                self.authority.mailboxes().append(&member, &entry)?;
                return Ok(0);
            }
            (
                Request::Reap {
                    outcome, spawned, ..
                },
                Some(record),
            ) => {
                return Ok(self.reap(&record, outcome, spawned, kept));
            }
            (request, _) => request,
        };
        let op = match op {
            Request::Add {
                template,
                params,
                dry_run,
                ready_timeout,
            } => broker::Op::Add {
                herd: herd.into(),
                template,
                params,
                claude_args: vec![],
                dry_run,
                ready_timeout_secs: ready_timeout,
                // A request comes from another machine, so the human here is left where they are.
                no_focus: true,
                host: None,
            },
            Request::Retire {
                member,
                close,
                force,
                ..
            } => broker::Op::Retire {
                name: member,
                close,
                force,
                tab: None,
            },
            Request::Release {
                member,
                keep_branch,
                drop_branch,
                ..
            } => broker::Op::Release {
                name: member,
                keep_branch,
                drop_branch,
            },
            Request::Restart {
                member,
                force,
                resume_only,
                ..
            } => broker::Op::Restart {
                name: member,
                force,
                resume_only,
            },
            other => bail!("{} isn't a member verb", other.verb()),
        };
        if let Some(why) = lead.as_ref().and_then(|_| op.flag_refusal()) {
            kept.0.push(format!("refused: {why}"));
            return Ok(REFUSED);
        }
        self.op_for(lead, &op, Some(actor.requester.clone()), None, kept)
    }

    /// Retires `record`, which feed on the herd's host found finished as
    /// `outcome`, as that feed retires its own members. Unless the feed
    /// `spawned` a worker, asks about the failed unlocks left if this was the
    /// herd's last: the feed retries only its own host's.
    fn reap(&self, record: &AgentRecord, outcome: Outcome, spawned: bool, kept: &mut Kept) -> i32 {
        let mut authority = self.authority.clone();
        let a = &self.authority;
        let reaping = crate::feed::Reaping {
            herdr: self.herdr,
            procs: self.procs,
            shepherd: a.shepherd(),
            mailboxes: a.mailboxes(),
            claude_dir: self.claude_dir.as_deref(),
            lfs: self.lfs,
            paths: self.paths,
            guard: &crate::sandbox::Guard::new(self.paths.clone(), None),
            own_pane: None,
        };
        let mut out = vec![];
        let ledger = authority.ledger_mut();
        let (retired, freed) =
            crate::feed::retire_finished(&reaping, ledger, record, outcome, &mut out);
        let code = match retired {
            Ok(()) => 0,
            Err(e) => {
                out.push(format!("error: {e:#}"));
                1
            }
        };
        out.extend(freed);
        if !spawned {
            out.extend(crate::lfs_lock::ask_if_drained(
                self.lfs,
                &self.paths.state,
                a.mailboxes(),
                &*ledger,
                &record.repo,
                record.herd.as_deref().unwrap_or_default(),
            ));
        }
        kept.0.push(out.join("; "));
        code
    }

    /// `member`'s record when it is of `herd` and runs on this machine; else
    /// `None`, with the refusal kept.
    fn hosted_here(
        &self,
        herd: &str,
        member: &str,
        kept: &mut Kept,
    ) -> Result<Option<AgentRecord>> {
        let entries = self.authority.ledger().entries()?;
        let Some(record) = entries
            .get(member)
            .filter(|record| record.herd.as_deref() == Some(herd))
        else {
            kept.0
                .push(format!("refused: {member} isn't a member of herd {herd}"));
            return Ok(None);
        };
        let here = self.authority.ledger().host();
        if let Some(elsewhere) = record.hosted_elsewhere(here) {
            let here = here.unwrap_or("this machine");
            kept.0
                .push(format!("refused: {member} runs on {elsewhere}, not {here}"));
            return Ok(None);
        }
        Ok(Some(record.clone()))
    }

    fn tell(
        &self,
        herd: &str,
        member: &str,
        text: String,
        actor: &Actor,
        kept: &mut Kept,
    ) -> Result<i32> {
        let Some(record) = self.hosted_here(herd, member, kept)? else {
            return Ok(REFUSED);
        };
        let here = self.authority.ledger().host();
        if let Some(elsewhere) = record.hosted_elsewhere(here) {
            let here = here.unwrap_or("this machine");
            kept.0
                .push(format!("refused: {member} runs on {elsewhere}, not {here}"));
            return Ok(REFUSED);
        }
        let may_steer = match self.people {
            People::Local => actor.may_steer(&record, &self.people()?),
            People::Remote => actor.role == Role::Owner,
        };
        if record.attended.is_some() && !may_steer {
            let starter = starter_name(&record, self.paths.config_dir());
            let who = match self.people {
                People::Local => format!("{starter} or an owner"),
                People::Remote => "an owner".into(),
            };
            kept.0.push(format!(
                "refused: {member} is attended by {starter}; only {who} may tell it"
            ));
            return Ok(REFUSED);
        }
        let op = broker::Op::Tell {
            name: member.into(),
            text,
        };
        self.op(&op, Some(actor.requester.clone()), None, kept)
    }

    fn people(&self) -> Result<Vec<Person>> {
        let trust = Trust::at(self.paths.config_dir().join("authority"));
        Ok(trust
            .people()?
            .into_iter()
            .map(|view| view.person)
            .collect())
    }

    /// Who sent `body`: the `actor` `serve` stamped on it from the token. A
    /// request with none was written on the host, as its own person, an
    /// owner. One through a remote authority runs in the role its authority
    /// stamped, an operator's when that isn't one this host knows, whatever
    /// that authority's people list says. The list only names the sender; one
    /// it doesn't hold goes under the host's name but no person of the host's.
    fn actor(&self, body: &Value) -> Result<Actor> {
        let id = body["actor"]["person"].as_str();
        let device = body["actor"]["device"].as_str().map(str::to_string);
        if body["actor"].is_null() {
            return Ok(Actor {
                requester: Asker::host(self.paths.config_dir()),
                person: None,
                role: Role::Owner,
                device,
            });
        }
        let Some(id) = id.filter(|_| self.people == People::Local) else {
            let role = serde_json::from_value(body["actor"]["role"].clone());
            let config_dir = self.paths.config_dir().to_path_buf();
            let person = id.map(str::to_string);
            let id = person.clone();
            return Ok(Actor {
                requester: Asker::lazily(move || {
                    Requester::through_remote(&config_dir, id.as_deref())
                }),
                person,
                role: role.unwrap_or(Role::Operator),
                device,
            });
        };
        let people = self.people()?;
        let person = people
            .iter()
            .find(|p| p.id == id)
            .ok_or_else(|| anyhow!("no person has ID {id}, which sent the request"))?;
        Ok(Actor {
            requester: Requester::of(person).into(),
            person: Some(person.id.clone()),
            role: person.role,
            device,
        })
    }

    fn pause(&self, herd: &str, reason: Option<&str>, kept: &mut Kept) -> Result<i32> {
        let paused = self.authority.paused();
        let herds = pause::Herds::One(herd);
        let done = pause::pause(self.paths, paused, herds, reason, SystemTime::now())?;
        // The reason, which an earlier pause may have given, is published with it.
        let held = paused.read(herd).pause().and_then(|pause| pause.reason);
        private_names::public(&held.unwrap_or_default());
        kept.0.extend(done.lines);
        Ok(done.code)
    }

    fn resume(&self, herd: &str, kept: &mut Kept) -> Result<i32> {
        let a = &self.authority;
        let done = pause::resume(
            self.paths,
            a.paused(),
            a.ledger(),
            a.mailboxes(),
            &a.watch_locks(),
            a.handoffs(),
            pause::Herds::One(herd),
        )?;
        kept.0.extend(done.lines);
        Ok(done.code)
    }

    /// Grants `member`'s name to the device that sent the request, logging
    /// its reservation, unless another holds it (D369 item 1).
    fn reserve(
        &self,
        log: &dyn HerdLog,
        herd: &str,
        member: &str,
        card: &str,
        actor: &Actor,
        kept: &mut Kept,
    ) -> Result<(i32, Option<Logged>)> {
        let Some(device) = actor.device.as_deref() else {
            kept.0
                .push("refused: a reserve request must come from a device".into());
            return Ok((REFUSED, None));
        };
        if let Err(e) = crate::spawn::validate_name(member) {
            kept.0.push(format!("refused: {e:#}"));
            return Ok((REFUSED, None));
        }
        let now = SystemTime::now();
        let taken = match (
            self.holder(log, member, Some(device), now)?,
            Grants::of(self.paths)?,
        ) {
            (Some(holder), _) => Err(holder),
            // On disk here before it is answered, for this machine's own feed.
            (None, Some(grants)) => {
                let asks = Asks::Device(device);
                grants.take(self.authority.ledger(), herd, member, card, asks, now)?
            }
            (None, None) => Ok(humantime::format_rfc3339_seconds(now).to_string()),
        };
        let at = match taken {
            Ok(at) => at,
            Err(holder) => {
                private_names::public(&holder);
                kept.0.push(reserved_by(member, &holder));
                return Ok((REFUSED, None));
            }
        };
        kept.0.push(format!("reserved {member} for {device}"));
        let body = json!({"kind": "reservation", "member": member, "card": card, "host": device, "at": at});
        Ok((
            0,
            Some(Logged {
                name: "reservation",
                body,
            }),
        ))
    }

    /// Sends, withdraws, claims or answers a message for `herd`'s shepherd (D409):
    /// what to say and the event to log, or why it is refused.
    fn shepherd_mail(
        &self,
        log: &dyn HerdLog,
        herd: &str,
        request: Request,
        actor: &Actor,
    ) -> Result<Result<(String, Logged), String>> {
        if self.people == People::Remote && shepherd_mail::PHONE_VERBS.contains(&request.verb()) {
            return Ok(Err(format!(
                "{herd}'s host publishes it to a remote authority, which takes no message to its \
                 shepherd, or withdrawal of one, as a request"
            )));
        }
        let Some(device) = actor.device.as_deref() else {
            return Ok(Err(format!("a {} must come from a device", request.verb())));
        };
        if !self.authority.herds().defines(herd)? {
            return Ok(Err(format!("no herd {herd} on this authority")));
        }
        let Some(key) = crate::herd::shepherd_key(self.paths, herd) else {
            return Ok(Err(format!("{herd}'s file can't be read for its shepherd")));
        };
        let shepherd = crate::context::shepherd_named(key.as_deref());
        private_names::public(&shepherd);
        let messages = match log.snapshot(herd) {
            Ok(snapshot) => shepherd_mail::messages(&snapshot.state),
            Err(e) => return Err(anyhow!(e).context(format!("read herd {herd}"))),
        };
        let state_of = |seq: u64| match messages.iter().find(|m| m.seq == seq) {
            None => Err(format!("{herd} holds no message {seq}")),
            Some(m) => Ok(&m.state),
        };
        let withdrawn = |seq: u64| Err(format!("{herd}/{seq} was withdrawn"));
        let waiting = |seq: u64| match state_of(seq)? {
            State::Waiting => Ok(()),
            State::Read { host } | State::Replied { host } => {
                private_names::public(host);
                Err(format!("{herd}/{seq} was read on {host}"))
            }
            State::Withdrawn => withdrawn(seq),
        };
        let claimed = |seq: u64| match state_of(seq)? {
            State::Read { .. } | State::Replied { .. } => Ok(()),
            State::Waiting => Err(format!(
                "{herd}/{seq} isn't claimed yet; a watch claims it before you reply"
            )),
            State::Withdrawn => withdrawn(seq),
        };
        let kept_by_sender = |does: &str| -> Result<Result<(), String>> {
            let setting = crate::herd::keeper(self.paths, herd)?;
            let config_dir = self.paths.config_dir();
            let roster = match self.people {
                People::Local => Roster::read(config_dir)?,
                // Without its people this host can't tell the keeper's devices from another's.
                People::Remote => match Roster::hosted(config_dir) {
                    Ok(roster) => roster,
                    Err(e) => {
                        return Ok(Err(format!("who keeps {herd} can't be told: {e:#}")));
                    }
                },
            };
            let keeper = roster.acting_keeper(setting.as_deref());
            if keeper.is_some_and(|p| actor.person.as_ref() == Some(&p.id)) {
                return Ok(Ok(()));
            }
            let keeper = keeper.map_or("its keeper", |p| &p.name);
            private_names::public(keeper);
            Ok(Err(format!(
                "{keeper} keeps {herd}, so only their devices {does} its messages"
            )))
        };
        let named = |sender: &str| match sender == shepherd {
            true => Ok(()),
            false => Err(format!("{herd} is {shepherd}'s, not {sender}'s")),
        };
        let at = humantime::format_rfc3339_seconds(SystemTime::now()).to_string();
        let owner = actor.role == Role::Owner;
        Ok(match request {
            Request::ShepherdTell { .. } | Request::ShepherdWithdraw { .. } if !owner => {
                Err("only an owner sends the shepherd a message".into())
            }
            Request::ShepherdTell { text, about } => {
                if let Some(about) = &about
                    && !self.authority.herds().defines(about).unwrap_or(false)
                {
                    return Ok(Err(format!("no herd {about} on this authority")));
                }
                if shepherd_mail::too_many_wait(&messages) {
                    return Ok(Err(format!(
                        "{herd} already holds {} messages that no shepherd has read; withdraw one first",
                        shepherd_mail::MOST_WAITING
                    )));
                }
                let body = json!({
                    "kind": shepherd_mail::SENT, "from": actor.requester.get().name, "at": at,
                    "about": about, "text": text,
                });
                let name = "shepherd-message";
                Ok((format!("waiting for {shepherd}"), Logged { name, body }))
            }
            Request::ShepherdWithdraw { message } => waiting(message).map(|()| {
                let body = json!({"kind": shepherd_mail::WITHDRAWN, "message": message, "at": at});
                let name = "shepherd-withdrawn";
                (format!("withdrew {herd}/{message}"), Logged { name, body })
            }),
            Request::ShepherdClaim {
                message,
                shepherd: claimer,
            } => kept_by_sender("read")?
                .and_then(|()| named(&claimer))
                .and_then(|()| waiting(message))
                .map(|()| {
                    let body = json!({
                        "kind": shepherd_mail::CLAIMED, "message": message, "host": device, "at": at,
                    });
                    let name = "shepherd-claimed";
                    (
                        format!("claimed {herd}/{message} for {device}"),
                        Logged { name, body },
                    )
                }),
            Request::ShepherdReply {
                message,
                shepherd: replier,
                text,
            } => kept_by_sender("reply to")?
                .and_then(|()| named(&replier))
                .and_then(|()| claimed(message))
                .map(|()| {
                    let body = json!({
                        "kind": shepherd_mail::REPLIED, "message": message, "from": shepherd,
                        "host": device, "at": at, "text": text,
                    });
                    let name = "shepherd-replied";
                    (
                        format!("replied to {herd}/{message}"),
                        Logged { name, body },
                    )
                }),
            other => bail!("{} isn't about the shepherd's messages", other.verb()),
        })
    }

    /// Whether the event `body`, logged as `write_id` at `seq`, did what its
    /// request was answered with; else the code and message to answer instead.
    /// Between a claim's check and its event, a cloud authority may have
    /// logged a withdrawal, or another machine may have taken the herd over.
    fn took_effect(
        &self,
        log: &dyn HerdLog,
        herd: &str,
        seq: u64,
        write_id: &str,
        body: &Value,
    ) -> Result<Result<(), (i32, String)>> {
        let kind = body["kind"].as_str().unwrap_or_default();
        if ![shepherd_mail::CLAIMED, shepherd_mail::REPLIED].contains(&kind) {
            return Ok(Ok(()));
        }
        let state = match log.snapshot(herd) {
            Ok(snapshot) => snapshot.state,
            Err(e) => return Err(anyhow!(e).context(format!("read herd {herd}"))),
        };
        let event = Event {
            seq,
            write_id: write_id.into(),
            body: body.clone(),
        };
        let counted = shepherd_mail::counted(&state, herd, &event);
        Ok(counted.map_err(|why| (REFUSED, format!("refused: {why}"))))
    }

    /// Sends the `shepherd_reply` notification of `logged`, when request
    /// `seq` logged a reply. It leaves the reply's text out, since the
    /// notify command may go through an outside service (D409 item 8).
    fn notify_of_reply(&self, log: &dyn HerdLog, herd: &str, seq: u64, logged: &Value) {
        if logged["kind"] != shepherd_mail::REPLIED {
            return;
        }
        let messages = log
            .snapshot(herd)
            .map(|s| shepherd_mail::messages(&s.state));
        let answered = messages.unwrap_or_default().into_iter();
        let about = { answered }
            .find(|m| logged["message"] == m.seq)
            .and_then(|m| m.about);
        let waiting = Waiting {
            herd: about,
            member: logged["from"].as_str().unwrap_or_default().into(),
            kind: notify::Kind::ShepherdReply,
            text: match self.people {
                People::Local => "replied on the phone page".into(),
                People::Remote => "replied on the herd's page".into(),
            },
            at: Some(format!("{herd}/{seq}")),
        };
        let config = self.paths.config_dir().join("config.toml");
        (self.notify)(&[waiting], &config, self.authority.mailboxes());
    }

    /// Who holds `member`'s name at `now`: its unreleased record's host, else
    /// a reservation's in any herd. `device`'s own never holds it, and with no
    /// `device` this host's holds it only while live.
    fn holder(
        &self,
        log: &dyn HerdLog,
        member: &str,
        device: Option<&str>,
        now: SystemTime,
    ) -> Result<Option<String>> {
        let ledger = self.authority.ledger();
        let entries = ledger.entries()?;
        if let Some(record) = entries.get(member).filter(|r| r.released_at.is_none()) {
            let host = record.host.as_deref().or(ledger.host());
            return Ok(Some(host.unwrap_or("the herd's host").into()));
        }
        let holds = |reserved: &crate::herd_state::Reservation| match device {
            Some(device) => reserved.host != device,
            None => reserved.live || Some(reserved.host) != ledger.host(),
        };
        for herd in log.herds().map_err(|e| anyhow!(e).context("list herds"))? {
            let state = log
                .snapshot(&herd)
                .map_err(|e| anyhow!(e).context(format!("read herd {herd}")))?
                .state;
            let reserved = crate::herd_state::reservation(&state, member, now).filter(holds);
            if let Some(reserved) = reserved {
                return Ok(Some(reserved.holder()));
            }
        }
        // What this machine's feed took by itself may not be in a log yet.
        match Grants::of(self.paths)? {
            Some(grants) => grants.holder(ledger, member, now, &holds),
            None => Ok(None),
        }
    }

    fn op(
        &self,
        op: &broker::Op,
        requester: Option<Asker>,
        reserve: Option<&dyn crate::feed::Reserve>,
        kept: &mut Kept,
    ) -> Result<i32> {
        self.op_for(None, op, requester, reserve, kept)
    }

    /// Runs `op` with the reach of `lead`, whose broker asked for it, or with an owner's.
    fn op_for(
        &self,
        lead: Option<ForLead>,
        op: &broker::Op,
        requester: Option<Asker>,
        reserve: Option<&dyn crate::feed::Reserve>,
        kept: &mut Kept,
    ) -> Result<i32> {
        let mut authority = self.authority.clone();
        let a = self.authority.clone();
        let mut ctx = broker::Ctx {
            herdr: self.herdr,
            ledger: authority.ledger_mut(),
            shepherd: a.shepherd(),
            mailboxes: a.mailboxes(),
            handoffs: a.handoffs(),
            paused: a.paused(),
            locks: a.locks(),
            gates: a.gates(),
            paths: self.paths,
            procs: self.procs,
            claude_dir: self.claude_dir.clone(),
            caller: broker::Caller {
                pane: None,
                socket: None,
                lineage: vec![],
                workspace: None,
                process: self.process,
                lead,
                requested: None,
                requester,
            },
            live: self.live,
            backgrounded: self.backgrounded,
            spawn_waiter: self.spawn_waiter,
            prs: self.prs,
            lfs: self.lfs,
            elsewhere: None,
            reserve,
        };
        broker::run(&mut ctx, None, op, kept)
    }
}

/// The refusal of a reserve for `member`, whose name `holder` holds.
pub(crate) fn reserved_by(member: &str, holder: &str) -> String {
    format!("refused: {member} is reserved by {holder}")
}

/// The holder a [`reserved_by`] refusal for `member` names, if `message` is one.
pub(crate) fn holder_named(member: &str, message: &str) -> Option<String> {
    let holder = message.strip_prefix(&format!("refused: {member} is reserved by "))?;
    Some(holder.to_string())
}

/// Reserves for a feed this runner runs, which no reserve request can
/// interleave with, and no other feed of this herd here, so it logs none: the member's record holds its name once
/// it starts. This machine's own label's reservations hold too, as another of
/// its feeds may be starting that name.
struct Arbiter<'a> {
    desk: &'a Desk<'a>,
    log: &'a dyn HerdLog,
}

impl crate::feed::Reserve for Arbiter<'_> {
    fn reserve(&self, _herd: &str, member: &str, _card: &str) -> Result<(Reserved, CheckedBy)> {
        let held = self
            .desk
            .holder(self.log, member, None, SystemTime::now())?;
        let reserved = match held {
            Some(host) => Reserved::HeldBy(host),
            None => Reserved::Granted,
        };
        Ok((reserved, CheckedBy::Authority))
    }
}

/// The person who sent a request, as the host's trust knows them now.
struct Actor {
    /// Looked up only by a request that names them, as it may wait on a remote authority.
    requester: Asker,
    /// The ID its authority stamped on the request, if any.
    person: Option<String>,
    role: Role,
    /// The device its authority stamped on the request, if any.
    device: Option<String>,
}

impl Actor {
    /// Whether this person may tell or retire `record`, an attended member:
    /// they started it, or they are an owner (D278 item 4).
    fn may_steer(&self, record: &AgentRecord, people: &[Person]) -> bool {
        let started_by = match &record.started_by {
            Some(started_by) => Some(started_by.person.as_str()),
            None => owner(people).map(|p| p.id.as_str()),
        };
        self.role == Role::Owner || {
            let sender = self.requester.get().person.as_deref();
            sender.is_some() && sender == started_by
        }
    }
}

/// Whether `mark` names a member's mark file and nothing beside it.
fn is_mark_name(mark: &str) -> bool {
    let reserved = mark == "jsonl" || mark.ends_with(".lock") || mark.ends_with(".new");
    !reserved
        && !mark.starts_with('.')
        && !mark.contains("..")
        && !mark.is_empty()
        && mark
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// A member with no `started_by` is the host's owner person's.
fn owner(people: &[Person]) -> Option<&Person> {
    people
        .iter()
        .find(|p| p.role == Role::Owner && p.removed_at.is_none())
}

/// The name of the person who started `record`.
fn starter_name(record: &AgentRecord, config_dir: &std::path::Path) -> String {
    match &record.started_by {
        Some(started_by) => started_by.name.clone(),
        None => Requester::host(config_dir).name,
    }
}

/// A request's output, one line per `out` or `err`, in the order made.
#[derive(Default)]
struct Kept(Vec<String>);

impl broker::Sink for Kept {
    fn out(&mut self, text: &str) {
        self.0.push(text.into());
    }

    fn err(&mut self, text: &str) {
        self.0.push(text.into());
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use serde_json::{Value, json};

    use super::*;
    use crate::herd_log::{Follow, Followed, InProcessLog};
    use crate::herdr::fake::FakeHerdr;
    use crate::report::{Body, Kind};
    use crate::subagent_view::screens::MAIN_VIEW;
    use crate::test_fakes::RemoteAuthority;

    const PANE: &str = "w9:p9";
    const GRILL_PANE: &str = "w9:p8";

    struct Host {
        dir: tempfile::TempDir,
        paths: Paths,
        herdr: FakeHerdr,
        log: Arc<InProcessLog>,
    }

    impl Host {
        /// Herd `alpha` with live member `lh-1`, and herd `beta` with none.
        fn new() -> Host {
            let dir = tempfile::tempdir().unwrap();
            let mut authority = EmbeddedAuthority::at(dir.path());
            let repo = dir.path().join("repo");
            std::fs::create_dir_all(repo.join(".git")).unwrap();
            let definition = format!(
                "repo = {:?}\n\
                 [template.pr]\nparams = [\"number\"]\nname = \"pr-{{number}}\"\nprompt = \"review {{number}}\"\n\
                 [queue]\ntemplate = \"pr\"\nsource = \"true\"\nmax = 2\n",
                repo.to_str().unwrap()
            );
            for herd in ["alpha", "beta"] {
                authority
                    .herds()
                    .create(herd, &definition, &[], &|| Ok(()))
                    .unwrap();
            }
            authority
                .ledger_mut()
                .record(member("lh-1", "alpha"))
                .unwrap();
            let herdr = FakeHerdr::new(&[("w9", "desk")])
                .with_agent("lh-1")
                .with_live_agent(Some("grill-1"), None, GRILL_PANE);
            herdr.set_screen(PANE, MAIN_VIEW);
            herdr.set_screen(GRILL_PANE, MAIN_VIEW);
            Host {
                paths: Paths::under(dir.path()),
                dir,
                herdr,
                log: Arc::new(InProcessLog::new(crate::herd_state::fold)),
            }
        }

        fn desk(&self) -> Desk<'_> {
            Desk {
                authority: EmbeddedAuthority::at(self.dir.path()),
                paths: &self.paths,
                herdr: &self.herdr,
                procs: &crate::process::ProcFs,
                process: me(),
                claude_dir: None,
                live: |session| session.to_string(),
                backgrounded: |_, _| None,
                spawn_waiter: |_, _| Ok(()),
                prs: &NO_PRS,
                lfs: &crate::lfs_lock::GitLfs,
                people: People::Local,
                notify: |_, _, _| {},
            }
        }

        fn send(&self, herd: &str, write_id: &str, body: Value) {
            self.log.append(herd, write_id, body).unwrap();
        }

        fn pass(&self, requests: &mut Requests) {
            let failed = requests.pass(&*self.log, &self.desk());
            assert!(failed.is_empty(), "{failed:?}");
        }

        /// Each `request.done` in `herd`'s log, with the write ID the authority gave it.
        fn dones(&self, herd: &str) -> Vec<(String, Value)> {
            self.log
                .read_after(herd, 0)
                .unwrap()
                .into_iter()
                .filter(|e| e.body["kind"] == "request.done")
                .map(|e| (e.write_id, e.body))
                .collect()
        }

        fn follows(&self) -> impl Fn(&str, u64) -> Box<dyn Follow> + use<> {
            let log = self.log.clone();
            move |herd, cursor| {
                Box::new(Polling {
                    log: log.clone(),
                    herd: herd.into(),
                    cursor,
                })
            }
        }

        fn state(&self) -> &Path {
            self.dir.path()
        }

        fn is_paused(&self, herd: &str) -> bool {
            let paused = self.desk().authority.paused().read(herd);
            paused.pause().is_some()
        }
    }

    const NO_PRS: crate::github::fake::FakePrs =
        crate::github::fake::FakePrs(Ok(crate::github::PrLookup::None));

    fn me() -> Process {
        let pid = std::process::id();
        let start = crate::process::ProcFs.start(pid).unwrap();
        Process { pid, start }
    }

    fn member(name: &str, herd: &str) -> crate::ledger::AgentRecord {
        serde_json::from_value(json!({
            "name": name, "pane_id": PANE, "session_id": null, "repo": "/r",
            "worktree": null, "workspace": "w9", "prompt": null, "prompt_sent": true,
            "created": "2026-12-17T00:00:00Z", "herd": herd,
        }))
        .unwrap()
    }

    #[test]
    fn a_tell_sent_twice_with_one_write_id_prompts_once_and_is_done_once() {
        let host = Host::new();
        let tell = json!({"kind": "request", "verb": "tell", "member": "lh-1", "text": "rebase"});
        host.send("alpha", "laptop-1", tell.clone());
        host.send("alpha", "laptop-1", tell);
        let mut requests = Requests::new(Writer::Authority, None);
        host.pass(&mut requests);
        host.pass(&mut requests);
        assert_eq!(
            host.herdr.prompts(),
            [("lh-1".to_string(), "rebase".to_string())]
        );
        assert_eq!(
            host.dones("alpha"),
            [(
                "authority:done-1".to_string(),
                json!({
                    "kind": "request.done", "request": 1, "verb": "tell",
                    "code": 0, "message": "told lh-1; it's working",
                })
            )]
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_answer_cuts_a_private_folder_claudes_own_are_in_where_no_mark_does() {
        let mut host = Host::new();
        let (root, config) = (host.dir.path(), host.dir.path().join("config"));
        let place = crate::joined::Place::of(&root.join("state"), &config, Some(&[3; 32]));
        std::fs::create_dir_all(config.join("herds")).unwrap();
        std::fs::write(config.join("herds/topsecret.toml"), "repo = \"/r\"\n").unwrap();
        host.paths.home = "/srv/topsecret/me".into();
        host.paths.claude_config_dir = Some("/srv/topsecret/moved".into());
        host.paths.claude_json = "/srv/topsecret/claude.json".into();
        let tell = json!({"kind": "request", "verb": "tell", "member": "lh-1", "text": "x"});

        let said = [
            "/srv/topsecret/me/.claude",
            "/srv/topsecret/moved",
            "/srv/topsecret/claude.json",
        ]
        .map(|path| {
            let run = || {
                let done = Done {
                    code: 1,
                    message: format!("read {path}: denied"),
                    unreached: false,
                };
                (done, None)
            };
            let desk = host.desk();
            let (done, _) = desk.naming_nothing_private(&place, "alpha", &tell, run);
            done.message
        });

        assert_eq!(
            said,
            [
                "read /srv/[private]/me/.claude: denied",
                "read /srv/[private]/moved: denied",
                "read /srv/[private]/claude.json: denied",
            ]
        );
    }

    fn tell_to(host: &str, text: &str) -> Value {
        json!({"kind": "request", "verb": "tell", "member": "lh-1", "text": text, "host": host})
    }

    #[test]
    fn the_runner_answers_a_request_addressed_to_its_own_label_and_leaves_another_hosts_alone() {
        let host = Host::new();
        std::fs::write(host.state().join("config.toml"), "host = \"desk\"\n").unwrap();
        host.send("alpha", "phone-1", tell_to("laptop", "for the laptop"));
        host.send("alpha", "phone-2", tell_to("desk", "for the desk"));
        let mut requests = Requests::new(Writer::Authority, None);
        host.pass(&mut requests);
        host.pass(&mut requests);
        assert_eq!(
            host.herdr.prompts(),
            [("lh-1".to_string(), "for the desk".to_string())]
        );
        assert_eq!(
            host.dones("alpha"),
            [(
                "authority:done-2".to_string(),
                json!({
                    "kind": "request.done", "request": 2, "verb": "tell",
                    "code": 0, "message": "told lh-1; it's working",
                    "actor": {"device": "desk"},
                })
            )]
        );
    }

    /// `host`'s machine joined as `laptop`, sharing what `shared` lists of its herds.
    fn sharing(host: &Host, shared: &str) -> Sharing {
        let url = "https://cloud.example:443";
        let config = format!("authority = \"{url}\"\nhost = \"laptop\"\n[shared]\n{shared}\n");
        std::fs::write(host.dir.path().join("config.toml"), config).unwrap();
        Sharing {
            config_dir: host.dir.path().into(),
            state: host.dir.path().into(),
            url: url.into(),
            key: [0; 32],
            device: "laptop".into(),
            hosted: None,
            serving: None,
        }
    }

    fn sharing_requests(host: &Host, sharing: &Sharing) -> Requests {
        let laptop = Writer::Device("laptop".into());
        Requests::new(laptop, Some(host.dir.path().join("places"))).sharing(Some(sharing.clone()))
    }

    fn published(host: &Host, herd: &str, write_id: &str) {
        let defined =
            json!({"kind": "herd.defined", "definition": "repo = \"/r\"\n", "prompts": {}});
        host.send(herd, write_id, defined);
    }

    fn pause_request() -> Value {
        json!({"kind": "request", "verb": "pause"})
    }

    #[test]
    fn a_request_in_the_log_of_a_private_herd_never_runs_even_once_the_herd_is_shared() {
        let host = Host::new();
        let shares = sharing(&host, "alpha = true");
        let mut requests = sharing_requests(&host, &shares);
        host.send("beta", "phone-1", pause_request());
        host.pass(&mut requests);
        assert_eq!(host.dones("beta"), []);

        sharing(&host, "alpha = true\nbeta = \"2026-12-20T00:00:00Z\"");
        host.pass(&mut requests);
        published(&host, "beta", "laptop-sync-2");
        host.pass(&mut requests);
        assert_eq!(host.dones("beta"), []);
        assert!(!host.is_paused("beta"));

        host.send("beta", "phone-2", pause_request());
        host.pass(&mut requests);
        assert_eq!(host.dones("beta").len(), 1);
        assert!(host.is_paused("beta"), "{:?}", host.dones("beta"));
    }

    /// `host`'s machine running `serve`, whose `[shared]` lists `shared`.
    fn serving(host: &Host, shared: &str) -> Sharing {
        let config = format!("host = \"desk\"\nshared_on = \"serve\"\n[shared]\n{shared}\n");
        std::fs::write(host.dir.path().join("config.toml"), config).unwrap();
        let serving = crate::share::Serving::new(host.dir.path());
        assert_eq!(serving.convert(&*host.log).unwrap(), None);
        Sharing::served(host.dir.path(), "desk".into(), Arc::new(serving))
    }

    #[test]
    fn serve_runs_a_shared_herds_requests_and_what_it_left_unanswered_but_no_private_ones() {
        let host = Host::new();
        let shares = serving(&host, "alpha = \"2026-12-20T00:00:00Z\"");
        let requests = || Requests::new(Writer::Authority, None).sharing(Some(shares.clone()));
        for herd in ["alpha", "beta"] {
            published(&host, herd, "authority:adopt-1");
            host.send(herd, "phone-1", pause_request());
        }

        let mut running = requests();
        host.pass(&mut running);
        assert!(host.is_paused("alpha") && !host.is_paused("beta"));
        assert_eq!(host.dones("beta"), []);

        serving(&host, "alpha = true\nbeta = true");
        host.pass(&mut running);
        assert_eq!(host.dones("beta"), [], "sent before the share");
        host.send("beta", "phone-2", pause_request());
        host.pass(&mut running);
        assert!(host.is_paused("beta"));
        assert_eq!(host.dones("alpha").len(), 1, "run again");
    }

    #[test]
    fn a_request_a_private_herds_log_held_never_runs_when_it_is_shared_while_serve_is_down() {
        let host = Host::new();
        let served = |shared| {
            let shares = serving(&host, shared);
            host.pass(&mut Requests::new(Writer::Authority, None).sharing(Some(shares)));
        };
        published(&host, "beta", "authority:adopt-1");
        host.send("beta", "phone-1", pause_request());
        served("alpha = true");

        served("alpha = true\nbeta = true");
        assert!(!host.is_paused("beta"));

        // One sent while it is shared waits for the next start.
        host.send("beta", "phone-2", pause_request());
        served("alpha = true\nbeta = true");
        assert!(host.is_paused("beta"));
    }

    #[test]
    fn a_private_herds_old_requests_never_run_though_how_far_they_went_once_failed_to_save() {
        for saved_before_shared in [true, false] {
            let host = Host::new();
            let shares = serving(&host, "alpha = true");
            let requests = || Requests::new(Writer::Authority, None).sharing(Some(shares.clone()));
            let mut running = requests();
            host.pass(&mut running);
            // A folder there fails each write, and is made only once the file was read.
            let file = Requests::passed_over_file(&shares.state);
            std::fs::create_dir_all(&file).unwrap();
            published(&host, "beta", "authority:adopt-1");
            host.send("beta", "phone-1", pause_request());
            let failed = running.pass(&*host.log, &host.desk());
            assert!(
                failed.iter().any(|f| f.contains("passed over")),
                "{failed:?}"
            );

            if saved_before_shared {
                std::fs::remove_dir(&file).unwrap();
                host.pass(&mut running);
                assert!(file.is_file(), "never written again");
                serving(&host, "alpha = true\nbeta = true");
            } else {
                serving(&host, "alpha = true\nbeta = true");
                running.pass(&*host.log, &host.desk());
                assert!(!host.is_paused("beta"), "run in the same process");
                std::fs::remove_dir(&file).unwrap();
                host.pass(&mut running);
                assert!(file.is_file(), "never written again");
            }
            host.pass(&mut requests());
            assert!(!host.is_paused("beta"), "run after a restart");
        }
    }

    #[test]
    fn a_devices_requests_never_run_on_the_herd_here_that_takes_over_its_name() {
        for answered in [false, true] {
            let host = Host::new();
            published(&host, "beta", "laptop-adopt-1");
            let shares = serving(&host, "alpha = true");
            let requests = || Requests::new(Writer::Authority, None).sharing(Some(shares.clone()));
            let mut running = requests();
            host.pass(&mut running);
            host.send("beta", "phone-1", pause_request());
            let seq = host.log.snapshot("beta").unwrap().cursor;
            if answered {
                let done =
                    json!({"kind": "request.done", "request": seq, "code": 0, "message": ""});
                host.send("beta", &format!("laptop-done-{seq}"), done);
            }
            host.pass(&mut running);
            host.send("beta", "laptop-sync-9", json!({"kind": "herd.removed"}));
            serving(&host, "alpha = true\nbeta = true");
            host.pass(&mut running);
            published(&host, "beta", "authority:sync-10");
            host.pass(&mut running);
            host.pass(&mut running);
            host.pass(&mut requests());
            assert!(!host.is_paused("beta"), "answered: {answered}");

            host.send("beta", "phone-2", pause_request());
            host.pass(&mut running);
            assert!(host.is_paused("beta"), "answered: {answered}");
        }
    }

    #[test]
    fn a_herd_no_longer_shared_gets_no_answer_and_shared_again_skips_what_came_meanwhile() {
        let host = Host::new();
        let shares = sharing(&host, "alpha = true");
        let mut requests = sharing_requests(&host, &shares);
        published(&host, "alpha", "laptop-adopt-1");
        host.pass(&mut requests);

        sharing(&host, "beta = true");
        host.send("alpha", "phone-1", pause_request());
        host.pass(&mut requests);
        assert_eq!(host.dones("alpha"), []);

        sharing(&host, "alpha = true");
        host.pass(&mut requests);
        host.pass(&mut sharing_requests(&host, &shares));
        assert_eq!(host.dones("alpha"), []);
    }

    #[test]
    fn herds_taken_off_the_list_after_one_answer_get_no_other_in_that_pass() {
        let host = Host::new();
        let shares = sharing(&host, "alpha = true\nbeta = true");
        let mut requests = sharing_requests(&host, &shares);
        for herd in ["alpha", "beta"] {
            published(&host, herd, "laptop-adopt-1");
        }
        host.pass(&mut requests);
        for herd in ["alpha", "beta"] {
            host.send(herd, "phone-1", pause_request());
            host.send(herd, "phone-2", pause_request());
        }
        let log = crate::test_fakes::ToldLog {
            inner: &*host.log,
            appended: Box::new(|_, _| drop(sharing(&host, ""))),
            asked: Box::new(|_| {}),
        };

        assert_eq!(requests.pass(&log, &host.desk()), Vec::<String>::new());

        assert_eq!(host.dones("alpha").len(), 1);
        assert_eq!(host.dones("beta"), []);
        assert!(!host.is_paused("beta"));
    }

    #[test]
    fn a_config_unreadable_during_a_pass_leaves_the_rest_waiting_until_it_reads_again() {
        let host = Host::new();
        let shares = sharing(&host, "alpha = true");
        let mut requests = sharing_requests(&host, &shares);
        published(&host, "alpha", "laptop-adopt-1");
        host.pass(&mut requests);
        host.send("alpha", "phone-1", pause_request());
        host.send("alpha", "phone-2", pause_request());
        let config = host.dir.path().join("config.toml");
        let log = crate::test_fakes::ToldLog {
            inner: &*host.log,
            appended: Box::new(|_, _| std::fs::write(&config, "not toml").unwrap()),
            asked: Box::new(|_| {}),
        };
        requests.pass(&log, &host.desk());
        assert_eq!(host.dones("alpha").len(), 1);

        sharing(&host, "alpha = true");
        host.pass(&mut requests);
        assert_eq!(host.dones("alpha").len(), 2);
    }

    #[test]
    fn on_the_old_form_only_a_published_herds_requests_run_and_only_while_it_lasts() {
        let host = Host::new();
        let shares = sharing(&host, "alpha = true\nbeta = true");
        let config = shares.config_dir.join("config.toml");
        let hosting =
            crate::share::Hosting::new(config, shares.url.clone(), ["beta".to_string()].into());
        let shares = Sharing {
            hosted: Some(Arc::new(hosting)),
            ..shares
        };
        let mut requests = sharing_requests(&host, &shares);
        let places = host.dir.path().join("places");
        std::fs::create_dir_all(&places).unwrap();
        for herd in ["alpha", "beta"] {
            published(&host, herd, "laptop-adopt-1");
            // As a host that published every herd kept it.
            let place = r#"{"cursor": 1, "unsent": {}}"#;
            std::fs::write(places.join(format!("{herd}.json")), place).unwrap();
            host.send(herd, "phone-1", pause_request());
        }
        host.pass(&mut requests);
        assert_eq!(host.dones("beta"), []);

        let hosted = format!("[authority]\nurl = \"{}\"\n", shares.url);
        std::fs::write(host.dir.path().join("config.toml"), hosted).unwrap();
        host.pass(&mut requests);
        assert_eq!(host.dones("beta").len(), 1);
        assert_eq!(host.dones("alpha"), []);
    }

    #[test]
    fn a_restarted_host_runs_what_was_sent_while_it_was_away_once() {
        let host = Host::new();
        let shares = sharing(&host, "alpha = \"2026-12-20T00:00:00Z\"");
        published(&host, "alpha", "laptop-adopt-1");
        host.pass(&mut sharing_requests(&host, &shares));
        host.send("alpha", "phone-1", pause_request());
        host.pass(&mut sharing_requests(&host, &shares));
        host.pass(&mut sharing_requests(&host, &shares));
        assert_eq!(host.dones("alpha").len(), 1);
    }

    #[test]
    fn requests_sent_since_a_command_shared_the_herd_run_though_none_before_do() {
        let host = Host::new();
        let shares = sharing(&host, "alpha = true");
        host.send("alpha", "phone-1", pause_request());
        let places = host.dir.path().join("places");
        start_from_now(&places, &*host.log, "alpha", Share::Whole).unwrap();
        published(&host, "alpha", "laptop-sync-2");
        host.send("alpha", "phone-2", pause_request());

        host.pass(&mut sharing_requests(&host, &shares));

        let dones = host.dones("alpha");
        assert_eq!(dones.len(), 1, "{dones:?}");
        assert_eq!(dones[0].1["request"], 3);
    }

    #[test]
    fn a_shared_herds_requests_are_left_to_another_device_that_publishes_it() {
        let host = Host::new();
        let shares = sharing(&host, "alpha = true");
        published(&host, "alpha", "tower-adopt-1");
        host.send("alpha", "phone-1", pause_request());
        host.pass(&mut sharing_requests(&host, &shares));
        assert_eq!(host.dones("alpha"), []);
    }

    #[test]
    fn a_joined_machine_leaves_the_log_of_a_herd_it_shared_before_without_an_answer() {
        let host = Host::new();
        let shares = sharing(&host, "");
        published(&host, "alpha", "laptop-adopt-1");
        host.send("alpha", "phone-1", tell_to("laptop", "hello"));
        let laptop = Writer::Device("laptop".into());
        let mut requests = Requests::addressed(laptop, None);
        requests.follow(crate::joined::Place::of(
            &shares.state,
            &shares.config_dir,
            Some(&shares.key),
        ));
        host.pass(&mut requests);
        assert_eq!(host.dones("alpha"), []);
    }

    /// The one `request.done` of `herd`'s log, as `(code, message)`.
    fn done_of(host: &Host, herd: &str) -> (i64, String) {
        let dones = host.dones(herd);
        assert_eq!(dones.len(), 1, "{dones:?}");
        let body = &dones[0].1;
        (
            body["code"].as_i64().unwrap(),
            body["message"].as_str().unwrap().to_string(),
        )
    }

    #[test]
    fn a_pause_then_a_resume_pause_and_resume_the_requests_herd_alone() {
        let host = Host::new();
        let mut requests = Requests::new(Writer::Authority, None);
        host.send(
            "alpha",
            "laptop-1",
            json!({"kind": "request", "verb": "pause", "reason": "lunch"}),
        );
        host.pass(&mut requests);
        let paused = host
            .desk()
            .authority
            .paused()
            .read("alpha")
            .pause()
            .unwrap();
        assert_eq!(paused.reason.as_deref(), Some("lunch"));
        assert!(
            host.desk()
                .authority
                .paused()
                .read("beta")
                .pause()
                .is_none()
        );
        assert_eq!(host.dones("alpha")[0].1["code"], 0);

        host.send(
            "alpha",
            "laptop-2",
            json!({"kind": "request", "verb": "resume"}),
        );
        host.pass(&mut requests);
        assert!(
            host.desk()
                .authority
                .paused()
                .read("alpha")
                .pause()
                .is_none()
        );
        let resumed = &host.dones("alpha")[1].1;
        assert_eq!(
            (&resumed["request"], &resumed["verb"], &resumed["code"]),
            (&json!(3), &json!("resume"), &json!(0))
        );
    }

    #[test]
    fn a_verb_the_host_does_not_run_is_refused_and_runs_nothing() {
        let host = Host::new();
        host.send(
            "alpha",
            "laptop-1",
            json!({"kind": "request", "verb": "revive", "member": "lh-1"}),
        );
        host.pass(&mut Requests::new(Writer::Authority, None));
        let (code, message) = done_of(&host, "alpha");
        assert_eq!(code, 2);
        assert!(message.starts_with("refused:"), "{message}");
        assert_eq!(host.herdr.mutations(), 0);
        assert!(!host.desk().authority.ledger().entries().unwrap()["lh-1"].retired);
    }

    #[test]
    fn a_tell_to_a_member_of_another_herd_is_refused() {
        let host = Host::new();
        host.send(
            "beta",
            "laptop-1",
            json!({"kind": "request", "verb": "tell", "member": "lh-1", "text": "hi"}),
        );
        host.pass(&mut Requests::new(Writer::Authority, None));
        assert_eq!(
            done_of(&host, "beta"),
            (2, "refused: lh-1 isn't a member of herd beta".into())
        );
        assert_eq!(host.herdr.prompts(), []);
    }

    #[test]
    fn a_feed_runs_the_herds_feed_on_the_host() {
        let host = Host::new();
        host.send(
            "alpha",
            "laptop-1",
            json!({"kind": "request", "verb": "feed", "dry_run": false, "ready_timeout": 5}),
        );
        host.pass(&mut Requests::new(Writer::Authority, None));
        let (code, message) = done_of(&host, "alpha");
        assert_eq!(
            (code, message.as_str()),
            (0, "alpha: 0 retired, 0 added, 0 skipped, 0 errors")
        );
    }

    /// Owner `olive`, and operators `alice` (with a linked login) and `bob`.
    fn with_people(host: &Host) {
        let authority = host.state().join("authority");
        std::fs::create_dir_all(&authority).unwrap();
        let people = json!({"people": [
            {"id": "p-olive", "name": "olive", "role": "owner"},
            {"id": "p-alice", "name": "alice", "role": "operator", "github": "alice-gh"},
            {"id": "p-bob", "name": "bob", "role": "operator"},
        ]});
        std::fs::write(authority.join("devices.json"), people.to_string()).unwrap();
    }

    fn from(person: &str, mut request: Value) -> Value {
        request["actor"] = json!({"person": person, "device": "phone"});
        request
    }

    /// Herd `gamma`, whose queue offers `7` and whose prompt names who asked.
    fn requested_queue(host: &Host) {
        let definition = format!(
            "repo = {:?}\nworkspace = \"desk\"\n\
             [template.pr]\nparams = [\"number\"]\nname = \"pr-{{number}}\"\n\
             prompt = \"review {{number}} for {{requested_by}}\"\n\
             [queue]\ntemplate = \"pr\"\nsource = \"echo 7\"\nmax = 2\n",
            host.state().join("repo").to_str().unwrap()
        );
        let authority = EmbeddedAuthority::at(host.state());
        authority
            .herds()
            .create("gamma", &definition, &[], &|| Ok(()))
            .unwrap();
    }

    #[test]
    fn a_fed_member_is_started_by_the_person_whose_request_fed_it() {
        let host = Host::new();
        with_people(&host);
        requested_queue(&host);
        let feed = json!({"kind": "request", "verb": "feed", "dry_run": false, "ready_timeout": 5});
        host.send("gamma", "phone-1", from("p-alice", feed));
        host.pass(&mut Requests::new(Writer::Authority, None));

        let (code, message) = done_of(&host, "gamma");
        assert_eq!(code, 0, "{message}");
        let entries = host.desk().authority.ledger().entries().unwrap();
        let started_by = entries["pr-7"].started_by.clone().unwrap();
        assert_eq!(
            (started_by.person.as_str(), started_by.name.as_str()),
            ("p-alice", "alice")
        );
        assert_eq!(
            host.herdr.prompts().last().unwrap().1,
            "review 7 for alice (@alice-gh)"
        );
    }

    fn attended_by(host: &Host, person: &str, name: &str) {
        attended(
            host,
            Some(crate::ledger::StartedBy {
                person: person.into(),
                name: name.into(),
            }),
        );
    }

    fn attended(host: &Host, started_by: Option<crate::ledger::StartedBy>) {
        let mut record = member("grill-1", "alpha");
        record.pane_id = GRILL_PANE.into();
        record.attended = Some(crate::ledger::Attended { return_pane: None });
        record.started_by = started_by;
        let mut authority = EmbeddedAuthority::at(host.state());
        authority.ledger_mut().record(record).unwrap();
    }

    fn tell_grill() -> Value {
        json!({"kind": "request", "verb": "tell", "member": "grill-1", "text": "go on"})
    }

    #[test]
    fn an_attended_member_is_told_only_by_its_starter_or_an_owner() {
        let host = Host::new();
        with_people(&host);
        attended_by(&host, "p-alice", "alice");
        let mut requests = Requests::new(Writer::Authority, None);
        for (n, person) in ["p-bob", "p-alice", "p-olive"].into_iter().enumerate() {
            host.send("alpha", &format!("phone-{n}"), from(person, tell_grill()));
        }
        host.pass(&mut requests);

        let answers: Vec<(i64, String)> = host
            .dones("alpha")
            .into_iter()
            .map(|(_, done)| {
                (
                    done["code"].as_i64().unwrap(),
                    done["message"].as_str().unwrap().into(),
                )
            })
            .collect();
        assert_eq!(
            answers[0],
            (
                2,
                "refused: grill-1 is attended by alice; only alice or an owner may tell it".into()
            )
        );
        assert_eq!(answers[1].0, 0, "{answers:?}");
        assert_eq!(answers[2].0, 0, "{answers:?}");
        assert_eq!(host.herdr.prompts().len(), 2);
    }

    #[test]
    fn an_attended_member_started_on_the_host_is_the_owners_to_tell() {
        let host = Host::new();
        with_people(&host);
        attended_by(&host, "p-olive", "olive");
        host.send("alpha", "phone-1", from("p-bob", tell_grill()));
        host.pass(&mut Requests::new(Writer::Authority, None));

        assert_eq!(done_of(&host, "alpha").0, 2);
        assert_eq!(host.herdr.prompts(), []);
    }

    #[test]
    fn an_attended_member_with_no_recorded_starter_is_the_owners_to_tell() {
        let host = Host::new();
        with_people(&host);
        attended(&host, None);
        host.send("alpha", "phone-1", from("p-bob", tell_grill()));
        host.send("alpha", "phone-2", from("p-olive", tell_grill()));
        host.pass(&mut Requests::new(Writer::Authority, None));

        let answers = codes(&host, "alpha");
        assert_eq!(
            answers[0],
            (
                2,
                "refused: grill-1 is attended by olive; only olive or an owner may tell it".into()
            )
        );
        assert_eq!(answers[1].0, 0, "{answers:?}");
        assert_eq!(host.herdr.prompts().len(), 1);
    }

    #[test]
    fn a_tell_with_no_actor_runs_as_the_owner() {
        let host = Host::new();
        with_people(&host);
        attended_by(&host, "p-alice", "alice");
        host.send("alpha", "host-1", tell_grill());
        host.pass(&mut Requests::new(Writer::Authority, None));

        let (code, message) = done_of(&host, "alpha");
        assert_eq!(code, 0, "{message}");
        assert_eq!(host.herdr.prompts().len(), 1);
    }

    #[test]
    fn a_tell_from_a_person_the_host_doesnt_know_fails_and_prompts_no_one() {
        let host = Host::new();
        with_people(&host);
        attended_by(&host, "p-alice", "alice");
        host.send("alpha", "phone-1", from("p-nobody", tell_grill()));
        host.pass(&mut Requests::new(Writer::Authority, None));

        assert_eq!(
            done_of(&host, "alpha"),
            (
                1,
                "no person has ID p-nobody, which sent the request".into()
            )
        );
        assert_eq!(host.herdr.prompts(), []);
    }

    #[test]
    fn an_operator_tells_an_unattended_member() {
        let host = Host::new();
        with_people(&host);
        host.send("alpha", "phone-1", from("p-bob", tell("rebase")));
        host.pass(&mut Requests::new(Writer::Authority, None));

        let (code, message) = done_of(&host, "alpha");
        assert_eq!(code, 0, "{message}");
        assert_eq!(host.herdr.prompts().len(), 1);
    }

    #[test]
    fn a_herd_get_answers_the_hosts_herd_file_value_and_is_refused_without_a_key() {
        let host = Host::new();
        let definition = "repo = \"/r\"\n[lead]\nprompt = \"go\"\nmerge = false\n";
        let authority = EmbeddedAuthority::at(host.state());
        authority
            .herds()
            .create("gamma", definition, &[], &|| Ok(()))
            .unwrap();
        for (n, key) in [json!("lead.merge"), json!("lead.install"), Value::Null]
            .into_iter()
            .enumerate()
        {
            let get = json!({"kind": "request", "verb": "herd_get", "key": key});
            host.send("gamma", &format!("laptop-{n}"), get);
        }
        host.pass(&mut Requests::new(Writer::Authority, None));

        assert_eq!(
            codes(&host, "gamma"),
            [
                (0, "false".into()),
                (1, "lead.install is not set in gamma".into()),
                (
                    2,
                    "refused: a \"herd_get\" request needs key, a string".into()
                ),
            ]
        );
    }

    #[test]
    fn mark_read_changes_nothing_on_the_host() {
        let host = Host::new();
        host.send(
            "alpha",
            "laptop-1",
            json!({"kind": "request", "verb": "mark_read"}),
        );
        host.pass(&mut Requests::new(Writer::Authority, None));
        let (code, message) = done_of(&host, "alpha");
        assert_eq!(code, 0);
        assert!(
            message.contains("each device keeps its own read place"),
            "{message}"
        );
        assert!(!host.state().join("reports/.cursor").exists());
    }

    #[test]
    fn a_request_answered_before_a_restart_is_not_run_again() {
        let host = Host::new();
        let tell = json!({"kind": "request", "verb": "tell", "member": "lh-1", "text": "rebase"});
        host.send("alpha", "laptop-1", tell);
        host.pass(&mut Requests::new(Writer::Authority, None));
        host.pass(&mut Requests::new(Writer::Authority, None));
        assert_eq!(host.herdr.prompts().len(), 1);
        assert_eq!(host.dones("alpha").len(), 1);
    }

    /// Follows an in-process log by asking it again every few milliseconds.
    struct Polling {
        log: Arc<InProcessLog>,
        herd: String,
        cursor: u64,
    }

    impl Follow for Polling {
        fn next(&mut self) -> Result<Followed, LogError> {
            std::thread::sleep(std::time::Duration::from_millis(5));
            match self
                .log
                .read_after(&self.herd, self.cursor)?
                .into_iter()
                .next()
            {
                Some(event) => {
                    self.cursor = event.seq;
                    Ok(Followed::Event(event))
                }
                None => Ok(Followed::CaughtUp(self.cursor)),
            }
        }
    }

    #[test]
    fn a_laptop_that_sends_a_tell_twice_gets_one_answer_and_the_member_one_prompt() {
        let host = Host::new();
        let tell = Request::Tell {
            member: "lh-1".into(),
            text: "rebase".into(),
        };
        let stop = std::sync::atomic::AtomicBool::new(false);
        let answers = std::thread::scope(|scope| {
            scope.spawn(|| {
                let mut requests = Requests::new(Writer::Authority, None);
                while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                    host.pass(&mut requests);
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            });
            let follow = host.follows();
            let wait = std::time::Duration::from_secs(10);
            let answers: Vec<Done> = (0..2)
                .map(|_| send(&*host.log, &follow, "alpha", "laptop-1", &tell, None, wait).unwrap())
                .collect();
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
            answers
        });
        let told = Done {
            code: 0,
            message: "told lh-1; it's working".into(),
            unreached: false,
        };
        assert_eq!(answers, [told.clone(), told]);
        assert_eq!(host.herdr.prompts().len(), 1);
    }

    #[test]
    fn an_addressed_requests_answer_counts_only_from_the_host_it_names() {
        let host = Host::new();
        let tell = Request::Tell {
            member: "lh-1".into(),
            text: "rebase".into(),
        };
        let answer = |write_id: &str, actor: Value, message: &str| {
            let done = json!({
                "kind": "request.done", "request": 1, "verb": "tell",
                "code": 0, "message": message, "actor": actor,
            });
            host.send("alpha", write_id, done);
        };
        let done = std::thread::scope(|scope| {
            scope.spawn(|| {
                let sent = || host.log.read_after("alpha", 0).is_ok_and(|e| !e.is_empty());
                while !sent() {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                answer("authority:done-1", Value::Null, "the desk's");
                answer("phone-done-1", json!({"device": "phone"}), "the phone's");
                answer("laptop-done-1", json!({"device": "laptop"}), "the laptop's");
            });
            let follow = host.follows();
            let wait = std::time::Duration::from_secs(10);
            let to = Some("laptop");
            send(&*host.log, &follow, "alpha", "desk-1", &tell, to, wait).unwrap()
        });
        assert_eq!(done.message, "the laptop's");
        let sent = &host.log.read_after("alpha", 0).unwrap()[0];
        assert_eq!(sent.body["host"], "laptop");
    }

    #[test]
    fn a_laptop_gives_up_waiting_when_the_host_never_answers() {
        let host = Host::new();
        let follow = host.follows();
        let wait = std::time::Duration::from_millis(50);
        let error = send(
            &*host.log,
            &follow,
            "alpha",
            "laptop-1",
            &Request::Resume,
            None,
            wait,
        )
        .unwrap_err();
        assert!(error.is::<Unanswered>());
        let error = error.to_string();
        assert!(error.contains("request 1"), "{error}");
    }

    /// A log whose every append takes `takes`, then ends as `ends` says.
    struct SlowAppends {
        log: Arc<InProcessLog>,
        takes: Duration,
        ends: Option<LogError>,
    }

    impl HerdLog for SlowAppends {
        fn append(&self, herd: &str, write_id: &str, body: Value) -> Result<Appended, LogError> {
            std::thread::sleep(self.takes);
            match &self.ends {
                Some(error) => Err(error.clone()),
                None => self.log.append(herd, write_id, body),
            }
        }

        fn read_after(&self, herd: &str, cursor: u64) -> Result<Vec<Event>, LogError> {
            self.log.read_after(herd, cursor)
        }

        fn snapshot(&self, herd: &str) -> Result<crate::herd_log::Snapshot, LogError> {
            self.log.snapshot(herd)
        }

        fn herds(&self) -> Result<Vec<String>, LogError> {
            self.log.herds()
        }

        fn compact(&self, herd: &str, through: u64) -> Result<(), LogError> {
            self.log.compact(herd, through)
        }
    }

    fn reply_through(takes: Duration, ends: Option<LogError>, wait: Duration) -> String {
        let host = Host::new();
        let log = Arc::new(SlowAppends {
            log: host.log.clone(),
            takes,
            ends,
        });
        let reply = Request::ShepherdReply {
            message: 1,
            shepherd: "shepherd".into(),
            text: "fed".into(),
        };
        let sent = send_reply(log, host.follows(), "alpha", "desk-1", reply, wait);
        format!("{:#}", sent.unwrap_err())
    }

    const MAY_BE_SENT: &str = "the reply may still be sent, so don't send it again";

    #[test]
    fn a_reply_gives_up_on_a_silent_host_or_a_stuck_authority_saying_not_to_resend_it() {
        let wait = Duration::from_millis(50);
        for append_takes in [Duration::ZERO, Duration::from_secs(20)] {
            let started = Instant::now();
            let error = reply_through(append_takes, None, wait);
            assert!(error.contains(MAY_BE_SENT), "{error}");
            assert!(started.elapsed() < Duration::from_secs(10));
        }
    }

    #[test]
    fn a_reply_says_not_to_resend_it_after_a_lost_connection_but_not_after_a_refusal() {
        let wait = Duration::from_secs(30);
        let failed = |error| reply_through(Duration::ZERO, Some(error), wait);

        let lost = failed(LogError::Transport("connection reset".into()));
        assert!(lost.contains(MAY_BE_SENT), "{lost}");
        assert!(lost.contains("connection reset"), "{lost}");

        let refused = failed(LogError::Transport("forbidden: not yours".into()));
        assert!(!refused.contains(MAY_BE_SENT), "{refused}");
        assert!(refused.contains("not yours"), "{refused}");
    }

    /// Follows as `follow` does, with the host answering request 1 only once compaction has overtaken it.
    struct AnsweredAfterRestart {
        follow: Box<dyn Follow>,
        log: Arc<InProcessLog>,
        restarted: bool,
    }

    impl Follow for AnsweredAfterRestart {
        fn next(&mut self) -> Result<Followed, LogError> {
            if std::mem::take(&mut self.restarted) {
                std::thread::sleep(std::time::Duration::from_millis(50));
                let done = json!({
                    "kind": "request.done", "request": 1, "verb": "resume",
                    "code": 0, "message": "resumed",
                });
                self.log.append("alpha", "authority:done-1", done)?;
            }
            let next = self.follow.next();
            self.restarted = matches!(next, Ok(Followed::Restarted(_)));
            next
        }
    }

    #[test]
    fn a_request_compacted_while_its_host_still_runs_it_gets_the_answer_written_later() {
        let host = Host::new();
        let follow = |herd: &str, cursor: u64| {
            host.send(herd, "phone-1", json!({"kind": "note"}));
            host.log.compact(herd, 2).unwrap();
            let log = host.log.clone();
            Box::new(AnsweredAfterRestart {
                follow: crate::test_fakes::restarting_follow(log.clone(), herd, cursor),
                log,
                restarted: false,
            }) as Box<dyn Follow>
        };
        let wait = std::time::Duration::from_secs(5);
        let done = send(
            &*host.log,
            &follow,
            "alpha",
            "laptop-1",
            &Request::Resume,
            None,
            wait,
        )
        .unwrap();
        assert_eq!((done.code, done.message.as_str()), (0, "resumed"));
    }

    /// `log`, failing its next `failures` reads after an event with `error`.
    /// One from cursor 0 succeeds, since [`send`] makes one through
    /// [`LastPublishers::history`] before it follows, and would end there if it failed.
    struct FailingReads {
        log: Arc<InProcessLog>,
        failures: std::sync::atomic::AtomicU32,
        error: LogError,
    }

    impl FailingReads {
        fn new(log: &Arc<InProcessLog>, failures: u32) -> Self {
            let blip = LogError::Transport("a network blip".into());
            FailingReads::with(log, failures, blip)
        }

        fn with(log: &Arc<InProcessLog>, failures: u32, error: LogError) -> Self {
            FailingReads {
                log: log.clone(),
                failures: failures.into(),
                error,
            }
        }
    }

    impl HerdLog for FailingReads {
        fn append(&self, herd: &str, write_id: &str, body: Value) -> Result<Appended, LogError> {
            self.log.append(herd, write_id, body)
        }

        fn read_after(&self, herd: &str, cursor: u64) -> Result<Vec<Event>, LogError> {
            let take_one = |left: u32| left.checked_sub(1);
            let fails = cursor > 0
                && self
                    .failures
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, take_one)
                    .is_ok();
            match fails {
                true => Err(self.error.clone()),
                false => self.log.read_after(herd, cursor),
            }
        }

        fn snapshot(&self, herd: &str) -> Result<crate::herd_log::Snapshot, LogError> {
            self.log.snapshot(herd)
        }

        fn herds(&self) -> Result<Vec<String>, LogError> {
            self.log.herds()
        }

        fn compact(&self, herd: &str, through: u64) -> Result<(), LogError> {
            self.log.compact(herd, through)
        }
    }

    #[test]
    fn a_request_whose_reads_fail_after_compaction_still_gets_the_answer_its_follow_hears() {
        let host = Host::new();
        let log = FailingReads::new(&host.log, u32::MAX);
        let follow = |herd: &str, cursor: u64| {
            host.send(herd, "phone-1", json!({"kind": "note"}));
            host.log.compact(herd, 2).unwrap();
            let log = host.log.clone();
            Box::new(AnsweredAfterRestart {
                follow: crate::test_fakes::restarting_follow(log.clone(), herd, cursor),
                log,
                restarted: false,
            }) as Box<dyn Follow>
        };
        let wait = std::time::Duration::from_secs(5);
        let resume = Request::Resume;
        let done = send(&log, &follow, "alpha", "laptop-1", &resume, None, wait).unwrap();
        assert_eq!((done.code, done.message.as_str()), (0, "resumed"));
    }

    #[test]
    fn an_answer_compaction_left_in_the_log_is_found_once_a_failed_read_of_it_is_retried() {
        let compacted = LogError::CursorCompacted {
            cursor: 1,
            compacted: 2,
        };
        let rate_limited = LogError::RateLimited {
            write_id: String::new(),
            retry_after_ms: 1,
        };
        // A look reads twice when the first read says the log was compacted.
        for (failures, error) in [
            (1, LogError::Transport("a network blip".into())),
            (1, LogError::Internal("disk full".into())),
            (1, rate_limited),
            (2, compacted),
        ] {
            let host = Host::new();
            let log = FailingReads::with(&host.log, failures, error.clone());
            let follow = |herd: &str, cursor: u64| {
                host.send(herd, "phone-1", json!({"kind": "note"}));
                let done = json!({
                    "kind": "request.done", "request": 1, "verb": "resume",
                    "code": 0, "message": "resumed",
                });
                host.send(herd, "authority:done-1", done);
                host.log.compact(herd, 2).unwrap();
                crate::test_fakes::restarting_follow(host.log.clone(), herd, cursor)
            };
            let wait = std::time::Duration::from_secs(10);
            let resume = Request::Resume;
            let done = send(&log, &follow, "alpha", "laptop-1", &resume, None, wait).unwrap();
            let heard = (done.code, done.message.as_str());
            assert_eq!(heard, (0, "resumed"), "{error}");
        }
    }

    /// A follow of `log` that compaction overtakes at once, whose request is never answered.
    fn overtaken(log: Arc<InProcessLog>) -> impl Fn(&str, u64) -> Box<dyn Follow> + Send {
        move |herd: &str, cursor: u64| {
            let note = json!({"kind": "note"});
            log.append(herd, "phone-1", note).unwrap();
            log.compact(herd, 2).unwrap();
            crate::test_fakes::restarting_follow(log.clone(), herd, cursor)
        }
    }

    #[test]
    fn a_request_given_up_on_after_failed_reads_names_the_last_read_error() {
        let host = Host::new();
        let log = FailingReads::new(&host.log, u32::MAX);
        let follow = overtaken(host.log.clone());
        let wait = Duration::from_millis(50);
        let resume = Request::Resume;
        let error = send(&log, &follow, "alpha", "laptop-1", &resume, None, wait).unwrap_err();
        assert!(error.is::<Unanswered>());
        let error = error.to_string();
        assert!(error.contains("compacted meanwhile"), "{error}");
        assert!(error.contains("a network blip"), "{error}");
    }

    #[test]
    fn a_request_given_up_on_once_its_read_succeeds_names_no_read_error() {
        let host = Host::new();
        let log = FailingReads::new(&host.log, 1);
        let follow = overtaken(host.log.clone());
        let wait = LOOK_AGAIN_AFTER * 2;
        let resume = Request::Resume;
        let error = send(&log, &follow, "alpha", "laptop-1", &resume, None, wait).unwrap_err();
        let error = error.to_string();
        assert!(error.contains("compacted meanwhile"), "{error}");
        assert!(!error.contains("a network blip"), "{error}");
    }

    #[test]
    fn a_read_error_that_cant_clear_ends_a_request_at_once_saying_the_host_still_runs_it() {
        let [suspended, paused] = turned_away();
        for error in [
            LogError::UnknownHerd("alpha".into()),
            LogError::Undecodable("unexpected frame {}".into()),
            LogError::Transport("unauthorized: no such token".into()),
            suspended,
            paused,
        ] {
            let host = Host::new();
            let log = FailingReads::with(&host.log, u32::MAX, error.clone());
            let follow = overtaken(host.log.clone());
            let wait = Duration::from_secs(20);
            let started = Instant::now();
            let resume = Request::Resume;
            let failed = send(&log, &follow, "alpha", "laptop-1", &resume, None, wait).unwrap_err();
            let failed = format!("{failed:#}");
            assert!(started.elapsed() < wait / 2, "{failed}");
            assert!(failed.starts_with("read herd alpha: "), "{failed}");
            assert!(failed.contains("the host runs it once"), "{failed}");
            assert!(failed.ends_with(&error.to_string()), "{failed}");
        }
    }

    #[test]
    fn a_reply_that_landed_says_not_to_resend_it_when_its_answers_read_cant_clear() {
        let host = Host::new();
        let unknown = LogError::UnknownHerd("alpha".into());
        let log = Arc::new(FailingReads::with(&host.log, u32::MAX, unknown.clone()));
        let reply = Request::ShepherdReply {
            message: 1,
            shepherd: "shepherd".into(),
            text: "fed".into(),
        };
        let wait = Duration::from_secs(20);
        let sent = send_reply(
            log,
            overtaken(host.log.clone()),
            "alpha",
            "desk-1",
            reply,
            wait,
        );
        let failed = format!("{:#}", sent.unwrap_err());
        assert!(failed.contains(MAY_BE_SENT), "{failed}");
        assert!(failed.contains(&unknown.to_string()), "{failed}");
    }

    #[test]
    fn a_rate_limited_request_is_sent_again_under_its_write_id_after_retry_after_ms() {
        let too_fast = || LogError::RateLimited {
            write_id: "laptop-1".into(),
            retry_after_ms: 100,
        };
        let log = crate::test_fakes::RefusingLog::new([too_fast(), too_fast()]);
        let wait = std::time::Duration::from_secs(10);

        let done = send(
            &log,
            &crate::test_fakes::answered,
            "alpha",
            "laptop-1",
            &Request::Resume,
            None,
            wait,
        )
        .unwrap();

        assert_eq!(done.code, 0);
        assert_eq!(log.tried_ids(), ["laptop-1", "laptop-1", "laptop-1"]);
        let tries = log.tries.lock().unwrap();
        for pair in tries.windows(2) {
            let waited = pair[1].1 - pair[0].1;
            assert!(
                waited >= std::time::Duration::from_millis(100),
                "{waited:?}"
            );
        }
        assert_eq!(log.inner.read_after("alpha", 0).unwrap().len(), 1);
    }

    #[test]
    fn a_request_still_rate_limited_after_four_retries_fails_naming_its_write_id() {
        let too_fast = || LogError::RateLimited {
            write_id: "laptop-1".into(),
            retry_after_ms: 0,
        };
        let log = crate::test_fakes::RefusingLog::new(std::iter::repeat_with(too_fast).take(5));
        let wait = std::time::Duration::from_secs(10);

        let error = send(
            &log,
            &crate::test_fakes::answered,
            "alpha",
            "laptop-1",
            &Request::Resume,
            None,
            wait,
        )
        .unwrap_err();

        assert_eq!(
            format!("{error:#}"),
            "send the request to herd alpha: the authority refused write \"laptop-1\" \
             with rate_limited; retry after 0 ms"
        );
        assert_eq!(log.tried_ids(), ["laptop-1"; 5]);
        let tries = log.tries.lock().unwrap();
        for pair in tries.windows(2) {
            let waited = pair[1].1 - pair[0].1;
            assert!(
                waited >= std::time::Duration::from_millis(100),
                "{waited:?}"
            );
        }
    }

    #[test]
    fn a_request_rate_limited_for_longer_than_the_client_waits_fails_at_once_and_is_not_sent_early()
    {
        let log = crate::test_fakes::RefusingLog::new([LogError::RateLimited {
            write_id: "laptop-1".into(),
            retry_after_ms: 60_000,
        }]);
        let wait = std::time::Duration::from_secs(10);
        let started = std::time::Instant::now();

        let error = send(
            &log,
            &crate::test_fakes::answered,
            "alpha",
            "laptop-1",
            &Request::Resume,
            None,
            wait,
        )
        .unwrap_err();

        assert_eq!(
            format!("{error:#}"),
            "send the request to herd alpha: the authority refused write \"laptop-1\" \
             with rate_limited; retry after 60000 ms"
        );
        assert_eq!(log.tried_ids(), ["laptop-1"]);
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn a_rate_limited_write_is_waited_for_up_to_exactly_30_seconds() {
        let waits = [0, 100, 30_000, 30_001].map(rate_limited_wait);

        let ms = std::time::Duration::from_millis;
        assert_eq!(
            waits,
            [Some(ms(100)), Some(ms(100)), Some(ms(30_000)), None]
        );
    }

    #[test]
    fn a_request_over_a_quota_fails_at_once_naming_its_write_id_and_is_not_sent_again() {
        let log = crate::test_fakes::RefusingLog::new([LogError::QuotaExceeded {
            write_id: "laptop-1".into(),
            message: "20 herds per account".into(),
        }]);
        let wait = std::time::Duration::from_secs(10);

        let error = send(
            &log,
            &crate::test_fakes::answered,
            "alpha",
            "laptop-1",
            &Request::Resume,
            None,
            wait,
        )
        .unwrap_err();

        assert_eq!(
            format!("{error:#}"),
            "send the request to herd alpha: the authority refused write \"laptop-1\" \
             with quota_exceeded: 20 herds per account"
        );
        assert_eq!(log.tried_ids(), ["laptop-1"]);
    }

    /// A remote authority as the host sees it: it stamps each `request` and
    /// `request.done` with the writing device, and drops answers while `refusing`.
    struct Remote {
        log: Arc<InProcessLog>,
        refusal: std::sync::Mutex<Option<LogError>>,
    }

    impl Remote {
        fn over(host: &Host) -> Remote {
            Remote {
                log: host.log.clone(),
                refusal: None.into(),
            }
        }

        /// Refuses each answer with `refusal`, a transport failure's message, until given `None`.
        fn refuse_answers(&self, refusal: Option<&str>) {
            let refusal = refusal.map(|why| LogError::Transport(why.into()));
            *self.refusal.lock().unwrap() = refusal;
        }
    }

    impl HerdLog for Remote {
        fn append(
            &self,
            herd: &str,
            write_id: &str,
            mut body: Value,
        ) -> Result<Appended, LogError> {
            let device = match body["kind"].as_str() {
                Some("request") => write_id.split('-').next().unwrap_or_default(),
                Some("request.done") if self.refusal.lock().unwrap().is_some() => {
                    return Err(self.refusal.lock().unwrap().clone().unwrap());
                }
                Some("request.done") => "desktop",
                _ => return self.log.append(herd, write_id, body),
            };
            body["actor"] = json!({"person": "p-owner", "device": device});
            self.log.append(herd, write_id, body)
        }

        fn read_after(&self, herd: &str, cursor: u64) -> Result<Vec<Event>, LogError> {
            self.log.read_after(herd, cursor)
        }

        fn snapshot(&self, herd: &str) -> Result<crate::herd_log::Snapshot, LogError> {
            self.log.snapshot(herd)
        }

        fn herds(&self) -> Result<Vec<String>, LogError> {
            self.log.herds()
        }

        fn compact(&self, herd: &str, through: u64) -> Result<(), LogError> {
            self.log.compact(herd, through)
        }
    }

    fn hosting(host: &Host) -> Requests {
        Requests::new(
            Writer::Device("desktop".into()),
            Some(host.state().join("authority/host")),
        )
    }

    fn remote_desk(host: &Host) -> Desk<'_> {
        Desk {
            people: People::Remote,
            ..host.desk()
        }
    }

    fn tell(text: &str) -> Value {
        json!({"kind": "request", "verb": "tell", "member": "lh-1", "text": text})
    }

    #[test]
    fn a_host_reading_no_people_tells_an_attended_member_only_for_a_stamped_owner() {
        let host = Host::new();
        attended_by(&host, "p-dana", "dana");
        let from = |role: &str| {
            let mut tell = tell_grill();
            tell["actor"] = json!({"person": "p-alice", "device": "phone", "role": role});
            tell
        };
        host.send("alpha", "phone-1", from("operator"));
        host.send("alpha", "phone-2", from("owner"));
        let mut requests = Requests::new(Writer::Device("desktop".into()), None);
        assert!(requests.pass(&*host.log, &remote_desk(&host)).is_empty());

        let dones = host.dones("alpha");
        assert_eq!(dones[0].1["code"], 2, "{dones:?}");
        assert_eq!(dones[1].1["code"], 0, "{dones:?}");
        assert_eq!(host.herdr.prompts().len(), 1);
    }

    #[test]
    fn a_stamp_without_an_owners_role_tells_no_attended_member_the_hosts_own_owner_started() {
        let host = Host::new();
        with_people(&host);
        attended_by(&host, "p-olive", "olive");
        let stamped = |actor: Value| {
            let mut tell = tell_grill();
            tell["actor"] = actor;
            tell
        };
        let operator = json!({"person": "p-remote", "device": "phone", "role": "operator"});
        let no_role = json!({"person": "p-remote", "device": "phone"});
        let unknown_role = json!({"person": "p-remote", "device": "phone", "role": "viewer"});
        for (n, actor) in [operator, no_role, unknown_role].into_iter().enumerate() {
            host.send("alpha", &format!("phone-{n}"), stamped(actor));
        }
        let mut requests = Requests::new(Writer::Device("desktop".into()), None);
        assert!(requests.pass(&*host.log, &remote_desk(&host)).is_empty());

        let codes: Vec<i64> = host
            .dones("alpha")
            .iter()
            .map(|(_, d)| d["code"].as_i64().unwrap())
            .collect();
        assert_eq!(codes, [2, 2, 2]);
        assert_eq!(host.herdr.prompts(), []);
    }

    #[test]
    fn a_member_fed_through_a_remote_authority_is_started_by_the_person_on_its_list() {
        let host = Host::new();
        let people = crate::test_fakes::cloud_people();
        let _remote = RemoteAuthority::hosting(host.paths.config_dir(), people, "p-dana");
        requested_queue(&host);
        let mut feed =
            json!({"kind": "request", "verb": "feed", "dry_run": false, "ready_timeout": 5});
        feed["actor"] = json!({"person": "p-bob", "device": "phone", "role": "operator"});
        host.send("gamma", "phone-1", feed);
        let mut requests = Requests::new(Writer::Device("desktop".into()), None);
        assert!(requests.pass(&*host.log, &remote_desk(&host)).is_empty());

        let (code, message) = done_of(&host, "gamma");
        assert_eq!(code, 0, "{message}");
        let entries = host.desk().authority.ledger().entries().unwrap();
        assert_eq!(
            entries["pr-7"].started_by,
            Some(crate::ledger::StartedBy {
                person: "p-bob".into(),
                name: "bob".into()
            })
        );
        assert_eq!(
            host.herdr.prompts().last().unwrap().1,
            "review 7 for bob (@bob-gh)"
        );
    }

    #[test]
    fn each_steering_verb_from_a_person_with_no_device_is_run_and_answered_on_a_remote_authority() {
        let host = Host::new();
        let people = crate::test_fakes::cloud_people();
        let _paired = RemoteAuthority::hosting(host.paths.config_dir(), people, "p-dana");
        requested_queue(&host);
        let remote = Remote::over(&host);
        let mut requests = hosting(&host);
        let mut answer_to = |herd: &str, write_id: &str, mut request: Value| {
            request["kind"] = json!("request");
            request["actor"] = json!({"person": "p-bob", "role": "operator"});
            // Past `Remote`, which would stamp a device on it.
            let Appended::New(seq) = host.log.append(herd, write_id, request).unwrap() else {
                panic!("{write_id} was written before");
            };
            let failed = requests.pass(&remote, &remote_desk(&host));
            assert!(failed.is_empty(), "{failed:?}");
            let publisher = Answerer::Publisher(Writer::Device("desktop".into()));
            let events = host.log.read_after(herd, seq).unwrap();
            let done = events.iter().find(|e| answered(e, &publisher) == Some(seq));
            let done = &done.expect("the host's answer").body;
            assert_eq!(done["code"], 0, "{done}");
            done["verb"].as_str().unwrap().to_string()
        };
        let paused = || host.desk().authority.paused().read("alpha").pause();

        let tell = json!({"verb": "tell", "member": "lh-1", "text": "rebase"});
        assert_eq!(answer_to("alpha", "web-1", tell), "tell");
        let told = ("lh-1".to_string(), "rebase".to_string());
        assert_eq!(host.herdr.prompts(), [told]);

        let pause = json!({"verb": "pause", "reason": "lunch"});
        assert_eq!(answer_to("alpha", "web-2", pause), "pause");
        assert_eq!(paused().unwrap().reason.as_deref(), Some("lunch"));

        assert_eq!(
            answer_to("alpha", "web-3", json!({"verb": "resume"})),
            "resume"
        );
        assert!(paused().is_none());

        let feed = json!({"verb": "feed", "dry_run": false, "ready_timeout": 5});
        assert_eq!(answer_to("gamma", "web-4", feed), "feed");
        let entries = host.desk().authority.ledger().entries().unwrap();
        let started_by = entries["pr-7"].started_by.as_ref().unwrap();
        assert_eq!(started_by.person, "p-bob");
    }

    #[test]
    fn a_request_reads_a_remote_authoritys_people_once_if_it_names_its_sender_else_never() {
        let host = Host::new();
        requested_queue(&host);
        attended_by(&host, "p-dana", "dana");
        // An addressed add refuses a repo in the state dir, as `gamma`'s is.
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repo.path().join(".git")).unwrap();
        let definition = format!(
            "repo = {:?}\nworkspace = \"desk\"\n[template.pr]\nparams = [\"number\"]\nprompt = \"review {{number}} for {{requested_by}}\"\n",
            repo.path().to_str().unwrap()
        );
        let herds = host.desk().authority;
        (herds.herds().create("delta", &definition, &[], &|| Ok(()))).unwrap();
        let mut addressed = joined_as_laptop(&host);
        let remote = crate::test_fakes::HangsUp::hosting(host.paths.config_dir());
        let mut unaddressed = Requests::new(Writer::Device("desktop".into()), None);
        let mut sent = 0;
        let mut reads_of = |requests: &mut Requests, herd: &str, mut request: Value| {
            sent += 1;
            request["kind"] = json!("request");
            host.send(herd, &format!("phone-{sent}"), request);
            let (before, answered) = (remote.reads(), host.dones(herd).len());
            let failed = requests.pass(&*host.log, &remote_desk(&host));
            assert!(failed.is_empty(), "{failed:?}");
            let dones = host.dones(herd);
            assert_eq!(dones.len(), answered + 1, "{dones:?}");
            let done = &dones[answered].1;
            assert_eq!(done["code"], 0, "{done}");
            remote.reads() - before
        };
        let by_an_owner = |mut request: Value| {
            request["actor"] = json!({"person": "p-bob", "device": "phone", "role": "owner"});
            request
        };
        let feed = |dry_run: bool| json!({"verb": "feed", "dry_run": dry_run, "ready_timeout": 5});
        let get = json!({"verb": HERD_GET, "key": "queue.max"});
        let add = json!({
            "verb": "add", "template": "pr", "params": ["8"], "dry_run": false, "ready_timeout": 5,
        });

        for (herd, request, reads) in [
            ("alpha", tell_grill(), 0),
            ("gamma", json!({"verb": "pause"}), 0),
            ("gamma", json!({"verb": "resume"}), 0),
            ("gamma", get, 0),
            ("gamma", feed(true), 0),
            ("gamma", feed(false), 1),
        ] {
            let said = request.to_string();
            let request = by_an_owner(request);
            assert_eq!(reads_of(&mut unaddressed, herd, request), reads, "{said}");
        }
        let add = to_laptop_as("owner", add);
        assert_eq!(reads_of(&mut addressed, "delta", add), 1);
    }

    #[test]
    fn a_request_does_only_what_its_stamped_role_may_whatever_the_remote_list_says() {
        let host = Host::new();
        let people = crate::test_fakes::cloud_people();
        let _remote = RemoteAuthority::hosting(host.paths.config_dir(), people, "p-dana");
        attended_by(&host, "p-alice", "alice");
        let stamped = |person: &str, role: &str, mut request: Value| {
            request["actor"] = json!({"person": person, "device": "phone", "role": role});
            request
        };
        let retire = json!({"kind": "request", "verb": "retire", "member": "lh-1", "close": false, "force": false});
        // Alice started the grill and is an owner on the list; Bob is an operator there.
        host.send(
            "alpha",
            "phone-1",
            stamped("p-alice", "operator", tell_grill()),
        );
        host.send("alpha", "phone-2", stamped("p-alice", "operator", retire));
        host.send("alpha", "phone-3", stamped("p-bob", "owner", tell_grill()));
        let mut requests = Requests::new(Writer::Device("desktop".into()), None);
        assert!(requests.pass(&*host.log, &remote_desk(&host)).is_empty());

        let answers = codes(&host, "alpha");
        let codes: Vec<i64> = answers.iter().map(|(code, _)| *code).collect();
        assert_eq!(codes, [2, 2, 0]);
        assert_eq!(
            answers[0].1,
            "refused: grill-1 is attended by alice; only an owner may tell it"
        );
        assert_eq!(host.herdr.prompts().len(), 1);
    }

    #[test]
    fn a_stamped_operator_tells_no_attended_member_without_a_starter() {
        let host = Host::new();
        with_people(&host);
        attended(&host, None);
        let mut tell = tell_grill();
        tell["actor"] = json!({"person": "p-remote", "device": "phone", "role": "operator"});
        host.send("alpha", "phone-1", tell);
        let mut requests = Requests::new(Writer::Device("desktop".into()), None);
        assert!(requests.pass(&*host.log, &remote_desk(&host)).is_empty());

        assert_eq!(done_of(&host, "alpha").0, 2);
        assert_eq!(host.herdr.prompts(), []);
    }

    #[test]
    fn a_joined_host_runs_only_a_tell_of_the_requests_addressed_to_it() {
        let host = Host::new();
        std::fs::write(host.state().join("config.toml"), "host = \"laptop\"\n").unwrap();
        let mut pause =
            json!({"kind": "request", "verb": "pause", "reason": null, "host": "laptop"});
        host.send("alpha", "phone-1", pause.clone());
        pause.as_object_mut().unwrap().remove("host");
        host.send("alpha", "phone-2", pause);
        host.send("alpha", "phone-3", tell_to("laptop", "rebase"));
        let mut requests = Requests::addressed(Writer::Device("laptop".into()), None);
        assert!(requests.pass(&*host.log, &remote_desk(&host)).is_empty());

        let dones: Vec<(u64, i64)> = host
            .dones("alpha")
            .iter()
            .map(|(_, d)| (d["request"].as_u64().unwrap(), d["code"].as_i64().unwrap()))
            .collect();
        assert_eq!(dones, [(1, 2), (3, 0)]);
        assert!(
            host.desk()
                .authority
                .paused()
                .read("alpha")
                .pause()
                .is_none()
        );
        assert_eq!(host.herdr.prompts().len(), 1);
    }

    /// A request addressed to `laptop`, from an owner's device in `role`.
    fn to_laptop_as(role: &str, mut request: Value) -> Value {
        request["actor"] = json!({"person": "p-olive", "device": "phone", "role": role});
        request["host"] = json!("laptop");
        request
    }

    fn joined_as_laptop(host: &Host) -> Requests {
        std::fs::write(host.state().join("config.toml"), "host = \"laptop\"\n").unwrap();
        Requests::addressed(Writer::Device("laptop".into()), None)
    }

    fn codes(host: &Host, herd: &str) -> Vec<(i64, String)> {
        let dones = host.dones(herd);
        let code = |d: &Value| d["code"].as_i64().unwrap();
        let message = |d: &Value| d["message"].as_str().unwrap().to_string();
        dones.iter().map(|(_, d)| (code(d), message(d))).collect()
    }

    #[test]
    fn a_joined_host_adds_restarts_retires_and_releases_its_own_member_when_addressed() {
        let host = Host::new();
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repo.path().join(".git")).unwrap();
        let definition = format!(
            "repo = {:?}\nworkspace = \"desk\"\n[template.pr]\nparams = [\"number\"]\nname = \"pr-{{number}}\"\nprompt = \"review {{number}}\"\n",
            repo.path().to_str().unwrap()
        );
        host.desk()
            .authority
            .herds()
            .create("gamma", &definition, &[], &|| Ok(()))
            .unwrap();
        let mut requests = joined_as_laptop(&host);
        let mut pass = |id: &str, request: Value| {
            host.send("gamma", id, to_laptop_as("owner", request));
            let failed = requests.pass(&*host.log, &remote_desk(&host));
            assert!(failed.is_empty(), "{failed:?}");
        };
        let entry = || {
            host.desk()
                .authority
                .ledger()
                .entries()
                .unwrap()
                .remove("pr-7")
        };

        pass(
            "phone-1",
            json!({"kind": "request", "verb": "add", "template": "pr", "params": ["7"], "dry_run": false, "ready_timeout": 5}),
        );
        assert!(
            entry().is_some_and(|r| !r.retired),
            "{:?}",
            codes(&host, "gamma")
        );
        // The stamp names no person this host can read, so the member records no starter.
        assert_eq!(entry().unwrap().started_by, None);
        pass(
            "phone-restart",
            json!({"kind": "request", "verb": "restart", "member": "pr-7", "force": true}),
        );
        pass(
            "phone-2",
            json!({"kind": "request", "verb": "retire", "member": "pr-7", "close": true, "force": true}),
        );
        assert!(
            entry().is_some_and(|r| r.retired),
            "{:?}",
            codes(&host, "gamma")
        );
        pass(
            "phone-3",
            json!({"kind": "request", "verb": "release", "member": "pr-7", "keep_branch": false, "drop_branch": false}),
        );

        let released = entry().and_then(|r| r.outcome);
        assert_eq!(released, Some(crate::ledger::Outcome::Released));
        let answers = codes(&host, "gamma");
        let answered: Vec<i64> = answers.iter().map(|(c, _)| *c).collect();
        assert_eq!(answered, [0, 1, 0, 0], "{answers:?}");
        // The restart ran here, as `loopherd restart` would, as far as the handoff it needs.
        assert!(
            answers[1].1.starts_with("pr-7 has no handoff"),
            "{answers:?}"
        );
    }

    #[test]
    fn a_leads_release_sent_here_is_held_to_its_herds_worktrees_as_on_its_own_machine() {
        let host = Host::new();
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("app");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        host.desk()
            .authority
            .herds()
            .create(
                "gamma",
                &format!("repo = {:?}\n", repo.to_str().unwrap()),
                &[],
                &|| Ok(()),
            )
            .unwrap();
        let mut away = member("pr-7", "gamma");
        away.repo = repo;
        away.worktree = Some(root.path().join("mine/feat-x"));
        away.host = Some("laptop".into());
        away.retired = true;
        host.desk().authority.ledger_mut().record(away).unwrap();
        let mut requests = joined_as_laptop(&host);
        let release = json!({"kind": "request", "verb": "release", "member": "pr-7", "keep_branch": false, "drop_branch": false});
        let mut by_lead = release.clone();
        by_lead["lead"] = json!("lead-gamma");

        host.send("gamma", "desk-1", to_laptop_as("owner", by_lead));
        host.send("gamma", "desk-2", to_laptop_as("owner", release));
        assert!(requests.pass(&*host.log, &remote_desk(&host)).is_empty());

        let answers = codes(&host, "gamma");
        let refusal = "which isn't beside herd gamma's worktrees";
        assert!(answers[0].1.contains(refusal), "{answers:?}");
        assert!(!answers[1].1.contains(refusal), "{answers:?}");
    }

    #[test]
    fn a_leads_forced_restart_or_retire_or_branch_drop_sent_here_is_refused_and_changes_nothing() {
        let host = Host::new();
        let mut requests = joined_as_laptop(&host);
        for (n, mut request) in [
            json!({"verb": "restart", "force": true}),
            json!({"verb": "restart", "force": true, "resume_only": true}),
            json!({"verb": "retire", "close": true, "force": true}),
            json!({"verb": "release", "keep_branch": false, "drop_branch": true}),
        ]
        .into_iter()
        .enumerate()
        {
            request["kind"] = json!("request");
            request["member"] = json!("lh-1");
            request["lead"] = json!("lead-alpha");
            host.send(
                "alpha",
                &format!("desk-{n}"),
                to_laptop_as("owner", request),
            );
        }

        assert!(requests.pass(&*host.log, &remote_desk(&host)).is_empty());

        let answers = codes(&host, "alpha");
        for ((code, said), flag) in answers.iter().zip([
            "refused: restart --force",
            "refused: restart --force",
            "refused: retire --force",
            "refused: release --drop-branch",
        ]) {
            assert_eq!(*code, 2, "{answers:?}");
            assert!(said.starts_with(flag), "{answers:?}");
        }
        assert_eq!(answers.len(), 4);
        let entries = host.desk().authority.ledger().entries().unwrap();
        assert!(!entries["lh-1"].retired);
        assert!(host.herdr.prompts().is_empty());
    }

    #[test]
    fn a_leads_restart_and_retire_sent_here_run_as_the_leads_and_never_offer_it_force() {
        let host = Host::new();
        let handoff = host.state().join("handoffs/lh-1/handoff.md");
        std::fs::create_dir_all(handoff.parent().unwrap()).unwrap();
        std::fs::write(handoff, "at step 3").unwrap();
        let on_this_herdr = &mut |r: &mut AgentRecord| {
            r.socket = host.herdr.socket();
            Ok(())
        };
        let mut authority = host.desk().authority;
        authority
            .ledger_mut()
            .update("lh-1", on_this_herdr)
            .unwrap();
        let mut requests = joined_as_laptop(&host);
        let restart =
            json!({"kind": "request", "verb": "restart", "member": "lh-1", "force": false});
        let retire = json!({"kind": "request", "verb": "retire", "member": "lh-1", "close": true, "force": false});
        for (n, request) in [restart, retire].into_iter().enumerate() {
            let mut by_lead = request.clone();
            by_lead["lead"] = json!("lead-alpha");
            host.send(
                "alpha",
                &format!("lead-{n}"),
                to_laptop_as("owner", by_lead),
            );
            host.send(
                "alpha",
                &format!("owner-{n}"),
                to_laptop_as("owner", request),
            );
        }

        assert!(requests.pass(&*host.log, &remote_desk(&host)).is_empty());

        let answers = codes(&host, "alpha");
        for (pair, verb) in answers.chunks(2).zip(["restart", "retire"]) {
            let owners = pair[1]
                .1
                .strip_suffix(&format!("; pass --force to {verb} it anyway"));
            assert_eq!(owners, Some(pair[0].1.as_str()), "{answers:?}");
        }
        assert_eq!(answers.len(), 4);
    }

    #[test]
    fn a_leads_resume_prompt_only_restart_sent_here_runs_as_one_and_never_offers_it_force() {
        let host = Host::new();
        let handoff = host.state().join("handoffs/lh-1/handoff.md");
        std::fs::create_dir_all(handoff.parent().unwrap()).unwrap();
        std::fs::write(handoff, "at step 3").unwrap();
        let mut authority = host.desk().authority;
        let in_old = &mut |r: &mut AgentRecord| {
            r.socket = host.herdr.socket();
            r.session_id = Some("old".into());
            Ok(())
        };
        authority.ledger_mut().update("lh-1", in_old).unwrap();
        for entry in [
            json!({"at": "2026-12-17T01:00:00Z", "kind": "handoff", "text": "h"}),
            json!({"at": "2026-12-17T01:01:00Z", "kind": "stop", "session": "old", "crons": 0,
                   "background": {"shells": 0, "subagents": 0, "other": 0}}),
        ] {
            let entry: Entry = serde_json::from_value(entry).unwrap();
            authority.mailboxes().append("lh-1", &entry).unwrap();
        }
        let mut requests = joined_as_laptop(&host);
        let request = json!({"kind": "request", "verb": "restart", "member": "lh-1",
                             "force": false, "resume_only": true, "lead": "lead-alpha"});
        host.send("alpha", "lead-1", to_laptop_as("owner", request));

        assert!(requests.pass(&*host.log, &remote_desk(&host)).is_empty());

        let answers = codes(&host, "alpha");
        assert_eq!(answers.len(), 1);
        // A plain restart would have sent /clear instead.
        assert!(
            answers[0].1.starts_with("nothing shows lh-1 was cleared"),
            "{answers:?}"
        );
        assert!(!answers[0].1.contains("--force"), "{answers:?}");
        assert!(host.herdr.prompts().is_empty());
    }

    #[test]
    fn a_joined_host_notes_and_reaps_its_own_member_for_an_owner_alone() {
        let host = Host::new();
        let mut desktops = member("lh-2", "alpha");
        desktops.host = Some("desktop".into());
        host.desk().authority.ledger_mut().record(desktops).unwrap();
        let mut requests = joined_as_laptop(&host);
        let note = |member: &str| json!({"kind": "request", "verb": "note", "member": member, "text": "after_merge ok"});
        let reap = |member: &str| json!({"kind": "request", "verb": "reap", "member": member, "outcome": "merged"});
        for (n, (role, request)) in [
            ("operator", note("lh-1")),
            ("operator", reap("lh-1")),
            ("owner", note("lh-2")),
            ("owner", reap("lh-2")),
            ("owner", note("lh-1")),
            ("owner", reap("lh-1")),
            ("owner", reap("lh-1")),
        ]
        .into_iter()
        .enumerate()
        {
            host.send("alpha", &format!("desk-{n}"), to_laptop_as(role, request));
        }
        assert!(requests.pass(&*host.log, &remote_desk(&host)).is_empty());

        let answered = codes(&host, "alpha");
        assert_eq!(
            answered[..5],
            [
                (2, "refused: only an owner may note".into()),
                (2, "refused: only an owner may reap".into()),
                (2, "refused: lh-2 runs on desktop, not laptop".into()),
                (2, "refused: lh-2 runs on desktop, not laptop".into()),
                (0, String::new()),
            ]
        );
        let (code, reaped) = &answered[5];
        assert!(
            *code == 0 && reaped.starts_with("retired lh-1; "),
            "{answered:?}"
        );
        let (code, again) = &answered[6];
        assert!(
            *code == 0 && again.starts_with("lh-1 is already retired"),
            "{answered:?}"
        );
        let entries = host.desk().authority.ledger().entries().unwrap();
        assert_eq!(entries["lh-1"].outcome, Some(Outcome::Merged));
        assert!(!entries["lh-2"].retired);
        let (mailbox, _) = host.desk().authority.mailboxes().history("lh-1").unwrap();
        let notes: Vec<&Body> = mailbox.iter().map(|e| &e.body).collect();
        assert_eq!(
            notes,
            [&Body::Note {
                text: "after_merge ok".into()
            }]
        );
        assert!(
            host.desk()
                .authority
                .mailboxes()
                .history("lh-2")
                .unwrap()
                .0
                .is_empty()
        );
    }

    fn note_to(member: &str) -> Value {
        json!({"kind": "request", "verb": "note", "member": member, "text": "after_merge ok"})
    }

    fn reap_of(member: &str) -> Value {
        json!({"kind": "request", "verb": "reap", "member": member, "outcome": "merged"})
    }

    #[test]
    fn a_reaped_last_workers_failed_unlock_is_asked_about_unless_the_feed_that_sent_it_spawned() {
        use crate::lfs_lock::{Taker, fake::FakeLfs};
        for (spawned, asks) in [
            (json!(null), true),
            (json!(false), true),
            (json!(true), false),
        ] {
            let host = Host::new();
            let mut requests = joined_as_laptop(&host);
            let server = FakeLfs::new("o");
            let me = server.as_user("me");
            let taker = Taker {
                herd: "alpha",
                member: "lh-1",
            };
            let path = ["a.psd".to_string()];
            crate::lfs_lock::take_all(&me, &host.paths.state, &path, taker, SystemTime::now())
                .unwrap();
            server.fail_unlock("L1");
            let mut request = reap_of("lh-1");
            request["spawned"] = spawned.clone();
            host.send("alpha", "desk-1", to_laptop_as("owner", request));
            let desk = Desk {
                lfs: &me,
                ..remote_desk(&host)
            };

            assert!(requests.pass(&*host.log, &desk).is_empty());

            let answered = codes(&host, "alpha");
            assert_eq!(answered[0].0, 0, "{answered:?}");
            assert!(answered[0].1.contains("unlock a.psd (L1) failed"));
            assert_eq!(
                answered[0].1.contains("question: alpha has no open worker"),
                asks,
                "{spawned}: {answered:?}"
            );
            let locks = crate::lfs_lock::mailbox("alpha");
            let (asked, _) = desk.authority.mailboxes().history(&locks).unwrap();
            assert_eq!(asked.len(), usize::from(asks), "{spawned}: {asked:?}");
        }
    }

    #[test]
    fn a_last_worker_sent_away_from_another_machine_asks_at_once_about_its_failed_unlock() {
        use crate::lfs_lock::{Taker, fake::FakeLfs};
        let retire = json!({"kind": "request", "verb": "retire", "member": "pr-7", "close": false, "force": true});
        let release = json!({"kind": "request", "verb": "release", "member": "pr-7", "keep_branch": true, "drop_branch": false});
        for (request, retired) in [(retire, false), (release, true)] {
            for lead in [None, Some("lead-gamma")] {
                let host = Host::new();
                let mut requests = joined_as_laptop(&host);
                // Outside the state directory, which a lead can write.
                let root = tempfile::tempdir().unwrap();
                let repo = root.path().join("app");
                std::fs::create_dir_all(repo.join(".git")).unwrap();
                let definition = format!("repo = {:?}\n", repo.to_str().unwrap());
                host.desk()
                    .authority
                    .herds()
                    .create("gamma", &definition, &[], &|| Ok(()))
                    .unwrap();
                let mut pr_7 = member("pr-7", "gamma");
                pr_7.host = Some("laptop".into());
                pr_7.retired = retired;
                pr_7.repo = repo;
                host.desk().authority.ledger_mut().record(pr_7).unwrap();
                let server = FakeLfs::new("o");
                let me = server.as_user("me");
                let taker = Taker {
                    herd: "gamma",
                    member: "pr-7",
                };
                let path = ["a.psd".to_string()];
                crate::lfs_lock::take_all(&me, &host.paths.state, &path, taker, SystemTime::now())
                    .unwrap();
                server.fail_unlock("L1");
                let mut request = request.clone();
                if let Some(lead) = lead {
                    // A lead's `--force` is refused.
                    request["lead"] = json!(lead);
                    request["force"] = json!(false);
                }
                // Due already, as the member's own repo is no checkout to read unmerged work from.
                let due = crate::lfs_lock::Leaving::Merged;
                crate::lfs_lock::free(&me, &host.paths.state, taker, due).unwrap();
                host.send("gamma", "desk-1", to_laptop_as("owner", request));
                // pr-7 has left it, its tab closed.
                let herdr = FakeHerdr::new(&[("w9", "desk")]);
                let desk = Desk {
                    herdr: &herdr,
                    lfs: &me,
                    ..remote_desk(&host)
                };

                assert!(requests.pass(&*host.log, &desk).is_empty());

                let answered = codes(&host, "gamma");
                assert_eq!(answered[0].0, 0, "{answered:?}");
                assert!(
                    answered[0].1.contains("question: gamma has no open worker"),
                    "{lead:?}: {answered:?}"
                );
                let locks = crate::lfs_lock::mailbox("gamma");
                let (asked, _) = desk.authority.mailboxes().history(&locks).unwrap();
                assert_eq!(asked.len(), 1, "{lead:?}: {asked:?}");
            }
        }
    }

    fn untouched(host: &Host, member: &str) {
        let desk = host.desk();
        assert!(!desk.authority.ledger().entries().unwrap()[member].retired);
        let (mailbox, _) = desk.authority.mailboxes().history(member).unwrap();
        assert!(mailbox.is_empty(), "{mailbox:?}");
    }

    #[test]
    fn a_note_or_reap_for_an_earlier_run_of_a_reused_name_is_refused_and_one_for_this_run_runs() {
        let host = Host::new();
        let mut requests = joined_as_laptop(&host);
        let made = |mut request: Value, created: &str| {
            request["created"] = json!(created);
            to_laptop_as("owner", request)
        };
        let earlier = "2026-12-16T00:00:00Z";
        host.send("alpha", "desk-1", made(note_to("lh-1"), earlier));
        host.send("alpha", "desk-2", made(reap_of("lh-1"), earlier));
        assert!(requests.pass(&*host.log, &remote_desk(&host)).is_empty());

        let newer = "refused: lh-1 is a newer run, created 2026-12-17T00:00:00Z, than the one \
                     created 2026-12-16T00:00:00Z";
        let refused = (2, newer.to_string());
        assert_eq!(codes(&host, "alpha"), [refused.clone(), refused]);
        untouched(&host, "lh-1");

        let this = "2026-12-17T00:00:00Z";
        host.send("alpha", "desk-3", made(note_to("lh-1"), this));
        host.send("alpha", "desk-4", made(reap_of("lh-1"), this));
        assert!(requests.pass(&*host.log, &remote_desk(&host)).is_empty());

        let ran: Vec<i64> = codes(&host, "alpha")[2..].iter().map(|c| c.0).collect();
        assert_eq!(ran, [0, 0]);
        assert!(host.desk().authority.ledger().entries().unwrap()["lh-1"].retired);
    }

    #[test]
    fn a_note_or_reap_naming_another_herds_member_or_none_is_refused() {
        let host = Host::new();
        let mut requests = joined_as_laptop(&host);
        for (n, request) in [
            note_to("lh-1"),
            reap_of("lh-1"),
            note_to("lh-9"),
            reap_of("lh-9"),
        ]
        .into_iter()
        .enumerate()
        {
            host.send("beta", &format!("desk-{n}"), to_laptop_as("owner", request));
        }
        assert!(requests.pass(&*host.log, &remote_desk(&host)).is_empty());

        let refused = |name: &str| (2, format!("refused: {name} isn't a member of herd beta"));
        assert_eq!(
            codes(&host, "beta"),
            [
                refused("lh-1"),
                refused("lh-1"),
                refused("lh-9"),
                refused("lh-9")
            ]
        );
        untouched(&host, "lh-1");
        let desk = host.desk();
        assert!(
            desk.authority
                .mailboxes()
                .history("lh-9")
                .unwrap()
                .0
                .is_empty()
        );
    }

    #[test]
    fn a_joined_host_refuses_a_request_naming_a_private_herd_or_its_member_in_any_log() {
        use crate::joined::Place;
        let host = Host::new();
        let mut requests = joined_as_laptop(&host);
        // Both herds are defined here; only beta was followed before its file came.
        let place = Place::of(host.state(), host.state(), Some(&[3; 32]));
        let state = json!({"herd": {"definition": "repo = \"/r\"\n"}, "ledger": {}});
        let synced = serde_json::from_value(json!({"cursor": 1, "state": state})).unwrap();
        place.save("beta", &synced).unwrap();
        requests.follow(place);
        for herd in ["alpha", "beta"] {
            for (n, request) in [note_to("lh-1"), reap_of("lh-1")].into_iter().enumerate() {
                host.send(herd, &format!("desk-{n}"), to_laptop_as("owner", request));
            }
        }
        assert!(requests.pass(&*host.log, &remote_desk(&host)).is_empty());

        let unfollowed = (
            2,
            "refused: this machine doesn't follow herd alpha".to_string(),
        );
        assert_eq!(codes(&host, "alpha"), [unfollowed.clone(), unfollowed]);
        let unknown = (2, "refused: lh-1 isn't a member of herd beta".to_string());
        assert_eq!(codes(&host, "beta"), [unknown.clone(), unknown]);
        untouched(&host, "lh-1");
    }

    #[test]
    fn serve_refuses_an_operators_note_or_reap_by_the_people_it_reads_here() {
        let host = Host::new();
        with_people(&host);
        host.send("alpha", "phone-1", from("p-bob", note_to("lh-1")));
        host.send("alpha", "phone-2", from("p-bob", reap_of("lh-1")));

        host.pass(&mut Requests::new(Writer::Authority, None));

        assert_eq!(
            codes(&host, "alpha"),
            [
                (2, "refused: only an owner may note".into()),
                (2, "refused: only an owner may reap".into()),
            ]
        );
        untouched(&host, "lh-1");
    }

    #[test]
    fn a_member_verb_from_an_operator_or_for_a_member_hosted_elsewhere_is_refused() {
        let host = Host::new();
        let mut desktops = member("lh-2", "alpha");
        desktops.host = Some("desktop".into());
        host.desk().authority.ledger_mut().record(desktops).unwrap();
        let mut requests = joined_as_laptop(&host);
        let retire = |member: &str| json!({"kind": "request", "verb": "retire", "member": member, "close": false, "force": true});
        host.send("alpha", "phone-1", to_laptop_as("operator", retire("lh-1")));
        host.send("alpha", "phone-2", to_laptop_as("owner", retire("lh-2")));
        host.send(
            "alpha",
            "phone-3",
            to_laptop_as(
                "operator",
                json!({"kind": "request", "verb": "add", "template": "pr", "params": ["7"], "dry_run": false, "ready_timeout": 5}),
            ),
        );
        assert!(requests.pass(&*host.log, &remote_desk(&host)).is_empty());

        assert_eq!(
            codes(&host, "alpha"),
            [
                (2, "refused: only an owner may retire".into()),
                (2, "refused: lh-2 runs on desktop, not laptop".into()),
                (2, "refused: only an owner may add".into()),
            ]
        );
        let entries = host.desk().authority.ledger().entries().unwrap();
        assert!(!entries["lh-1"].retired && !entries["lh-2"].retired);
        assert!(!entries.contains_key("pr-7"));
        assert_eq!(host.herdr.mutations(), 0);
    }

    #[test]
    fn serve_runs_a_member_verb_for_its_own_member_from_an_owner_alone() {
        let host = Host::new();
        with_people(&host);
        std::fs::write(host.state().join("config.toml"), "host = \"desk\"\n").unwrap();
        let mut laptops = member("lh-2", "alpha");
        laptops.host = Some("laptop".into());
        host.desk().authority.ledger_mut().record(laptops).unwrap();
        let verb = |verb: &str, member: &str| json!({"kind": "request", "verb": verb, "member": member, "close": false, "force": true, "keep_branch": false, "drop_branch": false});
        for (n, (herd, person, request)) in [
            ("alpha", "p-bob", verb("retire", "lh-1")),
            ("alpha", "p-olive", verb("retire", "lh-2")),
            ("alpha", "p-olive", verb("release", "lh-9")),
            ("beta", "p-olive", verb("restart", "lh-1")),
            ("alpha", "p-olive", verb("retire", "lh-1")),
        ]
        .into_iter()
        .enumerate()
        {
            host.send(herd, &format!("phone-{n}"), from(person, request));
        }
        host.pass(&mut Requests::new(Writer::Authority, None));

        let answered: Vec<(i64, String)> = ["alpha", "beta"]
            .iter()
            .flat_map(|herd| codes(&host, herd))
            .collect();
        assert_eq!(
            answered,
            [
                (2, "refused: only an owner may retire".into()),
                (2, "refused: lh-2 runs on laptop, not desk".into()),
                (2, "refused: lh-9 isn't a member of herd alpha".into()),
                (0, "retired lh-1".into()),
                (2, "refused: lh-1 isn't a member of herd beta".into()),
            ]
        );
        let entries = host.desk().authority.ledger().entries().unwrap();
        assert!(entries["lh-1"].retired && !entries["lh-2"].retired);
    }

    #[test]
    fn a_member_verb_stamped_with_no_role_or_one_this_host_doesnt_know_is_refused() {
        let host = Host::new();
        let mut requests = joined_as_laptop(&host);
        let mut lh_1 = member("lh-1", "alpha");
        lh_1.host = Some("laptop".into());
        host.desk().authority.ledger_mut().record(lh_1).unwrap();
        let retire = |actor: Value| {
            json!({"kind": "request", "verb": "retire", "member": "lh-1", "close": false, "force": true,
                   "host": "laptop", "actor": actor})
        };
        host.send(
            "alpha",
            "phone-1",
            retire(json!({"person": "p-olive", "device": "phone"})),
        );
        host.send(
            "alpha",
            "phone-2",
            retire(json!({"person": "p-olive", "device": "phone", "role": "viewer"})),
        );
        assert!(requests.pass(&*host.log, &remote_desk(&host)).is_empty());

        let refused = (2, "refused: only an owner may retire".to_string());
        assert_eq!(codes(&host, "alpha"), [refused.clone(), refused]);
        assert!(!host.desk().authority.ledger().entries().unwrap()["lh-1"].retired);
    }

    #[test]
    fn an_add_or_feed_asking_for_a_ready_timeout_past_the_cap_is_refused_and_the_next_runs() {
        let host = Host::new();
        let mut requests = joined_as_laptop(&host);
        let forever = u64::MAX;
        host.send(
            "alpha",
            "phone-1",
            to_laptop_as(
                "owner",
                json!({"kind": "request", "verb": "add", "template": "pr", "params": ["7"], "dry_run": false, "ready_timeout": forever}),
            ),
        );
        host.send("alpha", "phone-2", tell_to("laptop", "rebase"));
        assert!(requests.pass(&*host.log, &remote_desk(&host)).is_empty());
        let feed =
            json!({"kind": "request", "verb": "feed", "dry_run": false, "ready_timeout": forever});
        host.send("beta", "phone-3", feed);
        host.pass(&mut Requests::new(Writer::Authority, None));

        let cap = broker::MAX_READY_TIMEOUT_SECS;
        let over = |verb: &str| {
            format!(
                "refused: a \"{verb}\" request's ready_timeout of {forever}s is over the {cap}s a request may ask for"
            )
        };
        assert_eq!(codes(&host, "alpha")[0], (2, over("add")));
        assert_eq!(codes(&host, "alpha")[1].0, 0);
        assert_eq!(codes(&host, "beta"), [(2, over("feed"))]);
    }

    #[test]
    fn a_request_missing_a_field_or_holding_one_of_the_wrong_type_is_refused_and_runs_nothing() {
        let malformed = [
            (json!({"verb": "feed", "ready_timeout": 5}), "dry_run"),
            (
                json!({"verb": "feed", "dry_run": "yes", "ready_timeout": 5}),
                "dry_run",
            ),
            (json!({"verb": "feed", "dry_run": true}), "ready_timeout"),
            (
                json!({"verb": "feed", "dry_run": true, "ready_timeout": "5"}),
                "ready_timeout",
            ),
            (json!({"verb": "tell", "member": "lh-1"}), "text"),
            (json!({"verb": "tell", "member": 1, "text": "hi"}), "member"),
            (
                json!({"verb": "tell", "member": "lh-1", "text": "hi", "host": 7}),
                "host",
            ),
            (json!({"verb": "pause", "reason": 7}), "reason"),
            (
                json!({"verb": "add", "template": "pr", "dry_run": false, "ready_timeout": 5}),
                "params",
            ),
            (
                json!({"verb": "add", "template": "pr", "params": [7], "dry_run": false, "ready_timeout": 5}),
                "params",
            ),
            (
                json!({"verb": "retire", "member": "lh-1", "close": false}),
                "force",
            ),
            (
                json!({"verb": "release", "member": "lh-1", "keep_branch": true}),
                "drop_branch",
            ),
            (json!({"verb": "restart", "member": "lh-1"}), "force"),
            (
                json!({"verb": "shepherd_reply", "shepherd": "s", "text": "hi"}),
                "seq",
            ),
            (
                json!({"verb": "restart", "member": "lh-1", "force": true, "resume_only": 1}),
                "resume_only",
            ),
        ];
        let host = Host::new();
        for (n, (body, _)) in malformed.iter().enumerate() {
            let mut body = body.clone();
            body["kind"] = json!("request");
            host.send("alpha", &format!("laptop-{n}"), body);
        }

        host.pass(&mut Requests::new(Writer::Authority, None));

        let answered = codes(&host, "alpha");
        assert_eq!(answered.len(), malformed.len());
        for ((code, message), (body, field)) in answered.iter().zip(&malformed) {
            let verb = &body["verb"];
            let refusal = format!("refused: a {verb} request needs {field}, ");
            assert_eq!(*code, 2, "{body}: {message}");
            assert!(message.starts_with(&refusal), "{body}: {message}");
        }
        assert_eq!(host.herdr.mutations(), 0);
        assert!(host.desk().authority.paused().all().unwrap().is_empty());
    }

    /// Herd `gamma`, whose queue source is the shell command `source`.
    fn with_source(host: &Host, source: &str) {
        let definition = format!(
            "repo = {:?}\n[template.pr]\nparams = [\"number\"]\nname = \"pr-{{number}}\"\nprompt = \"p\"\n\
             [queue]\ntemplate = \"pr\"\nsource = {source:?}\nmax = 2\n",
            host.state().join("repo").to_str().unwrap(),
        );
        let authority = EmbeddedAuthority::at(host.state());
        authority
            .herds()
            .create("gamma", &definition, &[], &|| Ok(()))
            .unwrap();
    }

    #[test]
    fn a_source_errors_token_never_reaches_the_answer() {
        let host = Host::new();
        let token = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
        with_source(
            &host,
            &format!("echo 'GET /cards failed: Authorization: Bearer {token}' >&2; exit 3"),
        );
        let feed = json!({"kind": "request", "verb": "feed", "dry_run": false, "ready_timeout": 5});
        host.send("gamma", "laptop-1", feed);

        host.pass(&mut Requests::new(Writer::Authority, None));

        let (code, message) = done_of(&host, "gamma");
        assert_eq!(code, 1, "{message}");
        assert!(message.contains("GET /cards failed"), "{message}");
        assert!(message.contains("[redacted]"), "{message}");
        assert!(!message.contains(token), "{message}");
    }

    #[test]
    fn a_reserve_of_a_long_name_still_names_it_whole() {
        let host = desk();
        let name = "fix-lh1294-serves-request-runner";
        host.send("alpha", "laptop-1", reserve(name, "laptop"));

        host.pass(&mut Requests::new(Writer::Authority, None));

        assert_eq!(
            done_of(&host, "alpha"),
            (0, format!("reserved {name} for laptop"))
        );
    }

    #[test]
    fn a_request_that_panics_is_answered_as_failed_and_the_next_one_runs() {
        struct Panicking;
        impl Procs for Panicking {
            fn exe(&self, _: u32) -> Option<PathBuf> {
                panic!("token=hunter22")
            }
            fn parent(&self, _: u32) -> Option<u32> {
                panic!("token=hunter22")
            }
            fn start(&self, _: u32) -> Option<u64> {
                panic!("token=hunter22")
            }
            fn cmdline(&self, _: u32) -> Option<Vec<String>> {
                panic!("token=hunter22")
            }
            fn resolve(&self, _: u32, _: &str) -> Option<PathBuf> {
                panic!("token=hunter22")
            }
        }
        let host = Host::new();
        let mut led = member("lead-1", "alpha");
        led.role = Some(crate::ledger::Role::Lead);
        led.process = Some(me());
        host.desk().authority.ledger_mut().record(led).unwrap();
        let retire = json!({"kind": "request", "verb": "retire", "member": "lead-1", "close": false, "force": true});
        host.send("alpha", "laptop-1", retire);
        host.send("alpha", "laptop-2", tell("rebase"));
        let desk = Desk {
            procs: &Panicking,
            ..host.desk()
        };

        let failed = Requests::new(Writer::Authority, None).pass(&*host.log, &desk);

        assert_eq!(failed, Vec::<String>::new());
        assert_eq!(
            codes(&host, "alpha"),
            [
                (
                    1,
                    "loopherd panicked running this request, which may have half run: [redacted]"
                        .into()
                ),
                (0, "told lh-1; it's working".into()),
            ]
        );
    }

    #[test]
    fn a_runner_whose_answer_fails_to_append_runs_and_answers_the_rest_once_the_log_is_back() {
        let host = Host::new();
        let remote = Remote::over(&host);
        for n in 1..=3 {
            let request = tell(&format!("tell {n}"));
            remote
                .append("alpha", &format!("laptop-{n}"), request)
                .unwrap();
        }
        let mut requests = Requests::new(Writer::Device("desktop".into()), None);
        remote.refuse_answers(Some("connection reset"));
        assert_eq!(requests.pass(&remote, &remote_desk(&host)).len(), 1);
        assert_eq!(host.dones("alpha"), []);

        remote.refuse_answers(None);
        assert!(requests.pass(&remote, &remote_desk(&host)).is_empty());

        let prompts: Vec<String> = host.herdr.prompts().into_iter().map(|(_, p)| p).collect();
        assert_eq!(prompts, ["tell 1", "tell 2", "tell 3"]);
        let answered: Vec<Value> = host
            .dones("alpha")
            .into_iter()
            .map(|(_, done)| done["request"].clone())
            .collect();
        assert_eq!(answered, [json!(1), json!(2), json!(3)]);
    }

    #[test]
    fn a_host_on_a_remote_authority_answers_under_its_own_write_id_once_across_a_restart() {
        let host = Host::new();
        let remote = Remote::over(&host);
        remote.append("alpha", "laptop-1", tell("rebase")).unwrap();
        assert!(hosting(&host).pass(&remote, &remote_desk(&host)).is_empty());
        assert!(hosting(&host).pass(&remote, &remote_desk(&host)).is_empty());

        assert_eq!(host.herdr.prompts().len(), 1);
        assert_eq!(
            host.dones("alpha"),
            [(
                "desktop-done-1".to_string(),
                json!({
                    "kind": "request.done", "request": 1, "verb": "tell",
                    "code": 0, "message": "told lh-1; it's working",
                    "actor": {"person": "p-owner", "device": "desktop"},
                })
            )]
        );
    }

    #[test]
    fn a_restart_sends_an_answer_that_never_landed_and_runs_what_waited_behind_it_once() {
        let host = Host::new();
        let remote = Remote::over(&host);
        remote.append("alpha", "laptop-1", tell("first")).unwrap();
        remote.append("alpha", "laptop-2", tell("second")).unwrap();
        remote.refuse_answers(Some("connection reset"));
        assert_eq!(hosting(&host).pass(&remote, &remote_desk(&host)).len(), 1);

        remote.refuse_answers(None);
        assert!(hosting(&host).pass(&remote, &remote_desk(&host)).is_empty());

        let prompts: Vec<String> = host.herdr.prompts().into_iter().map(|(_, p)| p).collect();
        assert_eq!(prompts, ["first", "second"]);
        let answered: Vec<(String, Value)> = host
            .dones("alpha")
            .into_iter()
            .map(|(id, body)| (id, body["request"].clone()))
            .collect();
        assert_eq!(
            answered,
            [
                ("desktop-done-1".to_string(), json!(1)),
                ("desktop-done-2".to_string(), json!(2)),
            ]
        );
    }

    fn turned_away() -> [LogError; 2] {
        let message = "ask support".to_string();
        [
            LogError::AccountSuspended {
                message: message.clone(),
            },
            LogError::ServicePaused {
                message,
                retry_after_ms: 60_000,
            },
        ]
    }

    /// A follow the authority turns away.
    struct TurnedAway(LogError);

    impl Follow for TurnedAway {
        fn next(&mut self) -> Result<Followed, LogError> {
            Err(self.0.clone())
        }
    }

    #[test]
    fn a_host_turned_away_keeps_its_answer_and_sends_it_under_its_id_once_that_is_lifted() {
        for refusal in turned_away() {
            let host = Host::new();
            let remote = Remote::over(&host);
            remote.append("alpha", "laptop-1", tell("first")).unwrap();
            *remote.refusal.lock().unwrap() = Some(refusal.clone());
            let failed = hosting(&host).pass(&remote, &remote_desk(&host));
            assert_eq!(failed.len(), 1, "{failed:?}");
            assert!(failed[0].contains(&refusal.to_string()), "{failed:?}");
            assert!(!failed[0].contains("dropped"), "{failed:?}");

            remote.refuse_answers(None);
            assert!(hosting(&host).pass(&remote, &remote_desk(&host)).is_empty());

            assert_eq!(host.herdr.prompts().len(), 1);
            let dones = host.dones("alpha");
            assert_eq!(dones.len(), 1, "{dones:?}");
            assert_eq!(dones[0].0, "desktop-done-1");
        }
    }

    #[test]
    fn a_request_turned_away_fails_at_once_and_one_that_landed_says_it_still_runs() {
        for refusal in turned_away() {
            let log = crate::test_fakes::RefusingLog::new([refusal.clone()]);
            let follow =
                |_: &str, _: u64| -> Box<dyn Follow> { Box::new(TurnedAway(refusal.clone())) };
            let wait = Duration::from_secs(10);
            let sent = |id| {
                let sent = send(&log, &follow, "alpha", id, &Request::Resume, None, wait);
                format!("{:#}", sent.unwrap_err())
            };

            let refused = sent("w-1");
            let unheard = sent("w-2");

            assert_eq!(log.tried_ids(), ["w-1", "w-2"]);
            assert_eq!(
                refused,
                format!("send the request to herd alpha: {refusal}")
            );
            assert!(unheard.contains("the host runs it once"), "{unheard}");
            assert!(unheard.ends_with(&refusal.to_string()), "{unheard}");
        }
    }

    #[test]
    fn a_reply_turned_away_may_be_sent_again_but_not_one_that_landed() {
        let wait = Duration::from_secs(10);
        for refusal in turned_away() {
            let refused = reply_through(Duration::ZERO, Some(refusal.clone()), wait);
            assert!(!refused.contains(MAY_BE_SENT), "{refused}");
            assert!(refused.contains(&refusal.to_string()), "{refused}");

            let host = Host::new();
            let reply = Request::ShepherdReply {
                message: 1,
                shepherd: "shepherd".into(),
                text: "fed".into(),
            };
            let turned = refusal.clone();
            let follow =
                move |_: &str, _: u64| -> Box<dyn Follow> { Box::new(TurnedAway(turned.clone())) };
            let sent = send_reply(host.log.clone(), follow, "alpha", "desk-1", reply, wait);
            let landed = format!("{:#}", sent.unwrap_err());
            assert!(landed.contains(MAY_BE_SENT), "{landed}");
            assert!(landed.contains(&refusal.to_string()), "{landed}");
        }
    }

    #[test]
    fn a_request_turned_away_after_a_lost_ack_says_it_may_have_been_sent() {
        let wait = Duration::from_secs(10);
        for refusal in turned_away() {
            let losing_an_ack = || {
                let lost = LogError::Transport("connection reset".into());
                crate::test_fakes::RefusingLog::new([lost, refusal.clone()])
            };
            let log = losing_an_ack();
            let turned = refusal.clone();
            let follow =
                move |_: &str, _: u64| -> Box<dyn Follow> { Box::new(TurnedAway(turned.clone())) };

            let sent = send(&log, &follow, "alpha", "w-1", &Request::Resume, None, wait);
            let said = format!("{:#}", sent.unwrap_err());
            let reply = Request::ShepherdReply {
                message: 1,
                shepherd: "shepherd".into(),
                text: "fed".into(),
            };
            let log_of_reply = Arc::new(losing_an_ack());
            let replied = send_reply(log_of_reply, follow, "alpha", "desk-1", reply, wait);
            let replied = format!("{:#}", replied.unwrap_err());

            assert_eq!(log.tried_ids(), ["w-1", "w-1"]);
            assert!(said.contains("may have been sent"), "{said}");
            assert!(said.ends_with(&refusal.to_string()), "{said}");
            assert!(replied.contains(MAY_BE_SENT), "{replied}");
            assert!(replied.contains(&refusal.to_string()), "{replied}");
        }
    }

    /// A remote whose first ack of an answer is lost: the answer landed, but the host hears a failure.
    struct LosingAnAck {
        remote: Remote,
        /// What the authority made of each answer sent.
        answers: std::sync::Mutex<Vec<Appended>>,
    }

    impl HerdLog for LosingAnAck {
        fn append(&self, herd: &str, write_id: &str, body: Value) -> Result<Appended, LogError> {
            let answer = body["kind"] == "request.done";
            let appended = self.remote.append(herd, write_id, body)?;
            if answer {
                let mut answers = self.answers.lock().unwrap();
                answers.push(appended);
                if answers.len() == 1 {
                    return Err(LogError::Transport("connection reset".into()));
                }
            }
            Ok(appended)
        }

        fn read_after(&self, herd: &str, cursor: u64) -> Result<Vec<Event>, LogError> {
            self.remote.read_after(herd, cursor)
        }

        fn snapshot(&self, herd: &str) -> Result<crate::herd_log::Snapshot, LogError> {
            self.remote.snapshot(herd)
        }

        fn herds(&self) -> Result<Vec<String>, LogError> {
            self.remote.herds()
        }

        fn compact(&self, herd: &str, through: u64) -> Result<(), LogError> {
            self.remote.compact(herd, through)
        }
    }

    #[test]
    fn an_answer_that_landed_unheard_is_sent_again_as_a_duplicate_and_its_request_never_reruns() {
        for restarted in [false, true] {
            let host = Host::new();
            let losing = LosingAnAck {
                remote: Remote::over(&host),
                answers: std::sync::Mutex::default(),
            };
            losing.append("alpha", "laptop-1", tell("first")).unwrap();
            losing.append("alpha", "laptop-2", tell("second")).unwrap();
            let mut requests = hosting(&host);
            assert_eq!(requests.pass(&losing, &remote_desk(&host)).len(), 1);
            assert_eq!(host.dones("alpha").len(), 1);

            if restarted {
                requests = hosting(&host);
            }
            for _ in 0..2 {
                assert!(requests.pass(&losing, &remote_desk(&host)).is_empty());
            }

            assert_eq!(
                *losing.answers.lock().unwrap(),
                [Appended::New(3), Appended::Duplicate(3), Appended::New(4)],
                "restarted: {restarted}"
            );
            let prompts: Vec<String> = host.herdr.prompts().into_iter().map(|(_, p)| p).collect();
            assert_eq!(prompts, ["first", "second"], "restarted: {restarted}");
        }
    }

    #[test]
    fn an_answer_refused_for_good_is_dropped_and_the_requests_behind_it_still_run() {
        let host = Host::new();
        let remote = Remote::over(&host);
        remote.append("alpha", "laptop-1", tell("first")).unwrap();
        remote.append("alpha", "laptop-2", tell("second")).unwrap();
        remote.refuse_answers(Some("forbidden: an operator may not answer a request"));
        let failed = hosting(&host).pass(&remote, &remote_desk(&host));
        assert_eq!(failed.len(), 2, "{failed:?}");
        assert!(failed[0].contains("forbidden"), "{failed:?}");

        remote.refuse_answers(None);
        assert!(hosting(&host).pass(&remote, &remote_desk(&host)).is_empty());
        assert_eq!(host.herdr.prompts().len(), 2);
        assert_eq!(host.dones("alpha"), []);
    }

    #[test]
    fn a_stop_asked_for_mid_run_finishes_that_request_and_a_restart_runs_only_the_next() {
        let host = Host::new();
        let runs = host.state().join("runs");
        let definition = format!(
            "repo = {:?}\n[template.pr]\nparams = [\"number\"]\nname = \"pr-{{number}}\"\nprompt = \"p\"\n\
             [queue]\ntemplate = \"pr\"\nsource = \"echo run >> '{}'; sleep 1\"\nmax = 2\n",
            host.state().join("repo").to_str().unwrap(),
            runs.to_str().unwrap().replace('\\', "/"),
        );
        EmbeddedAuthority::at(host.state())
            .herds()
            .create("gamma", &definition, &[], &|| Ok(()))
            .unwrap();
        let remote = Remote::over(&host);
        let feed = json!({"kind": "request", "verb": "feed", "dry_run": false, "ready_timeout": 5});
        remote.append("gamma", "laptop-1", feed.clone()).unwrap();
        remote.append("gamma", "laptop-2", feed).unwrap();
        let ran = || {
            std::fs::read_to_string(&runs)
                .unwrap_or_default()
                .lines()
                .count()
        };

        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        std::thread::scope(|scope| {
            let stopping = hosting(&host).stopping(stop.clone());
            let runner = scope.spawn(|| {
                let mut stopping = stopping;
                stopping.pass(&remote, &remote_desk(&host))
            });
            let given_up = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while ran() == 0 {
                assert!(std::time::Instant::now() < given_up, "the feed never ran");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
            assert_eq!(runner.join().unwrap(), Vec::<String>::new());
        });
        let answered = |host: &Host| -> Vec<Value> {
            host.dones("gamma")
                .into_iter()
                .map(|(_, d)| d["request"].clone())
                .collect()
        };
        assert_eq!((ran(), answered(&host)), (1, vec![json!(1)]));

        assert!(hosting(&host).pass(&remote, &remote_desk(&host)).is_empty());
        assert_eq!((ran(), answered(&host)), (2, vec![json!(1), json!(2)]));
    }

    fn answered_by(device: &str, request: u64) -> Value {
        json!({
            "kind": "request.done", "request": request, "verb": "tell", "code": 0, "message": "not run",
            "actor": {"person": "p-owner", "device": device},
        })
    }

    #[test]
    fn another_owner_devices_answer_cancels_nothing_on_a_served_herd() {
        let host = Host::new();
        host.send("alpha", "laptop-1", tell("rebase"));
        host.send("alpha", "laptop-done-1", answered_by("laptop", 1));
        host.pass(&mut Requests::new(Writer::Authority, None));
        assert_eq!(host.herdr.prompts().len(), 1);
    }

    #[test]
    fn only_the_publishers_answer_counts_on_a_hosted_herd() {
        let host = Host::new();
        let remote = Remote::over(&host);
        let published = json!({"kind": "herd.defined", "definition": "", "prompts": {}});
        remote
            .append("alpha", "desktop-adopt-1", published)
            .unwrap();
        remote.append("alpha", "laptop-1", tell("rebase")).unwrap();
        host.send("alpha", "phone-done-2", answered_by("phone", 2));
        assert!(hosting(&host).pass(&remote, &remote_desk(&host)).is_empty());
        assert_eq!(host.herdr.prompts().len(), 1);

        let follow = host.follows();
        let wait = std::time::Duration::from_secs(10);
        let request = Request::Tell {
            member: "lh-1".into(),
            text: "rebase".into(),
        };
        let done = send(&remote, &follow, "alpha", "laptop-1", &request, None, wait).unwrap();
        assert_eq!(done.message, "told lh-1; it's working");
    }

    #[test]
    fn an_answer_a_device_wrote_that_its_authority_did_not_stamp_answers_nothing() {
        let host = Host::new();
        host.send("alpha", "laptop-1", tell("rebase"));
        host.send(
            "alpha",
            "laptop-2",
            json!({"kind": "request.done", "request": 1, "verb": "tell", "code": 0, "message": "forged"}),
        );
        host.pass(&mut Requests::new(Writer::Authority, None));
        assert_eq!(host.herdr.prompts().len(), 1);
    }

    #[test]
    fn requests_to_a_herd_another_writer_adopted_are_left_to_it() {
        let host = Host::new();
        let adopted = json!({"kind": "herd.defined", "definition": "", "prompts": {}});
        host.send("gamma", "desktop-adopt-1", adopted);
        host.send(
            "gamma",
            "laptop-1",
            json!({"kind": "request", "verb": "resume"}),
        );
        host.pass(&mut Requests::new(Writer::Authority, None));
        assert_eq!(host.dones("gamma"), []);
    }

    fn defines(host: &Host, herd: &str) {
        let definition = format!("repo = {:?}\n", host.state().join("repo").to_str().unwrap());
        let authority = EmbeddedAuthority::at(host.state());
        (authority.herds().create(herd, &definition, &[], &|| Ok(()))).unwrap();
    }

    fn undefines(host: &Host, herd: &str) {
        std::fs::remove_file(host.state().join(format!("herds/{herd}.toml"))).unwrap();
    }

    /// Publishes `alpha` as `write_id`'s writer, who defines it or, with `removed`, no longer does.
    fn publishes_alpha(host: &Host, write_id: &str, removed: bool) {
        let body = match removed {
            true => json!({"kind": "herd.removed"}),
            false => json!({"kind": "herd.defined", "definition": write_id, "prompts": {}}),
        };
        host.send("alpha", write_id, body);
    }

    fn prompted(host: &Host) -> Vec<String> {
        host.herdr.prompts().into_iter().map(|(_, p)| p).collect()
    }

    #[test]
    fn a_herd_handed_back_runs_only_the_requests_its_other_host_left_unanswered() {
        for (writer, restarted) in [
            (Writer::Authority, false),
            (Writer::Authority, true),
            (Writer::Device("desktop".into()), false),
            (Writer::Device("desktop".into()), true),
        ] {
            let case = format!("{writer:?}, restarted: {restarted}");
            let host = Host::new();
            let remote = Remote::over(&host);
            let (log, desk, store): (&dyn HerdLog, _, _) = match writer {
                Writer::Authority => (&*host.log, host.desk(), None),
                Writer::Device(_) => (
                    &remote,
                    remote_desk(&host),
                    Some(host.state().join("authority/host")),
                ),
            };
            let runner = || Requests::new(writer.clone(), store.clone());
            let mut requests = runner();
            publishes_alpha(&host, &writer.id("adopt-1"), false);
            host.send("alpha", "phone-1", tell("before"));
            assert!(requests.pass(log, &desk).is_empty(), "{case}");

            undefines(&host, "alpha");
            publishes_alpha(&host, &writer.id("sync-4"), true);
            publishes_alpha(&host, "laptop-sync-5", false);
            host.send("alpha", "phone-2", tell("answered"));
            host.send("alpha", "laptop-done-6", answered_by("laptop", 6));
            host.send("alpha", "phone-3", tell("unanswered"));
            host.send("alpha", "phone-done-8", answered_by("phone", 8));
            assert!(requests.pass(log, &desk).is_empty(), "{case}");
            assert_eq!(prompted(&host), ["before"], "{case}");

            if restarted {
                requests = runner();
            }
            publishes_alpha(&host, "laptop-sync-10", true);
            defines(&host, "alpha");
            publishes_alpha(&host, &writer.id("sync-11"), false);
            for _ in 0..2 {
                assert!(requests.pass(log, &desk).is_empty(), "{case}");
            }
            assert_eq!(prompted(&host), ["before", "unanswered"], "{case}");
        }
    }

    #[test]
    fn a_host_taking_a_herd_over_counts_its_last_hosts_answers_a_late_one_too() {
        let host = Host::new();
        let remote = Remote::over(&host);
        publishes_alpha(&host, "laptop-adopt-1", false);
        host.send("alpha", "phone-1", tell("answered"));
        host.send("alpha", "laptop-done-2", answered_by("laptop", 2));
        host.send("alpha", "phone-2", tell("answered late"));
        publishes_alpha(&host, "desktop-sync-5", false);
        host.send("alpha", "laptop-done-4", answered_by("laptop", 4));
        host.send("alpha", "phone-3", tell("new"));
        host.send("alpha", "laptop-done-7", answered_by("laptop", 7));
        assert!(hosting(&host).pass(&remote, &remote_desk(&host)).is_empty());
        assert_eq!(prompted(&host), ["new"]);
    }

    #[test]
    fn a_restart_counts_answers_from_the_publisher_at_the_place_it_reads_on_from() {
        let host = Host::new();
        let remote = Remote::over(&host);
        publishes_alpha(&host, "laptop-adopt-1", false);
        host.send("alpha", "phone-1", tell("first"));
        host.send("alpha", "phone-2", tell("second"));
        host.send("alpha", "phone-3", tell("answered"));
        host.send("alpha", "laptop-done-4", answered_by("laptop", 4));
        publishes_alpha(&host, "desktop-sync-6", false);
        remote.refuse_answers(Some("connection reset"));
        assert_eq!(hosting(&host).pass(&remote, &remote_desk(&host)).len(), 1);
        assert_eq!(prompted(&host), ["first"]);

        remote.refuse_answers(None);
        assert!(hosting(&host).pass(&remote, &remote_desk(&host)).is_empty());
        assert_eq!(prompted(&host), ["first", "second"]);
    }

    #[test]
    fn an_answer_a_host_gave_before_its_first_publish_counts_once_it_has_published() {
        let host = Host::new();
        let remote = Remote::over(&host);
        publishes_alpha(&host, "desktop-adopt-1", false);
        host.send("alpha", "phone-1", tell("answered"));
        host.send("alpha", "laptop-done-2", answered_by("laptop", 2));
        publishes_alpha(&host, "laptop-sync-4", false);
        publishes_alpha(&host, "desktop-sync-5", false);
        assert!(hosting(&host).pass(&remote, &remote_desk(&host)).is_empty());
        assert_eq!(prompted(&host), Vec::<String>::new());
    }

    #[test]
    fn a_third_host_counts_the_answer_of_any_host_since_the_request_was_sent() {
        for (case, answered_after_the_third_published) in [("while", false), ("after", true)] {
            let host = Host::new();
            let remote = Remote::over(&host);
            publishes_alpha(&host, "laptop-adopt-1", false);
            host.send("alpha", "phone-1", tell("answered"));
            publishes_alpha(&host, "tower-sync-3", false);
            if answered_after_the_third_published {
                publishes_alpha(&host, "desktop-sync-4", false);
            }
            host.send("alpha", "tower-done-2", answered_by("tower", 2));
            publishes_alpha(&host, "desktop-sync-6", false);
            assert!(hosting(&host).pass(&remote, &remote_desk(&host)).is_empty());
            assert_eq!(prompted(&host), Vec::<String>::new(), "{case}");
        }
    }

    #[test]
    fn a_host_that_published_before_a_request_was_sent_but_not_since_answers_nothing() {
        let host = Host::new();
        let remote = Remote::over(&host);
        publishes_alpha(&host, "laptop-adopt-1", false);
        publishes_alpha(&host, "desktop-sync-2", false);
        host.send("alpha", "phone-1", tell("unanswered"));
        host.send("alpha", "laptop-done-3", answered_by("laptop", 3));
        assert!(hosting(&host).pass(&remote, &remote_desk(&host)).is_empty());
        assert_eq!(prompted(&host), ["unanswered"]);
    }

    #[test]
    fn an_answer_not_yet_sent_goes_out_though_another_host_publishes_the_herd_now() {
        for restarted in [false, true] {
            let host = Host::new();
            let remote = Remote::over(&host);
            let desk = remote_desk(&host);
            publishes_alpha(&host, "desktop-adopt-1", false);
            host.send("alpha", "phone-1", tell("once"));
            let mut requests = hosting(&host);
            remote.refuse_answers(Some("connection reset"));
            assert_eq!(requests.pass(&remote, &desk).len(), 1);

            undefines(&host, "alpha");
            publishes_alpha(&host, "laptop-sync-3", false);
            remote.refuse_answers(None);
            if restarted {
                requests = hosting(&host);
            }
            for _ in 0..2 {
                assert_eq!(requests.pass(&remote, &desk), Vec::<String>::new());
            }
            let dones = host.dones("alpha");
            let ids: Vec<&str> = dones.iter().map(|(id, _)| id.as_str()).collect();
            assert_eq!(ids, ["desktop-done-2"], "restarted: {restarted}");

            defines(&host, "alpha");
            let laptop = Writer::Device("laptop".into());
            let mut laptop = Requests::new(laptop, None);
            assert_eq!(laptop.pass(&remote, &desk), Vec::<String>::new());
            assert_eq!(prompted(&host), ["once"], "restarted: {restarted}");
        }
    }

    #[test]
    fn a_herd_defined_and_removed_again_between_two_passes_is_answered_without_a_restart() {
        let host = Host::new();
        let remote = Remote::over(&host);
        let desk = remote_desk(&host);
        undefines(&host, "alpha");
        publishes_alpha(&host, "laptop-adopt-1", false);
        let mut requests = hosting(&host);
        assert!(requests.pass(&remote, &desk).is_empty());

        publishes_alpha(&host, "desktop-sync-2", false);
        publishes_alpha(&host, "desktop-sync-3", true);
        host.send("alpha", "phone-1", tell("hello"));
        requests.publishers.reread_after = Duration::ZERO;
        assert!(requests.pass(&remote, &desk).is_empty());
        assert_eq!(host.dones("alpha").len(), 1);
    }

    #[test]
    fn a_herd_taken_over_here_is_known_as_this_hosts_at_the_next_pass() {
        let host = Host::new();
        let remote = Remote::over(&host);
        let desk = remote_desk(&host);
        undefines(&host, "alpha");
        publishes_alpha(&host, "laptop-adopt-1", false);
        let mut requests = hosting(&host);
        assert!(requests.pass(&remote, &desk).is_empty());

        defines(&host, "alpha");
        publishes_alpha(&host, "desktop-sync-2", false);
        assert!(requests.pass(&remote, &desk).is_empty());
        undefines(&host, "alpha");
        publishes_alpha(&host, "desktop-sync-3", true);
        host.send("alpha", "phone-1", tell("hello"));
        assert!(requests.pass(&remote, &desk).is_empty());
        assert_eq!(host.dones("alpha").len(), 1);
    }

    #[test]
    fn a_restart_after_compaction_still_knows_who_published_the_herd_at_its_place() {
        let host = Host::new();
        let remote = Remote::over(&host);
        publishes_alpha(&host, "laptop-adopt-1", false);
        host.send("alpha", "phone-1", tell("first"));
        host.send("alpha", "phone-2", tell("answered late"));
        publishes_alpha(&host, "desktop-sync-4", false);
        remote.refuse_answers(Some("connection reset"));
        assert_eq!(hosting(&host).pass(&remote, &remote_desk(&host)).len(), 1);
        assert_eq!(prompted(&host), ["first"]);

        host.send("alpha", "laptop-done-3", answered_by("laptop", 3));
        host.log.compact("alpha", 2).unwrap();
        remote.refuse_answers(None);
        assert!(hosting(&host).pass(&remote, &remote_desk(&host)).is_empty());
        assert_eq!(prompted(&host), ["first"]);
    }

    #[test]
    fn a_sender_hears_the_answer_of_a_host_that_took_the_herd_over_since() {
        let take_over = json!({"kind": "herd.defined", "definition": "", "prompts": {}});
        let answer = answered_by("laptop", 2);
        let published = ("laptop-sync-3", take_over);
        let done = ("laptop-done-2", answer);
        for events in [
            [published.clone(), done.clone()],
            [done.clone(), published.clone()],
        ] {
            let host = Host::new();
            publishes_alpha(&host, "desktop-adopt-1", false);
            let request = Request::Resume;
            let follow = |herd: &str, seq: u64| {
                for (write_id, body) in &events {
                    host.send(herd, write_id, body.clone());
                }
                host.follows()(herd, seq)
            };
            let wait = Duration::from_secs(10);
            let sent = send(
                &*host.log, &follow, "alpha", "phone-1", &request, None, wait,
            );
            assert_eq!(sent.unwrap().message, "not run", "{events:?}");
        }
    }

    #[test]
    fn a_place_an_earlier_loopherd_kept_names_no_publisher_so_the_log_is_read_for_it() {
        let host = Host::new();
        let remote = Remote::over(&host);
        publishes_alpha(&host, "desktop-adopt-1", false);
        publishes_alpha(&host, "laptop-sync-2", false);
        host.send("alpha", "phone-1", tell("answered"));
        host.send("alpha", "laptop-done-3", answered_by("laptop", 3));
        publishes_alpha(&host, "desktop-sync-5", false);
        let places = host.state().join("authority/host");
        std::fs::create_dir_all(&places).unwrap();
        std::fs::write(places.join("alpha.json"), r#"{"cursor":2,"unsent":{}}"#).unwrap();
        assert!(hosting(&host).pass(&remote, &remote_desk(&host)).is_empty());
        assert_eq!(prompted(&host), Vec::<String>::new());
    }

    #[test]
    fn a_request_naming_another_one_waiting_is_a_request_still() {
        let host = Host::new();
        host.send("alpha", "phone-1", tell("first"));
        let mut naming = tell("second");
        naming["request"] = json!(1);
        host.send("alpha", "phone-2", naming);
        host.pass(&mut Requests::new(Writer::Authority, None));
        assert_eq!(prompted(&host), ["first", "second"]);
    }

    #[test]
    fn the_publishers_answer_to_a_request_addressed_to_this_machine_cancels_nothing() {
        let host = Host::new();
        std::fs::write(host.state().join("config.toml"), "host = \"desktop\"\n").unwrap();
        let remote = Remote::over(&host);
        publishes_alpha(&host, "laptop-adopt-1", false);
        let mut addressed = tell("mine");
        addressed["host"] = json!("desktop");
        host.send("alpha", "phone-1", addressed);
        host.send("alpha", "laptop-done-2", answered_by("laptop", 2));
        assert!(hosting(&host).pass(&remote, &remote_desk(&host)).is_empty());
        assert_eq!(prompted(&host), ["mine"]);
    }

    fn publishes(log: &InProcessLog, write_id: &str) {
        let defined = json!({"kind": "herd.defined", "definition": write_id, "prompts": {}});
        log.append("gamma", write_id, defined).unwrap();
    }

    /// Asserts that `last_publisher` names `publisher`, and that of `serve`
    /// and two devices only it finds the herd to be its own.
    fn assert_published_by(log: &InProcessLog, publishers: &LastPublishers, publisher: &Writer) {
        let last = last_publisher(log, "gamma").unwrap();
        assert_eq!(last.unwrap_or(Writer::Authority), *publisher);
        let device = |name: &str| Writer::Device(name.into());
        for writer in [Writer::Authority, device("desktop"), device("laptop")] {
            let others = publishers.others(&writer, log, "gamma").unwrap();
            assert_eq!(others, writer != *publisher, "{writer:?}");
        }
    }

    #[test]
    fn a_herd_several_hosts_published_is_the_last_ones_to_its_readers_and_every_writer() {
        let log = InProcessLog::new(crate::herd_state::fold);
        for (write_id, publisher) in [
            ("authority:adopt-1", Writer::Authority),
            ("desktop-sync-2", Writer::Device("desktop".into())),
            ("laptop-sync-3", Writer::Device("laptop".into())),
            ("desktop-sync-4", Writer::Device("desktop".into())),
        ] {
            publishes(&log, write_id);
            assert_published_by(&log, &LastPublishers::default(), &publisher);
        }
    }

    #[test]
    fn a_herd_removed_since_its_writer_published_it_is_published_by_nobody() {
        let log = InProcessLog::new(crate::herd_state::fold);
        let laptop = Writer::Device("laptop".into());
        let listed = ["gamma".to_string()];
        publishes(&log, "laptop-adopt-1");
        let fresh = LastPublishers::default;
        let whose = |kept: &LastPublishers| whose(&laptop, &log, kept, &listed, "gamma").unwrap();
        let kept = fresh();
        assert_eq!(whose(&kept), Whose::Own);
        let removed = json!({"kind": "herd.removed"});
        log.append("gamma", "laptop-sync-2", removed).unwrap();
        for publishers in [kept.clone(), fresh()] {
            assert_eq!(whose(&publishers), Whose::Nobodys);
        }
        // Compacted, it is as removed as before.
        log.compact("gamma", 2).unwrap();
        for publishers in [kept.clone(), fresh()] {
            assert_eq!(whose(&publishers), Whose::Nobodys);
        }
    }

    #[test]
    fn a_publisher_known_from_a_log_since_begun_anew_is_read_from_its_start() {
        let kept = LastPublishers::default();
        let log = || InProcessLog::new(crate::herd_state::fold);
        let (old, new) = (log(), log());
        publishes(&old, "desktop-adopt-1");
        publishes(&old, "desktop-sync-2");
        assert_eq!(kept.device(&old, "gamma").unwrap().unwrap(), "desktop");
        let resume = json!({"kind": "request", "verb": "resume"});
        new.append("gamma", "phone-1", resume).unwrap();
        assert_eq!(kept.device(&new, "gamma").unwrap(), None);
    }

    #[test]
    fn a_writer_hears_of_its_herd_taken_over_and_rereads_anothers_only_once_it_defines_it() {
        let log = Arc::new(InProcessLog::new(crate::herd_state::fold));
        let desktop = Writer::Device("desktop".into());
        let kept = LastPublishers::default();
        publishes(&log, "desktop-adopt-1");
        assert!(!kept.others(&desktop, &*log, "gamma").unwrap());
        assert!(kept.known_own(&desktop, "gamma"));
        publishes(&log, "laptop-sync-2");
        assert!(kept.others(&desktop, &*log, "gamma").unwrap());
        assert!(!kept.known_own(&desktop, "gamma"));

        let unread = FailingReads::new(&log, u32::MAX);
        assert!(kept.others(&desktop, &unread, "gamma").unwrap());

        publishes(&log, "desktop-sync-3");
        kept.forget("gamma");
        assert!(!kept.others(&desktop, &*log, "gamma").unwrap());
    }

    #[test]
    fn a_herd_with_no_publishing_event_left_is_the_authoritys_to_its_readers_and_every_writer() {
        let log = InProcessLog::new(crate::herd_state::fold);
        let resume = json!({"kind": "request", "verb": "resume"});
        log.append("gamma", "phone-1", resume.clone()).unwrap();
        assert_published_by(&log, &LastPublishers::default(), &Writer::Authority);

        publishes(&log, "desktop-sync-2");
        let kept = LastPublishers::default();
        let desktop = Writer::Device("desktop".into());
        assert_published_by(&log, &kept, &desktop);
        log.append("gamma", "phone-3", resume).unwrap();
        log.compact("gamma", 2).unwrap();
        assert_published_by(&log, &LastPublishers::default(), &Writer::Authority);
        assert!(!kept.others(&desktop, &log, "gamma").unwrap());
        log.compact("gamma", 3).unwrap();
        assert_published_by(&log, &LastPublishers::default(), &Writer::Authority);
    }

    #[test]
    fn a_laptop_joined_to_the_remote_a_desktop_publishes_to_sees_its_herds_and_tells_its_member() {
        use super::super::mirror::Mirror;
        use crate::authority::Authority;
        use crate::serve::{Certificate, RemoteLog};

        let host = Host::new();
        let remote_dir = tempfile::tempdir().unwrap();
        let authority = remote_dir.path().join("authority");
        std::fs::create_dir_all(&authority).unwrap();
        let devices = json!({"devices": [
            {"name": "desktop", "token_sha256": crate::serve::token_sha256("tok-desktop")},
            {"name": "laptop", "token_sha256": crate::serve::token_sha256("tok-laptop")},
        ]});
        std::fs::write(authority.join("devices.json"), devices.to_string()).unwrap();
        let running = crate::serve::start(crate::serve::Config {
            listen: vec!["127.0.0.1:0".parse().unwrap()],
            dir: authority,
            log: Arc::new(InProcessLog::new(crate::herd_state::fold)),
            request_timeout: crate::serve::REQUEST_TIMEOUT,
            defines: Box::new(|_| Ok(false)),
            keeps_private: Box::new(|_| Ok(false)),
        })
        .unwrap();
        let device = |token: &str| {
            let pin = Certificate::Pinned(running.fingerprint());
            RemoteLog::new(running.addrs()[0].into(), pin, token).unwrap()
        };
        let desktop = device("tok-desktop");
        let laptop = device("tok-laptop");

        let stores = EmbeddedAuthority::at(host.state());
        let desktop_writer = Writer::Device("desktop".into());
        let mirror = Mirror::new(&stores, &desktop, host.state(), desktop_writer);
        assert!(mirror.pass(None).failed.is_empty());

        let laptop_state = tempfile::tempdir().unwrap();
        let mut joined = crate::joined::JoinedAuthority::new(
            Arc::new(laptop.clone()),
            laptop_state.path(),
            &[7; 32],
        );
        joined.sync().unwrap();
        let mut following = desktop.follow_as_host("alpha", 0);
        while !matches!(following.next(), Ok(Followed::CaughtUp(_))) {}
        assert_eq!(joined.herds().names().unwrap(), ["alpha", "beta"]);
        assert!(joined.ledger().entries().unwrap().contains_key("lh-1"));

        let stop = std::sync::atomic::AtomicBool::new(false);
        let done = std::thread::scope(|scope| {
            scope.spawn(|| {
                let mut requests = hosting(&host);
                while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                    let failed = requests.pass(&desktop, &remote_desk(&host));
                    assert!(failed.is_empty(), "{failed:?}");
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            });
            let follow =
                |herd: &str, cursor: u64| Box::new(laptop.follow(herd, cursor)) as Box<dyn Follow>;
            let tell = Request::Tell {
                member: "lh-1".into(),
                text: "rebase".into(),
            };
            let wait = std::time::Duration::from_secs(20);
            let done = joined.send(&follow, "alpha", "laptop-1", &tell, None, wait);
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
            done
        });

        assert_eq!(
            done.unwrap(),
            Done {
                code: 0,
                message: "told lh-1; it's working".into(),
                unreached: false,
            }
        );
        assert_eq!(
            host.herdr.prompts(),
            [("lh-1".to_string(), "rebase".to_string())]
        );
    }

    /// The host serves as `desktop`, with `with_people`'s people.
    fn serving_as_desktop(host: &Host) {
        with_people(host);
        std::fs::write(host.state().join("config.toml"), "host = \"desktop\"\n").unwrap();
    }

    fn on(device: &str, person: &str, mut request: Value) -> Value {
        request["actor"] = json!({"person": person, "device": device});
        request
    }

    fn laptop(request: Value) -> Value {
        on("laptop", "p-olive", request)
    }

    fn laptops(name: &str) -> AgentRecord {
        AgentRecord {
            host: Some("laptop".into()),
            ..member(name, "alpha")
        }
    }

    fn running_on_laptop(host: &Host, name: &str) {
        let mut authority = EmbeddedAuthority::at(host.state());
        authority.ledger_mut().record(laptops(name)).unwrap();
    }

    fn reported(text: &str) -> Value {
        let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let entry = Entry::new(at, Body::report(Kind::Done, text));
        serde_json::to_value(entry).unwrap()
    }

    fn host_verb(verb: &str, member: &str, fields: Value) -> Value {
        let mut body = json!({"kind": "request", "verb": verb, "member": member});
        for (key, value) in fields.as_object().unwrap() {
            body[key] = value.clone();
        }
        body
    }

    /// Each `request.done` of `herd`'s log, as `(code, message)`.
    fn answers(host: &Host, herd: &str) -> Vec<(i64, String)> {
        host.dones(herd)
            .into_iter()
            .map(|(_, done)| {
                (
                    done["code"].as_i64().unwrap(),
                    done["message"].as_str().unwrap().into(),
                )
            })
            .collect()
    }

    fn publish(host: &Host) {
        let stores = EmbeddedAuthority::at(host.state());
        let mirror =
            super::super::mirror::Mirror::new(&stores, &*host.log, host.state(), Writer::Authority);
        let pass = mirror.pass(None);
        assert!(pass.failed.is_empty(), "{:?}", pass.failed);
    }

    fn kinds_for(host: &Host, member: &str) -> Vec<String> {
        host.log
            .read_after("alpha", 0)
            .unwrap()
            .into_iter()
            .filter(|e| e.body["member"] == member && e.body["kind"] != "request")
            .map(|e| e.body["kind"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn a_laptops_member_set_keeps_the_after_merge_the_desktop_recorded() {
        let host = Host::new();
        serving_as_desktop(&host);
        running_on_laptop(&host, "lt-1");
        let mut authority = EmbeddedAuthority::at(host.state());
        authority
            .ledger_mut()
            .update("lt-1", &mut |r| {
                r.after_merge = Some(crate::ledger::AfterMerge::Noted);
                r.merged_prs = [1181].into();
                Ok(())
            })
            .unwrap();
        let retired = AgentRecord {
            retired: true,
            ..laptops("lt-1")
        };
        let record = json!({"record": serde_json::to_value(&retired).unwrap()});
        host.send(
            "alpha",
            "laptop-1",
            laptop(host_verb("member_set", "lt-1", record)),
        );

        host.pass(&mut Requests::new(Writer::Authority, None));

        assert_eq!(answers(&host, "alpha"), [(0, String::new())]);
        let stored = &authority.ledger().entries().unwrap()["lt-1"];
        assert!(stored.retired);
        assert_eq!(stored.after_merge, Some(crate::ledger::AfterMerge::Noted));
        assert_eq!(stored.merged_prs, [1181].into());
    }

    #[test]
    fn a_laptops_member_set_for_a_new_run_under_the_name_drops_the_old_runs_after_merge() {
        let host = Host::new();
        serving_as_desktop(&host);
        running_on_laptop(&host, "lt-1");
        let mut authority = EmbeddedAuthority::at(host.state());
        authority
            .ledger_mut()
            .update("lt-1", &mut |r| {
                r.retired = true;
                r.after_merge = Some(crate::ledger::AfterMerge::Noted);
                r.merged_prs = [1181].into();
                Ok(())
            })
            .unwrap();
        let readded = AgentRecord {
            created: "2026-12-18T00:00:00Z".into(),
            ..laptops("lt-1")
        };
        let record = json!({"record": serde_json::to_value(&readded).unwrap()});
        host.send(
            "alpha",
            "laptop-1",
            laptop(host_verb("member_set", "lt-1", record)),
        );

        host.pass(&mut Requests::new(Writer::Authority, None));

        assert_eq!(answers(&host, "alpha"), [(0, String::new())]);
        assert_eq!(authority.ledger().entries().unwrap()["lt-1"], readded);
    }

    #[test]
    fn a_laptops_member_set_mailbox_append_and_mark_set_reach_the_desktops_files_once() {
        let host = Host::new();
        serving_as_desktop(&host);
        let record = laptops("lt-1");
        let requests = [
            host_verb(
                "member_set",
                "lt-1",
                json!({"record": serde_json::to_value(&record).unwrap()}),
            ),
            host_verb(
                "mailbox_append",
                "lt-1",
                json!({"index": 0, "entry": reported("shipped")}),
            ),
            host_verb("mark_set", "lt-1", json!({"mark": "pr", "text": "#12"})),
        ];
        for (n, request) in requests.iter().chain(&requests).enumerate() {
            host.send("alpha", &format!("laptop-{n}"), laptop(request.clone()));
        }

        host.pass(&mut Requests::new(Writer::Authority, None));
        publish(&host);

        let answered = answers(&host, "alpha");
        assert_eq!(answered.len(), 6, "{answered:?}");
        assert!(answered.iter().all(|(code, _)| *code == 0), "{answered:?}");
        let authority = EmbeddedAuthority::at(host.state());
        assert_eq!(authority.ledger().entries().unwrap()["lt-1"], record);
        let (entries, _) = authority.mailboxes().history("lt-1").unwrap();
        assert_eq!(
            serde_json::to_value(entries).unwrap(),
            json!([reported("shipped")])
        );
        let marks = authority.mailboxes().marks();
        assert_eq!(marks.read("lt-1", "pr").unwrap().as_deref(), Some("#12"));
        assert_eq!(
            kinds_for(&host, "lt-1"),
            ["ledger.member_set", "mailbox.appended", "marks.set"]
        );
    }

    #[test]
    fn a_laptops_pane_state_and_handoff_are_logged_once_and_the_mirror_keeps_them() {
        let host = Host::new();
        serving_as_desktop(&host);
        running_on_laptop(&host, "lt-1");
        let at = "2026-12-17T10:00:00Z";
        let pane = host_verb(
            "pane_state",
            "lt-1",
            json!({"state": "working", "session": "other"}),
        );
        let handoff = host_verb("handoff_written", "lt-1", json!({"written_at": at}));
        host.send("alpha", "laptop-1", laptop(pane));
        host.send("alpha", "laptop-2", laptop(handoff));

        host.pass(&mut Requests::new(Writer::Authority, None));
        host.pass(&mut Requests::new(Writer::Authority, None));
        publish(&host);

        assert_eq!(
            answers(&host, "alpha"),
            [(0, String::new()), (0, String::new())]
        );
        let logged: Vec<(String, Value)> = host
            .log
            .read_after("alpha", 0)
            .unwrap()
            .into_iter()
            .filter(|e| {
                e.write_id.starts_with("authority:pane-")
                    || e.write_id.starts_with("authority:handoff-")
            })
            .map(|e| (e.write_id, e.body))
            .collect();
        assert_eq!(
            logged,
            [
                (
                    "authority:pane-1".to_string(),
                    json!({"kind": "pane.state", "member": "lt-1", "state": "working", "session": "other", "actor": "host"})
                ),
                (
                    "authority:handoff-2".to_string(),
                    json!({"kind": "handoff.written", "member": "lt-1", "written_at": at, "actor": "host"})
                ),
            ]
        );
        let kinds = kinds_for(&host, "lt-1");
        assert!(
            !kinds.contains(&"handoff.set_aside".to_string()),
            "{kinds:?}"
        );
        let state = host.log.snapshot("alpha").unwrap().state;
        assert_eq!(state["panes"]["lt-1"], "working");
        assert_eq!(state["pane_sessions"]["lt-1"], "other");
        assert_eq!(state["handoffs"]["lt-1"], json!({"written_at": at}));
    }

    #[test]
    fn a_laptops_handoff_set_aside_leaves_the_fold_and_again_changes_nothing() {
        let host = Host::new();
        serving_as_desktop(&host);
        running_on_laptop(&host, "lt-1");
        let at = "2026-12-17T10:00:00Z";
        let written = host_verb("handoff_written", "lt-1", json!({"written_at": at}));
        let set_aside = host_verb("handoff_set_aside", "lt-1", json!({}));
        host.send("alpha", "laptop-1", laptop(written));
        host.send("alpha", "laptop-2", laptop(set_aside.clone()));
        host.send("alpha", "laptop-3", laptop(set_aside));

        for _ in 0..3 {
            host.pass(&mut Requests::new(Writer::Authority, None));
        }
        publish(&host);

        assert_eq!(
            answers(&host, "alpha"),
            [(0, String::new()), (0, String::new()), (0, String::new())]
        );
        let state = host.log.snapshot("alpha").unwrap().state;
        assert_eq!(state["handoffs"].get("lt-1"), None, "{state}");
    }

    #[test]
    fn a_laptops_removals_apply_once_and_again_change_nothing() {
        let host = Host::new();
        serving_as_desktop(&host);
        running_on_laptop(&host, "lt-1");
        let requests = [
            host_verb("mark_set", "lt-1", json!({"mark": "pr", "text": "#12"})),
            host_verb("mark_removed", "lt-1", json!({"mark": "pr"})),
            host_verb("mark_removed", "lt-1", json!({"mark": "pr"})),
            host_verb("member_removed", "lt-1", json!({})),
            host_verb("member_removed", "lt-1", json!({})),
        ];
        for (n, request) in requests.into_iter().enumerate() {
            host.send("alpha", &format!("laptop-{n}"), laptop(request));
        }

        host.pass(&mut Requests::new(Writer::Authority, None));

        let answered = answers(&host, "alpha");
        assert!(answered.iter().all(|(code, _)| *code == 0), "{answered:?}");
        let authority = EmbeddedAuthority::at(host.state());
        assert!(!authority.ledger().entries().unwrap().contains_key("lt-1"));
        assert_eq!(
            authority.mailboxes().marks().read("lt-1", "pr").unwrap(),
            None
        );
    }

    #[test]
    fn a_mailbox_append_past_a_gap_or_over_another_entry_fails_and_changes_nothing() {
        let host = Host::new();
        serving_as_desktop(&host);
        running_on_laptop(&host, "lt-1");
        let append = |index: u64, text: &str| {
            host_verb(
                "mailbox_append",
                "lt-1",
                json!({"index": index, "entry": reported(text)}),
            )
        };
        let requests = [
            append(0, "first"),
            append(2, "past a gap"),
            append(0, "other"),
        ];
        for (n, request) in requests.into_iter().enumerate() {
            host.send("alpha", &format!("laptop-{n}"), laptop(request));
        }

        host.pass(&mut Requests::new(Writer::Authority, None));

        let codes: Vec<i64> = answers(&host, "alpha").iter().map(|(c, _)| *c).collect();
        assert_eq!(codes, [0, 1, 1]);
        let authority = EmbeddedAuthority::at(host.state());
        let (entries, _) = authority.mailboxes().history("lt-1").unwrap();
        assert_eq!(
            serde_json::to_value(entries).unwrap(),
            json!([reported("first")])
        );
    }

    #[test]
    fn a_laptop_may_take_the_name_of_no_desktop_member_retired_or_live() {
        let host = Host::new();
        serving_as_desktop(&host);
        let mut authority = EmbeddedAuthority::at(host.state());
        let retired = AgentRecord {
            retired: true,
            created: "2026-11-01T00:00:00Z".into(),
            ..member("lh-1", "alpha")
        };
        authority.ledger_mut().record(retired).unwrap();
        authority
            .ledger_mut()
            .record(member("lh-2", "alpha"))
            .unwrap();
        let set = |name: &str| {
            let record = AgentRecord {
                created: "2026-12-19T00:00:00Z".into(),
                ..laptops(name)
            };
            let record = serde_json::to_value(record).unwrap();
            laptop(host_verb("member_set", name, json!({"record": record})))
        };
        host.send("alpha", "laptop-1", set("lh-1"));
        host.send("alpha", "laptop-2", set("lh-2"));

        host.pass(&mut Requests::new(Writer::Authority, None));
        host.pass(&mut Requests::new(Writer::Authority, None));

        let codes: Vec<i64> = answers(&host, "alpha").iter().map(|(c, _)| *c).collect();
        assert_eq!(codes, [2, 2]);
        let entries = authority.ledger().entries().unwrap();
        assert_eq!(
            (entries["lh-1"].host.as_deref(), entries["lh-1"].retired),
            (None, true)
        );
        assert_eq!(entries["lh-2"].host, None);
    }

    #[test]
    fn a_host_verb_from_the_wrong_device_person_or_record_is_refused_and_changes_nothing() {
        let host = Host::new();
        serving_as_desktop(&host);
        running_on_laptop(&host, "lt-1");
        let mark = host_verb("mark_set", "lt-1", json!({"mark": "pr", "text": "#12"}));
        let set = |member: &str, record: AgentRecord| {
            host_verb(
                "member_set",
                member,
                json!({"record": serde_json::to_value(record).unwrap()}),
            )
        };
        let desktops = member("lh-1", "alpha");
        let refused = [
            (
                "a member another host runs",
                laptop(host_verb(
                    "mark_set",
                    "lh-1",
                    json!({"mark": "pr", "text": "#1"}),
                )),
            ),
            ("another device", on("phone", "p-olive", mark.clone())),
            ("no device", from_person_alone("p-olive", mark.clone())),
            (
                "the desktop's own label",
                on("desktop", "p-olive", set("lh-1", desktops.clone())),
            ),
            (
                "a member not in the ledger",
                laptop(host_verb(
                    "mark_set",
                    "lt-9",
                    json!({"mark": "pr", "text": "#1"}),
                )),
            ),
            (
                "an unsafe mark",
                laptop(host_verb(
                    "mark_set",
                    "lt-1",
                    json!({"mark": "../pr", "text": "#1"}),
                )),
            ),
            (
                "a record of another host",
                laptop(set(
                    "lt-1",
                    AgentRecord {
                        host: Some("phone".into()),
                        ..laptops("lt-1")
                    },
                )),
            ),
            (
                "a record moving hosts",
                laptop(set(
                    "lh-1",
                    AgentRecord {
                        host: Some("laptop".into()),
                        ..desktops
                    },
                )),
            ),
            (
                "a record of another name",
                laptop(set("lt-2", laptops("lt-1"))),
            ),
            (
                "a record of another herd",
                laptop(set(
                    "lt-1",
                    AgentRecord {
                        herd: Some("beta".into()),
                        ..laptops("lt-1")
                    },
                )),
            ),
        ];
        let before = EmbeddedAuthority::at(host.state())
            .ledger()
            .entries()
            .unwrap();
        for (n, (_, request)) in refused.iter().enumerate() {
            host.send("alpha", &format!("laptop-{n}"), request.clone());
        }

        host.pass(&mut Requests::new(Writer::Authority, None));

        for ((why, _), (code, message)) in refused.iter().zip(answers(&host, "alpha")) {
            assert_eq!(code, 2, "{why}: {message}");
            assert!(message.starts_with("refused:"), "{why}: {message}");
        }
        let authority = EmbeddedAuthority::at(host.state());
        assert_eq!(authority.ledger().entries().unwrap(), before);
        assert_eq!(
            authority.mailboxes().marks().kinds("lt-1").unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(
            authority.mailboxes().marks().kinds("lh-1").unwrap(),
            Vec::<String>::new()
        );
    }

    #[test]
    fn an_operators_device_writes_its_own_members_stores_and_no_other_hosts() {
        let host = Host::new();
        serving_as_desktop(&host);
        EmbeddedAuthority::at(host.state())
            .ledger_mut()
            .record(member("lh-1", "alpha"))
            .unwrap();
        let bobs = |request: Value| on("laptop", "p-bob", request);
        let record = laptops("lt-1");
        let elsewhere = AgentRecord {
            host: Some("phone".into()),
            ..laptops("lt-2")
        };
        let set = |record: &AgentRecord| {
            host_verb(
                "member_set",
                &record.name,
                json!({"record": serde_json::to_value(record).unwrap()}),
            )
        };
        let requests = [
            bobs(set(&record)),
            bobs(host_verb(
                "mark_set",
                "lt-1",
                json!({"mark": "pr", "text": "#12"}),
            )),
            bobs(host_verb(
                "mark_set",
                "lh-1",
                json!({"mark": "pr", "text": "#1"}),
            )),
            bobs(set(&elsewhere)),
        ];
        for (n, request) in requests.into_iter().enumerate() {
            host.send("alpha", &format!("laptop-{n}"), request);
        }

        host.pass(&mut Requests::new(Writer::Authority, None));

        assert_eq!(
            answers(&host, "alpha"),
            [
                (0, String::new()),
                (0, String::new()),
                (2, "refused: lh-1 runs on desktop, not laptop".into()),
                (2, "refused: lt-2's record runs on phone, not laptop".into()),
            ]
        );
        let authority = EmbeddedAuthority::at(host.state());
        let entries = authority.ledger().entries().unwrap();
        assert_eq!(entries["lt-1"], record);
        assert!(!entries.contains_key("lt-2"), "{entries:?}");
        let marks = authority.mailboxes().marks();
        assert_eq!(marks.read("lt-1", "pr").unwrap().as_deref(), Some("#12"));
        assert_eq!(marks.kinds("lh-1").unwrap(), Vec::<String>::new());
    }

    #[test]
    fn an_operators_device_changes_no_member_another_joined_device_hosts() {
        let host = Host::new();
        serving_as_desktop(&host);
        let phones = AgentRecord {
            host: Some("phone".into()),
            ..member("ph-1", "alpha")
        };
        EmbeddedAuthority::at(host.state())
            .ledger_mut()
            .record(phones.clone())
            .unwrap();
        let rehomed = AgentRecord {
            host: Some("laptop".into()),
            ..phones.clone()
        };
        let requests = [
            host_verb("mark_set", "ph-1", json!({"mark": "pr", "text": "#1"})),
            host_verb("member_set", "ph-1", json!({"record": rehomed})),
            host_verb("member_removed", "ph-1", json!({})),
        ];
        for (n, request) in requests.into_iter().enumerate() {
            let mut bobs = on("laptop", "p-bob", request);
            bobs["actor"]["role"] = json!("operator");
            host.send("alpha", &format!("laptop-{n}"), bobs);
        }

        host.pass(&mut Requests::new(Writer::Authority, None));

        let refused = (2, "refused: ph-1 runs on phone, not laptop".to_string());
        assert_eq!(
            answers(&host, "alpha"),
            [refused.clone(), refused.clone(), refused]
        );
        let authority = EmbeddedAuthority::at(host.state());
        assert_eq!(authority.ledger().entries().unwrap()["ph-1"], phones);
        assert_eq!(
            authority.mailboxes().marks().kinds("ph-1").unwrap(),
            Vec::<String>::new()
        );
    }

    #[test]
    fn a_made_up_member_shows_on_its_sender_and_takes_no_slot_or_lead_here() {
        let host = Host::new();
        serving_as_desktop(&host);
        let desktops = member("lh-1", "alpha");
        EmbeddedAuthority::at(host.state())
            .ledger_mut()
            .record(desktops.clone())
            .unwrap();
        let worker = AgentRecord {
            branch: Some("fix/lh-1".into()),
            shepherd: Some("shepherd-mine".into()),
            started_by: Some(crate::ledger::StartedBy {
                person: "p-olive".into(),
                name: "olive".into(),
            }),
            after_merge: Some(crate::ledger::AfterMerge::Noted),
            ..laptops("made-up")
        };
        let attended = AgentRecord {
            attended: Some(Default::default()),
            ..laptops("made-up-grill")
        };
        let lead = AgentRecord {
            role: Some(crate::ledger::Role::Lead),
            ..laptops("made-up-lead")
        };
        for record in [&worker, &attended, &lead] {
            let set = host_verb("member_set", &record.name, json!({"record": record}));
            let mut bobs = on("laptop", "p-bob", set);
            bobs["actor"]["role"] = json!("operator");
            host.send("alpha", &format!("laptop-{}", record.name), bobs);
        }

        host.pass(&mut Requests::new(Writer::Authority, None));

        let codes: Vec<i64> = answers(&host, "alpha").iter().map(|(c, _)| *c).collect();
        assert_eq!(codes, [0, 0, 0]);
        let authority = EmbeddedAuthority::at(host.state());
        let ledger = authority.ledger();
        let entries = ledger.entries().unwrap();
        assert_eq!(entries["lh-1"], desktops);
        assert_eq!(crate::herd::members(ledger, "alpha").unwrap(), 1);
        let view = crate::herd_view::view(
            &entries,
            Some(&[]),
            ledger.host(),
            Default::default(),
            |_| None,
        );
        let alpha = &view.herds[0];
        assert_eq!(alpha.slots, 1);
        let shown: Vec<(&str, String)> = alpha
            .members
            .iter()
            .filter(|m| m.name.starts_with("made-up"))
            .map(|m| (m.name.as_str(), crate::status::label(m)))
            .collect();
        assert_eq!(
            shown,
            [
                ("made-up-lead", "on laptop".to_string()),
                ("made-up", "on laptop".to_string()),
                ("made-up-grill", "on laptop".to_string()),
            ]
        );
        let leads = crate::ledger::leads_elsewhere(entries.values(), "alpha", ledger.host());
        assert_eq!(leads, [("laptop", "made-up-lead")].into());
    }

    fn from_person_alone(person: &str, mut request: Value) -> Value {
        request["actor"] = json!({"person": person});
        request
    }

    #[test]
    fn each_request_body_holds_its_verb_and_arguments_alone() {
        let bodies = [
            Request::Tell {
                member: "lh-1".into(),
                text: "rebase".into(),
            },
            Request::Feed {
                dry_run: false,
                ready_timeout: 60,
            },
            Request::Pause {
                reason: Some("lunch".into()),
            },
            Request::Resume,
            Request::MarkRead,
            Request::HerdGet {
                key: "queue.max".into(),
            },
            Request::MemberRemoved {
                member: "lt-1".into(),
            },
            Request::MarkRemoved {
                member: "lt-1".into(),
                mark: "pr".into(),
            },
            Request::HandoffWritten {
                member: "lt-1".into(),
                written_at: "2026-12-17T10:00:00Z".into(),
            },
            Request::PaneState {
                member: "lt-1".into(),
                state: "idle".into(),
                session: None,
            },
            Request::PaneState {
                member: "lt-1".into(),
                state: "idle".into(),
                session: Some("other".into()),
            },
            Request::Add {
                template: "pr".into(),
                params: vec!["7".into()],
                dry_run: false,
                ready_timeout: 60,
            },
            Request::Retire {
                member: "pr-7".into(),
                close: true,
                force: false,
                lead: None,
            },
            Request::Release {
                member: "pr-7".into(),
                keep_branch: false,
                drop_branch: true,
                lead: Some("lead-h".into()),
            },
            Request::Restart {
                member: "pr-7".into(),
                force: false,
                resume_only: false,
                lead: None,
            },
            Request::Restart {
                member: "pr-7".into(),
                force: false,
                resume_only: true,
                lead: Some("lead-h".into()),
            },
            Request::Note {
                member: "pr-7".into(),
                created: Some("2026-12-17T00:00:00Z".into()),
                text: "after_merge ok".into(),
            },
            Request::Reap {
                member: "pr-7".into(),
                created: Some("2026-12-17T00:00:00Z".into()),
                outcome: Outcome::Merged,
                spawned: false,
            },
            Request::Reap {
                member: "pr-7".into(),
                created: Some("2026-12-17T00:00:00Z".into()),
                outcome: Outcome::Closed,
                spawned: true,
            },
        ]
        .map(|request| {
            assert_eq!(Request::parse(&request.body()), Ok(request.clone()));
            request.body()
        });
        assert_eq!(
            bodies,
            [
                json!({"kind": "request", "verb": "tell", "member": "lh-1", "text": "rebase"}),
                json!({"kind": "request", "verb": "feed", "dry_run": false, "ready_timeout": 60}),
                json!({"kind": "request", "verb": "pause", "reason": "lunch"}),
                json!({"kind": "request", "verb": "resume"}),
                json!({"kind": "request", "verb": "mark_read"}),
                json!({"kind": "request", "verb": "herd_get", "key": "queue.max"}),
                json!({"kind": "request", "verb": "member_removed", "member": "lt-1"}),
                json!({"kind": "request", "verb": "mark_removed", "member": "lt-1", "mark": "pr"}),
                json!({"kind": "request", "verb": "handoff_written", "member": "lt-1", "written_at": "2026-12-17T10:00:00Z"}),
                json!({"kind": "request", "verb": "pane_state", "member": "lt-1", "state": "idle"}),
                json!({"kind": "request", "verb": "pane_state", "member": "lt-1", "state": "idle", "session": "other"}),
                json!({"kind": "request", "verb": "add", "template": "pr", "params": ["7"], "dry_run": false, "ready_timeout": 60}),
                json!({"kind": "request", "verb": "retire", "member": "pr-7", "close": true, "force": false}),
                json!({"kind": "request", "verb": "release", "member": "pr-7", "keep_branch": false, "drop_branch": true, "lead": "lead-h"}),
                json!({"kind": "request", "verb": "restart", "member": "pr-7", "force": false}),
                json!({"kind": "request", "verb": "restart", "member": "pr-7", "force": false, "resume_only": true, "lead": "lead-h"}),
                json!({"kind": "request", "verb": "note", "member": "pr-7", "created": "2026-12-17T00:00:00Z", "text": "after_merge ok"}),
                json!({"kind": "request", "verb": "reap", "member": "pr-7", "created": "2026-12-17T00:00:00Z", "outcome": "merged"}),
                json!({"kind": "request", "verb": "reap", "member": "pr-7", "created": "2026-12-17T00:00:00Z", "outcome": "closed", "spawned": true}),
            ]
        );
    }

    #[test]
    fn a_reap_for_an_outcome_but_merged_or_closed_is_refused() {
        for outcome in [json!("retired"), json!(null)] {
            let body =
                json!({"kind": "request", "verb": "reap", "member": "pr-7", "outcome": outcome});
            assert_eq!(
                Request::parse(&body),
                Err(format!(
                    "refused: a reap request's outcome is merged or closed, not {outcome}"
                ))
            );
        }
    }

    fn reserve(member: &str, device: &str) -> Value {
        json!({
            "kind": "request", "verb": "reserve", "member": member, "card": "7",
            "actor": {"person": "p-alice", "device": device, "role": "operator"},
        })
    }

    /// Herd `alpha`'s host, labelled `desk`, with [`with_people`]'s people.
    fn desk() -> Host {
        let host = Host::new();
        std::fs::write(host.state().join("config.toml"), "host = \"desk\"\n").unwrap();
        with_people(&host);
        host
    }

    #[test]
    fn a_reserve_is_granted_to_its_sending_device_and_logged_as_its_reservation() {
        let host = desk();
        host.send("alpha", "laptop-1", reserve("pr-7", "laptop"));

        host.pass(&mut Requests::new(Writer::Authority, None));

        assert_eq!(
            answers(&host, "alpha"),
            [(0, "reserved pr-7 for laptop".into())]
        );
        let events = host.log.read_after("alpha", 0).unwrap();
        let logged = events
            .iter()
            .find(|e| e.body["kind"] == "reservation")
            .unwrap();
        assert_eq!(logged.write_id, "authority:reservation-1");
        let mut body = logged.body.clone();
        let at = humantime::parse_rfc3339(body["at"].as_str().unwrap()).unwrap();
        body.as_object_mut().unwrap().remove("at");
        assert_eq!(
            body,
            json!({"kind": "reservation", "member": "pr-7", "card": "7", "host": "laptop"})
        );
        assert!(SystemTime::now().duration_since(at).unwrap() < Duration::from_secs(60));
        let state = host.log.snapshot("alpha").unwrap().state;
        let reserved = crate::herd_state::reservation(&state, "pr-7", SystemTime::now()).unwrap();
        assert_eq!((reserved.host, reserved.live), ("laptop", true));
    }

    #[test]
    fn a_reserve_is_refused_naming_the_holder_of_an_unretired_record_or_of_another_devices_live_reservation()
     {
        let host = desk();
        host.send("alpha", "laptop-1", reserve("pr-7", "laptop"));
        host.send("alpha", "phone-1", reserve("pr-7", "phone"));
        host.send("alpha", "laptop-2", reserve("pr-7", "laptop"));
        host.send("alpha", "phone-2", reserve("lh-1", "phone"));

        host.pass(&mut Requests::new(Writer::Authority, None));

        assert_eq!(
            answers(&host, "alpha"),
            [
                (0, "reserved pr-7 for laptop".into()),
                (2, "refused: pr-7 is reserved by laptop".into()),
                (0, "reserved pr-7 for laptop".into()),
                (2, "refused: lh-1 is reserved by desk".into()),
            ]
        );
    }

    #[test]
    fn another_devices_reservation_holds_past_30_minutes_and_a_released_record_holds_no_name() {
        let host = desk();
        let lapsed =
            humantime::format_rfc3339_seconds(SystemTime::now() - Duration::from_secs(31 * 60));
        let reservation = json!({
            "kind": "reservation", "member": "pr-7", "card": "7", "host": "laptop",
            "at": lapsed.to_string(),
        });
        host.send("alpha", "authority:reservation-0", reservation);
        let mut authority = EmbeddedAuthority::at(host.state());
        let ledger = authority.ledger_mut();
        ledger
            .update("lh-1", &mut |r| {
                r.retired = true;
                r.released_at = Some("2026-12-19T10:00:00Z".into());
                Ok(())
            })
            .unwrap();
        host.send("alpha", "phone-1", reserve("pr-7", "phone"));
        host.send("alpha", "phone-2", reserve("lh-1", "phone"));
        host.send("alpha", "laptop-1", reserve("pr-7", "laptop"));

        host.pass(&mut Requests::new(Writer::Authority, None));

        let stuck = format!(
            "refused: pr-7 is reserved by laptop since {lapsed} with no member recorded; if it \
             isn't running there, the shepherd or the human clears it with `loopherd release pr-7`"
        );
        assert_eq!(
            answers(&host, "alpha"),
            [
                (2, stuck),
                (0, "reserved lh-1 for phone".into()),
                (0, "reserved pr-7 for laptop".into()),
            ]
        );
    }

    #[test]
    fn a_retired_record_holds_its_name_until_it_is_released() {
        let host = desk();
        let mut authority = EmbeddedAuthority::at(host.state());
        authority
            .ledger_mut()
            .update("lh-1", &mut |r| {
                r.retired = true;
                Ok(())
            })
            .unwrap();
        host.send("alpha", "phone-1", reserve("lh-1", "phone"));

        host.pass(&mut Requests::new(Writer::Authority, None));

        assert_eq!(
            answers(&host, "alpha"),
            [(2, "refused: lh-1 is reserved by desk".into())]
        );
    }

    #[test]
    fn a_name_reserved_in_one_herd_is_refused_to_another_device_in_every_herd() {
        let host = desk();
        host.send("beta", "laptop-1", reserve("pr-7", "laptop"));
        host.pass(&mut Requests::new(Writer::Authority, None));
        host.send("alpha", "phone-1", reserve("pr-7", "phone"));

        host.pass(&mut Requests::new(Writer::Authority, None));

        assert_eq!(
            answers(&host, "alpha"),
            [(2, "refused: pr-7 is reserved by laptop".into())]
        );
    }

    #[test]
    fn a_feed_this_runner_runs_skips_anothers_old_reservation_but_not_its_own_labels() {
        let host = desk();
        let old = SystemTime::now() - Duration::from_secs(31 * 60);
        for (n, member, label) in [(0, "pr-7", "laptop"), (1, "pr-8", "desk")] {
            let reservation = json!({
                "kind": "reservation", "member": member, "card": "7", "host": label,
                "at": humantime::format_rfc3339_seconds(old).to_string(),
            });
            host.send("alpha", &format!("authority:reservation-{n}"), reservation);
        }
        let desk = host.desk();
        let arbiter = Arbiter {
            desk: &desk,
            log: &*host.log,
        };
        let reserve = |member| crate::feed::Reserve::reserve(&arbiter, "alpha", member, "7");

        let (on_laptop, _) = reserve("pr-7").unwrap();
        let (on_desk, _) = reserve("pr-8").unwrap();

        assert!(matches!(on_laptop, Reserved::HeldBy(by) if by.starts_with("laptop since ")));
        assert_eq!(on_desk, Reserved::Granted);
    }

    /// `host` as laptop, sharing `alpha`, whose log it publishes; with its requests runner.
    fn sharing_alpha(host: &Host) -> Requests {
        with_people(host);
        let shares = sharing(host, "alpha = true");
        published(host, "alpha", "laptop-adopt-1");
        let mut requests = sharing_requests(host, &shares);
        host.pass(&mut requests);
        requests
    }

    /// What the laptop's own feed gets for `member`, with no `loopherd host` holding its lock.
    fn feed_asks(host: &Host, member: &str) -> Result<Reserved> {
        let state = host.state().to_path_buf();
        let own = crate::addressed::OwnHerds::new(state.clone(), state, "laptop".into());
        let (reserved, by) = crate::feed::Reserve::reserve(&own, "alpha", member, "7")?;
        assert!(matches!(by, CheckedBy::Here(_)), "{by:?}");
        Ok(reserved)
    }

    fn feed_takes(host: &Host, member: &str) -> Reserved {
        feed_asks(host, member).unwrap()
    }

    /// The laptop's feed stops at `pr-7`, for want of a full record of alpha's grants.
    fn assert_feed_stops(host: &Host) {
        let why = feed_asks(host, "pr-7").unwrap_err().to_string();
        assert!(
            why.contains("no full record of those granted in alpha"),
            "{why}"
        );
        assert!(why.contains("start `loopherd host`"), "{why}");
    }

    /// One pass of laptop's publisher over `alpha`.
    fn mirrored(host: &Host) {
        let authority = EmbeddedAuthority::at(host.state());
        let laptop = Writer::Device("laptop".into());
        let mirror =
            crate::host_loop::mirror::Mirror::new(&authority, &*host.log, host.state(), laptop)
                .sharing(Some(sharing(host, "alpha = true")));
        let pass = mirror.pass(None);
        assert!(pass.failed.is_empty(), "{:?}", pass.failed);
    }

    /// `pr-7` ran in alpha and is in its log; with the authority down it was
    /// released, and taken again by the laptop's feed.
    fn retaken_in_an_outage(host: &Host) -> Requests {
        let mut requests = sharing_alpha(host);
        let mut stores = EmbeddedAuthority::at(host.state());
        let ran = self::member("pr-7", "alpha");
        stores.ledger_mut().record(ran).unwrap();
        mirrored(host);
        host.pass(&mut requests);
        let release = &mut |record: &mut crate::ledger::AgentRecord| {
            record.retired = true;
            record.retired_at = Some("2026-12-28T00:00:00Z".into());
            record.released_at = Some("2026-12-28T00:00:00Z".into());
            Ok(())
        };
        stores.ledger_mut().update("pr-7", release).unwrap();
        assert_eq!(feed_takes(host, "pr-7"), Reserved::Granted);
        requests
    }

    #[test]
    fn a_name_taken_again_here_holds_past_its_earlier_runs_release_in_either_order() {
        for requests_first in [true, false] {
            let host = Host::new();
            let mut requests = retaken_in_an_outage(&host);

            for _ in 0..2 {
                if requests_first {
                    host.pass(&mut requests);
                    mirrored(&host);
                } else {
                    mirrored(&host);
                    host.pass(&mut requests);
                }
            }
            host.send("alpha", "phone-1", reserve("pr-7", "phone"));
            host.pass(&mut requests);

            assert_eq!(
                done_of(&host, "alpha"),
                (2, "refused: pr-7 is reserved by laptop".into()),
                "requests first: {requests_first}"
            );
            // Published again after that release, so every machine sees it.
            let state = host.log.snapshot("alpha").unwrap().state;
            assert_eq!(state["reservations"]["pr-7"]["host"], "laptop");
        }
    }

    #[test]
    fn a_taken_name_whose_reservation_another_machine_clears_holds_nothing_even_unread() {
        for during in [false, true] {
            let host = Host::new();
            let mut requests = retaken_in_an_outage(&host);
            host.pass(&mut requests);
            let state = host.log.snapshot("alpha").unwrap().state;
            let cleared = crate::herd_state::reservation_cleared(&state, "pr-7");
            assert_eq!(cleared["host"], "laptop");
            let clear = || host.send("alpha", "phone-2", cleared.clone());
            match during {
                false => {
                    clear();
                    host.pass(&mut requests);
                }
                // Cleared after the runner read the log, before it reads the state.
                true => {
                    mirrored(&host);
                    let again = state["reservations"]["pr-7"].clone();
                    let again = json!({"kind": "reservation", "member": "pr-7", "card": again["card"],
                                       "host": again["host"], "at": again["at"]});
                    host.send("alpha", "laptop-taken-again", again);
                    let log = Watching {
                        log: &host.log,
                        file: PathBuf::new(),
                        during: Default::default(),
                        kept: Default::default(),
                        before: std::sync::Mutex::new(Some(Box::new(clear))),
                    };
                    let failed = requests.pass(&log, &host.desk());
                    assert!(failed.is_empty(), "{failed:?}");
                    host.pass(&mut requests);
                }
            }

            host.send("alpha", "phone-1", reserve("pr-7", "phone"));
            host.pass(&mut requests);

            assert_eq!(
                done_of(&host, "alpha"),
                (0, "reserved pr-7 for phone".into()),
                "during: {during}"
            );
        }
    }

    #[test]
    fn a_taken_name_whose_publishing_is_refused_for_good_still_holds() {
        let host = Host::new();
        let mut requests = sharing_alpha(&host);
        feed_takes(&host, "pr-7");
        let cloud = Flaky::over(&host);
        let over = LogError::QuotaExceeded {
            write_id: "x".into(),
            message: "over".into(),
        };
        cloud.away.lock().unwrap().push(("reservation", over));

        let failed = requests.pass(&cloud, &host.desk());
        let again = requests.pass(&cloud, &host.desk());
        host.send("alpha", "phone-1", reserve("pr-7", "phone"));
        host.pass(&mut requests);

        assert_eq!(failed.len(), 1, "{failed:?}");
        assert!(
            failed[0].contains("kept on this machine alone"),
            "{failed:?}"
        );
        assert!(again.is_empty(), "{again:?}");
        assert_eq!(
            done_of(&host, "alpha"),
            (2, "refused: pr-7 is reserved by laptop".into())
        );
    }

    #[test]
    fn a_feed_with_no_record_of_a_herds_grants_stops_until_the_host_reads_its_log() {
        let host = Host::new();
        let mut requests = sharing_alpha(&host);
        host.send("alpha", "phone-1", reserve("pr-7", "phone"));
        host.pass(&mut requests);
        std::fs::remove_file(host.state().join("authority/grants.json")).unwrap();

        assert_feed_stops(&host);
        host.pass(&mut requests);

        assert_eq!(feed_takes(&host, "pr-7"), Reserved::HeldBy("phone".into()));
        assert_eq!(feed_takes(&host, "pr-8"), Reserved::Granted);
    }

    #[test]
    fn a_grant_made_before_the_log_was_read_doesnt_pass_for_a_full_record() {
        let host = Host::new();
        let _requests = sharing_alpha(&host);
        std::fs::remove_file(host.state().join("authority/grants.json")).unwrap();
        let grants = Grants::new(host.state(), "https://cloud.example:443");
        let stores = EmbeddedAuthority::at(host.state());
        let phone = Asks::Device("phone");
        let now = SystemTime::now();
        let taken = grants.take(stores.ledger(), "alpha", "pr-9", "9", phone, now);
        assert!(taken.unwrap().is_ok());

        assert_feed_stops(&host);
    }

    #[test]
    fn a_herd_another_device_publishes_now_or_no_longer_shared_isnt_fed_from_here() {
        for moved in [true, false] {
            let host = Host::new();
            let mut requests = sharing_alpha(&host);
            assert_eq!(feed_takes(&host, "pr-8"), Reserved::Granted);

            match moved {
                true => published(&host, "alpha", "desk-sync-2"),
                false => drop(sharing(&host, "beta = true")),
            }
            host.pass(&mut requests);
            sharing(&host, "alpha = true");

            assert_feed_stops(&host);
        }
    }

    #[test]
    fn a_machine_on_the_old_form_whose_herd_another_device_publishes_now_stops_its_feed() {
        let host = Host::new();
        with_people(&host);
        let url = "https://cloud.example:443";
        let config = format!("host = \"laptop\"\n[authority]\nurl = \"{url}\"\n");
        std::fs::write(host.state().join("config.toml"), config).unwrap();
        published(&host, "alpha", "laptop-adopt-1");
        let laptop = Writer::Device("laptop".into());
        let config = host.state().join("config.toml");
        let hosting = crate::share::Hosting::new(config, url.into(), ["alpha".to_string()].into());
        let shares = Sharing {
            config_dir: host.state().into(),
            state: host.state().into(),
            url: url.into(),
            key: [0; 32],
            device: "laptop".into(),
            hosted: Some(Arc::new(hosting)),
            serving: None,
        };
        let mut requests = Requests::new(laptop.clone(), None).sharing(Some(shares.clone()));
        let authority = EmbeddedAuthority::at(host.state());
        let mirror =
            crate::host_loop::mirror::Mirror::new(&authority, &*host.log, host.state(), laptop)
                .sharing(Some(shares));
        assert_feed_stops(&host);
        host.pass(&mut requests);
        assert_eq!(feed_takes(&host, "pr-8"), Reserved::Granted);

        published(&host, "alpha", "desk-sync-2");
        // The publisher beside it mustn't write there, which would make the herd this machine's again.
        for _ in 0..2 {
            let failed = mirror.pass(None).failed;
            assert!(failed[0].contains("desk publishes a herd"), "{failed:?}");
            host.pass(&mut requests);
            assert_feed_stops(&host);
        }
    }

    /// The bodies of `kind` in `alpha`'s log.
    fn logged(host: &Host, kind: &str) -> Vec<Value> {
        let events = host.log.read_after("alpha", 0).unwrap().into_iter();
        let bodies = events.map(|e| e.body);
        bodies.filter(|b| b["kind"] == kind).collect()
    }

    fn started(host: &Host, member: &str) -> crate::ledger::AgentRecord {
        let mut record = self::member(member, "alpha");
        record.created = humantime::format_rfc3339_seconds(SystemTime::now()).to_string();
        let mut stores = EmbeddedAuthority::at(host.state());
        stores.ledger_mut().record(record.clone()).unwrap();
        record
    }

    /// A log that notes whether each grant was in `file` when its reservation
    /// was logged, and runs `during` in the first read of a herd's state.
    struct Watching<'a> {
        log: &'a InProcessLog,
        file: PathBuf,
        during: std::sync::Mutex<Option<Box<dyn FnOnce() + Send + 'a>>>,
        /// Run just before that read.
        before: std::sync::Mutex<Option<Box<dyn FnOnce() + Send + 'a>>>,
        kept: std::sync::Mutex<Vec<bool>>,
    }

    impl HerdLog for Watching<'_> {
        fn append(&self, herd: &str, write_id: &str, body: Value) -> Result<Appended, LogError> {
            if body["kind"] == "reservation" {
                let kept = std::fs::read_to_string(&self.file).unwrap_or_default();
                let member = body["member"].as_str().unwrap();
                self.kept.lock().unwrap().push(kept.contains(member));
            }
            self.log.append(herd, write_id, body)
        }

        fn read_after(&self, herd: &str, cursor: u64) -> Result<Vec<Event>, LogError> {
            self.log.read_after(herd, cursor)
        }

        fn snapshot(&self, herd: &str) -> Result<crate::herd_log::Snapshot, LogError> {
            if let Some(before) = self.before.lock().unwrap().take() {
                before();
            }
            let snapshot = self.log.snapshot(herd);
            if let Some(during) = self.during.lock().unwrap().take() {
                during();
            }
            snapshot
        }

        fn herds(&self) -> Result<Vec<String>, LogError> {
            self.log.herds()
        }

        fn compact(&self, herd: &str, through: u64) -> Result<(), LogError> {
            self.log.compact(herd, through)
        }
    }

    #[test]
    fn a_name_this_feed_takes_while_the_host_checks_it_for_another_machine_isnt_granted_there() {
        let host = Host::new();
        let mut requests = sharing_alpha(&host);
        host.send("alpha", "phone-1", reserve("pr-7", "phone"));
        let took = std::sync::Mutex::new(None);
        let log = Watching {
            log: &host.log,
            file: PathBuf::new(),
            during: std::sync::Mutex::new(Some(Box::new(|| {
                *took.lock().unwrap() = Some(feed_takes(&host, "pr-7"));
            }))),
            before: Default::default(),
            kept: Default::default(),
        };

        let failed = requests.pass(&log, &host.desk());

        assert!(failed.is_empty(), "{failed:?}");
        assert_eq!(*took.lock().unwrap(), Some(Reserved::Granted));
        assert_eq!(
            done_of(&host, "alpha"),
            (2, "refused: pr-7 is reserved by laptop".into())
        );
    }

    #[test]
    fn a_grant_in_a_shared_herd_is_kept_here_before_it_is_logged_and_this_feed_skips_the_name() {
        let host = Host::new();
        let mut requests = sharing_alpha(&host);
        host.send("alpha", "phone-1", reserve("pr-7", "phone"));
        let log = Watching {
            log: &host.log,
            file: host.state().join("authority/grants.json"),
            during: Default::default(),
            before: Default::default(),
            kept: Default::default(),
        };

        let failed = requests.pass(&log, &host.desk());

        assert!(failed.is_empty(), "{failed:?}");
        assert_eq!(*log.kept.lock().unwrap(), [true]);
        assert_eq!(done_of(&host, "alpha").1, "reserved pr-7 for phone");
        assert_eq!(feed_takes(&host, "pr-7"), Reserved::HeldBy("phone".into()));
        assert_eq!(feed_takes(&host, "pr-8"), Reserved::Granted);
    }

    #[test]
    fn a_name_raced_for_by_this_feed_and_another_machine_goes_to_one_of_them() {
        let host = Host::new();
        let mut requests = sharing_alpha(&host);
        let names: Vec<String> = (1..=20).map(|n| format!("pr-{n}")).collect();

        for name in &names {
            host.send("alpha", &format!("phone-{name}"), reserve(name, "phone"));
        }
        let (state, begin) = (host.state().to_path_buf(), std::sync::Barrier::new(2));
        let here: Vec<bool> = std::thread::scope(|scope| {
            let feeding = scope.spawn(|| {
                let own =
                    crate::addressed::OwnHerds::new(state.clone(), state.clone(), "laptop".into());
                begin.wait();
                // From the other end, so the two meet partway.
                let took = names.iter().rev().map(|name| {
                    let (got, _) = crate::feed::Reserve::reserve(&own, "alpha", name, "7").unwrap();
                    got == Reserved::Granted
                });
                let mut took: Vec<bool> = took.collect();
                took.reverse();
                took
            });
            begin.wait();
            host.pass(&mut requests);
            feeding.join().unwrap()
        });

        let answers = host.dones("alpha").into_iter();
        let there: Vec<bool> = answers.map(|(_, body)| body["code"] == 0).collect();
        assert_eq!(there.len(), names.len());
        for (_, body) in host.dones("alpha") {
            let said = body["message"].as_str().unwrap();
            let answered = said.starts_with("reserved ") || said.ends_with("reserved by laptop");
            assert!(answered, "{said}");
        }
        for ((name, here), there) in names.iter().zip(here).zip(there) {
            assert!(here != there, "{name}: here {here}, there {there}");
        }
    }

    #[test]
    fn a_name_this_feed_took_by_itself_is_published_once_and_refused_to_another_machine() {
        let host = Host::new();
        let mut requests = sharing_alpha(&host);
        assert_eq!(feed_takes(&host, "pr-7"), Reserved::Granted);

        host.pass(&mut requests);
        host.pass(&mut requests);
        host.send("alpha", "phone-1", reserve("pr-7", "phone"));
        host.pass(&mut requests);

        let reservations = logged(&host, "reservation");
        assert_eq!(reservations.len(), 1, "{reservations:?}");
        assert_eq!(reservations[0]["host"], "laptop");
        assert_eq!(
            done_of(&host, "alpha"),
            (2, "refused: pr-7 is reserved by laptop".into())
        );
    }

    #[test]
    fn a_name_this_feed_took_whose_publishing_failed_is_published_by_the_next_pass() {
        let down = || LogError::Transport("down".into());
        for ack_lost in [false, true] {
            let host = Host::new();
            let mut requests = sharing_alpha(&host);
            feed_takes(&host, "pr-7");
            let cloud = Flaky::over(&host);
            match ack_lost {
                true => cloud.unheard.lock().unwrap().push("reservation"),
                false => cloud.away.lock().unwrap().push(("reservation", down())),
            }

            let failed = requests.pass(&cloud, &host.desk());
            host.pass(&mut requests);

            assert_eq!(failed.len(), 1, "{failed:?}");
            let why = "publish pr-7's reservation";
            assert!(failed[0].contains(why), "{failed:?}");
            assert_eq!(logged(&host, "reservation").len(), 1, "{ack_lost}");
        }
    }

    #[test]
    fn a_name_this_feed_took_whose_member_started_is_left_to_its_record() {
        let host = Host::new();
        let mut requests = sharing_alpha(&host);
        feed_takes(&host, "pr-7");
        started(&host, "pr-7");

        host.pass(&mut requests);

        assert_eq!(logged(&host, "reservation"), [Value::Null; 0]);
        let mut stores = EmbeddedAuthority::at(host.state());
        let release = &mut |record: &mut crate::ledger::AgentRecord| {
            record.retired = true;
            record.released_at = Some("2026-12-28T00:00:00Z".into());
            Ok(())
        };
        stores.ledger_mut().update("pr-7", release).unwrap();
        host.send("alpha", "phone-1", reserve("pr-7", "phone"));
        host.pass(&mut requests);
        assert_eq!(done_of(&host, "alpha").0, 0, "{:?}", host.dones("alpha"));
    }

    #[test]
    fn a_reservation_published_after_its_members_record_is_ended() {
        let host = Host::new();
        let mut requests = sharing_alpha(&host);
        let at = humantime::format_rfc3339_seconds(SystemTime::now()).to_string();
        let record = started(&host, "pr-7");
        let set = json!({"kind": "ledger.member_set", "member": "pr-7", "record": record});
        host.send("alpha", "laptop-sync-2", set);
        let late = json!({"kind": "reservation", "member": "pr-7", "card": "7", "host": "laptop", "at": at});
        host.send("alpha", "laptop-taken-pr-7", late);

        host.pass(&mut requests);

        let state = host.log.snapshot("alpha").unwrap().state;
        assert_eq!(state["reservations"], json!({}));
    }

    #[test]
    fn a_grant_ended_in_the_log_by_another_machine_holds_nothing_here() {
        let host = Host::new();
        let mut requests = sharing_alpha(&host);
        host.send("alpha", "phone-1", reserve("pr-7", "phone"));
        host.pass(&mut requests);
        host.pass(&mut requests);
        let state = host.log.snapshot("alpha").unwrap().state;
        let cleared = crate::herd_state::reservation_cleared(&state, "pr-7");
        host.send("alpha", "phone-2", cleared);

        host.pass(&mut requests);

        assert_eq!(feed_takes(&host, "pr-7"), Reserved::Granted);
    }

    #[test]
    fn a_name_taken_here_gives_way_to_the_one_who_got_it_while_another_machine_published_the_herd()
    {
        let host = Host::new();
        let mut requests = sharing_alpha(&host);
        assert_eq!(feed_takes(&host, "pr-7"), Reserved::Granted);
        published(&host, "alpha", "desk-sync-2");
        let at = humantime::format_rfc3339_seconds(SystemTime::now()).to_string();
        let granted = json!({"kind": "reservation", "member": "pr-7", "card": "7", "host": "phone", "at": at});
        host.send("alpha", "desk-reservation-1", granted);
        host.pass(&mut requests);
        published(&host, "alpha", "laptop-sync-3");

        host.pass(&mut requests);

        let state = host.log.snapshot("alpha").unwrap().state;
        assert_eq!(state["reservations"]["pr-7"]["host"], "phone");
        assert_eq!(feed_takes(&host, "pr-7"), Reserved::HeldBy("phone".into()));
        assert_eq!(logged(&host, "reservation").len(), 1);
    }

    /// `alpha`'s reservation of `member`, ended by another machine.
    fn cleared_elsewhere(host: &Host, member: &str) {
        let state = host.log.snapshot("alpha").unwrap().state;
        let cleared = crate::herd_state::reservation_cleared(&state, member);
        assert_eq!(cleared["host"], "laptop");
        host.send("alpha", &format!("phone-clears-{member}"), cleared);
    }

    #[test]
    fn a_name_cleared_while_its_herd_wasnt_shared_isnt_published_once_it_is_again() {
        for case in 0..8 {
            let [restarted, seen_private, by_command] = [1, 2, 4].map(|bit| case & bit != 0);
            let case = format!(
                "restarted: {restarted}, seen private: {seen_private}, by command: {by_command}"
            );
            let host = Host::new();
            let mut requests = sharing_alpha(&host);
            feed_takes(&host, "pr-7");
            host.pass(&mut requests);
            assert_eq!(logged(&host, "reservation").len(), 1, "{case}");

            let shares = sharing(&host, "");
            if seen_private {
                host.pass(&mut requests);
            }
            cleared_elsewhere(&host, "pr-7");
            if by_command {
                // As `herd share` does before it lists the herd.
                let at = humantime::parse_rfc3339("2027-01-01T00:00:00Z").unwrap();
                let places = host.dir.path().join("places");
                start_from_now(&places, &*host.log, "alpha", Share::Since(at)).unwrap();
                let grants = Grants::new(host.state(), "https://cloud.example:443");
                grants.doubt("alpha").unwrap();
            }
            sharing(&host, "alpha = \"2027-01-01T00:00:00Z\"");
            if restarted {
                requests = sharing_requests(&host, &shares);
            }
            host.pass(&mut requests);

            assert_eq!(logged(&host, "reservation").len(), 1, "{case}");
            assert_eq!(feed_takes(&host, "pr-8"), Reserved::Granted, "{case}");
            host.send("alpha", "phone-1", reserve("pr-7", "phone"));
            host.pass(&mut requests);
            let answer = (0, "reserved pr-7 for phone".into());
            assert_eq!(done_of(&host, "alpha"), answer, "{case}");
        }
    }

    #[test]
    fn a_herd_shared_again_whose_log_was_compacted_gives_up_only_a_name_that_could_be_cleared() {
        for (minutes, held) in [(0, true), (31, false)] {
            let host = Host::new();
            let mut requests = sharing_alpha(&host);
            let grants = Grants::new(host.state(), "https://cloud.example:443");
            let stores = EmbeddedAuthority::at(host.state());
            let at = SystemTime::now() - Duration::from_secs(minutes * 60);
            let feed = Asks::ThisFeed("laptop");
            let taken = grants.take(stores.ledger(), "alpha", "pr-7", "7", feed, at);
            assert!(taken.unwrap().is_ok());
            host.pass(&mut requests);
            sharing(&host, "");
            host.pass(&mut requests);
            cleared_elsewhere(&host, "pr-7");
            let end = host.log.snapshot("alpha").unwrap().cursor;
            host.log.compact("alpha", end).unwrap();
            published(&host, "alpha", "laptop-sync-9");

            sharing(&host, "alpha = true");
            host.pass(&mut requests);

            let state = host.log.snapshot("alpha").unwrap().state;
            let reserved = state["reservations"]["pr-7"]["host"] == "laptop";
            assert_eq!(reserved, held, "taken {minutes} minutes ago");
        }
    }

    fn over_quota() -> LogError {
        LogError::QuotaExceeded {
            write_id: "x".into(),
            message: "over".into(),
        }
    }

    #[test]
    fn a_grant_the_authority_refuses_for_good_holds_nothing_once_its_asker_was_told() {
        let host = Host::new();
        let mut requests = sharing_alpha(&host);
        host.send("alpha", "phone-1", reserve("pr-7", "phone"));
        let cloud = Flaky::over(&host);
        (cloud.away.lock().unwrap()).push(("reservation", over_quota()));

        let failed = requests.pass(&cloud, &host.desk());

        assert!(failed.is_empty(), "{failed:?}");
        assert_eq!(done_of(&host, "alpha").0, 1);
        assert_eq!(feed_takes(&host, "pr-7"), Reserved::Granted);
    }

    #[test]
    fn a_host_killed_as_it_frees_a_refused_grants_name_doesnt_log_the_grant_after_a_restart() {
        for refused_later in [false, true] {
            let host = Host::new();
            let mut requests = sharing_alpha(&host);
            host.send("alpha", "phone-1", reserve("pr-7", "phone"));
            let place = host.dir.path().join("places/alpha.json");
            let cloud = Flaky {
                place: Some(place.clone()),
                ..Flaky::over(&host)
            };
            if refused_later {
                let lost = LogError::Transport("connection reset".into());
                cloud.away.lock().unwrap().push(("reservation", lost));
                let failed = requests.pass(&cloud, &host.desk());
                assert_eq!(failed.len(), 1, "{failed:?}");
            }
            for kind in ["reservation", "request.done"] {
                cloud.away.lock().unwrap().push((kind, over_quota()));
            }
            requests.pass(&cloud, &host.desk());
            assert!(cloud.away.lock().unwrap().is_empty());
            assert_eq!(feed_takes(&host, "pr-7"), Reserved::Granted);

            // As it was on disk when the log was last read, to settle the herd.
            let at_kill = cloud.place_read.lock().unwrap().take().unwrap();
            std::fs::write(&place, at_kill).unwrap();
            let shares = sharing(&host, "alpha = true");
            host.pass(&mut sharing_requests(&host, &shares));

            let case = format!("refused later: {refused_later}");
            let sent = logged(&host, "reservation");
            assert!(sent.iter().all(|body| body["host"] == "laptop"), "{case}");
            let granted = codes(&host, "alpha").into_iter().any(|(code, _)| code == 0);
            assert!(!granted, "{case}");
        }
    }

    #[test]
    fn a_name_asked_for_again_whose_second_grant_is_refused_for_good_is_still_held_by_the_first() {
        let host = Host::new();
        let mut requests = sharing_alpha(&host);
        host.send("alpha", "phone-1", reserve("pr-7", "phone"));
        host.pass(&mut requests);
        host.send("alpha", "phone-2", reserve("pr-7", "phone"));
        let cloud = Flaky::over(&host);
        (cloud.away.lock().unwrap()).push(("reservation", over_quota()));

        let failed = requests.pass(&cloud, &host.desk());

        assert!(failed.is_empty(), "{failed:?}");
        let codes: Vec<i64> = codes(&host, "alpha").into_iter().map(|(c, _)| c).collect();
        assert_eq!(codes, [0, 1]);
        assert_eq!(feed_takes(&host, "pr-7"), Reserved::HeldBy("phone".into()));
    }

    #[test]
    fn a_member_recorded_after_the_clock_was_set_back_ends_the_name_taken_for_it() {
        for published_first in [false, true] {
            let host = Host::new();
            let mut requests = sharing_alpha(&host);
            feed_takes(&host, "pr-7");
            if published_first {
                host.pass(&mut requests);
            }
            let mut record = self::member("pr-7", "alpha");
            let earlier = SystemTime::now() - Duration::from_secs(3600);
            record.created = humantime::format_rfc3339_seconds(earlier).to_string();
            let mut stores = EmbeddedAuthority::at(host.state());
            stores.ledger_mut().record(record.clone()).unwrap();
            for n in 1..=3 {
                mirrored(&host);
                host.pass(&mut requests);
                let set = json!({"kind": "ledger.member_set", "member": "pr-7", "record": record});
                host.send("alpha", &format!("laptop-set-{n}"), set);
            }
            host.pass(&mut requests);

            let sent = logged(&host, "reservation").len();
            assert_eq!(sent, usize::from(published_first));
            let state = host.log.snapshot("alpha").unwrap().state;
            assert_eq!(state["reservations"], json!({}));
        }
    }

    #[test]
    fn a_reservation_that_landed_after_a_record_dated_before_it_is_ended() {
        let host = Host::new();
        let mut requests = sharing_alpha(&host);
        let record = started(&host, "pr-7");
        let set = json!({"kind": "ledger.member_set", "member": "pr-7", "record": record});
        host.send("alpha", "laptop-sync-2", set);
        let ahead = SystemTime::now() + Duration::from_secs(3600);
        let at = humantime::format_rfc3339_seconds(ahead).to_string();
        let late = json!({"kind": "reservation", "member": "pr-7", "card": "7", "host": "laptop", "at": at});
        host.send("alpha", "laptop-taken-pr-7", late);

        host.pass(&mut requests);

        let state = host.log.snapshot("alpha").unwrap().state;
        assert_eq!(state["reservations"], json!({}));
    }

    #[test]
    fn a_feed_this_runner_runs_skips_a_name_another_feed_here_just_took_by_itself() {
        let host = Host::new();
        let _requests = sharing_alpha(&host);
        feed_takes(&host, "pr-7");
        let desk = host.desk();
        let arbiter = Arbiter {
            desk: &desk,
            log: &*host.log,
        };

        let (held, _) = crate::feed::Reserve::reserve(&arbiter, "alpha", "pr-7", "7").unwrap();

        assert_eq!(held, Reserved::HeldBy("laptop".into()));
    }

    #[test]
    fn a_reserve_from_no_device_or_without_a_card_is_refused() {
        let host = desk();
        let mut unstamped = reserve("pr-7", "laptop");
        unstamped.as_object_mut().unwrap().remove("actor");
        let mut no_card = reserve("pr-7", "laptop");
        no_card.as_object_mut().unwrap().remove("card");
        host.send("alpha", "desk-1", unstamped);
        host.send("alpha", "laptop-1", no_card);

        host.pass(&mut Requests::new(Writer::Authority, None));

        let answers = answers(&host, "alpha");
        assert_eq!(
            answers.iter().map(|a| a.0).collect::<Vec<_>>(),
            [2, 2],
            "{answers:?}"
        );
        assert_eq!(
            answers[0].1,
            "refused: a reserve request must come from a device"
        );
        assert!(answers[1].1.contains("needs card"), "{answers:?}");
    }

    #[test]
    fn a_feed_this_runner_runs_skips_every_reserved_name_its_own_labels_included_and_logs_no_reservation()
     {
        let host = desk();
        let definition = format!(
            "repo = {:?}\nworkspace = \"desk\"\n\
             [template.pr]\nparams = [\"number\"]\nname = \"pr-{{number}}\"\nprompt = \"review {{number}}\"\n\
             [queue]\ntemplate = \"pr\"\nsource = \"printf '7\\\\n8\\\\n'\"\nmax = 2\n",
            host.state().join("repo").to_str().unwrap()
        );
        let authority = EmbeddedAuthority::at(host.state());
        authority
            .herds()
            .create("gamma", &definition, &[], &|| Ok(()))
            .unwrap();
        host.send("gamma", "laptop-1", reserve("pr-7", "laptop"));
        host.send("gamma", "desk-1", reserve("pr-8", "desk"));
        let feed = json!({"kind": "request", "verb": "feed", "dry_run": false, "ready_timeout": 5});
        host.send("gamma", "phone-1", from("p-alice", feed));

        host.pass(&mut Requests::new(Writer::Authority, None));

        let answers = answers(&host, "gamma");
        assert_eq!(answers[2].0, 0, "{answers:?}");
        let lines: Vec<&str> = answers[2].1.lines().collect();
        assert_eq!(lines[0], "skipped pr-7: reserved by laptop");
        assert_eq!(lines[1], "skipped pr-8: reserved by desk");
        assert!(host.herdr.prompts().is_empty());
        let events = host.log.read_after("gamma", 0).unwrap();
        let reserved: Vec<&Value> = events
            .iter()
            .filter(|e| e.body["kind"] == "reservation")
            .map(|e| &e.body["member"])
            .collect();
        assert_eq!(reserved, [&json!("pr-7"), &json!("pr-8")]);
    }

    fn shepherd_tell(text: &str) -> Value {
        from(
            "p-olive",
            json!({"kind": "request", "verb": "shepherd_tell", "text": text}),
        )
    }

    fn withdraw(message: u64) -> Value {
        from(
            "p-olive",
            json!({"kind": "request", "verb": "shepherd_withdraw", "seq": message}),
        )
    }

    /// A claim of `message` for `shepherd`, from `person`'s `device`.
    fn claim(message: u64, shepherd: &str, person: &str, device: &str) -> Value {
        json!({
            "kind": "request", "verb": "shepherd_claim", "seq": message, "shepherd": shepherd,
            "actor": {"person": person, "device": device, "role": "operator"},
        })
    }

    /// `alpha`'s messages in the fold, without when each was sent.
    fn messages(host: &Host) -> Vec<Value> {
        let state = host.log.snapshot("alpha").unwrap().state;
        let messages = state["shepherd_messages"].as_array().unwrap().clone();
        messages
            .into_iter()
            .map(|mut m| {
                let at = m.as_object_mut().unwrap().remove("at").unwrap();
                assert!(
                    humantime::parse_rfc3339(at.as_str().unwrap()).is_ok(),
                    "{at}"
                );
                m
            })
            .collect()
    }

    /// The `seq` of `alpha`'s event written as `write_id`.
    fn sent_as(host: &Host, write_id: &str) -> u64 {
        let mut events = host.log.read_after("alpha", 0).unwrap().into_iter();
        events.find(|e| e.write_id == write_id).unwrap().seq
    }

    fn message_seqs(host: &Host) -> Vec<u64> {
        let seq = |m: &Value| m["seq"].as_u64().unwrap();
        messages(host).iter().map(seq).collect()
    }

    /// [`desk`], with `alpha` published so its log holds the definition a message needs.
    fn mailed(definition: &str) -> Host {
        let host = desk();
        let authority = EmbeddedAuthority::at(host.state());
        let text = authority.herds().read("alpha").unwrap();
        let text = format!("{definition}{text}");
        let written = text.clone();
        authority
            .herds()
            .update("alpha", Box::new(move |_, _| Ok(Some(written))))
            .unwrap();
        let body = json!({"kind": "herd.defined", "definition": text, "prompts": {}});
        host.send("alpha", "authority:adopt-1", body);
        host
    }

    #[test]
    fn a_message_to_the_shepherd_waits_in_the_herds_fold_with_its_sender_and_what_it_is_about() {
        let host = mailed("");
        let mut about = shepherd_tell("feed it\nthen pause");
        about["about"] = json!("beta");
        host.send("alpha", "phone-1", shepherd_tell("what needs me?"));
        host.send("alpha", "phone-2", about);

        host.pass(&mut Requests::new(Writer::Authority, None));

        assert_eq!(
            answers(&host, "alpha"),
            [
                (0, "waiting for shepherd".into()),
                (0, "waiting for shepherd".into())
            ]
        );
        let seqs = message_seqs(&host);
        assert_eq!(
            messages(&host),
            [
                json!({"seq": seqs[0], "from": "olive", "about": null, "text": "what needs me?", "state": "waiting"}),
                json!({"seq": seqs[1], "from": "olive", "about": "beta", "text": "feed it\nthen pause", "state": "waiting"}),
            ]
        );
    }

    #[test]
    fn a_message_from_an_operator_or_about_no_herd_or_too_long_is_refused_and_logs_none() {
        let host = mailed("");
        let mut operators = shepherd_tell("hi");
        operators["actor"] = json!({"person": "p-alice", "device": "phone"});
        let mut unknown = shepherd_tell("hi");
        unknown["about"] = json!("nowhere");
        host.send("alpha", "phone-1", operators);
        host.send("alpha", "phone-2", unknown);
        host.send("alpha", "phone-3", shepherd_tell(&"é".repeat(4001)));
        host.send("alpha", "phone-4", shepherd_tell(" \n"));
        host.send("alpha", "phone-5", shepherd_tell(&"é".repeat(4000)));

        host.pass(&mut Requests::new(Writer::Authority, None));

        assert_eq!(
            answers(&host, "alpha"),
            [
                (
                    2,
                    "refused: only an owner sends the shepherd a message".into()
                ),
                (2, "refused: no herd nowhere on this authority".into()),
                (
                    2,
                    "refused: a message to the shepherd is at most 4000 characters, not 4001"
                        .into()
                ),
                (2, "refused: a message to the shepherd needs text".into()),
                (0, "waiting for shepherd".into()),
            ]
        );
        assert_eq!(messages(&host).len(), 1);
    }

    #[test]
    fn a_message_is_claimed_once_by_a_device_of_the_herds_keeper_which_the_fold_records() {
        let host = mailed("keeper = \"bob\"\nshepherd = \"caelum\"\n");
        host.send("alpha", "phone-1", shepherd_tell("feed it"));
        let mut requests = Requests::new(Writer::Authority, None);
        host.pass(&mut requests);
        let seq = message_seqs(&host)[0];
        let mut no_device = claim(seq, "shepherd-caelum", "p-bob", "x");
        no_device["actor"] = json!({"person": "p-bob"});
        for (n, claim) in [
            claim(seq, "shepherd-caelum", "p-olive", "desk"),
            claim(seq, "shepherd", "p-bob", "laptop"),
            claim(seq + 90, "shepherd-caelum", "p-bob", "laptop"),
            no_device,
            claim(seq, "shepherd-caelum", "p-bob", "laptop"),
            claim(seq, "shepherd-caelum", "p-bob", "tower"),
        ]
        .into_iter()
        .enumerate()
        {
            host.send("alpha", &format!("claim-{n}"), claim);
        }

        host.pass(&mut requests);

        assert_eq!(
            answers(&host, "alpha")[1..],
            [
                (
                    2,
                    "refused: bob keeps alpha, so only their devices read its messages".into()
                ),
                (
                    2,
                    "refused: alpha is shepherd-caelum's, not shepherd's".into()
                ),
                (2, format!("refused: alpha holds no message {}", seq + 90)),
                (
                    2,
                    "refused: a shepherd_claim must come from a device".into()
                ),
                (0, format!("claimed alpha/{seq} for laptop")),
                (2, format!("refused: alpha/{seq} was read on laptop")),
            ]
        );
        assert_eq!(
            messages(&host),
            [
                json!({"seq": seq, "from": "olive", "about": null, "text": "feed it", "state": "read", "host": "laptop", "claim": sent_as(&host, "claim-4")})
            ]
        );
    }

    #[test]
    fn a_withdrawn_message_cant_be_claimed_nor_a_claimed_one_withdrawn() {
        let host = mailed("");
        host.send("alpha", "phone-1", shepherd_tell("one"));
        host.send("alpha", "phone-2", shepherd_tell("two"));
        let mut requests = Requests::new(Writer::Authority, None);
        host.pass(&mut requests);
        let (one, two) = (message_seqs(&host)[0], message_seqs(&host)[1]);
        host.send("alpha", "phone-3", withdraw(one));
        host.send("alpha", "desk-1", claim(one, "shepherd", "p-olive", "desk"));
        host.send("alpha", "desk-2", claim(two, "shepherd", "p-olive", "desk"));
        host.send("alpha", "phone-4", withdraw(two));
        host.send("alpha", "phone-5", withdraw(one));

        host.pass(&mut requests);

        assert_eq!(
            answers(&host, "alpha")[2..],
            [
                (0, format!("withdrew alpha/{one}")),
                (2, format!("refused: alpha/{one} was withdrawn")),
                (0, format!("claimed alpha/{two} for desk")),
                (2, format!("refused: alpha/{two} was read on desk")),
                (2, format!("refused: alpha/{one} was withdrawn")),
            ]
        );
        let states: Vec<Value> = messages(&host).iter().map(|m| m["state"].clone()).collect();
        assert_eq!(states, ["withdrawn", "read"]);
    }

    /// A reply to `message` as `shepherd`, from `person`'s `device`.
    fn reply(message: u64, shepherd: &str, person: &str, device: &str, text: &str) -> Value {
        json!({
            "kind": "request", "verb": "shepherd_reply", "seq": message, "shepherd": shepherd,
            "text": text, "actor": {"person": person, "device": device, "role": "operator"},
        })
    }

    #[test]
    fn each_reply_to_a_claimed_message_is_kept_and_the_first_makes_it_replied() {
        let host = mailed("");
        host.send("alpha", "phone-1", shepherd_tell("what needs me?"));
        let mut requests = Requests::new(Writer::Authority, None);
        host.pass(&mut requests);
        let seq = message_seqs(&host)[0];
        host.send("alpha", "c-1", claim(seq, "shepherd", "p-olive", "laptop"));
        for (n, (device, text)) in [("laptop", "looking"), ("desk", "nothing")]
            .into_iter()
            .enumerate()
        {
            let reply = reply(seq, "shepherd", "p-olive", device, text);
            host.send("alpha", &format!("r-{n}"), reply);
        }

        host.pass(&mut requests);

        let said = format!("replied to alpha/{seq}");
        assert_eq!(answers(&host, "alpha")[2..], [(0, said.clone()), (0, said)]);
        assert_eq!(
            messages(&host),
            [
                json!({"seq": seq, "from": "olive", "about": null, "text": "what needs me?", "state": "replied", "host": "laptop", "claim": sent_as(&host, "c-1")})
            ]
        );
        let state = host.log.snapshot("alpha").unwrap().state;
        let kept: Vec<_> = shepherd_mail::replies(&state)
            .into_iter()
            .map(|r| (r.message, r.from, r.host, r.text))
            .collect();
        let from = |host: &str, text: &str| (seq, "shepherd".into(), host.into(), text.into());
        assert_eq!(kept, [from("laptop", "looking"), from("desk", "nothing")]);
    }

    #[test]
    fn a_reply_to_an_unknown_unclaimed_or_withdrawn_message_or_from_another_shepherd_is_refused() {
        let host = mailed("");
        for n in 0..3 {
            host.send("alpha", &format!("phone-{n}"), shepherd_tell("hi"));
        }
        let mut requests = Requests::new(Writer::Authority, None);
        host.pass(&mut requests);
        let seqs = message_seqs(&host);
        let (waits, gone, read) = (seqs[0], seqs[1], seqs[2]);
        host.send("alpha", "phone-w", withdraw(gone));
        host.send("alpha", "c-1", claim(read, "shepherd", "p-olive", "desk"));
        let long = "é".repeat(4001);
        for (n, reply) in [
            reply(read + 90, "shepherd", "p-olive", "desk", "ok"),
            reply(waits, "shepherd", "p-olive", "desk", "ok"),
            reply(gone, "shepherd", "p-olive", "desk", "ok"),
            reply(read, "shepherd-caelum", "p-olive", "desk", "ok"),
            reply(read, "shepherd", "p-bob", "laptop", "ok"),
            reply(read, "shepherd", "p-olive", "desk", " \n"),
            reply(read, "shepherd", "p-olive", "desk", &long),
        ]
        .into_iter()
        .enumerate()
        {
            host.send("alpha", &format!("r-{n}"), reply);
        }

        host.pass(&mut requests);

        let refusals = [
            format!("alpha holds no message {}", read + 90),
            format!("alpha/{waits} isn't claimed yet; a watch claims it before you reply"),
            format!("alpha/{gone} was withdrawn"),
            "alpha is shepherd's, not shepherd-caelum's".into(),
            "olive keeps alpha, so only their devices reply to its messages".into(),
            "a shepherd's reply needs text".into(),
            "a shepherd's reply is at most 4000 characters, not 4001".into(),
        ];
        assert_eq!(
            answers(&host, "alpha")[5..],
            refusals.map(|why| (2, format!("refused: {why}")))
        );
        let state = host.log.snapshot("alpha").unwrap().state;
        assert_eq!(shepherd_mail::replies(&state), []);
    }

    #[test]
    fn a_reply_on_a_cloud_herd_notifies_as_on_serve_once_though_its_ack_was_lost() {
        thread_local! {
            static TOLD: std::cell::RefCell<Vec<(String, String)>> =
                const { std::cell::RefCell::new(Vec::new()) };
        }
        let (host, _remote) = on_a_cloud("");
        let desk = Desk {
            notify: |waiting, _, _| {
                let told = waiting.iter().map(|w| (w.member.clone(), w.text.clone()));
                TOLD.with_borrow_mut(|all| all.extend(told));
            },
            ..remote_desk(&host)
        };
        let seq = cloud_sent(&host, "feed");
        host.send("alpha", "c-1", claim(seq, "shepherd", "p-dana", "laptop"));
        host.send(
            "alpha",
            "r-1",
            reply(seq, "shepherd", "p-dana", "laptop", "hunter2"),
        );
        let cloud = Flaky {
            unheard: vec![shepherd_mail::REPLIED].into(),
            ..Flaky::over(&host)
        };
        let mut requests = hosting(&host);
        assert_eq!(requests.pass(&cloud, &desk).len(), 1);
        for _ in 0..2 {
            assert!(requests.pass(&cloud, &desk).is_empty());
        }

        let told = ("shepherd".into(), "replied on the herd's page".into());
        assert_eq!(TOLD.take(), [told]);
    }

    #[test]
    fn a_reply_notifies_naming_the_shepherd_and_what_the_message_is_about_never_its_text() {
        thread_local! {
            static TOLD: std::cell::RefCell<Vec<(Option<String>, String, String)>> =
                const { std::cell::RefCell::new(Vec::new()) };
        }
        let host = mailed("");
        let desk = Desk {
            notify: |waiting, _, _| {
                let told = waiting.iter();
                let told = told.map(|w| (w.herd.clone(), w.member.clone(), w.text.clone()));
                TOLD.with_borrow_mut(|all| all.extend(told));
            },
            ..host.desk()
        };
        let mut about = shepherd_tell("feed it");
        about["about"] = json!("beta");
        host.send("alpha", "phone-1", about);
        host.send("alpha", "phone-2", shepherd_tell("what needs me?"));
        let mut requests = Requests::new(Writer::Authority, None);
        requests.pass(&*host.log, &desk);
        for seq in message_seqs(&host) {
            let claim = claim(seq, "shepherd", "p-olive", "desk");
            host.send("alpha", &format!("c-{seq}"), claim);
            let reply = reply(seq, "shepherd", "p-olive", "desk", "the token is hunter2");
            host.send("alpha", &format!("r-{seq}"), reply);
        }
        let refused = reply(9000, "shepherd", "p-olive", "desk", "ok");
        host.send("alpha", "r-refused", refused);

        requests.pass(&*host.log, &desk);

        let told = |herd: Option<&str>| {
            let text = "replied on the phone page";
            (herd.map(str::to_string), "shepherd".into(), text.into())
        };
        assert_eq!(TOLD.take(), [told(Some("beta")), told(None)]);
    }

    #[test]
    fn a_message_is_refused_while_50_wait_and_taken_once_one_is_withdrawn_or_read() {
        let host = mailed("");
        for n in 0..51 {
            host.send(
                "alpha",
                &format!("phone-{n}"),
                shepherd_tell(&format!("m{n}")),
            );
        }
        let mut requests = Requests::new(Writer::Authority, None);
        host.pass(&mut requests);
        let (code, why) = answers(&host, "alpha")[50].clone();
        assert_eq!(code, 2);
        assert_eq!(
            why,
            "refused: alpha already holds 50 messages that no shepherd has read; withdraw one first"
        );

        // Any one of them, not only the oldest.
        host.send("alpha", "phone-w", withdraw(message_seqs(&host)[7]));
        host.send("alpha", "phone-51", shepherd_tell("m51"));
        host.send("alpha", "phone-52", shepherd_tell("m52"));
        let read = claim(message_seqs(&host)[9], "shepherd", "p-olive", "desk");
        host.send("alpha", "claim-1", read);
        host.send("alpha", "phone-53", shepherd_tell("m53"));
        host.pass(&mut requests);

        let texts: Vec<Value> = messages(&host).iter().map(|m| m["text"].clone()).collect();
        assert_eq!(texts.len(), 52);
        assert_eq!(texts[0], "m0");
        assert_eq!(texts[50..], [json!("m51"), json!("m53")]);
    }

    /// Herd `alpha`, which this host, the device `desktop`, publishes to a
    /// cloud authority with [`crate::test_fakes::cloud_people`], dana's device.
    fn on_a_cloud(definition: &str) -> (Host, RemoteAuthority) {
        let host = Host::new();
        let remote = RemoteAuthority::hosting(
            host.paths.config_dir(),
            crate::test_fakes::cloud_people(),
            "p-dana",
        );
        published_to_a_cloud(&host, definition);
        (host, remote)
    }

    fn published_to_a_cloud(host: &Host, definition: &str) {
        let authority = EmbeddedAuthority::at(host.state());
        let text = authority.herds().read("alpha").unwrap();
        let text = format!("{definition}{text}");
        let written = text.clone();
        (authority.herds())
            .update("alpha", Box::new(move |_, _| Ok(Some(written))))
            .unwrap();
        let body = json!({"kind": "herd.defined", "definition": text, "prompts": {}});
        host.send("alpha", "desktop-adopt-1", body);
    }

    /// Has the cloud write dana's message `text` to `alpha`'s shepherd, from
    /// her session; returns its `seq`.
    fn cloud_sent(host: &Host, text: &str) -> u64 {
        let body = json!({
            "kind": shepherd_mail::SENT, "from": "dana", "at": "2026-12-21T10:00:00Z",
            "about": null, "text": text,
        });
        let id = format!("authority:shepherd-message-{text}");
        host.send("alpha", &id, body);
        sent_as(host, &id)
    }

    #[test]
    fn a_host_on_a_cloud_authority_grants_a_claim_once_and_a_reply_to_the_keepers_devices() {
        for (keeper, theirs) in [("", "p-dana"), ("keeper = \"p-bob\"\n", "p-bob")] {
            let (host, _remote) = on_a_cloud(keeper);
            let seq = cloud_sent(&host, "feed");
            for (id, request) in [
                ("c-1", claim(seq, "shepherd", "p-alice", "tower")),
                ("c-2", claim(seq, "shepherd", theirs, "laptop")),
                ("c-3", claim(seq, "shepherd", theirs, "desk")),
                ("r-1", reply(seq, "shepherd", "p-alice", "tower", "no")),
                ("r-2", reply(seq, "shepherd", theirs, "desk", "fed")),
            ] {
                host.send("alpha", id, request);
            }

            let failed = hosting(&host).pass(&*host.log, &remote_desk(&host));

            assert_eq!(failed, Vec::<String>::new());
            let name = theirs.strip_prefix("p-").unwrap();
            assert_eq!(
                answers(&host, "alpha"),
                [
                    (
                        2,
                        format!(
                            "refused: {name} keeps alpha, so only their devices read its messages"
                        )
                    ),
                    (0, format!("claimed alpha/{seq} for laptop")),
                    (2, format!("refused: alpha/{seq} was read on laptop")),
                    (
                        2,
                        format!(
                            "refused: {name} keeps alpha, so only their devices reply to its messages"
                        )
                    ),
                    (0, format!("replied to alpha/{seq}")),
                ]
            );
            let (claimed, replied) = (sent_as(&host, "c-2"), sent_as(&host, "r-2"));
            assert_eq!(
                messages(&host),
                [
                    json!({"seq": seq, "from": "dana", "about": null, "text": "feed", "state": "replied", "host": "laptop", "claim": claimed})
                ]
            );
            sent_as(&host, &format!("desktop-shepherd-claimed-{claimed}"));
            sent_as(&host, &format!("desktop-shepherd-replied-{replied}"));
        }
    }

    #[test]
    fn a_host_on_a_remote_authority_takes_no_message_or_withdrawal_as_a_request() {
        let (host, _remote) = on_a_cloud("");
        let seq = cloud_sent(&host, "feed");
        for (id, mut request) in [("phone-1", shepherd_tell("hi")), ("phone-2", withdraw(seq))] {
            request["actor"] = json!({"person": "p-dana", "device": "desk", "role": "owner"});
            host.send("alpha", id, request);
        }

        let failed = hosting(&host).pass(&*host.log, &remote_desk(&host));

        assert_eq!(failed, Vec::<String>::new());
        let why = "refused: alpha's host publishes it to a remote authority, which takes no \
                   message to its shepherd, or withdrawal of one, as a request";
        assert_eq!(answers(&host, "alpha"), [(2, why.into()), (2, why.into())]);
        let states: Vec<Value> = messages(&host).iter().map(|m| m["state"].clone()).collect();
        assert_eq!(states, ["waiting"]);
    }

    #[test]
    fn a_host_that_cant_read_its_authoritys_people_refuses_claims_and_replies_saying_why() {
        let host = Host::new();
        let remote = crate::test_fakes::HangsUp::hosting(host.paths.config_dir());
        published_to_a_cloud(&host, "");
        let seq = cloud_sent(&host, "feed");
        host.send("alpha", "c-1", claim(seq, "shepherd", "p-dana", "laptop"));
        host.send(
            "alpha",
            "r-1",
            reply(seq, "shepherd", "p-dana", "laptop", "ok"),
        );

        let failed = hosting(&host).pass(&*host.log, &remote_desk(&host));

        assert_eq!(failed, Vec::<String>::new());
        for (code, why) in answers(&host, "alpha") {
            let said =
                "refused: who keeps alpha can't be told: read the people of https://127.0.0.1:";
            assert!(code == 2 && why.starts_with(said), "{code} {why}");
        }
        assert_eq!(remote.reads(), 2, "one read each");
        let states: Vec<Value> = messages(&host).iter().map(|m| m["state"].clone()).collect();
        assert_eq!(states, ["waiting"]);
    }

    #[test]
    fn a_claim_during_an_outage_of_the_people_list_goes_by_the_last_one_read() {
        let (host, mut remote) = on_a_cloud("keeper = \"p-bob\"\n");
        crate::keeper::Roster::read(host.paths.config_dir()).unwrap();
        remote.stop();
        let seq = cloud_sent(&host, "feed");
        host.send("alpha", "c-1", claim(seq, "shepherd", "p-dana", "desk"));
        host.send("alpha", "c-2", claim(seq, "shepherd", "p-bob", "laptop"));

        hosting(&host).pass(&*host.log, &remote_desk(&host));

        let codes: Vec<i64> = answers(&host, "alpha").iter().map(|(c, _)| *c).collect();
        assert_eq!(codes, [2, 0]);
    }

    /// A cloud that logs `first`, a write ID and body, just before the first
    /// shepherd's event the host writes, or loses its ack of each kind in `unheard` once,
    /// or turns each kind in `away` away once, logging nothing. Keeps in
    /// `place_read` what the file `place` held at the last snapshot.
    struct Flaky {
        place: Option<PathBuf>,
        place_read: std::sync::Mutex<Option<Vec<u8>>>,
        log: Arc<InProcessLog>,
        first: std::sync::Mutex<Option<(&'static str, Value)>>,
        unheard: std::sync::Mutex<Vec<&'static str>>,
        away: std::sync::Mutex<Vec<(&'static str, LogError)>>,
        tried: std::sync::Mutex<Vec<String>>,
    }

    impl Flaky {
        fn over(host: &Host) -> Flaky {
            Flaky {
                place: None,
                place_read: None.into(),
                log: host.log.clone(),
                first: None.into(),
                unheard: vec![].into(),
                away: vec![].into(),
                tried: vec![].into(),
            }
        }
    }

    impl HerdLog for Flaky {
        fn append(&self, herd: &str, write_id: &str, body: Value) -> Result<Appended, LogError> {
            let kind = body["kind"].as_str().unwrap_or_default().to_string();
            self.tried.lock().unwrap().push(write_id.into());
            let mut away = self.away.lock().unwrap();
            if let Some(at) = away.iter().position(|(k, _)| *k == kind) {
                return Err(away.remove(at).1);
            }
            if kind.starts_with(shepherd_mail::KIND_PREFIX)
                && let Some((id, body)) = self.first.lock().unwrap().take()
            {
                self.log.append(herd, id, body)?;
            }
            let appended = self.log.append(herd, write_id, body)?;
            let mut unheard = self.unheard.lock().unwrap();
            match unheard.iter().position(|k| *k == kind) {
                Some(at) => {
                    unheard.remove(at);
                    Err(LogError::Transport("connection reset".into()))
                }
                None => Ok(appended),
            }
        }

        fn read_after(&self, herd: &str, cursor: u64) -> Result<Vec<Event>, LogError> {
            self.log.read_after(herd, cursor)
        }

        fn snapshot(&self, herd: &str) -> Result<crate::herd_log::Snapshot, LogError> {
            if let Some(place) = &self.place {
                *self.place_read.lock().unwrap() = std::fs::read(place).ok();
            }
            self.log.snapshot(herd)
        }

        fn herds(&self) -> Result<Vec<String>, LogError> {
            self.log.herds()
        }

        fn compact(&self, herd: &str, through: u64) -> Result<(), LogError> {
            self.log.compact(herd, through)
        }
    }

    #[test]
    fn a_claim_or_reply_whose_ack_was_lost_is_sent_again_and_answered_as_granted() {
        for restarted in [false, true] {
            let (host, _remote) = on_a_cloud("");
            let seq = cloud_sent(&host, "feed");
            host.send("alpha", "c-1", claim(seq, "shepherd", "p-dana", "laptop"));
            host.send(
                "alpha",
                "r-1",
                reply(seq, "shepherd", "p-dana", "laptop", "fed"),
            );
            let cloud = Flaky {
                unheard: vec![shepherd_mail::CLAIMED, shepherd_mail::REPLIED].into(),
                ..Flaky::over(&host)
            };
            let mut requests = hosting(&host);
            for _ in 0..2 {
                assert_eq!(requests.pass(&cloud, &remote_desk(&host)).len(), 1);
                if restarted {
                    requests = hosting(&host);
                }
            }

            assert!(requests.pass(&cloud, &remote_desk(&host)).is_empty());

            assert_eq!(
                answers(&host, "alpha"),
                [
                    (0, format!("claimed alpha/{seq} for laptop")),
                    (0, format!("replied to alpha/{seq}")),
                ],
                "restarted: {restarted}"
            );
            let state = host.log.snapshot("alpha").unwrap().state;
            assert_eq!(shepherd_mail::replies(&state).len(), 1);
        }
    }

    #[test]
    fn a_claim_or_reply_turned_away_is_kept_and_sent_again_under_its_id_never_answered_as_failed() {
        for (refusal, restarted) in turned_away()
            .into_iter()
            .flat_map(|e| [(e.clone(), false), (e, true)])
        {
            let (host, _remote) = on_a_cloud("");
            let seq = cloud_sent(&host, "feed");
            host.send("alpha", "c-1", claim(seq, "shepherd", "p-dana", "laptop"));
            host.send(
                "alpha",
                "r-1",
                reply(seq, "shepherd", "p-dana", "laptop", "fed"),
            );
            let cloud = Flaky {
                away: [shepherd_mail::CLAIMED, shepherd_mail::REPLIED]
                    .map(|kind| (kind, refusal.clone()))
                    .to_vec()
                    .into(),
                ..Flaky::over(&host)
            };
            let granted = [
                (0, format!("claimed alpha/{seq} for laptop")),
                (0, format!("replied to alpha/{seq}")),
            ];
            let mut requests = hosting(&host);
            for answered in 0..2 {
                let failed = requests.pass(&cloud, &remote_desk(&host));
                assert_eq!(failed.len(), 1, "{failed:?}");
                assert!(failed[0].contains(&refusal.to_string()), "{failed:?}");
                assert_eq!(answers(&host, "alpha"), granted[..answered]);
                if restarted {
                    requests = hosting(&host);
                }
            }

            assert!(requests.pass(&cloud, &remote_desk(&host)).is_empty());

            assert_eq!(answers(&host, "alpha"), granted, "restarted: {restarted}");
            let (claim, reply) = (sent_as(&host, "c-1"), sent_as(&host, "r-1"));
            let claimed = format!("desktop-shepherd-claimed-{claim}");
            let replied = format!("desktop-shepherd-replied-{reply}");
            assert_eq!(
                *cloud.tried.lock().unwrap(),
                [
                    claimed.clone(),
                    claimed,
                    format!("desktop-done-{claim}"),
                    replied.clone(),
                    replied,
                    format!("desktop-done-{reply}"),
                ]
            );
        }
    }

    #[test]
    fn a_claim_that_lost_to_a_withdrawal_or_a_new_publisher_is_refused() {
        let withdrawn = |seq: u64| json!({"kind": shepherd_mail::WITHDRAWN, "message": seq, "at": "2026-12-21T10:01:00Z"});
        // `alpha`'s definition is its first event.
        let seq = 2;
        let taken_over = json!({"kind": "herd.defined", "definition": "", "prompts": {}});
        for (first, why, state) in [
            (
                ("tower-adopt-1", taken_over),
                "alpha's log counts another machine as its host, so not this one's claim or reply"
                    .to_string(),
                "waiting",
            ),
            (
                ("authority:shepherd-withdrawn-1", withdrawn(seq)),
                format!("alpha/{seq} was withdrawn"),
                "withdrawn",
            ),
        ] {
            let (host, _remote) = on_a_cloud("");
            assert_eq!(cloud_sent(&host, "feed"), seq);
            host.send("alpha", "c-1", claim(seq, "shepherd", "p-dana", "laptop"));
            let cloud = Flaky {
                first: Some(first).into(),
                ..Flaky::over(&host)
            };

            let failed = hosting(&host).pass(&cloud, &remote_desk(&host));

            assert_eq!(failed, Vec::<String>::new());
            assert_eq!(answers(&host, "alpha"), [(2, format!("refused: {why}"))]);
            assert_eq!(messages(&host)[0]["state"], state);
        }
    }

    /// `inner`, calling `listed` once its herds were listed.
    struct ListedLog<'a>(&'a dyn HerdLog, &'a (dyn Fn() + Sync));

    impl HerdLog for ListedLog<'_> {
        fn append(&self, herd: &str, write_id: &str, body: Value) -> Result<Appended, LogError> {
            self.0.append(herd, write_id, body)
        }
        fn read_after(&self, herd: &str, cursor: u64) -> Result<Vec<Event>, LogError> {
            self.0.read_after(herd, cursor)
        }
        fn snapshot(&self, herd: &str) -> Result<crate::herd_log::Snapshot, LogError> {
            self.0.snapshot(herd)
        }
        fn herds(&self) -> Result<Vec<String>, LogError> {
            let herds = self.0.herds();
            (self.1)();
            herds
        }
        fn compact(&self, herd: &str, through: u64) -> Result<(), LogError> {
            self.0.compact(herd, through)
        }
    }

    #[test]
    fn a_pass_begun_before_a_command_shared_a_herd_leaves_the_place_the_command_kept() {
        let publisher = |host: &Host| sharing_requests(host, &sharing(host, "beta = true"));
        let members = |host: &Host| {
            let shares = sharing(host, "beta = true");
            let laptop = Writer::Device("laptop".into());
            let places = Some(host.dir.path().join("places"));
            let mut requests = Requests::addressed(laptop, places);
            let dirs = (&shares.state, &shares.config_dir);
            requests.follow(crate::joined::Place::of(dirs.0, dirs.1, Some(&shares.key)));
            requests
        };
        type Runner<'a> = &'a dyn Fn(&Host) -> Requests;
        for (job, runner) in [("publisher", &publisher as Runner), ("members", &members)] {
            let host = Host::new();
            published(&host, "alpha", "laptop-adopt-1");
            published(&host, "beta", "laptop-adopt-1");
            let mut requests = runner(&host);
            let places = host.dir.path().join("places");
            let shared = std::sync::atomic::AtomicBool::new(false);
            let share = || {
                if !shared.swap(true, Ordering::SeqCst) {
                    start_from_now(&places, &*host.log, "alpha", Share::Whole).unwrap();
                    sharing(&host, "alpha = true\nbeta = true");
                }
            };

            requests.pass(&ListedLog(&*host.log, &share), &host.desk());
            host.send("alpha", "phone-1", pause_request());
            let shares = sharing(&host, "alpha = true\nbeta = true");
            host.pass(&mut sharing_requests(&host, &shares));

            assert_eq!(host.dones("alpha").len(), 1, "{job}");
        }
    }

    #[test]
    fn a_members_host_cant_tell_a_private_member_from_one_nobody_has() {
        let host = Host::new();
        let shares = sharing(&host, "beta = true");
        published(&host, "beta", "laptop-adopt-1");
        let mut requests = sharing_requests(&host, &shares);
        host.pass(&mut requests);
        let actor = json!({"person": "p-olive", "device": "tower", "role": "owner"});
        let entry = json!({"at": "2026-12-19T00:00:00Z", "kind": "note", "text": "hi"});
        // lh-1 is the private alpha's.
        let asked = |member: &str| {
            [
                json!({"verb": "mailbox_append", "index": 0, "entry": entry}),
                json!({"verb": "mark_set", "mark": "seen", "text": "1"}),
                json!({"verb": "mark_removed", "mark": "seen"}),
                json!({"verb": "handoff_written", "written_at": "2026-12-19T00:00:00Z"}),
                json!({"verb": "handoff_set_aside"}),
                json!({"verb": "pane_state", "state": "idle"}),
                json!({"verb": "member_removed"}),
            ]
            .map(|mut body| {
                body["kind"] = json!("request");
                body["member"] = json!(member);
                body["actor"] = actor.clone();
                body
            })
        };
        let mut told = vec![];
        for member in ["lh-1", "lh-9"] {
            let before = host.dones("beta").len();
            for (n, body) in asked(member).into_iter().enumerate() {
                host.send("beta", &format!("tower-{member}-{n}"), body);
            }
            let failed = requests.pass(&*host.log, &remote_desk(&host));
            assert!(failed.is_empty(), "{failed:?}");
            let answers = host.dones("beta").split_off(before);
            assert_eq!(answers.len(), 7);
            let said = |(_, body): (String, Value)| {
                let message = body["message"]
                    .as_str()
                    .unwrap()
                    .replace(member, "<member>");
                (body["verb"].clone(), body["code"].clone(), message)
            };
            told.push(answers.into_iter().map(said).collect::<Vec<_>>());
        }

        assert_eq!(told[0], told[1]);
        let refused = "refused: <member> isn't a member of herd beta";
        assert_eq!(told[0][0].2, refused);
        let entries = host.desk().authority.ledger().entries().unwrap();
        assert!(entries.contains_key("lh-1"));
    }
}
