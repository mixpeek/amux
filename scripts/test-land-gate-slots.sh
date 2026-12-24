#!/usr/bin/env bash
# test-land-gate-slots.sh [amux]: at most AMUX_LAND_GATE_SLOTS land gates run at
# once on a machine (Mac CPU RCAs 20261117-152949 and 20261123-103607). Runs the
# CLI's own land_gate_run against stand-in gates that record when they ran.
set -euo pipefail
AM="${1:-$(cd "$(dirname "$0")/.." && pwd)/amux}"
fail=0
ok() { echo "ok   $*"; }
bad() { echo "FAIL $*"; fail=1; }
H="$(mktemp -d "${TMPDIR:-/tmp}/lgs.XXXXXX")"; trap 'kill $(jobs -p) 2>/dev/null || true; rm -rf "$H"' EXIT   # no jobs left makes kill fail, and set -e made that the exit status
# The two functions, from the CLI as written.
# A file, not <(...): macOS's bash 3.2 cannot source a process substitution.
sed -n '/^land_gate_slot_take() {/,/^}/p;/^land_gate_run() {/,/^}/p' "$AM" > "$H/fns.sh"
source "$H/fns.sh"
type land_gate_run >/dev/null 2>&1 || { echo "FAIL land_gate_run not found in $AM"; exit 1; }
export AMUX_LAND_GATE_SLOT_POLL_S=1 AMUX_WORKER=lgs
export AMUX_LAND_GATE_CI_RUST=auto   # this host's global setting (Scope tab), or the runner pool's off, would decide the cells below
gate() { echo "start $1 $(date +%s)" >> "$H/runs"; sleep 3; echo "end $1 $(date +%s)" >> "$H/runs"; }
# A gate that stays until the other one has started too, 90 s at most. Whether
# two overlap was read off a 3 s sleep, and at load 80 the second took longer
# than that to start: the cell failed two unrelated lands on 2026-12-22.
meet() {
  local i=0
  echo "start $1 $(date +%s)" >> "$H/runs"
  while [ "$(grep -c '^start' "$H/runs")" -lt 2 ] && [ "$i" -lt 180 ]; do sleep 0.5; i=$((i + 1)); done
  sleep 2; echo "end $1 $(date +%s)" >> "$H/runs"
}
# A gate that stays until another one is waiting for it (its log says so), 120 s
# at most. At load 80 the second gate started 18 s late, found the slot free and
# never waited, which read as an overlap (2026-12-24).
until_waited() { # NAME LOG
  local i=0
  echo "start $1 $(date +%s)" >> "$H/runs"
  while ! grep -q 'verdict=land_gate_slot_wait' "$2" 2>/dev/null && [ "$i" -lt 240 ]; do sleep 0.5; i=$((i + 1)); done
  echo "end $1 $(date +%s)" >> "$H/runs"
}
export -f until_waited
export -f meet
export -f gate
# Until FILE holds TEXT, 60 s at most. A fixed sleep decided who came first, and a busy machine decides otherwise.
seen() { local i=0; while ! grep -q -- "$2" "$1" 2>/dev/null && [ "$i" -lt 300 ]; do sleep 0.2; i=$((i + 1)); done; }

# The cells mostly wait, so they run at once, each a process with a home of its own: one after another
# they took 97 s, the longest test of any land that touches the gate (2026-12-26). A cell that dies
# before its end fails the test, as does one that prints nothing.
CELLS="one_slot two_slots swap taken_back fifo priority late_ticket poll_cost killed_land lost_ticket light_line ci_line weights ci_wait"

