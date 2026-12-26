#!/usr/bin/env bash
# The land precheck's three machine bounds (mixpeek-meta-worker, 12-07): a
# machine-wide slot count, a bounded wait while the boundary guard reads the
# machine critical, and an RSS cap that stops the precheck and leaves its
# ticket unjudged. Temp dirs and local processes only.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
# shellcheck source=/dev/null
source "$ROOT/amux"
set +e
pass=0; fail=0
ok() { if eval "$2"; then echo "  PASS  $1"; pass=$((pass+1)); else echo "  FAIL  $1"; fail=$((fail+1)); fi; }
TMP=$(mktemp -d); trap 'kill $(jobs -p) 2>/dev/null; rm -rf "$TMP"' EXIT
export HOME="$TMP/home" AMUX_LAND_PRECHECK_POLL_S=1
mkdir -p "$HOME"
# From a repository that declares nothing: amux's own .amux/land.conf says its precheck is
# light, so from this checkout no cell below waited for anything (red since 122ced2e9).
git init -q -b main "$TMP/plain" && cd "$TMP/plain" || exit 1
ok "with no guard installed the level reads unknown, never a wait" '[ "$(AMUX_LAND_GUARD_LEVEL_CMD= _land_guard_level)" = unknown ]'
log="$TMP/land.log"; : > "$log"
D="$(_land_pc_slot_dir)"
admit_bg() { # <out file>: a separate process asks for a slot, says what it got, then holds it 3 s
  bash -c 'source "$1"; set +e; _land_precheck_admit me "$2" enqueue; echo "got=$_LAND_PC_SLOT" > "$3"; sleep 3; _land_precheck_release' _ "$ROOT/amux" "$log" "$1" &
}

echo "1. a precheck waits while every slot is held by a live process, then takes the freed one"
export AMUX_LAND_PRECHECK_SLOTS=1 AMUX_LAND_PRECHECK_MEM_WAIT_S=0
mkdir -p "$D"; sleep 60 & holder=$!
ln -s "$holder@$(_land_pstart $holder)" "$D/slot-1"
admit_bg "$TMP/got1"; w=$!
# Polled, not a fixed 3 s: sourcing amux in a fresh bash took longer than that at load 125 (12-24).
for _ in $(seq 1 40); do grep -q 'verdict=land_precheck_slot_wait' "$log" && break; sleep 0.5; done
ok "it has not run while the slot is held" '[ ! -s "$TMP/got1" ]'
ok "it says why (verdict=land_precheck_slot_wait, naming the holder)" "grep -q 'verdict=land_precheck_slot_wait' \"\$log\" && grep -q 'pid(s) $holder' \"\$log\""
kill "$holder"; wait "$holder" 2>/dev/null
for _ in $(seq 1 10); do [ -s "$TMP/got1" ] && break; sleep 1; done
ok "it takes the slot once the holder is gone" 'grep -q "got=$D/slot-1" "$TMP/got1"'
wait "$w"
ok "and gives it back when done" '[ ! -e "$D/slot-1" ]'

echo "2. a slot named by a dead or reused pid is reclaimed at once"
sleep 0.1 & dead=$!; wait "$dead"
ln -s "$dead@x" "$D/slot-1"
t0=$(date +%s); admit_bg "$TMP/got2"; w=$!
for _ in $(seq 1 10); do [ -s "$TMP/got2" ] && break; sleep 0.5; done
ok "a dead holder's slot is taken without waiting" '[ -s "$TMP/got2" ] && [ $(( $(date +%s) - t0 )) -le 3 ]'
wait "$w"
sleep 60 & live=$!
ln -s "$live@not-its-start-time" "$D/slot-1"
admit_bg "$TMP/got2b"; w=$!
for _ in $(seq 1 10); do [ -s "$TMP/got2b" ] && break; sleep 0.5; done
ok "a live pid with another start time (reused) does not hold it" '[ -s "$TMP/got2b" ]'
wait "$w"; kill "$live" 2>/dev/null; wait "$live" 2>/dev/null

