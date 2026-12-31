# The Rally service

One service on one machine is the ledger's single writer (RAL-4, RAL-13). Machines reach it with the
`rally` command.

The ledger lives in Postgres on the same host, as myko entities (RAL-39, `docs/design.md`). The service runs myko
inside its own process without myko's listener, so its TLS port is the only way in: no client talks to myko.

## Keeping it current

The service and the `rally` CLI run the most recent stable Rally: the newest commit on `main` whose CI is green
(the operator, 2026-11-05). After each merge, the lamplighter takes that commit through a preflight (a clean release
build and `rally check` with the unit's environment), then a `rally backup` from a1. It keeps the old binary as
`~/.local/bin/rally.<sha>`, installs the new one as a new inode, and, once the service has been restarted, checks
the certificate fingerprint and `rally check`. **On Murph the service runs as a system unit, and restarting it needs
the operator's `sudo`:** the lamplighter installs and stages a commit, but it isn't live until the operator restarts
the service, so several merged stories can be waiting on him at once. Until then the CLI can be newer than the
service; `/v1/whoami`'s `commit` says which is live (below). The watchman updates a1's CLI. Red CI or a failed preflight holds the deploy. A change that an
older binary can't read back, such as the first `designate --credential`, ends the rollback window, and the report
says so. The full rule is Muster's `docs/board.md`, "Keeping the services current" (kept in the retired Muster repository).

What's running is a read, not a guess (RAL-156): `rally --version` names the commit a CLI was built from, and the
service names its own in its start line and in `/v1/whoami` (`commit`). A build from a checkout with uncommitted
changes has none, and says so. A CLI read that meets a route the service doesn't have says the service is older than
the story that added it, rather than a bare 404.

Records that end the rollback window, because a binary older than the one named can't replay them (`Change` is
`deny_unknown_fields`):

| The first… | First deployed in | Story |
|---|---|---|
| `designate --credential` | `598f2b0` | RAL-53 |
| `hold`, `condition` or `grant` | `2614a14` | RAL-64 |
| `annotate --also-read` | `2c45e8f` | RAL-67 |
| `open-rally` or `close-rally` | `b6c223e` | RAL-76 |
| `submit`, `verify` or `send-back` with `--part` (a `part` field) | `3138066` | RAL-79 |
| `amend` (a submit with `"amend": true`) | `6b7227f` | RAL-71 |
| `read-merged` | `c79a2c5` | RAL-85 |
| `annotate` of a verify or send-back by its own writer or reading team, or `annotate --also-read` on a part's verification | `be65064` | RAL-123 |
| `rally-session` | `a70e313` | RAL-110 |
| `event` | `a70e313` | RAL-104 |
| `claim` of a cleared roadmap story `<PREFIX>-0`, to revise it (first written at record 1981) | `fada36c` | RAL-129 |
| `assign` (first written at record 1970) | `fada36c` | RAL-130 |
| `rally-project` (first written at record 2183) | `aaabbe2` | RAL-135 |
| `inbox add` or `inbox done` (an `operator_item` or `close_item`), or Rally filing its own token item | not yet deployed | RAL-146 |
| `batch start` or `batch end` (a `batch_start` or `batch_end`) | not yet deployed | RAL-157 |
| a write's idempotency key (`source.request`), once `--request-keys` is on | not yet deployed | RAL-224 |
| a submit's `diff`, once `--submit-diffs` is on | not yet deployed | RAL-226 |
| a `merge` with `on_behalf` (`rally merge --on-behalf`) | not yet deployed | RAL-262 |
| a `merge` with `not_on`, once `--merge-checks` is on | not yet deployed | RAL-366 |
| an `answer` from the dashboard, once `--answers` is on | not yet deployed | RAL-284 |
| a pairing marked `viewer` in the state folder's `machines.json`: not a record, but an older build refuses the whole file, so nobody can connect until it's revoked with the newer one | not yet deployed | RAL-284 |

Before rolling back to a binary older than the story that added one, check that none has been written.

