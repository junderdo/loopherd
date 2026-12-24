//! What each init question controls and when to answer it otherwise, shown
//! above its prompt on a terminal. Kept here so every caller asking a
//! question shows the same text.

use super::tracker::Kind;

pub const REPO: &str = "\
The checkout the herd's members branch from and push to.
Change it to set up a herd for a repo other than the one you're in.";

pub const HERD_NAME: &str = "\
Names the herd's file, its lead (lead-<name>) and its groomer (groom-<name>).
Change it when another herd has this name or you want a shorter one.";

pub const MEMBER_PREFIX: &str = "\
Starts each member's name, as in <prefix>-<n> or <prefix>-grill-<n>.
Change it when another herd uses it or another short name fits better.";

pub const TRACKER: &str = "\
Where the herd finds issues to work: GitHub, markdown files in the repo, or
another tracker you describe. Pick the one this repo already uses.";

pub fn github(tracker: Kind) -> &'static str {
    match tracker {
        Kind::GitHub => {
            "\
The GitHub repo the herd reads issues from, makes labels on and checks for
merged pull requests. Give the repo the issues live in, not a fork."
        }
        Kind::Local | Kind::Other => {
            "\
The GitHub repo workers open pull requests on, so the herd sees them merge.
Give it if PRs go to GitHub; with none, after_merge never runs for members."
        }
    }
}

pub const CHECKS: &str = "\
Commands each worker runs before calling its work done; all must pass.
Change them to match what this repo's CI runs.";

pub const MAX: &str = "\
How many workers the herd runs at once, each in its own pane and worktree.
Lower it to save tokens and load; raise it for a long, parallel backlog.";

pub const LEAD: &str = "\
A lead is a member that feeds the queue, watches workers and verifies PRs.
Say no to run the herd yourself, or for a herd of one or two workers.";

pub const LEAD_DEFAULTS: &str = "\
What a lead may do on its own wherever its herd file's [lead] doesn't say,
saved in config.toml's [lead_defaults] for every herd's lead.";

pub const CONTEXT_LIMIT: &str = "\
How full a worker's context gets before it hands off to a fresh session.
Lower it if workers lose track late in long tasks; Enter keeps the default.";

pub const GH_ACCOUNT: &str = "\
The gh login the herd's workers push and open pull requests as.
Change it when the herd should work as another account, such as a bot.";

pub const DEFAULT_BRANCH: &str = "\
The branch workers cut their branches from and open pull requests against.
Change it only when origin's default isn't where work merges.";

pub const MERGE_METHOD: &str = "\
How the lead's merge line merges a PR: squash makes one commit on the default
branch per PR, merge keeps the PR's commits under a merge commit.";

pub const GROOM: &str = "\
A groomer triages unready tasks when the herd runs low, for you to approve.
Say no if you keep the backlog ready yourself.";

pub const WAYFINDING: &str = "\
Routes research, domain and prototype tasks, by their wayfinding: label, to a
worker with its own prompt. Say no if this tracker holds only build work.";

pub const GRILL_BATCH: &str = "\
Answers a grilling task's questions itself and posts them for you to review at
once. Say no if every grill should run live with you.";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_github_repo_explanation_for_a_local_tracker_is_about_pull_requests_not_issues() {
        let text = github(Kind::Local);
        assert!(text.contains("pull requests"), "{text}");
        assert!(text.contains("Give it if"), "{text}");
        assert!(!text.contains("labels"), "{text}");
        assert!(!text.contains("origin"), "{text}");
        assert_eq!(text, github(Kind::Other));
    }

    #[test]
    fn the_github_repo_explanation_for_a_github_tracker_names_issues_and_labels() {
        let text = github(Kind::GitHub);
        assert!(text.contains("reads issues from"), "{text}");
        assert!(text.contains("labels"), "{text}");
    }

    #[test]
    fn each_explanation_is_one_or_two_lines_of_at_most_80_columns() {
        for text in [
            REPO,
            HERD_NAME,
            MEMBER_PREFIX,
            TRACKER,
            github(Kind::GitHub),
            github(Kind::Local),
            CHECKS,
            MAX,
            LEAD,
            CONTEXT_LIMIT,
            GH_ACCOUNT,
            DEFAULT_BRANCH,
            MERGE_METHOD,
            GROOM,
            WAYFINDING,
            GRILL_BATCH,
        ] {
            let lines: Vec<&str> = text.lines().collect();
            assert!((1..=2).contains(&lines.len()), "{text}");
            for line in lines {
                assert!(line.chars().count() <= 80, "{line}");
            }
        }
    }
}
