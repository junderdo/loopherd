//! Publishes each host's connection to the herds with unretired members on
//! it, as `host.state` events (`docs/protocol.md`, "Host states").

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};

use super::socket::Hosts;
use crate::herd_log::HerdLog;

/// How often the logs are read again with no link changed, so a member
/// newly on a host gets that host's state.
const POLL: Duration = Duration::from_secs(1);

/// Publishes until `stop` is set: at once when a link changes, else every [`POLL`].
pub fn run(log: &dyn HerdLog, hosts: &Hosts, started: SystemTime, stop: &AtomicBool) {
    while !stop.load(Ordering::SeqCst) {
        let seen = hosts.changes();
        for failure in publish(log, hosts, started) {
            eprintln!("loopherd: host states: {failure}");
        }
        hosts.wait_for_change(seen, POLL);
    }
}

/// Appends a `host.state` to each herd whose fold differs from a link's
/// state now. A host with no link since `started` is disconnected since then,
/// unless the fold already holds it disconnected since earlier.
fn publish(log: &dyn HerdLog, hosts: &Hosts, started: SystemTime) -> Vec<String> {
    let herds = match log.herds() {
        Ok(herds) => herds,
        Err(e) => return vec![e.to_string()],
    };
    let mut failed = vec![];
    for herd in herds {
        let snapshot = match log.snapshot(&herd) {
            Ok(snapshot) => snapshot,
            Err(e) => {
                failed.push(format!("{herd}: {e}"));
                continue;
            }
        };
        let state = &snapshot.state;
        let mut seq = snapshot.cursor;
        for host in away(state, hosts.label.as_deref()) {
            let link = hosts.link(&host, &herd);
            let (connected, since) = link.unwrap_or((false, started));
            let since = humantime::format_rfc3339_seconds(since).to_string();
            let folded = &state["hosts"][&host];
            if folded["connected"] == connected && (link.is_none() || folded["since"] == since) {
                continue;
            }
            seq += 1;
            let body =
                json!({"kind": "host.state", "host": host, "connected": connected, "since": since});
            if let Err(e) = log.append(&herd, &format!("authority:host-{seq}"), body) {
                failed.push(format!("{herd}: {e}"));
                break;
            }
        }
    }
    failed
}

/// The hosts other than `own` that unretired members of `state`'s ledger name.
fn away(state: &Value, own: Option<&str>) -> BTreeSet<String> {
    let records = state["ledger"].as_object().into_iter().flatten();
    let unretired = records.map(|(_, r)| r).filter(|r| r["retired"] != true);
    let hosts = unretired.filter_map(|r| r["host"].as_str());
    hosts
        .filter(|host| Some(*host) != own)
        .map(str::to_string)
        .collect()
}