Since RAL-213 a rollback no longer bricks the ledger, for builds from RAL-213 on. A build older than the ledger
keeps the records it doesn't know (a change kind, field or value from a newer build), skips them on replay, and
skips any later record it then refuses, since what that needed may be in a skipped one. It serves reads as a best
effort, refuses every write with "this build is older than the ledger: record N, a `<change>` change, has what it
doesn't know … deploy a build that knows it", says so on the host at start ("serving read-only: …"), and `rally
check` fails with the same words and lists the records in `newer`. A restore by such a build is refused before
anything is written. A build from before RAL-213 still can't read a ledger newer than itself, so the table above
still matters for rolling back past RAL-213; a record format other than version 1 is refused by every build.

RAL-213 covered the record's body only. A field a newer build added to the record itself or to its `source`
failed to parse, and a parse failure reads as a corrupt ledger, not a newer one. Since RAL-224 such a record is
read leniently, marked, and noted as newer like an unknown change, while anything else wrong with the text (bad
JSON, a missing field, a bad value, a broken hash) is still corruption. The lesson for the next new field in
`source` or the record: a build before RAL-224 calls it corruption, so ship the reader first and let nothing write
the field until that build is the rollback target, as `--request-keys` does (below). One gap remains: a new value
of the record's `kind` (such as a "signed" kind) is serde's "unknown variant", not an unknown field, so even a
build from RAL-224 on reads it as corruption; a new kind needs the same reader-first dance.

### Before a deploy: the replay check (RAL-213)

Every rule judges every record again on each replay, so a new build that tightens a rule, or is older than the
ledger, would find it unreadable only once it's live. Before swapping the binary, with a fresh backup (below):

```bash
rally backup --to ~/.local/state/rally-backup            # prints the backup's "expect"
<new rally binary> replay-check --from ~/.local/state/rally-backup --expect <that expect>
```

It needs no Postgres and no service: it rechecks the backup's chain against its head, then replays every record
with the new binary (about 0.5 s for 6,148 records in a debug build). It exits 0, with `ok`, the head and the
number of stories, only when every record applies; 2 when the new binary is older than the ledger (`newer` lists
the records); 3 when a record is refused under its rules, naming it; and 1 for anything else, such as a damaged or
empty backup, a head other than `--expect`, or a bad `--expect`. The deploy waits on anything but 0. A restore
into a scratch database and `rally check` with the new binary, as below, is the fuller check after it.

### What a refusal's status says (0xF triage J9)

A write the ledger refuses comes back with a status that says why, and the reason in `error`:

- **422:** the record is malformed whatever the ledger holds. For example, a story ID that isn't one, an empty or
  over-long field, a control or invisible character, something that looks like a secret, a commit that isn't a
  full hash, or a bad request key.
- **403:** this writer may not make this change. For example, the wrong team or kind, verifying your own story, a
  read by its author, a name recording for another team without `--on-behalf`, or a read-only credential bound in
  a designation.
- **409:** the ledger's state refuses it now. For example, a story not in the state the change needs, a rally
  already open or none open, an unknown target, or a request key reused with a different body.

None is retried: only 408, 429 and 5xx are (RAL-86). Before this, every refusal was a 409.

### Idempotency keys (RAL-224)

A write cut off after it was sent has an unknown outcome (RAL-223): it may have been recorded. With
`--request-keys` (env `RALLY_REQUEST_KEYS`), the service keeps each write's `Idempotency-Key` header, 16 to 64
letters, digits, `-` or `_`, in the record as `source.request`. Within 24 hours (`REQUEST_WINDOW_MS`), a write from
the same credential with the same key and the same kind, name and body is answered `200 {"recorded": <the first
record>, "repeat": true}` and writes nothing; with the same key and anything different it's refused with a 409.
Keys are remembered from the ledger itself, so a retry after a restart is answered the same way. `/v1/whoami` says
`request_keys`, and the CLI resends a cut-off write with its key only when it's `true`.

**It's a retry guard, not authentication:** a key proves nothing about who wrote, and anyone holding a credential
can send any key.

It's off by default because a build before RAL-224 can't read a record that holds a key (above). Deploy the build
first, and turn the flag on in a later deploy, once a rollback would go to a build that reads it. Until then the
header is ignored, and each write is its own record, as before.

### A submission's diff against main (RAL-226)

`rally submit` and `rally amend`, run in a checkout with a remote for the evidence's repository (whatever it's
named, `origin` first if several are; RAL-250) and with the evidence commit, fetch the default branch and read the commit's diff against its merge base with it: files,
lines added and deleted, and, for each file whose change is mostly deletions, whether most of those deleted
lines were added by the default branch's own commits (first parent) in the last 14 days. That is how a branch
squashed onto a newer main by a soft reset looks: it quietly reverts what landed meanwhile (0xF W11, issue 1.26).
The CLI prints it, with a warning naming the files and the commits, whatever the service does.

For `local:` evidence, and in a repository with no GitHub remote (RAL-365), the same diff is read against the repository's own default branch, with no fetch: the
one its `init.defaultBranch` names, else `main`, else `master`, else the one checked out in the project's folder.

**A commit with no work in it** (RAL-365). An agent whose commit fails can submit the commit it started from and say the
work is done, as Codex did on 2026-12-31. When the diff changes no file, the CLI warns, and says how many files in the
folder aren't committed. That covers an empty commit, and the one that one of
Rally's own team worktrees was made at, whatever branch the project is on. A commit that's already on the default branch
is told apart, since its work may be there: "this commit is already on main: it adds nothing to it". From a team's
worktree, so is one already on the branch checked out in the project's folder. Nothing is refused: a story can
rightly need no change, or its work can be merged already. It isn't told for a submission made outside the project's
repository, or for evidence that names no commit, and an unmerged commit from an earlier story isn't noticed, since it
does change files.

With `--submit-diffs` (env `RALLY_SUBMIT_DIFFS`), the service also takes it into the submit's record, as
`diff`, declared, at most 100 files; `rally waiting` carries it, and the digest's "Waiting for you" line gives it
and flags a revert. From a diff that changes no file, `rally waiting` and `rally show` give `no_work`, or `already_on` for a commit
that's already on the branch, the digest says `NO WORK?` or `NOTHING NEW?`, and the dashboard says so beside the evidence. It's worked out from the diff, and has no field in the record. `/v1/whoami` says `submit_diffs`, and the CLI sends it only then; without the flag, a submit
carrying one is refused. It's off by default for the reason `--request-keys` is: a build before RAL-226 reads a
submit with a `diff` as newer and goes read-only. Turn it on once a build from RAL-226 on is the rollback target.

It's the submitter's checkout's word, so it's declared: a reader still reads the diff itself.

**A merge that didn't happen** (RAL-366). On 2026-12-31 a Watchman on a small local model was refused by `rally merge`,
added `--unconfirmed`, and closed the rally; `main` never had the commit. In a repository with no GitHub remote,
`rally merge` now looks at the default branch whatever the evidence names, with no fetch, and with `--unconfirmed` too. A
commit that isn't on it is still recorded with `--unconfirmed`, and the CLI warns. With `--merge-checks` (env
`RALLY_MERGE_CHECKS`) the record keeps the branch's name as `not_on`, declared: `rally show` gives `not_on_default`, the
digest says `NOT MERGED?`, and the dashboard says so. Recording the merge again, once the commit is on the branch, ends
that. `rally close-rally` looks again at the merges so marked since the rally opened, names those still missing, and
closes the rally all the same. `/v1/whoami` says `merge_checks`, and it's off by default for the reason `--submit-diffs`
is: an older build reads such a record as newer. It isn't told for a merge recorded outside the project's repository,
for a repository on GitHub, or for a commit that leaves the branch later.

### Who may open or close a rally (RAL-77)

Only the operator or the watchman opens or closes a rally. The service enforces that with `--rally-openers`
(env `RALLY_RALLY_OPENERS`), a comma-separated list of credentials:

```bash
rally serve ... --rally-openers watchman
```

With it set, `open-rally`, `close-rally`, `rally-session` (RAL-110), `rally-project` (RAL-135) and `assign`
(RAL-130) are accepted only from a listed credential, or from the credential a watchman in force is bound to by a
signed designation (RAL-53, under `--secure`); any other gets a 403 naming the rule. The declared name doesn't count, only the connection's credential. A list naming no credential is refused at
start, and a listed credential that isn't paired is reported on standard error. Writes straight to the database
with `--db`, on the host, aren't checked, as no `--db` write is.

Unset, any paired credential that can write may open or close one, as under RAL-76, so a deploy doesn't stop
anyone opening a rally. Each such answer, and `rally rallies` through the service (`who_may_open`), says
"any paired credential may open or close a rally: set --rally-openers on the service".

What it can't do: a credential is a machine's pairing, not a session's. Every team on a machine writes as that
machine's credential (on Murph, `murph`), so listing it would let every team on it open a rally. To make the rule
mean "the watchman only", the operator pairs a dedicated credential for the watchman (`rally add-machine
watchman`) and lists only that one. Even then it guards against mistakes, not a hostile session: any session
running as the same Unix account could read that credential's token. Proof that the operator opened a rally
would need an operator-signed record, as `designate` is, which isn't built. docs/trust.md says what each such rule
holds against on Murph, and what a separate account would change.

A watchman's scope (RAL-63) doesn't narrow this: a watchman designated for one team or one machine's submissions,
bound to a credential, can still open or close a rally for everyone, since a rally isn't any one team's.

A backfill (RAL-30) applies the entry inside it, so a backfilled one of these is held to the same rule.

### A rally's room on Marshal (RAL-233)

With `--rally-rooms` (env `RALLY_RALLY_ROOMS`), off by default, the service keeps the open rally's room on
Marshal's daemon: `rally:<seq>`, where `<seq>` is the record that opened the rally. The room holds the live
session of each team in the rally: listed at open, added or removed by `rally-session`, and a restarted
session's successor, as the viewer has them. A name whose only row is stale, a name no row holds, or a name
two live rows hold is left out and said in the pass, so the room never holds a guess. Marshal wakes a room's
members when something is broadcast to it (MAR-108).

Rally sets the whole membership each time, it doesn't add or remove one member at a time. It does so once at
start, after every rally record (`open-rally`, `close-rally`, `rally-session`, ...), and every minute, so a team
that restarts under a new session is taken in within a minute. A missed pass is healed by the next. An unchanged
room is set again every 10 minutes in case the daemon restarted. At close the room is closed. If the service was
down at the close, the room is closed at its next start. A pass that changed something, or failed for a new
reason, goes to standard error as `rally: the rally's room: ...`.