echo "3. N slots admit N at once"
export AMUX_LAND_PRECHECK_SLOTS=2
admit_bg "$TMP/g3a"; a=$!; admit_bg "$TMP/g3b"; b=$!
for _ in $(seq 1 10); do [ -s "$TMP/g3a" ] && [ -s "$TMP/g3b" ] && break; sleep 0.5; done
ok "two slots run two prechecks together" '[ -s "$TMP/g3a" ] && [ -s "$TMP/g3b" ] && [ "$(cat "$TMP/g3a")" != "$(cat "$TMP/g3b")" ]'
wait "$a" "$b"

echo "4. a critical machine holds a precheck to its bound, and a recovery lets it go early"
export AMUX_LAND_PRECHECK_SLOTS=0
: > "$log"
AMUX_LAND_GUARD_LEVEL_CMD="echo critical" AMUX_LAND_PRECHECK_MEM_WAIT_S=3 _land_precheck_admit me "$log" enqueue
ok "it waited (verdict=land_precheck_mem_wait)" 'grep -q "verdict=land_precheck_mem_wait" "$log"'
ok "then ran past the bound (verdict=land_precheck_mem_bound_passed)" 'grep -q "verdict=land_precheck_mem_bound_passed" "$log"'
: > "$log"; echo critical > "$TMP/level"
( sleep 2; echo ok > "$TMP/level" ) &
t0=$(date +%s)
AMUX_LAND_GUARD_LEVEL_CMD="cat $TMP/level" AMUX_LAND_PRECHECK_MEM_WAIT_S=60 _land_precheck_admit me "$log" enqueue
ok "a machine that leaves critical releases it before the bound" '[ $(( $(date +%s) - t0 )) -lt 10 ] && ! grep -q mem_bound_passed "$log"'
: > "$log"
AMUX_LAND_GUARD_LEVEL_CMD="echo strained" AMUX_LAND_PRECHECK_MEM_WAIT_S=60 _land_precheck_admit me "$log" enqueue
ok "strained is not a wait" '[ ! -s "$log" ]'

echo "5. a precheck past its RSS cap is stopped and left unjudged"
t0=$(date +%s)
out="$(AMUX_LAND_PRECHECK_MAX_RSS_MB=40 AMUX_LAND_PRECHECK_RSS_POLL_S=1 perl -e "$_LAND_PC_TIMEOUT_PL" 120 \
  python3 -c 'import time,sys; print("land-precheck: gate secrets FAIL"); sys.stdout.flush(); a=bytearray(200*1024*1024); time.sleep(60)' 2>&1)"; rc=$?
ok "stopped (rc 144) well before its 60 s run" '[ "$rc" = 144 ] && [ $(( $(date +%s) - t0 )) -lt 30 ]'
ok "it says so (verdict=land_precheck_rss_stopped with the MB)" 'printf "%s" "$out" | grep -q "verdict=land_precheck_rss_stopped rss_mb=[0-9]* cap_mb=40"'
ok "and reads as unjudged, not refused, though a leg printed FAIL" '[ "$(_land_precheck_verdict "$rc" "$out")" = unmeasured ]'
out="$(AMUX_LAND_PRECHECK_MAX_RSS_MB=0 AMUX_LAND_PRECHECK_RSS_POLL_S=1 perl -e "$_LAND_PC_TIMEOUT_PL" 60 \
  python3 -c 'import time; a=bytearray(100*1024*1024); time.sleep(2); print("land-precheck: passed")' 2>&1)"; rc=$?
ok "cap 0 turns the watch off" '[ "$rc" = 0 ] && ! printf "%s" "$out" | grep -q rss_stopped'

