# loopherd

<img width="666" height="374" alt="Adobe Express - Adobe Express - loopherd-splash" src="https://github.com/user-attachments/assets/bc27723b-1ee9-4b1f-afea-e8bc408d9022" />

Herd your coding agents. loopherd is a Rust CLI and TUI for Linux and macOS
that groups Claude Code agents into **herds** that run themselves across
sessions and restarts and bring you only what needs a human. It layers on
[herdr](https://herdr.dev/), which runs the terminals and knows whether each
agent is working, blocked, or done.

Coding agents stop when their task does. One waits on a question, one
finished an hour ago with nothing to do next, one died with the last reboot,
and nothing moves until someone notices. loopherd is a human-in-the-loop
harness that gives that job to agents. Each herd has a **lead** that feeds
it tasks from your issue queue, watches its members and checks what they
finish. Above the leads is the **shepherd**, the one agent you talk to. It
starts the leads and brings you only the questions and decisions you've kept
for yourself. The herds run themselves in between.

![loopherd view of a herd with all 5 slots full: the lead and three members done, two members working, the selected member's detail panel with its PR report, the latest events, and the key row](docs/images/loopherd-view.png)

- **Templates**: declare once how to spawn a member (repo, branch, prompt),
  then `loopherd add <herd> <template> <params…>`. Each worker gets its own
  clone of the repo, trusted in Claude Code so it starts without the trust
  dialog.
- **Queues**: `feed` fills a herd's free slots from a task source, such as
  a repo's `ready-for-agent` issues, and retires members whose work is done.
- **Leads**: a lead member runs a herd's loop unattended, in Claude Code's
  sandbox, within switches you set.
- **Mailbox**: members report to a mailbox, and `watch` wakes you, or
  notifies you, when one needs you.
- **Revival and handoff**: a ledger of each member's task and Claude
  session, so a reboot or closed tab loses nothing, and a member near its
  context limit hands off to a fresh session.
- **Across machines**: a herd can span machines through an
  [authority](docs/authority.md). The herd's host serves it and
  prints a code with `loopherd authority pair`; a laptop joins with
  `authority join --pin`, then runs members
  and its own lead from the herd's one queue, and a phone page steers it
  on the LAN.
- **One view** of every member across repos, sorted by what needs you,
  with each member's PR, gates, subagents, and why it's blocked.

## New since 0.2.0

- `loopherd update` updates a release or a source install in place, then
  offers each herd what newer init writes (`loopherd herd upgrade`), unless
  `--version` names a release older than v0.2.1, the first with
  `herd upgrade`.
- The release installer asks about each extra as it installs: [agent
  types](docs/install.md#agent-types), the `mattpocock-skills` plugin, the
  herdr plugin and its key bindings.
- The view lists each member's running subagents, and `view.layout` (or
  `v` in the view) puts the shepherd beside it or below it.
- The context window comes from each session's model; limits take `250k`
  or `65%`.
- herdr's startup hook always starts alive leads' brokers; `setup` asks
  whether it should also revive members.
- `loopherd gate <sha>` runs the herd's `[lead] gate` commands for its
  sandboxed lead, outside the sandbox. The view shows each member's queued
  or running gate, and the lead's row sums its gate lane.
- `watch` says when a member has stalled: idle after a paused stop for
  `stalled_after` minutes (30 by default).
- `status` and the view show a worker that reported `done` and has stopped
  as `in review`, not herdr's `done`. The view's `PR` column shows each
  member's PR. A lead's reviewer row names the member whose PR its
  description names (as `PR <n>`), when only that member of its herd holds
  it, and that member's status adds `· reviewer running`.
- A member blocked on a permission prompt says why (`permission: <tool>
  <target>`) in `watch`, its notification and the view, through the new
  `PermissionRequest` hook that `install-hook` adds.
- Each lead's broker records its gate runs, and `loopherd stats` adds
  `gates`, `re-gates`, `gate time` and `lead wait` to each retired run
  started since its herd's first recorded gate run.
- `loopherd herd upgrade` offers existing herds the `groom` template that
  `init --with groom` writes.

## Requirements

- Linux or macOS, x86_64 or aarch64.
- [herdr](https://herdr.dev/) 0.9.5 or later, running.
- [Claude Code](https://code.claude.com/docs/en/overview) (`claude`).
- On Linux and WSL2, leads also need [bubblewrap and
  socat](https://code.claude.com/docs/en/sandboxing#set-up-linux-and-wsl2)
  for their sandbox.

## Install

```bash
curl -fsSL https://junderdo.dev/loopherd/install.sh | sh
```

It installs the latest release as `~/.local/bin/loopherd` (put
`~/.local/bin` on `PATH`), adds loopherd's Claude hooks and skill (backing
up `settings.json` first), runs `loopherd setup`, and finishes with
`loopherd doctor`. It takes no options: it asks about each extra ([agent
types](docs/install.md#agent-types), skills, the herdr plugin, herdr key
bindings) as it installs; all but the agent types need
[`jq`](https://jqlang.github.io/jq/download/), and it skips them without
it. When the herdr on `PATH` is older than loopherd supports, or its
version can't be read, it warns and skips the
herdr plugin and key bindings. With no terminal it installs loopherd and its
hooks and skips the extras.
Unattended installs of the extras go through `scripts/install`'s flags,
from a checkout. Pin a release with `LOOPHERD_VERSION=v0.2.1` in front of
`sh`. Update with
`loopherd update` (0.2.1 or later).

On Windows, in PowerShell (needs [Git for Windows](https://git-scm.com/downloads/win)):

```powershell
irm https://github.com/junderdo/loopherd/releases/latest/download/install.ps1 | iex
```

It unpacks each release into its own folder under
`%LOCALAPPDATA%\Programs\loopherd` and puts that folder's `bin` junction,
which points at the current release, on your user `Path`. Then it does
what `install.sh` does, running the extras' offers through Git Bash.
`loopherd update` runs it too. Windows herds are trusted herds with no
sandbox ([D248](docs/decisions/D248.md)); a lead runs there under
`[lead] sandbox = "prefer"`, guarded by its tool hook alone
([D276](docs/decisions/D276.md)).

A Group Policy execution policy that blocks unsigned scripts blocks
`loopherd update`, which runs `install.ps1` as a file, but not the
one-line install, which execution policy doesn't cover. `loopherd update`
says so and prints both ways to install the release:

- The one-line install, pinned:
  `$env:LOOPHERD_VERSION = 'vX.Y.Z'; irm https://github.com/junderdo/loopherd/releases/download/vX.Y.Z/install.ps1 | iex`
- By hand: download `loopherd-x86_64-pc-windows-msvc.zip` and `SHA256SUMS`
  from the release, check that `Get-FileHash -Algorithm SHA256` of the zip
  matches its line in `SHA256SUMS`, unpack it into
  `$env:LOCALAPPDATA\Programs\loopherd\vX.Y.Z`, run `cmd /c rmdir bin` then
  `cmd /c mklink /J bin vX.Y.Z` in `$env:LOCALAPPDATA\Programs\loopherd`,
  then `loopherd install-hook`. This leaves the install record on the
  earlier release, so `loopherd update` offers the release again, and
  skips the refresh of agent types and skills and `loopherd setup`. The
  one-line install is the route that keeps `loopherd update` working.

From source (needs `git`, [Rust](https://rustup.rs/) and
[`jq`](https://jqlang.github.io/jq/download/)):

```bash
git clone https://github.com/junderdo/loopherd.git && cd loopherd && scripts/install
```

To uninstall: `loopherd install-hook --remove` and
`rm ~/.local/bin/loopherd`. The installer's extras, the optional herdr
plugin and its key bindings, and the rest are in
[docs/install.md](docs/install.md).

## A first herd

New here? Run `loopherd start`: each run offers the next setup step.
[docs/getting-started.md](docs/getting-started.md) (also `loopherd docs
getting-started`) says what each step does and defines the terms.

By hand, with herdr running, in a repo's main checkout:

```bash
cd ~/code/my-app && claude        # accept the trust dialog once, then exit
loopherd init                     # write the herd; it asks for what it can't infer
loopherd feed my-app --dry-run    # list the tasks you expect
loopherd view                     # in a new herdr tab; press s to start your shepherd
loopherd lead my-app              # start the lead, which feeds and watches the herd
```

`init` prints the steps it leaves to you: fill each `(fill in)` placeholder
it lists, then review and commit the repo files it added. `loopherd herds`
checks the herd file. Run `loopherd lead` yourself, or ask the shepherd to.

**When you're unsure how to do something, ask your shepherd.** The shepherd
is the Claude session you work in beside the herd. `loopherd view` lists
each shepherd above the herds and says whether it is live; `s` there
focuses the selected shepherd, or the selected herd's, or starts it beside the view when it
isn't live; with the herdr
plugin's key bindings, `prefix+shift+m` opens the view beside it. It reads
loopherd's guide (`loopherd --skill`), so ask it things like "how do I pause
a herd?" or "why didn't feed spawn anything?", and it can run the commands
for you.

[docs/setup.md](docs/setup.md) walks these steps with the detail: what
`init` writes, the trust dialog, the lead's sandbox, and writing a herd file
by hand.

## Where to go next

- [docs/install.md](docs/install.md): install paths and extras, updating,
  `setup`, uninstalling, the herdr plugin.
- [docs/setup.md](docs/setup.md): setting up a repo, the lead's sandbox,
  hand-written herd files.
- [docs/authority.md](docs/authority.md): a herd across machines, pairing
  and joining its authority, people and roles, the phone page.
- [docs/tour.md](docs/tour.md): every command, grouped by what it's for.
  `loopherd --help` and `loopherd <command> --help` give every flag.
- `loopherd --skill`: the guide the shepherd and leads follow.
- [docs/wayfinding.md](docs/wayfinding.md): direction, decisions and open
  questions; [docs/research/herdr.md](docs/research/herdr.md): what herdr
  offers; [docs/releasing.md](docs/releasing.md): how releases are cut.

## How it's built

loopherd is also a loop-engineering experiment: much of it is written by
agents pulling cards from the
private [Trello board](https://trello.com/b/MtiTIrp1/loopherd), with tests and lints
as the back-pressure. Agent instructions start at [AGENTS.md](AGENTS.md);
the card workflow is
[docs/agents/issue-tracker.md](docs/agents/issue-tracker.md).

```bash
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test   # the phone page's tests need node
LOOPHERD_LIVE=1 scripts/herdr-dev cargo test --test live   # against a dev herdr session
scripts/trello help                                        # needs TRELLO_API_KEY / TRELLO_TOKEN
```

## License

GPL-3.0. See [LICENSE](LICENSE).
