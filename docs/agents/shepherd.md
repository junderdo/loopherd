# Shepherd runbook: loopherd-core

Read `loopherd --skill --section shepherd` first (a lead reads
`--section lead`): they are the shepherd's and lead's guides for any herd
(D19). This file adds only what's specific to this repo's herd,
`loopherd-core`, whose members work Trello cards per
[issue-tracker.md](issue-tracker.md). Setting up a herd in another repo
after `loopherd init` is "Setting up a project" in `loopherd --skill
--section shepherd`.

## Each session

Start with `loopherd doctor`, as `loopherd --skill --section shepherd`
says, and relay any failure to the human with the fix it names. `scripts/install` also runs it
last, so a failure there is the same report. A `release` warning means a newer
loopherd is out: recommend the human run `loopherd update`, then any `herdr
plugin` command it prints, and restart any open `loopherd view`; don't run them
yourself.
When `claude --version` is newer than D173's "Last passed on", run its
upgrade check ([D173](../decisions/D173.md), end of Why). If the grep prints
the WARN, the check passed: file an `impl:chore` card to bump "Last passed on"
to that version, unless one is already open. If it prints nothing, first
confirm the session ran: `claude -p` replied `ok` and `$T/log` exists. The log
alone isn't enough, since a signed-out session writes one too. If it didn't
run, that says nothing about the WARN: fix the cause and rerun the check, or
report the error to the human as a check that couldn't run. If it ran, leave
the line alone and report the missing WARN to the human with the version:
D173's marker test comes next, since loopherd may be missing a settings file
Claude Code now reads.

A small change the human asks for directly, with no card, goes to a subagent
(D300): cut a worktree at `../worktrees/<branch-slug>` from the main checkout
on a `<type>/<slug>` branch (no LH key), have it pass the checks in
`AGENTS.md`, push as the herd's gh account (see Gotchas), and open the PR with
`--assignee @me`.

## Feed

Refresh the `loopherd` on PATH:

```bash
loopherd update
```

For a source install it fast-forwards the recorded checkout's default branch
and runs `scripts/install --update`; it refuses a dirty tree or another
branch checked out, naming why. By hand, from the main checkout:
`git pull --ff-only && scripts/install --update`. `scripts/install` needs
`jq`. It builds, copies the binary to `~/.local/bin/loopherd` through a temp
file and a rename, so a failed build keeps the last good one, and runs
`loopherd install-hook`, which installs the hooks and the skill
(`~/.agents/skills/loopherd`, linked from `~/.claude/skills/loopherd`). A
release install (the one-line installer) also refreshes with
`loopherd update`. Restart any open `loopherd view` after it. Then:

```bash
loopherd feed loopherd-core --dry-run
loopherd feed loopherd-core
```

The herd file (`~/.config/loopherd/herds/loopherd-core.toml`) turns claimable
Backlog cards into members `lh-<n>` on `<type>/LH-<n>-<slug>`.

## Cards through the loop

- A member's `done` report carries its PR; the card sits in Review. A card
  back in Backlog with `need-human` carries the question.
  A groomer's `done` carries a batch, not a PR: relay it, unreviewed (see
  Triage in `loopherd docs task-life`).
- **Verify** with a read-only subagent: no `LOOPHERD_LIVE=1`, its worktrees
  under `<scratch>/pr<n>/` (see Verify in `loopherd docs task-life`), and
  `CARGO_TARGET_DIR` at `<your checkout>/target/review/pr<n>`, an absolute
  path on disk: `/tmp` is a tmpfs here, and two PRs' builds fill it (D485).
  Remove both when the PR merges or closes. Temp dirs stay in `/tmp`.
- **A gate that says the disk is full** isn't the PR's failure. `du -xh
  --max-depth=4 /tmp | sort -h | tail` finds what fills it, usually a
  session's scratchpad. Remove what's yours, ask about the rest, then land
  the same head again. Running the checks by hand, look for `No space left
  on device` before you blame the PR.
