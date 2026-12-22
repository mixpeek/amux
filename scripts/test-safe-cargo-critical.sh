#!/usr/bin/env bash
# test-safe-cargo-critical.sh: on a critical host (5-min load per core at or
# above 2.5, the resources boundary's test) safe-cargo.sh runs one build with
# one job, and a new build waits for one still running in a higher slot
# (mixpeek-meta-worker, 12-14: two slots held 13.7 GB at load 3.3 per core).
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
fail=0; ok() { echo "ok   $*"; }; bad() { echo "FAIL $*"; fail=1; }
H="$(mktemp -d "${TMPDIR:-/tmp}/sc-crit.XXXXXX")"
holder=""
trap '[ -n "$holder" ] && kill "$holder" 2>/dev/null; rm -rf -- "${H:?}"' EXIT
# A private HOME keeps the live fleet's throttle slots out of the test.
export RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}" CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}"
run() { HOME="$H" AMUX_CARGO_LOAD_PER_CORE="$1" bash "$ROOT/scripts/safe-cargo.sh" --version 2>&1 >/dev/null; }

out="$(run 3.10)"
printf '%s' "$out" | grep -q 'verdict=cargo_host_critical_single_slot' && ok "a critical host says so" || bad "critical: $out"
printf '%s' "$out" | grep -q 'with 1 job' && ok "and builds with one job" || bad "jobs: $out"
out="$(run 1.00)"
printf '%s' "$out" | grep -q 'cargo_host_critical' && bad "a calm host was called critical: $out" || ok "a calm host keeps two slots"

# A live build in slot 2, slot 1 free. One at a time, so neither run can be
# waiting on the other's slot 1: a calm build takes slot 1 and runs, a
# critical build must wait for slot 2.
mkdir -p "$H/.amux/cargo-throttle/slot-2"
sleep 120 & holder=$!
echo "$holder" > "$H/.amux/cargo-throttle/slot-2.pid"
run 1.00 > "$H/calm.out"
grep -q 'waiting for a slot' "$H/calm.out" && bad "a calm build waited beside the slot-2 build: $(cat "$H/calm.out")" || ok "a calm build runs beside the slot-2 build"
( run 3.10 > "$H/crit.out" ) & c=$!
waited=0; while ! grep -q 'waiting for a slot' "$H/crit.out" 2>/dev/null && kill -0 "$c" 2>/dev/null && [ "$waited" -lt 30 ]; do sleep 1; waited=$((waited + 1)); done
grep -q 'waiting for a slot' "$H/crit.out" && ok "a critical build waits for the slot-2 build" || bad "the critical build did not wait: $(cat "$H/crit.out")"
kill "$holder" 2>/dev/null; holder=""
waited=0; while kill -0 "$c" 2>/dev/null && [ "$waited" -lt 60 ]; do sleep 1; waited=$((waited + 1)); done
kill -0 "$c" 2>/dev/null && { kill "$c"; bad "the critical build never started after slot 2 freed"; } || ok "it starts once slot 2 is free"

# A build that began waiting while the host was critical, after the load falls:
# slot 2 is still held, slot 1 is free, so it runs. And the other way: a calm
# build held behind two builds becomes a one-slot build when the host turns critical.
hold() { mkdir -p "$H/.amux/cargo-throttle/slot-$1"; sleep 120 & echo "$!" > "$H/.amux/cargo-throttle/slot-$1.pid"; held="$held $!"; }
drop() { kill "$(cat "$H/.amux/cargo-throttle/slot-$1.pid")" 2>/dev/null; rm -f "$H/.amux/cargo-throttle/slot-$1.pid"; rmdir "$H/.amux/cargo-throttle/slot-$1" 2>/dev/null; }
wait_for() { local i=0; while ! grep -q "$1" "$2" 2>/dev/null && [ "$i" -lt 60 ]; do sleep 0.5; i=$((i + 1)); done; grep -q "$1" "$2"; }
ended() { local i=0; while kill -0 "$1" 2>/dev/null && [ "$i" -lt 40 ]; do sleep 0.5; i=$((i + 1)); done; ! kill -0 "$1" 2>/dev/null; }
later() { HOME="$H" AMUX_CARGO_LOAD_FILE="$H/load" bash "$ROOT/scripts/safe-cargo.sh" --version >/dev/null 2>"$1" & }
held=""
hold 2; echo 3.1 > "$H/load"; later "$H/fell.out"; w=$!
wait_for 'waiting for a slot' "$H/fell.out" && ok "it waits while the host is critical" || bad "it did not wait: $(cat "$H/fell.out")"
echo 1.0 > "$H/load"
ended "$w" && ok "it runs beside the slot-2 build once the load falls" || { kill "$w"; bad "still waiting after the load fell: $(cat "$H/fell.out")"; }
grep -q 'verdict=cargo_host_calm_again' "$H/fell.out" && ok "it says the host is calm again" || bad "no calm verdict: $(cat "$H/fell.out")"
hold 1; later "$H/rose.out"; w=$!
wait_for 'waiting for a slot' "$H/rose.out" || bad "a calm build did not wait behind two: $(cat "$H/rose.out")"
echo 3.1 > "$H/load"; wait_for 'cargo_host_critical_single_slot' "$H/rose.out" || bad "it did not see the load rise"
drop 1; sleep 5
kill -0 "$w" 2>/dev/null && ok "it waits for both slots once the host is critical" || bad "it ran beside the slot-2 build on a critical host"
drop 2; ended "$w" && ok "it starts when both are free" || { kill "$w"; bad "it never started"; }
# A slot whose build was killed before it wrote its pid is taken back.
mkdir -p "$H/.amux/cargo-throttle/slot-1" "$H/.amux/cargo-throttle/slot-2"
touch -t 202001010000 "$H/.amux/cargo-throttle/slot-1"
later "$H/lost.out"; w=$!
ended "$w" && ok "a slot with no owner is taken back" || { kill "$w"; bad "the lost slot was never reclaimed: $(cat "$H/lost.out")"; }
grep -q 'slot-1 had no owner.*verdict=cargo_slot_unowned_reclaimed' "$H/lost.out" && ok "it says so" || bad "no reclaim line: $(cat "$H/lost.out")"
[ -d "$H/.amux/cargo-throttle/slot-2" ] && ok "a slot taken a moment ago is left alone" || bad "a fresh slot was taken"
for p in $held; do kill "$p" 2>/dev/null; done

[ "$fail" = 0 ] && echo "test-safe-cargo-critical: all checks passed" || { echo "test-safe-cargo-critical: FAILED"; exit 1; }
