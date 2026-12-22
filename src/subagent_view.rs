//! Reading Claude's prompt box off a pane's screen: whether it shows a
//! subagent's view, where typed text and `/clear` reach the subagent instead
//! of the main conversation, and whether anything is typed in it.

use anyhow::{Context, Result};

use crate::herdr::Herdr;

/// The refusal [`ensure_main_view`] returns, so a caller can tell it from a
/// failed read with `anyhow::Error::is`.
#[derive(Debug)]
pub struct ShowsSubagentView {
    name: String,
    pane: String,
    consequence: String,
    retry: String,
}

impl std::fmt::Display for ShowsSubagentView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let ShowsSubagentView {
            name,
            pane,
            consequence,
            retry,
        } = self;
        write!(
            f,
            "{name}'s pane {pane} is showing a subagent's view, {consequence}: switch the pane \
             back to the main conversation, then {retry}"
        )
    }
}

impl std::error::Error for ShowsSubagentView {}

/// Refuses when `name`'s pane shows a subagent's view, saying what sending
/// there would do (`consequence`), to switch it back, and then `retry`.
pub fn ensure_main_view(
    herdr: &dyn Herdr,
    name: &str,
    pane: &str,
    consequence: &str,
    retry: &str,
) -> Result<()> {
    let screen = herdr
        .visible_text(pane)
        .with_context(|| format!("read {name}'s pane {pane} to check for a subagent view"))?;
    if shows_subagent_view(&screen) {
        return Err(ShowsSubagentView {
            name: name.into(),
            pane: pane.into(),
            consequence: consequence.into(),
            retry: retry.into(),
        }
        .into());
    }
    Ok(())
}

/// What text typed into a subagent's view does.
pub const TEXT_REACHES_SUBAGENT: &str = "so text sent there would reach the subagent";

/// Looks only at Claude's live prompt box (between the last two rules) and the
/// footer below it, since transcript output above can quote either. Without
/// that box, the prompt is the lowest `❯` line and the footer is what follows.
/// A subagent view addresses the subagent there, or its picker has an entry
/// other than `main` selected.
pub fn shows_subagent_view(screen: &str) -> bool {
    let lines: Vec<&str> = screen.lines().map(unboxed).collect();
    let Some((prompt, footer)) = prompt_box(&lines) else {
        return false;
    };
    prompt.iter().any(|line| line.starts_with("❯ Message @"))
        || footer
            .split(|line| picker_entry(line).is_none())
            .any(|run| {
                let entries = || run.iter().filter_map(|line| picker_entry(line));
                entries().any(|(_, entry)| entry == "main")
                    && entries().any(|(selected, entry)| selected && entry != "main")
            })
}

/// Whether Claude's input box on `screen` holds nothing typed: its `❯`
/// line bare and any lines after it in the box blank. False when there's no box.
pub fn input_box_empty(screen: &str) -> bool {
    let lines: Vec<&str> = screen.lines().map(unboxed).collect();
    let Some((prompt, _)) = prompt_box(&lines) else {
        return false;
    };
    let mut typed = prompt.iter().skip_while(|line| !line.starts_with('❯'));
    typed.next().is_some_and(|first| first == &"❯") && typed.all(|line| line.is_empty())
}

/// Whether Claude's input box on `screen` holds `text` sent but not yet
/// submitted: typed text that begins it, or Claude's `[Pasted text` marker.
/// A placeholder, a prompt suggestion or a dialog's `❯ 1. Yes` never does.
pub fn input_box_holds(screen: &str, text: &str) -> bool {
    let lines: Vec<&str> = screen.lines().map(unboxed).collect();
    let Some((prompt, _)) = prompt_box(&lines) else {
        return false;
    };
    let Some(first) = prompt.iter().find_map(|line| line.strip_prefix('❯')) else {
        return false;
    };
    let typed = first.trim();
    !typed.is_empty() && (text.trim_start().starts_with(typed) || typed.starts_with("[Pasted text"))
}

/// Whether the latest prompt Claude's transcript on `screen` echoes above
/// its live box, the lowest `❯` line at column 0 with its indented and blank
/// continuation lines up to the next line at column 0 or Claude's `⎿` result
/// line, is `text` or its first words. A `⎿` line where `text` has its own `⎿`
/// is part of the prompt.
pub fn prompt_echoed(screen: &str, text: &str) -> bool {
    let lines: Vec<&str> = screen.lines().map(unframed).collect();
    let Some(bottom) = lines.iter().rposition(|l| is_rule(&unboxed(l))) else {
        return false;
    };
    let Some(top) = lines[..bottom].iter().rposition(|l| is_rule(&unboxed(l))) else {
        return false;
    };
    let Some(at) = lines[..top].iter().rposition(|l| l.starts_with('❯')) else {
        return false;
    };
    let first = &lines[at]['❯'.len_utf8()..];
    let continued = lines[at + 1..top]
        .iter()
        .take_while(|l| l.is_empty() || l.starts_with(char::is_whitespace));
    let mut sent = text.split_whitespace().peekable();
    let mut any_echoed = false;
    for line in std::iter::once(&first).chain(continued) {
        let sent_has_result_mark = sent.peek().is_some_and(|word| word.starts_with('⎿'));
        if line.trim_start().starts_with('⎿') && !sent_has_result_mark {
            break;
        }
        for word in line.split_whitespace() {
            if sent.next() != Some(word) {
                return false;
            }
            any_echoed = true;
        }
    }
    any_echoed
}

