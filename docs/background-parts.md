# Rally's background parts (RAL-274)

`rally` starts these itself, with nothing to install or set up, and `rally stop` ends them. `rally status` says how each
is, and `rally restart <part>` starts one again.

| Part | What it is |
|---|---|
| `database` | A Postgres of Rally's own, for the ledger and for Marshal's messages |
| `messages` | Marshal, which carries messages between the agents |
| `service` | The ledger's service |
| `viewer` | The page that shows the ledger. Its pairing can tick off your inbox items and record your answers, and nothing else |
| `digest` | Tells the Watchman what the teams record, within about a minute. Not every agent: see below |
| `checks` | While a rally is open, tells the Watchman every 10 minutes and the Lamplighter every 15 that a check is due, unless they haven't read the last one. Wakes the Lamplighter early when memory or disk runs short. Not every agent: see below |
| `backups` | Copies the ledger each day |

The messages from `digest` and `checks` go to an agent that can receive messages, and wake one that can be woken: see
[When your agent can't be sent messages](#when-your-agent-cant-be-sent-messages).

Everything is in `~/.rally`, or the folder `RALLY_HOME` names, and only your account can open it. The database listens on
no port, only on a socket there. The others listen on this computer alone, on ports that were free. They keep them
while they stay free, except the viewer, which takes a new one at each start. So Rally can run beside a
Postgres, a Marshal or another Rally you already have, and touches none of them.

- `parts/`: the data, the pairings and `parts.json`, which says what's running
- `logs/`: a log for each part. One that passes 5 MB is moved to `<part>.log.1`, in place of the one before, so each
  part keeps at least its last 5 MB
- `backups/`: a folder for each day

## When memory or disk runs short

`rally status` says how much memory is available and how much disk is free, where Rally's data is and where the project
is. While a rally is open, the `checks` part looks every minute and tells the Lamplighter, if its agent can be
sent messages, once per shortage:

- when less than a fifth of the memory has been available for two looks in a row
- when less than 20 GB of disk has been free for two looks in a row, or the disk would be full within the hour at its
  rate over the last 10 to 20 minutes
- when the kernel has stopped a program for lack of memory. Linux counts every program on the computer, those that
  reached a limit of their own too, and doesn't say which it was

It tells again when only half as much is left, or when it happens again after there was enough for 15 minutes. A restart
of the part doesn't start this over. It only says what it measured: Rally stops and deletes nothing by itself. On a Mac
it measures disk alone.

## When an agent needs you

Agents can run where you don't see them. When one stops at its agent's question, such as a permission, `rally status` and the
dashboard say "team-2 is waiting for you" and to type `rally attach team-2`. The `checks` part, which looks every minute,
tells the Watchman once for each. Rally never answers such a question, and keeps only its kind and the time, not its words.

If a session hasn't begun 30 seconds after Rally started it, they say that too, and that it may be asking you something, such as
to sign in or to trust the folder. Rally can't see what it asks.

It knows of a question when the agent has a hook that tells it, and its [agent file](agent-files.md) names that hook.
With Claude Code it takes about ten seconds. Codex's file names one too, which needs you to trust Rally's hooks, and
that hasn't been tried with a model that answers. It won't see:

- a team that asks something in plain text and ends its turn. Its role tells it to use the inbox instead
- anything, if your or your company's settings turn hooks off. Rally's messages don't reach the agents then either
- a question while something else on that agent's screen goes on changing

After you answer No, a team that has stopped may go on saying it's waiting for you, until you tell it what to do.

For an agent with no file, Rally can't see any of this. For one with no window, `rally status` says so, with when it was
last active.

## When your agent can't be sent messages

With an agent started by a command of your own, Rally's messages reach nobody: not the digest, not the word that a
check is due, not the warning that memory or disk runs short, not word that a team is waiting for you. The parts still
run and look. `rally status` marks them `NOT SENT` in place of `ok`, with what to ask the Watchman and the Lamplighter
yourself, and a shortage it couldn't tell. The dashboard says it too. The same mark shows for an agent that gets
messages but isn't woken by them, as Codex isn't yet.

## When the computer restarts

They keep running when you close the terminal, but not when the computer restarts. Type `rally` again.

## Which programs it runs

The ones that came with it: `lib/rally/postgres/bin` and `lib/rally/marshal`, beside the folder `rally` is in. With a
`rally` you built yourself, it's the ones on your `PATH`. `RALLY_POSTGRES_BIN` and `RALLY_MARSHAL_BIN` name other folders.

## When it won't start

- **"was made by Postgres 18, and this Rally brings Postgres 19"**: use the Rally you had before. Nothing was changed.
- **"is gone"**: the database's folder was moved or deleted. Put it back, or start again from a backup.
- **"can't run as root"**: run it as your own user, without `sudo`.

## Backups

The ledger is copied once a day while Rally runs, and at `rally stop`. The last 7 days with a backup are kept. Each one
carries on from the one before and is checked as it's made, so a ledger that lost records can't replace a good backup. If the
newest backup can't be read, the next one starts from the first record, with nothing to compare it with.

They're on the same disk as the ledger. Copy `~/.rally/backups` somewhere else to be safe from losing the computer. The
messages between agents aren't in them.

To go back to one:

```sh
rally restore                      # the backups there are
rally restore --from 2026-12-30    # the ledger as it was in that one
```

Nothing changes until the backup is restored into a new database and checked there. What you had is kept, and shows in
the list as `before-` and the time, so the same command goes back to it. If Rally can't read what you had, it's kept as a
database beside the restored one instead. These are never deleted for you.

`rally setup` never lets an agent do this unasked. Whether it asks you is then up to that agent's own settings, Claude
Code's included.

On a new computer, copy the backups into `~/.rally/backups`, or give `--from` the folder of one.