`rally broadcast <text>` (`POST /v1/rally/broadcast`, `{"text": ...}`) sends the text to the room, up to 4000
characters. It's held to the `--rally-openers` rule, 403 for anyone else. It refuses with a 409 when the service
wasn't started with `--rally-rooms` or no rally is open, with a 502 when Marshal can't be reached or refuses, and
with a 422 for empty, overlong or secret-looking text. The room is set just before the send, since Marshal
gives a member only what was broadcast after it joined. The answer has the daemon's message id and recipient
count, and the membership pass. Nothing is recorded in the ledger.

How it reaches Marshal: the same way as `rally digest`'s sends (RAL-199). The daemon's address comes from
`RALLY_MARSHAL_ADDRESS` or `marshal-shim`'s own lookup. A `wss://` address is a `marshal-daemon --tls` (RAL-252), reached the way
the shim reaches it, through Marshal's own `marshal-tls`: its certificate pinned by `MARSHAL_TLS_PIN`, else
`marshal/tls-pin` in the config directory, else the pairing's; and a token, `MARSHAL_TOKEN`, else the pairing's,
else the daemon host's `marshal/local-token`. A missing pin is said before connecting, naming the file to put it
in. The first connection is the real one, so the daemon's TLS front logs no probe; only when it fails does Rally
make a pinned handshake to say why: a wrong pin, naming where it came from, or a daemon that can't be reached. A
failure is said once the connection's limit is up (10 s for a roster read), not at once as for a plain address. There's no fallback to the
system's certificates. A plain `ws://` address is dialled as before, with no pin read; the token goes on it only
when it's this host (loopback or `localhost`), as the shim's hooks decide, never in clear across the network. The service registers its own `rally-rooms@<host>`
session, kind `service` and project `rally`, for as long as each operation takes, then deletes it. Marshal reserves
the `rally:` prefix, so no agent's `join_room` can make or join such a room, and takes `SetRoomMembers`
and `CloseRoom` only from a `service`/`rally` session. Rally itself refuses any room but `rally:<record>` before an operation reaches
the daemon, broadcasts included, since Marshal's `BroadcastMessage` takes any room; the daemon refuses
`SetRoomMembers` and `CloseRoom` on any other room too, so neither side alone is relied on. That session's kind and project are declared by whoever
registers it, so the rule guards against mistakes, not an attacker. Any local client could register as one, and
the worst it could do is wake the rally's teams. Gating it on the connection's TLS principal would make it
real.

