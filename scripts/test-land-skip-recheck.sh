#!/usr/bin/env bash
# test-land-skip-recheck.sh [amux]: a land run with LAND_PRECHECK_SKIP waits
# out of batches for its recheck, and the recheck runs without the skip, so
# the gates the skip named are judged too. A pass lifts the skip: the ticket
# batches and is batched again (mixpeek-cicd, 12-06: a Mac lane skipped the
# frontend gate on every Studio land because it ran out of time there, each
# ticket waited out of batches until it rode alone, and every lane behind them
# waited 30 to 60 min). A refusal keeps the skip, as its lander asked: the
# ticket keeps its place and lands alone. One such recheck runs at a time.
#   sk  skips, its recheck passes: it leads and its batch carries ok.
#   rf  skips, its recheck refuses: it stays queued, rechecks with the skip
#       and lands alone.
#   nb  skips with --no-batch: the recheck lifts the skip, it still lands alone.
#   s1, s2  skip together: s2's recheck waits while s1's runs.
#   ks  AMUX_LAND_RECHECK_SKIPPED=0: every recheck keeps the skip.
#   kc  a slot naming a reused pid (SIGKILLed waiter) is taken back.
set -uo pipefail
AM="${1:-$(cd "$(dirname "$0")/.." && pwd)/amux}"
AM="$(cd "$(dirname "$AM")" && pwd)/$(basename "$AM")"
T="$(mktemp -d "${TMPDIR:-/tmp}/lsr.XXXXXX")"
T="$(cd "$T" && pwd -P)"
export HOME="$T/home"; mkdir -p "$HOME"
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@t GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@t
export AMUX_LAND_NOTIFY=0 AMUX_LAND_REMOTE_LEASE=off
export AMUX_LAND_UNJUDGED_RECHECK_S=1 AMUX_LAND_UNJUDGED_RECHECK_MAX_S=1 AMUX_LAND_SKIP_RECHECK_POLL_S=1
# Waiters poll every 30 s plus 10 s per place by default; a test of their
# rechecks has to fit the pre-push hook's 300 s cap per script test.
export AMUX_LAND_WAIT_POLL_S=1 AMUX_LAND_WAIT_POLL_PER_PLACE_S=0 AMUX_LAND_NET_BACKOFF_S=0
unset LAND_PRECHECK_SKIP AMUX_LAND_RECHECK_TIMEOUT_S AMUX_LAND_PRECHECK_TIMEOUT_S AMUX_LAND_SKIP_RECHECK_SLOTS AMUX_LAND_RECHECK_SKIPPED
cd "$T" || exit 1
fail=0
ok() { echo "ok   $1"; }
bad() { echo "FAIL $1"; fail=1; }
cleanup() { rm -f "$T"/gate "$T"/hold-*; sleep 1; pkill -f "$T/" 2>/dev/null; wait 2>/dev/null; rm -rf -- "${T:?}"; }
waitfor() { local _n; for _n in $(seq 1 240); do eval "$1" && return 0; sleep 0.5; done; return 1; }

git init -q --bare --initial-branch=main origin.git
git clone -q "$T/origin.git" a 2>/dev/null
echo base > a/base; git -C a add base; git -C a commit -qm base; git -C a push -q origin HEAD:main 2>/dev/null
for c in sk ok rf nb s1 s2 ks kc; do git clone -q "$T/origin.git" "$c" 2>/dev/null; done
cat > a/.git/hooks/pre-push <<EOF
#!/bin/sh
touch "$T/pushing"
while [ -e "$T/gate" ]; do sleep 0.2; done
EOF
chmod +x a/.git/hooks/pre-push
# The precheck: with LAND_PRECHECK_SKIP set it passes and says the skipped
# gates weren't judged, as mixpeek's does, unless $T/judged-<worker> exists
# (a range that selects none of the skipped gates). Without it the skipped gate runs:
# it waits while $T/hold-<worker> exists and refuses while $T/red-<worker>
# exists. Each run logs who, the skip it saw, its mode (a holder's batch check
# is "batch") and its budget; each run without the skip logs its end too.
cat > "$T/chk.sh" <<EOF
#!/bin/sh
echo "\$AMUX_WORKER skip=\${LAND_PRECHECK_SKIP:-} mode=\${AMUX_LAND_PRECHECK_MODE:-} budget=\${AMUX_LAND_PRECHECK_TIMEOUT_S:-}" >> "$T/runs"
if [ -n "\${LAND_PRECHECK_SKIP:-}" ]; then
  echo "land-precheck: passed"
  [ -e "$T/judged-\$AMUX_WORKER" ] && exit 0
  echo "land-precheck: NOT JUDGED HERE: gate(s) \$LAND_PRECHECK_SKIP, skipped by LAND_PRECHECK_SKIP. The pass above isn't theirs, and the merge queue still runs them."
  exit 0
