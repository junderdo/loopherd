//! Which live herdr agent is a ledger entry's, by retire `--close`'s rules:
//! its name first, then its recorded pane running its own Claude session, a
//! session Claude continued counting as the one it continued in.

use crate::herdr::{Agent, Herdr};
use crate::ledger::AgentRecord;

/// Gives each agent under a name or in a pane `records` holds the session
/// Claude continued its own in, unless an entry already records its own.
/// Strays keep theirs unread, since following a session reads its transcript.
pub fn follow_continued<'a>(
    herdr: &dyn Herdr,
    agents: &mut [Agent],
    records: impl IntoIterator<Item = &'a AgentRecord>,
) {
    let records: Vec<&AgentRecord> = records.into_iter().collect();
    for agent in agents {
        let Some(session) = &agent.session_id else {
            continue;
        };
        let held = records
            .iter()
            .any(|r| r.session_id.as_ref() == Some(session));
        let candidate = records
            .iter()
            .any(|r| r.pane_id == agent.pane_id || agent.name.as_deref() == Some(r.name.as_str()));
        if candidate && !held {
            agent.session_id = Some(herdr.live_session(session));
        }
    }
}

/// The entry's live agent, if any.
pub fn live_agent<'a>(record: &AgentRecord, agents: &'a [Agent]) -> Option<&'a Agent> {
    by_name(record, agents)
        .filter(|a| !session_conflict(a, record))
        .or_else(|| {
            agents
                .iter()
                .find(|a| a.pane_id == record.pane_id && same_session(a, record))
        })
}

/// The live agent under an open entry's name in its recorded pane, when it runs
/// a session other than the one the ledger records. A retired entry has none,
/// so the agent stays a stray.
pub fn mismatched_session<'a>(record: &AgentRecord, agents: &'a [Agent]) -> Option<&'a Agent> {
    by_name(record, agents)
        .filter(|a| !record.retired && a.pane_id == record.pane_id && session_conflict(a, record))
}

/// The live agent holding the entry's name, whatever its session.
pub fn by_name<'a>(record: &AgentRecord, agents: &'a [Agent]) -> Option<&'a Agent> {
    agents
        .iter()
        .find(|a| a.name.as_deref() == Some(record.name.as_str()))
}

/// Both sides know their session and they differ.
pub fn session_conflict(agent: &Agent, record: &AgentRecord) -> bool {
    agent.session_id.is_some()
        && record.session_id.is_some()
        && agent.session_id != record.session_id
}

pub fn same_session(agent: &Agent, record: &AgentRecord) -> bool {
    agent.session_id.is_some() && agent.session_id == record.session_id
}
