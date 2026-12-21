//! Lead and grill prompt edits, made only where each fragment they replace appears
//! exactly once (D157). Anchored ones insert before, insert after, or replace
//! one fragment.

use toml_edit::Value;

use crate::line_ending::LineEnding;

#[derive(Clone, Copy)]
pub enum Place {
    Before,
    #[allow(dead_code)] // No migration inserts after its anchor yet.
    After,
    Replace,
}

/// One prompt change newer init writes.
pub struct Anchored {
    /// A fragment init always writes once the prompt has the change.
    pub has: &'static str,
    pub anchor: &'static str,
    pub place: Place,
    pub text: &'static str,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Placed<T = String> {
    Has,
    Edited(T),
    /// The anchor appears `matches` times, not once.
    Unplaced {
        matches: usize,
    },
    /// An inline prompt's quoting or layout can't hold the change as written.
    Unquotable,
}

/// One change to a lead prompt, made by replacing fragments that each appear
/// once in it.
pub trait PromptEdit: Sync {
    /// Each fragment of `prompt` to replace and its replacement, in the order
    /// the fragments appear, added line breaks in the prompt's own line ending.
    fn replacements(&self, prompt: &str) -> Placed<Vec<(String, String)>>;

    /// Why it was not placed, for `Unplaced { matches }`, ahead of "in <prompt>".
    fn unplaced(&self, matches: usize) -> String;

    /// Where it goes, as a person reads it.
    fn place_name(&self) -> String;

    /// What to write there by hand.
    fn snippet(&self, prompt: &str) -> String;

    /// `prompt` with the change made.
    fn place(&self, prompt: &str) -> Placed {
        match self.replacements(prompt) {
            Placed::Edited(replacements) => Placed::Edited(replaced(prompt, &replacements)),
            Placed::Has => Placed::Has,
            Placed::Unplaced { matches } => Placed::Unplaced { matches },
            Placed::Unquotable => Placed::Unquotable,
        }
    }

    /// `old`, an inline TOML prompt, with the change made in its own quoting
    /// and layout where the change can be written in them.
    fn place_in_toml(&self, old: &Value) -> Option<Placed<Value>> {
        let prompt = old.as_str()?;
        Some(match self.replacements(prompt) {
            Placed::Edited(replacements) => {
                let edited = replaced(prompt, &replacements);
                let Some(mut new) = reencoded(old, &replacements, &edited) else {
                    return Some(Placed::Unquotable);
                };
                *new.decor_mut() = old.decor().clone();
                Placed::Edited(new)
            }
            Placed::Has => Placed::Has,
            Placed::Unplaced { matches } => Placed::Unplaced { matches },
            Placed::Unquotable => Placed::Unquotable,
        })
    }
}

impl<T: PromptEdit + ?Sized> PromptEdit for &T {
    fn replacements(&self, prompt: &str) -> Placed<Vec<(String, String)>> {
        (**self).replacements(prompt)
    }

    fn unplaced(&self, matches: usize) -> String {
        (**self).unplaced(matches)
    }

    fn place_name(&self) -> String {
        (**self).place_name()
    }

    fn snippet(&self, prompt: &str) -> String {
        (**self).snippet(prompt)
    }
}

/// Each fragment replaced where it next appears after the one before, so a
/// replacement's own text is never taken for a later fragment.
fn replaced(prompt: &str, replacements: &[(String, String)]) -> String {
    let mut text = prompt.to_string();
    let mut cursor = 0;
    for (old, new) in replacements {
        if let Some(at) = text[cursor..].find(old.as_str()) {
            text.replace_range(cursor + at..cursor + at + old.len(), new);
            cursor += at + new.len();
        }
    }
    text
}

