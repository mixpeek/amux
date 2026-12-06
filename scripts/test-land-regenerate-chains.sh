#!/usr/bin/env bash
# test-land-regenerate-chains.sh [amux]: regenerate legs that name chains
# (chain=<name> ... :: <cmd>) run side by side, a chain's legs still run in
# declared order (a later leg reads an earlier one's output), and with no
# chain= anywhere the legs run one after another as before. Three generators:
# A (chain x) sleeps then writes a.txt, B (chain x) copies a.txt to b.txt, C
# (no chain, so standalone) records whether A was still running when it
# started. The control (NO_CHAINS=1) declares the same legs without chain=,
# and C must then find A finished, so the overlap check can fail. FAIL_LEG=1
# makes C exit 3: the land must refuse and name C's command, though C ran in
# the background.
set -euo pipefail
AM="${1:-$(cd "$(dirname "$0")/.." && pwd)/amux}"; AM="$(cd "$(dirname "$AM")" && pwd)/$(basename "$AM")"
mkdir -p "$HOME/.amux/logs/land"; T="$(mktemp -d "${TMPDIR:-/tmp}/lrc.XXXXXX")"; cd "$T"
git init -q --bare --initial-branch=main origin.git
git clone -q origin.git main 2>/dev/null; cd main
git config user.email t@t; git config user.name t
echo 1 > in.txt; mkdir gen; echo old > gen/a.txt; echo old > gen/b.txt; echo old > gen/c.txt
git add in.txt gen; git commit -qm base; git push -q origin HEAD:main 2>/dev/null
cd "$T"; git clone -q origin.git lane 2>/dev/null; cd lane
git config user.email t@t; git config user.name t
echo 2 > in.txt; git commit -qm "lane: change in.txt" -- in.txt
L="$(git rev-parse HEAD)"
git config --add amux.landRegenerable 'gen/*'
git config --add amux.landRegenerateInput in.txt
git config --add amux.landRegenerateInput gen
M="$T/marks"; mkdir -p "$M"
A="touch $M/a.started; sleep 3; cat in.txt > gen/a.txt; touch $M/a.done"
B="cp gen/a.txt gen/b.txt"
C="sleep 1; [ '${FAIL_LEG:-0}' = 1 ] && exit 3; if [ -f $M/a.started ] && [ ! -f $M/a.done ]; then echo overlap; else echo serial; fi > gen/c.txt"
if [ "${NO_CHAINS:-0}" = 1 ]; then
  git config --add amux.landRegenerate "$A"; git config --add amux.landRegenerate "$B"; git config --add amux.landRegenerate "$C"
else
  git config --add amux.landRegenerate "chain=x :: $A"; git config --add amux.landRegenerate "chain=x inputs=in.txt :: $B"; git config --add amux.landRegenerate "$C"
fi
# At most two at once: exactly the two chains, so a throttle that also counted
# the land's own background jobs (the lease heartbeat) runs them one at a time
# and fails the overlap check. That miscount hung CI's checks shard 13 for 15
# minutes on 11-30, where enough other jobs were running to never free a slot.
AMUX_LAND_REGEN_PARALLEL=2 AMUX_LAND_NOTIFY=0 AMUX_WORKER=lrc bash "$AM" land --sha "$L" >"$T/land.out" 2>&1 || echo "land rc=$?"
if [ "${FAIL_LEG:-0}" = 1 ]; then
  got="$(git rev-parse origin/main)"; git fetch -q origin main
  if [ "$(git rev-parse origin/main)" = "$got" ] && grep -aq "regenerate failed (rc 3 .*FAIL_LEG\|regenerate failed (rc 3 .*sleep 1" "$T/land.out" 2>/dev/null; then
    rm -rf -- "${T:?}"; echo "ok   a failing leg in a side chain fails the land and is named"; exit 0
  fi
  sed 's/^/  | /' "$T/land.out" | tail -12; rm -rf -- "${T:?}"; echo "FAIL: a failing side-chain leg did not refuse the land by name"; exit 1
fi
git fetch -q origin main
a="$(git show origin/main:gen/a.txt)"; b="$(git show origin/main:gen/b.txt)"; c="$(git show origin/main:gen/c.txt)"
legs="$(grep -a 'regenerate legs' "$T/land.out" | tail -1 || true)"
fail=0
{ [ "$a" = 2 ] && [ "$b" = 2 ]; } || { echo "FAIL: a.txt='$a' b.txt='$b', want 2 and 2 (B must run after A in its chain)"; fail=1; }
if [ "${NO_CHAINS:-0}" = 1 ]; then
  [ "$c" = serial ] || { echo "FAIL control: c.txt='$c', want serial (no chain= must keep the old order)"; fail=1; }
else
  [ "$c" = overlap ] || { echo "FAIL: c.txt='$c', want overlap (C, a chain of its own, did not run beside A)"; fail=1; }
  grep -aq 'verdict=land_regen_chains' "$T/land.out" || { echo "FAIL: no land_regen_chains log line"; fail=1; }
  case "$legs" in *"s touch"*"s cp gen/a.txt"*"s sleep 1"*) ;; *) echo "FAIL: legs line not in declared order: $legs"; fail=1 ;; esac
fi
[ "$fail" = 0 ] || { sed 's/^/  | /' "$T/land.out" | tail -20; rm -rf -- "${T:?}"; exit 1; }
rm -rf -- "${T:?}"
if [ "${NO_CHAINS:-0}" = 1 ]; then echo "ok   control: without chain= the legs ran one after another"
else echo "ok   chained legs ran in order and a standalone leg ran beside them ($legs)"; fi
