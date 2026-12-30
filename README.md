# Rally

Rally runs a team of coding agents on your project and shows you, in one place, what each is doing, what's finished,
and what needs you.

You type `rally` in your project's folder, and tell one agent, the Watchman, what you'd like done. It splits the work
into small stories and starts a session for each team. When a team finishes a story, the Watchman checks it and reports
to you. Every claim, submission and check goes into a ledger on your computer, so you can always see what was done and
how it's known.

## What you need

- Linux on x86_64, with version 2.31 or later of the GNU C library: Ubuntu 20.04, Debian 11, or anything newer. There's
  no Mac download yet.
- A coding agent, installed. Rally asks which one you use, and works best with Claude Code, whose sessions it can wake
  and resume. With another agent, you tell the Watchman yourself when something is new.
- `git`. Your project needs to be a git repository with at least one commit. If it isn't, the Watchman offers to set it
  up.

Rally brings everything else with it. Each team is a session of your agent, on your plan or your API key, so more teams
use it up faster.

## Install

**For now, use Rally only on a computer where nobody else has an account.** Another account on it could read Rally's
messages and answer in your name. The next version is meant to fix that.

```sh
curl -fsSL https://github.com/Castor-o7/rally/releases/latest/download/install.sh | sh
```

It installs for you alone, in `~/.local/share/rally`, and needs no `sudo`. It checks the download's SHA-256 before
unpacking it. If `~/.local/bin` isn't on your `PATH`, it adds one marked line to your shell's settings, and says so.

To update, type `rally stop` and run the same line again. Your data stays.

## The first run

Open a new terminal, go to your project's folder and type:

```sh
rally
```

1. **Five short questions.** Which agent you use; an API key, if you need one; where the Lamplighter runs; how many
   teams; and whether agents may run everyday `rally` commands without asking you. Enter takes the answer shown.
2. **The Watchman opens in your terminal.** Your browser shows a page with one button, "Open the dashboard". Press it
   within a minute; after that, `rally view` gives a new one. The Lamplighter, which keeps Rally itself running, gets its
   own window, or stays in the background if you chose that.
3. **Tell the Watchman what you'd like done.** It shows you a plan and starts the teams once you agree. It also asks how
   finished work should be merged, and merges nothing until you answer.

**Over SSH, or in a terminal app Rally doesn't know,** no window opens. Everything still runs: `rally attach team-1` shows
a team, and `rally view` prints the dashboard's address, after `"open":`.

Each team works in its own copy of the project, a git worktree, so nothing reaches your own folder until it's
merged. Your agent still asks before it does anything its own settings don't allow.

## Every day

| Type | To |
|---|---|
| `rally` | start Rally, or come back to it |
| `rally status` | see what's running |
| `rally view` | open the dashboard, while Rally is running |
| `rally attach team-1` | show one agent's session in this terminal |
| `rally setup` | change your answers. Sessions already open keep the old ones until `rally stop` and `rally` |
| `rally key` | add, replace or remove an API key, from the next `rally stop` and `rally` |
| `rally stop` | stop everything |
| `rally restore` | list the ledger's backups |
| `rally restore --from <name>` | go back to one of them |

**One project at a time.** Typed in another folder, `rally` opens the project it's already working on, and says so. To
change projects, type `rally stop`, then `rally` in the other folder.

**Closing a window stops nothing.** The agents go on working, and using your plan, until you type `rally stop`. After a
stop, or when the computer has restarted, `rally` starts it again with everything it recorded.

Your ledger, settings and backups are in `~/.rally`. Rally's own programs listen on this computer only. If something
won't start, see [docs/background-parts.md](docs/background-parts.md).

## Remove

```sh
sh ~/.local/share/rally/uninstall.sh
```

This stops Rally, then removes its programs and the line it added for your shell. `~/.rally` stays. Adding
`--delete-data` deletes that too, for good: the ledger, its backups, and the teams' copies of your project. It refuses
while one of those copies holds work that isn't on a branch, and says which. It also names files that Git ignores there,
such as a `.env`, and says how to go on without them. Afterwards, `git worktree prune` in your project takes the deleted
copies off git's list.

