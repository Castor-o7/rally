# The operator's inbox (RAL-146)

Everything waiting on the operator, in one list, like a quest log. The operator asked for it on 2026-11-13, after a
fault only he could fix (Rally's GitHub token stopped working) was said in chat and waited two days, while 31
questions to him sat in the ledger with nowhere he'd see them together.

```bash
rally inbox                      # what's open, urgent first, then oldest first
rally inbox --all                # closed items too, after the open ones, newest close first
rally inbox add --team <team> --action --note "..." [--urgent] [--ask "..."] \
    [--story <STORY> | --holds-up-team <team> | --holds-up-service]
rally inbox add --team <team> --notice --note "..."
rally inbox done <record> [--note "..."]   # the operator ticks it off at a terminal
```

The viewer shows the same list at the top of its page, with the count in its heading and on the board ("Operator
inbox: 3 items open, 1 urgent"), so an empty inbox and a full one look different at a glance. The brief carries
the count and the urgent items in full (`operator.inbox`), and `rally session-start` tells a team when an item it
raised was closed in the last day.

## What goes in it

Two sources, read together:

- **Operator items**, a record kind of their own. Any team may raise one:
  - `--action`: something only the operator can do: a token, a sudo step, a merge permission, a purchase.
  - `--notice`: something the operator should know and needn't act on.
  - `--urgent`: it's breaking work now, so it goes to the top.
  - `--ask`: the exact command or decision asked for, in one line.
  - What it holds up: a story (`--story`), a team (`--holds-up-team`), or the service itself
    (`--holds-up-service`).
- **Questions to the operator**: open blockers on the team `operator` (RAL-56), exactly as they are. The inbox reads
  them and changes none of their records, their shelving window or the `operator_away` rules.

What doesn't belong: a team's own blocker on another team (that's `rally block`), progress, or anything the
watchman or a team can do itself. Nothing secret goes in an item: the threat model's list of what's never recorded
applies, and text that looks like a token or key is refused before it's written, as in any record.

## Order

Urgent first, then everything else; oldest first within each, so what has waited longest is next. Nothing is
pushed to the operator: the list is where he looks.

## Rally files its own

When the service sees a fault only the operator can fix, it opens one urgent item itself, observed, holding up the
service, and doesn't open another while that one is open:

- **GitHub refused its token** (a 401, such as "Bad credentials"): every evidence check fails until it's replaced.
  A rate limit, a missing permission (such as the check-runs 403 a fine-grained token gets on a private repository,
  RAL-147), or the network isn't a refusal of the token, so none of those opens one.
- **The token expires within 7 days**, by the expiry GitHub gives in its `GitHub-Authentication-Token-Expiration`
  header, when it gives one.

Each is closed by Rally itself, observed, once it has passed: the next read GitHub takes, or a token that no longer
expires within 7 days. Each asks the same thing of the operator: make a new read-only fine-grained token
([evidence.md](evidence.md), "The operator's step"), install it as the service's `--github-token-file`, and restart
rally.

## Ticking an item off

The operator closes an item himself (his choice, 2026-11-13): an action when it's done, a notice when it's seen.
One exception (his word of 2026-12-17, ruled by the watchman on 2026-12-18): an alarm a machine raised on its own,
such as Rally's token alarm above or ci-local's (RAL-236, [ci-local.md](ci-local.md)), is closed by whatever
raised it, once the fault has passed, and only that alarm. That isn't an operator action being ticked for him,
and the viewer shows who closed it. A
question to the operator ticked off is answered as `rally unblock --direct` would answer it, so it closes as a
question always has. A tick records no answer, though, so for a question it means "answered elsewhere": the
viewer's row for a question says so, the inbox marks a question ticked in the viewer `via: viewer`, and the asking
team's session start says "the operator ticked your question off in the viewer; if you don't have the answer, ask
the watchman" (RAL-150).

- **In the viewer**: each item has a box. Ticking it records the close at once, and the item leaves the open count. The
  tick is the viewer's one write. It's taken only as a POST from a signed-in session of the page itself: the host
  must be the viewer's own address, the `Origin` its own, `Sec-Fetch-Site` same-origin, and the request must carry
  a token tied to the session, which only the page can read. The viewer writes with the writing pairing beside its
  own (`client.json`), while it keeps reading with its read-only one. On the host with `--db`, it ticks only when
  given `--credential` (or `RALLY_CREDENTIAL`), and writes through the writer lock as any `--db` write does; without
  one it draws no boxes.
- **At a terminal**: `rally inbox done <record>`.

**What the viewer shows of a close** (RAL-234). An item closed by anyone, in a viewer, at a terminal or by Rally,
stays in the viewer's list for 10 minutes as a ticked row: last, dimmed, its box ticked and disabled, with one line
saying who closed it and when ("✓ lucid-stag, 13:06"). It isn't counted in the open or urgent totals. It shows
within a few seconds: every 3 seconds the viewer looks at a cheap mark of the ledger (through the service, the
inbox's `as_of`, a read of its kept state; with `--db`, the highest event id in Postgres, one indexed query over a
connection kept open), and reads the ledger again only when it moved; the page asks the viewer every 3 seconds
whether it has read again (`/api/fresh`, a few bytes) and fetches its status only then. A tick on an item someone
closed before the page knew isn't written again: when a tick can't be written, the viewer reads the item, and if it
is closed the answer is that close (`{"already_closed": …}`), shown as the same ticked line, never as a failure. A
real failure, such as a record that isn't an item, no answer, or a token not the page's, is still shown in red.

A close is **declared**, as the operator's word: a tick in the viewer is written under the name `operator`, and
the record says where it was made (`via: viewer` or `via: terminal`) and the service records which machine's
credential made it. The operator's choice was that the tick works in any viewer he has open, Murph's included, and
is labelled by how it was made rather than refused, since he is the system's only user. So a close is as good as
the machine it came from: on Murph, any session could have ticked it, and the record says it came from there.
Signing a close with the operator's key, so that it reads as verified, is possible later and isn't required.

## Answers from the dashboard (RAL-284)

The person can answer an item or a question in their own words. The answer closes it, and the team that asked is told
the words, not just that it's closed. A later answer with other words corrects the first: the newest is in force, all
of them are kept, and the same words again are refused with the record they repeat.

An answer is words for that one question. It gives no permission in Claude Code, and Rally treats it as none.

**Who can write one.** Only the dashboard's own pairing. The service refuses an `answer` from any other, whatever name
it declares, and refuses everything from the dashboard's but an answer and a tick. It takes answers only when started
with `--answers` (`RALLY_ANSWERS`); `/v1/whoami` says `answers`, and `viewer` for the dashboard's pairing.

**Setting it up.** Start the service with `--answers`, make the pairing with `rally add-machine <name> --viewer`, and
give it to the viewer as its `viewer.json`. The viewer then ticks through it too, and needs no `client.json` beside
it. A viewer whose pairing or service can't take answers says so in `/api/status`, so the page offers no box. A viewer
reading the ledger with `--db` can't answer.

**Reaching the team.** The viewer sends the answer through Marshal to the session that asked, or the one recorded as
succeeding it, or else to one named as its team. In a Rally started by `rally`, agents are named `team-1` and
so on, which Marshal doesn't know, so the viewer finds the session the launcher wrote down (`--home`, RAL-289). Every
project has a `team-1`: a question from a project that isn't the one being worked on now isn't sent to today's. `/api/status` says how that went: `sent` means Marshal took it, not
that it was read; `waiting` is tried again every 30 seconds for a day; `unavailable` isn't tried again, as when it may
already have arrived. That's the viewer's own note, in a private file beside its key, and not a record. Whatever comes
of it, the team finds the answer at `rally session-start` and `rally next` for a day, and in `rally inbox --all`.

**From the page.** `POST /api/answer` with a tick's own protections and token: `{"item", "answer", "key",
"replaces"}`. `key` is the write's request key. `replaces` is the record of the answer the page was showing; without
it, or with an older one, an item answered since is refused with a 409 that carries the answer in force.

**What that can't prove.** Every program under one computer account can read the dashboard's pairing and its sign-in
key. So the record shows that an answer came through the dashboard's pairing, not that a person typed it: an agent
that went and used those files could forge one.

## Records

- `operator_item`: `item` (`action` or `notice`), `urgent`, `team` (who raised it), `note`, `holds_up`
  (`{"story": ...}`, `{"team": ...}` or `"service"`), `ask`. Declared, or observed when Rally files it.
- `answer`: `item` (the record number of an item or a question), `text` (up to 2,000 characters), `via`
  (`dashboard`). Declared.
- `close_item`: `item` (the record number), `note`, `via` (`viewer` or `terminal`). Declared, or observed with no
  `via` when Rally closes its own.

A binary older than RAL-146 can't replay either; see the rollback table in [service.md](service.md).
