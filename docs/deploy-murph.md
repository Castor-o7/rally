# Deploying Rally on Murph

One sitting, once the operator says deploy. Setup details are in [service.md](service.md); this page is the order
of work. Murph is the host that runs Marshal's daemon, at `<murph-address>` on the LAN ([design.md](design.md)). It runs
Manjaro Linux, a rolling release, per its `/etc/os-release` as read by `vibrant-mink` on 2026-11-03.

## Before this page is used

The roadmap's "What a first deployment needs" lists what has to be on `main` first: RAL-15 (backups to a1,
with a real restore), RAL-17 (secrets kept out), RAL-6 (verification limits written down), and RAL-41, which
is to be decided before deployment. RAL-13, RAL-14, RAL-16, RAL-35, RAL-36 and RAL-39 are done. Only the
operator approves the deployment itself, directly, not through a relayed message.

## What the operator does

1. **Reserve Murph's address on the router:** a DHCP reservation of `<murph-address>` for Murph's network
   interface, so that the address in every pair code stays right.
2. **Give Rally a role and database on Murph's Postgres.** Postgres 18.6, from Manjaro's `extra` repository, is
   already running there for Marshal's daemon, as the `marshal-postgres` user unit, with no TCP listener
   (`listen_addresses` empty) and its socket in `/run/user/1000/marshal-pg` (`vibrant-mink`, 2026-11-03). So
   nothing is installed and Postgres isn't restarted, which would drop Marshal's connection. Rally connects over
   that socket:
   ```sql
   CREATE ROLE rally LOGIN PASSWORD '<a new random password>';
   CREATE DATABASE rally OWNER rally;
   GRANT pg_read_all_settings TO rally;  -- for the disk floor, which reads data_directory
   ```
   with `local rally rally scram-sha-256` in `pg_hba.conf` ahead of the `local all all peer` line, then a
   reload. Give the password to Rally's account on Murph in a file only that account can read (step 2 below),
   never in chat. Tested on a1 against a Postgres with only a Unix socket: writes, myko's replay, `check` and
   `serve` all work through `?host=<socket directory>`.
3. **Check headroom on Murph:** at least 5 GiB free under Postgres's data directory, beyond what Marshal's
   daemon needs (RAL-36 stops writes below that), and about 0.5 GiB of memory for Rally at its 64 MiB
   ledger limit (RAL-35).
4. If Rally's account should keep running after logout, allow it: `loginctl enable-linger <account>`.
5. **Say deploy**, directly.

## What the Rally team then does

1. **Build** the release binary on Murph from a named commit on `main`, and record that commit.
2. **State.** In Rally's account:
   ```bash
   mkdir -p ~/.local/state/rally && chmod 700 ~/.local/state/rally
   # The password from the operator's step 2, one line:
   install -m 600 /dev/stdin ~/.local/state/rally/db-password
   ```
   with `RALLY_STATE_DIR=~/.local/state/rally`, `RALLY_DB=postgres://rally@/rally?host=/run/user/1000/marshal-pg`,
   `RALLY_HEAD_FILE=~/.local/state/rally/ledger.head` and
   `RALLY_DB_PASSWORD_FILE=~/.local/state/rally/db-password`.
3. **Run it** as a systemd user service, so it restarts after a crash or reboot:
   ```ini
   [Service]
   Environment=RALLY_STATE_DIR=%h/.local/state/rally RALLY_DB=postgres://rally@/rally?host=/run/user/1000/marshal-pg
   Environment=RALLY_HEAD_FILE=%h/.local/state/rally/ledger.head RALLY_DB_PASSWORD_FILE=%h/.local/state/rally/db-password
   ExecStart=%h/.local/bin/rally serve --bind <murph-address>:6300
   Restart=on-failure
   [Install]
   WantedBy=default.target
   ```
   It uses the default limits (`docs/service.md`, "What's enforced"). It prints its certificate's
   fingerprint when it starts: record that too.
4. **Pair:** `rally add-machine a1 --address <murph-address>:6300 --out a1.pair`, and `rally add-machine viewer
   --read-only …` for a1's viewer. Each pair code holds a secret: move it to a1 without showing it. a1 accepts
   SSH (Remote Login is on) and Murph runs no `sshd`, so the only ways are `scp` run on Murph with the operator
   typing their a1 password, or the operator's hand; nothing an agent holds, and no settings change. Then on a1
   `rally pair < a1.pair && rm a1.pair`, and `rally --config ~/.config/rally/viewer.json pair < viewer.pair && rm
   viewer.pair`.

## The first check

1. On Murph, once the service has started: `rally check`, which reads Postgres directly. It should be `ok`, at
   record 0. Run it after the service starts, not before: the service makes the ledger on its first start, and
   `check` creates nothing, so before then it says "no ledger".
2. On a1, through the service: `rally check`, the same answer, with the fingerprint matching the one recorded.
3. One real record, from a1: Rally's own team state, `RALLY_NAME=<session> rally team-state rally working
   --story <the story in hand>`.
4. On a1: `rally check` again, and save its head somewhere other than Murph, for `rally check --expect` later
   (RAL-14). Until RAL-15's backups run, that saved head is the only copy of the chain's position off Murph.
5. On a1: the viewer with the read-only pairing, `rally --config ~/.config/rally/viewer.json web`, showing the
   ledger as checked and read-only, with Rally's own team state.

Then the trial starts as the roadmap describes: the watchman's table and Rally side by side for Rally's own
stories, with Muster's `docs/board.md` still in force.

## The first run, 2026-11-04

Done by `frosty-bear` on a1, against the service on Murph built at 230eeb2, with the a1 and backup pair codes
carried over by the operator's hand. Each step's output was read as it ran.

1. The pairing's fingerprint, `dacf1441…5b605617`, matched the one the service printed on Murph, read there by
   `hallowed-moth` and again by Lamplighter after the restart, and the one a TLS handshake from a1 showed before
   pairing. So a1 talks to the real service.
2. `rally check` through the service: ok at record 0. The first real record from a1: Rally's team state, working
   on RAL-15, record 1. `rally check` again: ok at `1:ed76b6b0…914e23b2`, saved on a1 under `~/.local/state/rally-head`.
3. `rally backup` with the read-only pairing: one record added, expect `1:ed76b6b0…914e23b2`, into a private
   directory holding `records.jsonl` and `head.json`. The same pairing's write was refused with a 403.
4. The real restore: `rally restore` into a new database on a1 (a scratch Postgres on loopback, not port 5432)
   restored to record 1; `rally check --expect 1:ed76b6b0…` on it was ok; the restored team state was record 1,
   working on RAL-15, from credential `a1` declaring `frosty-bear`. A second restore into the same database was
   refused. The service's own `check --expect` against the head saved on a1 was ok.
5. Catch-up and the overdue alert: a second backup added nothing and kept the head. With the service unreachable,
   `backup` wrote nothing and said how long ago the last backup was, and with a zero allowance said it was overdue.
6. Step 5 of the first check, run later the same day with the read-only backup pairing standing in for a viewer
   pairing: `rally web --backup-dir ~/.local/state/rally-backup` showed the ledger as read-only and checked at
   `1:ed76b6b0…`, Rally's team state, and the backup as reaching record 1 and not overdue.

Backups run by hand until the operator installs the launchd agent in `docs/service.md`, "Scheduling on a1".

## Undoing it

Stop and disable the user service. The ledger stays in Postgres and the head file stays in the state directory,
so it can be restarted or backed up later. Nothing in Marshal changes either way, since Marshal never depends on
Rally.
