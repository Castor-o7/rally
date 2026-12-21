#!/usr/bin/env bash
# Tests for db-backup.sh and restore-check.sh (RAL-217, RAL-257), on a scratch Postgres of their
# own: never the live cluster. Skips (exit 0) when Postgres's tools aren't installed.
#
#   [RALLY_TEST_BIN=target/debug/rally] [MARSHAL_TEST_BIN_DIR=DIR] scripts/murph/test_db_backup.sh
#
# RALLY_TEST_BIN, a built rally, makes the ledger cases run (CI sets it); without it they're
# skipped and say so. MARSHAL_TEST_BIN_DIR, a directory holding a built marshal-daemon and
# marshal-shim, adds a case with the real daemon; the Marshal cases otherwise use stand-ins.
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
# The restore check's scratch room: the test's own, never ~/.cache.
mkdir "$t/tmp"
export TMPDIR="$t/tmp"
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
# The restore check with no ledger to replay and no Marshal database, unless a case says so.
check() { DEST="$t/dest" RALLY_BACKUP_DIR= EXPECT_LEDGER=none MARSHAL_DB=none "$here/restore-check.sh" "$@"; }
status() { python3 -c 'import json,sys; v=json.load(open(sys.argv[1])); print(eval(sys.argv[2], {}, {"s": v}))' "$t/dest/restore-status.json" "$1"; }
# Rewrites a run's meta.json with python expression EDIT on `m`, and its sums to match, as a dump
# that held something else would have been written.
edit_meta() {
	python3 -c 'import json,sys; m=json.load(open(sys.argv[1])); exec(sys.argv[2]); json.dump(m, open(sys.argv[1], "w"))' "$1/meta.json" "$2"
	(cd "$1" && sha256sum -- *.dump meta.json > SHA256SUMS)
}

# A run writes both dumps, sums and meta, then status.json; no partial dir is left.
run_backup || fail "backup runs"
run=$(ls "$t/dest" | grep '^20.*Z$')
[ -f "$t/dest/$run/alpha.dump" ] && [ -f "$t/dest/$run/beta.dump" ] || fail "both dumps written"
(cd "$t/dest/$run" && sha256sum --quiet -c SHA256SUMS) || fail "sums match"
grep -q "\"last_ok\":\"$run\"" "$t/dest/status.json" || fail "status names the run"
grep -q ' meta.json$' "$t/dest/$run/SHA256SUMS" || fail "the sums cover meta.json"
python3 -c 'import json,sys; m=json.load(open(sys.argv[1]))["dbs"]; assert m["alpha"]["rows"] == {"events": 42} and "ledger" not in m["alpha"], m' \
	"$t/dest/$run/meta.json" || fail "meta.json has the rows the dump holds, read from the dump"
[ -z "$(find "$t/dest" -name '.*.partial')" ] || fail "no partial dir left"
ok "a run writes dumps, sums, meta and status"

# The restore check restores into its own scratch cluster and counts every table, each matching
# what the dump held.
check >/dev/null || fail "restore check passes"
[ "$(status 's["ok"]')" = True ] || fail "the status says ok"
[ "$(status 's["rows"]')" = "{'alpha.events': 42, 'beta.events': 42}" ] || fail "both restored with 42 rows"
[ "$(status 's["rows_match_the_dump"]')" = True ] || fail "the status says the counts match the dump"
[ "$(status 's["proven"]')" = "['rows']" ] || fail "the status lists what it proved: $(status 's["proven"]')"
[ "$(status '[x["what"] + ": " + x["why"] for x in s["skipped"]]')" = "['rally: EXPECT_LEDGER=none', 'marshal: MARSHAL_DB=none']" ] ||
	fail "and what it left out on purpose, and why: $(status 's["skipped"]')"
ok "the newest run restores with every row the dump held"

# A proof left out by no one's choice fails: no dump named MARSHAL_DB (a database renamed on an
# upgrade), or no dump holding Rally's ledger.
if DEST="$t/dest" RALLY_BACKUP_DIR= EXPECT_LEDGER=none "$here/restore-check.sh" >/dev/null 2>"$t/err"; then
	fail "a run with no dump named the default MARSHAL_DB is refused"
