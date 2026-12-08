#!/usr/bin/env bash
# test-resources-guard-line.sh: `amux resources` prints the boundary guard's own
# verdict and limits beside the server's level (mixpeek-meta-worker, 2026-12-05:
# the server read "ok" on a box whose guard refused heavy commands as critical).
# The repo's guard and registry are loaded from a scratch AMUX_HOME, with a fixed
# host reading (AMUX_BOUNDARIES_HOST_SAMPLE), so the verdict is known.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
T="$(mktemp -d "${TMPDIR:-/tmp}/rgl.XXXXXX")"; trap 'rm -rf "$T"' EXIT
mkdir -p "$T/hooks"; cp "$ROOT/scripts/hooks/boundary-guard.py" "$T/hooks/"; cp "$ROOT/boundaries.toml" "$T/hooks/"
F="$T/fn.sh"; sed -n '/^_resources_guard_line() {/,/^}/p' "$ROOT/amux" > "$F"
fail=0
[ -s "$F" ] || { echo "FAIL _resources_guard_line is not in the CLI"; exit 1; }
grep -q '^  _resources_guard_line$' "$ROOT/amux" && echo "ok   amux resources prints the guard line" || { echo "FAIL cmd_resources does not call it"; fail=1; }
run() { AMUX_HOME="$T" AMUX_BOUNDARIES_HOST_SAMPLE="$1" bash -c ". '$F'; _resources_guard_line"; }
o=$(run '{"ncpu": 4, "load5": 12.0}')
printf '%s' "$o" | grep -q '^Guard    critical (load 12.0 on 4 cores (3.00/core)): heavy commands are REFUSED' && echo "ok   a critical box says heavy commands are refused, and why" || { echo "FAIL critical: $o"; fail=1; }
printf '%s' "$o" | grep -q 'load/core strained 1.5, critical 2.5.*verdict=resources_guard_verdict' && echo "ok   the guard's limits are printed" || { echo "FAIL limits: $o"; fail=1; }
o=$(run '{"ncpu": 4, "load5": 1.0}')
printf '%s' "$o" | grep -q '^Guard    ok: heavy commands run' && echo "ok   a quiet box reads ok" || { echo "FAIL ok: $o"; fail=1; }
o=$(AMUX_HOME="$T/none" bash -c ". '$F'; _resources_guard_line")
printf '%s' "$o" | grep -q '^Guard    not installed' && echo "ok   a missing guard says so" || { echo "FAIL missing: $o"; fail=1; }
printf 'raise SystemExit(3)\n' > "$T/hooks/boundary-guard.py"
o=$(AMUX_HOME="$T" bash -c ". '$F'; _resources_guard_line")
printf '%s' "$o" | grep -q '^Guard    unmeasured' && echo "ok   a guard that cannot be read is unmeasured, never ok" || { echo "FAIL broken guard: $o"; fail=1; }
exit $fail
