# Setting up a repo

**Run `loopherd start` in the repo.** It checks the install with doctor's
checks, then finds the first step below not yet done and offers it: on a
terminal it asks before running the step, and without one it prints it.
Run it again after each step to get the next one, until it prints the three
commands you'll use from then on (`loopherd view`, `loopherd start` and
`loopherd docs tour`). It explains herd, member, shepherd and lead the
first time a step brings each up, and changes nothing you didn't accept.

The [README](../README.md#a-first-herd) has the short version. This page
walks the same steps with the detail: what `init` writes, the trust dialog,
the shepherd, the lead and its sandbox, and writing a herd file by hand.

Start with loopherd [installed](install.md), herdr running, and the repo
cloned as its main checkout. Then, in order:

1. **Trust the repo in Claude Code.** Members can't start past Claude's
   trust dialog, so accept it once from the main checkout: `cd <repo> &&
   claude`, accept, exit. Every worktree shares it
   ([details](research/claude-workspace-trust.md)).
2. **Write the herd.** In the repo, run `loopherd init`. It asks on a
   terminal and takes flags otherwise (`loopherd init --help`). Follow the
   steps it prints up to `loopherd herds`, filling each `(fill in)`
   placeholder it lists, then review and commit the repo files it added.
   Its last steps, the checks and `loopherd lead`, come below.
3. **Check it.** `loopherd herds` calls the herd file valid, and
   `loopherd feed <herd> --dry-run` lists the tasks you expect.
4. **Open the herd view.** In a new herdr tab, run `loopherd view`. It
   lists each shepherd and whether it is live, then every member, sorted by
   what needs you, with the subagents each is running; Enter focuses the
   selected row's pane, `s` focuses the shepherd (or, with none, starts one in a pane split left of the view, or
   below it with `view.layout` set to `stacked`), `v` switches the view and
   the shepherd between side by side and stacked, saving it as
   `view.layout`, and `t` switches between its phosphor (the
   default), purple-orange, catppuccin and herdr themes (`herdr` follows the theme herdr's own config
   names), remembering the choice as `view.theme` in
   `config.toml`; `x` shows or hides strays. The detail panel sits beside
   the list while it fits, and under the selected member's table otherwise.
5. **Start the shepherd.** Press `s` in the view, run in a pane rather
   than the plugin's popup, to start it beside the view, in the view's
   directory (a plugin pane's workspace directory, not the plugin's). Or in
   another herdr tab, `cd` to the main checkout, run `claude`, and give it
   this first prompt; the skill has it name its herdr agent `shepherd`, so
   `s` then finds it:

   ```text
   You're the shepherd for the <herd> herd in this repo. Run
   `loopherd --skill`, then its Shepherd section,
   `loopherd --skill --section shepherd`, and follow them: feed the herd,
   watch it, verify members' work, and clean up after merges.
   ```

6. **Start the lead,** if the herd file has a `[lead]` table:
   `loopherd lead <herd>`. Run it yourself, or ask the shepherd to. The
   lead, `lead-<herd>`, then feeds and watches the herd's workers within
   the switches you set; the shepherd's watch reads the lead and relays
   its questions to you.

The guide a shepherd or lead follows, from setting up a herd to cleaning up
after merges, is the loopherd skill: `loopherd --skill` prints its router, which names
each role's core (`--section shepherd`, `--section lead`, `--section groom`).

## The lead's sandbox

The lead runs in the Claude Code sandbox, which limits its writes to its
own worktree and loopherd's state dir, so it doesn't change herd files,
`config.toml` or `~/.claude` by mistake. It is a guard rail, not a cage
([D89](decisions/D89.md)).

- **Unix sockets.** It gets none, blocked by Seatbelt on macOS and by
  Claude Code's seccomp filter on Linux and WSL2, where present, so herdr,
  your ssh agent and WSL2's Windows interop are closed to it, unless its
  `[lead]` sets `unix_sockets = "all"`, which reopens all three
  ([D105](decisions/D105.md)). A lead with `merge_guard = "credentials"`
  is refused it ([D114](decisions/D114.md)): `loopherd lead`, `revive` and
  `restart` refuse the pair, `loopherd herd set` refuses an edit that
  makes it, and `loopherd doctor` fails the herd.