- **After merge:** move the card to Done, run `scripts/trello unblock`, then
  `loopherd feed loopherd-core`. With the herd file's `after_merge` set (see
  the lead example), feed itself runs the pull, install and unblock once per
  merged member, after releasing the feed lock, and notes the result in the
  member's mailbox. In a led herd the lead's watch usually feeds first; with
  its `install` switch off that run is held back and counted as done for
  good, so your later feed runs nothing: read the member's note and run the
  steps by hand. Run feed in the background when after_merge is set, since
  `scripts/install` can take minutes. If a feed dies partway, the next feed
  notes the after_merge as interrupted, with no outcome; check what ran and
  finish the steps by hand. Once a merge that changes the broker is
  installed, each lead's broker moves onto it by itself (D124).
  `loopherd doctor`, which `scripts/install` runs last, warns for each
  broker still on another binary, and a broker that couldn't move notes its
  lead's mailbox: for those, run `loopherd broker-restart <lead>` in the
  background; it waits for the request its broker is serving, then starts
  one on the new binary.
- **Brokers after a host restart.** When a host restarts under herdr
  (WSL shutting down), herdr restores each lead's pane and Claude, and the
  plugin's startup hook starts each alive lead's broker, whether or not
  `[herdr_plugin] revive_on_startup` is on (D134). If a broker still isn't
  running (the plugin isn't installed, or it died later), the lead's
  `feed`, `status` and `report` fail and your watch prints
  `<lead> no broker`. Run `loopherd broker-restart <lead>`, which starts
  one when none runs.
- **Lead's watch running** (D268): a running lead's pauses and bare finishes
  don't wake your watch, so no line means its turns are quiet. If its
  `handoff` has no `start` three minutes on, your watch prints
  `<lead> no start after handoff`: restart it, unless its herd is paused.

- **Stalled** (D152): a watch's `<member> stalled  paused <n>m: 1 shell`
  means the member stopped paused on its own background work and herdr has
  shown it idle since, past its herd's `stalled_after` (default 30m). Read
  its pane with `loopherd read <member>`. If the shell it waits on is hung
  (a `cargo test` well past its timeout, say), `loopherd tell` it to drop
  that shell and carry on, usually by rerunning the step in the foreground.
  A lead handles its own workers' stalls; you get a lead's own (only when
  its watch isn't running) and those of unled herds' members.

- **Waiting on a lock** (D299, D316): a watch's `<member> waiting-lock
  <path> held by <holder> since <time>` means a card was refused a Git LFS
  lock before it started, or a member's `loopherd lock` was refused and it
  ended its turn. It prints once per wait and sends a `lock_wait`
  notification. Tell the human, naming the holder: they ask the holder to
  unlock it, let it wait, or unlock it with `--force` themselves. Never run
  `--force` on your own. The round polls the path and resumes the wait
  when it frees, so a waiting member never prints `stalled`. A card's wait
  ends once the card leaves the queue (D435). Past the
  herd's `lock_wait_timeout` (default 24h) the wait comes back as a
  `question` for the human.

- **Triage** (Triage in `loopherd docs task-life`, D60, D116): the herd file's `[queue] backlog`
  (see [examples/loopherd-cards-routed.toml](../examples/loopherd-cards-routed.toml))
  lists the unready cards. A herd with that file's `[template.groom]` gets
  a `groom-<herd>` member on `running low`, started by its lead, or by you
  with `loopherd add <herd> groom` for an unled herd. Its report ends in a
  numbered batch, each line `<n>. ` and then one of the commands below,
  with its card and text filled in. Relay the report; when the human
  approves the batch, or all but some lines, run each approved line's
  command, as written after its number, and no other, then `loopherd
  retire --close groom-<herd>` if no lead did. Without a batch, once the
  human approves the lead's triage, run the same commands yourself:

  ```bash
  scripts/trello label LH-<n> +ready-for-agent      # each ready card
  scripts/trello comment LH-<n> '<what's missing>'  # each needs-spec card
  scripts/trello archive LH-<n>                     # <reason>: each stale card the human confirms
  ```

  To carry out the human's veto of a follow-up a lead filed ready (D116):

  ```bash
  scripts/trello label LH-<n> -ready-for-agent
  ```

  Once a worker has claimed it, retire that worker instead.

  Single-quote comment text, write an apostrophe in it as `'\''` and
  escape nothing else: in double quotes, a `$(…)` or backtick in it would
  run.

## Grilling

A `wayfinding:grilling` card runs as an attended member of `loopherd-core`
(D112), from the `[template.grill]` in
[examples/loopherd-cards-grill.toml](../examples/loopherd-cards-grill.toml),
whose prompt is [grill-prompt.md](grill-prompt.md). When the human asks to
grill a card interactively, run from your own pane (a batch grill never
starts this way; see Interactive or batch):

```bash
loopherd add --no-focus loopherd-core grill <n> docs <slug>
```

`add` makes the tab, worktree and branch, starts and prompts the grill, and
prints its `pane <id>`. The grill claims the card and waits for your
background before its first question, so always send it, then take the human
there (D145). Sending it before the focus keeps `tell` out of an input box
the human is typing in. The background starts `Background for LH-<n>`, then
one line each for the decisions (`docs/decisions/D<n>.md`), cards and files
it should read and what each settles, or `none beyond the card`:

```bash
background=$(mktemp)
cat > "$background" <<'LOOPHERD_GRILL_BACKGROUND_END'
Background for LH-<n>
<the background>
LOOPHERD_GRILL_BACKGROUND_END
loopherd tell grill-<n> --text-file "$background"
rm -f "$background"
herdr agent focus <pane>
```

The quoted heredoc keeps the background's backticks and `$(…)` from running in
your shell; never pass it inline in double quotes. A line of the background
that is exactly the delimiter would end it early and run the rest as shell, so
check for one before sending. The grill sends the human back to your pane
when the conversation ends.

- **`add` printed `blocked: answer it in pane <p>, …`**: the grill was never
  prompted. Focus that pane for the human to answer the dialog, run
  `loopherd prompt grill-<n>`, then the block above.
- **`tell` failed after a prompted start**: still focus the pane, and have
  the human give the grill the background themselves.

### Interactive or batch

A grill runs in one of two modes (D132, D298), picked by the human with the
`grill:batch` label or by asking you for batch
(docs/agents/issue-tracker.md says when each fits):

- **Interactive**, no label: the attended grill above, one question at a
  time. The human can say "batch the rest" partway; that grill stays
  attended in its pane.
- **The human asks for batch**: that is the human adding the label. Never
  start it with `add`. First, if an attended `grill-<n>` already claimed the
  card:
  - **The human hasn't answered any of its questions**: retire it and hand
    the card back, then label it below.

    ```bash
    loopherd retire --force --close grill-<n>
    scripts/trello move LH-<n> Backlog
    scripts/trello comment LH-<n> 'attended grill retired for a batch grill (D298)'
    ```

  - **The human has answered some**: ask them whether to say "batch the
    rest" in its pane instead, which keeps those answers. If they say yes,
    that grill stays attended and the card gets no label: stop here. If they
    decline, retire it as above; the answers given in its pane are lost
    unless the human puts them on the card.

  Then add the label:

  ```bash
  scripts/trello label LH-<n> +grill:batch
  loopherd feed loopherd-core   # optional: start grill-batch-<n> now
  ```

  Leave the card in Backlog with no `need-human` or `blocked`; feed's route
  starts `grill-batch-<n>`.
- **A grill started on a `grill:batch` card**: it doesn't claim the card and
  tells the human in its pane to have you retire it. Run `loopherd retire
  --force --close grill-<n>`; the card stays in Backlog for feed's route.
  Until you retire it, each feed prints `skipped: grill-batch-<n>'s worktree
  <path> is in use by grill-<n>`: that's expected, not a fault to chase.
  The retire is what starts the batch grill: until then the herd's watch
  leaves `grill-batch-<n>` out of `claimable`, and within about 60s of the
  retire it prints `grill-batch-<n> claimable`, on which the lead (you, for
  an unled herd) feeds.
- **Batch**, always unattended: a `grill:batch` card in Backlog is claimable, and
  the herd's routed queue
  ([examples/loopherd-cards-routed.toml](../examples/loopherd-cards-routed.toml))
  sends it to `grill-batch`, an ordinary member a lead's feed may start. It
  posts its batch as a card comment, adds `need-human`, moves the card to
  Backlog and reports a question; its `done` check then passes and feed
  reaps it. The batch's closing line asks the human to reply on the card,
  then tell you; nothing watches the card for the reply. When they tell
  you, restart it:

  ```bash
  scripts/trello label LH-<n> -need-human
  loopherd release grill-batch-<n>
  ```

  The next feed starts a fresh `grill-batch-<n>` (feed skips a retired name
  until it's released), which reads the answer and writes the decision.
  Never restart it without the human's answer on the card. `loopherd stats`
  shows `grill (attended)` beside `grill-batch` (D273).

### Getting its PR merged

Once the grill opens its PR, it reports it, and the herd's watch prints
`grill-<n> done … <PR URL>` (D250). The human approved the decision and
cards in the grill, so nobody reviews it again:

- **Led herd, `[lead] merge = true`**: the lead checks CI and
  mergeability, merges with `--squash`, and `tell`s the grill about a
  failing check or a conflict. Nothing reaches you until its close-out note.
- **Led herd, merge off**: the lead relays the PR as a `question`.
- **Unled herd**: your watch prints the `done` itself.

On either of the last two, give the human the PR link and ask them to
merge it. When it reads failing or conflicting, tell the grill instead:
`loopherd tell grill-<n> "PR <n>: <the failing check or conflict>"`.

### After the merge

After its PR merges, the herd's watch prints `grill-<n> merged`. The grill
moves the card to Done, runs `scripts/trello unblock` and sends you
`LH-<n> merged and closed out: …`, but only if it notices the merge first.
In a led herd the lead's watch usually wins: the lead moves the card to Done,
feeds, and its reap (`retire --close grill-<n>`) closes the grill's pane,
worktree and branch before the grill runs its close-out. The lead then leaves
you a note, `grill-<n> merged: LH-<n> closed out`, which your watch prints as
`lead-loopherd-core note …`; take that as the close-out and do nothing more.
A drained lead's watch has stopped, so no note comes: close out as for an
unled herd below.
The grill moves its card to Review when it opens its PR, so the lead's
heartbeat check of each Review card's PR finds the merge too when its watch
missed it.

The lead runs its own copy of its prompt
(`~/.config/loopherd/herds/loopherd-core-lead.md`), so once D145 lands, have
the human carry two edits from
[examples/loopherd-cards-lead.md](../examples/loopherd-cards-lead.md) into
that copy by hand (a copy-over drops their local edits): the "After-merge
steps" paragraph, and item 3's `On <member> merged` sentence, which now
points at it. Once D250 lands, carry in its grill paragraph, just above
"Start now", the same way. A restart re-renders the prompt file, so then have the lead
restart onto it:

```bash
loopherd tell lead-loopherd-core "Your prompt file changed: start no new gate or reviewer from now on; at your next wake with none running, stop every background shell and Monitor you started, write your handoff with each gate or review you held listed in its Next steps, report --kind handoff, then run loopherd restart --self."
```

Without the hold, a lead with staggered workers starts the next gate or
review on each wake, never reaches one with none running, and keeps the old
prompt until its context limit. The held list matters because a worker's
`done` that lands during the hold is printed and marked read by the old
lead's watch; the restarted lead's watch never prints it again, so only the
handoff carries that PR to its gate.

Note the time you sent the tell. It lives only in the lead's context, which
an auto-compaction can drop, so expect a `lead-loopherd-core handoff …`
line on your watch after it. If none comes within about an hour, check
before sending it again: in a quiet herd the lead's next wake may be its own
hourly heartbeat while a gate still runs, so it may be handing off right
then. Run `loopherd reports --all lead-loopherd-core --since '<the tell's
time>'`; send the tell again only when it shows no `handoff` report. A
handoff means the tell already took (`restart --self` always follows one),
and a second tell would make the fresh lead hold gates and restart for
nothing. A bare `start` doesn't count: a revive records one too and resumes
the old prompt.

For an unled herd, or once the lead has drained (D243), close out either way below; feed's `after_merge` and
the reap (once the card is in Done) then close the grill's pane, worktree and
branch.

- **On the grill's line**: check
  `GH_TOKEN=$(gh auth token --user <account>) gh pr view <pr> --json state --jq .state`
  reads MERGED, then run `loopherd feed loopherd-core`.
- **On your watch's `grill-<n> merged`** with no line from the grill, or the
  human reports the merge with no line from the grill or note from the lead:
  find the branch in grill-<n>'s row under
  loopherd-core in `loopherd status` (or `git worktree list | grep "/LH-<n>-"`) and
  its PR with
  `GH_TOKEN=$(gh auth token --user <account>) gh pr list --head <branch> --state all`.
  Check `gh pr view <pr> --json state` (as `<account>`) reads MERGED, then move
  the card to Done, run `scripts/trello unblock`, then
  `loopherd feed loopherd-core`.

- **grill-<n> gone from `loopherd status`** with no line from the grill or
  note from the lead (a lead prompt without the D145 note, or a pane closed
  before its close-out): check its PR as above. When it reads MERGED and the
  card isn't in Done, close out as in the bullet above; when the card is in
  Done, the lead already did.

Check grill-<n>'s row in `loopherd status` on each watch wake until one of
these closes it out. This fallback is best-effort in a led herd: your watch
runs no member checks there (D72) and a reaped grill's `gone` prints
nothing, so you see it only on your next wake for anything else, at the
latest your watch's `--timeout 3600` exit, about an hour after the lead's
reap, unless the human reports it first. A reap that waited on the lead's
heartbeat comes later still: its watch's hour runs from the watch's start
and any other wake ends it early, so in a busy herd the heartbeat, and with
it the reap of a merge its watch missed, can come hours after the merge. Neither path needs the tab ID: the reap finds grill-<n>'s tab from its record.
If the PR reads anything but MERGED, close nothing out.

Closing a grill tab by hand (`herdr tab close`) while the human is in it
lets herdr focus the next tab, often a worker's. Focus your own pane first:
`herdr agent focus "$HERDR_PANE_ID"`. The reap does this itself.

## Lead

[examples/loopherd-cards-lead.toml](../examples/loopherd-cards-lead.toml) is
the `[lead]` table and prompt for `loopherd-core`. Its merge line, for the
human to paste:

```
! GH_TOKEN=$(gh auth token --user <account>) gh pr merge <n> --squash --match-head-commit <full sha>
```

A switch its `[lead]` leaves unset comes from `[lead_defaults]` in
`~/.config/loopherd/config.toml` (`scripts/install --lead-defaults` to change
them), else is off; `loopherd herds` shows each switch's value and source.

Each lead runs in the Claude Code sandbox from settings loopherd writes
from its switches (D89), a guard rail rather than containment (D89 lists
what gets past it). `loopherd doctor` fails when the sandbox can't start
here while a herd has a lead (with herds on several repos, one
`sandbox <repo>` check each, D475), and `[lead] sandbox = "require"`, the
default, then refuses to start the lead; `prefer` starts it guarded by its
hook alone, flagged in `loopherd view`, and only the human sets it. Native
Windows has no sandbox (D276): a lead there needs `prefer`, doctor fails a
herd whose lead is on `require` or `install = true`. The
same mode governs what the human's own `~/.claude/settings.json` loosens
(D100): `require` refuses the lead naming each file and key, `prefer`
starts it sandboxed with them as warnings; doctor reports them. A lead's
args are allowlisted the same way (D100); under `require`, a lead started
with an arg now off the list can't be restarted or revived until the human
retires it and runs `loopherd lead` again. A lead
gets no MCP servers but those its `[lead] mcp_servers` names, which run
unsandboxed; only the human adds one. A lead gets no Unix sockets, so no
herdr socket, ssh agent or WSL2 interop, unless its herd sets
`[lead] unix_sockets = "all"`, which `lead`, `revive` and doctor warn of
(D105). Beside `merge_guard = "credentials"` (D114), `lead`, `revive` and
`restart` refuse it, `herd set` and `herd unset` refuse an edit that makes
the pair, and doctor fails the herd. Where the sandbox can't block them (no seccomp filter; doctor
names the npm package), `require` refuses the lead and `prefer` starts it
as `(lead, sockets open)`; `restart` applies the same rule. A `credentials`
lead is refused under both. Under `unix_sockets = "all"` the socket check
is skipped: the lead isn't refused or flagged for open sockets, though
`require` still refuses it when the sandbox can't start at all. Installing
the package is the human's. On macOS a lead's `gh` fails
(`x509: OSStatus -26276`) unless its herd sets `[lead] weaker_network_isolation = true`, which
doctor names and only the human sets (D488). What still gets past the sandbox: workers run
unsandboxed unless `[worker] sandbox` turns theirs on (LH-284); a
`credentials` lead starts only with `[worker] sandbox = "require"` (D131), and most of the state dir is writable (LH-298). A lead's
`tell`, `read`, `status`, `feed`, `add`, `prompt`, `restart`, `retire`,
`release` and `gate` run in its broker, outside the sandbox and only on its own herd
(D98). A lead gates its own merges: `loopherd gate <sha>` runs the herd
file's `[lead] gate` commands on that head merged with the base (D149), so
socket tests pass without `unix_sockets = "all"` and you don't gate for it; its watch still calls herdr itself, run bare outside the sandbox
(D104); doctor fails for a lead with no broker running, and
`loopherd revive --name <lead>` from an unsandboxed shell starts it. Doctor
names each running lead without its sandbox; `loopherd revive --name
<lead>` after quitting its Claude resumes it in one. A lead started
before loopherd kept its record (`<config dir>/sandbox/<lead>.lead.json`)
fails a plain or startup `revive` until that `--name` run adopts it. A
lead can't make worktrees beside its own, so `loopherd spawn --worktree`
for its herd is yours; it uses `add`. A lead can still write most of
its repo's shared `.git`, so git you run in that repo or its worktrees
may run a command it planted; loopherd's git for a herd's members
doesn't (D89). Check a hand-spawned entry's `repo` in the ledger before
`retire --close` or `release` on it.

**A drained lead hands off** (D188). Its attended grills' merges are yours to close out then, by [After the merge](#after-the-merge) (D243). On `loopherd-core drained` the lead
writes its handoff, reports `--kind handoff` and then `done`, and stops
without restarting itself; leave it stopped while the herd is paused. On
`all drained`, write your own handoff before telling the human, and give
them the `/clear`-then-paste line to resume from it (a bare `go` resumes
nothing here). Then re-arm your watch if any herd it reads is shared or
followed, so a message from the web page still wakes you (D519). After
`loopherd resume loopherd-core`, re-arm your watch if none runs and run the one step
`resume` prints for the lead: with its handoff waiting, `loopherd restart
lead-loopherd-core` onto its handoff (`loopherd revive --name
lead-loopherd-core` first if its Claude is gone; revive won't prompt it),
which starts it fresh on that handoff; without one, `loopherd tell` it to
re-arm (or `loopherd revive --name lead-loopherd-core` if its Claude is
gone, which prompts it to re-arm). If
herdr restarted in between, the revive (startup or yours) doesn't prompt
the lead, since its handoff is waiting: its line reads
`lead-loopherd-core handed off, so not prompted: loopherd restart
lead-loopherd-core once its herd resumes` (D235). A fault on its watch
lock comes first in that line, and revive exits 1: clear the lock before
the restart, as `loopherd docs revive` lists (D285). If its Claude is gone,
run `loopherd revive --name lead-loopherd-core` first; either way the
plain restart works after the resume. Only a lead a revive did prompt
(its handoff wasn't waiting then, or an older loopherd revived it) makes
restart refuse it as not handed off since its start. Ask the human for
`--force` on that one only when it shows no work since the revive: `resume` said
its watch isn't running; and, checked right before forcing, `loopherd
reports --all lead-loopherd-core` shows at least one stop after its `start`,
each a bare `finished` (not `error …; finished`), with no report of its own;
`loopherd reports --all --herd loopherd-core --since '<that start's time, as printed>'` shows no
worker `start` (`--since` keeps the whole printed minute, so count a `start`
printed in that minute); `loopherd read lead-loopherd-core --lines 1000`
(the most `read` shows) holds the revive's prompt, `You were revived after
a restart`, and no merge or `tell` after its first occurrence, and a read without that text
fails the check; `loopherd status` shows it idle or done; and the drain
handoff and its file are there. Otherwise the lead is working; leave it,
or `loopherd tell` it to re-arm if its watch is down (`loopherd revive --name
lead-loopherd-core` if its Claude is gone, which prompts it to re-arm). A lead whose prompt predates D188
stops on `drained` with no handoff in its reports; `loopherd tell` that one
to re-arm instead. Never ask for `--force` after a revive on a worker or on a
lead outside a drain: tell a worker to rewrite its handoff and report `--kind
handoff`, then plain-restart it; leave such a lead, or tell it to re-arm
(`loopherd docs revive`, D207).

## GitHub issues

Triage issues reported on `junderdo/loopherd` only when the human asks
("triage GitHub issues"); never on a schedule or at session start, and
never through a lead (D302). Run every `gh` command, and so every comment,
as the herd's gh account, as Gotchas says for pushing.

1. **List** the untriaged ones, open with no label:

   ```bash
   GH_TOKEN=$(gh auth token --user <account>) gh issue list -R junderdo/loopherd --state open --search 'no:label'
   ```

2. **Read** each with `gh issue view <n> -R junderdo/loopherd --comments`
   and check its claim against the code, read-only; anything bigger than a
   grep goes to a subagent. An issue that discloses a vulnerability goes to
   the human first, before any public comment.
3. **Propose** one call per issue to the human, with the reason and any
   draft comment: accept (bug or enhancement), needs-info, duplicate (of an
   issue or an LH card), or decline (wontfix or invalid). The human
   decides.
4. **Act** on the human's call. Post a comment only once the human has
   approved its text, never otherwise.
   - **Accept.** Write the card with the template in
     [issue-tracker.md](issue-tracker.md); the description's first line is
     `github: <issue URL> (reported by <login>)`, and the acceptance
     criteria end with "The PR body says `Fixes #<n>`, so its merge closes
     the GitHub issue." The kind is `impl:fix` for a bug, `impl:feat` for
     an enhancement, or a wayfinding kind if it needs one first.

     ```bash
     scripts/trello create Backlog "<title> (GitHub #<n>)" --label <kind> [--label ready-for-agent] --desc-file card.md
     GH_TOKEN=$(gh auth token --user <account>) gh issue edit <n> -R junderdo/loopherd --add-label bug   # or enhancement
     ```

     Place the card in Backlog by priority like any other (reorder with
     curl, see Gotchas).
   - **Needs-info.** Label `question` and comment asking exactly what's
     missing. When the reporter answers, it waits for the human to ask
     again.
   - **Duplicate or decline.** Label `duplicate`, `wontfix` or `invalid`,
     then close with a comment giving the reason and naming the other issue
     or card:

     ```bash
     GH_TOKEN=$(gh auth token --user <account>) gh issue edit <n> -R junderdo/loopherd --add-label duplicate
     GH_TOKEN=$(gh auth token --user <account>) gh issue close <n> -R junderdo/loopherd --comment '<approved text>'
     ```

   A needs-info comment is `gh issue comment <n> -R junderdo/loopherd
   --body '<approved text>'`, as `<account>`. Here and in the close above,
   write an apostrophe in the text as `'\''` and escape nothing else.
5. **Closing an accepted issue** is the card's PR merging, through
   `Fixes #<n>`. If it merged without that line, close the issue by hand
   with an approved comment naming the PR.

## Notify

The human's `[notify]` table in `~/.config/loopherd/config.toml` decides
whether questions and blocked dialogs also reach them outside herdr (see
`loopherd docs notifying`). Each lead's watch sends its
workers' and its own; yours sends the rest and, deduplicated by per-event
marks in the reports directory, the leads' too. Tests and manual runs set a
temp `LOOPHERD_CONFIG_DIR` (`scripts/herdr-dev` exports
`$XDG_RUNTIME_DIR/loopherd-dev/config`, else a fresh `mktemp -d`, unless one
is set), so they never send to the human; give such a run its own
`[notify]` with a stub `command` to see a send.

## Gotchas

- Run the live suite after changing retire or feed output.
- `scripts/trello` can't reorder, edit descriptions or delete; use curl with
  the OAuth header from `~/.config/loopherd/trello.env`.
- A card that settles a decision, of any kind, adds a new
  `docs/decisions/D<n>.md` file plus an index row in `docs/wayfinding.md`.
  Pick its number, and settle a collision, as
  [issue-tracker.md](issue-tracker.md#picking-a-decision-number) says; card
  numbers are never reused.
- Push as the herd's gh account (`loopherd herds` shows it), written
  `<account>` throughout this runbook:
  `GH_TOKEN=$(gh auth token --user <account>) git -c credential.helper= -c credential.helper='!gh auth git-credential' push …`.
  Your push runs as the account over HTTPS only;
  over SSH, git uses the machine's SSH key.
- A lead in a linked worktree (started before D237) makes its sandbox's
  read-only `.git/config.lock` block every config write in the main
  checkout (`git push -u`, `git branch -d`, `git config`). Don't delete the
  lock, which comes back on its next command; move the lead to a clone as
  `loopherd doctor` says.
