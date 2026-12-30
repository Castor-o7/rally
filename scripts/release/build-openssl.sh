#!/usr/bin/env bash
# Builds the OpenSSL that Rally's and Marshal's programs link to statically (RAL-274), so they don't need the one
# version a system happens to have. From the official source, checked against a pinned SHA-256.
# usage: scripts/release/build-openssl.sh <out-dir> [work-dir]
# Then: OPENSSL_DIR=<out-dir> OPENSSL_STATIC=1 cargo build ...
set -euo pipefail

version=3.5.10
sha256=809c73022dfbda5dc7c6c6908cb838d59cbbace61c02f4e6b5cbf0b3c456ca03
export SOURCE_DATE_EPOCH=1796135111 # When 3.5.10 was packed. OpenSSL writes it in as its build date, so that every build gives the same bytes.

out=${1:?usage: build-openssl.sh <out-dir> [work-dir]}
work=${2:-$(mktemp -d)}
mkdir -p "$out" "$work"; out=$(cd "$out" && pwd -P); work=$(cd "$work" && pwd -P)
archive=$work/openssl-$version.tar.gz
[ -f "$archive" ] || curl -fsSL --retry 3 -o "$archive" \
  "https://github.com/openssl/openssl/releases/download/openssl-$version/openssl-$version.tar.gz"
got=$( (sha256sum "$archive" 2>/dev/null || shasum -a 256 "$archive") | cut -d' ' -f1)
[ "$got" = "$sha256" ] || { echo "build-openssl: $archive has SHA-256 $got, not the pinned $sha256" >&2; exit 1; }
rm -rf "$work/openssl"; mkdir "$work/openssl"
tar -xzf "$archive" -C "$work/openssl" --strip-components=1
cd "$work/openssl"
# /etc/ssl is where a system keeps the certificates it trusts.
./Configure no-shared no-module no-tests no-docs no-apps --prefix="$out" --libdir=lib --openssldir=/etc/ssl >"$work/openssl.log" 2>&1 \
  || { tail -20 "$work/openssl.log" >&2; exit 1; }
make -s -j"${JOBS:-6}" >>"$work/openssl.log" 2>&1 || { tail -40 "$work/openssl.log" >&2; exit 1; }
make -s install_dev >>"$work/openssl.log" 2>&1 || { tail -20 "$work/openssl.log" >&2; exit 1; }
cp LICENSE.txt "$out/LICENSE.openssl"
echo "build-openssl: $version in $out"
