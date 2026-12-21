#!/usr/bin/env bash
# test-safe-cargo-quiet-wait.sh: a build waiting for a turn starts no process
# while it waits (amux lane, 12-21: 22 waiters were the parent of 197 of 1,148
# processes born in 30 s and kept the host critical).
#
# Every external the wait used (sleep, date, awk, cat, mkdir, sysctl) is a shim
# on PATH that logs its name. Both slots are held; after the waiter says it is
# waiting, nothing may be logged for 8 s, across four polls.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
fail=0; ok() { echo "ok   $*"; }; bad() { echo "FAIL $*"; fail=1; }
H="$(mktemp -d "${TMPDIR:-/tmp}/sc-quiet.XXXXXX")"
held=""; w=""
trap 'kill $held $w 2>/dev/null; rm -rf -- "${H:?}"' EXIT
export RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}" CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}"
mkdir -p "$H/shim" "$H/.amux/cargo-throttle"
for c in sleep date awk cat mkdir sysctl nproc ps; do
  real="$(command -v "$c" || echo /usr/bin/false)"
  printf '#!/bin/bash\necho %s >> "%s/spawned"\nexec "%s" "$@"\n' "$c" "$H" "$real" > "$H/shim/$c"
  chmod +x "$H/shim/$c"
done
for n in 1 2; do
  mkdir "$H/.amux/cargo-throttle/slot-$n"
  sleep 120 & held="$held $!"; echo "$!" > "$H/.amux/cargo-throttle/slot-$n.pid"
done

wait_until() { local i=0; while ! grep -q "$1" "$2" 2>/dev/null && [ "$i" -lt 40 ]; do sleep 0.5; i=$((i + 1)); done; grep -q "$1" "$2"; }
# The system load path, so the 30 s recheck is what keeps sysctl quiet.
env -u AMUX_CARGO_LOAD_PER_CORE -u AMUX_CARGO_LOAD_FILE HOME="$H" PATH="$H/shim:$PATH" \
  bash "$ROOT/scripts/safe-cargo.sh" --version >/dev/null 2>"$H/out" & w=$!
wait_until 'waiting for a slot' "$H/out" && ok "it waits for a slot" || bad "it did not wait: $(cat "$H/out")"
sleep 1; : > "$H/spawned"; sleep 8
n=$(grep -c . "$H/spawned" 2>/dev/null || true); n=${n:-0}
[ "$n" = 0 ] && ok "it started no process in 8 s of waiting" || bad "it started $n process(es) while waiting: $(sort "$H/spawned" | uniq -c | tr '\n' ' ')"
kill -0 "$w" 2>/dev/null && ok "and it is still waiting" || bad "it stopped waiting: $(cat "$H/out")"

# A freed slot is still taken promptly.
{ kill $held; wait $held; } 2>/dev/null; held=""
i=0; while kill -0 "$w" 2>/dev/null && [ "$i" -lt 20 ]; do sleep 0.5; i=$((i + 1)); done
kill -0 "$w" 2>/dev/null && bad "it did not take a freed slot within 10 s" || ok "it takes a freed slot"

[ "$fail" = 0 ] && echo "test-safe-cargo-quiet-wait: all checks passed" || { echo "test-safe-cargo-quiet-wait: FAILED"; exit 1; }