fi
grep -q "no dump is named marshal_060 (dumps: alpha beta), so Marshal's proof didn't run; set MARSHAL_DB to its database, or none to leave it out on purpose" "$t/err" ||
	fail "it says Marshal's proof didn't run: $(cat "$t/err")"
[ "$(status 's["ok"]')" = False ] || fail "a missed Marshal proof writes ok false"
if DEST="$t/dest" RALLY_BACKUP_DIR= MARSHAL_DB=none "$here/restore-check.sh" >/dev/null 2>"$t/err"; then
	fail "a run with no dump holding Rally's ledger is refused"
fi
grep -q "no dump held Rally's ledger (dumps: alpha beta), so the ledger proof didn't run; set EXPECT_LEDGER=none to leave it out on purpose" "$t/err" ||
	fail "it says the ledger proof didn't run: $(cat "$t/err")"
[ "$(status 's["ok"]')" = False ] || fail "a missed ledger proof writes ok false"
check >/dev/null || fail "with both left out on purpose it passes again"
ok "a proof that didn't run fails the check unless it was left out on purpose"

# A restore that comes back with other counts than the dump held fails.
cp -a "$t/dest/$run" "$t/run-good"
edit_meta "$t/dest/$run" 'm["dbs"]["alpha"]["rows"]["events"] = 43'
if check >/dev/null 2>"$t/err"; then fail "a count that differs from the dump's is refused"; fi
grep -q 'alpha.events: 42 rows restored, but the dump held 43' "$t/err" || fail "it says which count: $(cat "$t/err")"
[ "$(status 's["ok"]')" = False ] || fail "a failed check writes ok false"
[ "$(status 's["last_ok"]["run"]')" = "$run" ] || fail "a failed check keeps the last success"
grep -q 'dump held 43' <<< "$(status 's["failed"]')" || fail "a failed check says what failed"
rm -rf "$t/dest/$run" && cp -a "$t/run-good" "$t/dest/$run"
ok "a count that differs from the dump's fails, and the status keeps the last success"

psql -q -h "$src" -U tester -d alpha -c "create table empty (x int)"
sleep 1.1  # a run's name is its second
run_backup || fail "a run with an empty table backs up"
check >/dev/null 2>"$t/err" || fail "a table the dump held empty passes, 0 = 0: $(cat "$t/err")"
[ "$(status 's["rows"]["alpha.empty"]')" = 0 ] || fail "the status counts it as 0"
erun=$(ls "$t/dest" | grep '^20.*Z$' | sort | tail -1)
edit_meta "$t/dest/$erun" 'm["dbs"]["alpha"]["rows"]["empty"] = 5'
if check >/dev/null 2>"$t/err"; then fail "a table restored empty that the dump held rows for is refused"; fi
grep -q 'alpha.empty: 0 rows restored, but the dump held 5' "$t/err" || fail "it names the table: $(cat "$t/err")"
psql -q -h "$src" -U tester -d alpha -c "drop table empty"
rm -rf "${t:?}/dest/$erun"
ok "a table empty in the dump passes as 0 = 0, and one restored empty against the dump's rows fails"

# A run from before RAL-257, whose sums don't cover meta.json, has no counts to trust.
(cd "$t/dest/$run" && sha256sum -- *.dump > SHA256SUMS)
if check >/dev/null 2>"$t/err"; then fail "a run without counted meta is refused"; fi
grep -q 'before RAL-257' "$t/err" || fail "it says the run is too old: $(cat "$t/err")"
rm -rf "$t/dest/$run" && cp -a "$t/run-good" "$t/dest/$run"
ok "a run from before RAL-257 fails the check rather than passing unproven"

# A dump that no longer matches its sum fails the restore check.
check >/dev/null || fail "the good run passes again"
printf 'x' >> "$t/dest/$run/alpha.dump"
if check >/dev/null 2>&1; then fail "a tampered dump is refused"; fi
[ "$(status 's["ok"]')" = False ] || fail "a tampered dump writes ok false"
[ "$(status 's["last_ok"]["ok"]')" = True ] || fail "and keeps the last success"
rm -rf "$t/dest/$run" && cp -a "$t/run-good" "$t/dest/$run"
ok "a tampered dump fails the check and keeps the last success"

