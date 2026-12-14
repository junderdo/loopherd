//! Claude Code sessions moved to the background, which `claude --resume` with
//! any other args refuses to start while they run.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use serde::Deserialize;

/// How long `claude agents` gets before revive goes on without its answer.
const LIST_TIMEOUT: Duration = Duration::from_secs(5);

/// The short id of the running background session that holds `session`, if
/// `claude agents --json` lists one within [`LIST_TIMEOUT`].
pub fn backgrounded(session: &str) -> Option<String> {
    let claude = claude(crate::on_path("claude"), std::env::var_os("HOME"));
    held_by(
        Command::new(claude).args(["agents", "--json"]),
        LIST_TIMEOUT,
        session,
    )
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
    let out = crate::shell::run_within(listing, timeout).ok()??;
    out.status
        .success()
        .then(|| holder(&out.stdout, session))
        .flatten()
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
    fn a_listing_that_wont_parse_names_nothing() {
        assert_eq!(holder(b"claude: not json", "abc"), None);
    }
}
