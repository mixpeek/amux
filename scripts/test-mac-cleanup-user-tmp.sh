#!/usr/bin/env bash
# test-mac-cleanup-user-tmp.sh: the cleanup tick's reap_user_tmp removes tmp.*
# dirs in the per-user temp dir idle past the floor and not used as any
# process's cwd, and keeps fresh ones and in-use ones (2026-10-03: 1,674
# leaked repo extracts, 49 GB, in /var/folders/.../T).
set -uo pipefail
. "$(dirname "$0")/mac-cleanup-test-env.sh"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
T="$(mktemp -d "${TMPDIR:-/tmp}/ut.XXXXXX")"; R="$T/root"; mkdir -p "$R"
mkdir -p "$R/tmp.oldidle1" "$R/tmp.fresh0001" "$R/tmp.oldinuse1" "$R/other.keepme"
echo x > "$R/tmp.oldidle1/f"
touch -t 202609300000 "$R/tmp.oldidle1" "$R/tmp.oldinuse1" "$R/other.keepme"
(cd "$R/tmp.oldinuse1" && exec sleep 30) & holder=$!
sleep 1
F="$(mktemp "${TMPDIR:-/tmp}/utf.XXXXXX")"
sed -n '/^reap_user_tmp() {/,/^}/p' "$ROOT/scripts/mac-cleanup-tick.sh" > "$F"
fail=0
[ -s "$F" ] || { echo "FAIL reap_user_tmp is not in the tick"; exit 1; }
out="$(USER_TMP_ROOT="$R" USER_TMP_IDLE_MIN=1440 bash -c ". '$F'; reap_user_tmp 0")"
[ ! -e "$R/tmp.oldidle1" ] && echo "ok   an idle day-old tmp dir is removed" || { echo "FAIL old idle dir kept"; fail=1; }
[ -d "$R/tmp.fresh0001" ] && echo "ok   a fresh tmp dir is kept" || { echo "FAIL fresh dir removed"; fail=1; }
[ -d "$R/tmp.oldinuse1" ] && echo "ok   an old tmp dir in use as a cwd is kept" || { echo "FAIL in-use dir removed"; fail=1; }
[ -d "$R/other.keepme" ] && echo "ok   a non-tmp.* dir is never touched" || { echo "FAIL other dir removed"; fail=1; }
printf '%s' "$out" | grep -q 'removed 1 tmp.\* dir' && echo "ok   the tick logs the count" || { echo "FAIL log: $out"; fail=1; }
grep -q 'AMUX_CLEANUP_USER_TMP=0' "$ROOT/scripts/test-mac-cleanup-tick.sh" && echo "ok   the full-tick test never reaps the live temp dir" || { echo "FAIL test-mac-cleanup-tick.sh does not disable the reaper"; fail=1; }
# DESKT-95: lsof that cannot run must remove NOTHING. An empty in-use list used
# to read as "nothing is in use" and the in-use dir above was deleted.
mkdir -p "$R/tmp.oldidle2"; touch -t 202609300000 "$R/tmp.oldidle2"
out="$(USER_TMP_ROOT="$R" USER_TMP_IDLE_MIN=1440 AMUX_CLEANUP_LSOF_BIN=/nonexistent/lsof bash -c ". '$F'; reap_user_tmp 0")"
[ -d "$R/tmp.oldidle2" ] && [ -d "$R/tmp.oldinuse1" ] && echo "ok   with no lsof nothing is removed" || { echo "FAIL removed with no lsof"; fail=1; }
printf '%s' "$out" | grep -q 'UNMEASURED.*verdict=user_tmp_cwd_unmeasured' && echo "ok   and it says the in-use check did not run" || { echo "FAIL no unmeasured line: $out"; fail=1; }
# Disk RCA 20261029-103955: Rust test helpers leaked tempfile .tmpXXXXXX dirs
# (29 GB). An old one whose holder is gone goes; one whose holder-lock pid is
# alive stays, and so does a fresh one.
mkdir -p "$R/.tmpDeadA1" "$R/.tmpLiveB2" "$R/.tmpFresh3"
echo db > "$R/.tmpDeadA1/t.db"; printf '{"pid":999999,"port":8823}' > "$R/.tmpDeadA1/t.db.holder-lock"
printf '{"pid":%s,"port":8823}' "$$" > "$R/.tmpLiveB2/t.db.holder-lock"
touch -t 202609300000 "$R/.tmpDeadA1" "$R/.tmpLiveB2"
out="$(USER_TMP_ROOT="$R" USER_TMP_IDLE_MIN=1440 bash -c ". '$F'; reap_user_tmp 0")"
[ ! -e "$R/.tmpDeadA1" ] && echo "ok   an old .tmp test dir whose holder is gone is removed" || { echo "FAIL dead .tmp dir kept: $out"; fail=1; }
[ -d "$R/.tmpLiveB2" ] && echo "ok   one whose holder-lock pid is alive is kept" || { echo "FAIL live .tmp dir removed"; fail=1; }
[ -d "$R/.tmpFresh3" ] && echo "ok   a fresh .tmp dir is kept" || { echo "FAIL fresh .tmp dir removed"; fail=1; }
printf '%s' "$out" | grep -q 'and 1 .tmp\* test dir(s).*kept 1 whose holder-lock pid is alive.*verdict=user_tmp_reaped' && echo "ok   the tick logs both counts" || { echo "FAIL log: $out"; fail=1; }
# The per-tick cap: with a cap of 1 and two old dead dirs, one goes now.
mkdir -p "$R/.tmpCapC1" "$R/.tmpCapC2"; touch -t 202609300000 "$R/.tmpCapC1" "$R/.tmpCapC2"
out="$(USER_TMP_ROOT="$R" USER_TMP_IDLE_MIN=1440 USER_TMP_MAX=1 bash -c ". '$F'; reap_user_tmp 0")"
left=$(ls -d "$R"/.tmpCapC* 2>/dev/null | wc -l | tr -d ' ')
[ "$left" = 1 ] && printf '%s' "$out" | grep -q 'capped at 1 this tick' && echo "ok   the cap leaves the rest for the next tick" || { echo "FAIL cap: left=$left $out"; fail=1; }
# Mac self RCA 20261208-014626: the arm had no time bound and took 76-91s on
# loaded ticks, so the worktrees arm after it was skipped. Past its budget the
# rest wait for the next tick and the log says how many. A du stub that takes
# 2s per dir stands in for sizing big test stores under load.
STUB="$T/stub"; mkdir -p "$STUB"
printf '#!/bin/sh\nsleep 2\nexec /usr/bin/du "$@"\n' > "$STUB/du"; chmod +x "$STUB/du"
# And a stand-in lsof: at 2.5 load per core the real one spent all 3 s before the
# first dir, so the cell measured this Mac (2026-12-23).
printf '#!/bin/sh\necho n/nowhere\n' > "$STUB/lsof"; chmod +x "$STUB/lsof"
for i in 1 2 3 4 5; do mkdir -p "$R/.tmpBud$i"; done; touch -t 202609300000 "$R"/.tmpBud*
s=$SECONDS
out="$(PATH="$STUB:$PATH" USER_TMP_ROOT="$R" USER_TMP_IDLE_MIN=1440 USER_TMP_BUDGET_S=3 LSOF_BIN="$STUB/lsof" bash -c ". '$F'; reap_user_tmp 0")"
e=$(( SECONDS - s )); left=$(ls -d "$R"/.tmpBud* 2>/dev/null | wc -l | tr -d ' ')
[ "$e" -lt 10 ] && [ "$left" -ge 2 ] && [ "$left" -le 4 ] && printf '%s' "$out" | grep -qE "; [0-9]+ not reached inside the 3s budget, the rest next tick \(verdict=user_tmp_budget_spent\)" \
  && echo "ok   past its budget the arm stops, counts the dirs it left and says so (${e}s, $left left)" || { echo "FAIL budget: ${e}s, $left left; $out"; fail=1; }
