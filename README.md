# Rally

Rally is a ledger of progress for a swarm/flock/fleet etc of agents, with a launcher and a dashboard. It starts coding-agent sessions on
one Git project, records what each team claims, submits and has verified in an append-only, hash-chained ledger, and
serves a web page showing the current state. The ledger holds what is written to it with `rally` commands, and what the
service itself observes. It doesn't hold the agents' conversations, messages or tool use.

Rally isn't built for one agent. It can start any that runs in a terminal and can run a shell command, since agents
write to the ledger with the `rally` command. What more Rally can do with an agent, such as wake it, is described in a
data file for that agent, and each role can run a different one. [Agents](#agents) says which have a file, which have
been run, and what is missing without one.

One session, the Watchman, plans the work and reads what is submitted. Another, the Lamplighter, watches the machine and
Rally's own processes. One to twelve teams do the work, each in its own Git worktree. A period of work is a *rally*, a
unit of work is a *story*, and a goal that several stories serve is a *leg*.

How the Watchman and the teams divide the work, check it and merge it is set by instructions in [`roles/`](roles/), which
a language model may not follow. What the code enforces is listed under [Story states](#story-states) and
[Identity and authority](#identity-and-authority).

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/lantern-dark.webp">
  <img src="docs/images/lantern-light.webp" alt="Rally's dashboard for a rally named Billing platform cutover. A ring of 18 stories, 7 of them verified, with three legs listed under it and a switch to show it as a table. Beside it, a table of four teams with each one's story and state, and an operator inbox with three items.">
</picture>

*The dashboard's first page, with made-up data. This look is on `main`, and isn't in 0.1.1.*

## Why Rally

The primary purpose of Rally is a more dynamic multi-agent development environment. When it comes to agent parallelism, token waste and context creep are constant worries. The messaging daemon and MCP tool, Marshal (Muster before it), and this pseudo-deterministic state ledger, Rally: together they make up my most recent attempt at being economic with token usage while maximizing development potential.

With Rally, agents have a method of reporting their current working state, and what work they have completed in relationship to a provided design roadmap. Querying the Rally service is designed to reduce token overhead on Claude Opus 5.5 and Fable 5.1 when used in tandem with Marshal's messaging MCP service.

## Status

This describes `main`. The release that the install line gives, 0.1.1, lacks the dashboard's present look, its Ring |
Table switch and its keeping of choices after a restart, agent files, an agent for each role, Codex (setup lists it, and
refuses it), the `NOT SENT` mark, `rally wait-green` waiting for `local/*` checks,
and the mark on a submission that changes no file.

| | |
|---|---|
| Platform | Linux x86_64 with glibc 2.31 or later. The code has macOS paths, but there is no macOS download |
| Users | One person, one machine. The packaged service listens on loopback only |
| Projects | One at a time, with one open rally, for each Rally home. While any session is open, `rally` typed in another folder opens the project already running |
| Agents | Any that runs in a terminal can be started by its command, without messages, resuming or prompt detection. Two have an [agent file](#agents) that adds those: Claude Code's has been run, and **Codex's hasn't been run by anyone** |
| Shared machines | **0.1.0 is unsafe on one:** another account can read Rally's messages, send messages to the agents, and answer in the user's name. 0.1.1 closes this on Linux: see [Security](#security) |

## Install, run, remove

Requirements: `git`, a project with at least one commit, and a coding agent's program on `PATH`. Each agent sends code
to the model provider it's set up with, and is billed as it's set up. While a rally is open, an agent that can be woken
is woken by Rally's scheduled messages, every 10 minutes for the Watchman and 15 for the Lamplighter, and that is billed
too.

```sh
curl -fsSL https://github.com/Castor-o7/rally/releases/latest/download/install.sh | sh
```

If the installer says to open a new terminal, `~/.local/bin` wasn't on `PATH`, and `rally` isn't found in the old one. Then:

```sh
cd <project>
rally
```

The [installer](scripts/release/install.sh) refuses to run as root and checks the archive against a SHA-256 written into
the script. It unpacks to `~/.local/share/rally/app`, links `~/.local/bin/rally`, and, if that directory isn't on `PATH`,
adds one marked line to `~/.bashrc`, `~/.zshrc` or fish's `conf.d`. To update, run `rally stop` and then the installer.

The first `rally` asks up to five questions: the agent, an optional API key, where the Lamplighter runs, how many teams
and where they run, and whether agents may run the everyday `rally` commands without asking. The key and the last
question are left out for an agent that Rally can't give a key or command rules. The answers go in
`~/.rally/settings.json`.

```sh
sh ~/.local/share/rally/uninstall.sh                  # the programs only
sh ~/.local/share/rally/uninstall.sh --delete-data    # also ~/.rally
```

With `--delete-data`, the uninstaller stops if a team's worktree holds work that isn't on a branch, or files Git ignores.
Adding `--with-ignored-files` deletes the ignored ones.

## Architecture

`rally` starts seven background processes and a private tmux server. None needs root or systemd. They outlive the
terminal, but not a reboot.

```
agent sessions ── rally CLI ───── HTTPS ───────> service
agent sessions ── marshal-shim ── WebSocket ───> messages
browser ───────────────────────── HTTP ────────> viewer
viewer, digest, checks ────────── HTTPS ───────> service
viewer, digest, checks, service ─ WebSocket ───> messages
backups ───────────────────────── HTTPS ───────> service
service, messages ─────────────── Unix socket ─> database
```

| Process | Program | Listens on | Job |
|---|---|---|---|
| `database` | Postgres 18.7 | Unix socket only, mode 0700 | Two databases: `rally` for the ledger, `marshal` for messages |
| `messages` | `marshal-daemon` 0.61.0 | Four loopback ports: messages (WebSocket over TLS), hooks (HTTPS), and two inner ones | Carries messages between sessions, and wakes idle ones whose agent allows it |
| `service` | `rally serve` | Loopback, HTTPS | The ledger's only writer |
| `viewer` | `rally web` | Loopback, HTTP | The dashboard |
| `digest` | `rally digest` | – | Reads the ledger every 10 seconds and sends the Watchman a batch of what changed, after 15 quiet seconds or 1 minute at most |
| `checks` | `rally keep-checks` | – | While a rally is open, messages the Watchman every 10 minutes and the Lamplighter every 15. Looks every minute for short memory or disk, and for agents stopped at a prompt |
| `backups` | `rally keep-backups` | – | Copies the ledger once a day and rotates logs over 5 MB |
| tmux | tmux 3.8b | Unix socket | One session for each agent, on a server separate from the user's own |

- **Messages from `digest` and `checks`** go to a role whose agent can receive messages, and start a turn if it can also
  be woken. To one that can't receive, nothing is sent: not the digest, the scheduled checks or the warnings of short
  memory or disk.
- **`NOT SENT`** in `rally status` marks a process whose messages don't reach an agent, or don't wake it: the agent can't
  receive, can't be woken, or hasn't told Rally its conversation 30 seconds after starting, as when Codex's hooks aren't
  trusted. `digest` depends on the Watchman's agent, and `checks` on the Watchman's and the Lamplighter's, while a rally is
  open. Status also says what to ask them instead, and shows a shortage of memory or disk that the Lamplighter's agent can't
  receive. The dashboard shows that messages aren't being sent, and points to `rally status`.
- **Ports** are picked from those free at the first start, kept in `~/.rally/parts/parts.json`, and reused.
  The viewer's is the exception: it changes at every start, so a bookmark doesn't last.
- **Starting again** finds what is running and starts only what isn't. A process counts as Rally's only if both its pid
  and its start time match what was written down.
- **The environment** is cleaned first: `RALLY_*`, `MARSHAL_*`, `MYKO_*` and `PG*` variables from the calling shell aren't
  passed to the background processes.
- **Stopping** (`rally stop`) ends the agent sessions, takes a backup, and stops the processes, the database last. The next
  `rally` starts the processes, the Watchman and the Lamplighter. Teams start again at `rally begin --teams-only`.

The versions are pinned in [`scripts/release/`](scripts/release/). The download also links OpenSSL 3.5.10 statically. A
`rally` built from source uses `postgres`, `marshal-daemon`, `marshal-shim` and `tmux` from `PATH`.

## The ledger

**Storage.** Each record is a [myko](https://github.com/ignition-is-go/myko) entity in one Postgres table,
`rally_events`. Triggers refuse `UPDATE`, `DELETE` and `TRUNCATE`, and a unique index allows one version of each record. The
service holds a Postgres advisory lock, so there is one writer. It commits a record before acknowledging it. State is
never stored: it is rebuilt by replaying the records in order, reading no clock and no outside system.

**Scope.** Each Rally home has one ledger, shared by every project worked on there, and one open rally at a time. To change
project, close the rally (`rally close-rally`), run `rally stop`, then `rally` in the other folder. With a rally still
open, `rally begin` in the other project is refused unless it gives the open rally's name.

**Record.** JSON, format version 1. Unknown fields are refused on write.

```json
{
  "version": 1,
  "kind": "declared",
  "source": { "credential": "team-1", "declared_name": "team-1", "request": "ba013a27648945a0bebeebf328a2fd23" },
  "at_ms": 1798735451355,
  "body": { "change": "claim", "story": "APP-3", "team": "team-1" }
}
```

`kind` says how the content is known:

| Kind | Written by | Meaning |
|---|---|---|
| `observed` | The service only. A client that sends one gets a 403 | Rally read it from another system |
| `declared` | Any paired client that may write. An `answer` is taken only from the viewer's credential | The writer said so |
| `verified` | A client whose declared name isn't an author of the story | Someone else says they read the work |

The service sets `credential` from the connection's token, and `at_ms` from its own clock. `declared_name` is whatever the
client sends. `request` is the write's retry key: a write repeated with the same key and credential
within 24 hours is recorded once.

**Chain.** Each record's hash is `sha256(previous_hash "\n" seq "\n" record_json)`, starting from 64 zeros. The newest
sequence number and hash are also written to a head file outside Postgres, `~/.rally/parts/ledger/ledger.head`. The
service refuses to write if that file isn't on the current chain.

**`rally check`** recomputes the chain from Postgres, replays every record, and compares the result with the head file and
the service's copy in memory. It finds an altered, removed or reordered record, including a cut-off tail. It can't detect
a rewrite by someone who recomputes the chain and replaces the head file too. For that, keep a head on another machine and
pass it back: `rally check --expect SEQ:HASH`.

**Limits.** By default the service refuses writes once the table and its indexes reach 64 MiB, and a Rally started by
`rally` refuses them when the disk has less than 512 MiB free. A note is at most 4,000
characters and evidence 1,000. Text that matches a known secret format, such as a GitHub token, an AWS key, a private key
or a JWT, is refused. Other secrets get through, and a record can't be deleted afterwards.

**Backups** are made daily and at `rally stop`, in `~/.rally/backups/<date>/`, and the last seven days are kept. Each
extends the previous one's chain, so a rewritten ledger is refused rather than backed up. If the newest
backup can't be read, the next one starts from the first record, with nothing to compare. They are on the same disk as the
ledger, and don't include messages. `rally restore --from <name>` restores into a new database, checks it, then swaps it
in and keeps the old one.

## Story states

| Command | From | To | Accepted from |
|---|---|---|---|
| `new-story`, `ready` | – | ready | Any client |
| `claim` | ready | claimed | Any team, under its own name |
| `claim` | sent back | claimed | The team that held it |
| `claim` | verified, for a project's roadmap story `<PREFIX>-0` only | claimed | Any team, under its own name |
| `release` | claimed | ready | The team holding it |
| `submit` | claimed | in review | The team holding it |
| `amend` | in review | in review | Whoever submitted it |
| `verify` | in review | verified | Anyone but an author |
| `send-back` | in review, or verified and not merged | sent back | Anyone but an author |
| `merge` | any | unchanged | The team holding it, or anyone if no team does |
| `withdraw` | any | dropped, or ready | [Rally openers](#identity-and-authority) |

- **An author** is any name that has claimed or submitted the story, or the team holding it. Names are compared without
  case.
- **`--on-behalf`** lets a client record a claim, release, submit, shelve, team state or merge for another
  team. The record says so.
- **`send-back` on a verified story** is done by the CLI, which writes a `correct` record. The ledger's own `send_back`
  record is accepted only for a story in review.
- **`verify` needs a full commit hash.** If the evidence was amended, the hash must be the amended one.
- **`merge` records a commit and changes no state.** The CLI first checks that the commit is on the default branch, unless
  given `--unconfirmed`. `rally show` flags a merged commit that differs from the one verified.
- **A story can be in parts,** each submitted and verified separately ([docs/parts.md](docs/parts.md)).
- **`correct`** appends a record that annotates an earlier one and can change the state. Nothing is edited in place.

A verification records that a name other than the author's vouched for a commit, with a note. Rally doesn't run tests, and
has no evidence that the verifier did.

## Evidence

`rally submit` takes `owner/repo@<full commit>`, or `local:<folder>@<full commit>` for a repository that isn't on GitHub.
Other text needs `--not-checkable`.

Given a read-only GitHub token, the service checks a GitHub commit itself and appends the result as an `observed` record:
whether the commit exists, whether its message or pull request names the story, and what CI says. It sends only GET
requests to `api.github.com`, and never checks out or runs submitted code.

**A Rally started by `rally` has no GitHub token,** and there is no setting for one. Each submission is recorded as not
checked. These checks run only on a service started by hand with `rally serve --github-token-file`
([docs/evidence.md](docs/evidence.md)).

Some CLI commands read GitHub themselves, through the user's own `gh`: `rally merge`, for example, reads CI on the merged
commit.

For a `local:` commit, the CLI checks that it exists in the repository the command runs in. The service doesn't repeat that.

`rally submit` also reads the commit's diff against the default branch. One that changes no file is recorded, with a warning
to the agent, and marked for the Watchman (`no_work`, or `NO WORK?` in the digest; `already_on` and `NOTHING NEW?` when the commit is on that branch already) and on the dashboard. Rally can't tell
whether a commit that does change files does what the story asks.

## Identity and authority

- **A credential** is a pairing file holding the service's address, its certificate fingerprint and a bearer token. The
  service stores only the token's SHA-256. Each agent, the user, the viewer and the digest have one each.
- **A declared name** (`--as`, or `RALLY_NAME`) is not proven. The rules on teams and authors compare these names, so they
  catch mistakes, not a false name: a team can verify its own story by declaring another one, and the record then shows the
  same credential under two names.
- **Rally openers** may open and close a rally, change its sessions, projects and legs, assign and withdraw stories, and
  record batches. A service given `--rally-openers` limits that to the credentials listed. A Rally started by `rally` sets no
  list, so any agent's credential is accepted, a team's included.
- **Designation** is a signed record naming the Watchman: an Ed25519 or P-256 SSH signature by the operator's key, over a
  statement that includes the ledger's current head. It needs `rally serve --secure --operator-key`, with the binary and the
  key owned by root. A Rally started by `rally` doesn't use it: its Watchman is the session of that name, with no proof in
  the ledger ([docs/designation.md](docs/designation.md)).

## Marshal

[Marshal](https://github.com/Castor-o7/marshal) carries messages between sessions. Rally runs its own copy, and doesn't
use or change one already installed. An agent reaches it through `marshal-shim`, which Rally adds to the session as an
MCP server, for sending, and as hooks, for receiving. Waking an idle session needs a hook that can start a turn, or
another way in that the agent offers. An agent without a file isn't connected to Marshal.

Messages aren't ledger records. While a rally is open, the service keeps a Marshal room, `rally:<record>`, holding the
rally's live sessions, and `rally broadcast` sends to it. Marshal doesn't depend on Rally.

## Agents

For each session `rally` creates a tmux session, a pairing with the ledger, and a role file made from [`roles/`](roles/). It
starts the agent's own program there, in its own interface. The agent does its work, and records it with `rally` commands.
That much needs nothing from the agent but a terminal and a shell.

**Agent files.** The rest depends on the agent, and is described in one TOML file for each, in [`agents/`](agents/): its
arguments, hooks, MCP configuration, sign-in check, API key, where it keeps conversations, and which of these it can do:

| The file says it can | With it | Without it |
|---|---|---|
| `receive` | Rally's and other agents' messages reach the session | Nothing reaches it, and the user tells it what is new. `rally status` says so for the Watchman and the Lamplighter, not for a team |
| `wake` | A message starts a turn in an idle session | A message waits until the agent next works |
| `resume` | The conversation goes on after `rally stop` | A new one starts, and reads its role and the ledger |
| `say_waiting` | A permission prompt shows in `rally status` and on the dashboard, and is sent to a Watchman that can receive | Rally can't tell. `rally status` says so for a session with no window |
| `say_begun` | A session that hasn't begun after 30 seconds is reported | Rally can't tell |

Setup lists what the chosen agent can't do. The files are built into `rally`, so adding one takes a build:
[docs/agent-files.md](docs/agent-files.md) has the format, and `tests/conformance.rs` runs every file against a stand-in. That
shows that Rally and the file fit together, not that the real program works.

**What there is today.** An agent of any other name is started by the command given at setup:

| | Claude Code | Codex | Any other, by its command |
|---|---|---|---|
| File | [`claude.toml`](agents/claude.toml) | [`codex.toml`](agents/codex.toml), written from its documentation. It lists what a first run has to check | None |
| Run with Rally | Yes | **Not by anyone yet.** This column is what the file says | Only with a stand-in program |
| Is given its role | As a system prompt file | As its first message, a line naming the role file | The same line, in place of `{start}` in the command. Without `{start}`, the user pastes it |
| Receives messages | Yes | When it next works, once the user trusts Rally's hooks | No |
| Is woken by them | Yes | No | No |
| Continues its conversation | Yes, `--resume` | Yes, `codex resume` | No |
| Permission prompts seen | Yes, by its `Notification` hook | Yes, by its `PermissionRequest` hook | No |
| Sign-in checked before starting | Yes | Yes | No |
| `rally` commands without a prompt | Set at setup | Up to its own settings | Up to its own settings |
| API key | Through its `apiKeyHelper`, not in the environment | Not taken. It uses the user's own sign-in | In the variable named at setup, so its child processes inherit it |
| First time in a folder | It asks whether to trust it. A No closes the session, and `rally` starts it again | It asks the same, then to review hooks, where Rally's can be trusted. If they weren't: `/hooks`, then `rally stop` and `rally`. Codex 0.180.0 was seen to ask both when run without Rally | Up to the agent. Rally can't see it |

**An agent for each role.** `rally agent watchman codex` has Codex take over the Watchman; `lamplighter` and `teams` work the
same, and all teams run the same agent. It is kept as `agents` in [`settings.json`](#configuration). Only the user can run it.

- It first checks that the new agent is installed and signed in, and asks before it stops one that is working.
- The new agent always starts a new conversation, also when the role goes back to an agent it had before. It is given its role
  and what is on record, and is told to show the user their instructions before anything else. The Watchman is told to
  wait for the answer.
- Rally watches the new agent for five seconds. If it closes, the old one goes on in the conversation it had. Rally doesn't see
  one that closes later, or that stays open and doesn't work.
- What the old agent hadn't written down is lost.

This was tested with stand-in programs for Claude Code and Codex, not with the real ones. Setup doesn't ask about roles, and
`rally setup --yes` keeps `agents`. A command of the user's own is set for a role in `settings.json` by hand. Setup asks for a
key only for the agent in `agent`. `rally key` asks whose key it is when the roles use more than one agent that takes a key.

**What each role keeps on record.** An agent can't read another agent's conversation, so what matters is written down as the
work goes. `rally role watchman`, `rally role lamplighter` and `rally role team-1` show it to the user and to the agent alike:
the user's standing instructions in their own words, with dates; what the role is doing, with when that was written; and what
came in since. The role files tell each agent to keep it up, and whether it does is up to the agent. These are ordinary
records:

- An instruction is a `rally grant` with the scope `instruction`, ended with `rally end-standing`. It is an agent's note of what
  the user said. It approves nothing, and no list calls it a grant.
- What a role is doing is the note of its `rally team-state`.
- An instruction belongs to the role, so it also shows when Rally is started in another project. It then names the project it
  was given in, by its folder's name: "29 December, in shop". This may change.

0.1.1 can read and write the same ledger. It lists an instruction as a grant with the scope `instruction in <project>`, and shows the
Watchman and the Lamplighter among the teams with that note.

**Where one agent is still assumed.** These are in the code today:

- `agent` in `settings.json` means `claude` when it's absent, since 0.1.0 could leave it out. For someone new nothing is
  assumed: setup's first question takes no Enter until an agent was chosen, and `rally setup --yes` refuses without
  `--agent <name>`.
- `rally init` writes to the `AGENTS.md` and `CLAUDE.md` it finds, and makes a `CLAUDE.md` when there is neither.
- `rally session-start --hook` reads only the hook input and folders of Claude Code.

**Where sessions run.** The Watchman and the Lamplighter start in the project folder. Each team starts in
`~/.rally/worktrees/<project>/team-N`, a detached worktree of the project's `HEAD`, made once and reused. A worktree shares
the project's `.git`, so a team's branches and commits are in the user's repository at once. Files that Git ignores, such as
`.env`, aren't in it.

**Starting order.** The Watchman, then the Lamplighter, then the teams when the Watchman runs `rally begin`. When the
Watchman's agent file says it asks about trusting a folder, the Lamplighter waits until the Watchman's conversation has begun.

Rally passes no flag that bypasses permission prompts or the review of hooks, and types nothing into a session.

## Dashboard

`rally view` opens it, signed in. `/` draws the open rally as a ring of its stories, or as a table with the Ring | Table
switch, which each browser remembers. `/board` lists the stories by state, and `/details` has the ledger, teams, evidence
and roadmaps. A Rally started by `rally` has an empty projects list, so it shows no roadmap progress.

The viewer looks for new records every 3 seconds, and reads everything again every 30. It writes two things to the
ledger: an inbox item ticked off, and an answer to a team's question. The service refuses anything else from its credential.

Sign-in uses a one-time code, printed in the terminal and pasted into the page within 10 minutes. It becomes an
`HttpOnly`, `SameSite=Strict` session cookie that lasts 14 days. `rally view --no-open` prints an address holding a code
instead, good for one minute, for use over SSH with the port forwarded. The viewer checks `Host` and `Origin`, and its
content security policy allows no inline script. See [docs/web.md](docs/web.md).

## Files

| Path | Contents |
|---|---|
| `~/.rally/settings.json` | The answers from setup |
| `~/.rally/keys/` | API keys, mode 0600 |
| `~/.rally/parts/` | The Postgres data, Marshal's state, pairings, ports and pids, the head file, the service's TLS key |
| `~/.rally/sessions/` | The tmux socket and configuration, and each agent's role file and conversation ID |
| `~/.rally/worktrees/` | The teams' and the Watchman's copies of the project |
| `~/.rally/backups/`, `~/.rally/logs/` | Daily backups, and one log for each process |
| `~/.local/share/rally/` | The programs |

`RALLY_HOME` moves `~/.rally`. If the path is too long for a Unix socket, the sockets go in a private folder in `/tmp`.

## Configuration

`rally setup` asks the questions again (`rally setup --yes` takes the defaults and keeps the agents; the first time it needs `--agent <name>`), and `rally key` adds,
replaces or removes an API key. Sessions read the answers when they start, so `rally stop` and then `rally` puts either
change in every session.

| `settings.json` | Values | Default |
|---|---|---|
| `agent` | The name of an agent file, `claude` or `codex`, or `other` for a command: the agent of every role that isn't in `agents` | `claude` when absent. Setup asks |
| `agent_command` | For `other`: the command, as an array of words | – |
| `agent_key_variable` | For `other`: the variable it reads its API key from | – |
| `agents` | Another agent for a role: `watchman`, `lamplighter` or `teams`, each with its own `agent` and `command`. `key_variable` is, for a command, the variable it reads its API key from; `rally key` saves the key. Setup doesn't ask for any of it | – |
| `lamplighter` | `window`, `background` | `window` |
| `teams` | 1 to 12 | 4 |
| `teams_in` | `window`, `background` | `window` when absent. Setup offers `background` |
| `terminal` | `auto`, `none`, or an application such as `konsole`, `gnome-terminal`, `kitty` | `auto` |
| `allow_rally_commands` | `true`, `false` | `false` |

| Variable | Meaning |
|---|---|
| `RALLY_HOME` | Rally's data folder |
| `RALLY_CONFIG` | The pairing file the CLI uses |
| `RALLY_NAME` | The declared name, as `--as` |
| `RALLY_POSTGRES_BIN`, `RALLY_MARSHAL_BIN` | Folders to take those programs from |
| `RALLY_PROJECTS` | A JSON list of projects with their repositories and roadmaps |

`rally serve --help` lists the service's flags and their variables. They apply to a service started by hand.

## Commands

Ledger commands print JSON. `rally <command> --help` gives the arguments.

| Group | Commands |
|---|---|
| Run | `rally`, `begin`, `stop`, `status`, `attach`, `restart`, `setup`, `agent`, `key`, `view` |
| Do a story | `next`, `claim`, `release`, `head`, `submit`, `amend`, `shelve` |
| Read another team's work | `waiting`, `verify`, `send-back`, `request-read`, `withdraw-read`, `read-merged`, `merge` |
| Plan | `new-story`, `ready`, `assign`, `withdraw`, `leg`, `roadmap`, `levi` |
| Run a rally | `open-rally`, `close-rally`, `rallies`, `rally-session`, `rally-project`, `rally-leg`, `event`, `batch`, `broadcast` |
| Say what is blocked | `block`, `unblock`, `blockers`, `inbox`, `team-state`, `hold`, `condition`, `grant`, `end-standing` |
| Query | `show`, `brief`, `role`, `teams`, `track-record`, `record`, `records`, `past`, `verifications`, `handover`, `stalls`, `roster` |
| Correct | `correct`, `annotate` |
| Check Git and CI | `gate`, `rebased`, `wait-green` |
| Look after the ledger | `check`, `backup`, `restore`, `replay-check`, `adopt-head` |
| Host a service by hand | `serve`, `web`, `add-machine`, `pair`, `revoke`, `designate`, `designation`, `digest`, `wake`, `check-github-token` |
| Set up a repository | `init`, `session-start` |

## Security

[docs/threat-model.md](docs/threat-model.md) has the full model. The boundaries that hold, and what they hold against:

- **A web page in the user's browser:** the service refuses any request with an `Origin` header, and the viewer refuses
  requests from other sites.
- **Agent-written text:** it is length-limited, shown as text on the dashboard, and marked as untrusted where an agent
  reads it.
- **Another account on the machine (Linux):** Marshal requires a token, kept in a file only the user's account can read,
  over TLS. The viewer looks up which account owns each connection, and closes those from any other. `~/.rally` is mode 0700.
- **A lost or rewritten ledger:** `rally check` detects it, within the limits [above](#the-ledger). Nothing prevents it.

Known limits:

- **No isolation between agents.** Every session runs as the user's account. Any of them can read the others'
  credentials, the API key file and the database socket, and write to Postgres directly as its superuser.
- **Separation of author and verifier is by declared name,** as above.
- **Permission prompts belong to the agent program.** Rally adds none, and doesn't sandbox agents.
- **Root,** and any program running as the user, are inside every boundary above.
- **Sessions opened by 0.1.0** keep its open Marshal until they end. `rally stop`, then `rally`, replaces it.
- **On a system other than Linux** the viewer can't tell accounts apart, and lets every local connection try to sign in.

## Build and test

Rust, edition 2024. Releases are built with Rust 1.100.0. On Debian and Ubuntu the build needs `build-essential pkg-config
libssl-dev libwebkit2gtk-4.1-dev`. WebKitGTK is only for `rally view --window`, and
`cargo build --no-default-features` leaves it out, as the download does.

```sh
cargo build --release --locked
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --no-fail-fast
```

The tests need Postgres's `initdb` and `pg_ctl`, and fail without them. They start a temporary cluster on loopback, or use
the server in `RALLY_TEST_POSTGRES_URL`, and refuse port 5432. Browser tests run only when `RALLY_TEST_CHROME` names a
Chrome command, and need Node 22. CI also runs `cargo deny check`.

[docs/how-rally-works.md](docs/how-rally-works.md#try-it) has a script that runs the ledger alone against a temporary
Postgres. CI runs it on every change.

## Documentation

- [Design](docs/design.md), [ideals](docs/ideals.md) and [roadmap](docs/roadmap.md)
- [Background processes](docs/background-parts.md), including what to do when one won't start
- [The service](docs/service.md): hosting it by hand, TLS, rate limits, upgrades
- [What Rally's rules hold against](docs/trust.md) when every session shares an account

## Licence

AGPL-3.0-or-later, matching myko, which Rally links. See [LICENSE](LICENSE). The download includes the licences of what it
bundles.
