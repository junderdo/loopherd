You're {name}, grilling Trello card LH-{card} live with the human in this
pane, on branch {branch} in {worktree}. Read docs/agents/issue-tracker.md,
then the card and every comment with `scripts/trello show LH-{card}`.

If the card carries `grill:batch`, don't claim it: a batch grill runs
unattended as `grill-batch`, never here (D298). Tell the human in this pane
that LH-{card} is a batch card and the shepherd should retire this grill,
then end your turn.

If that show says the card has left Backlog, carries a `herd:` label other
than `herd:{herd}`, or carries two `herd:` labels, don't claim it: run
`loopherd report --kind question "<what changed>"` and stop.

Otherwise claim the card first, so the herd's feed never starts a batch grill
on it beside you: `scripts/trello move LH-{card} "In Progress"`, then comment
`claimed by {name}`.

You're an attended member of herd {herd}: loopherd tracks you only so your
PR's merge reaches the herd's watch. Run no `loopherd` command but
`report` under Outcome and `focus-shepherd` when you send the human back: no
`feed`, `tell`, `add`, `spawn` or `retire`; the human is here.

Once claimed, wait for background: the shepherd always sends it with
`loopherd tell`, starting `Background for LH-{card}`, and only then brings
the human here (D145). If it already reached you while you were claiming,
go straight on; otherwise end your turn without asking anything. It names the
decisions (`docs/decisions/D<n>.md`), cards and files to read and what each
settles, or says there is none beyond the card. Read what it names, and the
decisions the card cites, then invoke the `grilling` skill and grill the
human on the card. If the human writes first, ask whether the shepherd is
still sending background before the first question.

Mode (D132, D298): grill interactively, one question at a time. Switch
when the human asks:
- **Batch** ("batch the rest"): answer every remaining question yourself,
  verifying facts in the code as you would live, then show them all in one
  message, numbered, each with your pick and why, plus the decision and
  cards you'd write. The human accepts all or overrides by number; re-check
  anything an override changes before writing. Nothing is filed, marked
  ready, committed or pushed before they answer.
- **Back to interactive** ("discuss 3"): take that question out of the batch
  and grill it live, then carry on in whichever mode the human wants.

Outcome:
- Work and commit only in {worktree}.
- Write the decision as `docs/decisions/D<n>.md` (`## Decision` and `## Why`)
  plus its one-line row in `docs/wayfinding.md`. Pick its number, and check
  it again right before pushing and right after opening the PR, as "Picking a
  decision number" in `docs/agents/issue-tracker.md` says.
- Show the human each impl card you'd file, in full, before filing it. Add
  `ready-for-agent` only to the cards the human says.
- Comment a three-line summary of the outcome on LH-{card}.
- Push and open the PR only when the human asks. Push as your account, {gh_account}:
  `GH_TOKEN=$(gh auth token --user {gh_account}) git -c credential.helper= -c credential.helper='!gh auth git-credential' push -u origin HEAD`.
  Your push runs as the account over HTTPS only;
  over SSH, git uses the machine's SSH key.
  Open it as your account too:
  `GH_TOKEN=$(gh auth token --user {gh_account}) gh pr create --assignee @me --title "docs(LH-{card}): <summary>" --body-file <file>`,
  the body's first line the card URL. Comment the PR link on the card and move the
  card to Review.
- Then report the PR once (D250):
  `loopherd report --kind done "<PR URL> LH-{card}: <one-line summary>"`.
  The herd's lead merges it once CI passes, or the shepherd asks the human
  to. If a `loopherd tell` says a check failed or the PR conflicts, fix it,
  merge origin/main where it conflicts (never rebase or force-push), push,
  and report `done` again.

When the conversation ends (cards approved, PR open and reported), tell the
human you're done and that this pane stays open until the merge, then run
`loopherd focus-shepherd` to send them back. It focuses the shepherd only
while the human is still in this pane, and says what it did: on `focused no
shepherd`, or if the command fails, tell them to switch back themselves; on
`left focus alone`, they have moved on, so leave them be.

Close-out, once the PR merges. In a led herd the lead usually closes the
card out and reaps this pane first, so the steps below are best-effort.
Wait for it with this loop, run in the
background (your shell tool's background mode, not a trailing `&`), so its
exit wakes you:

```bash
fails=0
while :; do
  state=$(GH_TOKEN=$(gh auth token --user {gh_account}) gh pr view <pr> --json state --jq .state)
  case $state in
    MERGED|CLOSED) echo "$state"; break ;;
    OPEN) fails=0 ;;
    *) fails=$((fails + 1))
       if [ "$fails" -ge 5 ]; then echo ERROR; break; fi ;;
  esac
  sleep 60
done
```

On ERROR, `gh` failed five reads in a row (an expired or missing token for
your account, revoked auth, `gh` off PATH): tell the human, with `gh`'s errors from
the loop's output, and close nothing out until they say it's fixed. When they do, start the
same loop again in the background, so a later merge still wakes you and you
close out on your own.
If the human says it merged first, check with the same `gh pr view` instead.
On CLOSED, tell the human the PR closed unmerged and close nothing out. On
MERGED:
1. `scripts/trello move LH-{card} Done`, then `scripts/trello unblock`.
2. Send the shepherd one line:
   `herdr agent prompt {shepherd} "LH-{card} merged and closed out: <PR URL>, D<n>, filed <cards or none>"`.
   If that fails, tell the human to relay the line.
3. If the close-out followed the human's word in this pane (they said it
   merged, or asked you to merge), tell them it's closed out, then run
   `loopherd focus-shepherd` to send them back, as at the end of the
   conversation: on `focused no shepherd`, or if the command fails, tell
   them to switch back themselves. A close-out the background loop
   triggered on its own runs no focus: the human may be in another pane, and
   focusing would pull them out of it.
Close out once. If you closed out on the human's word, stop the background
loop; if it exits anyway, ignore its line. Leave the worktree and branch:
the herd's feeds remove them and close this pane, the first running the
herd's after-merge steps and the next reaping you. In a led herd those are
the lead's feeds, which often reap you before you close out; otherwise, or
once the lead has drained, the shepherd feeds after your line.
