# Git LFS locks on the real hosts

Settles what D299 left open. Probed 2026-12-17 (LH-1201) on WSL2 with
**git-lfs 3.8.1** and **Claude Code 2.1.351**.

## Bottom line

| Question | GitHub (real run) | GitLab (source only, **not run**) |
|---|---|---|
| Second lock by the same user | Refused: `409`, `Lock exists`, exit 2 | Refused: `409`, `already locked` |
| Who may `--force` another's lock | Repository admin | Maintainer or Owner |
| Sandboxed worker reaches the lock API | Yes over HTTPS; **no** with an SSH remote and default sandbox settings | Not checked |

D299's `409` assumption holds on GitHub. Three things D299 doesn't
allow for:

1. `git lfs locks --json` **hides failures**: it prints `[]` and exits 0.
2. The CLI shows neither the HTTP status nor a host-independent message for
   a held lock.
3. A sandboxed worker can't read `~/.ssh`.

## How GitHub was probed

A private repo `snuedev/lfs-lock-probe-lh1201`, deleted afterwards, with
`git lfs track --lockable '*.bin'`. git-lfs was the official v3.8.1
`linux-amd64` release, checksum verified. Two identities:

- **User**: `snuedev`, the repo's admin.
- **Deploy key**: a write deploy key on that repo. GitHub treats it as a
  separate lock owner, named `Key <fingerprint> (<owner>/<repo>)`.

HTTP statuses and bodies come from
`GIT_TRACE=1 GIT_CURL_VERBOSE=1 git lfs …`. With an SSH remote, git-lfs gets
a token over SSH (`git-lfs-authenticate`) and calls
`https://lfs.github.com/<owner>/<repo>/locks`.

## Second lock by the same user

Command: `git lfs lock a.bin`, twice, as `snuedev`.

```text
$ git lfs lock a.bin
Locking a.bin failed: Lock exists
[exit 2]
```

```text
POST /snuedev/lfs-lock-probe-lh1201/locks   ->  409 Conflict
{"documentation_url":"https://github.com/contact",
 "lock":{"id":"67673948","path":"a.bin","locked_at":"2026-12-17T18:15:00Z"},
 "message":"Lock exists","request_id":"…"}
```

With `--json` the second call prints `[]` on stdout and the same line on
stderr. The same refusal came over an HTTPS remote and from the deploy key.

**GitLab, from source**: `lfs_file_locks` has a unique index on
`(project_id, path)` ([structure.sql]), so the owner doesn't matter.
`Lfs::LockFileService` turns the violation into `already locked`, status 409
([lock_file_service.rb]).

git-lfs prints the server's `message`, so the text differs per host. Exit 2
is also what an authentication failure gives (`Locking d.bin failed: exit
status 255`). Don't match on either to mean "held elsewhere"; query the path.

## `--json` field names

From real runs against GitHub.

| Command | Output |
|---|---|
| `lock a.bin --json` | `[{"id","path","locked_at"}]`, no `owner` |
| `locks --json` | `[{"id","path","owner":{"name"},"locked_at"}]` |
| `locks --verify --json` | `{"ours":[…],"theirs":[…]}`, items as above |
| `unlock --id <id> --json` | `[{"id","unlocked":true}]` |
| `unlock <path> --json` | `[{"path","unlocked":true}]` |
| failed `unlock` | `[{"id" or "path","unlocked":false,"reason"}]`, exit 2 |

- `id` is a string.
- `lock` has no `owner` because GitHub's `201` body has none.
- Don't compare `locked_at` across commands: `lock` gave sub-second
  precision (`18:15:38.671369441Z`), `locks` whole seconds for the same lock
  (`18:15:39Z`).

GitLab's entity exposes `path`, `id` (string), `locked_at` and `owner.name`
(the username) ([lfs_file_lock_entity.rb]).

## `locks --json` reports failure as "no locks"

With authentication broken on purpose
(`GIT_SSH_COMMAND="ssh -F none -o IdentityFile=none -o IdentityAgent=none -o BatchMode=yes"`)
while `a.bin` was locked:

