# Commands

What each command does and its flags: `loopherd docs tour`. This holds
what the shepherd needs beyond that: what each checks, prints and
refuses.

- `loopherd doctor [<herd>]` checks the install, herdr, config and state,
  changing nothing: each loopherd hook in Claude's settings (a missing
  Stop, StopFailure, SessionStart or PreToolUse hook fails; a missing
  UserPromptSubmit hook fails while `[notify] pane_label` is on, else
  warns; a missing SubagentStart, SubagentStop or PermissionRequest hook warns), hooks calling a binary other than the `loopherd` on PATH
  (fails), running a binary other than PATH's (warns), herdr unreachable
  on its socket, silent for 5s, or older than 0.9.5 (fails). The loopherd
  herdr plugin missing, disabled, or at another version than loopherd
  warns only; a plugin pinned to a tag moves by the `herdr plugin install …
  --ref v<version>` doctor names, never by `herdr plugin update`. A newer
  loopherd release than the running one warns, naming `loopherd update, then
  any herdr plugin command it prints`; it gives up after 5s, says
  nothing when the lookup fails or a version can't be parsed, and is skipped
  on native Windows, with `LOOPHERD_DOCTOR_OFFLINE` set, with
  `doctor.release_check = false` in `config.toml`, when `config.toml` can't
  be read or parsed, or when the config or state dir can't be found. A
  `config.toml` or `[notify]` that doesn't load fails; unset lead
  defaults or limits warn, naming `loopherd setup`. A member's percentage
  context limit that grew when loopherd learned its model's window warns,
  naming the old and new limit and the command that pins it. An invalid herd file,
  or a herd `repo` missing or not a git repo, fails. An unparseable
  ledger, pause file or member's mailbox fails; an unretired member with
  no live agent warns, naming `revive` or `retire`, and members on
  another herdr socket are counted, not checked. `--trackers` also runs
  each herd's `source` and `backlog` from its repo (paused herds too, 30s
  each), failing on a nonzero exit or timeout; `--verbose` or `--json`
  shows each command's exit status and task count, never the tasks.
  A herd with migrations `loopherd herd upgrade` would offer, declined
  ones left out, gets one `info` line naming them, never a failure.
  Claude not logged in fails, as does a machine with no `.claude.json`
  (doctor doesn't ask `claude auth status` there, which would create one);
  a sandbox hiding Claude's credentials warns instead. A herd with a
  github.com repo whose account (or, naming none, any account) has no gh
  login fails; gh gets 20s. A herd checkout Claude doesn't trust, itself
  or through a trusted parent folder, warns, naming `claude` there once;
  on Windows, one trusted only under another spelling gets the exact key
  Claude must hold.
  `<herd>` limits the herd, repo, state, gh, trust and tracker checks to
  that herd.
  It prints only problems and info lines, each with its fix, then `doctor: <n> ok, <n>
  warnings, <n> failures`; `--verbose` lists every check, `--json` gives
  them as data, `--settings <file>` checks another settings file. Exits 0
  clean or warnings only, 1 on any failure, 2 when it couldn't run or
  `<herd>` is unknown (D63).
- `loopherd status` first lists each shepherd a herd file belongs to, with
  its herdr status, how many herds it covers and its pane: `not live` with
  no live session, `live elsewhere` when it runs outside this herdr,
  `unknown` when it can't be checked. `--json` has them under `shepherds`
  (D466). `loopherd view` adds `no watch` to a live one whose watch has been
  down for over 60 seconds. A lead's `status` leaves them out.
  Below them it lists members by herd with herdr's live status, except
  that a worker whose latest report since its start is `done`, and that has
  stopped, reads `in review` (D200), and a blocked member whose pane shows
  Claude's trust dialog reads `stopped at trust dialog` (D265);
  `--all` adds retired entries, each row's status reading `retired <time>`
  (a bare `retired` when the ledger has no time), and `--strays` lists live agents missing from the ledger. `--json` gives
  each member a `retired` field: its retirement time (`unknown` if the
  ledger has none), or null while it's open; check that field, not
  `status`, before calling a member open. `loopherd view` shows the same
  members as a live TUI, without task counts. Each herd whose queue has a
  `backlog` gets `<n> claimable, <m> unready` beside its name, even with no
  members: claimable counts the `source` tasks feed would take with no cap
  on slots (a task whose name an unreleased member holds counts as
  neither), and unready counts `backlog`'s lines. A failing command shows
  `claimable unknown (<error>)` (or `unready unknown`) and `status` still
  succeeds; a herd whose `repo` is a member's clone shows that for both, and
  neither command runs (D445). `--json` gives each herd `claimable` and `unready`, integers or
  null without a `backlog`, with `claimable_error` or `unready_error` beside
  a failed one (D60, D61). A member of an `attended = true` template, one
  the human sits in, reads `(attended)` and `--json` gives it `attended`:
  it holds no slot, and a watch wakes on its `gone` and its `done` (a
  grill's PR, D250) alone, and on its `merged` the lead's watch, or the
  shepherd's for an unled herd (D112).
  `--json` gives each member `subagents`, its running subagents oldest
  first, each with `id`, `type`, `description` (null until Claude writes
  it) and `started`; `view` shows each as a dim `↳ <type>  <description>
  <age>` row under its member. A gone member lists none (D133).
  `"session_mismatch": true`, left out otherwise, marks a member live in its
  pane on a session other than the ledger's, as after another session took
  over the ledger's; text shows `, session mismatch` after its status, and
  `loopherd doctor` on its host names both sessions and the fix. Such a
  member lists no subagents either, so its empty `subagents` means unknown,
  not that none is running (D392). A joined machine shows both too, also
  for a member it shows as `on <host>`, unless the member's host or the
  authority runs an older loopherd.
- `loopherd reports` prints unread reports, questions first, and marks them
  read; `loopherd reports --all` prints every report and stop and marks
  none read. Both take member names or `--herd <herd>`. `--all` also takes
  `--since <date, time (as printed too) or span such as 2h>` and `--tail <n>` (the last n
  entries after the other filters).
- `loopherd stats` shows how each herd's work flowed: per retired worker
  (a released and re-fed name gets a row per run), time to its first `done`, review rounds, merge wait and total, with
  medians per herd, again per template within it, and open workers apart. `in` is the tokens its Claude
  read (input + cache write + cache read) and `out` the tokens it wrote,
  over every session its `stop`s name plus their subagents; retiring
  records them in the mailbox as a `usage` entry, since Claude deletes
  transcripts after `cleanupPeriodDays`. `-` means none are left, its
  mailbox can't be read, or Claude's dir can't be found (`HOME` unset), and
  is left out of the medians. Each herd's `lead overhead` line is its lead's
  tokens within the window, subagents included (D92). The `outcome` column
  is how the run ended (D92): `merged` when feed retired it with its
  template's `merged` check passing, `closed` when feed retired it without
  that (a template with no `merged` check always gives `closed`, so its
  runs are left out of the medians), `released` after `loopherd release`,
  `retired` for `loopherd retire`, with or without `--close`, and `-` for a
  run retired before outcomes were recorded. The medians and maxima cover
  only `merged` runs; the summary counts the other outcomes apart, and each
  template's line does the same for its runs. `gates`, `re-gates` (a run
  with a new head or base), `gate time` and `lead wait` (from the first `done`
  the lead hasn't acted on to its next gate start, start of a subagent whose description names
  the PR, or merge) separate lead time from worker time, from each herd's
  recorded gate runs; `-` for a run started before its herd's first (D219). `--herd`,
  `--since <date or time>` (started on or after), `--until <date or time>`
  (started before; an `--until` at or before `--since` is refused; a date
  means midnight UTC, so `--until` excludes that day),
  `--json` (the per-model split, and `templates`); it marks nothing read.
  Runs without a template are summarized as `-`, `null` in JSON. A member of
  a `fold = true` template (D273) gets one row across its lives: each
  `released` life folds into its name's next, open or retired, with `lives`
  counting them, `total`, `rounds` and tokens summed over the lives, `waited`
  the gaps from one life's retirement to the next's start, and the last
  life's outcome; under `--since`/`--until` only the lives started in the
  window fold. Other rows print `-` for both (`lives` and `waited_secs`
  `null` in JSON).
  A run from an attended template (a grill) is shown as `<name> (attended)`
  and summarized on its own `template <name> (attended):` line, but left out
  of the herd's `summary:` line; JSON marks it `attended: true` (D273).
  To judge a template or prompt change, run it once per window, before and
  after, and compare the template's lines (D92).
- `loopherd retire <name>` marks a member finished in the ledger only;
  `--close` also closes its tab and removes its clone if it's clean and each
  of its refs is merged or held by the main checkout or origin (for a member
  from before clones, its worktree and branch if they're clean and merged),
  with Claude's trust in that clone. Feed's `done` check does this for you. Retire
  refuses an entry not yet retired that herdr shows `working` or
  `blocked`, whatever it reported, or shows idle (or done, or unknown)
  with no `done`, `question` or `handoff` report since its last start, so a
  retire meant for an earlier run of the name can't kill a fresh one. The
  error says which; `--force` retires it anyway. A report before a revive
  still counts, and so does a `done` or `question` before a handoff's
  restart, but not the handoff it answered (D397). A member herdr doesn't list retires without a report, and
  an already-retired entry takes `--close` as before. It also refuses, naming
  `--force`, when herdr doesn't answer within 5s, answers with an error or
  a reply loopherd can't parse, or runs another session than the member's
  (even while this session's herdr is down); otherwise no herdr server at
  all lets it through. A live lead rarely reports
  `done` and is often working, so retiring one usually takes `--force`.
- **Re-feed a retired task** (its member was retired before it finished,
  e.g. a tab closed by accident or a rescoped card) with `loopherd release
  <name>`, then `loopherd feed <herd>`. Feed skips every name in the
  ledger until it's released, so a merged task isn't spawned again while
  its card is still open. Release refuses a member not retired, a lead, or
  one whose tab may be open (`loopherd retire --close <name>` first, with
  `--force` if herdr shows it working, blocked, or idle with no report
  since its start). It
  removes the member's clone (or worktree and local branch), any leftover at
  the path the new member spawns into, and its branch on origin, so the new member
  starts afresh; when they hold changes not all in the base (pushed or not,
  a squash merge counts as in) it
  refuses until you pass `--keep-branch` (the new member continues from
  them, fast-forwarded to origin's branch when that is ahead) or `--drop-branch` (deleted; the lines printed name each head sha).
  It never removes uncommitted changes, a locked worktree, the main
  checkout, a clone or worktree loopherd didn't make, or a live member's;
  it refuses and names them, and refuses while a feed, add or release
  runs (retry once it ends). It won't delete an origin branch that an open
  PR is on, naming the PR, unless you pass `--drop-branch`, which closes
  the PR. It deletes the origin branch after the local ones, and marks
  the name released only once origin's branch is gone, so feed skips the
  name until then. If origin kept it because
  someone pushed to it meanwhile, check who before anything else: rerun
  with `--keep-branch`, never `--drop-branch`, unless those commits should
  go. Any other failed delete leaves the rest done, and rerunning the
  same release command once the cause is fixed deletes it and releases;
  while origin can't be asked, that rerun refuses. The delete runs the repo's pre-push hooks,
  within `LOOPHERD_GIT_TIMEOUT`; when one refuses, release prints its
  output. `--keep-branch` never contacts origin. A lead
  may run it on its own herd's members, without `--drop-branch`; it's
  part of feeding. `status --all` marks the entry
  `(released)`, its mailbox gets a `released` note, and its lead's watch
  announces it claimable again.
- `loopherd prompt <name>` sends a member its stored prompt, e.g. after a
  spawn exited 3 on a dialog. Like `tell`, it refuses and sends nothing
  while the member's pane shows a subagent's view.
- `loopherd restart <name>` gives a member that handed off a fresh session
  (`loopherd docs handoffs`); `loopherd restart --self`, from a lead's own pane,
  schedules that for itself once its turn ends.
- `loopherd lead <herd>` starts the herd's lead from its herd file's
  `[lead]` table, in the Claude Code sandbox (`loopherd --skill --section lead`). With
  `[lead] sandbox = "require"` (the default) a lead whose sandbox can't
  start isn't started, and `lead`, `restart` and `revive` say why
  (`loopherd doctor` checks it: bubblewrap and socat on Linux and WSL2);
  `"prefer"` starts it guarded by its hook alone, which catches only
  plainly written commands, so its herd files, config and switches are
  protected against plain forms only. It starts with a warning, a note
  in its mailbox, and `(lead, unsandboxed)` in `loopherd view`. `restart`
  refuses, under `require`, a lead started without its sandbox (before it
  existed, or on `prefer`): quit its Claude and run `loopherd revive
  --name <lead>` to resume it sandboxed. A lead started before leads got
  their own clone still runs in a linked worktree, where its sandbox's
  read-only `.git/config.lock` is the main checkout's and blocks git
  config writes there; doctor warns of it and names the move to a clone.
  Native Windows has no sandbox,
  so a lead there needs `prefer` and runs flagged `unsandboxed`, its
  settings denying the PowerShell tool its hook can't read; `install =
  true` is refused there. The human's own
  `~/.claude/settings.json` can loosen every lead's sandbox
  (`excludedCommands`, `allowWrite` and the like), and the permissions in
  a lead worktree's `.claude` settings can widen its file tools: `lead`,
  `revive` and `restart` refuse such a lead under `require`, naming each
  file and key, and start it with them as warnings under `prefer`, except
  a `merge_guard = "credentials"` lead, refused under both (`merge_guard =
  "hook"` is the other way); doctor reports them too. Only the human
  edits `~/.claude/settings.json`, and a repo's `.claude` settings change
  through a reviewed PR; ask the human. A lead's Claude args, from
  `[lead].args`, else the herd's `args`, then the command line, may be
  only `--model`, `--effort`, `--verbose` and `--permission-mode` with
  `default`, `manual`, `auto` or `plan` (each also as `--flag=value`);
  any other is treated as a loosening is (`--settings`, `--mcp-config` and
  `--strict-mcp-config`, loopherd's own launch flags, are refused under
  both `require` and `prefer`), and `lead --dry-run` checks
  them too. To keep an arg the workers need from the lead, give it its
  own `[lead].args` rather than editing the herd's `args`. A lead has no MCP tools
  unless its herd's `[lead] mcp_servers` names servers from the human's
  user scope (`loopherd herds` shows them); a lead that needs one
  asks the human to add it. A lead has no Unix sockets (Seatbelt blocks
  them on macOS; on Linux and WSL2, Claude Code's seccomp filter, where
  present) unless its herd's
  `[lead] unix_sockets = "all"` (`loopherd herds` shows it), which reopens
  herdr, the ssh agent and WSL2 interop to it; `lead`, `revive` and doctor
  warn of it, and only the human sets it. Where, on Linux or WSL2, Claude
  Code's seccomp filter can't block them (doctor says so, naming `npm install -g
  @anthropic-ai/sandbox-runtime`), `require` refuses the lead and
  `prefer` starts it as `(lead, sockets open)`; `restart` applies the
  same rule.
  Under `unix_sockets = "all"` the socket check is skipped: the lead isn't
  refused or flagged for open sockets, though `require` still refuses
  it when the sandbox can't start at all. On macOS a lead's `gh` fails with
  `x509: OSStatus -26276` unless its herd's
  `[lead] weaker_network_isolation = true` (D488; `loopherd herds` shows it), which could let data out through
  macOS's certificate service; `lead`, `revive` and doctor warn of it, doctor
  on macOS names the failure without it, and only the human sets it. What
  still gets past the sandbox:
  workers run unsandboxed unless the herd's `[worker] sandbox` turns
  theirs on, so a lead can have one act for it (a `credentials` lead
  starts only with `[worker] sandbox = "require"`, and its workers are
  refused for loosened settings or args under either mode), and most of
  the state dir stays writable to it. Set `prefer` only
  when the human says so; doctor names those herds and leads.
- **Change a herd file's values** with `loopherd herd set <herd> <key>
  <value>`, `loopherd herd get <herd> <key>` and `loopherd herd unset <herd>
  <key>`, not by hand-editing TOML. Keys are dotted (`queue.max`,
  `lead.merge`, `template.card.args`), and `loopherd herd set --help` lists
  them all; the value is TOML, so quote strings (`'"x"'`). It keeps the file's comments and layout, creates missing
  tables, and refuses, changing nothing, any edit `loopherd herds` would
  call invalid. `herd unset <herd> lead.<switch>` hands the switch back to
  `[lead_defaults]`, not to off. Turn a lead's switches on only when the
  human says so.
- **Bring a herd up to what newer init writes** with `loopherd herd upgrade
  [<herd>]`, run by the human on a terminal: it offers each missing change
  with a diff and `Apply? [Y/n]`, and a no lands in the herd file's
  `declined`. What it can't place it saves to `upgrades/<herd>.md` in the
  state dir, ending with a prompt the human may paste to you: start an agent
  on that file, which opens with its instructions. Repo docs go in a PR; the
  human sees a diff and says yes before any herd file or prompt changes.
  Without a terminal it changes nothing and lists each herd's
  pending ids. `loopherd init` re-run in the herd's repo asks the herd's
  settings again, Enter keeping each, then makes the same offers.
- **Remove a finished herd** with `loopherd herd remove <herd>` once the
  human says so: it deletes the herd file, its pause, its `[lead]`
  `prompt_file` (when that lies in the herds dir and no other herd file
  names it), and every run of the herd in the ledger, archived ones
  included, with each member's mailbox and handoffs, and its recorded gate
  runs, so the herd leaves
  `herds`, `status --all` and `stats`. A name that still holds another
  herd's run keeps that run as its entry, and its mailbox and handoffs. It refuses while any
  member, lead included, isn't retired, ran on another herdr session, or
  may still be open (its agent or pane shows, even busy or moved), and
  while herdr can't be reached; `loopherd retire --close <name>` each
  first (`--force` for one herdr shows working, blocked, or idle with no
  report since its start),
  which also cleans up tabs, worktrees and branches that `herd remove`
  never touches. `--dry-run` lists what would go;
  `--keep-history` keeps the ledger entries, mailboxes and gate runs for
  `stats`.
- **Rename a finished herd** with `loopherd herd rename <old> <new>` once
  the human says so. Drain it and `loopherd retire --close` every member
  first, lead last, once it has written its handoff: it refuses, changing
  nothing, as `herd remove` does, and also when `<new>` has a herd file, a
  run in the ledger or files left from an earlier herd. It moves the herd
  file, the prompt files in the herds dir named `<old>-…` that no other herd
  file names, the pause, the gate runs, every run in the ledger, and the
  lead's mailbox and handoffs. Workers keep their names. If it is
  interrupted, run it again to finish. Then do the steps
  it prints under `left to you:`: relabel the tasks on the tracker, change
  each line that still names `<old>`, and run any `retire --close
  lead-<new>` before `loopherd lead <new>`, since after that the old lead's
  worktree has to be removed by hand. When the old lead left a handoff,
  `loopherd restart lead-<new> --force` after `loopherd lead <new>` starts
  the new one on it.
- **Lead defaults** are `[lead_defaults]` in
  `$LOOPHERD_CONFIG_DIR/config.toml`: each lead's switches wherever its herd
  file's `[lead]` doesn't set one. `loopherd setup`, which
  `scripts/install` runs, asks for them on a terminal while they're unset;
  `loopherd setup --lead-defaults` asks again and `--lead-defaults
  merge,install` (or `none`) sets them without asking, as do the same
  flags on `scripts/install`.
  `loopherd lead-defaults` prints them. `review_rounds`, how many review
  rounds a lead runs on a PR before asking the human (a positive integer,
  default 3), resolves the same way: `lead.review_rounds` in the herd
  file, else `loopherd config set lead_defaults.review_rounds <n>`.
  `regate_rounds`, how many times `land` gates a PR again when its base
  moved while its gate ran (a whole number, default 2; `0` skips the
  check), resolves so too, as `lead.regate_rounds` or
  `lead_defaults.regate_rounds`.
  `loopherd herds` shows each lead's values and their sources. Change them only
  when the human says so.
- **When the human asks to pause or resume a herd**, run `loopherd pause
  <herd> [--reason <text>]` or `loopherd resume <herd>` (`--all` for every
  herd), not a prose prompt to its lead. A paused herd's `feed` retires
  finished members and spawns none; in-flight workers carry on, so it
  drains by itself. `resume` prints the next step. For a lead whose watch
  isn't running it prints one: `loopherd restart lead-<herd>` onto its
  handoff when one is waiting (`loopherd revive --name lead-<herd>` first
  if its Claude is gone; revive won't prompt it), else `loopherd tell` it
  to re-arm (or `loopherd revive --name lead-<herd>` if its Claude is gone,
  which prompts it to re-arm). If it can't read the lead's mailbox it
  prints both with a warning (D235). Neither prompts anyone.
  A watch that exited `drained` stays down, unless you re-armed yours for a
  shared herd (D519): after `loopherd resume`, re-arm
  yours by hand if none runs, and run `loopherd restart lead-<herd>` for a lead that
  handed off on `<herd> drained`, which starts it fresh on its handoff and
  re-arms its watch (D188). A revive between the drain and the resume
  (the startup revive with `revive_on_startup` on included) resumes the
  lead if its Claude is gone
  but doesn't prompt it, since its handoff is waiting: its line reads
  `lead-<herd> handed off, so not prompted: loopherd restart lead-<herd>
  once its herd resumes`. A fault on its watch lock leads that line and
  revive exits 1: clear the lock before the restart (`loopherd docs
  revive`). If its Claude is gone, `loopherd revive --name
  lead-<herd>` first; then, after `loopherd resume`, the plain restart
  works (D235). A lead a revive did prompt (its handoff wasn't waiting
  then, or an older loopherd revived it) works on its old context; if
  restart refuses it as not handed off since its start, read
  `loopherd reports --all lead-<herd>` before reading that as "no
  handoff". Force only a lead that shows no work since the revive:
  `resume` said its watch isn't running; and, checked right before
  forcing, at least one stop follows the revive's `start` in its reports,
  each a bare `finished` (not `error …; finished`), with no report of its
  own; `loopherd reports --all --herd <herd> --since '<that start's
  time, as printed>'` shows no worker `start` (`--since` keeps the whole
  printed minute, so count a `start` printed in that minute); its pane
  (`loopherd read lead-<herd> --lines 1000`, the most `read` shows) holds
  the revive's prompt, `You were revived after a restart`, and no merge or
  `tell` after its first occurrence, and a read without that text fails the check; `loopherd
  status` shows it idle or done; and its drain handoff and handoff file are there. Then the human
  runs `loopherd restart lead-<herd> --force` (`loopherd docs revive` holds the
  same conditions). A revived lead that fails any of these is working on its
  old context: leave it, or `loopherd tell` it to re-arm if its watch is
  down. So is a lead that stopped on `drained` with no handoff.
- **After a merge that changes the broker**, nothing: once it is
  installed, each lead's broker moves onto the new `loopherd` on its PATH
  by itself, between requests (D124).
  `loopherd broker-restart <lead>` is for when that fails: a note in the
  lead's mailbox saying its broker couldn't move, a lead's
  `<lead>'s broker predates this loopherd` error, its `can't read` reply
  error, or `loopherd doctor`'s warning that a broker doesn't run the
  loopherd on PATH (which `scripts/install` and `loopherd update` show). Run it from your own
  shell, never a lead's or an `after_merge`, as a background task: it can
  wait out a feed. It asks the broker to stop once its request in flight
  is answered, then starts one on the installed binary, which serves what
  is still queued; with none running it starts one. A broker still busy
  after 4 hours is left running and the command fails naming its pid.
  While it drains, every lane stops taking requests, so the lead's `tell`,
  `read` and `status` wait on the feed in flight, and one that waits past
  its own bound (2 minutes for `tell`) is withdrawn and must be asked again.
- **After a herdr restart** run `loopherd revive` (`--dry-run` first). It
  resumes non-retired members by session ID, and prompts each lead whose
  watch isn't running to re-arm it, unless its handoff is waiting (`loopherd
  docs revive`): then its line reads `<lead> handed off, so not prompted:
  loopherd restart <lead> once its herd resumes`, and that restart is the
  next step. A fault on the lead's watch lock (a stale watch it can't end,
  or a holder that isn't a watch) comes first in that line and exits 1:
  clear the lock, then restart. It never prompts workers; one whose handoff is waiting gets
  the same line without `once its herd resumes`. It never moves a handoff. It skips a
  lead whose pane shows a subagent's view and exits 1 (`--dry-run` says
  so too): switch that pane back to the main conversation, then run
  `loopherd revive --name <lead>`. Two revives never overlap: one waits
  for the other, then finds its members alive. It touches only members
  recorded on the herdr server it reaches, printing `skipped <name>:
  recorded on <socket>` for the rest and still exiting 0, so a revive in
  the dev session never starts the live session's members, and the other
  way round; run it in the member's own session. A member with no
  recorded socket is revived and takes that server's only where its
  workspace's label matches the recorded one. Otherwise it is skipped, and
  once the human confirms that workspace is the member's, `loopherd revive
  --name <member> --same-workspace` resumes it there. When herdr can't name
  its socket, only members whose label matches are revived, and no socket is
  filled in (D68, D303).
  On a joined machine it refuses a lead whose herd now sets `merge_guard =
  "credentials"`, as `lead` does there (`refused <lead>: …`, exit 1).
  It also skips an attended member the human closed (D140). An attended
  member whose shell the human exited without the plugin's hook is
  skipped only when the watch reading that member found its pane already
  gone at the poll that confirms its Claude gone, about 2-4s after Claude
  exits. That watch is its lead's for a led herd's worker, else the
  shepherd's. It must have seen the member live before Claude exited,
  with herdr readable on every poll since, and still be running at that
  poll. A later shell exit, or one no such watch saw, is revived. Bring a skipped one back with `loopherd revive
  --name <member>`.
- **herdr plugin.** `herdr plugin install <owner>/loopherd/herdr-plugin`
  (loopherd's README names the repo; `herdr-plugin-windows` on Windows)
  adds plugin `loopherd`,
  whose `status` action runs `loopherd status`; its output and errors go
  only to `herdr plugin log list --plugin loopherd`. Its `view` action
  (`loopherd.view`) opens `loopherd view` in a popup that `q` or Escape
  closes. `scripts/install` offers, default no, to bind it to `prefix+m`
  and `view-beside-shepherd` to `prefix+shift+m` (`--with-herdr-keys`
  asks nothing), skipping keys already held; `loopherd install-herdr-keys
  --remove` takes them out (D129). Its `view-beside-shepherd` action splits the view beside the
  shepherd's pane recorded at its last handoff, leaving focus where it
  was, else beside the focused pane with a note saying why (D87, D94).
  `view.layout` in config.toml sets the side for it and for the view's
  `s`: `side-by-side`, the default, puts the shepherd left and the view
  right; `stacked` puts the view above the shepherd (D138). `v` in the
  view moves the shepherd's pane, when it shares the view's tab, to the
  other layout without restarting either, and saves it as `view.layout`
  (D139).
  Never edit the human's herdr config yourself; only the human's install does.

  The plugin's event hooks run `loopherd herdr-event-hook`, recording a
  member going `blocked` or `gone` in its mailbox for the next watch, and
  following a member's pane moved to another tab or workspace in the
  ledger. On Linux and macOS the plugin needs the `loopherd` on PATH or
  in `~/.local/bin`; on Windows it needs `loopherd` on herdr's server's
  PATH, with no fallback (D281, D286). After install.ps1 adds it, restart
  herdr's server, not just its client, from a terminal opened after the
  install; a new shell finding `loopherd` says nothing about the server.
  It never installs loopherd or its hooks; installing stays as above. It
  needs herdr 0.7.5+.
  Its startup hook runs `loopherd revive --startup` each time herdr
  restores a session or a new server takes over. It touches only
  members recorded on the socket herdr gives the hook
  (`HERDR_SOCKET_PATH`, never one recorded without a socket), so a dev
  server's startup never touches the live session's members, and the
  other way round. It always starts a broker for each alive lead there
  that has none. Only with `[herdr_plugin] revive_on_startup = true`
  does it also resume members and prompt leads; `loopherd setup` asks
  the human for it, and `loopherd config set
  herdr_plugin.revive_on_startup` sets it (only when the human says so).
  Off, it resumes, prompts and notes nothing. herdr shows you nothing of the hook's run, so it
  copies each lead's line, unless that lead's watch is running inside its
  sandbox (`loopherd docs revive`), into the
  lead's mailbox as a `note` starting `herdr's startup revive:`; your
  next watch surfaces them. herdr starts a restored pane only once a
  client attaches, so after a headless restart a lead's note can read
  `re-arm failed: herdr hasn't started pane <pane> … it does once a
  client attaches`: nothing retries it, so once a client is attached run
  `loopherd revive --name <lead>`. A second revive waits for a running one,
  saying so on stderr, and gives up after 10 minutes and says so; run it
  again then. A live handoff runs it too, where nothing was lost: it
  tells one from a restart by the panes' shells outliving the server, and
  then prompts no alive lead and leaves it no note, unless it runs outside
  its sandbox. Where it can't tell
  it treats it as a restart, and notes a `herdr's startup revive:
  warning:` line saying why; a lead between watches then gets the re-arm
  prompt unless its handoff is waiting.
  Plugins are global to the user, so never link or install one from a test
  or a dev session.
- **Allow rules.** `scripts/install` offers, default no, to allow the
  shepherd's routine loopherd commands in Claude's user settings
  (`--with-allows` asks nothing); `loopherd install-allows --remove` takes
  out only the rules it added (D274). A project's own commands are the
  human's to allow.
