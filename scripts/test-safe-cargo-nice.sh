#!/usr/bin/env bash
# test-safe-cargo-nice.sh: safe-cargo.sh runs cargo at nice 10 by default
# (cpu RCA 20261201-111538: commit-hook clippy and lane builds ran at full
# priority), keeps a caller already at or above it, and AMUX_CARGO_NICE=0 keeps
# the caller's niceness. A stub cargo on PATH records the niceness it ran at.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
T="$(mktemp -d "${TMPDIR:-/tmp}/scn.XXXXXX")"; trap 'rm -rf -- "${T:?}"' EXIT
mkdir -p "$T/bin" "$T/target" "$T/home"
printf '#!/bin/sh\nps -o nice= -p $$ | tr -d " " > "%s/nice"\n' "$T" > "$T/bin/cargo"; chmod +x "$T/bin/cargo"
fail=0; ok() { echo "ok   $*"; }; bad() { echo "FAIL $*"; fail=1; }
# A private HOME keeps this out of the machine's real build line, where it waited
# behind gates past the push hooks' 900 s limit (2026-12-21).
run() { rm -f "$T/nice"; env HOME="$T/home" PATH="$T/bin:$PATH" CARGO_TARGET_DIR="$T/target" "$@" bash "$ROOT/scripts/safe-cargo.sh" --version >"$T/out" 2>&1; cat "$T/nice" 2>/dev/null || echo none; }
base="$(ps -o nice= -p $$ | tr -d ' ')"
want=$(( base > 10 ? base : 10 ))
got="$(run)"; [ "$got" = "$want" ] && ok "cargo runs at nice $want by default" || bad "default ran at nice $got, want $want: $(tail -3 "$T/out")"
[ "$base" -ge 10 ] || { grep -q 'verdict=cargo_niced' "$T/out" && ok "it says so (verdict=cargo_niced)" || bad "no cargo_niced line: $(tail -3 "$T/out")"; }
got="$(run AMUX_CARGO_NICE=0)"; [ "$got" = "$base" ] && ok "AMUX_CARGO_NICE=0 keeps the caller's nice ($base)" || bad "AMUX_CARGO_NICE=0 ran at $got, want $base"
got="$(run nice -n 12 env)"; [ "$got" = "$(( base + 12 > 19 ? 19 : base + 12 ))" ] && ok "a caller already niced past 10 is left as it is" || bad "a niced caller ran at $got"
[ "$fail" = 0 ] && echo "test-safe-cargo-nice: all checks passed" || { echo "test-safe-cargo-nice: FAILED"; exit 1; }
