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

Each adds loopherd's Claude hooks and skill, asks what else to add, section by
section, and ends on `Next: loopherd start`. [Installing loopherd](install.md)
has the requirements, what each question adds, and where the binary goes.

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
it. Outside herdr, steps 4 to 6 print `next: inside herdr, run ...` instead
of offering a command. Run it again after each step; it picks up from there.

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
5. **A lead.** With a `[lead]` table and no lead running, it offers
   `loopherd lead <herd>`. For a stopped lead it offers `loopherd revive`, or
   `retire` if what it ran in is gone; if it can't tell, it says what to check.
6. **A ready task.** With a task ready, it offers `loopherd feed <herd>`,
   which starts a member per ready task, or says why feed would refuse them
   all. With nothing to feed, it reports the herds that have members done.
   If none has any, it prints a hint and exits 0: how to make a task ready
   (a label, a local issue file, or its tracker's doc) so a later run offers
   feed, or, for a herd with no `[queue]`, to use `loopherd add`.

When several herds run the repo, steps 5 and 6 look at each, the default
herd first, and stop at the first with something to run or fix; a hint is
for the first herd. Your first pull request comes from step 6's task.

## From here on, three commands

- `loopherd view`: watch the herds and their members, and bring up the
  shepherd.
- `loopherd start`: check the setup again and say what's next.
- `loopherd docs tour`: a walk through loopherd's ideas and commands; the
  same as [the tour](tour.md).

When you're unsure how to do something, ask your shepherd. [Setting
up](setup.md) walks a first herd in more detail.
