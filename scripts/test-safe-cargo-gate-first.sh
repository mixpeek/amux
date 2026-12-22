#!/usr/bin/env bash
# test-safe-cargo-gate-first.sh: a land gate waiting to build gets the next free
# turn ahead of lanes' own builds (velocity audit 2026-12-21). Runs only
# `--version` in a private HOME, so it builds nothing.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
fail=0; ok() { echo "ok   $*"; }; bad() { echo "FAIL $*"; fail=1; }
H="$(mktemp -d "${TMPDIR:-/tmp}/sc-gate.XXXXXX")"
T="$H/.amux/cargo-throttle"; mkdir -p "$T"
pids=""
trap 'for p in $pids; do kill "$p" 2>/dev/null; done; rm -rf -- "${H:?}"' EXIT
export RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}" CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}"
unset AMUX_CARGO_GATE_FIRST AMUX_CARGO_GATE_YIELD_MAX_S
# Load is fixed at calm and one turn exists, so who gets it is the only question.
build() { # <target dir name> <out> [VAR=value...]
  local t="$1" o="$2"; shift 2
  env HOME="$H" AMUX_CARGO_LOAD_PER_CORE=1.0 AMUX_CARGO_MAX_CONCURRENT=1 CARGO_TARGET_DIR="$H/$t" "$@" \
    bash "$ROOT/scripts/safe-cargo.sh" --version >/dev/null 2>"$o" &
  last=$!; pids="$pids $last"
}
wait_for() { local i=0; while ! grep -q "$1" "$2" 2>/dev/null && [ "$i" -lt 60 ]; do sleep 0.5; i=$((i + 1)); done; grep -q "$1" "$2"; }
ended() { local i=0; while kill -0 "$1" 2>/dev/null && [ "$i" -lt 60 ]; do sleep 0.5; i=$((i + 1)); done; ! kill -0 "$1" 2>/dev/null; }
hold() { mkdir -p "$T/slot-1"; sleep 300 & holder=$!; pids="$pids $holder"; echo "$holder" > "$T/slot-1.pid"; }
drop() { kill "$holder" 2>/dev/null; rm -f "$T/slot-1.pid"; rmdir "$T/slot-1" 2>/dev/null; }

# The gate waits for the held turn and leaves its marker.
hold
build land-gate-target "$H/gate.out"; gate=$last
wait_for 'waiting for a slot' "$H/gate.out" || bad "the gate did not wait: $(cat "$H/gate.out")"
[ -e "$T/gate-waiting-$gate" ] && ok "a waiting gate leaves a marker" || bad "no marker: $(ls "$T")"

# Freeze the gate and free the turn. The lane's build must leave it alone.
kill -STOP "$gate"; drop
build rust-build-target "$H/lane.out"; lane=$last
wait_for 'verdict=cargo_yields_to_gate' "$H/lane.out" && ok "a lane's build says it yields" || bad "no yield: $(cat "$H/lane.out")"
sleep 5
{ kill -0 "$lane" 2>/dev/null && [ ! -d "$T/slot-1" ]; } && ok "it leaves the free turn to the gate" || bad "the lane's build took the gate's turn"

# The off switch and the time limit both let a build through past a live marker.
build rust-build-target "$H/off.out" AMUX_CARGO_GATE_FIRST=0
ended "$last" && ok "AMUX_CARGO_GATE_FIRST=0 does not yield" || bad "the off switch still yields: $(cat "$H/off.out")"
echo gate > "$T/last-turn"
build rust-build-target "$H/max.out" AMUX_CARGO_GATE_YIELD_MAX_S=3
ended "$last" && ok "a build past its limit goes when a gate had the last turn" || bad "it yields forever: $(cat "$H/max.out")"
[ "$(cat "$T/last-turn")" = lane ] && ok "and records that a lane had this one" || bad "last-turn: $(cat "$T/last-turn")"
# Two old lane builds in a row starve the gate: the second waits for a gate's turn.
build rust-build-target "$H/alt.out" AMUX_CARGO_GATE_YIELD_MAX_S=5; alt=$last
wait_for 'verdict=cargo_turns_alternate' "$H/alt.out" && kill -0 "$alt" 2>/dev/null && [ ! -d "$T/slot-1" ] \
  && ok "the next lane build past its limit leaves the turn to the gate" || bad "a second lane build took the turn: $(cat "$H/alt.out")"
ended "$alt" && ok "but a gate that never starts holds it for four limits at most" || bad "held for good: $(cat "$H/alt.out")"

kill -CONT "$gate"
ended "$gate" && ok "the gate builds" || bad "the gate never got a turn: $(cat "$H/gate.out")"
ended "$lane" && ok "then the lane's build runs" || bad "the lane's build never ran: $(cat "$H/lane.out")"
ls "$T" | grep -q gate-waiting && bad "a marker was left behind: $(ls "$T")" || ok "no marker is left"

# A marker whose gate was killed holds nobody.
sh -c 'exit 0' & dead=$!; wait "$dead"
: > "$T/gate-waiting-$dead"
build rust-build-target "$H/dead.out"
ended "$last" && [ ! -e "$T/gate-waiting-$dead" ] && ok "a killed gate's marker is removed" || bad "a dead marker held a build: $(cat "$H/dead.out")"

[ "$fail" = 0 ] && echo "test-safe-cargo-gate-first: all checks passed" || { echo "test-safe-cargo-gate-first: FAILED"; exit 1; }