out="$(USER_TMP_ROOT="$R" USER_TMP_IDLE_MIN=1440 bash -c ". '$F'; reap_user_tmp 0")"
[ -z "$(ls -d "$R"/.tmpBud* 2>/dev/null)" ] && echo "ok   the next tick removes the rest" || { echo "FAIL rest kept: $out"; fail=1; }
# The push hook's repo copies, left by a killed push (2026-12-23: 59 dirs, 12 GB).
mkdir -p "$R/amux-script-tests-old_dir1" "$R/amux-spa-gate-olddir_2" "$R/amux-spa-gate-inuse_03/e2e" "$R/amux-script-tests-fresh004" "$R/amux-prebuild-sh.old"
(cd "$R/amux-spa-gate-inuse_03/e2e" && exec sleep 30) & holder2=$!
touch -t 202609300000 "$R/amux-script-tests-old_dir1" "$R/amux-spa-gate-olddir_2" "$R/amux-spa-gate-inuse_03" "$R/amux-prebuild-sh.old"
sleep 1
out="$(USER_TMP_ROOT="$R" USER_TMP_IDLE_MIN=1440 bash -c ". '$F'; reap_user_tmp 0")"
[ ! -e "$R/amux-script-tests-old_dir1" ] && [ ! -e "$R/amux-spa-gate-olddir_2" ] && echo "ok   idle push-hook copies are removed" || { echo "FAIL push-hook copies kept: $out"; fail=1; }
[ -d "$R/amux-spa-gate-inuse_03" ] && echo "ok   a push-hook copy a process works in is kept" || { echo "FAIL in-use push-hook copy removed"; fail=1; }
[ -d "$R/amux-script-tests-fresh004" ] && [ -d "$R/amux-prebuild-sh.old" ] && echo "ok   a fresh copy and other amux-* dirs are kept" || { echo "FAIL fresh or unrelated dir removed"; fail=1; }
kill "$holder" "$holder2" 2>/dev/null; wait 2>/dev/null
rm -f "$F"; rm -rf -- "${T:?}"
exit $fail
