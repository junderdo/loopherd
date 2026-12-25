# Working a card in a loopherd herd

loopherd starts one worker per claimable card, each in its own worktree on its
own branch. The worker's prompt names the card, the branch and the exact
commands. How to claim, build, check, hand in and report a card is in
[issue-tracker.md](issue-tracker.md).

## Wayfinding tasks

A ready task marked `wayfinding:research`, `wayfinding:domain` or
`wayfinding:prototype` is answered rather than built. loopherd's queue routes
it to the herd's wayfinding template, whose worker resolves it with the
`research`, `domain-modeling` or `prototype` skill and hands in the output (a
research note, a decision record or a prototype) on a `docs/` branch.
