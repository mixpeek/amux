#!/usr/bin/env bash
# A land precheck that runs out of time waits behind the ones that have had no try,
# and a second timeout of the same commit is final (mixpeek-cicd, 2026-12-26: the
# same slow tickets came back ahead of the line and took 76% of the slots' time).
# Part 1 runs six real lands, three slow and three quick, over local repositories.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd); AM="$ROOT/amux"
# shellcheck source=/dev/null
source "$AM"
set +e
pass=0; fail=0
ok() { if eval "$2"; then echo "  PASS  $1"; pass=$((pass+1)); else echo "  FAIL  $1"; fail=$((fail+1)); fi; }
till() { local i; for i in $(seq 1 400); do eval "$1" && return 0; sleep 0.3; done; return 1; } # 2 min: this Mac runs at load 100
T="$(cd "$(mktemp -d)" && pwd -P)"; export T
trap 'rm -f "$T/gate"; kill $(jobs -p) 2>/dev/null; pkill -f "$T/" 2>/dev/null; rm -rf "$T"' EXIT
export HOME="$T/home"; mkdir -p "$HOME"
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@t GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@t
unset AMUX_LAND_PC_SLOT_RELEASE LAND_PRECHECK_SKIP AMUX_LAND_UNJUDGED AMUX_LAND_UNJUDGED_WAIT AMUX_LAND_UNJUDGED_MAX_S CC_HOME AMUX_HOME AMUX_SESSION
export AMUX_LAND_NOTIFY=0 AMUX_LAND_REMOTE_LEASE=off AMUX_LAND_PRECHECK_MEM_WAIT_S=0 AMUX_LAND_PRECHECK_POLL_S=1 AMUX_LAND_PC_KILL_GRACE_S=1
export AMUX_LAND_UNJUDGED_RECHECK_S=4 AMUX_LAND_UNJUDGED_RECHECK_MAX_S=4 AMUX_LAND_UNJUDGED_IDLE_S=900 AMUX_LAND_PRECHECK_SLOTS=3
D="$(_land_pc_slot_dir)"; log="$HOME/.amux/logs/land.log"; mkdir -p "$D" "${log%/*}"; : > "$log"
# A slow check never ends in time; a holder's batch check of the same commit is quick.
cat > "$T/chk.sh" <<'EOS'
#!/bin/sh
echo "$AMUX_WORKER $AMUX_LAND_PRECHECK_MODE" >> "$T/runs"
case "$AMUX_WORKER$AMUX_LAND_PRECHECK_MODE" in slow*enqueue) sleep 300 ;; esac
echo "land-precheck: passed"
EOS
chmod +x "$T/chk.sh"; export AMUX_LAND_PRECHECK="$T/chk.sh"; : > "$T/runs"
cd "$T" || exit 1
git init -q -b main seed; git -C seed commit -q --allow-empty -m base; git clone -q --bare seed origin.git
git -C origin.git remote remove origin   # or a land resolves its remote to the seed
for w in first slow1 slow2 slow3 quick1 quick2 quick3; do
  git clone -q "$T/origin.git" "$w"
  echo "$w" > "$w/file-$w"; git -C "$w" add "file-$w"; git -C "$w" commit -qm "change $w"
done
printf '#!/bin/sh\ntouch "%s/pushing"\nwhile [ -e "%s/gate" ]; do sleep 0.2; done\n' "$T" "$T" > first/.git/hooks/pre-push
chmod +x first/.git/hooks/pre-push
land() { ( cd "$T/$1" && AMUX_WORKER="$1" AMUX_LAND_PRECHECK_TIMEOUT_S="$2" AMUX_LAND_RECHECK_TIMEOUT_S="$2" bash "$AM" land > "$T/$1.out" 2>&1 ) & }
lines() { grep -c "$1" "$log"; }
tickets() { ls "$D" | grep -c "$1"; }
tries() { grep -c '^slow. enqueue' "$T/runs"; }

