# herdr — research notes

Researched 2026-10-31 against herdr 0.9.5 (installed at `~/.local/bin/herdr`).

## What it is

Agent-aware terminal multiplexer, Rust + Ratatui, AGPL-3.0. A background
server owns the PTYs; TUI clients attach/detach. Topology is
workspace → tab → pane, with opaque stable IDs (`w1`, `w1:t1`, `w1:p1`).
A closed ID is never reused within one server, but it can be after a restart
(below).

### ID reuse across a server restart

Checked 2026-11-17 against herdr 0.9.5 in a throwaway session
(`herdr --session <name> server`, then `herdr server stop` and start again):

- A restart restores every open workspace, tab and pane under its old ID,
  with its label.
- Workspace IDs are reused: the next one is one past the highest restored.
  With `w4` restored, closing `w5` and restarting gave the next workspace
  `w5` again; closing every workspace and restarting gave `w1`. Without a
  restart, closing `w1` and creating one gave `w3`.
- Pane and tab numbers in a restored workspace are not reused: closing
  `w4:t3` and restarting gave the next tab `w4:t4`, pane `w4:p4`.
- So a pane ID like `w1:p1` recorded for a workspace closed before a
  restart can name a pane in a new, unrelated workspace afterwards. A new
  tab's default label is its number (`1`), not a name.

### Workspace labels

Checked 2026-12-24 against herdr 0.9.5 in the dev session:

- A workspace created without `--label` is labeled after its pane's folder,
  and follows it: `cd` from `aa` to `bb` relabeled it `bb`.
- After `herdr workspace rename <id> <label>` the label stays: neither a `cd`
  in the pane nor focusing a new tab in another folder changed it.

## Agent model

- Detects 24 agent kinds (claude, codex, gemini, …) by process name plus
  output heuristics; `herdr integration install <agent>` adds hooks for
  sharper state.
- Lifecycle states: `idle`, `working`, `blocked` (approval/question UI),
  `done`, `unknown`.
- Live agents can be named (`[a-z][a-z0-9_-]{0,31}`, unique per server).
- `agent list` exposes `agent_session.value` — for Claude this is the
  session ID usable with `claude --resume`.
- Panes get `HERDR_ENV=1`, `HERDR_WORKSPACE_ID`, `HERDR_TAB_ID`,
  `HERDR_PANE_ID` injected.

### When an agent's name or session is missing

Checked 2026-11-17 against herdr 0.9.5 in a throwaway session, with herdr's
Claude integration hook installed:

- `agent start <name> --kind claude` returns with the name and the session
  (`source: herdr:claude`) both set.
- `agent rename <target> --clear` leaves `name: null`; the session stays.
- A Claude typed by hand in a pane shows `name: null` with its session set
  by the first `agent list`.
- A Claude that doesn't run the integration hook (here, one started with an
  empty `CLAUDE_CONFIG_DIR`) shows `name: null` and `agent_session: null`
  for as long as it runs.
- After `server stop` and a restart, resumed agents come back with
  `name: null` and their session set: names don't survive a restart.
- `agent rename <pane-id> <name>` takes a pane ID as its target and
  names a Claude typed by hand there (checked 2026-11-19, herdr 0.9.5).
  Renaming to the name it already has succeeds; renaming another agent to
  a held name fails with `agent_name_taken`, naming the holder's pane.
- While a managed launch (`agent start`) is pending, herdr refuses every
  rename of that agent, its own name included, with `agent_launch_pending`;
  `agent list` meanwhile shows the start's name and `launch_pending: true`.
  The flag clears once herdr sees the agent idle after the settle delay, or
  at the start's `--timeout` deadline, which also clears the name (herdr
  0.9.5, src/app/agents.rs, src/terminal/state.rs; D146, LH-412). A
  pending agent that turns Blocked (on a permission prompt, say) loses
  that deadline and keeps `launch_pending` until herdr sees it idle
  (src/terminal/state.rs ~2226-2253; LH-648).
- `agent prompt <pane-id> <text>` takes a pane ID as its target too, so
  an agent is prompted with or without a name (checked 2026-11-19, herdr
  0.9.5, by the shepherd self-restart live test).

## Control surface (everything we need to layer on top)

All commands return JSON over the socket API.

