#!/usr/bin/env bash
# test-land-remote-lease.sh [amux]: two machines landing on one repo take one
# lease on the remote, refs/amux/land-lock/<branch> (mixpeek-meta-worker,
# 2026-11-06: the mixpeek-dev VM's green batch lost its push twice to this
# Mac's queue, because each machine held only its own local lock). Cases from
# mixpeek-cicd's review:
#   1. a land holds the lease through its gate (the hook sees it), its lease
#      pushes skip the hook, and it releases the lease after the push
#   2. two lands from two checkouts against one bare remote: the second waits
#      for the first's lease and then lands on top
#   3. a fresh lease another machine holds keeps this land out (nothing pushed,
#      the lease untouched), and the wait names the holder and the lease's age
#   4. another machine's lease past its expiry plus the skew margin is taken
#      over; inside the margin it is still held
#   5. a lease left by a killed land on this machine is taken over at once
#   6. a renewal that loses its compare-and-swap stops its own push
#   7. AMUX_LAND_REMOTE_LEASE=off lands without touching the ref
#   8. a remote unreadable for a few beats mid-gate is the network, not a lost
#      lease: the land keeps its lease and lands (land gate review)
# From mixpeek-cicd's review of 9f52808bb..d11c0b645:
#   9. a holder waiting on a held remote lease past --max-hold keeps its local
#      lock: the next local land does not take it over (item 1)
#  10. a lease taken over on the remote while the heartbeat stalls refuses the
#      push, read before the push (item 2)
#  11. back-to-back lands on one machine yield to the other machine's waiter,
#      so the two alternate (item 4); the waiter announces itself on
#      refs/amux/land-wait/<branch>/ and removes the announcement after
#  16. a back-to-back land with no announced waiter takes the lease at once
#      (the unconditional yield cost every reland 20-40 s, 2026-11-12)
#  17. the heartbeat's nap dies with the heartbeat
#  12. a timeout on the remote lease alerts (item 5)
#  14. a renewal pushed between the pre-push check's two reads is our own lease,
#      not someone else's: the land pushes and releases it (mxp-gs12,
#      2026-11-10 12:53:32Z lost a green merge-queue run to this)
#  15. a refusal for someone else's lease leaves that lease alone and says it
#      was not released
#  18. a land that needs another attempt hands the lease to the other machine's
#      announced waiter first, so one machine's queue cannot keep the other's
#      out for a whole hold (mixpeek-meta-worker, 2026-11-22: 31+ min)
#  19. `amux land --lease-check` in a pre-push hook refuses a bare push under
#      another land's lease, not an expired one or land's own push; and a lost
#      push names the commit that moved the branch under the lease
#      (mxp-decomp, 2026-11-23: ci/tip/land.sh landed d0dff040f6 that way)
#  20. a --priority land does not yield to the other machine's ordinary
#      waiter, and still yields to a priority one (mixpeek-meta-worker,
#      2026-11-25: a production S1 fix waited out an ordinary land)
#  21. a heartbeat renewal that lands at the release (rl-sha one behind the
#      remote) is still released: the lease on the remote is our own
#      (mxp-gs12, 2026-11-25 13:54Z: release_failed left it for the TTL)
#  22. a commit whose message is over the exec argument limit (1.3 MB, past
#      Linux's 128 KiB per argument and macOS's 1 MiB per command line) is
#      replayed onto a moved main with its message intact (mixpeek-cicd,
#      2026-11-25 15:52Z: "Argument list too long" on a 189,880-byte message)
#  23. the yield to the other machine's waiter lasts until that waiter takes
#      the lease, however slowly it polls, and a land that itself waits
#      yields only to a waiter that started waiting before it
#      (mixpeek-meta-worker, 2026-11-25: mvs-infra's land on the Mac waited
#      3.5 h behind eight mixpeek-dev lands under a fixed 20-40 s yield)
#  24. a land started with an expired GH_TOKEN exported still reads and takes
#      the lease and lands: gh's credential helper prefers the env token, so a
#      detached land that outwaited it failed rc 7 at the head of the queue
#      (mixpeek-meta-worker, 2026-12-03, 3.7 h lost)
#  26. a holder is announced from its local lock on, while it prepares (here
#      its landing window), and the other machine's land yields to it instead
#      of taking the lease (mixpeek-meta-worker, 12-04: 410 no_yield on
#      mixpeek-dev while the Mac's holder prepared, unannounced)
#  27. a hung git fetch ends at AMUX_LAND_GIT_TIMEOUT_S (land_git_timeout)
#  28. a holder that makes no progress under the lease gives it back
#      (land_remote_lease_stalled_released; 12-05: mvs-infra's 6839 held main
#      103 min in a hung fetch) and pushes nothing in that attempt
#  29. a waiter whose wait-loop step outruns its ref's expiry keeps the ref
#      alive through a background beat, so another machine never reads it as
#      stale (mixpeek-cicd's CI-queue-silent-drop item 4, 12-05: mvs-infra's
#      78172 had its live ref deleted three times)
#  30. a holder waiting on another machine's lease whose commit reaches main
#      meanwhile leaves at once, without the lease (L8, mixpeek-meta-worker
#      12-05: two lands waited 8-9 min for commits already landed)
#  31. a queued waiter whose working directory is deleted drops its ticket
#      and never takes the lock (L9: mvs-infra's 60006 took main, rc 7)
#  32. a holder whose local lock another land took over stops renewing the
#      remote lease and releases it (L7)
#  33. the fairness yield sees a waiter whose ref moved between ls-remote and
#      the fetch: it reads the fetched commit (L13: half of mixpeek-dev's
#      yields ended "stopped waiting" while the Mac waiter still waited)
#  34. while the beat runs it is the waiter ref's only writer, so no two pushes
#      of the ref overlap (mixpeek-cicd, 12-06: the wait loop pushed it too,
#      and the push that overlapped lost the remote's compare-and-swap, 85
#      land_remote_lease_announce_failed on mixpeek-dev and 29 on the Mac)
#  35. a waiter-ref push git refuses says what git said, credential masked
#  13. `amux land --cancel` (TERM to the land's process group, twice) and an
#      INT to the group both release the lease (mixpeek-cicd, 2026-11-06
#      23:52:20Z: a cancelled land left it held for the TTL)
set -uo pipefail
AM="${1:-$(cd "$(dirname "$0")/.." && pwd)/amux}"
AM="$(cd "$(dirname "$AM")" && pwd)/$(basename "$AM")"
# [part]: a or b runs that half of the cases (checks.yml runs the halves as two
# checks, in parallel); none runs them all.
PART="${2:-}"; part() { [ -z "$PART" ] || [ "$PART" = "$1" ]; }
case "$PART" in ''|a|b) ;; *) echo "FAIL unknown part '$PART' (a, b or none)"; exit 2 ;; esac
H="$(mktemp -d "${TMPDIR:-/tmp}/lrl.XXXXXX")"; mkdir -p "$H/.amux/logs/land"
trap 'cd / && rm -rf -- "${H:?}"' EXIT
cd "$H" || exit 1
git init -q --bare --initial-branch=main origin.git
REF=refs/amux/land-lock/main
mk() { # <dir>: a checkout whose hook records the lease and sleeps $H/gate-s seconds
  git clone -q origin.git "$1" 2>/dev/null
  git -C "$1" config user.email t@t; git -C "$1" config user.name t
  mkdir -p "$1/.git/hooks"
  cat > "$1/.git/hooks/pre-push" <<EOF
#!/bin/sh
echo hook >> "$H/hook-runs"
git ls-remote "$H/origin.git" $REF | awk '{print \$1}' > "$H/lease-during-gate"
sleep "\$(cat "$H/gate-s" 2>/dev/null || echo 0)"
while [ -e "$H/hold" ]; do sleep 0.2; done
# race-once: someone lands from checkout c during this gate, so this push loses
# the race and the land makes another attempt (case 18).
if [ -e "$H/race-once" ]; then rm -f "$H/race-once"; git -C "$H/c" push -q --no-verify origin HEAD:main; fi
exit 0
EOF
  chmod +x "$1/.git/hooks/pre-push"
}
mk a; (cd a && echo a > f && git add f && git commit -qm base && git push -q --no-verify origin HEAD:main 2>/dev/null)
mk b; echo 0 > "$H/gate-s"
fail=0
ok() { echo "ok   $*"; }; bad() { fail=1; echo "FAIL $*"; }
land() { # <checkout> <lane> [VAR=value ...]
  local d="$1" w="$2"; shift 2
  # Checkout b lands from its own HOME, as a second machine would: its own
  # local lock, so only the remote lease can serialize it with a.
  local home="$H"; [ "$d" = b ] && { home="$H/m2"; mkdir -p "$home/.amux/logs/land"; }
  (cd "$H/$d" && HOME="$home" AMUX_LAND_NOTIFY=0 AMUX_WORKER="$w" AMUX_LAND_REMOTE_LEASE_POLL_S=1 env "$@" bash "$AM" land --tries 2 --no-batch >"$H/$w.out" 2>&1)
}
commit() { # <checkout> <file> <content>
  git -C "$H/$1" fetch -q origin; git -C "$H/$1" reset -q --hard origin/main
  echo "$3" > "$H/$1/$2"; git -C "$H/$1" add "$2"; git -C "$H/$1" commit -qm "$2=$3"
}
main_has() { git -C "$H/a" fetch -q origin; git -C "$H/a" show "origin/main:$1" 2>/dev/null; }
lease_now() { git -C "$H/a" ls-remote origin "$REF" | awk '{print $1}'; }
waiters() { git -C "$H/a" ls-remote origin 'refs/amux/land-wait/*'; }   # announced waiters
other_lease() { # <holder> <expires_at>: a lease written by someone else
  local t c; t="$(git -C "$H/a" mktree </dev/null)"
  c="$(printf 'amux land lease\n\nholder=%s\nlane=vm-lane\nhead=abc1234\ntaken_at=%s\nexpires_at=%s\n' "$1" "$(( $(date +%s) - 90 ))" "$2" | git -C "$H/a" commit-tree "$t")"
  git -C "$H/a" push -q --no-verify --force origin "$c:$REF"; echo "$c"
}
L="$H/.amux/logs/land.log"
printf '#!/bin/sh\necho "$*" >> "%s/alert.log"\n' "$H" > "$H/alert"; chmod +x "$H/alert"
# Every case, not only the alert case: a land that times out on the lease runs
# `amux alert`, and with this temp HOME the CLI falls back to localhost:8824,
# the owner's real server. Cases three and four-skew paged the owner by email and
# iMessage (alerts 488 on 11-12, 493 and 494 on 11-17).
export AMUX_LAND_REMOTE_LEASE_ALERT_CMD="$H/alert"

