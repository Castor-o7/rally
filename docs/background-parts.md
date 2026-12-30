# Rally's background parts (RAL-274)

`rally` starts these itself, with nothing to install or set up, and `rally stop` ends them. `rally status` says how each
is, and `rally restart <part>` starts one again.

| Part | What it is |
|---|---|
| `database` | A Postgres of Rally's own, for the ledger and for Marshal's messages |
| `messages` | Marshal, which carries messages between the agents |
| `service` | The ledger's service |
| `viewer` | The page that shows the ledger, with a pairing that can't write |
| `digest` | Tells the Watchman what the teams record, within about a minute |
| `backups` | Copies the ledger each day |

Everything is in `~/.rally`, or the folder `RALLY_HOME` names, and only your account can open it. The database listens on
no port, only on a socket there. The others listen on this computer alone, on ports that were free, and keep them. So
Rally can run beside a Postgres, a Marshal or another Rally you already have, and touches none of them.

- `parts/`: the data, the pairings and `parts.json`, which says what's running
- `logs/`: a log for each part
- `backups/`: a folder for each day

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
carries on from the one before and is checked as it's made, so a ledger that lost records can't replace a good backup.

They're on the same disk as the ledger. Copy `~/.rally/backups` somewhere else to be safe from losing the computer. The
messages between agents aren't in them.

To read a backup, restore it into a new, empty database and check it there. With Rally running:

```sh
sockets=$(python3 -c 'import json, os; print(json.load(open(os.path.expanduser("~/.rally/parts/parts.json")))["socket_dir"])')
psql -h "$sockets" -U rally -d postgres -c 'CREATE DATABASE restored'
export RALLY_DB="postgres://rally@$(echo "$sockets" | sed 's,/,%2F,g')/restored" RALLY_HEAD_FILE=/tmp/restored.head
rally restore --from ~/.rally/backups/2026-12-30
rally check
```
