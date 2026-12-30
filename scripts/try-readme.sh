#!/usr/bin/env bash
# Runs the README's "Try it" block as it's written, so it can't break unnoticed (RAL-272).
# usage: scripts/try-readme.sh <rally binary>, with initdb, pg_ctl and createdb on PATH.
# Two things differ from pasting it: the binary given is used instead of a release build, and the two ports are
# free ones, since two runs can share a machine.
set -euo pipefail
bin=$(realpath "$1"); cd "$(dirname "$0")/.."
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT
mkdir "$work/bin"; ln -s "$bin" "$work/bin/rally"

block=$(awk '/^## /{on = $0 == "## Try it"} on && /^```sh$/{take = 1; next} take && /^```$/{exit} take' README.md)
clear_up=$(sed -n 's/.*To clear up: `\([^`]*\)`.*/\1/p' README.md)
start='cargo build --release --locked
export PATH="$PWD/target/release:$PATH"
'
[[ $block == "$start"* && -n $clear_up ]] || { echo "try-readme: the README's block or its clean-up isn't where this looks"; exit 1; }
block=${block#"$start"}
for port in 54330 6311; do
  [[ $block == *":$port"* ]] || { echo "try-readme: no port $port in the README's block"; exit 1; }
  free=$(python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')
  block=${block//$port/$free}
done

# -e: every command must work. -m: job control, as in the shell it's pasted into, for the clean-up's %1.
# No RALLY_ setting from outside, and an empty home, so nothing already set up can help it along.
{
  printf 'set -em\nclear_up() { set +e; %s; }\ntrap clear_up EXIT\n' "$clear_up"
  printf '%s\n' "$block"
  printf '[ "$(rally show DEMO-1 --field state)" = verified ]\nrally check | grep -q %s\necho "try-readme: ok"\n' "'\"ok\": true'"
} >"$work/try.sh"
env $(compgen -e RALLY_ | sed 's/^/-u /') HOME="$work" PATH="$work/bin:$PATH" timeout 120 bash "$work/try.sh" 2>&1 | tee "$work/out"
grep -qx "try-readme: ok" "$work/out"