if part a; then
# 1
commit a f b; : > "$H/hook-runs"
land a one; rc=$?
held="$(cat "$H/lease-during-gate" 2>/dev/null)"
[ "$rc" = 0 ] && [ "$(main_has f)" = b ] && [ -n "$held" ] && ok "a land holds the remote lease through its gate" || bad "1: rc=$rc lease during gate='$held': $(tail -2 "$H/one.out")"
[ -z "$(lease_now)" ] && ok "and releases it after the push" || bad "1: lease left behind"
[ "$(wc -l < "$H/hook-runs" | tr -d ' ')" = 1 ] && ok "the lease pushes skip the hook (it ran once)" || bad "1: hook ran $(wc -l < "$H/hook-runs") times"

# 16: a back-to-back land with nobody waiting takes the lease at once (it
# used to yield 20-40 s on every reland). A 30 s poll keeps case 1's release
# inside the yield window, so only the missing waiter can explain no yield.
commit a f b2
nap=$(( 40000 + $$ % 9000 ))   # a renewal interval no other run uses, so pgrep counts only ours
land a sixteen AMUX_LAND_REMOTE_LEASE_POLL_S=30 AMUX_LAND_REMOTE_LEASE_RENEW_S=$nap; rc=$?
[ "$rc" = 0 ] && [ "$(main_has f)" = b2 ] && grep -q 'verdict=land_remote_lease_no_yield' "$H/sixteen.out" && ! grep -q 'verdict=land_remote_lease_yield' "$H/sixteen.out" \
  && ok "a back-to-back land with no other waiter does not yield" || bad "16: rc=$rc f=$(main_has f): $(grep 'lease_' "$H/sixteen.out" | head -3)"
# 17: the heartbeat's nap dies with it: an orphaned `sleep RENEW_S` held the
# land's descriptors for up to five minutes after it exited.
n17="$(pgrep -f "^sleep $nap\$" | wc -l | tr -d ' ')"
[ "$n17" = 0 ] && ok "the heartbeat leaves no sleeping child behind" || bad "17: $n17 'sleep $nap' process(es) outlived the land"

# 2
# The first's gate holds until the second is waiting on its lease: a fixed
# 4 s gate let a loaded box start the second only after the first was done.
commit a f c; commit b g one; : > "$H/hold"
land a first & pa=$!
for _ in $(seq 1 240); do [ -n "$(lease_now)" ] && break; sleep 0.25; done
land b second & pb2=$!
for _ in $(seq 1 480); do grep -q 'verdict=land_remote_lease_wait' "$H/second.out" 2>/dev/null && break; sleep 0.25; done
rm -f "$H/hold"; wait "$pb2"; rb=$?; wait "$pa"; ra=$?
if [ "$ra" = 0 ] && [ "$rb" = 0 ] && [ "$(main_has f)" = c ] && [ "$(main_has g)" = one ]; then ok "two checkouts: both land, the second after the first"
else bad "2: ra=$ra rb=$rb f=$(main_has f) g=$(main_has g)"; fi
grep -q 'verdict=land_remote_lease_wait' "$H/second.out" && ok "the second waited on the first's lease" || bad "2: the second never waited: $(tail -3 "$H/second.out")"

# 3
commit a f d
theirs="$(other_lease vm-host:4242 $(( $(date +%s) + 600 )))"
land a three AMUX_LAND_REMOTE_LEASE_WAIT_S=3; rc=$?
[ "$rc" != 0 ] && [ "$(main_has f)" = c ] && [ "$(lease_now)" = "$theirs" ] && ok "a fresh lease held elsewhere keeps this land out and is left alone" || bad "3: rc=$rc f=$(main_has f)"
grep -q 'verdict=land_remote_lease_wait: main is being landed elsewhere by vm-host:4242 (vm-lane, head abc1234), lease age 9[0-9]s' "$L" \
  && ok "the wait names the holder and the lease's age" || bad "3: wait line: $(grep lease_wait "$L" | tail -1)"
[ -z "$(waiters)" ] && ok "a waiter that gave up removed its announcement" || bad "3: waiter refs left: $(waiters)"

# 4
other_lease vm-host:4242 $(( $(date +%s) - 5 )) >/dev/null
land a four-skew AMUX_LAND_REMOTE_LEASE_WAIT_S=2; rc=$?
[ "$rc" != 0 ] && [ "$(main_has f)" = c ] && ok "inside the skew margin an expired lease is still held" || bad "4: skew not honoured rc=$rc"
land a four AMUX_LAND_REMOTE_LEASE_SKEW_S=0; rc=$?
[ "$rc" = 0 ] && [ "$(main_has f)" = d ] && [ -z "$(lease_now)" ] && ok "past expiry and the margin it is taken over" || bad "4: rc=$rc f=$(main_has f)"

# 5
commit a f e
other_lease "$(hostname -s 2>/dev/null || hostname):999999" $(( $(date +%s) + 600 )) >/dev/null
land a five AMUX_LAND_REMOTE_LEASE_WAIT_S=2; rc=$?
[ "$rc" = 0 ] && [ "$(main_has f)" = e ] && grep -q 'whose process on this machine is gone' "$L" && ok "a killed land's lease on this machine is taken over at once" || bad "5: rc=$rc f=$(main_has f)"

