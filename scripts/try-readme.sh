#!/usr/bin/env bash
# Runs the "Try it" block of docs/how-rally-works.md as it's written, so it can't break unnoticed (RAL-272).
# usage: scripts/try-readme.sh <rally binary>, with initdb, pg_ctl and createdb on PATH.
# Two things differ from pasting it: the binary given is used instead of a release build, and the two ports are
# free ones, since two runs can share a machine. A port can be taken between being found free and being used, so
# a run that says so is tried again on new ones, up to 3 times. A failed run prints Postgres's own log.
set -euo pipefail
bin=$(realpath "$1"); cd "$(dirname "$0")/.."
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT
mkdir "$work/bin"; ln -s "$bin" "$work/bin/rally"

block=$(awk '/^## /{on = $0 == "## Try it"} on && /^```sh$/{take = 1; next} take && /^```$/{exit} take' docs/how-rally-works.md)
clear_up=$(sed -n 's/.*To clear up: `\([^`]*\)`.*/\1/p' docs/how-rally-works.md)
start='cargo build --release --locked
export PATH="$PWD/target/release:$PATH"
'
[[ $block == "$start"* && -n $clear_up ]] || { echo "try-readme: the block or its clean-up isn't where this looks"; exit 1; }
block=${block#"$start"}
for port in 54330 6311; do
  [[ $block == *":$port"* ]] || { echo "try-readme: no port $port in the block"; exit 1; }
  # Marked first, so that a free port that holds the other's digits, as 36311 does, isn't changed too.
  block=${block//$port/@$port@}
done

try() {
  local here=$block port free
  for port in 54330 6311; do
    free=$(python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')
    here=${here//@$port@/$free}
  done
  # -e: every command must work. -m: job control, as in the shell it's pasted into, for the clean-up's %1.
  # No RALLY_ setting from outside, and an empty home, so nothing already set up can help it along.
  {
    printf 'set -em\nclear_up() {\n  [ $? = 0 ] || sed "s/^/pg.log: /" "$T/pg.log"\n  set +e; %s\n}\n' "$clear_up"
    printf 'trap clear_up EXIT\n%s\n' "$here"
    printf '[ "$(rally show DEMO-1 --field state)" = verified ]\nrally check | grep -q %s\necho "try-readme: ok"\n' "'\"ok\": true'"
  } >"$work/try.sh"
  env $(compgen -e RALLY_ | sed 's/^/-u /') HOME="$work" PATH="$work/bin:$PATH" timeout 120 bash "$work/try.sh" 2>&1 | tee "$work/out" || true
  grep -qx "try-readme: ok" "$work/out"
}

for run in 1 2 3; do
  if try; then exit 0; fi
  grep -q "Address already in use" "$work/out" || break
  echo "try-readme: a port was taken on try $run of 3"
done
exit 1
