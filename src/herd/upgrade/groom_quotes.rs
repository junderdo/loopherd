//! The `groom-single-quotes` prompt edit: the local groomer's batch-line forms
//! with `<path>` and `<what's missing>` in single quotes, where a shell runs no
//! `$(…)` or backtick a groomer writes there.

use super::prompt::{Placed, PromptEdit};
use crate::init::{LOCAL_GROOM_NEEDS_SPEC, LOCAL_GROOM_QUOTES};
use crate::line_ending::LineEnding;

pub struct GroomQuotes;

/// What init's older forms hold in double quotes; a prompt with none needs no change.
const DOUBLE_QUOTED: [&str; 5] = [
    r#"printf '\n%s\n' "<what's missing>""#,
    r#"edits to <path>" >&2"#,
    r#""Mark <path> ready""#,
    r#""Comment on <path>""#,
    r#""Close <path>""#,
];

const FORMS_START: &str = "Start each command with `cd ";

/// The end of the sentence before the forms, as each older init wrote it, and
/// what now stands before [`LOCAL_GROOM_QUOTES`] there.
const OLD_RULES: [(&str, &str); 3] = [
    ("with nothing unpushed:", "with nothing unpushed. "),
    (
        "Keep each `'<path>'` in its single quotes,\nwriting any `'` in the path as `'\\''`:",
        "",
    ),
    (
        "Keep each `<path>` inside its single quotes,\nwriting any `'` in the path as `'\\''`:",
        "",
    ),
];

fn double_quoted(prompt: &str) -> bool {
    DOUBLE_QUOTED.iter().any(|form| prompt.contains(form))
}

/// The paragraph holding the forms, without its last line break.
fn forms(prompt: &str) -> Option<&str> {
    let rest = &prompt[prompt.find(FORMS_START)?..];
    let len: usize = rest
        .split_inclusive('\n')
        .take_while(|line| !line.trim().is_empty())
        .map(str::len)
        .sum();
    Some(rest[..len].trim_end())
}

/// `forms` with its rule on quotes as init writes it now and each command
/// single-quoted; none when either isn't as an init wrote it.
fn requoted(forms: &str) -> Option<String> {
    let forms = LineEnding::Lf.apply(forms);
    let (before, lead, after) = OLD_RULES.iter().find_map(|(old, lead)| {
        let (before, after) = forms.split_once(old)?;
        Some((before, lead, after))
    })?;
    let (before, after) = (quoted_commands(before)?, quoted_commands(after)?);
    Some(format!("{before}{lead}{LOCAL_GROOM_QUOTES}{after}"))
}

/// `text` with the command on each of its lines that gives one single-quoted.
fn quoted_commands(text: &str) -> Option<String> {
    text.split_inclusive('\n')
        .map(|line| {
            if !line.starts_with(FORMS_START) && !line.starts_with("- ") {
                return Some(line.to_string());
            }
            let (Some(open), Some(close)) = (line.find('`'), line.rfind('`')) else {
                return Some(line.to_string());
            };
            let command = single_quoted(line.get(open + 1..close)?)?;
            Some(format!("{}{command}{}", &line[..=open], &line[close..]))
        })
        .collect()
}

const PATH: &str = "<path>";
const MISSING: &str = "<what's missing>";

/// Whether every placeholder in `prompt`, in a command or not, is in single
/// quotes or alone in a code span, as [`LOCAL_GROOM_QUOTES`] names them. That
/// rule makes any other one unsafe, a form of the user's own included.
fn all_single_quoted(prompt: &str) -> bool {
    prompt.split('`').all(|part| {
        let named = part == PATH || part == MISSING;
        let holds_one = part.contains(PATH) || part.contains(MISSING);
        // A heredoc's body expands whatever quotes it holds.
        named
            || !holds_one
            || (!part.contains("<<") && single_quoted(part).as_deref() == Some(part))
    })
}

