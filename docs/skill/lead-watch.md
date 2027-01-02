# A lead's watch

To the lead: its heartbeat watch, and what each line it prints asks of
it.

Keep `loopherd watch --timeout 3600` as a background task,
run bare, exactly so. Run from your pane, it's your watch: it reads your
herd's workers only, never you, and naming any other herd is an error.
It holds `watch-<your name>.lock`, so it runs beside the shepherd's
watch, which reads you. Run it from your own pane in your own herdr: one
your Claude runs from a pane the ledger doesn't give you fails with
`refused: <you>'s Claude runs this watch, which may only be its own; …`
naming why. In any other form it runs sandboxed, and from the wrong
pane prints `warning: pane <pane> holds lead <you> on socket
<recorded>, but this watch's socket is <this>; running the shepherd's
watch`, then fails: your sandbox denies the shepherd's watch lock. If
you're retired, it exits with an error and
leaves your herd's events for the shepherd. Every 60s it also runs your
herd's checks and wakes you with `<member> merged` (the template's
`merged` passes, and its `done` doesn't or its after_merge is still due):
run the after-merge steps for it;
or `<name> claimable` (feed would spawn `<name>`): feed; or `<member>
interrupted` (a dead feed left its after_merge unnoted): feed, then do by
hand what its note says; or `<herd> failing  source "<command>": <stderr
line>` (also `failing  backlog …`, and `failing  <member> done …` for a
member's `done` or `merged` check; a `merged` check that says `it finds no
merge, though it named these merged PRs before: <n>, …` most likely can't read
GitHub, as with a logged-out `gh`, and feed keeps that member, and its slot,
until the check finds them): fix the cause, or tell the shepherd
with a `loopherd report --kind question`, since feeding stops until it
passes; `<herd> recovered  <what>` says it passes again. `<herd> failing
repo <path> is a member's clone, …` means the herd's `repo` is a member's
clone, so none of its checks run: tell the shepherd. `<herd> failing
task "<task>": name: …` stops only that task: its member name breaks the
name rule, so feed refuses it until the task's id or its template's `name`
is fixed. No `recovered` follows. An `<herd> out of work  but for <n> tasks
feed refuses` counts such tasks: name them and their errors, which `loopherd
feed <herd> --dry-run` prints, in the question you send. `<herd> lead
saturated  waiting on lead: <n>, oldest <m>m` means your members
`in review` (slot-holding, not attended) reached `[queue] max_waiting`
(or, unset, every slot-holding member that isn't gone waits on you):
verify the ones you haven't, and merge or chase the rest, since those wait
on a merge you may not make; `<herd> lead no longer saturated` ends it. Each wakes you
once, so a claimable task you don't feed then shows up again only in the
heartbeat's dry run. On `<herd> drained` (your herd is paused and no
worker is open), stop every background shell and Monitor you started,
write your handoff, report `--kind handoff`, then report done, and stop
without restarting: no `restart --self`, and don't re-arm. If your Stop
hook then asks for a handoff, it has moved that one to `prev.md`: write it
again and report `--kind handoff`, then end your turn, still without
`restart --self`. After `loopherd resume` the shepherd restarts you onto
that handoff. Exit 2 is a
heartbeat, not idleness: still check each PR waiting on review (`gh pr
view <n> --json state`), run the after-merge steps for any the human
merged, and run `loopherd feed <herd> --dry-run`. After every exit, run
`loopherd status` and re-arm in the same message as your first action,
unless the wake needs a handoff or says `<herd> drained` (then don't
re-arm). Read the watch's output once; don't read it again after acting.