echo "1. three slow tickets and three quick ones"
touch "$T/gate"; land first 60
till '[ -e "$T/pushing" ]' || { echo "  FAIL  setup: first never reached its push"; cat "$T/first.out"; exit 1; }
for w in slow1 slow2 slow3; do land "$w" 6; done
till '[ "$(tries)" = 3 ]'
# Another live process takes each slot as the first tries end, so all six stand in line.
sleep 900 & hold=$!; me="$hold@$(_land_pstart "$hold")"
( for i in 1 2 3; do until ln -s "$me" "$D/slot-$i" 2>/dev/null; do sleep 0.05; done; done ) & wait $!
till '[ "$(tickets "^wait-9-")" = 3 ]'
for w in quick1 quick2 quick3; do land "$w" 60; done
ok "after one timeout the slow ones stand in line apart from first prechecks" 'till "[ \$(tickets ^wait-0) = 3 ]" && [ "$(tickets "^wait-9-")" = 3 ]'
status="$( cd "$T/slow1" && bash "$AM" land --status 2>&1 )"
ok "--status puts them last and says why" '[ "$(printf "%s\n" "$status" | grep "for a precheck slot" | tail -3 | grep -c "recheck after a timeout")" = 3 ]'
rm -f "$D/slot-1"
ok "each slow one is tried once more and is then final" 'till "[ \$(lines verdict=land_precheck_timeout_final) = 3 ]"'
order="$(grep ' enqueue' "$T/runs" | sed '1,4d; s/[0-9].*//' | tr '\n' ' ')"
ok "the quick ones, which came later, were judged first ($order)" '[ "$order" = "quick quick quick slow slow slow " ]'
ok "the slow ones ride at once, not after AMUX_LAND_UNJUDGED_MAX_S, and none is called a pass" \
  'till "[ \$(lines verdict=land_unjudged_rides) = 3 ]" && ! grep -q "slow.*result=pass" "$log"'
ok "the second timeout itself ends it, with no wait for another recheck" '! grep -q "slow.*verdict=land_unjudged_rechecked result=unjudged" "$log"'
sleep 10
ok "nothing is tried a third time" '[ "$(tries)" = 6 ]'
rm -f "$T/gate"
onmain() { local w; for w in "$@"; do git --git-dir="$T/origin.git" cat-file -e "main:file-$w" 2>/dev/null || return 1; done; }
ok "all of them land" 'till "onmain slow1 slow2 slow3 quick1 quick2 quick3"'
ok "still with no third try" '[ "$(tries)" = 6 ]'

echo "2. the count belongs to the commit, and a late one's wait has an end"
cd "$T/slow1" && git commit -q --allow-empty -m again; sha="$(git rev-parse HEAD)"
runs="$(_land_pc_runs)"; now=$(date +%s); n0=$(wc -l < "$T/runs")
echo "$now 3 1 x $sha" >> "$runs"; rm -f "$D"/slot-*; for i in 1 2 3; do ln -s "$me" "$D/slot-$i"; done
Q="$HOME/.amux/locks/land-$(printf '%s %s' "$T/origin.git" main | shasum | cut -c1-16).q"; mkdir -p "$Q"; echo lane > "$Q/100000000001-$hold"
priority=1; AMUX_LAND_UNJUDGED_MAX_S=2 _land_precheck origin main HEAD me "$log" enqueue > /dev/null 2>&1; rc=$?; unset priority
ok "no slot in time: queued unjudged, not refused, and not run, a --priority land too" \
  '[ "$rc" = 0 ] && [ -n "$AMUX_LAND_UNJUDGED" ] && [ "$(wc -l < "$T/runs")" = "$n0" ] && grep -q "verdict=land_precheck_late_gives_up" "$log" && [ "$(tickets "^wait-")" = 0 ]'
echo "$now 3 1 x $sha" >> "$runs"
_land_precheck origin main HEAD me "$log" enqueue > /dev/null 2>&1; rc=$?
ok "a new land of a commit with two timeouts does not try it either" '[ "$rc" = 0 ] && [ -z "$AMUX_LAND_UNJUDGED" ] && [ "$(wc -l < "$T/runs")" = "$n0" ]'
echo "$((now - 90000)) 3 1 x old" >> "$runs"
ok "timeouts of more than a day ago do not count" '[ "$(_land_pc_timeouts old)" = 0 ] && [ "$(_land_pc_timeouts "$sha")" = 2 ]'

echo "3. the livelock line"
mark="$HOME/.amux/locks/precheck-livelock"; : > "$runs"; : > "$log"; rm -f "$mark"
rec() { _land_pc_record "$1" "$log" "$2" "$3" "$4" "$5" 2> /dev/null; }
rec a s1 1800 0 1; rec b s2 1800 0 1; rec c s3 1700 0 1; rec d s4 1500 0 0
ok "timeouts that took under half of the slots' hour are quiet (5300 s of 10800)" '[ ! -s "$log" ]'
rec e s5 1800 0 1
ok "over half says so with the share" 'grep -q "WARN .*verdict=land_precheck_livelock share_pct=65 timeouts=4 timeout_s=7100 used_s=8600" "$log"'
rec f s6 1800 0 1
ok "once an hour" '[ "$(lines land_precheck_livelock)" = 1 ]'
ln -sfn "$(( $(date +%s) - 3601 ))" "$mark"; rec g s7 60 0 1
ok "and again in the next hour while it lasts" '[ "$(lines land_precheck_livelock)" = 2 ]'
: > "$runs"; : > "$log"; rm -f "$mark"; rec h s8 9000 0 1; rec h s9 9000 3500 1
ok "only what falls in the last hour counts" '[ ! -s "$log" ]'

echo "test-land-precheck-timeouts: $pass passed, $fail failed"
[ "$fail" -eq 0 ]