# Its scratch: its own folder restore-check under TMPDIR, else under ~/.cache, made 0700 and left
# empty; a TMPDIR it's given keeps its mode; an unsafe existing room is refused; and it refuses,
# before restoring, when the room has too little space.
(unset TMPDIR; HOME="$t/h" check >/dev/null 2>"$t/err") || fail "the check passes with its default room: $(cat "$t/err")"
[ "$(stat -c %a "$t/h/.cache/restore-check")" = 700 ] || fail "the default room is ~/.cache/restore-check, 0700"
[ -z "$(ls -A "$t/h/.cache/restore-check")" ] || fail "the trap empties the room: $(ls -A "$t/h/.cache/restore-check")"
mkdir -m 755 "$t/shared"
TMPDIR="$t/shared" check >/dev/null 2>"$t/err" || fail "the check passes in a 0755 TMPDIR: $(cat "$t/err")"
[ "$(stat -c %a "$t/shared")" = 755 ] || fail "the TMPDIR it was given keeps its mode, $(stat -c %a "$t/shared")"
[ "$(stat -c %a "$t/shared/restore-check")" = 700 ] && [ -z "$(ls -A "$t/shared/restore-check")" ] ||
	fail "its room is its own 0700 folder in it, left empty"
chmod 777 "$t/shared/restore-check"
if TMPDIR="$t/shared" check >/dev/null 2>"$t/err"; then fail "a room others can write is refused"; fi
grep -q "its room $t/shared/restore-check can be written by group or others (mode 777)" "$t/err" || fail "it says why: $(cat "$t/err")"
[ "$(stat -c %a "$t/shared/restore-check")" = 777 ] || fail "and never chmods it"
grep -q 'can be written by group or others' <<< "$(status 's["failed"]')" || fail "the status says why"
rmdir "$t/shared/restore-check" && ln -s "$t/shared" "$t/shared/restore-check"
if TMPDIR="$t/shared" check >/dev/null 2>"$t/err"; then fail "a room that's a symlink is refused"; fi
grep -q "isn't a plain folder" "$t/err" || fail "it says why: $(cat "$t/err")"
rm "$t/shared/restore-check"
ok "its room is its own 0700 folder, a TMPDIR keeps its mode, and an unsafe room is refused unchanged"

if ROOM_FACTOR=999999999999 check >/dev/null 2>"$t/err"; then fail "too little room is refused"; fi
grep -q "not enough room in $TMPDIR/restore-check to restore $run: .* MB free, a restore of .* needs about .* MB; set TMPDIR to a disk path with room" "$t/err" ||
	fail "it says so plainly: $(cat "$t/err")"
grep -q 'not enough room' <<< "$(status 's["failed"]')" || fail "the status says why"
[ -z "$(ls -A "$TMPDIR/restore-check")" ] || fail "a refusal leaves nothing in the room"
check >/dev/null || fail "the check passes again"
ok "too little room is refused before restoring"

# A room too deep for Postgres's socket is refused plainly, not left to pg_ctl's "could not start".
deep="$t/$(printf 'd%.0s' $(seq 1 90))"
mkdir "$deep"
if TMPDIR="$deep" check >/dev/null 2>"$t/err"; then fail "a room too deep for the socket is refused"; fi
grep -q "its room $deep/restore-check is too deep for Postgres's socket (.* bytes of a Unix socket's 107); set TMPDIR to a shorter path" "$t/err" ||
	fail "it says so plainly: $(cat "$t/err")"
grep -q 'too deep' <<< "$(status 's["failed"]')" || fail "the status says why"
ok "a room too deep for Postgres's socket is refused with a plain message"