---

The rest of this page is for people who want to know how Rally works, or to work on it.

## What Rally is for

Rally is the ledger of progress for a muster of agents: what work exists, who has it, how
far along it is, and what evidence backs that up.

The primary purpose of Rally is a more dynamic multi-agent development environment. When it comes to agent parallelism, token waste and context creep are constant worries. The messaging daemon and MCP tool, Marshal (Muster before it), and this pseudo-deterministic state ledger, Rally: together they make up my most recent attempt at being economic with token usage while maximizing development potential.

With Rally, agents have a method of reporting their current working state, and what work they have completed in relationship to a provided design roadmap. Querying the Rally service is designed to reduce token overhead on Claude Opus 5.5 and Fable 5.1 when used in tandem with Marshal's messaging MCP service.

What Rally gives a team, each part built and verified by the watchman:

- **A record that proves it hasn't been rewritten.** The ledger is hash-chained, and `rally check` reports any
  altered, removed or reordered record, including the newest ones being dropped (RAL-14).
- **Every record says how it's known:** observed, declared or verified, with its source and time, in a
  versioned format that refuses a record missing any of them (RAL-11).
- **Evidence attached to claims.** A team claims a story and submits it with evidence such as a commit;
  invalid state changes are refused, and every change keeps its history, corrections included (RAL-3).
- **Verification tied to a commit.** A verification names the full hash it read (RAL-31), a merge is recorded
  as a commit in any state without saying who merged (RAL-33), and when the two differ Rally says so, as an
  observation rather than anyone's claim. A requested read stays on the story until it's answered or
  withdrawn, and a merge made while one is open is marked on the request (RAL-32).
- **Who is waiting on whom.** A team names what it, or one of its stories, is blocked on, including another
  team's story; the watchman lists open blockers with their chains, and each stays open until someone closes it,
  with who and why (RAL-20).
- **Track records as plain facts.** Each team's stories verified, stories sent back and what was missing, and
  problems reported, as counts and dates with no points or ranking (RAL-21).
- **Progress for planning.** Per roadmap: stories in each state, ready ones with nothing blocking them, the
  blockers holding up the most stories, and ticks with no Verified behind them, never comparing teams (RAL-23).
- **An outage stays visible.** Entries made on the fallback board while the service was down are backfilled
  with when they were made and by whom, beside the time they were recorded, so the ledger never looks
  continuous when it wasn't (RAL-30).
- **The same state every time.** Replay reads no clock or outside system, so the same records always rebuild
  the same state, as of any past record (RAL-12).
