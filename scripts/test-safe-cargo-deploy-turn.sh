#!/usr/bin/env bash
# test-safe-cargo-deploy-turn.sh: the deploy build runs at once while lanes and
# land gates hold or wait for every numbered turn (owner, 2026-12-22: landed
# fixes sat unreleased because the deploy waited 3,752 s for a turn). Runs only
# `--version` and `-h` in a private HOME, so it builds nothing.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
fail=0; ok() { echo "ok   $*"; }; bad() { echo "FAIL $*"; fail=1; }
H="$(mktemp -d "${TMPDIR:-/tmp}/sc-deploy.XXXXXX")" || exit 1
T="${H:?}/.amux/cargo-throttle"; mkdir -p "$T"
pids=""
# Half-second waits: 2 minutes. At 30 s a loaded host (136 s for this 15 s test,
# 2026-12-23) read a build still running as a turn left behind.
WAITS=240
trap 'for p in $pids; do kill "$p" 2>/dev/null; done; rm -rf -- "${H:?}"' EXIT
export RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}" CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}"
unset AMUX_CARGO_GATE_FIRST AMUX_CARGO_GATE_YIELD_MAX_S AMUX_CARGO_DEPLOY_TURN
build() { # <out> [VAR=value...]; ARGS is the cargo command, --version unless set
  local o="$1" args="${ARGS:---version}"; shift
  env HOME="$H" AMUX_CARGO_LOAD_PER_CORE=1.0 AMUX_CARGO_MAX_CONCURRENT=1 CARGO_TARGET_DIR="$H/t" "$@" \
    bash "$ROOT/scripts/safe-cargo.sh" $args >/dev/null 2>"$o" &
  last=$!; pids="$pids $last"
}
wait_for() { local i=0; while ! grep -q "$1" "$2" 2>/dev/null && [ "$i" -lt "$WAITS" ]; do sleep 0.5; i=$((i + 1)); done; grep -q "$1" "$2"; }
ended() { local i=0; while kill -0 "$1" 2>/dev/null && [ "$i" -lt "$WAITS" ]; do sleep 0.5; i=$((i + 1)); done; ! kill -0 "$1" 2>/dev/null; }
hold() { mkdir -p "$T/$1"; sleep 1800 & holder=$!; pids="$pids $holder"; echo "$holder" > "$T/$1.pid"; }
drop() { kill "$holder" 2>/dev/null; rm -f -- "${T:?}/${1:?}.pid"; rmdir -- "${T:?}/${1:?}" 2>/dev/null; }

# Every numbered turn is held and a live land gate waits.
hold slot-1; held=$holder
: > "$T/gate-waiting-$held"
DEPLOY="build --profile deploy -h"
ARGS=$DEPLOY build "$H/deploy.out" AMUX_CARGO_DEPLOY_TURN=1
ended "$last" && grep -q 'verdict=cargo_deploy_turn' "$H/deploy.out" && ok "the deploy runs past held turns and a waiting gate" || bad "the deploy waited: $(cat "$H/deploy.out")"
grep -q 'cargo_yields_to_gate' "$H/deploy.out" && bad "the deploy yielded to a gate" || ok "it yields to nobody"
[ ! -e "$T/slot-deploy" ] && [ ! -e "$T/slot-deploy.pid" ] && ok "it gives its turn back" || bad "its turn was left behind: $(ls "$T")"

# The same on a critical host, where every other build is held to one at a time.
ARGS=$DEPLOY build "$H/crit.out" AMUX_CARGO_DEPLOY_TURN=1 AMUX_CARGO_LOAD_PER_CORE=9.0
ended "$last" && ok "a critical host does not hold the deploy" || bad "a critical host held it: $(cat "$H/crit.out")"
grep -q 'cargo_host_critical_single_slot' "$H/crit.out" && bad "a critical host cut the deploy to one job" || ok "it keeps its job count"

# Only a deploy build may take the turn. A test run that asks for it waits
# (2026-12-22: one did at 12 jobs and held 17 GB beside the line).
ARGS="test --lib -h" build "$H/misuse.out" AMUX_CARGO_DEPLOY_TURN=1; misuse=$last
wait_for 'waiting for a slot\|cargo_yields_to_gate' "$H/misuse.out" && kill -0 "$misuse" 2>/dev/null && ok "a test run asking for the deploy turn waits" || bad "a test run took the deploy turn: $(cat "$H/misuse.out")"
grep -q 'verdict=cargo_deploy_turn_refused' "$H/misuse.out" && ok "and is told why" || bad "the refusal was silent"
kill "$misuse" 2>/dev/null; wait "$misuse" 2>/dev/null

# Without the flag the same build waits, so the cells above measure the flag.
ARGS=$DEPLOY build "$H/lane.out"; lane=$last
wait_for 'waiting for a slot\|cargo_yields_to_gate' "$H/lane.out" && kill -0 "$lane" 2>/dev/null && ok "a lane's build still waits" || bad "a lane's build did not wait"
rm -f -- "${T:?}/gate-waiting-${held:?}"; drop slot-1
ended "$lane" || bad "the lane's build never ran: $(cat "$H/lane.out")"

# While a deploy runs on a critical host, other builds wait for it.
hold slot-deploy
build "$H/other.out" AMUX_CARGO_LOAD_PER_CORE=9.0; other=$last
ARGS=$DEPLOY build "$H/two.out" AMUX_CARGO_DEPLOY_TURN=1; two=$last
sleep 5
kill -0 "$other" 2>/dev/null && ok "on a critical host other builds wait for the deploy" || bad "a lane's build ran beside the deploy on a critical host"
kill -0 "$two" 2>/dev/null && ok "a second deploy waits for the first" || bad "two deploys ran at once"
kill "$holder" 2>/dev/null; wait "$holder" 2>/dev/null   # killed: its turn and pid file stay
ended "$two" && ok "a killed deploy's turn is taken back" || bad "a dead deploy kept its turn: $(cat "$H/two.out")"
ended "$other" && ok "then the lane's build runs" || bad "the lane's build never ran: $(cat "$H/other.out")"

n=$(grep -c 'safe-cargo.sh" build --profile deploy' "$ROOT/scripts/rust-auto-build.sh")
m=$(grep 'safe-cargo.sh" build --profile deploy' "$ROOT/scripts/rust-auto-build.sh" | grep -c 'AMUX_CARGO_DEPLOY_TURN=1')
[ "$n" -gt 0 ] && [ "$n" = "$m" ] && ok "all $n deploy builds in the builder ask for the turn" || bad "$m of $n deploy builds in the builder ask for the turn"

[ "$fail" = 0 ] && echo "test-safe-cargo-deploy-turn: all checks passed" || { echo "test-safe-cargo-deploy-turn: FAILED"; exit 1; }