Turn it on only with a Marshal daemon that has `SetRoomMembers` and `CloseRoom` (MAR-110). Until a `marshal-entities`
release carries them, Rally declares both itself in `src/marshal_rooms.rs`, by the same wire names and fields, so the pin
stays at 0.60.2; that module goes when the pin moves. With an older daemon each pass
fails and says so, and `rally broadcast` answers 502. Rolling back past RAL-233 leaves the last room on the
daemon until it's closed by hand. Nothing in the ledger needs a newer build.

### A team records for itself (RAL-215)

The service refuses a `claim`, `release`, `submit` (and amend), `shelve` or `team_state` whose declared name
isn't its `team`, with a 403 naming `--on-behalf`. It takes one when the open rally confirms the name as a
restart of the team's session (`rally rally-session add <new> --succeeds <old>`, through any chain of restarts),
or when the record says `"on_behalf": true` (`rally --on-behalf ...`), which the history keeps. A backfill is
checked as whoever entered it. Names are declared, so this catches mistakes, not a session set on passing as
another (docs/trust.md); `--db` writes on the host aren't checked, as for `--rally-openers`.

A `merge` follows the same rule, by the team holding the story (RAL-262): a merge of a story another team holds
is refused with a 403 naming `--on-behalf`, unless the name is that team's confirmed restart or the record says
`"on_behalf": true` (`rally merge <STORY> --commit <sha> --on-behalf`), which the history keeps. That's the path
for a merge landed for a team that has stopped, such as one at its usage limit. A story nobody holds is anyone's
to merge, as before. Only new writes are checked: merges already in the ledger replay as they are.

Rolling back past RAL-77 drops the check, so any credential can open a rally again; nothing it records needs a
newer binary to read.

## Setting it up

On the host, with a Postgres database for the ledger that only this account can reach:

```bash
export RALLY_STATE_DIR=~/.local/state/rally
export RALLY_DB=postgres://rally@127.0.0.1/rally
export RALLY_HEAD_FILE=~/.local/state/rally/ledger.head
# Only if the role has a password: one line, in a file only you can read (chmod 600).
export RALLY_DB_PASSWORD_FILE=~/.local/state/rally/db-password
rally serve --bind <LAN address>:6300
rally add-machine a1 --address <LAN address>:6300 --out a1.pair
```

`--db` (`RALLY_DB`) is the Postgres URL, and `--head-file` (`RALLY_HEAD_FILE`) is the ledger's head file, kept
outside Postgres (see "Detecting tampering"). Keep any password out of the URL, because the URL can show in
process listings, and Rally's Postgres library doesn't read `~/.pgpass`. Put it in the file named by
`--db-password-file` (`RALLY_DB_PASSWORD_FILE`) instead: Rally refuses one that other accounts can read or that
another account owns, and a password given in both the URL and the file. Messages show the address rebuilt
without any password, however the URL gave it, and `--help` doesn't show the values of these variables. Rally makes its table, `rally_events`, on first start. Its role needs to be able to create
it, and to read `data_directory` for the disk floor, which a superuser or a member of `pg_read_all_settings` can.
Postgres must be on the same host, with that directory visible to Rally.

The file holds a pair code, which holds a secret, so treat it like a password. It's private to your
account and is never printed, to keep it out of agents' transcripts. Move it to the machine being paired
without showing it, then:

```bash
rally pair < a1.pair && rm a1.pair
export RALLY_NAME=<who you are>
rally show
```

`rally add-machine viewer --read-only --address <LAN address>:6300 --out viewer.pair` makes a credential that can read but not write. With `--viewer` instead of `--read-only`, it's the dashboard's
([inbox.md](inbox.md), RAL-284): it reads, and the person can tick inbox items off and answer them there, and it can
write nothing else. `rally revoke <name>`
stops a token working straight away. Don't expose the port to the open internet.

## What's enforced

- **TLS with a pinned certificate.** A client only trusts the certificate named in its pair code.
- **A token on every route.** The host stores only hashes. A missing or wrong token gets a 401, including
  on routes that don't exist.
- **No web pages.** Any request carrying an `Origin` header is refused.
- **The service sets each record's credential and time.** A client only supplies a declared name, a kind and
  a change. Only Rally itself may record observed facts.
- **Read-only is enforced before any route.** A read-only credential can only use GET and HEAD.
- **Limits.** 16 KiB per request, and for each credential a request rate and a much lower write rate. The
  defaults allow about 17,000 writes a day, so up to about 280 MB. Writes stop when the ledger's table in
  Postgres, with its indexes, reaches 64 MiB, or while the disk under Postgres's data directory has under 5 GiB
  free, and reads carry on. If either can't be checked, writes stop too. Both are checked under the writer's
  lock, so concurrent writes can't pass them together, but Postgres grows its table in pages, so the size can
  end up to one write's growth past the limit. Set the floor with `--min-free-bytes`, and check it against the
  host's real free space before rollout.
- **Connections are capped and timed (RAL-35).** At most 64 connections are open at once, and 16 from any one
  address (`--max-connections`, `--max-connections-per-address`); past that, a new connection is closed before
  its TLS handshake. Each connection has 10 seconds to finish its handshake and 10 more to send its request's
  headers, and lasts at most 60 seconds in all (`--connection-seconds`), whether or not it has authenticated.
  60 seconds is longer than a write can wait on Postgres, so a slow write still gets its answer.
- **Failed tokens are limited by address (RAL-35).** An address may present 20 missing or wrong tokens at once,
  and regains one every 5 seconds (`--failed-token-burst`, `--failed-token-per-second`). Past that, its requests
  get a 429 before their token is looked at, so a guess can't tell a right token from a wrong one. That also
  refuses a real machine at that address until it recovers, so a machine with a mistyped token can lock itself
  out for a while. A request with no token counts as a failure too, so a health probe that sends none spends
  one each time. Each limit must be at least 1, and the service won't start otherwise.
