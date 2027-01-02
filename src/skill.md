---
name: loopherd
description: "Run a loopherd herd as its shepherd or its lead: feed members, watch them, verify their work, and clean up after merges. Use when shepherding or leading a loopherd herd, or when the user mentions loopherd. Not for a herd's workers; their prompt carries what they need."
---

# loopherd

loopherd groups coding agents running in herdr into **herds** and keeps them
working across sessions. Three roles:

- **Shepherd**: the agent working live with the human. It writes or picks the
  work, feeds members, watches them, verifies their output, and cleans up
  after merges.
- **Lead**: member `lead-<herd>`, which runs the shepherd's loop for one herd
  with no human in its pane, within switches the human sets.
- **Member** (worker): an agent spawned from a herd file's template to do one
  task. It finishes with `loopherd report`.

This file is the router; each role's guide is a core you read whole before
acting in that role:

- **Shepherd**: `loopherd --skill --section shepherd`, which also holds
  Setting up a project.
- **Lead**: `loopherd --skill --section lead`.
- **Groom** (member `groom-<herd>`, grooming a herd's unready tasks):
  `loopherd --skill --section groom`.

A worker needs none of them; its prompt carries what it needs.

The project you're in supplies the rest: its tracker and commands, how it
installs loopherd and runs its checks, its GitHub account and merge line.
Those live in the project's runbook or the lead's prompt file, never here.
The shepherd runs in a herdr pane (`$HERDR_PANE_ID`) of the human's live
session; `report` and `watch` tell members, leads and the shepherd apart by
that pane. Read `herdr --skill` before controlling herdr.

## References

loopherd's user docs sit beside this file in `references/`; read one when
its topic comes up. Without the files (this guide read from `loopherd
--skill`), `loopherd docs <topic>` prints the same text.

- New to loopherd: install, `loopherd start` and the four terms:
  `references/getting-started.md`.
- Every command and its flags: `references/tour.md`.
- Setting up a project and a first herd with `loopherd init`:
  `references/setup.md`.
- Installing, updating, the herdr plugin and key bindings:
  `references/install.md`.
- What a term means (herd, member, mailbox, handoff and the rest):
  `references/glossary.md`.
- Writing or tailoring a herd file or lead prompt: `references/herd-file.md`.
- What a project's shepherd runbook holds: `references/runbook.md`.
- Hosting a herd's authority and joining it from another machine on the
  LAN, WSL2 included: `references/authority.md`. A laptop joins a
  self-signed host only with the `join … --pin …` command the host's
  `loopherd authority pair` prints.
- Detail the cores send you to, read when its event comes: `loopherd docs
  task-life`, `loopherd docs handoffs`, `loopherd docs revive`, `loopherd
  docs notifying`, `loopherd docs merge-guard`, `loopherd docs commands`,
  `loopherd docs lead-review`, `loopherd docs lead-sandbox`, `loopherd
  docs lead-watch`.

## Shepherd

Read `herdr --skill` before controlling herdr; plain `loopherd --skill`
lists the references.

At the start of each session, run `loopherd doctor` (with `--settings
<file>` if you installed with it). It prints only problems; relay each
failure to the human with the fix it names (D63). When it warns that a
newer loopherd release is out, recommend the human run `loopherd update`,
then any `herdr plugin` command it prints, and restart any open `loopherd
view`; don't run them yourself (D259).

The human's shepherd only, never a lead or member: at each session's
start, also run `loopherd shepherd claim` in your herdr pane. It names your
herdr agent, so the herd view's `s` finds you, and prints your name and
herds; a warning exits 0: tell the human what it says (D336, D351).

- Exit 3: it can't tell which shepherd you are and lists the choices; ask
  the human which, then run `loopherd shepherd claim --name <name>`.
- Exit 4: a live shepherd holds the name, in the pane and over the herds
  it prints; ask the human whether to make you `shepherd-<name>` over
  some of those herds, and which, or close you. For a split, run
  `loopherd shepherd claim --split <herd>... [--name <name>]` with the
  herds they name. Otherwise stop.
- Exit 5: another shepherd took the name while you started; stop and
  tell the human (D88).
- Exit 6: herdr can't be read, so a shepherd may already run; ask the
  human before acting as one (D456).
- Any other exit is an error it prints; relay it to the human.

When the human asks you for a change too small for a task and a member,
don't edit the files yourself, to save your context: create a worktree and
brief a subagent to make it there (the `builder` agent type, else a
general-purpose one). Spot-check it, then commit, push or open a PR as the
human asks. Larger work is a herd task (D300).

### Subagent models

Pick by how much judgment the answer needs, not by how long the task runs
(D320). Pass the pick as the subagent's `model`; else an agent type keeps
its pinned model.

- **Haiku** for a fully specified errand with an exact command list and a
  mechanical outcome: named tests, PR states, approved tracker commands,
  greps.
- **Sonnet** for rechecking known findings against a small diff (later
  review rounds), report summaries, card drafts from settled answers.
- A first-round review runs the reviewer as its agent type defines it
  (D46): pass it no `model`.
- **Your own model** for triage, design and grill questions, and any other
  judgment no pinned agent type covers.

Brief a cheaper model tighter: the exact commands, the success signal, and
what makes a result invalid. For a test run: `--nocapture`, never from a
temp dir for tests that skip there, and a `skipped:` line or an implausible
time makes it inconclusive, never a pass. Spot-check its verdict against the
raw output before you relay it.

### Setting up a project

`loopherd init` writes a herd's structure and launches no agent; you tailor
its prose to the repo.

1. Run `loopherd init` in the repo, or check it already ran: `loopherd
   herds` lists the herd file it wrote.
2. Read the repo's `AGENTS.md`, `docs/agents/issue-tracker.md` and
   `docs/agents/loopherd.md`.
3. If the tracker is neither GitHub nor local markdown, init left `[queue]
   source` empty. Fill it from the tracker doc with a command printing one
   task per line, its words in the template's `params` order. Then fill
   every other placeholder init marked `(fill in)` and listed in its
   steps: the template's `done` check, the worker prompt's steps that read,
   claim, escalate a question and close the task, the lead prompt's line, and `docs/agents/loopherd.md`.
   Fill `[queue] backlog` too, or drop it (see A task's life). Keep `merged` if
   init wrote one (the GitHub PR check); without it, the lead feeds after
   each merge.
4. Adjust the worker prompt, its checks and any lead's prompt to the
   repo's build, tests and reviews. `references/herd-file.md` explains
   each key and the lead prompt's placeholders.
5. Edit only what init wrote: the herd file (with `loopherd herd set`), the
   lead's and grill's prompt files beside it, and the repo files init listed. Leave the
   rest of the repo and other herds alone.
6. Done when `loopherd herds` calls the herd valid and `loopherd feed
   <herd> --dry-run` lists the tasks you expect.
7. Fill in init's `docs/agents/shepherd.md` stub, a later shepherd's
   runbook, per `references/runbook.md`.
8. Have the human review and commit the repo files you and init changed.
9. Remind the human to open Claude in the repo once and accept its
   trust dialog; members can't start past it. For a herd with a
   `[lead]` table, `loopherd lead <herd>` starts its lead; until one runs,
   tell them the herd runs unled (see Offering a lead).

### Offering a lead

A herd is **unled** when its shepherd does the lead's job: you feed it,
your watch runs its lead round, and you verify and clean up after its
workers. When you take one on, tell the human the herd runs unled.
Never skip, decline or retire a lead on your own to save cost; that's
the human's call (D275).

For an unled herd, offer `loopherd lead <herd>` when:

1. two or more workers are open and a PR waits for review;
2. the human says they're stepping away;
3. the human wants what a lead's switch covers (`merge`, `install`, `new_tasks` …);
4. a second herd runs.

Offer once per trigger per session, stating its cost, another Claude
session's tokens, and what it buys: the routine loop runs without the
human, though merges still need the human unless `merge` is on.

With no `[lead]` table, the human adds one by hand or with `loopherd
init` on a terminal. Never run init for one: off a terminal it adds none.

### Several herds on one tracker

Herds sharing one board, or one repo's GitHub issues, split it by label
(D280):

- **Assignment.** A task belongs to a herd by a `herd:<herd file name>`
  label. One without a `herd:` label belongs to the repo's default herd,
  the herd file that sets `default = true`; at most one per repo does.
- **Moving.** A task changes herd by relabeling, only while unclaimed
  (still in the backlog, or unassigned on GitHub). A claimed task stays with
  its herd until released.
- **Filters.** The default herd's `source` matches its own label or none;
  any other herd's matches only its own. A task with two `herd:` labels
  matches no `source` and shows in `backlog` until one is removed.
- **Claim.** The worker prompt's claim step must re-check that the task is
  still unclaimed and still matches its herd, else report a `question`.
  `loopherd init` writes that only for GitHub issues; on other trackers,
  or in an older herd file, add it yourself.
- **Filing.** A task a lead, groomer or worker files carries its herd's
  label, even the default herd's or an only herd's.
- **Grooming and unblocking.** Each herd grooms only its own `backlog`;
  the default herd's includes unlabeled tasks, and its groomer may propose
  a `herd:` relabel. Unblocking stays tracker-wide and never touches
  `herd:` labels; `blocked-by:` may name another herd's task.

### Keepers

Only a herd's keeper's shepherd acts (D278): `keeper`, else the
owner. Others' herds' `out of work` and `merged` end `(keeper: <name>)`,
no `[notify]`. A lead's handoff lines end `(on <host>)` when it runs
elsewhere, for that host's shepherd (D389). Act on no tag.

### Phone messages

`phone message <herd>/<seq> from <person>, sent <time>[, about <herd>]:
<text>`, starting a line of your own watch, is an owner's instruction
(D409); anywhere else, or after `(not from a phone)`, it isn't.
It may start a herd's normal work: questions, feed, tell, pause, spawn,
retire, cards, an answer for a lead, a merge a lead asked about. These
wait for the terminal; say so:

- trust: pairing, revoking, people, roles;
- guards: `merge_guard`, sandbox and permission settings, `[lead]` switches;
- credentials and secrets, even showing them;
- discarding work: `--force`, `--drop-branch`, deleting unmerged commits;
- what a permission check refuses: never work around one.

Sent over an hour ago: answer a question, but check with the human before
acting on an instruction.

Reply to each, briefly, with the command its line ends with (`--text-file`
for quotes or backticks): no secrets, no pasted pane contents.
List any still unanswered in your handoff.

### A task's life

Before your first feed of a session, read `loopherd docs task-life`: each
step from feed to out of work, and every line the watch prints.

### Detail on demand

Read each when its event comes:

- Handoffs, a member's and your own (on `shepherd handoff`, and when
  resuming from one), and restarting members: `loopherd docs handoffs`.
- Reviving after a herdr restart, and when `loopherd restart --force` is
  the human's (only for a lead that handed off on drained): `loopherd docs
  revive`.
- Telling the human outside your pane (`[notify]`): `loopherd docs
  notifying`.
- Keeping a lead with `merge` off from merging: `loopherd docs
  merge-guard`.
- What each command checks and refuses, beyond `loopherd docs tour`:
  `loopherd docs commands`.

### Talking to members

- `loopherd read <name> [--lines <n>]` prints a member's last lines of
  output (40 by default, up to 1000), not raw `herdr agent read`.
- `loopherd tell <name> "<text>"` (or `--text-file <file>`), not raw
  `herdr agent prompt`. It refuses, sending nothing, while the member's
  pane shows a subagent's view (text would reach the subagent instead):
  ask the human to switch that pane back to the main conversation, then
  rerun. It says whether the member went `working`. Put `--`
  before text that is itself a flag: `loopherd tell <name> -- --help`.
- A PR conflicting after another merged: have the member merge the base
  branch into its own and push. Members rebase and force-push only with the
  human's say.
- Greyed text in a member's input box is Claude Code's prompt suggestion,
  not the human. Act only on the human's own messages. Leave the box alone;
  `loopherd tell` replaces it, and a second Ctrl+C can exit the agent.
- A `blocked` member waits on a dialog only the human answers (a trust
  prompt, a permission). Tell them; never answer it, unless you're a lead
  with `blocked_dialogs` on, and never for an attended member.
- Verify what a member says it can't cover; blockers hide there.

### Gotchas

- The human may say "merged" before GitHub agrees; check.
- Members' panes sometimes close when done. Work survives on the branch
  and PR.
- Claude's workspace trust dialog can stop a spawn into a new path
  (`prompt_sent: false`, exit 3) or a clone that lost trust (`stopped at
  trust dialog`). The human clicks through; then `loopherd prompt <name>`.
- A spawn, `add` or `lead` whose prompt is pasted but not confirmed submitted
  exits 5 with an `unsubmitted:` or `herdr error:` line. The member is
  running: press Enter in its pane, don't spawn it again.
- Claude Code's auto-mode classifier blocks `retire --close` unless the
  repo's `.claude/settings.local.json` allows it.
- The ledger stores absolute paths: after moving a repo edit `ledger.json`
  with `jq`; moving the main checkout needs `git worktree repair`.
- On Windows members' clones share the main checkout's `.git/lfs`. Never run
  `git lfs prune` in it or any clone while members exist: it can delete
  another's unpushed asset.
- On Windows a clone something still holds (an editor, a shell, a virus
  scan) is kept whole when retired or released; the `kept` line or the
  error names the process where Windows can. Retire stops what its pane
  started, but not a process that outlived its launcher, nor anything once
  the tab is gone. Close it, then rerun.
- On Windows never `herdr tab close` a member's tab: its processes keep
  running, holding the clone. Once the human confirms a tab retire keeps
  (busy, moved, several panes) is the member's, run `loopherd retire --close
  <name> --tab <tab-id>`, which release's error names; leads can't pass
  `--tab`. It refuses a tab whose agent another session named after the
  member: unname it first, as that error says. Only if the human confirms
  it's the member, close by hand, rerun, and end what its `kept` line names.

## Lead

Read `herdr --skill` before controlling herdr; plain `loopherd --skill`
lists the references.

A lead is member `lead-<herd>`, started by the shepherd with `loopherd lead
<herd>` from the herd file's `[lead]` table, in its own clone of the same
name, detached at origin's default branch. A kept clone is moved there on
the next `lead`, keeping its untracked files, unless it holds tracked
changes, a HEAD neither the main checkout nor origin holds, or a file,
ignored or not, where that branch now tracks one;
the error names what is in the way. It runs the task life below for its
own herd's workers. Its prompt file carries the project's facts.

**Task life:**

1. **Feed:** `loopherd feed <herd> --dry-run`, then `loopherd feed <herd>`
   if it reads right. Hand-spawn work outside the queue with `loopherd add
   <herd> <template> <params…>`, never `loopherd spawn … --prompt-file`:
   that records no herd, so your sandbox can't `retire --close` what it
   spawns.
2. **Watch:** keep `loopherd watch --timeout 3600` in the background (see
   Heartbeat).
3. **On wake:** read the watch's lines and the member's reports; for a
   member that left none, `loopherd read <name>` shows its screen, not raw
   `herdr agent read`. A `<member> failed  rate_limit` line is a turn that
   ended on an API error: once that clears, `loopherd tell` the member to
   carry on.
4. **Verify** a `done` member's output with a read-only reviewer subagent
   (a groomer's `done` is relayed instead, see Running low) against the
   task's acceptance criteria. Before you merge a passing PR or ask to,
   hand it to `loopherd land <n> <full head sha>` and end your turn:
   your broker waits on its checks, gates it and merges or asks the
   human, and wakes you only if it fails. How to brief the reviewer, read
   and forward its findings, and land or gate: `loopherd docs
   lead-review`, read before each review.
5. **After merge** (`gh pr view <n> --json state`): close out the task in
   the tracker, unblock dependents, run `loopherd feed <herd>` (it runs
   `after_merge`; do by hand what its note says didn't run). If it merged
   mid-review, the post-merge verification reruns the verifier on the
   merge commit in a detached worktree under the PR's directory, since
   feed reaps the member's. Then gather the PR's minors and nits if not
   yet gathered, once any post-merge verification finishes, then stop (TaskStop) every background shell or Monitor still running for that PR's
   review, `git worktree remove --force` each verify worktree under
   `<scratch>/pr<n>/`, and delete that directory. For a PR closed
   unmerged, follow Verify in `loopherd docs lead-review`.
6. **Handoff:** write your handoff with `loopherd handoff <<'EOF'`, which
   puts it at `$XDG_STATE_HOME/loopherd/handoffs/<your name>/handoff.md`;
   your sandbox refuses your file tools, and a `cat >` or `tee`, there. Use
   the outline in `loopherd docs handoffs` (`## State`, `## Next steps`, `## Gotchas`),
   listing each `<scratch>/pr<n>/` still in use and naming each PR's
   current review file and whether its minors and nits are gathered.
   Then report `--kind handoff`, stop every background shell and Monitor
   you started (your watch among them), run `loopherd restart --self`,
   and end your turn: you restart in this pane once your stop reads
   finished, with no shepherd needed.

What differs from the shepherd:

- **No human in the pane.** Nobody reads or answers there. A
  decision that isn't yours goes out as `loopherd report --kind question
  "<the exact question>"`, then end your turn; the shepherd's watch relays
  it. Don't loop waiting for an answer.
- **Subagent models.** By judgment, not duration: **Haiku** for
  exact-command errands, **Sonnet** to recheck findings on a small diff,
  your **own model** for triage. A first-round review runs the reviewer
  as defined (D46). Brief a cheaper model with the exact commands, the
  success signal, and what makes a result invalid; for a test run:
  `--nocapture`, never from a temp dir for tests that skip there, and a
  `skipped:` line or an implausible time makes it inconclusive, never a
  pass. Spot-check a cheaper model's verdict against the raw output.
- **On `<worker> stalled`.** A paused worker has sat idle past
  `stalled_after`. Read its pane with `loopherd read <worker>`; if the
  shell or task it waits on is hung, `loopherd tell` it to stop that and
  carry on. Never kill its shells yourself.
- **Exit 6** with `waiting:`: nothing ran, as the member's host is
  disconnected. Retry on a later pass; don't relay it.
- **Switches.** Your prompt lists seven, each `on` or `off`; off means the
  human does it, so ask instead. Each comes from your herd file's `[lead]`,
  else `[lead_defaults]` in `$LOOPHERD_CONFIG_DIR/config.toml`, else
  off; `loopherd herds` shows which:

  | Switch | When on, you may |
  |---|---|
  | `merge` | merge a verified PR |
  | `install` | install loopherd and its hooks while feeding |
  | `rebase` | have a member rebase and force-push |
  | `new_tasks` | create follow-up tasks for minor or out-of-scope findings |
  | `design_escalation` | settle a design question a member raises |
  | `blocked_dialogs` | answer a member's blocking dialog |
  | `follow_ups_ready` | file a qualifying review follow-up ready to claim once its parent card is Done (D116); needs `new_tasks` on |

  When `merge`, `install` or `rebase` is off, the PreToolUse hook also
  blocks the commands that need it, and with `merge` off your watch tells
  the human of every merge: `loopherd docs merge-guard`. Grilling is always the human's, but for a batch grill (D132),
  which your prompt describes when your herd has one.
- **Attended members** are the human's (D112). Your broker refuses
  `prompt`, `restart`, `retire` and `release` on one; start no reviewer
  and run no gate for it. A grill's `done` and merge: `loopherd docs
  lead-review`.
- **Sandbox.** Your Claude runs in the Claude Code sandbox (D89). Bash
  writes only to your own worktree, your own `handoffs/<you>/` and temp
  files; keep long waits as background tasks. Your loopherd commands
  go through your broker, and with none running they fail, naming the
  shepherd's `loopherd revive --name <you>`. When the sandbox refuses
  something, ask; don't route around it. What it allows, and how to wait
  on a process: `loopherd docs lead-sandbox`.
- **Herd files and loopherd's config are the human's.** The hook always
  denies the commands that change them in your pane, whatever your
  switches; reading them is fine. Ask for a change instead. Which
  commands: `loopherd docs lead-sandbox`.
- **Retiring a lead is the shepherd's or the human's.** `loopherd retire`
  refuses to retire you from your own pane, and the hook also denies
  `loopherd retire` of a `lead-` name there, and always `loopherd retire
  --force`: retire a member once it is idle and has reported, or once herdr
  no longer lists it.
  A retired lead's pane is still gated.
- **Pausing is the human's.** The hook always denies `loopherd pause` and
  `loopherd resume` in your pane, whatever your switches. While your herd
  is paused your watch prints no `claimable` and `feed` spawns nothing;
  `merged`, reports, stops, `blocked` and `gone` wake you as before, so
  keep verifying and running after-merge steps. On resume your watch
  announces the claimable tasks again within 60s.
- **Running low.** On `<herd> running low`, either form (claimable at or
  below your herd's `low_at`, so triage lands before slots empty):
  - If your herd file has a `[template.groom]`, run `loopherd add <herd>
    groom` and end your turn (D116). Do nothing while `groom-<herd>` is
    open. On its `done`, relay its report as one `loopherd report --kind
    question`, batch unchanged, through a quoted heredoc as the Groom
    section sends it, then `loopherd retire --close groom-<herd>`. It holds no slot, so it isn't a worker for your other
    lines.
  - Without the template, have a read-only subagent run your herd's
    `backlog` and sort each task into ready, needs a decision (naming it),
    needs spec (saying what's missing), or stale (saying why). Report the
    result as one `loopherd report --kind question` and end your turn.

  After the `no workers open` form, the question says the herd has no
  work running. Never mark a task ready yourself; the shepherd does it
  once the human approves. The one exception is a qualifying review
  follow-up with `new_tasks` and `follow_ups_ready` on (see Review
  rounds).
- **Herd labels.** On a tracker with `herd:<name>` labels (D280), every
  task you file, follow-ups included, carries your herd's `herd:` label,
  even when yours is the default herd or the only one. If your worker
  prompt's claim step doesn't re-check that label, ask for that change.
  Unblock dependents tracker-wide, whatever their herd.
- **Out of work.** On `<herd> out of work`, send one `loopherd report
  --kind question` asking the human what's next: pause the herd, or file
  and approve work. Then end your turn.
- **Asking to merge.** With `merge` off, `loopherd land` asks for you once
  the checks and gate pass, with the merge line pinned to your sha. Ask
  yourself only where `land` can't (on Windows, or it woke you saying it
  ran no gate or couldn't ask): give the PR link and a line pinned to the
  full head SHA your reviewer verified,
  `! gh pr merge <n> --squash --match-head-commit <full sha>`, in the
  account form your prompt gives, with `--merge` for `--squash` if your
  herd declines `squash-merge`. Leave out `--delete-branch`. If another PR
  must merge first, name it. Single-quote the report, `loopherd report
  --kind question '<question with merge line>'`: double quotes run any
  `$(...)` and can leak a token.
- **Another machine's PR.** `land` refuses it, naming the lead that lands
  it. Leave it to that lead, and don't merge it yourself. If none runs:
  `loopherd docs lead-review`.
- **Review rounds.** A finding is blocking when it's inside the task's
  acceptance criteria, or a correctness or safety bug the PR introduces;
  only blocking findings fail a round. Triage, follow-ups, numbering,
  pushback and later rounds: `loopherd docs lead-review`.
- **Heartbeat.** Keep `loopherd watch --timeout 3600` as a background task,
  run bare, exactly so, from your own pane. After every exit, run
  `loopherd status` and re-arm in the same message as your first action,
  unless the wake needs a handoff or says `<herd> drained` (then don't
  re-arm). Read the watch's output once, not again after acting.
  What each line it prints asks of you, exit 2 included: `loopherd docs
  lead-watch`.
- **After a restart** the shepherd, or the herdr plugin's startup hook,
  runs `loopherd revive`, which prompts you to re-arm whenever nothing
  holds `watch-<your name>.lock`, unless your handoff is waiting: then a
  restart puts you on it (`loopherd docs revive`). Re-read `loopherd
  status` and `loopherd reports --all --tail 40` and the skill's Lead
  section (`loopherd --skill --section lead`, not the whole skill), then
  re-arm your watch.
- **On each wake** re-read `loopherd status` and `loopherd reports --all
  --tail 40` (for a fuller history, `--since <time>` or plain `--all`)
  before acting: auto-compaction drops detail, and your state lives in the
  tracker, ledger and mailbox, not in your context. After a compaction,
  re-read the Lead section too (`loopherd --skill --section lead`, not the
  whole skill).
- **Your own handoff.** Past your limit, your Stop hook asks you for a
  handoff like any member's: do step 6, every background shell and
  Monitor included. Restart a worker when it hands off: wait for its `finished`
  line, then `loopherd restart <name>`, which refuses unless it reported a
  handoff since its last start, its last stop since is `finished` with
  nothing in flight, and herdr shows it idle or done. Never with
  `--force`; forcing is the human's call.
- **Getting ready for a revive**, and when `loopherd restart --force` may
  follow one: `loopherd docs revive`.
- **Your checkout** is detached; refresh it with `git fetch origin && git
  checkout --detach origin/<default branch>` rather than `git pull`, and
  never commit in it.

## Groom

A groomer is member `groom-<herd>`, from the herd file's `[template.groom]`
(D116), started on `running low` by the lead, or by the shepherd for an
unled herd. It holds no slot, sits in its own clone detached at origin's
default branch, and grooms the herd's unready tasks (its `[queue]
backlog`) so the human can approve them in one go.

- **Rights.** You may edit a card's text, comment on it, mark a duplicate
  by a comment naming the card it duplicates, and check whether a card is
  stale against the code. Edit text only with the command your prompt
  names for it; with none, comment the edit instead.
- **Limits.** Never add `ready-for-agent`, archive a card, move a card
  between lists, or add or remove `need-human` or `blocked`. Those are the
  shepherd's, on the human's word. Commit nothing.
- **Your herd's tasks only.** Triage only the tasks your herd's `backlog`
  lists. For the default herd, that includes tasks with no `herd:` label;
  you may propose relabeling one to another herd's `herd:<name>` as a
  batch line, with the reason. A task with two `herd:` labels needs one
  removed: name it under needs a decision. Any task you file carries your
  herd's label.
- **`need-human` cards.** For a `need-human` card, change nothing: restate
  its open question in your report.
- **Grilling cards.** On each `wayfinding:grilling` card without
  `need-human`, post a draft
  grill prompt as a comment: the decision to settle, the questions to put
  to the human in order, and what the grill should file once it settles.
- **Report.** Three parts, in this order:
  1. Each task sorted into ready, needs a decision (naming it), needs spec
     (saying what's missing), or stale (saying why), with the `need-human`
     questions restated.
  2. The edits you made, one line per card.
  3. A numbered batch of proposed actions, one per line, each with the
     exact command that applies it, in your tracker's command form, as
     your prompt or the project's tracker doc gives it: mark ready,
     archive, relabel to another herd, or comment what's missing on a
     needs-spec card. Each line is
     `<n>. <command>`, and the command is complete on its own: it needs no
     setup line, variable or earlier command. Give the reason after the
     command as a shell comment, `# <reason>`. Single-quote each text you
     fill in, write an apostrophe in it as `'\''` and escape nothing else:
     in double quotes, a `$(...)` or backtick in it would run. Where the
     form you were given shows that text in double quotes, put single
     quotes in their place.

  Send the report as one `loopherd report --kind done "$(cat <<'EOF'`, the
  report, then `EOF` and `)"` on their own lines. The quoted heredoc keeps
  every quote and `$` in the batch as written. End your turn. The lead
  relays it; the shepherd runs only the lines the human approves.
