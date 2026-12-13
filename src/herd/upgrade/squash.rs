//! The `squash-merge` prompt edit: `--squash` in place of `--merge` in a lead
//! prompt's `gh pr merge` lines, and the step a stacked PR takes once its
//! parent is squashed (D220). It never asks GitHub which methods a repo allows.

use std::collections::BTreeSet;

use super::prompt::{Placed, PromptEdit};
use crate::line_ending::LineEnding;

pub struct SquashMerge;

const STACK_STEP: &str =
    "Once a stacked PR's parent is squash-merged, `loopherd tell` the member to
merge `origin/<default>` into the child and push, never force-push, before
the child's gate and merge.";

/// A fragment only the stack step holds, so a prompt with it isn't given it twice.
const HAS_STACK_STEP: &str = "into the child and push, never force-push";

/// Where `--merge` stands as a word of `line`, punctuation such as a closing
/// backtick ending it.
fn merge_flags(line: &str) -> Vec<usize> {
    let word_edge = |c: Option<char>| c.is_none_or(|c| !c.is_alphanumeric() && c != '-');
    line.match_indices("--merge")
        .map(|(at, _)| at)
        .filter(|&at| {
            word_edge(line[..at].chars().next_back())
                && word_edge(line[at + "--merge".len()..].chars().next())
        })
        .collect()
}

/// The lines whose `--merge` belongs to a `gh pr merge`: on its line, or on
/// the next when its own line has none, as a wrapped command has.
fn merge_lines(lines: &[&str]) -> BTreeSet<usize> {
    let opens = |i: usize| lines[i].contains("gh pr merge");
    (0..lines.len())
        .filter(|&i| {
            let wrapped = i > 0 && opens(i - 1) && merge_flags(lines[i - 1]).is_empty();
            (opens(i) || wrapped) && !merge_flags(lines[i]).is_empty()
        })
        .collect()
}

fn squashed(line: &str) -> String {
    let mut line = line.to_string();
    for at in merge_flags(&line).into_iter().rev() {
        line.replace_range(at..at + "--merge".len(), "--squash");
    }
    line
}

/// How often `needle` starts in `hay`, overlaps counted.
fn occurrences(hay: &str, needle: &str) -> usize {
    hay.char_indices()
        .filter(|&(at, _)| hay[at..].starts_with(needle))
        .count()
}

/// `prompt`'s lines, each as its byte span without the line break.
fn line_spans(prompt: &str) -> Vec<(usize, usize)> {
    let mut at = 0;
    prompt
        .split_inclusive('\n')
        .map(|line| {
            let start = at;
            at += line.len();
            (start, start + line.trim_end_matches(['\n', '\r']).len())
        })
        .collect()
}

impl PromptEdit for SquashMerge {
    /// Each changed line is replaced with the lines around it, as few as make
    /// the fragment appear once, so a repeated line is still placed.
    fn replacements(&self, prompt: &str) -> Placed<Vec<(String, String)>> {
        let spans = line_spans(prompt);
        let lines: Vec<&str> = spans.iter().map(|&(s, e)| &prompt[s..e]).collect();
        let merge_lines = merge_lines(&lines);
        let Some(&first) = merge_lines.first() else {
            return Placed::Has;
        };
        let paragraph_end = (first..lines.len())
            .take_while(|&i| !lines[i].trim().is_empty())
            .last()
            .unwrap_or(first);
        let step = (!prompt.contains(HAS_STACK_STEP))
            .then(|| LineEnding::of(prompt).apply(&format!("\n\n{STACK_STEP}")));
        let mut changed = merge_lines.clone();
        if step.is_some() {
            changed.insert(paragraph_end);
        }
        let fragment = |(a, b): (usize, usize)| &prompt[spans[a].0..spans[b].1];
        let mut windows: Vec<(usize, usize)> = vec![];
        for i in changed {
            let (mut a, mut b) = (i, i);
            while occurrences(prompt, fragment((a, b))) != 1 {
                if a == 0 && b == lines.len() - 1 {
                    return Placed::Unplaced {
                        matches: occurrences(prompt, fragment((a, b))),
                    };
                }
                (a, b) = (a.saturating_sub(1), (b + 1).min(lines.len() - 1));
            }
            match windows.last_mut() {
                Some(last) if a <= last.1 => *last = (last.0.min(a), last.1.max(b)),
                _ => windows.push((a, b)),
            }
        }
        let replacements = windows
            .into_iter()
            .map(|(a, b)| {
                let mut new = String::new();
                for i in a..=b {
                    match merge_lines.contains(&i) {
                        true => new.push_str(&squashed(lines[i])),
                        false => new.push_str(lines[i]),
                    }
                    if i == paragraph_end
                        && let Some(step) = &step
                    {
                        new.push_str(step);
                    }
                    if i < b {
                        new.push_str(&prompt[spans[i].1..spans[i + 1].0]);
                    }
                }
                (fragment((a, b)).to_string(), new)
            })
            .collect();
        Placed::Edited(replacements)
    }