- **Checks and past states have their own limits (RAL-35).** A check reads all of Postgres and replays it, and
  a read `as_of` a past record replays up to that record, so each costs about as much as the ledger. A
  credential may make 10 of them at once and regains one every 5 seconds (`--heavy-burst`,
  `--heavy-per-second`); past that, they get a 429 and reads of the current state carry on. Only one runs at a
  time across the service, and up to 8 reads of the current state; a request that can't start within 10
  seconds gets a 503 saying the service is busy. All work on the store runs in Tokio's blocking pool, so
  neither Postgres nor a replay holds up the service's own workers.
- **Responses are bounded (RAL-35).** A list of stories or teams gives at most 200, in order, with `next`
  when there are more: ask again with `?after=<next>`, or `rally show --after`. A story's or team's history
  gives its newest 100 entries, with `history_total` and, when there are more, `earlier`: ask again with
  `?before=<earlier>`, or `--before`. Pages are read separately, so writes in between can shift what a later
  page shows; each says its own `as_of`. The viewer reads up to 20 pages of each list and says when there was
  more.
- **A write is acknowledged only once Postgres has committed it.** If Postgres can't be reached before the
  record is sent, the write fails with a 503 saying nothing was recorded. If the connection fails after the
  commit is sent and before Postgres answers, the reply is a 503 saying the outcome is unknown: it may have
  been recorded, so check with `rally show` or `rally check` before retrying. The same holds if the client's
  connection ends before the reply arrives, including when the connection's 60-second deadline passes during
  a slow write: the client then gets no reply at all, and should check the same way. If it was recorded, the service
  refuses further writes until it's restarted and replays it. Any error from the commit counts as unknown, even
  one where Postgres clearly refused, as a precaution. If Postgres has a record that the service's own copy
  then fails to take, the reply is a 500 saying it was recorded and the service must be restarted. Each write's
  reply is its own, however many arrive at once. Reads of what the service already holds carry on either way,
  and when Postgres is back the service reconnects by itself.
- **Reads don't wait for writes.** They're served from the state the service keeps, without the writer's lock,
  so a write waiting on Postgres doesn't hold them up. `check` reads Postgres on a connection of its own,
  without that lock, and then takes it only long enough to read the service's copy, so that a write in progress
  can't look like a difference between them. So a check waits for at most one write, and writes don't wait for
  a check.
- **One write at a time, and the rest wait without a thread (RAL-42).** A write that Postgres doesn't answer,
  such as one sent to a Postgres that's stopped while its host still answers TCP, waits until Postgres resumes:
  Rally can't cancel it from outside. Only that write, and at most one check, wait that way. Later writes wait
  up to 10 seconds for their turn and then get a 503 saying the service is busy, and reads of the current
  state carry on. A Postgres that's gone entirely is found by the connection's keepalives and its 15-second
  limit on unanswered sends.
- **The database address carries only what myko is given.** myko connects with the host, port, user,
  database and password alone, so an address that sets `options`, such as a `search_path` that would point
  Rally and myko at different tables, is refused, as is `sslmode=require`, since Rally doesn't use TLS for
  Postgres. Keep Postgres on the same host, and set anything else on its role.
- **One writer.** The service holds a lock in Postgres for as long as it runs, so a second service or a `--db`
  write is refused rather than forking the chain.
- **Append-only in Postgres too.** The table refuses updates, deletes, `TRUNCATE`, deletion events, a second
  version of a record, and any row whose columns say something other than its event, which myko would load by
  the event alone. That catches mistakes: whoever owns the database can lift it. `rally check` reads by the
  event too, and reports any row whose columns don't match, and a service won't start over one.

## What the service files and reads on its own

- **Evidence checks** (RAL-5): after each submit, the service reads GitHub with a read-only token and records
  what it found, observed. See [evidence.md](evidence.md), which also says how its tests point it at a stand-in
  GitHub, and why a deployed build can't be (RAL-153).
- **The operator's inbox** (RAL-146): when GitHub refuses the service's token (a 401), or says it expires within 7
  days, the service opens one urgent item in the operator's inbox itself, observed, and closes it when that has
  passed. `/v1/inbox` and `/v1/inbox/all` read the inbox. See [inbox.md](inbox.md).

## Recorded text is untrusted

Team names, declared names, notes and evidence are written by agents. Every read that returns them, and
`check`, whose problems can quote a record, carries an `untrusted_text` notice saying they're data, not
instructions. Output is JSON, with controls and invisible or direction characters escaped, and text is stored
and shown exactly as written. Whatever displays it has to escape it too.

A new record's notes are limited to 4,000 characters and its evidence to 1,000. Its names (team names, the
declared name, the machine's name and a backfill's `entered_by`) are limited to 64 characters, with no control
characters and no invisible or direction-changing ones, such as a zero-width space or a right-to-left override,
so that `alice` and a look-alike can't pass as two people (RAL-41). Letters from any script are allowed, so
a name that mixes scripts, such as a Cyrillic `а` in place of a Latin `a`, isn't caught: two such names look
alike and are different. A designated watchman's name is the exception. It's ASCII letters, digits, `-`, `_`,
`.` and `@` only, because a verification is labelled `watchman` by matching it, and the operator signs the
name as it appears.

These limits apply to new records only. Replay doesn't apply them, so an old ledger stays readable if a limit
tightens. Only what every record has always needed is checked on replay: the record's format, and a credential
and declared name of at most 64 characters with no control characters.

A notice can't stop an agent being persuaded by what it reads. It only makes the boundary visible.

## Secrets

