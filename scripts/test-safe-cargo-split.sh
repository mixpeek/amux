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
# Family RCA 20261223-191820: one package builds the same pair, 11.3 GB beside 8.5.
first="test --no-run -p amux-server --lib --quiet"
two() { run bash "$ROOT/scripts/safe-cargo.sh" "$@"; [ "$(sed -n 1p "$T/calls" 2>/dev/null)" = "$first" ] && [ "$(sed -n 2p "$T/calls")" = "$*" ] && [ "$(wc -l < "$T/calls" | tr -d ' ')" = 2 ] \
  && ok "split: $*" || bad "not split: $* -> $(tr '\n' '|' < "$T/calls" 2>/dev/null)"; }
one() { run bash "$ROOT/scripts/safe-cargo.sh" "$@"; [ "$(cat "$T/calls" 2>/dev/null)" = "$*" ] && ok "whole: $*" || bad "split: $* -> $(tr '\n' '|' < "$T/calls" 2>/dev/null)"; }
two test -p amux-server --lib --test vault_spend_limits -- api::v spending_limits
two test -p amux-server
two nextest run --package amux-server --lib --tests
one test -p amux-server --test board_api
one test -p amux-core
one test -p amux-server --release
one test -p amux-server --lib -- --test
# Family RCA 20261224-041728: a commit hook's workspace clippy, 10.6 GB beside 7.4.
chk() { first="$1"; shift; two "$@"; }
chk "clippy --workspace --lib --quiet -- -D warnings" clippy --workspace --all-targets --quiet -- -D warnings
grep -q 'verdict=cargo_lib_check_first' "$T/out" && ok "it says so (verdict=cargo_lib_check_first)" || bad "no verdict: $(tail -3 "$T/out")"
chk "check -p amux-server --lib" check -p amux-server --lib --tests
grep -c 'build(s) at a time, each capped' "$T/out" | grep -qx 1 && ok "both steps run in one turn of the build line" || bad "turns taken: $(grep -c 'build(s) at a time, each capped' "$T/out")"
printf '#!/bin/sh\necho "$*" >> "%s/calls"\necho "error: the library is broken" >&2\nexit 101\n' "$T" > "$T/bin/cargo"
run bash "$ROOT/scripts/safe-cargo.sh" clippy --workspace --all-targets; _rc=$?
[ "$_rc" = 101 ] && [ "$(wc -l < "$T/calls" | tr -d ' ')" = 1 ] && grep -q 'the library is broken' "$T/out" && grep -q 'verdict=cargo_lib_check_failed' "$T/out" \
  && ok "a library that fails stops there, with its error and exit code" || bad "failed library: rc $_rc calls $(tr '\n' '|' < "$T/calls") $(tail -2 "$T/out")"
printf '#!/bin/sh\necho "$*" >> "%s/calls"\n' "$T" > "$T/bin/cargo"
one check -p amux-core --all-targets
one clippy --workspace --all-targets --release
one check --workspace -- --all-targets
[ "$fail" = 0 ] && echo "test-safe-cargo-split: all checks passed" || { echo "test-safe-cargo-split: FAILED"; exit 1; }