| Command | stdout | stderr | exit |
|---|---|---|---|
| `git lfs locks --json` | `[]` | empty | 0 |
| `git lfs locks --path a.bin --json` | `[]` | empty | 0 |
| `git lfs locks --verify --json` | `{"ours":[],"theirs":[]}` | empty | 0 |
| `git lfs locks` | | `Error while retrieving locks: …` | 2 |
| `git lfs locks --limit 1` | | `Error while retrieving locks: …` | 2 |

The cause is that `locksCommand` returns from its `--json` branch before it
checks the error ([command_locks.go]). So D299's point 3 query,
`git lfs locks --path <p> --json`, can't tell "free" from "couldn't ask".
Use the text form, where the exit code is right. Doctor's
`git lfs locks --limit 1` (point 9) is right as written, as long as `--json`
isn't added.

The text form prints one line per lock, `<path>\t<owner>\tID:<id>`, with
the path and owner space-padded to the longest in the listing
([command_locks.go]). To read a line:

- **Take the owner and id from the last two tabs**, and trim both. The path is
  printed raw and may hold a tab itself, so a line can have more than three
  fields. Never skip a line for that: its lock is still held.
- **Match on the id, not the path**, whenever you know the id, as for a lock
  you took.
- **With only a path to go on, don't trim the listed one.** Spaces at its start
  are part of it. Spaces at its end may be padding: beside a longer path,
  `a.bin` comes out as `a.bin` plus spaces. So count a listed path that is
  yours plus any number of spaces as yours.
- **Paths that can't be told apart from padding** are those that differ only in
  the spaces at their end, such as `a.bin` and `a.bin` plus one space. Only a
  listing of a single lock has no padding, so its path is exact.
- `--verify` also puts two characters before the path, `O` and a space for your
  own locks and two spaces for others'. Strip exactly those two first; any
  space after them belongs to the path.

loopherd's own parser refuses a line with a tab in its path instead of reading
it, so such a listing is an error and never "not locked".

## Other behavior the ledger card will meet

- **Multi-path `lock` isn't atomic.** `lock c.bin a.bin d.bin --json` with
  `a.bin` held locked `c.bin` and `d.bin`, listed those two, and exited 2.
  D299's all-or-nothing (point 8) has to release them itself.
- **`unlock <path>` refuses uncommitted changes**
  (`Cannot unlock file with uncommitted changes`). `unlock --id` on a dirty
  file succeeded.
- **A lock that's already gone**: `unlock --id` gets `404`,
  `Unable to unlock <id>: Lock not found`, exit 2, the same exit as any
  other failed unlock. To tell them apart, ask again with
  `git lfs locks --id <id>` (text form, not run in the probe): from source,
  exit 0 with no line for that id means the lock is gone, and a nonzero exit
  means the server couldn't be asked, so keep the ledger entry
  ([command_locks.go]). `--path <p>` works too if the ids are compared, since
  someone else may have locked the path since. Don't match the message:
  GitLab's source has the same `Lock not found`, also a `404`, but passes it
  through translation ([unlock_file_service.rb]), and its German, French and
  Japanese catalogs do translate it ([locale/de/gitlab.po][de.po],
  [locale/fr/gitlab.po][fr.po], [locale/ja/gitlab.po][ja.po]).

## `--force`

Run against GitHub with `git lfs unlock b.bin [--force]`:

| Caller | Lock owner | Result |
|---|---|---|
| Deploy key (write, not admin) | `snuedev` | `403` `b.bin is locked by snuedev` |
| Same, `--force` | `snuedev` | `403` `You must have admin access to force delete a lock` |
| `snuedev` (admin) | deploy key | Refused without `--force` |
| Same, `--force` | deploy key | Unlocked |

The non-admin was a deploy key, not a collaborator account, and organization
roles such as Maintain weren't tried.

**GitLab, from source**: unlocking another user's lock needs `force` and the
`admin_project` ability ([lfs_file_lock.rb]), which the Maintainer role
grants ([maintainer.yml]) and Developer doesn't. The refusal is `403`,
`You must have maintainer access to force delete a lock`
([unlock_file_service.rb]). Creating a lock needs `push_code`
([lock_file_service.rb]).

## Sandboxed workers