- **No seccomp filter.** Where, on Linux or WSL2, Claude Code has no
  seccomp filter to block them, `loopherd doctor` and `loopherd setup` name
  `npm install -g @anthropic-ai/sandbox-runtime`, and the lead isn't
  started or restarted unless its `[lead]` sets `sandbox = "prefer"`; one
  with `merge_guard = "credentials"` isn't started or restarted even then.
  Under `unix_sockets = "all"` the socket check is skipped: the lead isn't
  refused or flagged for open sockets, though `require` still refuses it
  when the sandbox can't start at all.
- **`gh` on macOS.** Every `gh` call a sandboxed lead makes there fails with
  `x509: OSStatus -26276`, so it can't check, review or merge PRs: the
  sandbox blocks the macOS service Go programs check certificates with. To
  allow it, run
  `loopherd herd set <herd> lead.weaker_network_isolation true`, then quit a
  running lead's Claude and run `loopherd revive --name <lead>`. It is off by
  default because, by Claude Code's docs, it opens a
  way to send data out through that service; `loopherd lead`, `revive` and
  `loopherd doctor` warn while it is on, and doctor on macOS names the
  `gh` failure while it is off. It does nothing on Linux or Windows
  ([D488](decisions/D488.md)).
- **After a herdr restart.** herdr brings a Claude back without its launch
  arguments, so a lead comes back outside its sandbox. `loopherd revive` says
  so and names the fix: quit the lead's Claude, then run
  `loopherd revive --name <lead>`. It exits 1 and doesn't prompt the lead to
  go on, unless its `[lead]` sets `sandbox = "prefer"`
  ([D511](decisions/D511.md)). The
  herdr plugin runs that check by itself only with
  [`revive_on_startup`](install.md#startup-revive) on; without it, run
  `loopherd revive` after each herdr restart. A line saying `its sandbox
  couldn't be checked` means the lead may be outside it: run
  `loopherd doctor`, which checks again. This is tested with stand-ins, not
  yet through a real herdr restart, so run `loopherd doctor` after the first
  one.
- **A `gh` token that expires.** `gh auth login` asks for one by default since
  gh 2.108, and a sandboxed lead's `gh` can't renew it. The lead's broker has
  gh do it, looking every 3 minutes ([D512](decisions/D512.md)), and leaves a
  note in the lead's mailbox when that fails. It renews two accounts: the herd's
  `gh_account` as this machine names it, and gh's active account, which a plain
  `gh` or `git fetch` uses. Both are on github.com, or on the server `GH_HOST`
  names. An account on another server isn't renewed, nor is a third account the
  lead's `gh` uses, nor a sandboxed worker's where no lead's broker runs. It
  hasn't been tried with a real expiring token yet. To not depend on it, log in
  with `gh auth login --no-expiring`, which asks GitHub for a token that
  doesn't expire. `loopherd doctor` warns when a lead's token expires and its
  broker isn't running. It also warns, once per herd, when the herd has a
  sandboxed worker but no open lead on this machine and its account's token
  expires. That is only a warning: nothing renews the token until you follow its
  fix. A worker that uses another account than the herd's isn't looked at. A
  `merge_guard = "credentials"` herd uses its own fixed token and needs none of
  this.
- **What still gets past it.** Workers run unsandboxed, so a lead can have
  one act for it, and most of the state dir stays writable to it.
- **The broker.** Its `tell`, `read`, `status`, `feed`, `add`, `prompt`,
  `restart`, `retire`, `release`, `gate` and `land` run in its broker, a process
  `loopherd lead` starts outside the sandbox, which acts only on the lead's
  own herd ([D98](decisions/D98.md)). With the broker down they fail,
  naming `loopherd revive --name <lead>`, which starts it again.
  `loopherd gate <sha>` runs the herd file's `[lead] gate` commands there
  on a pushed commit merged with origin's default branch (`--base` for a
  stacked PR's), so a lead without sockets can still run checks that need
  them ([D149](decisions/D149.md)).
- **Loosened settings.** A lead whose sandbox can't start, or whose sandbox
  your own `~/.claude/settings.json` loosens (an `excludedCommands` or
  `allowWrite` entry, say), isn't started unless its `[lead]` sets
  `sandbox = "prefer"`, which starts it with a warning instead
  ([D100](decisions/D100.md)). A `merge_guard = "credentials"` lead isn't
  started either way; set `merge_guard = "hook"` to start it with the
  warnings.
- **Claude args.** A lead's Claude args (`[lead].args`, else the herd's
  `args`, then the command line) may be only `--model`, `--effort`,
  `--verbose` and `--permission-mode` with `default`, `manual`, `auto` or
  `plan`; any other is refused or warned of the same way, but loopherd's
  own launch flags, `--settings`, `--mcp-config` and `--strict-mcp-config`,
  are refused under both `require` and `prefer`. Under `require`, a lead
  started with an arg now off that list can't be restarted or revived
  until you retire it and run `loopherd lead` again.