one_slot() {
# 1. One slot: two gates run one after the other, and the second says it waited.
AMUX_LAND_GATE_SLOTS=1 land_gate_run bash -c 'gate a' 2> "$H/a.err" &
seen "$H/runs" 'start a'
AMUX_LAND_GATE_SLOTS=1 land_gate_run bash -c 'gate b' 2> "$H/b.err" &
wait
a_end=$(awk '$1=="end" && $2=="a"{print $3}' "$H/runs"); b_start=$(awk '$1=="start" && $2=="b"{print $3}' "$H/runs")
{ [ -n "$a_end" ] && [ -n "$b_start" ] && [ "$b_start" -ge "$a_end" ]; } && ok "one slot: the second gate starts after the first ends" || bad "overlap: $(cat "$H/runs")"
grep -q 'verdict=land_gate_slot_wait' "$H/b.err" && grep -q 'lgs (pid' "$H/b.err" && ok "the waiting gate says it waits and who holds the slot" || bad "no wait line: $(cat "$H/b.err")"
[ -z "$(ls "$H/.amux/locks/land-gate" 2>/dev/null)" ] && ok "both slots are released after the gates" || bad "slots left: $(ls "$H/.amux/locks/land-gate")"

}
two_slots() {
# 2. Two slots: two gates run together.
: > "$H/runs"
AMUX_LAND_GATE_SWAP_PCT=0 AMUX_LAND_GATE_SLOTS=2 land_gate_run bash -c 'meet c' 2>/dev/null &
AMUX_LAND_GATE_SWAP_PCT=0 AMUX_LAND_GATE_SLOTS=2 land_gate_run bash -c 'meet d' 2>/dev/null &
wait
c_end=$(awk '$1=="end" && $2=="c"{print $3}' "$H/runs"); d_start=$(awk '$1=="start" && $2=="d"{print $3}' "$H/runs")
[ "$d_start" -lt "$c_end" ] && ok "two slots: two gates run at once" || bad "two slots serialized: $(cat "$H/runs")"

}
swap() {
# 2a. Swap high (Mac cpu RCA 20261209-083459): two slots act as one, and the
# narrowing is said; below the line both run together again.
: > "$H/runs"
AMUX_LAND_GATE_SWAP_PCT=93 AMUX_LAND_GATE_MEM_FREE_PCT=20 AMUX_LAND_GATE_SLOTS=2 land_gate_run bash -c 'gate s1' 2> "$H/s1.err" &
seen "$H/runs" 'start s1'
AMUX_LAND_GATE_SWAP_PCT=93 AMUX_LAND_GATE_MEM_FREE_PCT=20 AMUX_LAND_GATE_SLOTS=2 land_gate_run bash -c 'gate s2' 2> "$H/s2.err" &
wait
s1_end=$(awk '$1=="end" && $2=="s1"{print $3}' "$H/runs"); s2_start=$(awk '$1=="start" && $2=="s2"{print $3}' "$H/runs")
{ [ -n "$s1_end" ] && [ -n "$s2_start" ] && [ "$s2_start" -ge "$s1_end" ]; } && ok "swap at 93%: two slots run one gate at a time" || bad "swap high still overlapped: $(cat "$H/runs")"
grep -q 'verdict=land_gate_slots_narrowed' "$H/s2.err" && ok "and the narrowing is said" || bad "no narrowing line: $(cat "$H/s2.err")"
: > "$H/runs"
AMUX_LAND_GATE_SWAP_PCT=93 AMUX_LAND_GATE_MEM_FREE_PCT=83 AMUX_LAND_GATE_SLOTS=2 land_gate_run bash -c 'meet s3' 2>/dev/null &
AMUX_LAND_GATE_SWAP_PCT=93 AMUX_LAND_GATE_MEM_FREE_PCT=83 AMUX_LAND_GATE_SLOTS=2 land_gate_run bash -c 'meet s4' 2>/dev/null &
wait
s3_end=$(awk '$1=="end" && $2=="s3"{print $3}' "$H/runs"); s4_start=$(awk '$1=="start" && $2=="s4"{print $3}' "$H/runs")
[ "$s4_start" -lt "$s3_end" ] && ok "swap at 93% with 83% of memory free: two slots run together" || bad "swap alone serialized: $(cat "$H/runs")"

}
taken_back() {
# 2b. A slot made by another gate whose owner line is not written yet (the
# race between its mkdir and its write) is waited out, not a crash of this
# gate (checks red 2026-11-23 on Linux, where `stat -f` is the file system's).
mkdir -p "$H/.amux/locks/land-gate/slot-1"
( sleep 2; rm -rf "$H/.amux/locks/land-gate/slot-1" ) &
rc=0; AMUX_LAND_GATE_SLOTS=1 timeout 20 bash -c 'source "$0"; land_gate_run true' "$H/fns.sh" 2> "$H/r.err" || rc=$?
wait
[ "$rc" = 0 ] && ok "a slot with no owner yet is waited out, and the gate runs" || bad "unwritten owner rc=$rc: $(cat "$H/r.err")"

# 3. A slot held by a dead process is taken back.
mkdir -p "$H/.amux/locks/land-gate/slot-1"; echo "999999 ghost 1" > "$H/.amux/locks/land-gate/slot-1/owner"
rc=0; AMUX_LAND_GATE_SLOTS=1 timeout 20 bash -c 'source "$0"; land_gate_run true' "$H/fns.sh" 2> "$H/g.err" || rc=$?
{ [ "$rc" = 0 ] && grep -q 'verdict=land_gate_slot_reclaimed' "$H/g.err"; } && ok "a dead holder's slot is reclaimed" || bad "dead slot rc=$rc: $(cat "$H/g.err")"
if ! grep -q 'verdict=land_gate_slot_wait' "$H/g.err"; then ok "and taken at once, with no false wait"; else bad "a reclaimed slot waited: $(cat "$H/g.err")"; fi

}
fifo() {
# 5. FIFO: a gate that has waited longer takes the freed slot ahead of a
# newer gate that polls more often (12-07: a gate waited 140 min while three
# newer gates took the slots it was waiting for).
: > "$H/runs"; rm -rf "$H/.amux/locks/land-gate"; mkdir -p "$H/.amux/locks/land-gate/slot-1"
sleep 600 & holder=$!
echo "$holder busy 1" > "$H/.amux/locks/land-gate/slot-1/owner"
AMUX_LAND_GATE_SLOTS=1 AMUX_LAND_GATE_SLOT_POLL_S=4 land_gate_run bash -c 'gate old' 2> "$H/old.err" &
seen "$H/old.err" 'verdict=land_gate_slot_wait'
ls "$H/.amux/locks/land-gate"/wait-* >/dev/null 2>&1 && ok "a waiting gate leaves a ticket" || bad "no wait ticket: $(ls "$H/.amux/locks/land-gate")"
AMUX_LAND_GATE_SLOTS=1 AMUX_LAND_GATE_SLOT_POLL_S=1 land_gate_run bash -c 'gate new' 2> "$H/new.err" &
# The slot is freed once both are in line, not after a fixed time: at load 120
# the newer one took longer to start than the older one's whole gate (12-22).
for _ in $(seq 1 120); do ! grep -q 'land_gate_slot_wait' "$H/new.err" 2>/dev/null || break; sleep 0.5; done
kill "$holder"; wait "$holder" 2>/dev/null || true; rm -rf "$H/.amux/locks/land-gate/slot-1"
wait
o=$(awk '$1=="start" && $2=="old"{print $3}' "$H/runs"); n=$(awk '$1=="start" && $2=="new"{print $3}' "$H/runs")
{ [ -n "$o" ] && [ -n "$n" ] && [ "$o" -le "$n" ] && grep -q 'place 2 of 2 in line' "$H/new.err"; } && ok "FIFO: the older waiter runs first and the newer one waits at place 2" || bad "not FIFO: $(cat "$H/runs") new: $(cat "$H/new.err")"
grep -q 'at place 1 of' "$H/old.err" && ok "the taken line names the place" || bad "no place on take: $(cat "$H/old.err")"
[ -z "$(ls "$H/.amux/locks/land-gate" 2>/dev/null)" ] && ok "tickets and slots are gone after both gates" || bad "left: $(ls "$H/.amux/locks/land-gate")"
# A ticket whose pid is gone (or reused, so its start time differs) is dropped.
mkdir -p "$H/.amux/locks/land-gate"; printf '%s\nnot its start\n' "$$" > "$H/.amux/locks/land-gate/wait-000000000001-$$"
rc=0; AMUX_LAND_GATE_SLOTS=1 timeout 20 bash -c 'source "$0"; land_gate_run true' "$H/fns.sh" 2> "$H/t.err" || rc=$?
{ [ "$rc" = 0 ] && ! grep -q 'verdict=land_gate_slot_wait' "$H/t.err" && [ ! -e "$H/.amux/locks/land-gate/wait-000000000001-$$" ]; } && ok "a stale ticket is dropped and blocks nobody" || bad "stale ticket rc=$rc: $(cat "$H/t.err")"

}
priority() {
# 5p. A WORKER'S PRIORITY ORDERS THE LINE (owner, 2026-12-25). Three gates join a held
# line as background, normal, high, and run as high, normal, background. The reader is the
# shipped one, over a scope of this test's own.
: > "$H/runs"; rm -rf "$H/.amux/locks"; mkdir -p "$H/.amux/locks/land-gate/slot-1" "$H/.amux/sessions"
printf 'AMUX_WORKER_PRIORITY="high"\n' > "$H/.amux/sessions/p-high.env"
printf 'AMUX_WORKER_PRIORITY="background"\n' > "$H/.amux/sessions/p-bg.env"
PRIO_PY="$(cd "$(dirname "$0")" && pwd)/worker_priority.py"
sleep 600 & holder=$!; echo "$holder busy 1" > "$H/.amux/locks/land-gate/slot-1/owner"
pgate() { # <worker> [VAR=value...]
  local n="$1"; shift
  env -u AMUX_HOME -u CC_HOME -u AMUX_WORKER AMUX_SESSION="$n" AMUX_LAND_GATE_PRIO_PY="$PRIO_PY" AMUX_LAND_GATE_SLOTS=1 "$@" \
    bash -c 'source "$1"; land_gate_run bash -c "gate $2"' _ "$H/fns.sh" "$n" 2> "$H/$n.err" &
  local i=0; while ! grep -q 'verdict=land_gate_slot_wait' "$H/$n.err" 2>/dev/null && [ "$i" -lt 60 ]; do sleep 0.5; i=$((i + 1)); done
}
pgate p-bg; bg=$!; pgate p-normal; nm=$!; pgate p-high; hi=$!
grep -q 'worker=p-high priority=high passed=' "$H/p-high.err" && grep -q 'place 1 of 3 in line' "$H/p-high.err" && ok "a high worker's gate says it goes ahead, and of whom" || bad "no reorder line: $(cat "$H/p-high.err")"
grep -q 'verdict=land_gate_priority_yields worker=p-bg priority=background bound_s=7200' "$H/p-bg.err" && ok "a background gate says who may pass it, and for how long" || bad "no yield line: $(cat "$H/p-bg.err")"
kill "$holder"; wait "$holder" 2>/dev/null || true
wait "$bg" "$nm" "$hi" 2>/dev/null || true
[ "$(awk '$1=="start"{printf "%s ", $2}' "$H/runs")" = "p-high p-normal p-bg " ] && ok "they run high, normal, background" || bad "priority order: $(cat "$H/runs")"
# The bound: a normal gate six hours older than a high one keeps its place.
rm -rf "$H/.amux/locks"; mkdir -p "$H/.amux/locks/land-gate/slot-1"
sleep 600 & holder=$!; echo "$holder busy 1" > "$H/.amux/locks/land-gate/slot-1/owner"
sleep 600 & old=$!
printf '%s\n%s\n' "$old" "$(ps -o lstart= -p "$old")" > "$H/.amux/locks/land-gate/wait-$(printf '%012d' $(( $(date +%s) - 21700 )))-$old"
pgate p-high; hi=$!
grep -q 'place 2 of 2 in line' "$H/p-high.err" && ! grep -q 'verdict=land_gate_priority_ahead' "$H/p-high.err" && ok "past the bound a high gate does not pass an old one" || bad "it starved the old gate: $(cat "$H/p-high.err")"
kill "$holder" "$old" "$hi" 2>/dev/null || true; wait "$holder" "$old" "$hi" 2>/dev/null || true
pkill -P "$hi" 2>/dev/null || true; rm -rf "$H/.amux/locks"

}
late_ticket() {
# 5a. A ticket that appears while a poll reads the line is kept: the poll asked
# ps about the tickets it had seen, and dropped the newcomer's as gone (12-22).
rm -rf "$H/.amux/locks"; mkdir -p "$H/.amux/locks/land-gate/slot-1" "$H/late"
sleep 600 & holder=$!; echo "$holder busy 1" > "$H/.amux/locks/land-gate/slot-1/owner"
sleep 600 & late=$!
cat > "$H/late/ps" <<LATE
#!/bin/sh
case "\$*" in *pid=,*) [ -e "$H/late/done" ] || { : > "$H/late/done"; printf '%s\n%s\n' $late "\$($(command -v ps) -o lstart= -p $late)" > "$H/.amux/locks/land-gate/wait-000000000001-$late"; } ;; esac
exec $(command -v ps) "\$@"
LATE
chmod +x "$H/late/ps"
PATH="$H/late:$PATH" AMUX_LAND_GATE_SLOTS=1 AMUX_LAND_GATE_SLOT_POLL_S=1 land_gate_run true 2> "$H/late.err" & w=$!
i=0; while ! grep -q 'verdict=land_gate_slot_wait' "$H/late.err" 2>/dev/null && [ "$i" -lt 40 ]; do sleep 0.5; i=$((i + 1)); done
{ [ -e "$H/late/done" ] && [ -f "$H/.amux/locks/land-gate/wait-000000000001-$late" ]; } && ok "a ticket written during a poll keeps its place" || bad "the newcomer's ticket was dropped: $(ls "$H/.amux/locks/land-gate")"
kill "$holder" "$late" 2>/dev/null; wait "$holder" "$late" "$w" 2>/dev/null || true

}
poll_cost() {
# 5b. A waiter's poll costs the same however long the line is (MSG-160038,
# 12-21): it ran ps, head and sed once per ticket, so the line's cost grew with
# the square of its length.
shims() { # DIR LOG NAME...: each NAME logs its call, then runs the real one
  local d=$1 log=$2 n real; shift 2; mkdir -p "$d"
  for n in "$@"; do
    real="$(command -v "$n")" || continue
    printf '#!/bin/sh\necho %s >> "%s"\nexec "%s" "$@"\n' "$n" "$log" "$real" > "$d/$n"; chmod +x "$d/$n"
  done
}
rm -rf "$H/.amux/locks"; mkdir -p "$H/.amux/locks/land-gate/slot-1"; line=""
sleep 600 & holder=$!; echo "$holder busy 1" > "$H/.amux/locks/land-gate/slot-1/owner"
for i in 1 2 3 4 5 6 7 8; do
  sleep 600 & p=$!; line="$line $p"
  printf '%s\n%s\n' "$p" "$(ps -o lstart= -p "$p")" > "$H/.amux/locks/land-gate/wait-00000000000$i-$p"
done
shims "$H/shim" "$H/calls" ps head sed awk seq sleep; : > "$H/calls"
PATH="$H/shim:$PATH" AMUX_LAND_GATE_SLOTS=1 AMUX_LAND_GATE_SLOT_POLL_S=1 land_gate_run true 2> "$H/long.err" & w=$!
i=0; while ! grep -q 'place 9 of 9' "$H/long.err" 2>/dev/null && [ "$i" -lt 120 ]; do sleep 0.5; i=$((i + 1)); done
grep -q 'place 9 of 9' "$H/long.err" && ok "eight live tickets put the ninth gate at place 9" || bad "place: $(cat "$H/long.err")"
# Counted over polls, not seconds: at load 90 one poll took most of the 6 s this
# slept, so the check failed with the count well inside its limit (12-22).
: > "$H/calls"; i=0
while [ "$(grep -c sleep "$H/calls")" -lt 4 ] && [ "$i" -lt 240 ]; do sleep 0.5; i=$((i + 1)); done
polls="$(grep -c sleep "$H/calls")"; others="$(grep -vc sleep "$H/calls" || true)"   # none is a pass, and grep calls it a failure
{ [ "$polls" -ge 2 ] && [ "$others" -le $((polls * 3 + 3)) ]; } && ok "a poll behind eight others starts at most 3 processes ($others in $polls polls)" || bad "$others processes in $polls polls: $(sort "$H/calls" | uniq -c | tr '\n' ' ')"
# Too far back to take a slot, it starts nothing but its sleep, five polls in six
# (12-22: 25 waiters kept 9 ps running at any moment on a Mac at load 125).
: > "$H/calls"; i=0; while [ "$(grep -c sleep "$H/calls" || true)" -lt 8 ] && [ "$i" -lt 240 ]; do sleep 0.5; i=$((i + 1)); done
polls="$(grep -c sleep "$H/calls")"; others="$(grep -vc sleep "$H/calls" || true)"
{ [ "$polls" -ge 8 ] && [ "$others" -le "$polls" ]; } && ok "a waiter past the last slot mostly only sleeps ($others other processes in $polls polls)" || bad "$others other processes in $polls polls: $(sort "$H/calls" | uniq -c | tr '\n' ' ')"
[ "$(ls "$H/.amux/locks/land-gate" | grep -c '^wait-')" = 9 ] && ok "and no live ticket is dropped" || bad "tickets: $(ls "$H/.amux/locks/land-gate")"
kill $holder $line 2>/dev/null; wait $holder $line 2>/dev/null || true
wait "$w" && ok "it runs once the line ahead is gone" || bad "it never ran: $(cat "$H/long.err")"

}
killed_land() {
# 5b2. A land that is killed takes its waiter with it (12-24: the subshell that
# polls outlived it, and one was still polling after 32 h).
rm -rf "$H/.amux/locks"; mkdir -p "$H/.amux/locks/land-gate/slot-1"; L="$H/.amux/locks/land-gate"
sleep 600 & holder=$!; echo "$holder busy 1" > "$L/slot-1/owner"
AMUX_LAND_GATE_SLOTS=1 AMUX_LAND_GATE_SLOT_POLL_S=1 bash -c 'source "$1"; land_gate_run true' _ "$H/fns.sh" 2> "$H/orph.err" & w=$!
i=0; while ! grep -q 'verdict=land_gate_slot_wait' "$H/orph.err" 2>/dev/null && [ "$i" -lt 240 ]; do sleep 0.5; i=$((i + 1)); done
kids="$(pgrep -P "$w" | tr '\n' ' ' || true)"
kill -9 "$w" 2>/dev/null || true; wait "$w" 2>/dev/null || true
left() { local k; for k in $kids; do kill -0 "$k" 2>/dev/null && return 0; done; return 1; }
i=0; while left && [ "$i" -lt 60 ]; do sleep 0.5; i=$((i + 1)); done
{ [ -n "$kids" ] && ! left && grep -q 'verdict=land_gate_waiter_orphaned' "$H/orph.err"; } && ok "a killed land leaves no waiter behind" || bad "waiter of a killed land: kids=[$kids] $(cat "$H/orph.err")"
for k in $kids; do kill "$k" 2>/dev/null || true; done
[ -z "$(ls "$L" | grep '^wait-' || true)" ] && ok "and no ticket" || bad "its ticket stayed: $(ls "$L")"
kill "$holder" 2>/dev/null; wait "$holder" 2>/dev/null || true
}
lost_ticket() {
# 5c. A waiter whose ticket is gone puts it back at its place, and a pid that ps
# leaves out while it is alive keeps its ticket (desktop, 12-22: a land waited
# 4 h with no ticket while later lands took the slots).
: > "$H/runs"; rm -rf "$H/.amux/locks"; mkdir -p "$H/.amux/locks/land-gate/slot-1"; L="$H/.amux/locks/land-gate"
sleep 600 & holder=$!
echo "$holder busy 1" > "$L/slot-1/owner"
AMUX_LAND_GATE_SLOTS=1 land_gate_run bash -c 'gate k1' 2> "$H/k1.err" & k1=$!
for _ in $(seq 1 120); do t1="$(ls "$L" | grep '^wait-' | head -1 || true)"; [ -z "$t1" ] || break; sleep 0.5; done
rm -f -- "$L/${t1:?no ticket for k1}"
for _ in $(seq 1 120); do [ ! -f "$L/$t1" ] || break; sleep 0.5; done
{ [ -s "$L/$t1" ] && grep -q 'verdict=land_gate_ticket_restored' "$H/k1.err"; } && ok "a lost ticket is put back under its own name, and said" || bad "ticket not restored: $(ls "$L"; cat "$H/k1.err")"
k1pid="$(head -1 "$L/$t1")"
( ps() { command ps "$@" | grep -v "^ *$k1pid " || true; }
  AMUX_LAND_GATE_SLOTS=1 land_gate_run bash -c 'gate k2' 2> "$H/k2.err" ) & k2=$!
for _ in $(seq 1 120); do ! grep -q 'land_gate_slot_wait' "$H/k2.err" 2>/dev/null || break; sleep 0.5; done
sleep 3
! grep -q 'verdict=land_gate_ticket_dropped' "$H/k2.err" && grep -q 'at place 2 of 2' "$H/k2.err" && ok "a live waiter that ps leaves out keeps its place" || bad "live waiter dropped: $(cat "$H/k2.err")"
kill "$holder"; wait "$holder" 2>/dev/null || true
wait "$k1" "$k2"
[ "$(awk '$1=="start"{print $2}' "$H/runs" | paste -sd' ' -)" = "k1 k2" ] && ok "and the longer waiter still goes first" || bad "order: $(cat "$H/runs")"
}
light_line() {
# 4. The gate's exit status comes through, and 0 slots means no limit.
rc=0; AMUX_LAND_GATE_SLOTS=1 land_gate_run bash -c 'exit 7' 2>/dev/null || rc=$?
[ "$rc" = 7 ] && ok "the gate's exit status comes through" || bad "exit status lost"
AMUX_LAND_GATE_SLOTS=0 land_gate_run true 2> "$H/z.err"
if ! grep -q 'slot' "$H/z.err"; then ok "0 slots: no limit, no slot"; else bad "0 slots took one: $(cat "$H/z.err")"; fi

# 6. A gate that compiles nothing does not wait behind one that does (12-19),
# two light gates still run one at a time, and AMUX_LAND_GATE_LIGHT_SLOTS=0
# puts them back in the one line.
: > "$H/runs"; rm -rf "$H/.amux/locks"; mkdir -p "$H/.amux/locks/land-gate/slot-1"
sleep 600 & holder=$!
echo "$holder busy 1" > "$H/.amux/locks/land-gate/slot-1/owner"
export AMUX_LAND_GATE_SLOTS=1
AMUX_LAND_GATE_WEIGHT=light land_gate_run bash -c 'until_waited l1 "$H/l2.err"' 2> "$H/l1.err" & l1=$!
seen "$H/runs" 'start l1'
AMUX_LAND_GATE_WEIGHT=light land_gate_run bash -c 'gate l2' 2> "$H/l2.err" & l2=$!
AMUX_LAND_GATE_WEIGHT=build land_gate_run bash -c 'gate h1' 2> "$H/h1.err" & h1=$!
AMUX_LAND_GATE_WEIGHT=light AMUX_LAND_GATE_LIGHT_SLOTS=0 land_gate_run bash -c 'gate h2' 2> "$H/h2.err" & h2=$!
wait "$l1" "$l2"
l1_end=$(awk '$1=="end" && $2=="l1"{print $3}' "$H/runs"); l2_start=$(awk '$1=="start" && $2=="l2"{print $3}' "$H/runs")
{ [ -n "$l1_end" ] && kill -0 "$holder" && grep -q 'verdict=land_gate_light' "$H/l1.err"; } && ok "a light gate runs while a build holds the only slot" || bad "light gate waited: $(cat "$H/runs" "$H/l1.err")"
{ [ -n "$l2_start" ] && [ "$l2_start" -ge "$l1_end" ] && grep -q '0 of 1 light land gate slots' "$H/l2.err"; } && ok "two light gates run one at a time" || bad "light overlap: $(cat "$H/runs" "$H/l2.err")"
! grep -qE 'start h[12]' "$H/runs" && ok "a build, and a light gate with no light slots, still wait" || bad "ran past the held slot: $(cat "$H/runs")"
kill "$holder"; wait "$holder" 2>/dev/null || true
wait "$h1" "$h2"
grep -q 'end h1' "$H/runs" && grep -q 'end h2' "$H/runs" && ok "and run once it is free" || bad "never ran: $(cat "$H/runs")"
unset AMUX_LAND_GATE_SLOTS

}
ci_line() {
# 6b. A ci gate compiles nothing here: it does not wait behind the compile
# slots, and AMUX_LAND_GATE_CI_SLOTS bounds its own line.
: > "$H/runs"; rm -rf "$H/.amux/locks"; mkdir -p "$H/.amux/locks/land-gate/slot-1"
sleep 600 & holder=$!
echo "$holder busy 1" > "$H/.amux/locks/land-gate/slot-1/owner"
export AMUX_LAND_GATE_SLOTS=1
AMUX_LAND_GATE_WEIGHT=ci AMUX_LAND_GATE_CI_SLOTS=1 land_gate_run bash -c 'until_waited c1 "$H/c2.err"' 2> "$H/c1.err" & c1=$!
seen "$H/runs" 'start c1'
AMUX_LAND_GATE_WEIGHT=ci AMUX_LAND_GATE_CI_SLOTS=1 land_gate_run bash -c 'gate c2' 2> "$H/c2.err" & c2=$!
wait "$c1" "$c2"
c1_end=$(awk '$1=="end" && $2=="c1"{print $3}' "$H/runs"); c2_start=$(awk '$1=="start" && $2=="c2"{print $3}' "$H/runs")
{ [ -n "$c1_end" ] && kill -0 "$holder" && grep -q 'verdict=land_gate_ci_line' "$H/c1.err"; } && ok "a ci gate runs while a build holds the only compile slot" || bad "ci gate waited: $(cat "$H/runs" "$H/c1.err")"
{ [ -n "$c2_start" ] && [ "$c2_start" -ge "$c1_end" ] && grep -q '0 of 1 ci land gate slots' "$H/c2.err"; } && ok "AMUX_LAND_GATE_CI_SLOTS bounds the ci line" || bad "ci overlap: $(cat "$H/runs" "$H/c2.err")"
kill "$holder"; wait "$holder" 2>/dev/null || true
unset AMUX_LAND_GATE_SLOTS

}
weights() {
# 7. What counts as light, judged by the gate's own rules.
WT="$(cd "$(dirname "$AM")" && pwd)"
w() { (cd "$WT" && AMUX_LAND_GATE_PRESSURE="${PRESSURE:-ok}" AMUX_LAND_GATE_PREBUILT_SERVER="${SRV:-/bin/sh}" python3 scripts/land_gate_weight.py --files "$@" 2>/dev/null); }
for f in e2e/no-test-names-this.spec.ts docs/no-such-note.md scripts/no-such-script.sh .github/workflows/checks.yml; do
  [ "$(w "$f")" = light ] && ok "light: $f" || bad "$f reads $(w "$f")"
done
# amux and scripts/land_gate.py are read by Rust tests, and frustrations.md is compiled
# into the server, so their gate builds.
for f in amux scripts/land_gate.py frustrations.md crates/amux-server/src/api/board.rs crates/amux-dashboard/static/app.js crates/amux-server/migrations/1.sql Cargo.lock .cargo/config.toml rust-toolchain.toml; do
  [ "$(w e2e/no-test-names-this.spec.ts "$f")" = build ] && ok "build: a test beside $f" || bad "$f reads $(w e2e/no-test-names-this.spec.ts "$f")"
done
[ "$(w)" = build ] && ok "build: no files to judge" || bad "no files read light"
[ "$(SRV=/nonexistent w docs/x.md)" = build ] && ok "build: no built server to borrow" || bad "light with no server"
# 7b. The CI line (docs/design/set-and-forget-landing.md): at critical load a
# gate that would compile compiles nothing here, and a light one stays light.
[ "$(PRESSURE=critical w crates/amux-server/src/api/board.rs)" = ci ] && ok "ci: a crate change on a critical host" || bad "critical crate reads $(PRESSURE=critical w crates/amux-server/src/api/board.rs)"
[ "$(PRESSURE=critical w e2e/no-test-names-this.spec.ts)" = light ] && ok "ci: a light change stays light on a critical host" || bad "critical light reads $(PRESSURE=critical w e2e/no-test-names-this.spec.ts)"
[ "$(PRESSURE=strained w crates/amux-server/src/api/board.rs)" = build ] && ok "ci: strained is not critical" || bad "strained reads $(PRESSURE=strained w crates/amux-server/src/api/board.rs)"
[ "$(PRESSURE=critical AMUX_LAND_GATE_CI_RUST=off w crates/amux-server/src/api/board.rs)" = build ] && ok "ci: AMUX_LAND_GATE_CI_RUST=off keeps it a build" || bad "ci off reads ci"
[ "$(PRESSURE=ok AMUX_LAND_GATE_CI_RUST=always w crates/amux-server/src/api/board.rs)" = ci ] && ok "ci: always sends a crate change to CI on a calm host" || bad "always on a calm host does not read ci"
[ "$(PRESSURE=ok AMUX_LAND_GATE_CI_RUST=always w e2e/no-test-names-this.spec.ts)" = light ] && ok "ci: always leaves a light change light" || bad "always moved a light change"
[ "$(PRESSURE=ok AMUX_LAND_GATE_CI_RUST=always w crates/amux-server/src/api/auth.rs)" = build ] && ok "ci: always leaves an owner-tier change here, since the pool refuses it" || bad "an owner-tier change did not read build under always"
# 7c. A missing Revert: trailer is refused before the line, by the gate's own rule.
V="$H/revert"; git init -q -b main "$V"
v() { git -C "$V" -c user.name=t -c user.email=t@t -c core.hooksPath=/dev/null "$@"; }
mkdir -p "$V/scripts/git-hooks"; printf '[deep]\nscripts/git-hooks/**\n' > "$V/scripts/review-tiers.txt"
v add -A; v commit -qm base; v update-ref refs/remotes/origin/main HEAD
vw() { (cd "$V" && AMUX_LAND_GATE_PRESSURE=ok AMUX_LAND_GATE_PREBUILT_SERVER=/bin/sh python3 "$WT/scripts/land_gate_weight.py" 2>"$H/vw.err"); }
echo x > "$V/scripts/git-hooks/h"; v add -A; v commit -qm "deep, no trailer"
{ [ "$(vw)" = refused ] && grep -q 'verdict=land_gate_refused_early' "$H/vw.err"; } && ok "refused early: a deep change with no Revert:" || bad "no trailer reads $(vw): $(cat "$H/vw.err")"
v commit -q --amend -m "deep, with it" -m "Revert: git revert"
[ "$(vw)" = refused ] && bad "a change with its Revert: is refused early" || ok "a change with its Revert: gets in line"
# Outside a git checkout too: the push hook runs this test in a `git archive` copy.
mkdir -p "$H/arch/scripts" "$H/arch/crates/amux-server"
cp "$WT/scripts/land_gate.py" "$WT/scripts/land_gate_weight.py" "$H/arch/scripts/"; cp "$WT/crates/amux-server/Cargo.toml" "$H/arch/crates/amux-server/"
a() { (cd "$H/arch" && GIT_CEILING_DIRECTORIES="$H" AMUX_LAND_GATE_PRESSURE=ok AMUX_LAND_GATE_PREBUILT_SERVER=/bin/sh python3 scripts/land_gate_weight.py --files "$@" 2>/dev/null); }
[ "$(a e2e/no-test-names-this.spec.ts)" = light ] && ok "outside git: a test reads light" || bad "outside git: $(a e2e/no-test-names-this.spec.ts)"
[ "$(a crates/amux-server/src/api/board.rs)" = build ] && ok "outside git: a crate change reads build" || bad "outside git crate: $(a crates/amux-server/src/api/board.rs)"
rm -f "$H/arch/crates/amux-server/Cargo.toml"
[ "$(a crates/amux-dashboard/static/app.js)" = build ] && ok "no crate list: any crates/ file reads build" || bad "no crate list: $(a crates/amux-dashboard/static/app.js)"

}
ci_wait() {
# CI WAIT. A light gate waiting on CI (a ci-wait-* marker in its slot) runs nothing here, so
# the light line opens another slot beside it; without the marker the line still waits
# (2026-12-24: one CI-waiting gate held the only light slot 50+ min with 9 lands behind it).
LD="$H/.amux/locks/land-gate-light"; mkdir -p "$LD/slot-1"; sleep 120 & hold=$!
printf '%s lgs-hold %s\n' "$hold" "$(date +%s)" > "$LD/slot-1/owner"
: > "$H/runs"
AMUX_LAND_GATE_WEIGHT=light AMUX_LAND_GATE_SLOTS=2 timeout 8 bash -c 'source "$1"; land_gate_run bash -c "gate cw1"' _ "$H/fns.sh" 2> "$H/cw1.err" || true
grep -q '^start cw1' "$H/runs" && bad "a light gate ran while the slot's holder was busy: $(cat "$H/runs")" || ok "a busy light slot still holds the line"
: > "$LD/slot-1/ci-wait-land-ci_x"
AMUX_LAND_GATE_WEIGHT=light AMUX_LAND_GATE_SLOTS=2 timeout 30 bash -c 'source "$1"; land_gate_run bash -c "gate cw2"' _ "$H/fns.sh" 2> "$H/cw2.err" || true
grep -q '^end cw2' "$H/runs" && grep -q 'in slot-2 of 1' "$H/cw2.err" && ok "a holder waiting on CI leaves the line open: the next light gate ran in slot-2" || bad "CI-waiting holder still blocked: $(cat "$H/runs" "$H/cw2.err")"
# Captured first: grep -q leaves at the match, and under pipefail a long environment then
# fails `env` with SIGPIPE, so the right answer read as a failure on the runner (2026-12-25).
gate_env="$(AMUX_LAND_GATE_WEIGHT=light AMUX_LAND_GATE_SLOTS=2 bash -c 'source "$1"; land_gate_run bash -c "env" ' _ "$H/fns.sh" 2>/dev/null)" || true
grep -q "^AMUX_LAND_GATE_SLOT=$LD/slot-" <<< "$gate_env" && ok "the gate is told its slot (AMUX_LAND_GATE_SLOT)" || bad "AMUX_LAND_GATE_SLOT not exported"
# The ci line honours the marker too: a gate waiting on the runner pool (12-24: two held ci slots 3 h).
CD="$H/.amux/locks/land-gate-ci"; mkdir -p "$CD/slot-1"; printf '%s lgs-hold %s\n' "$hold" "$(date +%s)" > "$CD/slot-1/owner"; : > "$CD/slot-1/ci-wait-pool-x"
: > "$H/runs"
AMUX_LAND_GATE_WEIGHT=ci AMUX_LAND_GATE_CI_SLOTS=1 AMUX_LAND_GATE_PRESSURE=critical timeout 30 bash -c 'source "$1"; land_gate_run bash -c "gate cw4"' _ "$H/fns.sh" 2> "$H/cw4.err" || true
grep -q '^end cw4' "$H/runs" && ok "a ci gate waiting on the pool leaves the ci line open" || bad "pool-waiting ci holder still blocks the ci line: $(cat "$H/runs" "$H/cw4.err")"
rm -rf "${CD:?}"
# Past the cap: slot-1 and slot-2 wait on CI, the cap is 1, so the line has 1 + 1 slots and both
# are taken. The next gate must wait, not see a free slot it can't create (land review F1, 12-24).
mkdir -p "$LD/slot-2"; printf '%s lgs-hold %s\n' "$hold" "$(date +%s)" > "$LD/slot-2/owner"; : > "$LD/slot-2/ci-wait-land-ci_y"
: > "$H/runs"
AMUX_LAND_GATE_CI_WAIT_EXTRA_MAX=1 AMUX_LAND_GATE_WEIGHT=light AMUX_LAND_GATE_SLOTS=1 timeout 8 bash -c 'source "$1"; land_gate_run bash -c "gate cw3"' _ "$H/fns.sh" 2> "$H/cw3.err" || true
grep -q '^start cw3' "$H/runs" && bad "past the cap a gate ran in a slot the line doesn't have: $(cat "$H/runs" "$H/cw3.err")" || ok "past the CI-wait cap the line waits"
grep -q '0 of 1 light land gate slots on this machine are free' "$H/cw3.err" && ok "and counts no slot free" || bad "past the cap it counts a slot it can't create as free: $(cat "$H/cw3.err")"
kill "$hold" 2>/dev/null || true; wait "$hold" 2>/dev/null || true; rm -rf "${LD:?}"
}

for c in $CELLS; do
  mkdir -p "$H/$c"; cp "$H/fns.sh" "$H/$c/fns.sh"
  ( trap 'kill $(jobs -p) 2>/dev/null || true' EXIT
    export H="$H/$c"; export HOME="$H"; "$c"; exit "$fail" ) > "$H/$c.out" 2>&1 &
  echo "$!" > "$H/$c.pid"
done
for c in $CELLS; do
  rc=0; wait "$(cat "$H/$c.pid")" || rc=$?
  cat "$H/$c.out"
  { [ "$rc" = 0 ] && grep -q '^ok ' "$H/$c.out"; } || bad "cell $c ended with $rc"
done
[ "$fail" = 0 ] && echo "PASS: land gate slots" || echo "FAIL: land gate slots"
exit $fail
