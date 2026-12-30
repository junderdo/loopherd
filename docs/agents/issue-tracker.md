# Issue tracking

Work is tracked on the Trello board https://trello.com/b/MtiTIrp1/loopherd.
Reach it only through `scripts/trello` (`scripts/trello help` for commands).
Cards are keyed `LH-<number>`, and that key is the issue key in branch
names, PR titles, and commits.

## Board model

**Lists are the stage**, ordered left to right:

| List | Meaning |
|---|---|
| Backlog | Not started. Top of the list is highest priority. |
| In Progress | Claimed. Someone is actively on it. |
| Review | Output is waiting for the human: an open PR, or a doc to read. |
| Done | Merged or accepted. |

**Labels are the kind of work and who acts next.**

Kind: a card carries exactly one of these.

| Label | Resolve it with |
|---|---|
| `wayfinding:research` | `research` skill: primary-source investigation written to `docs/research/` |
| `wayfinding:grilling` | `grilling` skill with the human, interactive or batch (below) |
| `wayfinding:prototype` | `prototype` skill: throwaway code that answers one design question |
| `wayfinding:domain` | `domain-modeling` skill: a decision recorded as an ADR or glossary entry |
| `impl:feat` | A vertical slice of behavior, built with the `tdd` skill |
| `impl:fix` | A bug. Start with the `diagnosing-bugs` skill |
| `impl:refactor` | A behavior-preserving restructure |
| `impl:chore` | Tooling, deps, CI, and docs that aren't wayfinding output |

Routing: add these as needed.

| Label | Meaning |
|---|---|
| `ready-for-agent` | Fully specified. Any agent may claim it unattended. |
| `need-human` | Stopped on a question, decision, or credential only the human can supply. The latest comment states exactly what is needed. |
| `ready-for-human` | A task only the human can do, such as a live check on their own machine or a purchase. Never claimed by an agent. |
| `blocked` | Waiting on other cards, named by a `blocked-by:` line in the description. |

Mode: add these to a `wayfinding:grilling` card.

| Label | Meaning |
|---|---|
| `grill:batch` | Grill in batch mode (D132). The grill answers every question with its own pick, then the human accepts all or overrides by number, in one round. Added by the human, or by the shepherd when the human asks for batch (D298); a lead never adds it on its own. A batch grill always runs unattended through the `grill-batch` route. |

Without `grill:batch` a grill is interactive: one question at a time, live
with the human. Pick batch when the human trusts the grill's picks enough to
review them once; interactive when the questions need the human's thinking.
Either mode switches partway: "batch the rest" in an interactive grill,
`discuss <n>` in a batch.

Herd: at most one of these, saying which herd feeds the card (D280).

| Label | Meaning |
|---|---|
| `herd:<name>` | The card belongs to the herd whose herd file is `<name>.toml`, such as `herd:loopherd-core`. The name comes from the file, never from a setting. |

- **The default herd.** A card with no `herd:` label belongs to the
  repo's one default herd, the herd file that sets `default = true`.
  `loopherd-core` is this board's default herd.
- **Moving a card** between herds is a relabel, and only while it sits in
  Backlog. A claimed card stays with the herd that claimed it; to move
  it, release it to Backlog first.
- **Two `herd:` labels** match no herd: no herd feeds the card, and it
  shows among the unready cards until one label is removed.
- **Filing.** A card filed from inside a herd (a lead's new cards, a review
  follow-up, a grill's implementation cards, a groomer's or a worker's
  discovered work) carries that herd's label, the default herd's included.
  A card the human files without one goes to the default herd.
- **A new herd's label** goes into `LABELS` in `scripts/trello`, and
  `scripts/trello setup-labels` creates it.

A card is **claimable** when it sits in Backlog, has `ready-for-agent`, has neither `need-human` nor `blocked`, and belongs to your herd: it carries your herd's label, or no `herd:` label when yours is the default herd. A `wayfinding:grilling` card with `grill:batch` is claimable without `ready-for-agent`, which a grilling card never carries.

A `blocked` card's description holds one line naming its blockers:

```text
blocked-by: LH-<n>[, LH-<m>…]
```

The line starts with lowercase `blocked-by:` at the very start of a line and
holds only comma-separated `LH-<n>` keys. Any other spelling (`Blocked-by:`,
`lh-2`, a bare `2`, prose) is warned about and the card is skipped.

