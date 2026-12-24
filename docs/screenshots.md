# Screenshots

`scripts/screenshots` renders the shots of loopherd that the README and the
junderdo.dev loopherd page use. It stages a herd in a herdr session of its
own and needs no screen and no hand arrangement:

```bash
scripts/screenshots --out /tmp/shots
```

For each of the view's themes (`phosphor`, the default, `purple-orange`, `catppuccin`, and
`herdr`, which here follows the staged `herdr.toml`'s `catppuccin`) it writes:

- `herdr-shepherd-view-<theme>.png`: a whole herdr client, with the shepherd's
  pane beside `loopherd view`.
- `loopherd-view-<theme>.png`: `loopherd view` alone.

`--theme <name>` and `--layout herdr|view` limit it to one of each.

## What it needs

Python 3.10 or newer, `tmux`, `herdr`, `cargo`, `git` and a Chromium. It looks for Chromium in
`$CHROMIUM`, then on `PATH` (`chromium`, `google-chrome`), then among
Playwright's downloads. A missing one is named, with its install, before
anything starts. The text is set in DejaVu Sans Mono, or Menlo on macOS, so
shots made on different machines can differ slightly; two runs on one machine
match.

## What it stages

Everything runs under a temp dir that is also the `HOME`, herdr config and
loopherd state of what it starts, and is removed when it exits. It never uses
your herdr session or your loopherd state.

The content is checked in under `tests/fixtures/screenshots/`:

- `herd.json`: the members, their branches and the state each shows in herdr.
- `reports/<member>.jsonl`: their mailboxes, which fill the detail panel, the
  context gauges and the events.
- `herds/loopherd-cards.toml`: the herd file, for the slots and lead switches.
- `shepherd.ansi`: what the shepherd's pane shows. It is written by hand, not
  captured from a live Claude. Keep its lines within 62 columns.
- `herdr.toml`: the session's herdr config.

Keep the content free of text that depends on the clock. The view shows
`waiting on lead: 3, oldest 12m` once a stopped member has reported done since
its last `start`, so each done member's mailbox has a resumed `start` after its
report.

## Updating the README

```bash
scripts/screenshots --readme
```

This rewrites `docs/images/loopherd-view.png`: the `view` layout in the
default theme. If the staged herd changed, check that the image's alt text in
`README.md` still describes it.

## Updating junderdo.dev

Copy the shots you want into a checkout of `junderdo/junderdo.dev`, then point
the carousel in `src/routes/projects/loopherd/+page.svelte` at them in a PR
there:

```bash
cp /tmp/shots/*.png <junderdo.dev checkout>/src/lib/assets/
```
