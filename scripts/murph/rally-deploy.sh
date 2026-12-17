#!/usr/bin/env bash
# rally-deploy (RAL-218): put a merged commit of Rally on Murph's service, with a backup first,
# a rehearsal on a scratch copy, and one root line for Josh. See docs/murph-deploy.md.
#
#   rally-deploy.sh prepare <full commit>   build, back up, replay-check, scratch serve; print the root line
#   rally-deploy.sh finish  <full commit>   after the root line: check the live service; install the client
#
# prepare refuses a commit that isn't on Castor-o7/rally main, builds it --locked in a
# throwaway worktree, and stages the binary in a private directory with its sha256. Then:
#   1. db-backup.sh: a fresh dump of rally and marshal_060, and Rally's chain-checked backup;
#   2. `<new> replay-check --from <backup> --expect SEQ:HASH`, when the new binary has it (RAL-213):
#      exit 2 means the binary is older than the ledger, 3 a record refused under its rules;
#   3. the new binary serves that dump from a scratch Postgres on loopback, with a copy of the
#      state dir, and must answer `rallies` at the dump's head and pass `check`.
# Only then does it print the line Josh runs. As root, it copies the binary to a root-owned
# rally.new, checks THAT copy's sha256 (so the user-writable staging can't be swapped between
# check and install), keeps the running binary as rally.prev, moves rally.new into place, and
# restarts. Nothing here runs as root.
#
# Settings (environment): RALLY_SRC (a clone of Castor-o7/rally, default ~/src/rally),
# STAGE (default ~/.local/state/rally-deploy), OPS (where db-backup.sh is, default beside this).
set -euo pipefail
umask 077

cmd=${1:-}
commit=${2:-}
case "$cmd" in prepare|finish) ;; *) echo "usage: $0 prepare|finish <full commit>" >&2; exit 2 ;; esac
[[ "$commit" =~ ^[0-9a-f]{40}$ ]] || { echo "rally-deploy: give the full 40-character commit" >&2; exit 2; }

RALLY_SRC=${RALLY_SRC:-$HOME/src/rally}
STAGE=${STAGE:-$HOME/.local/state/rally-deploy}
OPS=${OPS:-$(cd "$(dirname "$0")" && pwd)}
SERVICE_BIN=/usr/local/bin/rally
LIVE_STATE=${RALLY_STATE_DIR:-$HOME/.local/state/rally}
CLIENT_CONFIG=${CLIENT_CONFIG:-$HOME/.config/rally/client.json}
dir="$STAGE/$commit"
bin="$dir/rally"
say() { echo "rally-deploy: $*"; }

if [ "$cmd" = finish ]; then
	[ -f "$dir/sha256" ] || { say "nothing prepared for $commit"; exit 1; }
	sum=$(cut -d' ' -f1 "$dir/sha256")
	live=$(sha256sum "$SERVICE_BIN" | cut -d' ' -f1)
	[ "$live" = "$sum" ] || { say "$SERVICE_BIN isn't the prepared binary (sha256 $live, want $sum)"; exit 1; }
	systemctl is-active --quiet rally.service || { say "rally.service isn't active"; journalctl -u rally.service -n 20 --no-pager; exit 1; }
	"$SERVICE_BIN" --version | grep -q "$commit" || { say "the service binary doesn't report $commit"; exit 1; }
	head=$("$bin" --config "$CLIENT_CONFIG" rallies | python3 -c 'import json,sys; print(json.load(sys.stdin)["as_of"])')
	"$bin" --config "$CLIENT_CONFIG" check >/dev/null
	install -m 755 "$bin" "$HOME/.local/bin/rally.new"
	mv -f "$HOME/.local/bin/rally.new" "$HOME/.local/bin/rally"
	say "live: rally.service runs $commit, answers at $head, and its ledger checks; the client in ~/.local/bin is $commit too"
	exit 0
fi

# --- prepare ---
git -C "$RALLY_SRC" fetch -q origin
git -C "$RALLY_SRC" merge-base --is-ancestor "$commit" origin/main || { say "$commit isn't on origin/main"; exit 1; }
mkdir -p "$STAGE"
rm -rf "$dir"
mkdir -p "$dir"

src="$dir/src"
git -C "$RALLY_SRC" worktree add -q --detach "$src" "$commit"
trap 'git -C "$RALLY_SRC" worktree remove --force "$src" >/dev/null 2>&1 || true' EXIT
say "building $commit"
CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$HOME/.cache/rally-deploy-target} \
	cargo build --release --locked --manifest-path "$src/Cargo.toml" -q
cp "${CARGO_TARGET_DIR:-$HOME/.cache/rally-deploy-target}/release/rally" "$bin"
"$bin" --version | grep -q "$commit" || { say "the built binary doesn't report $commit"; exit 1; }
(cd "$dir" && sha256sum rally > sha256)
git -C "$RALLY_SRC" worktree remove --force "$src"
trap - EXIT
say "staged $bin, sha256 $(cut -d' ' -f1 "$dir/sha256")"

say "backing up"
"$OPS/db-backup.sh"
status="${DEST:-$HOME/.local/state/db-backups}/status.json"
run=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["dir"])' "$status")
expect=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["rally_expect"])' "$status")
backup=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["rally_backup"])' "$status")
[ -n "$expect" ] || { say "the backup has no Rally head to check against"; exit 1; }
say "backed up to $run; Rally's ledger at $expect"

