#!/usr/bin/env bash
# test-land-work-niced.sh [amux]: the repository's own work that amux land runs
# on this machine, the land precheck and the regenerate legs, runs at nice 10
# like the gate (hog RCA 20261130-100234: a mixpeek land's prechecks ran 239 s
# and 564 s at normal priority and the Mac's 15-minute load reached 200% of 28
# cores). The precheck and the generator each record their own niceness. The
# control (AMUX_LAND_NICE=0) must record the caller's niceness instead, so the
# check can fail.
set -euo pipefail
AM="${1:-$(cd "$(dirname "$0")/.." && pwd)/amux}"; AM="$(cd "$(dirname "$AM")" && pwd)/$(basename "$AM")"
mkdir -p "$HOME/.amux/logs/land"; T="$(mktemp -d "${TMPDIR:-/tmp}/lwn.XXXXXX")"; cd "$T"
git init -q --bare --initial-branch=main origin.git
git clone -q origin.git main 2>/dev/null; cd main
git config user.email t@t; git config user.name t
echo 1 > in.txt; mkdir gen; echo old > gen/out.txt
git add in.txt gen; git commit -qm base; git push -q origin HEAD:main 2>/dev/null
cd "$T"; git clone -q origin.git lane 2>/dev/null; cd lane
git config user.email t@t; git config user.name t
echo 2 > in.txt; git commit -qm "lane: change in.txt" -- in.txt
L="$(git rev-parse HEAD)"
git config --add amux.landRegenerable 'gen/*'
git config --add amux.landRegenerateInput in.txt
git config --add amux.landRegenerateInput gen
git config amux.landRegenerate "ps -o nice= -p \$\$ | tr -d ' ' > $T/regen.nice; cat in.txt > gen/out.txt"
printf '#!/bin/sh\nps -o nice= -p $$ | tr -d " " > %s/precheck.nice\necho "land-precheck: all legs passed"\n' "$T" > "$T/precheck.sh"
chmod +x "$T/precheck.sh"
base="$(ps -o nice= -p $$ | tr -d ' ')"
want=$(( base + 10 )); [ "$want" -gt 20 ] && want=20
[ "${CONTROL:-0}" = 1 ] && export AMUX_LAND_NICE=0 && want="$base"
# HOSTCFG=1: this machine's git config sets amux.landWorkNice 0, so the work
# runs at the caller's nice with no environment override.
[ "${HOSTCFG:-0}" = 1 ] && git config amux.landWorkNice 0 && want="$base"
AMUX_LAND_PRECHECK="$T/precheck.sh" AMUX_LAND_NOTIFY=0 AMUX_WORKER=lwn bash "$AM" land --sha "$L" >"$T/land.out" 2>&1 || echo "land rc=$?"
pre="$(cat "$T/precheck.nice" 2>/dev/null || echo none)"; gen="$(cat "$T/regen.nice" 2>/dev/null || echo none)"
fail=0
[ "$pre" = "$want" ] || { echo "FAIL: the precheck ran at nice $pre, want $want"; fail=1; }
[ "$gen" = "$want" ] || { echo "FAIL: the regenerate leg ran at nice $gen, want $want"; fail=1; }
if [ "${CONTROL:-0}" != 1 ]; then
  grep -aq 'regenerate legs: .*verdict=land_work_niced' "$T/land.out" || { echo "FAIL: no land_work_niced on the legs line"; fail=1; }
fi
[ "$fail" = 0 ] || { sed 's/^/  | /' "$T/land.out" | tail -15; rm -rf -- "${T:?}"; exit 1; }
rm -rf -- "${T:?}"
if [ "${HOSTCFG:-0}" = 1 ]; then echo "ok   amux.landWorkNice 0 in this clone's config runs the precheck and the legs at the caller's nice ($want)"
elif [ "${CONTROL:-0}" = 1 ]; then echo "ok   control: AMUX_LAND_NICE=0 runs the precheck and the legs at the caller's nice ($want)"
else echo "ok   the precheck and the regenerate leg ran at nice $want"; fi
