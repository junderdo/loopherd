//! Claude Code sessions moved to the background, which `claude --resume` with
//! any other args refuses to start while they run.

use std::process::Command;

use serde::Deserialize;

/// The short id of the running background session that holds `session`, if
/// `claude agents --json` lists one.
pub fn backgrounded(session: &str) -> Option<String> {
    let out = Command::new("claude")
        .args(["agents", "--json"])
        .output()
        .ok()?;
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
