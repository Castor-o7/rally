#!/usr/bin/env bash
# Tries Rally's download (RAL-273) as a newcomer would, on a clean system: install, start, begin, stop, start again, remove.
# usage: scripts/release/test-package.sh <package-out-dir> [image]...
# Needs Docker. Everything is real but Claude Code, which is a stand-in. The containers go when it ends.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd -P)
if [ "${1:-}" != --inside ]; then
  out=$(cd "${1:?usage: test-package.sh <package-out-dir> [image]...}" && pwd -P); shift
  base=public.ecr.aws/docker/library
  [ $# -gt 0 ] || set -- $base/ubuntu:20.04 $base/ubuntu:24.04 $base/debian:12-slim $base/fedora:43 $base/archlinux:latest
  failed=0
  for image; do
    echo "== $image"
    docker run --rm --init --network host --memory 3g --memory-swap 3g -v "$here:/s:ro" -v "$out:/p:ro" "$image" bash -c '
      set -e
      if command -v apt-get >/dev/null; then (apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq git procps zsh fish) >/tmp/log 2>&1
      elif command -v pacman >/dev/null; then pacman -Sy --noconfirm --needed git procps-ng zsh fish >/tmp/log 2>&1
      else dnf -y -q install git procps-ng zsh fish >/tmp/log 2>&1; fi || { tail /tmp/log; exit 1; }
      sh /p/install.sh /p/rally-*.tar.gz 2>&1 | grep -q "not as root" || { echo "it let root install it"; exit 1; }
      # Unpacked by hand, rally itself refuses root too, before it asks or makes anything.
      mkdir /root/r; tar -xzf /p/rally-*.tar.gz -C /root/r --strip-components=1
      screen() { /root/r/lib/rally/tmux/bin/tmux -f /dev/null -S /root/s "$@"; }
      screen new-session -d -x 120 -y 20 "/root/r/bin/rally; sleep 60"
      for _ in $(seq 40); do screen capture-pane -p | grep -q "run as root" && break; sleep .25; done
      screen capture-pane -p | grep -q "run as root" && [ ! -e /root/.rally ] || { echo "rally ran as root:"; screen capture-pane -p; exit 1; }
      screen kill-server
      useradd -m -s /bin/bash newcomer
      su - newcomer -c "bash /s/test-package.sh --inside"
      # Too long a home for a socket: 104 bytes is the most a path to one can have on some systems.
      long=/home/$(printf "a-long-folder-name-%.0s" 1 2 3 4 5 6)
      useradd -m -d "$long" -s /bin/bash faraway
      echo "-- a home of ${#long} characters"
      su - faraway -c "bash /s/test-package.sh --inside"' || { echo "FAILED on $image"; failed=1; }
  done
  exit $failed
fi

fail() { echo "FAILED: $*" >&2; exit 1; }
wait_for() { local what=$1; shift; for _ in $(seq 120); do "$@" >/dev/null 2>&1 && return; sleep .5; done; tmux_outer capture-pane -p >&2 || true; fail "$what"; }
archive=$(ls /p/rally-*.tar.gz)
tmux_outer() { "$HOME/.local/share/rally/app/lib/rally/tmux/bin/tmux" -f /dev/null -S "/tmp/outer-$USER.sock" "$@"; }
# refused <words> <archive>: the installer stops, and says that
refused() { local said; ! said=$(sh /p/install.sh "$2" 2>&1) && [[ $said == *"$1"* ]] || { echo "$said"; return 1; }; }
# A new terminal: what the person's own shell finds.
new_shell() { env -i HOME="$HOME" USER="$USER" SHELL=/bin/bash TERM=xterm-256color PATH=/usr/local/bin:/usr/bin:/bin bash -ic "$1" 2>/dev/null; }

cp "$HOME/.bashrc" "$HOME/bashrc.before" 2>/dev/null || : >"$HOME/bashrc.before"
(cat "$archive"; echo) >"$HOME/changed.tar.gz"
refused "SHA-256 differs" "$HOME/changed.tar.gz" || fail "it took a changed archive"
[ ! -e "$HOME/.local/bin/rally" ] || fail "a refused archive left something behind"
sh /p/install.sh "$archive"
sh /p/install.sh "$archive" >/dev/null || fail "installing it again"
[ "$(grep -c "Added by Rally's installer" "$HOME/.bashrc")" -le 1 ] || fail "the PATH line is there twice"
for shell in zsh fish; do
  mkdir -p "$HOME/for-$shell"
  env HOME="$HOME/for-$shell" SHELL="$(command -v $shell)" sh /p/install.sh "$archive" >/dev/null
  env -i HOME="$HOME/for-$shell" TERM=xterm-256color PATH=/usr/local/bin:/usr/bin:/bin "$shell" -ic 'command -v rally' 2>/dev/null |
    grep -q "for-$shell/.local/bin/rally" || fail "a new $shell doesn't find rally"
  env HOME="$HOME/for-$shell" sh "$HOME/for-$shell/.local/share/rally/uninstall.sh" >/dev/null
  left=$(find "$HOME/for-$shell" -type f -exec grep -ls "Rally's installer" {} + || true)
  [ -z "$left" ] || fail "removing it left its line in $left"
done
new_shell 'command -v rally' | grep -q "$HOME/.local/bin/rally" || fail "a new terminal doesn't find rally"

mkdir -p "$HOME/.claude/projects/p" "$HOME/app"
cat >"$HOME/.local/bin/claude" <<'C'
#!/bin/sh
case "$1 $2" in "--version "*) echo "1 (stand-in)"; exit ;; "auth status") echo '{"loggedIn": true}'; exit ;; esac
last=
for word in "$@"; do [ "$last" = --session-id ] && : >"$HOME/.claude/projects/p/$word.jsonl"; last=$word; done
echo "$RALLY_AGENT $(rally check | grep -c '"ok": true') $*" >>"$HOME/started"
exec sleep 600
C
chmod +x "$HOME/.local/bin/claude"
cd "$HOME/app"
git init -q .
git -c user.name=n -c user.email=n@localhost commit -q --allow-empty -m first
export PATH=$HOME/.local/bin:$PATH
tmux_outer new-session -d -s o -x 120 -y 40 -c "$HOME/app" rally
for question in Lamplighter "How many teams" "without asking"; do
  wait_for "the question about $question" sh -c "'$HOME/.local/share/rally/app/lib/rally/tmux/bin/tmux' -S '/tmp/outer-$USER.sock' capture-pane -p | grep -q '$question'"
  tmux_outer send-keys Enter