# Marshal's database: the daemon is started on the restore, isolated, and its roster read once.
# Stand-ins here; with MARSHAL_TEST_BIN_DIR, the real binaries below.
mkdir -p "$t/fake"
cat > "$t/fake/marshal-daemon" <<'EOF'
#!/usr/bin/env bash
# The check starts it with a cleared environment, so it keeps what it saw beside itself.
here=$(dirname "$0")
env > "$here/daemon.env"
[ ! -e "$here/fails" ] || { echo "fake daemon: refusing" >&2; exit 3; }
exec sleep 300
EOF
cat > "$t/fake/marshal-shim" <<'EOF'
#!/usr/bin/env bash
sleep 0.5
[ "$1" = roster ] && echo '{"sessions":[{"session_id":"a"},{"session_id":"b"}],"refused_last_hour":[]}'
EOF
chmod +x "$t/fake/marshal-daemon" "$t/fake/marshal-shim"
marshal_check() {
	DEST="$t/dest" RALLY_BACKUP_DIR= EXPECT_LEDGER=none MARSHAL_DB=beta MARSHAL_DAEMON="$t/fake/marshal-daemon" \
		MARSHAL_SHIM="$t/fake/marshal-shim" MARSHAL_WAIT_SECS=10 "$here/restore-check.sh" "$@"
}
marshal_check >/dev/null || fail "the check passes with Marshal's daemon"
[ "$(status 's["marshal"]["roster_sessions"]')" = 2 ] || fail "the status has the roster's sessions"
[ "$(status 's["proven"]')" = "['rows', 'marshal']" ] || fail "the status lists Marshal as proven: $(status 's["proven"]')"
grep -q '^MYKO_POSTGRES_URL=host=.*/rc\.[^/]*/s dbname=beta user=checker$' "$t/fake/daemon.env" || fail "the daemon reads the restore"
grep -q '^MARSHAL_BIND=127.0.0.1:[0-9]*$' "$t/fake/daemon.env" && grep -q '^MARSHAL_HOOK_BIND=127.0.0.1:[0-9]*$' "$t/fake/daemon.env" ||
	fail "the daemon listens on loopback only"
! grep -q "^MARSHAL_BIND=127.0.0.1:6155$\|^MARSHAL_HOOK_BIND=127.0.0.1:6156$" "$t/fake/daemon.env" || fail "never the live ports"
grep -q "^HOME=$t/tmp/restore-check/rc\.[^/]*/marshal/home$" "$t/fake/daemon.env" && grep -q "^MARSHAL_STATE_DIR=$t/tmp/restore-check/rc\.[^/]*/marshal/state$" "$t/fake/daemon.env" ||
	fail "the daemon has its own home and state"
pgrep -f "$t/fake/marshal-daemon" >/dev/null && fail "the daemon is stopped afterwards"
touch "$t/fake/fails"
if marshal_check >/dev/null 2>"$t/err"; then fail "a daemon that exits fails the check"; fi
rm "$t/fake/fails"
grep -q 'marshal-daemon exited on the restored beta' "$t/err" || fail "it says the daemon exited: $(cat "$t/err")"
[ "$(status 's["ok"]')" = False ] || fail "a daemon that exits writes ok false"
ok "Marshal's daemon starts on the restore, isolated on loopback, and its roster is read"

if [ -n "${MARSHAL_TEST_BIN_DIR:-}" ]; then
	# The real daemon on the restored beta: myko makes its own table there, and the roster is empty.
	DEST="$t/dest" RALLY_BACKUP_DIR= EXPECT_LEDGER=none MARSHAL_DB=beta MARSHAL_DAEMON="$MARSHAL_TEST_BIN_DIR/marshal-daemon" \
		MARSHAL_SHIM="$MARSHAL_TEST_BIN_DIR/marshal-shim" "$here/restore-check.sh" >/dev/null 2>"$t/err" ||
		fail "the real marshal-daemon starts on the restore: $(cat "$t/err")"
	[ "$(status 's["marshal"]["daemon_started"]')" = True ] || fail "the status says the real daemon started"
	ok "the real marshal-daemon starts on the restore and its roster is read"
else
	echo "skip: the real marshal-daemon (set MARSHAL_TEST_BIN_DIR)"
fi

# Rally's ledger: the real rally replays the restored ledger to the head the dump held, and Rally's
# own backup must agree where it has that record.
if [ -n "${RALLY_TEST_BIN:-}" ]; then
	[ -x "$RALLY_TEST_BIN" ] || fail "RALLY_TEST_BIN=$RALLY_TEST_BIN isn't a binary"
	createdb -h "$src" -U tester ledger
	for story in RAL-1 RAL-2 RAL-3; do
		env -u RALLY_CONFIG -u RALLY_NAME -u RALLY_CREDENTIAL HOME="$t/home" "$RALLY_TEST_BIN" --db "host=$src user=tester dbname=ledger" \
			--head-file "$t/ledger.head" --credential a1 --as x ready "$story" >/dev/null || fail "rally writes $story"
	done
	sleep 1.1
	PGHOST="$src" PGUSER=tester DBS="ledger" DEST="$t/dest" RALLY_BACKUP_CONFIG= "$here/db-backup.sh" >/dev/null || fail "the ledger backs up"
	lrun=$(ls "$t/dest" | grep '^20.*Z$' | sort | tail -1)
	head=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1])))' "$t/ledger.head")
	python3 -c '