# 6
commit a f lost; echo 6 > "$H/gate-s"; rm -f "$H/lease-during-gate"
land a six AMUX_LAND_REMOTE_LEASE_RENEW_S=1 & p6=$!
for _ in $(seq 1 80); do [ -s "$H/lease-during-gate" ] && break; sleep 0.25; done   # inside the gate
other_lease vm-host:4242 $(( $(date +%s) + 600 )) >/dev/null
wait "$p6"; rc=$?; echo 0 > "$H/gate-s"
[ "$rc" != 0 ] && [ "$(main_has f)" = e ] && ok "a renewal that loses its CAS stops its own push" || bad "6: rc=$rc f=$(main_has f)"
# Whichever guard saw it first, the heartbeat (lost) or the read before the
# push (not_ours), the refusal names the lease.
grep -qE 'verdict=land_remote_lease_(lost|not_ours)' "$H/six.out" && ok "the lost lease is logged" || bad "6: no lost line: $(grep -m2 lease_ "$H/six.out")"

# 8
git -C "$H/a" push -q --no-verify origin ":$REF" 2>/dev/null   # case 6 left the other machine's lease
commit a f outage; echo 5 > "$H/gate-s"; rm -f "$H/lease-during-gate"
land a eight AMUX_LAND_REMOTE_LEASE_RENEW_S=1 & p8=$!
for _ in $(seq 1 80); do [ -s "$H/lease-during-gate" ] && break; sleep 0.25; done   # inside the gate
mv "$H/origin.git" "$H/origin.away"; sleep 2.5; mv "$H/origin.away" "$H/origin.git"
wait "$p8"; rc=$?; echo 0 > "$H/gate-s"
[ "$rc" = 0 ] && [ "$(main_has f)" = outage ] && ! grep -q 'land_remote_lease_lost' "$H/eight.out" && ok "an unreadable remote for a few beats is not a lost lease" || bad "8: rc=$rc f=$(main_has f): $(grep -m1 lease_lost "$H/eight.out")"


# 23: the waiter comes round after 6 s, several poll intervals past the old
# fixed yield (one to two polls, POLL_S=1 here); the land holds off until it
# has taken the lease, waits on it, and lands after it.
git -C "$H/a" push -q --no-verify origin ":$REF" 2>/dev/null
vm23() { # <wait_since or empty>: the other machine's announcement
  local t c; t="$(git -C "$H/a" mktree </dev/null)"
  c="$(printf 'amux land lease\n\nholder=vm:2323\nlane=vm-slow\nhead=abc1234\ntaken_at=\nexpires_at=%s\npriority=0\nwait_since=%s\n' "$(( $(date +%s) + 600 ))" "$1" | git -C "$H/a" commit-tree "$t")"
  git -C "$H/a" push -q --no-verify --force origin "$c:refs/amux/land-wait/main/vm-2323"
}
vm23 ""
commit a f t23
land a t23 AMUX_LAND_REMOTE_LEASE_YIELD_MAX_S=60 AMUX_LAND_REMOTE_LEASE_SKEW_S=0 & p23=$!
sleep 6
other_lease vm:2323 $(( $(date +%s) + 4 )) >/dev/null
git -C "$H/a" push -q --no-verify origin ":refs/amux/land-wait/main/vm-2323"
wait "$p23"; rc=$?
[ "$rc" = 0 ] && [ "$(main_has f)" = t23 ] && grep -q 'verdict=land_remote_lease_yield_done: vm:2323 (vm-slow) took it after' "$H/t23.out" \
  && grep -q 'verdict=land_remote_lease_wait: .*vm:2323' "$H/t23.out" && [ -z "$(lease_now)" ] \
  && ok "the yield lasts until a slow waiter on the other machine takes the lease" || bad "23: rc=$rc f=$(main_has f): $(grep 'lease_' "$H/t23.out" | head -4)"
# A land waiting on a held lease announced first; the other machine's waiter
# announced later, so when the lease frees this land takes it without yielding.
other_lease vm:9999 $(( $(date +%s) + 3 )) >/dev/null
commit a f t23b
land a t23b AMUX_LAND_REMOTE_LEASE_SKEW_S=0 & p23=$!
for _ in $(seq 1 40); do grep -q 'lease_wait' "$H/t23b.out" 2>/dev/null && break; sleep 0.25; done
vm23 $(( $(date +%s) + 1000 ))
wait "$p23"; rc=$?
git -C "$H/a" push -q --no-verify origin ":refs/amux/land-wait/main/vm-2323" 2>/dev/null
[ "$rc" = 0 ] && [ "$(main_has f)" = t23b ] && ! grep -q 'verdict=land_remote_lease_yield:' "$H/t23b.out" \
  && ok "a waiter yields only to a waiter that started waiting before it" || bad "23b: rc=$rc f=$(main_has f): $(grep 'lease_' "$H/t23b.out" | head -4)"
fi
if part b; then
# 9
git -C "$H/a" push -q --no-verify origin ":$REF" 2>/dev/null
commit a f nine
theirs="$(other_lease vm-host:4242 $(( $(date +%s) + 600 )))"
(cd "$H/a" && HOME="$H" AMUX_LAND_NOTIFY=0 AMUX_WORKER=nine-a AMUX_LAND_REMOTE_LEASE_POLL_S=1 AMUX_LAND_REMOTE_LEASE_WAIT_S=10 \
  AMUX_LAND_REMOTE_LEASE_ALERT_CMD="$H/alert" bash "$AM" land --tries 1 --no-batch --max-hold 2 >"$H/nine-a.out" 2>&1) & p9=$!
sleep 4
(cd "$H/a" && HOME="$H" AMUX_LAND_NOTIFY=0 AMUX_WORKER=nine-b AMUX_LAND_REMOTE_LEASE_POLL_S=1 AMUX_LAND_REMOTE_LEASE_WAIT_S=3 \
  AMUX_LAND_REMOTE_LEASE_ALERT_CMD="$H/alert" bash "$AM" land --tries 1 --no-batch --max-hold 2 >"$H/nine-b.out" 2>&1) & p9b=$!
sleep 4
if grep -q 'taking over a lock' "$H/nine-b.out"; then bad "9: the next local land took over a lock whose holder waits on the remote lease"
else ok "a holder waiting on the remote lease past --max-hold keeps its local lock"; fi
wait "$p9" "$p9b" 2>/dev/null
[ "$(lease_now)" = "$theirs" ] && ok "and nobody on this machine took the other machine's lease" || bad "9: lease $(lease_now) theirs $theirs"

# 12 (case 9's holder timed out on the remote lease)
grep -q 'remote land lease' "$H/alert.log" 2>/dev/null && ok "a remote lease timeout alerts" || bad "12: no alert"

# 10
git -C "$H/a" push -q --no-verify origin ":$REF" 2>/dev/null
commit a f ten2
land a ten AMUX_LAND_REMOTE_LEASE_RENEW_S=1000 AMUX_LAND_TEST_PRE_PUSH_PAUSE_S=5 & p10=$!
for _ in $(seq 1 60); do [ -n "$(lease_now)" ] && break; sleep 0.25; done
sleep 1; other_lease vm-host:4242 $(( $(date +%s) + 600 )) >/dev/null
wait "$p10"; rc=$?
[ "$rc" != 0 ] && [ "$(main_has f)" != ten2 ] && grep -q 'verdict=land_remote_lease_not_ours' "$H/ten.out" \
  && ok "a lease taken over on the remote while the heartbeat stalls refuses the push" || bad "10: rc=$rc f=$(main_has f): $(grep -m1 'lease_' "$H/ten.out")"

# 15 (case 10's land was refused on someone else's lease)
[ "$(lease_now)" != "" ] && grep -q 'verdict=land_remote_lease_not_released' "$H/ten.out" && ! grep -q 'verdict=land_remote_lease_released' "$H/ten.out" \
  && ok "a refusal on someone else's lease leaves it and says it was not released" || bad "15: lease '$(lease_now)': $(grep 'lease_' "$H/ten.out" | tail -2)"

