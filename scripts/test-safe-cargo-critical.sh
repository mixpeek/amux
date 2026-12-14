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

[ "$fail" = 0 ] && echo "test-safe-cargo-critical: all checks passed" || { echo "test-safe-cargo-critical: FAILED"; exit 1; }
