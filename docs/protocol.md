# Authority wire protocol, v1

How a client (a laptop's loopherd, later a host's outbox or the phone page)
talks to a self-hosted or cloud **authority** (D211, D223). An authority
keeps one **event log per herd**. It orders writes, numbers them, and serves
them to clients, who resume from a cursor.

`src/herd_log.rs` is this contract in code: the `HerdLog` trait, an in-process
log, and the conformance suite every placement runs. Where this page and the
suite disagree, the suite wins; fix this page.

## Source of truth

Embedded loopherd's files stay the source of truth (D277). A served
authority keeps each herd's log in step with them: it diffs the herd's
stores against the log's fold and appends the differences, with authority
write IDs. Clients act on the desktop through `request` events (below).

## Transport and addressing

- TLS only. There is no plain-text or unauthenticated mode. A client
  trusts an authority's certificate one of two ways, settled when it pairs
  (D330):
  - **Public.** Joined without `--pin`: the certificate chains to a root
    the client's machine trusts and names the URL's host. The client keeps no pin and accepts
    any certificate that does, so the authority can renew it. A cloud
    authority is reached this way. The roots are the system's, or those in
    `SSL_CERT_FILE` and `SSL_CERT_DIR` when either is set.
  - **Pinned.** Joined with `--pin`, as a self-signed `serve` must be
    (D370). The client pins the SHA-256 fingerprint of the leaf
    certificate's DER bytes and refuses any other certificate, even one
    that chains to a trusted root.
- The client checks a public certificate against the URL's host, sends a
  host name (not an IP address) as the TLS server name, and sends the URL's
  `<host>:<port>` as `Host`. An IPv6 host is bracketed: `https://[::1]:7443`.
- A server listens only on the interfaces given in its config or flags.
- Every path starts with `/v1`. A breaking change takes a new prefix.
- A herd is addressed by its name, the same name as its herd file
  (`herd::is_name`: not empty, no `/`, no leading `.`), percent-encoded as
  one path segment. `loopherd authority serve` also refuses a name with a
  control character or any of `\ / : * ? " < > |`, or over 200 bytes
  (D390), with HTTP 400 `bad_herd_name` before the upgrade. Its first write
  refuses a new herd whose name differs only in case from one it holds, or
  whose escaped journal name would pass 240 bytes, with `bad_herd_name`:
  a frame on the socket, carrying the held herd as `held` for a case twin,
  or HTTP 400 from the phone's request.
- Every request but `POST /v1/pair` and a `GET` of the phone page's files
  needs a paired device's token before anything else is checked: without
  one it is `unauthorized` (401), before any `not_found`, `method_not_allowed`,
  `bad_herd_name` or `bad_message`.

