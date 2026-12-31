#!/usr/bin/env bash
# Builds the `rally` that people download (RAL-273), from this checkout's commit, with the licences of what's in it.
# usage: scripts/release/build-rally.sh <out-dir> [work-dir]
# Without the viewer's window, which would need the system's WebKitGTK: the dashboard opens in the browser instead.
# Needs git, python3, a C compiler, the Rust that check-rust.sh names and what build-openssl.sh needs. OPENSSL_DIR names one already built.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd -P)
top=$(cd "$here/../.." && pwd -P)
out=${1:?usage: build-rally.sh <out-dir> [work-dir]}
work=${2:-$(mktemp -d)}
mkdir -p "$out" "$work"; out=$(cd "$out" && pwd -P); work=$(cd "$work" && pwd -P)
[ -z "$(ls -A "$out")" ] || { echo "build-rally: $out isn't empty" >&2; exit 1; }

"$here/check-rust.sh"
if [ -z "${OPENSSL_DIR:-}" ]; then
  "$here/build-openssl.sh" "$work/openssl-static" "$work"
  export OPENSSL_DIR=$work/openssl-static
fi
export OPENSSL_STATIC=1

# A copy of the commit itself: nothing unsaved gets in, and no path of this computer's either.
commit=$(git -C "$top" rev-parse HEAD)
src=$work/rally
[ -d "$src/.git" ] || git init -q "$src"
git -C "$src" fetch -q "$top" "$commit"
git -C "$src" checkout -q --force --detach "$commit"

export RUSTFLAGS="--remap-path-prefix=$work=/build --remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo"
export CARGO_TARGET_DIR=$work/target
cd "$src"
cargo build --locked --release -j"${JOBS:-6}" --no-default-features --bin rally
cp "$CARGO_TARGET_DIR/release/rally" "$out/rally"
strip "$out/rally"
case $("$out/rally" --version) in
  *"$commit"*) ;;
  *) echo "build-rally: the program doesn't say it's $commit" >&2; exit 1 ;;
esac
echo "$commit" >"$out/COMMIT"
# licences.py reads the crates of a default build, so in this copy the default is what was built.
perl -pi -e 's/^default = \["window"\]$/default = []/' Cargo.toml
python3 "$here/licences.py" "$out/LICENSES.rally" --source "https://github.com/Castor-o7/rally/tree/$commit" \
  --agpl LICENSE --also "OpenSSL=$OPENSSL_DIR/LICENSE.openssl" rally
echo "build-rally: $commit in $out, $(du -sh "$out" | cut -f1)"