/// The replacements made on `old`'s raw text, when that decodes to `edited`.
fn reencoded(old: &Value, replacements: &[(String, String)], edited: &str) -> Option<Value> {
    let Value::String(formatted) = old else {
        return None;
    };
    let mut raw = formatted.as_repr()?.as_raw().as_str()?.to_string();
    let style = Style::of(&raw)?;
    let mut cursor = 0;
    for (from, to) in replacements {
        let (from, to) = style.quotings().iter().find_map(|&quotes| {
            let from = style.encode(from, quotes)?;
            (raw[cursor..].matches(&from).count() == 1).then_some((from, style.encode(to, quotes)))
        })?;
        let to = to?;
        let at = cursor + raw[cursor..].find(&from)?;
        raw.replace_range(at..at + from.len(), &to);
        cursor = at + to.len();
    }
    let new: Value = raw.parse().ok()?;
    (new.as_str() == Some(edited)).then_some(new)
}

impl PromptEdit for Anchored {
    fn replacements(&self, prompt: &str) -> Placed<Vec<(String, String)>> {
        if prompt.contains(self.has) {
            return Placed::Has;
        }
        let matches = prompt.matches(self.anchor).count();
        if matches != 1 {
            return Placed::Unplaced { matches };
        }
        let text = LineEnding::of(prompt).apply(self.text);
        let placed = match self.place {
            Place::Before => format!("{text}{}", self.anchor),
            Place::After => format!("{}{text}", self.anchor),
            Place::Replace => text,
        };
        Placed::Edited(vec![(self.anchor.to_string(), placed)])
    }

    fn unplaced(&self, matches: usize) -> String {
        let anchor = self.anchor;
        match matches {
            0 => format!("{anchor:?} is not"),
            n => format!("{anchor:?} appears {n} times"),
        }
    }

    fn place_name(&self) -> String {
        let anchor = self.anchor;
        match self.place {
            Place::Before => format!("before {anchor:?}"),
            Place::After => format!("after {anchor:?}"),
            Place::Replace => format!("in place of {anchor:?}"),
        }
    }

    fn snippet(&self, _prompt: &str) -> String {
        self.text.to_string()
    }
}

/// Sentences reworded, each replaced only where it appears once.
pub struct Reworded {
    /// A fragment init always writes once the prompt has the change.
    pub has: &'static str,
    /// What a prompt that needs the change still says; one without it needs none.
    pub needs: &'static str,
    /// Each old sentence and the text that replaces it.
    pub sentences: &'static [(&'static str, &'static str)],
    /// Where the sentences are, as a person reads it.
    pub place: &'static str,
}

impl PromptEdit for Reworded {
    fn replacements(&self, prompt: &str) -> Placed<Vec<(String, String)>> {
        if prompt.contains(self.has) || !prompt.contains(self.needs) {
            return Placed::Has;
        }
        let ending = LineEnding::of(prompt);
        let needs = ending.apply(self.needs);
        let reworded: usize = (self.sentences.iter())
            .map(|(old, _)| ending.apply(old).matches(&needs).count())
            .sum();
        let needing = prompt.matches(&needs).count();
        if needing > reworded {
            return Placed::Unplaced { matches: needing };
        }
        let mut found = vec![];
        for (old, new) in self.sentences {
            let old = ending.apply(old);
            let matches = prompt.matches(&old).count();
            if matches != 1 {
                return Placed::Unplaced { matches };
            }
            found.push((prompt.find(&old), old, ending.apply(new)));
        }
        found.sort_by_key(|(at, ..)| *at);
        Placed::Edited(found.into_iter().map(|(_, old, new)| (old, new)).collect())
    }

    fn unplaced(&self, matches: usize) -> String {
        match matches {
            0 => "a sentence it rewords is not".into(),
            n => format!(
                "a sentence it rewords, or {:?} outside them, appears {n} times",
                self.needs
            ),
        }
    }

    fn place_name(&self) -> String {
        self.place.into()
    }

    fn snippet(&self, _prompt: &str) -> String {
        let news: Vec<&str> = self.sentences.iter().map(|(_, new)| *new).collect();
        news.join("\n\n")
    }
}

#[derive(Clone, Copy)]
enum Quotes {
    Escaped,
    Bare,
}

#[derive(Clone, Copy)]
enum Style {
    Basic,
    MultilineBasic,
    Literal,
    MultilineLiteral,
}

impl Style {
    fn of(raw: &str) -> Option<Self> {
        [
            ("\"\"\"", Self::MultilineBasic),
            ("'''", Self::MultilineLiteral),
            ("\"", Self::Basic),
            ("'", Self::Literal),
        ]
        .into_iter()
        .find(|(quote, _)| raw.starts_with(quote))
        .map(|(_, style)| style)
    }

