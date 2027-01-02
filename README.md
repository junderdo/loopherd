# loopherd

<img width="666" height="374" alt="loopherd splash animation" src="https://github.com/user-attachments/assets/bc27723b-1ee9-4b1f-afea-e8bc408d9022" />

Herd your coding agents. loopherd is a Rust CLI and TUI that groups Claude
Code agents into **herds** that keep working across sessions and restarts
and bring you only what needs a human. It layers on
[herdr](https://herdr.dev/), the terminal multiplexer the agents run in,
which knows whether each one is working, blocked, or done.

Coding agents stop when their task does. One waits on a question, one
finished an hour ago with nothing to do next, one died with the last reboot,
and nothing moves until someone notices. loopherd gives that job to agents:

- Each herd has a **lead**, an agent that feeds it tasks from your issue
  queue, watches its members and checks what they finish.
- Above the leads is the **shepherd**, the one agent you talk to. It starts
  the leads and brings you the questions and decisions you've kept for
  yourself.
- You set the limits, answer questions and merge. The herds run themselves
  in between.

![loopherd view of a herd with all 5 slots full: the lead and three members done, two members working, the selected member's detail panel with its PR report, the latest events, and the key row](docs/images/loopherd-view.png)

## What it does

- **Queues**: `loopherd feed` fills a herd's free slots from a task source,
  such as a repo's `ready-for-agent` issues, and retires members whose work
  is done.
- **Templates**: a herd file declares once how a task becomes a member
  (name, branch, prompt). Each worker gets its own clone of the repo,
  trusted in Claude Code so it starts without the trust dialog.
- **Leads**: a lead runs a herd's loop unattended, in Claude Code's
  sandbox, within the switches you set (merge, install, rebase and so on).
  A switch left off becomes a question to you.
- **Mailbox**: members report to a mailbox, and `loopherd watch` wakes the
  shepherd, or notifies you, when one needs you.
- **Revival and handoff**: a ledger records each member's task and Claude
  session, so `loopherd revive` brings members back after a reboot or a
  closed tab, and a member near its context limit hands off to a fresh
  session.
- **One view**: `loopherd view` shows every member across repos, sorted by
  what needs you, with each member's PR, gates, subagents, and why it's
  blocked.
- **Across machines**: a herd can span machines through an
  [authority](docs/authority.md). The herd's host serves it, a laptop
  pairs with it and runs members from the same queue, and a phone page
  steers it on the LAN, where an owner can message the shepherd and read its
  replies. Each machine's own herds, the host's too, stay private until
  `loopherd herd share <herd>` publishes one. A machine can share herds and
  run members of herds it follows at once, and `status`, `watch` and `view`
  there cover them all together. The phone can't message the shepherd of a
  herd a laptop shares on the desktop's `serve` yet.

## Is it for you?

- It starts and tracks **Claude Code** sessions only.
- It needs **herdr**: every member runs in a herdr pane.
- Tasks come from a **queue**: GitHub issues, local markdown issue files,
  or any tracker with a command that lists the tasks ready to work.
- The shepherd and each lead are Claude sessions of their own, so they
  spend tokens beside the workers. A herd can run without a lead; the
  shepherd then does the lead's job.

## Requirements

- Linux or macOS (x86_64 or aarch64), or Windows (x86_64). WSL2 counts as
  Linux.
- [herdr](https://herdr.dev/) 0.9.5 or later, running.
- [Claude Code](https://code.claude.com/docs/en/overview) (`claude`),
  logged in.
- `git`, and for a herd on a GitHub repo the [GitHub CLI](https://cli.github.com/)
  (`gh`), logged in.
- On Linux and WSL2, leads also need [bubblewrap and
  socat](https://code.claude.com/docs/en/sandboxing#set-up-linux-and-wsl2)
  for their sandbox.
- On Windows, [Git for Windows](https://git-scm.com/downloads/win): herd
  commands run through its Git Bash.

`loopherd doctor` checks the setup and prints each failure with its fix.

## Install

Linux, macOS and WSL2:

```bash
curl -fsSL https://junderdo.dev/loopherd/install.sh | sh
```

Windows, in PowerShell:

```powershell
irm https://github.com/junderdo/loopherd/releases/latest/download/install.ps1 | iex
```

Either installs the latest
[release](https://github.com/junderdo/loopherd/releases), checked against
its `SHA256SUMS`, adds loopherd's Claude hooks and skill (backing up
Claude's `settings.json` first), runs `loopherd setup`, prints a summary of
what it chose, runs `loopherd doctor`, and ends on the next step,
`Next: loopherd start`. On a terminal it asks in four titled sections, which
also offer each optional extra: [agent types](docs/install.md#agent-types),
the `mattpocock-skills` plugin, loopherd's
[herdr plugin](docs/install.md#herdr-plugin) and its key bindings, and
[allow rules](docs/install.md#allow-rules). The extras need `bash`, and the
skills and herdr ones need [`jq`](https://jqlang.github.io/jq/download/);
it skips the ones it can't install, or all of them without a terminal, and
the summary says which.

- On Linux, macOS and WSL2 the binary is `~/.local/bin/loopherd`; put
  `~/.local/bin` on `PATH`.
- On Windows each release unpacks into its own folder under
  `%LOCALAPPDATA%\Programs\loopherd`, and the installer puts the `bin`
  junction beside those folders, which points at the current release, on
  your user `Path`. A terminal or herdr server already running keeps its
  old `Path`: open a new terminal and restart herdr's server from it, or
  herdr's panes may not find `loopherd`.
- The installers take no options. Pin a release with
  `LOOPHERD_VERSION=vX.Y.Z` in front of `sh`, or `$env:LOOPHERD_VERSION`
  on Windows.

From source, on Linux, macOS or WSL2 (needs `git`, [Rust](https://rustup.rs/) and
[`jq`](https://jqlang.github.io/jq/download/)):

```bash
git clone https://github.com/junderdo/loopherd.git
cd loopherd
scripts/install
```

Update and check:

```bash
loopherd update    # --check only looks
loopherd doctor
```

`loopherd update` doesn't move the herdr plugin;
[docs/install.md](docs/install.md#updating-the-plugin) says how to.

[docs/install.md](docs/install.md) has the extras, unattended installs,
`loopherd setup`, a second machine and
[uninstalling](docs/install.md#uninstall).

### Windows notes

Windows herds are trusted herds with no sandbox
([D248](docs/decisions/D248.md)). A lead won't start there until you set
`sandbox = "prefer"` in the herd file's `[lead]` table, which runs it
guarded by its tool hook alone ([D276](docs/decisions/D276.md));
`loopherd doctor` fails on a herd that still needs it.

A Group Policy execution policy can block `loopherd update`, though not the
one-line install; [docs/install.md](docs/install.md#windows) has the two
ways around it, and where the installer puts things.

## A first herd

In a herdr pane, in the main checkout of a repo you want agents to work
on:

```bash
cd ~/code/my-app
loopherd start
```

Each run finds the first setup step not yet done, says what it is, and
asks before running it. Run it again after each step:

1. **Readiness**: `loopherd doctor`'s checks, each failure with its fix.
2. **A herd**: `loopherd init` writes the herd file, asking for what it
   can't infer. Follow the steps it prints: fill in each `(fill in)`
   placeholder it lists, then review and commit the repo files it added.
3. **Claude's trust**: run `claude` in the repo once and accept the trust
   dialog.
4. **A shepherd**: `loopherd view` opens in a new herdr tab with the
   shepherd beside it.
5. **A lead**: `loopherd lead <herd>`, if the herd has one.
6. **A ready task**: with a task ready, it offers `loopherd feed <herd>`,
   which starts a member per ready task. With none ready and no members
   yet, it only says how to mark a task ready in the herd's tracker; once
   one is, the next run offers feed.

Your first pull request comes from that task.
[docs/getting-started.md](docs/getting-started.md) (also `loopherd docs
getting-started`) says what each step does and defines the terms, and
[docs/setup.md](docs/setup.md) walks the same steps by hand: what `init`
writes, the lead's sandbox, and writing a herd file yourself.

From then on:

```bash
loopherd view         # watch the herds and their members; s brings up the shepherd
loopherd start        # check the setup again and say what's next
loopherd docs tour    # every command, grouped by what it's for
```

**When you're unsure how to do something, ask your shepherd.** It is the
Claude session you work in beside the herds, and `s` in `loopherd view`
focuses it, or starts one beside the view when none is live. It reads
loopherd's guide (`loopherd --skill`), so ask it things like "how do I
pause a herd?" or "why didn't feed spawn anything?", and it can run the
commands for you.

## Where to go next

- [docs/install.md](docs/install.md): install paths and extras, updating,
  `setup`, uninstalling, the herdr plugin.
- [docs/setup.md](docs/setup.md): setting up a repo, the lead's sandbox,
  hand-written herd files.
- [docs/herd-file.md](docs/herd-file.md): an annotated herd file and lead
  prompt; [docs/runbook.md](docs/runbook.md): what a project's shepherd
  runbook holds.
- [docs/authority.md](docs/authority.md): a herd across machines, pairing
  and joining its authority, people and roles, the phone page.
- [docs/tour.md](docs/tour.md): every command, grouped by what it's for.
  `loopherd --help` and `loopherd <command> --help` give every flag.
- [CONTEXT.md](CONTEXT.md): the glossary, from herd and shepherd to ledger.
- `loopherd --skill`: the guide the shepherd and leads follow.
- [Releases](https://github.com/junderdo/loopherd/releases): what changed
  in each version, and what to do when upgrading.
- [docs/wayfinding.md](docs/wayfinding.md): direction, decisions and open
  questions; [docs/research/herdr.md](docs/research/herdr.md): what herdr
  offers; [docs/releasing.md](docs/releasing.md): how releases are cut.

## Contributing

loopherd is also a loop-engineering experiment: much of it is written by
agents pulling cards from the private
[Trello board](https://trello.com/b/MtiTIrp1/loopherd), with tests and
lints as the back-pressure. Agent instructions start at
[AGENTS.md](AGENTS.md); the card workflow is
[docs/agents/issue-tracker.md](docs/agents/issue-tracker.md).

```bash
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test   # the phone page's tests need node
LOOPHERD_LIVE=1 scripts/herdr-dev cargo test --test live   # against a dev herdr session
scripts/trello help                                        # needs TRELLO_API_KEY / TRELLO_TOKEN
```

## License

GPL-3.0. See [LICENSE](LICENSE).