echo "5b. the queue's head never waits: it takes the lock next (12-07: a waiting head stalled mixpeek's queue 25 min)"
export AMUX_LAND_PRECHECK_SLOTS=1
q="$TMP/land-x.q"; mkdir -p "$q"; tname="100000000001-$$"; echo lane > "$q/$tname"
sleep 60 & h5=$!; rm -f "$D/slot-1"; ln -s "$h5@$(_land_pstart $h5)" "$D/slot-1"
: > "$log"; t0=$(date +%s)
AMUX_LAND_GUARD_LEVEL_CMD="echo critical" AMUX_LAND_PRECHECK_MEM_WAIT_S=60 _land_precheck_admit me "$log" recheck
ok "a head ticket runs at once though every slot is held and the machine is critical" '[ $(( $(date +%s) - t0 )) -le 2 ] && [ -z "$_LAND_PC_SLOT" ] && grep -q "verdict=land_precheck_head_runs" "$log"'
echo lane > "$q/000000000001-1"; sleep 30 & other=$!; mv "$q/000000000001-1" "$q/000000000001-$other"
( sleep 3; rm -f "$q/000000000001-$other" ) &
: > "$log"; t0=$(date +%s)
AMUX_LAND_GUARD_LEVEL_CMD="echo ok" _land_precheck_admit me "$log" recheck
ok "a waiter that becomes the head mid-wait stops waiting" '[ $(( $(date +%s) - t0 )) -le 8 ] && grep -q "stops waiting for a slot: this ticket now heads" "$log"'
lock="$TMP/land-x"; mkdir -p "$lock"; echo $$ > "$lock/pid"; rm -f "$q/$tname"; echo lane > "$q/000000000001-$h5"
: > "$log"; t0=$(date +%s)
AMUX_LAND_GUARD_LEVEL_CMD="echo critical" AMUX_LAND_PRECHECK_MEM_WAIT_S=60 _land_precheck_admit me "$log" waiting
ok "a land that holds main runs at once, though its ticket is out of the queue" '[ $(( $(date +%s) - t0 )) -le 5 ] && [ -z "$_LAND_PC_SLOT" ] && grep -q "verdict=land_precheck_head_runs" "$log"'
echo "$h5" > "$lock/pid"; : > "$log"
AMUX_LAND_GUARD_LEVEL_CMD="echo critical" AMUX_LAND_PRECHECK_MEM_WAIT_S=2 AMUX_LAND_PRECHECK_SLOTS=0 _land_precheck_admit me "$log" waiting
ok "and one that another land holds main against waits" 'grep -q "verdict=land_precheck_mem_wait" "$log"'
kill "$h5" "$other" 2>/dev/null; rm -f "$D/slot-1"; unset q tname lock

