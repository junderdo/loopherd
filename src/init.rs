//! `loopherd init`: a working herd for the GitHub repo around a directory.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::authority::HerdPrompt;
use crate::context::Limit;
use crate::herd::{self, MergeGuard, Paths, gh_account};
use crate::worktree::{checkout_root, same_dir};
use member_prefix::MemberPrefix;

mod agents;
mod ask;
mod explain;
pub(crate) mod member_prefix;
mod rerun;
mod tracker;

pub use tracker::Choice as Tracker;
pub use tracker::{LabelsDocError, making_ready};

const HERD: &str = include_str!("init/herd.toml");
const LEAD_TABLE: &str = include_str!("init/lead-table.toml");
const GITHUB_SOURCE: &str = include_str!("init/github-source.toml");
const GITHUB_ISSUE: &str = include_str!("init/github-issue.toml");
const LOCAL_SOURCE: &str = include_str!("init/local-source.toml");
/// The local tracker's pipeline: `list` is `ready` for the source, `backlog` for the backlog.
const LOCAL_ISSUES: &str = include_str!("init/local-issues.sh");
const LOCAL_ISSUE: &str = include_str!("init/local-issue.toml");
const OTHER_ISSUE: &str = include_str!("init/other-issue.toml");
const PLACEHOLDER_SOURCE: &str = include_str!("init/placeholder-source.toml");
const MERGED_GITHUB: &str = include_str!("init/merged-github.toml");
/// How [`MERGED_GITHUB`]'s command ends, printing each merged PR's number (D471).
pub(crate) const NAMED_MERGES: &str = "--jq '.[].number' | grep .";
/// How it ended before, printing none.
pub(crate) const UNNAMED_MERGES: &str = "--jq 'length > 0' | grep -qx true";
const LEAD: &str = include_str!("init/lead.md");
const GROOM: &str = include_str!("init/groom.toml");
const GITHUB_WAYFINDING: &str = include_str!("init/github-wayfinding.toml");
const LOCAL_WAYFINDING: &str = include_str!("init/local-wayfinding.toml");
const OTHER_WAYFINDING: &str = include_str!("init/other-wayfinding.toml");

/// Each wayfinding label, the skill its task is resolved with, and the label's description.
const WAYFINDING_SKILLS: [(&str, &str, &str); 3] = [
    (
        "wayfinding:research",
        "research",
        "Resolved with the research skill",
    ),
    (
        "wayfinding:domain",
        "domain-modeling",
        "Resolved with the domain-modeling skill",
    ),
    (
        "wayfinding:prototype",
        "prototype",
        "Resolved with the prototype skill",
    ),
];
const GITHUB_ROUTING_NOTE: &str = "
# A wayfinding:research, wayfinding:domain or wayfinding:prototype label
# routes the issue to the wayfinding template, as type docs with the research,
# domain-modeling or prototype skill; any other issue goes to issue.";
/// The skill of a GitHub issue's wayfinding label. A list, not an object: the
/// first label in it wins, and gh's jq sorts object keys.
pub(crate) const GITHUB_WAYFINDING_SKILL: &str = r#"([[["wayfinding:research", "research"], ["wayfinding:domain", "domain-modeling"], ["wayfinding:prototype", "prototype"]][] | select(.[0] as $label | any($labels[]; . == $label)) | .[1]][0])"#;
const GITHUB_TASK_HEAD: &str = r"\(.number) \($type) \($skill)";
const GITHUB_ROUTED_TASK: &str = r#""issue \(.number) \($type) \($skill)""#;
const GITHUB_WAYFINDING_TASK: &str = r#""wayfinding \(.number) docs \($wayfinding)""#;
const GITHUB_GRILL_BATCH_TASK: &str = r#""grill-batch \(.number) docs grilling""#;
const GITHUB_READY: &str = r#"any($labels[]; . == "@READY_FOR_AGENT_LC@")"#;
/// A grilling issue is claimable only with grill:batch, ready label or not.
const GITHUB_GRILL_BATCH_CLAIMABLE: &str = r#"(if any($labels[]; . == "grilling") then any($labels[]; . == "grill:batch") else any($labels[]; . == "@READY_FOR_AGENT_LC@") end)"#;
const GITHUB_GRILLING: &str = r#"  | select(@GITHUB_CLAIMABLE@)
  | any($labels[]; . == "grilling") as $grilling
"#;
const GITHUB_GRILL_BATCH_NOTE: &str = "
# An issue labelled grilling and grill:batch goes to the grill-batch template,
# ready or not, as type docs with the grilling skill; a grilling issue without
# grill:batch waits for a live grill, so it isn't listed.";
const OTHER_GRILL_BATCH_NOTE: &str = "
# grill-batch, as type docs with the grilling skill, for a task marked grilling
# and grill:batch, ready or not (a grilling task without grill:batch waits for
# a live grill, so leave it out),";
const ANY_OTHER_ISSUE: &str = "\n# Any other issue goes to issue.";
const BACKLOG_GRILLING_NOTE: &str =
    "\n# A grilling issue without grill:batch stays too: it waits for a live grill.";
const LOCAL_ROUTING_NOTE: &str = "
# A wayfinding:research, wayfinding:domain or wayfinding:prototype word routes
# the issue to the wayfinding template, as type docs with the research,
# domain-modeling or prototype skill; any other issue goes to issue.";
const LOCAL_PRINT: &str = "      print id, type, skill, slug, f";
const LOCAL_ROUTE_HEAD: &str = "      template = \"issue\"\n";
const LOCAL_GRILL_BATCH_ROUTE: &str = r#"(has(f, "grilling") && has(f, "grill:batch")) { template = "grill-batch"; type = "docs"; skill = "grilling" }"#;
const LOCAL_WAYFINDING_ROUTES: [&str; 3] = [
    r#"(has(f, "wayfinding:research")) { template = "wayfinding"; type = "docs"; skill = "research" }"#,
    r#"(has(f, "wayfinding:domain")) { template = "wayfinding"; type = "docs"; skill = "domain-modeling" }"#,
    r#"(has(f, "wayfinding:prototype")) { template = "wayfinding"; type = "docs"; skill = "prototype" }"#,
];
const LOCAL_CUT: &str = r#"      # A @TEMPLATE@ member name is "-@SUFFIX@" longer, so its id is cut to fit @CUT@ less.
      if (template == "@TEMPLATE@") {
        room -= @CUT@
        id = id_of(f)
        room += @CUT@
        if (length(id) + 1 + length(num[f]) > room - @CUT@) {
          print "skipped " f ": the @ID_CUT_BY@ leaves no room for its @SUFFIX@ name" > "/dev/stderr"
          continue
        }
        id = id "-" num[f]
      }
"#;
const LOCAL_ROUTED_TAIL: &str = "      print template, id, type, skill, slug, f";
/// A grilling issue is claimable only with grill:batch, ready word or not.
const LOCAL_GRILL_BATCH_CLAIMABLE: &str =
    r#"(has(f, "grilling") ? has(f, "grill:batch") : has(f, "@READY_FOR_AGENT_LC@"))"#;
const LOCAL_READY: &str = r#"has(f, "@READY_FOR_AGENT_LC@")"#;
const LOCAL_GRILL_BATCH_NOTE: &str = "
# A Status: line holding grilling and grill:batch routes the issue to the
# grill-batch template, ready or not, as type docs with the grilling skill;
# one holding grilling without grill:batch waits for a live grill, so it isn't
# listed.";
const OTHER_ROUTING_HEAD: &str = ": <template> is";
const OTHER_WAYFINDING_NOTE: &str = "
# wayfinding for a task marked wayfinding:research, wayfinding:domain or
# wayfinding:prototype, whose <skill> is research, domain-modeling or prototype,";
const OTHER_ROUTING_TAIL: &str = "\n# and issue for any other";
const GITHUB_DONE: &str = include_str!("init/github-done.toml");
const LOCAL_DONE: &str = include_str!("init/local-done.toml");
const OTHER_DONE: &str = include_str!("init/other-done.toml");
const GRILL: &str = include_str!("init/grill.toml");
const GRILL_PROMPT: &str = include_str!("init/grill.md");
const GRILL_BATCH: &str = include_str!("init/grill-batch.toml");
const GRILL_BATCH_PROMPT: &str = include_str!("init/grill-batch.md");
const GITHUB_BATCH_DONE: &str = include_str!("init/github-batch-done.toml");
const OTHER_BATCH_DONE: &str = include_str!("init/other-batch-done.toml");
const GITHUB_BATCH_POST: &str =
    "`@GH_TOKEN@ gh issue comment {number} --repo @OWNER_REPO@ --body-file <file>`.";
const GITHUB_BATCH_WAIT: &str =
    "`@GH_TOKEN@ gh issue edit {number} --repo @OWNER_REPO@ --add-label @NEEDS_INFO@`.";
/// Its fetch line differs from @FETCH@'s, so a re-run can place a branch change.
const LOCAL_BATCH_DONE: &str = include_str!("init/local-batch-done.toml");
const LOCAL_BATCH_POST: &str = "append it under {path}'s `## Comments` (adding the heading
   if it's missing) and commit. Push nothing yet.";
const LOCAL_BATCH_WAIT: &str = "set {path}'s `Status:` line to `@NEEDS_INFO@ grilling grill:batch`,
   commit, and @BATCH_PUSH@";
const LOCAL_BATCH_GH_PUSH: &str = "push the branch as @ACCOUNT@:
   `@GH_TOKEN@ git -c credential.helper= -c credential.helper='!gh auth git-credential' push -u origin HEAD`,
   opening no pull request (if it fails, report that instead).";
const LOCAL_BATCH_GIT_PUSH: &str =
    "push the branch with `git push -u origin HEAD`, opening no pull request
   (if it fails, report that instead).";
const BATCH_HOLD: &str = "Until the human has answered your batch, nothing is filed, marked ready,
committed or pushed. Silence is never a yes.";
const LOCAL_BATCH_HOLD: &str =
    "Until the human has answered your batch, nothing reaches @BRANCH@ and
nothing is filed or marked ready; {branch} is pushed only to post the batch.
Silence is never a yes.";
const BATCH_REPORT: &str = "#{number}: batch posted, waiting on your answer there";
const LOCAL_BATCH_REPORT: &str = "{id}: batch posted in {path} on {branch}, waiting on your answer";
/// The last line of the closing words a batch ends with.
pub(crate) const BATCH_CLOSING: &str = "`discuss <n>` to take a question back out. Then tell the
   shepherd you replied: nothing watches for it here.\"";
/// A local batch is answered through whoever relays it, so there's no one to tell.
pub(crate) const LOCAL_BATCH_CLOSING: &str = "`discuss <n>` to take a question back out.\"";
/// The member's own comments, and its branches for comments that answer nothing.
macro_rules! batch_unrecognized {
    ($report:literal) => {
        concat!(
            "leaving out your own: those starting
`claimed by`, `No answer found` or `No accept all`.

- **No answer after it:** comment \"No answer found after round <k>\" as you
  post a batch, and stop as in step 4, but with this report instead, as
  step 4's reads like round 1 again:
  `loopherd report --kind question \"",
            $report,
            "\"`.
- **Comments, but none is `accept all`, an override or `discuss`** (a triage
  note, a PR link): don't read them as an answer. Comment \"No accept all,
  override or discuss found after round <k>\" as you post a batch, and stop
  with that same report."
        )
    };
}
pub(crate) const BATCH_UNRECOGNIZED: &str = batch_unrecognized!(
    "#{number}: no recognized answer to round <k>; reply there with accept all, an override by number (3: <your answer>) or discuss <n>, then tell the shepherd"
);
pub(crate) const LOCAL_BATCH_UNRECOGNIZED: &str = batch_unrecognized!(
    "{id}: no recognized answer to round <k> in {path} on {branch}; answer with accept all, an override by number (3: <your answer>) or discuss <n>"
);
const BATCH_RELEASE: &str = "Once the human answers, the shepherd drops @NEEDS_INFO@ and runs
   `loopherd release {name}`, and the next feed starts a fresh member.";
const LOCAL_BATCH_RELEASE: &str = "The human answers wherever they read the batch. The
   shepherd or lead who relays that answer checks out `origin/{branch}`
   detached in its own worktree, appends the answer under your batch in
   {path}, sets its `Status:` line back to `grilling grill:batch`, commits,
   @RELAY_PUSH@ and switches back, then runs
   `loopherd release --keep-branch {name}`. The next feed fast-forwards
   {branch} to origin's and starts a fresh member on it.@RELAY_HTTPS_ONLY@";
const BATCH_TABLE_RELEASE: &str =
    "# so feed reaps it. Once the human answers, the shepherd drops @NEEDS_INFO@ and
# runs `loopherd release <member>`, and feed starts a fresh one to finish.";
const LOCAL_BATCH_TABLE_RELEASE: &str =
    "# so feed reaps it. The shepherd or lead who relays the human's answer checks
# out origin/<branch> detached in its own worktree, appends the answer under
# the batch, sets that Status: line back to `grilling grill:batch`, commits,
# @RELAY_PUSH@ and switches back, then runs
# `loopherd release --keep-branch <member>`; feed fast-forwards the kept branch
# to origin's and starts a fresh one to finish.@RELAY_HTTPS_ONLY@";
const OTHER_BATCH_POST: &str = "comment it on task {number}. (fill in)";
const OTHER_BATCH_WAIT: &str = "mark task {number} @NEEDS_INFO@. (fill in)";
const LEAD_GRILLING: &str = "Grilling is always the human's.";
const LEAD_GRILL_BATCH: &str =
    "Grilling is the human's, but for a batch grill: a grilling task marked
grill:batch goes to a grill-batch member, which posts its batch, marks the
task @NEEDS_INFO@ and stops, so feed reaps it. Once the human answers there,
the shepherd drops @NEEDS_INFO@ and runs `loopherd release <member>`; your next
feed starts a fresh member, which writes the decision.";

const LOCAL_LEAD_GRILL_BATCH: &str =
    "Grilling is the human's, but for a batch grill: an issue whose Status: line
holds grilling and grill:batch goes to a grill-batch member, which appends its
batch to the issue file on its own branch, pushes it and stops, so feed reaps
it. The human answers wherever they read the batch: the shepherd's pane or
your question. Whoever relays that answer, you or the shepherd, does it in
their own worktree, never the member's: checks out `origin/<branch>` detached
(`git fetch origin <branch>`, then `git switch --detach origin/<branch>`),
appends the answer under the batch in the issue file, sets that Status: line
back to `grilling grill:batch`, commits, @RELAY_PUSH@
and switches back, then runs
`loopherd release --keep-branch <member>`. Your next feed fast-forwards the
kept branch to origin's and starts a fresh member on it, which writes the
decision.@RELAY_HTTPS_ONLY@";

pub(crate) const GRILL_CLAIM_FIRST: &str = "Claim it first";
/// Tracker-neutral, so `herd upgrade` can reword any herd's grill prompt to it.
pub(crate) const GRILL_BATCH_CHECK: &str =
    "If it's marked `grill:batch` (a label, or a word on its `Status:` line),
don't claim it: a batch grill runs unattended as `grill-batch`, never here.
Tell the human in this pane that it's a batch grill and the shepherd should
retire you, then end your turn.

Otherwise claim it first";
pub(crate) const GRILL_MODE: &str =
    "Mode: grill interactively, one question at a time, unless the human asks for
batch. Either way, switch when the human asks:";
pub(crate) const GRILL_INTERACTIVE_MODE: &str =
    "Mode: grill interactively, one question at a time. Switch when the human
asks:";

const AGREED: &str = "When the human agrees the outcome, ";
const GRILL_PUSH: &str = "push the branch as @ACCOUNT@:
  `@GH_TOKEN@ git -c credential.helper= -c credential.helper='!gh auth git-credential' push -u origin HEAD`.@HTTPS_ONLY@
  Open a PR with `@GH_TOKEN@ gh pr create --repo @OWNER_REPO@ --base @BRANCH@ --head {branch} --assignee @ACCOUNT@ --title \"<title>\" --body \"<summary>\"`";
const GITHUB_GRILL_READ: &str = "the issue and every comment:
`@GH_TOKEN@ gh issue view {number} --repo @OWNER_REPO@ --comments`.";
const GITHUB_GRILL_CLAIM: &str =
    "@GRILL_CLAIM_CHECK@`@GH_TOKEN@ gh issue comment {number} --repo @OWNER_REPO@ --body \"claimed by {name}\"`,
then `@GH_TOKEN@ gh issue edit {number} --repo @OWNER_REPO@ --add-assignee @ACCOUNT@`.";
const GITHUB_GRILL_HAND_IN: &str = "When the human agrees the outcome, @GRILL_PUSH@,
  the body ending with the line `Closes #{number}`.";
