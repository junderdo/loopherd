//! How the installer's sections, questions and results look: shared by
//! `setup` and `install-summary`, and matched by `scripts/install-look.bash`
//! for the offers (D517).

use std::ffi::OsString;

use crate::divider;

/// The widest line written, paths and commands aside.
const WIDTH: usize = 80;
/// The sections of a fresh install.
const SECTIONS: usize = 4;

pub enum Mark {
    Done,
    Skipped,
}

/// What the terminal takes.
pub struct Look {
    lines: bool,
    colour: bool,
}

impl Look {
    /// `var` reads the environment; without a `terminal` all is plain.
    pub fn new(terminal: bool, var: impl Fn(&str) -> Option<OsString>) -> Look {
        let set = |name: &str| var(name).filter(|v| !v.is_empty());
        Look {
            lines: terminal && divider::draws_lines(&var),
            colour: terminal
                && set("NO_COLOR").is_none()
                && set("TERM").is_some_and(|term| term != "dumb"),
        }
    }

    /// A section's heading, numbered when it is one of a fresh install's.
    pub fn heading(&self, number: Option<usize>, title: &str) -> String {
        let title = match number {
            Some(n) if self.lines => format!("{n} of {SECTIONS} · {title}"),
            Some(n) => format!("{n} of {SECTIONS}: {title}"),
            None => title.to_string(),
        };
        self.bold(&divider::divider_in(&title, self.lines))
    }

    /// One result line, `text` after its mark.
    pub fn result(&self, mark: Mark, text: &str) -> String {
        let (sign, colour) = match mark {
            Mark::Done if self.lines => ("✓", "32"),
            Mark::Done => ("+", "32"),
            Mark::Skipped => ("-", "2"),
        };
        let text = wrapped("    ", text);
        format!("  {} {}", self.paint(colour, sign), text.trim_start())
    }

    pub fn bold(&self, text: &str) -> String {
        self.paint("1", text)
    }

    fn paint(&self, code: &str, text: &str) -> String {
        match self.colour {
            true => format!("\x1b[{code}m{text}\x1b[0m"),
            false => text.to_string(),
        }
    }
}

/// `text`, a path or command, as one word to [`wrapped`], so it is never broken over lines.
pub fn whole(text: &str) -> String {
    text.replace(' ', "\u{a0}")
}

/// `text` broken at spaces into lines of at most 80 columns, each after `indent`.
pub fn wrapped(indent: &str, text: &str) -> String {
    let mut lines: Vec<String> = vec![];
    for word in text.split(' ').filter(|w| !w.is_empty()) {
        match lines.last_mut() {
            Some(line) if line.chars().count() + 1 + word.chars().count() <= WIDTH => {
                line.push(' ');
                line.push_str(word);
            }
            _ => lines.push(format!("{indent}{word}")),
        }
    }
    lines.join("\n").replace('\u{a0}', " ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_breaks_before_80_columns_but_never_inside_a_command() {
        let command = "scripts/install --with-herdr-plugin --with-herdr-keys";
        let prose = "skipped the herdr offers until herdr is upgraded; then run";

        let lines = wrapped("  ", &format!("{prose} {}", whole(command)));

        assert_eq!(lines, format!("  {prose}\n  {command}"));
        assert_eq!(wrapped("", &"x".repeat(90)), "x".repeat(90));
    }

    #[test]
    fn off_a_terminal_all_is_plain() {
        let look = Look::new(false, |name| match name {
            "LC_ALL" => Some("C.UTF-8".into()),
            _ => Some("xterm".into()),
        });
        assert_eq!(look.heading(None, "Summary"), "---- Summary ----");
        assert_eq!(look.result(Mark::Done, "off"), "  + off");
    }
}