- **MCP servers.** A lead starts with none; list the ones it may use, by
  the name `claude mcp add --scope user` gave them, in `[lead]
  mcp_servers`. Those run outside the sandbox.
  Claude Code's own built-in ones, and its artifacts, are denied to it
  ([D490](decisions/D490.md)).

## Git hooks

The git loopherd itself runs in a herd's main checkout and its linked
worktrees has hooks off, as does its git in a member's or gate's clone after
its first checkout. That first checkout keeps hooks on for git-lfs,
but runs none from a folder it writes: a relative `core.hooksPath`, or an
absolute one that leads into the clone, gives way to the clone's own
`.git/hooks` (a path written with `..` isn't fully covered). Any other
absolute one stays. Hooks still run on the push with which `release` deletes
origin's branch, on the git `loopherd update` runs in a source checkout,
`--check` included, and in the commands a herd file names, such as
`after_merge`
([D248](decisions/D248.md)).

## A herd across machines

A herd can run members on more than one machine. One machine, the herd's
host, keeps the herd files and serves them as the herd's authority; the
others pair with it and run members of their own. Each joined machine may
also run its own lead, `lead-<herd>-<host>`, which feeds from the herd's
one queue and reviews and lands only its own machine's members
([D369](decisions/D369.md)).

```bash
# on the herd's host
loopherd authority serve                    # with [authority] listen in config.toml
loopherd herd share <herd>                  # in another terminal, for each herd to show
loopherd authority pair                     # prints the join command

# on the other machine
loopherd authority join https://<host>:<port> --pin <sha256>
loopherd host                               # keep running: syncs this machine's members
loopherd lead <herd>                        # optional: this machine's own lead
```

The joined machine needs its own clone of the repo, at the herd's path or
where its `config.toml`'s `[repos] <herd>` says, and, for someone else's
machine, their own gh login and tracker credentials. Joining shares nothing:
herds of its own [stay private](authority.md#your-own-herds-stay-private).

A lead per machine has limits:

- **Credentials guard.** A joined machine's `lead`, and `revive` of its
  lead, refuse a herd whose `[lead]` has `merge_guard = "credentials"`
  ([D369](decisions/D369.md) item 4).
- **Its own shepherd.** Keep a shepherd's `loopherd watch` over the herd
  running on that machine, as only it can revive the lead's pane; `doctor`
  warns there while none does ([D389](decisions/D389.md)).
- **`herd share`.** The steps above are for a host that runs `serve`
  itself. When a host instead publishes a herd to another machine's `serve`
  with `loopherd herd share`, its members and lead run only on that host
  ([Host on a remote authority](authority.md#host-on-a-remote-authority)).

[Hosting a herd's authority](authority.md) covers each step, [a joined
machine's lead](authority.md#8-read-the-hosts-herds-from-the-joined-machine),
people and roles, and WSL2.

## What `init` writes

`loopherd init` infers the repo, herd name, member prefix, GitHub repo and account,
default branch, and checks from `Cargo.toml` and `package.json`, and on a
terminal asks for each with the inferred value as the default. After a
yes to a lead, it asks each lead switch `config.toml`'s `[lead_defaults]`
leaves unset (off means you do it) and writes the answers there with the
herd; the installers leave them unset, and off a terminal init asks none. For a local
tracker on a GitHub origin, the GitHub repo question defaults to none (no gh
calls, no PR `merged` check); `--no-github` makes that choice off a
terminal. It writes `<herd>.toml`, `<herd>-lead.md` and `<herd>-grill.md` in
`$XDG_CONFIG_HOME/loopherd/herds/` (default `~/.config/loopherd/herds/`;
`LOOPHERD_CONFIG_DIR` replaces the `loopherd` dir), creates the labels the
queue reads for a GitHub tracker, and, uncommitted, adds
`docs/agents/loopherd.md`, a `docs/agents/shepherd.md` runbook stub to fill
in per [runbook.md](runbook.md), a tracker doc if the repo has none, and a
`## loopherd` section in `AGENTS.md`. The tracker can be GitHub issues,
local markdown issue files, or another one you describe. `init --diff`
shows what it would write now, against what it wrote.

On a terminal it also asks whether to add three optional templates: `groom`
(triages unready tasks when the herd runs low), `wayfinding` (research,
domain and prototype tasks) and `grill-batch` (runs grilling tasks marked
for batch mode unattended). Off a terminal they are left out unless named:
`--with groom`, `--with wayfinding`, `--with grill-batch`.
`loopherd herd upgrade` offers them to a herd written without them, and
`groom-single-quotes` to a local tracker's groom prompt written before `init`
single-quoted the paths and comments in its batch lines, where a `$(...)` or
backtick would run; a prompt whose commands or rule on quotes were edited by
hand may be shown the new forms instead. It offers `merged-pr-numbers` to a
herd whose `merged` checks only count the merged PRs, so that they print each
one's number and `after_merge` runs for every merge of a member
([D471](decisions/D471.md)). Whatever it can't place, from a
yes to a template or from a file you reworded, it saves to
`upgrades/<herd>.md` in the state dir, and it ends with a prompt to paste to
your shepherd, who has an agent place it ([D518](decisions/D518.md)). When a
herd name is too long for its groomer's name, `groom-<herd>`, init skips
the groom question, and refuses `--with groom`.

The member prefix starts each member's name: with `mgh`, issue 12's worker is
`mgh-12`, and its grill, batch grill or research member `mgh-grill-12`,
`mgh-grill-batch-12` or `mgh-research-12`. (A local issue's id goes before
`grill-batch` and `research`.) It defaults to the herd name's initials
(`my-game-herd` gives `mgh`), or the first 3 characters of a one-word name;
`--member-prefix <prefix>` sets it off a terminal. Init refuses one that is
over 13 characters, that another herd's templates use, or that reads as a
shepherd's or lead's name. It is written into each template's `name`, so
change an existing herd's there. `herd upgrade`, or init run again on a
terminal, offers to change only an older one that could clash with another
member's: a local herd's research members ([D463](decisions/D463.md)) and
batch grills ([D504](decisions/D504.md)).

Its printed steps also cover adding an origin remote and writing by hand a
repo file init left alone (a symlinked `AGENTS.md`, a doc that would land
outside the repo), each when it applies, and always tailoring the herd to
the repo per "Setting up a project" in
`loopherd --skill --section shepherd`.

## If a spawn blocks on the trust dialog

A spawn that still meets the dialog exits 3 and names the pane. Answer the
dialog there, then run `loopherd prompt <name>` to send the member its
prompt.

## Writing a herd file by hand

A herd is one TOML file in the herds dir, named `<herd>.toml`. A minimal one
with a single template:

```toml
repo = "~/src/my-project"                   # the main checkout
args = ["--permission-mode", "auto"]        # passed to claude (optional)

[template.pr]
params = ["number"]
name = "pr-{number}"
worktree = "pr-review-{number}"             # detached clone; or branch = "..."
prompt = "You're {name}. Run `gh pr checkout --detach {number}` and review it."
```

Then `loopherd add my-project pr 1050`. Feeding the same PR again moves
its clean `pr-review-1050` clone to origin's default branch, except for a
PR from a fork or one whose branch was force-pushed since the last round:
its clone's HEAD is then on no origin branch, so the feed is refused until
you remove the clone, unless a ref of your main checkout holds that commit
(`gh pr checkout 1050` there for a fork PR, or a local branch kept at
the pre-force-push head for a force-pushed one), in which case feed moves
the clone ([D292](decisions/D292.md)). Patterns take `{param}`
placeholders and `{herd}`; `prompt`, `done` and `merged` also take
`{name}`, `{branch}`, `{worktree}` and `{pane}`. A `prompt`, `done` and
`merged` also take `{gh_account}`, the herd's gh account as the machine
running them names it: a joined machine's `[gh_accounts] <herd>`, else the
herd file's top-level `gh_account = "<login>"`, else the first `gh auth
token --user <login>` in a template's `done` or `merged`,
`[template.issue]`'s first (`loopherd herds` shows it). A herd without one
can't add a template whose prompt uses it, and a check using it fails for
that member; `loopherd herds` and doctor warn of both ([D308](decisions/D308.md), [D388](decisions/D388.md)). `init`
writes it wherever a prompt or check names the account, records the login
as `gh_account`, and keeps the login itself only in `[queue]` sources;
`loopherd herd upgrade` offers that rewrite as `gh-account` to a herd init
wrote earlier, naming each prompt or check it leaves for a hand edit ([D350](decisions/D350.md)). And `{requested_by}`: the person whose request
fed or added the member, with their linked GitHub login as `name (@login)`,
or the host's owner person for one started on the host ([D325](decisions/D325.md)). And
`{shepherd}`: the herdr name of the herd's shepherd, `shepherd-<name>` for a
herd file setting `shepherd = "<name>"`, else `shepherd`, for a prompt that
pings it ([D355](decisions/D355.md)). A param used in `name`,
`branch` or `worktree`, or any param of a template with no `name`, must be a
plain word (`[A-Za-z0-9][A-Za-z0-9._-]*`, no `..`). No param may have the name
of a placeholder loopherd fills: `name`, `herd`, `branch`, `worktree`, `pane`,
`gh_account`, `requested_by` or `shepherd`, nor `shepherd_pane` in a template
with `attended = true`. The herd file is refused with `param <name> is a
built-in placeholder`. A `[queue]`, a `[lead]` table and the rest are what
`init` writes; start from its output or from [herd-file.md](herd-file.md).

An optional top-level `stalled_after = <minutes>` (default 30, at least 1)
sets how long a member may sit idle after a paused stop before a watch
says `<member> stalled`; `status` shows it as `stalled <n>m`
([D152](decisions/D152.md)).

### Attended templates

A template with `attended = true` starts a member the human sits in, such
as a grill tied to a card (D112). Only `add` starts one: it focuses the new
pane (`--no-focus` skips that), records the caller's pane and fills a
`{shepherd_pane}` placeholder with it (`herdr agent focus` takes only an
agent's pane, so run `add` from one). If the human is still in the member's
pane, `retire --close` focuses the live shepherd's pane, as the view's `s`
finds it, else that recorded pane, else warns and leaves focus to herdr.
The member hands the human back itself with `loopherd focus-shepherd`,
which focuses the live shepherd only while the human is still in its pane,
and otherwise leaves focus where they went ([D402](decisions/D402.md)). A
grill prompt that `init` wrote before that runs `herdr agent focus
{shepherd_pane}` instead: `loopherd herd upgrade` offers
`grill-focus-shepherd` to reword it. A grill prompt edited by hand is shown
the new step to paste in place of that line. An attended member
holds no `max` slot, is never asked to hand off, and is left out of
`stats`. A watch wakes on its `gone` and its `done` (a grill's PR, D250)
alone, and a lead's watch also on its `merged`.

A grill runs interactively or in batch, where it answers every question
with its pick and the human accepts or overrides by number once
([D132](decisions/D132.md)). In a herd without a `grill-batch` template, the
attended grill `init` writes offers batch in its pane: the human asks for it
there, at the start or partway ("batch the rest") ([D148](decisions/D148.md)). A herd whose queue routes
`grill:batch` cards to a `grill-batch` template
([D179](decisions/D179.md)) picks batch by that label instead: the human
adds it, or the shepherd at the human's request, and that herd's batch grill
always runs unattended as `grill-batch`, never through `add`
([D298](decisions/D298.md)). The attended grill `init` writes for such a herd
starts interactive, though "batch the rest" still works partway, and leaves a
`grill:batch` task unclaimed, asking to be retired. `loopherd herd upgrade`
offers `grill-leaves-batch` to reword a prompt written before that, and
`grill-batch-non-answers` to reword a `grill-batch` prompt written before it
asked again when the comments on its batch held no `accept all`, override or
`discuss`.

### Slotless templates

A template with `slot = false` (default `true`) starts members that hold no
`max` slot: `feed` and `add` don't count them, `add` never warns past `max`
for one, and the watch doesn't count one as an open worker for `no workers
open`, `out of work`, `drained` or `all drained`. Its own `done`, stop and
`gone` events still print. Only `add` starts one, as `max` can't bound
it; `attended = true` implies it (D116).