| Need | Command |
|---|---|
| Observe everything | `herdr api snapshot`, `agent list`, `workspace list`, `pane list` |
| Build layout | `workspace create`, `tab create`, `pane split --cwd … --no-focus` |
| Worktrees | `worktree create/open/list/remove` |
| Launch agent | `agent start <name> --kind claude --pane <id> -- <args>` (pane must be at a shell prompt; a new tab's shell is in the foreground while its rc files run, so wait for `pane process-info` to list only the shell *and* `pane read --source visible` to show the prompt, else `agent_pane_busy`) |
| Talk to agent | `agent prompt <name> "…" --wait --timeout <ms>`, `agent send-keys` |
| Read output | `agent read`, `pane` read commands |
| Synchronize | `agent wait <name> --until <states>` |
| Subscribe | socket `events.subscribe` (no CLI wrapper), see [herdr-events.md](herdr-events.md) |
| Remote | global `--machine <label>` prefix; IDs are per-server |
| Display metadata | `workspace report-metadata`, `pane report-metadata` (see below) |

Gotchas from the bundled skill (`herdr --skill`):
- `agent prompt` refuses a `blocked` agent (`agent_blocked`); `--wait` can
  return `agent_prompt_stalled` if no activity appears within 5 s.
- `agent prompt` also refuses a not-yet-running agent (`agent_not_ready`),
  undocumented for `prompt`, and types nothing then: checked 2026-12-18,
  herdr 0.9.5, by prompting a numbered marker in a loop during `agent
  start`; only the first accepted marker reached the pane ([D344](../decisions/D344.md)).
- `idle`/`done` don't prove an unrecognized dialog isn't showing.
- A pane moved between workspaces gets a new ID — track agents by name.
- Remote connection failures don't prove a mutation wasn't applied.

## Labelling a Claude pane (0.9.5, LH-206)

Tried on `scripts/herdr-dev` against a Haiku Claude started with
`agent start`, with herdr's Claude integration installed.

**Lifecycle state is herdr's alone.** `pane report-agent --state blocked`
from any source other than the pane's owner exits 0 and changes nothing:
`agent_status` and `state_change_seq` stay put, with or without `--seq`,
for `--agent claude` or `loopherd`, and for every `--state`. Once
`herdr:claude` reports the session it owns the pane's lifecycle, and herdr
accepts a takeover only from an official `herdr:*` source. herdr closed the
request to change that as not planned
([#2824](https://github.com/herdrdev/herdr/issues/2824)); the opt-in idea is
[discussion #3625](https://github.com/herdrdev/herdr/discussions/3625).

**Display metadata is stored.** `pane report-metadata` is accepted on the
same pane and never touches `agent_status`, `name` or waits:

- The pane ID must come before the options, despite the usage line:
  `herdr pane report-metadata <pane> --source loopherd ...`. With the pane
  last, 0.9.5 fails with `unknown option: loopherd`.
- Metadata is kept per `--source`; each report replaces that source's
  presentation fields (`--title`, `--display-agent`, `--state-label`), and
  another source's `--clear-*` leaves them alone.
- `--agent claude` guards the fields to a pane whose agent is Claude.
- Text is trimmed, stripped of control characters and cut to 80 characters.
- `--ttl-ms` expires the fields; without it they stay until cleared or the
  pane closes.
- Success prints nothing (no JSON envelope); a missing pane fails with
  `pane_not_found`.

How each field shows, with herdr's default sidebar
(`ui.sidebar.agents.rows = [["state_icon", "machine", "workspace", "tab"], ["agent"]]`):

| Field | Sidebar | `agent list` / `pane get` |
|---|---|---|
| `--display-agent` | replaces the agent's name on its second row | `display_agent`; `name` unchanged |
| `--title` | not shown: no row token reads it | `title` |
| `--state-label idle=...` | only where a layout uses `state_text` | `state_labels` |
| `--token name=...` | only where a layout uses `$name` | `tokens` |

The state icon stays herdr's own throughout, so a label can't show the
`blocked` icon.

The right-hand column for `--display-agent` is asserted live by
`a_leads_question_labels_its_claude_pane_until_a_typed_prompt`, through
both `pane get` and `agent list`. The sidebar column comes from herdr's
sidebar docs and its default `rows`; no test reads the rendered sidebar.

**Clearing on the human's answer.** Claude Code fires `UserPromptSubmit` for
a finished background task too, not only for a typed prompt: its `prompt`
is the `<task-notification>...</task-notification>` block Claude hands the
model. A shepherd's `loopherd watch` runs as such a task, so a hook that
clears on any prompt would clear the label the moment the watch that set it
exits.

What the hook receives, captured on Claude Code 2.1.327 with a logging
`UserPromptSubmit` hook in a dev pane (pinned as
`tests/fixtures/prompt-hook/`):

- A finished background task's `prompt` is exactly one
  `<task-notification>...</task-notification>` block, with nothing before or
  after it. The input's keys are the same as a typed prompt's, so the text is
  the only way to tell them apart.
- A typed prompt queued while a background task finished mid-turn fired its
  own hook call, apart from the notification's. Claude didn't batch them.
- Transcripts also show notifications with text around the block: a
  `<system-reminder>` wrapper, or a harness nudge such as "The user hasn't
  heard from you in a while" after it. Those are `api-request-blob` entries,
  the request sent to the model. Each one matched to its task's queued `user`
  entry (6 of 6 in a lead's transcripts) held the bare block, so the extra
  text is added after the hook runs.

loopherd keeps the label only for a prompt whose trimmed text starts with
`<task-notification>` and ends with `</task-notification>`; anything else
clears it.

## Plugins (0.9.5, LH-223)

Checked 2026-11-18 against herdr 0.9.5, with herdr's
[plugin docs](https://raw.githubusercontent.com/herdrdev/herdr/v0.9.5/docs/next/website/src/content/docs/plugins.mdx),
the [0.7.0 plugin docs](https://raw.githubusercontent.com/herdrdev/herdr/v0.7.0/website/src/content/docs/plugins.mdx)
for what 0.7.0 already had, and the changelog.

- A plugin is a directory with `herdr-plugin.toml`. `id`, `name`,
  `version` and `min_herdr_version` are required; herdr refuses to link or
  install one whose minimum is newer than itself. Actions, event hooks,
  panes, link handlers, top-level and per-item `platforms`, and `[[build]]`
  all date from 0.7.0. `[[startup]]` hooks came in 0.7.5 and `plugin update`
  in 0.9.4.
- Commands are argv arrays run without a shell, with the plugin directory
  as their working directory, and get `HERDR_BIN_PATH`,
  `HERDR_SOCKET_PATH`, `HERDR_PLUGIN_ROOT`, `HERDR_PLUGIN_CONFIG_DIR`,
  `HERDR_PLUGIN_STATE_DIR` and `HERDR_PLUGIN_CONTEXT_JSON`. They inherit the
  server's environment, so its `PATH`, not the user's shell's.
- herdr pipes an action's stdout and stderr into its plugin command log
  (`herdr plugin log list --plugin <id>`) and shows nothing on screen.
- `plugin install owner/repo/subdir` clones, runs `[[build]]` and registers.
  `plugin link <dir>` registers a local directory and runs no build.
- Since 0.7.5 plugins are **global to the user**, not per session: the
  registry is `$XDG_CONFIG_HOME/herdr/plugins.json` (else
  `~/.config/herdr/`), with config dirs under `herdr/plugins/config/<id>`
  there and state under `$XDG_STATE_HOME/herdr/plugins/<id>`. Even
  `plugin config-dir <id>` creates both dirs.
- **Isolation.** With no server reachable, `HOME` or `XDG_CONFIG_HOME`
  moves the whole registry: `plugin link` and `plugin list` work against a
  temp home and the real list stays empty. But when `HERDR_SOCKET_PATH`
  reaches a running server, the CLI sends `link` to that server, which
  writes the server's own registry. Linking through `scripts/herdr-dev`
  with a temp `HOME` registered the plugin in the human's
  `~/.config/herdr/plugins.json`, because the dev server runs as the human.
  So an isolated link also points `HERDR_SOCKET_PATH` at a socket nothing
  listens on.
- **Popups** (LH-226). Plugin panes with `placement = "popup"` came in
  0.7.4. A `herdr server` started with a temp `HOME`, `XDG_CONFIG_HOME`,
  `XDG_STATE_HOME` and `HERDR_SOCKET_PATH` keeps its own registry, so a plugin linked through it
  never reaches the human's. Opening a pane needs a workspace (else
  `no active workspace`), but no attached client. The popup's command gets
  `HERDR_SOCKET_PATH`, `HERDR_BIN_PATH` and `HERDR_PLUGIN_ENTRYPOINT_ID`,
  not `HERDR_PANE_ID`. It closes when the command exits, and the socket's
  `popup.close` ends the command; then `popup.close` answers
  `popup_not_open`. No API sends input to a popup, and keys typed into a
  client attached under `script` didn't reach it.

- **Split plugin panes** (LH-286, 0.9.5, probed on an isolated server).
  `plugin pane open --placement split --target-pane <p> --direction right
  --no-focus` overrides a manifest `popup` pane, leaves focus on the
  target, and answers with the new pane in `result.plugin_pane.pane`; an
  unknown target is `pane_not_found`. It opens at ratio 0.5 and takes no
  ratio. `pane resize --pane <p> --direction <d> --amount <f>` moves the
  divider nearest `p` on its `d` edge (else its opposite edge), taking
  `|f|` capped at 0.5 and clamping ratios to 0.1–0.9. On the target, its
  right edge is the new divider; the new pane's right edge, inside an
  existing split, is the outer one. The pane closes when its command
  exits, as a popup does. An action invoked from the CLI gets
  `HERDR_PANE_ID` and `focused_pane_id` in its context: the focused pane.
  A plugin pane lists with its manifest title as `label`. `plugin pane
  focus <p>` switches tab and workspace to it and answers
  `plugin_pane_not_found` for a pane that isn't a plugin's; `--focus` on
  `open` switches to the target's tab too. `workspace list` gives each
  workspace's `focused` and `active_tab_id` (LH-290).

- **Plugin panes across a restart** (LH-480, 0.9.5, probed 2026-12-03 on
  an isolated server). After `server stop` and a start, a split plugin
  pane comes back under its old ID, tab and label (`loopherd view`), but
  running a bare login shell in the plugin's root, not its command. herdr
  no longer counts it as a plugin pane: `plugin pane focus` answers
  `plugin_pane_not_found`. A plugin pane closed before the stop isn't
  restored. A split plugin pane's command gets `HERDR_TAB_ID` and
  `HERDR_WORKSPACE_ID` beside `HERDR_PANE_ID`. The startup hook runs after
  the panes are restored, so it sees the bare pane.
  A running split plugin pane's `pane process-info` lists its command as
  the pane's own process (`shell_pid`), `loopherd view` once `loopherd.sh`
  execs it (checked read-only on the live session, LH-850), so it is told
  from a bare shell without `plugin pane focus`.

- **Split plugin panes and a real stop** (LH-852, 0.9.5, probed
  2026-12-12 on an isolated server). herdr sets
  `HERDR_PLUGIN_ENTRYPOINT_ID` for a split plugin pane's command, not
  only a popup's: the view the `view-beside-shepherd` action splits
  runs with it set to `view`. On `server stop`, that view exits by
  itself, with no signal from the test, within five seconds of the
  server, and exits nonzero, so it keeps its restore record. After a
  start, the reopened view is the only `loopherd` on that socket: no
  orphan of the old one outlives the server. The reopened view starts
  before the restored bare pane closes, so for a moment both show in
  the layout.

## Key bindings in config.toml (0.9.5, LH-424)

Checked 2026-11-21 against herdr 0.9.5's source (`src/config/io.rs`,
`src/config/keybinds.rs`, `src/input/keybind_help.rs`) and `herdr config
check`.

- herdr reads `$HERDR_CONFIG_PATH`, else `herdr/config.toml` in
  `$XDG_CONFIG_HOME`, else `~/.config/herdr/config.toml` (a debug build
  uses `herdr-dev`). On Windows the step after `$XDG_CONFIG_HOME` is
  `%APPDATA%\herdr`, else `%USERPROFILE%\AppData\Roaming\herdr`, else
  `$HOME/.config/herdr`, else `herdr` in the temp dir
  (`platform_config_dir` in `src/config/io.rs` L45-58, LH-1196, LH-1210);
  its socket lives in the same dir. loopherd's `install-herdr-keys` stops at
  `%APPDATA%`: with it unset, it fails with "APPDATA is not set" rather
  than following herdr's later fallbacks. `herdr --default-config` prints the defaults, each
  `[keys]` binding as a commented `# field = "key"` line.
- `[[keys.command]]` takes `key`, `type` (`shell`, `pane`, `popup`,
  `plugin_action`), `command` and an optional `description`.
- The keybinds help window (`prefix+?`) lists every `[[keys.command]]`
  under a "custom" group, labelled with its `description`, else "custom
  command".
- A key bound twice keeps the first binding and disables the later one,
  with a diagnostic (`prefix+m: kept keys.goto, disabled
  keys.command[0].key`). A user binding beats a default silently, so a
  `[[keys.command]]` on a default's key quietly takes it over.
- `herdr config check` validates the file at `HERDR_CONFIG_PATH` without a
  server; `herdr server reload-config` applies it to a running one.

## Handoff or restart in a startup hook (0.9.5, LH-263)

Checked 2026-11-18 against herdr 0.9.5, the latest release, with its source
at tag `v0.9.5` (read only) and probes on the `loopherd-dev` server through
`scripts/herdr-dev`. No plugin was linked, so no real hook ran (D62); what a
hook receives comes from the docs and source. Unreleased `master`
(`ee5bfb50`) calls the hook the same way, and the changelog has no entry
about telling the cases apart.

herdr runs `[[startup]]` hooks after a restart and again when a new server
takes over a live handoff ([plugins docs](https://raw.githubusercontent.com/herdrdev/herdr/v0.9.5/docs/next/website/src/content/docs/plugins.mdx),
"Startup hooks"). Both paths call one argument-less
`run_plugin_startup_hooks()` (`src/server/headless/bootstrap.rs`, normal
start and `run_handoff_import_server`).

| Candidate | Source or probe | Signal? |
|---|---|---|
| Env vars, argv, `HERDR_PLUGIN_CONTEXT_JSON` | `src/app/api/plugins/runtime.rs` builds them with no reason; the context has `invocation_source = "startup"` and `correlation_id = "plugin.startup"` on both paths, and the struct (`src/api/schema/plugins.rs`) has no restored, handoff or start-time field | No |
| herdr event, CLI or socket field | `status server --json`, `ping`, `PaneInfo` and the event kinds have no start time, generation or handoff flag. `capabilities.live_handoff` only says the server can hand off. `detached_server_daemon` flipped false, true, false across a handoff and a restart, but only means the server is a session leader | No |
| Session or pane field that changes only on restart | `terminal_id` changes on both. `pane_id`, `workspace_id` and `tab_id` are stable on both. `session.json` was identical across a handoff. `revision` went 1, 0, 1, mechanism unread | No |
| Pane shell's parent pid is the server | Probe below | **Yes** |
| Pane shell older than the server | Probe below | **Yes** |
| `--handoff-import` in the server's argv | Internal flag, below | Cross-check |

**Shell parent pid.** The simplest test needs no clocks. herdr spawns
every shell it starts itself, so after a restart a pane's shell has the
server as its parent. A handoff's new server is spawned by the old one and is
not the panes' parent, so once the old server exits the surviving shells are
orphaned and reparented (to pid 1 here). Probe on the dev server, `shell_pid` from
`herdr pane process-info --pane <id>`, `ps -o ppid= -p <shell_pid>`:

| moment | server pid | shell pid | shell's ppid |
|---|---|---|---|
| baseline | 1980449 | 1981151 | 1980449 |
| after a live handoff | new, argv has `--handoff-import` | 1981151 (unchanged) | 1 |
| after `server stop` and a restart | 1985304 | 1985384 (new) | 1985304 |

**Process start times.** The same probe, with `/proc/<pid>/stat` field 22
(clock ticks since boot, in `sysconf(_SC_CLK_TCK)` units, 100/s here; a
comparison needs no conversion). An earlier run:

| moment | server start | pane shell start |
|---|---|---|
| after a live handoff | 1436203 | 1433130 (same pid as before, `sleep` child alive) |
| after `server stop` and a restart | 1440157 | 1440158 (new shell, `sleep` gone) |

A handoff leaves the shell about 30 s older than the new server. After a
restart a plain pane's shell is spawned inside `App::try_new`, before the
hook runs, so it starts at or after the server; this held with no client
attached. A pane with a resumable agent session is different: in
`src/persist/restore.rs` `restore_tab` it gets a pending resume plan and no
runtime, and its shell starts later from `src/app/agent_resume.rs`
`start_pending_agent_resume`, which runs only once a client attaches
(`pending_agent_resume_candidates` needs a terminal area). Until then
`agent list` shows its agent, session included, but `pane process-info` and
`pane read` answer `pane_not_found` (no runtime; `src/app/api/panes.rs`),
while `pane get` and `pane list` still show it (LH-898). It counts toward
neither case.

The rule: a pane shell that started before the server, or whose parent is
not the server, means a handoff; a shell that started at or after the
server, or whose parent is the server, means a restart. A pane with no
`shell_pid` says nothing; with no pane left to decide, treat it as a restart.
Do not read `restore_error`: `restore_handoff` goes through the same
`restore_tab`, and a pane with no runtime on the old server (one already
showing an error, or pending agent resume) gets `restore_error` after a
handoff too if its directory is gone. A tie in ticks counts as a restart.
Use the shell, not the agent: herdr resumes agents only after a client
attaches, and a user may start one later in a surviving pane.

Parsing: `/proc/<pid>/stat` has `comm` in parentheses, which can hold spaces
and parens, so split after the last `)`. macOS has no `/proc`; `ps -o
lstart=` is wall-clock time to the second, locale-dependent and open to
clock steps (a pane under 1 s old at handoff reads as a restart), so prefer
the ppid test, or `sysctl` `KERN_PROC_PID` `p_starttime` in microseconds.

**`--handoff-import`.** A handoff-imported server keeps
`--handoff-import <socket> <token>` in its `/proc/<pid>/cmdline` for its
whole life; a restarted one does not. It is an internal flag, not
documented, so use it only as a cross-check.

**Not settled.** The hook's `$PPID` being the server (a plain
`Command::spawn` from a server thread) is read from the source and needs
checking in the first real hook run. macOS (the ppid test is its choice, via `ps -o ppid=`, which
was not probed; there is no `/proc`), a client-autostarted server and a failed handoff re-running hooks
were not tried; handoff is unsupported on Windows, where a startup hook is
always a restart.

**Verdict.** herdr passes the hook no documented handoff flag, and no status, event
or field carries one; an internal argv marker (`--handoff-import`) exists. So
LH-246 derives it: for each pane with a `shell_pid`, the hook checks that
shell's parent pid and start time against the server's, and `revive
--startup` skips the re-arm prompt when the shells survived.
LH-246 built it (D81) against herdr 0.9.5.

## Bringing up the shepherd from the view (0.9.5, LH-287)

Checked 2026-11-19 against herdr 0.9.5 on the `loopherd-dev` server through
`scripts/herdr-dev`; the live session was only read.

- **The view's own pane.** A plain pane's process gets `HERDR_PANE_ID`
  (read from a running view's environment). A plugin pane opened with
  `plugin pane open --placement split` gets it too, naming its own new
  pane, beside `HERDR_PLUGIN_*` and `HERDR_PLUGIN_CONTEXT_JSON`; only a
  popup goes without (see Plugins above). So the view needs no `pane list`
  lookup: `HERDR_PANE_ID` is its pane, and its absence means a popup. A
  plugin pane's cwd is the plugin's root; the context JSON's
  `workspace_cwd` is the workspace's.
- **Focusing by ID.** `agent focus <pane-id>` takes a pane ID as its target
  and brings that pane's agent to the front, as the view's Enter already
  does. `pane focus` only moves to a neighbor by direction.
- **Splitting off the view.** `pane split <pane> --direction down --cwd <dir>
  --no-focus` answers the new pane as `.result.pane.pane_id`. Its shell
  gets the server's environment plus each `--env K=V`, not the caller's: a
  variable set on the calling `herdr` was unset in the new pane, and one
  passed with `--env` was set. `tab create --env K=V` does the same for a
  new tab's shell (checked 2026-12-15 on herdr 0.9.5).
- **Starting the shepherd.** `agent start shepherd --kind claude --pane
  <new> -- <prompt>` once the new shell is at its prompt. The prompt resumes
  from `handoffs/shepherd.md` when it was written after `shepherd.json`'s
  time, or when there's no record; otherwise it is the plain shepherd start.
  The live tests show the layout in `pane layout`: side by side, the
  shepherd's pane has the view's `y` and a smaller `x`; stacked, the view's
  `x` and a larger `y`.
- **Left of or above (0.9.5, LH-410).** herdr splits only `right` or
  `down`. `pane split --ratio r` gives the target (first slot) `r`.
  `pane swap --source-pane a --target-pane b` trades their places, the
  ratio staying with the slot, and focuses `a`, bringing its workspace and
  tab forward. The socket's `pane.focus` on the pane `pane list` marked
  `focused` before the swap brings the human's workspace and tab back
  (checked on the dev session, LH-850). A swap herdr doesn't make still succeeds, answering
  `.result.swap.changed: false` and a `reason` (`same_pane`, `not_found`,
  `cross_tab`). `pane move` within one tab changes nothing. A move out of a
  zoomed tab answers `.result.move_result.changed: false` with `reason:
  zoomed_tab`; `--new-tab` labels the new tab with a number, and a move that
  empties a tab closes it (checked on the dev session, LH-485). `agent focus`
  refuses a pane with no agent; `pane neighbor --pane p --direction d`
  answers `.result.neighbor.neighbor_pane_id`, and `pane focus --pane p
  --direction d` focuses that neighbor. The socket's `pane.focus` with
  `{"pane_id": p}` focuses any pane by ID, a shell's included, answering
  `pane_info` or `pane_not_found` (checked on the dev session, LH-479). `plugin pane open` answers its new
  pane as `.result.plugin_pane.pane.pane_id`.

## herdr-app, herdr-core and the CLI's install dirs (LH-1221)

herdr ships three programs, and only `herdr`, the CLI and TUI, is what
loopherd drives. `loopherd doctor` names the other two when `herdr` is
missing (`doctor::herdr_lookalikes`). Read from the live install scripts on
2026-12-20, and the macOS app's again on 2026-12-24 (LH-1568). They aren't
versioned; herdr.dev/tui showed v0.9.5.

| Program | Linux | macOS | Windows |
|---|---|---|---|
| herdr-app (desktop app) | `${XDG_DATA_HOME:-~/.local/share}/herdr-app/herdr-app`, symlinked from `~/.local/bin/herdr-app` | `~/Applications/Herdr.app`, symlinked from `~/.local/bin/herdr-app`; or `/Applications/Herdr.app` from the `.dmg`, with no symlink | `%LOCALAPPDATA%\Programs\herdr-app\herdr-app.exe` |
| herdr-core | `~/.local/bin/herdr-core` | `~/.local/bin/herdr-core`, installed as a "Herdr Core.app" bundle when under `$HOME` (the bundle's path is unconfirmed) | `%LOCALAPPDATA%\Programs\herdr-core\herdr-core.exe` |
| `hc` | symlink `~/.local/bin/hc -> herdr-core` | as Linux | **hard link** `hc.exe` beside `herdr-core.exe` |
| herdr CLI | `~/.local/bin/herdr` | as Linux | `%USERPROFILE%\.herdr\packages\standalone\releases\<ver>-<triple>\herdr.exe`, with junctions `current` and `%LOCALAPPDATA%\Programs\Herdr\bin` to it |

- **Installers.** The desktop app installs with
  `curl -fsSL https://releases.herdr.dev/app/install.sh | sh` or
  `irm https://releases.herdr.dev/app/install.ps1 | iex` (herdr.dev/download).
  Those run herdr-core's installer (`releases.herdr.dev/core/install.{sh,ps1}`)
  only when no herdr-core exists. The CLI's commands, from herdr.dev/tui, are
  `curl -fsSL https://herdr.dev/install.sh | sh` and
  `powershell -ExecutionPolicy Bypass -c "irm https://herdr.dev/install.ps1 | iex"`
  (the long form is from herdr.dev/docs/install). They install `herdr`
  alone, never herdr-core or the app.
- **The macOS `.dmg`.** herdr.dev/download says to "drag Herdr to
  Applications", which runs no installer. So doctor probes
  `Herdr.app/Contents/MacOS/Herdr`, the program app install.sh links as
  `herdr-app`, under `/Applications` and `~/Applications`. The path inside the
  bundle is from the 0.1.21 macOS tarball; the `.dmg` itself wasn't opened.
- **`hc` only when there is none.** Both core installers create `hc` only when
  no `hc` is on PATH and none sits in the target dir (core install.sh lines
  119-120, install.ps1 lines 83-84). Other tools ship an `hc`, so doctor
  hedges an `hc` it can't tie to a herdr-core.
- **PATH.** On Linux and macOS every installer only warns when
  `~/.local/bin` isn't on PATH (app install.sh lines 146-149, core
  install.sh 123-126, CLI install.sh 119-129). So doctor probes
  `~/.local/bin` itself, for `herdr` too (`doctor::herdr_off_path`): when it's
  there, the fix is to add the dir to PATH, not to reinstall. On Windows every
  installer adds its dir to the user PATH in the registry (app install.ps1
  73-85, core install.ps1 87-100, CLI install.ps1 890). A shell opened before
  the install keeps its old PATH, so doctor also probes both `Programs` dirs.
- **The Windows hard link** canonicalizes to its own path, so doctor's
  `same_file` compares file identity instead: volume serial and file index on
  Windows, device and inode on Unix. That ties `hc.exe` to `herdr-core.exe`,
  and doctor names only `herdr-core.exe`.
- **Install dir overrides.** `HC_INSTALL_DIR` (core) and `HERDR_INSTALL_DIR`
  (CLI) move the install dir, and `HERDR_HOME` moves the Windows CLI's
  releases (install.ps1 lines 5, 715-731). Doctor reads none of them.

## Oldest supported herdr (LH-247)

Still unknown. `loopherd doctor` fails below `MIN_HERDR` in
`src/doctor.rs`, which is 0.9.5 because that is the only herdr loopherd
has been run against: its live tests, pane labelling (`pane
report-metadata`) and the plugin notes above were all checked on 0.9.5.
Lowering it needs each feature loopherd uses dated in herdr's changelog
and tried on that release: `agent start`/`wait`/`list` with
`launch_pending`, `display_agent` and `terminal_title_stripped`, the
socket event subscriptions, `pane report-metadata`, and `status server
--json`'s `running` and `version`, which `doctor` reads.

## Known gaps (our opportunity)

- After a reboot or server stop, panes return as fresh shells. herdr resumes
  only agents that reported a session or a resume command. Claude comes back
  with a bare `claude --resume <id>`, its launch args dropped. Don't count on
  its name: one probe saw an `agent start` name restored
  ([herdr-restart-ids.md](herdr-restart-ids.md)), a later one saw
  `name: null` ([above](#when-an-agents-name-or-session-is-missing)). Match
  on the session ID.
- No project templates (tmuxinator-style) or resurrect equivalent.
- Grouping is only by workspace (≈ repo); nothing cross-cutting.
- Coordination exists as primitives (prompt/wait/read), no task model.
- Reported render lag with 10+ panes; pre-1.0 API churn; single maintainer.

## License note

AGPL-3.0: use it as an external tool via its CLI/socket API. Do not copy or
vendor its source.

## Sources

- https://herdr.dev/
- https://www.bitdoze.com/herdr-agent-multiplexer/
- https://betterstack.com/community/guides/ai/herdr-ai-agent/
- `herdr --help`, `herdr --skill`, `herdr agent start --help` (0.9.5)
- herdr v0.9.5 source: https://github.com/herdrdev/herdr/tree/v0.9.5
- herdr 0.9.5 docs: CLI reference (panes), socket API (`pane.report_metadata`),
  configuration (agent sidebar rows), https://herdr.dev/llms.txt
- Install pages and scripts, read 2026-12-20: https://herdr.dev/tui/,
  https://herdr.dev/download/, https://herdr.dev/core/,
  https://herdr.dev/docs/install/, https://herdr.dev/install.sh,
  https://herdr.dev/install.ps1, https://releases.herdr.dev/app/install.sh,
  https://releases.herdr.dev/app/install.ps1,
  https://releases.herdr.dev/core/install.sh,
  https://releases.herdr.dev/core/install.ps1
