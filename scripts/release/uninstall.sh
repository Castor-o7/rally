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
  if [ -x "$programs/app/bin/rally" ] && [ -d "$data" ]; then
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
    echo "Your ledger, settings and backups are still in $data. Delete that folder if you don't want them."
  elif [ -d "$data/parts" ] || [ -f "$data/settings.json" ]; then
    rm -rf "${data:?}"
    echo "Deleted $data."
  else
    stop "$data doesn't look like Rally's folder, so it was left alone."
  fi
}

stop() {
  echo "Rally's uninstaller: $1" >&2
  exit 1
}

main "$@"
