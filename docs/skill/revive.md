# Revive and `--force`

What a revive after a herdr restart prompts, and when the human may
force a restart after one.

Revive prompts a lead to re-arm whenever nothing holds its
`watch-<lead>.lock`, whether herdr resumed the lead or revive did, unless
its handoff is waiting. It first ends a watch holding that lock that
outlived the lead's Claude.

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
  forcing: `resume` said its watch isn't running; `loopherd reports
  --all <name>` shows that its last `handoff` before the revive's
  `start` is its drain handoff, and after that `start` at least one stop
  and nothing else, each a bare `finished` (not `error …; finished`),
  with no report of its own; `loopherd reports --all --herd <herd>
  --since '<the revive's start time, as printed>'` shows no worker
  `start` (its drained herd had no open worker for the revive to
  resume); its handoff file is still there; and `loopherd status` shows
  it idle or done. `--since` keeps the whole printed minute, so a
  `start` printed in the revive's minute may predate it; count it
  anyway. The drain handoff's text doesn't start `for revive:`, and a
  `done` follows it, as `<herd> drained` asks. If its Stop hook then
  asked for the handoff again, the reports read `handoff`, `done`,
  `handoff`, and the last one counts. A handoff without that `done`,
  such as one written while getting ready for a revive, isn't a drain's,
  so the lead fails this check. These can't see a merge or a `tell` it
  sent, so read its pane (`loopherd read <name> --lines 1000`, the most
  `read` shows) for either since the revive, which the revive's prompt
  marks: the read must hold `You were revived after a restart` and no
  merge or `tell` after its first occurrence; a read without that text
  doesn't reach the revive, so leave the lead. A drained lead that fails
  any of these is working on its old context: leave it, or `loopherd
  tell` it to re-arm if its watch is down.

With the plugin's startup
revive on, this follows every herdr restart without anyone running
`revive`, so check for a `handoff` before any restart that refuses.

## A lead outside its sandbox

herdr resumes a Claude without its launch args, so a lead it brings back
runs without its settings and its sandbox. Revive reads each live lead's
command line and says so, exiting 1 and not prompting it (D511):

    alive lead-h w1:p1 (running outside its sandbox: its Claude, pid 4242,
    was started without --settings …/lead-h.json; quit its Claude, then run
    loopherd revive --name lead-h; not prompted to re-arm its watch)

- Do what it says: have the human quit that Claude, then revive the lead by
  name, which resumes it sandboxed. Don't `tell` it to go on first. When its
  line also says it handed off, restart it only after that revive.
- The startup revive notes this in the lead's mailbox even while the lead's
  own watch runs, so your next watch shows it.
- In a herd with `[lead] sandbox = "prefer"` the lead is still prompted, and
  the line only tells you.
- On native Windows, which has no sandbox, the line reads `running without
  its settings`, or says why the herd can't run a lead there.
- When no hook has claimed the lead's new Claude in time, revive judges the one
  Claude in its pane's foreground.
- `its sandbox couldn't be checked: …` means revive couldn't read its
  Claude's command line, herdr hasn't started its pane, or no live Claude is
  claimed for it there and the pane's foreground shows none, more than one, or
  nothing revive can read. That alone doesn't stop the prompt: the
  rest of the line says whether it was prompted. `loopherd doctor` checks it
  again.

A lead `blocked` at the end of a revive, such as at Claude's question
whether to resume a large session from a summary, isn't prompted: its line
names the pane to answer it in. Have the human answer there, then run
`loopherd revive --name <lead>`.

## A fault on a waiting lead's watch lock

A waiting handoff doesn't excuse a fault on a lead's watch lock. Its
line names the fault first, then the restart, and revive exits 1:

    alive lead-h w1:p1 (re-arm failed: can't end stale watch pid 4242: …;
    run loopherd revive --name lead-h; lead-h handed off, so not prompted:
    loopherd restart lead-h once its herd resumes)

The restart's resumed lead re-arms its watch, which bails on a lock
still held, so clear the lock first:

- `can't end stale watch pid <n>: Operation not permitted`: revive can't
  signal that process, and a second revive fails the same way. Ask the
  human to check, right before ending it, that `ps -o user=,args= -p <n>`
  still shows a `loopherd watch`, end it as that user, then revive again.
  If it shows a different process, end nothing and run `revive` again.
- `can't end stale watch pid <n>: refusing to signal: …`, from a revive
  or a dry run's `re-arm would fail`: revive can't see the host's pids,
  as inside a sandbox. Run `loopherd revive --name <lead>` outside it.
- `not prompted to re-arm: its watch lock names pid <n>, which isn't a
  loopherd watch`: revive never ends that holder. Show the human `ps -o
  args= -p <n>`, the lock holder's args. Once that process exits, or the
  human ends it after checking right before that `ps` still shows those
  args, revive again. If it shows a different process, end nothing and
  run `revive` again.
- `its watch lock passed to stale watch pid <n>`, `its watch lock changed
  hands while revive checked`, or `can't judge who took its watch lock`:
  run `loopherd revive --name <lead>` again. It ends a stale watch and
  still doesn't prompt the lead. A herdr that still can't read the pane
  makes it print `left its watch alone: …` and `(watch running)`, which
  clears nothing: fix herdr first.
- `stale watch pid <n> still holds its lock 5s after SIGTERM`: run
  `loopherd revive --name <lead>` once more, since a slow exit may finish.
  If it fails the same way, ask the human to check, right before ending
  it, that `ps -o user=,args= -p <n>` still shows a `loopherd watch`, end
  it with `kill -KILL <n>`, then revive again. If it shows a different
  process, end nothing and run `revive` again.
- `open …/watch-<lead>.lock: …` or `lock …/watch-<lead>.lock: …`: revive
  can't open or lock the lock file. Fix that path (its permissions, or
  what sits there), then revive again.

Restart the lead once its line reads `<lead> handed off, so not
prompted: …` with no fault before it (D285).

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
work since the revive. Start the text of the handoff report you write
while getting ready for a revive with `for revive:` (`loopherd report
--kind handoff "for revive: …"`): your stops read `paused` while your
watch runs, and the label is what tells the shepherd you from a lead
that ran `restart --self` with its watch up.
