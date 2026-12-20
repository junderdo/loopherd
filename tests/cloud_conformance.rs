//! Every `herd_log::conformance` check the socket can carry, run through the
//! client against the authority at `LOOPHERD_CLOUD_URL` as the device whose
//! token is `LOOPHERD_CLOUD_TOKEN`, each check on herd names of its own.
//! Skipped unless both are set:
//! `LOOPHERD_CLOUD_URL=https://<host>:<port> LOOPHERD_CLOUD_TOKEN=<token> cargo test --test cloud_conformance`.
//!
//! The authority's certificate must chain to a root this machine trusts, and
//! its herds must fold as the suite's fold does, collecting every body in
//! order. Compaction isn't on the socket, so the compaction checks run only
//! where a test compacts the served log itself (`src/serve/tests.rs`).

// The binary crate has no library target, so the log, its suite and the client are included whole.
#[allow(dead_code)]
#[path = "../src/herd_log.rs"]
mod herd_log;

#[allow(dead_code)]
#[path = "../src/serve/client.rs"]
mod client;
#[path = "../src/serve/tls.rs"]
mod tls;

use client::{Address, Certificate, RemoteLog};
use herd_log::HerdLog;
use herd_log::conformance::fresh_herds;

/// The authority's URL and token, when both are set; one set alone is a mistake, not a skip.
fn cloud() -> Option<(String, String)> {
    let url = std::env::var("LOOPHERD_CLOUD_URL").ok();
    let token = std::env::var("LOOPHERD_CLOUD_TOKEN").ok();
    match (url, token) {
        (Some(url), Some(token)) => Some((url, token)),
        (None, None) => None,
        _ => panic!("set both LOOPHERD_CLOUD_URL and LOOPHERD_CLOUD_TOKEN, or neither"),
    }
}

fn cloud_is_set() -> bool {
    let set = cloud().is_some();
    if !set {
        eprintln!(
            "skipped: set LOOPHERD_CLOUD_URL and LOOPHERD_CLOUD_TOKEN to run against an authority"
        );
    }
    set
}

fn cloud_log() -> Box<dyn HerdLog> {
    let (url, token) = cloud().unwrap();
    assert!(
        url.starts_with("https://"),
        "LOOPHERD_CLOUD_URL {url:?} isn't https://"
    );
    let address = Address::of_url(&url).unwrap();
    fresh_herds(Box::new(
        RemoteLog::new(address, Certificate::Public, token).unwrap(),
    ))
}

herd_log::herd_log_conformance!(wire: |_fold| cloud_log(), if cloud_is_set());
