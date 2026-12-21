#!/usr/bin/env bash
# restore-check (RAL-217, RAL-257): prove the newest db-backup restores, and that what comes
# back is what the dump held. See docs/murph-backups.md.
#
#   restore-check.sh
#
# It checks the newest run's SHA256SUMS (the dumps and meta.json), then restores every dump into
# a throwaway Postgres (initdb in a private temp dir, its own socket, no TCP), never the live
# cluster. Then, against the restore:
#   - every table that was dumped is back, with the row count db-backup read from the dump
#     (meta.json): a table the dump held empty comes back empty, 0 = 0;
#   - Rally's ledger: the installed `rally` checks the restored database read-only (`check
#     --expect`): every record chains and replays under this build, up to the record and hash the
#     dump held. That proves the restore is the dump, not that the dump is the live ledger: the
#     head it's checked against was read from the same dump. Only the second copy ties it to the
#     live ledger: when Rally's own backup (RALLY_BACKUP_DIR, pulled through the service the same
#     night) has that record, its hash must be the same, two copies made different ways agreeing;
#   - Marshal's data: the installed `marshal-daemon` starts on the restored database, on free
#     loopback ports with its own state, config and home, and `marshal-shim roster` reads its
#     roster once.
# Each proof is required unless it's turned off on purpose: a run in which no dump held Rally's
# ledger fails unless EXPECT_LEDGER=none, and one with no dump named MARSHAL_DB fails unless
# MARSHAL_DB=none (a renamed database after an upgrade must not pass unproven). A success lists
# what it proved under `proven` and what was left out on purpose, and why, under `skipped`; an
# empty RALLY_BACKUP_DIR is listed there too, since then nothing ties the dump to the live ledger.
# Its scratch goes in ROOM, its own folder `restore-check` under TMPDIR, else under ~/.cache (a disk
# path, since /tmp is a RAM-backed tmpfs on Murph that other work fills). It makes ROOM 0700 when
# it's absent and never changes the mode of a folder it didn't make: an existing ROOM that isn't a
# plain folder of this user's, or that group or others can write, is refused. The trap empties it. Before
# restoring it refuses, with a plain message, when ROOM has less free space than a restore needs:
# 64 MiB for the cluster plus ROOM_FACTOR (40) times the dumps' size. A restore measured 12-20 grew
# the cluster by 25 times its dumps' compressed size, on a 41 MB empty cluster.
# It writes DEST/restore-status.json either way: `"ok":true` with what was proven, or
# `"ok":false` with what failed and the last success under `last_ok`. It removes the scratch
# cluster and stops the daemon it started either way, and exits non-zero on any failure.
#
# Settings (environment): DEST, TMPDIR, ROOM_FACTOR, RALLY, EXPECT_LEDGER (none: no ledger
# proof), RALLY_BACKUP_DIR (empty: no second copy to compare), MARSHAL_DB (none: no Marshal proof),
# MARSHAL_DAEMON, MARSHAL_SHIM, MARSHAL_WAIT_SECS.
set -euo pipefail
umask 077

DEST=${DEST:-$HOME/.local/state/db-backups}
RALLY=${RALLY:-$HOME/.local/bin/rally}
EXPECT_LEDGER=${EXPECT_LEDGER:-yes}
RALLY_BACKUP_DIR=${RALLY_BACKUP_DIR-$HOME/.local/state/rally-backup}
MARSHAL_DB=${MARSHAL_DB:-marshal_060}
MARSHAL_DAEMON=${MARSHAL_DAEMON:-$HOME/.cargo/bin/marshal-daemon}
MARSHAL_SHIM=${MARSHAL_SHIM:-$HOME/.cargo/bin/marshal-shim}
MARSHAL_WAIT_SECS=${MARSHAL_WAIT_SECS:-120}
ROOM=${TMPDIR:-$HOME/.cache}/restore-check
ROOM_FACTOR=${ROOM_FACTOR:-40}

run=""
stage="making its room"
reason=""
scratch=""
daemon_pid=""
proven=""
ledger_proven=""
marshal_proven=""
skipped=""

die() {
	reason="$*"
	echo "restore-check: $reason" >&2
	exit 1
}

# One proven fact: a name and a JSON value.
prove() { printf '%s\t%s\n' "$1" "$2" >> "$proven"; }
# One proof left out on purpose: what, and why, for the status's `skipped`.
skip() { skipped="$skipped${skipped:+,}{\"what\":$(quote "$1"),\"why\":$(quote "$2")}"; }

# A JSON string of its argument.
quote() { python3 -c 'import json,sys; print(json.dumps(sys.argv[1]))' "$1"; }

