# hc (herdr-core) — could loopherd run a herd on it?

Researched 2026-12-18 for LH-1193. The question: on a native Windows box with
herdr-app and herdr-core (`hc`) but no `herdr` CLI, could loopherd run a herd
on hc plus herdr-app instead of herdr?

What was examined, and how:

- **hc 0.1.23, the authoritative sources.** The output of `hc schema` and
  `hc --skill`, captured by the human on native Windows on 2026-12-16 and
  attached to card LH-1193 (https://trello.com/c/7Qo1Ri0n) as `hc-schema.json`
  and `hc-skill.md`. The BOM and CRLFs were stripped. hc cannot run where
  agents run (WSL), so nothing here was run against hc. Cited as "`hc schema`,
  method `<name>`" and "`hc --skill`, section `<heading>`".
- **Public hc and app sources, labelled "HEAD".** herdr.dev publishes some
  docs, and the repos are public. They are read here only to fill gaps the
  attachments leave, and each use is marked. They describe the repo's
  default branch on 2026-12-18, not 0.1.23 or the human's installed app:
  - herdr-core, https://github.com/herdrdev/herdr-core (`schema/README.md`,
    `docs/*.md`, `CHANGELOG.md`). Its CHANGELOG tops out at 0.1.23
    (2026-12-01), but its `schema/hc.openrpc.json` already has 13 methods the
    attachment lacks (`network.*`, `stream.*`, `machine.access`,
    `machine.block`), and its events README lists a `foreground` event the
    attachment's `events.subscribe` description does not. So it is newer than
    0.1.23 in places.
  - herdr-app, https://github.com/herdrdev/herdr-app (`README.md`,
    `docs/commands.md`, `docs/labels.md`, `defaults/AGENTS.md`,
    `src/SKILL.md`, which is what `herdr-app --skill` prints). Its CHANGELOG
    tops out at 0.1.21 (2026-12-08). The human's installed app version was
    not captured, and `herdr-app --skill` was not attached.
  - https://herdr.dev/download/, https://herdr.dev/core/, https://herdr.dev/tui/
    (fetched 2026-12-18) and https://herdr.dev/llms.txt. The llms.txt index
    documents only herdr 0.9.5 (the TUI); no page in it covers hc or the app.
- **loopherd**, this branch at `02cec896`: `src/herdr.rs` (the trait and the
  CLI implementation), `src/doctor.rs`, the callers of the trait, `herdr-plugin/`,
  `CONTEXT.md`, `docs/research/herdr*.md`, `docs/research/windows.md`, and
  decisions D16, D21, D62-D69, D73, D76 and D281.

## Answer

**Feasible only with named loss of features.** Claude Code emits the status
hc reads: 2.1.295 (2026-10-08) "Added Program Status Protocol (OSC 7501)
support", and 2.1.326 (2026-11-16) fixed it reporting "waiting on you while the
folder trust prompt is open" (Claude Code changelog, https://code.claude.com/docs/en/changelog, fetched 2026-12-18). What stays open is
whether it does so inside hc's terminal, whether it does on the human's Windows
install, and whether a permission or question prompt arrives as `blocked`, which
is inferred, not confirmed (open question 1). hc has terminals with names,
labels, status, `keep`, `send`, `wait` and a global `events.subscribe`, which
covers the core of `agents`, `agent`, `prompt`, `submit`, `wait`,
`visible_text`, `recent_text` and the close calls.
It has no workspaces, tabs, panes, splits, focus or plugins. herdr-app has
spaces, tabs, panes and an action CLI (`herdr-app do`) for those, but it
drives an open window and its output shapes are undocumented in what was
captured.

Findings the rest of the note supports:

