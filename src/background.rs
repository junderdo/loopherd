//! Claude Code sessions moved to the background, which `claude --resume` with
//! any other args refuses to start while they run.

use std::cell::OnceCell;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde::Deserialize;

/// How long `claude agents` gets before revive, restart, or the Stop and
/// SessionStart hooks (10s each) go on without its answer.
pub const LIST_TIMEOUT: Duration = Duration::from_secs(5);

/// The subagent hook's listing budget: the hook itself gets 5s (D403).
pub const SUBAGENT_LIST_TIMEOUT: Duration = Duration::from_secs(3);

/// The short id of the running background session that holds `session`, if
/// `claude agents --json`, run from `repo`, lists one within [`LIST_TIMEOUT`].
pub fn backgrounded(session: &str, repo: &Path) -> Option<String> {
    held_by(&mut claude_agents(repo), LIST_TIMEOUT, session)
}

/// Those of `sessions` that run in the background, from one listing run from
/// `repo` within [`LIST_TIMEOUT`]; none when it can't tell.
pub fn all_backgrounded(sessions: &BTreeSet<String>, repo: &Path) -> BTreeSet<String> {
    let listing = Listing::within(LIST_TIMEOUT);
    let held = |s: &&String| listing.backgrounded(s, repo).is_some();
    sessions.iter().filter(held).cloned().collect()
}

/// Runs `claude agents --json` from a repo.
type List<'a> = Box<dyn Fn(&Path) -> Option<Vec<u8>> + 'a>;

/// `claude agents --json`, run at most once however many sessions are asked
/// about, so a hook that checks two moves still spends one budget on it.
pub struct Listing<'a> {
    list: List<'a>,
    listed: OnceCell<Option<Vec<u8>>>,
}

impl<'a> Listing<'a> {
    /// The listing `claude agents --json` gives within `timeout`.
    pub fn within(timeout: Duration) -> Listing<'static> {
        Listing::new(move |repo| listed_by(&mut claude_agents(repo), timeout))
    }

    fn new(list: impl Fn(&Path) -> Option<Vec<u8>> + 'a) -> Listing<'a> {
        Listing {
            list: Box::new(list),
            listed: OnceCell::new(),
        }
    }

    /// [`backgrounded`], from the one listing, run from the first `repo` asked with.
    pub fn backgrounded(&self, session: &str, repo: &Path) -> Option<String> {
        let listed = self.listed.get_or_init(|| (self.list)(repo));
        holder(listed.as_deref()?, session)
    }
}

fn claude_agents(repo: &Path) -> Command {
    let mut command = Command::new(claude(crate::on_path("claude"), std::env::var_os("HOME")));
    command
        .args(["agents", "--json"])
        .current_dir(crate::dirs::repo_or_lasting(repo, crate::dirs::env));
    command
}

/// The `claude` on PATH, else the native install's: herdr's server, which
/// runs the startup revive, may not have `~/.local/bin` on its PATH.
fn claude(on_path: Option<PathBuf>, home: Option<OsString>) -> PathBuf {
    on_path
        .or_else(|| {
            home.map(PathBuf::from)
                // A relative HOME would resolve against revive's working directory.
                .filter(|home| home.is_absolute())
                .map(|home| home.join(".local/bin/claude"))
        })
        .unwrap_or_else(|| "claude".into())
}

/// What `listing` names as holding `session`; nothing when it fails or
/// outlives `timeout`, so a stalled listing can't hold revive up.
fn held_by(listing: &mut Command, timeout: Duration, session: &str) -> Option<String> {
    holder(&listed_by(listing, timeout)?, session)
}

fn listed_by(listing: &mut Command, timeout: Duration) -> Option<Vec<u8>> {
    let out = crate::shell::run_within(listing, timeout).ok()??;
    out.status.success().then_some(out.stdout)
}

