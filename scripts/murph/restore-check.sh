#!/usr/bin/env bash
# restore-check (RAL-217): prove the newest db-backup restores. See docs/murph-backups.md.
#
#   restore-check.sh
#
# It checks the newest run's SHA256SUMS, then restores every dump into a throwaway
# Postgres (initdb in a private temp dir, its own socket, no TCP), never the live
# cluster. Every table that was dumped must come back, with a row count. It writes
# DEST/restore-status.json (when, which run, the counts) and removes the scratch
# cluster either way. It exits non-zero on any failure.
#
# Settings (environment): DEST.
set -euo pipefail
umask 077

DEST=${DEST:-$HOME/.local/state/db-backups}
run=$(find "$DEST" -mindepth 1 -maxdepth 1 -type d -name '20*Z' -printf '%f\n' | sort -r | head -1)
if [ -z "$run" ]; then
	echo "restore-check: no backup in $DEST" >&2
	exit 1
fi
dir="$DEST/$run"
(cd "$dir" && sha256sum --quiet -c SHA256SUMS)

scratch=$(mktemp -d "${TMPDIR:-/tmp}/restore-check.XXXXXX")
sock="$scratch/sock"
mkdir "$sock"
cleanup() {
	pg_ctl -D "$scratch/data" -m immediate -w stop >/dev/null 2>&1 || true
	rm -rf "$scratch"
}
trap cleanup EXIT

initdb -D "$scratch/data" -U checker -A trust >/dev/null
pg_ctl -D "$scratch/data" -l "$scratch/log" -w \
	-o "-c listen_addresses= -c unix_socket_directories=$sock -c fsync=off" start >/dev/null

counts="{"
first=1
for dump in "$dir"/*.dump; do
	db=$(basename "$dump" .dump)
	createdb -h "$sock" -U checker "$db"
	pg_restore -h "$sock" -U checker -d "$db" --no-owner --no-acl --exit-on-error "$dump"
	want=$(pg_restore --list "$dump" | grep ' TABLE DATA ' | awk '{print $(NF-1)}' | sort)
	got=$(psql -h "$sock" -U checker -d "$db" -Atc "select relname from pg_stat_user_tables" | sort)
	if [ "$want" != "$got" ]; then
		echo "restore-check: $db restored tables differ: want [$want] got [$got]" >&2
		exit 1
	fi
	for t in $got; do
		n=$(psql -h "$sock" -U checker -d "$db" -Atc "select count(*) from \"$t\"")
		[ $first = 1 ] || counts="$counts,"
		first=0
		counts="$counts\"$db.$t\":$n"
	done
done
counts="$counts}"

printf '{"run":"%s","checked_at_ms":%s,"rows":%s}\n' "$run" "$(date +%s%3N)" "$counts" > "$DEST/restore-status.json.tmp"
mv "$DEST/restore-status.json.tmp" "$DEST/restore-status.json"
echo "restore-check: $run restores: $counts"
