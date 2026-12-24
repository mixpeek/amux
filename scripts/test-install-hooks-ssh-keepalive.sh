#!/usr/bin/env bash
# install-hooks.sh gives a repo an SSH keepalive, so a push whose pre-push
# gates run for minutes is not cut off by GitHub (four times on 2026-12-23),
# and it never replaces an ssh command the repo already has. The block is
# taken from the shipped script and run against temp repos, because the whole
# script also installs machine-wide hooks under ~/.amux.
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
block="$(awk '/A push runs minutes of pre-push gates/{on=1} on{print} on&&/^  fi$/{exit}' "$here/install-hooks.sh")"
fail=0
check() { if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: got [$2] want [$3]"; fail=1; fi; }
[ -n "$block" ] || { echo "FAIL the keepalive block is not in install-hooks.sh"; exit 1; }

t="$(mktemp -d)"; trap 'rm -rf "$t"' EXIT
git init -q "$t/fresh"; git init -q "$t/own"
git -C "$t/own" config core.sshCommand "ssh -i /k"

target="$t/fresh"; out="$(eval "$block")"
check "a repo with no ssh command gets the keepalive" \
  "$(git -C "$t/fresh" config --get core.sshCommand)" "ssh -o ServerAliveInterval=15 -o ServerAliveCountMax=20"
check "and says so" "$(printf '%s' "$out" | grep -c 'verdict=ssh_keepalive_set')" "1"

target="$t/own"; out="$(eval "$block")"
check "a repo's own ssh command is kept" "$(git -C "$t/own" config --get core.sshCommand)" "ssh -i /k"
check "and nothing is claimed" "$(printf '%s' "$out" | grep -c 'verdict=ssh_keepalive_set' || true)" "0"

[ "$fail" = 0 ] && echo "test-install-hooks-ssh-keepalive: PASS" || { echo "test-install-hooks-ssh-keepalive: FAIL"; exit 1; }