- A Windows user who follows herdr.dev's default download gets herdr-app and
  hc and no `herdr` CLI. The default is `powershell -c "irm
  https://releases.herdr.dev/app/install.ps1 | iex"`, which installs the app
  and "sets up herdr-core if you don't have it yet" (https://herdr.dev/download/,
  fetched 2026-12-18; card comment 2026-12-16 16:43). The herdr TUI/CLI loopherd
  needs installs separately, with `powershell -ExecutionPolicy Bypass -c "irm
  https://herdr.dev/install.ps1 | iex"` (card comment 2026-12-16 16:43;
  https://herdr.dev/tui/ lists the same command and v0.9.5). The TUI has its
  own background server; its page says nothing of hc (https://herdr.dev/tui/).
  loopherd's `doctor` already says this: with no herdr on PATH it names the
  app and core it found and prints the CLI's install command
  (`src/doctor.rs:2446-2463`, `docs/release-notes/v0.2.11.md:6`). **Installing
  the herdr CLI is the cheap route to a working herd on that machine; hc
  support is a second backend, not a fix.**
- hc is a different product from herdr, not a newer herdr. Its manual opens:
  "It is not `herdr`, the older terminal multiplexer" (`hc --skill`, first
  paragraph). Nothing in the attachments says the herdr TUI runs on hc.
- Two of the three things the human asked about line up well: restart
  durability (hc's ids are permanent and `keep` brings terminals back) and
  event delivery (one global, ordered, labelled-filtered subscription, better
  than herdr's per-pane one). The third, the plugin, has no hc counterpart
  and is replaced by pieces loopherd would have to build.
- The loss list is in [Verdict](#verdict).

## hc 0.1.23: what it is and where it came from

- **Version.** `hc --version` printed `hc 0.1.23`; the binary is
  `herdr-core.exe` (card LH-1193, comment 2026-12-16 16:40). `hc schema`
  agrees: `info.title` "herdr-core", `info.version` "0.1.23", OpenRPC 1.3.2,
  licence Apache-2.0, "JSON-RPC 2.0, one message per line on the hc socket (or
  framed after `hello`). Protocol generation 1" (`hc schema`, `info`).
- **Provenance.** Installed by the human as part of herdr-app, from
  https://herdr.dev/download/ (the default the site links to) with
  `powershell -c "irm https://releases.herdr.dev/app/install.ps1 | iex"`
  (card, comment 2026-12-16 16:43). herdr-app's README says the installers
  "also install herdr-core if it is missing" and put
  `%LOCALAPPDATA%\Programs\herdr-app` on the user PATH (herdr-app README,
  HEAD, "Install, Windows"). hc itself has its own installers,
  https://releases.herdr.dev/core/install.ps1 on Windows
  (https://herdr.dev/core/, fetched 2026-12-18). So: **a Windows user on the
  site's default gets herdr-app + hc and no herdr CLI.**
- **Status of the API.** "Status: preview (protocol generation 1, version
  0.x). The API only grows" and a test fails on a breaking change to the last
  release (herdr-core `schema/README.md`, HEAD, header). Stable in intent,
  preview in label.
- **Config and paths on Windows.** `%APPDATA%\herdr-core\config.toml`
  (`hc --skill`, "Talk, wait, and collect results"); state in
  `%LOCALAPPDATA%\herdr-core\<session>\`, pipes named from account and session
  (herdr-core `docs/security.md`, HEAD, "State and endpoints"). The card's
  `~/.config/herdr-core/config.toml` is the Unix path.

### The CLI, checked against the attachments

The card lists `run, ls, get, attach, read, send, keys, interrupt, wait,
label, keep, events, server start|stop|status|restart, machine …, connect,
schema`. The manual also names `exec`, `kill`, `rm`, `put`, `templates`,
`file read|edit|write`, `update`, `machine login` and `--skill` (`hc --skill`,
passim). `events` and `connect` are not in the manual or the schema; `hc
events` and `hc connect` are in herdr-core `docs/commands.md` (HEAD), and
`hc connect` "speaks the same protocol over stdin/stdout, so `ssh box hc
connect` is a remote core" (`schema/README.md`, HEAD, "Connecting"). The
card's "no workspaces, tabs, panes, agent naming, focus or plugins" holds
for hc, with one correction: terminals do have **names** (below), so
"agent naming" is covered, with different rules.

### API summary (`hc schema`, 36 methods)

| Group | Methods |
|---|---|
| Handshake and server | `hello`, `server.status`, `server.stop`, `server.restart`, `rpc.discover` |
| Terminals | `terminal.run`, `.list`, `.get`, `.kill`, `.rm`, `.keep`, `.label`, `.read`, `.attach`, `.send`, `.wait`, `.keys`, `.interrupt`, `.put`, `.put_begin`, `.put_chunk`, `.put_finish`, `.put_abort` |
| Templates | `templates.list` |
| Machines | `machine.add`, `.list`, `.connect`, `.rename`, `.rm`, `.exec` |
| Files | `file.read`, `file.write`, `file.edit` |
| Documents | `doc.get`, `doc.set` |
| Events | `events.subscribe` |

**Transport.** JSON-RPC 2.0, one message per line; `hello {framed:true}`
switches to framed mode, needed for `terminal.attach` and the `put_*` calls
(`hc schema`, `info` and method `hello`). On Unix a Unix socket, on Windows a
named pipe. That `HC_SOCKET` and `HC_SESSION` override them comes from
herdr-core `docs/security.md` (HEAD); the 0.1.23 manual only names them as
"Session paths (HOME, XDG, HC_SESSION, HC_SOCKET)" that stay with a restarted
core, and says tests "need their own `HC_SESSION`" (`hc --skill`, "Status,
recovery, and cleanup"). `server.status` returns core identity, version,
pid, uptime, holders and counts; it does **not** return a socket path
(`hc schema`, `StatusResult`).

**Terminal model.**

- **Ids.** `address` is "`t7`: this terminal forever on this core"
  (`hc schema`, `Terminal.address`). A terminal on another machine is
  `machine/t7`. Every method that takes a terminal accepts "`t7`, a name, or
  `machine/t7`" (`terminal.get` and others).
- **Names.** "unique among live terminals: 1-32 of a-z 0-9 - _ ." (`terminal.run`,
  param `name`); a clash is `name_taken`.
- **Labels.** "free-form `key=value`, never interpreted" (`terminal.label`);
  `key=` removes one; `terminal.list` filters by "all of these labels"
  (`terminal.list`, param `labels`); `terminal.run` takes `labels`.
- **Lifecycle.** `state` is `live` or `finished`. `reason` for an ended or
  pending program: "exited, killed, server_stop, host_shutdown, signaled,
  holder_lost, stopped_by_restart" plus `spawn_pending` (`Terminal.reason`).
  `terminal.rm` removes a finished terminal (error `live` for a live one);
  `terminal.list` hides finished ones unless `all`.
- **Parents.** "Terminals you start are your children. They end when you end,
  unless started with `--outlive-parent`" (`hc --skill`, header). `terminal.run`
  also has `no_parent` ("No parent, even when started from a terminal") and
  `no_notify` ("Don't type notes about it into its parent"). A parent hears
  about a child that blocks, errors or exits as typed notes, and children can
  `hc send` the parent (`hc --skill`, "Talk, wait, and collect results").
- **Keep.** `terminal.keep {keep}` "Set whether a live terminal restarts as a
  shell after loss, including death by signal without an exit code. Exit with a
  code and explicit kill close it" (`terminal.keep`); `terminal.run` takes
  `keep` too. Details under [(a)](#a-finding-members-again-across-restarts).
- **Status.** "Status comes from the program's OSC 7501 reports: `idle`,
  `working`, `done`, `blocked`, `error`; plain programs report none. Do not
  guess status from screen text" (`hc --skill`, "Status, recovery, and
  cleanup"). A `Status` record has `state` and optionally `kind` (`permission`,
  `question`, `auth`, for blocked), `msg`, `title`, `progress`, `app`
  (`hc schema`, `Status`). `Terminal` also carries `status`, `status_ms`,
  `turn` ("Goes up each time the status leaves `working`"), `reported`,
  `records`, `title`, `pid`, `foreground {pid,name,argv,cwd}`, `cwd` (launch
  folder), `exit_code`, `signal`, `first_message`, `template`, `parent`,
  `notify` (`Terminal`).
- **Templates.** A Markdown file with `command`, instructions in the body;
  `terminal.run` with a template name in `argv[0]` starts the command and
  sends the body plus the task once the agent is ready (`terminal.run`,
  `templates.list`; `hc --skill`, "Delegate a task"). "Templates do not
  install agents or configure their status reporting" (herdr-core
  `docs/templates.md`, HEAD).

**Read, send, keys, interrupt, attach.**

- `terminal.read {terminal, lines}`: "The screen plus `lines` of history as
  text, live or finished." Result `{text, complete, how, why}`. While status is
  `working`, `blocked` or `error`, history reads return only the screen,
  "marked incomplete with `why` set to that status" (`hc --skill`, "Talk,
  wait, and collect results"; `ReadResult`).
- `terminal.send {terminal, text, force?, if?, wait?, timeout?}`: pastes the
  text and presses Enter "after a person sends or clears their draft (at most
  60 s since their last key), otherwise after ~3 s of quiet"; "Refuses a
  blocked program unless `force`" (`terminal.send`). Errors include `blocked`,
  `status_mismatch` (the `if` param), `finished`, `unavailable`, `cancelled`.
  Result `{turn, status, started, wait}`; `started` is "Whether it went
  `working` within a few seconds; null when it doesn't report status".
  "A send to a booting agent can be dropped" (`hc --skill`, "Delegate a task").
- `terminal.keys {terminal, keys}`: named keys (`enter`, `esc`, `ctrl+c`, …)
  "after ~3 s of quiet. Does not wait for an unsent draft" (`terminal.keys`).
- `terminal.interrupt`: "Press the stop key (esc if it reports status, else
  ctrl+c), then report what was observed. Never escalates"; outcome `stopped`,
  `exited`, `still_working` or `unknown` (`terminal.interrupt`;
  `InterruptResult`).
- `terminal.attach`: framed mode only; a raw byte stream with first paint,
  keys sent as DATA, `observe: true` to watch without typing or resizing
  (`terminal.attach`). It is a viewer protocol, not a focus request.

**Wait semantics (`terminal.wait`).** "Wait until the program is not working
(any word but working, or it exited/was lost); already not working returns at
once. A program that never reported status is working until it exits. After a
send from the same caller, waits for the turn that send started. A message to
the caller also ends it … A timeout is a check-in: ended false, current
status." Params: `terminal`, `timeout` (default config `wait_timeout`, else
180 s), `output` ("For programs, not agents: end when output printed after the
wait started contains this text"), `children: any|all`. Result: `{terminal,
ended, reason, status, turn, exit_code, signal, from, children}`; `reason` is
one of `status`, `exit`, `output`, `timeout`, `not_started`, `children`,
`message`. There is **no "wait until status X"**; the caller reads `status`
from the result.

**Events (`events.subscribe`).** "Snapshot of matching terminals, then every
matching fact change in order (created, lost, restarted, keep, finished,
removed, status, turn, title, labels, size, doc) as `event` notifications,
`heartbeat` every 15 s, and `missed` + fresh snapshot for a subscriber that
fell behind." Filters: `terminal`, `children_of`, `labels`, `docs`. Result
`{seq, terminals, channel}`; "After a `missed` snapshot, ignore events whose
seq is not above the snapshot's" (`events.subscribe`; `SubscribeResult`).
The attachment does not define each event's `data`. From HEAD
(`schema/README.md`, "Events"; may be newer than 0.1.23): a notification is
`{"method":"event","params":{"seq":42,"type":"status","terminal":"t7","data":{…}}}`;
`status` carries `{status, records, reported, status_ms}`; `turn` carries
`{turn, state}`; `finished` carries `{reason, exit_code, signal, finished_ms}`;
`lost` carries `{reason, exit_code, signal}`; `restarted` the whole terminal
record; `labels` the full label map. "`seq` restarts with each core process;
take a fresh snapshot after reconnecting."

**Server, machines, connect.** `server.stop` "Stop the core and its programs.
Kept terminals remain pending and get new shells when the core next starts";
`server.restart` "Planned restart (e.g. after an update): screens are saved,
programs keep running, the next core adopts them". On Windows, `hc server
status` never starts a core (`hc --skill`, "Other machines and files").
`machine.add/list/connect/rename/rm` manage SSH or `--via` machines whose
terminals appear as `machine/t7`. `hc connect` carries the protocol over
stdin/stdout (HEAD, above). `doc.get`/`doc.set` are versioned opaque JSON
documents (≤1 MiB) that "emit a doc event".

### herdr-app, as far as it decides where the human watches

All from the app's repo at HEAD; none of it was captured from the human's
install.

- "The window arranges terminals. The core runs them. Closing the window
  leaves them running" (app README, "Find your work"). A **space** holds tabs,
  a tab holds panes; "Each machine keeps its spaces, tabs and splits in its
  core's `herdr-app` document" (app `defaults/AGENTS.md`, "The model").
- `herdr-app ls` ("spaces > tabs > terminals, including pane IDs"),
  `herdr-app status` ("current layout, focus, overlays, zoom") "talk to the
  running window, not a new app" (app `src/SKILL.md`, "Inspect before
  acting"). `herdr-app do <action>` runs an action in the open window: `space.new`,
  `tab.new`, `pane.split`, `pane.swap`, `pane.focus`, `pane.rename`,
  `agent.focus`, `terminal.keep`, `terminal.park`, `tab.close`, `pane.close`
  and more (app `docs/commands.md`). It "prints the created IDs (for example
  `{ "pane": "...", "terminal": "..." }`)".
- A terminal started with hc shows in the window only if labelled:
  `herdr.space=<id>` and optionally `herdr.tab=<id>`; "Terminals without the
  labels … stay out of Herdr's screens" (`defaults/AGENTS.md`, "The model";
  `src/SKILL.md`).
- Focus, zoom and "seen" state "stay on this screen": each client has its own
  focus (`defaults/AGENTS.md`, "The model").
- Layouts, `keys.json` and mods (JavaScript that can run programs) customise
  the window (`defaults/AGENTS.md`, "Keys", "Mods").

## How loopherd binds to herdr today

Only enough to read the table below.

- **The trait.** 32 methods, `src/herdr.rs:154-252`; the CLI implementation is
  `CliHerdr`, `src/herdr.rs:488` and `:721-1308`, which shells out to
  `herdr <noun> <verb>` and reads JSON. The real events client
  (`events.subscribe`, per pane) is `src/herdr/events.rs`, used for
  refresh by the TUI and view, and by the host loops for pane states, all
  through `tui::watcher::watch`.
- **Version gate.** `MIN_HERDR = "0.9.5"` is at `src/doctor.rs:80` (the card
  says `:76`; the line moved). It is compared with the server's reported
  version at `src/doctor.rs:2525`. hc's "0.1.23" would fail that check on
  numbers alone.
- **A member** is a ledger record (`src/ledger.rs:16-76`) keyed by
  `name`, `pane_id`, `tab_id`, `workspace` and `socket` (`$HERDR_SOCKET_PATH`
  at spawn), with `session_id`. Hooks identify the member from the pane's
  environment: `HERDR_PANE_ID` and `HERDR_SOCKET_PATH` (D16, D21;
  `src/stop_hook.rs:62`, `src/report.rs:959`).
- **Spawn** (`src/spawn.rs:274-345`): resolve a workspace by label
  (`:586`), `create_tab` with env (`:294`), poll `at_shell_prompt` (`:305`),
  `agent start --kind claude --pane` through `start_claude` (`:605`), wait
  for `idle` (`:610`), read the session id from `agent get` (`:614-644`).
- **Names** are `[a-z][a-z0-9_-]{0,31}` (`src/spawn.rs:537-549`), a subset of
  hc's rule.

## Trait method mapping

Fidelity: **exact** (same behaviour from an hc call), **approximate** (an
hc call gives most of it; the note says what is lost or changed), **missing**
(no hc call; the note says what would replace it, which may be herdr-app or
a convention). "Window needed" means the call goes through `herdr-app do`/`ls`/
`status`, which "talk to the running window" (app `src/SKILL.md`), so it fails
with no window open. Line refs: trait declaration, then the CLI impl.

| # | Method (`src/herdr.rs` decl / impl) | hc call(s) | Fidelity | Note |
|---|---|---|---|---|
| 1 | `workspaces` (155 / 722) | none in hc. herdr-app: `herdr-app ls` (spaces); or a label convention such as `loopherd.workspace=<label>` on terminals | missing | No workspace in `hc schema`. Spawn resolves a herd's workspace by label (`src/spawn.rs:586`), retire and revive list them (`src/retire.rs:769`, `src/revive.rs:481`). With the app, a space is the nearest thing, but `ls` output shape is undocumented and a window must be open. A headless hc herd would have no workspace. |
| 2 | `agents` (156 / 739) | `terminal.list {labels:{loopherd:…}}` | approximate | Gives `name`, `address`, `status.state`, `cwd`, `title`. Lacks `tab_id`, `session_id`, `launch_pending`, `display_agent`. `error` is a new state beside loopherd's `AgentStatus` (`src/herdr.rs:14-20`). A terminal that never reported has `status: null`, which maps to `Unknown`. hc lists every terminal, not only agents, so members need a label to be told from the user's other work. |
| 3 | `agents_within` (158 / 745) | same as `agents`, with a client deadline | approximate | Same gaps. The deadline is the caller's (a `run_within` on `hc ls`, or a socket read timeout). |
| 4 | `agent` (159 / 758) | `terminal.get {terminal: name}` | approximate | A name is accepted wherever an id is (`terminal.get`). Same field gaps. Error `not_found`. |
| 5 | `tabs_in` (160 / 763) | none in hc. App: `herdr-app ls` | missing | No tab in hc. Used by retire and the shepherd pane (`src/retire.rs:878`, `src/shepherd_pane.rs:238`). Window needed. |
| 6 | `panes_in` (161 / 780) | `terminal.list` by label, or `herdr-app ls` | approximate | A "pane" becomes a terminal, so ids and cwd map; `tab_id`/`workspace_id` come only from the app or labels. Callers: `src/retire.rs:611`, `src/revive.rs:482`, `src/view_pane.rs:239`. |
| 7 | `pane` (163 / 786) | `terminal.get` | approximate | `PaneNotFound` (`src/herdr/events.rs`) maps to error kind `not_found` (`terminal.get`). No `tab_id`, `workspace_id`, plugin `label`. |
| 8 | `visible_tab` (165 / 791) | none in hc. App: `herdr-app status` (focus) | missing | "The active tab of the workspace the human's client shows." Focus is per screen in the app (`defaults/AGENTS.md`, "The model"), and `status`'s output shape is undocumented in the captured sources. Used only by view restore (`src/view_pane/restore.rs:621`). |
| 9 | `at_shell_prompt` (168 / 805) | `terminal.get` (`foreground.name` is the shell, `status` null) and `terminal.read lines:0` non-empty | approximate | Same test as today (shell alone in the foreground, prompt drawn), from `foreground` and the screen. On Windows PowerShell, "Windows and Unix PowerShell do not clear" status on shell return (`hc --skill`, "Status, recovery, and cleanup"), so a stale status can survive. Callers: `src/retire.rs:887`, `src/revive.rs:1487`, `wait_for_shell_prompt` (`src/herdr.rs:451`). |
| 10 | `shell_pid` (172 / 830) | `terminal.get` → `pid` | approximate | `pid` is the terminal's first process. It is the shell only when the terminal was started as a shell. Used to follow a moved pane's inherited `HERDR_PANE_ID` (`src/revive.rs:462`, `src/view_pane.rs:167`); with ids that never change (`t7` "forever"), most of that goes away. |
| 11 | `foreground_processes` (175 / 837) | `terminal.get` → `foreground` | approximate | One process group leader `{pid,name,argv,cwd}`, not a list. Caller: `src/view_pane/restore.rs:332`. |
| 12 | `visible_text` (177 / 849) | `terminal.read {lines:0}` | exact | "`read --lines 0` reads only the visible screen" (`hc --skill`). Used for trust-dialog and unsubmitted-prompt checks (`src/prompt.rs:41`, `src/restart.rs:184`). |
| 13 | `recent_text` (179 / 867) | `terminal.read {lines:N}` | approximate | herdr's source is `recent-unwrapped`; hc's wrapping of history is undocumented. And "While its status is `working`, `blocked` or `error`, history reads return only the screen" (`hc --skill`), which is when `loopherd read` and the mail view are most wanted (`src/read.rs:26`, `src/tui/mail.rs:82`). |
| 14 | `create_tab` (182 / 902) | `terminal.run {cwd, env, labels, name, keep:true, no_parent:true}` (a shell: no argv); to show it, labels `herdr.space`/`herdr.tab`, or `herdr-app do tab.new --name <label> --focus false` | approximate | hc makes a terminal, not a tab, and returns only an `address`. `tab.new` makes the tab and returns `{pane, terminal}` but takes no `env` (`docs/commands.md`, app HEAD), and loopherd passes env for clone trust (`src/spawn.rs:290-294`). The tab label loopherd sets to the member name has no hc home except the terminal `name`. `no_parent` matters: without it the member is a child of whatever terminal ran `loopherd spawn`, ends when it ends, and its exit notes are typed into that terminal's input (`terminal.run` params `parent`, `outlive_parent`, `no_notify`). |
| 15 | `close_tab` (189 / 932) | `terminal.kill` then `terminal.rm` (headless), or `herdr-app do tab.close` | approximate | `kill` is "hangup, then terminate, then kill". The tab goes with its terminals only in the app. Callers: `src/retire.rs:265` and others. |
| 16 | `split` (193 / 936) | `herdr-app do pane.split {direction, pane, argv}` or `terminal.open {place:"right"|"down", folder, argv}` | missing (hc), approximate (app) | hc has no splits. The app's split takes no ratio, no env and no "leave focus where it was" flag; loopherd needs share, env and no-focus (`src/herdr.rs:193-199`). Callers: `src/view_pane.rs:326`, `src/serve.rs:190`. Window needed. |
| 17 | `close_pane` (201 / 973) | `terminal.kill` (+ `rm`), or `herdr-app do pane.close` | approximate | In the app "closing a pane … ends its terminal" (`defaults/AGENTS.md`). |
| 18 | `move_pane` (204 / 977) | `herdr-app do terminal.park` then `terminal.keep {terminal, place}` | approximate | `park` "Take[s] a terminal's pane away and disable[s] core keep"; `keep` gives it a pane again and re-enables keep (app `docs/commands.md`). The process is untouched, but the pane id may not survive and it is two window calls with a window needed. Only `dock` uses it (`src/view_pane/restore.rs:701`). |
| 19 | `swap_into` (207 / 1012) | `herdr-app do pane.swap {pane, target}` | approximate | Same-tab only ("another pane of the same tab", app `src/SKILL.md`). Reached only through `dock` and `split` (`src/herdr.rs:342-390`). |
| 20 | `start_claude` (209 / 1016) | `terminal.run {argv:["claude", …args], name, cwd, env, labels, keep:true, no_parent:true, wait:false}`, or `terminal.send` of `claude …` into a shell terminal | approximate | herdr's `agent start --kind claude --pane` types Claude into an existing shell pane and waits for it to be ready, returning `Blocked` on a dialog (`src/herdr.rs:1016-1046`). hc has no "start an agent in this terminal". Started directly, Claude is the terminal's first process and the terminal finishes when Claude exits with a code (`terminal.keep`: "Exit with a code … close it"); started from a shell it returns to the shell. Only template launches "allow up to 60 seconds for readiness", and there a task that did not go through leaves `first_message: {sent: false, reason}` on the terminal, and the manual's recovery names "a trust dialog" (`hc --skill`, "Delegate a task"; HEAD's `docs/templates.md` says 30 s, newer than 0.1.23). With loopherd's argv, only OSC 7501 status can show a dialog. Claude 2.1.326+ reports the folder trust prompt as "waiting on you" (Claude Code changelog). That this, or a permission or question prompt, shows in hc as `blocked` is inferred, not confirmed (open question 1). |
| 21 | `wait` (216 / 1048) | `terminal.wait {terminal, timeout}`; for `Working`, `terminal.send {wait:true}` and its `started` | approximate | hc waits only for "not working". loopherd waits for `Idle` at spawn (`src/spawn.rs:610`) and `Working` after `tell` (`src/tell.rs:33`). `Idle`: wait, then check `status` is `idle` (a `done`/`blocked`/`error` also ends it). `Working`: `started` and the `not_started` reason say whether it began. A program with no status "is working until it exits" (`terminal.wait`), so `Idle` never arrives. |
| 22 | `prompt` (220 / 1061) | `terminal.send {terminal, text}` | approximate | `AgentBlocked` maps to error kind `blocked` (exit 9) (`terminal.send`; `hc --skill`). `AgentNotReady` has no documented hc error: the manual mentions "startup settle failures" and "its startup age limit" without naming a kind. `send` also waits out the human's unsent draft, up to 60 s, which loopherd's typed-in messages need (`CONTEXT.md`, Mailbox). |
| 23 | `submit` (222 / 1072) | `terminal.keys {keys:"enter"}` | exact | Used by `ensure_submitted` (`src/prompt.rs:49`). |
| 24 | `focus` (224 / 1077) | `herdr-app do agent.focus --terminal t7` or `pane.focus` | approximate | hc `attach` is a raw viewer stream, not a request to show a terminal. The app command focuses on "this screen" and needs the window. Callers: `src/retire.rs:408`. |
| 25 | `focused_pane` (226 / 1081) | none in hc. App: `herdr-app status` | missing | Output shape undocumented in the captured sources. Used to restore focus after dock/swap and by the shepherd pane (`src/retire.rs:372`, `src/shepherd_pane.rs:1586`). |
| 26 | `focus_plugin_pane` (229 / 1093) | none | missing | There are no plugin panes. The view would be an ordinary terminal pane running `loopherd view`, focused by `pane.focus`. |
| 27 | `label_pane` (232 / 1100) | `herdr-app do pane.rename --pane <p> --name <text>` (empty clears); or `terminal.label` | approximate | herdr's display-only agent label becomes the app's pane name (`pane.rename`: "an empty name: unnamed again"). `terminal.label` labels are "never interpreted", so the app shows nothing for them unless a mod reads them. Used by `src/pane_label.rs:51`. |
| 28 | `open_plugin_pane` (235 / 1128) | `herdr-app do pane.split {direction, argv:["loopherd","view"]}` or `tab.new` | approximate | No plugin entrypoints; the view is a TUI that can run in any terminal. `Placement::Split` share and `focus` have no app equivalent (see row 16); popups do not exist except as app mod overlays. Env the view reads (`LOOPHERD_VIEW_NOTE`, `LOOPHERD_VIEW_BESIDE`, `src/view_pane.rs:19,22`) cannot go through `pane.split`. |
| 29 | `plugin` (243 / 1238) | none | missing | `doctor` only warns when the plugin is absent ("loopherd works without its herdr plugin", `src/doctor.rs:2545`). With hc the check goes, or becomes a check for an app mod. |
| 30 | `socket` (247 / 1259) | `HC_SOCKET`, else `HC_SESSION`'s path; `server.status` has no path | approximate | The ledger's `socket` is how hooks tell herdrs apart (D21). hc offers a better identity: `core.id`, "Permanent random id, reset only when state is wiped" (`hc schema`, `CoreInfo`, in `server.status` and `hello`). Whether terminals get `HC_SOCKET` in their environment is undocumented. |
| 31 | `server` (249 / 1271) | `hc server status`, or `server.status` | approximate | Missing/NotRunning/Running map (a missing `hc` on PATH, a failed connect, an answer). `version` is hc's own, so `MIN_HERDR` needs a separate `MIN_HC`. On Windows `server status` never starts a core (`hc --skill`). |
| 32 | `live_session` (252 / 1252) | none: reads Claude's transcript directory | exact | Does not call herdr at all (`src/herdr.rs:1252-1257`, `src/matching.rs:28`). |

Two shapes the table implies:

- **The trait splits in two.** Rows 1, 5, 8, 16, 18, 19, 24-29 are layout and
  focus: a window-bound capability. Rows 2-4, 6, 7, 9-15, 17, 20-23, 30-32 are
  terminal work hc does natively. A second implementation would implement the
  terminal half over hc and either refuse the layout half or route it through
  `herdr-app do`. Callers already tolerate failures of the layout half in
  places (the dock reports its failed step, `src/herdr.rs:342-401`), but spawn
  needs a workspace (`src/spawn.rs:586`) and retire closes a tab
  (`src/retire.rs:265`).
- **`Agent` and `Pane` records shrink.** `session_id` and `tab_id` are the two
  fields the mapping most misses; see (a).

## (a) Finding members again across restarts

**Today, with herdr** (`docs/research/herdr-restart-ids.md`, tested on 0.9.5):
workspace, tab and pane ids survive a server restart and tab/pane ids are not
reused, but workspace ids can be; `terminal_id` is fresh every restart; "Pane
processes never survive", panes come back as fresh shells and herdr types a
resume command into panes whose agent reported one; an agent's name returns
only if herdr's resume succeeds. loopherd's answer is a recipe: match by
`agent_session` first, then by name, then by workspace label plus cwd; never
trust a recorded pane id alone; wait out herdr's own resume to avoid a double
resume (that note's "Recommendation for revive"). The code is `matching::live_agent`
(`src/matching.rs:39-47`) and `revive` (`src/revive.rs`).

**With hc.**

- **Ids are the stable handle, which is simpler.** `t7` is "this terminal
  forever on this core" (`Terminal.address`). Nothing in the schema or
  manual says an id is reused, and hc does not renumber on restart. So the
  ledger's `pane_id` can hold the address and "never trust a recorded id
  alone" has no hc counterpart. The ledger should also record `core.id`
  (`CoreInfo`) so an address from another core or a wiped state is not
  mistaken for a live one. A wiped state resets that id; whether addresses
  restart from `t1` then is undocumented.
- **A restart does not end processes.** `server.restart`: "programs keep
  running, the next core adopts them" (`server.restart`); `hc update` also
  keeps terminals (`hc --skill`). That is stronger than herdr's restart,
  which kills every pane process. Only `server.stop` (programs end; kept ones
  "remain pending and get new shells when the core next starts"), a crash, a
  reboot or logout lose programs.
- **What `keep` does after loss.** "`hc keep <t>` (or `run --keep`) brings back
  a lost terminal in place. It uses the running program's OSC 7577 resume
  command when available, and starts a shell otherwise" (`hc --skill`,
  "Status, recovery, and cleanup"). A kept terminal restarts "in place": same
  address, last folder; "The original command is never re-run" (herdr-core
  `schema/README.md`, HEAD, "Events"; app `defaults/AGENTS.md`: "with the same
  address"). Exit with a code, or `terminal.kill`, closes it for good
  (`terminal.keep`). Windows: resume "requires PowerShell", an unelevated
  core and a state directory inside the user profile, and "a program started
  as the terminal's first process comes back inside PowerShell from its second
  resume on" (`hc --skill`).
- **Whether Claude can resume itself is undocumented.** OSC 7577 is a resume
  command the *program* sets; the manual and changelog name only pi ("pi
  does", herdr-core `CHANGELOG.md` 0.1.23, HEAD). If Claude does not set one,
  a kept Claude comes back as a bare shell and loopherd's `revive` must type
  `claude --resume <session> <args>` itself. That is step 3 of the existing
  recommendation, and there is no herdr-style auto-resume to race with, so the
  double-resume wait goes away. If Claude does set one, hc's resume drops or
  keeps arguments in a way nobody has measured (herdr's resume drops
  `--model`, `docs/research/herdr-restart-ids.md`, "Restart 2").
- **Names and labels are the lookup.** Names are unique among live
  terminals and accepted as ids (`terminal.run`, `terminal.get`), so
  loopherd's member name can be the terminal name; `name_taken` replaces
  `ensure_name_free` (`src/spawn.rs:551`). A label such as
  `loopherd.member=<name>` filters `terminal.list` and `events.subscribe`
  to loopherd's members. Whether a name and labels survive a kept terminal's
  recovery, and a core crash, is not stated in the sources (the `restarted`
  event carries "the whole `Terminal` record", HEAD, which suggests yes).
- **The session id has no hc field.** herdr reports `agent_session.value`
  and loopherd matches on it (`src/herdr.rs:626-643`, `src/matching.rs:59`).
  `Terminal` has none (`hc schema`, `Terminal`). loopherd already records the
  session from Claude's SessionStart hook into the ledger (D16, D33), so the
  recipe keeps working if the hook can identify its terminal (below). A
  `loopherd.session=<id>` label written by the hook would make it visible to
  other clients; labels are "never interpreted", so this is allowed.
- **Hook identity changes.** Stop, SessionStart, PermissionRequest and
  `loopherd report` find the member by `HERDR_PANE_ID` plus `HERDR_SOCKET_PATH`
  (D16, D21; `src/stop_hook.rs:62`). hc's equivalent is `$HC_TERMINAL_ID`
  ("is your address", `hc --skill`, header). Whether `HC_SOCKET`/`HC_SESSION`
  is also in the terminal's environment is undocumented. The `env_pane_id`
  and `env_pane_shell` ledger fields that follow a pane after a cross-workspace
  move (`src/ledger.rs:19-26`) have no hc analogue because an address does not
  change.
- **Unlike herdr, "gone" has a middle state.** A kept terminal whose program
  dies is `lost` then `restarted`, still live (`events.subscribe`; HEAD
  README). loopherd's `gone` today means the pane is closed or exited
  (`src/watch.rs:358-359`, D66). Under hc a Claude that dies in a kept terminal
  would show as a shell, not a gone member. The watch would have to read
  `foreground`/`reason` to tell.

## (b) How stops and blocked states reach loopherd

**Today** (D16, D66, `src/watch.rs:1-3`):

- **Stops** come from Claude's Stop hook (`loopherd stop-hook`), written to the
  member's mailbox. Herdr is not involved except through the pane id and socket
  used to match the member.
- **Blocked and gone** are herdr's: the plugin's `[[events]]` hooks run
  `loopherd herdr-event-hook` on `pane.agent_status_changed`, `pane.exited`,
  `pane.closed`, `tab.closed`, `workspace.closed` and `pane.moved`
  (`herdr-plugin/herdr-plugin.toml:41-64`), and a watch's own poll of
  `agents()` records the same when no hook ran (`src/watch.rs:358`,
  D66). herdr's agent status for Claude comes from herdr itself (process name
  plus output heuristics, sharpened by its hooks; `docs/research/herdr.md`,
  "Agent model").
- **Refresh.** The TUI and view subscribe to herdr's `events.subscribe` only as
  an "something changed" signal (`src/herdr/events.rs:277-296`); herdr's
  subscription needs a `pane_id` per status entry and fails the whole request on
  an unknown pane (`docs/research/herdr-events.md`).

**With hc.**

- **Stops: no change in principle.** The Stop hook stays the source. It must
  find its terminal by `$HC_TERMINAL_ID` instead of the pane and socket.
- **Blocked.** hc reports `blocked` (with `kind` `permission`, `question` or
  `auth`, and `msg`) only if the program emits OSC 7501. "hc never infers
  status from the screen. Programs that don't speak 7501 have no status"
  (herdr-core `schema/README.md`, HEAD, "Status"; `hc --skill`). **Claude Code
  emits OSC 7501.** Its changelog: 2.1.295 "Added Program Status Protocol (OSC
  7501) support: terminals that implement it can show whether Claude Code is
  working, waiting on you, or done"; 2.1.326 "Fixed terminals that support the
  Program Status Protocol (OSC 7501) not seeing Claude Code as waiting on you
  while the folder trust prompt is open", fixed "a finished turn after idle
  compaction, or no status for background sessions opened with `claude
  agents`, `claude attach` or `--resume`", and counts background commands,
  monitors and MCP tasks as working (Claude Code changelog, https://code.claude.com/docs/en/changelog, fetched 2026-12-18).
  **Inferred, not confirmed:** that permission and question prompts reach hc
  as `blocked` status, and from there `events.subscribe` and `terminal.wait`.
  The changelog's OSC 7501 entries say "waiting on you" without naming what
  counts, except for the trust prompt, and never say `blocked`.
  Claude Code's docs are as general ("working, waiting on you, or done",
  https://code.claude.com/docs/en/terminal-config, "See session status in your
  terminal", fetched 2026-12-24). The inference rests on hc's side: "`blocked`
  means a person is needed (permission or a question)" (`hc --skill`, "Status,
  recovery, and cleanup"). The manual's own
  examples start `claude` under `hc run` and rely on `hc wait`/`hc send`
  (`hc --skill`, "Delegate a task"). Still open (question 1): whether Claude
  emits it in hc's terminal, which identifies as `TERM_PROGRAM=ghostty`
  (`hc --skill`, "Status, recovery, and cleanup"); whether the human's Windows
  Claude is 2.1.326 or later; and whether "waiting on you" arrives as
  `blocked` with a `kind` (`permission`, `question`, `auth`, `hc schema`,
  `Status`). The PermissionRequest hook (`src/permission_hook.rs:1-4`) stays a
  fallback that records the tool and command either way.
- **Gone.** hc `finished` (with `reason`, `exit_code`) and `removed`, or
  `lost` for a kept terminal (`events.subscribe`). Not the same as herdr's
  `pane.closed`; see above. No `tab.closed`/`workspace.closed`/`pane.moved`
  events exist, so D69, D73, D74 and D76's move-tracking vanish with the
  concepts.
- **Delivery is better.** One global subscription, filterable by label
  (`events.subscribe` params `labels`, `terminal`, `children_of`), with a
  per-event `seq`, a 15 s heartbeat and `missed` plus a fresh snapshot on
  overflow (`events.subscribe`; "After a `missed` snapshot, ignore events whose
  seq is not above the snapshot's"). `status` events carry `status_ms` and
  `turn` is a monotonic counter of finished turns, which herdr's events lacked
  (`docs/research/herdr-events.md`: "Events carry no `revision` or sequence
  number"). The per-pane resubscribe dance in that note disappears.
- **Who listens.** herdr runs the hook as a plugin subprocess per event; hc
  does not call programs. Something must hold a subscription open: the shepherd's
  `watch`, a lead's broker, or a small new background process. The watch
  already polls and records the same entries, so a first version could drop the
  hook and rely on the poll (`src/watch.rs:1-3`; doctor treats the plugin as
  optional, `src/doctor.rs:2545`), at the price of herdr's "blocked shows up at
  once" (`docs/research/herdr-events.md`, "What this means").
- **Wait.** `hc wait <t>` is a one-shot, blocking "until the program is not
  working", which hc's manual says to use instead of
  polling ("Never sleep or poll to wait for anything hc runs"), but it returns on any non-working word and on a message to the
  caller. loopherd's `wait(name, until, timeout)` would be a loop over
  `terminal.wait` reading `status`.
- **Parent notes.** If a member is started without `no_parent`/`no_notify`, hc
  types `<hc from="t7 review">…` lines into the starter's input when the child
  blocks, errors or exits ("Reports arrive tagged", `hc --skill`). That would
  duplicate and pollute the shepherd's session, so loopherd must start members
  with `no_parent` (and `outlive_parent` if a parent is kept).

## (c) What replaces the herdr plugin

**What the plugin does** (`herdr-plugin/herdr-plugin.toml`, D62-D67, D69,
D73, D76, D129, D281):

| Piece | What it does | Where |
|---|---|---|
| `[[startup]]` | `loopherd revive --startup`: after a herdr restart, restarts alive leads' brokers; with `revive_on_startup = true` also resumes members and re-arms leads. Skips servers whose socket is not `HERDR_SOCKET_PATH`. | `herdr-plugin.toml:10-11`, `src/config.rs:86,188`, D64 |
| `[[actions]]` `status`, `view`, `view-beside-shepherd` | Command palette entries and key targets that print status, open the view popup, or split the view beside the shepherd's pane. | `herdr-plugin.toml:13-32`, D65, D129 |
| `[[panes]]` `view` | A popup, 80% by 80%, running `loopherd view` (the Ratatui herd view). `loopherd view --in-popup` asks herdr to open it on Windows. | `herdr-plugin.toml:33-39`, D65, D281 |
| `[[events]]` x6 | The block/gone/moved recording above. | `herdr-plugin.toml:41-64`, D66, D69, D73, D76 |
| `[[link_handlers]]` `github-pr` | Click a PR URL in a pane to open the member who owns it, in a popup. | `herdr-plugin.toml:66-83`, D67 |
| Key bindings | `install-herdr-keys` writes `[[keys.command]]` entries (`prefix+m`, `prefix+shift+m`) into herdr's config. | D129 |

The Windows plugin is a second manifest, `herdr-plugin-windows/`, whose
commands run `loopherd` as argv (D281).

**hc has no plugin system.** `hc schema` has no plugin, action, key or hook
method, and the manual says hc "does not arrange windows; use `herdr-app
--skill` for that" (`hc --skill`, header). hc's own extension points are
templates, documents (`doc.get`/`doc.set`) and the event stream. So each plugin
piece needs a new home:

| Plugin piece | Replacement on hc + herdr-app | Cost or loss |
|---|---|---|
| Startup revive | hc does not run a hook at core start. After `server.restart` nothing needs reviving (programs keep running). After a crash or reboot kept terminals return as shells and emit `lost` then `restarted`; a subscriber could revive on `restarted`. A manual `loopherd revive` (the human, or a scheduled task) works with no new code. An app mod's `init()` might run it at app start: mods "can run programs" and `init()` runs at check and in the live window (app `src/SKILL.md`), but that is not documented as a startup hook. | Needs a long-running subscriber, a manual step or an app mod. The opt-in `revive_on_startup` has no trigger. |
| Actions, key bindings | `keys.json` binds a key to an app command, `send:<text>`, or a mod command, not to an arbitrary shell command (app `defaults/AGENTS.md`, "Keys"). A one-key "open the view" is `pane.split` with `argv`, bound in `keys.json`, or a mod palette entry. `loopherd status` runs in any terminal. | Rewrite `install-herdr-keys` for `keys.json` (JSON, not TOML). |
| View pane | `loopherd view` is a TUI; run it in any terminal: a tab (`herdr-app do tab.new --argv '["loopherd","view"]'`), a split (`pane.split`), or the human's own shell. It reads herdr over `HERDR_SOCKET_PATH` today (D65) and would read hc over `HC_SOCKET`/`hc connect`. | Popup placement, `view.layout` share and "beside the shepherd" depend on rows 16-19, 28. A view in its own tab works with no layout calls. |
| Event hooks | A long-running subscriber, as in (b). | New background process, or the watch's poll alone. |
| PR link handler | An app mod with `link_handlers` rules (regex over the URL) and a `handleLink(click)` in `link.js`; "A handler has 30 seconds to answer" (app `defaults/AGENTS.md`, "Terminal link handlers"). The source names the clicked terminal, so the PR-to-member lookup could run there. | A JavaScript mod to write and ship, trusted code with command access (app `docs/security.md`). The click goes through the app, so it is lost when the human uses hc in a bare terminal. |
| `herdr plugin install` | An app mod is files in `~/.config/herdr-app/mods/<name>/` (`HERDR_APP_HOME` overrides); no registry or `plugin link`. `herdr-app check <dir>` validates it. | New installer and doctor check. |

herdr-app's role is limited to where the human watches: it shows a terminal
only if it carries `herdr.space`/`herdr.tab` labels, so loopherd labels the
members it wants visible and leaves background members unlabelled
(`src/SKILL.md`: "Workers without a label or a pane stay hidden"). What the
app cannot give is a stable layout API for a script with no window: every
`herdr-app` call talks to the open window.

## Verdict

**Feasible only with named loss of features.** A second `Herdr` implementation
over hc could run members, find them across restarts, prompt them and learn
their stops; it could not reproduce herdr's layout, plugin and automatic
state. `watch`, `feed` readiness and the blocked signal lean on status, and
Claude Code supplies it over OSC 7501 from 2.1.295, with the trust prompt
covered from 2.1.326 (Claude Code changelog). The residual risk is narrower:
that it does not reach hc's terminal on the human's machine, or that a
permission or question prompt does not arrive as `blocked` (open question 1).

Named losses:

1. **Workspaces and tabs as loopherd uses them.** `workspaces`, `tabs_in`,
   herds placed by workspace label (`src/spawn.rs:586`). Headless hc has none;
   herdr-app spaces would stand in, but only with a window open.
2. **The popup view and its layout.** Popup placement, split share and focus
   control, `view.layout`, dock and swap (rows 16-19, 25-28); the view survives
   as a plain terminal.
3. **The plugin's startup revive and per-event hook dispatch.** No startup
   trigger. Gone still reaches loopherd as `finished` events, and blocked
   should as hc status (inferred, open question 1), but hc runs no program per
   event, so they arrive through a new subscriber or the watch's poll.
4. **The GitHub PR link handler** unless an app mod is written.
5. **Herdr key bindings written by `install-herdr-keys`.**
6. **herdr's agent session and automatic resume.** No `agent_session` field,
   and resume only if Claude sets OSC 7577.
7. **Sidebar labels for the human's relay marks** (`label_pane`), except as
   app pane names.
8. **herdr's own dialog detection at spawn** (`StartOutcome::Blocked`,
   `src/herdr.rs:1043`). On loopherd's start path (row 20's `terminal.run` with
   argv) only OSC 7501 status replaces it: Claude 2.1.326+ reports the trust
   prompt as waiting on you (Claude Code changelog); that it arrives as
   `blocked` is inferred (open question 1). hc's other signal,
   `first_message: {sent: false, reason}`, is for template runs only
   (`hc schema`, method `terminal.run`; `hc --skill`, "Delegate a task"), so
   loopherd would get it only by launching members from an hc template. If the
   status does not arrive, nothing in hc reports the dialog; loopherd would
   have to read the screen (row 12).
9. **`read`'s recent history while a member works or is blocked** (it returns the
   screen only).
10. **Move-following (D69, D73, D74, D76)** is not lost, it is unneeded: hc
    addresses do not change.

Gains, for balance: member processes survive `server restart` and `hc update`
(`hc --skill`); addresses are permanent; one global, sequenced, label-filtered
event stream.

The cost is large: a new JSON-RPC client behind the terminal half of the trait, a
subscriber process, a different identity scheme in every hook and in the
ledger, and a doctor that knows two stacks. The cheap alternative for the
human on that Windows machine is the herdr CLI, which doctor already points
to.

## Open questions

For a later grilling card. Each is "undocumented" in the captured sources,
not known to be no.

1. **Does Claude Code's OSC 7501 reach hc on the human's machine?** Claude
   emits it natively from 2.1.295, trust prompt included from 2.1.326 (Claude
   Code changelog), so the question is narrower: does it emit it inside hc's
   terminal, which sets `TERM_PROGRAM=ghostty` (`hc --skill`), or only for
   terminals it recognises; which Claude version the human runs on Windows;
   and does "waiting on you" arrive as `blocked` with a `kind`, for permission
   and question prompts as well as the trust prompt, and a finished turn as
   `done`? A quick `hc run --bg claude` then `hc get` on that machine, at each
   kind of prompt, would settle it.
2. **Does Claude set an OSC 7577 resume command**, and what does hc replay
   (arguments, session) after loss? If not, `revive` types `claude --resume`
   itself.
3. **What does `herdr-app --skill`/`herdr-app ls`/`status` print on the
   human's installed version**, and is there a headless or scripted way to place
   a terminal in a space and tab and read the ids back without a window? Please
   attach its `--skill` and a sample `ls --json` and `status`.
4. **Are names, labels and `parent` preserved when a kept terminal is
   recovered**, and are addresses ever reused if state is wiped?
5. **What environment does a terminal get**: is `HC_SOCKET`/`HC_SESSION` set in
   it, or only `HC_TERMINAL_ID`? A Stop hook needs a way to reach the right core.
6. **What error does `terminal.send` raise for a booting agent** (the
   `AgentNotReady` case)? The manual says "startup settle failures" and a
   "startup age limit" but names no kind.
7. **How is history wrapped in `terminal.read`**, and can a `working` terminal's
   history be read at all (loopherd's `read` and mail view)?
8. **Windows transport**: the exact pipe name `loopherd` should dial, or
   whether to shell out to `hc` / `hc connect`; loopherd's current named-pipe
   client targets herdr's `\\.\pipe\<socket path>` scheme (`src/herdr/events.rs:16-27`).
9. **Who runs the subscription process**, and does a loopherd-owned
   background process on Windows fit D98's detached-broker design
   (`docs/research/windows.md`, "Signals, detached processes")?
10. **Should hc support target the herdr TUI instead?** The TUI page shows its own
    server and v0.9.5 and does not mention hc (https://herdr.dev/tui/). Is a
    TUI on hc planned, so that a herdr CLI backend would one day cover both?
11. **hc version floor**: which `MIN_HC` is tested, given the HEAD schema has 13
    more methods than 0.1.23 and `foreground` events the attachment's list
    lacks.
12. **Environment for members**: members started by `hc run` get "the user and system
    environment" (`hc --skill`; herdr-core `CHANGELOG.md` 0.1.23, HEAD), not the
    caller's. How do loopherd's clone-trust env vars (`src/spawn.rs:290-294`),
    which `agent`/`tab create --env` set today, travel? `terminal.run` has `env`,
    but `herdr-app do tab.new` has none.
13. **Is a second backend worth it** against telling Windows users to install
    the herdr CLI beside the app? Is a Windows user on the default download a
    case loopherd wants to serve without asking them to install two stacks?

## Sources

- `hc schema` (hc 0.1.23), attached to LH-1193: `hc-schema.json`
  (as captured).
- `hc --skill` (hc 0.1.23), attached to LH-1193: `hc-skill.md`.
- Card LH-1193 and comments of 2026-12-16 (provenance, install commands).
- Claude Code changelog, https://code.claude.com/docs/en/changelog, fetched
  2026-12-18: 2.1.295 (OSC 7501 added) and 2.1.326 (trust prompt, compaction,
  background sessions).
- Claude Code docs, https://code.claude.com/docs/en/terminal-config, fetched
  2026-12-24 (what OSC 7501 status shows).
- herdr-core repo (HEAD, 2026-12-18): `schema/README.md`, `docs/commands.md`,
  `docs/security.md`, `docs/templates.md`, `CHANGELOG.md`.
- herdr-app repo (HEAD, 2026-12-18): `README.md`, `docs/commands.md`,
  `docs/labels.md`, `defaults/AGENTS.md`, `src/SKILL.md`, `CHANGELOG.md`.
- https://herdr.dev/download/, /core/, /tui/ and /llms.txt, fetched 2026-12-18.
- loopherd, `02cec896`: `src/herdr.rs`, `src/doctor.rs`, `src/spawn.rs`,
  `src/matching.rs`, `src/watch.rs`, `src/stop_hook.rs`, `src/permission_hook.rs`,
  `src/herdr/events.rs`, `herdr-plugin/herdr-plugin.toml`, `CONTEXT.md`,
  `docs/research/herdr.md`, `herdr-events.md`, `herdr-restart-ids.md`,
  `windows.md`, decisions D16, D21, D62-D69, D73, D76, D129, D281.