const LOCAL_GRILL_READ: &str = "{path} in full, comments
included. The issue is a markdown file in the repo; its `Status:` line near
the top holds its triage state, and comments go under a `## Comments`
heading at the bottom.";
const LOCAL_GRILL_CLAIM: &str = "set its `Status:` line to
`claimed`, append `claimed by {name}` under `## Comments` (adding the heading
if it's missing), and commit.";
const LOCAL_GRILL_RESOLVE: &str =
    "When the human agrees the outcome, set {path}'s `Status:` line to
  `resolved`, append a one-line summary under `## Comments` and commit, so
  the issue closes when your branch merges. Then";
const LOCAL_GRILL_PR: &str = "@GRILL_PUSH@.";
const LOCAL_GRILL_PUSH: &str = "push the branch with
  `git push -u origin HEAD`. Open no pull request; the human merges the
  branch into @BRANCH@.";
const OTHER_GRILL_READ: &str = "task {number} and every comment on it. (fill in)";
const OTHER_GRILL_CLAIM: &str = "comment `claimed by {name}` on task {number}. (fill in)";
const OTHER_GRILL_PR: &str = "When the human agrees the outcome, @GRILL_PUSH@.
  Link it on task {number}, so the task closes when the PR merges. (fill in)";
const OTHER_GRILL_PUSH: &str = "When the human agrees the outcome, push the branch with
  `git push -u origin HEAD`, open no pull request, and hand it in on task
  {number}, so the task closes when the human merges it into @BRANCH@. (fill in)";

const GITHUB_GROOM_READ: &str =
    "with `@GH_TOKEN@ gh issue view <n> --repo @OWNER_REPO@ --comments`";
const GITHUB_GROOM_FORMS: &str = "\
Keep `<what's missing>` inside its single quotes, writing any `'` in it as `'\\''` and escaping
nothing else:
- mark ready: `@GH_TOKEN@ gh issue edit <n> --repo @OWNER_REPO@ --add-label @READY_FOR_AGENT@`
- needs spec: `@GH_TOKEN@ gh issue comment <n> --repo @OWNER_REPO@ --body '<what's missing>'`
- close: `@GH_TOKEN@ gh issue close <n> --repo @OWNER_REPO@ --reason \"not planned\"  # <reason>`";
const GITHUB_GROOM_NEVER: &str = "Never add @READY_FOR_AGENT@, close or move an issue, or add or remove @NEEDS_INFO@ or blocked.";
const LOCAL_GROOM_READ: &str = "issue file at the path it prints";
pub(crate) const LOCAL_GROOM_QUOTES: &str = "\
Keep each `<path>`
and `<what's missing>` inside its single quotes, writing any `'` in it as `'\\''` and escaping nothing else:";
pub(crate) const LOCAL_GROOM_NEEDS_SPEC: &str = "(grep -q '^## Comments' '<path>' || printf '\\n## Comments\\n' >> '<path>') && printf '\\n%s\\n' '<what's missing>' >> '<path>' && git commit -qm 'Comment on <path>' -- '<path>'";
const LOCAL_GROOM_FORMS: &str = "\
Start each command with `cd @CHECKOUT@ && ([ \"$(git branch --show-current)\" = @BRANCH@ ] && git pull -q --ff-only origin @BRANCH@ && [ -z \"$(git rev-list origin/@BRANCH@..HEAD)\" ] && git diff --quiet HEAD -- '<path>' || (echo 'not run: check out @BRANCH@ with no unpushed commits or edits to <path>' >&2; false)) && `
and end it, before any `# <reason>`, with ` && git push -q origin HEAD:@BRANCH@`, so it commits only
its own edit, on an up-to-date @BRANCH@ with nothing unpushed. @GROOM_QUOTES@
- mark ready: `(cp -p '<path>' '<path>.tmp' && awk -v BINMODE=3 -v value=' @READY_FOR_AGENT@' @STATUS_AWK@) && git commit -qm 'Mark <path> ready' -- '<path>'`
- needs spec: `@NEEDS_SPEC@`
- close: `(cp -p '<path>' '<path>.tmp' && awk -v BINMODE=3 -v value=' closed' -v replace=1 @STATUS_AWK@) && git commit -qm 'Close <path>' -- '<path>'  # <reason>`";
/// Sets the first Status line above `## Comments` (appending one when there is
/// none) to `value`, or appends `value` to it; POSIX awk, CRLF kept. `BINMODE=3`
/// keeps the `\r`: Git for Windows' gawk reads text mode and drops it. Every form
/// must put `cp -p '<path>' '<path>.tmp' &&` before it, so the `mv` back keeps the
/// mode and a failure, which removes `<path>.tmp`, never leaves `<path>` half-written.
/// The `mv` replaces the inode: a symlink or hard link becomes a plain file owned
/// by the groomer, accepted for issue files.
const LOCAL_STATUS_AWK: &str = r#"'{ line = tolower($0); cr = sub(/\r$/, "", line) ? "\r" : "" } !done && line ~ /^#+[ \t]*comments[ \t]*$/ { print "Status:" value cr; print cr; done = 1 } !done && line ~ /^[ \t*_]*status[ \t*_]*:/ { done = 1; if (replace) match(line, /^[ \t*_]*status[ \t*_]*:[*_]*/); else RLENGTH = length(line); $0 = substr($0, 1, RLENGTH) value cr } { print } END { if (!done) { print cr; print "Status:" value cr } }' '<path>' > '<path>.tmp' && mv '<path>.tmp' '<path>' || { rm -f '<path>.tmp'; false; }"#;
const LOCAL_GROOM_NEVER: &str = "Never change a Status: line, which marks a task ready, closes it and holds @NEEDS_INFO@ and\nblocked, and commit nothing.";
const OTHER_GROOM_READ: &str = "with the tracker's own command (fill in)";
const OTHER_GROOM_FORMS: &str = "\
- mark ready: (fill in)
- needs spec, a comment saying what's missing: (fill in)
- close: (fill in)";
const OTHER_GROOM_NEVER: &str =
    "Never mark a task ready, close or move one, or add or remove @NEEDS_INFO@ or blocked.";

const LOCAL_GH_NOTE: &str = "\nRun every gh command as @ACCOUNT@, prefixed with
`@GH_TOKEN@` as in the commands below.
";
const LOCAL_PR_HAND_IN: &str = "6. Push the branch as @ACCOUNT@:
   `@GH_TOKEN@ git -c credential.helper= -c credential.helper='!gh auth git-credential' push -u origin HEAD`.@HTTPS_ONLY@
   Open a PR with `@GH_TOKEN@ gh pr create --repo @OWNER_REPO@ --base @BRANCH@ --head {branch} --assignee @ACCOUNT@ --title \"<title>\" --body \"<summary>\"`.";
const LOCAL_PUSH_HAND_IN: &str =
    "6. Push the branch with `git push -u origin HEAD`. Open no pull request;
   the human merges the branch into @BRANCH@.";
const LEAD_GH: &str = "Run every gh command as @ACCOUNT@, prefixed with
`GH_TOKEN=$(gh auth token --user @ACCOUNT@)`. ";
const LEAD_GH_CREDENTIALS: &str = "Your gh already runs on the herd's own token, so
run gh commands as they are, with no `GH_TOKEN=` prefix. ";
const LEAD_ON_MERGED: &str = "On `<member> merged`, run `loopherd feed {herd}`,
   which retires it once its issue is closed.";
const LEAD_ON_BRANCH_MERGED: &str = "No `<member> merged` line comes, as the herd
   has no merged check: once a worker's branch merges, run `loopherd feed {herd}`,
   which retires it once its issue is closed.";
const LEAD_PR_GRILL_LAND: &str = "Hand its PR to
`loopherd land <n> <full head sha>` with the head its `done` was sent on, then
end your turn. land waits for its checks, then merges it with merge on, or asks
the human with it off; run the after-merge steps once it merges. If land wakes
you with a failing check or a conflict, send that to the grill with
`loopherd tell`, but only after its `done`: your broker refuses it before then,
as a tell replaces what the human may be typing there. Where land refuses
because it runs on Windows, read the checks and merge, or ask, yourself.";
const LEAD_BRANCH_GRILL_LAND: &str = "With merge on, merge it as you
would a worker's once its checks pass and it merges cleanly, then run the
after-merge steps. Send a failing check or a conflict back to the grill with
`loopherd tell`, as for a worker, but only after its `done`: your broker
refuses it before then, as a tell replaces what the human may be typing there.
With merge off, relay it as a merge question.
Its merge line takes the head whose checks you read, as it had no reviewer.";
const LEAD_PR_MERGE_ASK: &str = "With merge off, a merge question carries the PR
link, any PR that must merge first, and the line
`! GH_TOKEN=$(gh auth token --user @ACCOUNT@) gh pr merge <n> --repo @OWNER_REPO@ @MERGE_METHOD@ --match-head-commit <full sha>`
for the head your reviewer verified. Single-quote that question ('...', not
\"...\"): double quotes run the $(...) and leak the token.";
const LEAD_PR_MERGE_ASK_CREDENTIALS: &str = "With merge off, a merge question carries
the PR link, any PR that must merge first, and the full sha of the head your
reviewer verified. Your token can't merge, so the human merges from their own
terminal: `gh pr merge <n> --repo @OWNER_REPO@ @MERGE_METHOD@ --admin --match-head-commit <full sha>`.";
const OTHER_PR_HAND_IN: &str = "5. Push the branch as @ACCOUNT@:
   `@GH_TOKEN@ git -c credential.helper= -c credential.helper='!gh auth git-credential' push -u origin HEAD`.@HTTPS_ONLY@
   Then open a pull request into @BRANCH@ with `@GH_TOKEN@ gh pr create --repo @OWNER_REPO@ --base @BRANCH@ --head {branch} --assignee @ACCOUNT@ --title \"<title>\" --body \"<summary>\"`.
   Link it on task {number}, so the task closes when the PR merges. (fill in)";
const OTHER_PUSH_HAND_IN: &str =
    "5. Push the branch with `git push -u origin HEAD`, open no pull request, and hand it
   in on task {number}, so the task closes when the human merges it into @BRANCH@. (fill in)";
/// Marks what the human fills for a tracker init has no snippets for.
const FILL_IN: &str = "Fill in from docs/agents/issue-tracker.md";
const LEAD_BRANCH_MERGE_ASK: &str = "With merge off, a merge question carries the
branch, any branch that must merge first, and the full sha of the head your
reviewer verified.";

const NO_MERGED: &str =
    "without GitHub the herd has no merged check, so after_merge never runs for its members";
const NO_MERGED_NOTE: &str =
    "Without GitHub it has no merged check, so after_merge never runs for its members.\n";

pub struct Request<'a> {
    pub dir: &'a Path,
    pub herd: Option<&'a str>,
    /// What each member's name starts with; the herd name's initials when unset.
    pub member_prefix: Option<&'a str>,
    /// Empty to take the ones suggested by the repo's build files.
    pub checks: &'a [String],
    pub gh_account: Option<&'a str>,
    /// `<owner>/<name>`, for an origin init can't read as GitHub.
    pub github: Option<&'a str>,
    /// Writes a local-tracker herd without GitHub even when origin is GitHub.
    pub no_github: bool,
    /// The tracker to record when the repo has no tracker doc.
    pub tracker: Option<Tracker>,
    pub max: Option<u64>,
    pub lead: Option<bool>,
    pub merge_guard: Option<MergeGuard>,
    /// Tokens or a percentage of the window, as the human gave it.
    pub context_limit: Option<String>,
    /// Templates to add without asking.
    pub with: &'a [Template],
    /// Herds whose lead is running, for a re-run's migration offers.
    pub running_leads: &'a BTreeSet<String>,
    pub members: &'a dyn herd::Members,
    /// Fails for a name this machine follows a herd of on an authority (D508).
    pub followed: &'a dyn Fn(&str) -> Result<()>,
    /// Told a new herd's name once init is about to write its files.
    pub writing: &'a dyn Fn(&str) -> Result<()>,
}

#[derive(Clone, Copy, PartialEq)]
enum MergeMethod {
    Squash,
    Merge,
}

impl MergeMethod {
    fn flag(self) -> &'static str {
        match self {
            MergeMethod::Squash => "--squash",
            MergeMethod::Merge => "--merge",
        }
    }
}

/// The method `slug` allows when it allows only squash or only merge commits;
/// else, both allowed or unreadable (`token` the error getting one), the
/// human's pick, squash by default, which off a terminal is noted on stderr.
fn merge_method(
    slug: &str,
    token: std::result::Result<&str, &str>,
    ask: &ask::Asker,
) -> Result<MergeMethod> {
    let unreadable = format!("init can't read which merge methods {slug} allows");
    let with_first_line = |error: &str| match error.lines().map(str::trim).find(|l| !l.is_empty()) {
        Some(first) => format!("{unreadable}: {first}"),
        None => format!("{unreadable}."),
    };
    let args = [
        "repo",
        "view",
        slug,
        "--json",
        "squashMergeAllowed,mergeCommitAllowed",
        "--jq",
        "[.squashMergeAllowed, .mergeCommitAllowed] | map(tostring) | join(\" \")",
    ];
    let why = match token.map(|token| gh_output(Some(token), &args)) {
        Ok(Ok(output)) if output.status.success() => {
            match String::from_utf8_lossy(&output.stdout).trim() {
                "true false" => return Ok(MergeMethod::Squash),
                "false true" => return Ok(MergeMethod::Merge),
                "true true" => format!("{slug} allows squash and merge commits."),
                _ => format!("{unreadable}."),
            }
        }
        Ok(Ok(output)) => with_first_line(&String::from_utf8_lossy(&output.stderr)),
        Ok(Err(err)) => with_first_line(&err.to_string()),
        Err(token_error) => with_first_line(token_error),
    };
    if !ask.terminal {
        eprintln!("{why} Off a terminal, the lead's merge line takes --squash.");
        return Ok(MergeMethod::Squash);
    }
    ask.value(
        "Merge method",
        &format!("{why}\n{}", explain::MERGE_METHOD),
        None,
        Some("squash"),
        "",
        |answer| match answer {
            "squash" => Ok(MergeMethod::Squash),
            "merge" => Ok(MergeMethod::Merge),
            other => bail!("answer squash or merge, not {other:?}"),
        },
    )
}

/// A template init offers beyond the herd's own, asked on a terminal.
#[derive(Clone, Copy, PartialEq, clap::ValueEnum)]
pub enum Template {
    Groom,
    Wayfinding,
    GrillBatch,
}

#[derive(Clone)]
struct GitHub {
    /// `<owner>/<name>`.
    slug: String,
    account: String,
    token: String,
}

