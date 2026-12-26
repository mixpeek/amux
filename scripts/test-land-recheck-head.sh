#!/usr/bin/env bash
# test-land-recheck-head.sh [amux]: a queued ticket that follows HEAD names
# only a commit the land precheck passed. mixpeek-dev, 2026-11-24: a waiter's
# precheck passed at 19:21Z, it committed twice while waiting, and another
# holder's batch replayed those commits unchecked into two red CI runs. A
# waiter queues behind a fake holder; a clean commit moves its ticket, a
# commit the precheck refuses does not, and that refusal runs once. A precheck that
# judged nothing (a timeout) is no pass: the waiting ticket moves and is marked, and at
# the landing the last judged commit goes out in place of a HEAD nobody judged.
set -uo pipefail
AM="${1:-$(cd "$(dirname "$0")/.." && pwd)/amux}"
AM="$(cd "$(dirname "$AM")" && pwd)/$(basename "$AM")"
H="$(mktemp -d "${TMPDIR:-/tmp}/lrh.XXXXXX")"; mkdir -p "$H/.amux/logs/land"
cd "$H" || exit 1
git init -q --bare --initial-branch=main origin.git
mk() { git clone -q origin.git "$1" 2>/dev/null; git -C "$1" config user.email t@t; git -C "$1" config user.name t; }
mk seed; (cd seed && echo a > f && git add f && git commit -qm base && git push -q origin HEAD:main 2>/dev/null)
mk lw; (cd lw && echo 1 > g && git add g && git commit -qm one -- g)
# The precheck refuses any tip whose tree has a file named "bad", and dies as a
# timeout does (124) on one with a file named "slow".
printf '#!/bin/sh\necho "$2" >> "%s/runs"\ngit cat-file -e "$2:slow" 2>/dev/null && exit 124\nif git cat-file -e "$2:bad" 2>/dev/null; then echo "leg: REFUSED bad"; exit 1; fi\necho "land-precheck: passed"; exit 0\n' "$H" > "$H/chk.sh"
chmod +x "$H/chk.sh"
key="$(printf '%s %s' "$(git -C lw remote get-url origin)" main | shasum | cut -c1-16)"
lock="$H/.amux/locks/land-$key"; mkdir -p "$lock"
sleep 300 & holder=$!
echo "$holder" > "$lock/pid"; echo other > "$lock/who"; date +%s > "$lock/since"
(cd lw && HOME="$H" AMUX_LAND_PRECHECK="$H/chk.sh" AMUX_LAND_NOTIFY=0 AMUX_WORKER=lw bash "$AM" land >/dev/null 2>&1) & P=$!
tk() { for f in "$lock.q"/*; do [ "$(sed -n 1p "$f" 2>/dev/null)" = lw ] && sed -n 2p "$f"; done; }
waitfor() { for _ in $(seq 1 40); do [ "$(tk)" = "$1" ] && return 0; sleep 1; done; return 1; }
fail=0
c1="$(git -C lw rev-parse HEAD)"
waitfor "$c1" && echo "ok   the ticket names the enqueued commit" || { echo "FAIL setup: ticket $(tk), want $c1"; fail=1; }
(cd lw && echo 2 > g && git commit -qm two -- g); c2="$(git -C lw rev-parse HEAD)"
waitfor "$c2" && echo "ok   a commit the precheck passes moves the ticket" || { echo "FAIL ticket $(tk), want $c2"; fail=1; }
(cd lw && echo x > bad && git add bad && git commit -qm bad -- bad); c3="$(git -C lw rev-parse HEAD)"
for _ in $(seq 1 40); do grep -q "result=refused" "$H/.amux/logs/land.log" && break; sleep 1; done
sleep 8
[ "$(tk)" = "$c2" ] && echo "ok   a commit the precheck refuses leaves the ticket on the last checked commit" || { echo "FAIL ticket $(tk), want $c2 (c3 $c3)"; fail=1; }
grep -q "verdict=land_head_rechecked result=refused" "$H/.amux/logs/land.log" && echo "ok   the refusal is logged with its verdict" || { echo "FAIL no refused verdict in land.log"; fail=1; }
n="$(grep -c "$c3" "$H/runs" 2>/dev/null)"
[ "$n" = 1 ] && echo "ok   the refused HEAD is checked once, not every poll" || { echo "FAIL the refused HEAD ran $n times"; fail=1; }
(cd lw && git rm -q bad && git commit -qm fix -- bad); c4="$(git -C lw rev-parse HEAD)"
waitfor "$c4" && echo "ok   a fixed HEAD is checked again and moves the ticket" || { echo "FAIL ticket $(tk), want $c4"; fail=1; }
line7() { for f in "$lock.q"/*; do [ "$(sed -n 1p "$f" 2>/dev/null)" = lw ] && sed -n 7p "$f"; done; }
said() { grep -a "HEAD moved to $(git -C "$1" rev-parse --short "$2")" "$H/.amux/logs/land.log" | grep -o 'result=[a-z]*\( where=[a-z]*\)\{0,1\}' | tail -1; }
(cd lw && echo x > slow && git add slow && git commit -qm slow -- slow); c5="$(git -C lw rev-parse HEAD)"
waitfor "$c5" && [ -n "$(line7)" ] && echo "ok   a HEAD nobody judged moves the waiting ticket, which says so on line 7 ($(line7))" || { echo "FAIL ticket $(tk), want $c5; line 7 '$(line7)'"; fail=1; }
[ "$(said lw "$c5")" = "result=unmeasured where=waiting" ] && echo "ok   and it is logged as unmeasured, never as a pass" || { echo "FAIL logged '$(said lw "$c5")'"; fail=1; }
(cd lw && git rm -q slow && git commit -qm quick -- slow); c6="$(git -C lw rev-parse HEAD)"
waitfor "$c6" && [ -z "$(line7)" ] && [ "$(said lw "$c6")" = "result=pass" ] && echo "ok   the next HEAD the precheck passes clears the mark" || { echo "FAIL ticket $(tk), want $c6; line 7 '$(line7)', logged '$(said lw "$c6")'"; fail=1; }
kill "$holder" 2>/dev/null; pkill -f "$H" 2>/dev/null; kill "$P" 2>/dev/null; wait 2>/dev/null

# THE LANDING. A holder keeps main for amux.landMinIntervalS after the last land's push
# (<lock>.lastpush), so HEAD can be moved between the lock and the push, after the last
# look a waiter takes.
onmain() { git --git-dir=origin.git cat-file -e "main:$1" 2>/dev/null; }
landing() { # <lane> <its new file> [VAR=value]: land it, and commit a file while it holds main
  rm -rf "$lock" "$lock.q"; mk "$1"; git -C "$1" config amux.landMinIntervalS 25
  (cd "$1" && echo 1 > "in-$1" && git add "in-$1" && git commit -qm "one of $1" -- "in-$1")
  (cd seed && git pull -q origin main 2>/dev/null; echo "$1" > "tick-$1" && git add . && git commit -qm "tick $1" && git push -q origin HEAD:main 2>/dev/null)
  date +%s > "$lock.lastpush"
  (cd "$1" && env HOME="$H" AMUX_LAND_PRECHECK="$H/chk.sh" AMUX_LAND_NOTIFY=0 AMUX_LAND_REMOTE_LEASE=off AMUX_WORKER="$1" ${3:+"$3"} \
    bash "$AM" land > "$H/$1.out" 2>&1; echo $? > "$H/$1.rc") &
  for _ in $(seq 1 60); do [ "$(cat "$lock/who" 2>/dev/null)" = "$1" ] && break; sleep 0.5; done
  [ "$(cat "$lock/who" 2>/dev/null)" = "$1" ] || { echo "FAIL setup: $1 never held main"; tail -5 "$H/$1.out"; fail=1; }
  sleep 2
  (cd "$1" && echo x > "$2" && git add "$2" && git commit -qm "$2 of $1" -- "$2" && git rev-parse HEAD > "$H/$1.sha")
  [ ! -s "$H/$1.rc" ] || { echo "FAIL setup: $1 landed before its HEAD moved"; fail=1; }
  for _ in $(seq 1 120); do [ -s "$H/$1.rc" ] && break; sleep 0.5; done
}
landing l1 slow
{ onmain in-l1 && ! onmain slow; } && echo "ok   at the landing the last judged commit goes out, and a HEAD nobody judged waits" || { echo "FAIL on main: in-l1 $(onmain in-l1 && echo yes || echo no), slow $(onmain slow && echo YES || echo no)"; tail -5 "$H/l1.out"; fail=1; }
[ "$(said l1 "$(cat "$H/l1.sha")")" = "result=unmeasured where=landing" ] && echo "ok   and the log says why" || { echo "FAIL logged '$(said l1 "$(cat "$H/l1.sha")")'"; fail=1; }
landing l2 more
{ onmain in-l2 && onmain more; } && echo "ok   a HEAD the precheck passes at the landing goes out" || { echo "FAIL l2's HEAD did not land"; tail -5 "$H/l2.out"; fail=1; }
landing l3 bad
{ onmain in-l3 && ! onmain bad; } && echo "ok   one it refuses does not" || { echo "FAIL l3"; tail -5 "$H/l3.out"; fail=1; }
landing l4 slow AMUX_LAND_UNJUDGED_WAIT=0
{ onmain in-l4 && onmain slow; } && echo "ok   AMUX_LAND_UNJUDGED_WAIT=0 lets an unjudged HEAD ride, as before" || { echo "FAIL l4"; tail -5 "$H/l4.out"; fail=1; }
pkill -f "$H" 2>/dev/null; wait 2>/dev/null
[ "$fail" = 0 ] && { cd / && rm -rf -- "${H:?}"; } || echo "kept $H"
exit $fail