Each row ran `claude -p --settings <file>` in the probe clone. The file
copied the sandbox, network and permission keys that
`worker_sandbox::settings` writes (`src/worker_sandbox.rs`): sandbox on, no
unsandboxed commands, `allowAllUnixSockets: false`,
`WebFetch(domain:*)`. It isn't a member started by `loopherd add`, and the
credentials herd's extra read denies and environment weren't applied.

| Remote and credential | Extra setting | Lock, list, unlock |
|---|---|---|
| SSH, the human's `~/.ssh` key | none | **Fail**: `Permission denied (publickey)` |
| HTTPS, `gh auth git-credential` | none | Work |
| SSH, the human's `~/.ssh` key | `filesystem.allowRead: ["~/.ssh"]` | Work |
| SSH, a deploy key outside `~/.ssh` | none | Work, owned by the key |

- Claude Code hides `~/.ssh` (all but `known_hosts` and `*.pub`) from
  sandboxed commands by default since 2.1.341
  ([sandbox reference][credentials-hidden]). `gh`'s and git's HTTPS
  credentials stay readable.
- Plain `git ls-remote` and `git push --dry-run` over SSH fail the same way,
  so this isn't only a locking problem.
- The network is fine: Claude Code sends SSH and HTTPS through its proxy, and
  `WebFetch(domain:*)` admits the hosts.
- Unix sockets are blocked, so an ssh-agent or a keyring-stored `gh` token
  wouldn't help. This machine's `gh` token is in `~/.config/gh/hosts.yml`;
  a keyring-stored one wasn't tried.
- `git remote set-url` fails inside the sandbox (`.git/config` is
  protected), so a worker can't switch its own remote to HTTPS that way.
- A deploy key's locks are **not** the human's: the human needs `--force` to
  free them, and `locks --verify` under the key lists the human's locks as
  `theirs`. In a `credentials` herd, locks taken by loopherd outside the
  sandbox and by a worker inside it would have different owners. D299's
  choice that loopherd takes and releases them (points 1 and 7) avoids that.

## Not run on GitLab

GitLab's answers come from its source code, not a live run: this machine has
no GitLab account or credential. The human accepted that for LH-1201
(2026-12-17). Before relying on them, on a throwaway GitLab project: lock a
path twice, record `lock --json` and `locks --json`, and have a Developer try
`unlock --force`.

[structure.sql]: https://gitlab.com/gitlab-org/gitlab/-/blob/775dfd6a722389af6d92a50a12670b55a09833be/db/structure.sql
[lock_file_service.rb]: https://gitlab.com/gitlab-org/gitlab/-/blob/775dfd6a722389af6d92a50a12670b55a09833be/app/services/lfs/lock_file_service.rb
[unlock_file_service.rb]: https://gitlab.com/gitlab-org/gitlab/-/blob/775dfd6a722389af6d92a50a12670b55a09833be/app/services/lfs/unlock_file_service.rb
[lfs_file_lock.rb]: https://gitlab.com/gitlab-org/gitlab/-/blob/775dfd6a722389af6d92a50a12670b55a09833be/app/models/lfs_file_lock.rb
[lfs_file_lock_entity.rb]: https://gitlab.com/gitlab-org/gitlab/-/blob/775dfd6a722389af6d92a50a12670b55a09833be/app/serializers/lfs_file_lock_entity.rb
[maintainer.yml]: https://gitlab.com/gitlab-org/gitlab/-/blob/775dfd6a722389af6d92a50a12670b55a09833be/config/authz/roles/maintainer.yml
[de.po]: https://gitlab.com/gitlab-org/gitlab/-/blob/775dfd6a722389af6d92a50a12670b55a09833be/locale/de/gitlab.po#L56082
[fr.po]: https://gitlab.com/gitlab-org/gitlab/-/blob/775dfd6a722389af6d92a50a12670b55a09833be/locale/fr/gitlab.po#L56082
[ja.po]: https://gitlab.com/gitlab-org/gitlab/-/blob/775dfd6a722389af6d92a50a12670b55a09833be/locale/ja/gitlab.po#L55634
[command_locks.go]: https://github.com/git-lfs/git-lfs/blob/v3.8.1/commands/command_locks.go
[credentials-hidden]: https://code.claude.com/docs/en/sandbox-reference#credentials-hidden-by-default
