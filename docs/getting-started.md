# Getting started

loopherd groups Claude Code agents into herds that work a repo's tasks
together, inside [herdr](https://herdr.dev/). This page gets you from
nothing to a first herd at work.

## Install

You need herdr running and Claude Code (`claude`) logged in. The latest
release, on Linux, macOS or WSL2:

```bash
curl -fsSL https://junderdo.dev/loopherd/install.sh | sh
```

Windows has [its own install](install.md#windows). Or from source, on Linux,
macOS or WSL2, with a Rust toolchain:

```bash
git clone https://github.com/junderdo/loopherd.git
cd loopherd
scripts/install
```

Each adds loopherd's Claude hooks and skill; on Linux and macOS the binary
is `~/.local/bin/loopherd`. [Installing loopherd](install.md) has the
requirements, the extras each installer offers, and updating.

## Four terms

- **Herd**: a group of Claude agents working one repo's tasks, set by its
  herd file.
- **Member** (worker): one Claude agent of a herd, working one task in its
  own clone.
- **Shepherd**: the Claude session you talk to, which feeds the herds,
  watches them and checks their work.
- **Lead**: a Claude that runs one herd's routine loop for you, feeding and
  verifying its members.

## `loopherd start`

In a repo's main checkout, run `loopherd start`. Each run finds the first
step not yet done, says what it is, and on a terminal asks before running
it. Outside herdr, steps 4 to 6 only print `next: inside herdr, run ...`.
Run it again after each step; it picks up wherever you are.

1. **Readiness.** It runs `loopherd doctor`'s checks and prints each
   failure with its fix, such as herdr not running, `gh` not logged in or
   a herd file with a mistake in it.
2. **A herd.** With no herd for the repo it offers `loopherd init`, which
   writes the herd file, asking as it goes.
3. **Claude's trust.** A member in an untrusted repo stops at Claude's
   trust dialog, so it asks you to run `claude` in the repo once and
   accept.
4. **A shepherd.** It opens `loopherd view` in a new herdr tab with the
   shepherd beside it.
5. **A lead.** If the herd file has a `[lead]` table and no lead runs, it
   offers `loopherd lead <herd>`, or `loopherd revive --name <lead>` for a
   lead that stopped without being retired.
6. **A ready task.** With a task ready, it offers `loopherd feed <herd>`,
   which starts a member per ready task, or says why feed would refuse them
   all. With none ready, it prints how to make one (a label, a local issue
   file, or for any other tracker, following its doc) and exits 0; a later
   run offers feed. A herd with no `[queue]` is pointed at `loopherd add`.
   One with members and nothing more to feed is reported done.

When several herds run the repo, steps 5 and 6 look at each, the default
herd first, and stop at the first herd with something to run. Your first
pull request comes from step 6's task.

## From here on, three commands

- `loopherd view`: watch the herds and their members, and bring up the
  shepherd.
- `loopherd start`: check the setup again and say what's next.
- `loopherd docs tour`: a walk through loopherd's ideas and commands; the
  same as [the tour](tour.md).

When you're unsure how to do something, ask your shepherd. [Setting
up](setup.md) walks a first herd in more detail.