/// `command` with each bare or double-quoted word that holds a placeholder in
/// single quotes instead; none when that could change what it does.
fn single_quoted(command: &str) -> Option<String> {
    // Its apostrophe closes no quote: the groomer replaces it.
    const MASKED: &str = "<what\0s missing>";
    let command = command.replace(MISSING, MASKED);
    let holds_one = |text: &str| text.contains(PATH) || text.contains(MASKED);
    let mut out = String::new();
    let mut rest = command.as_str();
    while let Some(c) = rest.chars().next() {
        let starts_word = out.is_empty() || out.ends_with([' ', '(']);
        let taken = match c {
            '\'' => {
                let len = rest[1..].find('\'')?;
                let text = &rest[1..=len];
                // Not a word's own quotes, or a command another shell runs.
                if holds_one(text) && (!starts_word || text.contains(['$', '"'])) {
                    return None;
                }
                len + 2
            }
            '"' => {
                let len = rest[1..].find('"')?;
                let text = &rest[1..=len];
                if text.contains('\\') {
                    return None;
                }
                if holds_one(text) {
                    if text.contains(['$', '`', '\'']) {
                        return None;
                    }
                    out.push_str(&format!("'{text}'"));
                    rest = &rest[len + 2..];
                    continue;
                }
                len + 2
            }
            '\\' => 1 + rest[1..].chars().next()?.len_utf8(),
            '`' => return None,
            '<' if rest.starts_with(MASKED) => return None,
            '<' if rest.starts_with(PATH) => {
                let len = match rest[PATH.len()..].starts_with(".tmp") {
                    true => PATH.len() + ".tmp".len(),
                    false => PATH.len(),
                };
                let (word, after) = rest.split_at(len);
                let ends = after.is_empty() || after.starts_with([' ', ')', ';']);
                if !starts_word || !ends {
                    return None;
                }
                out.push_str(&format!("'{word}'"));
                rest = after;
                continue;
            }
            c => c.len_utf8(),
        };
        out.push_str(&rest[..taken]);
        rest = &rest[taken..];
    }
    Some(out.replace(MASKED, MISSING))
}

impl PromptEdit for GroomQuotes {
    fn replacements(&self, prompt: &str) -> Placed<Vec<(String, String)>> {
        if !double_quoted(prompt) {
            return Placed::Has;
        }
        let Some(old) = forms(prompt) else {
            return Placed::Unplaced { matches: 0 };
        };
        let matches = prompt.matches(old).count();
        if matches != 1 {
            return Placed::Unplaced { matches };
        }
        match requoted(old) {
            Some(new) if all_single_quoted(&prompt.replace(old, &new)) => {
                let new = LineEnding::of(prompt).apply(&new);
                Placed::Edited(vec![(old.to_string(), new)])
            }
            _ => Placed::Unplaced { matches: 0 },
        }
    }

    fn unplaced(&self, matches: usize) -> String {
        match matches {
            0 => "a form or rule on quotes that init didn't write is".into(),
            n => format!("init's batch-line forms appear {n} times"),
        }
    }

    fn place_name(&self) -> String {
        "in place of its rule on quotes and its needs spec form".into()
    }