# 11
git -C "$H/a" push -q --no-verify origin ":$REF" 2>/dev/null
commit a f m1-first; commit b g m2; echo 0 > "$H/gate-s"
# An 8 s remote poll (production: 20 s), slower than the 5 s local lock poll,
# as in production: without the yield m1-second takes the lease before m2 polls.
# m1-first's gate holds until m2 has announced that it waits, as a real
# waiter has long before a 10-minute gate ends (on a loaded box m2 could
# reach the lease only after m1-first had released it).
: > "$H/hold"
land a m1-first AMUX_LAND_REMOTE_LEASE_POLL_S=8 & pa1=$!
for _ in $(seq 1 240); do [ -n "$(lease_now)" ] && break; sleep 0.25; done
land b m2 AMUX_LAND_REMOTE_LEASE_POLL_S=8 & pb=$!
# m2's own wait (see case 18): a bare waiter ref can be m1-first's own.
for _ in $(seq 1 240); do grep -q 'verdict=land_remote_lease_wait:' "$H/m2.out" 2>/dev/null && [ -n "$(waiters)" ] && break; sleep 0.25; done
[ -n "$(waiters)" ] && ok "a land waiting on the lease announces itself" || bad "11: m2 never announced: $(grep 'lease_' "$H/m2.out" | head -3)"
git -C "$H/c" fetch -q origin 2>/dev/null || mk c
git -C "$H/c" fetch -q origin; git -C "$H/c" reset -q --hard origin/main
echo m1-second > "$H/c/h"; git -C "$H/c" add h; git -C "$H/c" commit -qm "h=m1-second"
(cd "$H/c" && HOME="$H" AMUX_LAND_NOTIFY=0 AMUX_WORKER=m1-second AMUX_LAND_REMOTE_LEASE_POLL_S=8 bash "$AM" land --tries 3 --no-batch >"$H/m1-second.out" 2>&1) & pa2=$!
# m1-second queues on the local lock behind m1-first, then that gate ends.
for _ in $(seq 1 120); do [ -s "$H/m1-second.out" ] && break; sleep 0.25; done
sleep 2; rm -f "$H/hold"
wait "$pa1" "$pb" "$pa2"; echo 0 > "$H/gate-s"
order="$(git -C "$H/a" log --format=%s origin/main -3 2>/dev/null | tr '\n' ' ')"
git -C "$H/a" fetch -q origin; order="$(git -C "$H/a" log --format=%s origin/main -3 | tr '\n' ' ')"
case "$order" in "h=m1-second g=m2 f=m1-first "*) ok "back-to-back lands on one machine yield: the other machine's waiter lands in between" ;;
  *) bad "11: order on main (newest first): $order" ;; esac
# m2 polls every 8 s and m1-second's local lock every 5 s, so m2 can take the
# lease before m1-second reaches it; then m1-second waits on m2, and there is
# nothing to yield. Otherwise m1-second must have yielded, naming m2.
if grep -q 'verdict=land_remote_lease_wait: .*(m2, ' "$H/m1-second.out"; then ok "m2 took the lease first; m1-second waited on it"
else grep -q 'verdict=land_remote_lease_yield: .* and .*(m2) waits' "$H/m1-second.out" && ok "the yield is logged and names the waiter" || bad "11: no yield line: $(grep 'lease_' "$H/m1-second.out" | head -3)"; fi
[ -z "$(waiters)" ] && ok "every waiter removed its announcement" || bad "11: waiter refs left: $(waiters)"

# 13
# cancel: `amux land --cancel` on a detached land. INT: a land started the way a
# terminal starts one (its own process group, SIGINT at its default, which a
# background job in a non-interactive shell does not have), then INT to the group.
# The canceled land's pushes are slow, so its cleanup outlasts a few seconds
# (2026-12-19: cancel killed it after 3 s and the lease stayed on the remote).
mkdir -p "$H/slowbin"
printf '#!/bin/sh\nfor a in "$@"; do [ "$a" = push ] && [ -e "%s/slow-push" ] && sleep 6; done\nexec "%s" "$@"\n' "$H" "$(command -v git)" > "$H/slowbin/git"; chmod +x "$H/slowbin/git"
for sig in cancel INT; do
  git -C "$H/a" push -q --no-verify origin ":$REF" 2>/dev/null
  commit a f "sig-$sig"; echo 30 > "$H/gate-s"; rm -f "$H/lease-during-gate"
  if [ "$sig" = cancel ]; then
    (cd "$H/a" && PATH="$H/slowbin:$PATH" HOME="$H" AMUX_LAND_NOTIFY=0 AMUX_WORKER="sig-$sig" AMUX_LAND_REMOTE_LEASE_POLL_S=1 bash "$AM" land --detach --no-batch >/dev/null 2>&1)
  else
    (cd "$H/a" && HOME="$H" AMUX_LAND_NOTIFY=0 AMUX_WORKER="sig-$sig" AMUX_LAND_REMOTE_LEASE_POLL_S=1 python3 -c '
import os, signal, subprocess, sys
def fg(): os.setsid(); signal.signal(signal.SIGINT, signal.SIG_DFL)
p = subprocess.Popen(["bash", sys.argv[1], "land", "--no-batch"], preexec_fn=fg, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
open(sys.argv[2], "w").write(str(p.pid))' "$AM" "$H/int.pgid" &)
  fi
  for _ in $(seq 1 80); do [ -s "$H/lease-during-gate" ] && break; sleep 0.25; done   # inside the gate
  if [ "$sig" = cancel ]; then
    touch "$H/slow-push"
    (cd "$H/a" && HOME="$H" AMUX_WORKER="sig-$sig" bash "$AM" land --cancel >/dev/null 2>&1)
    rm -f "$H/slow-push"
  else
    kill -INT -- "-$(cat "$H/int.pgid")" 2>/dev/null
  fi
  for _ in $(seq 1 40); do [ -z "$(lease_now)" ] && break; sleep 0.25; done
  echo 0 > "$H/gate-s"
  [ -z "$(lease_now)" ] && grep -q "sig-$sig verdict=land_remote_lease_released" "$L" \
    && ok "a land stopped by $sig releases the remote lease" || bad "13 $sig: lease $(lease_now): $(grep "sig-$sig" "$L" | tail -2)"
done
git -C "$H/a" push -q --no-verify origin ":$REF" 2>/dev/null

# 14 runs after 11 and 13 on purpose: it lands from machine a, and case 11's
# first land from a then counted as a's back-to-back land and yielded to m2
# (CI: "order on main (newest first): h=m1-second f=m1-first g=m2", 2026-11-10
# and 11-11; it passed on a fast Mac). Case 11 needs a quiet machine a.
# 14: re-push our own lease with a later expiry while rl-sha still names the old one
git -C "$H/a" push -q --no-verify origin ":$REF" 2>/dev/null
commit a f fourteen
land a fourteen AMUX_LAND_REMOTE_LEASE_RENEW_S=1000 AMUX_LAND_TEST_PRE_PUSH_PAUSE_S=5 & p14=$!
for _ in $(seq 1 60); do [ -n "$(lease_now)" ] && break; sleep 0.25; done
sleep 1; ours="$(lease_now)"
renewed="$(git -C "$H/a" log -1 --format=%B "$ours" | sed "s/^expires_at=.*/expires_at=$(( $(date +%s) + 1200 ))/" | git -C "$H/a" commit-tree "$(git -C "$H/a" mktree </dev/null)")"
git -C "$H/a" push -q --no-verify "--force-with-lease=$REF:$ours" origin "$renewed:$REF"
wait "$p14"; rc=$?
[ "$rc" = 0 ] && [ "$(main_has f)" = fourteen ] && grep -q 'verdict=land_remote_lease_renewed_under_check' "$H/fourteen.out" \
  && ok "a renewal between the check's reads is our own lease: the land pushes" || bad "14: rc=$rc f=$(main_has f): $(grep 'lease_' "$H/fourteen.out" | tail -3)"
[ -z "$(lease_now)" ] && ok "and the renewed lease is released after the push" || bad "14: lease left: $(lease_now)"

# 18
git -C "$H/a" push -q --no-verify origin ":$REF" 2>/dev/null
commit a f e1; commit b g e2; echo 0 > "$H/gate-s"
[ -d "$H/c" ] || mk c
git -C "$H/c" fetch -q origin; git -C "$H/c" reset -q --hard origin/main
echo race > "$H/c/h"; git -C "$H/c" add h; git -C "$H/c" commit -qm "h=race"
: > "$H/hold"
# Reuse off: a stack pushed again at once keeps the lease; the handover is for a full round.
land a e1 AMUX_LAND_RACE_REUSE_MAX=0 & pa=$!
for _ in $(seq 1 240); do [ -n "$(lease_now)" ] && break; sleep 0.25; done
land b e2 & pb=$!
# e2's own wait, not any waiter ref: the holder announces itself while it
# prepares (fbc432340), so a bare "a waiter ref exists" can be e1's own.
for _ in $(seq 1 240); do grep -q 'verdict=land_remote_lease_wait:' "$H/e2.out" 2>/dev/null && [ -n "$(waiters)" ] && break; sleep 0.25; done
# e1's gate ends with a push from c landing first: e1 must make a second attempt.
: > "$H/race-once"; rm -f "$H/hold"
wait "$pa"; ra=$?; wait "$pb"; rb=$?
git -C "$H/a" fetch -q origin; order="$(git -C "$H/a" log --format=%s origin/main -3 | tr '\n' ' ')"
[ "$ra" = 0 ] && [ "$rb" = 0 ] && grep -q 'lost a race to a push outside land (attempt 1)' "$H/e1.out" \
  && ok "the holder lost its first push and made another attempt" || bad "18: ra=$ra rb=$rb: $(tail -3 "$H/e1.out")"
grep -q 'verdict=land_remote_lease_handover: .*(e2) waits' "$H/e1.out" \
  && ok "before it, the holder handed the lease to the other machine's waiter" || bad "18: no handover: $(grep 'lease_' "$H/e1.out" | tail -4)"
case "$order" in "f=e1 g=e2 h=race "*) ok "the waiter landed between the holder's attempts" ;;
  *) bad "18: order on main (newest first): $order" ;; esac
