//! The line that sets one part of a command's output off from the last.

use std::ffi::OsString;

/// How wide a divider is, in characters, when its title leaves room.
const WIDTH: usize = 53;

/// `── <title> ──…`, or `---- <title> ----` where `var` names a locale that
/// isn't UTF-8 or a dumb terminal.
pub fn divider(title: &str, var: impl Fn(&str) -> Option<OsString>) -> String {
    divider_in(title, draws_lines(var))
}

/// A divider for a caller that already knows whether `lines` can be drawn.
pub fn divider_in(title: &str, lines: bool) -> String {
    if !lines {
        return format!("---- {title} ----");
    }
    let start = format!("── {title} ");
    let rest = WIDTH.saturating_sub(start.chars().count()).max(2);
    start + &"─".repeat(rest)
}

/// Whether the locale is UTF-8 and the terminal not a dumb one.
pub fn draws_lines(var: impl Fn(&str) -> Option<OsString>) -> bool {
    let set = |name: &str| var(name).filter(|v| !v.is_empty());
    if set("TERM").is_some_and(|term| term == "dumb") {
        return false;
    }
    let locale = ["LC_ALL", "LC_CTYPE", "LANG"].into_iter().find_map(set);
    match locale {
        Some(locale) => {
            let locale = locale.to_string_lossy().to_ascii_lowercase();
            locale.contains("utf-8") || locale.contains("utf8")
        }
        // Windows names its code page elsewhere, and its console takes UTF-8.
        None => cfg!(windows),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn in_env(vars: &[(&str, &str)]) -> String {
        divider("2 changes need a hand", |name| {
            let found = vars.iter().find(|(n, _)| *n == name);
            found.map(|(_, value)| value.into())
        })
    }

    #[test]
    fn a_divider_is_drawn_only_in_a_utf_8_locale_on_a_terminal_that_isnt_dumb() {
        let drawn = "── 2 changes need a hand ────────────────────────────";
        let plain = "---- 2 changes need a hand ----";
        for (vars, want) in [
            (&[("LANG", "en_US.UTF-8"), ("TERM", "xterm")][..], drawn),
            (&[("LC_ALL", ""), ("LC_CTYPE", "C.utf8")], drawn),
            (&[("LC_ALL", "C"), ("LANG", "en_US.UTF-8")], plain),
            (&[("LANG", "en_US.UTF-8"), ("TERM", "dumb")], plain),
            (&[("LANG", "en_US.ISO-8859-1")], plain),
        ] {
            assert_eq!(in_env(vars), want, "{vars:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn with_no_locale_set_a_divider_is_plain() {
        assert_eq!(in_env(&[]), "---- 2 changes need a hand ----");
    }
}