# The status, written atomically, on success and on failure alike.
write_status() {
	STATUS_OK=$1 STATUS_RUN=$run STATUS_REASON=${reason:-"$stage failed"} STATUS_PROVEN=$proven \
		STATUS_FILE="$DEST/restore-status.json" python3 -c '
import json, os, time
path, ok = os.environ["STATUS_FILE"], os.environ["STATUS_OK"] == "1"
status = {"ok": ok, "run": os.environ["STATUS_RUN"] or None, "checked_at_ms": int(time.time() * 1000)}
proven = {}
if os.environ["STATUS_PROVEN"]:
    with open(os.environ["STATUS_PROVEN"]) as lines:
        for line in lines:
            if line.strip():
                key, value = line.rstrip("\n").split("\t", 1)
                proven[key] = json.loads(value)
if ok:
    status.update(proven)
else:
    status["failed"] = os.environ["STATUS_REASON"]
    status["proven_before_it"] = proven
    try:
        with open(path) as f:
            before = json.load(f)
        # The last success: the old status if it was one (one from before RAL-257 has no "ok"),
        # else the success it kept.
        status["last_ok"] = before if before.get("ok", True) else before.get("last_ok")
    except (OSError, ValueError):
        status["last_ok"] = None
tmp = path + ".tmp"
with open(tmp, "w") as f:
    json.dump(status, f, separators=(",", ":"))
    f.write("\n")
os.replace(tmp, path)
'
}

finish() {
	local code=$?
	trap - EXIT
	if [ -n "$daemon_pid" ]; then
		kill "$daemon_pid" 2>/dev/null || true
		wait "$daemon_pid" 2>/dev/null || true
	fi
	if [ -n "$scratch" ]; then
		pg_ctl -D "$scratch/data" -m immediate -w stop >/dev/null 2>&1 || true
		rm -rf "$scratch"
	fi
	if [ -d "$DEST" ]; then
		if [ "$code" = 0 ]; then write_status 1; else write_status 0 || true; fi
	fi
	[ -z "$proven" ] || rm -f "$proven"
	exit "$code"
}
trap finish EXIT

# Its own room: made 0700 when absent; an existing one is checked, never chmod'ed.
if [ ! -e "$ROOM" ] && [ ! -L "$ROOM" ]; then
	mkdir -p "$(dirname "$ROOM")"
	mkdir -m 700 "$ROOM" 2>/dev/null || [ -d "$ROOM" ] || die "can't make its room $ROOM"
