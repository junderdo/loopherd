//! The host loop: runs the requests sent to this machine's herds and
//! publishes its state files and herdr panes to their logs, as one writer (D328).

mod mirror;
pub mod outbox;
pub mod requests;

use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::herd_log::HerdLog;
use crate::tui::watcher::Watch;
use mirror::Mirror;
use requests::{Desk, Requests, Writer};

/// How often the publisher reads the state files, which nothing announces a change to.
const MIRROR_POLL: Duration = Duration::from_secs(1);

pub struct HostLoop<'a> {
    /// The authority whose herd logs this host answers and publishes to.
    pub log: &'a dyn HerdLog,
    /// Who this host answers and publishes as.
    pub label: Writer,
    /// This machine's stores, herdr and credentials: requests run with them, and the publisher reads them.
    pub desk: Desk<'a>,
    /// herdr's pushes; the publisher asks herdr for pane states only after one.
    pub watch: Watch,
    /// Where the runner keeps each herd's place between runs; `None` rereads every log from its start.
    pub places: Option<PathBuf>,
    pub request_poll: Duration,
}

impl HostLoop<'_> {
    /// Runs requests and publishes until `stop` is set. The two run apart,
    /// so a long `feed` never holds up the panes; a request running when the
    /// stop comes finishes and is answered first.
    pub fn run(&self, stop: Arc<AtomicBool>) {
        let mut requests =
            Requests::new(self.label.clone(), self.places.clone()).stopping(stop.clone());
        let (log, desk, poll) = (self.log, &self.desk, self.request_poll);
        let mirror = Mirror::new(&desk.authority, log, &desk.paths.home, self.label.clone());
        std::thread::scope(|scope| {
            let runner = scope.spawn(|| {
                while !stop.load(Ordering::SeqCst) {
                    for failure in requests.pass(log, desk) {
                        eprintln!("loopherd: {failure}");
                    }
                    std::thread::sleep(poll);
                }
            });
            let published = catch_unwind(AssertUnwindSafe(|| {
                mirror::run(&mirror, desk.herdr, &self.watch, MIRROR_POLL, &stop)
            }));
            // A publisher that panicked stops the runner too, once its request is answered.
            stop.store(true, Ordering::SeqCst);
            // A runner that panicked has said so on stderr; stopping goes on as usual.
            let _ = runner.join();
            if let Err(panic) = published {
                resume_unwind(panic);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use serde_json::{Value, json};

    use super::*;
    use crate::authority::{Authority, EmbeddedAuthority};
    use crate::herd::Paths;
    use crate::herd_log::InProcessLog;
    use crate::herdr::fake::{FakeHerdr, FakeSubscriber};
    use crate::ledger::Process;
    use crate::process::Procs;
    use crate::subagent_view::screens::MAIN_VIEW;
    use requests::People;

    const PANE: &str = "w9:p9";
    const NO_PRS: crate::github::fake::FakePrs =
        crate::github::fake::FakePrs(Ok(crate::github::PrLookup::None));

    fn me() -> Process {
        let pid = std::process::id();
        let start = crate::process::ProcFs.start(pid).unwrap();
        Process { pid, start }
    }

    fn answer(log: &InProcessLog, herd: &str) -> Option<(String, Value)> {
        let events = log.read_after(herd, 0).ok()?;
        let done = events
            .into_iter()
            .find(|e| e.body["kind"] == "request.done")?;
        Some((done.write_id, done.body))
    }

    #[test]
    fn the_loop_answers_a_tell_in_the_in_process_log_and_publishes_the_herd() {
        let dir = tempfile::tempdir().unwrap();
        let mut authority = EmbeddedAuthority::at(dir.path());
        authority
            .herds()
            .create("alpha", "repo = \"/src/app\"\n", &[])
            .unwrap();
        let record = serde_json::from_value(json!({
            "name": "lh-1", "pane_id": PANE, "session_id": null, "repo": "/r",
            "worktree": null, "workspace": "w9", "prompt": null, "prompt_sent": true,
            "created": "2026-12-17T00:00:00Z", "herd": "alpha",
        }))
        .unwrap();
        authority.ledger_mut().record(record).unwrap();
        let herdr = FakeHerdr::new(&[("w9", "desk")]).with_agent("lh-1");
        herdr.set_screen(PANE, MAIN_VIEW);
        let paths = Paths::under(dir.path());
        let log = InProcessLog::new(crate::herd_state::fold);
        let tell = json!({"kind": "request", "verb": "tell", "member": "lh-1", "text": "rebase"});
        log.append("alpha", "laptop-1", tell).unwrap();
        let host = HostLoop {
            log: &log,
            label: Writer::Authority,
            desk: Desk {
                authority,
                paths: &paths,
                herdr: &herdr,
                procs: &crate::process::ProcFs,
                process: me(),
                claude_dir: None,
                live: |session| session.to_string(),
                spawn_waiter: |_, _| Ok(()),
                prs: &NO_PRS,
                lfs: &crate::lfs_lock::GitLfs,
                people: People::Local,
            },
            watch: crate::tui::watcher::watch(FakeSubscriber::default()),
            places: None,
            request_poll: Duration::from_millis(10),
        };

        let stop = Arc::new(AtomicBool::new(false));
        let answered = std::thread::scope(|scope| {
            let waiting = scope.spawn(|| {
                let deadline = Instant::now() + Duration::from_secs(20);
                let answered = loop {
                    let published = log.snapshot("alpha").ok();
                    let published =
                        published.is_some_and(|s| s.state["ledger"]["lh-1"].is_object());
                    match answer(&log, "alpha") {
                        Some(done) if published => break Some(done),
                        _ if Instant::now() > deadline => break None,
                        _ => std::thread::sleep(Duration::from_millis(10)),
                    }
                };
                stop.store(true, Ordering::SeqCst);
                answered
            });
            host.run(stop.clone());
            waiting.join().unwrap()
        });

        let (write_id, body) = answered.expect("the tell is answered and the herd published");
        assert_eq!(write_id, "authority:done-1");
        assert_eq!(body["code"], 0);
        assert_eq!(body["message"], "told lh-1; it's working");
        assert_eq!(
            herdr.prompts(),
            [("lh-1".to_string(), "rebase".to_string())]
        );
    }
}