fn holder(listing: &[u8], session: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct Entry {
        kind: String,
        id: Option<String>,
        #[serde(rename = "sessionId")]
        session_id: Option<String>,
    }
    let entries: Vec<Entry> = serde_json::from_slice(listing).ok()?;
    entries
        .into_iter()
        .find(|e| e.kind == "background" && e.session_id.as_deref() == Some(session))
        .map(|e| e.id.unwrap_or_else(|| session.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LISTING: &str = r#"[
        {"pid": 1, "id": "9dcf060f", "kind": "background", "sessionId": "9dcf060f-e522", "status": "busy", "state": "blocked"},
        {"pid": 2, "kind": "interactive", "sessionId": "f5a85a71-fe24", "status": "idle"}
    ]"#;

    #[test]
    #[cfg(unix)]
    fn claude_off_path_is_run_from_the_native_install_dir() {
        assert_eq!(
            claude(None, Some("/home/u".into())),
            PathBuf::from("/home/u/.local/bin/claude")
        );
    }

    #[test]
    fn claude_off_path_without_an_absolute_home_is_left_to_path_lookup() {
        for home in [None, Some(""), Some("home/u")] {
            assert_eq!(
                claude(None, home.map(OsString::from)),
                PathBuf::from("claude"),
                "{home:?}"
            );
        }
    }

    #[test]
    fn claude_on_path_is_run_from_there() {
        assert_eq!(
            claude(Some("/opt/bin/claude".into()), Some("/home/u".into())),
            PathBuf::from("/opt/bin/claude")
        );
    }

    #[test]
    fn a_listing_still_running_at_its_deadline_names_nothing() {
        let started = std::time::Instant::now();

        let held = held_by(
            Command::new("sh").args(["-c", "sleep 30"]),
            Duration::from_secs(1),
            "9dcf060f-e522",
        );

        assert_eq!(held, None);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    #[cfg(unix)]
    fn a_listing_that_answers_in_time_is_read() {
        let held = held_by(
            Command::new("printf").arg(LISTING),
            Duration::from_secs(5),
            "9dcf060f-e522",
        );

        assert_eq!(held.as_deref(), Some("9dcf060f"));
    }

    #[test]
    fn a_background_session_is_named_by_its_short_id() {
        assert_eq!(
            holder(LISTING.as_bytes(), "9dcf060f-e522").as_deref(),
            Some("9dcf060f")
        );
    }

    #[test]
    fn an_interactive_or_unlisted_session_is_not_backgrounded() {
        assert_eq!(holder(LISTING.as_bytes(), "f5a85a71-fe24"), None);
        assert_eq!(holder(LISTING.as_bytes(), "absent"), None);
    }

    #[test]
    fn a_background_session_without_a_short_id_is_named_by_its_session() {
        let listing = r#"[{"kind": "background", "sessionId": "abc"}]"#;
        assert_eq!(holder(listing.as_bytes(), "abc").as_deref(), Some("abc"));
    }

    #[test]
    fn a_listing_is_run_once_for_every_session_asked_about() {
        let runs = std::cell::Cell::new(0);
        let listing = Listing::new(|_| {
            runs.set(runs.get() + 1);
            Some(LISTING.as_bytes().to_vec())
        });

        assert_eq!(listing.backgrounded("absent", Path::new("/r")), None);
        assert_eq!(
            listing
                .backgrounded("9dcf060f-e522", Path::new("/r"))
                .as_deref(),
            Some("9dcf060f")
        );
        assert_eq!(runs.get(), 1);
    }

    #[test]
    fn claude_agents_runs_from_the_repo_or_a_lasting_dir_without_one() {
        let repo = tempfile::tempdir().unwrap();
        let lasting = crate::dirs::lasting(crate::dirs::env);

        let dir_for = |repo: &Path| claude_agents(repo).get_current_dir().map(Path::to_path_buf);

        assert_eq!(dir_for(repo.path()).as_deref(), Some(repo.path()));
        assert_eq!(dir_for(Path::new("/no/such/repo")), Some(lasting));
    }

    #[test]
    fn a_failed_listing_is_not_run_again() {
        let runs = std::cell::Cell::new(0);
        let listing = Listing::new(|_| {
            runs.set(runs.get() + 1);
            None
        });

        assert_eq!(listing.backgrounded("9dcf060f-e522", Path::new("/r")), None);
        assert_eq!(listing.backgrounded("9dcf060f-e522", Path::new("/r")), None);
        assert_eq!(runs.get(), 1);
    }

    #[test]
    fn a_listing_that_wont_parse_names_nothing() {
        assert_eq!(holder(b"claude: not json", "abc"), None);
    }
}
