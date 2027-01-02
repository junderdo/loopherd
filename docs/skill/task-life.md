# A task's life

The shepherd's loop for each task, read from `loopherd --skill --section
shepherd`.

1. **Feed.** Keep the `loopherd` on PATH current, since members call it for
   `loopherd report` and Claude calls it from its hooks. `loopherd
   install-hook` adds the Stop, StopFailure, SessionStart, PreToolUse,
   UserPromptSubmit, SubagentStart, SubagentStop and PermissionRequest hooks to Claude's user
   settings (backed up first; re-running changes nothing) and installs this skill in
   `~/.agents/skills/loopherd`, linked from `~/.claude/skills/loopherd`. `watch` needs the
   first three, not the last five. The PermissionRequest hook notes why a member is
   blocked (`permission: <tool> <command or path>`), which `view`, the `blocked` watch line
   and notification show once herdr's plugin or a watch records the block. Running Claude sessions pick up a newly added hook without
   a restart. Then `loopherd feed <herd> --dry-run` and, if it reads right,
   `loopherd feed <herd>`. The herd file (`<herd>.toml` in
   `$LOOPHERD_CONFIG_DIR/herds`, else `${XDG_CONFIG_HOME:-~/.config}/loopherd/herds`) turns each task its
   queue's `source` prints into a member, at most `max` open. A `[queue]`
   with `templates = ["card", "wayfinding"]` in place of `template` routes
   each task: the line's first word names its template (one of the list),
   the rest are its params, and one `max` covers them all
   (D25). A member is known by its rendered name, so a task re-routed to
   another template while its first member is open gets a second member.
   `--dry-run` names each member's template, and `status --json` gives each member's `template`.
   A top-level `after_merge = ["<cmd>", …]` is run by feed in `repo`, in
   order and stopping at the first failure, paused or not, when a member's
   `merged` check first passes, and again when that check names a PR it
   hasn't run for: a later PR of the member's stack, or a new one from its
   branch. PRs that merge between two feeds share one run. The check names
   PRs by printing each merged one's number on a line of its own; one that
   prints none gets a single run per member (D471), which `loopherd herd
   upgrade` offers to change as `merged-pr-numbers`. The member's mailbox
   gets a `note` (`after_merge ok`, or the failing command, its exit and last
   20 lines), and its `done` check waits for a feed after that note (D28).
   It runs after feed releases its lock. If that feed dies first, the next
   feed notes it interrupted with no outcome, so run feed in the background
   when a herd has after_merge.
   An optional `[queue] backlog = "<cmd>"`, run in `repo` like `source`,
   prints one unready task per line (key, then title): every open task
   `source` leaves out but blocked ones, keeping those waiting on the human.
   It changes nothing feed does; `status` counts its lines (D60).
   An optional `[queue] low_at = <n>`, default `2 × max` and at least
   `max`, is the claimable count at or below which a lead's watch says the
   herd is `running low` (D116).
   An optional `[queue] max_waiting = <n>`, unset by default, makes feed start
   no member while n or more of the herd's members wait on the lead (in
   review); `max` stays the ceiling. A held feed prints `held spawns:
   waiting on lead: <n>, max_waiting: <n>`, with `unknown` for `<n>` when
   herdr's agent list can't be read, and still reports malformed lines
   (D246).
   An optional top-level `stalled_after = <minutes>`, default 30 and at
   least 1, is how long a member may sit idle on a paused stop before a
   watch says it `stalled` (D152).
   An optional top-level `lock_wait_timeout = <hours>`, default 24 and at
   least 1, is how long a card or member may wait on a Git LFS lock before
   the watch puts the wait to the human as a question (D299, D316).
   `loopherd herds` lists herd files, their templates and `after_merge`. Hand-spawn only for
   work outside the queue, with `loopherd add <herd> <template> <params…>`.
   A lead always uses `add`: `loopherd spawn … --prompt-file` records no
   herd, so a sandboxed lead can't `retire --close` what it spawns. Check a
   prompt's placeholders with `grep -o '{[a-z]*}'`.
2. **Watch.** Keep one wait in the background for everything you read:
   ```bash
   loopherd watch --timeout 3600
   ```
   Your watch reads herds' leads, every member of a herd without a lead (a
   `gone` lead still holds its herd until retired), and members in no herd;
   a led herd's workers are its lead's to watch. Naming herds (`loopherd
   watch <herd>`) narrows it, and naming a led herd narrows it to that
   herd's lead. Run it from a pane that isn't a lead's. It returns when a
   member leaves a report or its Claude stops in a new state, printing a
   line per event, and marks them read only once printed. Stops come from
   the Stop hook's entries in the mailbox, so a stop that lands between
   watches wakes the next one. herdr adds `blocked` and `gone`, which
   the herdr plugin's event hooks also record in the mailbox, so with the
   plugin installed a change between watches wakes the next one too; each
   prints once, whether a hook or a watch's poll saw it first. Without the
   plugin they're seen only while a watch runs. After a
   wake, run `loopherd status` and re-arm in the same message as your first
   action, unless the wake needs a handoff (then don't re-arm) or says
   `all drained` (then re-arm last, and only with a shared herd, as its row
   says). Read the
   watch's output once; don't read it again after acting. Exit 2 means the
   timeout passed with nothing to do; a due `shepherd handoff` or
   `shepherd context limit` line still prints, exiting 0. It
   dies with your session. It refuses to start while another shepherd's
   watch holds `watch.lock` (the error names its PID; an orphaned one can
   hold it until its timeout; leads' watches hold their own locks and don't
   block yours), or when the hooks aren't in Claude's settings (run
   `loopherd install-hook`). Lines come in this order: reports, questions
   first then by time; then stop lines grouped by member in name order,
   oldest first within a member; then a lead's `failing` and `recovered`,
   then its `running low` (either form) and `out of work`, then its
   `interrupted` and `merged`, by member in name order, then its
   `claimable`; then `blocked` and `gone`; then `no broker` and `no start after handoff`. The shepherd's whole round
   for unled herds (`merged`, `claimable`, `failing`, `interrupted`, `out of
   work` and the rest), and a `drained` line, print only on a poll nothing
   else woke, alone but for a due `shepherd context limit` or `shepherd
   handoff`. The first
   watch after an install, or over members a herd-scoped watch skipped,
   prints every unread stop change since; judge each against `reports
   --all`. A line ending `(keeper: <name>)` is another person's herd
   (D278), and one ending `(on <device>)` that machine's shepherd's: read
   it, act on none of it. An untagged `out of work` or `merged` of a
   followed herd is yours to act on (D514).
3. **On wake,** read the watch's lines and the task (`loopherd reports
   --all --tail 40` for the timeline, stops included; for a fuller
   history, `--since <time>` or plain `--all`, or `--all <name>` for one
   member). The lines:

   | Line | Means |
   |---|---|
   | `<member> done <time> <text>` | A finished member's report, usually with its output's link. Verify it. An attended member's `done` is the only report a watch prints for it: a grill's PR, whose outcome the human approved in the grill, so it needs no reviewer. A lead with `merge` on merges it (see `loopherd --skill --section lead`); in an unled herd, or relayed as a lead's question, give the human the PR link and ask them to merge it (D250). |
   | `<member> question <time> <text>` | It stopped on a question. Relay it to the human; a lead relays it with its own question report, unless it's a design question and `design_escalation` is on. A question waits until a prompt reaches its pane (a `tell`, or the human typing), which `reports --all` records as `<member> answered <time>`; until then `status` shows `blocked, question waiting <age>` on its row once it stops (D143, D524). |
   | `<member> note <time> <text>` | Information only, except a `self-restart …` note: that member's handoff is still waiting on a restart (`loopherd docs handoffs`), and a lead's note naming a follow-up it filed ready: tell the human, who may veto it; on a veto, drop the task's ready label, or retire its worker once one claimed it. |
   | `<lead> gate <time> <text>` | A lead's gate request, for a herd whose shepherd runs its gates: run the gate on the named PR and sha and send the lead the result. Until a prompt reaches its pane, `status` shows `gate waiting <age>` on its row. |
   | `<member> handoff <time> <text>` | It passed its context limit and wrote its handoff. Restart it (`loopherd docs handoffs`) if you read it; a lead restarts itself. A lead's handoff followed by its `done` is a drained lead's (its herd is paused): restart it only after `loopherd resume`. |
   | `<member> paused  1 shell, 1 cron` | Turn ended with work in flight that can wake it again. Another paused stop is quiet. A lead whose own watch is running gets no line for its pauses or bare `finished`; its `handoff`, `question`, `done`, `note`, `blocked`, and any stop that isn't a pause or bare finish still wake you. |
   | `<member> paused  background unknown` | Turn ended and Claude didn't say what's in flight (also `crons unknown`, or `1 shell; crons unknown`). |
   | `<member> finished` | Turn ended with nothing in flight, after a `done` or `question`. |
   | `<member> finished  no report` | The same, with no `done` or `question` since its last finish or start. |
   | `<member> failed  rate_limit` | Turn ended on an API error; it may need a nudge once that clears. |
   | `<member> merged` | A lead's watch, and the shepherd's for an unled herd it reads (D275): the worker's template `merged` check passes and its `done` doesn't, or its herd's after_merge is still due; for an attended member, done or not. Run the after-merge steps, then feed. The shepherd's watch prints it too for an attended member of a led herd it reads once that herd's lead, on the shepherd's herdr, has held no watch lock on two rounds in a row of one run of the shepherd's watch, and nothing else for that herd (D243). The count restarts with each run, so a run that wakes before its second round (a minute or more in) never gets there. The merge then arrives as its grill's close-out prompt when that grill's prompt sends one. Otherwise (a grill `loopherd init` wrote sends none, and one whose pane closed or whose merge loop errored can't) nothing announces it until the lead's watch runs again, on its first round, or a shepherd's run reaches its second round (D345), so check that grill's PR yourself meanwhile and, once it has merged, do as the `<grill> merged` row says. Both watches key it `<member> merged since <created>`, and each skips one the other's fired file holds; the shepherd's also drops it if the lead's watch armed during its round of checks. So it prints once, unless a lead's watch armed after that finishes its own check before the shepherd's wake is marked read (D343). |
   | `<grill> merged`, or a grill's `<card> merged and closed out: …` prompt | An attended grill's PR merged (D243). If its herd is unled, or its lead stopped on `<herd> drained` (its drain handoff, then `done`, in `loopherd reports --all <lead>`), move its card to Done if it isn't, then run `loopherd feed <herd>` until its `after_merge` has run and the grill is reaped, paused or not. Otherwise the lead does this; leave it. |
   | `<name> claimable` | A lead's watch, and the shepherd's for an unled herd (D275): feed would spawn this member. Feed. A task whose worktree an open member is in prints only once that member retires. |
   | `<herd> failing  source "<command>": <stderr line>` | A lead's watch, and the shepherd's for an unled herd (D275; for a led herd whose lead isn't watching, only the `<member> merged` form, as that row says): the herd's source failed (also `<herd> failing  backlog "<command>": …` for its `backlog`, and `<herd> failing  <member> done "<command>": …` for a member's `done` or `merged` check), with its last stderr line. A `merged` check that exits 1 after having named PRs, as when a logged-out `gh` prints nothing, fails with `it finds no merge, though it named these merged PRs before: <n>, …`: feed keeps that member, and its slot, until the check finds them, since reaping it could skip `after_merge` (D471). `<herd> failing  repo <path> is a member's clone, …` means none of the herd's commands run until its `repo` is a main checkout (D445). Once per streak, per watch: the shepherd's watch says an attended member's `merged` failing once more if its lead's watch said it and then stopped (D343); one cut off by the 60s round is no event. Fix the cause, or tell the shepherd (the shepherd tells the human). |
   | `<herd> failing  task "<task>": name: "<name>" must match …` | As for `failing`: the source lists a task whose member name breaks the name rule, so feed refuses it and goes on to the others (D498). Once per task until it leaves the list or its name is fixed, with no `recovered` line. Fix the task's id or its template's `name`, or tell the shepherd (the shepherd tells the human). |
   | `<herd> recovered  source` | As for `failing`: what last printed `failing` passes again (also `<herd> recovered  repo`, `<herd> recovered  backlog` and `<herd> recovered  <member> done`). A later failure prints `failing` again. A member that retires mid-streak gets none. |
   | `<herd> running low  <n> claimable, <m> unready` | A lead's watch, and the shepherd's for an unled herd (D275): the herd's `backlog` lists unready tasks and claimable (as `status` counts it) is at or below `[queue] low_at` (default `2 × max`). Once per streak: it prints again only after claimable rises above `low_at` or unready reaches 0. A paused herd prints none and keeps its streak. Triage (see `loopherd --skill --section lead`). |
   | `<herd> running low  0 claimable, <m> unready, no workers open` | As above, from the same watches, but claimable is 0 and no worker is open, so nothing runs (D80). Prints even mid-streak of the plain form, and in its place when both start together. Once per streak: it prints again only after a worker opens (even one that opened and retired while no watch ran), claimable rises above 0, or unready reaches 0. A paused herd prints none and keeps its streak. Triage (see `loopherd --skill --section lead`). |
   | `<herd> lead saturated  waiting on lead: <n>, oldest <m>m` | A lead's watch for its herd, and the shepherd's for an unled herd: the herd's members `in review` (slot-holding, not attended) reach `[queue] max_waiting`, or, with it unset, every slot-holding member that isn't gone waits. Once per streak; a line `<herd> lead no longer saturated` ends it. A poll that can't read herdr or the herd's `max_waiting`, or that finds one of the herd's own slot-holding members `unknown`, keeps the streak as it was. A lead acts on it as `loopherd docs lead-watch` says. The shepherd, for an unled herd, verifies its members in review and gives the human their PR links to merge; past that it is tuning information and needs no action (D246). |
   | `<herd> out of work` | The herd isn't paused, claimable is 0, no task waits for a member to leave its worktree, its `backlog` lists nothing unready (or it has none), and no worker is open. It ends `but for <n> tasks feed refuses` (`1 task`) when the source still lists tasks whose member names break the name rule (D498): fix those first. A lead's watch prints it for its herd; the shepherd's, every 60s, for each unled herd with a herd file it reads. Once per streak: it prints again only after claimable or unready rises above 0 or a worker opens, even one that opened and retired while no watch ran. The shepherd's doesn't repeat what a retired lead's watch already said. A paused herd prints none and keeps its streak. A lead reports it (see `loopherd --skill --section lead`); the shepherd tells the human, who pauses the herd or files and approves work. |
   | `<herd> unrecorded lock  LFS lock <id> on <path>, taken <time>, …` | A lead's watch, and the shepherd's for an unled herd: the LFS server lists a lock on the herd's repo as this git user's, but loopherd's lock ledger has no entry for it, so it may be yours from another herd or machine (D299). Once per lock. loopherd never unlocks it: tell the human, who asks whoever took it or unlocks it by id. `loopherd doctor` lists them too. |
   | `<member> interrupted` | A lead's watch, and the shepherd's for an unled herd (D275): the feed running the worker's `after_merge` died before noting it. Feed, which notes it, then read the note. |
   | `<member> stalled  paused 47m: 1 shell` | In its 60s round, a lead's watch for its workers, and the shepherd's for leads and members of unled herds: the member's last stop was paused (a lead's own running watch doesn't count) (with what it left in flight), nothing came from it since, and herdr has shown it idle for its herd's `stalled_after` (default 30m). Once per streak: a new stop, report, or herdr showing it busy ends the streak, and a later stall prints again. `status` shows it as `stalled <n>m`. Read its pane (`loopherd read <member>`); if the shell or task it waits on is hung, `loopherd tell` it to drop that and carry on (D152). |
   | `<member> waiting-lock <path> held by <holder> since <time>  ask the holder to unlock it, wait, or confirm a --force unlock` | In its 60s round, a lead's watch for its herd, and the shepherd's for an unled herd: a card was refused a lock before it started (`<member>` is the member it would start; it holds no slot and isn't claimable), or a member's `loopherd lock` was refused mid-work and it ended its turn waiting. `<holder>` is `<herd>/<member>` from this host's lock ledger, else the LFS server's owner name. Once per wait, sent as a `lock_wait` notification. The round polls the path, 30s after the wait starts then backing off to every 10 minutes; once it frees, a card is claimable again and a member is told to run `loopherd lock` again. A card's wait ends once the herd's `source` no longer lists it (D435). A waiting member never prints `stalled`. Tell the human (a lead reports it): they ask the holder, let it wait, or unlock it with `--force` themselves; never run `--force` yourself. Past the herd's `lock_wait_timeout` (default 24h) it prints once more as `<member> question  waited <n>h on a lock: …`, a question for the human; a card's is held while the herd is paused or its `source` fails, but not because the round ran out of time (D299, D316, D435, D492). |
   | `<member> blocked  permission: Bash rm …` | A dialog only the human answers: tell them, with the reason when the line has one (the tool and what it would run, redacted). loopherd never answers it. `view`'s detail shows the reason, or the pane's last lines when there is none. |
   | `<member> gone` | Its pane exited or closed, its tab or workspace closed with it inside, or it had no agent for two polls in a row after this watch saw it live. A `gone` recorded when a tab or workspace closed, and then retracted because the member's pane had moved out of it, prints nothing; `reports --all` shows it followed by `moved`. |
   | `<lead> no start after handoff` | Your watch only: the lead's last `handoff` has no `start` three minutes on (checked once a minute). Restart it (`loopherd docs handoffs`), unless its herd is paused. Once per handoff. Ending `(on <host>)`, the lead runs on that machine, whose shepherd acts on it. |
   | `<lead> no broker` | Your own watch only: an unretired lead on your herdr has had no broker running for two polls in a row (one is a start or `broker-restart` gap), so its `feed`, `status` and `report` fail and it can't even ask. Once per streak: it prints again only after its broker runs again. Run `loopherd broker-restart <lead>`, which starts one when none runs. |
   | `phone message <herd>/<seq> from <person>, sent <time>[, about <herd>]: <text>`, then `reply with: loopherd shepherd reply <herd>/<seq> "<text>"` | Your own watch only: an owner's message from the phone page (D409), or a cloud herd's web page (D501), printed once, by the first watch of the herd's shepherd to claim it. Up to 4 earlier entries of the thread print before it, under `earlier in this phone thread, for context:`: they are no new instructions. A reply of yours there ends its heading with `seen by <names>` once an owner had it on a cloud herd's page (D515). Act on the message as your core's Phone messages section allows, and answer it with that command. |
   | `<herd> drained` | Lead's watch only: your herd is paused and has no open (non-retired) worker. A member of an attended or `slot = false` template is no worker here, nor for `no workers open`, `out of work` or `all drained` (D116), but while a `slot = false` one may still work (as `all drained` says) it holds both drained lines off; an attended one only until its `gone` line prints (D140). Stop every background shell and Monitor you started (TaskStop each). Write your handoff and report `--kind handoff`, then report done, and stop without restarting: no `loopherd restart --self`, and don't re-arm. If your Stop hook then asks for a handoff, it has moved that one to `prev.md` (it predates your report): write it again and report `--kind handoff`, then end your turn, still without `restart --self`. After `loopherd resume`, the shepherd restarts you onto it. |
   | `all drained` | Every herd your watch reads is paused with no open worker, and no member it reads, a slot-less one included but not an attended one, may still work: none is working, blocked or unknown (now or on the poll before), died since the watch started without its `gone` line yet, or last stopped failed or with work in flight. A led herd's slot-less members count too, though your watch prints none of their lines: one that died since the watch started holds this off until it is retired, even after its lead's watch prints its `gone` (D362). A herd counts here only through an open lead or slot-holding member: an unpaused unled herd with neither (only slot-less members open, or none) doesn't hold this off, though it may still have claimable tasks, while its slot-less members' flight still does (D362). Write your own handoff (steps 2 and 3 of Your own handoff in `loopherd docs handoffs`), then tell the human to run `/clear` and paste step 4's `continue as the loopherd shepherd from <path>` line, with the path spelled out: a `go` alone resumes nothing here, since only a `shepherd handoff` line records the resume. Arm no `restart --self`. Then, if any herd your watch reads is on an authority (`loopherd herds` tags it `shared` or `followed from …`, or this machine runs `loopherd authority serve`), re-arm your watch before you end your turn: it stays up through the drain and wakes you on a message from the phone or web page, and it says `all drained` again only after a later drain (D519). If a watch from before the `/clear` still holds `watch.lock`, stop it by the PID the error names, then arm yours. With every herd private, don't re-arm: the next watch would say `all drained` at once. An open attended member's `merged` then prints no watch line while no watch runs, or for a led herd before a watch's second round (D140, D243): it arrives as its grill's close-out prompt when that grill's prompt sends one, and nothing announces it otherwise (a grill `loopherd init` wrote sends none), so check that grill's PR yourself. |
   | `shepherd context limit 65% is 650000 tokens, up from 130000, …` | Your own watch only, once per session: your percentage limit grew when loopherd learned your model's window. Tell the human, with the commands the line names to pin the old limit or keep the new one. |
   | `shepherd handoff 171k over 160k` | Your own watch only, once per session: your context is past your limit. Hand off (Your own handoff in `loopherd docs handoffs`). |

   For an unled herd, your watch runs its lead's round every 60s (D275),
   taking over what a retired lead of the herd already printed so it isn't
   said twice. A herd whose `loopherd lead` is still starting on your machine, whose lead's
   role is from another loopherd version, or whose retired lead's watch is
   still armed counts as led and gets no round (D396). You act
   on it as a lead would: after-merge steps then feed on `merged`, feed on
   `claimable`, triage or tell the human on `running low`, fix the cause or
   tell the human on `failing`, feed again on `interrupted`.

   A report's text runs on in indented lines. A turn you prompt into a member
   still `paused` finishes silently, since the stop reads paused again;
   check it with `loopherd reports --all`. A plain `loopherd reports` while
   a watch is armed consumes reports the watch would have printed, so look
   with `reports --all`. For a member that left no report, read its screen
   with `loopherd read <name>` (its last 40 lines; `--lines <n>` up to 1000).
4. **Verify** a finished member's output with a read-only reviewer
   subagent against the task's acceptance criteria (a groomer's `done` is
   relayed instead, see Triage). Ask for it by role:
   the `reviewer` agent type, else `loopherd-reviewer`, else a
   general-purpose subagent told to stay read-only. A first review uses
   the reviewer as defined; later rounds pass `model: sonnet` to the
   subagent, since they only recheck findings and a small diff. Give it
   no loopherd or mutating herdr commands, and a temp `XDG_STATE_HOME`
   and `LOOPHERD_CONFIG_DIR`. Tell it every wait it runs has a timeout,
   and it stops every background shell it started before it returns: a
   leftover shell holds your stops at `paused` and blocks your restart.
   Put everything it
   builds under one directory per PR, `<scratch>/pr<n>/`, where `<scratch>`
   is your session's own temp directory: its detached worktrees, its build
   target dirs and any copies (mutation runs), so one removal cleans up.
   When `df <scratch>` shows a `tmpfs`, which big builds fill for every
   program on the machine, its build target dirs go on disk instead, where
   the project's docs say or else in a git-ignored folder of your checkout,
   one per PR; remove that one whenever you remove `<scratch>/pr<n>/`.
   Have it write its findings to `<scratch>/pr<n>/review-<round>.md`,
   each with severity (blocking, minor or nit), failure scenario and
   file:line, and return only one line: `pass <head sha>: <m> minor, <k>
   nit` when nothing is blocking, else `fail <head sha>: <b> blocking, <m>
   minor, <k> nit`, plus the file's path. Its reply lands in your context
   and the file doesn't, so read the file only to forward findings, to
   triage before a round passes, to gather minors and nits, or to write a
   merge question. Gather minors and
   nits once, at the first of: the PR passes, you write its merge
   question, the human answers its round-limit question with merge as-is,
   or it merges; when the human merges while a review is still running,
   wait for that post-merge verification to finish, so its minors are
   gathered too. Gather from every round's review file, not only the last
   one, into one follow-up and one nit comment, each routed as below.
   First check for everything an earlier gathering can leave: a follow-up
   citing PR <n>, a question to the human listing its follow-up minors, a
   comment on the card (on PR <n> where the tracker has no comments)
   routing its minors into the member's next PR, and a nit comment
   on PR <n>; file only what's
   missing, since a restart before the handoff leaves no record of a
   gathering.
   Later rounds don't repeat
   earlier rounds' minors and nits, so a failed round's live only in its
   file. Your handoff records each PR whose minors and nits are gathered,
   so whoever picks it up doesn't refile them. Parallel reviews of one PR
   write `review-<round>-<axis>.md`.
   Members can't read your scratch dir, so forward only a failing round's
   blocking findings, in a PR comment holding those, then each downgraded or
   dropped finding with its reason, unnumbered: copy that text to
   `<scratch>/pr<n>/review-<round>-blocking.md`, run `gh pr comment <n>
   --body-file` on that file, then `loopherd tell` the member to read that
   comment. Keep the files until the PR merges or closes. For anything
   that deletes or closes,
   have it hunt for safety gaps and name the test covering each rule. Report
   as soon as it lands; the human often merges fast.

   A finding is blocking when it's inside the task's acceptance criteria,
   or a correctness or safety bug the PR introduces; give the reviewer this
   bar, so its `<b> blocking` counts only these. Every other finding,
   whatever its severity, is handled as a minor or, when trivial, a nit, or
   dropped on a ground below (a pre-existing bug the PR didn't introduce is a
   minor). Only blocking
   findings fail a round, and only they go back to the member while it
   fails, in the PR comment above. Minor findings from any round never
   hold the merge: they go to one follow-up task per PR (a lead with
   `new_tasks` off lists the follow-up minors in a question to the human
   instead), or, when the member has a next PR in the same card's stack,
   into that PR's scope, recorded in a comment on the card naming PR <n>
   (on PR <n> itself where the tracker has no comments). Nits go on the PR as a comment marked
   non-blocking and are not tasks; the PR doesn't wait on them.

   Triage each finding before it leaves the review file: sort it into
   blocking, follow-up, nit or drop against the bar above, before
   forwarding a failing round's blocking findings, before deciding a round
   passes, and at the gathering for any minors and nits not yet triaged.
   A drop is a finding that is wrong, a duplicate, already fixed on the head, or already covered by an open card, and its
   reason names that ground, plus the card if covered. Every re-sort and
   every drop carries a one-line reason. In rounds after the first, a raise
   must be an unfixed earlier finding the reviewer labelled blocking,
   whether you forwarded, downgraded or dropped it, or a new correctness or
   safety bug in the fix diff. A round whose blocking findings are all downgraded or
   dropped passes. There is no fix-now bucket: minors go to the follow-up as
   above. The blocking comment lists what goes back, then each downgraded or
   dropped finding with its reason, unnumbered. The one gathered nit comment
   lists each minor's follow-up key, or the PR it went into, each nit and
   each drop with its reason; there is no separate triage comment. The merge question reuses that
   triage: it lists only the follow-ups, nits and drops the gathering
   sorted, never a review file's own labels. Triage a passing round's
   minors and nits, and every earlier round's downgraded or dropped findings,
   before deciding it passes: a finding raised to blocking
   fails the round, so forward it numbered as a failing round's and start
   the next round, or past the round limit ask the round-limit question;
   gather only once nothing is raised. That raise never applies to a finding
   a `## Pushback` ruling froze. The human reverses a
   triage call by telling the shepherd.
   A finding ruled in a review file's `## Pushback` is never re-sorted or
   dropped on any ground: a rejected one is forwarded as blocking with its
   ruling, and one accepted on (b) stays a minor through the gathering and
   is never raised back as an unfixed earlier blocker. Only the human
   reverses a ruling, by telling the shepherd.

   When a round fails, number each blocking finding you forward
   `<round>.<k>` (`1.1`, `1.2`, …) in `review-<round>-blocking.md`, and the
   `loopherd tell` says, in these words: "Fix each finding in the blocking
   comment, or reply on the PR `won't fix <id>: <reason>`; a reason counts
   only if (a) the finding is wrong: the code doesn't fail as its scenario
   says, or (b) it isn't blocking: it's neither inside the acceptance
   criteria nor a correctness or safety bug the PR introduces. Cost is never
   a ground. Post one such line per finding you push back on, all in one PR
   comment, before your next `done`, and say in that `done` how many you
   fixed and how many you pushed back on." Save the member's comment as
   `<scratch>/pr<n>/pushback-<round>.md`. A `done` with an unchanged head
   still starts a round, with an empty fix diff.

   Each round after the first checks the previous round's forwarded
   blocking findings and the diff since that round's head, not the whole
   PR: hand the reviewer `review-<round - 1>.md`, any `pushback-<round - 1>.md`,
   and `review-<round - 1>-blocking.md`, which holds the ids the pushback
   names, and `git diff <its head sha>..<new head>`, and give it a
   narrower bar:
   is each previous forwarded blocking finding fixed, or its pushback
   accepted on ground (a) or (b), and does the fix diff introduce a new
   correctness or safety bug? Its `<b> blocking` counts only those. A
   previous blocking finding is one forwarded with a `<round>.<k>` id, not
   one the review file labels blocking: the reviewer skips each finding you
   downgraded or dropped. Raising one back is a re-sort whose reason says
   why the downgrade or drop was wrong, and never applies to a finding a `## Pushback` ruling froze. Its review file gets a
   `## Pushback` section ruling each pushback `accepted` or `rejected`, with a
   reason. Accepted on (a), the finding is dropped; accepted on (b), it
   becomes a minor in that round's file, gathered as above. Rejected, it
   stays blocking and goes back with the ruling; a second `won't fix` on the
   same id counts as unfixed. A finding sent back with its ruling keeps its
   original id, not a new `<round>.<k>`. A new
   minor or nit it notices is reported as non-blocking and handled as
   above; it never fails the round, so fixes don't open findings in
   settled code. `<round>` counts per PR across handoffs; the handoff's
   current review file carries it. Every answered round counts toward
   `review_rounds`, a pushback-only one included. After round 3, start no
   other round: ask the human whether to merge as-is, narrow the scope, or
   change approach, listing the open forwarded blocking findings and the last
   round's confirmed new ones (blocking after your triage), with each
   rejected pushback's reason and ruling beside its finding.
