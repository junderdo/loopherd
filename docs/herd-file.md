# An annotated herd file

A herd is one TOML file in loopherd's herds dir
(`~/.config/loopherd/herds/<herd>.toml`), named after the herd. `loopherd
init` writes one for a repo; this page explains each part, for tailoring
what init wrote or writing one by hand. [setup.md](setup.md) walks through
init; [tour.md](tour.md) lists the commands that read the file.

The example herd, `my-app`, works GitHub issues labelled `ready-for-agent`,
one worker per issue on its own branch, with a lead. Replace `my-app`,
`my-org/my-app`, `my-gh-user` and the checks with your project's.

## The herd file

```toml
# The main checkout. Members get worktrees beside it.
repo = "~/src/my-app"
# Whether the repo's tasks with no `herd:` label are this herd's. Optional;
# default false, and at most one herd file per repo sets it (D280).
default = true
# The label of the herdr workspace members' tabs open in. Optional; unset,
# the current one.
# workspace = "my-app"
# Passed to claude for every member, before a template's own args; `[lead]
# args` replace them for the lead.
args = ["--permission-mode", "auto"]
# Shell commands `loopherd feed` runs in `repo` once per member after its
# work merges, outside any sandbox. Optional.
after_merge = ["git pull --ff-only"]
# Minutes a member may sit idle after a paused stop before a watch prints
# `<member> stalled`. Optional; default 30.
stalled_after = 30
# Hours a card or member may wait on a Git LFS lock held elsewhere before a
# watch asks the human about it. Optional; default 24, at least 1.
lock_wait_timeout = 24
# The person, by name or ID from `loopherd authority people`, whose
# shepherd acts on this herd and whose watch sends its notifications. On a
# cloud authority use the ID: a name there is a GitHub login, which can change.
# Optional; default the authority's owner person (D278). On a machine
# joined to an authority it counts for nothing in a private herd (D508).
# keeper = "alice"
# The shepherd over this herd is `shepherd-<this>`, set with `loopherd herd
# set <herd> shepherd <name>`; only its watch reads the herd. Optional;
# unset, the default shepherd, `shepherd` (D336, D354). A machine that follows
# the herd can name another of its own in config.toml's [shepherds] (D508).
# shepherd = "caelum"
# The herd's gh account, which a prompt's or check's {gh_account} fills
# with where a machine's [gh_accounts] names none. Optional; unset, the
# first `gh auth token --user <login>` in a template's check (D308, D388).
# gh_account = "alice"
# Ids of the changes `loopherd herd upgrade` no longer offers this herd,
# which it adds when you turn one down.
# declined = ["squash-merge"]

# What `loopherd feed` starts.
[queue]
# The template each task runs. A herd with several sets
# `templates = ["issue", "docs"]` instead, and each task's first word
# names its template.
template = "issue"
# A command printing one task per line: its words fill the template's
# params, in order. Here "<number> <type> <skill> <slug>".
source = '''
gh issue list --repo my-org/my-app --state open --label ready-for-agent --json number,title,labels --jq '
  sort_by(.number)[]
  | select(any(.labels[].name; . == "blocked" or . == "needs-info") | not)
  | ([.title | ascii_downcase | scan("[a-z0-9]+")][:5] | join("-")) as $slug
  | "\(.number) feat tdd \(if $slug == "" then "issue" else $slug end)"'
'''
# Optional: a command printing one unready task per line, "<id> <title>".
# A watch prints `<herd> running low` when few tasks are left, and the lead
# triages these for the human.
backlog = '''
gh issue list --repo my-org/my-app --state open --json number,title,labels --jq '
  sort_by(.number)[]
  | select(any(.labels[].name; . == "ready-for-agent") | not)
  | "\(.number) \(.title)"'
'''
# How many members feed keeps running at once.
max = 3
# Claimable tasks at or below this count as running low; unset, twice max.
# low_at = 6
# Feed starts no member while this many wait on the lead (in review).
# Unset, feed never holds for the lead; `max` stays the ceiling. 2 is a good start.
# max_waiting = 2

