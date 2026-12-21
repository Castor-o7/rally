#!/usr/bin/env bash
# db-backup (RAL-217): a daily dump of the databases Rally and Marshal keep on Murph's
# user Postgres (`marshal-postgres.service`, socket under $XDG_RUNTIME_DIR/marshal-pg).
# See docs/murph-backups.md.
#
#   db-backup.sh            dump, check, sum, prune
#
# Each run writes one directory, DEST/<UTC stamp>/, holding <db>.dump (pg_dump -Fc),
# meta.json and SHA256SUMS (over the dumps and meta.json), and it's renamed into place
# only once every dump has been written and read back, so a half-written run never looks
# finished. Reading a dump back counts each table's rows in it and, for a table holding
# Rally's ledger, finds its last record's number and hash; meta.json keeps both, so the
# restore check can prove a restore against what the dump held (RAL-257). Then it prunes runs older than KEEP_DAYS while always keeping the newest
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

# Reads `pg_restore --data-only -f -` and prints `"rows":{TABLE:N,...}` and, when a table holds
# Rally's ledger (myko's events table with LedgerRecord rows), `,"ledger":{"records":N,"seq":S,
# "hash":H}` for its last record. A COPY block's lines are its rows, one each: COPY's text
# format escapes a newline inside a value.
DUMP_FACTS='
import json, re, sys
def field(v):
    if v == "\\N": return None
    return re.sub(r"\\(.)", lambda m: {"n": "\n", "t": "\t", "r": "\r", "b": "\b", "f": "\f", "v": "\v"}.get(m.group(1), m.group(1)), v)
rows, ledger, table, cols = {}, None, None, []
for line in sys.stdin:
    line = line.rstrip("\n")
    if table is None:
        m = re.match(r"COPY (?:\S+\.)?(\S+) \((.*)\) FROM stdin;$", line)
        if m:
            table, cols = m.group(1).strip("\""), [c.strip().strip("\"") for c in m.group(2).split(",")]
            rows[table] = 0
        continue
    if line == "\\.":
        table = None
        continue
    rows[table] += 1
    if "item_type" in cols and "event" in cols and "id" in cols:
        v = dict(zip(cols, line.split("\t")))
        if field(v["item_type"]) == "LedgerRecord":
            item = json.loads(field(v["event"]))["item"]
            seq, row = int(item["id"]), int(v["id"])
            if ledger is None:
                ledger = {"records": 0, "seq": 0, "hash": "", "row": -1}
            ledger["records"] += 1
            if row > ledger["row"]:
                ledger.update(seq=seq, hash=item["hash"], row=row)
out = "\"rows\":" + json.dumps(rows, separators=(",", ":"), sort_keys=True)
if ledger:
    del ledger["row"]
    out += ",\"ledger\":" + json.dumps(ledger, separators=(",", ":"))
print(out)
'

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
	# What the dump holds, read back from the dump itself (RAL-257).
	held=$(pg_restore --data-only -f - "$work/$db.dump" | python3 -c "$DUMP_FACTS")
	[ $first = 1 ] || meta="$meta,"
	first=0
	meta="$meta\"$db\":{\"bytes\":$bytes,\"tables\":$tables,$held}"
done
meta="$meta}}"
printf '%s\n' "$meta" > "$work/meta.json"
(cd "$work" && sha256sum -- *.dump meta.json > SHA256SUMS)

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