| Path | Method | What |
|---|---|---|
| `/v1/pair` | `POST` | Trade a pairing code for a device token (no bearer token) |
| `/v1/herds` | `GET` | Names of the herds that have a log, without `serve`'s private ones, as `{"herds": ["alpha", …]}`, sorted; `serve` adds `"self_hosted": true`, and a cloud authority must not (D413); `serve` also adds `"published_by": {"alpha": "laptop"}`, the device publishing each herd it doesn't ([D420](decisions/D420.md)), and `"now": "2026-12-19T10:00:00Z"`, its clock, which `release` checks a reservation's age by ([D483](decisions/D483.md)); any authority adds `"published_by_you": ["alpha", …]`, those of `herds` that a device of the asking device's person publishes, the one asking or another, and on `serve` its own herds for the owner person's devices. Without the field a client acts as no herd's keeper ([D514](decisions/D514.md)) |
| `/v1/people` | `GET` | The authority's people, and which of them is asking ([The people list](#the-people-list)) |
| `/v1/herds/<herd>/log` | `GET`, WebSocket upgrade | Snapshot, follow and write one herd's log |
| `/v1/phone/state` | `GET` | `serve` only: every herd as the phone page shows it ([The phone page](#the-phone-page)) |
| `/v1/phone/herds/<herd>/requests` | `POST` | `serve` only: write a request from the phone page |
| `/v1/phone/herds/<herd>/requests/<seq>` | `GET` | `serve` only: the answer to a request |
| `/phone`, `/phone.js`, `/phone.css` | `GET` | `serve` only: the phone page itself (no bearer token) |

## Devices and tokens

- `loopherd authority pair` on the server prints a one-time code and the
  command a laptop runs, `loopherd authority join <base> --pin <sha256>`,
  its pin the certificate's fingerprint (`https://<host>:<port>` stands for
  the base when `pair` knows none). The code is good for one pairing and expires
  after 10 minutes; a new `pair` replaces it. Only its SHA-256 and expiry
  are kept, in the config dir's `authority/pairing.json`, which `serve`
  reads. A wrong code, or a pairing refused with `device_exists`, leaves it
  good. `pair` also prints the phone page's link with the code in its
  fragment, `https://<host>:<port>/phone#code=<code>`, and a terminal QR of
  it ([The phone page](#the-phone-page)).
- Clients treat codes and tokens as opaque: they send a code as typed and
  keep whatever token comes back. The form of each is the authority's own
  choice; the forms below are `loopherd authority serve`'s, and the cloud's
  name the account and region (D414).
- `serve`'s code is 16 random characters of Crockford base32 (80 bits), printed
  in groups of four, such as `7K2M-QX9D-4RTW-H0BZ`. The server reads it as
  Crockford decoding does: case and hyphens are ignored, `I` and `L` read as
  `1`, and `O` as `0`. At 80 bits no attempt cap is needed; a cap would only
  let any host on the network burn the code with wrong guesses.
- The client sends `POST /v1/pair` with
  `{"code": "<code>", "device": "<device name>"}`. The server answers
  `{"device": "<device name>", "token": "<token>"}`. `serve`'s token is 32
  random bytes, base64url without padding. A token is shown only this once.
  The server keeps only its SHA-256, with the device's name and pairing date, in
  `authority/devices.json`.
- **A phone's token** opens only the `/v1/phone/` endpoints. The phone page
  adds `"phone": true` to its `POST /v1/pair`, which `devices.json` keeps as
  the device's `phone`; any other path then answers `forbidden` (403). A
  device paired without it, as a phone was before the field existed, has a
  full token until it is revoked and paired again (D332). An authority
  without the phone page refuses to pair a phone ([The phone
  page](#the-phone-page)).
- A device name is 1 to 64 ASCII letters, digits, `-`, `_` or `.`,
  starting with a letter or digit.
- `loopherd authority join https://<host>[:<port>] [--pin <sha256>]`
  connects and checks the certificate before asking for the code (D370). A
  port left out is 443 (D513).
  With `--pin`, 64 hex digits in either case, the leaf's fingerprint must
  match it, chained or not; a mismatch is refused without sending the code.
  Without `--pin`, the certificate must be public; any other is refused,
  pointing at `pair`'s command. Neither refusal shows the presented
  fingerprint. `join` then sends the code on a new connection checked the
  same way: against the roots, or pinned. It keeps `{"url", "device"}` and,
  when pinned, the `"pin"` in the config dir's `authority/client.json`, and
  `{"url", "device", "token"}` in `authority/private/token.json`, each with the
  `"key"` of an authority first kept in another spelling (D513), both
  owner-only, and sets `authority = "<url>"` in `config.toml` (D312). Every
  lead's and worker's sandbox hides `authority/private/` (D452, D499). A
  `token` in `client.json`, from an older `join`, is still used, before
  `token.json`'s. A `token.json` naming another URL or device than
  `client.json` is refused and its token isn't sent. A re-join whose kept pairing for the URL had the
  other mode prints the switch and goes on.
- Every other request carries `Authorization: Bearer <token>`. That includes
  the WebSocket upgrade, so tokens never appear in URLs.
- Revoking a device (`loopherd authority revoke <device>`) invalidates its
  token at once. Each open socket rechecks its token every 100 ms, and
  before each write, so the device's sockets close with close
  code `4401` within that, and its next request is refused. A socket that
  can't check its token, because the devices file can't be read, closes
  with `1011`.
- When `serve` closes a socket with a code, it reads and ignores what the
  client still sends until the client answers the close, for up to 2 s. A
  write racing the close therefore can't reset the connection before the
  client reads the code.
- Device names are unique among paired devices. Pairing with a name in use
  is refused with `device_exists`; revoke the old device first. A revoked
  device's name pairs again only for its own person, since a member's
  `host` names its device; anyone else's pairing with it is refused with
  `device_name_taken`.
- **The serving machine's own device.** At each start `serve` pairs its own
  CLI as its host label under the owner person, with a new token, and keeps
  `{"url", "device", "token", "pin"}` owner-only in
  `<config>/authority/local.json`, its `url` the first `listen` address,
  through loopback when it is unspecified. The earlier token stops working, and a device another
  pairing gave that name is revoked. A pairing with the name is refused
  with `device_exists`, even once that device is revoked. The device sends
  requests as any owner's does, but a `request.done` from it is refused
  with `forbidden`: only `serve` answers as its label.

## People and roles

Every device belongs to a **person** (D278, D317), kept in `devices.json`
beside the devices:

```json
{
  "people": [
    {"id": "p-3f9c0a1e7b2d4c58", "name": "dana", "role": "owner", "github": "dana-gh"},
    {"id": "p-81d0e6b4a2c97f13", "name": "alice", "role": "operator", "removed_at": "2026-12-17T20:00:00Z"}
  ],
  "devices": [
    {"name": "laptop", "token_sha256": "…", "paired_at": "2026-12-17T19:00:00Z", "person": "p-3f9c0a1e7b2d4c58"},
    {"name": "phone", "token_sha256": "…", "paired_at": "2026-12-17T19:10:00Z", "person": "p-81d0e6b4a2c97f13", "revoked_at": "2026-12-17T20:00:00Z"}
  ]
}
```

- A person's `id` is stable and is the identity; `name` follows the
  device-name rules and is unique ignoring case (D419), so `Alice` picks
  `alice`; `github` is an optional linked login,
  never the identity; `removed_at` marks a removed person, who still names
  history. A device's `person` is that ID; `revoked_at` marks a revoked
  device, whose token is refused, as is one whose `person` is no one on
  record (D419). Times are RFC 3339, UTC, to the second.
- `loopherd authority pair --person <name>` pairs the next device to that
  person, made an operator when no one has the name; its ID waits in
  `pairing.json` as `person`. Without `--person` the device goes to the
  owner person, the first owner not removed.
- An authority always has an owner. `serve`'s start makes one named from
  `$USER` when there is none, and moves each device without a `person` to
  them.
- `loopherd authority people` lists people; `people set <name> --role
  owner|operator --github <login>` changes one. `remove-person <name>`
  revokes every device of theirs, spends a pending code issued for them,
  and marks them removed; a later `pair --person` brings them back. The last owner
  can't be made an operator or removed, and a herd's `keeper` can't be
  removed.
- **Roles.** An `owner` may do everything; an `operator` may send the
  requests D277 names (`tell`, `feed`, `pause`, `resume` and `mark_read`),
  `reserve`, as feeding is (D369 item 8), `shepherd_claim` and `shepherd_reply`, which the runner
  limits to the herd's keeper (D409), `herd_get`, which reads a value of
  the definition the fold already serves them (D411), and the eight host verbs, which the runner limits to the sending device's
  own members (D369 item 8). Every other verb is an owner's. A write whose body is
  `{"kind": "request", "verb": …}` is checked against the sending device's
  person's role before it is appended; one the role doesn't allow is
  refused with `forbidden` and never reaches the log, so nothing runs it.
  An operator's `request.done` is refused the same way: only an owner's
  device answers a request (D334). Of the other event kinds an operator may
  write `wait.set`, `wait.cleared` and `reservation.cleared`, which their
  own `feed` and `release` do, though a `reservation.cleared` whose `at` is
  under 30 minutes from the authority's clock, or ahead of it, is refused
  with `forbidden`, as that reservation may still be live (D476, D483); any other kind, or a body with none, is an
  owner's and refused with `forbidden` (D419). An owner's device writes a
  herd's state only as its publisher ([Herd state](#herd-state)).
- **Actor.** `serve` sets each `request` and `request.done` body's `actor` to
  `{"person": <person id>, "device": <device name>, "role": "owner"|"operator"}`
  from the sending token, replacing any `actor` the body carried (D278,
  D325, D334, D367). A host on a remote authority runs a
  request in the stamped `role`, an operator's when the `actor` has none it
  knows. Neither the authority's people list nor the host's own people ever
  widen what a request may do or steer. Only a request with no `actor`, written on the
  host itself, runs as the host's owner. The events
  `serve` writes from the desktop's files carry `"actor": "host"`, since a
  file change can't say who made it.
- **A signed-in person.** An authority may have pages of its own that people
  sign in to, as the cloud's web app does ([D457](decisions/D457.md)). A
  request sent from one comes from no device, so the authority stamps its
  `actor` as `{"person": <person id>, "role": "owner"|"operator"}`, with no
  `device`. The host runs it in that role, as it does a device's. These verbs
  need a device, and the host refuses them with `code` 2 when the `actor`
  names none: `reserve`, the eight host verbs, and `shepherd_tell`,
  `shepherd_withdraw`, `shepherd_claim` and `shepherd_reply`. Every other
  verb runs without one, `tell`, `feed`, `pause` and `resume` included. A
  `request.done` from a host on a remote authority always needs its
  `actor.device`, or it answers nothing ([Requests](#requests)).

### The people list

`GET /v1/people` lists the authority's people to any paired device, an
owner's or an operator's ([D496](decisions/D496.md)). A phone's token, which
opens only `/v1/phone/`, is refused as on every other path.

```json
{
  "people": [
    {"id": "p-3f9c0a1e7b2d4c58", "name": "dana", "role": "owner", "github": "dana-gh"},
    {"id": "p-81d0e6b4a2c97f13", "name": "alice", "role": "operator", "removed_at": "2026-12-17T20:00:00Z"}
  ],
  "you": "p-3f9c0a1e7b2d4c58"
}
```

- `people` holds everyone, removed people included, in the order they were
  added. `id`, `name` and `role` are always there. `github`, the linked
  login, and `removed_at`, an RFC 3339 time, are left out or `null` when
  there is none. Nothing else is listed, such as devices.
- `id` is the ID stamped as `actor.person`, and never changes. `name` may: a
  cloud authority gives each person's current GitHub login as theirs. A
  removed person and a current one may have the same name, as someone invited
  back does; a `keeper` naming it is the current one.
- `you` is the ID of the person whose device asked. The host's own commands
  act as that person, since an authority may have several owners. Without it
  they act as the first owner not removed.
- A role the client doesn't know reads as an operator's.
- An authority without the path answers 404 `not_found`, and the host uses
  its own `devices.json`, as before this path existed.

A host on a remote authority (one with herds in `[shared]`, or an older
`[authority] url`) resolves a herd's `keeper`
and `{requested_by}` from this list, and counts its people for `doctor`. It
reads the list when a command needs it, at most once per command, watch or
request, waiting at most 5 s to connect to each address and 5 s for each
read. It keeps the last one, with the URL it came from, in the config dir's
`authority/people.json` for when the authority can't be read or its answer
isn't such a list. `join` deletes that file, since another account may answer
at the same URL.

## Events

An event is one JSON object:

```json
{"seq": 42, "write_id": "laptop-7f3c9a1e-0005", "body": {"kind": "…", "…": "…"}}
```

- `seq` is assigned by the authority: 1 for a herd's first event, then one
  more for each event, with no gaps. Sequence numbers are per herd; two herds'
  numbers say nothing about each other's order.
- `write_id` comes from the client that wrote the event, or from the
  authority for events it wrote itself (below).
- `body` is the change itself, any JSON value. The log orders and stores
  bodies without reading them. An authority may refuse a body holding a
  number it can't store exactly, with `bad_message` naming the
  `write_id`; the cloud authority refuses one above 2^53 (D342). A served herd's bodies are objects with a
  `kind`, listed under [Herd state](#herd-state) below; `request` and
  `request.done` under [Requests](#requests).
- A herd's log exists from its first event. A served herd's first events
  hold the state the server adopted from its files, with authority write
  IDs (below).
- An authority keeps a herd's history whole until it compacts the log
  (below).

### Herd state

`loopherd authority serve` keeps each herd's log in step with the
desktop's files (D277, D318). Every second, and at once when herdr pushes
an event, it reads each herd's stores, diffs them against the log's
snapshot, and appends one event per difference. It publishes every
herd it shares, and the removal of any other it published (below). `src/herd_state.rs` is this section
in code: the fold, the reading and the diff.

**The fold.** A herd's state is one JSON object keyed by sub-store. A
herd's first event turns its state from `null` into this object with every
key present, then applies; a `kind` the fold doesn't know changes nothing.

```json
{
  "herd": {"definition": "<herd TOML>", "prompts": {"<prompt_file>": "<text>"}},
  "publisher": "<device>",
  "ledger": {"<member>": {"name": "<member>", "pane_id": "w1:p2", "…": "…"}},
  "mailboxes": {"<member>": [{"at": "…", "kind": "done", "text": "…"}]},
  "mailbox_cuts": {"<member>": {"start": 120, "question": {"index": 97, "entry": {"at": "…", "kind": "question", "text": "…"}}}},
  "mailbox_sizes": {"<member>": [500, 151200]},
  "marks": {"<member>": {"<mark>": "<text>"}},
  "paused": {"since": "2026-12-17T10:00:00Z", "reason": "…"},
  "gates": [{"member": "…", "head": "…", "outcome": "pass", "…": "…"}],
  "handoffs": {"<member>": {"written_at": "2026-12-17T10:00:00.000000000Z"}},
  "panes": {"<member>": "working"},
  "pane_sessions": {"<member>": "<session id>"},
  "loop": {"out_of_work": {"newest_member": "2026-12-17T10:00:00Z", "refused": 0, "seq": 52}, "merged": {"<member>": {"prs": [], "seq": 50}}},
  "hosts": {"<host>": {"connected": false, "since": "2026-12-19T10:00:00Z"}},
  "waiting": {"<member>": {"step": "after_merge", "host": "<host>"}},
  "reservations": {"<member>": {"card": "<task>", "host": "<label>", "at": "2026-12-19T10:00:00Z"}},
  "shepherd_messages": [{"seq": 41, "from": "olive", "at": "2026-12-21T10:00:00Z", "about": null, "text": "…", "state": "replied", "host": "<label>"}],
  "shepherd_replies": [{"seq": 45, "message": 41, "from": "shepherd", "host": "<label>", "at": "2026-12-21T10:05:00Z", "text": "…"}],
  "shepherd_size": [1, 1, 215]
}
```

`herd` and `paused` are `null` when there is none. `publisher` is the device
whose `<device>-adopt-<n>` or `<device>-sync-<n>` event last changed the herd's
state, by a `kind` from `herd.defined` to `loop.state` below, and `null` when
that was the authority's own or there is none yet; it is what the fold counts
a claim or reply by ([D501](decisions/D501.md)). `ledger` holds the
herd's members, each a ledger record as `ledger.json` stores it, retired
ones included; a record's `host`, when set, is the label of the machine it
runs on, and only that machine sets its `panes` entry. `loop` is described under [Loop
lines](#loop-lines). `reservations` holds
each name's latest reservation until that name's `ledger.member_set` or a
`reservation.cleared`; one whose `at` is 30 minutes or more from the
reader's clock, either way, is no longer live, which each reader checks, as
the fold never reads a clock (D379). It still holds its name against other
machines (D417).
`shepherd_messages` holds the latest messages an owner
sent the herd's shepherd, oldest first ([Messages to the
shepherd](#messages-to-the-shepherd)): `seq` is its event's, `state` is
`waiting`, `read`, `replied` or `withdrawn`, and only a read or replied one
has `host`, the machine whose watch claimed it. `shepherd_replies` holds the
shepherd's replies to them, oldest first: `message` is the `seq` of the
message answered, `from` the shepherd's name and `host` the machine it
replied from. A message may have `work` and a reply `seen`, left out until
there is one ([What the shepherd does, and
receipts](#what-the-shepherd-does-and-receipts)). How many are kept, and
`shepherd_size`, are described under [Kept messages](#kept-messages).
`mailboxes` holds only each member's newest entries;
`mailbox_cuts` and `mailbox_sizes` are described under [Cut
mailboxes](#cut-mailboxes). The other per-member keys hold only members in `ledger`,
and only those with something to hold. `hosts` and `waiting` are
described under [Host states](#host-states).

**Events.** Every body names its `kind`; `member` is a ledger name.

| `kind` | Other fields | Folds as |
|---|---|---|
| `herd.defined` | `definition`, the herd file's text; `prompts`, each prompt file its lead and templates name, keyed by its `prompt_file` as written, holding its text | `herd` becomes `{definition, prompts}` |
| `herd.removed` | | `herd` becomes `null` |
| `ledger.member_set` | `member`, `record` | `ledger[member]` becomes `record`, and `member` leaves `reservations`; a retired one's `question` leaves `mailbox_cuts`; one that is retired, or whose `created` differs from the record before, leaves `loop.merged` |
| `ledger.member_removed` | `member` | `member` leaves `ledger`, `mailboxes`, `mailbox_cuts`, `mailbox_sizes`, `marks`, `handoffs`, `panes`, `pane_sessions`, `waiting` and `loop.merged` |
| `mailbox.appended` | `member`; `index`, the entry's place from 0, counted from the mailbox's first entry ever; `entry`, one mailbox line | the entries of `mailboxes[member]` from `index` on are dropped, `entry` is added, and the mailboxes are [cut](#cut-mailboxes) to their limits |
| `marks.set` | `member`, `mark`, `text` | `marks[member][mark]` becomes `text` |
| `marks.removed` | `member`, `mark` | `mark` leaves `marks[member]`, and `member` leaves `marks` with its last |
| `paused.set` | `since`, `reason`, each a string or `null` | `paused` becomes `{since, reason}` |
| `paused.cleared` | | `paused` becomes `null` |
| `gates.recorded` | `index`, `run`, one gate run | `gates` is cut to `index` runs, then `run` is added |
| `gates.trimmed` | `count` | the first `count` runs leave `gates` |
| `handoff.written` | `member`, `written_at` | `handoffs[member]` becomes `{written_at}` |
| `handoff.set_aside` | `member` | `member` leaves `handoffs` |
| `pane.state` | `member`, `state`: `working`, `idle`, `blocked` or `gone`; `session`, the session in the pane, only while it isn't the one the member's ledger record names ([D392](decisions/D392.md)) | `panes[member]` becomes `state`, and `pane_sessions[member]` becomes `session`, or `member` leaves `pane_sessions` without one |
| `loop.state` | `line`: `out_of_work`, with `on`, a boolean, and when it is `true` `newest_member`, an RFC 3339 time or `null`, and `refused`, a count; or `merged`, with `member` and `prs`, a list of numbers | `out_of_work`: `loop.out_of_work` becomes `{newest_member, refused, seq}`, or `null` when `on` is `false`. `merged`: `loop.merged[member]` becomes `{prs, seq}` if `member` is in `ledger` and not retired. `seq` is the event's. Any other `line` changes nothing |
| `host.state` | `host`, a host label; `connected`, a boolean; `since`, an RFC 3339 time; `out_of_date`, `true` or absent | `hosts[host]` becomes `{connected, since}`, with `out_of_date` when it is `true` |
| `wait.set` | `member`; `step`, the step's name; `host` | `waiting[member]` becomes `{step, host}` |
| `wait.cleared` | `member` | `member` leaves `waiting` |
| `reservation` | `member`; `card`; `host`, the reserving device; `at`, RFC 3339 to the second | `reservations[member]` becomes `{card, host, at}` |
| `reservation.cleared` | `member`; `host` and `at`, the reservation's | `member` leaves `reservations` if its entry has that `host` and `at` |
| `shepherd.message` | `from`, a person's name; `at`, RFC 3339 to the second; `about`, a herd or `null`; `text` | added to `shepherd_messages` as `waiting`, and the messages are [cut](#kept-messages) to their limits |
| `shepherd.claimed` | `message`, a message's `seq`; `host`, the claiming device; `at` | that message, if `waiting`, becomes `read`, with `host`, and `claim`, the `seq` of the `shepherd_claim` it grants, read from the end of the event's write ID, `…shepherd-claimed-<seq>` |
| `shepherd.withdrawn` | `message`; `at` | that message, if `waiting`, becomes `withdrawn` |
| `shepherd.replied` | `message`; `from`, the shepherd's name; `host`, the replying device; `at`; `text` | that message, if `read` or `replied`, becomes `replied`, and the reply is added to `shepherd_replies`, and the messages are [cut](#kept-messages) to their limits |
| `shepherd.working` | `message`; `at` | that message, if `read` with no `work`, gets `work`, `{"state": "working", "at": …}` |
| `shepherd.stopped` | `message`; `at` | that message, if `read` and not `stopped`, gets `work`, `{"state": "stopped", "at": …}` |
| `shepherd.seen` | `reply`, a reply's `seq`; `person`, a person's ID; `name`, theirs; `at` | that reply gets `{person, name, at}` at the end of its `seen`, unless it has one of that `person` or holds 20 |

The `shepherd.` kinds count under an `authority:` write ID. The herd's
`publisher` may also write four of them, under its own IDs:
`<device>-shepherd-claimed-<seq>` for `shepherd.claimed`,
`<device>-shepherd-replied-<seq>` for `shepherd.replied`,
`<device>-shepherd-working-<seq>` for `shepherd.working` and
`<device>-shepherd-stopped-<seq>` for `shepherd.stopped`. Any other of them
changes nothing: one of those four from another device, and a message,
withdrawal or receipt from any device, the publisher included. A message in another state
than the table asks for isn't changed either, so of a claim and a withdrawal
the first logged holds. [Messages to the shepherd](#messages-to-the-shepherd)
says which an authority takes on its socket.

The kinds from `herd.defined` to `loop.state` are a herd's publisher's alone
(D422). A socket write of one is `forbidden` unless its write ID is the sending
device's own `<device>-adopt-<n>` or `<device>-sync-<n>`, or its request
runner's `<device>-pane-<seq>` for `pane.state` or `<device>-handoff-<seq>` for
the `handoff.` kinds, for a member another machine hosts. It is `forbidden` too
when the authority publishes the herd itself: it defines the herd, or the log
holds an event it published.

The reverse holds too, as a herd's publisher is read from write IDs alone
([D505](decisions/D505.md)). A socket write whose ID ends in `adopt-<n>` or
`sync-<n>` is `forbidden`, from an owner's device or an operator's, unless the
ID is the sending device's own `<device>-adopt-<n>` or `<device>-sync-<n>` and
the kind is one of those above. Only the ending counts, so `sync-1`, `xsync-1`
and `-sync-1` are refused as well. A phone's request under such an ID is
`forbidden` whatever it names.

- **Write IDs.** A herd whose log doesn't exist yet is adopted: the events of
  its first publish carry `authority:adopt-<n>`, however many passes that
  takes, and later ones `authority:sync-<n>`. A process that takes over a
  first publish another began goes on with `sync-<n>`. Each pass numbers its
  events on from the last `seq` its snapshot held, or from the last number it
  used if that is higher, so an ID is never used for two events. A restart diffs against the log's snapshot, so it
  adopts nothing twice, appends nothing when nothing changed, and brings any
  change made while `serve` was down.
- **A host on a remote authority** (D334): `loopherd host` does the same as
  a client, under `<device>-adopt-<n>` and `<device>-sync-<n>`, with the
  device name it paired as.
- **Shared herds** (D508). A host on a remote authority publishes, and runs
  requests for, only the herds defined there that `config.toml`'s `[shared]`
  lists, read again on each pass. It appends nothing to any other log, not even
  one it published before: no event, no `herd.removed`, no `request.done`.
  Requests a log already held when its herd was listed never run. With a time
  as the herd's entry, the host leaves out members retired before it, with
  their mailboxes and marks, and gate runs that ended before it. It appends
  a pause before the members. `herd remove` and `herd rename` append the old
  name's `herd.removed`. So does the rewrite of an old `[authority] url`, for
  each herd the host published last that is gone from its machine.
- **Private herds on `serve`** (D508 item 10, [D527](decisions/D527.md)).
  `serve` publishes, and runs requests for, only the herds defined on its
  machine that `[shared]` lists. One that isn't listed is in no answer, on
  `/v1/herds`, a log socket or the phone page, even when its log is still held:
  a read, or a write of a request, gets `unknown_herd`, and a device's write of
  state under its name is `forbidden`. A herd a device published before one of
  that name was defined here stays the device's until it is removed.
- **Whose herds.** A writer publishes the herds it shares. `serve` also
  publishes the removal of every other herd with a log that is no longer
  defined on its machine, except another writer's. A herd is the writer's whose `adopt-<n>`
  or `sync-<n>` events its log holds last, and the authority's when it holds
  none: nobody has published it, or compaction dropped them all. Readers
  count answers by the same rule ([Requests](#requests)). A writer neither
  mirrors another's herd nor runs its requests.
- **Mailboxes** only grow. A rewritten one is sent from its first changed
  entry, at that `index`; one that only shrank has no event and stays as
  folded. Of a cut one, only the entries from its `start` on are compared.
  One whose file now ends before its `start` is sent whole, from `index` 0.
- **Gate runs** grow at the end and lose their oldest when the gate file
  rotates. `gates.trimmed` drops the fewest leading runs that leave the
  folded list a start of the stored one, then `gates.recorded` sends only
  the runs after it, so a rotation never sends a kept run again.
- **Marks** are a member's `<member>.<kind>` files beside the mailboxes,
  without their `.lock` and `.new` files. Store-wide marks, the read and
  watch cursors among them, are this host's and not served.
- **Handoffs** carry only that one exists and when it was written. No path
  or content leaves the desktop.
- **Pane states** come from the desktop herdr. `serve` subscribes to its
  pane lifecycle events and to agent status for every unretired member's
  pane that herdr's latest answer has, since herdr refuses a whole
  subscription naming a closed pane. It asks herdr for the panes only when
  an event arrives, and again each pass until herdr answers. `gone` means
  herdr has no agent in the member's pane; `idle` covers herdr's idle, done
  and unknown. A retired member's last state stays.
- **Never served**: locks (the host's) and the shepherd record (each
  device's shepherd keeps its own).

### Loop lines

The publisher checks each herd it publishes once a minute and writes what
changed as `loop.state` events ([D514](decisions/D514.md)), so that a shepherd
elsewhere sees the herd's `out of work` and `merged` lines and runs no command
from its file. A herd with a lead has neither line, as they are the lead's.

- `out_of_work` with `on: true` says the herd has no open worker and no task to
  feed or make ready. Pausing the herd writes nothing here and its streak goes
  on when it resumes, so a client shows nothing while `paused` is set.
  `newest_member` is when the newest member in its log was created: a new value
  is a new streak, with no `on: false` between.
  `refused` is how many listed tasks `feed` refuses for their names, as the
  streak began.
- `merged` says the member's `merged` check passed and it still needs closing
  out. `prs` holds the PRs merged since the herd's `after_merge` last ran for
  the member, and is empty for its first merge.
- A check that fails or can't finish writes nothing.
- What holds is what `loop` says, whichever events a client has read. It keeps
  which of those lines it has shown, by `seq`, and one whose `seq` isn't in
  `loop` no longer holds. A `merged` whose member's record has `after_merge`
  `"noted"` and all of `prs` in `merged_prs` is closed out.
- A client that doesn't know the kind, or a `line`, ignores it. An authority
  that doesn't know the kind refuses it as `forbidden`, as it does any unknown
  kind under a publisher's ID. The publisher goes on with everything else and
  tries again after 10 minutes, and other machines show no loop lines till then.

### Cut mailboxes

The fold keeps each member's newest mailbox entries only
([D509](decisions/D509.md)), so a snapshot stays small however long the herd
has run. The host's own mailbox files keep every entry.

**The limits.** After each `mailbox.appended`:

1. **The member's.** While its mailbox holds more than 500 entries, or its
   size is over 262,144 bytes (256 KiB), its oldest entry is dropped.
2. **The herd's.** While the mailboxes together are over 4,194,304 bytes
   (4 MiB), the oldest entry of one mailbox is dropped: of the retired
   members' mailboxes with an entry left, the one with the largest size, or
   when there is none, the one with the largest size of all. Of equally large
   ones, it is the one whose name comes first by its UTF-8 bytes. The choice
   is made again for each entry dropped.

**Size.** A mailbox's size is the length in UTF-8 bytes of its entries
written as one compact JSON array: no whitespace, every character as itself
but `"`, `\` and the control characters below U+0020, which take JSON's
two-character escape where it has one and `\u00xx` otherwise. That is what
`serde_json::to_string` and `JSON.stringify` write, so an empty mailbox is 2
bytes. The herd's is 2, plus each mailbox's size, its member's name in UTF-8
bytes and 4. An entry over a member's limit by itself is dropped too, which
leaves the mailbox empty.

**`mailbox_cuts`** has a member whose mailbox was cut, and no other:

- **`start`** is the `index` of the first entry kept, or of the next to come
  when none is.
- **`question`** is the question still open at `start`, `{index, entry}`,
  absent when there is none. A `question` entry dropped sets it; a `done`,
  `note`, `handoff`, `gate`, `land`, `answered` or `start` dropped clears it.
  An entry kept may have closed it since, so a reader takes it as the
  mailbox's first entry. A retired member has none. It counts towards no
  limit.

An event's `index` below `start` drops every entry kept, as each is after it:
the mailbox then holds the event's `entry` alone and `start` is its `index`,
with `question` kept only if its own `index` is lower. At `index` 0 the member
leaves `mailbox_cuts`.

**`mailbox_sizes`** has each mailbox's count of entries and its size, so that
an append measures only what it adds. The fold measures again a mailbox whose
count doesn't match. Readers can ignore it.

**A state from before the limits** has no `mailbox_sizes`. The next event of
any kind cuts it, each mailbox first and then the herd, before it applies. A
log from before them is cut as it is folded.

**A joined machine** adds to its own copy of a mailbox and never drops what
the state has cut since. It copies the entries in the events it reads, then
those in the state. When the state starts past the end of its copy, the
entries between are gone for it: the copy gets the `question`, if that is
among them, and a `missing` entry, `{"at", "kind": "missing", "count", "seq"}`,
for the rest, `seq` being the log's `seq` it had read through. `reports` prints
that entry once, and so does a `watch` whose place in the log was compacted
away. A `missing` entry is never sent to an authority.

**An older loopherd** ignores the two new keys and reads a cut mailbox as a
whole one:

- **A joined machine's** copy is rewritten to the entries kept, so `reports`
  there may print a report again or skip one, and says nothing of those cut.
- **The phone page** is the authority's own, so it needs no update.
- **A machine hosting some of the members** sends their mailboxes again from
  the first entry each time its `loopherd host` starts. The herd's host holds
  those entries already, so nothing changes.
- **A machine publishing the herd** finds the cut mailbox different at every
  pass, and appends all of it again each second. Update the loopherd that
  publishes a herd before the authority that folds it.

### Kept messages

The fold keeps a herd's newest messages to its shepherd, each with its replies
([D516](decisions/D516.md)). They are in the state and nowhere else, so a
snapshot holds them all, and compaction keeps those the state holds.

**The limits.** After an event adds a message or a reply, or makes one larger,
and while the state holds more than 1,000 messages or their size is over
9,437,184 bytes (9 MiB), one of these is dropped, the first there is:

1. the oldest message that isn't `waiting`, and with it every reply whose
   `message` the state no longer holds, but not the reply the event is about;
2. the oldest reply;
3. the oldest message.

The message and the reply that the event adds or is about are never dropped,
nor is the message that reply answers. So a `shepherd.claimed`, `.working` or
`.stopped` spares its message, and a `shepherd.seen` its reply and the message
answered. A reply whose message is already gone, as an older loopherd may have
left it, outlasts its own `shepherd.seen` too, and goes with the next message
dropped for another event. The choice is made again for each one dropped.

**Size.** An entry of `shepherd_messages` or `shepherd_replies` counts for its
length in UTF-8 bytes as compact JSON, written as for [a mailbox's
size](#cut-mailboxes), and 1 more. All its fields count, `work` and `seen` too.

**`shepherd_size`** is `[messages, replies, bytes]`: how many of each the state
holds, and their size together, so that an event measures only what it changes.
It is `null` before the first message. The fold measures every entry again,
rather than trust it:

- **When it is absent, or its counts don't match,** at the next event that adds
  a message or a reply, or that is about one the state holds, in a state [the
  table](#herd-state) asks for. That includes an event that then leaves the
  entry as it was, such as a second `shepherd.working`. Any other event leaves
  the size as it is.
- **When its bytes are too low,** once an event changes or drops entries that
  take more than it counts for all of them. Until one does, a size that is too
  low goes unnoticed, and only keeps more than the limit.
- **Before the first entry is dropped for the size,** so bytes that are too
  high drop nothing.

Readers can ignore it.

**An event about a message or a reply that was dropped** changes nothing, a
`shepherd.working`, `shepherd.stopped` or `shepherd.seen` included, and what was
dropped takes its `work` or `seen` along. A reply to a dropped message is refused, as the herd doesn't hold it.

**A snapshot** is one frame. A loopherd client takes one of up to 64 MiB, and
one from before D516 up to 16 MiB. Mailboxes may take 4 MiB of it and messages
9 MiB. Nothing limits the ledger.

**An older loopherd** cuts its own copy to the newest 50 messages and 50 replies
at the next one it folds. An older authority keeps only those, and refuses a
tell when it holds 50 and the oldest still waits.

### Host states

`serve` keeps each host's connection to each herd and publishes it there
(D328 item 8, D382), so every device reads the same answer.

- **Connected** means a socket of that device follows the herd's log as its
  host ([The log socket](#the-log-socket)); the label is the one requests
  are addressed to. The serving machine's own label is never published.
- **When.** A herd gets a `host.state` for each host its unretired members'
  records name, and for the device that publishes the herd when that isn't
  `serve` ([D399](decisions/D399.md) item 6), once when `serve` first sees the herd and again each time
  the connection changes, and only when its fold's `hosts` entry differs.
  `since` is when the connection last changed; a host not seen since
  `serve` started is disconnected since then, unless the fold already says
  it is disconnected, whose `since` is kept. `serve` appends them under
  `authority:host-<n>`, numbered from the last `seq` its snapshot held.
- **Out of date.** A disconnected host that has published the herd over at
  least 30 seconds without following it once since `serve` started has
  `"out_of_date": true` until it follows ([D420](decisions/D420.md) item 6):
  its `loopherd host` predates hosting follows. A quiet spell doesn't clear
  it, so it appends no `host.state`. `status` shows it as `on
  <host>, which looks out of date; update loopherd there`, and `--json` adds
  `host_out_of_date` on the member and `out_of_date` in `hosted_elsewhere`.
- **Waits.** A step the herd's host leaves for a member until its host
  comes back is a `wait.set`, which the herd's host writes through its own
  device as it finds the host gone, and a `wait.cleared` once the host is
  back. The steps are feed's `after_merge` and `retire`, and a lead's
  `tell`, `retire`, `release` and `restart`. A wait whose host is connected
  means nothing; readers show only those whose host is disconnected. A
  retired member holds none: its retiring `ledger.member_set` drops its
  wait, and a `wait.set` for one already retired changes nothing.
- **Readers.** `status`, on the serving machine from its own `serve` and on
  a joined machine from its fold, reads each member against its own herd's
  `hosts`, since a herd left with no member on a host stops getting its
  states. It shows a member on a disconnected host as
  `on <host>, unreachable since <T>`, and each wait under its herd as
  `waiting: <step> for <member>, <host> disconnected since <T>`; `--json`
  gives `unreachable_since` on the member and `waiting` on the herd. A
  joined machine that can't reach the authority shows the fold it last
  synced, each herd marked `stale since <T>` (`stale_since` in JSON), the
  time of that sync, and exits 1. On the serving machine, host states that
  can't be read are a warning on stderr and members show as plain
  `on <host>`; with `serve` stopped, only when a member is on another host
  or another device publishes a herd there. Once the authority can't be
  reached, no other herd is tried.

### Requests

A client acts on the desktop by writing a `request` event to a herd's log
(D277, D324). `serve` runs each once on the desktop, with its own herdr,
stores and credentials, and appends a `request.done` answering it.

| `verb` | Other fields | Runs on the desktop |
|---|---|---|
| `tell` | `member`, a member of this herd; `text` | `loopherd tell <member> <text>` |
| `feed` | `dry_run`, a boolean; `ready_timeout`, seconds | `loopherd feed <herd>` with them |
| `pause` | `reason`, a string or `null`, optional | `loopherd pause <herd> --reason <reason>` |
| `resume` | | `loopherd resume <herd>` |
| `mark_read` | | nothing: each device keeps its own read place, so the desktop's is untouched |
| `herd_get` | `key`, a dotted key of the herd file | `loopherd herd get <herd> <key>`: `message` is the value as TOML; an unset key answers `code` 1 |
| `add` | `template`; `params`, strings; `dry_run`, a boolean; `ready_timeout`, seconds | `loopherd add <herd> <template> <params>`, leaving focus where it is |
| `retire` | `member`; `close`, `force`, booleans; `lead`, optional | `loopherd retire <member>`, with `--close` and `--force` as given |
| `release` | `member`; `keep_branch`, `drop_branch`, booleans; `lead`, optional | `loopherd release <member>`, with `--keep-branch` and `--drop-branch` as given |
| `restart` | `member`; `force`, a boolean; `resume_only`, a boolean, optional; `lead`, optional | `loopherd restart <member>`, with `--force` as given, and `--resume-prompt-only` for `resume_only` |
| `note` | `member`; `created`, optional; `text` | appends a note of `text` to `member`'s mailbox |
| `reap` | `member`; `created`, optional; `outcome`, `merged` or `closed`; `spawned`, optional, `true` when the feed that sent it started a worker | retires `member` as feed does one it found finished: as `outcome`, closing its tab, then freeing its Git LFS locks; unless `spawned`, asks about a failed unlock left in a herd with no open worker |
| `reserve` | `member`; `card`, the task feed would start it for | reserves `member`'s name for the sending device, logging a `reservation` |
| `shepherd_tell` | `text`, at most 4,000 characters; `about`, a herd, optional | logs a `shepherd.message` for the herd's shepherd |
| `shepherd_withdraw` | `seq`, a message's | logs a `shepherd.withdrawn` while that message waits |
| `shepherd_claim` | `seq`; `shepherd`, the name the claiming watch runs as | logs a `shepherd.claimed` for the sending device while that message waits |
| `shepherd_reply` | `seq`; `shepherd`, the name replying; `text`, at most 4,000 characters | logs a `shepherd.replied` for the sending device, once that message is claimed |
| `member_set` | `member`; `record`, its whole ledger record | sets `member`'s ledger record to `record` |
| `member_removed` | `member` | removes `member`'s ledger record |
| `mailbox_append` | `member`; `index`, the entry's place from 0; `entry`, a mailbox line | appends `entry` to `member`'s mailbox |
| `mark_set` | `member`; `mark`, the mark's kind; `text` | writes `member`'s `mark` with `text` |
| `mark_removed` | `member`; `mark` | removes `member`'s `mark` |
| `handoff_written` | `member`; `written_at`, an RFC 3339 time | appends `handoff.written`; the handoff stays on its host |
| `handoff_set_aside` | `member` | appends `handoff.set_aside` |
| `pane_state` | `member`; `state` and, if any, `session`, as `pane.state` gives them | appends `pane.state` |

`add`, `retire`, `release`, `restart`, `note` and `reap` are **member
verbs** (D367), an owner's alone, which a member's host runs as its own CLI
would. Feed on the herd's host sends `note` and `reap` for a member on
another host: the note feed would append to its mailbox, and its retire
once its `done` check passes. A `reap` answers its retire's lines, joined
by `; `, and again for a member already retired answers `code` 0. Their
`created` is the one in the member's ledger record, which tells its run
from a later one under the same name.
`lead` on a `retire`, `release` or `restart` names the lead whose broker
sent it. The host then refuses `force`, `drop_branch` and a worktree that
isn't beside the herd's others, as it does for its own lead. A request
without it runs as an owner's.

`reserve` (D369 item 1, D379) is how a feed claims a name before it
spawns, so two machines' feeds never start the same task. It is sent
unaddressed, so the herd's host's runner arbitrates it, one request at a
time, and carries no `host` of its own: the reserving host is the
request's `actor.device`, so a device reserves only for itself.

- **Granted** with `code` 0, `reserved <member> for <device>`, unless a
  holder below has the name. The runner appends `reservation`, with `host`
  that device and `at` now, as `authority:reservation-<seq>`. Reserving a
  name the same device holds is granted again, from a new `at`.
- **Refused** with `code` 2, `refused: <member> is reserved by <host>`,
  when an unreleased ledger record of any herd (`released_at` unset, retired
  or not) has the name, naming its
  `host` or the herd's host's label for a record naming none, or when
  another device's reservation in any herd does, naming that device (D433). For a reservation
  no longer live, `<host>` goes on ` since <at> with no member recorded; …`
  and names the command that clears it. A `reserve` with no `actor.device`
  is refused too.
- **Ending.** A reservation ends at its name's `ledger.member_set`, or at a
  `reservation.cleared`, which `loopherd release <member>` appends for one
  no longer live, run by the shepherd or the human (D417). It takes the
  earlier of its own clock and the authority's `now`, and leaves one whose
  `at` is ahead of that (D483).
- **Feed.** On a herd with an authority (`config.toml`'s `authority` set,
  and not `"embedded"`, and the herd not a private one, which reserves
  nothing, D508), feed reserves each name once its slot and lock
  checks pass and before it takes the card's Git LFS locks. The herd's
  host reserves through its loopback device, and a host on a remote
  authority through its pairing. A refused name is `skipped <name>:
  reserved by <host>`, and its slot goes to the next task; a reserve that
  fails stops the feed with code 1. While the herd's host's own `serve` is
  down, its feed checks and logs the reservation in the authority's log
  itself, as `<label>-<random>-<n>` (D410). A dry run reserves nothing.
- **Feed of a herd published to a remote authority** goes on, on the machine
  that publishes it, while the authority or `loopherd host` is down (D510).
  That machine keeps each grant in `$STATE/authority/grants.json`: `loopherd
  host` writes one there before it logs and answers it, and the feed takes a
  name there under the same lock. With no full record of the herd's grants
  there, the feed stops and says to start `loopherd host`. The host then
  appends the feed's as `reservation`, from
  `<device>-taken-<member>-<at>-<cursor>`, unless its member has a record by
  then, and again if an earlier run's record ends it. If it lands after that
  record, the host ends it with a `reservation.cleared`,
  `<device>-started-<member>-<at>`.
- **A feed the runner runs** from a `feed` request checks the reservations
  itself, its own label's included while live, since another feed on that
  machine may be starting the name. It logs none, as no `reserve` request can
  run before that feed ends.

### Messages to the shepherd

An owner sends the shepherd a message through a herd's log, and one
watch of that shepherd's claims it, then prints it (D409, D416). The runner
answers all four verbs, one request at a time, and none of their answers
wakes a `watch`.

Who writes these four events depends on whether the authority signs people in
([D457](decisions/D457.md) item 11, [D501](decisions/D501.md)):

| Event | On `serve` | On an authority that signs people in, such as a cloud one |
|---|---|---|
| `shepherd.message` | `serve`'s runner, for an owner's phone's `shepherd_tell`, as `authority:shepherd-message-<seq>` | the authority itself, for a signed-in owner, as `authority:shepherd-message-<id>` |
| `shepherd.withdrawn` | the same, for a `shepherd_withdraw`, as `authority:shepherd-withdrawn-<seq>` | the same, as `authority:shepherd-withdrawn-<id>` |
| `shepherd.claimed` | the same, for a `shepherd_claim`, as `authority:shepherd-claimed-<seq>` | the runner of the herd's publisher, for a `shepherd_claim`, as `<device>-shepherd-claimed-<seq>` |
| `shepherd.replied` | the same, for a `shepherd_reply`, as `authority:shepherd-replied-<seq>` | the same, as `<device>-shepherd-replied-<seq>` |

`<seq>` is the request's `seq`, and `<id>` is the authority's to choose, one
per message or withdrawal in the herd.

- **On the socket.** `serve` refuses every device all `shepherd.` events with
  `forbidden`. An authority that signs people in refuses every device, the
  herd's publisher and an owner's included, a `shepherd.message`, a
  `shepherd.withdrawn`, a `shepherd_tell` and a `shepherd_withdraw`. It takes
  a `shepherd.claimed` or `shepherd.replied` only from the device that
  publishes the herd, under the ID above with that device's own name, and
  refuses any other with `forbidden`. It checks a message as the runner does:
  its length, and that fewer than 50 are `waiting`.
- **Who sends.** On `serve`, `shepherd_tell` and `shepherd_withdraw` are taken
  only by the phone page's `POST`, from an owner's device paired as a phone.
  Any other sender, and either verb on the log socket, is `forbidden`, with
  nothing appended.
- **A tell is refused** with `code` 2 when `about` names no herd on the
  authority, or when 50 of the herd's messages are `waiting`,
  so reading or withdrawing any of them makes room ([D516](decisions/D516.md)). A host on a remote authority refuses every
  tell and withdraw with `code` 2, whoever sent it.
- **A claim is granted once,** `claimed <herd>/<seq> for <device>`, to a
  device of the person who keeps the herd, sending the shepherd name the
  herd file gives. It is refused for a message already read, naming its
  host, or withdrawn. An operator may send one, as an operator may keep a
  herd. A watch keeps each claim's write ID until it has printed the
  message, so one cut off after its claim was granted sends it again, is
  answered as before, and the message is still printed.
- **A host on a remote authority** finds the herd's keeper in [the people
  list](#the-people-list), the last one it read while it can't read a new one,
  and matches them to the request's `actor.person`. With no list, or an
  authority that has none, it refuses claims and replies with `code` 2, saying
  why. It answers a claim or reply only once its event is in the log and the
  fold took it: a claim that lost to a withdrawal is refused, `<herd>/<seq>
  was withdrawn`, and so is one logged as another machine took the herd over.
- **A withdraw is refused** once the message is read or withdrawn.
- **A reply** may be sent any number of times to a message that is read or
  already replied, by the devices and shepherd name a claim takes, though not
  only the machine that claimed it. It is refused for a message the herd
  doesn't hold, one still waiting and one withdrawn. Once it is logged, the
  runner sends the `shepherd_reply` notification its host's `[notify]` asks
  for, without the text (D421).

#### What the shepherd does, and receipts

Three more events follow a message once it is read
([D515](decisions/D515.md)). None of them wakes a `watch`.

| Event | Who writes it | Write ID |
|---|---|---|
| `shepherd.working` | the herd's publisher | `<device>-shepherd-working-<message>`, or `authority:shepherd-working-<message>` on `serve` |
| `shepherd.stopped` | the same | `<device>-shepherd-stopped-<message>`, or `authority:shepherd-stopped-<message>` on `serve` |
| `shepherd.seen` | the authority itself, for a signed-in owner | `authority:shepherd-seen-<reply>-<person ID>` |

- **On the socket.** An authority that signs people in takes a
  `shepherd.working` or `shepherd.stopped` as it takes a claim: only from the
  device that publishes the herd, under the ID above with that device's own
  name. It refuses any other, and every device a `shepherd.seen`, with
  `forbidden`.
- **Working** says that the shepherd's agent was seen working after the claim.
  **Stopped** says that it then rested for 10 seconds without having replied, or
  rested for 30 seconds after the claim: it is idle, on a dialog or gone, and
  the event doesn't say which. Each is written once a message at most, and
  `stopped` is final, though a reply may still follow. A reply drops `work`.
- **When nobody can vouch for it.** A host whose herdr hasn't answered for 60
  seconds writes no `working`, and ends one it wrote with `stopped` 10 seconds
  later. A machine that takes over publishing the herd writes `stopped` for each
  message still `working` that was read on another machine.
- **What a page may show.** `working` holds only while the device that
  publishes the herd is connected; while it is away, nobody knows. A `read`
  message without `work` tells only that it was read: its host is from before
  these events, another machine claimed it, or nothing was seen yet.
- **Seen** says that an owner's page showed the reply. The authority writes it
  for a reply the herd keeps, once per person; of two, the first holds. A
  shepherd's watch prints the names with the
  reply when it prints that as an earlier entry. `serve` writes none.
- **No longer kept.** Any of the three for a message or reply the herd no
  longer keeps changes nothing. A message that is dropped takes its `work`
  along, and a reply its `seen`.
- **Before these events.** A client that doesn't know the kinds changes nothing
  by them. An authority that doesn't answers `forbidden`. The host then says so
  once, publishes everything else, and tries again after 10 minutes.

### Host verbs

The last eight are **host verbs** (D328): a member's host sends them to
write that member's stores on the desktop, one per event family, and the
desktop publishes each change as it would its own. `handoff_written`,
`handoff_set_aside` and `pane_state` have no file on the desktop, so the
runner appends the event itself, as `authority:handoff-<seq>` or
`authority:pane-<seq>` for the request's `seq`.

Every request body is `{"kind": "request", "verb": …}` plus its fields and
the `actor` `serve` stamps on it (above), and names its herd by the log it
is written to. It may also carry `host`, a host label (D328): the request
is then the machine with that label's to run, not the herd's host's
(below). No body or answer carries a
token, a credential or a file of the desktop's.

`request.done` has `request`, the request's `seq`; `verb`, as the request
gave it; `code`, the exit code; and `message`, what the run printed, one
line per line. Its write ID is `authority:done-<seq>`, or
`<device>-done-<seq>` from a host on a remote authority.

A run may print what another program did, such as a failing queue source's
error, so each word of a `message` that looks like a credential, or is the
value of a key like `token` or `password`, is replaced by `[redacted]`
([D423](decisions/D423.md)). A URL with credentials keeps its scheme, host,
path and plain parameters, and a full commit SHA, a UUID or a write ID is kept
unless the text mentions a credential ([D484](decisions/D484.md)). This is best effort: a secret in a shape it
doesn't know gets through, so a source shouldn't print its own. The answers
to `herd_get`, `reserve` and the `shepherd_` verbs quote no other program and
are sent whole: a `herd_get`'s value is already in the log's `herd.defined`.

- **Once.** A retry under the same write ID is a duplicate, so it adds no
  request and runs nothing again. `serve` answers each request it finds
  without a `request.done`, in `seq` order, one at a time; on a restart it
  reads the log again and runs only the requests still unanswered.
- **Refused.** A `verb` not in the table, a request missing a field the
  table doesn't call optional or holding one of the wrong type, a
  `ready_timeout` over 3600, a
  `tell` or member verb naming no member of the herd, a `reap` whose
  `outcome` is neither `merged` nor `closed`, a `note` or `reap` whose
  `created` isn't the one in its member's record,
  a `tell` to an attended member from an operator who didn't start it,
  or a member verb not stamped an owner's
  is answered with `code` 2 and a `message` starting `refused:`, and
  nothing runs.
- **Failed.** A request whose run crashes is answered with `code` 1, and the
  next one runs. A `serve` that can't run requests at all exits with an
  error rather than keep taking them.
- **Host verbs, refused.** Each is refused the same way when it has no
  `actor.device` or comes from the desktop's own label; when its member's record has a `host` other than `actor.device`,
  or isn't of the herd; when it names a member the ledger hasn't, except
  `member_set` and `member_removed`; and when a `member_set`'s `record`
  has another name, another herd or a `host` other than `actor.device`,
  which refuses a `member_set` that changes a member's host.
- **Host verbs, again.** Applying one again changes nothing and answers
  `code` 0: a `mailbox_append` whose `index` already holds `entry`, a
  `member_removed` of a member already gone. A `mailbox_append` past the
  mailbox's end, or over a different entry, fails with `code` 1. A host
  verb's `request.done` with `code` 0 wakes no `watch`.
- **A `herd_get`'s answer** wakes no `watch`, whatever its `code`: it changes
  nothing, and its sender is waiting for it.
- **Started by.** A member a `feed` request starts records the request's
  person as `started_by`, `{"person": <id>, "name": <name>}`, and its
  prompt's `{requested_by}` names them. A request with no `actor` was
  written on the desktop and runs as its owner person.
- **Only the host answers.** A `request.done` counts only from the herd's
  publisher, the writer whose `adopt-<n>` or `sync-<n>` events its log
  holds last, or the authority when it holds none: with an `authority:`
  write ID for a herd the authority publishes, or with the publisher's device
  as the `actor.device` its authority stamped on it (above). Another device's answer, an owner's
  included, answers nothing and cancels nothing (D334). When a herd changes
  hosts, an answer counts from any writer that has published the herd since
  the request was sent, whoever published it then included, and even if it
  first published the herd after it answered. So a host that takes a herd over
  runs only the requests no host answered. One may still run again when its
  first host crashed during the run, when the answer hadn't landed as the new
  host read the request, or when the host that answered never published the
  herd ([D334](decisions/D334.md)).
- **A host on a remote authority** runs the requests of its herds as
  `serve` does, keeping its place per herd (a cursor below every
  unanswered request, the herd's publisher as of that cursor, and the answers
  not yet sent, each with the event its request logs), so a restart neither
  skips nor repeats one. An event or answer whose write may not have landed is
  sent again under its write ID, the event first. A stop (SIGINT, SIGTERM, or Ctrl+C on Windows)
  starts no new request and lets the running one finish and be answered;
  while the herd stays on this host, only a crash during a run may run it
  again. Once another writer publishes the herd, it still sends the answers
  not yet sent. An answer the authority refuses for good, such as
  `forbidden`, is logged and dropped, so it can't hold up the requests
  behind it. Each request runs in the role stamped on its `actor` (above),
  under the name [the people list](#the-people-list) gives that person, or
  the host's name when the list doesn't hold them.
- **Addressed requests.** The herd's host runs only the requests
  addressed to no host or to its own label (its `config.toml`'s `host`,
  else its hostname). A machine joined to the authority runs, in its
  `loopherd host`, only those addressed to its own label, in every herd,
  once each, in `seq` order, keeping its place as a host on a remote
  authority does (above). The addressed machine answers
  under its own write ID, `authority:done-<seq>` from `serve` and
  `<device>-done-<seq>` from a joined machine, and the answer's `actor` has
  that machine's label as `device`: the authority stamps a device's, and
  `serve` writes its own. A joined machine runs `tell` and the member
  verbs of the verbs addressed to it, refusing the rest
  with code 2; the herd's host runs every verb. A request naming a member whose record has another `host`
  is refused `<member> runs on <host>, not <label>`.
- **Addressed, refused at once.** An authority takes a `request` with a
  `host` only while that host is connected: the label is the serving
  machine's own, or a socket of the device so named, an owner's, follows
  the herd's log as its host (`{"type": "follow", …, "host": true}`, [The
  log socket](#the-log-socket)). Otherwise it refuses the write with
  `host_not_connected`, carrying `host`, and the request never reaches the
  log; a retry of a write already in the log is acknowledged as a
  duplicate instead. A client exits with code 2, printing `refused: host
  <label> is not connected`. The phone page addresses no host: a phone
  request with `host` is refused with `bad_message`.
- **Unaddressed, to an away publisher.** In a herd another device publishes
  to `serve`, a `request` with no `host` is that device's to run, so while
  it isn't connected `serve` refuses it the same way, naming the device
  ([D399](decisions/D399.md) item 7). The phone page's requests get the
  refusal as HTTP 409. Nothing was written, so the same request under the
  same write ID is taken once the device is back.
- **Counted answers.** A reader, the client waiting on its request or a
  `watch`, counts a `request.done` for an addressed request only when its
  `actor.device` is the request's `host`, and for any other only from the
  herd's publisher (above). A `watch` tells which from the request, as it
  followed it or, for one from before the watch began, read from the log.
  An answer whose request it can't read (compacted, never written, or the
  read failed) wakes nothing, and the `watch` goes on.
- **A client** writes the request, retrying a write that may not have
  landed under the same ID, then follows the log after the request's `seq`
  until its `request.done` comes, and exits with its `code`. If compaction
  overtakes that follow, it looks for the answer in the events still in the
  log and follows on ([Compaction](#compaction)). With no
  answer in 10 minutes it stops waiting and fails, saying so; the request
  still runs once, and a `watch` wakes on its answer. A `shepherd_reply`
  waits 60 seconds in all, and then says the reply may still be sent. A
  `herd_get` waits 15 seconds, and then says the herd's host isn't
  answering ([D482](decisions/D482.md)).
- **Sent for a member elsewhere.** `tell`, `retire`, `release` and
  `restart` on a member whose record names another host, and `add --host
  <label>` for another machine, are sent as requests addressed to that
  host. The serving machine sends through its own device, and fails when
  `serve` isn't running; a joined machine sends through its pairing. Feed
  sends `note` and `reap` only from the serving machine; a feed from a
  request, or on a machine hosting its herds on a remote authority, leaves
  members on other hosts, printing `left <member>: it runs on <host>, which
  this feed doesn't reach`.
- **Waiting for a host.** Feed and a lead's broker don't send a step for a
  member whose host the herd's fold holds disconnected: feed prints
  `waiting: <step> for <member>, <host> disconnected since <T>` in its place
  and tries it again on its next run, and the broker exits 6 with that
  line and `; try it again on a later pass`, running nothing. A command a
  person runs is sent and refused at once, as above. The member keeps its
  slot and its last pane state meanwhile ([Host states](#host-states)).

### Cursors

A **cursor** is the `seq` of the last event a client has applied, and 0 for
none. Reading "after cursor `c`" gives every event with `seq > c`, in order.
A client stores its cursor per herd and per authority, and resumes from it
after a disconnect, so it neither misses nor repeats an event. A cursor
greater than the herd's last `seq` is refused with `cursor_ahead`. The
client's cursor then belongs to some other history, for example after a
server's state was reset, and the client must start again from a snapshot.
A cursor below the log's compaction is refused with `cursor_compacted`
(below), and the client likewise starts again from a snapshot.
loopherd's own follower does this itself (D326): it takes the snapshot,
hands it to its caller in place of the dropped events, and follows on
after the snapshot's cursor.

### Snapshots

A **snapshot** is the herd's state folded from events 1 to its `cursor`.
A new client takes a snapshot, then follows the log after the snapshot's
cursor. The fold is the authority's; clients apply later events with the
same fold.

### Compaction

An authority may **compact** a herd's log through a `seq` it chooses, from
0 to the log's last `seq` (D295); compacting through 0 drops nothing.
The events up to that `seq` are folded into a stored snapshot and dropped. When to compact is the authority's policy;
this page fixes only what compaction must keep:

- **Numbering continues unchanged.** The next event takes the next `seq`,
  as if nothing had been dropped.
- **Snapshots are unchanged.** A snapshot after compaction equals the one
  before it, and later events fold onto it as before.
- **Write IDs still apply once.** For every compacted event the authority
  keeps its write ID, its `seq` and enough to tell a same body from another
  (the body itself, or a digest of a canonical form of it that orders keys).
  A retry of a compacted write is a duplicate or `write_id_reused`, exactly
  as before compaction.
- **A cursor below the compaction is refused.** Reading after a cursor
  below the compacted `seq` is refused with `cursor_compacted`, carrying
  the compacted `seq` as `compacted`. The client's cursor is still part of
  this history, but the events it lacks are gone, so the client starts
  again from a snapshot. A cursor equal to the compacted `seq` or above it
  reads as before.
- **An open follow it overtakes is closed.** A `follow` whose next unsent
  event has been compacted is refused the same way, mid-stream: a
  `cursor_compacted` frame carrying the last `seq` it sent as `cursor` and
  the compacted `seq` as `compacted`, then close `4410`. A follow that has
  sent everything through the compacted `seq` or past it is unaffected. An
  authority never holds compaction back for an open follow, so a stalled
  client can't keep a herd's log whole.

Compaction is per herd: compacting one herd's log leaves every other
herd's untouched. Compacting through a `seq` at or below an earlier
compaction changes nothing. Compaction has no message of its own on the
socket, only the refusal of a follow it overtakes; it is the authority's
own act. `HerdLog::compact` past the last `seq` is refused
with `LogError::CursorAhead`, which no client ever sees.

What each of loopherd's own clients does when compaction has dropped events
it still needed, at the start of a follow or mid-stream (D326, D425):

| Client | What it does |
|---|---|
| A joined machine's reads (`herds`, `status`, `reports`) | Replace the herd's state with a snapshot |
| A joined `watch` | Goes on after the snapshot's cursor, with the herd's leads read again from the snapshot. The events up to that cursor wake nothing, but it wakes to say how many entries of each member were [cut](#cut-mailboxes) before this machine copied them |
| The shepherd's inbox | Replaces its messages with the snapshot's. A claim whose answer was dropped is settled by its message there: printed if the message's `claim` is that request, sent anew under another write ID if the message still waits, else dropped (D489) |
| A sender waiting on its request (`tell`, `feed`, `pause` and the rest) | Looks for its `request.done` in the events still in the log, since a snapshot holds no answers, then follows on after the snapshot's cursor. If that look fails, it looks again every second while it follows. If the answer was dropped it waits out its time, then fails, saying the log was compacted; the request still runs at most once |
| Readers of the events themselves (a host's request runner, the outbox's answers, who publishes a herd) | Go on from the first event still in the log. The rewrite of an old `[authority] url` takes a herd none of those names as one it can't tell about, not as the authority's (D508 item 14). The outbox takes a write at or below the compacted `seq` as answered (D428) |
| The phone page | Reads its state from snapshots. An answer asked for a `seq` below the compaction is refused with `cursor_compacted` (HTTP 409), which the page shows |

### Write IDs

Every write carries a `write_id` the client makes: 1 to 128 printable ASCII
characters with no spaces, not starting with `authority:` (below). The client's device name, a random part and a
counter keep IDs unique, for example `laptop-7f3c9a1e-0005`. A client that
doesn't know whether a write landed (a dropped socket, an outbox replay)
sends it again with the same ID. Within a herd, an ID is applied at most
once:

- The same ID with the same body is acknowledged again with the original
  `seq` and `"duplicate": true`. Nothing is appended.
- The same ID with a different body is refused with `write_id_reused`.
- IDs are scoped to their herd; the same ID in another herd is unrelated.

**Same body** means equal JSON values: objects with the same keys holding
equal values, in any key order; arrays with equal elements in the same
order; equal strings, booleans and nulls. An authority compares parsed
values, never raw bytes, so an outbox that re-serializes a body with its
keys reordered still gets a duplicate. Numbers spelled alike are equal;
placements may differ on whether `1` and `1.0` are, so a retry spells each
number as the first try did.

**Authority write IDs.** IDs starting with `authority:` belong to the
authority, for events no client wrote, such as the state a served herd
adopts from its files (`authority:adopt-1`, `authority:adopt-2`, …). A
client write whose ID starts with `authority:` is refused with
`bad_write_id`, so a client's ID never meets one of the authority's.
`serve`'s host states use `authority:host-<n>` ([Host states](#host-states)). The
server's socket write path refuses it before the write reaches the log;
`HerdLog::append` takes any valid ID, because the authority's own events go
through it too.

## The log socket

`GET /v1/herds/<herd>/log` upgraded to a WebSocket. Every message is one JSON
text frame with a `type`.

A client that reads sends one of these, once per socket:

```json
{"type": "snapshot"}
{"type": "follow", "cursor": 42}
```

- To `snapshot`, the server sends
  `{"type": "snapshot", "cursor": 42, "state": …}`, then follows from that
  cursor.
- A `follow` may add `"host": true`: the device follows the herd as a
  host of its members, and while the socket stays open, requests addressed
  to the device's name are taken, as are those addressed to no host in a
  herd the device publishes ([Requests](#requests)). An operator's
  device can't answer a request, so its hosting follow counts for nothing.
- To `follow`, the server sends every event after `cursor`, then
  `{"type": "caught_up", "cursor": <last seq sent>}`, then keeps following.
  `caught_up` is what lets a client read a finite backlog and stop.
- Following means each new event is sent as
  `{"type": "event", "seq": …, "write_id": …, "body": …}` as it is appended,
  in `seq` order, with none skipped. If compaction overtakes the follow
  first, it ends with `cursor_compacted` instead ([Compaction](#compaction)),
  so a client expects that refusal after `caught_up` as well as at the
  start, and starts again from a snapshot.

A client may write at any time, including as its first message or on a
socket that never reads:

```json
{"type": "write", "write_id": "laptop-7f3c9a1e-0005", "body": {"kind": "…"}}
```

An ID ending in `adopt-<n>` or `sync-<n>` is only for a publisher's own state
events ([Herd state](#herd-state)).

The server answers each write with
`{"type": "ack", "write_id": "…", "seq": 43, "duplicate": false}` or an
error naming the `write_id`. The writer also receives its own event on the
stream like everyone else; acks and events may interleave in either order.

Keepalive is the client's job (D450). A client sends the exact text
`{"type":"ping"}` at any time, and every authority answers
`{"type":"pong"}`; any other spelling of a ping, spaces included, is
`bad_message`.

- **A following client** pings a socket it has heard nothing on for 15 s,
  and reconnects when another 15 s bring nothing. Anything the authority
  sends counts as hearing from it.
- **A host**, which follows with `"host": true`, also pings every 15 s
  whatever it hears, and never less often than every 30 s. An authority that
  sends no pings can so tell a dead host, whose pings stop, from a quiet
  one; the frames it sends a host prove nothing ([D506](decisions/D506.md)).
  A v0.3.1 host pings only after 15 s of silence, and a v0.3.0 host never
  does, so missing pings from either don't show that it is dead.
- **The cloud authority** sends no pings of its own, and answers the text
  ping without waking its herd object (D341).
- **`serve`** also sends a WebSocket ping every 30 s, which keeps v0.3.0
  clients, which send no text ping, connected. It drops a socket it has
  heard nothing on for 90 s.
- **A `serve` from v0.3.0 or before** answers the text ping with
  `bad_message` and keeps the socket open. A client that has pinged takes
  that as the answer.

Opening a socket to a herd with no log succeeds; its first write creates
the herd's log, unless it is a `request`. A `request` to a herd with no log is
refused with `unknown_herd`, in a frame that names the `write_id`, and creates
none; the socket stays open. So a request a device queued before the herd was
deleted doesn't make it again ([D557](decisions/D557.md)). Any other first
write, a publisher's `herd.defined` among them, still creates the log. A
`snapshot` or `follow` of a herd with no log is refused with `unknown_herd`
too, and the socket closes.

## The phone page

A browser can't set `Authorization` on a WebSocket, so the phone page
reads and writes over plain HTTPS requests that carry the bearer token,
and never opens the log socket (D332).

The page and its API, `/phone` and `/v1/phone/`, are `serve`'s. Another
authority needn't have them, and the cloud doesn't: it shows herds in its own
signed-in pages instead ([D457](decisions/D457.md)). An authority without them
answers `not_found` (404) on those paths, whatever the method, and refuses a
`POST /v1/pair` with `"phone": true` as `bad_message` (400), leaving the code
good, so a phone never gets a full token there. As on any path, a `/v1/phone/`
request without a paired device's token is `unauthorized` first.

- **The page** (`/phone` and its script and style) holds no herd data and
  needs no token. It is served with a `Content-Security-Policy` that loads
  only its own files. Opened with `#code=<code>`, it asks for a device name
  and sends `POST /v1/pair` with `"phone": true`; the fragment never reaches the server. It
  keeps the token in the browser's local storage for the page, and drops
  it on any `401`. Text typed for a member stays there too, with the write
  ID it was sent under, until a send of it answers with a `seq` or the
  state shows its herd without that member; a state that lacks the herd
  changes nothing. An answer's write ID is dropped
  sooner, once the state's `question_id` is no longer the one it answered, so
  a later answer is a new write; a tell keeps its own while a question is
  open. A tab changes only its own drafts in storage, so a second tab's
  stay. A message for a shepherd is kept the same way, until it
  is sent or cleared, whichever herds the state shows; while none of them is
  that shepherd's, a paired page shows the text with a button that discards it,
  off while the text is being sent. Such a message also keeps each herd that
  may hold it, with what it was about there, since a write ID is known only to
  one herd's log. A resend repeats the first of them that is still the
  shepherd's, whatever the picker shows. All are dropped once the text or the
  pick is changed by hand, and one is once the authority's refusal shows that
  its log lacks the message: `unknown_herd` or `host_not_connected`, or any
  other `4xx` when no earlier try there went unanswered.
- **`GET /v1/phone/state`** answers `{"version": …, "now": …, "herds": [herd, …]}`,
  `now` being the host's clock and `herds` one entry per herd with a log,
  built from its snapshot:

  ```json
  {
    "name": "alpha",
    "paused": {"since": "…", "reason": "lunch"},
    "queue": {"templates": ["card"], "max": 3},
    "members": [{"name": "lh-1", "state": "idle", "host": null, "question": "merge or rebase?", "question_id": "2026-12-18T10:05:00Z"}],
    "mailbox": [{"member": "lh-1", "at": "…", "kind": "question", "text": "merge or rebase?"}]
  }
  ```

  `members` are the unretired ones; `state` is the fold's `panes` entry
  and `host` the record's, else the device that publishes the herd
  (`null`: the authority's own machine);
  `question` is the text of a member's last question, until a later report,
  `answered` or `start` entry closes it, and `question_id` tells it from the
  same text asked again: when it was asked, `null` with no question open. A question whose entry
  was [cut](#cut-mailboxes) shows all the same. `mailbox` holds the latest 30 reports (`done`, `question`,
  `note`, `handoff`, `gate`, `land`) of every member, newest first. The
  herd file, prompts, marks, gate runs, handoffs and pane contents are
  left out. `queue` is the herd file's settings; the tasks waiting to be fed
  aren't in the log (D332). An owner's reply also has each herd's
  `shepherd`, the name its file gives (`null` when it has no file that can
  be read), its `keeper`, `{"id": …, "name": …, "mine": …}`, the person whose
  devices may claim its messages, `mine` when that is the phone's own person,
  and its `shepherd_messages` and `shepherd_replies`, as the fold keeps
  them but only the newest 50 of each and any older message still `waiting`; an operator's leaves all four out. The page merges them into one
  thread per keeper and shepherd and shows its latest 50 entries. With `?since=<version>` equal to the current version, the
  server holds the reply until a herd's log moves or 25 seconds pass.
- **`POST /v1/phone/herds/<herd>/requests`** takes
  `{"write_id": …, "request": {"verb": …, …}}` and appends the request
  with `"kind": "request"`, checked against the role and stamped with the
  `actor` as a socket write is. Only `tell`, `feed`, `pause`, `resume`,
  `shepherd_tell` and `shepherd_withdraw`
  are taken (`bad_message`, 400, otherwise), the last two only from an
  owner's device paired as a phone (`forbidden`, 403), and only to a herd with a log
  (`unknown_herd`, 404). It answers `{"seq": …, "duplicate": …}`; write
  IDs work as on the socket.
- **`GET /v1/phone/herds/<herd>/requests/<seq>`** answers
  `{"done": {"code": …, "message": …}}` once the authority's
  `request.done` for that `seq` is in the log, holding the reply up to 25
  seconds for it, else `{"done": null}`.
- **Every `/v1/phone/` endpoint above** needs a paired device's bearer
  token, checked before a body is read, again before what it asks is
  written (D419), and again before a held reply is sent; without one it is
  `unauthorized` (401) and nothing is written. Errors are the JSON objects below, with HTTP statuses:
  `bad_message`, `bad_write_id` and `bad_herd_name` 400, `forbidden` 403,
  `unknown_herd` 404, `write_id_reused`, `cursor_ahead` (an answer asked
  for a `seq` past the log's last) and `cursor_compacted` (for one below the
  log's compaction) 409.

## Errors

An error is one JSON object with a stable `code` and a human `message`.
Before the upgrade it is the HTTP response body. On the socket it is a frame
`{"type": "error", "code": "…", "message": "…"}`, carrying `write_id` when it
answers a write. A `cursor_ahead` error also carries the refused `cursor`
and the log's last `seq` as `head`:
`{"type": "error", "code": "cursor_ahead", "message": "…", "cursor": 2, "head": 1}`.
A `cursor_compacted` error carries the refused `cursor` and the `seq` the
log was compacted through as `compacted`:
`{"type": "error", "code": "cursor_compacted", "message": "…", "cursor": 2, "compacted": 40}`.
A `rate_limited` error carries how long to wait before sending the write
again, as `retry_after_ms`:
`{"type": "error", "code": "rate_limited", "message": "…", "write_id": "laptop-7f3c9a1e-0005", "retry_after_ms": 250}`.
A `service_paused` error carries how long to wait before asking again, also
as `retry_after_ms`:
`{"type": "error", "code": "service_paused", "message": "…", "retry_after_ms": 60000}`.
Clients act on `code` and these fields, never on `message`.

**Caps.** Any authority may refuse a write over a cap it keeps, such as a
hosted authority's limits on herds, devices, history, sockets, write rate
or event size. `quota_exceeded` refuses it until the cap changes, so the
client doesn't send it again; its `message` names the cap for the human.
`rate_limited` refuses it for now: the client sends it again under the same
write ID once `retry_after_ms` has passed, never sooner. A client that won't
wait that long gives up on the write instead; `loopherd` gives up when
`retry_after_ms` is over 30 s. Either may come as the HTTP
answer to the upgrade of the socket a write was opened for, or as a frame
naming the write's `write_id`, after which the socket stays open.
The cloud authority refuses an event body over 65,536 bytes of JSON with
`quota_exceeded` (D458).
`loopherd authority serve` keeps no caps and never sends either.

**Turned away.** Two answers refuse the client itself for now, whatever it
asks (D502): `account_suspended`, while the authority's admin has suspended
the client's account, and `service_paused`, while the authority takes no
traffic from anyone. Only their admin can lift either.

- **What each refuses.** Every request a token is needed for, upgrades
  included, and every open socket of the account, or of every account. While
  the service is paused, `POST /v1/pair` is refused too; a code for a
  suspended account is refused with `account_suspended`. A pairing code
  refused either way isn't spent. A request that would be `unauthorized` may
  be answered `service_paused` instead, since a paused authority needn't
  check tokens; `account_suspended` goes only to a token it has checked.
- **How.** HTTP 403 or 503 with the JSON error as its body. An open socket
  gets the error as a frame, which names no `write_id` even when it answers a
  write, then close `4403` or `4503`. A client that saw only the close code
  takes it as the same answer, with no `message` and no wait named.
- **Nothing is lost.** The token stays good and the log keeps its numbering
  and write IDs. An authority sends the ack of each write it applied before
  either answer, so a write that gets the answer on its own socket wasn't
  applied. One whose socket dropped with no answer may have been, whatever a
  later try of it hears; sent again under its write ID, it applies once. Neither
  answer means `unauthorized`: a client never drops its token over them, and
  pairs again only if it is later told `unauthorized`.
- **When a client asks again.** After `service_paused`, once
  `retry_after_ms` has passed, never sooner. It is 1,000 to 300,000; a client
  takes a missing one as 30,000 and one outside that range as its nearest
  end. After `account_suspended`, which names no wait, once a minute. The
  wait holds for every request and socket of that pairing in one process.

What loopherd's own clients do on either answer:

| Client | What it does |
|---|---|
| `loopherd host`, joined or publishing its own herds | Keeps running, with its token, cursors, outbox and unsent answers, and asks again after the wait. Once let in, it follows on from its cursors and sends what was queued under the same write IDs |
| A joined machine's `status` | Shows the herds as last synced and exits 1, saying which answer it got; a queued write that was turned away has a line of its own |
| `status` on a machine that publishes its own herds | Shows them, warning that it can't read which hosts are connected and which answer it got; that alone doesn't change its exit code |
| `feed` run on the machine that publishes the herd | Warns the same way and goes on, checking names in its own records, or stops if those aren't complete (D510) |
| `feed` in a joined machine's lead, of a herd it follows | Warns the same way and goes on, but stops with an error at a name it has to reserve with the authority |
| A joined machine's command that only queues its writes, such as `report`, `handoff`, `retire` or `release` | Queues them and succeeds, as it does offline; `loopherd host` sends them once let in |
| A command that needs the authority's answer, such as a joined machine's `tell` or `pause` | Fails at once, saying which answer it got. A request that wasn't applied isn't kept. One that landed before its answer could be read is said to run still, and one an earlier try may have landed is said to have maybe been sent |
| `loopherd watch` on a joined machine | Ends as a failed command does, its cursors kept |

`loopherd authority serve` has no accounts and no pause, and never sends
either.

| `code` | HTTP | On the socket | When |
|---|---|---|---|
| `unauthorized` | 401 | close `4401` | Token missing, unknown or revoked; a revoked device's next write closes its socket at once |
| `bad_pairing_code` | 403 | | Pairing code wrong, used or expired |
| `bad_device_name` | 400 | | Pairing with a device name outside the rules |
| `device_exists` | 409 | | Pairing with a device name already in use |
| `device_name_taken` | 409 | | Pairing with the name of a revoked device whose person the code isn't for; `message` names them |
| `bad_herd_name` | 400 | frame, socket stays open | The path's herd isn't a herd name; on the socket or a phone request, a new herd differing only in case from a held one (carries `held`) |
| `not_found` | 404 | | No such path, `/phone` and `/v1/phone/` included on an authority without the phone page |
| `method_not_allowed` | 405 | | A method other than `GET`, save `POST /v1/pair` and `POST /v1/phone/herds/<herd>/requests` |
| `bad_message` | 400 | | A `/v1/pair` body that isn't `{"code": …, "device": …}` with an optional boolean `phone`, one with `"phone": true` on an authority without the phone page, or a phone request that isn't `{"write_id": …, "request": {"verb": …}}` with one of the phone's verbs |
| `bad_message` | 426 | | A log path requested without a WebSocket upgrade |
| `unknown_herd` | 404 | frame, then close `4404`; for a write, a frame naming the `write_id`, and the socket stays open | Reading a herd with no log, or a `request` to one, which is dropped for good and creates no log (D557) |
| `cursor_ahead` | | frame, then close `4409` | `follow` cursor past the last event; carries `cursor` and `head` |
| `cursor_compacted` | | frame, then close `4410` | `follow` cursor below the log's compaction, at the start or once compaction passes an open follow's next unsent event; carries `cursor` and `compacted` |
| `bad_message` | | frame, socket stays open | Malformed JSON, unknown `type`, or `snapshot`/`follow` sent twice; naming the `write_id`, a write body with a number the authority can't store exactly (D342) |
| `bad_write_id` | | frame, socket stays open | Write ID empty, too long, not printable ASCII, or starting with `authority:` |
| `write_id_reused` | | frame, socket stays open | Write ID applied before with a different body |
| `forbidden` | 403 | frame, socket stays open | A `request` whose verb, or an event whose kind, the device's person's role doesn't allow, a phone's token on a path outside `/v1/phone/`, a `shepherd_tell` or `shepherd_withdraw` from anything but an owner's phone, a socket write of a `shepherd.` event the authority doesn't take from that device ([Messages to the shepherd](#messages-to-the-shepherd)), one of a herd's state from a device that isn't its publisher, or anything else under a write ID ending in `adopt-<n>` or `sync-<n>`, from the phone page too ([Herd state](#herd-state)) |
| `host_not_connected` | | frame naming the `write_id`, socket stays open | A `request` addressed to a `host` that isn't connected to the herd, or to no host while the device that publishes the herd isn't; carries `host`, and `out_of_date: true` when that host looks out of date ([Host states](#host-states)) |
| `quota_exceeded` | 403 | frame naming the `write_id`, socket stays open | The write, the socket being opened or the device being paired would go over a cap; not retried. A pairing code refused this way isn't spent |
| `rate_limited` | 429 | frame naming the `write_id`, socket stays open | Writes, or a client's pairing attempts, come faster than the authority takes them; carries `retry_after_ms`, and the write is sent again under its write ID after it |
| `account_suspended` | 403 | frame, then close `4403` | The client's account is suspended; asked again once a minute ([Turned away](#errors)) |
| `service_paused` | 503 | frame, then close `4503` | The authority takes no traffic for now; carries `retry_after_ms`, and is asked again after it ([Turned away](#errors)) |
| `internal` | 500 | frame, then close `1011` | The authority failed; retry with the same write ID |

A failed certificate check, against the pin or the roots, is the client's
own refusal: it drops the connection before sending its token.

## Conformance

`herd_log::conformance` holds the checks every log passes, whatever holds
it: in process, behind `loopherd authority serve` through the client, or a
future cloud authority. They cover numbering from 1 with no gaps, reading
after a cursor, refusing a cursor ahead, applying a repeated write ID once,
refusing a reused ID with a different body, a retry with its object keys
reordered as a duplicate, per-herd write IDs, snapshots
as the fold up to their cursor, a snapshot of 13 MiB read whole, following a snapshot without missing or
repeating an event, compaction (snapshots and numbering unchanged across it,
a cursor below it refused, retries of compacted writes applied once, and
compaction per herd, compacting past the end refused, and compacting at or
below an earlier compaction ignored),
unknown herds, bad names and IDs, and one total order under concurrent
writers.

The compaction checks call `HerdLog::compact`, which the socket doesn't
carry. A placement reached through the client runs them by compacting the
served log directly, in the test that serves it.

An authority whose certificate chains to a trusted root, and whose herds
fold as the suite's fold does, runs every other check through the client
(D330):

```bash
LOOPHERD_CLOUD_URL=https://<host>:<port> LOOPHERD_CLOUD_TOKEN=<device token> \
  cargo test --test cloud_conformance
```

The test is skipped unless both are set, and fails if only one is. One more
check asserts that a `request` to a herd with no log is refused with
`unknown_herd` and creates none, while another first write does
([D557](decisions/D557.md)); it also needs `LOOPHERD_CLOUD_DEVICE`, below. Five
more use an owner's device and an operator's. One asserts that the
authority stamps an owner's `request.done` with its device's `actor` and
refuses an operator's, without which a host's answers count for nothing
(D334). Another asserts that a `shepherd.message`, a `shepherd.withdrawn` and a
`shepherd.seen` are `forbidden` from both, though the owner's publishes the herd
([D501](decisions/D501.md), [D515](decisions/D515.md)). One asserts that a
`shepherd.working` and a `shepherd.stopped` are taken from that publisher under
its own ID for each, and are `forbidden` under any other and from the operator's
(D515). Another asserts that a write ID ending in
`adopt-<n>` or `sync-<n>` is `forbidden` from both, except the owner's own on a
herd's state ([D505](decisions/D505.md)). The last asserts that both get the same
[people list](#the-people-list), with its fields and no others, and that each
one's `you` is on it in their role, the owner's with the ID the authority
stamps as `actor.person` (D496). They need two more variables, and fail when
the first two are set without them: `LOOPHERD_CLOUD_DEVICE`, the name of
`LOOPHERD_CLOUD_TOKEN`'s device, an owner's, and
`LOOPHERD_CLOUD_OPERATOR_TOKEN`, the token of an operator's device. The
suite's fold collects every body in order. Each check gives its herd names a random suffix, so
checks and runs share one authority without meeting. `serve`'s tests run
the same checks the same way against one in-process `serve`.

The suite doesn't check an open follow overtaken by compaction: whether a
follow still owes the compacted events depends on when the authority sends
them, which a check through `HerdLog` can't hold back. `serve`'s own tests
check it with a log that appends and compacts in one step its follow can't
read between (D295).

A placement runs the suite with
`herd_log_conformance!(|fold| <a fresh, empty log of that placement, folding with fold>)`.
Each check builds its own and reuses herd names, so the log must not be
shared between checks. The suite gives its own fold, so it runs against an
authority started for the test with that fold: an in-process `serve` reached
through the client, or a cloud authority's test build. A deployed authority,
whose fold is fixed, isn't a target. The suite is test-only code in the
binary crate, so it runs from the crate's own tests.

The suite's fold (`conformance::collect`) makes a herd's state the JSON
array of its event bodies in `seq` order: `[body1, body2, …]`. It holds
bodies only, never `seq` or `write_id`. A herd's first event turns its
state from nothing into `[body1]`; a herd with no events has no snapshot
(`unknown_herd`). A cloud test build that can't take a Rust fold implements
this one.

The suite also races retries of one write ID and takes snapshots during
writes, because a remote authority can get either wrong where the
in-process log's single lock can't. Each of 1000 race rounds starts its 8
tries together at a barrier, with a fresh write ID per round, so a
check-then-apply authority fails the check when run on more than one core.
