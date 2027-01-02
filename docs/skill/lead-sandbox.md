# A lead's sandbox

To the lead: what its sandbox allows and how to work inside it. The
merge guard's split credentials: `loopherd docs merge-guard`.

Your Claude runs in the Claude Code sandbox, from
settings loopherd writes for you to `<config dir>/sandbox/<you>.json`
(D89, building D83; D97, D111). Bash can write only to your own
worktree, your own `handoffs/<you>/` in loopherd's state dir, and temp
files; writes elsewhere, herd files, `config.toml`, those settings,
`~/.claude`, `reports/` (every mailbox, yours included), other agents'
handoffs, `paused/`, each shepherd's record (`shepherd.json`,
`shepherd-<name>.json`) and the ledger among them, fail
(`Read-only file system`, or a denied command or Edit). Your file tools,
and Bash's redirects, `cat` and `tee`, can't write the state dir at all,
so write your handoff with `loopherd handoff`. A plain `loopherd reports`
fails too, since it marks reports read in `reports/`; `--all` works. Processes a
command leaves behind end with it, so keep long waits as background
tasks. Each Bash call also has its own pid namespace: `pgrep` or `kill`
sees only processes that same call started, so polling from another call
reads done at once, and only TaskStop stops another call's shell. Run the
long command itself as the background task and act on its completion
notification. A wait inside that one call uses `cmd & pid=$!; …; wait
$pid`; if it must use `pgrep -f <pattern>`, that matches the waiting
shell's own command line, which holds the pattern, so bracket a letter
(`pgrep -f "[t]arget-…"`). `loopherd report`, `tell`, `read`, `status`,
`restart` (`--self` included), `prompt`, `feed`, `add`, `retire`, `release` and `gate` don't call
herdr or write your mailbox themselves: they hand the operation to your broker, a process
outside the sandbox that `loopherd lead` started for you, in any form.
`feed`, `add`, `restart`, `retire` and `release` run one at a time, so a
running `feed` holds up the others; `report`, `tell`, `read`, `prompt`
and `restart --self` run beside it, and `status` and `gate` each in
a lane of their own.
Your `status` shows your own herd alone, with no strays, and refuses
`--strays`. With no broker running they fail at once, naming the
shepherd's `loopherd revive --name <you>`. Your `report` fails that way
too, so say so in your last message and end your turn.
Your `watch` still calls herdr itself, not through your broker. Run
`loopherd watch` bare, as its own Bash call, to run it outside the
sandbox (D104), and `scripts/install` or a bare `loopherd update` (no
flags) too with `install` on: a
`cd x &&`, a redirect, `$(…)` or a path to the binary keeps it inside,
where it can't write its files in `reports/`; a `scripts/install` kept
inside fails with an error saying to run it bare. Your watch refuses `--settings`. `revive` is the shepherd's
or the human's. `tell`, `read`, `restart` and `prompt` reach only your
own herd's unretired workers, and `retire` and `release` only your
herd's workers, retired or not; `retire --close` and `release` also keep
a worktree or refuse when the ledger puts one anywhere its herd file
wouldn't, and your broker refuses `retire --force` and
`release --drop-branch`, which are the human's.
`loopherd spawn --worktree` is the human's: its clone sits beside
yours, where you can't write; use `loopherd add` instead. Every host is
reachable, and gh and git use the human's credentials as before, except
any behind a Unix socket (a keyring, an ssh agent, Git Credential Manager
through WSL2 interop), which the sandbox closes and the first failing call
shows (D105); ask the human. On macOS every gh call fails with
`x509: OSStatus -26276` unless your herd sets
`[lead] weaker_network_isolation = true`, which only the human does (D488);
git over https still works. A `gh`
token that expires (what `gh auth login` makes since gh 2.108) can't be
renewed from inside the sandbox, as gh's own folders aren't writable
there, so your broker has gh renew it outside, every 3 minutes (D512).
It renews two accounts: gh's active one, which a plain `gh` or `git fetch`
uses, and your herd's. That is on a joined machine the one `[gh_accounts]`
names for your herd, else the herd's `gh_account`, else the login its
templates' `done` or `merged` checks name. Both are on github.com, or the
server `GH_HOST` names; an account on another server isn't renewed. When gh
and `git fetch` fail with HTTP 401, your broker isn't running, its renewal
failed, which it notes in your mailbox for the shepherd, by account, or your
gh is using a third account or another server: ask for
`loopherd revive --name <you>`, or for the human to run `gh auth login`.
With `gh auth login --no-expiring` the human gets a token that never needs
this. The
sandbox gives you no Unix sockets (Seatbelt on macOS; on Linux and WSL2,
Claude Code's seccomp filter, where present), so `herdr`, an ssh agent and WSL2's Windows programs fail
inside it (`Operation not permitted`), unless your herd sets
`[lead] unix_sockets = "all"`, which only the human does. A lead started
as `(lead, sockets open)` has them all. Workers
run unsandboxed and most of the state dir stays writable to you;
neither is yours to use against the sandbox. The sandbox
is a guard rail the human set, not the whole boundary: when it refuses
something, ask; don't route around it through herdr, a member or
another tool.

## Herd files and config

Herd files and loopherd's config are the human's. The hook always
denies `loopherd herd set`, `unset`, `remove` and `rename` in your pane, and also
`loopherd lead-defaults --set`, `loopherd config set` and `unset`,
`loopherd setup`, and `scripts/install --lead-defaults`, `--context` or
`--revive-on-startup`, whatever your switches, so you can't loosen your
own limits. `loopherd herd get`, `loopherd config get` and `loopherd
lead-defaults` are fine. Ask for a change instead.
