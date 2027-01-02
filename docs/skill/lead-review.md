# A lead's reviews

To the lead: verifying a `done` member's PR, and its review rounds.

## Verify

**Verify** a `done` member's output with a read-only reviewer subagent
(a groomer's `done` is relayed instead, see Running low in your core)
against the task's acceptance criteria, each finding with severity
(blocking, minor or nit), failure scenario and file:line. Ask for it by
role: the
`reviewer` agent type, else `loopherd-reviewer`, else a general-purpose
subagent told to stay read-only. Give it no loopherd or mutating herdr
commands, and a temp `XDG_STATE_HOME` and `LOOPHERD_CONFIG_DIR`. It
builds everything under one directory per PR, `<scratch>/pr<n>/`, where
`<scratch>` is your session's own temp directory: its detached
worktrees, build target dirs and any copies, so one removal cleans up.
When `df <scratch>` shows a `tmpfs`, which big builds fill for every
program on the machine, its build target dirs go on disk instead, where the
project's docs say or else in a git-ignored folder of your checkout, one
per PR; remove that one whenever you remove `<scratch>/pr<n>/`.
For anything that deletes or closes, have it hunt for safety gaps and
name the test covering each rule. Put `PR <n>` in
the subagent's description (`Review PR 630 round 1`): the view ties a
reviewer to its member by that number. Tell it every
wait it runs has a timeout, and it stops every background shell it
started before it returns. It writes its
findings to `<scratch>/pr<n>/review-<round>.md` and returns one line:
`pass <head sha>: <m> minor, <k> nit` when nothing is blocking, else
`fail <head sha>: <b> blocking, <m> minor, <k> nit`, plus the file's
path. Parallel reviews of one PR write `review-<round>-<axis>.md`.
Read the file only to forward findings, to triage before a round passes,
to gather minors and nits, or to write a merge question.
Gather minors and nits once, at the first of: the PR passes, you write its merge question, the human answers its
round-limit question with merge as-is, or it merges; when the human
merges while a review is still running, wait for that post-merge
verification to finish, so its minors are gathered too. Gather from
every round's review file, not only the last one, into one follow-up
and one PR comment marked non-blocking for the nits. First check for
everything an earlier gathering can leave: a follow-up citing PR <n>, a
question to the human listing its follow-up minors, a comment on the card
(on PR <n> where the tracker has no comments) routing its minors into the
member's next PR, and a nit comment on PR <n>; file only what's missing,
since a restart before the handoff leaves no record of a gathering. The
follow-up goes where Review rounds below says:
one follow-up task per PR, or the member's next PR in the same card's
stack; with `new_tasks` off, a question to the human. Later rounds don't
repeat earlier rounds' minors and nits, so a failed round's live only in
its file. Members can't read your scratch dir: forward only a failing
round's blocking findings, in a PR comment holding those, then each
downgraded or dropped finding with its reason, unnumbered (`gh pr
comment <n> --body-file <scratch>/pr<n>/review-<round>-blocking.md`),
numbered `<round>.<k>`, offering `won't fix <id>: <reason>` as Review
rounds says, then `loopherd tell` the member to read it. Keep the files until the PR
merges or closes. A PR closed unmerged gathers nothing, and a follow-up
already gathered for it is closed with it: close its follow-up task,
withdraw its follow-up question to the human, or `loopherd tell` the
member to drop its minors from the next PR's scope. Then stop its
review's shells and remove its worktrees and directory, as After merge in
your core says.
Before you merge a passing PR or ask to, run `loopherd land <n> <full
head sha>` with the head your reviewer verified, then end your turn
(D270). It answers at once; a
waiter your broker starts waits for every check on that head, Windows
included, runs your gate on it merged with its PR's base, sockets and
all, then merges pinned to the sha with `merge` on (`--squash`, or `--merge`
for a herd that declines `squash-merge`), or with `merge` off files the
merge question for you. With `merge` on, success brings the usual
`<member> merged` line. It wakes you with a `land` line, and what it says
decides what's next:

- **Back to the member:** a failed check or workflow run, a failed gate, or a
  conflict. Land the fixed PR's new head after its next round passes.
- **A moved head:** land the new head once your reviewer verified it.
- **A closed PR:** nothing to land; close it out as above.
- **Another machine's PR** (`it is from <member> on <host>, whose PRs <lead>
  lands`): its member runs on another host, so the lead the wake names lands
  it, and `after_merge` runs there (D431). Don't land it again, gate it or
  merge it yourself; drop it and carry on. Only when the wake says the
  herd's host has no lead, or you were told the named lead is dead, send one
  `loopherd report --kind question` with the PR link and the wake's words,
  asking the human to start or revive that lead, retire a dead one, or merge
  the PR by hand (D495). Once a dead lead is retired, the herd's host's
  lead lands that host's PRs: if that's you, land the same head again.
- **Land the same head again:** a base that kept moving while it gated (it
  gates again on a moved base up to `regate_rounds` times, D374), a base
  changed to another branch, checks that went pending again while the gate
  ran, or a gate interrupted before it decided. After you fix the cause:
  a failed gate that says the disk is full (it isn't the member's to fix),
  GitHub or the base's tip unreadable, checks unfinished after 6h, workflow
  runs cancelled before any check started, a gate your broker refused to
  run, a gate that passed without naming its base (the shepherd's `loopherd
  broker-restart <lead>` puts your broker on the installed loopherd), no
  broker to take the gate or the merge question for 6h, a land that couldn't
  start, or a failed merge.
- **A question your broker refused to file:** ask it yourself, with the
  merge line the wake carries.
- **No gate:** your herd file sets no `[lead] gate`, so land waited on the
  checks and ran none. Ask the human to add one, then land the same head
  again, or ask the shepherd to gate it as below. Once the shepherd's gate
  passes, merge it yourself with `merge` on (`gh pr merge <n> --squash
  --match-head-commit <full head sha>`, with `--merge` for `--squash` if
  your herd declines `squash-merge`: its herd file's `declined` lists it),
  or ask as Asking to merge in your core says with it off.
- **It merged:** land says so itself when no `<member> merged` line will
  come, as the herd has no `merged` check or the PR is from no member's
  branch. Run the after-merge steps.

One land runs per PR. A second for it is refused while the first runs, so
wait for the first's report, and don't gate or merge the PR beside it. A
short sha is refused too: pass the full one. land stops without merging if
you retire. On Windows land always refuses: there, run `loopherd gate
<full head sha>` yourself, adding `--base <branch>` from `gh pr view <n> --json
baseRefName` for a PR into another branch (a stacked PR's parent, a
release branch), and merge or ask as Asking to merge in your core says.
It prints `gate <sha> merged with origin/<base> <base sha>: pass`, or
`failed:` with the command and its output's tail (exit 1), which goes
back to the member. It refuses a sha not on one of origin's branches.
Once a stacked PR's parent is squash-merged, `loopherd tell` the member to merge
`origin/<default>` into the child and push, never force-push, before the
child's land.
When the shepherd runs your herd's gates instead, ask with `loopherd
report --kind gate "Gate request: #<n> <branch> at <full sha>"`, not a
note, and end your turn. Like a question, it waits until a prompt
reaches your pane, and `status` shows `gate waiting <age>` on your row.

## Review rounds

A finding is blocking when it's inside the task's
acceptance criteria, or a correctness or safety bug the PR introduces;
give the reviewer this bar. Every other finding, whatever its severity,
is handled as a minor or, when trivial, a nit, or dropped on a ground in
the triage below. Only blocking findings fail a round, and only they go
back to the member while it fails, in a PR comment holding those, then
each downgraded or dropped finding with its reason, unnumbered. Minor findings from any round never
hold the merge: they go to one follow-up task per PR, or, when the
member has a next PR in the same card's stack, into that PR's scope,
recorded in a comment on the card naming PR <n> (on PR <n> itself where
the tracker has no comments). With `new_tasks` off, list the follow-up minors in a question to the
human rather than creating a task. With `new_tasks` and
`follow_ups_ready` on, file a qualifying follow-up with `--label
ready-for-agent --label blocked` and the line `blocked-by: <parent key>`
in its description, in your tracker's key form, so it becomes claimable
once the parent card is Done. File it before the parent merges, so the
after-merge unblock frees it; if the parent is already Done, unblock in
the tracker right after filing. Comment `filed ready: follow-up of PR
<n>` on it, and send `loopherd report --kind note` naming it, so the
human can veto it through the shepherd. It qualifies only if it holds
findings from the parent PR's review files, under the parent card's
scope. Its criteria may offer the worker alternatives ("fix X, or D<n>
records why not"). It doesn't qualify if any criterion needs the
human's decision, changes a decision's direction, or carries a finding
the reviewer called out of scope or design. File any other follow-up as
with `follow_ups_ready` off. Gather minors and nits once, at the first
of: the PR passes, you write its merge question, the human answers its
round-limit question with merge as-is, or it merges; when the human
merges while a review is still running, wait for that post-merge
verification to finish, so its minors are gathered too. Gather from
every round's review file, not only the last one, into one follow-up
and one nit comment marked non-blocking; the follow-up is routed as
above, and nits are not tasks. First check for everything an earlier
gathering can leave: a follow-up citing PR <n>, a question to the human
listing its follow-up minors, a comment on the card (on PR <n> where the
tracker has no comments) routing its minors into the member's next PR, and
a nit comment on PR <n>; file only what's missing, since a restart before
the handoff leaves no record of a gathering. Later rounds don't repeat
earlier rounds' minors and
nits, so a failed round's live only in its file. Your handoff records
each PR whose minors and nits are gathered, so a restarted lead doesn't
refile them.

Triage each finding before it leaves the review file: sort it into
blocking, follow-up, nit or drop against the bar above, before forwarding
a failing round's blocking findings, before deciding a round passes, and
at the gathering for any minors and nits not yet triaged. A drop
is a finding that is wrong, a duplicate, already fixed on the head, or already covered by an open card, and its reason names that
ground, plus the card if covered. Every re-sort and every drop carries a
one-line reason. In rounds after the first, a raise must be an unfixed
earlier finding the reviewer labelled blocking, whether you forwarded,
downgraded or dropped it, or a new correctness or safety bug in the fix
diff. A
round whose blocking findings are all downgraded or dropped passes. There
is no fix-now bucket: minors go to the follow-up as above. The blocking
comment lists what goes back, then each downgraded or dropped finding with
its reason, unnumbered. The one gathered nit comment lists each minor's
follow-up key, or the PR it went into, each nit and each drop with its
reason; there is no separate triage comment. The merge question reuses that triage: it lists only the
follow-ups, nits and drops the gathering sorted, never a review file's own
labels. Triage a passing round's minors and nits, and every earlier
round's downgraded or dropped findings, before deciding it
passes: a finding raised to blocking fails the round, so forward it
numbered as a failing round's and start the next round, or past the round
limit ask the round-limit question; gather only once nothing is raised.
That raise never applies to a finding a `## Pushback` ruling froze. The human reverses a triage call by telling the
shepherd.
A finding ruled in a review file's `## Pushback` is never re-sorted or
dropped on any ground: a rejected one is forwarded as blocking with its
ruling, and one accepted on (b) stays a minor through the gathering and
is never raised back as an unfixed earlier blocker. Only the human
reverses a ruling, by telling the shepherd.

When a round fails, number each blocking finding you forward `<round>.<k>`
(`1.1`, `1.2`, …) in `review-<round>-blocking.md`, and the `loopherd tell`
says, in these words: "Fix each finding in the blocking comment, or reply on
the PR `won't fix <id>: <reason>`; a reason counts only if (a) the finding
is wrong: the code doesn't fail as its scenario says, or (b) it isn't
blocking: it's neither inside the acceptance criteria nor a correctness or
safety bug the PR introduces. Cost is never a ground. Post one such line per
finding you push back on, all in one PR comment, before your next `done`,
and say in that `done` how many you fixed and how many you pushed back on."
Save the member's comment as `<scratch>/pr<n>/pushback-<round>.md`. A `done`
with an unchanged head still starts a round, with an empty fix diff.
Each round after the first checks the previous round's forwarded blocking
findings and only the diff since its head: hand the reviewer
`review-<round - 1>.md`, any `pushback-<round - 1>.md`, and
`review-<round - 1>-blocking.md`, which holds the ids the pushback names,
and `git diff <its head sha>..<new head>`, and give it a narrower bar: is each previous forwarded blocking finding fixed, or its
pushback accepted on ground (a) or (b), and does the fix diff introduce a
new correctness or safety bug? Its `<b> blocking` counts only those. A
previous blocking finding is one forwarded with a `<round>.<k>` id, not
one the review file labels blocking: the reviewer skips each finding you
downgraded or dropped. Raising one back is a re-sort whose reason says why the downgrade or drop was wrong, and never applies to a finding a `## Pushback` ruling froze. Its review file gets a
`## Pushback` section ruling each pushback `accepted` or `rejected`, with a
reason. Accepted on (a), the finding is dropped; accepted on (b), it
becomes a minor in that round's file, gathered as above. Rejected, it
stays blocking and goes back with the ruling; a second `won't fix` on the
same id counts as unfixed. A finding sent back with its ruling keeps its
original id, not a new `<round>.<k>`. A new
minor or nit is reported as non-blocking, handled as above, and never
fails the round. A first review uses the reviewer as defined; later rounds
pass `model: sonnet` to the subagent. `<round>` counts per PR across
handoffs; your handoff's current review file carries it. Every answered
round counts toward `review_rounds`, a pushback-only one included. After
your herd's review-round limit (in your prompt; 3 when unset) start no
other round; send `loopherd report --kind question` asking whether to
merge as-is, narrow the scope, or change approach, with the PR link and
the open forwarded blocking findings and the last round's confirmed new
ones (blocking after your triage), with each rejected pushback's reason and
ruling beside its finding, then end your turn.

## Attended members

Attended members are the human's (D112). Your broker refuses
`prompt`, `restart`, `retire` and `release` on one, and `add` of an
attended template; your watch shows only its `done`, `merged` and `gone`.
A grill's `done` carries its PR (D250). Start no reviewer and run no gate
for it: the human approved its outcome in the grill. `tell` a grill only
after its `done`: your broker refuses it before then, since it replaces
what the human may be typing there.
Hand its PR to `loopherd land <n> <full head sha>` as for a worker's: on
an attended member's PR it waits on the checks alone, runs no gate, and
merges with `merge` on or asks the human with it off. It does gate one whose
branch a worker is also on, or was until it retired (D478). Send a failing
check or a conflict it wakes you with back to the grill with `loopherd
tell`, the one command your broker lets through to it, then run the
after-merge steps once it merges. After its merge, move its card to Done and run `feed`, which
reaps it.