[ -z "$(lease_now)" ] && [ -z "$(waiters)" ] && ok "and the lease and every announcement are gone after" || bad "18: left: lease=$(lease_now) waiters=$(waiters)"
grep -q 'verdict=land_branch_moved_under_lease: main moved to [0-9a-f]* by .*h=race' "$H/e1.out" \
  && ok "the lost push names the commit that moved main under the lease" || bad "18: no moved-under-lease line: $(grep 'lost a race' -A1 "$H/e1.out" | tail -2)"

# 21: a renewal at the release is our own lease, and it is released
git -C "$H/a" push -q --no-verify origin ":$REF" 2>/dev/null
commit a f twentyone; echo 0 > "$H/gate-s"
land a twentyone AMUX_LAND_TEST_RENEW_AT_RELEASE=1; rc=$?
[ "$rc" = 0 ] && [ "$(main_has f)" = twentyone ] && [ -z "$(lease_now)" ] \
  && grep -q 'verdict=land_remote_lease_release_own_renewal' "$H/twentyone.out" && grep -q 'verdict=land_remote_lease_released' "$H/twentyone.out" \
  && ! grep -q 'land_remote_lease_release_failed' "$H/twentyone.out" \
  && ok "a renewal that lands at the release is our own lease and is released" \
  || bad "21: rc=$rc f=$(main_has f) lease=$(lease_now): $(grep 'lease_' "$H/twentyone.out" | tail -3)"

# 22: a message too long for one exec argument is replayed intact
git -C "$H/a" push -q --no-verify origin ":$REF" 2>/dev/null
commit a f before22; echo 0 > "$H/gate-s"
land a before22
git -C "$H/a" fetch -q origin; git -C "$H/a" reset -q --hard origin/main
commit b g moved22                             # main moves under a's next commit
git -C "$H/b" push -q --no-verify origin HEAD:main 2>/dev/null
echo big22 > "$H/a/f"; git -C "$H/a" add f
{ echo "f=big22"; echo; awk 'BEGIN { for (i = 0; i < 26000; i++) printf "staged path %06d of a large codegen commit\n", i }'; } > "$H/msg22"
git -C "$H/a" commit -q -F "$H/msg22"
want22="$(git -C "$H/a" log -1 --format=%B HEAD | wc -c | tr -d ' ')"
land a twentytwo; rc=$?
[ "$rc" = 0 ] || cp "$H/twentytwo.out" "${AMUX_TEST_KEEP_OUT:-/dev/null}" 2>/dev/null
git -C "$H/a" fetch -q origin
got22="$(git -C "$H/a" log -1 --format=%B origin/main | wc -c | tr -d ' ')"
[ "$rc" = 0 ] && [ "$(main_has f)" = big22 ] && [ "$(main_has g)" = moved22 ] && [ "$want22" -gt 1100000 ] && [ "$got22" = "$want22" ] \
  && ! grep -q 'Argument list too long' "$H/twentytwo.out" \
  && ok "a ${want22}-byte message is replayed onto a moved main intact" \
  || bad "22: rc=$rc f=$(main_has f) g=$(main_has g) bytes want=$want22 got=$got22: $(grep -m2 -i 'argument\|error' "$H/twentytwo.out")"

# 19: amux land --lease-check in a pre-push hook keeps a push outside land
# (mixpeek's ci/tip/land.sh, 2026-11-23 03:36:37Z) from landing under a lease
# another land holds, and lets land's own push through.
mkchk() { # <dir>: a checkout whose pre-push runs only the lease check
  git clone -q origin.git "$H/$1" 2>/dev/null
  git -C "$H/$1" config user.email t@t; git -C "$H/$1" config user.name t
  printf '#!/bin/sh\nbash "%s" land --lease-check "$1"\n' "$AM" > "$H/$1/.git/hooks/pre-push"; chmod +x "$H/$1/.git/hooks/pre-push"
}
git -C "$H/a" push -q --no-verify origin ":$REF" 2>/dev/null
[ -d "$H/k" ] || mkchk k
git -C "$H/k" fetch -q origin; git -C "$H/k" reset -q --hard origin/main
echo bare > "$H/k/i"; git -C "$H/k" add i; git -C "$H/k" commit -qm "i=bare"
theirs="$(other_lease vm-host:4242 $(( $(date +%s) + 600 )))"
git -C "$H/k" push origin HEAD:main >"$H/k19.out" 2>&1; rc=$?
[ "$rc" != 0 ] && [ -z "$(main_has i)" ] && grep -q 'verdict=land_lease_push_refused: main is being landed by vm-host:4242 (vm-lane)' "$H/k19.out" \
  && ok "a bare push under another land's lease is refused by --lease-check, naming the holder" || bad "19: rc=$rc i=$(main_has i): $(tail -2 "$H/k19.out")"
other_lease vm-host:4242 $(( $(date +%s) - 600 )) >/dev/null
git -C "$H/k" push origin HEAD:main >"$H/k19b.out" 2>&1; rc=$?
[ "$rc" = 0 ] && [ "$(main_has i)" = bare ] && ok "past its expiry and the skew, the lease no longer refuses" || bad "19: expired lease: rc=$rc: $(tail -2 "$H/k19b.out")"
git -C "$H/a" push -q --no-verify origin ":$REF" 2>/dev/null
git -C "$H/k" fetch -q origin; git -C "$H/k" reset -q --hard origin/main
echo own > "$H/k/i"; git -C "$H/k" add i; git -C "$H/k" commit -qm "i=own"
land k nineteen; rc=$?
[ "$rc" = 0 ] && [ "$(main_has i)" = own ] && [ -z "$(lease_now)" ] && ! grep -q land_lease_push_refused "$H/nineteen.out" \
  && ok "land's own push passes the check under its own lease" || bad "19: own land: rc=$rc i=$(main_has i): $(tail -3 "$H/nineteen.out")"