if "$bin" replay-check --help >/dev/null 2>&1; then
	set +e
	"$bin" replay-check --from "$backup" --expect "$expect" > "$dir/replay-check.json"
	rc=$?
	set -e
	case $rc in
		0) say "replay-check: every record applies with the new binary" ;;
		2) say "replay-check: this binary is OLDER than the ledger; a swap would brick it ($dir/replay-check.json)"; exit 1 ;;
		3) say "replay-check: a record is refused under this binary's rules ($dir/replay-check.json)"; exit 1 ;;
		*) say "replay-check failed ($rc); see $dir/replay-check.json"; exit 1 ;;
	esac
else
	say "replay-check: not in this binary (before RAL-213); relying on the scratch serve"
fi

scratch=$(mktemp -d /tmp/rally-deploy.XXXXXX)
pid=""
cleanup() {
	[ -n "$pid" ] && kill "$pid" 2>/dev/null || true
	pg_ctl -D "$scratch/data" -m immediate -w stop >/dev/null 2>&1 || true
	rm -rf "$scratch"
}
trap cleanup EXIT
mkdir "$scratch/sock" "$scratch/state"
initdb -D "$scratch/data" -U rally -A trust >/dev/null
pg_ctl -D "$scratch/data" -l "$scratch/pg.log" -w \
	-o "-c listen_addresses= -c unix_socket_directories=$scratch/sock -c fsync=off" start >/dev/null
createdb -h "$scratch/sock" -U rally rally
pg_restore -h "$scratch/sock" -U rally -d rally --no-owner --no-acl --exit-on-error "$run/rally.dump"
cp -p "$LIVE_STATE"/cert.pem "$LIVE_STATE"/key.pem "$LIVE_STATE"/machines.json "$scratch/state/"
port=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')
RALLY_DB="postgres://rally@/rally?host=$scratch/sock" RALLY_HEAD_FILE="$scratch/state/ledger.head" \
	"$bin" serve --bind "127.0.0.1:$port" --state-dir "$scratch/state" > "$scratch/serve.log" 2>&1 &
pid=$!
for _ in $(seq 1 60); do
	grep -q '"listening"' "$scratch/serve.log" && break
	kill -0 "$pid" 2>/dev/null || { say "the new binary wouldn't serve the dump:"; cat "$scratch/serve.log"; exit 1; }
	sleep 0.5
done
grep -q '"listening"' "$scratch/serve.log" || { say "the scratch service never listened"; cat "$scratch/serve.log"; exit 1; }
python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); d["address"]=sys.argv[3]; json.dump(d,open(sys.argv[2],"w"))' \
	"$CLIENT_CONFIG" "$scratch/client.json" "127.0.0.1:$port"
want=$(psql -h "$scratch/sock" -U rally -d rally -Atc "select count(*) from rally_events")
got=$("$bin" --config "$scratch/client.json" rallies | python3 -c 'import json,sys; print(json.load(sys.stdin)["as_of"])')
[ "$got" = "$want" ] || { say "the scratch service answers at $got, but the dump holds $want records"; exit 1; }
# A scratch copy has no head file (the service's anchor against truncation). The first check
# computes the dump's head through the whole chain; it may fail only for the missing file.
# Seed the file from that head, then check again. Where the dump's head and Rally's own
# chain-checked backup reach the same seq, their hashes must agree.
set +e
"$bin" --config "$scratch/client.json" check > "$scratch/check1.json" 2>&1
set -e
dumphead=$(python3 - "$scratch/check1.json" <<'PY'
import json, sys
text = open(sys.argv[1]).read()
d = json.loads(text[text.index("{"):])
others = [p for p in d.get("problems", []) if p != "the head file is missing"]
if others:
    sys.exit("problems: %s" % others)
print("%d:%s" % (d["head"]["seq"], d["head"]["hash"]))
PY
) || { say "check fails on the scratch copy:"; cat "$scratch/check1.json"; exit 1; }
printf '{"seq":%s,"hash":"%s"}\n' "${dumphead%%:*}" "${dumphead#*:}" > "$scratch/state/ledger.head"
"$bin" --config "$scratch/client.json" check >/dev/null || { say "check fails on the scratch copy"; exit 1; }
if [ "${dumphead%%:*}" = "${expect%%:*}" ] && [ "$dumphead" != "$expect" ]; then
	say "the dump's head $dumphead disagrees with Rally's chain-checked backup $expect"
	exit 1
fi
say "scratch: the new binary serves the dump at $got and its ledger checks (head $dumphead)"

sum=$(cut -d' ' -f1 "$dir/sha256")
cat > "$dir/root-line" <<EOF
pkexec sh -c 'install -o root -g root -m 755 $bin $SERVICE_BIN.new && echo "$sum  $SERVICE_BIN.new" | sha256sum -c - && cp -p $SERVICE_BIN $SERVICE_BIN.prev && mv -f $SERVICE_BIN.new $SERVICE_BIN && systemctl restart rally.service && echo installed || { rm -f $SERVICE_BIN.new; exit 1; }'
EOF
cat > "$dir/rollback-line" <<EOF
pkexec sh -c 'mv -f $SERVICE_BIN.prev $SERVICE_BIN && systemctl restart rally.service && echo rolled back'
EOF
say "ready. Josh runs (as one line):"
cat "$dir/root-line"
say "then: $0 finish $commit"
say "rollback if needed: $(cat "$dir/rollback-line")"
