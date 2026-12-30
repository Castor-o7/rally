#!/bin/sh
# Removes Rally's programs. Your ledger, settings and backups stay, unless you add --delete-data. That stops at files Git
# ignores in the agents' copies of your projects, unless you also add --with-ignored-files.
set -eu

main() {
  programs=$HOME/.local/share/rally
  bin=$HOME/.local/bin
  data=${RALLY_HOME:-$HOME/.rally}
  case "$*" in
    '' | --delete-data | '--delete-data --with-ignored-files') ;;
    *) stop "the only options are --delete-data, which also deletes $data, and after it --with-ignored-files, which deletes files Git ignores there too." ;;
  esac
  # What's deleted below is the folder itself, not only a link to it.
  link=
  if [ -d "$data" ]; then
    [ ! -L "${data%/}" ] || link=${data%/}
    data=$(cd "$data" && pwd -P)
  fi
  not_running_elsewhere "$@"
  if [ "${1:-}" = --delete-data ]; then
    case $(cd "$HOME" && pwd -P)/ in
      "${data%/}"/*) stop "Rally's data is in $data, which holds your whole home folder, so nothing was removed. Delete Rally's own files there yourself." ;;
    esac
    nothing_unsaved "${2:-}"
  fi
  if [ -x "$programs/app/bin/rally" ] && [ -d "$data/parts" ]; then
    # First, or its background parts would be left running with nothing to stop them.
    "$programs/app/bin/rally" stop || stop "Rally didn't stop, so nothing was removed. See above for why."
  fi

  case $(readlink "$bin/rally" 2>/dev/null || true) in
    "$programs"/*) rm -f "$bin/rally" ;;
  esac
  fish=${XDG_CONFIG_HOME:-$HOME/.config}/fish/conf.d/rally.fish
  for file in "$HOME/.bashrc" "${ZDOTDIR:-$HOME}/.zshrc" "$fish"; do
    if grep -qs "# Added by Rally's installer\$" "$file"; then
      kept=$(mktemp)
      sed "/# Added by Rally's installer\$/d" "$file" >"$kept"
      # Written through, so that a linked file stays a link and keeps its permissions.
      cat "$kept" >"$file"
      rm -f "$kept"
      # The installer made this one, so it goes unless someone added to it.
      [ "$file" != "$fish" ] || grep -q '[^[:space:]]' "$file" || rm -f "$file"
    fi
  done
  rm -rf "${programs:?}/app" "${programs:?}/old" "${programs:?}/uninstall.sh"
  rmdir "$programs" 2>/dev/null || true
  echo "Rally's programs are removed."

  if [ ! -d "$data" ]; then
    echo "There's no data in $data. If you set RALLY_HOME when you used Rally, its data is still in that folder."
  elif [ "${1:-}" != --delete-data ]; then
    echo "Still in $data: your ledger, settings and backups, and the agents' copies of your projects, with any work not merged yet. Delete that folder if you don't want them."
  elif [ -d "$data/parts" ] || [ -f "$data/settings.json" ]; then
    elsewhere=$(links_out)
    rm -rf "${data:?}" || true
    [ ! -e "$data" ] || stop "not all of $data could be deleted. See above for why. What's left is still there."
    deleted
    [ -z "$elsewhere" ] || echo "Not deleted, since Rally's data only had links to them:$elsewhere"
  else
    unfinished
  fi
}

deleted() {
  if [ -n "$link" ]; then
    rm -f "$link"
    echo "Deleted $data, and $link, which was a link to it."
  else
    echo "Deleted $data."
  fi
}

# What links in the data lead to outside it, such as a ledger kept on another disk. The agents' copies are left out:
# links there are the project's.
links_out() {
  find "$data" -path "$data/worktrees/*" -prune -o -type l -print | while IFS= read -r found; do
    to=$(readlink -f "$found") || continue
    case $to in "$data"/*) continue ;; esac
    [ ! -e "$to" ] || printf '\n  %s' "$to"
  done
}

# Rally keeps running if its programs go first, and only its own data folder says how to stop it. So this looks for one
# that runs from these programs with another folder, which is what happens when RALLY_HOME was set then and isn't now.
not_running_elsewhere() {
  from=$(cd "$programs" 2>/dev/null && pwd -P) || return 0
  for process in /proc/[0-9]*; do
    case $(readlink "$process/exe" 2>/dev/null || true) in "$from"/*) ;; *) continue ;; esac
    home=$(tr '\0' '\n' 2>/dev/null <"$process/environ" | sed -n 's/^RALLY_HOME=//p' | head -n 1) || continue
    [ -n "$home" ] && [ -d "$home/parts" ] || continue
    [ "$(cd "$home" && pwd -P)" != "$data" ] || continue
    stop "Rally is running with its data in $home, and this looked in $data, so nothing was removed. For the one that's running, type:
  RALLY_HOME='$home' sh '$programs/uninstall.sh'${1:+ $*}"
  done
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
    deleted
  else
    echo "Rally was never set up in $data, so what isn't Rally's for certain was left there:"
    ls -A "$data"
    for key in claude .claude.new other .other.new; do
      [ ! -e "$data/keys/$key" ] || echo "$data/keys/$key could be an API key you gave Rally. If it is, delete it."
    done
  fi
}

# The agents' copies of your projects are in the data too. Refuses while one holds work that is nowhere else, and names
# what Git ignores there, such as a .env, unless it's told to go on.
nothing_unsaved() {
  unsaved=
  ignored=
  for copy in "$data"/worktrees/*/*/; do
    [ -e "$copy/.git" ] || continue
    # What git can't read counts as unsaved.
    changes=$(git -C "$copy" status --porcelain --ignored --untracked-files=normal --ignore-submodules=none 2>&1 && git -C "$copy" log -1 --format=%h HEAD --not --branches --remotes --tags 2>&1) ||
      changes="can't be read"
    # A folder with nothing but ignored files is one line here, so target/ or node_modules/ doesn't bury the rest.
    here=$(printf '%s\n' "$changes" | sed -n 's/^!! /    /p')
    [ -z "$here" ] || ignored="$ignored
  $copy
$here"
    changes=$(printf '%s\n' "$changes" | sed '/^!! /d')
    [ -z "$changes" ] || unsaved="$unsaved
  $copy"
  done
  [ -z "$unsaved" ] || stop "these copies of your project hold work that isn't on any branch, so nothing was removed:$unsaved
Commit what you want to keep to a branch, or delete those folders yourself. Then run this again."
  [ -z "$ignored" ] || [ "$1" = --with-ignored-files ] || stop "Git ignores these in the agents' copies of your project, so they may be nowhere else, and nothing was removed:$ignored
Copy what you want to keep, such as a .env. To delete all of them with the rest, type:
  ${RALLY_HOME:+RALLY_HOME='$RALLY_HOME' }sh '$programs/uninstall.sh' --delete-data --with-ignored-files"
}

stop() {
  echo "Rally's uninstaller: $1" >&2
  exit 1
}

main "$@"
