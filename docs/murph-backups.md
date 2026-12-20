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
`rally.dump` and `marshal_060.dump` (`pg_dump -Fc`), `meta.json` and `SHA256SUMS` (over the dumps
and `meta.json`). A run is renamed into place only after every dump is written and read back, so
a half-written run never looks finished. Reading a dump back counts each table's rows in it and,
for Rally's ledger, finds its last record's number and hash; `meta.json` keeps both, as what the
dump held (RAL-257). It keeps 14 days, but never fewer than the newest 3. It also
pulls Rally's own chain-checked backup (`rally backup --to ~/.local/state/rally-backup`, RAL-15),
which `rally replay-check --from` reads before a deploy (RAL-218). Last, it writes
`~/.local/state/db-backups/status.json` with the run and the `SEQ:HASH` Rally's backup reached.

**restore-check** checks the newest run's sums, restores every dump into a throwaway Postgres
(`initdb` in a private temp dir, its own socket, no TCP, never the live cluster), and then proves
the restore against what the dump held (RAL-257):

- **Counts:** every dumped table came back, with the row count `meta.json` recorded from the dump,
  and none is empty.
- **Rally's ledger:** the installed `rally` checks the restored database read-only (`rally --db …
  check --expect SEQ:HASH`): every record chains and replays under this build, up to the record and
  hash the dump held. Rally's own backup (`~/.local/state/rally-backup`, pulled through the service
  the same night) must hold the same hash for that record: two copies, made different ways, agree.
- **Marshal's data:** the installed `marshal-daemon` starts on the restored `marshal_060`, plain,
  on free loopback ports with its own home, config and state (so no hook or client on Murph reaches
  it), and `marshal-shim roster` reads its roster once; the daemon must still be up after.

Its scratch goes in its own folder, `restore-check`, under `TMPDIR`, else under `~/.cache`. That's a disk
path, since `/tmp` on Murph is a 16 G RAM-backed tmpfs that other work fills (93% on 12-20). It makes that
folder 0700 when absent and empties it when done. It never changes the mode of a folder it didn't make, and
it refuses an existing one that isn't a plain folder of this user's or that group or others can write. It also
refuses a room so deep that Postgres's socket inside it would pass a Unix socket's 107 bytes (the room's path
plus 26). Before
restoring, it refuses with a plain message when there's too little room there: 64 MiB plus `ROOM_FACTOR`
(40) times the dumps' size. A restore measured on 12-20 grew the cluster by 25 times its dumps' size.

It writes `restore-status.json` either way: `"ok":true` with what was proven (the counts, the
record and hash the ledger replayed to and with which `rally`, the second copy's agreement, the
roster's session count and which daemon), or `"ok":false` with `failed` (what failed), what was
proven before it, and `last_ok`, the last success.

db-backup exits non-zero on any failure and leaves the last good `status.json` in place, so its
alarm is a stale status. Nothing reads either file yet but a deploy's prepare step; the
lamplighter's health report is to (YGG-83). A run made before RAL-257 has no counts in its
`meta.json` and fails the restore check rather than passing unproven.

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
run, a restore, a count that differs from the dump's, an empty table, a run from before RAL-257, a
tampered dump, Marshal's daemon (stand-ins, and the real binaries with `MARSHAL_TEST_BIN_DIR`), a
real ledger replayed with `RALLY_TEST_BIN` and compared with a second copy that agrees, differs or
stops short, a missing database, pruning, and two runs in one second. CI runs it in the `check`
job, on GitHub and on Murph, with the rally it built as `RALLY_TEST_BIN`.
