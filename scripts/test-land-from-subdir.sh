#!/usr/bin/env bash
# test-land-from-subdir.sh [amux]: a land started in a subdirectory runs from
# the checkout's top level (mixpeek-cicd, 2026-12-02: a land from homepage/
# skipped the regenerate for prefixes that changed a declared input, because
# repo-relative pathspecs matched nothing from there). The regenerate must run
# and render gen/out.txt from in.txt; the control (from the top level) is the
# same land, so a pass from a subdirectory means the cd happened.
set -euo pipefail
AM="${1:-$(cd "$(dirname "$0")/.." && pwd)/amux}"; AM="$(cd "$(dirname "$AM")" && pwd)/$(basename "$AM")"
T="$(mktemp -d "${TMPDIR:-/tmp}/lfs.XXXXXX")"; export HOME="$T/home"; mkdir -p "$HOME/.amux/logs/land"; cd "$T"
git init -q --bare --initial-branch=main origin.git
git clone -q origin.git main 2>/dev/null; cd main
git config user.email t@t; git config user.name t
echo 1 > in.txt; mkdir gen sub; echo old > gen/out.txt; echo s > sub/keep.txt
git add in.txt gen sub; git commit -qm base; git push -q origin HEAD:main 2>/dev/null
cd "$T"; git clone -q origin.git lane 2>/dev/null; cd lane
git config user.email t@t; git config user.name t
echo 2 > in.txt; git commit -qm "lane: change in.txt" -- in.txt
L="$(git rev-parse HEAD)"
git config --add amux.landRegenerable 'gen/*'
git config --add amux.landRegenerateInput in.txt
git config amux.landRegenerate "mkdir -p gen; cat in.txt > gen/out.txt"
cd sub
AMUX_LAND_NOTIFY=0 AMUX_WORKER=lfs bash "$AM" land --sha "$L" --no-gate >"$T/land.out" 2>&1 || echo "land rc=$?"
got="$(git --git-dir="$T/origin.git" show main:gen/out.txt 2>/dev/null || echo missing)"
fail=0
[ "$got" = 2 ] && echo "ok   a land from a subdirectory regenerates from its declared input (gen/out.txt=2)" || { echo "FAIL gen/out.txt on main is '$got', want 2"; fail=1; }
grep -q 'verdict=land_cd_toplevel' "$T/land.out" && echo "ok   it says it moved to the top level (verdict=land_cd_toplevel)" || { echo "FAIL no land_cd_toplevel line"; fail=1; }
[ "$fail" = 0 ] || sed 's/^/  | /' "$T/land.out" | tail -12
rm -rf -- "${T:?}"
exit "$fail"