/// `line` without the `│ ` border Claude draws around some screens, its
/// indentation kept.
fn unframed(line: &str) -> &str {
    let line = line.trim_end_matches(|c: char| c.is_whitespace() || c == '│');
    match line.strip_prefix('│') {
        Some(inner) => inner.strip_prefix(' ').unwrap_or(inner),
        None => line,
    }
}

/// Claude's live prompt box (between the last two rules) and the footer
/// below it; without that box, the lowest `❯` line and what follows it.
fn prompt_box<'a>(lines: &'a [&'a str]) -> Option<(&'a [&'a str], &'a [&'a str])> {
    let rules = lines.iter().rposition(is_rule).and_then(|bottom| {
        let top = lines[..bottom].iter().rposition(is_rule)?;
        Some((top, bottom))
    });
    match rules {
        Some((top, bottom)) => Some((&lines[top + 1..bottom], &lines[bottom + 1..])),
        None => {
            let at = lines.iter().rposition(|l| l.starts_with('❯'))?;
            Some((&lines[at..=at], &lines[at..]))
        }
    }
}

fn is_rule(line: &&str) -> bool {
    !line.is_empty() && line.chars().all(|c| c == '─')
}

/// `(selected, entry)` for an agent picker line, `◯ entry` or `● entry`.
fn picker_entry(line: &str) -> Option<(bool, &str)> {
    let (selected, entry) = match line.strip_prefix("● ") {
        Some(entry) => (true, entry),
        None => (false, line.strip_prefix("◯ ")?),
    };
    Some((selected, entry.trim()))
}

/// A screen line without its indent or a box's `│` borders.
fn unboxed(line: &str) -> &str {
    line.trim_matches(|c: char| c.is_whitespace() || c == '│')
}

#[cfg(test)]
pub mod screens {
    pub const SUBAGENT_PROMPT: &str = "\
● Reviewing PR #97 against the card.

────────────────────────────────────────
❯ Message @reviewer…
────────────────────────────────────────
  ← 1 agent
";

    pub const SUBAGENT_PICKER: &str = "\
● Reviewing PR #97 against the card.

────────────────────────────────────────
❯ 
────────────────────────────────────────
  ◯ main
  ● local_agent · Review PR #97 …
";

    pub const MAIN_VIEW: &str = "\
● Handoff written; finished.

────────────────────────────────────────
❯ 
────────────────────────────────────────
  ◯ local_agent · Review PR #97 …
  ● main
";
}

#[cfg(test)]
mod tests {
    use super::screens::{MAIN_VIEW, SUBAGENT_PROMPT};
    use super::*;

    #[test]
    fn an_input_box_is_empty_only_with_nothing_typed_in_it() {
        assert!(input_box_empty(MAIN_VIEW));
        let boxed = "│ ● done\n│ ───────\n│ ❯ \n│ ───────\n";
        assert!(input_box_empty(boxed));

        let typed = MAIN_VIEW.replace("❯ \n", "❯ wait, one more thing\n");
        assert!(!input_box_empty(&typed));
        let second_line = MAIN_VIEW.replace("❯ \n", "❯ \n  and this\n");
        assert!(!input_box_empty(&second_line));
        assert!(!input_box_empty(SUBAGENT_PROMPT));
        assert!(!input_box_empty("● Working…\n"));
    }

    #[test]
    fn an_input_box_holds_a_prefix_of_the_text_or_a_paste_marker_only() {
        let typed = |line: &str| MAIN_VIEW.replace("❯ \n", &format!("❯ {line}\n"));
        let text = "start work on LH-1";
        assert!(input_box_holds(&typed("start work"), text));
        assert!(input_box_holds(&typed("[Pasted text #1 +40 lines]"), text));
        assert!(input_box_holds(&typed("start work"), "  start work"));

        assert!(!input_box_holds(MAIN_VIEW, text));
        assert!(!input_box_holds(&typed("Try \"fix lint errors\""), text));
        assert!(!input_box_holds(&typed("1. Yes"), text));
        assert!(!input_box_holds("● Working…\n", text));
    }

    #[test]
    fn an_input_box_holds_the_text_however_claude_draws_its_first_line() {
        let text = "start work on LH-1 and report back when the PR is open";
        let boxed = "│ ● done\n│ ───────\n│ ❯ start work on LH-1 │\n│ ───────\n";
        assert!(input_box_holds(boxed, text));
        let wrapped = MAIN_VIEW.replace("❯ \n", "❯ start work on LH-1 and\n  report back\n");
        assert!(input_box_holds(&wrapped, text));
        let pasted = MAIN_VIEW.replace("❯ \n", "❯ [Pasted text #1 +0 lines]\n");
        assert!(input_box_holds(&pasted, text));
        assert!(input_box_holds("● done\n❯ start work\n", text));
        assert!(input_box_holds(
            "● done\n❯ [Pasted text #2 +3 lines]\n",
            text
        ));
    }

    #[test]
    fn an_input_box_showing_a_suggestion_or_nothing_doesnt_hold_the_text() {
        let text = "start work on LH-1";
        let suggestion = MAIN_VIEW.replace("❯ \n", "❯ Try \"refactor prompt.rs\"\n");
        assert!(!input_box_holds(&suggestion, text));
        assert!(!input_box_holds(
            "● done\n❯ Try \"fix lint errors\"\n",
            text
        ));
        assert!(!input_box_holds("● done\n❯ \n", text));
        assert!(!input_box_holds("● done\n", text));
    }

    #[test]
    fn only_the_latest_prompt_above_the_box_counts_as_echoed() {
        let text = "line one of the ask, then more\nline two";
        let echoed =
            format!("❯ line one of the ask,\n  then more\n  line two\n\n● ok\n\n{MAIN_VIEW}");
        assert!(prompt_echoed(&echoed, text));
        let older = format!("❯ line one of the ask\n● ok\n❯ another ask\n● ok\n{MAIN_VIEW}");
        assert!(!prompt_echoed(&older, text));
        assert!(!prompt_echoed(MAIN_VIEW, text));
        assert!(!prompt_echoed(
            &MAIN_VIEW.replace("❯ \n", "❯ line one\n"),
            text
        ));
        assert!(!prompt_echoed("❯ line one of the ask\n", text));
    }

    #[test]
    fn an_echo_matches_whole_words_of_the_whole_prompt() {
        let echo = |prompt: &str| format!("{prompt}\n● ok\n\n{MAIN_VIEW}");
        assert!(!prompt_echoed(&echo("❯ y"), "yes, start on LH-1"));
        assert!(!prompt_echoed(
            &echo("❯ Fix the bug\n  in module B"),
            "Fix the bug\nin module A"
        ));
        assert!(prompt_echoed(
            &echo("❯ Fix the bug\n  in module A"),
            "Fix the bug\nin module A"
        ));
        assert!(prompt_echoed(&echo("❯ go"), "go"));
    }

    #[test]
    fn an_echo_carries_over_blank_lines_to_its_later_paragraphs() {
        let echo = |prompt: &str| format!("{prompt}\n● ok\n\n{MAIN_VIEW}");
        let text = "Fix the bug\n\nin module A";
        assert!(!prompt_echoed(
            &echo("❯ Fix the bug\n\n  in module B"),
            text
        ));
        assert!(!prompt_echoed(
            &echo("❯ Fix the bug\n  \n  in module B"),
            text
        ));
        assert!(prompt_echoed(&echo("❯ Fix the bug\n\n  in module A"), text));
        assert!(prompt_echoed(
            &echo("❯ Fix the bug\n\n  in module A\n"),
            text
        ));
    }

    #[test]
    fn a_result_line_under_an_echo_isnt_part_of_the_prompt() {
        let interrupted = "❯ start work\n  ⎿  Interrupted · What should Claude do instead?";
        let screen = format!("{interrupted}\n\n{MAIN_VIEW}");
        assert!(prompt_echoed(&screen, "start work"));
        let after_a_blank = format!("❯ start work\n\n  ⎿  Interrupted\n\n{MAIN_VIEW}");
        assert!(prompt_echoed(&after_a_blank, "start work"));
    }

    #[test]
    fn a_result_line_the_sent_text_holds_is_compared_as_part_of_the_prompt() {
        let echo = |prompt: &str| format!("{prompt}\n\n● ok\n\n{MAIN_VIEW}");
        let text = "see this:\n⎿  Error A\nand fix it";
        assert!(!prompt_echoed(&echo("❯ see this:\n  ⎿  Error B"), text));
        assert!(!prompt_echoed(
            &echo("❯ see this:\n  ⎿  Error A\n  and leave it"),
            text
        ));
        let taken = "❯ see this:\n  ⎿  Error A\n  and fix it";
        assert!(prompt_echoed(&echo(taken), text));
        assert!(prompt_echoed(
            &echo(&format!("{taken}\n  ⎿  Interrupted")),
            text
        ));
    }

    #[test]
    fn an_indented_prompt_in_an_answer_isnt_an_echo() {
        let screen = format!("❯ older\n● Run this:\n  ❯ start\n\n{MAIN_VIEW}");
        assert!(!prompt_echoed(&screen, "start work"));
        let framed = "│ ❯ start work │\n│ ● ok │\n│ ───── │\n│ ❯ │\n│ ───── │\n";
        assert!(prompt_echoed(framed, "start work"));
    }

    #[test]
    fn quoted_rules_and_prompts_above_the_box_dont_count() {
        let screen = format!("❯ an old prompt\n─────\n❯ quoted\n─────\n\n{MAIN_VIEW}");
        assert!(input_box_empty(&screen));
    }
}
