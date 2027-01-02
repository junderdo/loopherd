# Hosting a herd's authority on the LAN

A herd's **authority** is the machine that holds the herd's state and
serves it to other machines. Out of the box every machine is its own
authority (`embedded`), and nothing leaves it. Hosting one lets a second
machine on the same network, such as a laptop, pair with the machine that
runs the herd, such as a desktop
([D211](decisions/D211.md), [D277](decisions/D277.md)).

This page covers what ships today: starting the server on the host, pairing
another machine with it, listing and removing paired machines, the people
they belong to, reading and steering the host's herds from the joined
machine, running members and a lead of its own there with `loopherd host`,
publishing to a remote authority, and a phone page for steering from a
phone on the LAN.

Commands run on the host unless a step says otherwise. Every command here
also answers `--help`.

## 1. Pick the host

The host is the machine with the herd files, the repo, the credentials and
the herd's main lead. Joined machines can run members and a lead of their
own ([Read the host's herds](#8-read-the-hosts-herds-from-the-joined-machine)).
Every herd file change stays on the host; each joined machine keeps its own
members' records and sends them through `loopherd host`. The host must stay
on and awake while other machines use it (see
[Keep the host up](#keep-the-host-up)).

A machine either hosts an authority or joins one, never both. One that
joins keeps its own herds, [private](#your-own-herds-stay-private).

## 2. Set where it listens

`serve` listens only on the addresses you give it, and refuses to start
with none. Put them in the host's `config.toml` (on Linux and WSL,
`~/.config/loopherd/config.toml`):

```toml
[authority]
listen = ["0.0.0.0:7443"]
```

`0.0.0.0` means every network interface the machine has; give one address,
such as `192.168.1.20:7443`, to listen on that interface only. Any free
port works; this page uses `7443`. To listen on more than one address, list
each.

Anyone who can reach that address and port, such as anyone on the same
Wi-Fi, can try to pair, and a valid
[pairing code](#4-pair-pair-on-the-host) is all `serve` asks of them. So
prefer the host's one LAN address over `0.0.0.0` where that fits: the host
keeps the same address, and every machine you pair reaches it there. That
keeps `serve` off the host's other networks, though anyone on that LAN can
still try. `serve` can't start on an address the host no longer has, so if
your router hands out a new one now and then, reserve it there or keep
`0.0.0.0`.

Or pass the addresses on the command line instead, repeating `--listen` for
each: `loopherd authority serve --listen 0.0.0.0:7443`. Flags win over
`config.toml`.

## 3. Run `serve`

```bash
loopherd authority serve
```

It prints the addresses it listens on and its certificate's fingerprint:

```text
serving herd logs on 0.0.0.0:7443, certificate sha256 fd730dea…f631bd
```

It runs until you stop it (Ctrl-C), so give it its own terminal or herdr
pane. The connection is always encrypted (TLS). The first `serve` makes a
self-signed certificate and keeps it, owner-only, in the config dir's
`authority/` folder; later runs reuse it, so the fingerprint stays the
same. There is no unencrypted mode.

To have it started again when it exits, run it under a supervisor such as
systemd: [Restart `serve` when it dies](#restart-serve-when-it-dies).

### Share the host's herds

`serve` shows other machines only the herds you share. Every other herd on the
host is private: it is in none of `serve`'s answers and not on the phone page,
and no paired machine can publish a herd under its name
([D508](decisions/D508.md), [D527](decisions/D527.md)). With `serve` running,
share each herd you want to reach from elsewhere:

```bash
loopherd herd share alpha
```

It prints what goes up, asks, lists the herd in `[shared]` in `config.toml`, and
returns once `serve` has published it. The host needs no pairing for this. The
options, what goes up and what stays here are those of
[Share a herd](#share-a-herd). `init` makes a private herd and prints this
command.

To make a herd private again here, delete its line under `[shared]` in
`config.toml`. `serve` reads the list each time it is asked, so other machines
and phones no longer get the herd from it, though one may keep what it already
read. This holds only for the host's own `serve`: on a remote authority a herd
taken off the list [stays as it was last published](#share-a-herd).

The first `serve` writes to `config.toml` which herds it shares: `[shared]` lists
them, and `shared_on = "serve"` says the list is this `serve`'s own. It lists
each herd here that its own log already holds, as `true`, so a host set up
before herds were shared one by one goes on serving what it served. It prints
what it wrote, and how to share each herd it left private. Keep the `shared_on`
line: without it, the next start lists those herds again. If `serve` can't write
`config.toml` it warns and keeps trying, and until then serves only what it
served before. If it starts while `config.toml` can't be read, every machine that
asks is told to try again, until the file is repaired.

A list of shared herds counts for the authority it was written for, and no other:

- **You joined an authority before, and now run `serve`.** `serve` shares none of
  the herds `[shared]` listed for that authority. It takes them off `[shared]`,
  names them, and prints the `herd share` command for each private herd. A herd
  that an earlier `serve` here published stays shared on it.
- **You go back to that authority.** It keeps what went up before, but nothing is
  shared there until you run `loopherd herd share <herd>` for each herd again.
- **You run `serve` again after joining elsewhere.** It starts with nothing
  shared, as above.

## 4. Pair: `pair` on the host

```bash
loopherd authority pair
```

```text
pairing code A7YV-MRK9-JZXP-TFS6 for dana (owner), good once for 10 minutes
on a laptop, run: loopherd authority join https://192.168.1.20:7443 --pin fd730dea…f631bd
on a phone, open https://192.168.1.20:7443/phone#code=A7YV-MRK9-JZXP-TFS6, or scan:
<a QR code of that link>
```

A laptop runs that `join` command and types the code at its prompt
(below); a phone scans the QR ([Steer from a phone](#9-steer-from-a-phone)).
The `--pin` is the host's certificate fingerprint. The code stays out of
the command, so it never lands in shell history. With no address to put
in the command (no `[authority] listen` address but loopback, and no `--url`), `pair` prints
`https://<host>:<port>` in its place for you to fill in, beside the hint
on setting one.

The code is a one-time password for one machine. It is good for one
pairing and for 10 minutes, and a new `pair` replaces it. A running
`serve` picks it up without a restart.

**Keep the code private.** Until it is used or expires, anyone who has it
and can reach `serve` can pair a machine of their own as the person it was
made for. Type it on the joining machine, and don't share it, paste it or
send it anywhere else, such as a team chat to copy it from on the laptop.
The phone link and its QR code contain the code, so scan the QR straight
from the host's screen and keep both as private. If a code gets out, run
`pair` again: the new code replaces it. If someone may have used it already,
check `loopherd authority devices` and
[revoke](#6-list-and-revoke-devices) any machine you don't know.

Every paired machine belongs to a **person** ([D278](decisions/D278.md)).
Without a flag, the machine is yours: it goes to the host's owner person,
named after your login (`$USER`) the first time the host needs one. To pair
someone else's laptop, name them:

```bash
loopherd authority pair --person alice
```

A name no one has yet becomes a new person with the **operator** role; a
name already in use picks that person. See
[People and roles](#7-people-and-roles).

## 5. Join: `join` on the other machine

On the machine that joins, run the command `pair` printed. It names the
host's address, its LAN IP or a name this machine can resolve with the
port, and the host's certificate fingerprint as `--pin`
([D370](decisions/D370.md)):

```bash
loopherd authority join https://192.168.1.20:7443 --pin fd730dea…f631bd
```

`join` connects first and checks the certificate the host showed against
the pin, then asks for the code:

```text
https://192.168.1.20:7443's certificate matches --pin
pairing code:
```

Type the code (case and dashes don't matter) and press Enter:

```text
joined https://192.168.1.20:7443 as laptop
```

If the certificate isn't the pinned one, something else answered at that
address: `join` refuses before asking for the code, so the code isn't
sent. `--pin` takes exactly 64 hex digits, in either case.

Then it says which of the authority's herds this machine now follows:

```text
this machine follows alpha, beta; to leave one out, run `loopherd authority unfollow <herd>`
```

Herds this machine publishes aren't among them. Add `--follow <herd>`, once
for each herd, to follow only those ([Follow only the herds you
keep](#follow-only-the-herds-you-keep)).

`join` then keeps the URL, the device name and the pin in the config dir's
`authority/client.json`, and this machine's token in
`authority/private/token.json`, which
[sandboxed members can't read](#what-sandboxed-members-can-reach). It sets
`authority = "https://192.168.1.20:7443"`
and `host = "<device name>"` in its `config.toml`. Every later connection
to the host refuses any other certificate. A later `join` doesn't use the
kept pin; it checks only the `--pin` it is given.

Without `--pin`, `join` accepts only a certificate that chains to a root
this machine trusts and names the URL's host, such as a cloud authority's.
It keeps no pin; later connections accept any certificate for that host
that chains to a trusted root, so the authority can renew it. To join
Loopherd Cloud, run the command its pages give:

```bash
loopherd authority join https://cloud.loopherd.dev
```

An address with no port means port 443, and loopherd shows and keeps it
with `:443`, its host in lower case and without a trailing dot
([D513](decisions/D513.md)):

```text
https://cloud.loopherd.dev:443's certificate chains to a root this machine trusts
pairing code:
```

Any other certificate, such as `serve`'s self-signed one, is refused
before the code prompt, with the reason it didn't chain and a pointer to
`loopherd authority pair` and its `join … --pin …` command. The refusal
never shows the fingerprint the server presented: only the host's own
`pair` output is worth pinning. A certificate that chains to a trusted
root is still pinned when you pass `--pin`.

A re-join to the same URL that changes how the certificate is trusted
says so, then goes on:

```text
https://192.168.1.20:7443 was pinned to fd730dea…f631bd; now trusted through this machine's roots
https://192.168.1.20:7443 was trusted through the roots; now pinned to fd730dea…f631bd
```

- **The device name** is how the host lists this machine. It defaults to
  the hostname; pass `--device <name>` to pick another (letters, digits,
  `-`, `_` and `.`, up to 64). It is also this machine's host label, the
  `host` a member running here records in the ledger (D328). The serving
  machine's label is its own `config.toml` `host`, defaulting to its
  hostname; a record without `host` runs on its herd's host. Each machine
  acts on the panes, worktrees and herdr of its own members only:
  `status` shows another host's member as `on <host>` and this machine's
  own by their state ([D477](decisions/D477.md)), and `retire` or
  `release` of one refuses with `<name> runs on <host>; run it there`.
- **A wrong or expired code** fails with `bad_pairing_code` and leaves a
  good code good, so retype it, or run `pair` again if 10 minutes passed.
  A name already paired fails with `device_exists`; pick another with
  `--device`, or `revoke` the old one first. The name of a revoked
  device fails with `device_name_taken` unless the code is for the person
  it belonged to; the refusal names them. A code made without `--person` is
  the first owner's, so a second owner's old name needs
  `pair --person <name>`.
  A paired phone that scans a new code keeps its pairing: the page opens
  its herds, says which name it is paired as, and leaves the code unspent.
  If the page can't check that pairing (no network, a server error, or no
  answer in 10 seconds), it says so above the pairing form, keeps the
  pairing, and offers **Check again**.
- **Without `--device`** a machine keeps the label it has: `config.toml`'s
  `host`, else the hostname. So a plain `join` never changes the label its
  running members carry. A `--device` that would change it refuses while
  unretired members carry it, naming them and the `--device` that works.
- **Joining refuses**, changing nothing on this machine:
  - while it has unretired members of herds it follows on another authority,
    naming them. Its own herds' members don't count, nor members in no herd;
  - when a herd on the authority has the name of a herd file here. Rename
    this machine's with `loopherd herd rename`, or pick the herds to follow
    with [`--follow`](#follow-only-the-herds-you-keep). The code is spent by then, so
    `revoke` the device on the host and `pair` again;
  - when `--follow` names a herd with a herd file here, or leaves out one this
    machine still runs members of, or is starting one of;
  - on a machine that serves an authority, whose `config.toml` has
    `[authority] listen`. A host started with only `serve --listen` and no
    such setting isn't caught, so don't run `join` there.

  Joining another URL replaces the earlier join and says so. It also empties
  `[shared]`, naming the herds it held: the earlier authority keeps what went
  up, and nothing goes to the new one until you share again.
- **`join --host`** does what `join` does, and prints how to
  [share a herd](#share-a-herd).
- **`serve` refuses on a paired machine**, even with `--listen`: a machine
  reaches one authority or serves its own.

### Your own herds stay private

Joining shares nothing. The herds defined on the machine that joins stay
private: they go on exactly as before, their members keep running, and nobody
else sees them ([D508](decisions/D508.md)). Each command goes by the herd it
names, or its member's:

- **A private herd**, one with a herd file here, runs as on a machine with no
  authority, and with the authority down too. Its members' reports, hooks and
  handoffs stay in this machine's state dir, `loopherd host` sends nothing
  about it, and a request that names it from elsewhere is refused. `init`
  makes a private herd.
- **A shared herd**, one with a herd file here that you
  [shared](#share-a-herd), runs here the same way, and `loopherd host`
  publishes it to the authority.
- **A followed herd**, one another machine publishes, works as
  [below](#8-read-the-hosts-herds-from-the-joined-machine).

On a machine with herds of its own, a command that names no herd does this:

| Command | What it covers |
|---|---|
| `herds`, `status`, `reports`, `view` | All three kinds together, herds sorted by name. `view` only shows the followed ones. |
| `watch` | All three kinds, of the herds [its shepherd](#which-shepherd-watches-a-herd) is over |
| `stats`, `revive` | This machine's own herds, then the followed ones |
| `herd upgrade` | This machine's own |
| `pause --all`, `resume --all` | This machine's own, naming the followed ones left alone |

`herds` and `status` tag each herd `private`, `shared` or `followed from
<device>`, and `view` tags the followed ones; a machine with no authority
prints no tag. On the old `[authority] url` form only the authority knows
which herds are shared: while it can't be reached they show with no tag, and a
warning names them. In `--json`,
`status` gives each herd `sharing` (`private`, `shared` or `followed`), a
shared or followed one `authority`, and a followed one `followed_from`.
Where a private or shared herd and a followed one each have a member of one
name, `reports` names each `<herd>/<member>`, and so do `view`'s events and what
waits on you.

**With the authority down**, private and shared herds show in full, and
followed ones as last synced, each with `stale since <T>`. `status` and
`herds` then exit 1 if there are any. A `watch` goes on over the private and
shared herds, warns once that the followed ones go unwatched, and takes them
up again when the authority answers.

#### Follow only the herds you keep

A machine follows every herd on the authority unless told otherwise, other
people's included. Follow the herds you keep or run members of, and leave out
the rest:

```bash
loopherd authority unfollow beta
loopherd authority follow beta
```

An unfollowed herd is out of `herds`, `status`, `reports`, `watch` and `view`.
None of its members or leads start here, and `loopherd host` lets go of it
within seconds, so a request another machine addresses here for it is refused
`host_not_connected`. Nothing changes for the herd itself or on other machines.

`follow` in `config.toml` lists the herds followed. Without it, this machine
follows every one; `[]` follows none:

```toml
follow = ["alpha"]
```

- **The first `unfollow`**, with no `follow` yet, lists every other followed
  herd there. From then on a herd published later isn't followed until you
  `follow` it.
- **`follow` refuses** a name a herd file here has: this machine's own herds
  are never followed.
- **`unfollow` refuses** while this machine has unretired members of the herd,
  naming them, while one is starting, and until `loopherd host` has sent the
  authority all they did. Nothing would send it afterwards. It doesn't wait
  for the machine that publishes the herd to answer what was sent: it says how
  many writes are unanswered, and you won't hear here if one is refused.
- **Offline**, the first `unfollow` lists the herds as last synced, says so,
  and refuses when its copy of one can't be read.
- Neither runs in a lead's pane: `config.toml` is the human's to change.

#### Which shepherd watches a herd

A shepherd's `watch` reads the herds whose herd file's `shepherd` names it, or
names none for the default shepherd, whichever kind they are
([D336](decisions/D336.md)). A followed herd's file is on the machine that
publishes it, so `config.toml` here can put another of this machine's
shepherds over it:

```toml
[shepherds]
alpha = "ann"
```

That gives followed herd `alpha` to `shepherd-ann` here, and to no other
shepherd on this machine; `"shepherd"` names the default one. The entry counts
for followed herds only: `doctor` warns of one for any other herd, whose
shepherd its own file names. A running watch lets go of a followed herd that is
moved to another shepherd. The other shepherd's watch takes up one moved in
`config.toml` within seconds, and one moved in the herd's own file once that
watch is next started. Its shepherd's watch also takes up a herd first shared
while it waits ([below](#8-read-the-hosts-herds-from-the-joined-machine)), but
none while `config.toml` can't be read. Each followed herd then stays with the
shepherd a watch here last read it gives it, and the watch warns.

The machine that publishes the herd knows only the shepherd its file names, so
a phone message to `alpha` is claimed and answered under that name, whichever
of this machine's shepherds does it.

**Two herds with one name.** `init` and `herd rename` refuse a followed
herd's name. The old name of a herd this machine shared and has since renamed
or removed is free again. If a followed herd and a herd file here still come to share one,
the one this machine had first is used, and `loopherd doctor` fails
`herd <name> clash`, naming both. Joining an authority again after leaving it
counts as new, so a herd made here in between is the one used.

**One name, one side.** A name a private herd's member had, even a retired
one, isn't given to a followed herd's member on the same machine, nor the
other way round: a name's record and reports carry on from run to run, so the
authority would see the private ones. `add` and `spawn` refuse it, and `feed`
skips that task and goes on to the next.

An answer this machine sends to another machine's request, such as
`add --host`, or to any request about a herd it shares, goes in the herd's
log, so it holds `[private]` in place of the name of a private herd or its
member. A herd this machine shares isn't private, so its name and its
members' stay:

- In loopherd's own words, only where a message names that herd or member, or
  a folder or file named for one. A private herd called `machine` leaves the
  word "machine" in every message as it is, so nothing gives the name away. A
  name with a digit in it, such as `lh-7`, is cut wherever it stands, as no
  word of loopherd's own has one.
- In what another program printed (git, `gh`, herdr, a herd's own command) and
  the answer quotes, word by word: every whole word that is such a name is
  cut, even one that program meant otherwise. What a Claude settings file
  holds is cut the same way. Of a failed git or herdr command, the answer
  shows only which command it was, not its arguments.
- What a followed herd's member records, such as its worktree and its herdr
  session, stays, as the herd's log already holds it.
- A name the request's sender typed stays: the member it names, a template or
  its params, a message's or note's text, `herd get`'s key. A key the
  request's verb doesn't read doesn't count.
- What the log or the herd's file holds anyway stays: the file's text and its
  prompt files', the repo it names, a pause's reason, who sent the request,
  and the name of a member the answer is about, whoever had it before. The
  value `herd get` prints is never cut.
- A name a followed herd's member on another machine has too stays, as the
  herd's log already holds it.

**Two members with one name.** When a private herd here has a member
`pr-7` and a followed herd has one on another machine, a command that names `pr-7` refuses, naming both herds.
Name it `<herd>/pr-7` to pick one:

```bash
loopherd tell alpha/pr-7 "rebase on main"
```

## 6. List and revoke devices

On the host:

```bash
loopherd authority devices
```

```text
desk    dana  paired 2026-12-19T09:02:41Z  this machine
laptop  dana  paired 2026-12-17T19:36:10Z
```

Each line is the device, the person it belongs to, and when it paired.
`this machine` marks the device `serve` pairs its own CLI as, anew at each
start, which sends requests for members on other machines; no pairing
takes its name. `phone` marks one paired from the phone page.

To unpair one, such as a lost laptop:

```bash
loopherd authority revoke laptop
```

Its token stops working at once, and any connection it has open closes
within a tenth of a second, and its next request is refused. The host
keeps it on record as revoked, so the name is free to pair again: run
`pair` and `join` again.

### Replace a token members could read

A machine paired by an older loopherd keeps its token in
`authority/client.json`, where its sandboxed members could read it. The
pairing keeps working, and `loopherd doctor` warns until you replace the
token:

1. On the machine, quit each sandboxed member's Claude and run
   `loopherd revive --name <name>`, so its sandbox hides the new token.
   `restart` keeps the old sandbox.
2. On the authority, `loopherd authority devices` shows whose machine it is.
   Look before you revoke it, which takes it off that list.
3. There, `loopherd authority revoke <device>`, since a name still in use is
   refused `device_exists`, then `loopherd authority pair --person <name>`
   with the name from step 2. Without `--person` the code is the first
   owner's, and another person's machine is refused `device_name_taken`.
4. On the machine, run the `join` command `pair` printed, adding
   `--device <device>`. The herds it shares stay shared.
5. Restart `loopherd host` on the machine.

### Leave an authority

No command undoes a `join`. On the joined machine:

1. Retire the members it runs of the herds it follows, and stop its
   `loopherd host` if one runs. Its own herds' members can stay. A later
   `join` to another authority refuses while any it followed still run.
2. Remove the `authority = "https://…"` line and any `[shared]` table from
   `config.toml`. The authority keeps its copy of the herds it lists.
3. Delete `authority/client.json` and `authority/private/token.json` from
   the same config dir.

Do both 2 and 3. `client.json` holds this machine's pairing, and while it
is there, a `config.toml` that can't be read, such as one with a typo, makes
the machine act as joined again ([D322](decisions/D322.md)). Then `revoke`
the device on the host, as above, so its token stops working too.

## 7. People and roles

Each person has one of two roles:

- An **owner** may do everything, including pairing, revoking and
  managing people. The host's own commands always act as an owner, and an
  authority always keeps at least one.
- An **operator** may run herds from a joined machine: `tell`, `feed`,
  `pause`, `resume`, `herd get` and marking reports read. Their joined
  machine may also host members: it sends the host verbs
  ([protocol](protocol.md), "Requests") that write its own members' stores
  on the herd's host, and is refused for any other machine's member
  ([D369](decisions/D369.md) item 8). A request an operator's role doesn't
  allow is refused with `forbidden` and never runs.

List people on the host:

```bash
loopherd authority people
```

```text
dana  owner  devices laptop
alice  operator  github alice-gh  devices alice-phone
```

Change someone's role, or link their GitHub login (`--github ""` unlinks
it); the last owner can't become an operator:

```bash
loopherd authority people set alice --role owner --github alice-gh
```

To remove someone, revoking every device of theirs at once:

```bash
loopherd authority remove-person alice
```

```text
removed alice, revoked alice-phone
```

They stay listed with when they were removed, so history still names them,
and pairing a new device for them brings them back. A pairing code issued
for them before the removal stops working; run `pair` again. Removing is refused for
the last owner, and for a person a herd file names as its `keeper`; the
refusal names those herds.

On the first `serve` after upgrading, machines paired before people
existed move to the owner person, so a host with one human sees no change.

Restart `serve` after every upgrade. One still running from before people
existed doesn't know a revoke when it reads one: `revoke` and
`remove-person` print `revoked`, but it keeps accepting the token until you
restart it.

A person's name ignores case: `pair --person Alice` picks `alice`. A device
whose person is missing from `devices.json`, as after restoring part of it,
is refused; `devices` lists it with `-` for its person. `revoke` it and pair
it again under a new name.

### Keepers

Each herd has one keeper: the person its herd file's `keeper` names, by
name or ID, or the owner person when it names no one. An ID keeps naming
the same person when their name changes, so use it on a cloud authority
([below](#host-on-a-remote-authority)). Any shepherd may
watch any herd, but only the keeper's acts on it. On the host, whose own
commands are the owner person's, a shepherd's watch tags `out of work`
and `merged` with `(keeper: <name>)` for a herd someone else keeps, and
its watches send no `[notify]` for that herd.

The keeper can act from a machine that only follows the herd
([D514](decisions/D514.md)). Its shepherd's watch prints the herd's `out of
work` and `merged` with no tag and sends its `[notify]` for `question` and
`blocked`, in a led herd for the lead's own only. The machine that publishes the herd runs the checks behind those
lines, so the keeper's needs neither the repo nor its logins. On every other
machine that follows the herd, the lines end `(keeper: <name>)`, or `(on
<device>)` when the herd names no keeper, or one who isn't on the authority. On
the keeper's own machines they end
`(on <device>)` too when another machine of theirs publishes the herd, as that
one's shepherd acts. An authority too old to say
which herds a person publishes leaves every line tagged, and nothing is sent.
A device paired before the authority had people belongs to no one, so it never
acts as a keeper: `revoke` it and pair it again.

A shepherd's first watch of a followed herd prints the `out of work` and
`merged` that already hold, and one that was tagged prints again, untagged,
when this machine becomes the one that acts. When a `[notify]` command fails
there, the shepherd's next watch prints `<shepherd> note` with why.

A keeper who follows the herd from two machines and publishes it from neither
sees the lines, and gets the notifications, on both. `loopherd authority
unfollow` the herd on one machine, or give it a shepherd's name you don't run there under
`[shepherds]` in its `config.toml`.

A lead's `handoff` and `no
start after handoff` lines are the lead's own machine's shepherd's, whoever
keeps the herd ([D389](decisions/D389.md)); every other machine's watch
ends them `(on <host>)`.
Give a herd a keeper on the host:

```bash
loopherd herd set cards keeper '"alice"'
```

A private herd's `keeper` counts for nothing, as nobody else sees the herd:
this machine's shepherd acts on it, and `loopherd herds` warns of a `keeper`
that names someone else. On the old `[authority] url` form the watch goes by
what the authority last said of the herd; until it has once said, the herd is
left to its `keeper`, with a warning.

`loopherd herds` shows `keeper alice` under that herd, and warns of a
keeper who is no one on the authority or was removed; until that's fixed,
the owner's shepherd keeps the herd. Once more than one person shares the
authority, `doctor` warns of each herd without `merge_guard =
"credentials"`: its members push and merge with the host's credentials,
whoever asked. On a joined machine it warns only of the herds that machine
shares.

### Who started a member

Each request a joined machine sends carries the person and device its
token belongs to, and a member a request feeds records that person as
who started it; a member started on the host records the owner person
([D325](decisions/D325.md)). `loopherd status` shows `<member> by <name>`,
`loopherd reports` `<member> (by <name>)`, and a prompt's `{requested_by}`
names them, with their linked GitHub login. Only the person who started an
attended member, or an owner, may `tell` it from a joined machine.

## 8. Read the host's herds from the joined machine

This section is about the herds a joined machine follows. For its own, see
[Your own herds stay private](#your-own-herds-stay-private).

Once joined, these commands on the joined machine show the host's herds,
live ([D322](decisions/D322.md)):

- **`loopherd herds`** lists the host's herd files.
- **`loopherd status`** shows each member as the host's herdr last showed
  it: working, idle, blocked or gone. This machine's own members show the
  state its `loopherd host` last sent, or `on <this machine>, unreachable
  since <T>` while that isn't connected. Its own members, workers
  included, show `stalled` once idle too long, its lead only with no
  `loopherd watch` of its running; a lead on another machine never does
  here, since only its machine can tell. `--json` still names this machine
  as its own members' `host`, beside their state. It shows no queue task
  counts, which the host works out.
- **`loopherd reports`** shows the members' unread reports, and marks them
  read on this machine only: the host's own `reports` and `watch` still
  see them unread. The authority shares only each member's newest entries,
  at most 500 ([D509](decisions/D509.md)). If this machine was away while
  older ones it hadn't read were cut, a line such as `lh-1 missing
  2026-12-26 10:00 UTC 120 entries cut from the herd's shared state before
  this machine read them; the herd's host has them` says so once. Run
  `loopherd reports --all lh-1` on the host to read them.
- **`loopherd watch`** waits until a member reports, stops, is blocked or
  gone, or a request finishes on the host, prints what woke it, and exits.
  Like `reports`, it keeps its place on this machine only, so the host's
  watch and this one each see everything. The first `watch` here starts
  from now. A shepherd's `watch` that names no herd takes up a followed herd
  first shared while it waits, within a minute of the share's end, and reads
  it from then on ([D563](decisions/D563.md)). For a herd with a lead, on any
  machine, it wakes on the lead's news and on finished requests, and leaves
  the other members to the lead, as the host's own watch does. Run in this
  machine's lead, it wakes on every member, one such watch at a time: a
  second is refused, naming the first. Its first run starts from where this
  machine's shepherd's `watch` left off, so a report from before the lead
  started still wakes it. If the new lead is on another machine, such a report wakes
  no `watch` here; `loopherd reports` still shows it. A `watch` that was
  away for longer than the authority keeps the herd's events wakes to print
  the same `missing` lines as `reports`.
- **`loopherd stats`** reports from the host's herd log: every machine's
  members, their reports and the herd's gate runs. Tokens are those recorded
  when a member retired; an open member's, and a lead's, show only on the
  machine that holds its Claude transcripts.

`loopherd doctor` adds an `authority` check that the host answers.

These run on the host from the joined machine
([D324](decisions/D324.md)): `serve` runs each once, there, with the
host's herdr and credentials, and the joined machine prints what it
printed and exits with its code:

- **`loopherd tell <member> <text>`**, to a member of any of the host's herds.
- **`loopherd feed <herd>`**, with `--dry-run` and `--ready-timeout`.
- **`loopherd pause <herd>`** or `--all`, with `--reason`, and
  **`loopherd resume <herd>`** or `--all`: one request per herd.
- **`loopherd herd get <herd> <key>`** prints the value in the host's herd
  file ([D411](decisions/D411.md)). It waits its turn behind a request the
  host is running, such as a long feed, but gives up after 15 seconds,
  saying the herd's host isn't answering. It never prints this machine's
  synced copy instead ([D482](decisions/D482.md)).

```text
$ loopherd pause alpha --reason lunch
alpha now paused since 2026-12-17T12:00:00Z — lunch
```

A command that loses its connection sends its request again, and the host
still runs it only once. One other than `herd get` that gets no answer in
10 minutes stops waiting; the host still runs it, and `watch` shows when it's done.

A joined machine runs its own members of the host's herds
([D328](decisions/D328.md)): `loopherd add <herd> <template> <param>…` or
`loopherd spawn` starts the member in this machine's herdr, its record
naming this machine's `host` label. Its record, reports, marks and handoff
live in this machine's state dir, as on any machine, and its Claude hooks
work as there; the herd's file, its pause and the other hosts' members come
from what this machine last read from the host, with no network needed.
`add` refuses a name another host's member holds, and counts that host's
members against the queue's `max`. Each such command queues the writes it
made for the host in `$STATE/authority/outbox/<herd>.jsonl`; a `spawn`
outside any herd queues nothing. Hooks, `report` and `handoff` see only this
machine's members, so a pane id the host's member also has never matches it.

`loopherd host` sends the outbox, keeping running until stopped:

```sh
loopherd host
```

Each second, and at once when herdr shows a change, it reads the host's
herds into this machine's copy, queues its members' pane states from this
machine's herdr, and sends each herd's queued writes in order, one at a
time ([D363](decisions/D363.md)):

- **Offline.** Commands and hooks only queue, so they never wait on the
  network. A write that can't reach the host holds up the rest of its herd
  until the next pass; on reconnect the outbox goes out in order.
- **Unreadable here.** A herd whose files on this machine can't be read is
  named in `loopherd host`'s output and holds up no other herd; what changed
  in it is queued once they can be read.
- **Restart.** `<herd>.sent`, beside the outbox, counts the writes the host
  acked, so a restart sends only what's after it. A write sent twice is
  acked as a duplicate and applied once. On start, `loopherd host` also
  queues whatever the host's copy of this machine's members lacks. Writes
  the host has acked and answered are trimmed from the outbox.
- **Refused for good.** A write the host refuses, or answers with code 2,
  is dropped without holding up the rest; `loopherd host` prints it and
  `doctor` warns of each one. A restart doesn't send it again until the
  outbox's `<herd>.refused` file, which lists it, is removed
  ([D428](decisions/D428.md)).
- **Herd deleted.** A write to a herd the authority no longer has is refused
  for good with `unknown_herd`, so it can't make the herd again. Once the herd
  is shared again, `loopherd host` takes those refusals off `<herd>.refused` by
  itself and queues whatever the authority lacks of this machine's members as
  they are then; the dropped writes are never sent again
  ([D557](decisions/D557.md)).
- **Refused for now.** `rate_limited` sends the write again after
  `retry_after_ms`; `quota_exceeded` keeps it, and the writes after it,
  until the host takes it. `status` shows the held write.
- **Turned away.** While the service's admin has suspended your account, or
  paused the whole service, `status` shows the herds as last synced and says
  `account suspended` or `service paused`, and a command that needs the
  authority's answer, such as `tell`, fails saying so. `report`, `handoff`,
  `retire` and `release` queue as when offline. `loopherd host` keeps the
  outbox and goes on by itself once that is lifted; there is nothing to pair
  again ([D502](decisions/D502.md)).
It refuses on a machine that isn't joined, and when `config.toml`'s `host`
isn't the device it paired as. `doctor` fails on a joined machine with live
members of followed herds, or with [shared herds](#share-a-herd), while no
`loopherd host` runs. On a machine with both, one `loopherd host` does both
jobs, and `doctor` also fails for an older one that only publishes: update and
restart it.

`retire`, `release` and `revive` run here for this machine's own members,
offline too, and queue their writes for `loopherd host` to send
([D372](decisions/D372.md)). On a member hosted elsewhere they refuse,
naming its host:

```text
loopherd retire: refused: lh-1 runs on 192.168.1.20; run it there
```

`restart <name>` runs here too, for this machine's own members, a lead it
hosts included ([D389](decisions/D389.md)), and `restart --self` in this
machine's own lead ([D412](decisions/D412.md)). Any other `restart`, and the commands that
change herd files, run only on the host, and refuse here, naming the host:

```text
loopherd restart: `restart` runs on the herd's host; this machine is joined to https://192.168.1.20:7443 (D277)
```

The others are `herd set`, `unset`, `upgrade`, `remove` and `rename`.

`read` prints the screen of a member this machine hosts, offline too. A
member's screen never leaves its host, so for one hosted elsewhere it
refuses, naming the host ([D411](decisions/D411.md)):

```text
loopherd read: refused: lh-1 runs on 192.168.1.20; run it there
```

These act on this machine alone, joined or not:

| Command | Why it runs here |
|---|---|
| `setup`, `lead-defaults` | They edit this machine's `config.toml`, which is never served. |
| `gate` | It is this machine's own lead's gate, run in this machine's repo as its account. |
| `lock` | Git LFS locks live on the git host, so every machine asks it directly. |
| `report`, `handoff`, `land` and a lead's `broker` | They serve this machine's own members and lead, whose records, panes and worktrees are here. |

A joined machine may run its own lead of a herd, beside the host's
([D369](decisions/D369.md), [D384](decisions/D384.md)):

```sh
loopherd lead <herd>    # starts lead-<herd>-<host> here
```

- **Name.** The host's lead stays `lead-<herd>`; a joined machine's is
  `lead-<herd>-<host>`, which must fit a member name (at most 32 of a-z,
  0-9, `_` and `-`), else `lead` refuses and says to set a shorter `host`.
  A name another herd's lead has or had refuses too, as herd `alpha` on
  `laptop` and herd `alpha-laptop` on the host both give
  `lead-alpha-laptop`.
  Its record carries `host = <label>` and reaches the host through
  `loopherd host`'s outbox.
- **One per host.** A second `lead` on the same host refuses, naming the
  first. Another host's lead doesn't count.
- **Feed.** In that lead, `feed` runs here: it runs the herd's `[queue]`
  source in this machine's repo (`[repos]`), reserves each name through
  `serve` (D379), and starts members in this machine's herdr; members on
  other hosts it leaves without a line. A pause on the herd's host stops it
  once `loopherd host` syncs. A person's `feed` here stays a request the
  host runs.
- **`--host`.** `lead --host <other>` refuses: a lead starts where `lead`
  runs.
- **Merging.** Its `gate` and `land` run here, and `land` merges as this
  machine's account for the herd: `[gh_accounts] <herd>`, else the herd's
  recorded one, with that account's `gh auth token`. Without it, `land`
  reports `<login> isn't logged in to gh on <host>` and merges nothing. Its
  prompt's `{gh_account}` fills the same way ([D388](decisions/D388.md)).
  `land` lands only this machine's members' PRs, and the herd's host's
  `land` leaves a member's PR to its own host's lead while one is unretired:
  `it is from <name> on <host>, whose PRs <lead> lands`
  ([D431](decisions/D431.md)). A host with no lead has its members' PRs
  landed by the herd's host's lead; if that has none either, `land` says so.
  A dead lead holds its host's PRs until you `revive` it there or `retire`
  it, or merge by hand ([D495](decisions/D495.md)).
- **Checks.** A template's `done` and `merged` may write `{gh_account}`,
  filled on the machine that runs the check: this machine's account here,
  the recorded one on the herd's host. The herd records its login as the
  herd file's top-level `gh_account = "<login>"`, which `init` writes and
  `herd upgrade`'s `gh-account` change adds when it rewrites the checks.
- **`after_merge` and `install`** run here, for this machine's own members.
  The herd's host's feed leaves a member to its host's lead: `left <name>:
  <lead> reaps it on <host>`. A PR merged by hand runs them on the same
  machine as one `land` merged.
- **Credentials guard.** `lead` refuses a herd whose `[lead]` has
  `merge_guard = "credentials"`, whatever `merge` says: `a lead on <host> can't
  merge for a credentials-guarded herd (D114); its token stays on <herd
  host>`. `land` refuses with the same words when the herd turned guarded
  after its lead started. So does `revive`, with `refused <lead>: …` and
  exit 1, when that lead's Claude is gone; one still running is left alone.
- **Its shepherd.** Only this machine can revive the lead's pane, so this
  machine's shepherd acts on its `handoff` and `no start after handoff`
  lines ([D389](decisions/D389.md)). Keep a shepherd's `loopherd watch`
  running here over the herd: it asks `<lead> no start after handoff` of
  this machine's leads, and ends other machines' leads' handoffs `(on
  <host>)`. `doctor` warns `herd <herd> shepherd` while no watch here reads
  a herd with a lead here. That includes the time a shepherd spends on a
  wake before its next `watch`, so run `doctor` again before acting on it.
- **Its handoff.** The lead runs `loopherd restart --self` after its handoff,
  as the host's lead does, and this machine's shepherd can run `loopherd
  restart <lead>`. Both queue their writes for `loopherd host`.

A machine's `config.toml` says where a herd's members find their repo and
which gh account they act as on it ([D328](decisions/D328.md),
[D350](decisions/D350.md)):

```toml
[repos]
alpha = "~/src/alpha"   # else the herd's repo, ~ expanded on this machine

[gh_accounts]
alpha = "lapuser"       # a joined machine's {gh_account}; else the herd's recorded account

[max]
alpha = 2               # this machine's queue max for alpha; else the herd's max
```

Every machine's feed counts only its own unretired members against `max`,
the herd's host's included ([D369](decisions/D369.md) item 5). `loopherd
herds` shows a `[max]` entry as `max: <n> (this host)`.

On a joined machine, `add` refuses when the repo isn't a directory there:
`alpha's repo <path> isn't on laptop; clone it there or set [repos] alpha
in config.toml`. `add --host <label>` starts the member on that machine
while its `loopherd host` runs, from any machine, and the herd's host
sends that member's `tell`, `retire`, `release` and `restart` there, and
feed's notes and retire as `note` and `reap`; with
`serve` down it says to start `loopherd authority serve`. `spawn` and
`lead` take only this machine's label: a spawned member is in no herd, and
a lead starts on the machine that runs `lead`.

While a machine hosting members is disconnected, the herd's host waits for
it ([D382](decisions/D382.md)). Feed leaves a member's `after_merge` and
retire for its next run, and a lead's `tell`, `retire`, `release` or
`restart` on one exits 6, running nothing; the member keeps its host's slot.
`status`, on any machine, says so:

```text
alpha
  pr-7  on laptop, unreachable since 2026-12-19T10:00:00Z  ...
  waiting: after_merge for pr-7, laptop disconnected since 2026-12-19T10:00:00Z
```

A command you run for such a member is refused at once: `refused: host
laptop is not connected`.

### What sandboxed members can reach

A lead's or worker's sandbox hides this machine's token, on a joined
machine and on one that hosts its herds on an authority, so a member can't
act as the machine ([D452](decisions/D452.md), [D499](decisions/D499.md)):

- **`report`, `handoff` and the hooks** work without it: they write this
  machine's files, which `loopherd host` sends.
- **A lead's member verbs, `feed`, `tell` and `herd get`** run in its broker,
  outside the sandbox, and its `watch` runs outside too. `herd get` there
  reads its own herd's keys alone.
- **`reports`, `herds`, `status` and `stats`** on a joined machine show the
  herds as this machine last synced them, with a line on stderr saying when.
  `reports` there leaves what it shows unread. `loopherd host` syncs each
  second while it runs.
- **Anything else that asks the authority**, such as `pause` or a worker's
  `herd get`, fails and says the sandbox is why.

A sandboxed member can't forge what `loopherd host` sends either: its commands
and file tools can't write `$STATE/authority/` ([D500](decisions/D500.md)). A
lead started by an older loopherd is held to that once you quit its Claude and
run `loopherd revive --name <name>`.

An unsandboxed member can still read the token. That includes every member
on native Windows, and a worker whose herd doesn't set
`[worker] sandbox = "require"`.

### Joining a herd as another person

A member on another person's machine pushes, opens PRs and comments on the
tracker as that person, with their machine's credentials
([D350](decisions/D350.md)). Before adding members there, that person:

1. **Logs gh in** as the account the members act as: `gh auth login`.
2. **Names that account** for the herd, unless it is the herd's recorded one,
   and points the herd at their clone:

   ```toml
   [gh_accounts]
   <herd> = "<login>"

   [repos]
   <herd> = "~/src/<repo>"
   ```

3. **Gets push access** to the herd's GitHub repo as a collaborator. Forks
   aren't supported: members push their branches to the herd's repo itself.
4. **Sets up the herd's tracker credentials** on their machine, as their
   own, so claims and comments show as them; loopherd never copies them
   between hosts, and the herd's host keeps its own. Where they go is the
   tracker's: a token file in loopherd's config dir, an env var, or the
   tracker CLI's own login. The herd's repo says which in its tracker doc,
   such as `docs/agents/issue-tracker.md`. Without them, every claim and
   comment a member makes on this machine fails.

Their machine hosts members without being promoted: an operator's device
writes its own members' stores on the herd's host, and nothing else
([D369](decisions/D369.md) item 8). Adding, retiring, releasing or
restarting a member there from another machine is still an owner's.

Every gh account in a template's prompt is written `{gh_account}`, which
`add` fills with this machine's account. `loopherd herds` shows it as
`gh account: <login> (this host)`. `add` refuses, before the member starts:

- when gh holds no token for the account:
  `<login> isn't logged in to gh on <host>; run gh auth login, or set
  [gh_accounts] <herd> in config.toml`;
- when gh is missing or doesn't answer in time:
  `couldn't ask gh on <host> for <login>'s token: <why>`;
- a template whose prompt runs `gh auth token --user <X>` or assigns
  `--assignee <X>` for another login, in any form gh takes (`--assignee=<X>`,
  `-a <X>`, `-u <X>`, a comma list): `template <t>'s prompt names <X>;
  write {gh_account} so it pushes as <login> on <host>`. `@me` and
  placeholders such as `{requested_by}` are fine.

`doctor` on a joined machine checks each herd set up there (a `[repos]` or
`[gh_accounts]` entry, or a live member) whose prompts use `{gh_account}`.
`herd <herd> gh account` fails when gh lacks the account or can't be asked. It warns when
GitHub says the account can't push to the repo, or when it couldn't ask.

## 9. Steer from a phone

`serve` also serves a phone page at `https://<host>:<port>/phone`, on the
same addresses and certificate ([D332](decisions/D332.md)). It shows each
herd's members with their state and host, the latest reports, the queue's
template and slots, and whether the herd is paused, updating as they
change. From it you can tell a member, answer a member's question, feed a
herd, and pause or resume one. Each runs on the host as the joined
machine's commands do. It never shows a member's screen.

Each herd collapses from its heading, which still shows the herd's name,
member count, paused state, and whether a question is waiting. Each herd's
Mailbox, its report timeline, collapses on its own. Herds start open and
timelines collapsed; the page remembers which are open per herd in the
browser's storage, across updates and reloads.

1. On the host, run `loopherd authority pair` (with `--person <name>` for
   someone else's phone) and scan the QR with the phone's camera.
2. The browser warns that the certificate isn't trusted, since it is
   self-signed. Open its details and check the SHA-256 fingerprint matches
   the `--pin` in the `join` command `pair` printed, then go on.
3. Name the phone (letters, digits, `-`, `_` and `.`) and tap **Pair**.

The phone keeps its token in the browser's storage for that page. List it
with `loopherd authority devices` and remove it with `loopherd authority
revoke <name>`; the page stops getting data at once and asks to pair again.
The token works only for the phone page's own requests, so it can't read a
herd's full log. A phone paired before loopherd recorded this has no `phone`
mark in `devices` and keeps a full token; revoke it and pair it again.

### Message the shepherd

An owner's page opens with a section for each shepherd its herds name
([D409](decisions/D409.md)), yours first. When another person keeps herds,
their shepherd has its own section, such as `bob's shepherd`, and only it
gets what you send there. If the herd you picked, or a section's last one,
changes hands while you type, the page says so and doesn't send. Type a message, pick the herd it is about if
there is one, and tap **Send**. It isn't typed into the shepherd's
terminal: it waits in the herd's log until that shepherd's `loopherd watch`,
on the host or on a joined machine of the herd's keeper, claims it and prints
it once. That works with every herd paused too: the shepherd's watch says
`all drained` once, and run again it stays up for messages
([D519](decisions/D519.md)).

- **Waiting** shows how long ago you sent it. While it waits, **Withdraw**
  takes it back. After 5 minutes the page adds `no shepherd has picked this
  up`: the shepherd is busy, or no watch of its is running. It keeps waiting.
- **Read on `<host>`** names the machine whose shepherd took it, and
  **Replied** says it has answered at least once.
- Messages and replies show as one thread per section, across its herds,
  oldest first, the latest 50. New ones appear on their own, and what you're
  typing stays as it is. The herd itself keeps its newest 1,000 messages with
  their replies, fewer if they are very long ([D516](decisions/D516.md)), and
  takes no more while 50 wait to be read.
- **`<n> unread`** counts the replies this phone hasn't had on screen yet, and
  the browser tab's title shows it too. Each phone keeps its own count.
- To be told of a reply with the page closed, add `"shepherd_reply"` to
  `kinds` in the host's `[notify]` (`loopherd docs notifying`). It names the
  shepherd and the herd the message is about, never the reply's text.
- A message can start a herd's normal work. The shepherd leaves pairing and
  roles, guards and permission settings, secrets, and anything that discards
  work to you at the terminal.
- Only an owner's phone sends one; an operator's page has no such section.
  A phone paired before loopherd marked phones is told to pair again.
- The shepherd answers with `loopherd shepherd reply <herd>/<seq> "<text>"`,
  which its watch prints with your message, on the host or on a joined
  machine of the herd's keeper. A lead or a worker is refused. With no answer
  from the host in 60 seconds it says the reply may still be sent, and not to
  send it again.
- `loopherd tell` refuses a shepherd on every machine. A herd on a
  [remote authority](#host-on-a-remote-authority) gets no messages from
  `serve`'s phone page; on a cloud authority its owner sends them from its web
  page.

### Drafts and links

Text you type for a member or the shepherd stays in its box, across updates and reloads,
until the host's `serve` has taken it, so a failed send loses nothing. The
queue line shows the herd's template and slots, not the tasks waiting: those
are in the tracker, which `serve` doesn't read.

`pair` builds the link from the first `[authority] listen` address that
isn't loopback, naming
a `0.0.0.0` one by the address this machine's network traffic leaves from.
With only loopback addresses it prints no phone link.
When that isn't the one the phone reaches, such as on WSL2 without mirrored
networking, or when `serve` was started with `--listen` alone, give it:

```bash
loopherd authority pair --url https://192.168.1.20:7443
```

Pausing a single member and feeding a named card aren't on the page yet.

## Host on a remote authority

A host can publish herds to an authority it doesn't run, such as a cloud one
or another machine's `serve`, instead of serving them itself
([D279](decisions/D279.md), [D334](decisions/D334.md)). So a laptop can
host a herd of its own on the desktop's `serve`, beside the desktop's herds
([D399](decisions/D399.md)). Each herd is shared by itself, and the others
stay private ([D508](decisions/D508.md)). A shared herd, its members and
every command stay on the host; the authority only stores.

[Join](#5-join-join-on-the-other-machine) the authority with a code for an
owner, then keep the host loop running, as you would `serve`:

```sh
loopherd host
```

### Share a herd

```sh
loopherd herd share alpha
```

It prints what goes up, asks, and returns once all of it is published. The
herd's lead and members keep running throughout.

**How long it takes:** Loopherd Cloud takes 20 events a second of each herd,
and `herd share` sends it 19, so a herd of 1,000 events takes about a minute
and one of 4,000 about four. Each mailbox entry is one event, and so is each
member. Your own `serve` takes them as fast as they arrive. On a terminal one
line counts the events sent out of how many; elsewhere a line says so at the
start, and then one a minute at most. Once a herd's mailboxes together are past
4 MiB, its events go one by one, each after the answer to the last.

**Meanwhile** `loopherd host` goes on publishing the other shared herds and
answering requests sent to them. The herd being shared counts as connected from
its first event on, and its requests are answered too; its page fills as the
events land. What changes in it during the share goes up at the end.

- `--dry-run` prints the exact events, one JSON object a line, and sends
  nothing.
- `--yes` skips the question. Without a terminal it refuses unless given it.
- A lead or a worker can't run it.

**What goes up**, now and as it changes:

- the herd file and its prompt files, in full;
- each member's whole prompt, parameters, launch arguments, branch, session
  ID and full local paths;
- every mailbox entry;
- pause reasons, gate results, and when each handoff was written;
- whether the herd is out of work, with how many listed tasks `feed` refuses,
  and which members' work merged, with the numbers of later merged PRs
  ([D514](decisions/D514.md)).

**What never does:** handoff files, pane contents, transcripts,
`config.toml`, `sandbox/` and credentials.

**Who reads it:** everyone on the authority's account, from any device paired
with it. Nothing is scanned for secrets or masked, so read the `--dry-run`
first if a prompt or report may hold one. No command undoes a share yet.

**What stays here:** members retired before you shared it, with their
mailboxes, and gate runs that ended before then. That goes by each run of a
name: when a herd was shared, then private, then shared again, a run that
ended in between stays here, and one that was up already adds only that it
retired. `herd share` counts what stays. Other herds' members never go up,
nor what a name did in another herd.

It refuses, changing nothing and saying what to do, when:

- this machine isn't paired, or is paired as an operator's device;
- no `loopherd host` runs here, or the one running is from an older loopherd or
  was started before this machine joined that authority;
- another device publishes a herd of that name. Rename this one with
  `loopherd herd rename`;
- an event is over 65,536 bytes, unless the authority is a machine's own
  `serve`, which takes larger ones.

A machine may share herds and run members of herds it follows at once
([D526](decisions/D526.md)); only the shared ones' members go up from here as
the herd's own.

If it stops partway it says whether anything went up. If nothing did, the
herd is private again. If it couldn't be taken off the list below again, the
error says so beside what stopped the share: delete its line there, or
`loopherd host` sends the herd. Otherwise `loopherd host` goes on sending the
rest, 20 events each time it looks, and running the command again finishes it
sooner. It waits out a rate limit by itself ([D565](decisions/D565.md)).

**A report may show twice on another machine.** Events go up 20 at a time, and
when the authority refuses one of them but takes those behind it, the later
entries of that member's mailbox are sent again after it. Nothing is lost, the
herd looks the same as if nothing had been refused, and no request, message or
answer is acted on twice.

`config.toml` lists what this machine shares, each herd with when you shared
it:

```toml
authority = "https://cloud.example:443"

[shared]
alpha = "2026-12-27T10:00:00Z"
```

`true` in place of the time also sends what had ended before the share.
`loopherd host` reads the table again before each batch of up to 20 events it
sends and each request it runs, and publishes nothing while `config.toml`
can't be read. A herd you take off the list by hand stays on the authority as
it was last published: nothing updates or removes it, and requests sent to it
get no answer.

- **Feeding a shared herd** goes on while the authority or `loopherd host` is
  down, from your shell or its lead ([D510](decisions/D510.md)). No other
  machine grants names in it, so feed then checks each name in this
  machine's own records, skips one granted to another machine, and prints
  one line saying why:

  ```text
  warning: names were checked on this machine, as no `loopherd host` runs here; start it to publish them
  ```

  `loopherd host` publishes the names taken this way once it reaches the
  authority again. It is `loopherd release` that needs the authority, to free
  a name another machine was granted and never used. A private herd's feed
  needs neither and prints nothing.

  With the authority or `loopherd host` down, a shared herd's feed still
  stops, saying what to do, when this machine can't check names safely:
  - the `loopherd host` running here is from an older loopherd, which keeps no
    record of the names it grants. Restart it;
  - this machine has no full record of the names granted in the herd, as until
    `loopherd host` has first read the herd's log on the authority. Feed again
    once it has;
  - no `loopherd host` runs here, and the authority says another machine
    publishes the herd now.
- **`herd rename`** keeps the herd shared under its new name, and **`herd
  remove`** publishes the removal, then takes it off the list. Both need the
  authority, and change nothing without it. If either is interrupted, run it
  again to finish.
- **`init`** makes a private herd, and says so on a joined or serving machine.

### A host set up before herds were shared one by one

An older `join --host` wrote `[authority] url`, and `loopherd host` then
published each herd on the machine. After the update it rewrites that form and
prints what it wrote: `authority = "<url>"`, `follow = []`, and in `[shared]`
each herd here that this machine already publishes, as `true`. A herd it
never published becomes private, and is named with the command that shares it,
or, where another device publishes a herd of its name, with the one that
renames it. Your comments in the `[authority]` table stay.

Joining another authority instead, from that form, stops publishing those
herds: `join` names them, or the herds it couldn't ask the old authority about.

A herd it published whose herd file is gone here is removed on the authority
first, and named.

When it can't reach the authority, publish such a removal or write
`config.toml`, it leaves `config.toml` as it is and warns, again only when the
cause changes. While it runs it tries again every few seconds, so no restart is
needed, not even after you pair the machine again. If you rewrite `config.toml`
yourself meanwhile, it goes by the new form at once; a file that names no
authority counts only once it has held still for two seconds. Until then:

- It publishes, and runs requests for, only the herds here that the authority
  lists, this machine published last and nobody removed since. Any other is
  private, whenever you made it and whatever its name, and its feed reserves
  no names on the authority.
- A herd whose log the authority can't give, or whose log was compacted until it
  no longer says who published the herd, holds back the rewrite but no other
  herd: it is neither published anew nor made private, and the host names each
  and says why. One the log no longer names a publisher of stops being published
  too, and isn't removed, as another machine may have taken it over. If the log
  never says again, write the new form yourself, as above, with each herd to
  share as `<herd> = true` under `[shared]`. A herd that isn't defined here and
  whose log no longer says it is left there, and the host names it.
- While the authority can't say which herds those are, feed goes on only in a
  herd whose grants this machine has a full record of, as a shared herd's does
  ("Feeding a shared herd" above). Any other stops, a private one too.
- `herd remove` and `herd rename` refuse a herd published from here, and any
  herd while the authority can't say which those are. Run them after the
  conversion, which keeps the herd shared.
- If you delete a published herd's file by hand, the host publishes the removal
  at its next try. A file you put back under that name before that try counts as
  the same herd, edited, and stays published. Once the host has begun to
  publish the removal, it finishes it, even after a failure or a restart, and a
  file you make under that name is a new herd and private: its feed tells the
  authority nothing and doesn't wait for it. Of several herds whose files are
  gone, the removals begin together, before the first is sent. A try that fails
  on this machine before that, as when `grants.json` can't be read or written,
  begins none. One begun isn't finished if the herd's log was compacted since
  until it no longer says who published the herd, as another machine may have
  taken it over.
  The host keeps the removals it began in `removing.json` in the state dir's
  `authority` folder, until `config.toml` has the new form.
- **An unreadable removing.json** stops the host from publishing and every feed,
  and the warning names the file. If no herd here was made under the name of one
  whose file you deleted, delete `removing.json`: the host begins those removals
  again. Otherwise it would take the new herd for the old one and publish it, so
  write the new form yourself, as above, without that herd under `[shared]`; the
  old one then stays on the authority.
- `herd share` refuses.

### What the host does

`loopherd host` publishes the shared herds' state and members' pane states,
and runs the `tell`, `feed`, `pause`, `resume`, `herd_get` and `mark_read`
requests other machines send them, each once, answering under this machine's
device name. Once a minute it also runs the `source`, `backlog`, `merged` and
`done` commands of each shared herd that has no lead, to publish when the herd
is out of work or a member's work merged. It keeps its place in the state dir, so a restart neither skips
nor repeats a request. One runs per state dir: a second refuses, naming the
first.
Stop it with Ctrl+C or SIGTERM: it finishes the request it is running,
starts no other, and exits. Only a crash during a run may repeat it.
Other machines `join` the same authority as in step 5.

- On the other machines `status` shows this host's members `on <device>`,
  and `tell`, `pause` and `resume` run here.
- When the authority is another machine's `serve`, the herd's members run
  only on this host, so `add`, `lead` and `feed` on the other machines
  refuse and exit 2 ([D413](decisions/D413.md)):

  ```text
  alpha is hosted on laptop; its members run there
  ```

  On a cloud authority they don't refuse: a joined machine runs its own
  members of the herd and feeds it.

- While this host is disconnected from the `serve` it publishes to, its
  herds keep running here, and what other machines ask of them is refused
  at once with exit code 2, not run later
  ([D420](decisions/D420.md)):

  ```text
  refused: host laptop is not connected
  ```

  `status` on a joined machine shows each member `on laptop, unreachable
  since <T>`, and on the machine running `serve` it shows one line for each
  herd another device hosts there:

  ```text
  alpha: hosted on laptop, unreachable since 2026-12-21T10:00:00Z
  ```

  **Update every hosting laptop together with the desktop, the laptops
  first,** then restart each one's `loopherd host`. An older laptop sends a
  long mailbox to an updated desktop again every second
  ([D509](decisions/D509.md)). One from v0.4.0 publishes as before, but never
  says that its herd is out of work, that a member's work merged, or that the
  shepherd is working on a message, and can't read a herd whose state has
  passed 16 MiB. One from v0.3.0 or before never counts as connected,
  so until it is updated the updated `serve` refuses its herds' requests,
  though the laptop is on and its herds keep running:

  ```text
  refused: host laptop looks out of date: it publishes this herd but takes no requests; update loopherd there and restart its `loopherd host`
  ```

  `status` then shows `on laptop, which looks out of date; update loopherd
  there` for its members and its herds. Both say so once the
  old host publishes a change to the herd 30 seconds or more after its first
  since `serve` started, and until its updated `loopherd host` connects, even
  while the laptop is off. Before that `serve` can't tell it from a laptop
  that is off, and they say `is not connected` and `unreachable since <T>`.

- The host reads the authority's people from it
  ([D496](decisions/D496.md)): `keeper`, `{requested_by}`, `started_by` and
  `doctor`'s warning of a shared authority all use that list, and
  `loopherd authority people` prints it, each person's ID first. The host's
  own commands act as the person its device belongs to. While the authority
  can't be reached, the last list read is used. With none, or an authority
  too old to give one, the host knows only its own people.
- Name a keeper on a cloud authority by ID, not name. A name there is the
  person's GitHub login, which they can change, and a herd whose `keeper` no
  longer names anyone goes back to the host's own shepherd:

  ```bash
  loopherd authority people
  loopherd herd set cards keeper '"p-81d0e6b4a2c97f13"'
  ```

- On a cloud authority an owner messages the herd's shepherd from the herd's
  web page, once the cloud offers that ([D501](decisions/D501.md)). It works as
  [on the phone page](#message-the-shepherd): a `loopherd watch` of the
  keeper's shepherd, on this host or a joined machine, claims the message once
  and prints it, `loopherd shepherd reply` answers it, and this host's
  `[notify]` sends `shepherd_reply`. While the shepherd works on a message it
  read on this host, the host says so in the herd's log, and says once that it
  stopped without a reply; everyone in the account can read that
  ([D515](decisions/D515.md)). The cloud writes each message itself, so no
  machine's token can forge one. Keep `loopherd host` running, as it grants the
  claims. While it has no list of the authority's people it refuses them,
  saying why, and the messages wait.
- A request runs in the role the authority stamped on it, whatever the
  list says. An attended member takes a `tell` only from an owner. The
  authority also checks each sender's role against the verb.
- Pair the host as an owner's device: an operator's device can't publish a
  herd's state or answer requests, so it never counts as connected, and the
  authority refuses each such write.
- The host must stay up, as with `serve` ([Keep the host up](#keep-the-host-up)).

## Keep the host up

Joined machines reach the herd only through the host's `serve`. When the
host sleeps, shuts down, loses its network, or `serve` stops, every
connection to it drops. Then `join`, and `reports` on a machine with no herds
of its own, fail with the authority unreachable and the reason, such as
`Connection refused` (nothing listens at that port) or `Connection timed out`.
On a machine that has herds of its own and follows others, `reports` says the
same, prints its own members' reports, marks them read, and exits 1. `herds`
and `status` say it too, then show the followed herds as this machine last
synced them, each marked `stale since <T>`, and exit 1:

```text
loopherd status: list the authority's herds: the authority is unreachable: Connection refused (os error 111)
```

On a machine with no herds of its own, a `watch` fails too: one already
waiting tries to reconnect a few times over about three seconds first. With
herds of its own a `watch` that names no herd
[goes on](#your-own-herds-stay-private), and so does one that names any of
them; `watch <followed herd>` fails as above. `doctor`'s `authority` check
fails with the same reason. Nothing is lost: once the host is back, each
command picks up from where this machine last read, so a `watch` started again
wakes on what happened meanwhile. The herd's members on the host keep their
state; they pause only if the host itself sleeps.

The host's own `feed`, yours or its lead's, keeps starting workers while
its `serve` is stopped ([D410](decisions/D410.md)). It checks each name in
the log `serve` keeps in the state dir, skips one another machine holds
there, and prints one line:

```text
warning: the authority is down, so names were checked in this machine's own log; start `loopherd authority serve`
```

With `serve` running or not, a name another machine reserved but never
recorded a member for stays held ([D417](decisions/D417.md)). After 30
minutes feed's skip line says how to free it: check it isn't running there,
then run `loopherd release <member>`. If `release` says the reservation's
date is still to come, a machine's clock is wrong: check them first
([D483](decisions/D483.md)).

A private herd's feed checks nothing there, as no other machine starts its
members. For a shared one, feed logs each name it takes, so a `serve` started meanwhile grants that name
to no other machine. A `serve` that runs but doesn't answer still stops the
feed, and so does an authority that a joined machine can't reach, for a herd
it follows. A herd it shares goes on (see "Feeding a shared herd" above). `doctor` on the host warns while `[authority] listen` is
set and `serve` isn't running.

- Turn off sleep on the host while you use it from elsewhere, or at least
  sleep on idle.
- On WSL2, `wsl --shutdown`, a Windows restart or update, or closing the
  last WSL terminal can stop `serve` with the rest of Linux. Start it again
  afterwards.
- A restarted `serve` keeps the same certificate and paired devices, so
  nothing needs pairing again.

### Restart `serve` when it dies

If the part of `serve` that runs requests and publishes the herds hits a bug
and panics, `serve` exits non-zero rather than go on taking requests nothing
would run ([D423](decisions/D423.md)). Its last line names the cause:

```text
loopherd authority: run requests and publish the herds: the host loop panicked: <what went wrong>
```

`loopherd host` has two jobs: publishing this machine's shared herds, and
hosting its members of followed ones. If one fails or panics, it warns, begins
that job again after five seconds, and goes on with the other
([D526](decisions/D526.md)). On the old `[authority] url` form it exits as
`serve` does. Neither starts itself again once it has exited, so on a host you
rely on, run it under a supervisor (systemd, or your system's service
manager) that restarts it when it exits. With systemd, as
`~/.config/systemd/user/loopherd-serve.service`:

```ini
[Unit]
Description=loopherd authority serve

[Service]
# A login shell, so serve finds herdr, gh and your queue sources on PATH.
ExecStart=/bin/bash -lc 'exec loopherd authority serve'
Restart=on-failure
RestartSec=5

[Install]
WantedBy=default.target
```

```sh
systemctl --user enable --now loopherd-serve
journalctl --user -u loopherd-serve
```

The second command shows why it last exited. A user service stops when you
log out, unless you run `loginctl enable-linger`. A crash that comes back at
every start needs a fix, not another restart: report the line.

## Hosting from WSL2

Under WSL2's default networking (NAT), Linux runs behind its own virtual
network adapter, so a port `serve` opens inside WSL isn't reachable from
other machines on the LAN
([Microsoft: Accessing a WSL 2 distribution from your local area network](https://learn.microsoft.com/en-us/windows/wsl/networking#accessing-a-wsl-2-distribution-from-your-local-area-network-lan)).
**Mirrored** networking fixes that: Linux shares Windows' network
interfaces, so `serve` listens on Windows' LAN addresses. It needs Windows
11 22H2 or later.

### Turn on mirrored networking

1. In Windows, create or edit `.wslconfig` in your user folder
   (`%UserProfile%\.wslconfig`, such as `C:\Users\you\.wslconfig`; it is a
   Windows file, not one inside Linux) and add:

   ```ini
   [wsl2]
   networkingMode=mirrored
   ```

2. Restart WSL so it takes effect: in PowerShell, run `wsl --shutdown`,
   wait a few seconds, then open your Linux terminal again.

([Microsoft: WSL config](https://learn.microsoft.com/en-us/windows/wsl/wsl-config#main-wsl-settings),
[Mirrored mode networking](https://learn.microsoft.com/en-us/windows/wsl/networking#mirrored-mode-networking).)

Inside WSL, `ip -4 addr` now lists the same addresses as `ipconfig` in
Windows. The LAN one, often `192.168.x.x`, is the address other machines
join.

### Let the LAN in through the Hyper-V firewall

In mirrored mode, traffic from the LAN into WSL passes the **Hyper-V
firewall**, a separate firewall in front of WSL with its own rules, apart
from the Windows Defender Firewall rules you may know. Open PowerShell
**as administrator** and allow the port `serve` listens on:

```powershell
New-NetFirewallHyperVRule -Name "loopherd-authority" -DisplayName "loopherd authority" -Direction Inbound -VMCreatorId '{40E0AC32-46A5-438A-A0B2-2B479E8F2E90}' -Protocol TCP -LocalPorts 7443
```

`{40E0AC32-46A5-438A-A0B2-2B479E8F2E90}` is WSL's ID among the Hyper-V
firewall's virtual machines; `Get-NetFirewallHyperVVMCreator` lists it as
`WSL`. Use your own port if it isn't `7443`. To see the rule, run
`Get-NetFirewallHyperVRule -VMCreatorId '{40E0AC32-46A5-438A-A0B2-2B479E8F2E90}'`;
to remove it, `Remove-NetFirewallHyperVRule -Name "loopherd-authority"`.

Microsoft also shows
`Set-NetFirewallHyperVVMSetting -Name '{40E0AC32-46A5-438A-A0B2-2B479E8F2E90}' -DefaultInboundAction Allow`,
which lets every port in. Prefer the one-port rule above.

([Microsoft: Mirrored mode networking](https://learn.microsoft.com/en-us/windows/wsl/networking#mirrored-mode-networking),
[Configure Hyper-V firewall](https://learn.microsoft.com/en-us/windows/security/operating-system-security/network-security/windows-firewall/hyper-v-firewall).)

### Check it from the joining machine

With `serve` running in WSL, run `pair` there with
`--url https://<Windows LAN address>:<port>`, then run the `join` command
it prints from the other machine:

```bash
loopherd authority join https://192.168.1.20:7443 --pin fd730dea…f631bd
```

- **It says the certificate matches `--pin`:** the LAN reaches `serve`.
  Go on with the code, or press Ctrl-C at the prompt to stop there; a code
  is spent only by a pairing that succeeds.
- **`Connection refused` at once:** the host answered, but nothing listens
  on that port. Check `serve` is running, the port matches, and its
  `listen` address isn't `127.0.0.1`, which only the host itself can reach.
- **It waits about five seconds for each address the host name has, then
  `connection timed out`:** a firewall is dropping the traffic, or the
  address is wrong. Check the Hyper-V rule above, that mirrored mode is on
  (`ip -4 addr` in WSL shows the LAN address), and that both machines are on
  the same network.
- **It waits about 30 seconds, then `it accepted the connection but never
  answered` or `it didn't finish the TLS handshake within 30s`, or, after the
  pairing code, `it didn't answer within 30s`:**
  something listens at that address, but `serve` is stuck or overloaded, or
  another program holds the port. Check `serve` on the host and restart it if
  it's stuck.

## Out of scope here

- A cloud authority, reachable from anywhere, comes later.
- Running `serve` natively on Windows, outside WSL, isn't covered here.