Readiness and waiting are independent labels (D34). Block a fully specified
card with both `ready-for-agent` and `blocked`; an under-specified one gets
only `blocked`.

`scripts/trello unblock` (`--dry-run` to preview) finds every open `blocked`
card whose named cards are all in Done, comments `Unblocked: LH-<n> … Done`,
and drops `blocked` last, so a failed run leaves the card blocked for a rerun.
It never adds `ready-for-agent`: a card unblocks into whatever readiness it
was written with. A card without the line is left for a human; one naming a
missing card is left and warned about. It is board-wide and never touches
`herd:` labels, so a card unblocks into its own herd, and `blocked-by:` may
name another herd's card.

## Wayfinding tasks

A ready task marked `wayfinding:research`, `wayfinding:domain` or
`wayfinding:prototype` is answered rather than built. loopherd's queue routes
it to the herd's wayfinding template, whose worker resolves it with the
`research`, `domain-modeling` or `prototype` skill and hands in the output (a
research note, a decision record or a prototype) on a `docs/` branch.

## Working a card

1. **Pick.** Run `scripts/trello cards --list Backlog --label ready-for-agent`
   and take the first claimable card, your herd's label included (a `grill:batch` grilling card comes to
   a herd through its routed queue, not this pick). Then run `scripts/trello show LH-<n>`
   and read the description and every comment.
2. **Claim.** First re-run `scripts/trello show LH-<n>`: if the card has
   left Backlog or no longer belongs to your herd (relabeled, or a second
   `herd:` label added since it was fed), don't claim it; run `loopherd
   report --kind question` saying so instead. Otherwise run
   `scripts/trello move LH-<n> "In Progress"`, then comment
   `claimed by <agent name or HERDR_PANE_ID>`. A card already in In Progress belongs
   to someone else, so pick another.
3. **Work.** Use the skill its kind label names. Implementation goes on a
   branch named `<type>/LH-<n>-<slug>`, where `<type>` comes from the `impl:`
   label (`feat`, `fix`, `refactor`, or `chore`). Wayfinding output goes on
   `docs/LH-<n>-<slug>`.
4. **Finish.** The card is finished when every acceptance criterion is met and
   the checks pass (`cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`,
   `cargo test`).
   - Open a PR titled `<type>(LH-<n>): <summary>` with the card URL as the
     first line of the description.
   - Comment the PR link on the card and move the card to Review.
   - Wayfinding cards also comment a three-line summary of the outcome.
   - Last, run `loopherd report --kind done "<summary>"`, with the PR link in
     the summary. This is the one loopherd command a member runs against the
     real state dir; every other manual run uses a temp `XDG_STATE_HOME`,
     and when it can start a broker, which otherwise runs gh on your real login
     (D512), also `LOOPHERD_BROKER_LEASH_PID=<pid>`. The broker stops when that
     process does: `$$` lasts only for one command of an agent's shell tool, so
     run the whole trial in that command, or name a longer-lived pid.
5. **Stop cleanly** when you hit a question only the human can answer:
   - Run `scripts/trello label LH-<n> +need-human -ready-for-agent`.
   - Comment the specific question and the options you see.
   - Move the card back to Backlog.
   - Run `loopherd report --kind question "<the question>"`.

   Stopping like this beats guessing at a decision.

Any card that settles a decision, impl cards included, adds it as a new
`docs/decisions/D<n>.md` with `## Decision` and `## Why` sections, plus a
one-line index row in `docs/wayfinding.md`. Pick its number as below.

### Picking a decision number

Before choosing a number, list the D files on main and in every open PR, other
herds' included (D480). Run `gh` as your herd's gh account, or as your own
outside a herd:

```bash
git fetch origin
git ls-tree --full-tree --name-only origin/main docs/decisions/ | sort -V | tail -1
gh pr list --state open --limit 200 --json number,headRefName,files --jq '.[] | "\(.files[].path | select(test("^docs/decisions/D[0-9]+[.]md$"))) PR \(.number) \(.headRefName)"' | sort -V
```

- Take one past the highest number in either output. Leave a gap on main alone:
  an open PR may hold that number. The second list includes D files a PR only
  edits, which is harmless.
