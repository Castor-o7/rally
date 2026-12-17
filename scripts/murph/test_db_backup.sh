#!/usr/bin/env bash
# Tests for db-backup.sh and restore-check.sh (RAL-217), on a scratch Postgres of their own:
# never the live cluster. Skips (exit 0) when Postgres's tools aren't installed.
#
#   scripts/murph/test_db_backup.sh
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
for tool in initdb pg_ctl pg_dump pg_restore psql createdb; do
	command -v "$tool" >/dev/null || { echo "skip: no $tool"; exit 0; }
done

t=$(mktemp -d "${TMPDIR:-/tmp}/test-db-backup.XXXXXX")
src="$t/src-sock"
mkdir "$src"
stop() { pg_ctl -D "$t/src" -m immediate -w stop >/dev/null 2>&1 || true; rm -rf "$t"; }
trap stop EXIT
initdb -D "$t/src" -U tester -A trust >/dev/null
pg_ctl -D "$t/src" -l "$t/src.log" -w -o "-c listen_addresses= -c unix_socket_directories=$src -c fsync=off" start >/dev/null
for db in alpha beta; do
	createdb -h "$src" -U tester "$db"
	psql -q -h "$src" -U tester -d "$db" -c "create table events (seq int); insert into events select generate_series(1, 42)"
done

pass=0
ok() { pass=$((pass + 1)); echo "ok $pass - $1"; }
fail() { echo "not ok - $1" >&2; exit 1; }
run_backup() { PGHOST="$src" PGUSER=tester DBS="alpha beta" DEST="$t/dest" RALLY_BACKUP_CONFIG= "$here/db-backup.sh" >/dev/null; }

# A run writes both dumps, sums and meta, then status.json; no partial dir is left.
run_backup || fail "backup runs"
run=$(ls "$t/dest" | grep '^20.*Z$')
[ -f "$t/dest/$run/alpha.dump" ] && [ -f "$t/dest/$run/beta.dump" ] || fail "both dumps written"
(cd "$t/dest/$run" && sha256sum --quiet -c SHA256SUMS) || fail "sums match"
grep -q "\"last_ok\":\"$run\"" "$t/dest/status.json" || fail "status names the run"
[ -z "$(find "$t/dest" -name '.*.partial')" ] || fail "no partial dir left"
ok "a run writes dumps, sums, meta and status"

# The restore check restores into its own scratch cluster and counts every table.
DEST="$t/dest" "$here/restore-check.sh" >/dev/null || fail "restore check passes"
grep -q '"alpha.events":42' "$t/dest/restore-status.json" || fail "alpha restored with 42 rows"
grep -q '"beta.events":42' "$t/dest/restore-status.json" || fail "beta restored with 42 rows"
ok "the newest run restores with every row"

# A dump that no longer matches its sum fails the restore check.
cp "$t/dest/restore-status.json" "$t/before.json"
printf 'x' >> "$t/dest/$run/alpha.dump"
if DEST="$t/dest" "$here/restore-check.sh" >/dev/null 2>&1; then fail "a tampered dump is refused"; fi
cmp -s "$t/before.json" "$t/dest/restore-status.json" || fail "a failed check leaves the old status"
ok "a tampered dump fails the check and keeps the last good status"

# A database that can't be dumped fails the run and keeps the last good status.
cp "$t/dest/status.json" "$t/status-before.json"
if PGHOST="$src" PGUSER=tester DBS="alpha nosuchdb" DEST="$t/dest" RALLY_BACKUP_CONFIG= "$here/db-backup.sh" >/dev/null 2>&1; then
	fail "a missing database fails the run"
fi
cmp -s "$t/status-before.json" "$t/dest/status.json" || fail "status unchanged after a failed run"
[ -z "$(find "$t/dest" -name '.*.partial')" ] || fail "a failed run leaves no partial dir"
ok "a failed run writes nothing and keeps the last good status"

# Pruning: runs older than KEEP_DAYS go, but the newest KEEP_MIN always stay.
for d in 20200101T000000Z 20200102T000000Z 20200103T000000Z 20200104T000000Z; do mkdir -p "$t/dest/$d"; done
sleep 1.1  # a run's name is its second; test 1's run may share this one
PGHOST="$src" PGUSER=tester DBS="alpha" DEST="$t/dest" KEEP_DAYS=14 KEEP_MIN=3 RALLY_BACKUP_CONFIG= "$here/db-backup.sh" >/dev/null
left=$(ls "$t/dest" | grep -c '^20.*Z$')
[ "$left" -eq 3 ] || fail "prune keeps 3 (has $left)"
[ ! -d "$t/dest/20200101T000000Z" ] || fail "the oldest run is pruned"
sleep 1.1  # a run's name is its second
PGHOST="$src" PGUSER=tester DBS="alpha" DEST="$t/dest" KEEP_DAYS=0 KEEP_MIN=5 RALLY_BACKUP_CONFIG= "$here/db-backup.sh" >/dev/null
left=$(ls "$t/dest" | grep -c '^20.*Z$')
[ "$left" -eq 4 ] || fail "KEEP_MIN holds every run when there are fewer (has $left)"
ok "pruning drops old runs and never goes below KEEP_MIN"

# A second run in the same second refuses rather than nesting inside the first.
stamp=$(date -u +%Y%m%dT%H%M%SZ)
mkdir -p "$t/dest/$stamp"
before=$(find "$t/dest/$stamp" | wc -l)
if PGHOST="$src" PGUSER=tester DBS="alpha" DEST="$t/dest" RALLY_BACKUP_CONFIG= "$here/db-backup.sh" >/dev/null 2>&1; then
	# The clock may have ticked past the planted name; then it's a plain new run.
	[ "$(date -u +%Y%m%dT%H%M%SZ)" != "$stamp" ] || fail "a run in an existing second is refused"
fi
[ "$(find "$t/dest/$stamp" | wc -l)" -eq "$before" ] || fail "nothing was moved into the existing run"
ok "a run never nests inside an existing one"

echo "all $pass passed"
