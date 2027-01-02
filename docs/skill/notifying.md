# Notifying the human

With `[notify] enabled = true` in `$LOOPHERD_CONFIG_DIR/config.toml`, the
watch that first prints a `question` report or a `blocked` line also tells
the human outside your pane, once per event. A lead's watch sends for its
workers and for the lead itself, so a lead's questions and blocks reach the
human with no shepherd session running; the shepherd's watch still prints
the lead's, and a mark per event keeps it to one send:

```toml
[notify]
enabled = true                    # default false: nothing is sent
kinds = ["question", "blocked", "merge_alert", "self_restart", "no_broker", "lock_wait"]   # the default
herdr = true                      # herdr's toast on the watched socket; default true
command = "notify-send {herd}/{member} {text}"
pane_label = true                 # label the relaying pane in herdr; default false
```

`command` is optional: words split on whitespace (no quotes; use an array
of arguments for spaces), each placeholder (`{herd}`, `{member}`, `{kind}`,
`{text}`) filled within its own argument, never through a shell. `{text}`
is the question's first non-blank line, cut to 200 characters with token-like words
and a URL's credentials `[redacted]` (best-effort: a secret in an unknown shape
gets through), `blocked` (`blocked: <reason>` when the permission hook noted one), `no broker`, a merge alert's PR, or a `lock_wait`'s `waiting-lock <path> held by <holder> since <time>`. Each send runs detached
within 30s; a failing one leaves a `note` in the member's mailbox, once until it next succeeds.
`loopherd herds` reports a broken table, which sends nothing, and warns of
an enabled one with `herdr = false`, no `command` and no `pane_label`.
Notifying doesn't replace relaying: still tell the human in your pane. Not
sent: a question you read with `loopherd reports` before a watch saw it, and
a member already blocked when every watch started. A lead relaying a worker's
question as its own sends a second notification.

A `lock_wait` is sent once per wait on a Git LFS lock, beside the watch's
`waiting-lock` line; past the herd's `lock_wait_timeout` the wait is sent
again as a `question`.

A `no_broker` is sent once per outage of a lead's broker, by whichever
watch sees it first: the lead's own, or yours, which prints `<lead> no
broker`. Any watch seeing the broker run again re-arms it.

A `shepherd_reply` is sent for each of your replies to a phone message
(D409), only when `kinds` names it: it isn't in the default. The
herd's host sends it, by its own `config.toml`, whichever machine replied.
`{member}` is your name, `{herd}` the herd the message is about, empty when
none, and `{text}` always `replied on the phone page`, or `replied on the
herd's page` on a remote authority, never the reply.

Of a herd this machine only follows, your watch sends `question` and
`blocked`, and only when you act on that herd: its `keeper` is this machine's
person and no machine of theirs publishes it (D514). In a led herd that
includes its workers, whose lead's watch sends nothing for a keeper elsewhere.
Your watch prints no line for a worker, sets no pane label and waits on: its
lead handles it. A send that fails there is a `<your name> note` line in your
watch or its next, not a `note` for the member.

Nobody is told of a worker whose lead runs on another machine than the one that
publishes the herd, when that one's shepherd is who acts on it: the keeper's
machine publishes it, or it names no keeper. Only what the lead asks itself is sent.

Keeping a lead with `merge` off from merging, and its merge alert:
`loopherd docs merge-guard`.

`pane_label = true` (default false) also labels, in herdr's sidebar, the
pane that must relay or answer: yours when your watch prints a `question`
(`<member> asks: <text>`) or `blocked` line, whatever `kinds` says, and a
lead's own when it reports `--kind question`. The label takes the place of
the agent's name and is display-only: herdr still shows the pane's own
status, never `blocked`, so no watch reads it as a dialog. The human's next
prompt in that pane, or a new, resumed or cleared session there, clears it;
a background task finishing, such as your watch, or a compaction doesn't.
A lead's watch never labels for its workers. Clearing needs the
UserPromptSubmit hook from `install-hook`; `loopherd herds` warns when
`pane_label` is on without it. If you installed with `install-hook
--settings <file>`, pass the same `--settings <file>` to `herds`.