/// What init writes, settled from flags, inferred values and, on a
/// terminal, the human's answers.
#[derive(Clone)]
struct Herd {
    repo: PathBuf,
    name: String,
    member_prefix: MemberPrefix,
    github: Option<GitHub>,
    tracker: tracker::Tracker,
    branch: String,
    checks: Vec<String>,
    max: u64,
    lead: bool,
    /// The lead's switch lines, from `[lead_defaults]`.
    switches: String,
    /// The `[lead_defaults]` switches answered here, which init writes to config.toml.
    new_lead_defaults: Vec<(&'static str, bool)>,
    /// How a lead with merge off is kept from merging; `None` with merge on.
    merge_guard: Option<MergeGuard>,
    /// How the lead's merge line merges a PR.
    merge_method: MergeMethod,
    context_limit: Option<Limit>,
    /// The limit that applies when `context_limit` is unset.
    config_limit: String,
    docs: Vec<agents::Doc>,
    /// What the human writes in the repo that init wouldn't.
    agents_steps: Vec<String>,
    groom: bool,
    /// Whether it has the attended grill template; only a herd from before it lacks one.
    grill: bool,
    /// Routes the queue's wayfinding tasks to their own template.
    wayfinding: bool,
    /// Routes the queue's batch grills to their own template.
    grill_batch: bool,
    /// Each recorded template the herd's name leaves no room for, with why.
    dropped: Vec<(&'static str, String)>,
    /// Whether unlabeled issues feed it (D280); `None` for a herd init wrote
    /// before herd labels, which it renders as it was.
    default: Option<bool>,
    /// Whether its prompts name the gh account itself, as init wrote them
    /// before `{gh_account}` (D350), which it renders as it was.
    literal_account: bool,
    /// Whether its merged checks print no PR numbers, as init wrote them
    /// before D471, which it renders as they were.
    unnamed_merges: bool,
}

/// Writes the herd file, its lead and grill prompts and creates missing labels,
/// returning what it did and the next steps. Refuses, changing nothing,
/// when any of them exists. On a terminal it asks for each value, showing
/// what it inferred, and confirms before writing.
pub fn init(paths: &Paths, req: Request) -> Result<Vec<String>> {
    let ask = ask::Asker {
        terminal: ask::interactive(),
    };
    let no_github = req.no_github;
    let repo = ask_repo(req.dir, &ask)?;
    if let Some(name) = rerun_of(paths, &repo, req.herd)? {
        return rerun::rerun(paths, repo, name, req, &ask);
    }
    let writing = req.writing;
    let herd = settle(paths, repo, req, &ask, Mode::Write)?;
    if ask.terminal {
        eprint!("{}", summary(&herd));
    } else if herd.github.is_none() {
        eprintln!("warning: {NO_MERGED}");
        if !no_github && has_origin(&herd.repo) {
            eprintln!(
                "note: if origin is GitHub behind an ssh host alias, pass --repo <owner>/<name> \
                 to keep the merged check"
            );
        }
    }
    if herd.default == Some(false) {
        eprintln!("{}", non_default_note(paths, &herd)?);
    }
    if ask.terminal && !ask.yes("Write this herd?", "", None, true)? {
        bail!("nothing written");
    }
    write(paths, herd, writing)
}

fn non_default_note(paths: &Paths, herd: &Herd) -> Result<String> {
    let others = herds_running(paths, &herd.repo)?;
    let (herds, run) = match others.len() {
        1 => ("herd", "runs"),
        _ => ("herds", "run"),
    };
    let task = match herd.tracker.kind {
        tracker::Kind::Other => "tasks",
        _ => "issues",
    };
    Ok(format!(
        "note: {herds} {} already {run} this repo, so {name} isn't its default herd \
         (default = false): only {task} labelled herd:{name} will feed it",
        and_list(&others),
        name = herd.name
    ))
}

/// A unified diff from each file init wrote to what it would write now, `None`
/// when they match. Asks nothing and changes nothing; an absent file diffs
/// from empty.
pub fn diff(paths: &Paths, req: Request) -> Result<Option<String>> {
    let ask = ask::Asker { terminal: false };
    let repo = ask_repo(req.dir, &ask)?;
    let herd = settle(paths, repo, req, &ask, Mode::Diff)?;
    for (template, why) in &herd.dropped {
        eprintln!("note: dropping [template.{template}] from the diff: {why}");
    }
    let mut files = rendered(paths, &herd)?.files;
    for doc in &herd.docs {
        let path = herd.repo.join(doc.path);
        let text = match doc.append {
            true => tracker::read(&path)?.unwrap_or_default() + &doc.text,
            false => doc.text.clone(),
        };
        files.push((path, text));
    }
    let mut out = String::new();
    for (path, now) in files {
        let was = tracker::read(&path)?;
        let shown = path.display().to_string();
        let old_name = match was {
            Some(_) => shown.as_str(),
            None => "/dev/null",
        };
        let was = was.unwrap_or_default();
        if was == now {
            continue;
        }
        let text = similar::TextDiff::from_lines(&was, &now);
        out.push_str(
            &text
                .unified_diff()
                .header(old_name, &format!("{shown} (init now)"))
                .to_string(),
        );
    }
    Ok((!out.is_empty()).then_some(out))
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Write,
    /// Renders over the herd's existing files rather than refusing them.
    Diff,
}

fn ask_repo(dir: &Path, ask: &ask::Asker) -> Result<PathBuf> {
    let here = checkout_root(dir).with_context(|| {
        format!(
            "can't read a git repo at {}; run init inside one",
            dir.display()
        )
    })?;
    ask.value(
        "Repo",
        explain::REPO,
        None,
        Some(&here.to_string_lossy()),
        "",
        |answer| {
            checkout_root(Path::new(answer))
                .with_context(|| format!("can't read a git repo at {answer}"))
        },
    )
}

/// The herd init re-runs on: the one `--herd` names among those that run
/// `repo`, else the only one. A `--herd` naming none of them gets a new herd.
fn rerun_of(paths: &Paths, repo: &Path, given: Option<&str>) -> Result<Option<String>> {
    let running = herds_running(paths, repo)?;
    match given {
        Some(given) if running.iter().any(|name| name == given) => Ok(Some(given.to_string())),
        Some(given) => {
            refuse_other_repo(paths, given, repo)?;
            Ok(None)
        }
        None => one_running(running, repo),
    }
}

fn one_running(running: Vec<String>, repo: &Path) -> Result<Option<String>> {
    match running.as_slice() {
        [] | [_] => Ok(running.into_iter().next()),
        several => bail!(
            "herds {} run {}; pass --herd <name> to pick one",
            and_list(several),
            repo.display()
        ),
    }
}

fn settle(
    paths: &Paths,
    repo: PathBuf,
    req: Request,
    ask: &ask::Asker,
    mode: Mode,
) -> Result<Herd> {
    let inferred = match mode {
        // A named herd needs no inference, so another herd's unreadable file can't stop it.
        Mode::Diff if req.herd.is_none() => herd_running(paths, &repo)?,
        _ => None,
    }
    .or_else(|| repo.file_name().map(|n| n.to_string_lossy().into_owned()));
    let name = ask.value(
        "Herd name",
        explain::HERD_NAME,
        req.herd,
        inferred.as_deref(),
        "the repo has no directory name; pass --herd",
        |name| {
            let name = herd_name(name)?;
            match mode {
                Mode::Write => {
                    (req.followed)(&name)?;
                    refuse_taken_name(paths, &name, &repo)?
                }
                Mode::Diff => refuse_other_repo(paths, &name, &repo)?,
            }
            Ok(name)
        },
    )?;
    let recorded = match mode {
        Mode::Diff => Recorded::read(paths, &name),
        Mode::Write => None,
    };
    let member_prefix = match (&recorded, req.member_prefix) {
        (Some(recorded), None) => recorded.member_prefix.clone(),
        (_, given) => ask.value(
            "Member prefix",
            explain::MEMBER_PREFIX,
            given,
            Some(&member_prefix::default(&name)),
            "",
            |prefix| match member_prefix::parse(paths, &name, prefix) {
                Err(e) if !ask.terminal => bail!("{e:#}; pass another --member-prefix"),
                parsed => parsed,
            },
        )?,
    };
    let batch_file = grill_batch_file(paths, &name);
    if mode == Mode::Write && req.with.contains(&Template::GrillBatch) {
        refuse_grill_batch_prompt(paths, &batch_file)?;
    }
    let herd_file = paths.definitions.location(&name)?;
    let choice = match req.tracker {
        None if mode == Mode::Diff
            && tracker::read(&repo.join(tracker::TRACKER_DOC))?.is_none() =>
        {
            Some(Tracker::GitHub)
        }
        choice => choice,
    };
    let mut tracker = tracker::resolve(&repo, choice)?;
    for (role, cell) in &tracker.labels.unmapped {
        eprintln!(
            "note: {} maps {role} to {cell:?}, which isn't one label, so init writes {} where \
             that label goes",
            tracker::LABELS_DOC,
            tracker::UNMAPPED
        );
    }
    if tracker.kind == tracker::Kind::Local && !has_origin(&repo) {
        bail!(
            "{} has no origin remote; a herd's members branch from origin and push to it, \
             so add one",
            repo.display()
        );
    }
    let origin = github_repo(&repo).map(|(owner, name)| format!("{owner}/{name}"));
    let parse_slug = |slug: &str| match slug.split_once('/') {
        Some((owner, name)) if is_github_name(owner) && is_github_name(name) => {
            Ok((owner.to_string(), name.to_string()))
        }
        _ => bail!("--repo {slug:?} is not <owner>/<name>"),
    };
    let recorded_github = recorded.as_ref().and_then(|r| r.github.as_deref());
    if req.no_github && tracker.kind != tracker::Kind::Local {
        // A tracker read from the repo's doc writes no doc of its own.
        bail!(match tracker.writes.is_empty() {
            false => "--no-github goes with --tracker local".to_string(),
            true => format!(
                "--no-github needs a local tracker, and {} names another",
                tracker::TRACKER_DOC
            ),
        });
    }
    let recorded_no_github =
        tracker.kind == tracker::Kind::Local && recorded.as_ref().is_some_and(|r| !r.has_merged);
    let slug_or_none = |slug: &str| match slug {
        "" => Ok(None),
        slug => parse_slug(slug).map(Some),
    };
    // Only a GitHub tracker needs GitHub; the others use it only for PRs.
    let github = match (&origin, tracker.kind) {
        _ if req.no_github || (recorded_no_github && req.github.is_none()) => None,
        (Err(_), tracker::Kind::Local | tracker::Kind::Other) => ask.value(
            "GitHub repo (owner/name); Enter for none",
            explain::github(tracker.kind),
            req.github,
            Some(recorded_github.unwrap_or("")),
            "",
            slug_or_none,
        )?,
        (Ok(origin), tracker::Kind::Local) if ask.terminal && req.gh_account.is_none() => ask
            .value(
                &format!("GitHub repo (owner/name, origin is {origin}); Enter for none"),
                explain::github(tracker.kind),
                req.github,
                Some(""),
                "",
                slug_or_none,
            )?,
        // Off a terminal, a GitHub origin keeps its merged check unless --no-github.
        _ => Some(
            ask.value(
                "GitHub repo (owner/name)",
                explain::github(tracker.kind),
                req.github,
                recorded_github.or(origin.as_ref().ok().map(String::as_str)),
                &origin
                    .as_ref()
                    .err()
                    .map(|e| e.to_string())
                    .unwrap_or_default(),
                parse_slug,
            )?,
        ),
    };
    if github.is_none() && req.gh_account.is_some() {
        bail!("--gh-account needs a GitHub repo; pass --repo <owner>/<name> or drop it");
    }
    for check in req.checks {
        prompt_text(check)?;
    }
    if lead_defaults(paths)?.merge && req.merge_guard.is_some() {
        bail!("{MERGE_ON_GUARDED}");
    }

    let recorded_checks = recorded.as_ref().map(|r| r.checks.as_slice());
    let given = match req.checks {
        [] => recorded_checks.unwrap_or_default(),
        given => given,
    };
    let checks = match given {
        [] => {
            let suggested = suggested_checks(&repo);
            if suggested.is_empty() && !ask.terminal {
                bail!("no checks found in Cargo.toml or package.json; pass --check <cmd>");
            }
            checks(given, &suggested, ask)?
        }
        given => given.to_vec(),
    };
    let max = ask_max(ask, req.max.or(recorded.as_ref().and_then(|r| r.max)), "3")?;
    let lead_file = lead_file(paths, &name);
    let lead = loop {
        let lead = ask.yes(
            "Give the herd a lead, a member that feeds, watches and verifies its workers?",
            explain::LEAD,
            req.lead,
            recorded.as_ref().is_none_or(|r| r.lead),
        )?;
        if !lead || mode == Mode::Diff || !paths.definitions.has_prompt(prompt_file(&lead_file)) {
            break lead;
        }
        let refusal = format!(
            "{} already exists; init never replaces a lead prompt",
            lead_file.display()
        );
        match ask.terminal {
            true => eprintln!("{refusal}; answer n or remove it"),
            false => bail!("{refusal}; pass --no-lead to write the herd without a lead"),
        }
    };
    let (new_lead_defaults, defaults) = match lead {
        true => asked_lead_defaults(paths, ask, req.merge_guard)?,
        false => (vec![], lead_defaults(paths)?),
    };
    let merge_guard = match lead && !defaults.merge {
        true => Some(merge_guard(
            ask,
            req.merge_guard,
            recorded.as_ref().and_then(|r| r.merge_guard),
        )?),
        false => None,
    };
    if merge_guard == Some(MergeGuard::Credentials) && github.is_none() {
        bail!(
            "merge_guard = \"credentials\" needs the herd's repo on GitHub; pass --repo <owner>/<name>"
        );
    }
    let (context_limit, config_limit) = ask_context_limit(
        paths,
        ask,
        req.context_limit.clone().or(recorded
            .as_ref()
            .and_then(|r| r.context_limit)
            .map(|l| l.to_string())),
        "",
    )?;
    let github = match github {
        Some((owner, name)) => {
            let account = account(&owner, req.gh_account, ask)?;
            let token = gh(None, &["auth", "token", "--user", &account])?
                .trim()
                .to_string();
            Some(GitHub {
                slug: format!("{owner}/{name}"),
                account,
                token,
            })
        }
        None => None,
    };
    let branch = match &github {
        Some(github) => gh(
            Some(&github.token),
            &[
                "repo",
                "view",
                &github.slug,
                "--json",
                "defaultBranchRef",
                "--jq",
                ".defaultBranchRef.name // \"\"",
            ],
        )?,
        None if tracker.kind == tracker::Kind::Local => {
            let branch = crate::worktree::default_branch(&repo)?;
            branch
                .strip_prefix("origin/")
                .unwrap_or(&branch)
                .to_string()
        }
        None => match origin_head(&repo)? {
            Some(branch) => branch,
            None => {
                let recorded = recorded.as_ref().and_then(|r| r.branch.clone());
                match recorded.or(symbolic_ref(&repo, "HEAD")?) {
                    Some(branch) => {
                        if mode == Mode::Write {
                            eprintln!(
                                "origin/HEAD isn't set, so the default branch is the checked-out \
                                 {branch}; `git remote set-head origin <branch>` sets it."
                            );
                        }
                        branch
                    }
                    None => String::new(),
                }
            }
        },
    };
    let unknown_branch = format!(
        "can't tell {}'s default branch: origin/HEAD isn't set and HEAD is detached; \
         check out the default branch or run `git remote set-head origin <branch>`",
        repo.display()
    );
    let default_branch = match branch.trim() {
        "" => match &github {
            Some(github) => bail!(
                "{} has no default branch yet; push a first commit",
                github.slug
            ),
            None if tracker.kind == tracker::Kind::Local => {
                bail!("can't tell {}'s default branch from origin", repo.display())
            }
            None => None,
        },
        branch => Some(branch),
    };
    let branch = ask.value(
        "Default branch",
        explain::DEFAULT_BRANCH,
        None,
        default_branch,
        match default_branch {
            Some(_) => "",
            None => &unknown_branch,
        },
        parse_branch,
    )?;
    let merge_method = match (&github, lead) {
        (Some(github), true) => merge_method(&github.slug, Ok(&github.token), ask)?,
        _ => MergeMethod::Squash,
    };
    let groom_name_fits = crate::spawn::validate_name(&format!("groom-{name}")).is_ok();
    let no_groom_room = format!(
        "the herd name {name} leaves no room for its groom member's name, groom-{name}, \
         in 32 characters; a herd with groom takes a name of at most 26"
    );
    let with_groom = req.with.contains(&Template::Groom);
    if with_groom && !groom_name_fits {
        bail!("{no_groom_room}");
    }
    if ask.terminal && !groom_name_fits {
        eprintln!("No groom template: {no_groom_room}.");
    }
    let mut dropped = Vec::new();
    if !groom_name_fits && recorded.as_ref().is_some_and(|r| r.groom) {
        dropped.push(("groom", no_groom_room));
    }
    let groom = groom_name_fits
        && ask.yes(
            "Add a groom template, to triage unready tasks when the herd runs low?",
            explain::GROOM,
            with_groom.then_some(true),
            ask.terminal || recorded.as_ref().is_some_and(|r| r.groom),
        )?;
    // A local source cuts each id to fit; elsewhere the name must hold a 6-digit number.
    let no_room = |template, role| match tracker.kind {
        tracker::Kind::Local => None,
        _ => member_prefix.no_room(&name, template, role),
    };
    let no_wayfinding = no_room("wayfinding", "research");
    let with_wayfinding = req.with.contains(&Template::Wayfinding);
    if let Some(why) = &no_wayfinding {
        if with_wayfinding {
            bail!("{why}");
        }
        if recorded.as_ref().is_some_and(|r| r.wayfinding) {
            dropped.push(("wayfinding", why.clone()));
        }
    }
    let wayfinding = no_wayfinding.is_none()
        && ask.yes(
            "Add a wayfinding template, for research, domain and prototype tasks?",
            explain::WAYFINDING,
            with_wayfinding.then_some(true),
            ask.terminal || recorded.as_ref().is_some_and(|r| r.wayfinding),
        )?;
    let no_grill_batch = no_room("grill-batch", "grill-batch");
    let with_grill_batch = req.with.contains(&Template::GrillBatch);
    if let Some(why) = &no_grill_batch {
        if with_grill_batch {
            bail!("no grill-batch template: {why}");
        }
        if recorded.as_ref().is_some_and(|r| r.grill_batch) {
            dropped.push(("grill-batch", why.clone()));
        }
    }
    let grill_batch = no_grill_batch.is_none()
        && loop {
            let grill_batch = ask.yes(
                "Add a grill-batch template, so grilling tasks marked for batch mode run unattended?",
                explain::GRILL_BATCH,
                with_grill_batch.then_some(true),
                ask.terminal || recorded.as_ref().is_some_and(|r| r.grill_batch),
            )?;
            // `--with` refused it before any question.
            if !grill_batch || mode == Mode::Diff || with_grill_batch {
                break grill_batch;
            }
            match refuse_grill_batch_prompt(paths, &batch_file) {
                Ok(()) => break grill_batch,
                Err(refusal) if ask.terminal => eprintln!("{refusal}; answer n or remove it"),
                Err(refusal) => return Err(refusal),
            }
        };
    let default = match &recorded {
        Some(recorded) => recorded.default,
        None => {
            let others: Vec<String> = herds_running(paths, &repo)?
                .into_iter()
                .filter(|other| *other != name)
                .collect();
            if let Some(old) = others
                .iter()
                .find(|other| Recorded::read(paths, other).is_none_or(|r| r.default.is_none()))
            {
                bail!(
                    "herd {old}, written before herd: labels, feeds every issue on {}, so a \
                     second herd would race it; set `default = true` in {}, take the \
                     herd-label filter and claim check `loopherd init --herd {old} --diff` \
                     then shows into it, and run this again",
                    repo.display(),
                    paths.definitions.location(old)?.display()
                );
            }
            if tracker.kind == tracker::Kind::GitHub {
                refuse_unfiltered_herd(paths, &others, &repo)?;
            }
            Some(others.is_empty())
        }
    };
    if default == Some(false) && tracker.kind == tracker::Kind::Local {
        bail!(
            "{} already has a herd, and init writes herd: label filters only for GitHub \
             issues, so a second herd on its local tracker would race the first for them",
            repo.display()
        );
    }
    let relay = relay(
        github.as_ref().map(|github| {
            (
                github.account.as_str(),
                gh_token(&github.account, merge_guard),
            )
        }),
        "<branch>",
        "",
    );
    let sections = sections(
        tracker.kind,
        wayfinding,
        grill_batch,
        &tracker.labels.needs_info,
        &relay,
    );
    let tracker_docs = tracker
        .writes
        .drain(..)
        .map(|(path, mut text)| {
            if path == tracker::TRACKER_DOC {
                text.push_str(&sections);
            }
            agents::Doc::new(path, text)
        })
        .collect();
    let agents_herd = agents::Herd {
        account: github.as_ref().map(|g| g.account.as_str()),
        branch: &branch,
        checks: &checks,
        needs_info: &tracker.labels.needs_info,
        tracker: tracker.kind,
        sections: &sections,
    };
    let plan = agents::missing(&repo, &agents_herd, tracker_docs)?;
    let mut docs = plan.docs;
    match mode {
        Mode::Write => {
            for doc in docs.iter().filter(|doc| doc.append) {
                doc.refuse_unappendable(&repo)?;
            }
            let new_docs = docs.iter().filter(|doc| !doc.append);
            refuse_unwritable(
                [herd_file]
                    .into_iter()
                    .chain(lead.then(|| lead_file.clone()))
                    .chain(grill_batch.then(|| batch_file.clone()))
                    .chain(new_docs.map(|doc| repo.join(doc.path))),
            )?;
        }
        Mode::Diff => {
            docs.extend(tracker::built_in(&repo, &sections)?);
            docs.extend(agents::present(&repo, &agents_herd)?);
        }
    }
    Ok(Herd {
        repo,
        name,
        member_prefix,
        github,
        tracker,
        branch,
        checks,
        max,
        lead,
        switches: switch_lines(&defaults),
        new_lead_defaults,
        merge_guard,
        merge_method,
        context_limit,
        config_limit,
        docs,
        agents_steps: plan.steps,
        groom,
        grill: true,
        wayfinding,
        grill_batch,
        dropped,
        default,
        literal_account: recorded.as_ref().is_some_and(|r| r.literal_account),
        unnamed_merges: recorded.as_ref().is_some_and(|r| r.unnamed_merges),
    })
}

fn refuse_grill_batch_prompt(paths: &Paths, file: &Path) -> Result<()> {
    if paths.definitions.has_prompt(prompt_file(file)) {
        bail!(
            "{} already exists; init never replaces a grill-batch prompt",
            file.display()
        );
    }
    Ok(())
}

/// The workers' `context_limit`, Enter taking `default` and an empty answer
/// leaving it unset, with the text naming what applies when it is unset.
fn ask_context_limit(
    paths: &Paths,
    ask: &ask::Asker,
    given: Option<String>,
    default: &str,
) -> Result<(Option<Limit>, String)> {
    let config = paths.config_dir().join("config.toml");
    let config_file = crate::config::read(&config)?;
    let cap = crate::context::limit_cap(&config)?;
    let unset = config_file
        .default_context_limit
        .map_or(crate::context::DEFAULT_LIMIT, |limit| limit.of(cap.window));
    let window = match config_file.context_window {
        Some(_) => "config.toml's",
        None => "the largest known",
    };
    let config_limit = match config_file.default_context_limit {
        None if config_file.context_window.is_none() => {
            format!("the default {}", cap.limit.min(unset))
        }
        _ if unset > cap.limit => format!(
            "the cap of {} (80% of {window} {}-token context window)",
            cap.limit, cap.window
        ),
        Some(limit) => format!("config.toml's {limit}"),
        None => format!("the default {unset}"),
    };
    let context_limit = ask.value(
        &format!(
            "Workers' handoff limit in tokens or a percentage of the window (context_limit); \
             Enter leaves it unset, \
             so {config_limit} applies"
        ),
        explain::CONTEXT_LIMIT,
        given.as_deref(),
        Some(default),
        "",
        |limit| {
            if limit.is_empty() {
                return Ok(None);
            }
            let unchanged = limit == default;
            let limit = crate::context::limit("context_limit", limit)?;
            // A re-run keeps a herd's value that a later config.toml put over the cap.
            if unchanged {
                return Ok(Some(limit));
            }
            if limit.over_cap(cap.window) {
                bail!(
                    "context_limit {limit} is over {}, 80% of the {}-token context window",
                    cap.limit,
                    cap.window
                );
            }
            Ok(Some(limit))
        },
    )?;
    Ok((context_limit, config_limit))
}

fn ask_max(ask: &ask::Asker, given: Option<u64>, default: &str) -> Result<u64> {
    ask.value(
        "max, how many workers run at once",
        explain::MAX,
        given.map(|m| m.to_string()).as_deref(),
        Some(default),
        "",
        |max| match max.parse::<i64>() {
            Ok(max) if max > 0 => Ok(max as u64),
            Err(e) if *e.kind() == std::num::IntErrorKind::PosOverflow => {
                bail!("max {max} is too big; at most {}", i64::MAX)
            }
            _ => bail!("max must be a positive integer, got {max:?}"),
        },
    )
}

/// `[lead_defaults]` from config.toml, over loopherd's own defaults.
fn lead_defaults(paths: &Paths) -> Result<herd::Switches> {
    Ok(config_lead_defaults(paths)?.over(&Default::default()))
}

fn config_lead_defaults(paths: &Paths) -> Result<herd::SwitchValues> {
    Ok(crate::config::lead_defaults(&herd::config_file(paths))?.unwrap_or_default())
}

const MERGE_ON_GUARDED: &str =
    "--merge-guard is for a lead with merge off, and [lead_defaults] turns merge on";

/// On a terminal, the answers to each lead switch `[lead_defaults]` leaves
/// unset, off by default, for the caller to write; and the switches with them.
/// A merge guard `given` is for a lead with merge off, so merge isn't asked.
fn asked_lead_defaults(
    paths: &Paths,
    ask: &ask::Asker,
    given: Option<MergeGuard>,
) -> Result<(Vec<(&'static str, bool)>, herd::Switches)> {
    let mut layer = config_lead_defaults(paths)?;
    if given.is_some() && layer.over(&Default::default()).merge {
        bail!("{MERGE_ON_GUARDED}");
    }
    let mut answers = vec![];
    if ask.terminal {
        let mut unset = layer.unset();
        unset.retain(|&name| name != "merge" || given.is_none());
        let mut explanation = explain::LEAD_DEFAULTS;
        for (name, help) in crate::setup::SWITCH_HELP {
            if unset.contains(&name) {
                let question = format!("  {name}: {help} (off means you do it)?");
                answers.push((name, ask.yes(&question, explanation, None, false)?));
                explanation = "";
            }
        }
    }
    for &(name, on) in &answers {
        layer.set(name, on);
    }
    Ok((answers, layer.over(&Default::default())))
}

/// One `<switch> = <on>` line per switch, as the lead table holds them.
fn switch_lines(defaults: &herd::Switches) -> String {
    defaults
        .named()
        .map(|(name, on)| format!("{name} = {on}"))
        .join("\n")
}

/// Asks, on a terminal, how a lead with merge off is kept from merging.
fn merge_guard(
    ask: &ask::Asker,
    given: Option<MergeGuard>,
    recorded: Option<MergeGuard>,
) -> Result<MergeGuard> {
    if ask.terminal && given.is_none() {
        eprintln!("{MERGE_GUARD_HELP}");
    }
    let given = given.map(MergeGuard::name);
    let default = recorded.unwrap_or_default().name();
    ask.value(
        "merge_guard",
        "",
        given,
        Some(default),
        "",
        |answer| match answer.trim() {
            "hook" => Ok(MergeGuard::Hook),
            "credentials" => Ok(MergeGuard::Credentials),
            other => bail!("answer hook or credentials, not {other:?}"),
        },
    )
}

const MERGE_GUARD_HELP: &str = "The lead has merge off. How is it kept from merging?
  hook         Its tool hook refuses merges and force-pushes, but it holds your
               GitHub credentials, so a hijacked lead could get past it. You're
               told of every merge while it runs. Nothing to set up.
  credentials  It pushes with a deploy key and runs gh with a token that can't
               merge, rulesets stop merges and force-pushes on GitHub, and it
               can't read your credentials. Needs loopherd merge-guard <herd> and
               a token you make in GitHub's web UI, once per repo.";

fn parse_branch(branch: &str) -> Result<String> {
    if branch.contains(char::is_whitespace) {
        bail!("{branch:?} can't name a branch");
    }
    prompt_text(branch)?;
    // The herd's shell commands hold it unquoted.
    if branch.starts_with('-')
        || !branch
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/'))
    {
        bail!(
            "init takes a branch of letters, digits and - _ . / only, \
             not starting with -; got {branch:?}"
        );
    }
    Ok(branch.to_string())
}

/// The lead is lead-<herd>, which must match [a-z][a-z0-9_-]{0,31}.
fn herd_name(name: &str) -> Result<String> {
    let mut chars = name.chars();
    let valid = chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && name.len() <= 27
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-'));
    if !valid {
        bail!(
            "{name:?} can't name a herd: it needs a lowercase letter then at most 26 of \
             a-z, 0-9, _ and -, to name its lead; pass --herd <name>"
        );
    }
    Ok(name.to_string())
}

/// `given`, else `offered`: on a terminal kept, or each kept, dropped or
/// replaced, then others added.
fn checks(given: &[String], offered: &[String], ask: &ask::Asker) -> Result<Vec<String>> {
    if !given.is_empty() {
        return Ok(given.to_vec());
    }
    let suggested = offered.to_vec();
    if !ask.terminal {
        return Ok(suggested);
    }
    ask::explain(explain::CHECKS);
    if !suggested.is_empty() {
        eprintln!("Checks workers run before calling work done:");
        for check in &suggested {
            eprintln!("  {check}");
        }
        if ask.yes("Use these checks?", "", None, true)? {
            return Ok(suggested);
        }
        eprintln!("Enter keeps a check, - drops it, anything else replaces it.");
    }
    let mut checks = vec![];
    for check in &suggested {
        let kept = ask.value("Check", "", None, Some(check), "", |answer| match answer {
            "-" => Ok(None),
            answer => prompt_text(answer).map(|_| Some(answer.to_string())),
        })?;
        checks.extend(kept);
    }
    loop {
        let check = ask::line(match checks.is_empty() {
            true => "A check workers run before calling work done: ",
            false => "Another check (Enter when done): ",
        })?;
        match check.trim() {
            "" if checks.is_empty() => continue,
            "" => return Ok(checks),
            check => match prompt_text(check) {
                Ok(_) => checks.push(check.to_string()),
                Err(e) => eprintln!("{e:#}"),
            },
        }
    }
}

/// Cargo's checks for a Cargo.toml, and package.json's `lint` and `test` scripts.
fn suggested_checks(repo: &Path) -> Vec<String> {
    let mut checks = vec![];
    if repo.join("Cargo.toml").is_file() {
        checks.extend(
            [
                "cargo fmt --check",
                "cargo clippy --all-targets -- -D warnings",
                "cargo test",
            ]
            .map(String::from),
        );
    }
    let package = repo.join("package.json");
    let json = match fs::read_to_string(&package) {
        Ok(text) => serde_json::from_str::<serde_json::Value>(text.trim_start_matches('\u{feff}'))
            .map_err(anyhow::Error::from),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return checks,
        Err(e) => Err(e.into()),
    };
    let json = match json {
        Ok(json) => json,
        Err(e) => {
            eprintln!(
                "warning: can't read {}, so it suggests no checks: {e}",
                package.display()
            );
            return checks;
        }
    };
    if let Some(scripts) = json.get("scripts") {
        let script = |name| scripts.get(name).and_then(serde_json::Value::as_str);
        if script("lint").is_some() {
            checks.push("npm run lint".into());
        }
        // npm init's placeholder test script always fails.
        if script("test").is_some_and(|test| !test.contains("no test specified")) {
            checks.push("npm test".into());
        }
    }
    checks
}

fn summary(herd: &Herd) -> String {
    let mut also = vec![];
    if let Some(github) = &herd.github
        && herd.tracker.kind == tracker::Kind::GitHub
    {
        let herd_label = herd_label(herd);
        let names: Vec<&str> = wanted_labels(
            &herd.tracker.labels,
            herd_label.as_deref(),
            herd.wayfinding,
            herd.grill_batch,
        )
        .into_iter()
        .map(|(name, ..)| name)
        .collect();
        let (last, rest) = names.split_last().expect("at least four labels");
        also.push(format!(
            "creates the labels {} and {last} in {} where missing",
            rest.join(", "),
            github.slug
        ));
    }
    if !herd.docs.is_empty() {
        let docs: Vec<String> = herd.docs.iter().map(agents::Doc::planned).collect();
        also.push(format!(
            "writes {} in the repo, uncommitted",
            and_list(&docs)
        ));
    }
    if !herd.new_lead_defaults.is_empty() {
        also.push(format!(
            "sets the lead defaults in config.toml: {}",
            lead_default_list(&herd.new_lead_defaults)
        ));
    }
    let also = match also.is_empty() {
        true => String::new(),
        false => format!("Writing it also {}.\n", also.join(", and ")),
    };
    let limit = match herd.context_limit {
        Some(limit) => limit.to_string(),
        None => format!("unset, {} applies", herd.config_limit),
    };
    let branch = match &herd.github {
        Some(github) => format!(
            "GitHub  {} as {}, branch {}",
            github.slug, github.account, herd.branch
        ),
        None => format!("branch  {}", herd.branch),
    };
    let no_merged = match herd.github {
        Some(_) => "",
        None => NO_MERGED_NOTE,
    };
    format!(
        "\nHerd {name}:\n  repo    {repo}\n  members {prefix}-<n>\n  {branch}\n  \
         max     {max} workers at once\n  lead    {lead}\n  limit   {limit}\n  checks  {checks}\n  \
         groom   {groom}\n  wayfinding {wayfinding}\n  grill-batch {grill_batch}\n  \
         also    grill (attended)\n{also}{no_merged}",
        name = herd.name,
        prefix = herd.member_prefix.of(&herd.name),
        repo = herd.repo.display(),
        max = herd.max,
        lead = match (herd.lead, herd.merge_guard) {
            (false, _) => "no".to_string(),
            (true, None) => "yes".to_string(),
            (true, Some(guard)) => format!("yes, merge_guard {}", guard.name()),
        },
        checks = herd.checks.join("; "),
        groom = if herd.groom { "yes" } else { "no" },
        wayfinding = if herd.wayfinding { "yes" } else { "no" },
        grill_batch = if herd.grill_batch { "yes" } else { "no" },
    )
}

fn lead_default_list(switches: &[(&str, bool)]) -> String {
    switches
        .iter()
        .map(|(name, on)| format!("{name} = {on}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The lead prompt, when the herd has a lead, the grill prompt, then the herd file, each with its text.
fn rendered(paths: &Paths, herd: &Herd) -> Result<Rendered> {
    let Herd {
        repo,
        name,
        github,
        tracker,
        branch,
        ..
    } = herd;
    let herd_file = paths.definitions.location(name)?;
    let lead_file = lead_file(paths, name);
    let checks = herd
        .checks
        .iter()
        .map(|check| Ok(format!("   - `{}`", prompt_text(check)?)))
        .collect::<Result<Vec<_>>>()?
        .join("\n");
    let branch = prompt_text(branch)?;
    let repo_path = toml_string(&repo.to_string_lossy());
    let lead_prompt = toml_string(&prompt_name(paths, name, HerdPrompt::Lead));
    let max = herd.max.to_string();
    let context_limit = match herd.context_limit {
        Some(Limit::Tokens(tokens)) => format!("context_limit = {tokens}\n"),
        Some(percent) => format!("context_limit = \"{percent}\"\n"),
        None => String::new(),
    };
    let labels = &tracker.labels;
    let needs_info = prompt_text(&labels.needs_info)?;
    let (ready_for_agent_lc, needs_info_lc, ready_for_human_lc) = (
        labels.ready_for_agent.to_ascii_lowercase(),
        labels.needs_info.to_ascii_lowercase(),
        labels.ready_for_human.to_ascii_lowercase(),
    );
    // A fetch that loses a race to update origin/<branch> fails; its retry finds it current.
    let fetch = format!(
        "git fetch -q origin {branch} 2>/dev/null || git fetch -q origin {branch} || exit\n"
    );
    let git_ref = format!("origin/{branch}");
    let id_room = herd.member_prefix.id_room(name).to_string();
    let (slug, account) = match github {
        Some(github) => (github.slug.as_str(), github.account.as_str()),
        None => ("", ""),
    };
    let (task, lead_tasks) = match tracker.kind {
        tracker::Kind::Local => (
            "ready issue under .scratch/ in this repo".to_string(),
            format!(
                "Tasks are issue files under `.scratch/` on origin's {branch}. A \
                 worker's branch sets its issue's `Status:` line to `resolved`, so \
                 the issue closes when the branch merges."
            ),
        ),
        tracker::Kind::GitHub => (
            format!("ready GitHub issue in {slug}"),
            "Tasks are GitHub issues in @OWNER_REPO@. A worker opens a PR whose body \
             carries `Closes #<n>`, so its issue closes when the PR merges."
                .to_string(),
        ),
        tracker::Kind::Other => (
            format!("ready task in the tracker {}", tracker::TRACKER_DOC),
            format!(
                "Tasks come from the tracker {doc} describes. {FILL_IN}: how a \
                 worker's task closes when its @WORK@ merges. (fill in)",
                doc = tracker::TRACKER_DOC
            ),
        ),
    };
    let dir_name = repo.file_name().unwrap_or_default().to_string_lossy();
    let checkout_of = match github {
        Some(github) if tracker.kind != tracker::Kind::Other => github.slug.as_str(),
        _ => &dir_name,
    };
    let github_text = |github_text: &'static str, otherwise: &'static str| match github {
        Some(_) => github_text,
        None => otherwise,
    };
    let credentials = herd.merge_guard == Some(MergeGuard::Credentials);
    let token = gh_token(account, herd.merge_guard);
    let gh = format!("{token} gh");
    let (prompt_account, prompt_token) = prompt_account(herd, account);
    // The herd records its account in its own key, so its checks run as the host's (D388).
    let (check_token, gh_account_key) = match github {
        Some(github) if !herd.literal_account => (
            prompt_token.clone(),
            format!("gh_account = \"{}\"\n", github.account),
        ),
        _ => (template_text(&token), String::new()),
    };
    let switches = match herd.merge_guard {
        Some(MergeGuard::Credentials) => format!(
            "{}\nmerge_guard = \"credentials\"\n\n[worker]\n\
             # A credentials lead starts only while its workers are sandboxed.\n\
             sandbox = \"require\"",
            herd.switches
        ),
        Some(guard) => format!("{}\nmerge_guard = \"{}\"", herd.switches, guard.name()),
        None => herd.switches.clone(),
    };
    let declined = match herd.merge_method {
        MergeMethod::Merge => format!("declined = [\"{}\"]\n", herd::SQUASH_MERGE),
        MergeMethod::Squash => String::new(),
    };
    let https_only = member_https_only(herd, "   ");
    let mut values = vec![
        ("DECLINED", declined.as_str()),
        ("MERGE_METHOD", herd.merge_method.flag()),
        ("OWNER_REPO", slug),
        ("ACCOUNT", prompt_account),
        ("GH", &gh),
        ("CHECK_TOKEN", &check_token),
        ("GH_ACCOUNT_KEY", &gh_account_key),
        ("GH_TOKEN", &prompt_token),
        ("HTTPS_ONLY", &https_only),
        ("CHECKOUT_OF", checkout_of),
        ("HERD", name),
        ("REPO", &repo_path),
        ("BRANCH", &branch),
        ("CHECKS", &checks),
        ("MAX", &max),
        ("CONTEXT_LIMIT", &context_limit),
        ("LEAD_PROMPT", &lead_prompt),
        ("SWITCHES", &switches),
        ("READY_FOR_AGENT", &labels.ready_for_agent),
        ("NEEDS_INFO", &needs_info),
        ("READY_FOR_HUMAN", &labels.ready_for_human),
        ("NEEDS_INFO_LC", &needs_info_lc),
        ("READY_FOR_HUMAN_LC", &ready_for_human_lc),
        ("READY_FOR_AGENT_LC", &ready_for_agent_lc),
        ("FETCH", &fetch),
        ("REF", &git_ref),
        ("ID_ROOM", &id_room),
        ("ID_CUT_BY", herd.member_prefix.cut_by()),
        ("MEMBER_PREFIX", &herd.member_prefix.text),
        ("TASK", &task),
        ("FILL_IN", FILL_IN),
        ("HANDED_IN", github_text("PR link", "branch")),
        ("WORK", github_text("PR", "branch")),
    ];
    let claims = Claims {
        account: claimed(herd, account),
        bodies: claim_bodies(herd),
    };
    let rule: Vec<_> = herd_rule(name, herd.default, tracker.kind, &claims)
        .into_iter()
        .map(|(key, text)| (key, fill(&text, &values)))
        .collect();
    values.extend(rule.iter().map(|(key, text)| (*key, text.as_str())));
    let snippets = [
        ("GH_NOTE", github_text(LOCAL_GH_NOTE, "")),
        ("HAND_IN", github_text(LOCAL_PR_HAND_IN, LOCAL_PUSH_HAND_IN)),
        (
            "OTHER_HAND_IN",
            github_text(OTHER_PR_HAND_IN, OTHER_PUSH_HAND_IN),
        ),
        (
            "LEAD_GH",
            github_text(
                if credentials {
                    LEAD_GH_CREDENTIALS
                } else {
                    LEAD_GH
                },
                "",
            ),
        ),
        (
            "ON_MERGED",
            github_text(LEAD_ON_MERGED, LEAD_ON_BRANCH_MERGED),
        ),
        (
            "GRILL_LAND",
            github_text(LEAD_PR_GRILL_LAND, LEAD_BRANCH_GRILL_LAND),
        ),
        (
            "MERGE_ASK",
            match credentials {
                true => LEAD_PR_MERGE_ASK_CREDENTIALS,
                false => github_text(LEAD_PR_MERGE_ASK, LEAD_BRANCH_MERGE_ASK),
            },
        ),
    ]
    .map(|(key, text)| (key, fill(text, &values)));
    values.extend(snippets.iter().map(|(key, text)| (*key, text.as_str())));
    let task_fields = match tracker.kind {
        tracker::Kind::Local => "<id> <type> <skill> <slug> <path>",
        tracker::Kind::GitHub | tracker::Kind::Other => "<number> <type> <skill> <slug>",
    };
    let routed = herd.wayfinding || herd.grill_batch;
    let source_prints = match routed {
        true => format!("<template> {task_fields}"),
        false => task_fields.to_string(),
    };
    let (batch_note, wayfinding_note) = match tracker.kind {
        tracker::Kind::GitHub => (GITHUB_GRILL_BATCH_NOTE, GITHUB_ROUTING_NOTE),
        tracker::Kind::Local => (LOCAL_GRILL_BATCH_NOTE, LOCAL_ROUTING_NOTE),
        tracker::Kind::Other => (OTHER_GRILL_BATCH_NOTE, OTHER_WAYFINDING_NOTE),
    };
    let routing_note = match (routed, tracker.kind) {
        (false, _) => String::new(),
        (true, tracker::Kind::Other) => [
            OTHER_ROUTING_HEAD,
            if herd.grill_batch { batch_note } else { "" },
            if herd.wayfinding { wayfinding_note } else { "" },
            OTHER_ROUTING_TAIL,
        ]
        .concat(),
        (true, _) => [
            if herd.grill_batch { batch_note } else { "" },
            match herd.wayfinding {
                true => wayfinding_note,
                false => ANY_OTHER_ISSUE,
            },
        ]
        .concat(),
    };
    let mut templates = vec!["\"issue\""];
    templates.extend(herd.wayfinding.then_some("\"wayfinding\""));
    templates.extend(herd.grill_batch.then_some("\"grill-batch\""));
    let queue_template = match routed {
        true => format!("templates = [{}]", templates.join(", ")),
        false => "template = \"issue\"".to_string(),
    };
    // Searching keeps gh's 1000-issue window to claimable ones, as --label does.
    let ready_label = match herd.grill_batch {
        true => format!(
            "--search 'label:\"{}\",\"grill:batch\"' ",
            labels.ready_for_agent
        ),
        false => format!("--label {} ", labels.ready_for_agent),
    };
    let github_claimable = match herd.grill_batch {
        true => fill(GITHUB_GRILL_BATCH_CLAIMABLE, &values),
        false => fill(GITHUB_READY, &values),
    };
    let github_grilling = match herd.grill_batch {
        true => fill(GITHUB_GRILLING, &[("GITHUB_CLAIMABLE", &github_claimable)]),
        false => String::new(),
    };
    let task_head = match routed {
        true => {
            let mut branches = vec![];
            if herd.grill_batch {
                branches.push(format!("$grilling then {GITHUB_GRILL_BATCH_TASK}"));
            }
            if herd.wayfinding {
                branches.push(format!("$wayfinding then {GITHUB_WAYFINDING_TASK}"));
            }
            format!(
                r"\(if {} else {GITHUB_ROUTED_TASK} end)",
                branches.join(" elif ")
            )
        }
        false => GITHUB_TASK_HEAD.to_string(),
    };
    let github_route = match herd.wayfinding {
        true => format!("  | {GITHUB_WAYFINDING_SKILL} as $wayfinding\n"),
        false => String::new(),
    };
    let local_print = match routed {
        true => local_routed_print(herd),
        false => LOCAL_PRINT.to_string(),
    };
    let local_claimable = match herd.grill_batch {
        true => fill(LOCAL_GRILL_BATCH_CLAIMABLE, &values),
        false => fill(LOCAL_READY, &values),
    };
    let lead_grilling = match herd.grill_batch {
        true => lead_grill_batch(herd),
        false => LEAD_GRILLING.to_string(),
    };
    values.extend([
        ("SOURCE_PRINTS", source_prints.as_str()),
        ("ROUTING_NOTE", &routing_note),
        ("ROUTE", &github_route),
        ("TASK_HEAD", &task_head),
        ("QUEUE_TEMPLATE", &queue_template),
        ("READY_LABEL", &ready_label),
        ("GITHUB_CLAIMABLE", &github_claimable),
        ("GITHUB_GRILLING", &github_grilling),
        (
            "BACKLOG_NOTE",
            if herd.grill_batch {
                BACKLOG_GRILLING_NOTE
            } else {
                ""
            },
        ),
        ("GRILLING", &lead_grilling),
    ]);
    let local = |list, print| {
        fill(
            LOCAL_ISSUES,
            &[
                values.as_slice(),
                &[
                    ("LIST", list),
                    ("LOCAL_PRINT", print),
                    ("LOCAL_CLAIMABLE", &local_claimable),
                ],
            ]
            .concat(),
        )
    };
    let (local_ready, local_backlog) = (
        local("ready", local_print.as_str()),
        local("backlog", LOCAL_PRINT),
    );
    values.push(("LOCAL_READY", &local_ready));
    values.push(("LOCAL_BACKLOG", &local_backlog));
    // Filled before they join the herd file, whose fill leaves inserted text literal.
    let (source, template) = match tracker.kind {
        tracker::Kind::GitHub => (GITHUB_SOURCE, GITHUB_ISSUE),
        tracker::Kind::Local => (LOCAL_SOURCE, LOCAL_ISSUE),
        tracker::Kind::Other => (PLACEHOLDER_SOURCE, OTHER_ISSUE),
    };
    let source = fill(source, &values);
    let source = source.trim_end();
    let merged = match github {
        Some(_) if herd.unnamed_merges => fill(
            &MERGED_GITHUB.replace(NAMED_MERGES, UNNAMED_MERGES),
            &values,
        ),
        Some(_) => fill(MERGED_GITHUB, &values),
        None => String::new(),
    };
    let lead_tasks = fill(
        &format!("{lead_tasks}{}", value(&values, "LEAD_FILE_LABEL")),
        &values,
    );
    values.push(("MERGED", merged.trim_end()));
    let done = match tracker.kind {
        tracker::Kind::GitHub => GITHUB_DONE,
        tracker::Kind::Local => LOCAL_DONE,
        tracker::Kind::Other => OTHER_DONE,
    };
    let issue_done = fill(done, &values);
    values.push(("DONE", issue_done.trim_end()));
    let template = fill(template, &values);
    let wayfinding = match herd.wayfinding {
        true => format!("\n\n{}", wayfinding(&template, tracker.kind, &values)),
        false => String::new(),
    };
    let grill_name = prompt_name(paths, &herd.name, HerdPrompt::Grill);
    let grill_batch_name = prompt_name(paths, &herd.name, HerdPrompt::GrillBatch);
    let (grill, grill_prompt) = match herd.grill {
        true => grill(herd, &grill_name, &values, done),
        false => (String::new(), String::new()),
    };
    let batch = herd
        .grill_batch
        .then(|| grill_batch(herd, &grill_batch_name, &values, &template));
    let grill_batch_table = match &batch {
        Some((table, _)) => format!("\n\n{table}"),
        None => String::new(),
    };
    let lead_table = match herd.lead {
        true => format!("\n{}", fill(LEAD_TABLE, &values)),
        false => String::new(),
    };
    values.push(("SOURCE", source));
    values.push(("TEMPLATE", template.trim_end()));
    values.push(("WAYFINDING", wayfinding.trim_end()));
    values.push(("GRILL_BATCH", grill_batch_table.trim_end()));
    values.push(("LEAD_TABLE", &lead_table));
    values.push(("LEAD_TASKS", &lead_tasks));
    let groom = match herd.groom {
        true => groom(herd, &values)?,
        false => String::new(),
    };
    values.push(("GROOM", &groom));
    values.push(("GRILL", &grill));
    let lead = herd.lead.then(|| (lead_file, fill(LEAD, &values)));
    let grill_prompt = herd.grill.then(|| (grill_file(paths, name), grill_prompt));
    let batch_prompt = batch.map(|(_, prompt)| (grill_batch_file(paths, name), prompt));
    let files = lead
        .into_iter()
        .chain(grill_prompt)
        .chain(batch_prompt)
        .chain([(herd_file, fill(HERD, &values))])
        .collect();
    Ok(Rendered {
        files,
        grill: grill.trim_start().to_string(),
        groom: groom.trim_start().to_string(),
        wayfinding: wayfinding.trim_start().to_string(),
        grill_batch: grill_batch_table.trim_start().to_string(),
    })
}

/// The gh account the herd's checks run as: the herd file's `gh_account`,
/// else the first `--user <login>` in a template's `done` or `merged`,
/// `[template.issue]`'s first (D308, D388).
pub(crate) fn recorded_account(paths: &Paths, herd: &str) -> Option<String> {
    let recorded = account_key(paths, herd).filter(|login| is_github_name(login));
    recorded.or_else(|| {
        let first = check_logins(paths, herd).into_iter().next()?;
        Some(first.1)
    })
}

/// The herd file's `gh_account` as written, a valid login or not.
pub(crate) fn account_key(paths: &Paths, herd: &str) -> Option<String> {
    let table = herd_table(paths, herd)?;
    table.get("gh_account")?.as_str().map(str::to_string)
}

fn herd_table(paths: &Paths, herd: &str) -> Option<toml::Table> {
    paths.definitions.read(herd).ok()?.parse().ok()
}

/// Each template and every login its `done` and `merged` run gh as, once
/// per template, in [`recorded_account`]'s order.
pub(crate) fn check_logins(paths: &Paths, herd: &str) -> Vec<(String, String)> {
    let mut logins: Vec<(String, String)> = vec![];
    for (template, check) in checks_issue_first(paths, herd) {
        for login in check.split(TOKEN_FOR).skip(1).filter_map(login_starting) {
            let pair = (template.clone(), login.to_string());
            if !logins.contains(&pair) {
                logins.push(pair);
            }
        }
    }
    logins
}

const TOKEN_FOR: &str = "gh auth token --user ";

/// Each template's `done` then `merged`, with its name, `[template.issue]`
/// first and the rest by name; none when the herd file doesn't parse.
fn checks_issue_first(paths: &Paths, herd: &str) -> Vec<(String, String)> {
    let Some(herd) = herd_table(paths, herd) else {
        return vec![];
    };
    let Some(templates) = herd.get("template").and_then(|t| t.as_table()) else {
        return vec![];
    };
    let issue_first = (templates.get_key_value("issue").into_iter())
        .chain(templates.iter().filter(|(name, _)| *name != "issue"));
    issue_first
        .flat_map(|(name, template)| {
            ["done", "merged"]
                .into_iter()
                .filter_map(|key| Some((name.clone(), template.get(key)?.as_str()?.to_string())))
        })
        .collect()
}

/// The GitHub login `after` starts with, ending at `)` or whitespace.
fn login_starting(after: &str) -> Option<&str> {
    let login = after
        .split(|c: char| c == ')' || c.is_whitespace())
        .next()?;
    is_github_name(login).then_some(login)
}

struct Rendered {
    files: Vec<(PathBuf, String)>,
    /// The `[template.grill]` within the herd file.
    grill: String,
    /// The `[template.groom]` within the herd file, empty without one.
    groom: String,
    /// The `[template.wayfinding]` within the herd file, empty without one.
    wayfinding: String,
    /// The `[template.grill-batch]` within the herd file, empty without one.
    grill_batch: String,
}

/// Whether the tracker doc of `repo`'s checkout names a local tracker; none when
/// the checkout or doc can't be read.
pub fn tracker_is_local(repo: &Path) -> Option<bool> {
    let root = checkout_root(repo).ok()?;
    match tracker::read(&root.join(tracker::TRACKER_DOC)).ok()? {
        Some(doc) => Some(tracker::kind_named(&doc) == tracker::Kind::Local),
        // init settles a repo without one as GitHub.
        None => Some(false),
    }
}

/// `template` as init would write it now for the existing `herd`, rendered as
/// `init --diff` renders over the herd's files; `branch`, when given, replaces
/// the default branch init would find.
pub fn template(
    paths: &Paths,
    herd: &str,
    template: &str,
    branch: Option<&str>,
) -> Result<herd::NewTemplate> {
    let with = match template {
        "grill" => vec![],
        "groom" => vec![Template::Groom],
        "wayfinding" => vec![Template::Wayfinding],
        "grill-batch" => vec![Template::GrillBatch],
        _ => bail!("init writes no template {template}"),
    };
    let mut herd = settle_existing(paths, herd, &with)?;
    if let Some(branch) = branch {
        herd.branch = branch.to_string();
    }
    match template {
        "wayfinding" => return routed(paths, &mut herd, Template::Wayfinding),
        "grill-batch" => return routed(paths, &mut herd, Template::GrillBatch),
        _ => {}
    }
    let mut rendered = rendered(paths, &herd)?;
    if template == "groom" {
        return Ok(herd::NewTemplate {
            table: rendered.groom,
            prompt: None,
            queue: None,
            elsewhere: vec![],
            on_apply: None,
        });
    }
    let prompt_file = grill_file(paths, &herd.name);
    let prompt = rendered
        .files
        .iter_mut()
        .find(|(path, _)| *path == prompt_file)
        .map(|(_, text)| std::mem::take(text))
        .context("init renders no grill prompt")?;
    Ok(herd::NewTemplate {
        table: rendered.grill,
        prompt: Some((prompt_name(paths, &herd.name, HerdPrompt::Grill), prompt)),
        queue: None,
        elsewhere: vec![],
        on_apply: None,
    })
}

/// For settling a herd, which offers no migration.
struct NoMembers;

impl herd::Members for NoMembers {
    fn unreleased(&self, _: &str, _: &str) -> Result<Vec<String>> {
        bail!("no ledger to read")
    }

    fn hold_feed(&self) -> Result<crate::authority::Held> {
        bail!("no feed to hold")
    }
}

/// The existing `herd` as `init --diff` settles it, with the `with` templates.
fn settle_existing(paths: &Paths, herd: &str, with: &[Template]) -> Result<Herd> {
    let repo = herd::repo(paths, herd)?;
    let account = recorded_account(paths, herd);
    let req = Request {
        dir: &repo,
        herd: Some(herd),
        member_prefix: None,
        // No template's prompt names checks, so a herd without readable ones still renders.
        checks: &["true".to_string()],
        gh_account: account.as_deref(),
        github: None,
        no_github: false,
        tracker: None,
        max: None,
        lead: None,
        merge_guard: None,
        context_limit: None,
        with,
        running_leads: &BTreeSet::new(),
        members: &NoMembers,
        followed: &|_| Ok(()),
        writing: &|_| Ok(()),
    };
    let ask = ask::Asker { terminal: false };
    let repo = ask_repo(&repo, &ask)?;
    settle(paths, repo, req, &ask, Mode::Diff).map_err(|e| match e.downcast::<Unmatched>() {
        Ok(unmatched) => anyhow::anyhow!(
            "{}; name the account with `gh auth token --user <login>` in \
                 [template.issue]'s merged check",
            unmatched.reason()
        ),
        Err(e) => e,
    })
}

/// A template the queue routes to, with the `[queue]` init writes without and
/// with it, and its prompt file when it has one.
fn routed(paths: &Paths, herd: &mut Herd, template: Template) -> Result<herd::NewTemplate> {
    let herd_file = paths.definitions.location(&herd.name)?;
    let batch_file = grill_batch_file(paths, &herd.name);
    let mut render = |on| -> Result<(toml_edit::Table, Rendered)> {
        match template {
            Template::Wayfinding => herd.wayfinding = on,
            Template::GrillBatch => herd.grill_batch = on,
            Template::Groom => unreachable!("the queue routes nothing to groom"),
        }
        let rendered = rendered(paths, herd)?;
        let (_, text) = rendered
            .files
            .iter()
            .find(|(path, _)| *path == herd_file)
            .context("init renders no herd file")?;
        let doc: toml_edit::DocumentMut = text.parse().context("rendered herd file")?;
        let queue = doc
            .get("queue")
            .and_then(toml_edit::Item::as_table)
            .context("rendered herd file has no [queue]")?;
        Ok((queue.clone(), rendered))
    };
    let (before, _) = render(false)?;
    let (after, rendered) = render(true)?;
    let (table, prompt, elsewhere, on_apply) = match template {
        Template::GrillBatch => {
            let prompt = rendered
                .files
                .into_iter()
                .find(|(path, _)| *path == batch_file)
                .map(|(_, text)| (prompt_name(paths, &herd.name, HerdPrompt::GrillBatch), text));
            (
                rendered.grill_batch,
                prompt,
                grill_batch_elsewhere(paths, herd),
                None,
            )
        }
        _ => (
            rendered.wayfinding,
            None,
            vec![],
            Some(WayfindingSetup::of(herd).on_apply()),
        ),
    };
    Ok(herd::NewTemplate {
        table,
        prompt,
        queue: Some(herd::RoutedQueue { before, after }),
        elsewhere,
        on_apply,
    })
}

const WAYFINDING_HEADING: &str = "## Wayfinding tasks";

fn has_heading(text: &str, heading: &str) -> bool {
    text.lines().any(|line| line.trim_end() == heading)
}

/// Whether the docs of `herd`'s repo lack the section init writes for
/// wayfinding, or its GitHub repo a label, or may as gh can't say. A tracker doc init didn't write
/// is the human's, as init leaves it.
pub fn lacks_wayfinding_setup(paths: &Paths, herd: &str) -> bool {
    lacks_wayfinding_docs(paths, herd) || lacks_wayfinding_labels(paths, herd).unwrap_or(true)
}

/// As [`lacks_wayfinding_setup`], of the docs alone, so it asks GitHub nothing.
pub fn lacks_wayfinding_docs(paths: &Paths, herd: &str) -> bool {
    let Ok(repo) = herd::repo(paths, herd).and_then(|repo| checkout_root(&repo)) else {
        return false;
    };
    let lacks = |doc: &str| match fs::read_to_string(repo.join(doc)) {
        Ok(text) => !has_heading(&text, WAYFINDING_HEADING),
        Err(_) => true,
    };
    let init_wrote_tracker_doc = || {
        let text = fs::read_to_string(repo.join(tracker::TRACKER_DOC)).unwrap_or_default();
        built_in_tracker_doc(&repo)
            .is_some_and(|built_in| text.replace("\r\n", "\n").starts_with(&built_in))
    };
    lacks(agents::LOOPHERD_DOC) || (lacks(tracker::TRACKER_DOC) && init_wrote_tracker_doc())
}

fn lacks_wayfinding_labels(paths: &Paths, herd: &str) -> Result<bool> {
    let Ok(repo) = herd::repo(paths, herd).and_then(|repo| checkout_root(&repo)) else {
        return Ok(false);
    };
    if tracker_kind(&repo)? != tracker::Kind::GitHub {
        return Ok(false);
    }
    let Some(slug) = recorded_slug(paths, herd, &repo) else {
        return Ok(false);
    };
    let token = recorded_account(paths, herd)
        .map(|account| gh(None, &["auth", "token", "--user", &account]))
        .transpose()?;
    let token = token.as_deref().map(str::trim);
    Ok(!missing_labels(token, &slug, &wayfinding_labels())?.is_empty())
}

/// The tracker the repo's doc names, GitHub when it has none.
fn tracker_kind(repo: &Path) -> Result<tracker::Kind> {
    let doc = tracker::read(&repo.join(tracker::TRACKER_DOC))?;
    Ok(doc.map_or(tracker::Kind::GitHub, |doc| tracker::kind_named(&doc)))
}

/// The `owner/name` the herd file records, else origin's.
fn recorded_slug(paths: &Paths, herd: &str, repo: &Path) -> Option<String> {
    let recorded = Recorded::read(paths, herd).and_then(|r| r.github);
    let origin = || github_repo(repo).map(|(owner, name)| format!("{owner}/{name}"));
    recorded.or_else(|| origin().ok())
}

/// What the repo of `herd`, which has a wayfinding template, lacks of what
/// init writes for it.
pub fn wayfinding_setup(paths: &Paths, herd: &str) -> Result<herd::RepoSetup> {
    match settle_existing(paths, herd, &[]) {
        Ok(herd) => Ok(WayfindingSetup::of(&herd).offer()),
        Err(e) => wayfinding_setup_by_hand(paths, herd, &e),
    }
}

/// [`wayfinding_setup`] for a herd that `error` keeps from being settled, as
/// when gh fails: all of it for the human, read without gh.
fn wayfinding_setup_by_hand(
    paths: &Paths,
    herd: &str,
    error: &anyhow::Error,
) -> Result<herd::RepoSetup> {
    let repo = checkout_root(&herd::repo(paths, herd)?)?;
    let kind = tracker_kind(&repo)?;
    let section = sections(kind, true, false, "", &Relay::default());
    let has_section = |doc: &str| {
        fs::read_to_string(repo.join(doc)).is_ok_and(|text| has_heading(&text, WAYFINDING_HEADING))
    };
    let mut by_hand: Vec<_> = [tracker::TRACKER_DOC, agents::LOOPHERD_DOC]
        .into_iter()
        .filter(|doc| !has_section(doc))
        .map(|doc| section_not_added(&repo, doc, &format!("as {error:#}"), &section))
        .collect();
    let again_once = match error.downcast_ref::<LabelsDocError>() {
        Some(_) => Some(format!("{} is fixed", tracker::LABELS_DOC)),
        None => once_gh_works(!by_hand.is_empty(), error),
    };
    let slug = recorded_slug(paths, herd, &repo).filter(|_| kind == tracker::Kind::GitHub);
    if let Some(slug) = slug {
        let account = recorded_account(paths, herd);
        let creates = label_creates_as(account.as_deref(), &slug, &wayfinding_labels());
        by_hand.push(labels_not_created(&repo, &slug, creates, error));
    }
    Ok(herd::RepoSetup {
        edits: vec![],
        creates: vec![],
        by_hand,
        again_once,
        run: Box::new(Vec::new),
    })
}

/// [`herd::RepoSetup::again_once`] for a failure of gh: only while a doc lacks
/// its section, which a yes would decline over a failure that may pass.
fn once_gh_works(lacks_section: bool, error: &anyhow::Error) -> Option<String> {
    (lacks_section && may_pass(error)).then(|| "gh works".to_string())
}

/// The text init's tracker doc has above its sections, for the tracker the repo's names.
fn built_in_tracker_doc(repo: &Path) -> Option<String> {
    let docs = tracker::built_in(repo, "").ok()?;
    docs.into_iter()
        .find(|doc| doc.path == tracker::TRACKER_DOC)
        .map(|doc| doc.text)
}

/// What init does for wayfinding beyond the herd file: adds its section to
/// the docs init writes it in and, on a GitHub tracker, creates the
/// wayfinding labels the repo lacks.
struct WayfindingSetup {
    repo: PathBuf,
    /// The repo whose issues take the labels, on a GitHub tracker.
    github: Option<GitHub>,
    tracker_body: InitBody,
    loopherd_body: InitBody,
    section: String,
    /// The batch section init may have ended a doc with, in each form it wrote.
    batches: [String; 2],
}

/// A doc's text as init writes it, above the routed templates' sections.
enum InitBody {
    Text(String),
    Loopherd(agents::LoopherdBody),
    /// The tracker's doc is the human's description, which init has no text for.
    NotBuiltIn,
    Unknown,
}

/// Where a section init writes goes in a doc.
enum Placement {
    Has,
    Add { was: String, now: String },
    ByHand(String),
}

impl WayfindingSetup {
    fn of(herd: &Herd) -> WayfindingSetup {
        let relay = relay(push_account(herd), "<branch>", "");
        let relay_without_note = Relay {
            https_only: String::new(),
            ..relay.clone()
        };
        let kind = herd.tracker.kind;
        let needs_info = &herd.tracker.labels.needs_info;
        let tracker_body = match kind {
            tracker::Kind::Other => InitBody::NotBuiltIn,
            tracker::Kind::GitHub | tracker::Kind::Local => {
                built_in_tracker_doc(&herd.repo).map_or(InitBody::Unknown, InitBody::Text)
            }
        };
        let loopherd_body = agents::LoopherdBody::of(&agents::Herd {
            account: herd.github.as_ref().map(|g| g.account.as_str()),
            branch: &herd.branch,
            checks: &[],
            needs_info,
            tracker: kind,
            sections: "",
        })
        .map_or(InitBody::Unknown, InitBody::Loopherd);
        WayfindingSetup {
            repo: herd.repo.clone(),
            github: (herd.github.clone()).filter(|_| kind == tracker::Kind::GitHub),
            tracker_body,
            loopherd_body,
            section: sections(kind, true, false, "", &Relay::default()),
            batches: [relay, relay_without_note]
                .map(|relay| sections(kind, false, true, needs_info, &relay)),
        }
    }

    fn on_apply(self) -> herd::OnApply {
        let why = "[template.wayfinding], which it goes with, wasn't added";
        let mut undone = vec![herd::ByHand {
            heading: format!(
                "Not changed: {}, or {} where init wrote it. Init writes this section in each:",
                agents::LOOPHERD_DOC,
                tracker::TRACKER_DOC
            ),
            left: herd::Leftover {
                place: both_docs(&self.repo),
                why: why.to_string(),
                text: self.section.trim().to_string(),
                for_lead: false,
            },
        }];
        if let Some(github) = &self.github {
            undone.push(herd::ByHand {
                heading: format!(
                    "Not created: labels on {}. Init creates each where missing with:",
                    github.slug
                ),
                left: herd::Leftover {
                    place: labels_place(&self.repo, &github.slug),
                    why: why.to_string(),
                    text: label_creates(github, &wayfinding_labels()),
                    for_lead: false,
                },
            });
        }
        let setup = Rc::new(self);
        herd::OnApply {
            undone,
            offer: {
                let setup = setup.clone();
                Box::new(move || setup.changes())
            },
            run: Box::new(move || setup.run()),
            offered_by: herd::WAYFINDING_SETUP,
        }
    }

    /// What `run` would change as things stand, a line each.
    fn changes(&self) -> Vec<String> {
        let mut offer = vec![];
        for (doc, placement) in self.placements() {
            if let Placement::Add { .. } = placement {
                offer.push(format!(
                    "adds the Wayfinding tasks section to {doc} (uncommitted)"
                ));
            }
        }
        if let Some(github) = &self.github {
            let slug = &github.slug;
            match missing_labels(Some(&github.token), slug, &wayfinding_labels()) {
                Ok(missing) => offer.extend(
                    missing
                        .iter()
                        .map(|(name, ..)| format!("creates label {name} in {slug}")),
                ),
                Err(e) => offer.push(format!(
                    "creates each of these labels {slug} lacks, as listing its labels failed \
                     ({e:#}): {}",
                    wayfinding_labels().map(|(name, ..)| name).join(", ")
                )),
            }
        }
        offer
    }

    fn offer(self) -> herd::RepoSetup {
        let mut edits = vec![];
        let mut by_hand = vec![];
        for (doc, placement) in self.placements() {
            match placement {
                Placement::Has => {}
                Placement::Add { was, now } => edits.push(herd::RepoEdit {
                    path: self.repo.join(doc),
                    was,
                    now,
                }),
                Placement::ByHand(why) => by_hand.push(self.not_changed(doc, &why)),
            }
        }
        let docs_by_hand = !by_hand.is_empty();
        let mut again_once = None;
        let mut creates = vec![];
        if let Some(github) = &self.github {
            let wanted = wayfinding_labels();
            match missing_labels(Some(&github.token), &github.slug, &wanted) {
                Ok(missing) if missing.is_empty() => {}
                Ok(missing) => creates.push((
                    format!("Creates labels on {}, as:", github.slug),
                    label_creates(github, &missing),
                )),
                // `run` lists them again, so a yes to the docs may create them.
                Err(e) if !edits.is_empty() => creates.push((
                    format!(
                        "Creates each of these labels {} lacks, as listing its labels failed \
                         ({e:#}):",
                        github.slug
                    ),
                    label_creates(github, &wanted),
                )),
                Err(e) => {
                    again_once = once_gh_works(docs_by_hand, &e);
                    let creates = label_creates(github, &wanted);
                    by_hand.push(labels_not_created(&self.repo, &github.slug, creates, &e));
                }
            }
        }
        herd::RepoSetup {
            edits,
            creates,
            by_hand,
            again_once,
            run: Box::new(move || self.run()),
        }
    }

    fn placements(&self) -> [(&'static str, Placement); 2] {
        [
            (tracker::TRACKER_DOC, &self.tracker_body),
            (agents::LOOPHERD_DOC, &self.loopherd_body),
        ]
        .map(|(doc, init_body)| (doc, self.placement(doc, init_body)))
    }

    /// Makes the changes, saying what it did and what it left for the human.
    fn run(&self) -> Vec<herd::Outcome> {
        use herd::Outcome::{Done, Left};
        let mut done = vec![];
        for (doc, placement) in self.placements() {
            match placement {
                Placement::Has => {}
                Placement::ByHand(why) => done.push(Left(self.not_changed(doc, &why))),
                Placement::Add { now, .. } => {
                    done.push(match fs::write(self.repo.join(doc), now) {
                        Ok(()) => Done(format!(
                            "added the Wayfinding tasks section to {doc} (uncommitted)"
                        )),
                        Err(e) => {
                            Left(self.not_changed(doc, &format!("as writing it failed: {e}")))
                        }
                    })
                }
            }
        }
        if let Some(github) = &self.github {
            // One at a time, so a failure names only the labels still missing.
            let mut failed = vec![];
            let mut error = None;
            for label in wayfinding_labels() {
                match create_labels(&github.token, &github.slug, &[label]) {
                    Ok(created) => done.extend(created.into_iter().map(Done)),
                    Err(e) => {
                        error.get_or_insert(e);
                        failed.push(label);
                    }
                }
            }
            if let Some(e) = error {
                let creates = label_creates(github, &failed);
                done.push(Left(labels_not_created(
                    &self.repo,
                    &github.slug,
                    creates,
                    &e,
                )));
            }
        }
        done
    }

    fn not_changed(&self, doc: &str, why: &str) -> herd::ByHand {
        section_not_added(&self.repo, doc, why, &self.section)
    }

    /// The section goes where init writes it: before init's batch section
    /// ending the doc, in any form `batches` holds, else at its end. Where it
    /// goes in a doc that isn't init's is the human's call.
    fn placement(&self, doc: &str, init_body: &InitBody) -> Placement {
        let by_hand = |why: &str| Placement::ByHand(why.to_string());
        let path = self.repo.join(doc);
        let text = match fs::symlink_metadata(&path) {
            Err(_) => return by_hand("which the repo lacks"),
            Ok(m) if m.is_file() && agents::lands_inside(&self.repo, doc).unwrap_or(false) => {
                match fs::read_to_string(&path) {
                    Ok(text) => text,
                    Err(e) => return by_hand(&format!("as reading it failed: {e}")),
                }
            }
            Ok(_) => return by_hand("which isn't a file in the repo"),
        };
        if has_heading(&text, WAYFINDING_HEADING) {
            return Placement::Has;
        }
        if let InitBody::NotBuiltIn = init_body {
            return by_hand("as this tracker has no built-in doc");
        }
        let nl = if text.contains("\r\n") { "\r\n" } else { "\n" };
        let section = self.section.replace('\n', nl);
        let ending = (self.batches.iter())
            .find_map(|batch| text.strip_suffix(batch.replace('\n', nl).as_str()));
        let has_batch = has_heading(&text, "## Batch grills");
        let (body, tail) = match ending {
            Some(head) if has_batch => (head, &text[head.len()..]),
            _ if has_batch => {
                return by_hand("whose Batch grills section isn't the one init writes at its end");
            }
            _ => (text.as_str(), ""),
        };
        let unix_body = body.replace("\r\n", "\n");
        let by_init = match init_body {
            InitBody::Text(init) => *init == unix_body,
            InitBody::Loopherd(init) => init.is(&unix_body),
            InitBody::NotBuiltIn | InitBody::Unknown => false,
        };
        if !by_init {
            return by_hand("which isn't the one init writes");
        }
        let now = match tail {
            "" => format!("{}{nl}{section}", body.trim_end_matches(['\r', '\n'])),
            _ => format!("{body}{section}{tail}"),
        };
        Placement::Add { was: text, now }
    }
}

fn section_not_added(repo: &Path, doc: &str, why: &str, section: &str) -> herd::ByHand {
    herd::ByHand {
        heading: format!("Not changed: {doc}, {why}. Add this section to it:"),
        left: herd::Leftover {
            place: repo.join(doc).display().to_string(),
            why: format!("{doc}, {why}"),
            text: section.trim().to_string(),
            for_lead: false,
        },
    }
}

fn labels_not_created(
    repo: &Path,
    slug: &str,
    creates: String,
    error: &anyhow::Error,
) -> herd::ByHand {
    herd::ByHand {
        heading: format!(
            "Not created: labels on {slug}, as {error:#}. Init creates each where missing with:"
        ),
        left: herd::Leftover {
            place: labels_place(repo, slug),
            why: format!("{error:#}"),
            text: creates,
            for_lead: false,
        },
    }
}

/// Where a section init writes in both docs goes, as [`herd::Leftover`] names places.
fn both_docs(repo: &Path) -> String {
    format!(
        "{}, and {} if init wrote it",
        repo.join(agents::LOOPHERD_DOC).display(),
        repo.join(tracker::TRACKER_DOC).display()
    )
}

fn labels_place(repo: &Path, slug: &str) -> String {
    format!(
        "the labels of GitHub repo {slug}; run what is missing in {}",
        repo.display()
    )
}

/// The `gh label create` line for each of `labels` on the herd's repo, as its account.
fn label_creates(github: &GitHub, labels: &[Label]) -> String {
    label_creates_as(Some(&github.account), &github.slug, labels)
}

/// [`label_creates`] on `slug`, as gh's active account when none is given.
fn label_creates_as(account: Option<&str>, slug: &str, labels: &[Label]) -> String {
    let token = account
        .map(|account| format!("GH_TOKEN=$(gh auth token --user {account}) "))
        .unwrap_or_default();
    labels
        .iter()
        .map(|(name, description, color)| {
            format!(
                "{token}gh label create {name} --repo {slug} \
                 --description {description:?} --color {color}"
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// What init writes for a batch grill outside the herd file and its prompt,
/// each headed by where: the lead's word on it, `docs/agents/loopherd.md`'s
/// section, and the labels.
fn grill_batch_elsewhere(paths: &Paths, herd: &Herd) -> Vec<herd::ByHand> {
    let needs_info = herd.tracker.labels.needs_info.as_str();
    let why = "init writes it only for a new herd";
    let mut elsewhere = vec![];
    if herd.lead {
        elsewhere.push(herd::ByHand {
            heading: format!(
                "Not changed: the lead's prompt ([lead]'s prompt or prompt_file). \
                 Init writes this in place of {LEAD_GRILLING:?}:"
            ),
            left: herd::Leftover {
                place: format!(
                    "{}, in place of {LEAD_GRILLING:?}",
                    herd::lead_prompt_place(paths, &herd.name)
                ),
                why: why.to_string(),
                text: lead_grill_batch(herd),
                for_lead: true,
            },
        });
    }
    elsewhere.push(herd::ByHand {
        heading: format!(
            "Not changed: docs/agents/loopherd.md, or {} where init wrote it. \
             Init writes this section in each:",
            tracker::TRACKER_DOC
        ),
        left: herd::Leftover {
            place: both_docs(&herd.repo),
            why: why.to_string(),
            text: sections(
                herd.tracker.kind,
                false,
                true,
                needs_info,
                &relay(push_account(herd), "<branch>", ""),
            )
            .trim()
            .to_string(),
            for_lead: false,
        },
    });
    if let Some(github) = &herd.github
        && herd.tracker.kind == tracker::Kind::GitHub
    {
        let batch: Vec<_> = wanted_labels(&herd.tracker.labels, None, false, true)
            .into_iter()
            .filter(|(name, ..)| ["grilling", "grill:batch"].contains(name))
            .collect();
        elsewhere.push(herd::ByHand {
            heading: format!(
                "Not created: labels on {}. Init creates each where missing with:",
                github.slug
            ),
            left: herd::Leftover {
                place: labels_place(&herd.repo, &github.slug),
                why: why.to_string(),
                text: label_creates(github, &batch),
                for_lead: false,
            },
        });
    }
    elsewhere
}

/// The prefix that runs a command as `account`. A credentials lead can't read the
/// human's gh login, so its own GH_TOKEN wins; a human shell without one still runs
/// as the account.
fn gh_token(account: &str, merge_guard: Option<MergeGuard>) -> String {
    match merge_guard {
        Some(MergeGuard::Credentials) => {
            format!("GH_TOKEN=${{GH_TOKEN:-$(gh auth token --user {account})}}")
        }
        _ => format!("GH_TOKEN=$(gh auth token --user {account})"),
    }
}

/// The account a prompt names and its [`gh_token`]: `{gh_account}`, which the
/// host that runs it fills in, unless the herd's prompts name `account` itself.
fn prompt_account<'a>(herd: &Herd, account: &'a str) -> (&'a str, String) {
    if herd.literal_account {
        return (account, template_text(&gh_token(account, herd.merge_guard)));
    }
    let token = template_text(&gh_token("@ACCOUNT@", herd.merge_guard));
    (
        gh_account::PLACEHOLDER,
        token.replace("@ACCOUNT@", gh_account::PLACEHOLDER),
    )
}

/// The jq value the claim check compares each lowercased assignee with.
fn claimed(herd: &Herd, account: &str) -> String {
    match herd.literal_account {
        true => format!("\"{}\"", account.to_ascii_lowercase()),
        false => format!("(\"{}\" | ascii_downcase)", gh_account::PLACEHOLDER),
    }
}

/// The jq for the comment bodies the claim check reads claims from.
fn claim_bodies(herd: &Herd) -> &'static str {
    match herd.literal_account {
        true => gh_account::EVERY_COMMENT,
        false => gh_account::OWN_COMMENTS,
    }
}

/// `text` for a template (checks, worker and lead prompts), which takes `{{` and
/// `}}` for braces.
fn template_text(text: &str) -> String {
    text.replace('{', "{{").replace('}', "}}")
}

/// The herd's GitHub account and the prefix that runs a command as it.
fn push_account(herd: &Herd) -> Option<(&str, String)> {
    let github = herd.github.as_ref()?;
    Some((
        github.account.as_str(),
        gh_token(&github.account, herd.merge_guard),
    ))
}

/// [`push_account`] for a prompt.
fn template_account(herd: &Herd) -> Option<(&str, String)> {
    let github = herd.github.as_ref()?;
    Some(prompt_account(herd, &github.account))
}

/// How whoever relays a local batch grill's answer pushes it to its branch.
#[derive(Clone, Default)]
struct Relay {
    push: String,
    https_only: String,
}

impl Relay {
    fn values(&self) -> [(&str, &str); 2] {
        [
            ("RELAY_PUSH", &self.push),
            ("RELAY_HTTPS_ONLY", &self.https_only),
        ]
    }
}

/// The [`Relay`] to `branch`: as the account, with its token prefix, when the
/// herd is on GitHub. `line_start` begins each line it adds.
fn relay(as_account: Option<(&str, String)>, branch: &str, line_start: &str) -> Relay {
    match as_account {
        Some((account, token)) => Relay {
            push: format!(
                "pushes as {account} with `{token} git -c credential.helper= \
                 -c credential.helper='!gh auth git-credential' push origin HEAD:{branch}`"
            ),
            https_only: https_only("The relay's", line_start),
        },
        None => Relay {
            push: format!("pushes with `git push origin HEAD:{branch}`"),
            https_only: String::new(),
        },
    }
}

/// [`relay`] for the herd's own files, without its note where [`member_https_only`]
/// leaves it out.
fn herd_relay(
    herd: &Herd,
    as_account: Option<(&str, String)>,
    branch: &str,
    line_start: &str,
) -> Relay {
    let relay = relay(as_account, branch, line_start);
    match herd.literal_account {
        true => Relay {
            https_only: String::new(),
            ..relay
        },
        false => relay,
    }
}

/// Git ignores the token and credential helper of a push over SSH. The note sits
/// on lines of its own, so a re-run still places a changed account in a herd
/// written without it.
fn https_only(whose: &str, line_start: &str) -> String {
    format!(
        "\n{line_start}{whose} push runs as the account over HTTPS only;\n\
         {line_start}over SSH, git uses the machine's SSH key."
    )
}

/// [`https_only`] for a member's own push. A herd whose prompts name the account
/// itself renders as it was written, without it (D352).
fn member_https_only(herd: &Herd, line_start: &str) -> String {
    match herd.literal_account {
        true => String::new(),
        false => https_only("Your", line_start),
    }
}

/// The lead prompt's word on batch grills, in place of [`LEAD_GRILLING`].
fn lead_grill_batch(herd: &Herd) -> String {
    let text = match herd.tracker.kind {
        tracker::Kind::Local => LOCAL_LEAD_GRILL_BATCH,
        tracker::Kind::GitHub | tracker::Kind::Other => LEAD_GRILL_BATCH,
    };
    let relay = herd_relay(herd, template_account(herd), "<branch>", "");
    fill(
        text,
        &[
            ("NEEDS_INFO", &herd.tracker.labels.needs_info),
            ("RELAY_PUSH", &relay.push),
            ("RELAY_HTTPS_ONLY", &relay.https_only),
        ],
    )
}

fn prompt_name(paths: &Paths, herd: &str, prompt: HerdPrompt) -> String {
    paths.definitions.prompt_name(herd, prompt)
}

fn prompt_path(paths: &Paths, herd: &str, prompt: HerdPrompt) -> PathBuf {
    let name = prompt_name(paths, herd, prompt);
    paths.definitions.prompt_location(Path::new(&name))
}

fn lead_file(paths: &Paths, herd: &str) -> PathBuf {
    prompt_path(paths, herd, HerdPrompt::Lead)
}

fn grill_file(paths: &Paths, herd: &str) -> PathBuf {
    prompt_path(paths, herd, HerdPrompt::Grill)
}

fn grill_batch_file(paths: &Paths, herd: &str) -> PathBuf {
    prompt_path(paths, herd, HerdPrompt::GrillBatch)
}

/// A grill's words for the herd's tracker: the issue it names, how to read and
/// claim it, and how to hand in the outcome, each filled from `values`.
struct GrillSteps {
    issue: String,
    read: String,
    claim: String,
    hand_in: String,
}

fn grill_steps(herd: &Herd, values: &[(&str, &str)]) -> GrillSteps {
    let github = herd.github.is_some();
    let pick = |with: &'static str, without: &'static str| if github { with } else { without };
    let (issue, read, claim, hand_in) = match herd.tracker.kind {
        tracker::Kind::GitHub => (
            "GitHub issue #{number} of @OWNER_REPO@",
            GITHUB_GRILL_READ,
            GITHUB_GRILL_CLAIM,
            GITHUB_GRILL_HAND_IN.to_string(),
        ),
        tracker::Kind::Local => (
            "the local issue {path}",
            LOCAL_GRILL_READ,
            LOCAL_GRILL_CLAIM,
            format!(
                "{LOCAL_GRILL_RESOLVE} {}",
                pick(LOCAL_GRILL_PR, LOCAL_GRILL_PUSH)
            ),
        ),
        tracker::Kind::Other => (
            "task {number}",
            OTHER_GRILL_READ,
            OTHER_GRILL_CLAIM,
            pick(OTHER_GRILL_PR, OTHER_GRILL_PUSH).to_string(),
        ),
    };
    let https_only = member_https_only(herd, "  ");
    let push = fill(
        GRILL_PUSH,
        &[&[("HTTPS_ONLY", https_only.as_str())], values].concat(),
    );
    let values = [values, &[("GRILL_PUSH", push.as_str())]].concat();
    GrillSteps {
        issue: fill(issue, &values),
        read: fill(read, &values),
        claim: fill(claim, &values),
        hand_in: fill(&hand_in, &values),
    }
}

fn value<'a>(values: &[(&str, &'a str)], key: &str) -> &'a str {
    values
        .iter()
        .find(|(k, _)| *k == key)
        .map_or("", |(_, v)| *v)
}

fn check_lines(checks: &[&str]) -> String {
    checks
        .iter()
        .map(|check| check.trim_end())
        .filter(|check| !check.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The local source's routing: grill-batch ahead of the wayfinding words, each
/// routed template's id cut by its longer member name.
fn local_routed_print(herd: &Herd) -> String {
    let (wayfinding, grill_batch) = (herd.wayfinding, herd.grill_batch);
    let mut routes = vec![];
    routes.extend(grill_batch.then_some(LOCAL_GRILL_BATCH_ROUTE));
    if wayfinding {
        routes.extend(LOCAL_WAYFINDING_ROUTES);
    }
    let mut text = LOCAL_ROUTE_HEAD.to_string();
    for (i, route) in routes.iter().enumerate() {
        let keyword = if i == 0 { "if" } else { "else if" };
        text.push_str(&format!("      {keyword} {route}\n"));
    }
    let cuts = [
        (wayfinding, "wayfinding", "research", "9"),
        (grill_batch, "grill-batch", "grill-batch", "12"),
    ];
    for (_, template, suffix, cut) in cuts.iter().filter(|(on, ..)| *on) {
        text.push_str(&fill(
            LOCAL_CUT,
            &[
                ("TEMPLATE", template),
                ("SUFFIX", suffix),
                ("CUT", cut),
                ("ID_CUT_BY", herd.member_prefix.cut_by()),
            ],
        ));
    }
    text.push_str(LOCAL_ROUTED_TAIL);
    text
}

/// The `[template.grill]`, led by a blank line, and its prompt, for the herd's tracker.
fn grill(herd: &Herd, prompt_file: &str, values: &[(&str, &str)], done: &str) -> (String, String) {
    let (key, params, usage) = match herd.tracker.kind {
        tracker::Kind::GitHub | tracker::Kind::Other => {
            ("number", r#"["number", "slug"]"#, "<number> <slug>")
        }
        tracker::Kind::Local => ("id", r#"["id", "slug", "path"]"#, "<id> <slug> <path>"),
    };
    // A grill takes the worker's context limit from the herd's default, not the issue's.
    let done = fill(done, &[&[("CONTEXT_LIMIT", "")], values].concat());
    let checks = check_lines(&[&done, value(values, "MERGED")]);
    let prompt_file = toml_string(prompt_file);
    let steps = grill_steps(herd, values);
    let (claim_first, mode) = match herd.grill_batch {
        true => (GRILL_BATCH_CHECK, GRILL_INTERACTIVE_MODE),
        false => (GRILL_CLAIM_FIRST, GRILL_MODE),
    };
    let values = [
        values,
        &[
            ("GRILL_CLAIM_FIRST", claim_first),
            ("GRILL_MODE", mode),
            ("GRILL_KEY", key),
            ("GRILL_PARAMS", params),
            ("GRILL_USAGE", usage),
            ("GRILL_CHECKS", &checks),
            ("GRILL_PROMPT", &prompt_file),
            ("GRILL_ISSUE", &steps.issue),
            ("GRILL_READ", &steps.read),
            ("GRILL_CLAIM", &steps.claim),
            ("GRILL_HAND_IN", &steps.hand_in),
            ("TRACKER_DOC", tracker::TRACKER_DOC),
        ],
    ]
    .concat();
    (
        format!("\n{}", fill(GRILL, &values)),
        fill(GRILL_PROMPT, &values),
    )
}

/// The `[template.grill-batch]` and its prompt, for the herd's tracker. Its
/// params are the issue template's, as the queue routes tasks to it.
fn grill_batch(
    herd: &Herd,
    prompt_file: &str,
    values: &[(&str, &str)],
    issue: &str,
) -> (String, String) {
    let params = issue
        .lines()
        .find_map(|line| line.strip_prefix("params = "))
        .expect("the issue template has params");
    let (batch_key, report, hold, release, table_release) = match herd.tracker.kind {
        tracker::Kind::Local => (
            "{id}",
            LOCAL_BATCH_REPORT,
            LOCAL_BATCH_HOLD,
            LOCAL_BATCH_RELEASE,
            LOCAL_BATCH_TABLE_RELEASE,
        ),
        tracker::Kind::GitHub | tracker::Kind::Other => (
            "#{number}",
            BATCH_REPORT,
            BATCH_HOLD,
            BATCH_RELEASE,
            BATCH_TABLE_RELEASE,
        ),
    };
    let (closing, unrecognized) = match herd.tracker.kind {
        tracker::Kind::Local => (LOCAL_BATCH_CLOSING, LOCAL_BATCH_UNRECOGNIZED),
        tracker::Kind::GitHub | tracker::Kind::Other => (BATCH_CLOSING, BATCH_UNRECOGNIZED),
    };
    let release_relay = herd_relay(herd, template_account(herd), "{branch}", "   ");
    let table_relay = herd_relay(herd, push_account(herd), "<branch>", "# ");
    let hold = fill(hold, values);
    let release = fill(release, &[values, &release_relay.values()].concat());
    let table_release = fill(table_release, &[values, &table_relay.values()].concat());
    let (key, task_word, done, post, wait) = match herd.tracker.kind {
        tracker::Kind::GitHub => (
            "number",
            "issue",
            GITHUB_BATCH_DONE,
            GITHUB_BATCH_POST,
            GITHUB_BATCH_WAIT,
        ),
        tracker::Kind::Other => (
            "number",
            "task",
            OTHER_BATCH_DONE,
            OTHER_BATCH_POST,
            OTHER_BATCH_WAIT,
        ),
        tracker::Kind::Local => (
            "id",
            "issue",
            LOCAL_BATCH_DONE,
            LOCAL_BATCH_POST,
            LOCAL_BATCH_WAIT,
        ),
    };
    let prefix = &herd.member_prefix.text;
    let member_name = match herd.tracker.kind {
        // A plain local id ends in its issue's number, so no plain name ends in -grill-batch.
        tracker::Kind::Local => format!("{prefix}-{{id}}-grill-batch"),
        tracker::Kind::GitHub | tracker::Kind::Other => format!("{prefix}-grill-batch-{{number}}"),
    };
    let done = fill(done, values);
    let checks = check_lines(&[&done, value(values, "MERGED")]);
    let prompt_file = toml_string(prompt_file);
    let steps = grill_steps(herd, values);
    let batch_push = match herd.github {
        Some(_) => fill(LOCAL_BATCH_GH_PUSH, values),
        None => LOCAL_BATCH_GIT_PUSH.to_string(),
    };
    let batch_https_only = match (herd.tracker.kind, &herd.github) {
        (tracker::Kind::Local, Some(_)) => member_https_only(herd, "   "),
        _ => String::new(),
    };
    let with_push = [values, &[("BATCH_PUSH", batch_push.as_str())]].concat();
    let [post, wait] = [post, wait].map(|text| fill(text, &with_push));
    // The batch's outcome runs once the human has accepted, so it waits on no one.
    let hand_in = match steps.hand_in.strip_prefix(AGREED) {
        Some(rest) => rest[..1].to_uppercase() + &rest[1..],
        None => steps.hand_in.clone(),
    };
    let values = [
        values,
        &[
            ("GRILL_KEY", key),
            ("GRILL_BATCH_NAME", &member_name),
            ("BATCH_PARAMS", params),
            ("BATCH_CHECKS", &checks),
            ("BATCH_PROMPT", &prompt_file),
            ("GRILL_ISSUE", &steps.issue),
            ("GRILL_READ", &steps.read),
            ("GRILL_HAND_IN", &hand_in),
            ("GRILL_CLAIM", &steps.claim),
            ("TASK_WORD", task_word),
            ("BATCH_POST", &post),
            ("BATCH_WAIT", &wait),
            ("BATCH_KEY", batch_key),
            ("BATCH_REPORT", report),
            ("BATCH_CLOSING", closing),
            ("BATCH_UNRECOGNIZED", unrecognized),
            ("BATCH_HOLD", &hold),
            ("BATCH_RELEASE", &release),
            ("BATCH_HTTPS_ONLY", &batch_https_only),
            ("BATCH_TABLE_RELEASE", &table_release),
            ("TRACKER_DOC", tracker::TRACKER_DOC),
        ],
    ]
    .concat();
    (
        fill(GRILL_BATCH, &values),
        fill(GRILL_BATCH_PROMPT, &values),
    )
}

/// The `[template.wayfinding]`: the rendered `issue` template's settings on a
/// `docs/` branch and a `research` name, with the tracker's wayfinding prompt.
fn wayfinding(issue: &str, kind: tracker::Kind, values: &[(&str, &str)]) -> String {
    let prompt = match kind {
        tracker::Kind::GitHub => GITHUB_WAYFINDING,
        tracker::Kind::Local => LOCAL_WAYFINDING,
        tracker::Kind::Other => OTHER_WAYFINDING,
    };
    let prefix = value(values, "MEMBER_PREFIX");
    let (issue_name, name) = match kind {
        // A plain local id ends in its issue's number, so no plain name ends in -research.
        tracker::Kind::Local => (
            format!("name = \"{prefix}-{{id}}\""),
            format!("name = \"{prefix}-{{id}}-research\""),
        ),
        _ => (
            format!("name = \"{prefix}-"),
            format!("name = \"{prefix}-research-"),
        ),
    };
    let (settings, _) = issue
        .split_once("prompt = '''")
        .expect("the issue template has a prompt");
    let settings = settings
        .replacen("[template.issue]", "[template.wayfinding]", 1)
        .replacen(&issue_name, &name, 1)
        .replacen("branch = \"{type}/", "branch = \"docs/", 1);
    format!("{settings}{}", fill(prompt, values))
}

/// The tracker doc's and `docs/agents/loopherd.md`'s word on the herd's routed
/// templates: wayfinding tasks and batch grills, each only when the herd has it.
fn sections(
    kind: tracker::Kind,
    wayfinding: bool,
    grill_batch: bool,
    needs_info: &str,
    relay: &Relay,
) -> String {
    let (wayfinding_section, batch_section) = match kind {
        tracker::Kind::GitHub => (GITHUB_WAYFINDING_SECTION, GITHUB_BATCH_SECTION),
        tracker::Kind::Local => (LOCAL_WAYFINDING_SECTION, LOCAL_BATCH_SECTION),
        tracker::Kind::Other => (OTHER_WAYFINDING_SECTION, OTHER_BATCH_SECTION),
    };
    let mut text = String::new();
    if wayfinding {
        text.push_str(wayfinding_section);
    }
    if grill_batch {
        text.push_str(&fill(
            batch_section,
            &[&[("NEEDS_INFO", needs_info)][..], &relay.values()].concat(),
        ));
    }
    text
}

const GITHUB_WAYFINDING_SECTION: &str = "
## Wayfinding tasks

A ready issue labelled `wayfinding:research`, `wayfinding:domain` or
`wayfinding:prototype` is answered rather than built. loopherd's queue routes
it to the herd's wayfinding template, whose worker resolves it with the
`research`, `domain-modeling` or `prototype` skill and opens a PR with the
output (a research note, a decision record or a prototype) on a `docs/` branch.
These are not `/wayfinder`'s `wayfinder:` labels, which loopherd doesn't route.
";
const LOCAL_WAYFINDING_SECTION: &str = "
## Wayfinding tasks

A ready issue whose `Status:` line has `wayfinding:research`,
`wayfinding:domain` or `wayfinding:prototype` is answered rather than built.
loopherd's queue routes it to the herd's wayfinding template, whose worker
resolves it with the `research`, `domain-modeling` or `prototype` skill and
hands in the output (a research note, a decision record or a prototype) on a
`docs/` branch. These are not `/wayfinder`'s `Type:` lines, which loopherd
doesn't route.
";
const OTHER_WAYFINDING_SECTION: &str = "
## Wayfinding tasks

A ready task marked `wayfinding:research`, `wayfinding:domain` or
`wayfinding:prototype` is answered rather than built. loopherd's queue routes
it to the herd's wayfinding template, whose worker resolves it with the
`research`, `domain-modeling` or `prototype` skill and hands in the output (a
research note, a decision record or a prototype) on a `docs/` branch.
";

const GITHUB_BATCH_SECTION: &str = "
## Batch grills

An open issue labelled `grilling` and `grill:batch` is grilled without the
human in the pane, ready or not. loopherd's queue routes it to the
herd's grill-batch template, whose worker answers the grill's questions itself,
posts them as one batch comment on the issue, labels it `@NEEDS_INFO@` and
stops. The human replies there: `accept all`, overrides by number, or
`discuss <n>`. Then the shepherd drops `@NEEDS_INFO@` and runs
`loopherd release <member>`, and the next feed starts a fresh member, which
writes the decision and files its issues. A `grilling` issue without
`grill:batch` waits for a live grill.
";
const LOCAL_BATCH_SECTION: &str = "
## Batch grills

An open issue file whose `Status:` line holds `grilling` and `grill:batch` is
grilled without the human in the pane, ready or not. loopherd's queue routes it
to the herd's grill-batch template, whose worker answers the grill's questions
itself, appends them as one batch under the issue's `## Comments` on its own
`docs/` branch, sets that copy's `Status:` to `@NEEDS_INFO@ grilling
grill:batch`, pushes the branch with no pull request and stops. Nothing
reaches the default branch until the human answers.

The human answers wherever they read the batch: the shepherd's pane or a
lead's question. The shepherd or lead who relays that answer does it in its
own worktree, never the member's: it checks out `origin/<branch>` detached,
appends the answer under the batch in the issue file, sets that copy's
`Status:` back to `grilling grill:batch` so the waiting check no longer passes,
commits, @RELAY_PUSH@ and switches back, then runs
`loopherd release --keep-branch <member>`. The next feed fast-forwards the
kept branch to origin's and starts a fresh member on it, which writes the
decision and files its issues. A `grilling` issue without `grill:batch` waits for a live
grill.@RELAY_HTTPS_ONLY@
";
const OTHER_BATCH_SECTION: &str = "
## Batch grills

An open task marked `grilling` and `grill:batch` is grilled without the human
in the pane, ready or not. loopherd's queue routes it to the herd's grill-batch
template, whose worker answers the grill's questions itself, comments them as
one batch on the task, marks it `@NEEDS_INFO@` and stops. The human replies
there: `accept all`, overrides by number, or `discuss <n>`. Then the shepherd
drops `@NEEDS_INFO@` and runs `loopherd release <member>`, and the next feed
starts a fresh member, which writes the decision and files its tasks. A
`grilling` task without `grill:batch` waits for a live grill.
";
/// The `herd:<name>` label a herd from after the rule (D280) feeds on.
fn herd_label(herd: &Herd) -> Option<String> {
    herd.default.map(|_| format!("herd:{}", herd.name))
}

/// The claim check's jq that depends on the herd's account.
struct Claims {
    /// The account, lowercased.
    account: String,
    /// The comment bodies that can hold a claim.
    bodies: &'static str,
}

/// The herd-label rule's text and jq for each place init writes it (D280),
/// keyed by placeholder: all but `DEFAULT` empty for a local tracker, and all
/// empty for a herd from before the rule.
fn herd_rule(
    name: &str,
    default: Option<bool>,
    kind: tracker::Kind,
    claims: &Claims,
) -> Vec<(&'static str, String)> {
    let mut rule = herd_rule_parts(name, default, kind, claims);
    for key in [
        "DEFAULT",
        "HERD_NOTE",
        "HERD_SOURCE",
        "HERD_BACKLOG",
        "HERD_BACKLOG_NOTE",
        "BACKLOG_TWICE",
        "BACKLOG_TWICE_END",
        "CLAIM_CHECK",
        "GRILL_CLAIM_CHECK",
        "FILE_LABEL",
        "LEAD_FILE_LABEL",
    ] {
        if !rule.iter().any(|(k, _)| *k == key) {
            rule.push((key, String::new()));
        }
    }
    rule
}

fn herd_rule_parts(
    name: &str,
    default: Option<bool>,
    kind: tracker::Kind,
    claims: &Claims,
) -> Vec<(&'static str, String)> {
    let Some(default) = default else {
        return vec![];
    };
    let label = format!("herd:{name}");
    let mut rule = vec![("DEFAULT", format!("default = {default}\n"))];
    let task = match kind {
        tracker::Kind::Local => return rule,
        tracker::Kind::GitHub => "issue",
        tracker::Kind::Other => "task",
    };
    let (feeds, backlog_feeds, mine, backlog_mine, words) = match default {
        true => (
            format!(
                "exactly\n# {label} or none, as this is the repo's default herd. One with two\n\
                 # herd: labels feeds no herd and stays in backlog"
            ),
            format!(
                "\n# Only issues whose herd: labels are exactly {label} or none, and ones\n\
                 # with two herd: labels, which no source feeds."
            ),
            format!(r#"$herds == ["{label}"] or $herds == []"#),
            format!(r#"$herds == [] or ($herds | length) > 1 or any($herds[]; . == "{label}")"#),
            format!("its only herd: label, if any, is {label}"),
        ),
        false => (
            format!(
                "exactly\n# {label}. Unlabeled ones feed the repo's default herd, and one with\n\
                 # two herd: labels feeds no herd and stays in backlog"
            ),
            format!(
                "\n# Only issues labelled {label}, ones with a second herd: label included,\n\
                 # which no source feeds."
            ),
            format!(r#"$herds == ["{label}"]"#),
            format!(r#"any($herds[]; . == "{label}")"#),
            format!("its only herd: label is {label}"),
        ),
    };
    let article = if task == "issue" { "An" } else { "A" };
    rule.push((
        "HERD_NOTE",
        format!("\n# {article} {task} feeds this herd only when its herd: labels are {feeds}."),
    ));
    rule.push(("FILE_LABEL", format!(", each labelled `{label}`")));
    rule.push((
        "LEAD_FILE_LABEL",
        format!(" Label each {task} you file `{label}`, so it stays with this herd."),
    ));
    if kind == tracker::Kind::Other {
        return rule;
    }
    let herds = r#"([$labels[] | select(startswith("herd:"))] | unique) as $herds"#;
    rule.extend([
        ("HERD_SOURCE", format!("  | {herds}\n  | select({mine})\n")),
        (
            "HERD_BACKLOG",
            format!("  | {herds}\n  | select({backlog_mine})\n"),
        ),
        ("HERD_BACKLOG_NOTE", backlog_feeds),
        ("BACKLOG_TWICE", "($herds | length) > 1 or (".to_string()),
        ("BACKLOG_TWICE_END", ")".to_string()),
    ]);
    let Claims { account, bodies } = claims;
    let check = format!(
        "first check it's yours:
`@GH_TOKEN@ gh issue view {{number}} --repo @OWNER_REPO@ --json state,assignees,labels,comments --jq '([.labels[].name | ascii_downcase | select(startswith(\"herd:\"))] | unique) as $herds | [{bodies} | select(startswith(\"claimed by \"))][-1] as $claim | .state == \"OPEN\" and (.assignees == [] or ($claim == \"claimed by {{name}}\" and all(.assignees[].login | ascii_downcase; . == {account}))) and ({mine})'`
must print `true`: open, {words}, and unassigned or held by your latest
`claimed by`; else claim nothing:
`loopherd report --kind question \"#{{number}} isn't herd {name}'s: <why>\"`
and stop. Then claim it: "
    );
    rule.push(("CLAIM_CHECK", check.replace('\n', "\n   ")));
    rule.push(("GRILL_CLAIM_CHECK", check));
    rule
}

/// The `[template.groom]` for the herd's tracker.
fn groom(herd: &Herd, values: &[(&str, &str)]) -> Result<String> {
    let (read, forms, never) = match herd.tracker.kind {
        tracker::Kind::GitHub => (GITHUB_GROOM_READ, GITHUB_GROOM_FORMS, GITHUB_GROOM_NEVER),
        tracker::Kind::Local => (LOCAL_GROOM_READ, LOCAL_GROOM_FORMS, LOCAL_GROOM_NEVER),
        tracker::Kind::Other => (OTHER_GROOM_READ, OTHER_GROOM_FORMS, OTHER_GROOM_NEVER),
    };
    let repo = herd.repo.to_string_lossy();
    let checkout = prompt_text(&format!("'{}'", repo.replace('\'', r"'\''")))?;
    let status_awk = prompt_text(LOCAL_STATUS_AWK)?;
    let values = [
        values,
        &[
            ("CHECKOUT", checkout.as_str()),
            ("STATUS_AWK", status_awk.as_str()),
            ("GROOM_QUOTES", LOCAL_GROOM_QUOTES),
            ("NEEDS_SPEC", LOCAL_GROOM_NEEDS_SPEC),
        ],
    ]
    .concat();
    let snippets = [read, forms, never].map(|text| fill(text, &values));
    let values = [
        values.as_slice(),
        &[
            ("GROOM_READ", snippets[0].as_str()),
            ("GROOM_FORMS", &snippets[1]),
            ("GROOM_NEVER", &snippets[2]),
        ],
    ]
    .concat();
    Ok(fill(GROOM, &values))
}

fn write(paths: &Paths, herd: Herd, writing: &dyn Fn(&str) -> Result<()>) -> Result<Vec<String>> {
    let Herd {
        repo,
        name,
        github,
        tracker,
        ..
    } = &herd;
    let herd_file = paths.definitions.location(name)?;
    let lead_file = lead_file(paths, name);
    let herd_files = rendered(paths, &herd)?.files;
    let mut lines = match github {
        Some(github) if tracker.kind == tracker::Kind::GitHub => create_labels(
            &github.token,
            &github.slug,
            &wanted_labels(
                &tracker.labels,
                herd_label(&herd).as_deref(),
                herd.wayfinding,
                herd.grill_batch,
            ),
        )?,
        _ => vec![],
    };
    let prompts: Vec<(&Path, &str)> = herd_files
        .iter()
        .filter(|(path, _)| *path != herd_file)
        .map(|(path, text)| (prompt_file(path), text.as_str()))
        .collect();
    let definition = herd_files
        .iter()
        .find(|(path, _)| *path == herd_file)
        .map(|(_, text)| text.as_str())
        .context("init renders no herd file")?;
    let created = herd::create(paths, name, definition, &prompts, &|| writing(name))?;
    let mut written = herd::NewFiles::default();
    for doc in &herd.docs {
        let done = match doc.append {
            true => doc.append_to(repo),
            false => written.new_file(&repo.join(doc.path), &doc.text),
        };
        if let Err(e) = done {
            written.undo();
            created.undo();
            return Err(e);
        }
    }
    if !herd.new_lead_defaults.is_empty() {
        let config = herd::config_file(paths);
        if let Err(e) = crate::config::set_lead_switches(&config, &herd.new_lead_defaults) {
            written.undo();
            created.undo();
            return Err(e);
        }
        lines.push(format!(
            "set the lead defaults in {}: {}",
            config.display(),
            lead_default_list(&herd.new_lead_defaults)
        ));
    }
    lines.push(format!("wrote {}", herd_file.display()));
    if herd.lead {
        lines.push(format!("wrote {}", lead_file.display()));
    }
    lines.push(format!("wrote {}", grill_file(paths, name).display()));
    if herd.grill_batch {
        lines.push(format!("wrote {}", grill_batch_file(paths, name).display()));
    }
    lines.extend(herd.docs.iter().map(agents::Doc::done));
    let mut steps = vec![format!(
        "Open Claude in {} once and accept its trust dialog; members can't start past \
         it, and init never accepts it for you.",
        repo.display()
    )];
    if tracker.kind == tracker::Kind::Other {
        lines.push(
            "The tracker isn't one init has snippets for, so the herd holds placeholders, \
             and `loopherd herds` reports it invalid until its queue source is filled."
                .into(),
        );
        steps.push(format!(
            "{FILL_IN}, in {}: [queue] source, [queue] backlog, [template.issue] done, {}\
             and each prompt step marked (fill in).",
            herd_file.display(),
            match herd.wayfinding {
                true => "[template.wayfinding] done, ",
                false => "",
            }
        ));
        if herd.lead {
            steps.push(format!(
                "{FILL_IN}, in {}: the line marked (fill in).",
                lead_file.display()
            ));
        }
        steps.push(format!(
            "{FILL_IN}, in {}: [template.grill] done, and in {} each line marked (fill in).",
            herd_file.display(),
            grill_file(paths, name).display()
        ));
        if herd.grill_batch {
            steps.push(format!(
                "{FILL_IN}, in {}: [template.grill-batch] done, and in {} each line marked \
                 (fill in).",
                herd_file.display(),
                grill_batch_file(paths, name).display()
            ));
        }
        steps.push(
            "Fill in each section of docs/agents/loopherd.md marked (fill in), or adapt the \
             doc to the same tracker if it was already there."
                .into(),
        );
    }
    if !has_origin(repo) {
        steps.push(
            "Add an origin remote (`git remote add origin <url>`): members branch from it, \
             and `loopherd feed` fails without one."
                .into(),
        );
    }
    steps.extend(herd.agents_steps.iter().cloned());
    if herd.docs.iter().any(|doc| doc.path == agents::SHEPHERD_DOC) {
        steps.push(format!(
            "Fill in {}, the shepherd's runbook for this repo; `loopherd docs runbook` \
             says what each section holds.",
            agents::SHEPHERD_DOC
        ));
    }
    steps.push(
        "Tailor the herd to the repo per \"Setting up a project\" in `loopherd --skill --section shepherd`.".into(),
    );
    if !herd.docs.is_empty() {
        let paths: Vec<String> = herd.docs.iter().map(|doc| doc.path.to_string()).collect();
        steps.push(format!(
            "Review and commit what init wrote in the repo: {}.",
            and_list(&paths)
        ));
    }
    steps.extend([
        "loopherd herds".into(),
        format!("loopherd feed {name} --dry-run"),
    ]);
    if herd.merge_guard == Some(MergeGuard::Credentials) {
        steps.push(format!(
            "loopherd merge-guard {name}, then make and store the lead's token as it says"
        ));
    }
    if herd.lead {
        steps.push(format!("loopherd lead {name}"));
    }
    lines.push("Next:".into());
    for (n, step) in steps.iter().enumerate() {
        lines.push(format!("  {}. {step}", n + 1));
    }
    Ok(lines)
}

/// Refuses a new file whose nearest existing directory init can't write in.
fn refuse_unwritable(new_files: impl IntoIterator<Item = PathBuf>) -> Result<()> {
    for path in new_files {
        // A relative path's walk ends at "", the cwd.
        let cwd_for_empty = |dir: &Path| match dir.as_os_str().is_empty() {
            true => Path::new(".").to_path_buf(),
            false => dir.to_path_buf(),
        };
        let Some(dir) = path
            .ancestors()
            .skip(1)
            .map(cwd_for_empty)
            .find(|dir| fs::symlink_metadata(dir).is_ok())
        else {
            continue;
        };
        if !dir.exists() {
            bail!(
                "{} is a dangling symlink; init won't write through it",
                dir.display()
            );
        }
        crate::platform::can_write(&dir).with_context(|| format!("write {}", path.display()))?;
    }
    Ok(())
}

/// A herd prompt file's name, as the herds store takes it, from its rendered path.
fn prompt_file(path: &Path) -> &Path {
    path.file_name().map_or(path, Path::new)
}

/// `a`, `a and b`, `a, b and c`.
pub(crate) fn and_list(items: &[String]) -> String {
    match items.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
        _ => items.join(""),
    }
}

fn refuse_taken_name(paths: &Paths, herd: &str, repo: &Path) -> Result<()> {
    if paths.definitions.stored(herd).is_ok_and(|s| s.is_some()) {
        refuse_other_repo(paths, herd, repo)?;
        bail!(
            "{} already exists; init never replaces a herd file",
            paths.definitions.location(herd)?.display()
        );
    }
    let grill_file = grill_file(paths, herd);
    if paths.definitions.has_prompt(prompt_file(&grill_file)) {
        bail!(
            "{} already exists; init never replaces a grill prompt",
            grill_file.display()
        );
    }
    Ok(())
}

fn refuse_other_repo(paths: &Paths, herd: &str, repo: &Path) -> Result<()> {
    if let Ok(other) = herd::repo(paths, herd)
        && !same_dir(&other, repo)
    {
        bail!(
            "herd {herd} already points at {}; pass --herd <name> to name this repo's herd",
            other.display()
        );
    }
    Ok(())
}

/// Refuses a new herd while one of `others`, the GitHub herds on `repo`, feeds
/// issues whatever their `herd:` labels.
fn refuse_unfiltered_herd(paths: &Paths, others: &[String], repo: &Path) -> Result<()> {
    for other in others {
        let source = rerun::queue_source(&paths.definitions.read(other)?).unwrap_or_default();
        let feeds_every_issue =
            !source.trim().is_empty() && !source.to_ascii_lowercase().contains("herd:");
        if feeds_every_issue {
            bail!(
                "herd {other}'s [queue] source has no herd: label filter, so it feeds every \
                 issue on {} and a second herd would race it; the `default` key alone filters \
                 nothing, so take the herd-label filter and claim check `loopherd init --herd \
                 {other} --diff` shows into {}, and run this again",
                repo.display(),
                paths.definitions.location(other)?.display()
            );
        }
    }
    Ok(())
}

/// The herd that runs `repo`, refusing several; an error for a herd file init can't read.
fn herd_running(paths: &Paths, repo: &Path) -> Result<Option<String>> {
    one_running(herds_running(paths, repo)?, repo)
}

/// The herds that run `repo`; an error for a herd file init can't read.
pub fn herds_running(paths: &Paths, repo: &Path) -> Result<Vec<String>> {
    let mut running = vec![];
    for other in paths.definitions.names()? {
        if !paths.definitions.defines(&other).unwrap_or(false) {
            continue;
        }
        let file = paths.definitions.location(&other)?;
        let other_repo = herd::repo(paths, &other).with_context(|| {
            format!(
                "can't tell which repo {} runs; fix or remove it",
                file.display()
            )
        })?;
        if same_dir(&other_repo, repo) {
            running.push(other);
        }
    }
    Ok(running)
}

/// The `herd:<name>` label a task needs for `herd` to feed it, `None` for its
/// repo's default herd (D280). A herd with no `default` key takes every task
/// unless another herd runs its repo.
pub fn feed_label(paths: &Paths, herd: &str) -> Option<String> {
    let default = herd_table(paths, herd)?
        .get("default")
        .and_then(toml::Value::as_bool);
    let labelled = match default {
        Some(default) => !default,
        None => {
            let repo = herd::repo(paths, herd).ok()?;
            herds_running(paths, &repo).is_ok_and(|herds| herds.len() > 1)
        }
    };
    labelled.then(|| format!("herd:{herd}"))
}

/// The answers an earlier init left in its herd file, for `--diff` to render with.
struct Recorded {
    member_prefix: MemberPrefix,
    lead: bool,
    merge_guard: Option<MergeGuard>,
    max: Option<u64>,
    context_limit: Option<Limit>,
    /// The worker prompt's checklist items that are a bare `check`; a reworded one is skipped.
    checks: Vec<String>,
    /// Whether any checklist item was reworded.
    checks_reworded: bool,
    /// The default branch the worker prompt names.
    branch: Option<String>,
    /// The `owner/name` that `merged` checks PRs on.
    github: Option<String>,
    /// The gh account the herd's commands take their token from.
    account: Option<String>,
    has_merged: bool,
    groom: bool,
    grill: bool,
    wayfinding: bool,
    grill_batch: bool,
    default: Option<bool>,
    /// Whether the worker prompt runs gh as the login itself, not `{gh_account}`.
    literal_account: bool,
    /// Whether the `merged` check ends as [`UNNAMED_MERGES`] does.
    unnamed_merges: bool,
}

impl Recorded {
    fn read(paths: &Paths, name: &str) -> Option<Recorded> {
        let text = paths.definitions.read(name).ok()?;
        let herd: toml::Table = text.parse().ok()?;
        let issue = herd
            .get("template")
            .and_then(|t| t.get("issue"))
            .and_then(toml::Value::as_table);
        let number = |value: Option<&toml::Value>| {
            value
                .and_then(toml::Value::as_integer)
                .and_then(|n| u64::try_from(n).ok())
        };
        let prompt = issue
            .and_then(|t| t.get("prompt"))
            .and_then(toml::Value::as_str)
            .unwrap_or_default();
        let items: Vec<&str> = prompt
            .lines()
            .skip_while(|line| !line.starts_with("4. Before calling it done"))
            .skip(1)
            .map_while(|line| line.strip_prefix("   - "))
            .collect();
        let checks: Vec<String> = items
            .iter()
            .filter_map(|item| item.strip_prefix('`')?.strip_suffix('`'))
            .map(|check| check.replace("{{", "{").replace("}}", "}"))
            .collect();
        let branch = prompt.lines().find_map(|line| {
            let branch = line.strip_prefix("If ")?.split_once(" moves under you")?.0;
            Some(branch.to_string())
        });
        let literal = text.split(TOKEN_FOR).skip(1).find_map(|rest| {
            let account = rest.split(|c: char| c == ')' || c.is_whitespace()).next()?;
            is_github_name(account).then(|| account.to_string())
        });
        let account = (herd.get("gh_account").and_then(toml::Value::as_str))
            .map(String::from)
            .or(literal);
        let source = (herd.get("queue"))
            .and_then(|q| q.get("source"))
            .and_then(toml::Value::as_str);
        Some(Recorded {
            member_prefix: MemberPrefix::recorded(
                issue
                    .and_then(|t| t.get("name"))
                    .and_then(toml::Value::as_str),
                source,
            ),
            checks_reworded: checks.len() != items.len(),
            account,
            branch,
            lead: herd.contains_key("lead"),
            merge_guard: match herd.get("lead").and_then(|l| l.get("merge_guard")) {
                Some(value) => value.clone().try_into().ok(),
                None => None,
            },
            max: number(herd.get("queue").and_then(|q| q.get("max"))),
            context_limit: issue
                .and_then(|t| t.get("context_limit"))
                .and_then(|limit| limit.clone().try_into().ok()),
            checks,
            github: issue
                .and_then(|t| t.get("merged"))
                .and_then(toml::Value::as_str)
                .and_then(|merged| {
                    let list = "gh pr list --repo ";
                    let (at, _) = merged
                        .match_indices(list)
                        .find(|(at, _)| *at == 0 || merged[..*at].ends_with(' '))?;
                    merged[at + list.len()..].split_whitespace().next()
                })
                .map(String::from),
            has_merged: issue.is_some_and(|t| t.contains_key("merged")),
            grill: herd
                .get("template")
                .is_some_and(|t| t.get("grill").is_some()),
            groom: herd
                .get("template")
                .is_some_and(|t| t.get("groom").is_some()),
            wayfinding: herd
                .get("template")
                .is_some_and(|t| t.get("wayfinding").is_some()),
            grill_batch: herd
                .get("template")
                .is_some_and(|t| t.get("grill-batch").is_some()),
            default: herd.get("default").and_then(toml::Value::as_bool),
            literal_account: !gh_account::literal_logins(prompt).is_empty(),
            unnamed_merges: issue
                .and_then(|t| t.get("merged"))
                .and_then(toml::Value::as_str)
                .is_some_and(|merged| merged.ends_with(UNNAMED_MERGES)),
        })
    }
}

/// The branch the local origin/HEAD names; asks no remote.
fn origin_head(repo: &Path) -> Result<Option<String>> {
    Ok(symbolic_ref(repo, "refs/remotes/origin/HEAD")?
        .map(|head| head.strip_prefix("origin/").unwrap_or(&head).to_string()))
}

fn symbolic_ref(repo: &Path, name: &str) -> Result<Option<String>> {
    let out = Command::new("git")
        .args(["symbolic-ref", "--quiet", "--short", name])
        .current_dir(repo)
        .output()
        .context("run git")?;
    Ok(out
        .status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string()))
}

fn has_origin(repo: &Path) -> bool {
    Command::new("git")
        .args(["remote", "get-url", "origin"])
        .current_dir(repo)
        .output()
        .is_ok_and(|out| out.status.success())
}

/// `origin`'s GitHub owner and repo name.
fn github_repo(repo: &Path) -> Result<(String, String)> {
    let output = Command::new("git")
        .args(["remote", "get-url", "origin"])
        .current_dir(repo)
        .output()
        .context("run git")?;
    if !output.status.success() {
        bail!(
            "{} has no origin remote; pass --repo <owner>/<name>",
            repo.display()
        );
    }
    let url = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let parts = github_path(&url).map(|path| {
        let path = path.trim_end_matches('/');
        let path = path.strip_suffix(".git").unwrap_or(path);
        path.split('/').map(String::from).collect::<Vec<_>>()
    });
    match parts.as_deref() {
        Some([owner, name]) if is_github_name(owner) && is_github_name(name) => {
            Ok((owner.clone(), name.clone()))
        }
        _ => bail!("origin {url} is not a GitHub repo; pass --repo <owner>/<name>"),
    }
}

/// The path of a `github.com` remote URL, whatever the host's case, scp-like
/// (`git@github.com:o/r`) or with a scheme, a user and a port
/// (`ssh://git@ssh.github.com:443/o/r`).
fn github_path(url: &str) -> Option<&str> {
    let (authority, path) = match url.split_once("://") {
        Some((_, rest)) => rest.split_once('/')?,
        None => url.split_once(':')?,
    };
    let host = authority.rsplit('@').next()?.split(':').next()?;
    crate::github::is_github_com(host).then_some(path)
}

/// Safe to put unquoted in the herd's shell commands and prompts, and not
/// an option, a path step (`.` or `..`) or a `.git` suffix. A leading dot is
/// allowed: GitHub repos like `<org>/.github` have one.
pub(crate) fn is_github_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && !name.starts_with('-')
        && !name.ends_with(".git")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// `wanted` if gh is logged in as it, else the logged-in account named
/// `owner` (the remote's owner, or a re-run's account), asked on a terminal
/// from the logged-in ones, defaulting to the only one when none matches and
/// saying that it isn't the owner.
fn account(owner: &str, wanted: Option<&str>, ask: &ask::Asker) -> Result<String> {
    let logins = gh_logins()?;
    let logins: Vec<&str> = logins.iter().map(String::as_str).collect();
    if logins.is_empty() {
        bail!("gh has no logged-in account; run `gh auth login`");
    }
    let found = logins.join(", ");
    let logged_in = |name: &str| logins.iter().find(|l| l.eq_ignore_ascii_case(name));
    let unmatched = Unmatched {
        owner: owner.to_string(),
        found: found.clone(),
    };
    if wanted.is_none() && !ask.terminal && logged_in(owner).is_none() {
        return Err(unmatched.into());
    }
    let (default, explanation) = match (logged_in(owner), logins.as_slice()) {
        (Some(login), _) => (Some(*login), explain::GH_ACCOUNT.to_string()),
        (None, [only]) => (
            Some(*only),
            format!(
                "{}\nThe remote owner is {owner}, but gh is logged in only as {only}, the default here.",
                explain::GH_ACCOUNT
            ),
        ),
        (None, _) => (None, explain::GH_ACCOUNT.to_string()),
    };
    ask.value(
        &format!("gh account (logged in: {found})"),
        &explanation,
        wanted,
        default,
        &format!(
            "{}; type one of those logins at the prompt, or pass --gh-account <login>",
            unmatched.reason()
        ),
        |wanted| match (wanted, logged_in(wanted)) {
            ("", _) => bail!("type one of the logged-in logins: {found}"),
            (_, Some(login)) => Ok(login.to_string()),
            (_, None) => bail!("gh has no logged-in account {wanted} (found: {found})"),
        },
    )
}

/// No logged-in gh account matches the remote's owner, and none was named.
#[derive(Debug)]
struct Unmatched {
    owner: String,
    found: String,
}

impl Unmatched {
    fn reason(&self) -> String {
        format!(
            "no logged-in gh account matches the remote owner {} (found: {})",
            self.owner, self.found
        )
    }
}

impl std::fmt::Display for Unmatched {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}; pass --gh-account <login>", self.reason())
    }
}

impl std::error::Error for Unmatched {}

/// The labels the herd's queue and workers use: name, description and color.
fn wanted_labels<'a>(
    labels: &'a tracker::Labels,
    herd_label: Option<&'a str>,
    wayfinding: bool,
    grill_batch: bool,
) -> Vec<(&'a str, &'a str, &'a str)> {
    let mut wanted = vec![
        (
            labels.ready_for_agent.as_str(),
            "Fully specified; an agent may claim it",
            "0E8A16",
        ),
        (
            &labels.needs_info,
            "Stopped on a question for the human",
            "D876E3",
        ),
        (
            &labels.ready_for_human,
            "Needs a human to work it",
            "FBCA04",
        ),
        ("blocked", "Waiting on other issues", "B60205"),
    ];
    wanted.extend(herd_label.map(|label| (label, "Feeds the herd it names", "C5DEF5")));
    if wayfinding {
        wanted.extend(wayfinding_labels());
    }
    if grill_batch {
        wanted.extend([
            ("grilling", "A decision to grill before building", "5319E7"),
            (
                "grill:batch",
                "Grilled unattended, as one batch to review",
                "5319E7",
            ),
        ]);
    }
    wanted
}

fn wayfinding_labels() -> [(&'static str, &'static str, &'static str); 3] {
    WAYFINDING_SKILLS.map(|(label, _, description)| (label, description, "1D76DB"))
}

/// A label's name, description and color.
type Label<'a> = (&'a str, &'a str, &'a str);

/// Each of `wanted` that the repo lacks.
fn missing_labels<'a>(
    token: Option<&str>,
    slug: &str,
    wanted: &[Label<'a>],
) -> Result<Vec<Label<'a>>> {
    let existing = gh(
        token,
        &[
            "label", "list", "--repo", slug, "--limit", "1000", "--json", "name", "--jq",
            ".[].name",
        ],
    )?;
    let has = |name: &str| (existing.lines()).any(|label| label.eq_ignore_ascii_case(name));
    Ok((wanted.iter().copied())
        .filter(|(name, ..)| !has(name))
        .collect())
}

/// Creates each of `wanted` that the repo lacks, one line per label created.
fn create_labels(token: &str, slug: &str, wanted: &[Label]) -> Result<Vec<String>> {
    let mut created = vec![];
    for (name, description, color) in missing_labels(Some(token), slug, wanted)? {
        gh(
            Some(token),
            &[
                "label",
                "create",
                name,
                "--repo",
                slug,
                "--description",
                description,
                "--color",
                color,
            ],
        )?;
        created.push(format!("created label {name} in {slug}"));
    }
    Ok(created)
}

/// How long gh gets to report its logins, which it checks against GitHub.
const GH_LOGINS_TIMEOUT: Duration = Duration::from_secs(20);

/// The github.com logins gh holds that are usable GitHub names. A gh too old
/// for `auth status --json` is read from its plain `auth status` lines instead.
pub(crate) fn gh_logins() -> Result<Vec<String>> {
    gh_logins_from(Path::new("gh"), GH_LOGINS_TIMEOUT)
}

/// [`gh_logins`] from the gh at `program`, failing if a call outlasts `timeout`.
fn gh_logins_from(program: &Path, timeout: Duration) -> Result<Vec<String>> {
    let gh_output = |args: &[&str]| -> Result<std::process::Output> {
        let mut command = Command::new(program);
        command.args(args).env_remove("GH_TOKEN");
        crate::shell::run_tree_within(&mut command, timeout)
            .context(GhFailed(GH_NOT_RUN.into()))?
            .with_context(|| GhFailed(format!("gh {} timed out after {timeout:?}", args.join(" "))))
    };
    let args = [
        "auth",
        "status",
        "--json",
        "hosts",
        "--jq",
        r#".hosts["github.com"][]?.login"#,
    ];
    let output = gh_output(&args)?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|l| is_login(l))
            .map(String::from)
            .collect());
    }
    if !stderr.contains("unknown flag: --json") {
        return Err(gh_error(&args, &stderr));
    }
    // Plain auth status prints on stdout or stderr depending on the gh version,
    // and gh before 2.54 exits 0 even when every account fails, so the exit
    // code says nothing; any output without a login is gh's failure.
    let args = ["auth", "status", "--hostname", "github.com"];
    let output = gh_output(&args)?;
    let text = [output.stdout, output.stderr].concat();
    let text = String::from_utf8_lossy(&text);
    let logins: Vec<String> = text
        .lines()
        .filter_map(plain_login)
        .filter(|l| is_login(l))
        .map(String::from)
        .collect();
    if logins.is_empty() && !text.trim().is_empty() {
        return Err(gh_error(&args, &text));
    }
    Ok(logins)
}