echo "5d. an enqueue to a repository with no holder and an empty queue runs at once"
export AMUX_LAND_PRECHECK_SLOTS=1
sleep 60 & h7=$!; rm -f "$D/slot-1"; ln -s "$h7@$(_land_pstart $h7)" "$D/slot-1"
lock="$TMP/land-z"; mkdir -p "$lock.q"
: > "$log"; t0=$(date +%s)
AMUX_LAND_GUARD_LEVEL_CMD="echo ok" _land_precheck_admit me "$log" enqueue
ok "it takes no slot and does not wait" '[ $(( $(date +%s) - t0 )) -le 2 ] && [ -z "$_LAND_PC_SLOT" ] && grep -q "verdict=land_precheck_head_runs" "$log"'
echo lane > "$lock.q/100000000009-$h7"
( sleep 3; rm -f "$D/slot-1" ) &
: > "$log"; t0=$(date +%s)
AMUX_LAND_GUARD_LEVEL_CMD="echo ok" _land_precheck_admit me "$log" enqueue
ok "with someone queued it waits for a slot like any other" '[ $(( $(date +%s) - t0 )) -ge 2 ] && grep -q "verdict=land_precheck_slot_wait" "$log"'
rm -f "$lock.q"/*
git init -q "$TMP/r5d"; git -C "$TMP/r5d" remote add origin "https://example.invalid/r5d.git"
lock="$HOME/.amux/locks/land-$(printf '%s %s' "https://example.invalid/r5d.git" main | shasum | cut -c1-16)"; mkdir -p "$lock.q"
echo lane > "$lock.q/100000000010-$h7"; ln -s "$h7@$(_land_pstart $h7)" "$D/slot-1" 2>/dev/null
( cd "$TMP/r5d" && remote=origin branch=main; unset lock; : > "$log"; t0=$(date +%s)
  AMUX_LAND_GUARD_LEVEL_CMD="echo ok" AMUX_LAND_PRECHECK_POLL_S=1 timeout 20 bash -c 'source "$1"; set +e; remote=origin branch=main; _land_precheck_admit me "$2" enqueue' _ "$ROOT/amux" "$log"; true )
ok "before lock is set, a busy queue is found from the remote and the enqueue waits" 'grep -q "verdict=land_precheck_slot_wait" "$log"'
rm -f "$lock.q"/*; : > "$log"
( cd "$TMP/r5d" && AMUX_LAND_GUARD_LEVEL_CMD="echo ok" timeout 20 bash -c 'source "$1"; set +e; remote=origin branch=main; _land_precheck_admit me "$2" enqueue' _ "$ROOT/amux" "$log"; true )
ok "and an idle one found that way runs at once" 'grep -q "verdict=land_precheck_head_runs" "$log"'
_land_precheck_release; kill "$h7" 2>/dev/null; rm -f "$D/slot-1"; unset lock

echo "5g. when a repository falls idle ONE waiting enqueue leads it, and the rest keep to the slots"
export AMUX_LAND_PRECHECK_SLOTS=1 AMUX_LAND_PRECHECK_MEM_WAIT_S=0
sleep 60 & h8=$!; rm -f "$D"/slot-* "$D"/wait-* "$D"/lead-*; ln -s "$h8@$(_land_pstart $h8)" "$D/slot-1"
idle="$TMP/land-idle"; mkdir -p "$idle.q"; echo lane > "$idle.q/100000000011-$h8"; : > "$log"
crowd=()
for i in 1 2 3 4 5 6; do
  bash -c 'source "$1"; set +e; lock="$2"; _land_precheck_admit "me$3" "$4" enqueue; echo ran >> "$5"; sleep 6; _land_precheck_release' _ "$ROOT/amux" "$idle" "$i" "$log" "$TMP/ran5g" &
  crowd+=($!)
done
for _ in $(seq 1 20); do [ "$(grep -c 'verdict=land_precheck_slot_wait' "$log")" -ge 6 ] && break; sleep 1; done
ok "control: with a land queued all six wait" '[ "$(grep -c "verdict=land_precheck_slot_wait" "$log")" -eq 6 ] && [ ! -s "$TMP/ran5g" ]'
rm -f "$idle.q"/*; sleep 4
ok "the queue empties and one runs, not six (2026-12-22: 39 at once)" '[ "$(wc -l < "$TMP/ran5g" 2>/dev/null || echo 0)" -eq 1 ] && [ "$(grep -c "verdict=land_precheck_head_runs" "$log")" -eq 1 ]'
sleep 6
ok "the next leads once the first is done" '[ "$(wc -l < "$TMP/ran5g")" -eq 2 ]'
kill "${crowd[@]}" "$h8" 2>/dev/null; wait "${crowd[@]}" 2>/dev/null; rm -f "$D"/slot-* "$D"/wait-*
ln -sfn "999999@gone" "$D/lead-$(basename "$idle")"; lock="$idle"; : > "$log"
_land_precheck_admit me "$log" enqueue
ok "a leader that died is replaced" 'grep -q "verdict=land_precheck_head_runs" "$log"'
_land_precheck_release
ok "and the claim is given back" '[ -z "$(ls "$D"/lead-* 2>/dev/null)" ]'
unset lock

echo "5e. slots go to waiters in arrival order, not to whoever polls first"
export AMUX_LAND_PRECHECK_SLOTS=1
sleep 60 & h8=$!; rm -f "$D/slot-1" "$D"/wait-*; ln -s "$h8@$(_land_pstart $h8)" "$D/slot-1"
admit_bg "$TMP/fifo-a"; fa=$!; sleep 2
admit_bg "$TMP/fifo-b"; fb=$!; sleep 2
ok "both wait with a ticket each, in order" '[ "$(ls "$D" | grep -c "^wait-")" = 2 ]'
kill "$h8" 2>/dev/null; wait "$h8" 2>/dev/null
for _ in $(seq 1 15); do [ -s "$TMP/fifo-a" ] && break; sleep 0.5; done
ok "the first to arrive takes the freed slot" '[ -s "$TMP/fifo-a" ] && [ ! -s "$TMP/fifo-b" ]'
wait "$fa" "$fb"
ok "and the second follows once it is free, leaving no ticket behind" '[ -s "$TMP/fifo-b" ] && [ -z "$(ls "$D" | grep "^wait-")" ]'
grep -q "at place [0-9]* of [0-9]* in line (verdict=land_precheck_slot_taken)" "$log" && ok "the take names its place in line" true || ok "the take names its place in line" false
sleep 30 & h9=$!; ln -sfn "$h9@gone" "$D/wait-000000000001-1"
ok "a dead waiter's ticket is no obstacle" 'AMUX_LAND_GUARD_LEVEL_CMD="echo ok" _land_precheck_admit me "$log" enqueue; [ -n "$_LAND_PC_SLOT" ] && [ ! -e "$D/wait-000000000001-1" ]'
_land_precheck_release; kill "$h9" 2>/dev/null; rm -f "$D/slot-1"
sleep 30 & h10=$!; ln -sfn "$h10@$(_land_pstart $h10)" "$D/wait-000000000001-$h10"
admit_bg "$TMP/fifo-c"; fc=$!; sleep 3
ok "with a slot free, a newcomer behind an older live waiter does not take it" '[ ! -s "$TMP/fifo-c" ] && [ ! -e "$D/slot-1" ]'
rm -f "$D/wait-000000000001-$h10"; kill "$h10" 2>/dev/null
for _ in $(seq 1 10); do [ -s "$TMP/fifo-c" ] && break; sleep 0.5; done
ok "and takes it once the older waiter is gone" '[ -s "$TMP/fifo-c" ]'
wait "$fc"

echo "5f. a recheck takes the next free slot ahead of first prechecks that arrived earlier"
recheck_bg() { # <out file>
  bash -c 'source "$1"; set +e; _land_precheck_admit me "$2" recheck; echo "got=$_LAND_PC_SLOT" > "$3"; sleep 3; _land_precheck_release' _ "$ROOT/amux" "$log" "$1" &
}
export AMUX_LAND_PRECHECK_SLOTS=1
sleep 60 & h11=$!; rm -f "$D/slot-1" "$D"/wait-*; : > "$log"; ln -s "$h11@$(_land_pstart $h11)" "$D/slot-1"
admit_bg "$TMP/rc-first"; rf=$!; sleep 2
recheck_bg "$TMP/rc-re"; rr=$!; sleep 2
ok "the recheck waits with a wait-0- ticket, the first precheck with a plain one" '[ "$(ls "$D" | grep -c "^wait-0-")" = 1 ] && [ "$(ls "$D" | grep -c "^wait-")" = 2 ]'
grep -q "recheck precheck waits at place 1 of 2 in line" "$log" && ok "the recheck reports place 1 of 2" true || ok "the recheck reports place 1 of 2" false
kill "$h11" 2>/dev/null; wait "$h11" 2>/dev/null
for _ in $(seq 1 15); do [ -s "$TMP/rc-re" ] && break; sleep 0.5; done
ok "the recheck takes the freed slot first, though it arrived later" '[ -s "$TMP/rc-re" ] && [ ! -s "$TMP/rc-first" ]'
wait "$rf" "$rr"
ok "the first precheck follows, leaving no ticket behind" '[ -s "$TMP/rc-first" ] && [ -z "$(ls "$D" | grep "^wait-")" ]'
grep -q "ahead of first prechecks as a recheck (verdict=land_precheck_slot_taken)" "$log" && ok "the take says it went ahead as a recheck" true || ok "the take says it went ahead as a recheck" false

echo "5g. a poll costs the same however long the line is (MSG-162392, 12-22: 32 + 5 processes per ticket, 77 a second from 19 waiters)"
export AMUX_LAND_PRECHECK_SLOTS=1 AMUX_LAND_PRECHECK_MEM_WAIT_S=0
rm -f "${D:?}"/slot-* "${D:?}"/wait-*
sleep 120 & h12=$!; ln -s "$h12@$(_land_pstart $h12)" "$D/slot-1"; ahead=""
for i in 1 2 3 4 5 6 7 8; do
  sleep 120 & p=$!; ahead="$ahead $p"; ln -s "$p@$(_land_pstart $p)" "$D/wait-00000000000$i-$p"
done
mkdir -p "$TMP/shim"
for n in ls ps readlink tr seq grep cut sed cat sort date git shasum mv rm sleep; do
  printf '#!/bin/sh\necho %s >> "%s"\nexec "%s" "$@"\n' "$n" "$TMP/calls" "$(command -v "$n")" > "$TMP/shim/$n"
done
chmod +x "$TMP/shim/"*; : > "$TMP/calls"; : > "$log"
( export PATH="$TMP/shim:$PATH"; exec bash -c 'source "$1"; set +e; _land_precheck_admit me "$2" enqueue; echo "got=$_LAND_PC_SLOT" > "$3"; _land_precheck_release' _ "$ROOT/amux" "$log" "$TMP/g5g" ) & w=$!
for _ in $(seq 1 60); do grep -q 'waits at place 9 of 9 in line' "$log" && break; sleep 0.5; done
ok "eight live tickets put the ninth at place 9" 'grep -q "waits at place 9 of 9 in line" "$log"'
: > "$TMP/calls"   # counted in polls, not seconds: at load 150 a 1 s poll took 5
for _ in $(seq 1 240); do [ "$(grep -c '^sleep' "$TMP/calls")" -ge 3 ] && break; sleep 0.5; done
polls="$(grep -c '^sleep' "$TMP/calls")"; others="$(grep -vc '^sleep' "$TMP/calls")"
ok "a poll behind eight others starts at most 3 processes ($others in $polls polls)" '[ "$polls" -ge 2 ] && [ "$others" -le $((polls * 3 + 3)) ]'
ok "and no live ticket is dropped" '[ "$(ls "$D" | grep -c "^wait-")" = 9 ] && [ -L "$D/slot-1" ]'
printf '#!/bin/sh\nexit 1\n' > "$TMP/shim/ps"; sleep 3
ok "a ps that does not answer drops nobody and frees no slot" '[ "$(ls "$D" | grep -c "^wait-")" = 9 ] && [ -L "$D/slot-1" ] && [ ! -s "$TMP/g5g" ]'
printf '#!/bin/sh\nexec /bin/ps "$@"\n' > "$TMP/shim/ps"
kill $h12 $ahead 2>/dev/null; wait $h12 $ahead 2>/dev/null
for _ in $(seq 1 30); do [ -s "$TMP/g5g" ] && break; sleep 0.5; done
ok "it takes the slot once the line ahead is gone" 'grep -q "got=$D/slot-1" "$TMP/g5g"'
wait "$w"; rm -f "${D:?}"/slot-* "${D:?}"/wait-*

echo "5c. a waiter in a slot wait leaves it when new land code is installed"
export AMUX_LAND_PRECHECK_SLOTS=1
q="$TMP/land-y.q"; mkdir -p "$q"; echo lane > "$q/000000000001-1"; sleep 30 & hd=$!; mv "$q/000000000001-1" "$q/000000000001-$hd"
tname="100000000002-$$"; echo lane > "$q/$tname"
sleep 60 & h6=$!; rm -f "$D/slot-1"; ln -s "$h6@$(_land_pstart $h6)" "$D/slot-1"
printf 'LAND_BEHAVIOR_VERSION="%s"\n' "$LAND_BEHAVIOR_VERSION" > "$TMP/self"
( sleep 3; printf 'LAND_BEHAVIOR_VERSION="9999-new"\n' > "$TMP/self" ) &
: > "$log"; t0=$(date +%s); arc=0
AMUX_LAND_SELF_FILE="$TMP/self" AMUX_LAND_GUARD_LEVEL_CMD="echo ok" _land_precheck_admit me "$log" recheck || arc=$?
ok "it stops waiting with rc 3 soon after the install" '[ "$arc" = 3 ] && [ $(( $(date +%s) - t0 )) -le 8 ] && grep -q "verdict=land_precheck_wait_upgraded" "$log"'
ok "with no slot taken" '[ -z "$_LAND_PC_SLOT" ]'
kill "$h6" "$hd" 2>/dev/null; rm -f "$D/slot-1"; unset q tname

echo "6. the holder's batch precheck takes no slot and waits on no memory"
ok "_land_precheck_exec does not admit" '! declare -f _land_precheck_exec | grep -q _land_precheck_admit'
ok "_land_precheck does" 'declare -f _land_precheck | grep -q _land_precheck_admit'

echo "7. a granted --priority land skips the critical wait and goes first for a slot (meta, 12-14)"
export AMUX_LAND_PRECHECK_SLOTS=1
rm -f "$D"/slot-* "$D"/wait-*; : > "$log"; t0=$(date +%s)
( priority=1; AMUX_LAND_GUARD_LEVEL_CMD="echo critical" AMUX_LAND_PRECHECK_MEM_WAIT_S=30 _land_precheck_admit me "$log" enqueue; _land_precheck_release )
ok "it does not wait for the critical machine (verdict=land_precheck_priority_skips_mem_wait)" '[ $(( $(date +%s) - t0 )) -le 5 ] && grep -q "verdict=land_precheck_priority_skips_mem_wait" "$log"'
ok "and land.log names it as a priority land (verdict=land_precheck_priority_first)" 'grep -q "verdict=land_precheck_priority_first" "$log"'
admit_prio_bg() { # like admit_bg, as a --priority land
  bash -c 'source "$1"; set +e; priority=1; _land_precheck_admit me "$2" enqueue; echo "got=$_LAND_PC_SLOT $(date +%s%N)" > "$3"; sleep 3; _land_precheck_release' _ "$ROOT/amux" "$log" "$1" &
}
sleep 60 & h7=$!
ln -s "$h7@$(_land_pstart $h7)" "$D/slot-1"
export AMUX_LAND_PRECHECK_MEM_WAIT_S=0
admit_bg "$TMP/g7plain"; w7a=$!
sleep 2
admit_prio_bg "$TMP/g7prio"; w7b=$!
sleep 2
kill "$h7"; wait "$h7" 2>/dev/null
for _ in $(seq 1 10); do [ -s "$TMP/g7prio" ] && break; sleep 1; done
ok "the later priority land takes the freed slot first" '[ -s "$TMP/g7prio" ] && [ ! -s "$TMP/g7plain" ]'
wait "$w7a" "$w7b" 2>/dev/null
ok "the ordinary waiter runs after it" '[ -s "$TMP/g7plain" ]'
rm -f "$D"/slot-* "$D"/wait-*

echo "priority. a High worker's first precheck passes the ones already waiting, and Low lets later ones by"
mkdir -p "$HOME/.amux/bin" "$HOME/.amux/sessions"; cp "$ROOT/scripts/worker_priority.py" "$HOME/.amux/bin/"
for p in high low; do echo "AMUX_WORKER_PRIORITY=$p" > "$HOME/.amux/sessions/w-$p.env"; done
( export AMUX_LAND_PRECHECK_SLOTS=1 AMUX_LAND_PRECHECK_MEM_WAIT_S=0; unset CC_HOME AMUX_HOME AMUX_SESSION AMUX_WORKER
  rm -f "$D"/wait-* "$D"/slot-*; : > "$TMP/order"; sleep 60 & h=$!
  ln -s "$h@$(_land_pstart $h)" "$D/slot-1"; kids=""
  for w in w-low w-normal w-high w-off; do
    n0=$(ls "$D" | grep -c '^wait-'); k=1; [ "$w" != w-off ] || { k=0; cp "$HOME/.amux/sessions/w-high.env" "$HOME/.amux/sessions/w-off.env"; }
    AMUX_LAND_WORKER_PRIORITY=$k bash -c 'source "$1"; set +e; _land_precheck_admit "$2" "$3" enqueue; echo "$2" >> "$4"; _land_precheck_release' _ "$ROOT/amux" "$w" "$log" "$TMP/order" & kids="$kids $!"
    for _ in $(seq 1 40); do [ "$(ls "$D" | grep -c '^wait-')" -gt "$n0" ] && break; sleep 0.5; done; sleep 1
  done
  kill "$h"; wait $kids 2>/dev/null )
ok "order is High, then arrival, then Low; the switch keeps plain arrival" '[ "$(tr "\n" " " < "$TMP/order")" = "w-high w-normal w-off w-low " ]'
ok "and the head start is logged" 'grep -q "w-high .*verdict=land_precheck_worker_priority priority=high head_start_s=21600" "$log"'

echo "8. a waiting land says so in its own output and --status lists the line (mixpeek-cicd, 12-24)"
export AMUX_LAND_PRECHECK_SLOTS=1 AMUX_LAND_PRECHECK_MEM_WAIT_S=0
rm -f "$D"/slot-* "$D"/wait-*; : > "$log"
mkdir -p "$HOME/.amux/locks/detached"
sleep 60 & h8=$!
ln -s "$h8@$(_land_pstart $h8)" "$D/slot-1"
printf 'holder-lane\n/x\n/y\n' > "$HOME/.amux/locks/detached/$h8"
printf 'me\n/x\n/y\n' > "$HOME/.amux/locks/detached/$$"   # this shell is the waiters' parent, as a detached wrapper is
bash -c 'source "$1"; set +e; AMUX_LAND_GUARD_LEVEL_CMD="echo ok" _land_precheck_admit me "$2" enqueue; _land_precheck_release' _ "$ROOT/amux" "$log" > "$TMP/dlog8" 2>&1 & w8=$!
for _ in $(seq 1 20); do grep -q 'place 1 of 1' "$TMP/dlog8" 2>/dev/null && break; sleep 0.5; done
ok "the wait is in the land's own output with its place in line" 'grep -q "^amux land: enqueue precheck waits at place 1 of 1 in line: 0 of 1 precheck slot(s) free, held by pid(s) $h8" "$TMP/dlog8"'
ok "and still in land.log (verdict=land_precheck_slot_wait)" 'grep -q "verdict=land_precheck_slot_wait" "$log"'
st8="$(_land_status_precheck_line me)"
ok "--status names the slot holder with its lane" 'printf "%s" "$st8" | grep -q "1 of 1 slot(s) held by $h8 (holder-lane); 1 waiting"'
ok "and the waiter at its place, as yours" 'printf "%s" "$st8" | grep -Eq "^ +1  me +waiting 0 min for a precheck slot \(pid $w8, first precheck\)  <- you"'
bash -c 'source "$1"; set +e; AMUX_LAND_GUARD_LEVEL_CMD="echo ok" _land_precheck_admit me "$2" recheck; _land_precheck_release' _ "$ROOT/amux" "$log" > /dev/null 2>&1 & w8b=$!
for _ in $(seq 1 30); do grep -q 'place 2 of 2' "$TMP/dlog8" 2>/dev/null && break; sleep 0.5; done
ok "a recheck that cuts ahead moves it, and the new place is printed" 'grep -q "^amux land: enqueue precheck waits at place 2 of 2 in line" "$TMP/dlog8"'
kill "$h8" 2>/dev/null; wait "$h8" 2>/dev/null
for _ in $(seq 1 30); do grep -q 'took slot' "$TMP/dlog8" 2>/dev/null && break; sleep 0.5; done
ok "and when it runs, its output says after how long" 'grep -q "^amux land: enqueue precheck took slot 1 of 1 after" "$TMP/dlog8"'
wait "$w8" "$w8b" 2>/dev/null
rm -f "$D"/slot-* "$D"/wait-* "$HOME/.amux/locks/detached/$h8" "$HOME/.amux/locks/detached/$$"
ok "an empty line prints nothing" '[ -z "$(_land_status_precheck_line me)" ]'

echo "a repository that declares its precheck light waits for neither the machine nor a slot"
R="$TMP/light"; git init -q -b main "$R"; mkdir -p "$R/.amux"
printf '[amux]\n\tlandPrecheckLight = true\n' > "$R/.amux/land.conf"
( cd "$R" && git add .amux/land.conf && git -c user.name=t -c user.email=t@t commit -qm conf && git update-ref refs/remotes/origin/main HEAD )
light() { ( cd "$1" && AMUX_LAND_PRECHECK_SLOTS=1 AMUX_LAND_GUARD_LEVEL_CMD="echo critical" AMUX_LAND_PRECHECK_MEM_WAIT_S=3 _land_precheck_admit me "$log" enqueue ); }
rm -f "$D"/slot-* "$D"/wait-*; ln -s "$holder@$(_land_pstart $holder)" "$D/slot-1" 2>/dev/null
: > "$log"; t0=$(date +%s); light "$R"
ok "it starts at once on a critical machine with every slot held" '[ $(( $(date +%s) - t0 )) -lt 3 ] && grep -q "verdict=land_precheck_light" "$log" && ! grep -q mem_wait "$log"'
rm -f "$D"/slot-* "$D"/wait-*; R2="$TMP/heavy"; git init -q -b main "$R2"; : > "$log"; light "$R2"
ok "a repository that declares nothing still waits (the control)" 'grep -q "verdict=land_precheck_mem_wait" "$log" && ! grep -q precheck_light "$log"'

echo "test-land-precheck-bounds: $pass passed, $fail failed"
[ "$fail" -eq 0 ]
