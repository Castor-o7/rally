#!/usr/bin/env bash
# Checks a build of Rally's Marshal (RAL-274): it needs only the system's C library, and after being moved to another
# folder the daemon starts, the shim reaches it and joins as a session, and the daemon stops when asked.
# usage: scripts/release/test-marshal.sh <built-dir>
set -euo pipefail
built=$(cd "${1:?usage: test-marshal.sh <built-dir>}" && pwd -P)
work=$(mktemp -d /tmp/rally-marshal.XXXXXX); moved="$work/another folder"; pid=
trap '[ -z "$pid" ] || kill "$pid" 2>/dev/null || true; rm -rf "$work"' EXIT
cp -R "$built" "$moved"
for program in marshal-daemon marshal-shim; do
  needs=$(ldd "$moved/$program" | grep -vE 'linux-vdso|ld-linux|/lib(c|m|dl|rt|pthread|gcc_s)\.so' || true)
  [ -z "$needs" ] || { echo "$program needs: $needs"; exit 1; }
done
[ -s "$moved/LICENSES.marshal" ] || { echo "no licences"; exit 1; }

# Nothing from a Marshal that's already here.
while read -r name; do unset "$name"; done < <(compgen -e | grep -E '^(MARSHAL|MYKO|CLAUDE)' || true)
export HOME=$work/home XDG_CONFIG_HOME=$work/config XDG_STATE_HOME=$work/state MARSHAL_LAUNCH_SERVICE=off
mkdir -p "$HOME" "$XDG_CONFIG_HOME/marshal"
port=$((20000 + RANDOM % 20000)); hooks=$((port + 1))
echo "ws://127.0.0.1:$port" >"$XDG_CONFIG_HOME/marshal/daemon-address"
MARSHAL_BIND=127.0.0.1:$port MARSHAL_HOOK_BIND=127.0.0.1:$hooks "$moved/marshal-daemon" >"$work/daemon.log" 2>&1 &
pid=$!
# A message to the session's own id, by the tool an agent uses, has to go to the daemon and back.
id=e2e00274-0000-4000-8000-000000000274
say() { printf '%s\n' "$1"; }
{
  sleep 2
  say '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"0"}}}'
  say '{"jsonrpc":"2.0","method":"notifications/initialized"}'
  sleep 3
  say '{"jsonrpc":"2.0","id":2,"method":"resources/read","params":{"uri":"marshal://roster"}}'
  sleep 3
} | CLAUDE_CODE_SESSION_ID=$id "$moved/marshal-shim" >"$work/shim.out" 2>"$work/shim.err" || true
if ! grep '"id":2' "$work/shim.out" | grep -q "$id"; then
  echo "the session isn't on the roster"; cut -c1-600 "$work/shim.out"; tail -5 "$work/shim.err" "$work/daemon.log"; exit 1
fi
kill "$pid"; wait "$pid" || { echo "the daemon ended badly"; tail -5 "$work/daemon.log"; exit 1; }
pid=
echo "test-marshal: ok, $(cat "$moved/VERSION") from \"$moved\""
