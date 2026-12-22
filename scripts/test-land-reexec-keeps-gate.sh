#!/usr/bin/env bash
# test-land-reexec-keeps-gate.sh [amux]: a land waiter that re-execs onto a
# newer install keeps the land gate it already passed. A foreground land used
# to run its whole gate again after the re-exec and join the back of the gate
# line (amux-frustrations' e3bcd0240, 2026-12-22: a 90-minute gate passed,
# then place 13 of 13). The fixture's gate counts its runs; a newer copy of
# land is swapped in while the waiter queues behind a fake holder.
set -uo pipefail
AM="${1:-$(cd "$(dirname "$0")/.." && pwd)/amux}"
AM="$(cd "$(dirname "$AM")" && pwd)/$(basename "$AM")"
H="$(mktemp -d "${TMPDIR:-/tmp}/lrg.XXXXXX")"; mkdir -p "$H/.amux/logs/land"
cd "$H" || exit 1
git init -q --bare --initial-branch=main origin.git
git clone -q origin.git lane 2>/dev/null; cd lane || exit 1
git config user.email t@t; git config user.name t
# origin/main carries a land gate that records each run and passes.
mkdir -p scripts
printf 'import os\nopen(os.environ["GATE_RUNS"], "a").write("run\\n")\n' > scripts/land_gate.py
echo a > f; git add f scripts/land_gate.py; git commit -qm base; git push -q origin HEAD:main 2>/dev/null
echo b > g; git add g; git commit -qm change -- g
cp "$AM" "$H/amux-copy"
key="$(printf '%s %s' "$(git remote get-url origin)" main | shasum | cut -c1-16)"
lock="$H/.amux/locks/land-$key"; mkdir -p "$lock"
sleep 300 & holder=$!
echo "$holder" > "$lock/pid"; echo other > "$lock/who"; date +%s > "$lock/since"
export GATE_RUNS="$H/gate-runs"; : > "$GATE_RUNS"
HOME="$H" AMUX_LAND_NOTIFY=0 AMUX_WORKER=tl bash "$H/amux-copy" land > "$H/waiter.out" 2>&1 &
waiter=$!
tk() { local t; for t in "$lock.q"/*-"$waiter"; do [ -e "$t" ] && { basename "$t"; return; }; done; }
for _ in $(seq 1 60); do [ -n "$(tk)" ] && break; sleep 1; done
fail=0
[ -n "$(tk)" ] && echo "ok   queued behind the holder" || { echo "FAIL setup: no ticket"; sed 's/^/  /' "$H/waiter.out" | tail -15; fail=1; }
runs() { grep -c '^run' "$GATE_RUNS" 2>/dev/null || true; }
[ "$(runs)" = 1 ] && echo "ok   the gate ran once before queueing" || { echo "FAIL setup: the gate ran $(runs) times before queueing"; fail=1; }
sed 's/^LAND_BEHAVIOR_VERSION="\([^"]*\)"/LAND_BEHAVIOR_VERSION="\1-next"/' "$H/amux-copy" > "$H/amux-next"
mv -f "$H/amux-next" "$H/amux-copy"
for _ in $(seq 1 30); do grep -q 're-executing at its place' "$H/.amux/logs/land.log" 2>/dev/null && break; sleep 1; done
grep -q 're-executing at its place' "$H/.amux/logs/land.log" 2>/dev/null && echo "ok   the waiter re-executed" || { echo "FAIL setup: no re-exec within 30s"; fail=1; }
# Long enough for a second gate to run and the waiter to queue again.
for i in $(seq 1 15); do [ "$(runs)" != 1 ] && break; [ -n "$(tk)" ] && [ "$i" -ge 8 ] && break; sleep 1; done
[ "$(runs)" = 1 ] && echo "ok   the gate did not run again after the re-exec" || { echo "FAIL the gate ran $(runs) times: the re-exec ran it again"; fail=1; }
grep -q 'verdict=land_reexec_keeps_gate' "$H/.amux/logs/land.log" 2>/dev/null && echo "ok   the re-exec says it keeps the gate" || { echo "FAIL no land_reexec_keeps_gate verdict"; fail=1; }
[ -n "$(tk)" ] && echo "ok   still queued after the re-exec" || { echo "FAIL the ticket vanished"; fail=1; }
kill "$waiter" "$holder" 2>/dev/null; pkill -f "$H/amux-copy" 2>/dev/null; wait 2>/dev/null
cd / && rm -rf -- "${H:?}"
exit $fail