/// gh before 2.40 prints `Logged in to github.com as  (keyring)` with an
/// empty login when its user lookup fails, which would read as `(keyring)`.
fn is_login(name: &str) -> bool {
    is_github_name(name) && !name.starts_with('.')
}

/// The login on a plain `gh auth status` line, in its newer
/// `Logged in to github.com account <login>` or older `… as <login>` form.
fn plain_login(line: &str) -> Option<&str> {
    let (_, rest) = line.split_once("Logged in to github.com ")?;
    let rest = rest
        .strip_prefix("account ")
        .or_else(|| rest.strip_prefix("as "))?;
    rest.split_whitespace().next()
}

/// gh's stdout; `token` runs it as that account, else as gh's own login.
fn gh(token: Option<&str>, args: &[&str]) -> Result<String> {
    let output = gh_output(token, args)?;
    if !output.status.success() {
        return Err(gh_error(args, &String::from_utf8_lossy(&output.stderr)));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// gh didn't run, or failed without GitHub's answer, so a later run may work.
#[derive(Debug)]
struct GhFailed(String);

impl std::fmt::Display for GhFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for GhFailed {}

const GH_NOT_RUN: &str = "run gh; is the GitHub CLI installed?";

/// The failure of `gh <args>` that said `said`: a [`GhFailed`], unless gh has
/// no login or GitHub answered that the repo or the login isn't good.
fn gh_error(args: &[&str], said: &str) -> anyhow::Error {
    let error = format!("gh {}: {}", args.join(" "), said.trim());
    let answers = [
        "You are not logged into any",
        "Could not resolve to a Repository",
        "HTTP 401",
        "HTTP 404",
    ];
    match answers.iter().any(|answer| said.contains(answer)) {
        true => anyhow::anyhow!(error),
        false => GhFailed(error).into(),
    }
}

/// Whether `error` came of gh failing, rather than of the herd's setup.
fn may_pass(error: &anyhow::Error) -> bool {
    error.downcast_ref::<GhFailed>().is_some()
}

fn gh_output(token: Option<&str>, args: &[&str]) -> Result<std::process::Output> {
    let mut command = Command::new("gh");
    command.args(args);
    match token {
        Some(token) => command.env("GH_TOKEN", token),
        None => command.env_remove("GH_TOKEN"),
    };
    command.output().context(GhFailed(GH_NOT_RUN.into()))
}

/// `value` as literal text inside the worker prompt, a `'''` TOML string
/// whose `{key}` placeholders loopherd fills.
fn prompt_text(value: &str) -> Result<String> {
    if value.contains("'''") || value.chars().any(|c| c.is_control()) {
        bail!("{value:?} can't go in the worker prompt: it has ''' or a control character");
    }
    Ok(value.replace('{', "{{").replace('}', "}}"))
}

/// `text` with each `@KEY@` of `values` replaced in one pass, so a value
/// naming another key stays literal.
fn fill(text: &str, values: &[(&str, &str)]) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find('@') {
        out.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        let value = after.split_once('@').and_then(|(key, _)| {
            values
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| (key.len(), *value))
        });
        match value {
            Some((len, value)) => {
                out.push_str(value);
                rest = &after[len + 1..];
            }
            None => {
                out.push('@');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

fn toml_string(value: &str) -> String {
    toml_edit::Value::from(value).to_string().trim().to_string()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn fake_gh(dir: &Path, script: &str) -> PathBuf {
        let gh = dir.join("gh");
        crate::test_fakes::executable(&gh, format!("#!/bin/sh\n{script}\n"));
        gh
    }

    #[test]
    fn a_gh_that_hangs_fails_the_logins_once_its_time_is_up() {
        let dir = tempfile::tempdir().unwrap();
        let gh = fake_gh(dir.path(), "sleep 30");
        let started = std::time::Instant::now();
        let err = gh_logins_from(&gh, Duration::from_millis(200)).unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(format!("{err:#}").contains("timed out"), "{err:#}");
    }

    #[test]
    fn a_gh_that_answers_in_time_gives_its_logins() {
        let dir = tempfile::tempdir().unwrap();
        let gh = fake_gh(dir.path(), "echo junderdo");
        assert_eq!(
            gh_logins_from(&gh, Duration::from_secs(10)).unwrap(),
            ["junderdo"]
        );
    }
}
