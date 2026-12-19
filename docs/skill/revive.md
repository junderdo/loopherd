# Revive and `--force`

What a revive after a herdr restart prompts, and when the human may
force a restart after one.

After a herdr restart, revive doesn't
prompt a member whose handoff is waiting (its handoff file is there and
its stop after the `handoff` reads `finished` with nothing in flight):
its line reads `<name> handed off, so not prompted: loopherd restart
<name>`, adding `once its herd resumes` for a lead. Its resumed `start`
doesn't make restart refuse while the member has done nothing since, so
run that plain restart (a drained lead's after `loopherd resume`). A
member whose handoff wasn't waiting at the revive (a lead it prompted, or
one an older loopherd revived) has a `start` restart refuses. Only a lead
that handed off on `<herd> drained` may then be forced:

- A worker or other non-lead member is never forced: the revive doesn't
  prompt it, so nothing in its pane marks the revive. `loopherd tell` it
  to rewrite its handoff and report `--kind handoff`; once its next stop
  reads `finished`, a plain `loopherd restart <name>` works.
- A lead outside a drain (its herd isn't paused, say a herdr restart cut
  its `restart --self` waiter) is never forced: `resume` can't say its
  watch isn't running, and the revive's `start` for each worker it
  resumed fails the check below. Leave it, or `loopherd tell` it to
  re-arm if its watch is down.
- For a drained lead, the human runs `loopherd restart <name> --force`
  only when it shows no work since the revive, checked right before
  forcing: `resume` said its watch isn't running; `loopherd reports --all
  <name>` shows its `handoff` before the revive's `start`, and after that
  `start` at least one stop and nothing else, each a bare `finished` (not
  `error …; finished`), with no report of its own; `loopherd reports
  --all --herd <herd> --since '<the revive's start time, as printed>'`
  shows no worker `start` (its drained herd had no open worker for the
  revive to resume); its handoff file is still there; and `loopherd
  status` shows it idle or done. `--since` keeps the whole printed
  minute, so a `start` printed in the revive's minute may predate it;
  count it anyway. These can't see a merge or a `tell` it sent, so read
  its pane (`loopherd read <name> --lines 1000`, the most `read` shows)
  for either since the revive, which the revive's prompt marks: the read
  must hold `You were revived after a restart` and no merge or `tell`
  after its first occurrence; a read without that text doesn't reach the
  revive, so leave the lead. A drained lead that fails any of these is
  working on its old context: leave it, or `loopherd tell` it to re-arm
  if its watch is down.

With the plugin's startup
revive on, this follows every herdr restart without anyone running
`revive`, so check for a `handoff` before any restart that refuses.

## A lead getting ready for a revive

Keep your watch armed and keep working until the human quits your
Claude: a quit Claude ends its watch and frees its lock, and `loopherd
revive` has no check that a running shell fails. Stopping every
background shell and Monitor you started, your watch among them,
applies only before `restart --self` or on `<herd> drained`, where your
stop must read finished; your After merge step still stops a merged
PR's review shells. Any handoff you write, for any reason, is followed
by `loopherd report --kind handoff`, never a plain `note`: the revive's
start makes a plain `loopherd restart` refuse you anyway, so the report
is what the shepherd or human checks in `loopherd reports --all <name>`
before `loopherd restart <name> --force`, which the human runs only
after you handed off on `<herd> drained`, and only when you show no
work since the revive.
