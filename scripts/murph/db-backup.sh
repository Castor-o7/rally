#!/usr/bin/env bash
# db-backup (RAL-217): a daily dump of the databases Rally and Marshal keep on Murph's
# user Postgres (`marshal-postgres.service`, socket under $XDG_RUNTIME_DIR/marshal-pg).
# See docs/murph-backups.md.
#
#   db-backup.sh            dump, check, sum, prune
#
# Each run writes one directory, DEST/<UTC stamp>/, holding <db>.dump (pg_dump -Fc),
# SHA256SUMS and meta.json, and it's renamed into place only once every dump has been
# written and listed back with pg_restore --list, so a half-written run never looks
# finished. Then it prunes runs older than KEEP_DAYS while always keeping the newest
# KEEP_MIN, and writes DEST/status.json: the last good run, which the health report and
# the restore check read. It exits non-zero, writing no new status, on any failure.
#
# It also pulls Rally's chain-checked backup (`rally backup --to RALLY_BACKUP_DIR`) unless
# RALLY_BACKUP_CONFIG is set empty.
#
# Settings (environment): PGHOST, DBS, DEST, KEEP_DAYS, KEEP_MIN, PGUSER, RALLY,
# RALLY_BACKUP_CONFIG, RALLY_BACKUP_DIR.
set -euo pipefail
umask 077

PGHOST=${PGHOST:-${XDG_RUNTIME_DIR:-/run/user/$(id -u)}/marshal-pg}
PGUSER=${PGUSER:-$(id -un)}
DBS=${DBS:-rally marshal_060}
DEST=${DEST:-$HOME/.local/state/db-backups}
KEEP_DAYS=${KEEP_DAYS:-14}
KEEP_MIN=${KEEP_MIN:-3}
RALLY=${RALLY:-$HOME/.local/bin/rally}
RALLY_BACKUP_CONFIG=${RALLY_BACKUP_CONFIG-$HOME/.config/rally/client.json}
RALLY_BACKUP_DIR=${RALLY_BACKUP_DIR:-$HOME/.local/state/rally-backup}
export PGHOST PGUSER

stamp=$(date -u +%Y%m%dT%H%M%SZ)
mkdir -p "$DEST"
work="$DEST/.$stamp.partial"
rm -rf "$work"
mkdir "$work"
trap 'rm -rf "$work"' EXIT

meta="{\"at\":\"$stamp\",\"host\":\"$(hostname)\",\"dbs\":{"
first=1
for db in $DBS; do
	pg_dump -Fc -f "$work/$db.dump" "$db"
	tables=$(pg_restore --list "$work/$db.dump" | grep -c ' TABLE DATA ' || true)
	if [ "$tables" -lt 1 ]; then
		echo "db-backup: $db.dump lists no table data" >&2
		exit 1
	fi
	bytes=$(stat -c %s "$work/$db.dump")
	[ $first = 1 ] || meta="$meta,"
	first=0
	meta="$meta\"$db\":{\"bytes\":$bytes,\"tables\":$tables}"
done
meta="$meta}}"
(cd "$work" && sha256sum -- *.dump > SHA256SUMS)
printf '%s\n' "$meta" > "$work/meta.json"

# Never into an existing run (two runs in one second): -T refuses rather than nesting.
if [ -e "$DEST/$stamp" ]; then
	echo "db-backup: $DEST/$stamp already exists" >&2
	exit 1
fi
mv -T "$work" "$DEST/$stamp"
trap - EXIT

# Prune: older than KEEP_DAYS, but never below the newest KEEP_MIN.
mapfile -t runs < <(find "$DEST" -mindepth 1 -maxdepth 1 -type d -name '20*Z' -printf '%f\n' | sort -r)
cutoff=$(date -u -d "-$KEEP_DAYS days" +%Y%m%dT%H%M%SZ)
for i in "${!runs[@]}"; do
	if [ "$i" -ge "$KEEP_MIN" ] && [[ "${runs[$i]}" < "$cutoff" ]]; then
		rm -rf -- "${DEST:?}/${runs[$i]}"
	fi
done

# Rally's own backup beside the dumps (RAL-15): every record as stored, pulled through the
# service and chain-checked, the form `rally replay-check --from` reads before a deploy.
rally_expect=""
if [ -n "$RALLY_BACKUP_CONFIG" ]; then
	out=$("$RALLY" --config "$RALLY_BACKUP_CONFIG" backup --to "$RALLY_BACKUP_DIR")
	rally_expect=$(printf '%s' "$out" | python3 -c 'import json,sys; print(json.load(sys.stdin)["expect"])')
fi

printf '{"last_ok":"%s","dir":"%s","at_ms":%s,"rally_backup":"%s","rally_expect":"%s"}\n' \
	"$stamp" "$DEST/$stamp" "$(date +%s%3N)" "$RALLY_BACKUP_DIR" "$rally_expect" > "$DEST/status.json.tmp"
mv "$DEST/status.json.tmp" "$DEST/status.json"
echo "db-backup: $DEST/$stamp ($DBS)"