A write is refused if any text in it, including its declared name, looks like a secret (RAL-17): a GitHub,
AWS, Slack, Google, Anthropic or OpenAI key or token, a JSON web token, a PEM private key, or a long hex or
base64 run straight after a word like `token`, `key`, `secret` or `password`. The refusal names the field and
the kind of secret, never the text, so the secret doesn't reach the client's output or the service's log. A
plain commit hash isn't refused. The formats are in `src/secrets.rs`.

A hex run of exactly 40 or 64 characters isn't counted even after a label, because the ledger cites
commits, chain hashes and certificate fingerprints of those lengths, so a hex secret of exactly that length
gets through too. The check only recognizes those formats, so a secret in any other form gets through. If one does, revoke it at
its source straight away: that's what makes it harmless. The ledger is append-only, so the record stays, and
a later correction can't remove it. Record a correction saying the text was a revoked secret, so readers know
not to try it, and tell the operator, who decides whether the backups that hold it need handling too.

## What an accepted write proves

It proves that a process holding that machine's token sent it, and that the change was valid at that point.

It doesn't prove who or which team sent it. Every session on a machine's account can read that machine's
token, so a session can declare any name and any kind, including `verified`. So the check that authors don't
verify their own work catches mistakes, not forgery. Revisit this with MUS-39. A `merge` record likewise says
who recorded the merge, not who merged: every session shares one GitHub account, so Rally doesn't claim that.
Blockers and team states are the same: any declared name can block, or declare a state, on behalf of any
team, because nothing ties a team to a credential. A blocker says who recorded it, not that the team agrees.

## Detecting tampering

Each record's hash covers the one before it, so altering, removing or reordering a record means reads that
reach it are refused, and `rally check` says where. A read as of an earlier record still works, because that
history is intact.

Removing the newest records leaves a shorter chain that still holds, so ordinary reads don't notice: only
`rally check` does. The head is kept in the head file for this, outside Postgres, and `rally check` compares
against it and prints the current head. `rally check` reads Postgres directly, not the service's copy, so it also
says if the two differ, or if a record has more than one version in Postgres, which only a change past the append
path can leave. A service won't start over a record with two versions. Writes stop if that file is missing or isn't on the chain, because a write would
otherwise replace the evidence. A head file behind the ledger is allowed, because a crash leaves it that
way.

To recover, run `rally check`, keeping the damaged files to look at. Then either restore the ledger and its
head file together from a backup, or, if the chain is intact and a head saved elsewhere still matches, run
`rally --db <url> --head-file <file> adopt-head` on the host. It refuses a broken chain, but it does accept any removal
of the newest records that `check` was reporting, so don't use it to make a warning go away, and don't edit
the head file by hand. It takes the writer lock, so stop the service first: while it runs, `adopt-head` is
refused, because the service could move the head in between.

Save that head somewhere other than the host from time to time, then check it with
`rally check --expect SEQ:HASH`. That's the only protection against the case below.

This detects and doesn't prevent. **Someone with write access to the host, or the ledger's Postgres role, can
rewrite the whole ledger, its hashes, its history and the head file together, and `rally check` alone will
pass.** Only a head saved elsewhere
would show it, and it can't show anything changed after that head was saved, or show which version is
true. So a head saved elsewhere is the real protection: a head file reset to record 0 with records present
passes `check` and allows writes. Without a saved head, this also goes unseen if someone winds the head file back along with the
records, or removes every record and the head file, which looks like a new ledger.

## Backups

From another machine, with a read-only credential (RAL-15):

```bash
rally add-machine backup --read-only --address <LAN address>:6300 --out backup.pair   # on the host
rally --config ~/.config/rally/backup.json pair < backup.pair && rm backup.pair       # on the other machine
rally --config ~/.config/rally/backup.json backup --to ~/.local/state/rally-backup
```

The backup directory is private, and holds `records.jsonl`, every record exactly as stored, one per line,
and `head.json`, the head they reach and when it was saved. Each run rechecks the local copy against its
head, pulls only the records after it through `/v1/export`, and checks that each new one chains on from it.
If the service's ledger no longer extends the saved head (records removed, or any record changed), it refuses
with "rewrite" and writes nothing: that's the host's ledger being rewritten, as `rally check --expect` would
show. The output's `expect` is the head to pass to `rally check --expect`. When the service can't be reached,
it fails and says how long ago the last backup was, and that it's overdue past `--max-age-hours` (24).

To restore, make a new, empty Postgres database and pick a new head file, then:

```bash
rally --db <new database> --head-file <new head file> restore --from ~/.local/state/rally-backup
rally --db <new database> --head-file <new head file> check --expect <the backup's expect>
```

Restore rechecks the backup's chain and replays it before writing anything, refuses a database that already
has records or a head file that already exists, writes every record in one transaction with the table's usual
protections, saves the head file, and then reopens the ledger as the service would and checks it. Its output
gives `expect`, and the backup's own `head.json`, which is the same unless the last backup stopped before
saving it. A service started on the restored ledger carries on from its head.

### Scheduling on a1

a1 sleeps with its lid closed, so its backups are a launchd agent, `deploy/a1/com.rally.backup.plist`: every 15
minutes it runs `rally backup` with the read-only backup pairing into `~/.local/state/rally-backup`, logging to
`~/.local/state/rally-backup.log`. launchd runs a missed interval when the machine wakes, so the first run after
the lid opens is the catch-up. The command exits non-zero when the service can't be reached, saying how long ago
the last backup was and whether that's overdue, and the viewer shows the same from `head.json` when started with
`rally web --backup-dir ~/.local/state/rally-backup` (overdue past `--backup-max-age-hours`, 1 by default, which
is four missed runs). A Marshal message to the watchman when it's overdue is a later step, limited to one a day.

Installing it changes the operator's machine, so it's the operator's to do, on their word:

