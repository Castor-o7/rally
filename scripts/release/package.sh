#!/usr/bin/env bash
# Puts Rally's download together (RAL-273): one archive that runs from wherever it's unpacked, and the installer for it.
# usage: scripts/release/package.sh <rally-dir> <postgres-dir> <marshal-dir> <tmux-dir> <version> <out-dir>
# The folders are what the build scripts beside this one make, each with the licences of what's in it. The installer carries the archive's SHA-256, so it accepts that archive and no other.
set -euo pipefail
[ $# = 6 ] || { sed -n '2,5s/^# //p' "$0" >&2; exit 2; }
rally=$1 postgres=$2 marshal=$3 tmux=$4 version=$5 out=$6
here=$(cd "$(dirname "$0")" && pwd -P)
[[ $version =~ ^[0-9A-Za-z][0-9A-Za-z.+-]*$ ]] || { echo "package: $version can't be a version" >&2; exit 2; }
for needed in "$rally/rally" "$rally/LICENSES.rally" "$rally/LICENSES.rust-library.html" "$postgres/bin/postgres" "$postgres/LICENSE.postgresql" "$marshal/marshal-daemon" "$marshal/marshal-shim" "$marshal/LICENSES.marshal" "$marshal/LICENSES.rust-library.html" \
  "$tmux/bin/tmux" "$tmux/LICENSE.tmux" "$here/../../LICENSE"; do
  [ -f "$needed" ] || { echo "package: $needed is missing" >&2; exit 1; }
done

name=rally-$version-linux-x86_64
work=$(mktemp -d); trap 'rm -rf "${work:?}"' EXIT
top=$work/$name
mkdir -p "$top/bin" "$top/lib/rally" "$out"
install -m 755 "$rally/rally" "$top/bin/rally"
cp -R "$postgres" "$top/lib/rally/postgres"
cp -R "$marshal" "$top/lib/rally/marshal"
cp -R "$tmux" "$top/lib/rally/tmux"
cp "$rally/LICENSES.rally" "$rally/LICENSES.rust-library.html" "$rally/COMMIT" "$top/"
cp "$here/../../LICENSE" "$top/LICENSE"
install -m 755 "$here/uninstall.sh" "$top/uninstall.sh"
echo "$version" >"$top/VERSION"

# The same files give the same archive, whoever packs them and when.
archive=$out/$name.tar.gz
tar -C "$work" --sort=name --owner=0 --group=0 --numeric-owner --mtime="@${SOURCE_DATE_EPOCH:-0}" -cf - "$name" | gzip -9n >"$archive"
sha=$(sha256sum "$archive" | cut -d' ' -f1)
(cd "$out" && sha256sum "$name.tar.gz" >"$name.tar.gz.sha256")
sed -e "s/@VERSION@/$version/g" -e "s/@SHA256@/$sha/g" "$here/install.sh" >"$out/install.sh"
echo "package: $archive, $(du -h "$archive" | cut -f1), SHA-256 $sha"
