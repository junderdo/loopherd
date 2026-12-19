//! The `squash-merge` prompt edit: `--squash` in place of `--merge` in a lead
//! prompt's `gh pr merge` lines, and the step a stacked PR takes once its
//! parent is squashed (D220). It never asks GitHub which methods a repo allows.

use std::collections::{BTreeMap, BTreeSet};

use super::prompt::{Placed, PromptEdit};
use crate::line_ending::LineEnding;

pub struct SquashMerge;

const STACK_STEP: &str =
    "Once a stacked PR's parent is squash-merged, `loopherd tell` the member to
merge `origin/<default>` into the child and push, never force-push, before
the child's gate and merge.";

/// A fragment only the stack step holds, so a prompt with it isn't given it twice.
const HAS_STACK_STEP: &str = "into the child and push, never force-push";

/// Whether `prompt` holds the stack step, however its lines are wrapped.
fn has_stack_step(prompt: &str) -> bool {
    let words: Vec<&str> = prompt.split_whitespace().collect();
    words.join(" ").contains(HAS_STACK_STEP)
}

/// Where `flag` stands as a word of `line`, punctuation such as a closing
/// backtick ending it.
fn flags(line: &str, flag: &str) -> Vec<usize> {
    let word_edge = |c: Option<char>| c.is_none_or(|c| !c.is_alphanumeric() && c != '-');
    line.match_indices(flag)
        .map(|(at, _)| at)
        .filter(|&at| {
            word_edge(line[..at].chars().next_back())
                && word_edge(line[at + flag.len()..].chars().next())
        })
        .collect()
}

fn merge_flags(line: &str) -> Vec<usize> {
    flags(line, "--merge")
}

/// A `gh pr merge` in a code span the line leaves open, with no method flag yet.
fn opens_wrapped_command(line: &str) -> bool {
    let Some(at) = line.rfind("gh pr merge") else {
        return false;
    };
    let command = &line[at..];
    line[..at].matches('`').count() % 2 == 1
        && !command.contains('`')
        && ["--merge", "--squash", "--rebase"]
            .iter()
            .all(|flag| flags(command, flag).is_empty())
}

/// Each line whose `--merge` belongs to a `gh pr merge`, with where on it the
/// swap ends: its own line's end, or for a command wrapped from the line
/// before, the code span's closing backtick.
fn merge_lines(lines: &[&str]) -> BTreeMap<usize, usize> {
    (0..lines.len())
        .filter_map(|i| {
            let line = lines[i];
            let end = match i > 0 && opens_wrapped_command(lines[i - 1]) {
                true => line.find('`').unwrap_or(line.len()),
                false if line.contains("gh pr merge") => line.len(),
                false => return None,
            };
            merge_flags(&line[..end]).first().map(|_| (i, end))
        })
        .collect()
}

fn squashed(line: &str, end: usize) -> String {
    let mut line = line.to_string();
    for at in merge_flags(&line[..end]).into_iter().rev() {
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
        let Some((&first, _)) = merge_lines.first_key_value() else {
            return Placed::Has;
        };
        let paragraph_end = (first..lines.len())
            .take_while(|&i| !lines[i].trim().is_empty())
            .last()
            .unwrap_or(first);
        let step = (!has_stack_step(prompt))
            .then(|| LineEnding::of(prompt).apply(&format!("\n\n{STACK_STEP}")));
        let mut changed: BTreeSet<usize> = merge_lines.keys().copied().collect();
        if step.is_some() {
            changed.insert(paragraph_end);
        }
        let fragment = |(a, b): (usize, usize)| &prompt[spans[a].0..spans[b].1];
        let mut windows: Vec<(usize, usize)> = vec![];
        for i in changed {
            let (mut a, mut b) = (i, i);
            // Ends by the whole prompt at the latest: only line breaks follow
            // it, so it can't occur again.
            while occurrences(prompt, fragment((a, b))) != 1 {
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
                    match merge_lines.get(&i) {
                        Some(&end) => new.push_str(&squashed(lines[i], end)),
                        None => new.push_str(lines[i]),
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

    fn unplaced(&self, _matches: usize) -> String {
        unreachable!("the squash-merge edit always places: its widest fragment is the whole prompt")
    }

    fn place_name(&self) -> String {
        "in place of each `gh pr merge` line with --merge, then the stack step".into()
    }

    fn snippet(&self, prompt: &str) -> String {
        let lines: Vec<&str> = prompt.lines().collect();
        let lines: Vec<String> = merge_lines(&lines)
            .into_iter()
            .map(|(i, end)| squashed(lines[i], end))
            .collect();
        match has_stack_step(prompt) {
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
            squashed_line("`gh pr merge 7 --merge --admin` --merged --merge"),
            "`gh pr merge 7 --squash --admin` --merged --squash"
        );
        assert_eq!(
            squashed_line("Merge with `gh pr merge 7 --merge`."),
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

    fn squashed_line(line: &str) -> String {
        squashed(line, line.len())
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
    fn a_wrapped_command_after_a_closed_one_on_its_line_is_swapped() {
        assert_eq!(
            SquashMerge.place(
                "Use `gh pr merge` only via `gh pr merge <n>\n--merge --match-head-commit <sha>`.\n"
            ),
            Placed::Edited(format!(
                "{}\n",
                with_step(
                    "Use `gh pr merge` only via `gh pr merge <n>\n--squash --match-head-commit <sha>`."
                )
            ))
        );
    }

    #[test]
    fn a_merge_flag_after_a_closed_or_flagged_command_is_left() {
        for prompt in [
            "Merge with `gh pr merge <n> --squash`.\nThis repo forbids --merge.\n",
            "Merge with `gh pr merge <n> --rebase`.\nNever pass --merge.\n",
            "Land it with `gh pr merge`.\nUpdate with `git rebase --merge origin/main`.\n",
            "Run `gh pr merge <n> --squash\n--merge`.\n",
            "Merge with `gh pr merge <n>` then `git rebase\n--merge`.\n",
        ] {
            assert_eq!(SquashMerge.place(prompt), Placed::Has, "{prompt}");
        }
    }

    #[test]
    fn only_the_wrapped_commands_own_merge_flag_is_swapped() {
        assert_eq!(
            SquashMerge.place("Run `gh pr merge <n>\n--merge`, never `git rebase --merge`.\n"),
            Placed::Edited(format!(
                "{}\n",
                with_step("Run `gh pr merge <n>\n--squash`, never `git rebase --merge`.")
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
    fn a_rewrapped_stack_step_is_not_added_again() {
        let rewrapped = "Merge `origin/<default>` into the child\nand  push, never\nforce-push.";
        let prompt = format!("gh pr merge 7 --merge\n\n{rewrapped}\n");
        assert_eq!(
            SquashMerge.place(&prompt),
            Placed::Edited(format!("gh pr merge 7 --squash\n\n{rewrapped}\n"))
        );
        assert_eq!(SquashMerge.snippet(&prompt), "gh pr merge 7 --squash");
    }

    #[test]
    fn a_prompt_of_repeated_lines_is_still_placed() {
        let line = "gh pr merge 7 --merge";
        assert_eq!(
            SquashMerge.place(&format!("{line}\n{line}\n")),
            Placed::Edited(format!(
                "{}\n",
                with_step("gh pr merge 7 --squash\ngh pr merge 7 --squash")
            ))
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