    fn unplaced(&self, matches: usize) -> String {
        format!("its lines, and every line around them, appear {matches} times")
    }

    fn place_name(&self) -> String {
        "in place of each `gh pr merge` line with --merge, then the stack step".into()
    }

    fn snippet(&self, prompt: &str) -> String {
        let lines: Vec<&str> = prompt.lines().collect();
        let lines: Vec<String> = merge_lines(&lines)
            .into_iter()
            .map(|i| squashed(lines[i]))
            .collect();
        match prompt.contains(HAS_STACK_STEP) {
            true => lines.join("\n"),
            false => format!("{}\n\n{STACK_STEP}", lines.join("\n")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_merge_as_a_word_of_a_gh_pr_merge_line_is_swapped() {
        assert_eq!(
            squashed("`gh pr merge 7 --merge --admin` --merged --merge"),
            "`gh pr merge 7 --squash --admin` --merged --squash"
        );
        assert_eq!(
            squashed("Merge with `gh pr merge 7 --merge`."),
            "Merge with `gh pr merge 7 --squash`."
        );
        for line in [
            "gh pr merge 7 --merged",
            "gh pr merge 7 ---merge",
            "git merge --merge",
        ] {
            assert!(merge_lines(&[line]).is_empty(), "{line}");
        }
    }

    fn with_step(prompt: &str) -> String {
        format!("{prompt}\n\n{STACK_STEP}")
    }

    #[test]
    fn a_repeated_merge_line_is_swapped_everywhere() {
        let line = "gh pr merge 7 --merge";
        let squashed = "gh pr merge 7 --squash";
        assert_eq!(
            SquashMerge.place(&format!("{line}\n\n{line}\n")),
            Placed::Edited(format!("{}\n\n{squashed}\n", with_step(squashed)))
        );
    }

    #[test]
    fn a_repeated_paragraph_end_still_takes_the_stack_step() {
        assert_eq!(
            SquashMerge.place("x\n   stop.\n\n`gh pr merge 1 --merge`\n   stop.\n"),
            Placed::Edited(format!(
                "x\n   stop.\n\n{}\n",
                with_step("`gh pr merge 1 --squash`\n   stop.")
            ))
        );
    }

    #[test]
    fn a_merge_flag_wrapped_onto_the_next_line_is_swapped() {
        assert_eq!(
            SquashMerge.place("run `gh pr merge <n>\n--merge --match-head-commit <sha>`.\n"),
            Placed::Edited(format!(
                "{}\n",
                with_step("run `gh pr merge <n>\n--squash --match-head-commit <sha>`.")
            ))
        );
    }

    #[test]
    fn a_prompt_merely_mentioning_squash_merged_still_gets_the_stack_step() {
        let prose = "PRs here are squash-merged elsewhere.\n\n";
        assert_eq!(
            SquashMerge.place(&format!("{prose}gh pr merge 7 --merge\n")),
            Placed::Edited(format!("{prose}{}\n", with_step("gh pr merge 7 --squash")))
        );
        assert_eq!(
            SquashMerge.place(&format!("gh pr merge 7 --squash\n\n{STACK_STEP}\n")),
            Placed::Has
        );
    }

    #[test]
    fn an_inline_multiline_basic_prompt_with_bare_quotes_is_edited() {
        let ask = "`gh pr merge 7 --merge`.\nSingle-quote it ('...', not \"...\").";
        let raw: toml_edit::Value = format!("\"\"\"\n{ask}\n\"\"\"").parse().unwrap();
        let Some(Placed::Edited(edited)) = SquashMerge.place_in_toml(&raw) else {
            panic!("not edited");
        };
        let squashed = ask.replace("--merge", "--squash");
        assert_eq!(
            edited.to_string(),
            format!("\"\"\"\n{}\n\"\"\"", with_step(&squashed))
        );
    }

    #[test]
    fn a_crlf_prompt_gets_a_crlf_stack_step() {
        let Placed::Edited(edited) = SquashMerge.place("Ask.\r\ngh pr merge 7 --merge\r\n") else {
            panic!("not placed");
        };
        assert_eq!(
            edited,
            format!(
                "Ask.\r\ngh pr merge 7 --squash\r\n\r\n{}\r\n",
                STACK_STEP.replace('\n', "\r\n")
            )
        );
    }
}
