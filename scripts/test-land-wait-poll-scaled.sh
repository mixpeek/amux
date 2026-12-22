#!/usr/bin/env bash
# test-land-wait-poll-scaled.sh [amux]: a waiter far back in the queue polls
# less often (desktop RCA 20261202-193200: 77 waiters at 30 s were ~390 forks
# a second and a load of 100+ on 28 cores), and still wakes at once when the
# holder takes it into a batch, so a long poll never delays its result.
set -uo pipefail
AM="${1:-$(cd "$(dirname "$0")/.." && pwd)/amux}"
AM="$(cd "$(dirname "$AM")" && pwd)/$(basename "$AM")"
H="$(mktemp -d "${TMPDIR:-/tmp}/lwp.XXXXXX")"; mkdir -p "$H/.amux/logs/land"
cd "$H" || exit 1
git init -q --bare --initial-branch=main origin.git
git clone -q origin.git base 2>/dev/null
git -C base config user.email t@t; git -C base config user.name t
echo a > base/f; git -C base add f; git -C base commit -qm base; git -C base push -q origin HEAD:main 2>/dev/null
L="l1 l2 l3 l4 l5"
for l in $L; do
  git -C base worktree add -q --detach "$H/$l" origin/main 2>/dev/null
  echo "$l" > "$l/$l"; git -C "$l" add "$l"; git -C "$l" commit -qm "$l change"
done
key="$(printf '%s %s' "$(git -C l1 remote get-url origin)" main | shasum | cut -c1-16)"
lock="$H/.amux/locks/land-$key"; mkdir -p "$lock"
sleep 300 & holder=$!
echo "$holder" > "$lock/pid"; echo first-holder > "$lock/who"; date +%s > "$lock/since"
ps -o lstart= -p "$holder" | tr -s ' ' > "$lock/start"
tickets() { local t c=0; for t in "$lock.q"/*; do [ -e "$t" ] && c=$((c + 1)); done; echo "$c"; }
pids=()
# l2, the second in line, runs with counting stand-ins for what a poll starts.
mkdir -p "$H/shim"; : > "$H/calls"
for c in sed cat ls sort grep cut git date stat ps tr find sleep; do
  printf '#!/bin/sh\necho %s >> "%s"\nexec "%s" "$@"\n' "$c" "$H/calls" "$(command -v "$c")" > "$H/shim/$c"
done
chmod +x "$H/shim/"*
for l in $L; do
  n=$(tickets)
  P="$PATH"; [ "$l" != l2 ] || P="$H/shim:$PATH"
  (cd "$l" && PATH="$P" HOME="$H" AMUX_LAND_NOTIFY=0 AMUX_LAND_WAIT_POLL_S=1 AMUX_LAND_WAIT_POLL_PER_PLACE_S=40 AMUX_LAND_WAIT_POLL_MAX_S=90 \
     AMUX_WORKER="lwp-$l" exec bash "$AM" land --tries 1 > "$H/$l.out" 2>&1) & pids+=($!)
  for _ in $(seq 1 30); do [ "$(tickets)" -gt "$n" ] && break; sleep 0.5; done
  sleep 1
done
fail=0
[ "$(tickets)" = 5 ] && echo "ok   five waiters queued" || { echo "FAIL setup: $(ls "$lock.q" 2>/dev/null)"; fail=1; }
sleep 2
grep -q 'verdict=land_wait_poll_scaled place=5 poll_s=81' "$H/l5.out" \
  && echo "ok   the fifth waiter polls every 81s (1s base + 40s a place past the second), and says so" || { echo "FAIL no scaled poll: $(tail -3 "$H/l5.out")"; fail=1; }
grep -q 'land_wait_poll_scaled' "$H/l2.out" && { echo "FAIL the second waiter must keep the fast poll"; fail=1; } || echo "ok   the second waiter keeps the fast poll"
# What one poll starts (MSG-162392, 12-22): each read of the ticket, the lock
# and the line was its own sed, cat or ls | sort | grep | cut, about 38 processes
# a poll with the subshells around them, 24 of them commands.
: > "$H/calls"
for _ in $(seq 1 240); do [ "$(grep -c '^sleep' "$H/calls")" -ge 3 ] && break; sleep 0.5; done
polls=$(grep -c '^sleep' "$H/calls"); others=$(grep -vc '^sleep' "$H/calls")
{ [ "$polls" -ge 2 ] && [ "$others" -le $((polls * 12 + 12)) ]; } && echo "ok   a waiter's poll starts at most 12 commands ($others in $polls polls)" \
  || { echo "FAIL $others commands in $polls polls: $(sort "$H/calls" | uniq -c | tr '\n' ' ')"; fail=1; }
t0=$(date +%s); kill "$holder" 2>/dev/null
for p in "${pids[@]}"; do
  for _ in $(seq 1 120); do kill -0 "$p" 2>/dev/null || break; sleep 1; done
done
dt=$(( $(date +%s) - t0 ))
git -C base fetch -q origin
for l in $L; do git -C base cat-file -e "origin/main:$l" 2>/dev/null || { echo "FAIL $l never landed"; fail=1; }; done
[ "$dt" -lt 60 ] && echo "ok   all five landed in ${dt}s, under their 81s poll: a batched waiter wakes at once" \
  || { echo "FAIL took ${dt}s: a long poll delayed a batched waiter"; fail=1; }
kill "$holder" "${pids[@]}" 2>/dev/null; wait 2>/dev/null
cd / && rm -rf -- "${H:?}"
exit $fail
