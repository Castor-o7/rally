#!/bin/sh
# Installs Rally @VERSION@ for you alone: no root, nothing outside your home folder.
#   curl -fsSL https://github.com/Castor-o7/rally/releases/download/v@VERSION@/install.sh | sh
# With a downloaded archive: sh install.sh <archive>. To undo it: sh ~/.local/share/rally/uninstall.sh
# Read to its last line before anything runs, so that half a download does nothing.
set -eu

main() {
  version='@VERSION@'
  sha256='@SHA256@'
  name=rally-$version-linux-x86_64
  url=https://github.com/Castor-o7/rally/releases/download/v$version/$name.tar.gz
  programs=$HOME/.local/share/rally
  bin=$HOME/.local/bin

  [ "$(id -u)" != 0 ] || stop "Rally runs as your own user, not as root. Run this again without sudo."
  [ "$(uname -s) $(uname -m)" = "Linux x86_64" ] || stop "this download is for Linux on x86_64, and this is $(uname -s) on $(uname -m)."
  libc=$(getconf GNU_LIBC_VERSION 2>/dev/null | cut -d' ' -f2) || libc=
  [ -n "$libc" ] || stop "Rally needs the GNU C library, and this system uses another."
  [ "$(printf '%s\n2.31\n' "$libc" | sort -V | head -n 1)" = 2.31 ] ||
    stop "Rally needs version 2.31 or later of the GNU C library, and this system has $libc."
  for tool in tar gzip sha256sum; do
    command -v "$tool" >/dev/null || stop "this needs $tool, which isn't installed."
  done
  if [ -e "$bin/rally" ] || [ -L "$bin/rally" ]; then
    case $(readlink "$bin/rally" || true) in
      "$programs"/*) ;;
      *) stop "$bin/rally is another program. Move it away, then run this again." ;;
    esac
  fi
  if [ -x "$bin/rally" ] && "$bin/rally" status --json 2>/dev/null | grep -q '"running": *true'; then
    stop "Rally is running. Type \`rally stop\`, then run this again."
  fi

  mkdir -p "$programs" "$bin"
  work=$(mktemp -d "$programs/new.XXXXXX")
  trap 'rm -rf "${work:?}"' EXIT
  trap 'exit 1' HUP INT TERM
  if [ $# -gt 0 ]; then
    archive=$1
    [ -f "$archive" ] || stop "$archive isn't a file."
  else
    archive=$work/archive
    echo "Downloading Rally $version ..."
    if command -v curl >/dev/null; then
      curl -fL --retry 3 --progress-bar -o "$archive" "$url" || stop "the download failed. Nothing was installed."
    elif command -v wget >/dev/null; then
      wget -q -O "$archive" "$url" || stop "the download failed. Nothing was installed."
    else
      stop "this needs curl or wget, and neither is installed."
    fi
  fi
  [ "$(sha256sum <"$archive" | cut -d' ' -f1)" = "$sha256" ] ||
    stop "the download isn't the one this installer was made for: its SHA-256 differs. Nothing was installed."
  tar -xzf "$archive" -C "$work" --no-same-owner
  "$work/$name/bin/rally" --version >/dev/null || stop "Rally doesn't run on this system. Nothing was installed."

  # The old one goes only when the new one is in place.
  rm -rf "$programs/old"
  [ ! -d "$programs/app" ] || mv "$programs/app" "$programs/old"
  mv "$work/$name" "$programs/app"
  rm -rf "$programs/old"
  ln -sfn "$programs/app/bin/rally" "$bin/rally"
  cp "$programs/app/uninstall.sh" "$programs/uninstall.sh"

  echo "Rally $version is installed in $programs."
  case :$PATH: in
    *":$bin:"*)
      first=$(command -v rally || true)
      if [ "$first" = "$bin/rally" ]; then
        next="Go to your project's folder and type: rally"
      else
        next="Another program called rally comes first on your PATH: $first. To start this one, type: $bin/rally"
      fi ;;
    *)
      next="Open a new terminal, go to your project's folder and type: rally"
      add_to_path ;;
  esac
  echo "Rally works with the coding agent you already use, and asks which one when it first starts."
  command -v git >/dev/null || echo "Rally also needs git, which isn't installed yet."
  echo "$next"
  echo "To remove it: sh $programs/uninstall.sh"
}

# One marked line in the file your shell reads, which uninstall.sh takes out again.
add_to_path() {
  case ${SHELL:-} in
    */fish)
      file=${XDG_CONFIG_HOME:-$HOME/.config}/fish/conf.d/rally.fish
      if [ -s "$file" ]; then
        ! grep -q "# Added by Rally's installer\$" "$file" || return 0
        echo "$bin isn't on your PATH, and $file is a file of your own, so it was left alone."
        next="Add $bin to your PATH, then go to your project's folder and type: rally"
        return 0
      fi
      mkdir -p "$(dirname "$file")"
      # Not fish_add_path, which came with fish 3.2: Ubuntu 20.04 has 3.1.
      echo "contains -- \"\$HOME/.local/bin\" \$PATH; or set -gx PATH \"\$HOME/.local/bin\" \$PATH # Added by Rally's installer" >"$file" ;;
    *)
      case ${SHELL:-} in */zsh) file=${ZDOTDIR:-$HOME}/.zshrc ;; *) file=$HOME/.bashrc ;; esac
      # shellcheck disable=SC2016
      grep -qs "# Added by Rally's installer\$" "$file" ||
        printf '\nexport PATH="$HOME/.local/bin:$PATH" # Added by Rally'"'"'s installer\n' >>"$file" ;;
  esac
  echo "Added $bin to your PATH, in $file."
}

stop() {
  echo "Rally's installer: $1" >&2
  exit 1
}

main "$@"
