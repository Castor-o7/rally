#!/bin/sh
# Removes Rally's programs. Your ledger, settings and backups stay, unless you add --delete-data.
set -eu

main() {
  programs=$HOME/.local/share/rally
  bin=$HOME/.local/bin
  data=${RALLY_HOME:-$HOME/.rally}
  case ${1:-} in
    '' | --delete-data) ;;
    *) stop "the only option is --delete-data, which also deletes $data." ;;
  esac
  [ "${1:-}" != --delete-data ] || nothing_unsaved
  if [ -x "$programs/app/bin/rally" ] && [ -d "$data/parts" ]; then
    # First, or its background parts would be left running with nothing to stop them.
    "$programs/app/bin/rally" stop || stop "Rally didn't stop, so nothing was removed. See above for why."
  fi

  case $(readlink "$bin/rally" 2>/dev/null || true) in
    "$programs"/*) rm -f "$bin/rally" ;;
  esac
  for file in "$HOME/.bashrc" "${ZDOTDIR:-$HOME}/.zshrc"; do
    if grep -qs "# Added by Rally's installer\$" "$file"; then
      kept=$(mktemp)
      sed "/# Added by Rally's installer\$/d" "$file" >"$kept"
      # Written through, so that a linked file stays a link and keeps its permissions.
      cat "$kept" >"$file"
      rm -f "$kept"
    fi
  done
  rm -f "${XDG_CONFIG_HOME:-$HOME/.config}/fish/conf.d/rally.fish"
  rm -rf "${programs:?}/app" "${programs:?}/old" "${programs:?}/uninstall.sh"
  rmdir "$programs" 2>/dev/null || true
  echo "Rally's programs are removed."

  [ -d "$data" ] || return 0
  if [ "${1:-}" != --delete-data ]; then
    echo "Still in $data: your ledger, settings and backups, and the agents' copies of your projects, with any work not merged yet. Delete that folder if you don't want them."
  elif [ -d "$data/parts" ] || [ -f "$data/settings.json" ]; then
    rm -rf "${data:?}"
    echo "Deleted $data."
  else
    unfinished
  fi
}

# Setup never finished here, so the folder could be someone's own that RALLY_HOME names. Only the files Rally writes
# before that go, by name, and then the folders they leave empty.
unfinished() {
  if [ -d "$data/keys" ] && [ ! -L "$data/keys" ]; then
    for key in claude .claude.new other .other.new; do
      # Rally's are plain files that only you can read.
      find "$data/keys/$key" -prune -type f -perm 600 -exec rm -f {} \; 2>/dev/null || true
    done
  fi
  rm -f "$data/setup-unfinished"
  if grep -qs " Rally: " "$data/sessions/tmux.conf"; then
    rm -f "$data/sessions/tmux.conf"
    [ -s "$data/sessions/lock" ] || rm -f "$data/sessions/lock"
  fi
  rmdir "$data/keys" "$data/sessions" 2>/dev/null || true
  if rmdir "$data" 2>/dev/null; then
    echo "Deleted $data."
  else
    echo "Rally was never set up in $data, so what isn't Rally's for certain was left there:"
    ls -A "$data"
    for key in claude .claude.new other .other.new; do
      [ ! -e "$data/keys/$key" ] || echo "$data/keys/$key could be an API key you gave Rally. If it is, delete it."
    done
  fi
}

# The agents' copies of your projects are in the data too. Refuses while one holds work that is nowhere else.
nothing_unsaved() {
  unsaved=
  for copy in "$data"/worktrees/*/*/; do
    [ -e "$copy/.git" ] || continue
    # What git can't read counts as unsaved.
    changes=$(git -C "$copy" status --porcelain 2>&1 && git -C "$copy" log -1 --format=%h HEAD --not --branches --remotes --tags 2>&1) ||
      changes="can't be read"
    [ -z "$changes" ] || unsaved="$unsaved
  $copy"
  done
  [ -z "$unsaved" ] || stop "these copies of your project hold work that isn't on any branch, so nothing was removed:$unsaved
Commit what you want to keep to a branch, or delete those folders yourself. Then run this again."
}

stop() {
  echo "Rally's uninstaller: $1" >&2
  exit 1
}

main "$@"