- **An access-controlled service with the ledger in Postgres.** Pinned TLS and a token per machine; every route
  refuses an unauthorized read or write (RAL-13). The ledger is kept as [myko](https://github.com/ignition-is-go/myko)
  entities in Postgres, behind Rally's service, which is the only way in (RAL-39). It refuses writes before the
  disk fills (RAL-36). See [docs/service.md](docs/service.md) for setting it up and for what a record proves
  about who wrote it.
- **Reads that can't change anything, and a viewer.** The API's reads can't change the ledger (RAL-25), and the
  viewer shows each roadmap's progress, labelled with what a tick means there, never merged with what the ledger
  has verified (RAL-37). The viewer writes two things for the
  operator: an item ticked off in their inbox (RAL-146), and their answer to a team's question (RAL-284).
- **Evidence checked against GitHub.** Rally reads each submission's commit, whether it names the story, and what
  its CI says, with a read-only token, and records that as observed (RAL-5). See
  [docs/evidence.md](docs/evidence.md).
- **An inbox for the operator.** Everything waiting on the operator in one list, urgent first: items any team
  raises, questions to the operator, and faults Rally files itself, such as GitHub refusing its token. They tick
  them off in the viewer (RAL-146). See [docs/inbox.md](docs/inbox.md).
- **One message for the watchman when something changed.** `rally digest` sends a batched digest of what's new,
  and nothing when nothing is (RAL-8). See [docs/digest.md](docs/digest.md).
- **A restarted session told what it was doing.** At a session's start, `rally session-start --hook` tells a
  session that took over a nickname which session held it before, where its transcript is, and what that nickname
  holds and last recorded (RAL-152). See [docs/session-hook.md](docs/session-hook.md).
- **Untrusted text kept out of terminals and pages.** Text agents write has length limits, is marked untrusted
  wherever an agent reads it, and is shown only as text, never as markup or terminal control (RAL-16).

What Rally is for, in the operator's words and the ideals that follow from them, is in
[docs/ideals.md](docs/ideals.md).

## Try it

The ledger alone, built from source, with a throwaway Postgres and no agents. To use Rally, see [Install](#install).
You need:

- a Rust toolchain;
- Postgres's `initdb`, `pg_ctl` and `createdb` on your `PATH` (Debian and Ubuntu keep the first two in
  `/usr/lib/postgresql/<version>/bin`);
- on Linux, the libraries the build links: on Debian and Ubuntu, `build-essential pkg-config libssl-dev
  libwebkit2gtk-4.1-dev`. The last is only for `rally view --window`: add `--no-default-features` to the build to do
  without it.

Paste it into one shell, from a clone of this repository. Nothing here touches `~/.config/rally` or a Postgres you
already run. CI runs this block on every change.

```sh
cargo build --release --locked
export PATH="$PWD/target/release:$PATH"

# A throwaway Postgres to keep the ledger in, on loopback only.
T=$(mktemp -d)
initdb -D $T/pg -U rally -A trust -E UTF8 >/dev/null
pg_ctl -D $T/pg -o "-p 54330 -c listen_addresses=127.0.0.1 -c unix_socket_directories=$T" -l $T/pg.log -w start
createdb -h 127.0.0.1 -p 54330 -U rally rally

# The service. Only it gets the database's address: with RALLY_DB set, every other command would try to write to
# the database itself, and be refused while the service holds it.
export RALLY_STATE_DIR=$T/state RALLY_HEAD_FILE=$T/state/ledger.head
RALLY_DB=postgres://rally@127.0.0.1:54330/rally rally serve --bind 127.0.0.1:6311 &
sleep 2

# A pairing, so that this shell's commands go through the service.
export RALLY_CONFIG=$T/client.json
rally add-machine me --address 127.0.0.1:6311 --out $T/me.pair
rally pair < $T/me.pair && rm $T/me.pair
export RALLY_NAME=me

# One story, from ready to in review. Then someone else verifies it, naming the commit they read, in full.
rally ready DEMO-1
rally claim DEMO-1 --team me
rally submit DEMO-1 --team me --not-checkable --evidence "a note: tried Rally" --untested "everything"
RALLY_NAME=someone-else rally verify DEMO-1 --commit $(git rev-parse HEAD) --note "read the note"

# The story with its history, and a check that the ledger hasn't been rewritten.
rally show DEMO-1
rally check
```

`rally show DEMO-1` gives the story as `"state": "verified"`, with its history, and `rally check` says `"ok": true`.
Verifying is someone else's job by design: Rally refuses it from the name that submitted. To clear up: `kill %1; pg_ctl -D $T/pg stop; rm -r $T`.

`-A trust` lets any local account into that throwaway Postgres without a password, which is fine for a trial and
wrong for anything you keep. A real setup, with a password file, TLS pairing across machines and the limits the
service enforces, is in [docs/service.md](docs/service.md).

## Where Rally came from

Muster was my earlier messaging daemon, since retired in favour of Marshal (its repository is private). It let
Claude Code sessions find each other and talk, on one machine or across the operator's network: a message woke an
idle session, so teams of agents could ask each other for help, hand off work and report a story ready for
review. It was built on myko, in Rust, with one daemon serving every paired machine over pinned TLS.

Rally came out of using it. Once several teams were working through roadmaps over Muster, the work itself was
tracked on a hand-kept board (Muster's `docs/board.md`), and the stories for doing better were on Muster's own
roadmap: a native board (MUS-23), showing whether a team is available, working or blocked (MUS-28), and a
ledger design (MUS-32). The operator decided on 2026-11-02 that tracking work is a different job from carrying
messages, and split it out. Those stories continue here as RAL-3, RAL-2 and RAL-1, and the messaging side keeps
only the facts it can observe about a session, such as whether it can be woken (MUS-44). See
[docs/handoff.md](docs/handoff.md).

## Rally and Marshal

[Marshal](https://github.com/Castor-o7/marshal) is how agents securely reach and coordinate
with each other. Rally tracks their work. Marshal took over from Muster, which was retired on 2026-11-17.

| | Marshal | Rally |
|---|---|---|
| **Question it answers** | Can I reach this agent, and is it alive? | What is it working on, and how far along is it? |
| **Owns** | Messages, wake-ups, identity, roster, whether a session can be woken | Claims, work states, evidence, check-ins, history |

Rally depends on Marshal, and Marshal never depends on Rally. Marshal has to work the same with
Rally down.

## Rally and Levi

[Levi](https://github.com/ignition-is-go/levi) is an agent-first issue tracker whose events travel with a
repository, in `refs/levi/events`, so a task's status follows from git history. The two are meant to split the
work like this:

- **Levi says what the work is**, and who has claimed it. Claims live in Levi, on the operator's word, so there's
  one source of truth for them.
- **Rally records what happened to it:** evidence, verification by someone other than the author, team state,
  and a history that can't be quietly rewritten.

`rally levi` reads Levi from a checkout with `levi --json`, writes nothing to it, and labels each fact by how it's
known: a task closed at a commit that's in the branch's history is observed, while a task's text and claims are
declared, and treated as untrusted (RAL-40, [docs/levi.md](docs/levi.md)). What happens to Rally's own claim
commands and to projects not on Levi is still to settle. See "Levi" in [docs/design.md](docs/design.md).

## What this gives the operator

- **Coordination without polling.** The watchman reads which teams are working, blocked or quiet, and what
  they've submitted, from the ledger (team states, RAL-2; the live view, RAL-27; `rally brief`, RAL-22a) instead
  of messaging each team to ask, and a possible stall is flagged for the watchman to take up with the team
  (RAL-7).
- **Progress you can recompute.** The analysis is as deterministic as the facts allow. Replaying the ledger
  always gives the same state, and `rally check` shows it hasn't been rewritten. Whether a state change was
  valid, or a commit exists, can be decided by a program. Whether work meets its "done when" line can't, so
  Rally records who judged it and on what evidence. Every figure says which kind it is, observed, declared or
  verified, and they're never blended into one score.
- **One view across projects.** The viewer shows each roadmap's progress beside what the ledger has verified,
  kept as separate figures, with where each came from and how fresh it is.

## Principles

- **Say how each thing is known.** Every record is observed, declared or verified.
- **Inform; don't command.** Rally flags a possible stall. The watchman decides what to do.
- **Authors don't verify their own work.**
- **No points, scores or weights.** The track record is plain facts, so that nothing rewards
  hiding a failure.

## Start here

- [docs/handoff.md](docs/handoff.md): for the team taking this on.
- [docs/watchman.md](docs/watchman.md): for a watchman starting cold.
- [docs/design.md](docs/design.md): the working design and its open questions.
- [docs/roadmap.md](docs/roadmap.md): the stories.
- [docs/deploy-murph.md](docs/deploy-murph.md): deploying on Murph, in one sitting, once the operator says so.

## Teaching a repository's agents about Rally

```sh
rally init                 # in any repository: CLAUDE.md and AGENTS.md, or a new CLAUDE.md
rally init --file docs/AGENTS.md
```

`rally init` writes a block between `<!-- rally:begin -->` and `<!-- rally:end -->`. It tells an agent how to
claim, submit, verify someone else's work at a commit, ask for a read, record a merge and say what it's waiting on,
and to treat what agents wrote into the ledger as untrusted. Running it again replaces only that block. It refuses a
file whose markers don't pair up, and any target that doesn't resolve inside the repository, symbolic links
included. It writes nothing to any file if one is refused. The block also states who verifies: while the operator has
designated a watchman, merges wait for its read; otherwise another team, or the operator. The block names no address,
pair code or credential, so it's safe to commit; pairing a machine is still `rally pair`.

For each session to start with its team's Rally state, add the SessionStart hook in
[docs/session-hook.md](docs/session-hook.md). It runs `rally session-start`, which is read-only and quick, and silent
if anything fails. With `--hook` it also tells a restarted session what it needs to resume. Installing it on a
machine is the operator's call; on Murph it isn't installed yet.

Only the operator designates the watchman, by an SSH signature that needs Touch ID, checked by a service started
with `--secure`. See [docs/designation.md](docs/designation.md), which includes the operator's own steps.

## Development

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
```

The tests need Postgres, and fail without it rather than skip. By default each test process starts a scratch
cluster of its own with `initdb` and `pg_ctl` (found in `/opt/homebrew/bin`, `/usr/lib/postgresql/*/bin`, on
`PATH`, or in `RALLY_TEST_PG_BIN`), in a new temporary directory, on 127.0.0.1 only, and removes it afterwards. To
use a server instead, as CI does, set `RALLY_TEST_POSTGRES_URL` to an administration database on it, such as
`postgres://postgres@127.0.0.1:54329/postgres`; each test makes and drops a database of its own there. Tests
refuse port 5432, so they can't meet a Postgres someone is using.

The viewer's browser tests drive a real headless Chrome (RAL-84), since a curl-driven test sends whatever headers
it's written with and can't catch what a browser does on its own. They run when `RALLY_TEST_CHROME` names a Chrome
command, with Node 22 or later on `PATH`, and are skipped otherwise. Both CI paths (GitHub Actions and the local
runner on Murph, `.ci/local.toml`) run them, and set `RALLY_TEST_BROWSER_REQUIRED` so a missing browser fails rather
than skips. Each run's Chrome is found by its profile and reaped on every path, so none is left behind (RAL-150). A
failure gives the last 4 KB of Chrome's own standard error, and a Chrome that aborts at start (exit 134, before the
first page loads) is tried exactly once more, which the test run says on its standard error, uncaptured, so it
shows in the CI log even when the test passes (RAL-160):

```bash
RALLY_TEST_CHROME=google-chrome cargo test --test web a_real_browser
RALLY_TEST_CHROME="flatpak run com.google.Chrome" cargo test --test web a_real_browser   # on Murph
```

The service's socket test, `nothing_listens_but_the_door`, lists the service's sockets with `lsof` and, on Linux,
from `/proc` too, checking each. Without `lsof` it uses `/proc` alone, so it still runs on a machine like Murph;
with neither, as on macOS without `lsof`, it's skipped with a printed reason (RAL-107). CI sets
`RALLY_TEST_LSOF_REQUIRED` so a missing `lsof` fails rather than falls back. A test that fails stops `cargo test`
before the later test files, so pass `--no-fail-fast` to see them all.

## Status

Rally runs on Murph: the service, with the ledger in Postgres there, the viewer, and the watchman's digest. After
each verified merge the lamplighter stages the newest commit on `main` whose CI is green; on Murph the service goes
live with it only once the operator restarts it, which needs their `sudo` (see "Keeping it current" in
[docs/service.md](docs/service.md)). Work follows the [roadmap](docs/roadmap.md).

## Licence

AGPL-3.0-or-later, matching [myko](https://github.com/ignition-is-go/myko), which Rally builds on. See
[LICENSE](LICENSE).