    fn snippet(&self, _prompt: &str) -> String {
        format!(
            "{LOCAL_GROOM_QUOTES}\n- needs spec: `{LOCAL_GROOM_NEEDS_SPEC}`\n\n\
             Single-quote `<path>` and `<what's missing>` in every other form too, your own \
             included: the `not run:` echo, 'Mark <path> ready' and 'Close <path>'."
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: &str = include_str!("../../../tests/fixtures/upgrade/local-groom-forms-v0.2.2.txt");

    fn prompt(forms: &str) -> String {
        format!("Groom.\n\n{}\n\nNever close one.\n", forms.trim_end())
    }

    #[test]
    fn every_bare_or_double_quoted_path_is_single_quoted_and_the_rest_kept() {
        let Placed::Edited(new) = GroomQuotes.place(&prompt(OLD)) else {
            panic!("not placed");
        };

        let line = |form: &str| new.lines().find(|l| l.starts_with(form)).unwrap();
        assert_eq!(
            line("- mark ready"),
            "- mark ready: `sed -i 's/^Status:.*/& ready-for-agent/' '<path>' \
             && git commit -qm 'Mark <path> ready' -- '<path>'`"
        );
        assert_eq!(
            line("- needs spec"),
            format!("- needs spec: `{LOCAL_GROOM_NEEDS_SPEC}`")
        );
        assert!(
            line("Start each").contains(
                "[ \"$(git branch --show-current)\" = main ] && git pull -q --ff-only origin main"
            ),
            "{new}"
        );
        assert!(new.contains(&format!(
            "with nothing unpushed. {LOCAL_GROOM_QUOTES}\n- mark"
        )));
        assert!(new.ends_with("\n\nNever close one.\n"), "{new}");
        assert_eq!(GroomQuotes.place(&new), Placed::Has);
    }

    #[test]
    fn a_checkout_with_an_apostrophe_and_crlf_lines_are_kept() {
        let checkout = r"'/src/it'\''s'";
        let old = prompt(&OLD.replace("@CHECKOUT@", checkout));

        let Placed::Edited(lf) = GroomQuotes.place(&old) else {
            panic!("not placed");
        };
        let crlf = GroomQuotes.place(&LineEnding::Crlf.apply(&old));

        assert!(lf.contains(&format!("`cd {checkout} && ([")), "{lf}");
        assert_eq!(crlf, Placed::Edited(LineEnding::Crlf.apply(&lf)));
    }

    #[test]
    fn a_command_single_quotes_could_change_is_not_placed() {
        for (was, mine) in [
            ("\"Close <path>\"", "\"Close <path> $(date)\""),
            ("\"Close <path>\"", "\"Close \\\"<path>\\\"\""),
            ("\"Close <path>\"", "\"Close it's <path>\""),
            ("\"Close <path>\"", "\"$(basename \"<path>\")\""),
            ("-- <path>  #", "-- ./<path>  #"),
            ("\"<what's missing>\" >>", "<what's missing> >>"),
        ] {
            assert_eq!(OLD.matches(was).count(), 1, "{was}");
            assert_eq!(
                GroomQuotes.place(&prompt(&OLD.replace(was, mine))),
                Placed::Unplaced { matches: 0 },
                "{mine}"
            );
        }
    }

    /// Init's forms with `form` where a user might add one of their own.
    fn with_own_form(form: &str) -> [String; 6] {
        let old = prompt(OLD);
        let last = "  # <reason>`\n";
        assert_eq!(old.matches(last).count(), 1);
        let after_forms = |text: &str| old.replace(last, &format!("{last}{text}\n"));
        [
            after_forms(&format!("* reopen: `{form}`")),
            after_forms(&format!("4. reopen: `{form}`")),
            after_forms(&format!("  - reopen: `{form}`")),
            after_forms(&format!("To reopen: `{form}`")),
            after_forms(&format!("\n- reopen: `{form}`")),
            after_forms(&format!(
                "\nIf it isn't clear, don't guess:\n```\n{form}\n```"
            )),
        ]
    }

    #[test]
    fn a_form_of_the_users_own_left_unquoted_anywhere_keeps_the_edit_from_being_placed() {
        for form in [
            "printf '%s' \"<what's missing>\" >> '<path>'",
            "git commit -qm \"Ask on <path>\" -- '<path>'",
            "touch <path>",
            "sh -c \"touch '<path>'\"",
            "sh -c 'touch \"<path>\"'",
            "cat >> '<path>' <<EOF\nAsk '<what's missing>'\nEOF",
        ] {
            for prompt in with_own_form(form) {
                assert_eq!(
                    GroomQuotes.place(&prompt),
                    Placed::Unplaced { matches: 0 },
                    "{prompt}"
                );
            }
        }
    }

    #[test]
    fn a_form_of_the_users_own_already_single_quoted_is_kept_as_it_is() {
        let form = "printf '%s' '<what's missing>' >> '<path>' && git commit -qm 'Ask on <path>'";
        for prompt in with_own_form(form) {
            let Placed::Edited(new) = GroomQuotes.place(&prompt) else {
                panic!("not placed: {prompt}");
            };
            assert_eq!(new.matches(form).count(), 1, "{new}");
        }
    }

    #[test]
    fn forms_repeated_or_a_double_quoted_one_outside_them_are_not_placed() {
        let old = prompt(OLD);

        assert_eq!(
            GroomQuotes.place(&format!("{old}\n{old}")),
            Placed::Unplaced { matches: 2 }
        );
        assert_eq!(
            GroomQuotes.place(&format!("{old}\nSay \"Comment on <path>\".\n")),
            Placed::Unplaced { matches: 0 }
        );
    }
}
