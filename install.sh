#!/usr/bin/env bash
# amux bootstrap installer (served from amux.io): gets the source and runs the
# real installer, ./install.sh, which builds the server and starts it.
#
#   curl -fsSL https://amux.io/install.sh | bash
#
#   AMUX_CHECKOUT   where the source goes          (default: ~/Dev/amux)
#   AMUX_YES=1      answer yes to every question   (unattended installs)
set -euo pipefail

REPO_URL="${AMUX_REPO_URL:-https://github.com/mixpeek/amux}"
DEST="${AMUX_CHECKOUT:-$HOME/Dev/amux}"

die() { echo "$*" >&2; exit 1; }

# This script arrives on stdin, so questions go to the terminal itself.
can_ask() { { [[ -t 1 || -t 2 ]] && : < /dev/tty > /dev/tty; } 2>/dev/null; }
ask() { # <question>; default yes, and no when there is nobody to ask
  local reply=""
  [ "${AMUX_YES:-}" != 1 ] || return 0
  can_ask || return 1
  printf '%s [Y/n] ' "$1" > /dev/tty
  read -r reply < /dev/tty || reply=n
  case "$reply" in ''|y|Y|yes|Yes|YES) return 0 ;; *) return 1 ;; esac
}

need_git() {
  if [ "$(uname -s)" = Darwin ]; then
    # /usr/bin/git exists on every Mac, and only opens a dialog until these are
    # installed, so `command -v git` proves nothing here.
    if ! xcode-select -p >/dev/null 2>&1; then
      echo "amux needs Apple's Command Line Tools (git, a compiler and python3)."
      if ask "Open Apple's installer for them now?"; then xcode-select --install >/dev/null 2>&1 || true; fi
      die "When Apple's installer finishes, run this command again. (To open it yourself: xcode-select --install)"
    fi
    return 0
  fi
  command -v git >/dev/null 2>&1 && return 0
  local sudo="" cmd=""
  [ "$(id -u)" = 0 ] || sudo="sudo "
  if command -v apt-get >/dev/null 2>&1; then cmd="${sudo}apt-get update && ${sudo}apt-get install -y git build-essential python3"
  elif command -v dnf >/dev/null 2>&1; then cmd="${sudo}dnf install -y git gcc gcc-c++ make python3"
  elif command -v pacman >/dev/null 2>&1; then cmd="${sudo}pacman -S --needed --noconfirm git base-devel python"
  elif command -v zypper >/dev/null 2>&1; then cmd="${sudo}zypper install -y git gcc gcc-c++ make python3"
  else die "git is required. Install it with your package manager, then run this command again."; fi
  echo "amux needs git, a C compiler and python3:"
  echo "  $cmd"
  ask "Run that now?" || die "Run it, then run this command again."
  if can_ask; then bash -c "$cmd" < /dev/tty; else bash -c "$cmd" < /dev/null; fi \
    || die "That command failed. Fix what it reports, then run this command again."
}

# The full history is 740 MB and the website is most of the files, and an install
# uses neither. A blobless clone has every commit and fetches file contents when
# they are read, so updating, `git log` and contributing all still work.
get_source() {
  local tmp="$DEST.partial.$$"
  mkdir -p "$(dirname "$DEST")"
  # Cloned beside $DEST and moved into place: a download that stops half way must
  # not leave a folder the next run takes for a finished checkout.
  trap 'rm -rf -- "${tmp:?}"' EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM
  echo "Downloading amux to $DEST ..."
  if git clone --filter=blob:none --no-checkout "$REPO_URL" "$tmp" \
     && git -C "$tmp" sparse-checkout set --no-cone '/*' '!/site/' 2>/dev/null \
     && git -C "$tmp" checkout --progress main; then
    echo "The website's files (site/) are left out. To get them: git -C \"$DEST\" sparse-checkout disable"
  else
    # An old git, or a server without partial clone.
    rm -rf -- "${tmp:?}"
    git clone "$REPO_URL" "$tmp" || die "Could not download $REPO_URL. Check your connection and run this command again."
  fi
  if [ -d "$DEST" ]; then rmdir "$DEST"; fi   # only ever an empty folder: checked by main
  mv "$tmp" "$DEST"
  trap - EXIT INT TERM
}

# An existing checkout may hold your own commits or edits. Never move it without
# asking: fetch (which changes no file), say how far behind it is, and offer the
# fast-forward only where nothing can be lost.
use_existing() {
  local behind dirty
  echo "Using existing checkout at $DEST. Nothing in it is changed unless you say yes."
  if ! GIT_TERMINAL_PROMPT=0 git -C "$DEST" fetch --quiet origin main 2>/dev/null; then
    echo "Could not fetch origin/main to check whether it is current. To update: git -C \"$DEST\" pull --ff-only"
    return 0
  fi
  behind=$(git -C "$DEST" rev-list --count HEAD..origin/main 2>/dev/null || echo "?")
  [ "$behind" != 0 ] || return 0
  dirty=$(git -C "$DEST" status --porcelain --untracked-files=no 2>/dev/null || echo "?")
  echo "It is $behind commit(s) behind origin/main."
  if [ -z "$dirty" ] && [ "$(git -C "$DEST" symbolic-ref --short -q HEAD || true)" = main ] \
     && git -C "$DEST" merge-base --is-ancestor HEAD origin/main 2>/dev/null \
     && ask "It has no changes of yours. Update it first?"; then
    git -C "$DEST" merge --quiet --ff-only origin/main && { echo "Updated."; return 0; }
  fi
  echo "To update it first:"
  if [ -n "$dirty" ]; then echo "  it has uncommitted changes: commit or stash them, then"; fi
  echo "  git -C \"$DEST\" pull --ff-only"
  echo "and run this installer again. Once installed, the builder keeps the server on the newest main commit that passed CI by itself."
}

# Everything runs from here, so a download cut off half way runs nothing.
main() {
  need_git
  if [ -e "$DEST/.git" ]; then
    use_existing
  elif [ -e "$DEST" ] && [ -n "$(ls -A "$DEST" 2>/dev/null)" ]; then
    die "$DEST exists and is not an amux checkout. Move it, or choose another place: curl -fsSL https://amux.io/install.sh | AMUX_CHECKOUT=~/amux bash"
  else
    get_source
  fi
  cd "$DEST"
  exec ./install.sh
}
main "$@"
