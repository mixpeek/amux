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

# A WORKER'S PRIORITY (owner, 2026-12-25): a high worker's waiting build goes next, ahead
# of a normal one and of a land gate; a background one yields, for a bounded time.
unset AMUX_HOME CC_HOME AMUX_WORKER AMUX_ISOLATED_WORKER AMUX_TOOL_OWNER AMUX_CARGO_PRIORITY AMUX_CARGO_PRIORITY_YIELD_MAX_S
mkdir -p "$H/.amux/sessions"
echo 'AMUX_WORKER_PRIORITY="high"' > "$H/.amux/sessions/p-high.env"
echo 'AMUX_WORKER_PRIORITY="background"' > "$H/.amux/sessions/p-bg.env"
rm -f "$T"/prio-waiting-* "$T"/gate-waiting-*
hold
build rust-build-target "$H/hi.out" AMUX_SESSION=p-high; hi=$last
wait_for 'waiting for a slot' "$H/hi.out" || bad "the high build did not wait: $(cat "$H/hi.out")"
[ "$(cat "$T/prio-waiting-1-$hi" 2>/dev/null)" = p-high ] && ok "a waiting high build leaves its marker, with its worker" || bad "no marker: $(ls "$T")"
build rust-build-target "$H/bg.out" AMUX_SESSION=p-bg; bg=$last
build land-gate-target "$H/pgate.out" AMUX_SESSION=p-normal; pg=$last
wait_for 'verdict=cargo_yields_to_priority worker=p-bg priority=background to=p-high to_priority=high' "$H/bg.out" && ok "a background build says whom it yields to and why" || bad "no yield: $(cat "$H/bg.out")"
wait_for 'verdict=cargo_yields_to_priority worker=p-normal priority=normal to=p-high' "$H/pgate.out" && ok "a normal land gate yields to it too" || bad "the gate did not yield: $(cat "$H/pgate.out")"
# Freeze the high build and free the turn: nobody else may take it.
kill -STOP "$hi"; drop; sleep 5
{ kill -0 "$bg" 2>/dev/null && kill -0 "$pg" 2>/dev/null && [ ! -d "$T/slot-1" ]; } && ok "the free turn is left to the high worker" || bad "someone took the high worker's turn: $(ls "$T")"
build rust-build-target "$H/bound.out" AMUX_SESSION=p-bg2 AMUX_CARGO_PRIORITY_YIELD_MAX_S=3 AMUX_CARGO_GATE_YIELD_MAX_S=1
wait_for 'verdict=cargo_priority_yield_over worker=p-bg2' "$H/bound.out" && wait_for 'verdict=cargo_priority_turn worker=p-bg2' "$H/bound.out" && ok "a build past its limit goes, so nobody starves" || bad "it yields forever: $(cat "$H/bound.out")"
ended "$last" || ended "$last" || true   # it holds the one turn the next build needs
build rust-build-target "$H/poff.out" AMUX_SESSION=p-bg AMUX_CARGO_PRIORITY=0 AMUX_CARGO_GATE_FIRST=0
ended "$last" && ok "AMUX_CARGO_PRIORITY=0 does not yield" || bad "the off switch still yields: $(cat "$H/poff.out")"
kill -CONT "$hi"
ended "$hi" && grep -q 'verdict=cargo_priority_turn worker=p-high priority=high ahead_of=' "$H/hi.out" && ok "the high build goes, and says ahead of whom" || bad "no turn line: $(cat "$H/hi.out")"
ended "$pg" && ended "$bg" && ok "then the gate and the background build run" || bad "never ran: $(cat "$H/pgate.out" "$H/bg.out")"
ls "$T" | grep -q prio-waiting && bad "a priority marker was left: $(ls "$T")" || ok "no priority marker is left"

[ "$fail" = 0 ] && echo "test-safe-cargo-gate-first: all checks passed" || { echo "test-safe-cargo-gate-first: FAILED"; exit 1; }
