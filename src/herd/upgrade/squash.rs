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

/// A fragment of the stack step, so a prompt holding it isn't given it twice.
const HAS_STACK_STEP: &str = "squash-merged";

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

fn is_merge_line(line: &str) -> bool {
    line.contains("gh pr merge") && !merge_flags(line).is_empty()
}

fn squashed(line: &str) -> String {
    let mut line = line.to_string();
    for at in merge_flags(&line).into_iter().rev() {
        line.replace_range(at..at + "--merge".len(), "--squash");
    }
    line
}

impl PromptEdit for SquashMerge {
    fn replacements(&self, prompt: &str) -> Placed<Vec<(String, String)>> {
        let lines: Vec<&str> = prompt.lines().collect();
        let merge_lines: BTreeSet<usize> = (0..lines.len())
            .filter(|&i| is_merge_line(lines[i]))
            .collect();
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
        let mut replacements = vec![];
        for i in changed {
            let line = lines[i];
            let matches = prompt.matches(line).count();
            if matches != 1 {
                return Placed::Unplaced { matches };
            }
            let mut new = match merge_lines.contains(&i) {
                true => squashed(line),
                false => line.to_string(),
            };
            if i == paragraph_end
                && let Some(step) = &step
            {
                new.push_str(step);
            }
            replacements.push((line.to_string(), new));
        }
        Placed::Edited(replacements)
    }

    fn unplaced(&self, matches: usize) -> String {
        format!("a line it changes appears {matches} times")
    }

    fn place_name(&self) -> String {
        "in place of each `gh pr merge` line with --merge, then the stack step".into()
    }

    fn snippet(&self, prompt: &str) -> String {
        let lines: Vec<String> = prompt
            .lines()
            .filter(|line| is_merge_line(line))
            .map(squashed)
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
        assert!(!is_merge_line("gh pr merge 7 --merged"));
        assert!(!is_merge_line("gh pr merge 7 ---merge"));
        assert!(!is_merge_line("git merge --merge"));
    }

    #[test]
    fn a_repeated_merge_line_is_not_placed() {
        let line = "gh pr merge 7 --merge\n";
        assert_eq!(
            SquashMerge.place(&format!("{line}\n{line}")),
            Placed::Unplaced { matches: 2 }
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