5. **After merge** (confirm with `gh pr view <n> --json state`): close out
   the task in the project's tracker, unblock dependents, then `loopherd
   feed <herd>`, which first runs the herd file's `after_merge` (read its
   note, and do by hand whatever the note says didn't run). Its `done` check retires and closes the member and refills
   the slot. If the human merged before verification finished, point the
   verifier at the merge commit in a detached worktree under the PR's
   directory, since reaping removes the member's. Last, on every merge,
   once the tracker, dependents, feed and any post-merge verification are
   done: gather the PR's minors and nits if not yet gathered (see Verify),
   stop (TaskStop) every background shell or Monitor still running for
   that PR's review, then `git worktree remove --force` each verify worktree
   under `<scratch>/pr<n>/`, then delete that directory. A shell left waiting
   on a file there never finishes and holds your stops open. Same for a PR
   closed unmerged, except that it gathers nothing, and a follow-up already
   gathered for it is closed with it: close its follow-up task, withdraw
   its follow-up question to the human, or `loopherd tell` the member to
   drop its minors from the next PR's scope.
6. **Triage** a herd running low on ready work (D60, D116). A lead's
   triage arrives as its `question`: relay it to the human. In an unled
   herd, act when `status` shows claimable at or below `low_at` (as
   `herds` prints it beside `max`) with unready above 0. If it has a
   `[template.groom]`, run `loopherd add <herd> groom` (nothing while
   `groom-<herd>` is open); on its `done`, relay its report to the human,
   then `loopherd retire --close groom-<herd>`. Without the template, run the herd's `backlog` and sort
   each task the same way.

   A groomer's report ends in a numbered batch, one command per line. The
   human approves it whole or all but some lines: run the command of each
   batch line the human approved, as written after its number, and no
   others. A triage without a batch:
   once the human approves, mark the ready tasks ready in the tracker,
   archive the stale ones the human confirms, and comment what's missing
   on each needs-spec task. Marking ready and archiving stay yours, on the
   human's word.
7. **Out of work.** A lead's `<herd> out of work` arrives as its
   `question`, and your own watch prints the line for an unled herd (D72):
   either way, tell the human the herd has nothing left and ask whether to
   pause it or file and approve work. Don't pause it yourself.