    /// How a `"` may read in this style: escaped, or also bare in a
    /// multiline basic string, which holds both.
    fn quotings(self) -> &'static [Quotes] {
        match self {
            Self::MultilineBasic => &[Quotes::Escaped, Quotes::Bare],
            _ => &[Quotes::Escaped],
        }
    }

    /// `text` as it reads inside a string of this style.
    fn encode(self, text: &str, quotes: Quotes) -> Option<String> {
        match self {
            Self::Literal if text.contains(['\'', '\n', '\r']) => None,
            Self::MultilineLiteral if text.contains("'''") => None,
            Self::Literal | Self::MultilineLiteral => Some(text.to_string()),
            Self::Basic | Self::MultilineBasic => {
                let multiline = matches!(self, Self::MultilineBasic);
                let mut out = String::new();
                for c in text.chars() {
                    match c {
                        '\\' => out.push_str("\\\\"),
                        '"' if matches!(quotes, Quotes::Bare) => out.push(c),
                        '"' => out.push_str("\\\""),
                        // Raw, so a CRLF string's added lines stay CRLF.
                        '\n' | '\r' if multiline => out.push(c),
                        '\n' => out.push_str("\\n"),
                        '\t' => out.push_str("\\t"),
                        '\r' => out.push_str("\\r"),
                        c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
                        c => out.push(c),
                    }
                }
                Some(out)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BEFORE: Anchored = Anchored {
        has: "{limit}",
        anchor: "Grill.",
        place: Place::Before,
        text: "Limit {limit}.\n\n",
    };

    const REPLACE: Anchored = Anchored {
        has: "drained",
        anchor: "re-arm.",
        place: Place::Replace,
        text: "re-arm but on \"drained\".",
    };

    #[test]
    fn it_inserts_before_after_or_in_place_of_the_anchor() {
        let after = Anchored {
            place: Place::After,
            text: "\n\nLimit {limit}.",
            ..BEFORE
        };
        let prompt = "Lead.\n\nGrill.\n";
        assert_eq!(
            BEFORE.place(prompt),
            Placed::Edited("Lead.\n\nLimit {limit}.\n\nGrill.\n".into())
        );
        assert_eq!(
            after.place(prompt),
            Placed::Edited("Lead.\n\nGrill.\n\nLimit {limit}.\n".into())
        );
        assert_eq!(
            REPLACE.place("Watch, re-arm. Feed."),
            Placed::Edited("Watch, re-arm but on \"drained\". Feed.".into())
        );
    }

    const REWORDED: Reworded = Reworded {
        has: "focus-shepherd",
        needs: "herdr focus",
        sentences: &[
            ("Run only report.", "Run report and focus-shepherd."),
            ("Run herdr focus.", "Run focus-shepherd."),
        ],
        place: "the grill's rules and its last step",
    };

    #[test]
    fn rewording_replaces_each_sentence_in_its_own_line_ending() {
        assert_eq!(
            REWORDED.place("A.\r\nRun herdr focus.\r\nB. Run only report."),
            Placed::Edited("A.\r\nRun focus-shepherd.\r\nB. Run report and focus-shepherd.".into())
        );
        assert_eq!(REWORDED.place("Run focus-shepherd."), Placed::Has);
        assert_eq!(REWORDED.place("Run only report."), Placed::Has);
    }

    #[test]
    fn rewording_that_would_leave_what_it_needs_elsewhere_changes_nothing() {
        let prompt = "Run only report. Run herdr focus.\n  Then run herdr focus.";
        assert_eq!(REWORDED.place(prompt), Placed::Unplaced { matches: 2 });
    }

    #[test]
    fn rewording_with_a_sentence_missing_or_repeated_changes_nothing() {
        assert_eq!(
            REWORDED.place("Run herdr focus."),
            Placed::Unplaced { matches: 0 }
        );
        assert_eq!(
            REWORDED.place("Run only report. Run herdr focus. Run herdr focus."),
            Placed::Unplaced { matches: 2 }
        );
    }

    #[test]
    fn a_replacements_own_text_is_not_taken_for_a_later_fragment() {
        let replacements = [("a".into(), "b a".into()), ("b".into(), "c".into())];
        assert_eq!(replaced("a b", &replacements), "b a c");
    }

    #[test]
    fn a_prompt_with_the_fragment_has_it_wherever_the_anchor_is() {
        assert_eq!(BEFORE.place("Limit {limit}. Grill. Grill."), Placed::Has);
    }

    #[test]
    fn an_anchor_missing_or_repeated_is_not_placed() {
        assert_eq!(BEFORE.place("Lead."), Placed::Unplaced { matches: 0 });
        assert_eq!(
            BEFORE.place("Grill. Grill."),
            Placed::Unplaced { matches: 2 }
        );
    }

    #[test]
    fn added_line_breaks_follow_the_prompts_line_ending() {
        assert_eq!(
            BEFORE.place("Lead.\r\n\r\nGrill.\r\n"),
            Placed::Edited("Lead.\r\n\r\nLimit {limit}.\r\n\r\nGrill.\r\n".into())
        );
    }

    fn in_toml(anchored: &Anchored, raw: &str) -> Placed {
        let value: Value = raw.parse().unwrap();
        match anchored.place_in_toml(&value).unwrap() {
            Placed::Edited(value) => Placed::Edited(value.to_string()),
            Placed::Has => Placed::Has,
            Placed::Unplaced { matches } => Placed::Unplaced { matches },
            Placed::Unquotable => Placed::Unquotable,
        }
    }

    #[test]
    fn an_inline_prompt_keeps_its_quoting_and_layout() {
        for (raw, edited) in [
            (
                r#""Lead.\n\nGrill.""#,
                r#""Lead.\n\nLimit {limit}.\n\nGrill.""#,
            ),
            (
                "\"\"\"\nLead.\n\nGrill. \\\n  \"Go\".\"\"\"",
                "\"\"\"\nLead.\n\nLimit {limit}.\n\nGrill. \\\n  \"Go\".\"\"\"",
            ),
            (
                "'''\nLead.\n\nGrill.\n'''",
                "'''\nLead.\n\nLimit {limit}.\n\nGrill.\n'''",
            ),
        ] {
            assert_eq!(in_toml(&BEFORE, raw), Placed::Edited(edited.into()));
        }
    }

    #[test]
    fn a_change_the_strings_own_quoting_or_layout_cannot_hold_is_not_placed() {
        for raw in ["'Lead. Grill.'", "\"\"\"\nLead. Gr\\\n  ill.\"\"\""] {
            assert_eq!(in_toml(&BEFORE, raw), Placed::Unquotable, "{raw}");
        }
        assert_eq!(
            in_toml(&REPLACE, "'''Watch, re-arm.'''"),
            Placed::Edited("'''Watch, re-arm but on \"drained\".'''".into())
        );
    }

    #[test]
    fn a_crlf_multiline_string_gets_crlf_lines() {
        assert_eq!(
            in_toml(&BEFORE, "\"\"\"\r\nLead.\r\n\r\nGrill.\r\n\"\"\""),
            Placed::Edited("\"\"\"\r\nLead.\r\n\r\nLimit {limit}.\r\n\r\nGrill.\r\n\"\"\"".into())
        );
        assert_eq!(
            in_toml(&BEFORE, "'''\r\nLead.\r\nGrill.'''"),
            Placed::Edited("'''\r\nLead.\r\nLimit {limit}.\r\n\r\nGrill.'''".into())
        );
    }

    #[test]
    fn quotes_in_a_basic_string_are_escaped() {
        assert_eq!(
            in_toml(&REPLACE, r#""Watch, re-arm.""#),
            Placed::Edited(r#""Watch, re-arm but on \"drained\".""#.into())
        );
    }

    #[test]
    fn an_inline_anchor_missing_or_repeated_is_not_placed() {
        assert_eq!(
            in_toml(&BEFORE, r#""Grill. Grill.""#),
            Placed::Unplaced { matches: 2 }
        );
        assert_eq!(in_toml(&BEFORE, r#""{limit}""#), Placed::Has);
    }
}
