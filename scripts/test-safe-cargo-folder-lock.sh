#!/usr/bin/env bash
# test-safe-cargo-folder-lock.sh: a build whose target folder another cargo has
# locked takes no build turn, so a build in another folder runs meanwhile
# (owner, 2026-12-22: a build held the only turn for an hour waiting on that
# lock, with seven releases behind it). Runs only `--version` in a private HOME.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
fail=0; ok() { echo "ok   $*"; }; bad() { echo "FAIL $*"; fail=1; }
H="$(mktemp -d "${TMPDIR:-/tmp}/sc-lock.XXXXXX")" || exit 1
T="${H:?}/.amux/cargo-throttle"; mkdir -p "$T" "$H/busy/debug" "$H/other"
pids=""
trap 'for p in $pids; do kill "$p" 2>/dev/null; done; rm -rf -- "${H:?}"' EXIT
export RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}" CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}"
unset AMUX_CARGO_GATE_FIRST AMUX_CARGO_DEPLOY_TURN AMUX_CARGO_LOCK_CHECK
build() { # <folder> <out> [VAR=value...]
  local t="$1" o="$2"; shift 2
  env HOME="$H" AMUX_CARGO_LOAD_PER_CORE=1.0 AMUX_CARGO_MAX_CONCURRENT=1 CARGO_TARGET_DIR="$H/$t" "$@" \
    bash "$ROOT/scripts/safe-cargo.sh" --version >/dev/null 2>"$o" &
  last=$!; pids="$pids $last"
}
wait_for() { local i=0; while ! grep -q "$1" "$2" 2>/dev/null && [ "$i" -lt 80 ]; do sleep 0.5; i=$((i + 1)); done; grep -q "$1" "$2"; }
ended() { local i=0; while kill -0 "$1" 2>/dev/null && [ "$i" -lt 80 ]; do sleep 0.5; i=$((i + 1)); done; ! kill -0 "$1" 2>/dev/null; }

# Another cargo builds in "busy": the same flock on the same file.
: > "$H/busy/debug/.cargo-lock"
python3 -c 'import fcntl,sys,time
f = open(sys.argv[1], "r+"); fcntl.flock(f, fcntl.LOCK_EX); open(sys.argv[2], "w").close(); time.sleep(600)' "$H/busy/debug/.cargo-lock" "$H/locked" & locker=$!; pids="$pids $locker"
i=0; while [ ! -e "$H/locked" ] && [ "$i" -lt 60 ]; do sleep 0.5; i=$((i + 1)); done

build busy "$H/busy.out"; busy=$last
wait_for 'verdict=cargo_folder_locked_no_turn' "$H/busy.out" && ok "a build whose folder is locked says so" || bad "no word of the lock: $(cat "$H/busy.out")"
kill -0 "$busy" 2>/dev/null && [ ! -d "$T/slot-1" ] && ok "and takes no turn" || bad "it took the turn: $(ls "$T")"
grep -q 'already running' "$H/busy.out" && bad "it blames builds that are not running" || ok "it does not blame the line"
build other "$H/other.out"
ended "$last" && ok "a build in another folder runs meanwhile" || bad "it waited: $(cat "$H/other.out")"
build busy "$H/off.out" AMUX_CARGO_LOCK_CHECK=0
ended "$last" && ok "AMUX_CARGO_LOCK_CHECK=0 takes the turn as before" || bad "the off switch still waits: $(cat "$H/off.out")"
kill -0 "$busy" 2>/dev/null && ok "the first one still waits" || bad "it ran against a locked folder"

kill "$locker"; wait "$locker" 2>/dev/null
ended "$busy" && ok "it runs once the folder is free" || bad "it never ran: $(cat "$H/busy.out")"
build busy "$H/free.out"
ended "$last" && ! grep -q cargo_folder_locked "$H/free.out" && ok "an unlocked folder is not called locked" || bad "false lock: $(cat "$H/free.out")"

[ "$fail" = 0 ] && echo "test-safe-cargo-folder-lock: all checks passed" || { echo "test-safe-cargo-folder-lock: FAILED"; exit 1; }