# 20: a --priority land takes the lease at once past an ordinary waiter
# announced by the other machine, and still yields to a priority waiter, so
# two priority lands alternate (mixpeek-meta-worker, 2026-11-25 04:09Z:
# mxp-gs12's production S1 fix yielded main to an ordinary land on the Mac).
# A 30 s poll keeps each land inside the window after the previous release.
git -C "$H/a" push -q --no-verify origin ":$REF" 2>/dev/null
vm_waiter() { # <lane> <priority>: an announcement pushed by the other machine
  local t c; t="$(git -C "$H/a" mktree </dev/null)"
  c="$(printf 'amux land lease\n\nholder=vm:4242\nlane=%s\nhead=abc1234\ntaken_at=%s\nexpires_at=%s\npriority=%s\n' "$1" "$(date +%s)" "$(( $(date +%s) + 600 ))" "$2" | git -C "$H/a" commit-tree "$t")"
  git -C "$H/a" push -q --no-verify --force origin "$c:refs/amux/land-wait/main/vm-4242"
}
pland() { # <lane>: a --priority land from checkout a
  (cd "$H/a" && HOME="$H" AMUX_LAND_NOTIFY=0 AMUX_WORKER="$1" AMUX_LAND_REMOTE_LEASE_POLL_S=30 AMUX_LAND_REMOTE_LEASE_YIELD_S=2 \
    bash "$AM" land --tries 2 --no-batch --priority --reason "grant: test case 20" >"$H/$1.out" 2>&1)
}
commit a f p20; land a p20-first AMUX_LAND_REMOTE_LEASE_POLL_S=30   # this machine has just released
vm_waiter vm-plain 0
commit a f p20-prio; pland p20-prio; rc=$?
[ "$rc" = 0 ] && [ "$(main_has f)" = p20-prio ] && grep -q 'verdict=land_remote_lease_priority_passes: vm:4242 (vm-plain) waits without --priority' "$H/p20-prio.out" \
  && grep -q 'verdict=land_remote_lease_no_yield: .*no other --priority land waits' "$H/p20-prio.out" && ! grep -q 'verdict=land_remote_lease_yield' "$H/p20-prio.out" \
  && ok "a --priority land does not yield to an ordinary waiter on the other machine" || bad "20: rc=$rc f=$(main_has f): $(grep 'lease_' "$H/p20-prio.out" | head -4)"
commit a f p20-plain; land a p20-plain AMUX_LAND_REMOTE_LEASE_POLL_S=30 AMUX_LAND_REMOTE_LEASE_YIELD_S=2; rc=$?
[ "$rc" = 0 ] && grep -q 'verdict=land_remote_lease_yield: .*vm:4242 (vm-plain) waits' "$H/p20-plain.out" \
  && ok "an ordinary land still yields to that waiter" || bad "20: ordinary rc=$rc: $(grep 'lease_' "$H/p20-plain.out" | head -3)"
vm_waiter vm-prio 1
commit a f p20-both; pland p20-both; rc=$?
[ "$rc" = 0 ] && [ "$(main_has f)" = p20-both ] && grep -q 'verdict=land_remote_lease_yield: .*vm:4242 (vm-prio) waits' "$H/p20-both.out" \
  && ok "two --priority lands still alternate: a priority land yields to a priority waiter" || bad "20: both rc=$rc: $(grep 'lease_' "$H/p20-both.out" | head -3)"
git -C "$H/a" push -q --no-verify origin ":refs/amux/land-wait/main/vm-4242" 2>/dev/null

# 24: a git that refuses the remote while a token is exported, as gh's
# credential helper does once that token has expired.
mkdir -p "$H/tokbin"
printf '#!/bin/sh\nif [ -n "${GH_TOKEN:-}${GITHUB_TOKEN:-}" ]; then for a in "$@"; do case "$a" in ls-remote|push|fetch) echo "fatal: Authentication failed (expired token)" >&2; exit 128 ;; esac; done; fi\nexec %s "$@"\n' "$(command -v git)" > "$H/tokbin/git"
chmod +x "$H/tokbin/git"
commit a f tok
land a tok PATH="$H/tokbin:$PATH" GH_TOKEN=expired GITHUB_TOKEN=expired AMUX_LAND_REMOTE_LEASE_RETRY_S=0; rc=$?
[ "$rc" = 0 ] && [ "$(main_has f)" = tok ] && [ -z "$(lease_now)" ] && grep -q 'verdict=land_env_token_dropped' "$H/tok.out" \
  && ok "a land with an expired token exported drops it, takes the lease and lands" || bad "24: rc=$rc f=$(main_has f): $(grep -E 'lease_|token' "$H/tok.out" | head -3)"

# 25: a lease read that fails for good says what git said, with the
# credential in the remote URL masked.
mkdir -p "$H/errbin"
printf '#!/bin/sh\nfor a in "$@"; do [ "$a" = ls-remote ] && { echo "fatal: unable to access '"'"'https://x-access-token:SEKRIT@github.com/o/r.git/'"'"': The requested URL returned error: 401" >&2; exit 128; }; done\nexec %s "$@"\n' "$(command -v git)" > "$H/errbin/git"
chmod +x "$H/errbin/git"
commit a f lserr
land a lserr PATH="$H/errbin:$PATH" AMUX_LAND_REMOTE_LEASE_RETRY_S=0; rc=$?
[ "$rc" = 7 ] && grep -q 'verdict=land_remote_lease_read_error: .*returned error: 401' "$H/lserr.out" && ! grep -q SEKRIT "$H/lserr.out" \
  && grep -q 'land_remote_lease_read_error: .*https://\*\*\*@github.com' "$H/.amux/logs/land.log" 2>/dev/null; r1=$?
[ "$r1" = 0 ] && ok "a lease read that fails names git's error, credential masked, in the output and land.log" \
  || bad "25: rc=$rc: $(grep -E 'lease_' "$H/lserr.out" | head -3)"

# 26: a's landing window (main was pushed a moment ago) is its preparation.
commit a g prep-a; commit b h prep-b
git -C "$H/a" config amux.landMinIntervalS 8
( land a prep-a ) & pa=$!
seen=""; for _ in $(seq 1 40); do [ -n "$(waiters)" ] && { seen=1; break; }; sleep 0.2; done
land b prep-b AMUX_LAND_REMOTE_LEASE_YIELD_S=40; rb=$?
wait "$pa"; ra=$?
git -C "$H/a" config --unset amux.landMinIntervalS
{ [ "$ra" = 0 ] && [ "$rb" = 0 ] && [ -n "$seen" ] && grep -q 'verdict=land_remote_lease_announce_preparing' "$H/prep-a.out" \
  && ! grep -q 'verdict=land_remote_lease_no_yield' "$H/prep-b.out" \
  && grep -qE 'verdict=land_remote_lease_(yield: .*\(prep-a\) waits|wait: main is being landed elsewhere by [^ ]+ \(prep-a)' "$H/prep-b.out" \
  && [ "$(main_has h)" = prep-b ] && [ "$(git -C "$H/a" log -2 --format=%s origin/main 2>/dev/null | tr '\n' ' ')" = "h=prep-b g=prep-a " ] \
  && [ -z "$(waiters)" ] && [ -z "$(lease_now)" ]; } \
  && ok "a holder is announced while it prepares, and the other machine goes after it, never jumping it" \
  || bad "26: ra=$ra rb=$rb seen=$seen: a: $(grep -E 'lease_|window' "$H/prep-a.out" | head -3) b: $(grep 'lease_' "$H/prep-b.out" | head -3) waiters: $(waiters)"

