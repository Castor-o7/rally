# Rally

Rally runs a team of coding agents on your project and shows you, in one place, what each is doing, what's finished,
and what needs you.

You type `rally` in your project's folder and tell one agent, the Watchman, what you'd like done. It splits the work into
small stories and starts a session for each team. When a team finishes a story, the Watchman checks it and reports to
you. Everything goes into a ledger on your computer, so you can always see what was done and how it's known.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/lantern-dark.webp">
  <img src="docs/images/lantern-light.webp" alt="Rally's dashboard: a ring of 15 stories for a cafe menu project, 8 of them checked, with four teams at work and one question waiting for you.">
</picture>

*The dashboard, with a made-up project.*

## Why Rally

The primary purpose of Rally is a more dynamic multi-agent development environment. When it comes to agent parallelism, token waste and context creep are constant worries. The messaging daemon and MCP tool, Marshal (Muster before it), and this pseudo-deterministic state ledger, Rally: together they make up my most recent attempt at being economic with token usage while maximizing development potential.

With Rally, agents have a method of reporting their current working state, and what work they have completed in relationship to a provided design roadmap. Querying the Rally service is designed to reduce token overhead on Claude Opus 5.5 and Fable 5.1 when used in tandem with Marshal's messaging MCP service.

## What you need

- **Linux on x86_64:** Ubuntu 20.04, Debian 11, or anything newer (GNU C library 2.31 or later). There's no Mac download
  yet.
- **A coding agent.** Rally works best with Claude Code, whose sessions it can wake and resume. It can start another
  agent by its own command, but you tell the Watchman yourself when something is new.
- **`git`,** and a project with at least one commit. If yours isn't a git repository, the Watchman offers to set it up.
  Say no if the folder isn't one project but holds several: [start in one of them](#every-day) instead.

Each team is a session of your agent, and so are the Watchman and the Lamplighter, on your plan or your API key. More
teams use it up faster.

## Install

**For now, use Rally only on a computer where nobody else has an account.** Another account on it could read Rally's
messages, send your agents messages of its own, and answer in your name. The next version is meant to fix that.

```sh
curl -fsSL https://github.com/Castor-o7/rally/releases/latest/download/install.sh | sh
```

It installs for you alone, in `~/.local/share/rally`, and needs no `sudo`. To update, type `rally stop` and run the same
line again. Your data stays.

## The first run

Open a new terminal, go to your project's folder and type `rally`.

1. **Answer five short questions.** Enter takes the answer shown.
2. **Your browser opens the dashboard and asks for a code.** It's in your terminal: paste it within 10 minutes, or type
   `rally view` for a new one. That browser then stays signed in for 14 days. A bookmark won't last, since the address
   changes at each start: `rally view` opens the dashboard.
3. **Press Enter in the terminal, and the Watchman opens there.** The first time in a folder, Claude Code asks whether
   you trust it. Its first choice is No, which closes it, so choose Yes if you do. If it closed, type `rally` again.
4. **Tell the Watchman what you'd like done.** It shows you a plan and starts the teams once you agree. It merges nothing
   until you've said how finished work should be merged.

Each team works in its own copy of the project, so nothing reaches your own folder until it's merged. Your agent still
asks before it does anything its own settings don't allow.

**The teams** each open a window, or all run in the background, as you chose. `rally attach team-1` shows one either way.
If a team stops to ask for a permission, the dashboard and `rally status` say it's waiting for you.

**In a terminal app Rally doesn't know,** no window opens for the teams. `rally attach team-1` shows one, and `rally view`
opens the dashboard.

**Over SSH,** the Watchman fills your terminal, so type these in a second connection. `rally attach team-1` shows a team.
`rally view --no-open` prints the dashboard's address, which opens only on the computer Rally runs on. To open it on
yours, forward the port in it: `ssh -L PORT:127.0.0.1:PORT you@computer`. Then type `rally view --no-open` again, since
an address works for one minute.

## Every day

| Type | To |
|---|---|
| `rally` | start Rally, or come back to it |
| `rally status` | see what's running |
| `rally view` | open the dashboard, while Rally is running |
| `rally attach team-1` | show one agent's session in this terminal |
| `rally setup` | change your answers, such as running the teams in the background. Sessions already open keep the old ones until `rally stop` and `rally` |
| `rally key` | add, replace or remove an API key, from the next `rally stop` and `rally` |
| `rally stop` | stop everything |
| `rally restore` | list the ledger's backups |
| `rally restore --from <name>` | go back to one of them |

**One project at a time, for now.** If you keep many projects in one folder, such as `~/src`, type `rally` in the folder
of the one you want to work on. Typed in another folder, `rally` opens the project it's already working on, and says so.
To change projects, type `rally stop`, then `rally` in the other folder. What it recorded for each is kept.

**Closing a window stops nothing.** The agents go on working, and using your plan, until you type `rally stop`. After a
stop, or when the computer has restarted, `rally` starts it again with everything it recorded.

Your ledger, settings and backups are in `~/.rally`. Rally's own programs listen on this computer only. If something
won't start, see [docs/background-parts.md](docs/background-parts.md).

## Remove

```sh
sh ~/.local/share/rally/uninstall.sh
```

This stops Rally and removes its programs. Your ledger, settings and backups stay in `~/.rally`. To delete those too, for
good, add `--delete-data`. It stops first if a team's copy of your project holds work that isn't on a branch, or files
that Git ignores, such as a `.env`, and tells you what to do.

## How it works

- **Two agents look after things.** The Watchman plans with you and checks finished work. The Lamplighter keeps Rally
  and your computer running well, so the teams don't run out of memory or disk space.
- **The ledger records every claim, submission and check,** says how each is known, and can show that it hasn't been
  rewritten.
- **Whoever did the work never verifies it.** Someone else reads it first, at an exact commit.
- **[Marshal](https://github.com/Castor-o7/marshal) carries the messages** between the agents, and wakes one when there's
  something new.
- **It all runs on your computer.** Rally's own programs listen there only.

More: [how Rally works](docs/how-rally-works.md), the [design](docs/design.md), the [dashboard](docs/web.md) and the
[background parts](docs/background-parts.md).

## Development

Rally is written in Rust. [How Rally works](docs/how-rally-works.md#development) says how to build and test it, and has a
short trial of the ledger alone. The [roadmap](docs/roadmap.md) lists the work.

## Licence

AGPL-3.0-or-later, matching [myko](https://github.com/ignition-is-go/myko), which Rally builds on. See
[LICENSE](LICENSE).