fi
while [ -e "$T/hold-\$AMUX_WORKER" ]; do sleep 0.2; done
echo "\$AMUX_WORKER end" >> "$T/runs"
[ -e "$T/red-\$AMUX_WORKER" ] && { echo "frontend: REFUSED"; exit 1; }
echo "land-precheck: passed"
exit 0
EOF
chmod +x "$T/chk.sh"
export AMUX_LAND_PRECHECK="$T/chk.sh"
for c in a sk ok rf nb s1 s2 ks kc; do echo "$c" > "$c/file-$c"; git -C "$c" add "file-$c"; git -C "$c" commit -qm "change $c"; done
log="$HOME/.amux/logs/land.log"
onmain() { git --git-dir="$T/origin.git" cat-file -e "main:file-$1" 2>/dev/null; }
line() { local f; for f in "$q"/*; do [ "$(sed -n 1p "$f" 2>/dev/null)" = "$1" ] && sed -n "$2p" "$f"; done; }
runs() { grep -c "^$1 skip=$2 mode=enqueue " "$T/runs" 2>/dev/null; }
logs() { grep -a -c "$1" "$log" 2>/dev/null; }

# Two halves, each under the pre-push hook's 300 s cap per script test:
# core (sk, rf, nb) here, and slots (s1, s2, ks, kc) through
# scripts/test-land-skip-recheck-slots.sh, which sets LSR_PART=slots.
PART="${LSR_PART:-core}"
if [ "$PART" = core ]; then
# sk: the recheck runs the skipped gate, passes, and lifts the skip.
touch "$T/gate"
(cd a && AMUX_WORKER=first bash "$AM" land --no-batch > "$T/first.out" 2>&1) &
waitfor '[ -e "$T/pushing" ]' || { echo "FAIL setup: first never reached its push"; cat "$T/first.out"; cleanup; exit 1; }
touch "$T/hold-sk"
(cd sk && AMUX_WORKER=sk LAND_PRECHECK_SKIP=frontend bash "$AM" land > "$T/sk.out" 2>&1) &
waitfor 'q="$(ls -d "$HOME"/.amux/locks/land-*.q 2>/dev/null | head -1)"; [ -n "$q" ] && ls "$q" | grep -q .' \
  || { echo "FAIL setup: sk never queued"; cat "$T/sk.out"; cleanup; exit 1; }
q="$(ls -d "$HOME"/.amux/locks/land-*.q | head -1)"
sleep 1.1   # tickets sort by arrival time; keep ok behind sk
(cd ok && AMUX_WORKER=ok bash "$AM" land > "$T/ok.out" 2>&1) &
waitfor '[ "$(ls "$q" | wc -l | tr -d " ")" -ge 2 ]' || { echo "FAIL setup: ok never queued"; cat "$T/ok.out"; cleanup; exit 1; }
[ "$(line sk 7)" = "not judged: gate(s) frontend, skipped by LAND_PRECHECK_SKIP" ] \
  && ok "a skip marks the ticket unjudged" || bad "sk's line 7 is '$(line sk 7)'"
[ "$(line sk 4)" = 0 ] && ok "and keeps it out of batches (lands alone)" || bad "sk's line 4 is '$(line sk 4)'"
[ "$(runs sk frontend)" = 1 ] && grep -q "^sk skip=frontend mode=enqueue budget=900$" "$T/runs" \
  && ok "the enqueue precheck ran with the skip and its own 900 s budget" || bad "sk's enqueue run: $(grep '^sk ' "$T/runs")"
waitfor '[ "$(runs sk "")" -ge 1 ]' || bad "sk's recheck never ran without the skip: $(grep '^sk ' "$T/runs")"
grep -q "^sk skip= mode=enqueue budget=1800$" "$T/runs" && ok "the recheck runs the skipped gate, with a 1800 s budget" || bad "sk's recheck run: $(grep '^sk ' "$T/runs")"
[ -L "$q/.skip-recheck-1" ] && ok "and holds the queue's one recheck slot while it runs" || bad "no slot held during sk's recheck: $(ls -a "$q")"
rm -f "$T/hold-sk"
waitfor 'grep -q "sk .*verdict=land_unjudged_rechecked result=pass skip=lifted" "$log"' \
  && ok "a pass lifts the skip, logged" || bad "no skip=lifted for sk: $(grep -a ' sk ' "$log" | tail -3)"
waitfor '[ -z "$(line sk 7)" ] && [ "$(line sk 4)" = 1 ]' \
  && ok "the ticket reads judged and batchable" || bad "sk's ticket: line 4 '$(line sk 4)' line 7 '$(line sk 7)'"
[ ! -e "$q/.skip-recheck-1" ] && ok "the slot is given back" || bad "the slot is still held: $(readlink "$q/.skip-recheck-1")"
rm -f "$T/gate"
waitfor 'grep -q "sk landed .* on main" "$log"' || { echo "FAIL sk never landed"; grep -a ' sk \| ok ' "$log" | tail -8; cleanup; exit 1; }
landed_sk="$(grep -a "sk landed .* on main" "$log")"
case "$landed_sk" in *"with ok"*) ok "sk leads and its batch carries the judged ticket behind it" ;; *) bad "sk landed without ok: $landed_sk" ;; esac
waitfor 'onmain ok' && onmain sk && ok "both changes are on main" || bad "main lacks sk or ok"
[ "$(runs sk "")" = 1 ] && ok "one recheck judged it" || bad "sk ran $(runs sk "") rechecks without the skip"
! grep -q "^sk skip=frontend mode=batch " "$T/runs" && ok "the lifted skip is gone from its batch check too" || bad "sk's batch check kept the skip: $(grep '^sk ' "$T/runs")"

# rf: the recheck that runs the skipped gate refuses; the skip stands. Its
# later rechecks keep the skip; once one of them judges every gate the range
# selects, it lands, alone.
touch "$T/red-rf"
(cd rf && AMUX_WORKER=rf LAND_PRECHECK_SKIP=frontend AMUX_LAND_UNJUDGED_MAX_S=600 bash "$AM" land > "$T/rf.out" 2>&1; echo $? > "$T/rf.rc") &
waitfor 'grep -q "rf .*verdict=land_skip_rechecked result=refused" "$log"' \
  && ok "a refused recheck keeps the skip, logged" || bad "no land_skip_rechecked result=refused for rf: $(grep -a ' rf ' "$log" | tail -3)"
[ -n "$(line rf 1)" ] && ok "the ticket keeps its place" || bad "rf's ticket left the queue"
[ "$(line rf 7)" = "not judged: gate(s) frontend, skipped by LAND_PRECHECK_SKIP" ] && ok "and still reads unjudged" || bad "rf's line 7 is '$(line rf 7)'"
[ "$(line rf 4)" = 0 ] && ok "and out of batches" || bad "rf's line 4 is '$(line rf 4)'"
waitfor '[ "$(runs rf frontend)" -ge 3 ]' && ok "later rechecks keep the skip" || bad "rf never rechecked with the skip: $(grep '^rf ' "$T/runs")"
touch "$T/judged-rf"
waitfor '[ -s "$T/rf.rc" ]' || bad "rf never finished: $(grep -a ' rf ' "$log" | tail -3)"
[ "$(cat "$T/rf.rc" 2>/dev/null)" = 0 ] && onmain rf && ok "once a recheck with the skip judges it, it lands" || bad "rf rc $(cat "$T/rf.rc" 2>/dev/null), on main: $(onmain rf && echo yes || echo no)"
grep -q "rf .*result=pass" "$log" && ! grep -q "rf .*skip=lifted" "$log" && ok "and the skip was never lifted" || bad "rf's rechecks: $(grep -a ' rf .*rechecked' "$log")"
[ "$(runs rf "")" = 1 ] && ok "the skipped gate ran once for that commit" || bad "rf ran $(runs rf "") rechecks without the skip"

# nb: --no-batch stays: the lift doesn't turn batching on.
(cd nb && AMUX_WORKER=nb LAND_PRECHECK_SKIP=frontend bash "$AM" land --no-batch > "$T/nb.out" 2>&1) &
waitfor 'grep -q "nb landed .* on main" "$log"' || bad "nb never landed: $(grep -a ' nb ' "$log" | tail -3)"
grep -q "nb .*result=pass skip=lifted" "$log" && grep -q "nb .*still lands alone (queued with --no-batch)" "$log" \
  && ok "with --no-batch the lift says it still lands alone" || bad "nb's lift: $(grep -a ' nb .*rechecked' "$log")"

fi

if [ "$PART" = slots ]; then
# s1, s2: one recheck of a skipped gate at a time; a dead waiter's slot is taken back.
touch "$T/gate" "$T/hold-s1"; rm -f "$T/pushing"
(cd a && echo again > again && git add again && git commit -qm again && AMUX_WORKER=first bash "$AM" land --no-batch > "$T/first2.out" 2>&1) &
waitfor '[ -e "$T/pushing" ]' || bad "first's second land never reached its push"
q="$(ls -d "$HOME"/.amux/locks/land-*.q 2>/dev/null | head -1)"
[ -n "$q" ] || { echo "FAIL setup: first queued no ticket"; cleanup; exit 1; }
sh -c 'exit 0' & dp=$!; wait "$dp"
ln -s "$dp" "$q/.skip-recheck-1"
(cd s1 && AMUX_WORKER=s1 LAND_PRECHECK_SKIP=frontend bash "$AM" land > "$T/s1.out" 2>&1) &
waitfor '[ "$(runs s1 "")" -ge 1 ]' || bad "s1's recheck never ran without the skip"
[ "$(readlink "$q/.skip-recheck-1" 2>/dev/null)" != "$dp" ] && ok "a slot whose waiter is gone is taken back" || bad "the dead waiter's slot was kept"
(cd s2 && AMUX_WORKER=s2 LAND_PRECHECK_SKIP=frontend bash "$AM" land > "$T/s2.out" 2>&1) &
waitfor 'grep -q "s2 .*verdict=land_skip_recheck_slot_wait" "$log"' \
  && ok "a second recheck waits for the slot, logged" || bad "no slot wait for s2: $(grep -a ' s2 ' "$log" | tail -3)"
[ "$(runs s2 "")" = 0 ] && ok "and doesn't run the skipped gate meanwhile" || bad "s2 ran the gate while s1 held the slot"
rm -f "$T/hold-s1"
waitfor '[ "$(runs s2 "")" -ge 1 ]' || bad "s2's recheck never ran after s1's"
awk '/^s1 end$/{e=NR} /^s2 skip= mode=enqueue /{if(!s)s=NR} END{exit !(e && s && s > e)}' "$T/runs" \
  && ok "s2's ran after s1's ended" || bad "s2's recheck overlapped s1's: $(grep '^s[12] ' "$T/runs")"
rm -f "$T/gate"
waitfor 'onmain s1 && onmain s2' && ok "both land once judged" || bad "s1 or s2 not on main: $(grep -a ' s[12] ' "$log" | tail -4)"

# ks: AMUX_LAND_RECHECK_SKIPPED=0 keeps the skip in every recheck.
(cd ks && AMUX_WORKER=ks LAND_PRECHECK_SKIP=frontend AMUX_LAND_RECHECK_SKIPPED=0 AMUX_LAND_UNJUDGED_MAX_S=600 bash "$AM" land > "$T/ks.out" 2>&1) &
waitfor '[ "$(runs ks frontend)" -ge 3 ]' || bad "ks never rechecked: $(grep '^ks ' "$T/runs")"
touch "$T/judged-ks"
waitfor 'grep -q "ks landed .* on main" "$log"' || bad "ks never landed: $(grep -a ' ks ' "$log" | tail -3)"
[ "$(runs ks "")" = 0 ] && ok "AMUX_LAND_RECHECK_SKIPPED=0 rechecks with the skip only" || bad "ks runs: $(grep '^ks ' "$T/runs")"

# kc: a slot left by a waiter that died without its EXIT trap (SIGKILL), whose
# pid the OS then gave to another process. The slot names <pid>@<start time>,
# so the live stranger does not hold it (land review F2, 12-06).
sleep 600 & stranger=$!
ln -s "$stranger@Mon1Jan000000001970" "$q/.skip-recheck-1"
touch "$T/gate" "$T/hold-kc"; rm -f "$T/pushing"
(cd a && echo third > third && git add third && git commit -qm third && AMUX_WORKER=first bash "$AM" land --no-batch > "$T/first3.out" 2>&1) &
waitfor '[ -e "$T/pushing" ]' || bad "first's third land never reached its push"
(cd kc && AMUX_WORKER=kc LAND_PRECHECK_SKIP=frontend bash "$AM" land > "$T/kc.out" 2>&1) &
waitfor '[ "$(runs kc "")" -ge 1 ]' && ok "a slot naming a reused pid (live, other start time) is taken back" || bad "kc's recheck never ran: slot -> $(readlink "$q/.skip-recheck-1")"
case "$(readlink "$q/.skip-recheck-1" 2>/dev/null)" in "$stranger"*) bad "the stranger still holds the slot" ;; *@*) ok "the slot now names kc's waiter with its start time" ;; *) bad "slot reads '$(readlink "$q/.skip-recheck-1")'" ;; esac
grep -q "verdict=land_skip_recheck_slot_reclaimed" "$log" && ok "the takeback is logged" || bad "no land_skip_recheck_slot_reclaimed line"
kill "$stranger" 2>/dev/null
rm -f "$T/gate" "$T/hold-kc"
waitfor 'onmain kc' && ok "kc lands once judged" || bad "kc not on main: $(grep -a ' kc ' "$log" | tail -3)"

fi

cleanup
exit $fail