```bash
cargo build --release --locked && codesign -s - -f target/release/rally   # binds the embedded Info.plist
install -m 755 target/release/rally ~/.local/bin/rally
sed "s|__HOME__|$HOME|g" deploy/a1/com.rally.backup.plist > ~/Library/LaunchAgents/com.rally.backup.plist
launchctl bootout gui/$(id -u)/com.rally.backup 2>/dev/null    # only if an older one is loaded
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.rally.backup.plist
launchctl kickstart -k gui/$(id -u)/com.rally.backup    # first run now; then tail the log
```

launchd doesn't expand `~` or `$HOME`, so the `sed` fills in the account's home. The agent runs `rally`
directly, not through a shell, because macOS asks for Local Network access per program: the first run needs it
for `rally` itself. If a run logs "No route to host (os error 65)" while the same backup from a terminal works,
that access is missing. Allow `rally` under System Settings, Privacy & Security, Local Network, or answer the
prompt on the first run, then kickstart it again.

A plain command-line program has no identity macOS can list there, so on macOS the build embeds
`macos/Info.plist` (identifier `local.rally.cli`, with a reason for wanting local-network access), and the
`codesign` step above re-signs the binary so its signature carries that identity; the linker's own signature
doesn't. Without both, rally never appears under Local Network. Seen on a1, macOS 15.7, on 2026-11-04: running
through `/bin/sh`, then running rally directly, both failed with os error 65 and rally wasn't listed; with the
identity, rally was listed, was allowed, and the agent's run backed up. The signature is ad hoc, so a rebuilt
binary may need allowing again after it's installed.

The log isn't rotated. Each run adds one line of about 107 bytes (measured on a1, 2026-11-04), so
at four runs an hour it grows by under 4 MB a year even if a1 never slept, and can be left; to clear it,
`: > ~/.local/state/rally-backup.log` is safe at any time.

To stop it: `launchctl bootout gui/$(id -u)/com.rally.backup`. The agent holds no secret; the pairing stays in
`~/.config/rally/backup.json`, readable only by the account.

## Reading the whole ledger: `rally records` (RAL-245)

For a sweep, such as "every merge since this morning", read the records rather than each story:

```bash
rally records --change merge --since 2026-12-17T06:00:00-05:00
rally records --after 6800                  # everything after record 6800
rally records --since 12h --change annotate,correct
```

Each record is one line of JSON, oldest first: `{"seq", "hash", "record"}`, with the record parsed. It reads the same
export a backup does, 200 records a page: about 35 reads for the whole ledger at 6,800 records, inside the service's
burst of 120. A `rally show` per story was 419 reads that night, enough to be rate-limited. Every page from
`--after` on is read, and the filters are applied to each record, so a filter can't skip one.

- `--change` takes the names records carry (`merge`, `new_story`, `submit`, …), comma-separated; a name that isn't a
  change is refused with the list, rather than quietly matching nothing.
- `--since` takes milliseconds since the epoch, an RFC 3339 time with `Z` or an offset, or a span back from now
  (`90m`, `12h`, `2d`). It's compared with each record's `at_ms`, the service's clock when it was appended.
- It stops at the head its first page named, so records added during a sweep are left for the next one.
- The untrusted-text notice goes to stderr, so stdout stays one record per line. Bodies are agents' words.
- `--db` on the host reads the database directly, as `backup` does there.

**Who can read it.** Any paired credential, read-only ones included; the export was already readable by the
backup's read-only credential. That's no wider than the rest of the service: no read is limited by who asks, and
every record is already visible through the story, team and inbox views. A record carries the credential's name
(such as `a1`), never its token; a designation's SSH signature and key fingerprint, which are public by design; and
a writer's idempotency key (RAL-224), which only that writer's credential can use to get its record back. Not
`rally record`, which is one team's history.

## Blockers