done
wait_for "the Lamplighter's start" grep -q '^lamplighter 1 ' "$HOME/started"
rally status
rally status | grep -q 'NOT OK' && fail "a part isn't well"
rally begin --name First --project APP --teams 2 >/dev/null
wait_for "two teams" sh -c "[ \$(grep -c '^team-[12] 1 ' '$HOME/started') = 2 ]"
pids=$(grep -oE '"pid": *[0-9]+' "$HOME/.rally/parts/parts.json" | grep -oE '[0-9]+')
[ "$(echo "$pids" | wc -l)" = 6 ] || fail "there should be six parts: $pids"
rally stop
for pid in $pids; do ! ps -o pid=,stat=,args= -p "$pid" || fail "process $pid is still running"; done
tmux_outer kill-server 2>/dev/null || true
tmux_outer new-session -d -s o -x 120 -y 40 -c "$HOME/app" rally
wait_for "the second start" sh -c "[ \$(grep -c -- --resume '$HOME/started') = 2 ]"
rally rallies | grep -q '"First"' || fail "the ledger forgot the rally"
refused "Rally is running" "$archive" || fail "it replaced a running Rally"

# Removed while it runs: it stops first, and keeps the data.
sh "$HOME/.local/share/rally/uninstall.sh"
tmux_outer kill-server 2>/dev/null || true
! pgrep -u "$USER" -f 'rally|postgres|marshal' | grep -vx "$$" | grep -q . || { pgrep -u "$USER" -af 'rally|postgres|marshal'; fail "something still runs"; }
[ ! -e "$HOME/.local/bin/rally" ] && [ ! -e "$HOME/.local/share/rally" ] || fail "programs are left"
[ -d "$HOME/.rally/parts" ] || fail "the data went too"
[ "$(grep -v '^$' "$HOME/bashrc.before")" = "$(grep -v '^$' "$HOME/.bashrc")" ] || fail ".bashrc isn't as it was"
sh /p/install.sh "$archive" >/dev/null
sh "$HOME/.local/share/rally/uninstall.sh" --delete-data
[ ! -e "$HOME/.rally" ] || fail "--delete-data left the data"
echo "passed"
