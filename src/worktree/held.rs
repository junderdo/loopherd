//! A held clone's removal message, built without asking Windows, so its
//! wording is tested on every OS.

/// Windows' `ERROR_SHARING_VIOLATION` and `ERROR_LOCK_VIOLATION`.
const SHARING_VIOLATIONS: [i32; 2] = [32, 33];

/// The message for a clone still held after `tries` tries, by `names`.
pub(super) fn named_holders(e: &std::io::Error, names: &[String], tries: usize) -> String {
    let names = names.join(", ");
    if is_sharing_violation(e) {
        format!("still in use after {tries} tries ({e}): {names}")
    } else {
        format!("{names}; Windows said {e} after {tries} tries")
    }
}

pub(super) fn is_sharing_violation(e: &std::io::Error) -> bool {
    e.raw_os_error()
        .is_some_and(|code| SHARING_VIOLATIONS.contains(&code))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names() -> Vec<String> {
        vec![
            "Code.exe (pid 41) holds a file in it".to_string(),
            "pwsh.exe (pid 7) works inside it".to_string(),
        ]
    }

    #[test]
    fn a_denied_move_names_what_holds_it_before_the_os_error() {
        let denied = std::io::Error::from_raw_os_error(5);

        let message = named_holders(&denied, &names(), 6);

        assert_eq!(
            message,
            format!(
                "Code.exe (pid 41) holds a file in it, pwsh.exe (pid 7) works inside it; \
                 Windows said {denied} after 6 tries"
            )
        );
    }

    #[test]
    fn a_sharing_violation_says_it_is_still_in_use_before_naming_what_holds_it() {
        let sharing = std::io::Error::from_raw_os_error(32);

        let message = named_holders(&sharing, &names(), 6);

        assert_eq!(
            message,
            format!(
                "still in use after 6 tries ({sharing}): Code.exe (pid 41) holds a file in \
                 it, pwsh.exe (pid 7) works inside it"
            )
        );
    }
}