import json, sys
m = json.load(open(sys.argv[1]))["dbs"]["ledger"]["ledger"]
h = json.load(open(sys.argv[2]))
assert m == {"records": 3, "seq": 3, "hash": h["hash"]}, (m, h)' "$t/dest/$lrun/meta.json" "$t/ledger.head" ||
		fail "meta.json has the ledger's last record and hash, as rally's head file says ($head)"
	rcheck() { DEST="$t/dest" RALLY="$RALLY_TEST_BIN" MARSHAL_DB=none "$here/restore-check.sh" "$@"; }
	RALLY_BACKUP_DIR= rcheck >/dev/null 2>"$t/err" || fail "the restored ledger replays: $(cat "$t/err")"
	[ "$(status 's["rally"]["replayed_to"]["seq"]')" = 3 ] || fail "the status says it replayed to record 3"
	[ "$(status 's["proven"]')" = "['rows', 'rally']" ] || fail "the status lists the ledger as proven: $(status 's["proven"]')"
	grep -q "rally.second_copy: RALLY_BACKUP_DIR is empty: .*nothing ties the dump to the live ledger" <<< "$(status '"; ".join(x["what"] + ": " + x["why"] for x in s["skipped"])')" ||
		fail "an empty RALLY_BACKUP_DIR is listed as skipped: $(status 's["skipped"]')"
	ok "the real rally replays the restored ledger to the record and hash the dump held"

	# Rally's own backup, as `rally backup` writes it: the same hash passes, another or a short one fails.
	mkdir -p "$t/rb"
	hash=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["hash"])' "$t/ledger.head")
	for seq in 1 2 3; do printf '{"seq":%s,"hash":"%s","record":"x"}\n' "$seq" "$([ $seq = 3 ] && echo "$hash" || printf '%064d' "$seq")"; done > "$t/rb/records.jsonl"
	RALLY_BACKUP_DIR="$t/rb" rcheck >/dev/null 2>"$t/err" || fail "a second copy with the same hash passes: $(cat "$t/err")"
	grep -q 'same hash' <<< "$(status 's["rally"]["second_copy"]')" || fail "the status says the copies agree"
	[ "$(status '[x["what"] for x in s["skipped"]]')" = "['marshal']" ] || fail "with a second copy nothing of the ledger is skipped: $(status 's["skipped"]')"
	sed -i '3s/"hash":"[0-9a-f]*"/"hash":"'"$(printf 'f%.0s' $(seq 64))"'"/' "$t/rb/records.jsonl"
	if RALLY_BACKUP_DIR="$t/rb" rcheck >/dev/null 2>"$t/err"; then fail "a second copy with another hash is refused"; fi
	grep -q "record 3's hash is $hash in the dump, but Rally's own backup" "$t/err" || fail "it says the copies differ: $(cat "$t/err")"
	head -2 "$t/rb/records.jsonl" > "$t/rb/short" && mv "$t/rb/short" "$t/rb/records.jsonl"
	if RALLY_BACKUP_DIR="$t/rb" rcheck >/dev/null 2>"$t/err"; then fail "a second copy that stops short is refused"; fi
	grep -q 'stops at record 2' "$t/err" || fail "it says where the second copy stops: $(cat "$t/err")"
	ok "Rally's own backup must hold the same hash for the dump's last record"

	# A dump whose recorded head isn't where the restored ledger ends: rally check refuses it.
	edit_meta "$t/dest/$lrun" 'm["dbs"]["ledger"]["ledger"]["hash"] = "0" * 64'
	if RALLY_BACKUP_DIR= rcheck >/dev/null 2>"$t/err"; then fail "a ledger that doesn't reach the dump's hash is refused"; fi
	grep -q 'rally check failed on the restored ledger' "$t/err" || fail "rally check refuses it: $(cat "$t/err")"
	rm -rf "${t:?}/dest/$lrun"
	ok "a restored ledger that doesn't reach the dump's head fails the check"
else
	echo "skip: the ledger cases (set RALLY_TEST_BIN to a built rally; CI does)"
fi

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
