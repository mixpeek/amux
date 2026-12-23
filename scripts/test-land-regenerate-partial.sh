#!/usr/bin/env bash
# test-land-regenerate-partial.sh [amux]: when one regenerate chain fails, the
# chains that finished still reach main (mixpeek-cicd, 2026-12-23 00:06Z: a
# timed-out openapi leg threw away a finished planes render and main went red).
# Chain good writes good.txt from in.txt. Chain bad half-writes bad.txt and
# then exits 3. main must get the new good.txt and the OLD bad.txt.
# Each failure is counted, so the failing-generator streak still sees it.
# Control: with AMUX_LAND_REGEN_PARTIAL=0 good.txt stays old, so the check can
# fail. A run where both chains finish must not be called partial.
set -uo pipefail
AM="${1:-$(cd "$(dirname "$0")/.." && pwd)/amux}"; AM="$(cd "$(dirname "$AM")" && pwd)/$(basename "$AM")"
mkdir -p "$HOME/.amux/logs/land"; T0="$(mktemp -d "${TMPDIR:-/tmp}/lrp.XXXXXX")"; trap 'rm -rf -- "${T0:?}"' EXIT
fail=0; ok() { echo "ok   $*"; }; bad() { echo "FAIL $*"; fail=1; }
run() { # <name> <bad chain's exit code> <AMUX_LAND_REGEN_PARTIAL> <parallel>
  T="$T0/$1"; mkdir -p "$T"; cd "$T" || exit 1
  git init -q --bare --initial-branch=main origin.git
  git clone -q origin.git main 2>/dev/null; cd main || exit 1
  git config user.email t@t; git config user.name t
  echo 1 > in.txt; mkdir gen; echo old > gen/good.txt; echo old > gen/bad.txt; echo old > gen/last.txt
  git add in.txt gen; git commit -qm base; git push -q origin HEAD:main 2>/dev/null
  cd "$T" || exit 1; git clone -q origin.git lane 2>/dev/null; cd lane || exit 1
  git config user.email t@t; git config user.name t
  echo 2 > in.txt; git commit -qm "lane: change in.txt" -- in.txt
  git config --add amux.landRegenerable 'gen/*'
  git config --add amux.landRegenerateInput in.txt
  git config --add amux.landRegenerateInput gen
  git config --add amux.landRegenerate "chain=good :: cat in.txt > gen/good.txt"
  git config --add amux.landRegenerate "chain=bad :: echo half > gen/bad.txt; exit $2"
  git config --add amux.landRegenerate "chain=last :: cat in.txt > gen/last.txt"
  AMUX_LAND_REGEN_ROOT="$T/extract" AMUX_LAND_REGEN_PARTIAL="$3" AMUX_LAND_REGEN_PARALLEL="$4" AMUX_LAND_NOTIFY=0 AMUX_WORKER=lrp \
    bash "$AM" land --sha "$(git rev-parse HEAD)" >"$T/land.out" 2>&1 || echo "land rc=$?"
  git fetch -q origin main
  good="$(git show origin/main:gen/good.txt)"; half="$(git show origin/main:gen/bad.txt)"
  last="$(git show origin/main:gen/last.txt)"; in="$(git show origin/main:in.txt)"
}
for par in 4 1; do
  run "partial$par" 3 1 "$par"
  [ "$in" = 2 ] && ok "($par at once) the change landed" || bad "($par at once) the change did not land"
  [ "$good" = 2 ] && [ "$last" = 2 ] && ok "($par at once) both finished chains' files are rendered" || bad "($par at once) good.txt='$good' last.txt='$last', want 2 and 2"
  [ "$half" = old ] && ok "($par at once) the failed chain's half-written file is not pushed" || bad "($par at once) bad.txt='$half', want old"
  grep -aq 'verdict=land_regen_partial ' "$T/land.out" && ok "($par at once) it says so" || bad "($par at once) no land_regen_partial line"
  grep -aq 'regenerate failed on the composed stack (failure ' "$T/land.out" && ok "($par at once) it still counts as a failure" || bad "($par at once) the failure was not counted"
  case "$(git log -3 --format=%B origin/main)" in *"Not rendered here"*"chain(s) bad."*) true ;; *) false ;; esac && ok "($par at once) the commit names what was left out" || bad "($par at once) the commit does not name the chain left out"
done
run control 3 0 4
[ "$good" = old ] && ok "control: switched off, nothing is rendered" || bad "control: good.txt='$good' with the switch off, want old"
run clean 0 1 4
[ "$good" = 2 ] && [ "$half" = half ] && ! grep -aq 'land_regen_partial' "$T/land.out" && ok "when every chain finishes, all of it is kept and nothing is called partial" || bad "clean run: good='$good' bad='$half'"
[ "$fail" = 0 ] && echo "test-land-regenerate-partial: all checks passed" || { sed 's/^/  | /' "$T0/partial4/land.out" | tail -30 | cut -c1-300; echo "test-land-regenerate-partial: FAILED"; exit 1; }