fi
[ -d "$ROOM" ] && [ ! -L "$ROOM" ] || die "its room $ROOM isn't a plain folder"
read -r room_uid room_mode <<< "$(stat -c '%u %a' "$ROOM")"
[ "$room_uid" = "$(id -u)" ] || die "its room $ROOM isn't this user's (owner uid $room_uid)"
(( (8#$room_mode & 8#022) == 0 )) ||
	die "its room $ROOM can be written by group or others (mode $room_mode); make it 0700, or set TMPDIR elsewhere"
export TMPDIR=$ROOM
proven=$(mktemp "$ROOM/proven.XXXXXX")

[ -d "$DEST" ] || die "no backup directory $DEST"
run=$(find "$DEST" -mindepth 1 -maxdepth 1 -type d -name '20*Z' -printf '%f\n' | sort -r | head -1)
[ -n "$run" ] || die "no backup in $DEST"
dir="$DEST/$run"

stage="checking the sums"
(cd "$dir" && sha256sum --quiet -c SHA256SUMS) || die "$run: the files don't match SHA256SUMS"
grep -q ' meta.json$' "$dir/SHA256SUMS" ||
	die "$run: its sums don't cover meta.json (a run from before RAL-257), so there are no counts to trust"

# What the dump held, as db-backup read it back from the dump (RAL-257): a JSON value, or nothing.
held() {
	python3 -c '
import json, sys
v = json.load(open(sys.argv[1]))["dbs"][sys.argv[2]].get(sys.argv[3])
print("" if v is None else json.dumps(v))' "$dir/meta.json" "$1" "$2"
}
# A field of a JSON object.
get() { python3 -c 'import json,sys; v=json.loads(sys.argv[1]).get(sys.argv[2], ""); print(v)' "$1" "$2"; }

stage="checking for room"
dumps=$(cat "$dir"/*.dump | wc -c)
need=$((64 * 1024 * 1024 + ROOM_FACTOR * dumps))
free=$(df -P -B1 "$ROOM" | awk 'NR == 2 {print $4}')
[ "$free" -ge "$need" ] ||
	die "not enough room in $ROOM to restore $run: $((free / 1048576)) MB free, a restore of $((dumps / 1048576)) MB of dumps needs about $((need / 1048576)) MB; set TMPDIR to a disk path with room"
# Postgres's socket, ROOM/rc.XXXXXX/s/.s.PGSQL.5432, must fit a Unix socket's 107 bytes.
socket_len=$((${#ROOM} + 26))
[ "$socket_len" -le 107 ] ||
	die "its room $ROOM is too deep for Postgres's socket ($socket_len bytes of a Unix socket's 107); set TMPDIR to a shorter path"

stage="starting a scratch Postgres"
scratch=$(mktemp -d "$ROOM/rc.XXXXXX")
sock="$scratch/s"
mkdir "$sock"
initdb -D "$scratch/data" -U checker -A trust >/dev/null
pg_ctl -D "$scratch/data" -l "$scratch/log" -w \
	-o "-c listen_addresses= -c unix_socket_directories=$sock -c fsync=off" start >/dev/null

counts="{"
first=1
for dump in "$dir"/*.dump; do
	db=$(basename "$dump" .dump)
	stage="restoring $db"
	createdb -h "$sock" -U checker "$db"
	pg_restore -h "$sock" -U checker -d "$db" --no-owner --no-acl --exit-on-error "$dump" ||
		die "$db: pg_restore failed"
	want=$(pg_restore --list "$dump" | grep ' TABLE DATA ' | awk '{print $(NF-1)}' | sort)
	got=$(psql -h "$sock" -U checker -d "$db" -Atc "select relname from pg_stat_user_tables" | sort)
	[ "$want" = "$got" ] || die "$db restored tables differ: want [$want] got [$got]"

	stage="counting $db"
	rows=$(held "$db" rows)
	[ -n "$rows" ] || die "$db: meta.json has no row counts for it"
	for t in $got; do
		n=$(psql -h "$sock" -U checker -d "$db" -Atc "select count(*) from \"$t\"")
		expected=$(get "$rows" "$t")
		[ -n "$expected" ] || die "$db.$t: the dump's counts don't name it"
		[ "$n" = "$expected" ] || die "$db.$t: $n rows restored, but the dump held $expected"
		[ $first = 1 ] || counts="$counts,"
		first=0
		counts="$counts\"$db.$t\":$n"
	done

	ledger=$(held "$db" ledger)
	if [ -n "$ledger" ]; then
		stage="checking Rally's ledger in $db"
		seq=$(get "$ledger" seq)
		hash=$(get "$ledger" hash)
		[ -x "$RALLY" ] || die "no rally binary at $RALLY to check the ledger with"
		printf '{"seq":%s,"hash":"%s"}\n' "$seq" "$hash" > "$scratch/$db.head"
		# Read-only: with --db, `check` opens the store without the writer and replays in memory.
		"$RALLY" --db "host=$sock user=checker dbname=$db" --head-file "$scratch/$db.head" \
			check --expect "$seq:$hash" > "$scratch/$db.check" 2>&1 ||
			die "$db: rally check failed on the restored ledger: $(tail -c 600 "$scratch/$db.check" | tr '\n' ' ')"
		python3 -c '
import json, sys
text = open(sys.argv[1]).read()
v = json.loads(text[text.index("{"):])
sys.exit(0 if v.get("ok") is True and v["head"] == {"seq": int(sys.argv[2]), "hash": sys.argv[3]} else 1)' \
			"$scratch/$db.check" "$seq" "$hash" ||
			die "$db: rally check didn't say ok at $seq:$hash: $(tail -c 600 "$scratch/$db.check" | tr '\n' ' ')"
		second=$(quote "not compared: RALLY_BACKUP_DIR is empty")
		[ -n "$RALLY_BACKUP_DIR" ] || skip "rally.second_copy" \
			"RALLY_BACKUP_DIR is empty: the restore is proven to be the dump, and nothing ties the dump to the live ledger"
		if [ -n "$RALLY_BACKUP_DIR" ]; then
			# The second copy: Rally's own backup, pulled through the service, holds the same hash.
			stage="comparing $db with Rally's own backup"
			found=$(python3 -c '
import json, sys
seq, last = int(sys.argv[2]), 0
with open(sys.argv[1] + "/records.jsonl") as lines:
    for line in lines:
        r = json.loads(line)
        last = r["seq"]
        if last == seq:
            print(r["hash"])
            sys.exit(0)
print("stops at record %d" % last)' "$RALLY_BACKUP_DIR" "$seq") ||
				die "$db: Rally's own backup in $RALLY_BACKUP_DIR can't be read"
			[ "$found" = "$hash" ] ||
				die "$db: record $seq's hash is $hash in the dump, but Rally's own backup in $RALLY_BACKUP_DIR $( [ ${#found} = 64 ] && echo "has $found" || echo "$found")"
			second=$(quote "record $seq has the same hash in $RALLY_BACKUP_DIR")
		fi
		ledger_proven=$db
		prove rally "{\"db\":\"$db\",\"replayed_to\":{\"seq\":$seq,\"hash\":\"$hash\"},\"rally_sha256\":\"$(sha256sum "$RALLY" | cut -c1-64)\",\"second_copy\":$second}"
	fi

	if [ "$db" = "$MARSHAL_DB" ]; then
		stage="starting Marshal's daemon on $db"
		[ -x "$MARSHAL_DAEMON" ] && [ -x "$MARSHAL_SHIM" ] ||
			die "no marshal-daemon or marshal-shim at $MARSHAL_DAEMON / $MARSHAL_SHIM"
		read -r ws hook myko <<< "$(python3 -c '
import socket
held = [socket.socket() for _ in range(3)]
for s in held:
    s.bind(("127.0.0.1", 0))
print(" ".join(str(s.getsockname()[1]) for s in held))')"
		mkdir -p "$scratch/marshal/home" "$scratch/marshal/config" "$scratch/marshal/state"
		# Its own home, config and state, plain mode, loopback ports nothing else on this machine
		# uses (so no hook or client reaches it), and the restored database on the scratch socket.
		env -i PATH="$PATH" HOME="$scratch/marshal/home" XDG_CONFIG_HOME="$scratch/marshal/config" \
			MARSHAL_STATE_DIR="$scratch/marshal/state" MARSHAL_TLS=0 \
			MARSHAL_BIND="127.0.0.1:$ws" MARSHAL_HOOK_BIND="127.0.0.1:$hook" MARSHAL_MYKO_BIND="127.0.0.1:$myko" \
			MYKO_POSTGRES_URL="host=$sock dbname=$db user=checker" RUST_LOG=warn \
			"$MARSHAL_DAEMON" > "$scratch/marshal.log" 2>&1 &
		daemon_pid=$!
		stage="reading the roster of Marshal's daemon on $db"
		sessions=""
		deadline=$((SECONDS + MARSHAL_WAIT_SECS))
		while [ -z "$sessions" ] && [ $SECONDS -lt "$deadline" ]; do
			kill -0 "$daemon_pid" 2>/dev/null ||
				die "marshal-daemon exited on the restored $db: $(tail -c 600 "$scratch/marshal.log" | tr '\n' ' ')"
			sessions=$(env -i PATH="$PATH" HOME="$scratch/marshal/home" XDG_CONFIG_HOME="$scratch/marshal/config" \
				MARSHAL_DAEMON_ADDRESS="ws://127.0.0.1:$ws" "$MARSHAL_SHIM" roster 2>/dev/null |
				python3 -c 'import json,sys; print(len(json.load(sys.stdin)["sessions"]))' 2>/dev/null) || sessions=""
			[ -n "$sessions" ] || sleep 1
		done
		[ -n "$sessions" ] || die "marshal-daemon on the restored $db gave no roster within ${MARSHAL_WAIT_SECS}s"
		# Still up once its roster is read: a daemon that answers and then dies hasn't proven it runs.
		sleep 1
		kill -0 "$daemon_pid" 2>/dev/null ||
			die "marshal-daemon exited on the restored $db after its roster: $(tail -c 600 "$scratch/marshal.log" | tr '\n' ' ')"
		kill "$daemon_pid" 2>/dev/null || true
		wait "$daemon_pid" 2>/dev/null || true
		daemon_pid=""
		marshal_proven=$db
		prove marshal "{\"db\":\"$db\",\"daemon_started\":true,\"roster_sessions\":$sessions,\"daemon_sha256\":\"$(sha256sum "$MARSHAL_DAEMON" | cut -c1-64)\"}"
	fi
done
counts="$counts}"
prove rows "$counts"
prove rows_match_the_dump true

# Every proof ran, or was turned off on purpose: a skip nobody asked for is a failure.
stage="checking every proof ran"
dbs=$(cd "$dir" && ls -- *.dump | sed 's/\.dump$//' | tr '\n' ' ')
if [ -z "$ledger_proven" ]; then
	[ "$EXPECT_LEDGER" = none ] ||
		die "$run: no dump held Rally's ledger (dumps: ${dbs% }), so the ledger proof didn't run; set EXPECT_LEDGER=none to leave it out on purpose"
	skip rally "EXPECT_LEDGER=none"
fi
if [ -z "$marshal_proven" ]; then
	[ "$MARSHAL_DB" = none ] ||
		die "$run: no dump is named $MARSHAL_DB (dumps: ${dbs% }), so Marshal's proof didn't run; set MARSHAL_DB to its database, or none to leave it out on purpose"
	skip marshal "MARSHAL_DB=none"
fi
prove proven "$(python3 -c 'import json,sys; print(json.dumps(sys.argv[1:]))' rows ${ledger_proven:+rally} ${marshal_proven:+marshal})"
prove skipped "[$skipped]"
stage="done"
echo "restore-check: $run restores, every count matching the dump: $counts"
