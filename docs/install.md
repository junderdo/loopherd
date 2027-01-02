# Installing loopherd

The [README](../README.md#install) has the one-line install. This page has
the rest: the install paths, [Windows](#windows), the extras, updating,
`loopherd setup`, a second machine, uninstalling, and loopherd's herdr
plugin.

## Requirements

- Linux or macOS, x86_64 or aarch64; or Windows, x86_64, with
  [Git for Windows](https://git-scm.com/downloads/win), whose Git Bash
  runs herd commands. WSL2 counts as Linux.
- [herdr](https://herdr.dev/) 0.9.5 or later, running.
- [Claude Code](https://code.claude.com/docs/en/overview) (`claude`).
- On Linux and WSL2, leads also need [bubblewrap and
  socat](https://code.claude.com/docs/en/sandboxing#set-up-linux-and-wsl2)
  for the sandbox they run in.

Every install path puts `loopherd` in place, adds loopherd's Claude hooks
and skill, runs `loopherd setup`, prints a [summary](#the-summary) of what
it chose, runs `loopherd doctor`, whose failures (say, herdr not started
yet) are printed but don't fail the install, and ends on the next step,
`Next: loopherd start`. On Linux and macOS the binary is `~/.local/bin/loopherd`; put `~/.local/bin` on `PATH`. The
Windows installer has [its own folder](#windows) and sets `Path` itself.

## From a release

The latest release, with no clone and no Rust; on Windows, see
[Windows](#windows). Also needs `curl` (or `wget`), `tar`, and `sha256sum`
or `shasum`; the offers below also need `bash`, and the skills and herdr
ones need [`jq`](https://jqlang.github.io/jq/download/).

```bash
curl -fsSL https://junderdo.dev/loopherd/install.sh | sh
```

It picks the build for your OS and arch and checks it against the
release's `SHA256SUMS`. To pin a release:

```bash
curl -fsSL https://junderdo.dev/loopherd/install.sh | LOOPHERD_VERSION=v0.2.1 sh
```

The junderdo.dev script fetches and runs the release's own installer, served
as `https://github.com/junderdo/loopherd/releases/latest/download/install.sh`.

The installer takes no options. It plays the splash, then asks on the
terminal in four titled sections:

1. **Claude Code:** loopherd's [agent types](#agent-types), the
   `mattpocock-skills` plugin, and [allow rules](#allow-rules) for the
   shepherd's loopherd commands.
2. **herdr:** the [herdr plugin](#herdr-plugin) and its key bindings.
3. **Handoffs:** the two handoff limits [`loopherd setup`](#loopherd-setup)
   asks.
4. **After a restart:** whether loopherd also [resumes
   members](#startup-revive).

Each question says what it does and what it changes on your machine, and its
answer is followed by a line with the result. The `mattpocock-skills` plugin
and the herdr plugin are marked `(recommended)` and default to yes, so
pressing Enter at every question gives what the herd templates use. The agent
types, key bindings, allow rules and resuming members are `(optional)` and
default to no. The handoff limits show their default. A section with nothing
to ask says why. In a locale that isn't UTF-8, or with `TERM=dumb`, the
headings and marks are plain ASCII; `NO_COLOR` turns colour off.

With no terminal it installs loopherd and its hooks, skips the extras and
says how to add each. Two environment variables reach it: `LOOPHERD_VERSION` pins a
release, as above, and `LOOPHERD_NO_SPLASH=1` skips the splash:

```bash
curl -fsSL https://junderdo.dev/loopherd/install.sh | LOOPHERD_NO_SPLASH=1 sh
```

**Update:** `loopherd update`, from 0.2.1 on (`--check` to only look,
`--version vX.Y.Z` to pick a release, older ones included). It offers
none of the extras: it refreshes only the agent types and allow rules
loopherd installed and prints the skills plugin's update command. `loopherd setup` still asks,
on a terminal, about each group of settings that is still wholly unset,
lead defaults aside.
Enter at an unset `default_context_limit` saves the tokens shown, so once
setup has asked them an update doesn't ask again; Enter at an unset
`shepherd.context_limit` leaves the shepherd following that default. After it
installs, or finds nothing new, it runs the installed binary's
`loopherd herd upgrade`, which offers each herd what newer init writes;
`--check` counts those instead. v0.2.1 is the first release with
`herd upgrade`, so for a `--version` older than v0.2.1 it skips the
upgrade and says herds weren't offered new features.

**Going back.** An older release can refuse a `config.toml` a newer one wrote,
and doctor then fails with `unknown field`. Before
`loopherd update --version <older>`, read the
[notes](https://github.com/junderdo/loopherd/releases) of each release you
leave: "Breaking changes" says what to edit first.

**Changes it can't place.** When `herd upgrade` can't make a change without
guessing, it shows the text and saves it to `upgrades/<herd>.md` in the state
dir (`~/.local/state/loopherd`). The update then ends with a prompt naming
that file. Paste it to your shepherd: it asks for an agent that places each
change in your own wording, puts repo docs in a PR, and shows you a diff
before it changes any herd settings or prompts.

After an update, restart `loopherd authority serve`, `loopherd host`, any
open `loopherd view` and the shepherd's `loopherd watch` on each machine that
runs them, or the old binary keeps running. On Windows, also run
`loopherd broker-restart <lead>` for each running lead, whose broker keeps the
old build until then. On the machine that runs `serve`, leave nothing on
v0.4.0 or before: `serve` writes a `shared_on` line to `config.toml`
([Share the host's herds](authority.md#share-the-hosts-herds)), which those
versions can't read: an old `feed` there refuses, and so does a lead's through
a broker still on the old build. The line stays when the machine later stops
running `serve` and joins another authority, so the same holds there. Update a
laptop that [shares its herds on another machine's
`serve`](authority.md#host-on-a-remote-authority)
together with that machine, the laptop first: restart its `loopherd host`
before that machine's `serve`. Update the machines that only
follow herds too: an older loopherd there can print a report again or skip one
once the authority has [cut a long mailbox](protocol.md#cut-mailboxes).

## Windows

In PowerShell, with [Git for Windows](https://git-scm.com/downloads/win)
installed:

```powershell
irm https://github.com/junderdo/loopherd/releases/latest/download/install.ps1 | iex
```

It checks the release against its `SHA256SUMS` and unpacks it into its own
folder, `%LOCALAPPDATA%\Programs\loopherd\vX.Y.Z`. The `bin` junction
beside that folder points at the current release, and the installer puts
`bin` on your user `Path`. It removes every other release's folder, newer
ones included, except one whose `loopherd.exe` is still running. Then it
does what `install.sh` does, running the extras' offers through Git Bash;
without Git Bash it skips them, and the first two sections say so.

After a first install, open a new terminal and restart herdr's server from
it. A terminal or server already running keeps its old `Path`, so herdr's
panes may not find `loopherd`; reopening herdr's client leaves the old
server running.

It takes no options. To pin a release:

```powershell
$env:LOOPHERD_VERSION = 'vX.Y.Z'; irm https://github.com/junderdo/loopherd/releases/latest/download/install.ps1 | iex
```

The variable stays set in that PowerShell window; `$env:LOOPHERD_NO_SPLASH = '1'`
skips the splash. **Update:** `loopherd update`, as [above](#from-a-release).

Windows herds are trusted herds with no sandbox
([D248](decisions/D248.md)). A lead won't start there under the default,
`[lead] sandbox = "require"`, and `loopherd doctor` fails on its herd until
you set `prefer`, which runs the lead guarded by its tool hook alone
([D276](decisions/D276.md)):

```powershell
loopherd herd set <herd> lead.sandbox "'prefer'"
```

### When Group Policy blocks `loopherd update`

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
  earlier release, so `loopherd update` offers the release again. The
  by-hand route also skips the refresh of agent types and skills and
  `loopherd setup`. The one-line install is the route that keeps
  `loopherd update` working.

## From source

For contributors, or for the latest `main`, on Linux, macOS or WSL2;
Windows has no source install. Also needs `git`, a
[Rust toolchain](https://rustup.rs/) and
[`jq`](https://jqlang.github.io/jq/download/).

```bash
git clone https://github.com/junderdo/loopherd.git
cd loopherd
scripts/install
```

On a terminal it also offers loopherd's [agent types](#agent-types)
(`builder`, `reviewer`, `researcher`, `scout`), the `mattpocock-skills`
plugin, the allow rules, and loopherd's [herdr plugin](#herdr-plugin) and its
key bindings, in the same sections and with the same defaults as the release
installer.
Unlike the release installer, `scripts/install` takes flags for working
on loopherd: `--with-agents`, `--with-skills`, `--with-herdr-plugin`,
`--with-herdr-keys` and `--with-allows` install one
without asking (naming an extra skips the other offers and setup), and
`scripts/install --help` lists the rest.

**Update:** `loopherd update` (`--check` to only look), which then runs
`loopherd herd upgrade` as a release update does, or
`git pull && scripts/install --update` by hand.

## The summary

Before doctor, each installer (`install.sh`, `install.ps1`,
`scripts/install`) prints one row per choice: what it is, its state, and the
command that changes it. An extra is `yes` (installed now or
before), `no` (declined, or not named beside another `--with-*` flag),
`skipped` (no terminal, or a tool it needs is missing; the offer said why
above), `partly` (agent types where you kept a file of yours), `failed` or
`not offered` (an update, or `install.ps1` without Git Bash). Key bindings
you added on an earlier run and declined this time read `no`. If
`config.toml` doesn't load, the limits rows say so. At any question, Enter
takes the default and Ctrl-D is a no. A release pinned with `LOOPHERD_VERSION`
from before the summary prints none. Doctor's output follows the summary, and
the next step is the last line, also when doctor finds problems. A release
install, piped:

```text
---- Summary ----

  binary                    installed               update: loopherd update
    /home/you/.local/bin/loopherd
  hooks                     yes                     remove: loopherd install-hook --remove
    in /home/you/.claude/settings.json
  agent types               skipped                 add: run the installer again
    it asks on a terminal
  mattpocock-skills plugin  skipped                 add: claude plugin install mattpocock-skills@claude-plugins-official
  herdr plugin              skipped                 add: herdr plugin install junderdo/loopherd/herdr-plugin --ref v0.3.0
  herdr key bindings        skipped                 add: loopherd install-herdr-keys
  allow rules               skipped                 add: loopherd install-allows
  handoff limits            limit default           change: loopherd setup --context
                            shepherd default
                            window from each model
  startup revive            off                     change: loopherd setup --revive-on-startup

doctor: 19 ok, 0 warnings, 0 failures

Next: loopherd start
```

From a checkout, the agent types, skills plugin and herdr plugin rows name
`scripts/install --with-agents`, `--with-skills` and `--with-herdr-plugin`
instead.

## Allow rules

Auto mode can deny a routine `loopherd feed` or `loopherd watch` the
shepherd runs. The allow-rules offer adds `Bash(loopherd <cmd>)` and
`Bash(loopherd <cmd> *)` to `permissions.allow` in Claude's user settings
for the commands a lead runs (`feed`, `add`, `tell`, `report`, `status`,
`retire`, `restart`, …) plus `watch`, `broker-restart`, `lead`,
`spawn` and `shepherd reply`; the offer lists them all above its question. `loopherd install-allows` (or
`scripts/install --with-allows`) adds them without asking, after backing
the settings file up, and writes no deny rules. Your project's own
commands are yours to allow.

It records the rules it added to each settings file in `allows` in
loopherd's state dir, so a run against one file never touches another's. A rule
already in your settings stays yours: it isn't recorded, and nothing
removes it. An update adds rules new to the set and drops recorded ones
taken out of it, asking nothing, and only where you took the offer; a
recorded rule you deleted stays deleted. `loopherd install-allows
--remove`, which `scripts/install --remove` runs, removes only the
recorded rules still there. If `allows` is ever damaged, `install-allows`
stops and changes nothing: fix the file, or move it aside and rerun. Without
it, loopherd treats every allow rule already in your settings as yours.
If a run fails and says `allows` still lists rules it didn't add, a rerun
would take those for rules you deleted: run the `--remove` and install
commands the error gives, in that order. That also brings back any recorded
rule you had deleted.

## Agent types

loopherd ships four Claude Code subagent definitions in the repo's
`agents/` and, only when you say yes (or pass `--with-agents`), copies
them into `~/.claude/agents/`, where they apply to every project on the
machine, not one herd or repo ([D26](decisions/D26.md)). Claude Code never
reads the repo's `agents/` itself: decline the offer and, for Claude, they
don't exist.

| Type | For | Model |
|---|---|---|
| `builder` | Builds one bounded change test first in a named worktree; the only one that edits files. | `sonnet` |
| `reviewer` | Read-only review of a diff against the task's acceptance criteria, findings ranked by severity. | `opus` |
| `researcher` | Read-only answers from primary sources: docs, changelogs, source. | `sonnet` |
| `scout` | Fast read-only search for files, symbols, call sites and config. | `haiku` |

**Who uses them.** A lead or shepherd verifies each PR with the
`reviewer` type, else `loopherd-reviewer`, else a general-purpose
subagent told to stay read-only, so a herd works without them. Members
may launch any of them as subagents. Members don't run as them; a
template can still pick `--agent` through its `args`.

**Name clashes.** Claude Code knows an agent by the `name:` in its
frontmatter, not by its file name, so two kinds of file in
`~/.claude/agents/` clash with a type, and each gets a question:

- **The same file name**, such as a `reviewer.md` you wrote, or edited
  since loopherd installed it: keep yours, overwrite it after a backup, or
  install loopherd's as `loopherd-<name>`.
- **Another file declaring the same `name:`**, such as a `my-review.md`
  with `name: reviewer`, subfolders included: keep yours, or install
  loopherd's as `loopherd-<name>`. There is no overwrite, since replacing
  `reviewer.md` would leave the clash in place. If loopherd's own unchanged
  `reviewer.md` is already there, it is left as is with no question.

Nothing is overwritten unasked. With no terminal to ask on, such as
`scripts/install --with-agents` run from a script, a clash isn't a failed
install: the installer keeps your definition, prints a `kept …` line saying
to rerun it on a terminal to choose, and installs the types that don't
clash.

Each file loopherd installed is recorded with its hash in
`$XDG_STATE_HOME/loopherd/agents.sha256`; an update refreshes only those
still unchanged, and a byte-identical copy you made yourself stays yours
until you say yes.

**Why not the repo's `.claude/agents/`.** Project agents load only for
sessions inside loopherd's own repo, not the projects your herds work on,
and there they'd override your own definitions of the same name.

## `loopherd setup`

`loopherd setup` asks for `config.toml`'s machine-wide settings while
they're unset: what a lead may do by default, the handoff limits, then
whether herdr's startup hook also resumes members (alive leads' brokers
start either way). Each question explains itself under the headings the
installers use, without their numbers. The installers' run asks no lead defaults, so they stay
unset and every switch is off: `loopherd init` asks each unset one right
after a yes to giving the herd a lead, and doctor warns about them only
once a herd file has a `[lead]`. `loopherd setup` run by hand, or
`--lead-defaults`, still asks them. The context window comes from each session's model, and
no limit goes over 80% of it. A model loopherd doesn't know gets a default of
200000 tokens, so a limit of at most 160000, until you set its real window
with `loopherd config set context_windows.<model> <tokens>`;
`context_window` overrides every model's. Token counts take `250k` or `1.5M`,
and a handoff limit may be a percentage of the window (`65%`). Run it again
with `--again`.

With no terminal, setup asks nothing and names the flags for what's unset. On
Windows that includes any run whose stdin isn't a console, such as one with
input from a pipe or `NUL`, or in a Git Bash window without `winpty`.

## What the hooks do

The hooks act only in the herdr panes below; in any other Claude session
they do nothing:

- **A member's**: they record each stop, and each subagent it starts or
  finishes, in its mailbox, note each permission dialog it is about to
  block on (`PermissionRequest`, so `view` and `watch` say why once herdr's
  plugin or a watch records the block), keep its session current across
  `/clear` and resume, and ask an unattended member past its context limit
  for a handoff.
- **A lead's**, besides: they deny the commands its switches leave to you,
  and record that you answered its question.
- **A shepherd's**, once its `loopherd watch` has printed a `shepherd
  handoff` line, which records its pane and session: they record its stops,
  follow its session across `/clear`, giving the new session the handoff it
  wrote, and, once it stops after a handoff, start the wait that restarts it
  in its pane, which your next prompt there cancels.
  `loopherd config set shepherd.self_restart false` turns the restart off
  (`loopherd docs handoffs`).
- **One loopherd labelled**, with a member's question, say: your next
  prompt there clears the label.

`install-hook` backs up `settings.json` before changing it.

The guide a shepherd or lead follows is the loopherd skill: `loopherd
--skill` prints its router, and `--section shepherd`, `--section lead` or
`--section groom` prints a role's core. `install-hook` installs the router
for Claude as SKILL.md, the cores staying in the binary: the file in `~/.agents/skills/loopherd/`, and
`~/.claude/skills/loopherd` a relative symlink to it, as the `skills` CLI
lays out a skill. Beside SKILL.md it writes `references/`: these user docs
(getting started, the tour, setup, install, the glossary, an annotated
herd file, a runbook guide and the authority page), which the skill points to by topic. `loopherd docs [<topic>]`
prints the same text, and `loopherd doctor` warns when the installed copy
doesn't match the binary (`doctor --skills-dir <dir>` checks one written
with `install-hook --skills-dir <dir>`).

## A second machine

To run a herd's members on another machine, install loopherd there the same
way, with herdr and Claude Code, then pair it with the herd's authority:

```bash
# on the herd's host
loopherd authority serve       # keep running; needs [authority] listen in config.toml
loopherd herd share <herd>     # in another terminal, for each herd to show
loopherd authority pair        # in another terminal: prints the join command

# on the new machine: the command pair printed, then the code it asks for
loopherd authority join https://<host>:<port> --pin <sha256>
loopherd host                  # keep running while this machine has members
loopherd doctor                # its authority check says the host answers
```

`serve` refuses to start without an address: [set where it
listens](authority.md#2-set-where-it-listens) first, or pass `--listen`.
Herds the new machine already has [stay
private](authority.md#your-own-herds-stay-private) and keep running.
[Hosting a herd's authority](authority.md) covers the host's `serve`, the
other person's credentials, and WSL2's networking.

## Uninstall

```bash
loopherd install-hook --remove      # add --settings <file> if you installed with one
loopherd install-allows --remove    # the same
rm ~/.local/bin/loopherd
```

On Windows, with every `loopherd` stopped (views, watches, leads' brokers),
in PowerShell:

```powershell
loopherd install-hook --remove
loopherd install-allows --remove
cmd /c rmdir "$env:LOCALAPPDATA\Programs\loopherd\bin"
Remove-Item -Recurse -Force "$env:LOCALAPPDATA\Programs\loopherd"
```

Remove `bin` first, as here: it is a junction, and a recursive delete can
follow it into the release it points at. Then delete the
`Programs\loopherd\bin` entry from your user `Path`, under "Edit environment
variables for your account" in Windows' settings.

Agent types an installer copied are yours to remove: the files listed in
`$XDG_STATE_HOME/loopherd/agents.sha256`, then that file.

## herdr plugin

Optional, once loopherd is installed; it needs the herdr loopherd does,
0.9.5 or later. The installer offers it in its herdr section when
herdr is on `PATH` and the plugin is missing or older than the one it
ships, and from source `scripts/install --with-herdr-plugin` installs or
updates it without asking. When an update leaves the version where it was,
the installer prints the reinstall to run by hand, which installs over the
plugin with no uninstall first. A release install pins the plugin to the
release's tag, and moves an older plugin to the new tag by installing over
it; a failed or declined install leaves the old one, and a disabled plugin
stays disabled. A plugin herdr installed from another GitHub source, such
as a fork, is left as is. Or by hand, from a release or from `main`:

```bash
herdr plugin install junderdo/loopherd/herdr-plugin --ref vX.Y.Z
herdr plugin install junderdo/loopherd/herdr-plugin
```

On Windows the plugin is `herdr-plugin-windows`, whose commands run
`loopherd.exe` from herdr's server's `PATH` with no `sh` wrapper, so a
server already running needs a restart after the install (see
[Events and PR links](#events-and-pr-links)). `install.ps1` offers it the
same way, through Git Bash:

```powershell
herdr plugin install junderdo/loopherd/herdr-plugin-windows --ref vX.Y.Z
```

Before the plugin and key-binding offers, the installer checks the herdr
on `PATH` against loopherd's minimum, the one `loopherd doctor` checks.
On an older herdr, or one whose `herdr --version` it can't read, it warns,
naming the version and the fix, and skips both offers; once herdr is
upgraded, run the installer again, or from source `scripts/install
--with-herdr-plugin --with-herdr-keys`. `loopherd update`, which offers
neither, gives the same warning.

The plugin adds a `loopherd: herd status` action and a `loopherd: open herd view`
action, which opens `loopherd view` in a popup over most of the screen;
`q` or Escape quits the view and closes the popup.

### Updating the plugin

`loopherd update` doesn't move the plugin. After a release install, run the
installer again and say yes to its offer, or install over the plugin at the
new tag, with `herdr-plugin-windows` on Windows:

```bash
herdr plugin install junderdo/loopherd/herdr-plugin --ref vX.Y.Z
```

`herdr plugin update loopherd` refetches the ref the plugin was installed
at, so one pinned to a tag never reaches a newer release with it. It is the
update for a plugin installed without `--ref`, as a source install's is.
`loopherd update` and `loopherd doctor` name the command that fits yours.

### Key bindings

Once the plugin is installed, the installer asks "Add herdr key bindings
for loopherd's plugin?", and `loopherd install-herdr-keys` (or, from
source, `scripts/install --with-herdr-keys`) adds them without asking:
`prefix+m` opens the view and `prefix+shift+m` opens it beside the
shepherd. Both are unbound in herdr 0.9.5's defaults
(`herdr --default-config`). It writes them as `[[keys.command]]` entries
at the end of the `config.toml` herdr reads, after backing it up beside
itself, and reloads a running server. A key your config or herdr's
defaults already hold, or an action you already bound, is skipped with a
line saying why. herdr's keybinds help (`prefix+?`) lists
them under "custom" by their descriptions. `loopherd install-herdr-keys
--remove` takes out only those entries, matched by command and description,
so a binding you wrote by hand from the snippet below, or an earlier
README's, stays. `status` gets no key: its output goes to herdr's plugin
log, not the screen.

Or bind it by hand and run `herdr server reload-config`:

```toml
[[keys.command]]
key = "prefix+m"
type = "plugin_action"
command = "loopherd.view"
description = "herd view"
```

A popup that closes as soon as it opens means the view couldn't start; run
`loopherd view` in a pane to see why.

### View beside the shepherd

`loopherd: open view beside shepherd` (`loopherd.view-beside-shepherd`)
splits the view into a pane beside the shepherd's, the one its last
handoff recorded, leaving focus where it was. With no shepherd recorded,
or its pane gone or no longer the shepherd's, it splits beside the
focused pane (the popup when that fails too), and the view says why. Bind
it the same way, with its own key (install uses `prefix+shift+m`).

`view.layout` in `config.toml` sets the side, for this action and the
view's `s` alike: `side-by-side`, the default, puts the shepherd left and
the view right; `stacked` puts the view on top and the shepherd below.
The view takes 40% of the split. `v` in the view switches a shepherd in
the view's tab to the other layout, moving its pane without restarting
it, and saves the choice as `view.layout`.

```sh
loopherd config set view.layout stacked
```

### Events and PR links

The plugin's event hooks record a member going blocked, or its pane
exiting or closing, or its tab or workspace closing, so the next
`loopherd watch` reports it even when none was running. They follow a
member's pane moved to another tab or workspace.

A Ctrl-click on a GitHub PR link in any pane shows the member that owns
the PR in a popup (herd, live status, template, review round, last
reports; q or Esc closes it). A PR no open member owns opens in the
browser. Clicks reach the plugin only while herdr's `ui.mouse_capture`
is on; with it off, the terminal handles them.

On Linux and macOS the plugin runs the `loopherd` on `PATH`, else
`~/.local/bin/loopherd`; without one, its commands fail with a pointer to
the README's install section. On Windows it needs `loopherd` on herdr's
server's `PATH`, with no fallback and no message: a missing `loopherd.exe`
shows only as a spawn failure in herdr's plugin log (D281). A running server
keeps the `PATH` it started with, so once `install.ps1` adds loopherd's
`bin`, restart herdr's server from a terminal opened after the install:
reopening herdr's client leaves the old server running, and an older terminal
hands the new server its old `PATH`. `where loopherd` in a new shell finding
it proves nothing about the server (D286). Either way the plugin never
installs loopherd or its hooks. herdr shows no action output on screen: read it,
errors included, with `herdr plugin log list --plugin loopherd`.

### Startup revive

After herdr restores a session, the plugin's startup hook starts a broker
for each alive lead recorded on that herdr server. It does this whatever
the config says. To have it also run the full `loopherd revive`
(resuming members herdr didn't bring back and prompting leads to re-arm
their watch), answer yes when `loopherd setup` asks, or run
`loopherd config set herdr_plugin.revive_on_startup true`. That writes:

```toml
[herdr_plugin]
revive_on_startup = true
```

The full revive is off without that key. herdr shows nothing of its run,
so the full revive leaves a `note` in each lead's mailbox instead, which
the shepherd's watch shows. The note also says when herdr brought a lead back
[outside its sandbox](setup.md#the-leads-sandbox), and how to fix it. With the
key off nothing says so until you run `loopherd revive` or `loopherd doctor`.

Remove the plugin with `herdr plugin uninstall loopherd`.
