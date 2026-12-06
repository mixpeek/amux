#!/usr/bin/env bash
# test-land-precheck-grace.sh [amux]: a precheck past its budget gets TERM and
# time to run its EXIT trap before KILL (desktop disk RCA 20261204-102408: the
# KILL came 3 s after TERM, mid `rm -rf` of a 3 GB checkout, and 14 orphaned
# checkouts held 27 GB).
set -uo pipefail
while read -r v; do unset "$v"; done < <(env | grep -oE '^(GIT_|AMUX_LAND_)[A-Z_]*')
AM="${1:-$(cd "$(dirname "$0")/.." && pwd)/amux}"
H="$(mktemp -d "${TMPDIR:-/tmp}/lpg.XXXXXX")"
fail=0
# The perl the land runs, taken from the script under test.
PL="$(awk "/^_LAND_PC_TIMEOUT_PL='/{on=1; sub(/^_LAND_PC_TIMEOUT_PL='/, \"\")} on{ if (/'\$/) { sub(/'\$/, \"\"); print; exit } print }" "$AM")"
[ -n "$PL" ] || { echo "FAIL _LAND_PC_TIMEOUT_PL not found in $AM"; exit 1; }
# A precheck whose EXIT trap takes 4 s to clean up, like a large rm -rf.
cat > "$H/pc.sh" <<EOF
trap 'sleep 4; touch "$H/cleaned.\$1"; exit 143' TERM
while :; do sleep 0.2; done
EOF
run() { # <label> <grace or "">
  if [ -n "$2" ]; then AMUX_LAND_PC_KILL_GRACE_S="$2" perl -e "$PL" 1 bash "$H/pc.sh" "$1" > "$H/out.$1" 2>&1
  else perl -e "$PL" 1 bash "$H/pc.sh" "$1" > "$H/out.$1" 2>&1; fi
  echo $?
}
t0=$(date +%s); rc=$(run long ""); dt=$(( $(date +%s) - t0 ))
[ "$rc" = 142 ] && [ -e "$H/cleaned.long" ] && ok=1 || ok=0
if [ "$ok" = 1 ]; then echo "ok   by default the precheck's trap finishes its 4 s cleanup before KILL (rc 142, ${dt}s)"; else echo "FAIL default grace: rc $rc, cleaned=$([ -e "$H/cleaned.long" ] && echo y || echo n), $(cat "$H/out.long")"; fail=1; fi
grep -q 'verdict=land_precheck_budget_term grace_s=30' "$H/out.long" && echo "ok   the TERM is logged with its grace" || { echo "FAIL no land_precheck_budget_term line: $(cat "$H/out.long")"; fail=1; }
[ "$dt" -lt 15 ] && echo "ok   the wait ends once the group is gone, not after the whole grace" || { echo "FAIL waited ${dt}s"; fail=1; }
rc=$(run short 1)
[ ! -e "$H/cleaned.short" ] && grep -q 'verdict=land_precheck_budget_kill' "$H/out.short" \
  && echo "ok   past a 1 s grace the group is killed, and that is logged" || { echo "FAIL short grace: rc $rc, $(cat "$H/out.short")"; fail=1; }
sleep 4
rm -rf -- "${H:?}"
exit $fail
