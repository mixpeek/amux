#!/usr/bin/env bash
# test-update-hook-refresh.sh: cloud/desktop/update.sh refreshes an installed
# hook copy that differs from the checkout, leaves a matching one alone, and
# never installs a hook that was not there (mixpeek-dev, 2026-11-29: its
# git-shared-guard.py was the Nov 1 copy while its checkout was at main).
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
T="$(mktemp -d)"; trap 'rm -rf "$T"' EXIT
# The loop, cut from update.sh by its first and last lines.
awk '/^for pair in "scripts\/git-hooks\/git-shared-guard.py/{on=1} on{print} on&&/^done$/{exit}' "$ROOT/cloud/desktop/update.sh" > "$T/loop.sh"
[ -s "$T/loop.sh" ] || { echo "FAIL the refresh loop is not in update.sh"; exit 1; }
SRC="$T/src"; HOME_DIR="$T/home"
mkdir -p "$SRC/scripts/git-hooks" "$SRC/scripts/hooks" "$HOME_DIR/.amux/hooks"
echo new-guard > "$SRC/scripts/git-hooks/git-shared-guard.py"
echo router > "$SRC/scripts/hooks/large-read-guard.py"
echo verify > "$SRC/scripts/git-hooks/post-push-verify.py"
echo old-guard > "$HOME_DIR/.amux/hooks/git-shared-guard.py"     # stale: refreshed
echo router > "$HOME_DIR/.amux/hooks/large-read-guard.py"         # current: untouched
                                                                   # post-push-verify: absent, stays absent
out=$(SRC="$SRC" HOME_DIR="$HOME_DIR" bash -c 'as_user() { "$@"; }; say() { echo "$*"; }; . "$1"' _ "$T/loop.sh" 2>&1)
fails=0
check() { if eval "$2"; then echo "ok   $1"; else echo "FAIL $1"; fails=$((fails+1)); fi; }
check "a stale copy is refreshed" '[ "$(cat "$HOME_DIR/.amux/hooks/git-shared-guard.py")" = new-guard ]'
check "the refresh is logged" 'grep -q "verdict=installed_hook_refreshed path=$HOME_DIR/.amux/hooks/git-shared-guard.py" <<<"$out"'
check "a matching copy is not rewritten or logged" '! grep -q large-read-guard <<<"$out"'
check "a hook that was not installed stays absent" '[ ! -e "$HOME_DIR/.amux/hooks/post-push-verify.py" ]'
check "the refreshed copy is executable" '[ -x "$HOME_DIR/.amux/hooks/git-shared-guard.py" ]'
echo "update hook refresh: $([ $fails = 0 ] && echo ok || echo "$fails failure(s)")"
exit $((fails > 0))
