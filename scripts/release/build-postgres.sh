#!/usr/bin/env bash
# Builds the Postgres that Rally ships (RAL-274), from the official source, checked against a pinned SHA-256.
# usage: scripts/release/build-postgres.sh <out-dir> [work-dir]
# <out-dir> gets bin/, lib/, share/ and the licence. It runs from wherever it's put: Postgres finds lib and share
# from its own programs' place, and those find libpq beside them. Only what a private, socket-only database needs is
# built: no ICU, TLS, readline or compression, so it needs nothing but the system's C library.
set -euo pipefail

version=18.7
sha256=441dfae4280cae3e0425e5f876f80559fb0731c140f1aae22b3e5a54d0411bfd

out=${1:?usage: build-postgres.sh <out-dir> [work-dir]}
work=${2:-$(mktemp -d)}
mkdir -p "$out" "$work"; out=$(cd "$out" && pwd -P); work=$(cd "$work" && pwd -P)
[ -z "$(ls -A "$out")" ] || { echo "build-postgres: $out isn't empty" >&2; exit 1; }

archive=$work/postgresql-$version.tar.bz2
[ -f "$archive" ] || curl -fsSL --retry 3 -o "$archive" \
  "https://ftp.postgresql.org/pub/source/v$version/postgresql-$version.tar.bz2"
got=$( (sha256sum "$archive" 2>/dev/null || shasum -a 256 "$archive") | cut -d' ' -f1)
[ "$got" = "$sha256" ] || { echo "build-postgres: $archive has SHA-256 $got, not the pinned $sha256" >&2; exit 1; }
rm -rf "$work/src" "$work/image"; mkdir "$work/src"
tar -xjf "$archive" -C "$work/src" --strip-components=1

cd "$work/src"
# A prefix with "postgres" in it keeps lib and share flat, as Postgres's own installer does.
prefix=/opt/rally-postgres
mac=; [ "$(uname)" = Darwin ] && mac=1
flags=()
[ -n "$mac" ] || flags+=("LDFLAGS_EX=-Wl,-rpath,'\$\$ORIGIN/../lib'")
./configure --prefix="$prefix" --disable-rpath --without-icu --without-readline --without-zlib ${flags[@]+"${flags[@]}"} >"$work/configure.log" 2>&1 \
  || { tail -20 "$work/configure.log" >&2; exit 1; }
jobs=$( (nproc 2>/dev/null || sysctl -n hw.ncpu))
make -j"$jobs" -s >"$work/make.log" 2>&1 || { tail -40 "$work/make.log" >&2; exit 1; }
make -s install DESTDIR="$work/image" >"$work/install.log" 2>&1 || { tail -20 "$work/install.log" >&2; exit 1; }

# pg_dump is for moving the data to a later major version.
from=$work/image$prefix
mkdir -p "$out/bin" "$out/lib"
for program in postgres initdb pg_ctl pg_dump; do cp "$from/bin/$program" "$out/bin/"; done
if [ -n "$mac" ]; then
  cp -P "$from"/lib/libpq*.dylib "$out/lib/"
  find "$from/lib" -maxdepth 1 -name '*.dylib' ! -name 'libpq*' ! -name 'libecpg*' ! -name 'libpgtypes*' -exec cp -P {} "$out/lib/" \;
else
  cp -P "$from"/lib/libpq.so* "$out/lib/"
fi
find "$from/lib" -maxdepth 1 -name '*.so' ! -name 'libpq*' ! -name 'libecpg*' ! -name 'libpgtypes*' -exec cp -P {} "$out/lib/" \;
cp -R "$from/share" "$out/share"
rm -rf "$out/share/doc" "$out/share/man"
cp COPYRIGHT "$out/LICENSE.postgresql"

if [ -n "$mac" ]; then
  # Point the programs at the libpq beside them. Changing a file breaks its signature, and Apple silicon won't run
  # it unsigned, so each is signed again, ad hoc.
  libpq=$(cd "$out/lib" && ls libpq.*.dylib | sort | head -1)
  for file in "$out"/bin/* "$out"/lib/*; do
    [ -L "$file" ] && continue
    # Matched in awk, not grep, which fails when a file needs none of them and so ends the script.
    otool -L "$file" | awk -v lib="$prefix/lib/" 'NR > 1 && index($1, lib) == 1 {print $1}' | while read -r old; do
      install_name_tool -change "$old" "@loader_path/../lib/$(basename "$old")" "$file"
    done
    case $file in "$out/lib/libpq"*) install_name_tool -id "@loader_path/../lib/$libpq" "$file" ;; esac
    strip -x "$file"
    codesign --force --sign - "$file" 2>"$work/codesign.log" || { cat "$work/codesign.log" >&2; exit 1; }
  done
else
  find "$out/bin" "$out/lib" -type f -exec strip --strip-unneeded {} +
fi
echo "$version" >"$out/VERSION"
echo "build-postgres: $version in $out, $(du -sh "$out" | cut -f1)"
