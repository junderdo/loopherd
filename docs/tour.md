# A tour of loopherd's commands

`loopherd --help` and `loopherd <command> --help` give every flag. The
[README](../README.md) has the pitch and a first herd; [setup.md](setup.md)
walks a repo's setup.

## Set up

| Command | What it does |
|---|---|
| `start` | Walk a first run, one step per run: doctor's checks, then the first setup step not done for the repo (init, Claude's trust, the herd file, the shepherd, its lead, a ready task, feed); it asks before running a step on a terminal, and only prints it without one. |
| `setup` | Ask or set `config.toml`'s machine-wide settings (`--lead-defaults`, `--context`, `--revive-on-startup`, `--again`). |
| `init` | Write a herd for the current repo (`--with groom\|wayfinding\|grill-batch` adds an optional template without asking); `--diff` shows what it would write now. |
| `herds` | List herd files, each herd's shepherd and whether it is live, and their templates; exits 1 if any is invalid. On a joined machine it tags each herd `private`, `shared` or `followed from <device>`. |
| `herd get\|set\|unset <herd> <key>` | Read or edit one value in a herd file, keeping its comments (`queue.max`, `lead.merge`); `herd set --help` lists every key. |
| `herd upgrade [<herd>]` | Offer the herd, or every herd, each change newer `init` writes that it lacks, with a diff and `Apply? [Y/n]`; a no is kept in the herd file's `declined`. A change it can't place is shown and saved to `upgrades/<herd>.md` in the state dir, and the run ends with a prompt to paste to the shepherd, which has an agent place what is listed there. Without a terminal it changes nothing and lists each herd's pending ids. |
| `herd remove <herd>` | Delete a finished herd's file, the prompt files it alone names in the herds dir, and every run of it in the ledger; a name holding another herd's run keeps that run and its files. |
| `herd rename <old> <new>` | Rename a finished herd: its file and the prompt files named for it, its runs in the ledger, its pause and gate runs, and its lead's mailbox and handoffs, so `lead <new>` continues them. Refuses while a member isn't retired, and prints the steps left to you, such as relabeling its tasks. |
| `herd share <herd>` | Publish one of this machine's herds to the authority it joined, or on the `serve` it runs, leaving the others private: say what goes up, ask, and return once it is all there (`--yes` to skip the question, `--dry-run` to print the events). |
| `shepherd claim` | Run at a shepherd session's start, in its pane: resolve which shepherd the session is, check no live shepherd holds that name, and name the pane; exits 3 when it can't tell (asks for `--name <name>`), 4 when a live one holds it (offers `--split <herd>… [--name <name>]`), 5 when herdr gave the name to another agent meanwhile (prints how to undo a split), 6 when herdr can't be read, claiming nothing (D336, D351, D456). |
| `shepherd reply <herd>/<seq> "<text>"` | Answer a message from the phone page, or a cloud herd's web page, on that page (`--text-file <file>` for text with quotes or backticks), from the herd's host or a joined machine of its keeper; refused from a lead or a member, and for a message no watch has claimed (D409). |
| `lead-defaults` | Show `config.toml`'s lead switches, on or off, for herds whose `[lead]` doesn't set them; `--set` writes them. |
| `config get\|set\|unset <key>` | Read or edit `context_window`, `context_windows.<model>`, `default_context_limit`, `shepherd.context_limit`, `shepherd.self_restart`, `shepherd.self_restart_quiet`, `herdr_plugin.revive_on_startup`, `doctor.release_check`, `lead_defaults.review_rounds`, `lead_defaults.regate_rounds`, `view.theme` (`phosphor`, the default, `purple-orange`, `catppuccin` or `herdr`) or `view.layout`. `doctor.release_check = false` stops doctor asking GitHub for the latest release. Token counts take `250k` or `1.5M`; the two limits also a percentage of the window (`65%`). |
| `merge-guard <herd>` | Set up the split credentials of a herd whose lead has `merge_guard = "credentials"`: its deploy key and the rulesets, then how to make its token. |
| `install-hook` | Add loopherd's Claude hooks and skill, with these docs as its `references/` (`--remove` takes them out). |
| `docs [<topic>]` | Print one of these docs (`getting-started`, `tour`, `setup`, `install`, `glossary`, `herd-file`, `runbook`, `authority`) or a topic the skill's shepherd and lead cores send their reader to; with no topic, list them all. |
| `install-allows` | Allow the shepherd's routine loopherd commands in Claude's user settings, recording the rules it adds (`--remove`, `--update`, `--settings`). |
| `install-herdr-keys` | Bind `prefix+m` and `prefix+shift+m` to the herdr plugin's views (`--remove` takes them out). |
| `doctor [<herd>]` | Check this machine's loopherd setup and print the warnings and failures, plus an info line per herd with new features from `herd upgrade` (`--verbose`, `--json`, `--trackers`, `--settings`, `--skills-dir`). Its `release` check warns when a newer loopherd release is out, naming `loopherd update, then any herdr plugin command it prints`; it gives up after 5s, says nothing when the lookup fails or a version can't be parsed, and is skipped on native Windows, with `LOOPHERD_DOCTOR_OFFLINE` set, with `doctor.release_check = false` in `config.toml`, when `config.toml` can't be read or parsed, or when the config or state dir can't be found. |
| `update` | Update loopherd the way it was installed, then run its `herd upgrade`, skipped for a `--version` older than v0.2.1, the first release with it (`--check` to only look and count herds' new features, `--version vX.Y.Z` for a release install). |
| `authority serve` | Serve the herds this machine shares (`herd share`), and those paired machines publish, to paired machines on the addresses `[authority] listen` names (`--listen`). |
| `authority pair` | Print a one-time pairing code and the `join … --pin …` command another machine runs, plus a QR for a phone (`--person` for someone else's device, `--url` for the address it reaches). |
| `authority join <url>` | Pair this machine with the authority at `<url>`; `--pin` pins `pair`'s certificate fingerprint, `--device` names this machine, `--follow <herd>` (repeatable) picks the herds to follow, and `--host` also prints how to share its herds, which stay private until `herd share`. |
| `authority follow <herd>` / `authority unfollow <herd>` | Follow a herd another machine publishes, or leave it out of every listing and run nothing of it here; kept in `config.toml`'s `follow`. |
| `authority devices` / `authority revoke <device>` | List the paired devices, and unpair one at once. |
| `authority people` / `authority people set <name>` | List the people devices belong to, or on a host on a remote authority that authority's people with their IDs; change one's role or GitHub login (`--role owner\|operator`, `--github`). |
| `authority remove-person <name>` | Revoke every device of a person's and mark them removed; refuses the last owner or a herd's keeper. |

A herd can span machines: one runs `serve` and the others `join` it. A joined
machine's own herds stay private until `herd share`. See
[Hosting a herd's authority](authority.md).

## Run

| Command | What it does |
|---|---|
| `lead <herd>` | Start the herd's lead, `lead-<herd>`, in a detached worktree; on a joined machine, its own lead `lead-<herd>-<host>`, which feeds and lands only this machine's members. |
| `feed <herd>` | Retire members whose `done` check passes, then fill free slots from the queue's source (`--dry-run`). |
| `add <herd> <template> <params…>` | Spawn one member from a template (`--dry-run`; `--no-focus` for an attended one; `--host <label>` to start it on another machine of the herd). |
| `spawn --name <name>` | Spawn a member without a herd file (`--repo`, `--worktree`, `--prompt`). |
| `tell <name> "<text>"` | Message a live member, then confirm it went working (`--text-file`). |
| `pause <herd>` / `resume <herd>` | Stop `feed` spawning for a herd (`--reason`, `--all`), and lift it. With herds of its own, a joined machine's `--all` leaves the followed ones alone and names them. |
| `host` | On a joined machine, publish the herds it shares and run other machines' requests to them, and send the writes and pane states of its members of followed herds to the authority. Runs until stopped. |
| `gate <sha>` | From a lead, run the herd file's `[lead] gate` commands on a pushed commit, in its broker outside the sandbox (`--base`). |
| `land <pr> <sha>` | From a lead, wait for the PR's checks on that head, gate it, then merge it when `[lead] merge` is on, else ask the human; a failure wakes the lead with a `land` report. |
| `lock <path>` | From a member's pane, take one more Git LFS lock, failing at once with its holder when it is held elsewhere. |
| `report "<text>"` | From a member's pane, leave a report for whoever watches it (`--kind done\|question\|note`). |
| `handoff` | From a member's or shepherd's pane, write its handoff from stdin to `handoffs/<name>/handoff.md` in the state dir. |
| `focus-shepherd` | From an attended member's pane, focus the live shepherd only while the human is still in that pane (`--if-on <pane>`, default `$HERDR_PANE_ID`); otherwise change nothing. Exits 0, printing what it did, unless it has no pane to check or can't open loopherd's state (D402). |

## Watch

| Command | What it does |
|---|---|
| `watch [<herd>…]` | Block until a member needs you, print what happened, exit (`--timeout`). |
| `reports` | Print unread reports, questions first, and mark them read (`--herd`, `--all`). |
| `status` | The shepherds, then members by herd, with herdr's live status, a member stopped on an unanswered question reading `blocked, question waiting <age>` (`--all`, `--strays`, `--json`). |
| `read <member>` | A member's last lines of output, unwrapped (`--lines`, 40 by default, up to 1000). |
| `view` | The same as a live TUI, with `no watch` on a shepherd that has been live without a watch for over 60 seconds, each member's running subagents, a blocked member's reason (the permission it waits on, else its pane's last lines) in its detail, or for one stopped on a question the question, whom it waits for and its age (`J`/`K` or PgDn/PgUp scroll a detail that doesn't fit), and its gate queued or running in the lead's broker, the lead's row summing its gate lane and the herd's title reading `waiting on gates` while every member waits on them; Enter focuses the selected member's or shepherd's pane, `s` focuses the shepherd (the selected one, or the selected member's herd's) or starts one beside the view (left of it, or below with `view.layout = "stacked"`), `v` switches the two between side by side and stacked, saving it as `view.layout`, `t` switches the theme, saving it as `view.theme` in `config.toml` (`herdr` paints the view in the theme herdr's own config names, read when the view starts and when `t` lands on it), `x` shows or hides strays, and `a` shows or hides retired entries. |
| `pr [url]` | The herdr plugin's PR link handler: the member that owns the PR in a popup, else the browser. |
| `stats` | How each herd's work flowed: time to done, review rounds, time waiting on merge, and each run's outcome (`merged`, `closed`, `released`, `retired`), with medians over merged runs per herd and per template (`--herd`, `--since`, `--until`, `--json`). Lead time apart from worker time: `gates` (the lead's gate runs of its head), `re-gates` (runs with a new head or base), `gate time`, and `lead wait` (from each `done` to the lead's next gate start, review subagent naming its PR, or merge), with their medians and maxima; `-` for a run started before its herd recorded a gate (D219). A `fold = true` template's member gets one row across its released lives, with `lives` and `waited` (the gaps between them) (D273). |

On a joined machine `watch`, `reports`, `status` and `view` cover its private,
shared and followed herds together, the followed ones read-only in `view`
([which command covers what](authority.md#your-own-herds-stay-private)).

`watch` can also notify you outside your pane on a question or a blocked
member: set `[notify] enabled = true` in `config.toml`. The skill has the
options: `loopherd docs notifying`. A watch also says `<member> stalled` when a member has sat idle
after a paused stop for its herd's `stalled_after` (30 minutes by default).

## Recover

| Command | What it does |
|---|---|
| `revive` | Resume members after a herdr restart or a closed tab, by Claude session (`--dry-run`, `--name`, `--startup` for the herdr plugin's startup hook). |
| `restart <name>` | Give a member that wrote its handoff a fresh session in the same pane; after a timed-out restart left the pane cleared, `--resume-prompt-only` sends the handoff prompt alone. |
| `prompt <name>` | Send a member's stored prompt again, e.g. after a trust dialog blocked its spawn. |
| `retire <name>` | Mark a member finished; `--close` also closes its tab and removes its merged worktree. |
| `release <name>` | Let `feed` spawn a retired member's name again, for a task it left unfinished (`--keep-branch`, `--drop-branch`). |
| `broker-restart <lead>` | Put a lead's broker on this loopherd binary, as after a merge that changes the broker. |

A member past its context limit (`context_limit` in its template or
`[lead]`, else `config.toml`'s `default_context_limit`; tokens, or a
percentage of the window like `"65%"`) is asked once to write a
handoff (`handoff`, from stdin) and report `--kind handoff`; `restart` then
resumes it from that file. The context window comes from the session's
model unless `context_windows.<model>` or `context_window` overrides it; a
model loopherd doesn't know gets a default of 200000 tokens.

## Hooks

`stop-hook`, `session-hook`, `tool-hook`, `prompt-hook`, `subagent-hook` and
`permission-hook` are the Claude hooks `install-hook` sets up, and `herdr-event-hook` is the
herdr plugin's. Claude and herdr run them; you don't.
