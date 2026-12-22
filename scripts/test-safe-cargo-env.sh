#!/usr/bin/env bash
# test-safe-cargo-env.sh: tests run through safe-cargo.sh without the caller's
# AMUX_* scope env, as CI runs them (12-05: the amux lane's board-off switches
# failed 29 board and session tests in its land gates). safe-cargo's own
# AMUX_CARGO_* and AMUX_TEST_* stay; AMUX_TEST_KEEP_ENV=1 keeps everything; a
# build that is not a test is untouched. A stub cargo records what it saw.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
T="$(mktemp -d "${TMPDIR:-/tmp}/sce.XXXXXX")"; trap 'rm -rf -- "${T:?}"' EXIT
mkdir -p "$T/bin" "$T/target" "$T/home"
printf '#!/bin/sh\nenv | grep "^AMUX_" | cut -d= -f1 | sort > "%s/seen"\n' "$T" > "$T/bin/cargo"; chmod +x "$T/bin/cargo"
fail=0; ok() { echo "ok   $*"; }; bad() { echo "FAIL $*"; fail=1; }
# A private HOME keeps this out of the machine's real build line, where it waited
# behind gates past the push hooks' 900 s limit (2026-12-21).
run() { rm -f "$T/seen"; env HOME="$T/home" PATH="$T/bin:$PATH" CARGO_TARGET_DIR="$T/target" AMUX_CARGO_NICE=0 \
  AMUX_CARGO_SPLIT_LIB_TESTS=0 _TC_RECEIPT=1 AMUX_BOARD_DELEGATION=0 AMUX_DISPATCH_BACKLOG_WHEN_IDLE=0 AMUX_TEST_LIVE_TMUX=1 "$@" >"$T/out" 2>&1; }
run bash "$ROOT/scripts/safe-cargo.sh" test -p x
{ ! grep -qx AMUX_BOARD_DELEGATION "$T/seen" && ! grep -qx AMUX_DISPATCH_BACKLOG_WHEN_IDLE "$T/seen" \
  && grep -qx AMUX_TEST_LIVE_TMUX "$T/seen" && grep -qx AMUX_CARGO_NICE "$T/seen"; } \
  && ok "a test run drops the scope's AMUX_* and keeps safe-cargo's own" || bad "test env: $(tr '\n' ' ' < "$T/seen" 2>/dev/null)"
grep -q 'verdict=cargo_test_env_scrubbed n=' "$T/out" && ok "it says so (verdict=cargo_test_env_scrubbed)" || bad "no cargo_test_env_scrubbed line: $(tail -3 "$T/out")"
run env AMUX_TEST_KEEP_ENV=1 bash "$ROOT/scripts/safe-cargo.sh" test -p x
grep -qx AMUX_BOARD_DELEGATION "$T/seen" && ok "AMUX_TEST_KEEP_ENV=1 keeps the caller's env" || bad "keep env: $(tr '\n' ' ' < "$T/seen" 2>/dev/null)"
run bash "$ROOT/scripts/safe-cargo.sh" build -p x
grep -qx AMUX_BOARD_DELEGATION "$T/seen" && ok "a build is not a test: its env is untouched" || bad "build env: $(tr '\n' ' ' < "$T/seen" 2>/dev/null)"
[ "$fail" = 0 ] && echo "test-safe-cargo-env: all checks passed" || { echo "test-safe-cargo-env: FAILED"; exit 1; }
