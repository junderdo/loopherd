# The merge guard

What keeps a lead with `merge` off from merging: its `[lead]
merge_guard`, `"hook"` (the default) or `"credentials"`.

## In a lead's pane

To the lead:

When `merge`, `install` or `rebase` is off, the PreToolUse hook also
blocks the Bash commands that need it (`gh pr merge` or the merge API, a
`scripts/install`, `loopherd install-hook` or `loopherd update`, a rebase or
force-push), in
your pane and in any Claude nested in it, with a line naming the switch;
ask instead. A herd file or `config.toml` it can't read blocks all three. A `feed` from
your pane runs none of `after_merge` when the hook would deny any command
in it, leaving a `note` naming why; that run counts as done, so run the
commands it held back by hand or ask the human to. The hook reads only
commands written out plainly, to catch a slip; it is not the boundary,
so a form it doesn't read (a `bash -c`, a variable, a script) is no more
yours to run. It denies
broadly: `gh pr merge --help`, `git rebase --abort` and any `curl` to a
PR's merge endpoint are denied too, so ask the human to run a `rebase
--abort`, and check merges with `gh pr view <n> --json state`. With
`merge` off, your watch also tells the human of every merge to the repo's
default branch (`[lead] merge_guard = "hook"`, the default), so expect
that ping for merges the human makes, but not for an attended member's
(D140).

## The merge alert

A lead's watch also sends `merge_alert`, with `{text}` the PR's number and
URL, once per PR merged into its repo's default branch, when its `[lead]`
has `merge` off and `merge_guard = "hook"` (the default). The lead runs
with the human's credentials, so a merge the human didn't make shows up.
The lead's first lookup only marks where its window starts, so no earlier
merge is sent; later ones run at most once a minute across its watches,
only while `kinds` holds `merge_alert`, and a re-armed watch catches up on
merges it missed. An attended member's merge sends none, retired or not, unless a later
member of the herd took its branch; the watch prints `<name> merged` only
while it is open (D140, D187). A lookup that fails
warns on the watch's stderr. Not covered: pushes straight to the branch,
merges after the lead's watch stops for good (a drained lead), and an
attended member retired before its merge, which nothing announces. A `credentials` lead can't merge, so it
gets no alert.

## Split credentials

To guard a `merge = false` lead with split credentials instead, set
`[lead] merge_guard = "credentials"` (or answer `init`'s question), then
have the human run `loopherd merge-guard <herd>` with their own gh login.
It makes the deploy key under `<config dir>/credentials/`, adds it to the
repo, creates or updates the rulesets on the default branch and on
force-pushes, writes `Host loopherd-<herd>` into `<config dir>/ssh/config`,
and prints the rest for the human: `Include <config dir>/ssh/config` as the
first line of `~/.ssh/config` (once; loopherd never writes `~/.ssh`), and
the web-UI steps for the token stored at `<herd>.token`, made signed in to
GitHub as the herd's gh account: its members claim issues as the token's
user, and the claim check counts only that account's claims. The lead won't
start without its key and token, with `install = true`, or unless its
herd sets `[worker] sandbox = "require"`; `loopherd doctor` checks the
key, the token and whose it is, the Include, the `Host` block and the rulesets.

A `merge_guard = "credentials"` lead can't have `[lead] unix_sockets =
"all"`: `lead`, `revive` and `restart` refuse the pair, `herd set` and
`herd unset` refuse an edit that makes it, `loopherd herds` calls the herd
file invalid, and doctor fails it. Where Claude Code's seccomp filter can't
block Unix sockets, it is refused under both `require` and `prefer`.

From the lead's side: if your `[lead]` has
`merge_guard = "credentials"` (D95), gh instead uses a token
that can open and update pull requests but not merge or write contents,
git pushes over ssh with the herd's deploy key, and the files holding the
human's own GitHub credentials and ssh keys are unreadable. Pushes to the default
branch and force-pushes are refused by GitHub; ask the human.
