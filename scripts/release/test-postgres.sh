#!/usr/bin/env bash
# Checks a build of Rally's Postgres (RAL-274): it needs only the system's own libraries, and after being moved to
# another folder it makes a database, starts on a socket with no port, answers, and stops.
# usage: scripts/release/test-postgres.sh <built-dir>
set -euo pipefail
built=$(cd "${1:?usage: test-postgres.sh <built-dir>}" && pwd -P)
work=$(mktemp -d /tmp/rally-pg.XXXXXX); data=$work/data; run=$work/run
moved="$work/another folder"
trap '"$moved/bin/pg_ctl" -D "$data" -m immediate stop >/dev/null 2>&1 || true; rm -rf "$work"' EXIT
mkdir -m 700 "$run"; cp -R "$built" "$moved"
# Nothing it needs may come from the build's own folder or a Postgres already here.
unset LD_LIBRARY_PATH DYLD_LIBRARY_PATH PGDATA PGHOST PGPORT

bad=
for file in "$moved"/bin/* "$moved"/lib/*; do
  if [ "$(uname)" = Darwin ]; then
    needs=$(otool -L "$file" | awk 'NR > 1 {print $1}' | grep -vE '^(/usr/lib/|/System/|@loader_path/)' || true)
  else
    # libpq must be the one beside it; everything else, glibc's own.
    needs=$(ldd "$file" 2>/dev/null | grep -vE 'linux-vdso|ld-linux|/lib(c|m|dl|rt|pthread|resolv)\.so|statically|not a dynamic' \
      | grep -vF "$moved/bin/../lib/libpq.so" || true)
    case $file in */lib/*) needs=$(grep -v 'libpq.so.* => not found' <<<"$needs" || true) ;; esac
  fi
  [ -z "$needs" ] || { echo "$file needs: $needs"; bad=1; }
done
[ -z "$bad" ] || exit 1

"$moved/bin/initdb" -D "$data" -U rally -A trust -E UTF8 --locale-provider=builtin --locale=C.UTF-8 --no-sync >"$work/initdb.log" 2>&1 \
  || { cat "$work/initdb.log"; exit 1; }
"$moved/bin/pg_ctl" -D "$data" -l "$work/log" -w -o "-c listen_addresses='' -c unix_socket_directories='$run'" start >/dev/null \
  || { cat "$work/log"; exit 1; }
# PL/pgSQL is what the ledger's triggers are written in. pg_dump asks the running server, over libpq.
"$moved/bin/pg_dump" -h "$run" -U rally postgres >"$work/dump"
grep -q "PostgreSQL database dump complete" "$work/dump"
"$moved/bin/pg_ctl" -D "$data" -w stop >/dev/null
said=$(echo 'DO $$ BEGIN RAISE WARNING '"'plpgsql works'"'; END $$;' | "$moved/bin/postgres" --single -D "$data" postgres 2>&1)
grep -q "plpgsql works" <<<"$said" || { echo "$said"; exit 1; }
echo "test-postgres: ok, $(cat "$moved/VERSION") from \"$moved\""
