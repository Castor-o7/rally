#!/usr/bin/env bash
# Builds the tmux that Rally ships (RAL-273), from the official sources, each checked against a pinned SHA-256.
# usage: scripts/release/build-tmux.sh <out-dir> [work-dir]
# <out-dir> gets bin/tmux and the licences. libevent and ncurses are built into it, with the descriptions of common
# terminals, so it needs nothing but the system's C library.
set -euo pipefail

tmux=3.8b
tmux_sha=689bbbcd98b9c70fdca7b40227548ee4d55bf158899a29e9002bdbe011e10e88
libevent=2.1.13-stable
libevent_sha=f7e9383b8c0baa81b687e5b5eecc01beefaf1b19b64151d95ed61647fe7a315c
ncurses=6.6
ncurses_sha=355b4cbbed880b0381a04c46617b7656e362585d52e9cf84a67e2009b749ff11
# What a terminal calls itself, for a computer whose own list lacks it.
terminals=xterm-256color,xterm,tmux-256color,tmux,screen-256color,screen,linux,alacritty,foot,konsole-256color

out=${1:?usage: build-tmux.sh <out-dir> [work-dir]}
work=${2:-$(mktemp -d)}
mkdir -p "$out" "$work"; out=$(cd "$out" && pwd -P); work=$(cd "$work" && pwd -P)
[ -z "$(ls -A "$out")" ] || { echo "build-tmux: $out isn't empty" >&2; exit 1; }
jobs=${JOBS:-$( (nproc 2>/dev/null || sysctl -n hw.ncpu))}
deps=$work/deps
mkdir -p "$out/bin" "$deps"

# fetch <name> <url> <sha256>: unpacks it in $work/<name>
fetch() {
  local archive=$work/$1.tar.gz got
  [ -f "$archive" ] || curl -fsSL --retry 3 -o "$archive" "$2"
  got=$( (sha256sum "$archive" 2>/dev/null || shasum -a 256 "$archive") | cut -d' ' -f1)
  [ "$got" = "$3" ] || { echo "build-tmux: $archive has SHA-256 $got, not the pinned $3" >&2; exit 1; }
  rm -rf "${work:?}/$1"; mkdir "$work/$1"
  tar -xzf "$archive" -C "$work/$1" --strip-components=1
}
# quietly <name> <command...>: its output goes to a log, whose end is shown if it fails
quietly() {
  local log=$work/$1.log; shift
  "$@" >>"$log" 2>&1 || { tail -40 "$log" >&2; exit 1; }
}

fetch libevent "https://github.com/libevent/libevent/releases/download/release-$libevent/libevent-$libevent.tar.gz" "$libevent_sha"
fetch ncurses "https://ftp.gnu.org/gnu/ncurses/ncurses-$ncurses.tar.gz" "$ncurses_sha"
fetch tmux "https://github.com/tmux/tmux/releases/download/$tmux/tmux-$tmux.tar.gz" "$tmux_sha"

cd "$work/libevent"
quietly libevent ./configure --prefix="$deps" --disable-shared --enable-static --disable-openssl --disable-samples --disable-libevent-regress
quietly libevent make -j"$jobs" install

# The system's own terminal descriptions come first, wherever this system keeps them.
places=/etc/terminfo:/lib/terminfo:/usr/share/terminfo:/usr/lib/terminfo
common=(--prefix="$deps" --without-shared --without-debug --without-ada --without-cxx --without-cxx-binding --without-manpages
  --without-tests --enable-widec --enable-pc-files --with-pkg-config-libdir="$deps/lib/pkgconfig"
  --with-default-terminfo-dir=/usr/share/terminfo --with-terminfo-dirs="$places")
# First its own tic, which then writes the descriptions that are built in.
cd "$work/ncurses"
quietly ncurses ./configure "${common[@]}"
quietly ncurses make -j"$jobs" -C include
quietly ncurses make -j"$jobs" -C ncurses
quietly ncurses make -j"$jobs" -C progs tic infocmp
mkdir -p "$work/tools"; cp progs/tic progs/infocmp "$work/tools/"
quietly ncurses make distclean
quietly ncurses ./configure "${common[@]}" --with-fallbacks="$terminals" --with-tic-path="$work/tools/tic" --with-infocmp-path="$work/tools/infocmp"
quietly ncurses make -j"$jobs" libs
quietly ncurses make install.libs install.includes

cd "$work/tmux"
quietly tmux env PKG_CONFIG_LIBDIR="$deps/lib/pkgconfig" CPPFLAGS="-I$deps/include -I$deps/include/ncursesw" LDFLAGS="-L$deps/lib" \
  ./configure --prefix=/opt/rally-tmux --disable-utf8proc
quietly tmux make -j"$jobs"
cp tmux "$out/bin/tmux"
strip "$out/bin/tmux"
cp COPYING "$out/LICENSE.tmux"
cp "$work/libevent/LICENSE" "$out/LICENSE.libevent"
cp "$work/ncurses/COPYING" "$out/LICENSE.ncurses"
echo "$tmux" >"$out/VERSION"
echo "build-tmux: $("$out/bin/tmux" -V) in $out, $(du -sh "$out" | cut -f1)"
