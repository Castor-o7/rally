# Murph's database backups (RAL-217)

Rally's ledger (`rally`) and Marshal's messages (`marshal_060`) live in one Postgres on Murph, the
user unit `marshal-postgres.service`, socket `$XDG_RUNTIME_DIR/marshal-pg`. Until RAL-217 nothing
backed them up on a schedule: the 0xF audit found marshal_060 had never been dumped, and the last
Rally dump was a month old.

## What runs

| Unit | When | Does |
|---|---|---|
| `db-backup.timer` → `db-backup.service` | daily 03:17 (and at the next boot if missed) | `scripts/murph/db-backup.sh` |
| `restore-check.timer` → `restore-check.service` | Sundays 04:17 | `scripts/murph/restore-check.sh` |

**db-backup** writes one directory per run, `~/.local/state/db-backups/<UTC stamp>/`, holding
`rally.dump` and `marshal_060.dump` (`pg_dump -Fc`), `SHA256SUMS` and `meta.json`. A run is
renamed into place only after every dump is written and reads back with `pg_restore --list`, so a
half-written run never looks finished. It keeps 14 days, but never fewer than the newest 3. It also
pulls Rally's own chain-checked backup (`rally backup --to ~/.local/state/rally-backup`, RAL-15),
which `rally replay-check --from` reads before a deploy (RAL-218). Last, it writes
`~/.local/state/db-backups/status.json` with the run and the `SEQ:HASH` Rally's backup reached.

**restore-check** checks the newest run's sums, restores every dump into a throwaway Postgres
(`initdb` in a private temp dir, its own socket, no TCP, never the live cluster), checks that every
dumped table came back, counts its rows, and writes `restore-status.json`.

Either one exits non-zero on any failure and leaves the last good status in place, so a stale
status is the alarm: the lamplighter's health report reads its age.

## Install (Josh), from a merged main, never a working tree

```sh
install -D -m 755 scripts/murph/db-backup.sh scripts/murph/restore-check.sh -t ~/.local/share/rally-ops/
install -D -m 644 deploy/murph/db-backup.{service,timer} deploy/murph/restore-check.{service,timer} -t ~/.config/systemd/user/
systemctl --user daemon-reload && systemctl --user enable --now db-backup.timer restore-check.timer
systemctl --user start db-backup.service && systemctl --user start restore-check.service   # a first run now
```

## Restoring for real

```sh
run=~/.local/state/db-backups/<stamp>
(cd "$run" && sha256sum -c SHA256SUMS)
pg_restore -h "$XDG_RUNTIME_DIR/marshal-pg" -d <db> --clean --if-exists "$run/<db>.dump"
```

Stop `rally.service` (system) and `marshal-daemon.service` (user) first, and take a dump of the
current state before overwriting it.

## Tests

`scripts/murph/test_db_backup.sh` runs both scripts against a scratch Postgres of its own: a good
run, a restore, a tampered dump, a missing database, pruning, and two runs in one second. CI runs it
in the `check` job, on GitHub and on Murph.
