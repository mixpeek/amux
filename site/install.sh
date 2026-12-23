#!/usr/bin/env bash
# amux bootstrap installer (served from amux.io) — clones the repo and runs
# the real installer, ./install.sh, which builds the Rust server and installs
# the launchd agents. The old Python-symlink install this file used to do was
# retired with the Python server (2026-08-09).
set -euo pipefail

REPO_URL="https://github.com/mixpeek/amux"
DEST="${AMUX_CHECKOUT:-$HOME/Dev/amux}"

command -v git &>/dev/null || { echo "git is required" >&2; exit 1; }

if [ -d "$DEST/.git" ]; then
  # Never pull here: the checkout may hold your own commits or edits, and a
  # pull run by an installer would move them without asking. Fetch (which
  # changes no file) and say how far behind it is and how to update.
  echo "Using existing checkout at $DEST. This installer does not pull, so nothing in it is changed."
  if GIT_TERMINAL_PROMPT=0 git -C "$DEST" fetch --quiet origin main 2>/dev/null; then
    behind=$(git -C "$DEST" rev-list --count HEAD..origin/main 2>/dev/null || echo "?")
    if [ "$behind" != 0 ]; then
      echo "It is $behind commit(s) behind origin/main. To update it first:"
      if [ -n "$(git -C "$DEST" status --porcelain --untracked-files=no 2>/dev/null)" ]; then
        echo "  it has uncommitted changes: commit or stash them, then"
      fi
      echo "  git -C \"$DEST\" pull --ff-only"
      echo "and run this installer again. Once installed, the builder keeps the server on the newest main commit that passed CI by itself."
    fi
  else
    echo "Could not fetch origin/main to check whether it is current. To update: git -C \"$DEST\" pull --ff-only"
  fi
else
  echo "Cloning $REPO_URL to $DEST..."
  git clone "$REPO_URL" "$DEST"
fi

cd "$DEST"
exec ./install.sh