- Run it again right before pushing a new D file. If main or another open PR has
  taken your number since, renumber before you push.
- Run it once more right after opening your PR, or after pushing a new D file to
  an open one: two members can both pass the check before either pushes. If main
  or another open PR has your number too, whichever PR pushed it later renumbers
  at once, without waiting for a merge conflict. If you can't tell which did,
  the higher PR number renumbers.
- Branch from main as usual. Stack your PR on another only when your decision
  builds on one that is still in that open PR: PRs here are squash-merged, so a
  stacked PR conflicts again when its parent merges, and it waits for the
  parent's review.

A collision can still reach a merge (D18). When merging or rebasing onto
`origin/main` gives an add/add conflict on a D file, your PR merged second, so
renumber yours. The steps are the same for an early renumber, except where
noted:

- Take the next free number, D<new>, with the check above, main and open PRs
  both. Move your text to `D<new>.md` with heading `# D<new>`.
- Only in a merge conflict, resolve `D<old>.md` to main's version:
  `git checkout --theirs` in a merge, `--ours` in a rebase. Keeping your side
  overwrites main's decision.
- Fix your index row in `docs/wayfinding.md`, keeping main's row for D<old> if
  there is one.
- Run `git grep -nw 'D<old>'` from the repo root and fix every
  citation of your renumbered decision, leaving citations of the other PR's
  D<old>. Update the PR's title and body too.
- Comment on the PR that the decision was renumbered from D<old> to D<new>, so
  the verifier rechecks the citations.
- After an early renumber, bring main in by merging, never by rebasing: a rebase
  replays your old D<old> commit onto main's file and can lose either text.

PRs with different numbers can still conflict on neighbouring index rows in
`docs/wayfinding.md`. Keep both rows, in number order; nothing is renumbered.

### Follow-up work

Work you discover along the way becomes a new card in Backlog. Mention its
key in a comment on the card you're working; your own branch stays scoped to
the card you claimed.

## Writing a card

Use this description template:

```markdown
## Goal
One sentence: the observable outcome.

## Context
Why now, links to decisions (docs/decisions/D<n>.md) or other LH- cards.

## Acceptance criteria
- [ ] Checkable statements, each verifiable by a test, command, or file.

## Out of scope
- What a reasonable agent might wander into but shouldn't.
```

Add `ready-for-agent` only when every acceptance criterion is checkable
without asking the human. Fuzzy criteria mean the card needs wayfinding
first. A card that can't be specified until the human is grilled carries
`wayfinding:grilling` as its kind label, replacing any `impl:` label, and
never `ready-for-agent`; "needs grilling" in its text alone isn't enough.
The grill files the implementation cards once the decision settles.

```bash
scripts/trello create Backlog "Spawn a herd member from a template" \
  --label impl:feat --label ready-for-agent --label herd:loopherd-core \
  --desc-file card.md
```

Filing from inside a herd, add its `herd:` label as in the example (see
Herd above).

## GitHub issues

Issues reported on GitHub (`junderdo/loopherd`) reach the board only as
cards the shepherd mirrors from them after triage (D302); nobody works an
issue directly. A mirrored card's title ends `(GitHub #<n>)`, and its
description starts with:

```text
github: <issue URL> (reported by <login>)
```

Its last acceptance criterion is "The PR body says `Fixes #<n>`, so its
merge closes the GitHub issue." Put that line in the PR body as written.
Otherwise the card is worked like any other; questions go on the card, not
the issue, which only the shepherd comments on.

## Setup

`scripts/trello` reads `TRELLO_API_KEY` and `TRELLO_TOKEN` from the
environment or from `~/.config/loopherd/trello.env`. `scripts/trello setup-labels`
creates or recolors the labels above and is safe to re-run.

**Running loopherd-core's members on your own machine.** A machine joined
to the herd's authority (`docs/authority.md`, "Joining a herd as another
person") needs its own `~/.config/loopherd/trello.env` in loopherd's config
dir, holding your own `TRELLO_API_KEY` and `TRELLO_TOKEN` for an account on
the board. Its members' `scripts/trello` claims and comments then show as
you. The herd's host keeps its own `trello.env`, and loopherd never copies it
between machines (D350 item 8), so without yours every claim on that machine
fails.