[template.issue]
# The words each task line carries, in order. None may be named as a
# placeholder loopherd fills: {herd}, {gh_account}, or one listed at `prompt`
# below; nor, with `attended = true`, as {shepherd_pane}.
params = ["number", "type", "skill", "slug"]
# The member's name. {herd} and any param are placeholders. `loopherd init`
# writes a short prefix instead, as in "ma-{number}", asking for it.
name = "{herd}-{number}"
# The branch its worktree is cut on, from the repo's default branch. A
# review-only template sets `worktree = "pr-{number}"` instead, for a
# clone detached at the default branch.
branch = "{type}/{number}-{slug}"
# Exits 0 once the member's task is finished, so feed retires it and frees
# its slot. Placeholder values arrive shell-quoted.
done = "gh issue view {number} --repo my-org/my-app --json state --jq .state | grep -qx CLOSED"
# A task whose PR never merges, such as a throwaway prototype, is done once
# that PR is open as a draft instead (or, on a board, once its card is in Review).
# `done` is per template, and feed retires a member as soon as it passes, so use
# this line only in a template of its own for never-merge tasks: here it would
# retire any worker at its first draft PR.
# done = "gh pr list --repo my-org/my-app --head {branch} --draft --json number --jq 'length > 0' | grep -qx true"
# Exits 0 once its work is merged; the lead's watch wakes on it. A
# `git merge-base --is-ancestor` check misses squash merges; this form catches them.
# It prints each merged PR's number on a line of its own, so `after_merge` runs
# again for a later one. With --head it finds PRs from this branch only. Where
# members stack PRs from several branches, find them by the prefix they share
# instead. The first list shows a merge at once but holds only the newest PRs; the
# search finds older ones, but alone it can list a merge too late for `after_merge`:
# merged = "(gh pr list --repo my-org/my-app --state merged --limit 100 --json number,headRefName --jq '.[] | select(.headRefName | startswith(\"'{type}/{number}-'\")) | .number'; gh pr list --repo my-org/my-app --search head:{type}/{number}- --state merged --json number --jq '.[].number') | grep ."
merged = "gh pr list --repo my-org/my-app --head {branch} --state merged --json number --jq '.[].number' | grep ."
# The member's first message. Besides params it takes {name}, {branch},
# {worktree}, {pane}, {requested_by}, who asked for it (D325), and {shepherd},
# the herdr name of the herd's shepherd (D355). `prompt_file = "<file>"`, beside the herd file,
# works too.
prompt = '''
You're {name}, working GitHub issue #{number} of my-org/my-app on branch
{branch} in {worktree}.

Run every gh command as my-gh-user.

1. Read the issue and every comment: `gh issue view {number} --comments`.
2. Claim it: `gh issue comment {number} --body "claimed by {name}"`.
3. Build it with the {skill} skill.
4. Before calling it done, run each check and fix what fails:
   - `npm run lint`
   - `npm test`
5. Push the branch and open a PR against main whose body ends with
   `Closes #{number}`.
6. Finish with `loopherd report --kind done "<PR link and one-line summary>"`.

If main moves under you, merge origin/main into your branch; never rebase
or force-push.

If you hit a question only the human can answer, stop rather than guess:
add the `needs-info` label, comment the question and the options you see,
then `loopherd report --kind question "<the exact question>"`.
'''
# Optional:
# args = ["--model", "sonnet"]   # after the herd's args
# attended = true                # the human sits in the member's pane; only `add` starts one
# slot = false                   # its members hold no `max` slot
# context_limit = "65%"          # past this a member hands off: tokens, or a share of its
#                                # window; unset, config.toml's default_context_limit
# fold = true                    # `stats` folds a member's released lives,
#                                # such as batch grill rounds, into one run
# A command printing a task's card, run in `repo` before feed starts its
# member. A `locks: <path>[, <glob>…]` line in what it prints names the Git
# LFS locks to take first, all or none, among the paths .gitattributes marks
# `lockable`; then the member's clone is caught up. {herd}, {name} and the
# params are its placeholders. A member takes more with `loopherd lock <path>`.
# A lock held elsewhere makes the card, or the member, wait: a watch prints
# `<member> waiting-lock <path> held by <holder> since <time>`, polls the
# path, and starts the card or tells the member to lock again once it frees.
# The gate fails a PR changing a `lockable` path its member holds no lock on.
# locks = "gh issue view {number} --json body --jq .body"

