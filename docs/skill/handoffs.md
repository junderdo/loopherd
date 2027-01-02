# Handoffs

A member's handoff, restarting it, and the shepherd's own handoff.

A member's Stop hook measures its context after each turn. Past its limit,
it blocks that stop once per session and tells the member to save its work
(a worker commits and pushes its branch and comments its progress on its
task), write its handoff to `$XDG_STATE_HOME/loopherd/handoffs/<name>/handoff.md`,
report `--kind handoff`, and end its turn. A stop with subagents still
running isn't asked until the first later stop without them, unless the
context is past 1.5x the limit; background shells alone don't defer it.
A handoff written before the member's last spawn, restart or `handoff`
report moves to `prev.md` beside it, and the ask says so; one written since
stays, and a revive doesn't count, since it keeps the conversation.
`loopherd handoff` writes the handoff from stdin to that path. A
handoff an older loopherd left flat at `handoffs/<name>.md` is still read,
and moves to `handoffs/<name>/prev.md` once used. The
limit is the template's or `[lead]`'s `context_limit`, else `default_context_limit` in
`$LOOPHERD_CONFIG_DIR/config.toml`, else 250000, never over 80% of the
context window: that file's `context_windows.<model>` for the session's
model, else its `context_window`, else the one loopherd knows for the model:
1000000 for Opus, Sonnet, Haiku, Fable and Mythos from version 5 on and for
Opus 4.7 and 4.8, 200000 for the other 4.x models. A model loopherd doesn't
know gets 200000 and a `note` once per session. That 200000, and the 160000
cap it puts on the limit, is a default and not the model's real window:
override it with `loopherd config set context_windows.<model> <tokens>`.
`context_window` sets every model's instead. A limit is tokens or a percentage of that
window (`context_limit = "65%"`). A percentage scales with the window, while
a token count only meets its cap. So when loopherd learned the 1000000 window
of Opus 5.6, Sonnet 5.6 and any other 5.x or later version it didn't list
before, a `65%` limit there went from 130000 to 650000, and `250000` only
lost its 160000 cap. A member whose percentage limit grew that way leaves a
`note` once per session, and `doctor` warns, each naming both limits and the
command that pins the old one in tokens. Pinning `default_context_limit` also
lowers members on models that already had 1000000; `loopherd config set
context_windows.<model> 200000` puts only that model back. `loopherd setup --context` sets
`context_window`, `default_context_limit` and `shepherd.context_limit` in
`config.toml`, and `loopherd config get|set|unset <key>` reads or writes
one key: `context_window`, `default_context_limit`, `shepherd.context_limit`,
`shepherd.self_restart`, `shepherd.self_restart_quiet`,
`herdr_plugin.revive_on_startup`, `doctor.release_check`, `lead_defaults.review_rounds`,
`lead_defaults.regate_rounds`, `view.theme`, `view.layout` or
`context_windows.<model>`; change them only when the human says so.
`view.theme` is `phosphor` (the default), `purple-orange`, `catppuccin` or `herdr` (the
theme herdr's own config names). A broken `config.toml` or herd
file falls back to 160000, and the hook leaves a `note` from the member once
per session naming the file; fix it (`loopherd herds` validates both).

Before handing off, a member that verifies PRs removes the `<scratch>/pr<n>/`
directories of PRs that already merged or closed (see After merge in `loopherd docs task-life`): first
gather a merged PR's minors and nits if not yet gathered, once any
post-merge verification finishes, then stop (TaskStop) every background
shell or Monitor still running for that PR's review, then remove its
worktrees and the directory. If a post-merge verification is still
running, still stop (TaskStop) its verifier and every background shell or
Monitor for that PR, but skip the gathering and the removal, and list the
directory under State as needing that verification rerun. It also lists
each one still in use by absolute path under State, naming each PR's
current review file and whether its minors and nits are gathered. A
restart gets a new `<scratch>`, so the successor removes those listed directories the same way
once their PRs merge or close.

The handoff file has a fixed outline, and leaves out what's already in the
tracker, the ledger or the mailbox:

```markdown
## State
What's done, what's half-done, and where (branch, PR, files).
## Next steps
The plan, in order.
## Gotchas
What would bite whoever picks this up.
```

A shepherd's next step names the work and, where the runbook of the step's
repo (the repo its work is in), else the runbook of the repo the shepherd
runs in, has a procedure for it, points to that instead of a skill or method
of its own ("grill <task> per <repo>'s runbook, Grilling section"); where
neither has one, the step names the method. Where a handoff and that runbook
disagree, the runbook wins. A lead's procedures live in its prompt file, so
a lead's next step points there the same way, never to a runbook: its
successor is never sent to one.

**Restart** whoever's `handoff` line you read: a lead restarts its own
workers, and the shepherd restarts workers of unled herds and members in no
herd. A lead restarts itself (below): after its `handoff` and `finished`
lines, a `start` from it should follow within three minutes, else your watch says `<lead> no start after handoff`. If none
does (it forgot `--self`, or `--self` refused), or a `self-restart` note
arrives, restart the lead yourself; the locks make that safe beside a
waiter. A note naming a revive's start is the exception: after a revive,
forcing it is the human's, only as `loopherd docs revive` says. A lead on a joined machine runs `restart --self` there too; when it needs
restarting by hand, that machine's shepherd does it (`loopherd restart
<name>` runs there for its own members, D412).

A lead getting ready for a revive keeps its watch armed, so its handoff
gets no `finished` and no `start`, and its stops read `paused` while the
watch runs. Your watch prints no line for a lead's pauses, so look for the
sign in `loopherd reports --all <lead>`: a `handoff` whose text starts
`for revive:`, followed by `paused` stops, is a lead getting ready for a
revive. Leave it: don't restart it; after the revive it is left or told to
re-arm, since only a lead that handed off on `<herd> drained` is forced
(`loopherd docs revive`). A `handoff` without that label, followed by
`paused` stops and no `finished` or `start`, is a lead that ran `restart
--self` with its watch up (or forgot the label): `loopherd tell` it to
stop its watch and background shells and end its turn. The waiter then
restarts it only if one is still running (a `restart --self` within its 30
minutes); otherwise run `loopherd restart <name>` yourself once its stop
reads `finished`.

For anyone else, wait for its `finished` line, then `loopherd
restart <name>`. It
sends `/clear`, waits for the ledger to follow the new session, and prompts
the member to read its handoff, which it moves to `prev.md` beside it so no
later restart reuses it; same pane, worktree and branch. A lead's prompt
also carries its switches and review-round limit, resolved from its herd
file and `[lead_defaults]` at restart, and tells it to re-read `loopherd status` and `loopherd reports --all
--tail 40` and re-arm its watch. Without `--force`
it refuses unless the member reported a handoff since its last start, its
last stop since is `finished` with nothing in flight, and herdr shows it
idle or done. `--force` skips those checks; a `/clear` sent mid-turn waits
for that turn, then drops whatever the handoff doesn't record (that turn's
work, background tasks, crons). Forcing is the human's call (a lead's
PreToolUse hook denies it); a plain restart is not, so run it as soon as the
`finished` line arrives. A member never runs `loopherd restart <its own
name>`, since its `/clear` would land mid-turn; one recorded without a
herdr socket can't be restarted, nor is it ever asked for a handoff. If
restart times out waiting for the new session, its `/clear` may be queued
behind a running turn, or the SessionStart hook isn't installed: it sent no
handoff prompt, left the handoff where it was, and prints the `loopherd
restart --resume-prompt-only <name>` line to run once the pane shows a
cleared session. That sends no `/clear`, only the handoff prompt, and sets
the handoff aside and records the start as a restart does, so no later
restart or revive replays it. Without `--force` it refuses a member nothing
shows was cleared: no restart's `/clear` timed out since the handoff was
written, and the SessionStart hook saw no `/clear` by hand since its last
stop (a `/branch` or `/resume` isn't one, and leaving the cleared session
by one undoes it). When it
warns that the ledger session is still the one from before the `/clear`, a
later revive would resume that old conversation: run `loopherd install-hook`
if the SessionStart hook is missing, then `loopherd doctor`, and set the
`session_id` it names. When it warns that the member stopped
again after the `/clear` was sent, or that its session only continues the old
one, look at the pane: if it wasn't cleared, the handoff prompt went into a
conversation still in progress.

Restart also refuses, even with `--force`, a member whose pane shows a
subagent's view (prompt line `❯ Message @…`, or a picker whose selected
`●` entry isn't `main`), since `/clear` there opens Claude's "/clear acts on the main
conversation" dialog instead. It sends nothing and keeps the handoff: switch
the pane back to the main conversation, then run restart again. If that
dialog shows up anyway when restart times out, restart says so: pick
Cancel, switch back to main, and rerun it.

It also refuses, even with `--force` and before any `/clear`, a lead whose
herd file or `config.toml` can't be read, or that has no herd or `[lead]`:
fix the herd, then run restart again.

**A lead restarts itself.** In a handoff turn, after reporting `--kind
handoff` and stopping every background shell and Monitor it started, it runs `loopherd restart --self` from its own pane and ends its
turn. That checks it is a lead with a handoff file and a `handoff` report
since its last start with no stop since (so run it in the handoff turn),
starts a detached waiter, and returns at once. The
waiter runs the plain restart, with every check `--force` skips, once the
stop after the handoff reads `finished` and herdr shows it idle or done:
same pane, worktree and ledger entry. One waiter per member: a second
`--self` refuses while one waits, and a plain `loopherd restart` and the
waiter never both send `/clear`: the waiter exits quietly once another
restart used the handoff, and stops with a note if one ended without using
it, since that one may have sent `/clear`. After 30 minutes, on a revive's
start, or on any failure, the waiter leaves a `self-restart …` note in the member's mailbox
naming why: act on it as on the `handoff` line. Unless the note says the
restart failed after its `/clear`, the handoff is still in place, so a plain
`loopherd restart <name>` works once the member is finished (after a
revive, forcing it is the human's, only as `loopherd docs revive` says). Only a lead runs `--self`; for any other
member it refuses, and whoever reads its `handoff` line restarts it.

A lead stops every background shell and Monitor it started (TaskStop
each), its `loopherd watch` among them, before ending a handoff turn that
runs `restart --self`:
any one left running, a wait loop as much as the watch, makes its stop read
`paused`, and restart refuses it.

A member that was asked but
crashed before writing its handoff isn't asked again in that session;
prompt it to write one and report `--kind handoff`.

## Your own handoff

The shepherd's.

You aren't a member, so no Stop hook measures you; your watch does. Run
from no member's pane, each watch checks your Claude's context as it exits
and, once per session past your limit, adds `shepherd handoff <n>k over
<limit>k`. Your limit is `[shepherd] context_limit` in
`$LOOPHERD_CONFIG_DIR/config.toml`, else that file's
`default_context_limit`, else 250000, never over 80% of your
context window. That window is found in the same order as a member's (see
Handoffs), except that an unknown model gets 200000 with no `note`: if loopherd doesn't
know your model, have the human set its `context_windows.<model>`. A
percentage limit that grew with a newly known model adds `shepherd context
limit …` to a watch once per session: tell the human, who runs the command it
names to pin or keep it. When the handoff line comes:

1. Handle the other lines it came with, but feed nothing new and don't
   re-arm the watch. Members and leads keep working; what they report
   waits in the mailbox for the next watch. First restart any member
   whose `handoff` and `finished` lines you've already read and that is
   yours to restart, so the herd doesn't wait on the next shepherd.
2. Read `loopherd reports --all --since <whichever is earlier: your
   session start or your oldest report not acted on>`, since a report
   an earlier shepherd's watch printed and nobody answered falls before
   your session start. Note every `question` or `done`
   report you haven't acted on, gate requests included, and who is
   waiting on what, leaving out the ones you answered. Do this whether or not a
   watch is armed. The next shepherd's watch prints, on its first poll,
   unread reports from members who aren't attended, but never two kinds:
   reports from an attended member other than its `done`, and reports an earlier wake already
   printed (so marked read) that you never acted on. `reports --all`
   marks nothing read, so it takes nothing from the next watch.
3. Write your handoff with `loopherd handoff <<'EOF'` from your pane. It
   writes `$XDG_STATE_HOME/loopherd/handoffs/<you>/handoff.md`
   (`~/.local/state` when it's unset), where `<you>` is the name
   `loopherd shepherd claim` gave you, `shepherd` or `shepherd-<name>`, and
   stamps that name in its first line; it prints the path. If it says
   your pane is not a member (no watch has recorded you yet, and herdr
   left your pane unnamed), write the file yourself at
   `$XDG_STATE_HOME/loopherd/handoffs/<you>/handoff.md`, `<you>` being
   `shepherd` unless `shepherd claim` named you otherwise. No member may
   take a shepherd's name. Write it in the outline above: what each
   member is doing and what you owe it (verifications running, PRs to
   check after merge, and whether each PR's minors and nits are gathered),
   with each report from step 2 and each phone message you haven't
   answered, by its `<herd>/<seq>`, listed under State,
   then next steps, then gotchas.
4. Tell the human, with the path spelled out in full:
   > I'm past my context limit and wrote my handoff.
   > Run `/clear`, then send any message (e.g. `go`), and I resume from it.
   >
   > If I don't, paste this after the `/clear` instead:
   > `continue as the loopherd shepherd from <the path loopherd handoff printed>`

   and end your turn. Never `/clear` yourself. The watch that told you
   recorded your pane, Claude and session, so the first `/clear` of this
   session after your handoff is written moves it to `handoffs/<you>/prev.md` and adds the
   resume, which names you, to the new session's context. Each shepherd
   has its own record, `shepherd.json` for the default and
   `shepherd-<name>.json` for a named one, so two shepherds hand off and
   restart side by side.

   Self-restart is on unless `config.toml` sets
   `[shepherd] self_restart = false`
   (`loopherd config get shepherd.self_restart`). While it is on, your Stop
   hook arms the restart when this turn ends, with no command from you. Tell
   the human in your last message, above the lines above: you restart yourself
   in this pane once this turn ends, after the minutes `[shepherd]
   self_restart_quiet` sets (1 to 25, default 5), and any prompt here stops
   that. A sleep or other pause of over
   30 seconds in the waiter's checks restarts those minutes, so a long window
   may run past the 30-minute give-up. Then end your turn. A detached
   waiter sends `/clear` and `go` once your turn has ended, herdr shows the
   pane idle, its input box is empty and the human sent nothing here for
   those minutes. When it refuses, its reason shows on your pane's label, and
   the lines above still apply. A self-restart that gives up labels your pane and sends a
   `self_restart` notification; the handoff stays for the manual resume. On every OS
   `restart --self` succeeds once its waiter holds the claim, so a give-up after
   that never shows in its exit code; if your handoff record is gone, the
   notification is the only sign. A
   prompt from the human while it waits cancels it: once you've answered,
   tell them to `/clear` and send `go`, or ask whether to re-arm, and on a
   yes run `restart --self` again. After a self-restart the resume says
   so; say it in your first message.

In a fresh session, given that resume (naming the `prev.md` path) or the
pasted line, run `loopherd --skill --section shepherd`, read the handoff at
the path it names (or `prev.md` beside it, if a resume already moved it
there), `loopherd status` and `loopherd reports --all --tail 40` (for a fuller
history, `--since <time>` or plain `--all`), then re-arm your watch,
read the shepherd runbook of the repo you run in and of each repo your herds
sit in (the herd file's `repo =`), where each has one (`docs/agents/shepherd.md`
unless that repo's AGENTS.md says otherwise), and carry on from its next
steps, each by the procedure in the runbook of the step's repo (the repo its work is in), else in the runbook of the repo
you run in, else the handoff's method; where the runbook it falls to and the
handoff disagree, that runbook wins.