# 27: a fetch that hangs.
mkdir -p "$H/hangbin"
printf '#!/bin/sh
[ "$1" = fetch ] && [ ! -e "%s/hang-done" ] && { touch "%s/hang-done"; exec sleep 120; }
exec %s "$@"
' "$H" "$H" "$(command -v git)" > "$H/hangbin/git"
chmod +x "$H/hangbin/git"; rm -f "$H/hang-done"
commit a f hang; t0=$(date +%s)
land a hang PATH="$H/hangbin:$PATH" AMUX_LAND_GIT_TIMEOUT_S=2; rc=$?
{ [ $(( $(date +%s) - t0 )) -lt 100 ] && [ -e "$H/hang-done" ] && grep -q 'verdict=land_git_timeout secs=2: git fetch' "$L"; } \
  && ok "a hung git fetch ends at its time limit and says so (rc $rc)" || bad "27: rc=$rc took $(( $(date +%s) - t0 ))s: $(grep -a 'git_timeout' "$L" | tail -1)"
[ -z "$(lease_now)" ] || bad "27: lease left behind"

# 28: the gate hook holds, and nothing touches the progress stamp.
commit a f stall; touch "$H/hold"; before="$(main_has f)"
# The hold ends once the stall release is logged (or after 60 s), not on a
# fixed delay: a loaded box spent 14 s preparing and the hold was gone first.
( for _ in $(seq 1 120); do grep -q 'verdict=land_remote_lease_stalled_released' "$L" 2>/dev/null && break; sleep 0.5; done; rm -f "$H/hold" ) & ph=$!
land a stall AMUX_LAND_STALL_S=2 AMUX_LAND_REMOTE_LEASE_RENEW_S=1; rc=$?
wait "$ph" 2>/dev/null
{ grep -q 'verdict=land_remote_lease_stalled_released: no progress' "$H/stall.out" && [ -z "$(lease_now)" ]; } \
  && ok "a holder with no progress gives the lease back (rc $rc, main f=$(main_has f), was $before)" \
  || bad "28: rc=$rc: $(grep -E 'lease_' "$H/stall.out" | head -4)"
rm -f "$H/hold"

# 29: another machine holds the lease; this land's wait-loop steps take 20 s,
# five times its ref's 4 s life at a 1 s poll.
commit a f wbeat
theirs="$(other_lease vm-host:4242 $(( $(date +%s) + 600 )))"
# The prep beat is off so this case is the wait loop's own beat; the wait
# cap counts polls, so 2 here is two 21 s steps.
( land a wbeat AMUX_LAND_ANNOUNCE_PREP=0 AMUX_LAND_REMOTE_LEASE_SKEW_S=0 AMUX_LAND_TEST_WAIT_STEP_S=20 AMUX_LAND_REMOTE_LEASE_WAIT_S=2 ) & pw=$!
wr=""; for _ in $(seq 1 120); do wr="$(waiters | awk '{print $2}' | head -1)"; [ -n "$wr" ] && break; sleep 0.25; done
# 12 s in: without the beat the ref expired 8 s ago (one push, life 4 s);
# with it, it lags now by at most a beat or two on a loaded box.
sleep 12; tread=$(date +%s)
git -C "$H/a" fetch -q origin "+$wr:refs/wbeat-seen" 2>/dev/null
wexp="$(git -C "$H/a" log -1 --format=%B refs/wbeat-seen 2>/dev/null | sed -n 's/^expires_at=//p')"
alive=0; [ -n "$wexp" ] && [ "$wexp" -ge $(( tread - 3 )) ] && alive=1
wait "$pw" 2>/dev/null
{ [ -n "$wr" ] && [ "$alive" = 1 ] && grep -q 'verdict=land_remote_lease_wait_beat' "$H/wbeat.out" && [ -z "$(waiters)" ] && [ "$(lease_now)" = "$theirs" ]; } \
  && ok "a waiter with a slow wait step keeps its ref unexpired, and removes it when it gives up" \
  || bad "29: ref=$wr expires_at=$wexp read_at=$tread waiters=$(waiters | tr '\n' ' '): $(grep -E 'lease_|beat' "$H/wbeat.out" | head -4)"
git -C "$H/a" push -q --no-verify origin ":$REF" 2>/dev/null

# 30: another machine holds the lease; our commit lands on main meanwhile.
commit a f l8
theirs="$(other_lease vm-host:3030 $(( $(date +%s) + 600 )))"
( land a l8 AMUX_LAND_LANDED_CHECK_S=1 AMUX_LAND_ANNOUNCE_PREP=0 ) & p30=$!
for _ in $(seq 1 120); do grep -q 'lease_wait' "$H/l8.out" 2>/dev/null && break; sleep 0.25; done
t30=$(date +%s); git -C "$H/a" push -q --no-verify origin HEAD:main
wait "$p30"; rc=$?
{ [ "$rc" = 0 ] && grep -q 'verdict=land_landed_while_waiting: .* is already on origin/main' "$H/l8.out" \
  && [ $(( $(date +%s) - t30 )) -lt 30 ] && [ "$(lease_now)" = "$theirs" ] && [ -z "$(waiters)" ]; } \
  && ok "a holder whose commit lands while it waits on the lease leaves without it" \
  || bad "30: rc=$rc after $(( $(date +%s) - t30 ))s lease=$(lease_now) waiters=$(waiters | tr '\n' ' '): $(grep -E 'lease_|landed' "$H/l8.out" | head -4)"
git -C "$H/a" push -q --no-verify origin ":$REF" 2>/dev/null

# 31: a holds the local lock in its gate; a worktree of the same repository
# queues behind it, then the worktree is deleted.
commit a f l9a; touch "$H/hold"
( land a l9a ) & p31a=$!
for _ in $(seq 1 120); do [ -s "$H/lease-during-gate" ] && grep -q hook "$H/hook-runs" 2>/dev/null && break; sleep 0.25; done
git -C "$H/a" worktree add -q --detach "$H/w9" HEAD 2>/dev/null
echo l9 > "$H/w9/g9"; git -C "$H/w9" add g9; git -C "$H/w9" commit -qm g9
( land w9 l9w ) & p31w=$!
for _ in $(seq 1 120); do grep -qE 'waiting|queue position' "$H/l9w.out" 2>/dev/null && break; sleep 0.25; done
rm -rf -- "${H:?}/w9"; sleep 3; rm -f "$H/hold"
wait "$p31w"; rcw=$?; wait "$p31a"; rca=$?
{ [ "$rcw" = 7 ] && [ "$rca" = 0 ] && grep -q 'verdict=land_cwd_gone' "$H/l9w.out" && ! grep -q 'lease_taken' "$H/l9w.out" \
  && [ -z "$(ls "$H/.amux/locks/"*.q 2>/dev/null)" ]; } \
  && ok "a waiter whose worktree is deleted drops its ticket and never takes the lock" \
  || bad "31: rcw=$rcw rca=$rca queue=$(ls "$H/.amux/locks/"*.q 2>/dev/null | tr '\n' ' '): $(tail -3 "$H/l9w.out")"
git -C "$H/a" worktree prune 2>/dev/null