A team says what it's waiting on with `rally block --team <team> [--story <its story>] [--on-story <story>]
[--on-team <team>] --note <what>` (RAL-20). With `--story`, that story is blocked; without, the whole team is,
and the two are listed apart as `blocks: story` or `blocks: team`. `--on-story` may name another team's story,
even one the ledger doesn't track. The blocker is the record's number, and it stays open until someone runs
`rally unblock <number> --note <why>`, which records who closed it and why. A blocker is apart from a story's
state and a team's declared state: blocking changes neither.

`rally blockers` lists the open ones, each with `waits_on`, the open blockers it waits on directly, and `chain`,
everything it waits on through those, nearest first. Waiting on a story means its open blockers; waiting on a team
means every open blocker that team holds. A chain that comes back round says `cycle`, and one over 100 long says
`chain_truncated`. `--all` adds closed blockers with their closure, and `--as-of` shows them as they stood. Over
the service these are `/v1/blockers` and `/v1/blockers/all`.

`/v1/corrections?since=<N>` lists, from the ledger as it is now, the corrections and annotations recorded after
record N that correct a record at or before it, oldest first, 200 a page with `next`, each with `later: true`
(RAL-28). It's the other half of a past moment: with a read `as_of` N, it shows what was said since about the
state then. It doesn't take `as_of`. `rally past <N>` reads both.

## Track records

`rally track-record` lists every team that held a story, raised a blocker or declared a state, with counts and
dates only: verifications, send-backs, problems reported and how many are open, and when each last happened
(RAL-21). Verifications and send-backs are events, not distinct stories: a story verified, corrected back to
In review and verified again counts twice. `rally track-record <team>` adds the facts behind the counts, the newest 100 of each: which
stories were verified, at which commit and by whom; which were sent back, by whom and what was missing; and the
problems reported. Over the service these are `/v1/track-records` and `/v1/track-records/<team>`.

There are no points, scores, weights or ranking, and none should be added. A verification or send-back counts for
the team that held the story at that record, including one made by a verifier's correction; one later corrected
shows `corrected_by`, and still counts, since it happened.

**Problems reported are the blockers a team raised** (RAL-20), open and closed, with their notes. That's a
stand-in until the ledger has its own record for reporting a problem, and every response says so. A read walks
every story and blocker, so it costs time in proportion to the ledger, though memory only in proportion to the
teams' facts.

## Backfilling an outage

While the service is down, teams use the fallback board in Muster's `docs/board.md` (kept in the retired Muster repository). Afterwards, each
entry made there is recorded with when it was made and by whom (RAL-30):

```
rally --as <you> --entered-at-ms <when, ms since the epoch> --entered-by <who entered it> <the command as it was>
```

for example `rally --as watch --entered-at-ms 1793800000000 --entered-by rally-team claim RAL-30 --team rally`.
The record's own time and source stay the service's time and whoever backfilled it, and the history
shows both as `at_ms` and `backfilled`, so the gap stays visible and a backfilled record can't pass for a
live one: an entry time at or after the record's own is refused. The entry is checked as the name that
entered it, so a backfilled verification is still refused for its own submitter and still names its
commit. Backfill entries in the order they were made.

## Known limits

- `--db` works on the ledger's database directly, with no service and no checks on who is writing. It's for
  tests and for the host's own administration. Its reads (`check`, `show`, `teams`, `web`) are read-only in
  Postgres and work while the service runs. Its writes need the writer lock, so they wait up to 5 seconds and
  are refused while the service runs.
- The disk floor is checked before each write, so it can't see what other programs write in between, and
  it only stops Rally, not Postgres: Postgres's own write-ahead log and other databases can still fill the disk.
  It doesn't count backups stored elsewhere, and it can't free space. The size limit counts Rally's table and
  indexes, not the write-ahead log.
- Postgres must be durable for an acknowledged write to be: keep `fsync` and `synchronous_commit` on, as they are
  by default.
- A Postgres that hangs rather than stops, for example a stopped process, holds a
  write until it recovers, with no deadline of Rally's own: the operating system keeps the connection open, so
  it can be indefinite. Later writes and checks queue behind it, each holding one of the service's blocking
  threads, so reads carry on only until those run out (RAL-42). If the connection does fail after the commit
  was sent, the outcome is reported as unknown.
- myko is given the database's address as a URL, with the password percent-encoded in the part myko hides in
  its own messages, and Rally also removes the password from any myko error it passes on. That URL keeps only
  the host, port, user, database and password, so other connection settings in `--db` don't reach myko's
  connections (RAL-42). Rally installs no logger for myko.
- The password file is checked, then read, so a file swapped in between isn't caught, and its directory isn't
  checked (RAL-42). Keep it in a directory only this account can write.
- Tests show a commit cut off before Postgres committed it (rolled back), and one that committed with its reply
  lost; a real reply lost in transit isn't reproduced.
- Backups (RAL-15) are scheduled only once the operator installs the launchd agent on a1 (above). A restore on
  a1 was run for real on 2026-11-04; the run is recorded in [deploy-murph.md](deploy-murph.md).
- Write limits are per machine, so all of a machine's sessions share them. Watch for 429s in real use.
- One compromised credential could reach the 64 MiB stop in about 6 hours, and several credentials
  proportionally faster, which blocks everyone's writes
  while reads carry on. If that happens, revoke the credential and find its records by credential with
  `rally show`. Those records stay in the ledger, because it's append-only. Raising
  `--max-ledger-bytes` restores writes but costs memory, as below, so check the host's memory first.
- Connection and failed-token limits go by address, so many addresses can still share out the 64 connections,
  and a machine sharing an address with an attacker, such as another account on the same host, shares its
  limits. A closed connection is refused at TCP level, after the operating system accepts it, so a flood still
  costs the host something. Tokens are 256 random bits, so guessing isn't practical either way. This is why the
  service stays off the open internet.
- The service holds every record in memory twice for as long as it runs: as text in myko's store, and parsed in
  the state it keeps between requests, so that a read of the current state or an append doesn't replay the whole
  ledger (RAL-35). An append keeps about 24.6 KB for a 12.2 KB record, measured by the allocator. A check still
  reads all of Postgres and replays it, on a connection of its own and without the writer's lock, one check at a
  time. A read `as_of` a past record still replays up to that record, copying only the records it needs, one at
  a time across the service.
  Measured with a release build on a1 at the 64 MiB limit, with 64,001 typical 300-character records: 1.3 s to
  start, under 0.01 s for a read, 0.36 s for a check and 0.05 s for a write through the service, and 201 to 214 MiB
  held. With 4,751 worst-case records of about 12 KB: 0.7 s, under 0.01 s, 0.34 s and 0.02 s, and 205 to 220 MiB.
  With four read-only credentials checking in a loop, writes still took 0.04 to 0.06 s and the service held
  292 MiB; before the kept state, they took 0.7 to 0.9 s and it held 606 MiB. With eight read-only loops of
  `show --as-of 60000`, it held 314 to 318 MiB; before they ran one at a time, 1,058 to 1,118 MiB. Both were
  measured with the per-credential limit on checks and past states lifted, so they show the one-at-a-time
  limit alone.
  The limit stays at 64 MiB: the host shares its memory with Marshal's daemon.
- A damaged `machines.json` logs a line for each request, before any rate limit, until it's fixed.
- If `cert.pem` or `key.pem` goes missing, the service refuses to start rather than making a new
  certificate, which would break every machine's pin. Restore it, or remove both and pair every machine
  again.
- File permissions keep secrets private on Unix only. Windows isn't a supported host.
- Any process on the host's account can read or change the ledger, the key and the token hashes, and so can
  anyone who holds the ledger's Postgres role.
- Replacing the certificate means pairing every machine again.
