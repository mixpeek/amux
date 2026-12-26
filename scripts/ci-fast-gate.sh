#!/bin/bash
# What a push must pass before it deploys, inside AMUX_FAST_GATE_S (60).
# Syntax of what changed, then the shell tests that name a changed script.
# A test that outruns the budget is named and does not fail the gate:
# checks.yml runs it in full.
# A test that exits 77 with "CANNOT RUN: <what is missing>" as its last line lacks a tool this
# machine has no copy of. It is named and left to checks.yml, which has the tools and where 77 is a
# failure. It says nothing about the change. On 2026-12-26 a test that wanted node_modules turned
# this gate red for every change to the CLI.
set -uo pipefail
before=${1:-}; sha=${2:-HEAD}
budget=${AMUX_FAST_GATE_S:-60}
git cat-file -e "$before^{commit}" 2>/dev/null || before="$sha~1"
if ! touched=$(git diff --name-only --diff-filter=d "$before" "$sha" 2>/dev/null); then
  echo "fast gate: no diff for $before..$sha (verdict=fast_gate_unmeasured)"
  exit 0
fi
n=$(printf '%s\n' "$touched" | grep -c .)
fail=0
while IFS= read -r f; do
  [ -n "$f" ] || continue
  case "$f" in
    *.mjs|*.js) node --check "$f" || { echo "SYNTAX $f"; fail=1; } ;;
    *.sh|amux) bash -n "$f" || { echo "SYNTAX $f"; fail=1; } ;;
    *.py) python3 -c 'import ast,sys; ast.parse(open(sys.argv[1]).read())' "$f" || { echo "SYNTAX $f"; fail=1; } ;;
    *.json) python3 -c 'import json,sys; json.load(open(sys.argv[1]))' "$f" || { echo "SYNTAX $f"; fail=1; } ;;
  esac
done <<< "$touched"
# The tests to run: each one checks.yml runs that changed, or names a changed
# script. One grep per changed script over all the tests, not three processes per
# test: that loop took 30 s at load 113 to select nothing (2026-12-25), on the
# host where this gate stands in front of every deploy.
tests=""
scripts=$(printf '%s\n' "$touched" | grep '^scripts/')
if [ -n "$scripts" ]; then
  named=$(while IFS= read -r f; do
      printf '%s\n' "$f"; grep -l -e "${f##*/}" scripts/test-*.sh 2>/dev/null
    done <<< "$scripts" | sort -u)
  wired=$(grep -oE 'scripts/test-[A-Za-z0-9_.-]+\.sh' .github/workflows/checks.yml | sort -u)
  while IFS= read -r t; do
    [ -n "$t" ] && [ -f "$t" ] && tests+="$t"$'\n'
  done <<< "$(comm -12 <(printf '%s\n' "$named") <(printf '%s\n' "$wired"))"
fi
# The list alone goes to stdout. An empty one says on stderr what was looked at, so
# "nothing to run" reads differently from "the list of tests was unreadable" (VISION A5).
if [ "${AMUX_FAST_GATE_LIST:-}" = 1 ]; then
  wired_n=$(grep -oE 'scripts/test-[A-Za-z0-9_.-]+\.sh' .github/workflows/checks.yml 2>/dev/null | sort -u | grep -c .)
  [ "$wired_n" -gt 0 ] && measured=true || measured=false
  echo "fast gate list: measured=$measured n_considered=$n scripts_changed=$(printf '%s' "$scripts" | grep -c .) wired_tests=$wired_n selected=$(printf '%s' "$tests" | grep -c .)" >&2
  printf '%s' "$tests"; exit 0
fi
ran=0 timed=0 cannot=0
out=$(mktemp -d)
if [ -n "$tests" ]; then
  # One job per CPU, each given the whole budget.
  # Each test is the last argument ($3), not an -I{} substitution: BSD xargs
  # (macOS, where the builder runs this gate) refuses an -I command over 255
  # bytes and ran nothing.
  printf '%s' "$tests" | xargs -P "$(getconf _NPROCESSORS_ONLN)" -n 1 bash -c '
    t=$3; log="$1/$(basename "$t").log"
    # Through bash: a test committed without its executable bit cannot start
    # on its own, and that turned every deploy gate selecting it red.
    # No GNU timeout on macOS (the builder runs this gate there): Perl alarm,
    # which ends the test with SIGALRM (142) where timeout says 124.
    if command -v timeout >/dev/null 2>&1; then timeout "$2" bash "$t"; else perl -e "alarm shift; exec @ARGV or exit 127" "$2" bash "$t"; fi \
      > "$log" 2>&1; echo $? > "$log.rc"' _ "$out" "$budget"
  for rc in "$out"/*.rc; do
    ran=$((ran+1)); log=${rc%.rc}
    case "$(cat "$rc")" in
      0) ;;
      124|142) timed=$((timed+1)); echo "over ${budget}s: $(basename "$log" .log) (checks.yml runs it)" ;;
      77) why=$(tail -1 "$log")
        case "$why" in
          "CANNOT RUN: "*) cannot=$((cannot+1)); echo "cannot run here: $(basename "$log" .log): ${why#CANNOT RUN: } (checks.yml runs it)" ;;
          *) fail=1; echo "FAILED $(basename "$log" .log)"; tail -15 "$log" ;;
        esac ;;
      *) fail=1; echo "FAILED $(basename "$log" .log)"; tail -15 "$log" ;;
    esac
  done
fi
rm -rf -- "${out:?}"
echo "fast gate: $n file(s) checked, $ran script test(s) selected, $timed over budget, $cannot could not run here, failed=$fail (verdict=fast_gate_done)"
exit "$fail"
