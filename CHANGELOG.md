# Changes

The notes for 0.1.0 and 0.1.1 are on the [releases page](https://github.com/Castor-o7/rally/releases).

## 0.2.1

To update from 0.2.0 or 0.1.1: `rally stop`, run the install line again, then `rally`. The ledger, settings and
conversations stay.

**Going back to 0.2.0 or earlier isn't safe once a merge has been marked** (the first item below). The older version reads
that record as newer than itself: it shows the ledger without it, and refuses every write. Nothing is lost, and 0.2.1
writes to it again.

### Merges and verifies

- In a repository with no GitHub remote, `rally merge --unconfirmed` marks a merge whose commit isn't on the default branch.
  The command, the Watchman's digest, `rally show` and the dashboard say so, and `rally close-rally` names it. Recording the
  merge again, once the commit is there, ends the mark.
- A refused `rally merge` ends with what to do, and no longer offers `--unconfirmed`.
- `rally verify` refuses a commit that is neither the one the team submitted nor built on it. Work rebased after it was
  submitted needs `rally amend` from its team first.

### Setup and starting

- `rally` says which role's program is missing before it starts anything, and `rally begin` before it opens a rally.
- Setup's question about teams names the agent that the teams run, and what it's paid with.
- Codex no longer closes when a session goes on after `rally stop` and `rally`. Codex still can't finish a story: see 0.2.0.

### Missing

What 0.2.0 lists as missing still is, except the mark on a merge that didn't happen.

## 0.2.0

To update from 0.1.1: `rally stop`, run the install line again, then `rally`. The ledger, settings and conversations stay.

### Agents

- What Rally knows about an agent is now in a data file, one for each agent, in `agents/`. Claude Code is started as before.
- The Watchman, the Lamplighter and the teams can each run a different agent, set under `agents` in `settings.json`.
  `rally key` asks whose key it is when they use more than one agent that takes a key.
- `rally setup --yes` keeps the agents chosen before.
- Setup offers Codex, marked "doesn't work yet", and says why. Rally starts it with a provider that needs no OpenAI
  sign-in, such as a local model, and in a folder that Codex doesn't trust yet.
- For each agent, setup lists what Rally can't do with it. `rally status` says `NOT SENT` for messages that don't reach an
  agent, or don't wake it, where it used to say `ok`. The dashboard says so too.

Codex doesn't work yet, and Qwen Code isn't supported. Each was run on one computer, with a small local model, as a
command of the user's own.

- Codex 0.180.0 did not finish a story. Its default sandbox blocks the network, which `rally` commands need, and blocks a
  commit in a team's worktree. Its agent file has been run with the real Codex, but not with a model that answers.
- Qwen Code 0.35.1 has no agent file. It can be started as a command, without messages, resuming or prompt detection. As
  a team it finished one small story. As the Watchman it recorded a merge that it hadn't made.

### Dashboard

- A new look, in light and dark. Nothing moves when nothing changes.
- The ring of stories can be shown as a table. The browser remembers the choice, also after Rally starts again.

### Submissions

- `rally submit` reads a local commit's diff against the project's default branch, as it did for a commit on GitHub.
- A submission that changes no file, or whose commit is already on the default branch, is recorded and marked: in the
  command's output, for the Watchman, and on the dashboard.
- A refused submission ends with what to do, and the form that evidence takes in that project.

### Other commands

- `rally wait-green` waits for `local/*` checks as well as hosted ones, for 3 hours by default. It was 1 hour.

### Known faults

- **Codex may close after `rally stop` and `rally`.** A session that goes on with its earlier conversation may close at once.
  Codex 0.180.0 refuses the extra folder that Rally gives the Watchman, or Rally has no conversation ID because Codex's
  hooks weren't trusted.

### Missing

- **Changing a role's agent with a command** (`rally agent`). It takes an edit of `settings.json`, and the new agent isn't
  told what the old one was doing beyond its role and the ledger.
- **Setup for each role.** Setup asks for one agent. Enter alone takes Claude Code when none was chosen before.
- **Choosing the model.** Setup doesn't ask. Each agent uses the model in its own settings.
- **Codex's sandbox.** Setup doesn't ask whether to open the network and the project's git folders to Codex. Without both,
  its sessions can't run `rally` or commit, unless the user's own Codex settings allow it.
- **A mark on a merge that didn't happen.** `rally merge --unconfirmed` records a merge without checking it, and only the
  record's history shows that.
- **macOS.** There is no download.
