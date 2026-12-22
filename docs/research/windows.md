# Native Windows loopherd — dependencies and replacements

Researched 2026-12-05 for LH-746. It covers a native `x86_64-pc-windows-msvc`
loopherd (no WSL), used first on an Unreal Engine project on the Windows
filesystem. This note records facts only. The decision belongs to the grill
card this one blocks.

Sources:

- **herdr:** read from its source at tag v0.9.5 (commit `2ecf19a9`,
  https://github.com/herdrdev/herdr), cited as `herdr:<path>`. Its docs are
  cited by their mdx page under `docs/next/website/src/content/docs/`.
- **Claude Code:** the docs at code.claude.com, fetched 2026-12-05.
- **loopherd:** this branch's tree, cited as `file:line`.

Nothing was run on a Windows host. Every claim about live Windows behaviour
below comes from docs or source, and the ones never exercised are listed in
[Unconfirmed](#unconfirmed).

## Answer in brief

- **herdr runs natively on Windows.** Windows has been GA since 0.8.2, and the
  same CLI and JSON API run over a **named pipe** instead of a Unix socket. Its
  Windows gaps are live handoff, `terminal attach`, and Unix foreground process
  groups. Plugins are in preview.
- **Claude Code runs natively on Windows, but without the sandbox.** Hooks run
  in Git Bash when it is installed, otherwise in PowerShell, and the
  `--settings` flag works there. The sandbox is the blocker: on native Windows
  Claude Code runs commands unsandboxed. loopherd's lead containment (D83, D89,
  D105, D107, D131) assumes that sandbox exists.
- **loopherd has no Windows code path.** `src/` has no `cfg(windows)` path;
  its only gates are Linux/macOS splits (`cfg(target_os = ...)`, as in
  `src/lock.rs` and `src/broker.rs`) and four `cfg(unix)` tests, three
  symlink and one file mode (`src/config.rs:669`, `:687`, `:706`, `:1057`). `std::os::unix` is used in
  34 files, and `libc` supplies
  `flock`, `fork`, `setsid`, `kill`, `killpg`, `sigaction`, `poll`, `fcntl`,
  `openat` and the rest. It would not compile for MSVC. CI builds only Linux
  musl and macOS targets (`.github/workflows/release.yml:34-42`).
- **Every Unix dependency has a known Windows replacement.** Most are small or
  medium work. The costly ones are the detached broker and waiter processes,
  the `sh -c` runner for template and herd commands, the install scripts, and
  the sandbox.

## 1. herdr on Windows

| Topic | Fact | Source |
|---|---|---|
| Build | `herdr-windows-x86_64.zip`: `herdr.exe` plus an app-local ConPTY runtime, kept together. GA since 0.8.2 (2026-08-19). ARM64 runs it under emulation. | install.mdx; CHANGELOG.md `[0.8.2]` |
| Install | `irm https://herdr.dev/install.ps1 \| iex`, or the `install.cmd` fallback. Versioned release dirs and an atomic swap mean a running `herdr.exe` is never overwritten. | windows-beta.mdx; herdr:distribution/install.ps1 |
| Transport | Newline-delimited JSON over a named pipe, through the `interprocess` crate. The pipe name is `\\.\pipe\<socket path string>`. | socket-api.mdx "Socket transport"; herdr:src/ipc.rs `connect_local_stream`; herdr:src/platform/windows.rs `probe_local_server` |
| Socket path | `herdr.sock` is a **marker file** (`<pid>:<nanos>`), not a socket. `exists()` says nothing about liveness; connect to the pipe to find out. | herdr:src/ipc.rs `bind_local_listener`, `windows_socket_marker` |
| Directories | Config is `%APPDATA%\herdr` and state is `%LOCALAPPDATA%\herdr`. `XDG_CONFIG_HOME` and `XDG_STATE_HOME` still override on Windows. A named session lives at `<config>\sessions\<name>\herdr.sock`. | herdr:src/config/io.rs; herdr:src/session.rs |
| Discovery order | `--session`, then `HERDR_SOCKET_PATH`, then `HERDR_SESSION`, then the default, on every OS. Session names allow ASCII letters, digits, `.`, `_` and `-`, up to 64 bytes. | socket-api.mdx "Socket paths"; herdr:src/session.rs `validate_name` |
| Elevation | The pipe's DACL admits only the user. An elevated server admits only administrator clients unless `allow_unelevated_clients` is set, so loopherd and herdr must run at the same elevation. | herdr:src/platform/windows.rs `local_server_security_descriptor`; windows-beta.mdx |
| Reads | Pipe reads have no read timeout. herdr peeks with `PeekNamedPipe` before each read. | herdr:src/ipc.rs `windows_named_pipe_available` |
| Commands | `agent`, `pane`, `tab`, `workspace`, `worktree`, `plugin` and `session` are not split by platform. The only Windows note in the CLI reference is the Codex paste boundary: herdr sends a `right` key before Enter, because Codex's reader rewrites Enter after a paste burst. Claude prompts are unaffected. | cli-reference.mdx l.359; herdr:src/app/api/agents.rs l.15-21 |
| Not on Windows | `terminal attach`, live server handoff, Unix foreground process groups, and the clipboard-image bridge. `live handoff is only supported on Unix`, so a `[[startup]]` hook is always a restart, as docs/research/herdr.md already says. | windows-beta.mdx; herdr:src/server/headless/lifecycle.rs:239 |
| Agent detection | It scans descendants of the pane shell, which is "not the same as Unix foreground process-group detection". loopherd's wait for `pane process-info` to show only the shell before `agent start` is untested on Windows. | windows-beta.mdx |
| Pane shell | `pwsh.exe` if it is on PATH, otherwise `powershell.exe`. `cmd.exe` panes and Git Bash process chains are recognised. | configuration.mdx l.76; windows-beta.mdx |
| Plugins | Preview. The manifest needs `platforms` to include `windows`, and its commands must be Windows argv. `sh` scripts won't run. loopherd's manifest declares `["linux", "macos"]` (`herdr-plugin/herdr-plugin.toml:6`) and its entry points are `loopherd.sh` and `open-view.sh`. | windows-beta.mdx; plugins.mdx |
| `[[keys.command]]` | Runs through `cmd.exe /d /c`, so variables use `%VAR%` syntax. | configuration.mdx l.247 |
| Claude hook | herdr writes `powershell -NoProfile -ExecutionPolicy Bypass -File "...\herdr-agent-state.ps1" session` into Claude's settings. That one string runs under both a bash and a PowerShell hook shell. | herdr:src/integration/command.rs `hook_command` |
| Worktrees | 0.9.0 can remove a Windows worktree while its agent panes run. `worktree remove` checks `git status` itself on Windows. `--trust-repository` handles repos owned by another SID. | CHANGELOG.md `[0.9.0]`; herdr:src/worktree.rs:206-215 |
| CI model | `windows-latest`, `cargo build --release --locked --target x86_64-pc-windows-msvc`, a zip, and a `--version` smoke test. | herdr:.github/workflows/release.yml `build-windows`; ci.yml |

## 2. Claude Code on native Windows

| Topic | Fact | Source |
|---|---|---|
| Platform | Windows 10 1809+ or Server 2019+, on x64 or ARM64. Installs to `%USERPROFILE%\.local\bin\claude.exe`. The binary is Authenticode-signed. | https://code.claude.com/docs/en/setup.md |
| Git Bash | **Optional.** "Without Git for Windows, Claude Code runs shell commands via the PowerShell tool." The Bash tool and the Monitor tool need it. | setup.md "Install on native Windows"; tools-reference.md |
| `CLAUDE_CODE_GIT_BASH_PATH` | Points to a file named `bash.exe`, `sh.exe`, `bash` or `sh`. Any other name, or a path that doesn't exist, is ignored with a `--debug` warning, and auto-detection runs instead (since v2.1.219). | https://code.claude.com/docs/en/env-vars.md |
| Hook shell | The `shell` field defaults to `"bash"`, meaning Git Bash on Windows and `sh` elsewhere. It falls back to `"powershell"` when Git Bash is absent. In **exec form** (`command` plus `args`) no shell runs, and `command` must be a real `.exe`; `.cmd` and `.bat` shims won't spawn. | https://code.claude.com/docs/en/hooks.md "Command hook fields", "Exec form on Windows" |
| No Git Bash | For command hooks on `PreToolUse`, `PermissionRequest` and `PreSkillShellCommand`, "any exit code other than 0 or 2 from that hook counts as a failure, even when it prints JSON". `onFailure` (`continue` or `block`) decides what a failure does; it doesn't stop the exit code counting as one. Windows has no `/dev/tty` for hooks. | hooks.md "Failed hooks on Windows without Git Bash" |
| Settings | `~/.claude` is `%USERPROFILE%\.claude`, and `CLAUDE_CONFIG_DIR` overrides it. `~/.claude.json` is `%USERPROFILE%\.claude.json`. On Windows, `settings.local.json` stays beside `settings.json` and is not moved to the repo root. | https://code.claude.com/docs/en/settings.md |
| `--settings` | Takes inline JSON or a file path, ranked above user, project and local settings and below managed settings. Hooks, permissions and sandbox keys in it apply. A file path avoids Windows quoting problems. | settings.md |
| Permission modes | The same names everywhere: `default`/`manual`, `acceptEdits`, `plan`, `auto`, `dontAsk` and `bypassPermissions`. `auto` needs v2.1.233 or later on native Windows. The root refusal for `bypassPermissions` applies only on Linux and macOS. | https://code.claude.com/docs/en/permission-modes.md |
| **Sandbox** | "On native Windows, Claude Code runs commands unsandboxed. To use the sandbox on a Windows machine, run Claude Code inside a WSL2 distribution." `sandbox.failIfUnavailable: true` makes it exit instead. | https://code.claude.com/docs/en/sandboxing.md; setup.md table ("Sandboxing: Not supported") |
| sandbox-runtime | The standalone `@anthropic-ai/sandbox-runtime` README lists Windows as **Alpha**. It uses an `srt-win.exe` helper, an `srt-sandbox` user, a WFP egress fence and an elevated `windows-install` step, and HTTPS via Schannel fails inside it. Claude Code's docs don't say Claude Code uses it on Windows. | https://github.com/anthropics/sandbox-runtime README "Windows (alpha)" |

The sandbox row is what matters most for loopherd:

- `[lead] sandbox = "require"` is the default (D83, D89), and on native Windows
  it would refuse every lead.
- A credentials herd needs `[worker] sandbox = "require"` (D131), so it can't
  run at all.
- `prefer` starts a lead hook-only and flagged `unsandboxed`.

## 3. loopherd's Unix dependencies

The inventory is taken from the code at `0d31ef39`; sites added by LH-788 cite
`a89d0915`, so line numbers can differ between the two. Sites in tests are
noted only where tests are the main use.

### Sockets

- **herdr client:** `src/herdr.rs:4` and `:484` use `UnixStream::connect`. The
  path comes from `HERDR_SOCKET_PATH` only (`src/herdr.rs:1207-1211`); the
  default is built in `scripts/herdr-dev:12-13`.
- **Event subscription:** `src/herdr/events.rs:6` and `:123-150` hold a raw
  `UnixStream` for `events.subscribe`, with a `UnixListener` in tests at
  `:191`, `:204` and `:347`.
- **Sandbox socket probe:** `src/sandbox.rs:172-218` binds a `UnixListener`
  and connects with `socat UNIX-CONNECT` (D105).

### Locks

- **flock:** `src/lock.rs:189-191` wraps `libc::flock`, `:68-71` tries
  `LOCK_EX|LOCK_NB`, and `:64` unlocks. `src/broker.rs:2755-2756` takes
  `LOCK_SH|LOCK_NB` directly.
- **Holder lookup:** `src/lock.rs:82` and `:101-133` (Linux only) read
  `/proc/locks` to name a lock's holder (D109). `src/process.rs:51-53`
  (`Procs::flock_writers`) uses the same lookup, and `src/revive.rs:550`
  (`lock_holder`) calls it to find the process holding a lead's watch lock.

### Positional file I/O

- **`std::os::unix::fs::FileExt`:** `src/report.rs:11` and `:462`
  (`ends_in_newline`, `read_exact_at`), and `src/broker.rs:1396-1408`
  (rewriting a record in place with `write_all_at`, so the lock on it holds).

### Processes: /proc, ps and liveness

- **Linux `/proc`:** `src/process.rs:59-110` reads `/proc/<pid>/{exe,cmdline,cwd,fd,fdinfo,stat}`.
- **macOS:** `src/process.rs:116-210` uses `proc_pidpath`, `proc_pidinfo` and
  `sysctl KERN_PROCARGS2`.
- **Liveness:** `src/broker.rs:2594-2606` checks with `kill(pid, 0)` and the
  zombie state in `/proc/<pid>/stat`. `src/broker.rs:2657` reads
  `/proc/self/exe`.
- **Termination:** `src/process.rs:369-398` sends `SIGTERM`, checking the pid
  against `/proc` first.
- **Parent pid:** `src/main.rs:1405` (`run_revive`) and `:1440`
  (`reopen_views`) call `std::os::unix::process::parent_id()` for the herdr
  server's pid under `revive --startup`.

### Signals, detached processes and process groups

- **Broker:** `src/broker.rs:2164-2182` detaches the broker with
  `pre_exec(setsid)` (D98). `src/broker.rs:2257-2371` handles `FD_CLOEXEC`
  with `fcntl`, and `:2277` sets `SIGPIPE` to `SIG_IGN`.
- **`restart --self` waiter (LH-665):** `src/main.rs:1812-1849`
  (`spawn_waiter`) does `pre_exec` with `fork`, `_exit` and `setsid`, so init
  reaps the waiter, and it passes the claimed lock's fd to the child in
  `WAITER_FD`. The lock is inherited across exec. The child side is
  `src/restart.rs:541-563` (`adopt_claim`): it `libc::fstat`s the fd, matches
  its `st_dev`/`st_ino` against the lock file's `MetadataExt` `dev()`/`ino()`,
  adopts it with `from_raw_fd`, and sets `FD_CLOEXEC` with `fcntl(F_SETFD)`.
- **notify-run:** `src/main.rs:2279-2287` spawns it with `process_group(0)`.
- **Command timeouts:** `src/shell.rs:14-34` and `:79-83` run every timed
  command in its own group with `process_group(0)` and kill the group with
  `killpg(SIGKILL)` on timeout.
- **TUI:** `src/tui.rs:1253-1311` catches `SIGTERM` and `SIGHUP` with
  `sigaction`, uses `poll` on `POLLHUP` to see the terminal hang up, and exits
  with `_exit(128+SIGHUP)`.

### Shell invocations

- **Template checks:** `src/feed.rs:957-960` (`run_check`) runs template
  `done`/`merged` checks with `sh -c`. Callers are at `src/feed.rs:455`,
  `:478`, `:495` and `:598`.
- **Feed source and `gate`:** `src/feed.rs:1058-1065` (`run_in_repo`) runs the
  feed source and the herd's commands with `sh -c`, including `gate` (D149).
- **after_merge:** `src/feed.rs:888-895` runs `sh -c` with
  `exec >"$LOOPHERD_AFTER_MERGE_LOG" 2>&1`, a POSIX redirect.
- **Tracker check:** `src/doctor.rs:1805-1814` (`tracker`) runs a herd's
  `queue.*` commands with `sh -c`.
- **Self-update:** `src/update.rs:408-410` runs the downloaded `install.sh`
  with `sh`. `:484-529` downloads with `curl` or `wget`, and `:292` runs
  `scripts/install`.
- **Hook command:** `src/install_hook.rs:115-121` writes
  `'<exe>' <sub> || true`, which is POSIX single-quote quoting. It is valid
  under a Git Bash hook shell but not under PowerShell, where `||` needs PS 7
  and `'C:\...'` quoting differs. The `|| true` absorbs exit 2, which Claude
  Code reads as a blocking verdict, not a failure, so a missing or old binary
  (clap exits 2 on an unknown subcommand) never blocks a stop, tool call or
  prompt (`:110-113`). The hooks it registers (`:20-75`) are `Stop` and
  `StopFailure` (`stop-hook`), `SessionStart`, `PreToolUse` (Bash matcher),
  `UserPromptSubmit`, and `SubagentStart` and `SubagentStop`. LH-740
  (`bccc6539`) added `PermissionRequest` (`permission-hook`) after the
  snapshot; at `a89d0915` the list is `:22-83`, with the new hook at
  `:76-82`. Only `PreToolUse` has a matcher.
- **init output:** `src/init.rs:185` (`LOCAL_STATUS_AWK`) and `:1194` emit sh
  and awk text that goes into generated herd files.
- **Browser opener:** `src/main.rs:1644-1649` picks `open` or `xdg-open`.

### Files: modes, ownership, symlinks and paths

- **Secret modes:** created `0o600` in `src/credentials.rs:201`,
  `src/pane_label.rs:310-311` (with `O_NOFOLLOW|O_NONBLOCK`) and
  `src/sandbox.rs:1882-1890`. Directories get `0o700` in
  `src/merge_guard.rs:175` and in `src/sandbox.rs:2132-2142`, which also
  checks the owner's uid against `geteuid`.
- **Inode identity:** `src/notify.rs:433-437` (`mark_id`) uses `MetadataExt`
  `ino()` so a mark removed and made again reads as new.
- **Path bytes:** `OsStrExt::as_bytes` builds C strings for `access` in
  `src/init.rs:2112-2133` (`refuse_unwritable`) and `src/ledger.rs:379-392`
  (`writable`); `src/process.rs:119` uses it on macOS process args.
  `src/credentials.rs:510-530` (`drvfs_mounts`) builds paths with
  `OsStringExt::from_vec`. Windows `OsStr` has no portable byte
  view.
- **Broker request dir:** `src/broker.rs:1661-1767` works with `mkdirat`,
  `openat(O_NOFOLLOW)`, `fdopendir`, `fstatat` and `unlinkat` (D98 request
  files). `src/broker.rs:3238-3258` sets mode `0o755` and refuses root.
- **Other mode checks:** `src/install_hook.rs:303-348` copies the settings
  file's mode. `src/init.rs:2135` calls `access(W_OK)`. `src/sandbox.rs:423-465`
  splits PATH on `:` and flags world-writable entries (D123).
- **Symlinks:** `src/skill.rs:181` and `:195` install the skill with
  `std::os::unix::fs::symlink`. `src/install_hook.rs:265` and `:316-330`
  follow symlinked settings.
- **Directories:** `src/ledger.rs:342-347` (`XDG_STATE_HOME` or
  `~/.local/state`), `src/herd.rs:270-309` (`LOOPHERD_CONFIG_DIR`,
  `XDG_CONFIG_HOME` or `HOME`), `src/install_hook.rs:99-108` (`CLAUDE_CONFIG_DIR`,
  else `HOME` for `~/.claude`; only the `HOME` fallback needs `%USERPROFILE%`), `src/credentials.rs:291-292` and
  `:375-418`, and `src/main.rs:585-586`. No `dirs` crate is used.
- **Unix paths:** `/tmp` is the Claude temp dir in
  `src/sandbox.rs:1288-1308`. `/dev/null` appears in
  `src/worktree.rs:811` (`core.hooksPath=/dev/null`) and `src/init.rs:363`.

### Sandbox probes (D105, D114, D144)

- **Probes:** `src/sandbox.rs:85-117` checks that `bwrap` and `socat` are on
  PATH and runs a bwrap probe. `:123-275` runs the seccomp
  `apply-seccomp` probe.
- **WSL interop:** `:297` detects it under `/proc/sys/fs/binfmt_misc`.
- **Windows drives:** `:2158` reads `/proc/mounts` to deny members Windows
  drives. `src/doctor.rs:21-145` turns all of this into checks.
- **`/proc` refusal (D131):** `src/file_hook.rs:1-114` is a credentials
  member's `PreToolUse` hook on Read and Grep that refuses any path resolving
  into `/proc`, where processes' `environ` keeps the GitHub tokens. It is part
  of the containment and has no Windows counterpart.

On native Windows none of it applies: there are no drvfs mounts, and the
"Windows drives" are the only drives.

### Build, CI and install

- **Cargo.toml:** `libc` is the only platform crate. `ratatui`/`crossterm`
  support Windows.
- **build.rs:** runs `git`, which works on Windows with git on PATH.
- **Toolchain:** `rust-toolchain.toml` pins 1.99.1, which is at least 1.89,
  so `File::lock` is available.
- **Release:** `.github/workflows/release.yml:34-60` builds the four Unix
  targets as `loopherd-<target>.tar.gz`, containing the binary, `scripts`,
  `agents` and `herdr-plugin`.
- **Install scripts:** `scripts/install.sh` needs curl or wget, tar,
  sha256sum, `/dev/tty` and `~/.local/bin`, then runs `install-hook`,
  `setup` and `doctor` (`:45-204`). `scripts/install`,
  `install-extras` (`setsid`, `timeout`), `install-herdr-plugin.bash` (`ps -o pgid`),
  `install-splash.bash` (`mkfifo`, `stty`), `install-agents.bash` and
  `install-skills.bash` are all bash.
- **Line endings:** `src/line_ending.rs` already keeps a CRLF file CRLF when
  rewriting, which matters for Windows checkouts with `core.autocrlf`.

## 4. Replacements

Effort is a rough size for the Windows path alone, assuming the Unix path
stays: **S** is under a day, **M** a few days, **L** a week or more or a
design question.

| Unix dependency | Windows replacement | Effort |
|---|---|---|
| `UnixStream` to herdr (`herdr.rs`, `herdr/events.rs`) | `interprocess` `local_socket` with `GenericNamespaced`, which is what herdr itself uses and so is wire-compatible. Alternatively, route events through the `herdr` CLI. Read on a thread, since pipes have no read timeouts. | M |
| Default herdr socket path | Resolve as herdr does: `--session`, then `HERDR_SOCKET_PATH`, then `HERDR_SESSION`, then `%APPDATA%\herdr`. Treat the marker file as a hint only. | S |
| `libc::flock` (`lock.rs`, `broker.rs`) | std `File::lock`, `try_lock` and `lock_shared` (stable in 1.89; `LockFileEx` on Windows). Open with read or write, not append-only. The locks are mandatory byte-range locks, so lock dedicated `.lock` files only. This also removes `libc` on Unix. | S |
| `FileExt` `read_exact_at`/`write_all_at` (`report.rs`, `broker.rs`) | `std::os::windows::fs::FileExt` `seek_read`/`seek_write`, which move the file cursor, unlike `pread`/`pwrite`; loop until the buffer is full. | S |
| `/proc/locks` holder naming (D109, `revive.rs` `lock_holder`) | No equivalent. The holder writes its pid into the lock file, or the error names no holder. | S |
| `/proc/<pid>/*`, `kill(pid,0)`, `ps` | `sysinfo` (`System::process`, `start_time`, `cmd`, `cwd`, `exe`), or `windows-sys` `OpenProcess` plus `WaitForSingleObject(h,0)`. `GetExitCodeProcess` is unsafe for a process that exits with 259 (`STILL_ACTIVE`). pid and start_time together guard against pid reuse. | M |
| `std::os::unix::process::parent_id` (`main.rs` `revive --startup`) | No std equivalent. sysinfo `Process::parent`, or a `CreateToolhelp32Snapshot` walk for `th32ParentProcessID`. The parent pid can be reused, so check its start time. | S |
| `SIGTERM` to a pid | `TerminateProcess` (`Child::kill` or sysinfo `kill`); there is no graceful signal. A graceful stop needs an app-level request, such as a stop file, which the broker already has (D98). | M |
| `setsid` detach (broker, waiter) | `creation_flags(CREATE_NO_WINDOW \| CREATE_NEW_PROCESS_GROUP)` (D305: `DETACHED_PROCESS` would open a window for each console child), plus `CREATE_BREAKAWAY_FROM_JOB` if the pane's job allows it (unconfirmed under ConPTY). | M |
| Waiter's fork+setsid and inherited lock fd (`main.rs:1934`, and `restart.rs` `adopt_claim`'s `fstat`, `dev`/`ino` match and `FD_CLOEXEC`) | There is no fork. Spawn detached, and pass the lock as an inheritable handle (`HANDLE` value in env) or have the child retake it. Redesign the claim handover. | L |
| `process_group(0)` plus `killpg` timeouts (`shell.rs`) | A Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, terminated on timeout, or a sysinfo tree kill. MSYS `exec` creates separate Windows processes, so a job is the reliable route. | M |
| `sigaction` SIGTERM/SIGHUP and `poll` POLLHUP (`tui.rs`) | `SetConsoleCtrlHandler` (`ctrlc` covers only C and BREAK, not `CTRL_CLOSE_EVENT`), and crossterm's input stream ending for hang-up. | M |
| `sh -c` for templates, `gate`, `after_merge`, the feed source and doctor's `queue.*` tracker check | Run Git Bash's `bash.exe -c` by absolute path. Find it from `CLAUDE_CODE_GIT_BASH_PATH`, then `HKLM`/`HKCU\Software\GitForWindows\InstallPath`, then `git` on PATH, then `C:\Program Files\Git\bin\bash.exe`. **Never** use bare `bash`, which may be WSL's `System32\bash.exe`. Alternatively, make the shell per-herd configurable (`pwsh -c`). Existing herd files are sh. | M (L if a second shell dialect is supported) |
| `0o600`/`0o700` secret modes, uid checks | Files under `%USERPROFILE%` inherit a user-only DACL (secondary sources only). For anything outside the profile, set a protected DACL with `SetNamedSecurityInfoW` (SDDL `D:P(A;;GA;;;SY)(A;;GA;;;OW)`, as herdr's pipe does). The uid check becomes an owner-SID check. | M |
| `openat`/`fstatat`/`O_NOFOLLOW` (broker request dir) | There is no dirfd API in std. Use `CreateFileW` with `FILE_FLAG_OPEN_REPARSE_POINT` and check the attribute for reparse points, or drop the TOCTOU guard where the directory is user-only. | M |
| `MetadataExt` `ino` (`notify.rs` `mark_id`) | `std::os::windows::fs::MetadataExt` lacks a stable file index; use `GetFileInformationByHandle` (volume serial plus file index), or drop identity for mtime plus size. | S |
| `OsStrExt`/`OsStringExt` byte views (`init.rs`, `ledger.rs`, `process.rs`, `credentials.rs`) | `to_str` where UTF-8 is enough, `encode_wide` for Win32 calls. `access(W_OK)` becomes a test open or a DACL check; `drvfs_mounts` and the macOS args don't apply. | S |
| `/proc` refusal file hook (`file_hook.rs`, D131) | None needed for `/proc`. Whether Windows has another place a member could read other processes' tokens from is part of the containment decision. | open |
| `symlink` (skill install) | `symlink_dir` needs Developer Mode or privilege. A **junction** (`junction` crate) needs none and is directory-only. A copy also works. | S |
| XDG and `HOME` dirs | Keep `XDG_*` as overrides, as herdr does, then fall back to `%APPDATA%\loopherd` for config and `%LOCALAPPDATA%\loopherd` for state. `dirs::state_dir()` is `None` on Windows, so a hand-rolled resolver is needed. `claude_dir` already honours `CLAUDE_CONFIG_DIR`; its `HOME` fallback becomes `%USERPROFILE%`. | S |
| Hook command string (`install_hook.rs:115`) | Exec form (`{"command": "C:\\...\\loopherd.exe", "args": ["stop-hook"]}`) needs no shell but **loses the `\|\| true` guarantee**: exit 2 is a blocking verdict, not a failure, so `onFailure` doesn't apply, and it has no effect on `Stop`/`SubagentStop` anyway (hooks.md, `onFailure`). An old `loopherd.exe` without the subcommand exits 2 from clap and blocks every stop, prompt or Bash call. Permission requests are unaffected: Claude Code doesn't read exit 2 from a `PermissionRequest` hook as a decision (hooks.md, "Exit code 2 behavior per event"), and only a real failure under `onFailure: "block"` would deny one; an always-exit-0 subcommand doesn't help, since the old binary lacks it. Options, open for the grill: keep shell form under Git Bash (`'<exe>' <sub> \|\| true` as today); `"shell": "powershell"` with an explicit exit-0 wrapper (`& '<exe>' <sub>; exit 0`); or exec form, accepting the risk. | open |
| Claude Code sandbox and its probes (bwrap, seccomp, socat, `/proc/mounts`) | No supported equivalent. Claude Code is unsandboxed on native Windows, and sandbox-runtime's Windows support is alpha and not wired into Claude Code. The probes are skipped and replaced by a doctor fact. The containment model needs a decision. | L (decision) |
| PATH `:` split, world-writable check (D123) | Use `std::env::split_paths`. "World-writable" becomes a DACL check for write by `Users` or `Authenticated Users`. | S |
| `/tmp` and `/dev/null` | `std::env::temp_dir()`, and `NUL` (`core.hooksPath=NUL`, unconfirmed with git) or an empty dir. | S |
| `xdg-open` | `cmd /c start "" <url>` or `explorer <url>`. | S |
| herdr plugin `loopherd.sh` and `open-view.sh` | Add `windows` to `platforms` and point entry points at `loopherd.exe` argv, so no script is needed. | S |
| CI and release | A `windows-latest` (Server 2025) job building `x86_64-pc-windows-msvc`, producing `loopherd-x86_64-pc-windows-msvc.zip`, with a `--version` smoke test, as herdr's `build-windows` does. | S |
| `scripts/install.sh` and the bash installers | An `install.ps1` that downloads the zip, verifies SHA-256, unpacks to `%LOCALAPPDATA%\Programs\loopherd` (or a versioned dir, as herdr does, so a running `.exe` isn't overwritten), prepends HKCU `Path` (`REG_EXPAND_SZ`) and broadcasts `WM_SETTINGCHANGE`, then runs `loopherd install-hook`, `setup` and `doctor`. cargo-dist's `powershell` installer covers the download and PATH steps. Moving the bash helpers into `loopherd` subcommands would serve both OSes. | M |
| Self-update (`update.rs` `sh install.sh`, curl/wget) | Run `powershell -File install.ps1`, or update in-process. A running `.exe` can't be overwritten, only renamed. | M |
| Tests (`tests/` and `#[cfg(test)]` using `sh`, `sleep`, `mkfifo`, `UnixListener`, `/proc`) | `cfg(unix)` gate them, plus a Windows CI test job for what's portable. | M |

## 5. Git Bash for shell checks

It is viable, with these caveats:

- **Find it by absolute path.** The Git for Windows installer writes
  `Software\GitForWindows\InstallPath` to HKLM when run as admin and to HKCU
  otherwise. The default is `C:\Program Files\Git`, or
  `%LOCALAPPDATA%\Programs\Git` for a per-user install. Source:
  git-for-windows/build-extra `installer/install.iss` l.65, 157-162 and 2663.
  Claude Code's docs point at `C:\Program Files\Git\bin\bash.exe` (setup.md).
- **Avoid `System32\bash.exe`.** It is the legacy WSL launcher, so a check
  through it runs in Linux, with `/mnt/c` paths and a different user. Microsoft
  says `bash.exe` "has been replaced with `wsl.exe`" (WSL troubleshooting).
  Claude Code users have reported hooks resolving to it (secondary, claude-code
  issue reports).
- **Path conversion.** When bash starts a native exe, MSYS2 converts arguments
  and environment values that look like paths. `MSYS2_ARG_CONV_EXCL=*` and
  `MSYS2_ENV_CONV_EXCL` opt out (https://www.msys2.org/docs/filesystem-paths/).
  Set the cwd with `Command::current_dir`, and pass paths as `C:/...` (mixed
  form). Backslashes are escape characters in bash.
- **Killing a check.** Killing `bash.exe` doesn't kill MSYS children: herdr's
  CHANGELOG 0.8.0 follows Git Bash agents "across emulated `exec` boundaries".
  Use a Job Object.
- **Git Bash is a requirement.** Shell checks through Git Bash require Git for
  Windows, which a Git-plus-LFS Unreal project has anyway. Claude Code itself
  then uses Git Bash for its Bash tool and hooks.

## 6. Release and install

- **Runner:** `windows-latest` is Windows Server 2025 x64 with Visual Studio,
  so the MSVC linker is present (actions/runner-images README). Pin
  `windows-2025` for reproducibility.
- **Archive:** a zip is the norm. cargo-dist defaults to `windows-archive =
  ".zip"` and names it `<app>-x86_64-pc-windows-msvc.zip`; uv ships `dist`
  0.32 with `installers = ["shell","powershell"]` and `irm …/install.ps1 |
  iex`. Sources: axodotdev/cargo-dist book `config.md` and
  `installers/powershell.md`; astral-sh/uv `dist-workspace.toml` and README.
- **Signing:** unsigned binaries trigger SmartScreen. herdr lists signing as
  unsupported (windows-beta.mdx), while Claude Code is signed.
- **`install-hook` on Windows:**
  - Write into `$CLAUDE_CONFIG_DIR\settings.json`, which `claude_dir`
    already reads, else `%USERPROFILE%\.claude\settings.json`.
  - Call the absolute `loopherd.exe` path, in a form that still absorbs
    exit 2 (see the hook row in §4 and question 9).
  - Keep CRLF if the file has it (`line_ending.rs`).
  - Tests keep `--settings <temp file>`.

## 7. Git on Windows for herds

- **Worktrees:**
  - `git worktree` works as on Unix. Links are absolute (`C:/…`) unless
    `worktree.useRelativePaths` is set (Git 2.48+), and
    `git worktree repair` fixes a moved worktree (git-worktree docs).
  - `remove` needs a clean tree or `--force`.
  - Removal fails while any process has a handle or cwd inside the worktree:
    "DeleteFile fails if … other handles open" (Win32 `DeleteFileW`). This
    covers agent shells, the fsmonitor daemon, antivirus, indexers and the UE
    editor.
  - loopherd's retire and release must stop the pane's process tree and
    `git fsmonitor--daemon stop` first, then retry.
- **LFS:**
  - All worktrees share one store at `<common dir>/lfs`. git-lfs resolves it
    through `commondir` and `git rev-parse --git-common-dir` (git-lfs
    `fs/fs.go` `resolveGitStorageDir`).
  - A new worktree re-downloads nothing that is already fetched, but every
    worktree pays the full disk cost of its checked-out large files.
  - `git lfs prune` in any worktree prunes the shared store (git-lfs-config
    `lfs.storage` note).
- **Long paths:**
  - Win32 MAX_PATH is 260 unless `HKLM\…\FileSystem\LongPathsEnabled=1` and
    the app manifest is `longPathAware` (Microsoft "Maximum path length
    limitation").
  - `core.longpaths` is Git for Windows only and "disabled by default"; the
    msys tool chain, bash and perl don't honour it (git-for-windows `core.adoc`
    l.761).
  - Rust std adds `\\?\` itself, so loopherd is unaffected, but MSVC, UBT and
    bash are.
  - Epic's Unreal Game Sync docs state a 260-character limit it can't
    circumvent (troubleshooting page, from a search snippet).
  - A worktree per agent adds `<root>\<agent>\` to every path, so worktree
    roots should be short.
- **Unreal-sized repos:**
  - Epic "primarily uses Perforce" and lists Git with LFS without tuning
    advice (Epic "Resources for scaling your Unreal Engine team").
  - Upstream Git's generic levers are `core.fsmonitor` (Windows and macOS,
    one daemon per worktree), `feature.manyFiles` (untracked cache,
    index v4), `core.fscache` (Git for Windows), and sparse checkout or
    `scalar`.
  - Sparse checkout per agent worktree also cuts path length and disk.
  - Sources: git `core.adoc`, `feature.adoc` and `scalar.adoc`.
- **Other Git behaviour:**
  - NTFS is case-insensitive, and `core.protectNTFS` defaults to true.
  - `core.symlinks` falls back to plain files without symlink privilege.
  - Repos owned by another SID trip "dubious ownership", as herdr's
    `--trust-repository` shows.

## Open questions for the grill

1. **Containment without the sandbox.** Claude Code is unsandboxed on native
   Windows. Choose one:
   - refuse leads there (`require`);
   - run them `prefer`-style and flagged, with a hook-only boundary;
   - build on sandbox-runtime's Windows alpha;
   - declare Windows herds trusted-only, with no credentials herds and no
     `install = true`.
2. **Shell dialect for herd commands.** Either template `done`/`merged`,
   `gate`, `after_merge` and the feed source stay POSIX and require Git Bash
   (one dialect, and existing herd files work), or a herd file can name
   `pwsh`.
3. **Process model.** Either redesign the broker and the `restart --self`
   waiter (fork plus an inherited flock fd) around detached processes and
   handle inheritance, or run them as threads of something long-lived, such as
   the TUI or a herdr plugin process.
4. **Scope of v1.** Decide which pieces are in the first Windows build: the
   TUI, brokers and leads, workers only, or the shepherd-only flow.
5. **Install.** Choose between a hand-written `install.ps1` modelled on
   herdr's and cargo-dist's generated installer. Decide whether the bash helper
   scripts (`install-extras`, `install-agents`, `install-skills`,
   `install-herdr-plugin`) move into `loopherd` subcommands for both OSes.
6. **herdr transport.** Either talk to the named pipe directly with
   `interprocess`, or go through the `herdr` CLI for everything, events
   included, as herdr's docs suggest for portability.
7. **Unreal herds.** Decide on worktree root length and placement (a short
   root on the project's drive), whether each worktree gets sparse checkout,
   and what disk budget per agent worktree with LFS content is acceptable.
8. **Elevation.** Unreal tooling sometimes runs elevated. Decide whether
   loopherd refuses to run elevated, or requires herdr's server and loopherd
   to match.
9. **Hook form.** Exec form drops `|| true`, so an old binary's exit 2
   blocks. Choose between shell form under Git Bash (Git Bash becomes required
   for Claude Code too), a PowerShell wrapper that exits 0, or exec form with
   that risk accepted.

## Unconfirmed

- **No Windows host:** live behaviour of herdr's `agent start`, `pane
  process-info`, prompt detection and `agent start -- <args>` quoting with
  PowerShell panes.
- **`agent read` under ConPTY:** whether scrollback, ANSI sequences and line
  wrapping in `agent read` output match Unix, which loopherd's readers parse.
- **`events.subscribe` over the pipe:** whether the subscription stream
  behaves the same over a named pipe. Pipes have no read timeouts, so the event
  reader's ack timeout (`src/herdr/events.rs:132`, `set_read_timeout`) has to change.
- **Pipe access:** whether a plain `File::open(r"\\.\pipe\…")` works against
  herdr, versus needing `interprocess`.
- **Claude Code:** the managed-settings path on Windows, the official Git Bash
  lookup order (only issue reports describe it), and inline `--settings` JSON
  quoting under cmd and PowerShell.
- **Default DACL:** that `%USERPROFILE%` has a user-only default DACL on Windows
  10 and 11. Only secondary sources say so; herdr relies on it.
- **Jobs:** `CREATE_BREAKAWAY_FROM_JOB` under ConPTY or Windows Terminal jobs.
- **Crates:** `ctrlc` coverage of `CTRL_CLOSE_EVENT`.
- **Git:** `core.hooksPath=NUL`, and Git LFS known issues on Windows.
- **Epic:** guidance on long paths or Git tuning for UE5.
