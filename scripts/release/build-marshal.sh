#!/usr/bin/env bash
# Builds the Marshal that Rally ships (RAL-274): the daemon and the shim, from Castor-o7/marshal at a pinned commit,
# with the licences of everything in them.
# usage: scripts/release/build-marshal.sh <out-dir> [work-dir]
# Needs git, python3, a C compiler, the Rust that check-rust.sh names and what build-openssl.sh needs. OPENSSL_DIR names one already built.
set -euo pipefail

version=0.61.0
commit=507a46b8040aee330f9652532151e961cbfb2bee
repo=https://github.com/Castor-o7/marshal

here=$(cd "$(dirname "$0")" && pwd -P)
out=${1:?usage: build-marshal.sh <out-dir> [work-dir]}
work=${2:-$(mktemp -d)}
mkdir -p "$out" "$work"; out=$(cd "$out" && pwd -P); work=$(cd "$work" && pwd -P)
[ -z "$(ls -A "$out")" ] || { echo "build-marshal: $out isn't empty" >&2; exit 1; }

"$here/check-rust.sh"
if [ -z "${OPENSSL_DIR:-}" ]; then
  "$here/build-openssl.sh" "$work/openssl-static" "$work"
  export OPENSSL_DIR=$work/openssl-static
fi
export OPENSSL_STATIC=1

src=$work/marshal
[ -d "$src/.git" ] || git init -q "$src"
git -C "$src" fetch -q --depth 1 "$repo" "$commit"
git -C "$src" checkout -q --force --detach "$commit"

# Rust writes the paths of its sources into a program. These say nothing about whose computer built it.
export RUSTFLAGS="--remap-path-prefix=$work=/build --remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo"
export CARGO_TARGET_DIR=$work/target
cd "$src"
cargo build --locked --release -j"${JOBS:-6}" -p marshal-daemon -p marshal-shim
for program in marshal-daemon marshal-shim; do
  cp "$CARGO_TARGET_DIR/release/$program" "$out/"
  strip "$out/$program"
  got=$("$out/$program" --version)
  [ "$got" = "$program $version" ] || { echo "build-marshal: $program says it's \"$got\", not $version" >&2; exit 1; }
done
echo "$version $commit" >"$out/VERSION"
python3 "$here/licences.py" "$out/LICENSES.marshal" --source "$repo/tree/$commit" \
  --agpl "$here/../../LICENSE" --also "OpenSSL=$OPENSSL_DIR/LICENSE.openssl" marshal-daemon marshal-shim
echo "build-marshal: $version in $out, $(du -sh "$out" | cut -f1)"
