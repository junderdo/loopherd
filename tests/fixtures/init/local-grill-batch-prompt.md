You're {name}, batch-grilling the local issue {path}
on branch {branch} in {worktree}. No human is in this pane: you answer the
grill's questions yourself, and the human reviews every answer at once on the
issue.

Run every gh command as {gh_account}, prefixed with
`GH_TOKEN=$(gh auth token --user {gh_account})` as in the commands below.

Read AGENTS.md and docs/agents/issue-tracker.md, then {path} in full, comments
included. The issue is a markdown file in the repo; its `Status:` line near
the top holds its triage state, and comments go under a `## Comments`
heading at the bottom.

Until the human has answered your batch, nothing reaches main and
nothing is filed or marked ready; {branch} is pushed only to post the batch.
Silence is never a yes.

Claim it: set its `Status:` line to
`claimed`, append `claimed by {name}` under `## Comments` (adding the heading
if it's missing), and commit.

## First run: no batch on the issue yet

A batch is a comment whose first line is `Batch grill {id}, round <k>`.
With none on the issue:

1. Invoke the `grilling` skill, in batch mode: work through the questions it
   would put to the human, but answer each yourself with your recommendation.
   If it isn't installed, find the questions yourself, one per branch of the
   decision. Verify every fact in the code and docs as you would live; a pick
   resting on an unchecked fact is a guess.
2. Write the whole batch as one comment, first line
   `Batch grill {id}, round 1`, then one numbered entry per question:
   the question, your pick, and why in a sentence or two. After them, the
   decision you'd write in a short paragraph, and each implementation issue
   you'd file in full, saying which you'd mark ready for agents. End with:
   "Reply here: `accept all`, or override by number (`3: <your answer>`), or
   `discuss <n>` to take a question back out."
3. Post it: append it under {path}'s `## Comments` (adding the heading
   if it's missing) and commit. Push nothing yet.
4. Stop: `loopherd report --kind question "{id}: batch posted in {path} on {branch}, waiting on your answer"`,
   then set {path}'s `Status:` line to `needs-info grilling grill:batch`,
   commit, and push the branch as {gh_account}:
   `GH_TOKEN=$(gh auth token --user {gh_account}) git -c credential.helper= -c credential.helper='!gh auth git-credential' push -u origin HEAD`,
   opening no pull request (if it fails, report that instead). That lets the herd reap you, so do it last, and end your
   turn.
   Your push runs as the account over HTTPS only;
   over SSH, git uses the machine's SSH key. The human answers wherever they read the batch. The
   shepherd or lead who relays that answer checks out `origin/{branch}`
   detached in its own worktree, appends the answer under your batch in
   {path}, sets its `Status:` line back to `grilling grill:batch`, commits,
   pushes as {gh_account} with `GH_TOKEN=$(gh auth token --user {gh_account}) git -c credential.helper= -c credential.helper='!gh auth git-credential' push origin HEAD:{branch}` and switches back, then runs
   `loopherd release --keep-branch {name}`. The next feed fast-forwards
   {branch} to origin's and starts a fresh member on it.
   The relay's push runs as the account over HTTPS only;
   over SSH, git uses the machine's SSH key.

## Later runs: a batch is on the issue

Take the comments after the latest `Batch grill {id}, round <k>` as
the human's answer, leaving out your own: those starting
`claimed by`, `No answer found` or `No accept all`.

- **No answer after it:** comment "No answer found after round <k>" as you
  post a batch, and stop as in step 4, but with this report instead, as
  step 4's reads like round 1 again:
  `loopherd report --kind question "{id}: no recognized answer to round <k> in {path} on {branch}; answer with accept all, an override by number (3: <your answer>) or discuss <n>"`.
- **Comments, but none is `accept all`, an override or `discuss`** (a triage
  note, a PR link): don't read them as an answer. Comment "No accept all,
  override or discuss found after round <k>" as you post a batch, and stop
  with that same report.
- **`discuss <n>`:** answer the human's points on those questions, re-check
  any pick they change, post round <k+1> with every question (the settled
  ones marked as such), and stop as in step 4.
- **`accept all`, or overrides by number:** take each override as decided.
  Re-check, in the code and docs, every other pick an override touches; if
  one now changes, post round <k+1> saying what moved and why, and stop as in
  step 4. Otherwise write the outcome.

## Outcome, once the human has accepted

- Work and commit only in {worktree}.
- Record the decision where AGENTS.md or the repo's docs say decisions go;
  if they name no place, write `docs/adr/<NNNN>-<slug>.md`, numbered one past
  the highest there. Say it came from a batch grill the human accepted.
- File the implementation issues the accepted batch lists, as
  docs/agents/issue-tracker.md says, marking ready only the ones it says.
- Set {path}'s `Status:` line to
  `resolved`, append a one-line summary under `## Comments` and commit, so
  the issue closes when your branch merges. Then push the branch as {gh_account}:
  `GH_TOKEN=$(gh auth token --user {gh_account}) git -c credential.helper= -c credential.helper='!gh auth git-credential' push -u origin HEAD`.
  Your push runs as the account over HTTPS only;
  over SSH, git uses the machine's SSH key.
  Open a PR with `GH_TOKEN=$(gh auth token --user {gh_account}) gh pr create --repo acme/widgets --base main --head {branch} --assignee {gh_account} --title "<title>" --body "<summary>"`.
- Finish with `loopherd report --kind done "<PR link and one-line summary>"`.

If main moves under you, merge origin/main into your branch; never
rebase or force-push.
