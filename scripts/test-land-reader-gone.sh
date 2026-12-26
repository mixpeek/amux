#!/usr/bin/env bash
# A land whose reader has gone still finishes, and says so (amux land_out_guard, land_relay).
# On 2026-12-25 three lands passed their gate and died on a closed pipe before the push.
set -euo pipefail
cd "$(dirname "$0")/.." || exit 1
T=$(mktemp -d "${TMPDIR:-/tmp}/land-reader.XXXXXX"); trap 'rm -rf "$T"' EXIT
export HOME="$T"; mkdir -p "$T/.amux/logs/land"
fail=0; ok() { if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: got [$2] want [$3]"; fail=1; fi; }
{ echo 'set -euo pipefail'; sed -n '/^land_relay() {/,/^}/p;/^land_out_guard() {/,/^}/p' amux; } > "$T/fns.sh"
ok "both functions were read from the amux CLI" "$(grep -c '^land_\(relay\|out_guard\)()' "$T/fns.sh")" 2
# A stand-in land: waits, runs a gate that prints and passes, prints, then "pushes".
cat > "$T/land.sh" <<'EOS'
. "$HOME/fns.sh"
[ "${GUARD:-1}" = 0 ] || land_out_guard
echo first
sleep 1
rc=0; python3 -c "print('gate result ' * 4000); print('verdict=land_gate_pass')" || rc=$?
[ "$rc" = 0 ] || { echo "the gate did not pass"; exit 5; }
echo pushing
touch "$HOME/pushed"
EOS
run_gone() { rm -f "$T/pushed"; GUARD=$1 bash "$T/land.sh" 2>&1 | head -1 >/dev/null; sleep 2; [ -e "$T/pushed" ] && echo pushed || echo lost; }
ok "without the guard, a land whose reader left is lost (the 12-25 failure)" "$(run_gone 0)" lost
ok "with it, the land goes on and pushes" "$(run_gone 1)" pushed
ok "the land's whole output is in its log" "$(cat "$T"/.amux/logs/land/*-output.log | grep -c 'verdict=land_gate_pass\|^pushing\|^first')" 3
ok "and the reader's end is logged once" "$(grep -c verdict=land_reader_gone "$T/.amux/logs/land-gate.log")" 1
rm -f "$T"/.amux/logs/land/*; out=$(bash "$T/land.sh" 2>&1 | grep -v 'gate result')
ok "a reader that stays sees every line, in order" "$(echo $out)" "first verdict=land_gate_pass pushing"
rm -f "$T"/.amux/logs/land/*; bash "$T/land.sh" > "$T/file.out" 2>&1
ok "output to a file goes straight there, with no relay" "$(grep -c pushing "$T/file.out") $(ls "$T/.amux/logs/land" | wc -l | tr -d ' ')" "1 0"
rc=0; GUARD=1 bash -c '. "$HOME/fns.sh"; land_out_guard; exit 5' 2>&1 | cat || rc=${PIPESTATUS[0]}
ok "a refused land still exits with its own code" "$rc" 5
[ "$fail" = 0 ] && echo "PASS: land reader gone" || { echo "FAIL: land reader gone"; exit 1; }