# 32: a holds the lease in its gate; its local lock's pid is overwritten, as a
# --max-hold takeover leaves it.
commit a f l7; touch "$H/hold"; before="$(main_has f)"
runs32="$(wc -l < "$H/hook-runs" 2>/dev/null || echo 0)"
( land a l7 AMUX_LAND_REMOTE_LEASE_RENEW_S=1 ) & p32=$!
for _ in $(seq 1 120); do [ -n "$(lease_now)" ] && grep -q 'lease_taken' "$H/l7.out" 2>/dev/null && break; sleep 0.25; done
# Take the lock over while the holder's push is IN its hook, as CI's runner
# did (AF-1643): taken earlier, the holder notices at its next attempt and
# re-queues, which never exercised the push that still landed.
for _ in $(seq 1 120); do [ "$(wc -l < "$H/hook-runs" 2>/dev/null || echo 0)" -gt "$runs32" ] && break; sleep 0.25; done
sleep 600 & other=$!
for lk in "$H/.amux/locks/"land-*; do case "$lk" in *.q|*.rl.*|*.lent-*|*.loan) continue ;; esac; [ -f "$lk/pid" ] && echo "$other" > "$lk/pid"; done
for _ in $(seq 1 40); do grep -q 'land_remote_lease_lost_local_lock' "$L" 2>/dev/null && break; sleep 0.25; done
gone=""; [ -z "$(lease_now)" ] && gone=1
# The gate ends. The refused push ends the land (rc 7), or its next attempt
# re-queues behind the lock's new holder ("lost the lock ... re-queuing") and
# lands only after it; either way nothing lands while the new holder has it.
rm -f "$H/hold"
for _ in $(seq 1 60); do { grep -q 'lost the lock on main' "$L" 2>/dev/null || ! kill -0 "$p32" 2>/dev/null; } && break; sleep 0.25; done
sleep 2; while_held="$(main_has f)"
kill "$other" 2>/dev/null; wait "$other" 2>/dev/null
for lk in "$H/.amux/locks/"land-*; do case "$lk" in *.q) ;; *) [ "$(cat "$lk/pid" 2>/dev/null)" = "$other" ] && rm -rf -- "$lk" ;; esac; done
wait "$p32"; rc=$?
{ [ -n "$gone" ] && grep -q 'verdict=land_remote_lease_lost_local_lock: the local lock is now held by pid' "$L" \
  && { [ "$rc" = 7 ] || grep -q 'lost the lock on main .* re-queuing' "$L"; } && [ "$while_held" = "$before" ]; } \
  && ok "a holder whose local lock was taken over releases the lease, pushes nothing while the new holder has it, and re-queues (rc $rc, then f=$(main_has f))" \
  || bad "32: rc=$rc gone=$gone f while held=$while_held was $before: $(grep -a 'lost_local_lock\|lost the lock\|lease_' "$L" | tail -3)"
git -C "$H/a" push -q --no-verify origin ":$REF" 2>/dev/null

# 33: the other machine's waiter ref is fresh, but ls-remote lists an older
# commit of it, one this clone never fetched (the beat moved the ref in between).
wa33() { local t c; t="$(git -C "$1" mktree </dev/null)"
  c="$(printf 'amux land lease\n\nholder=vm:3333\nlane=vm-race\nhead=abc1234\ntaken_at=\nexpires_at=%s\npriority=0\nwait_since=\n' "$2" | git -C "$1" commit-tree "$t")"; echo "$c"; }
stale="$(wa33 "$H/origin.git" $(( $(date +%s) + 601 )))"
fresh="$(wa33 "$H/a" $(( $(date +%s) + 600 )))"; git -C "$H/a" push -q --no-verify --force origin "$fresh:refs/amux/land-wait/main/vm-3333"
mkdir -p "$H/racebin"
printf '#!/bin/sh\nif [ "$1" = ls-remote ]; then %s "$@" | sed "s#^[0-9a-f]*\\([[:space:]]*refs/amux/land-wait/main/vm-3333\\)\\$#%s\\1#"; exit 0; fi\nexec %s "$@"\n' \
  "$(command -v git)" "$stale" "$(command -v git)" > "$H/racebin/git"; chmod +x "$H/racebin/git"
commit a f l13
land a l13 PATH="$H/racebin:$PATH" AMUX_LAND_REMOTE_LEASE_YIELD_MAX_S=3 AMUX_LAND_ANNOUNCE_PREP=0; rc=$?
git -C "$H/a" push -q --no-verify origin ":refs/amux/land-wait/main/vm-3333" 2>/dev/null
{ [ "$rc" = 0 ] && grep -q 'verdict=land_remote_lease_yield: .*vm:3333 (vm-race) waits' "$H/l13.out" \
  && ! grep -q 'vm:3333 (vm-race) stopped waiting' "$H/l13.out" && [ "$(main_has f)" = l13 ]; } \
  && ok "the yield reads the waiter's fetched commit, so a ref moved mid-read still counts" \
  || bad "33: rc=$rc f=$(main_has f): $(grep 'lease_' "$H/l13.out" | head -4)"

# 34: the remote takes 2 s over each waiter-ref push and notes one that starts
# while another is still inside it. On GitHub that second push loses the ref's
# compare-and-swap, and git fails it.
commit a f onewriter
theirs="$(other_lease vm-host:4343 $(( $(date +%s) + 600 )))"
printf '#!/bin/sh\nwhile read -r _o _n ref; do case "$ref" in refs/amux/land-wait/*) mkdir "%s/wp.in" 2>/dev/null || echo overlap >> "%s/wp.overlap"; echo "$ref" >> "%s/wp.count"; sleep 2; rmdir "%s/wp.in" 2>/dev/null ;; esac; done\nexit 0\n' \
  "$H" "$H" "$H" "$H" > "$H/origin.git/hooks/pre-receive"
chmod +x "$H/origin.git/hooks/pre-receive"; rm -f "$H/wp.overlap" "$H/wp.count"
n0="$(wc -l < "$L")"
land a onewriter AMUX_LAND_ANNOUNCE_PREP=0 AMUX_LAND_REMOTE_LEASE_SKEW_S=0 AMUX_LAND_REMOTE_LEASE_WAIT_S=12; rc=$?
rm -f "$H/origin.git/hooks/pre-receive"
np="$(cat "$H/wp.count" 2>/dev/null | wc -l | tr -d ' ')"
{ [ ! -e "$H/wp.overlap" ] && [ "$np" -ge 3 ] && ! tail -n +"$((n0 + 1))" "$L" | grep -q 'land_remote_lease_announce_failed' \
  && [ "$(main_has f)" != onewriter ] && [ -z "$(waiters)" ] && [ "$(lease_now)" = "$theirs" ]; } \
  && ok "a waiter's ref has one writer: $np pushes through a slow remote, none at once and none failed" \
  || bad "34: rc=$rc pushes=$np at-once=$(cat "$H/wp.overlap" 2>/dev/null | wc -l | tr -d ' '): $(tail -n +"$((n0 + 1))" "$L" | grep -E 'announce|beat' | head -3)"
git -C "$H/a" push -q --no-verify origin ":$REF" 2>/dev/null

# 35: a waiter-ref push that git refuses, with a credential in the remote URL.
mkdir -p "$H/annbin"
printf '#!/bin/sh\ncase " $* " in *" push "*refs/amux/land-wait/*) echo "fatal: unable to access '"'"'https://x-access-token:SEKRIT@github.com/o/r.git/'"'"': The requested URL returned error: 403" >&2; exit 128 ;; esac\nexec %s "$@"\n' "$(command -v git)" > "$H/annbin/git"
chmod +x "$H/annbin/git"
commit a f annerr
theirs="$(other_lease vm-host:4444 $(( $(date +%s) + 600 )))"
n0="$(wc -l < "$L")"
land a annerr PATH="$H/annbin:$PATH" AMUX_LAND_ANNOUNCE_PREP=0 AMUX_LAND_REMOTE_LEASE_SKEW_S=0 AMUX_LAND_REMOTE_LEASE_WAIT_S=2; rc=$?
{ tail -n +"$((n0 + 1))" "$L" | grep -q "verdict=land_remote_lease_announce_failed: .*git said: fatal: unable to access 'https://\*\*\*@github.com/o/r.git/': The requested URL returned error: 403" \
  && ! grep -q SEKRIT "$L" "$H/annerr.out"; } \
  && ok "a refused announcement names git's error, the credential masked" \
  || bad "35: rc=$rc: $(tail -n +"$((n0 + 1))" "$L" | grep -m1 'announce_failed')"
git -C "$H/a" push -q --no-verify origin ":$REF" 2>/dev/null

# 7
commit a f off
mine="$(lease_now)"
land a seven AMUX_LAND_REMOTE_LEASE=off; rc=$?
[ "$rc" = 0 ] && [ "$(main_has f)" = off ] && [ "$(lease_now)" = "$mine" ] && ok "AMUX_LAND_REMOTE_LEASE=off lands and leaves the ref alone" || bad "7: rc=$rc"
fi
exit $fail
