#!/usr/bin/env bash
# The secret scan finds a planted secret in tracked and in untracked files, passes a
# clean tree, ignores file types it never covered, and fails when it cannot run.
set -uo pipefail
SCAN="$(cd "$(dirname "$0")" && pwd)/ci-secret-scan.sh"
TMP=$(mktemp -d); trap 'rm -rf "$TMP"' EXIT
fails=0
check() { if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1 (want $2, got $3)"; fails=$((fails+1)); fi; }
run() { (cd "$1" && bash "$SCAN" > "$TMP/out" 2>&1); echo $?; }
# Built at run time: a literal here would fail the repo's own scan.
secret="AKIA$(printf 'Q%.0s' $(seq 16))"
git init -q "$TMP/r"; echo 'fn main() {}' > "$TMP/r/a.rs"; git -C "$TMP/r" add -A
check "a clean checkout passes" 0 "$(run "$TMP/r")"
echo "k=$secret" > "$TMP/r/b.sh"
check "a planted secret in an untracked file fails" 1 "$(run "$TMP/r")"
git -C "$TMP/r" add -A
check "and in a tracked file" 1 "$(run "$TMP/r")"
check "naming the pattern" 1 "$(grep -c 'SECRET PATTERN MATCHED: AKIA' "$TMP/out")"
git -C "$TMP/r" rm -qf --cached b.sh; mv "$TMP/r/b.sh" "$TMP/r/b.txt"
check "a file type outside the list is not scanned" 0 "$(run "$TMP/r")"
mkdir "$TMP/plain"; echo "k=$secret" > "$TMP/plain/c.toml"
check "outside a checkout it still finds one" 1 "$(GIT_CEILING_DIRECTORIES="$TMP" run "$TMP/plain")"
# A git that cannot grep is a failure, never "clean".
mkdir "$TMP/bin"; real=$(command -v git)
printf '#!/bin/sh\ncase "$*" in *--untracked*) echo broken >&2; exit 128 ;; esac\nexec %s "$@"\n' "$real" > "$TMP/bin/git"; chmod +x "$TMP/bin/git"
check "a scan that cannot run fails" 1 "$(PATH="$TMP/bin:$PATH" run "$TMP/r")"
check "and says so" 1 "$(grep -c 'DID NOT RUN' "$TMP/out")"
echo "test-ci-secret-scan: $fails failed"
exit "$fails"
