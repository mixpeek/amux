#!/usr/bin/env bash
# test-land-cancel-pid-reuse.sh [amux]: a detached land's record names a pid,
# and pids are reused. backend, 2026-12-26: `amux land --status` offered
# `--cancel 69758` and `--cancel --all` (which stops the whole process group)
# for a pid that was by then another worker's claude session. Status and
# cancel must check that the pid is still that land, drop a stale record, and
# send no signal to the process now holding the pid.
set -euo pipefail
AM="${1:-$(cd "$(dirname "$0")/.." && pwd)/amux}"
AM="$(cd "$(dirname "$AM")" && pwd)/$(basename "$AM")"
H="$(mktemp -d "${TMPDIR:-/tmp}/lpr.XXXXXX")"
mkdir -p "$H/.amux/locks/detached" "$H/.amux/logs/land" "$H/repo"; : > "$H/.amux/logs/land.log"
git -C "$H/repo" init -q
git -C "$H/repo" remote add origin "https://example.invalid/lpr.git"
fail=0
ok() { echo "ok   $1"; }
bad() { echo "FAIL $1"; fail=1; }
alive() { kill -0 "$1" 2>/dev/null && echo yes || echo no; }
started() { LC_ALL=C date -j -f "%a %b %e %T %Y" "$(LC_ALL=C ps -o lstart= -p "$1" | sed 's/^ *//')" +%s 2>/dev/null \
  || date -d "$(ps -o lstart= -p "$1")" +%s; }
spawn() { perl -e 'setpgrp(0,0); exec @ARGV' sleep 300 >/dev/null 2>&1 & echo $!; }

# Two processes that are NOT lands hold pids that old records name.
OLD="$(spawn)"; NEW="$(spawn)"; LAND="$(spawn)"
sleep 1
# Old-format record (3 lines), written an hour before its pid's process started.
printf 'me\n%s\n%s\n' "$H/a.log" "$H/repo" > "$H/.amux/locks/detached/$OLD"
touch -t "$(date -v-1H +%Y%m%d%H%M.%S 2>/dev/null || date -d '-1 hour' +%Y%m%d%H%M.%S)" "$H/.amux/locks/detached/$OLD"
# New-format record whose start time is not the process's.
printf 'me\n%s\n%s\n%s\n' "$H/b.log" "$H/repo" "$(( $(started "$NEW") - 3600 ))" > "$H/.amux/locks/detached/$NEW"
# A real land: the record carries its process's start time.
printf 'me\n%s\n%s\n%s\n' "$H/c.log" "$H/repo" "$(started "$LAND")" > "$H/.amux/locks/detached/$LAND"

st="$(cd "$H/repo" && HOME="$H" AMUX_WORKER=me AMUX_SESSION=me bash "$AM" land --status 2>&1)"
printf '%s\n' "$st" | grep -q "your detached land: pid $LAND " && ok "status lists the real land" || bad "status did not list the real land: $st"
printf '%s\n' "$st" | grep -q "your detached land: pid $OLD " && bad "status offered a reused pid (old record): $st" || ok "status does not offer a reused pid (old record)"
printf '%s\n' "$st" | grep -q "your detached land: pid $NEW " && bad "status offered a reused pid (new record): $st" || ok "status does not offer a reused pid (new record)"

out="$(cd "$H/repo" && HOME="$H" AMUX_WORKER=me AMUX_SESSION=me bash "$AM" land --cancel --all 2>&1)"
sleep 2
[ "$(alive "$OLD")" = yes ] && ok "the process now holding an old record's pid got no signal" || bad "a reused pid was killed (old record): $out"
[ "$(alive "$NEW")" = yes ] && ok "the process now holding a new record's pid got no signal" || bad "a reused pid was killed (new record): $out"
[ "$(alive "$LAND")" = no ] && ok "the real land is cancelled" || bad "the real land still runs: $out"
[ ! -e "$H/.amux/locks/detached/$OLD" ] && [ ! -e "$H/.amux/locks/detached/$NEW" ] && ok "stale records are removed" || bad "a stale record is still there"
[ "$(grep -c 'verdict=land_detached_record_stale' "$H/.amux/logs/land.log" 2>/dev/null || echo 0)" -ge 2 ] && ok "each stale record is logged" || bad "stale records not logged: $(cat "$H/.amux/logs/land.log" 2>/dev/null)"

kill -TERM -- "-$OLD" "-$NEW" "-$LAND" 2>/dev/null || true   # LAND is already gone: --cancel stopped it
wait 2>/dev/null || true
rm -rf -- "${H:?}"
[ "$fail" = 0 ] && echo "land-cancel-pid-reuse: PASS" || echo "land-cancel-pid-reuse: FAIL"
exit $fail
