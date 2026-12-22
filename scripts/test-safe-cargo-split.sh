#!/usr/bin/env bash
# test-safe-cargo-split.sh: a workspace test build through safe-cargo.sh builds
# the library test harnesses first (family RCA 20261201-142110: amux-server's
# lib and lib test compiled side by side at 17.3 GB). A stub cargo on PATH logs
# each call; the first call must be `test --no-run --workspace --lib`.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
T="$(mktemp -d "${TMPDIR:-/tmp}/scs.XXXXXX")"; trap 'rm -rf -- "${T:?}"' EXIT
mkdir -p "$T/bin" "$T/target" "$T/home"
printf '#!/bin/sh\necho "$*" >> "%s/calls"\n' "$T" > "$T/bin/cargo"; chmod +x "$T/bin/cargo"
fail=0; ok() { echo "ok   $*"; }; bad() { echo "FAIL $*"; fail=1; }
# A private HOME keeps this out of the machine's real build line, where it waited
# behind gates past the push hooks' 900 s limit (2026-12-21).
# _TC_RECEIPT=1 skips the test receipt, a git snapshot of about 20 s per call.
run() { rm -f "$T/calls"; env HOME="$T/home" _TC_RECEIPT=1 PATH="$T/bin:$PATH" CARGO_TARGET_DIR="$T/target" AMUX_CARGO_HOST_MB=98304 AMUX_CARGO_NICE=0 "$@" >"$T/out" 2>&1; }
run bash "$ROOT/scripts/safe-cargo.sh" nextest run --workspace -E 'kind(lib)'
[ "$(sed -n 1p "$T/calls" 2>/dev/null)" = "test --no-run --workspace --lib --quiet" ] && [ "$(sed -n 2p "$T/calls")" = "nextest run --workspace -E kind(lib)" ] \
  && ok "nextest --workspace: lib tests are built first, then the run" || bad "nextest calls: $(tr '\n' '|' < "$T/calls" 2>/dev/null)"
grep -q 'verdict=cargo_lib_tests_first' "$T/out" && ok "it says so (verdict=cargo_lib_tests_first)" || bad "no verdict: $(tail -3 "$T/out")"
run bash "$ROOT/scripts/safe-cargo.sh" test --workspace --no-run
[ "$(wc -l < "$T/calls" | tr -d ' ')" = 2 ] && ok "cargo test --workspace: split too" || bad "test calls: $(tr '\n' '|' < "$T/calls")"
run bash "$ROOT/scripts/safe-cargo.sh" test -p amux-server --lib clipboard
[ "$(wc -l < "$T/calls" | tr -d ' ')" = 1 ] && ok "a single-package or --lib run is not split" || bad "-p run: $(tr '\n' '|' < "$T/calls")"
run env AMUX_CARGO_SPLIT_LIB_TESTS=0 bash "$ROOT/scripts/safe-cargo.sh" nextest run --workspace
[ "$(wc -l < "$T/calls" | tr -d ' ')" = 1 ] && ok "AMUX_CARGO_SPLIT_LIB_TESTS=0 turns it off" || bad "off: $(tr '\n' '|' < "$T/calls")"
run env AMUX_CARGO_HOST_MB=262144 bash "$ROOT/scripts/safe-cargo.sh" nextest run --workspace
[ "$(wc -l < "$T/calls" | tr -d ' ')" = 1 ] && ok "a 256 GB host is not split by default" || bad "big host: $(tr '\n' '|' < "$T/calls")"
run bash "$ROOT/scripts/safe-cargo.sh" check --workspace
[ "$(wc -l < "$T/calls" | tr -d ' ')" = 1 ] && ok "a check is not split" || bad "check: $(tr '\n' '|' < "$T/calls")"
[ "$fail" = 0 ] && echo "test-safe-cargo-split: all checks passed" || { echo "test-safe-cargo-split: FAILED"; exit 1; }