# The herd's lead, `lead-my-app`: a member that runs the shepherd's loop
# for the herd with no human in its pane. Started by `loopherd lead my-app`.
[lead]
# Its prompt, beside the herd file (below). `prompt = '''…'''` works too.
prompt_file = "my-app-lead.md"
# Switches: what the lead may do on its own. Off, it asks the human with a
# question report. One left unset comes from [lead_defaults] in
# config.toml, else is off.
merge = false              # merge a verified PR
install = false            # install loopherd and its hooks while feeding
rebase = false             # have a member rebase and force-push
new_tasks = false          # create follow-up tasks for minor or out-of-scope findings (was new_cards, still read)
design_escalation = false  # settle a design question a member raises
blocked_dialogs = false    # answer a member's blocking dialog
follow_ups_ready = false   # file a qualifying follow-up ready to claim; needs new_tasks
# Review rounds on one PR before it asks the human. Unset, it comes from
# [lead_defaults] in config.toml, else is 3.
review_rounds = 3
# How many times `loopherd land` gates a PR again when its base moved while
# its gate ran, before waking the lead; 0 merges without checking the base's
# tip. Unset, it comes from [lead_defaults], else is 2.
regate_rounds = 2
# The checks `loopherd gate <sha>` runs on a PR's head merged with its base,
# outside the lead's sandbox.
gate = ["npm run lint", "npm test"]
# How the lead is kept from merging while `merge` is off: "hook" (default)
# or "credentials".
# merge_guard = "hook"
# "require" (default) refuses to start the lead without the Claude Code
# sandbox; "prefer" starts it guarded by its hook alone, which native
# Windows, with no sandbox, needs. Only the human loosens it.
# sandbox = "require"
# "all" lets its sandbox use every Unix socket, your ssh agent's and herdr's
# included; unset, none (D105).
# unix_sockets = "all"
# On macOS every `gh` call in the lead's sandbox fails (`x509: OSStatus
# -26276`) unless this is true. It lets the sandbox reach macOS's certificate
# service, which could carry data out past its network checks. Default false;
# it does nothing on Linux or Windows.
# weaker_network_isolation = false
# The MCP servers it gets, by name, from your own Claude config; default none.
# mcp_servers = ["docs"]
# Its Claude args, in place of the herd's `args`.
# args = ["--model", "opus"]
# Past this it hands off, as a template's `context_limit`.
# context_limit = "65%"

# Every member but the lead. Optional.
[worker]
# "off" (default) runs workers unsandboxed. With no sandbox to run in,
# "require" refuses to start a worker and "prefer" starts it unsandboxed.
sandbox = "off"
# As the lead's, for a sandboxed worker.
# unix_sockets = "all"
# mcp_servers = ["docs"]
```

A member's model is whatever its Claude args name, else the human's own
default (`model` in Claude Code's user settings, which `/model` changes).
`init` names none, so a default switched for one chat reaches every member
started after it. To pin one, add `--model` to the herd's `args` for every
member, or to each template's `args` for that template's members. Name it
in one of the two, not both, since a template's args pass after the herd's:

```toml
[template.issue]
args = ["--model", "opus"]

[template.groom]
args = ["--model", "haiku"]
```

The lead takes `[lead].args`, else the herd's `args`, and may set
`--model` and `--effort` there ([setup.md](setup.md)). A running member
keeps the model it started with.

A template with no `name` names its members after itself and every param,
joined by `-`: `issue-12-feat-tdd-fix-login`. Any param used in `name`,
`branch` or `worktree`, and every param when there is no `name`, must be a
plain word (`[A-Za-z0-9][A-Za-z0-9._-]*`, no `..`).

Edit a herd file with `loopherd herd set <herd> <key> <value>` (and
`herd unset`) rather than by hand where you can: it validates the result.
`loopherd herd set --help` lists every key with its type.
`loopherd herds` reports each file valid or not, and `loopherd feed <herd>
--dry-run` shows what the queue would start.

## The lead's prompt

`my-app-lead.md`, beside the herd file. `{name}`, `{herd}`, `{worktree}`,
`{switches}`, `{review_rounds}`, `{gh_account}` (the herd's recorded
account, as for a template) and `{shepherd}` (the herd's shepherd's herdr
name) are filled when the lead starts. Keep
the project's specifics here (its tracker, merge line, after-merge steps);
the loopherd skill carries the loop itself.

```markdown
You're {name}, the lead of herd {herd}, in {worktree}, a detached checkout
of my-app you never commit in. No human is in this pane.

Read `loopherd --skill --section lead` in full, then AGENTS.md and
docs/agents/shepherd.md. Run every gh command as my-gh-user.
You run the shepherd's loop for {herd}'s workers: feed, watch, verify each
worker's PR with a reviewer subagent, send only blocking findings back to
the member, and the after-merge steps.

Your switches (off means the human does it; ask with a question report):
{switches}

Your review-round limit: {review_rounds}.

Start now:
1. `loopherd status` and `loopherd reports --all`, to see where the herd is.
2. `loopherd feed {herd} --dry-run`, then `loopherd feed {herd}` if it reads right.
3. Arm `loopherd watch {herd} --timeout 3600` as a background task, and
   re-arm after every exit but `{herd} drained`: on that, report done and
   stop. On `<member> merged`, run `loopherd feed {herd}`. On
   `<name> claimable`, feed. Exit 2 is your heartbeat: check each worker's
   PR for a merge and run `loopherd feed {herd} --dry-run`.

Before merging a verified PR, or asking the human to, run `loopherd gate
<full head sha>` as a background task, and go on only on its `pass` line.

When you need the human, run `loopherd report --kind question "<the exact
question>"` and end your turn. With merge off, a merge question carries the
PR link and the line
`! gh pr merge <n> --squash --match-head-commit <full sha>` for the head your
reviewer verified. Once a stacked PR's parent is squash-merged, tell its
member to merge origin/main into the child and push, never force-push,
before the child's gate and merge.
```
