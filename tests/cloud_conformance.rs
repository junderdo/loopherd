//! Every `herd_log::conformance` check the socket can carry, run through the
//! client against the authority at `LOOPHERD_CLOUD_URL` as the device whose
//! token is `LOOPHERD_CLOUD_TOKEN`, each check on herd names of its own.
//! Skipped unless both are set:
//! `LOOPHERD_CLOUD_URL=https://<host>:<port> LOOPHERD_CLOUD_TOKEN=<token> cargo test --test cloud_conformance`.
//! The checks outside `herd_log_conformance!` also need `LOOPHERD_CLOUD_DEVICE`,
//! the name of that device, which must be an owner's, and all but the one on a
//! request to a herd with no log need `LOOPHERD_CLOUD_OPERATOR_TOKEN`, an
//! operator's device's token; they fail without them rather than leave such an
//! authority uncaught.
//!
//! The authority's certificate must chain to a root this machine trusts, and
//! its herds must fold as the suite's fold does, collecting every body in
//! order. Compaction isn't on the socket, so the compaction checks run only
//! where a test compacts the served log itself (`src/serve/tests.rs`).
//!
//! `cargo test` and CI set neither variable, so there this file only skips.
//! `on_one_shared_authority` in `src/serve/tests.rs` stands in for LH-1117's
//! third criterion, a green run against an in-process `serve` with the suite's
//! fold. It runs the same checks through the same client on fresh herd names,
//! but for the race, which runs there on a served log of its own. It leaves
//! this file's own glue unrun:
//! - reading the two variables, and the refusals of one set alone and of a URL
//!   that isn't `https://`;
//! - `Address::of_url`, as it connects to the served socket's address;
//! - `Certificate::Public`, as it pins the served certificate.
//!
//! `tests/authority.rs` runs the last two through the binary, joining an
//! authority by its URL and a trusted root, but not under the suite.

mod no_herdr;

// The binary crate has no library target, so the log, its suite and the client are included whole.
#[allow(dead_code)]
#[path = "../src/herd_log.rs"]
mod herd_log;

#[allow(dead_code)]
#[path = "../src/serve/client.rs"]
mod client;
#[path = "../src/serve/tls.rs"]
mod tls;
#[path = "../src/serve/turned_away.rs"]
mod turned_away;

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
    fresh_herds(Box::new(cloud_as(&url, token)))
}

fn cloud_as(url: &str, token: String) -> RemoteLog {
    assert!(
        url.starts_with("https://"),
        "LOOPHERD_CLOUD_URL {url:?} isn't https://"
    );
    let address = Address::of_url(url).unwrap();
    RemoteLog::new(address, Certificate::Public, token).unwrap()
}

herd_log::herd_log_conformance!(wire: |_fold| cloud_log(), if cloud_is_set());

/// A variable the checks of an owner's device against an operator's need besides [`cloud`]'s.
fn also(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| {
        panic!(
            "set {name} too: this check needs the name of LOOPHERD_CLOUD_TOKEN's device, \
             an owner's, in LOOPHERD_CLOUD_DEVICE and the token of an operator's device in \
             LOOPHERD_CLOUD_OPERATOR_TOKEN"
        )
    })
}

#[test]
fn the_people_are_listed_alike_to_an_owner_and_an_operator() {
    if !cloud_is_set() {
        return;
    }
    let (url, token) = cloud().unwrap();
    let owner = cloud_as(&url, token);
    let operator = cloud_as(&url, also("LOOPHERD_CLOUD_OPERATOR_TOKEN"));
    herd_log::conformance::the_people_are_listed_alike_to_an_owner_and_an_operator(
        &owner,
        &also("LOOPHERD_CLOUD_DEVICE"),
        owner.people().unwrap(),
        operator.people().unwrap(),
    );
}

#[test]
fn a_message_to_the_shepherd_is_refused_from_every_device() {
    if !cloud_is_set() {
        return;
    }
    let (url, token) = cloud().unwrap();
    herd_log::conformance::a_message_to_the_shepherd_is_refused_from_every_device(
        &cloud_as(&url, token),
        &also("LOOPHERD_CLOUD_DEVICE"),
        &cloud_as(&url, also("LOOPHERD_CLOUD_OPERATOR_TOKEN")),
    );
}

#[test]
fn what_a_shepherd_does_is_taken_from_the_herds_publisher_alone() {
    if !cloud_is_set() {
        return;
    }
    let (url, token) = cloud().unwrap();
    herd_log::conformance::what_a_shepherd_does_is_taken_from_the_herds_publisher_alone(
        &cloud_as(&url, token),
        &also("LOOPHERD_CLOUD_DEVICE"),
        &cloud_as(&url, also("LOOPHERD_CLOUD_OPERATOR_TOKEN")),
    );
}

#[test]
fn an_id_naming_a_publisher_is_refused_but_for_its_devices_own_state() {
    if !cloud_is_set() {
        return;
    }
    let (url, token) = cloud().unwrap();
    herd_log::conformance::an_id_naming_a_publisher_is_refused_but_for_its_devices_own_state(
        &cloud_as(&url, token),
        &also("LOOPHERD_CLOUD_DEVICE"),
        &cloud_as(&url, also("LOOPHERD_CLOUD_OPERATOR_TOKEN")),
    );
}

#[test]
fn an_answer_is_stamped_as_its_holders_and_refused_from_an_operator() {
    if !cloud_is_set() {
        return;
    }
    let (url, token) = cloud().unwrap();
    herd_log::conformance::an_answer_is_stamped_as_its_holders_and_refused_from_an_operator(
        &cloud_as(&url, token),
        &also("LOOPHERD_CLOUD_DEVICE"),
        &cloud_as(&url, also("LOOPHERD_CLOUD_OPERATOR_TOKEN")),
    );
}

#[test]
fn a_request_to_a_herd_with_no_log_is_refused_and_creates_none() {
    if !cloud_is_set() {
        return;
    }
    let (url, token) = cloud().unwrap();
    herd_log::conformance::a_request_to_a_herd_with_no_log_is_refused_and_creates_none(
        &cloud_as(&url, token),
        &also("LOOPHERD_CLOUD_DEVICE"),
    );
}
