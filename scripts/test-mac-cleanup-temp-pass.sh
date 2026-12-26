#!/usr/bin/env bash
# test-mac-cleanup-temp-pass.sh: the temp arms the tick has no time for go to one
# detached pass under the arms' own rules, and the tick's closing part has an end.
#
# 2026-12-25: user tmp and lane tmp were skipped by 13 of 30 ticks with 59 GB of disk
# free, and one run took 1,074 s, 526 of them after its last arm. Fixtures only.
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
TICK="$HERE/mac-cleanup-tick.sh"
. "$HERE/mac-cleanup-test-env.sh"
FIX=$(mktemp -d "${TMPDIR:-/tmp}/tp.XXXXXX")
FIX=$(cd "$FIX" && pwd -P)
fails=0
check() { if [ "$2" = "$3" ]; then echo "  ok   $1"; else echo "  FAIL $1: expected '$2', got '$3'"; fails=$((fails+1)); fi; }
yn() { if "$@"; then echo yes; else echo no; fi; }
said() { grep -qE -- "$2" "$1"; }
OLD=202601010000
U="$FIX/T"; L="$FIX/lanes"; C="$FIX/claude"
export AMUX_CLEANUP_SCOPE_FILE=/dev/null AMUX_CLEANUP_HEALTH_PROBES=off
export AMUX_CLEANUP_USER_TMP_ROOT="$U" AMUX_CLEANUP_LANE_TMP_ROOT="$L" AMUX_CLEANUP_CLAUDE_TMP_ROOT="$C"
export AMUX_CLEANUP_CLAUDE_PROJECTS="$FIX/projects" AMUX_CLEANUP_STATE_DIR="$FIX/state" AMUX_CLEANUP_LANE_TMP_NOTICE_CMD="true TARGET FILE"
export LANE_TMP_SCHED_DB="$FIX/s.db" LANE_TMP_TIERING=/dev/null AMUX_CLEANUP_TEMP_PASS_S=120
# A stand-in lsof that says what the fixture says is open, in both shapes the arms
# read: -Fn lines, and the plain table.
LS="$FIX/lsof"; printf '#!/bin/sh\necho p1\necho n/nowhere\n[ -e "%s/open" ] || exit 0\ncat "%s/open"\nsed "s/^n/cat 1 me cwd DIR /" "%s/open"\n' "$FIX" "$FIX" "$FIX" > "$LS"; chmod +x "$LS"
export AMUX_CLEANUP_LSOF_CMD="$LS" AMUX_CLEANUP_LSOF_BIN="$LS"
sqlite3 "$FIX/s.db" "CREATE TABLE schedules(command TEXT, enabled INT, deleted TEXT, when_check TEXT);
  INSERT INTO schedules VALUES ('bash ~/.amux/tmp/lane1/scheduled/run.sh', 1, NULL, NULL);"
mkdir -p "$U" "$L" "$C" "$FIX/projects"
AMUX_CLEANUP_LIB_ONLY=1 . "$TICK" >/dev/null
set +e
# The cells read exit codes the tick's functions return, so -e is off from here. A command
# that does not exist still ends the run: that is what -e is asked for (AF-561).
trap '[ $? -ne 127 ] || { echo "  FAIL a command this test calls does not exist (line $LINENO)"; exit 127; }' ERR
type temp_pass_bg >/dev/null 2>&1 || { echo "  FAIL the tick has no background pass for its temp arms"; exit 1; }
live="" ; cleanup() { [ -z "$live" ] || kill "$live" 2>/dev/null; rm -rf -- "${FIX:?}"; }; trap cleanup EXIT
big() { mkdir -p "$1"; head -c 2000000 /dev/zero > "$1/blob"; local i; for i in $(seq 1 70); do : > "$1/f$i"; done; }
old() { find "$@" -exec touch -h -t "$OLD" {} +; }
ended() { local i; for i in $(seq 1 240); do bg_pass_live temp || { echo yes; return; }; sleep 0.5; done; echo no; }

echo "1. what goes and what stays in the user temp dir"
G="git -c user.email=t@t -c user.name=t -c commit.gpgsign=false"
$G init -q "$FIX/repo"; $G -C "$FIX/repo" commit -q --allow-empty -m a
$G init -q --bare "$FIX/remote.git"; $G -C "$FIX/repo" remote add origin "$FIX/remote.git"
$G -C "$FIX/repo" push -q origin HEAD:refs/heads/main 2>/dev/null; $G -C "$FIX/repo" fetch -q origin
fixtures() {
  mkdir -p "$U/tmp.idledir01" "$U/.tmpIdle01" "$U/tmp.freshdir1"
  mkdir -p "$U/amux-e2e-desktop-idle01/home" "$U/gates.Idle01/x" "$U/land-precheck-kept/slot" "$U/lane-check-kept/slot" "$U/land-renders-kept/s"
  : > "$U/amux-prebuild-sh.Idle01"
  mkdir -p "$U/amux-chaos-busyin/home/deep"; echo db > "$U/amux-chaos-busyin/home/deep/amux.db"
  mkdir -p "$U/amux-chaos-openin/home" "$U/amux-chaos-cwdinn" "$U/amux-e2e-mobile-locked"
  printf '{"pid":%s}' "$$" > "$U/amux-e2e-mobile-locked/amux.db.holder-lock"
  mkdir -p "$U/gates.Dirty1" "$U/gates.Clean1"
  $G -C "$FIX/repo" worktree add -q --detach "$U/gates.Dirty1/base"; echo draft > "$U/gates.Dirty1/base/only-copy"
  $G -C "$FIX/repo" worktree add -q --detach "$U/gates.Clean1/base"
  mkdir -p "$U/gates.not-a-mktemp-name" "$U/speech_script_abcdefg1" "$U/com.google.Chrome.abc123" "$U/Xnapper-notes"
  : > "$U/tmp.Ab12Cd34Ef.why"
  old "$U"/* "$U"/.tmp*
  touch "$U/tmp.freshdir1" "$U/amux-chaos-busyin/home/deep/amux.db"
  printf 'n%s\nn%s\n' "$U/amux-chaos-openin/home/amux.db" "$U/amux-chaos-cwdinn" > "$FIX/open"
}
fixtures
reap_user_tmp 1 > "$FIX/dry.txt"
check "a dry run names the count and removes nothing" "yes yes" "$(yn said "$FIX/dry.txt" 'would remove 1 tmp\.\* .* and 1 \.tmp\* .* and 4 left by our own tools') $(yn [ -d "$U/gates.Idle01" ])"
kept_ok() { # the rules, asked of the folder
  local d out=""
  for d in tmp.freshdir1 land-precheck-kept lane-check-kept land-renders-kept amux-chaos-busyin amux-chaos-openin amux-chaos-cwdinn \
    amux-e2e-mobile-locked gates.Dirty1 gates.not-a-mktemp-name speech_script_abcdefg1 com.google.Chrome.abc123 Xnapper-notes tmp.Ab12Cd34Ef.why; do
    [ -e "$U/$d" ] || out="$out $d"; done; echo "gone:${out:- none}"
}
gone_ok() { local d out=""; for d in tmp.idledir01 .tmpIdle01 amux-e2e-desktop-idle01 gates.Idle01 gates.Clean1 amux-prebuild-sh.Idle01; do [ ! -e "$U/$d" ] || out="$out $d"; done; echo "left:${out:- none}"; }
reap_user_tmp 0 > "$FIX/real.txt"
check "idle leftovers of our own tools go"                 "left: none" "$(gone_ok)"
check "in use, fresh inside, locked, unsaved, kept caches and unknown names stay" "gone: none" "$(kept_ok)"
check "a kind no rule covers is counted on one line"       yes "$(yn said "$FIX/real.txt" 'not covered by any rule, never deleted:.*speech_script_\* 1.*verdict=user_tmp_unknown_kinds')"
check "unsaved work is said"                               yes "$(yn said "$FIX/real.txt" 'kept 1 holding a checkout with unsaved work')"
check "nothing is left unjudged"                           0   "$USER_TMP_OVER"
printf '#!/bin/sh\nexit 0\n' > "$FIX/mute"; chmod +x "$FIX/mute"; mkdir "$U/tmp.idledir09"; old "$U/tmp.idledir09"
LSOF_BIN="$FIX/mute" reap_user_tmp 0 > "$FIX/mute.txt"
check "an lsof that answers nothing removes nothing"       "yes yes" "$(yn said "$FIX/mute.txt" 'verdict=user_tmp_cwd_unmeasured') $(yn [ -d "$U/tmp.idledir09" ])"
check "and the arm counts as unfinished"                   1   "$USER_TMP_OVER"
printf '#!/bin/sh\necho n/nowhere\necho n%s/x\nexec sleep 30\n' "$U" > "$FIX/slow"; chmod +x "$FIX/slow"
USER_TMP_LSOF_S=1 USER_TMP_STEP_S=1 LSOF_BIN="$FIX/slow" reap_user_tmp 0 > "$FIX/slow.txt"
check "an lsof cut short removes nothing either"           "yes yes" "$(yn said "$FIX/slow.txt" 'verdict=user_tmp_cwd_unmeasured') $(yn [ -d "$U/tmp.idledir09" ])"

echo "2. arms the tick had no time for go to one pass, with the same rules"
rm -rf -- "${U:?}"; mkdir -p "$U"; $G -C "$FIX/repo" worktree prune; fixtures
mkdir -p "$L/lane1"
big "$L/lane1/idle"; big "$L/lane1/marked"; : > "$L/lane1/marked/.amux-keep"; big "$L/lane1/fresh"; big "$L/lane1/opened"
$G -C "$FIX/repo" worktree add -q --detach "$L/lane1/co"; big "$L/lane1/co/data"; echo draft > "$L/lane1/co/new"; git -C "$L/lane1/co" add new
old "$L/lane1"; touch "$L/lane1/fresh/f1"; echo "n$L/lane1/opened/f1" >> "$FIX/open"
big "$C/proj/dead/scratchpad"; big "$C/proj/live/scratchpad"; big "$C/proj/openses/scratchpad"; old "$C"; touch "$C/proj/live/scratchpad/f1"
echo "n$C/proj/openses/scratchpad/f1" >> "$FIX/open"
SECONDS=5000
temp_arms 48 0 > "$FIX/skip.txt"
check "a tick out of time skips all three"                 "claude tmp, user tmp, lane tmp" "$TEMP_SKIPPED"
temp_pass_bg 48 1 > "$FIX/drybg.txt"
check "a dry run starts no pass"                           no  "$(yn [ -e "$FIX/state/temp-pass.pid" ])"
( TEMP_PASS_S=0; temp_pass_bg 48 0 ) > "$FIX/offbg.txt"
check "the off switch starts no pass"                      no  "$(yn [ -e "$FIX/state/temp-pass.pid" ])"
SECONDS=0
temp_pass_bg 48 0 > "$FIX/start.txt"
check "otherwise one starts, and says why"                 yes "$(yn said "$FIX/start.txt" 'skipped this tick: claude tmp, user tmp, lane tmp;.*verdict=temp_pass_started')"
check "in a group of its own, so the scheduler's kill does not reach it" yes "$(p=$(bg_pass_pid temp); sleep 0.3; [ "$(ps -o pgid= -p "$p" 2>/dev/null | tr -d ' ')" = "$p" ] && echo yes || echo no)"
check "it ends by itself"                                  yes "$(ended)"
check "user tmp: the leftovers go"                         "left: none" "$(gone_ok)"
check "user tmp: everything with a reason to stay stays"   "gone: none" "$(kept_ok)"
check "lane tmp: the idle build tree leaves its folder"    no  "$(yn [ -e "$L/lane1/idle" ])"
check "lane tmp: held for its lane, not deleted at once"   yes "$(ls -d "$L"/.held/lane1/idle.* >/dev/null 2>&1 && echo yes || echo no)"
check "lane tmp: marked, fresh, open and unsaved entries stay" "yes yes yes yes" "$(yn [ -d "$L/lane1/marked" ]) $(yn [ -d "$L/lane1/fresh" ]) $(yn [ -d "$L/lane1/opened" ]) $(yn [ -f "$L/lane1/co/new" ])"
check "claude tmp: the dead session goes, the live and the open one stay" "no yes yes" "$(yn [ -e "$C/proj/dead" ]) $(yn [ -d "$C/proj/live" ]) $(yn [ -d "$C/proj/openses" ])"
check "its log ends with what it did"                      yes "$(yn said "$FIX/state/temp-pass.log" 'temp pass: done in [0-9]+s, removed [0-9]+ of [0-9]+, [0-9.]+G by du, 0 not judged .*skipped none\) \(verdict=temp_pass_done\)')"
check "it takes its pid file away"                         no  "$(yn [ -e "$FIX/state/temp-pass.pid" ])"
bg_pass_report temp > "$FIX/rep.txt"
check "the end of the tick repeats its result"             yes "$(yn said "$FIX/rep.txt" 'none running; last result: .*verdict=temp_pass_done')"
cp "$FIX/state/temp-pass.log" "$FIX/first.log"

echo "3. an arm that ran but left entries starts one too; one that finished does not"
TEMP_SKIPPED=""; CLAUDE_TMP_OVER=0; USER_TMP_OVER=0; LANE_TMP_OVER=0
temp_pass_bg 48 0 > "$FIX/none.txt"
check "nothing left, nothing started"                      no  "$(yn said "$FIX/none.txt" temp_pass_started)"
mkdir "$U/tmp.leftover1" "$U/tmp.leftover2"; old "$U/tmp.leftover1" "$U/tmp.leftover2"
USER_TMP_BUDGET_S=0 reap_user_tmp 0 > "$FIX/spent.txt"
check "a spent budget counts what it left"                 yes "$(yn [ "$USER_TMP_OVER" -ge 2 ])"
temp_pass_bg 48 0 > "$FIX/over.txt"
check "and that starts a pass"                             yes "$(yn said "$FIX/over.txt" 'user tmp [0-9]+, lane tmp 0;.*verdict=temp_pass_started')"
check "which removes them"                                 "yes no no" "$(ended) $(yn [ -e "$U/tmp.leftover1" ]) $(yn [ -e "$U/tmp.leftover2" ])"

echo "3b. a backlog on record hands the arms over before any runs"
rm -f -- "${FIX:?}/state/claude_tmp.backlog" "${FIX:?}/state/user_tmp.backlog" "${FIX:?}/state/lane_tmp.backlog"
temp_handover 48 0 > "$FIX/ho0.txt"; rc=$?
check "no record, no handover"                             "1 no" "$rc $(yn said "$FIX/ho0.txt" temp_pass_started)"
for i in 1 2 3 4 5; do mkdir -p "$C/many/s$i/scratchpad"; done
CLAUDE_TMP_BUDGET_S=0 CLAUDE_TMP_QUOTA_BUDGET_S=0 reap_claude_tmp "$C" 48 0 > "$FIX/cl0.txt"
check "a session neither rule reached counts once"         yes "$([ "$CLAUDE_TMP_OVER" -ge 1 ] && [ "$CLAUDE_TMP_OVER" -le "$CLAUDE_TMP_FOUND" ] && echo yes || echo "no: $CLAUDE_TMP_OVER of $CLAUDE_TMP_FOUND")"
arm_backlog claude_tmp "$CLAUDE_TMP_OVER" 0
temp_handover 48 1 > /dev/null; check "a dry run hands nothing over"  1 "$?"
temp_handover 48 0 > "$FIX/ho1.txt"; rc=$?
check "with a record the pass starts at once, naming it"   "0 yes" "$rc $(yn said "$FIX/ho1.txt" "not judged: claude tmp $CLAUDE_TMP_OVER, user tmp 0, lane tmp 0;.*verdict=temp_pass_started")"
check "and clears the record when it leaves nothing"       "yes no" "$(ended) $(yn [ -e "$FIX/state/claude_tmp.backlog" ])"

echo "4. one at a time, and one that died is said"
( exec -a "bash $FIX/state/temp-pass.sh" sleep 300 ) & live=$!; echo "$live" > "$FIX/state/temp-pass.pid"; sleep 0.3
check "a running pass is seen"                             yes "$(yn bg_pass_live temp)"
bg_pass_report temp > "$FIX/rep2.txt"
check "and named at the end of the tick"                   yes "$(yn said "$FIX/rep2.txt" 'running now .*verdict=temp_pass_running')"
if [ "$(uname)" = Darwin ]; then
  mkdir "$U/tmp.tickmust1"; old "$U/tmp.tickmust1"
  tick() { env AMUX_CLEANUP_LIB_ONLY=0 AMUX_CLEANUP_SQLITE_PS_CMD=true AMUX_CLEANUP_FSEVENTSD_CMD=true AMUX_CLEANUP_TARGET_ROOTS="$FIX/none" AMUX_CLEANUP_TARGET_KEEP="$FIX/none" \
    AMUX_CLEANUP_PURGE_CMD=true AMUX_CLEANUP_CHURN_ROOTS="$FIX/none" AMUX_CLEANUP_VM_LIST_CMD=true AMUX_CLEANUP_VM_IMAGE_PRUNE=0 AMUX_CLEANUP_SESSIONS_CMD=false \
    AMUX_CLEANUP_DD_PID_CMD=true AMUX_CLEANUP_STALE_PS_CMD=true AMUX_CLEANUP_SNAP_LIST_CMD=true AMUX_CLEANUP_THIN_CMD=true AMUX_CLEANUP_COMPUTER_CMD=true \
    AMUX_CLEANUP_AGENTS="" AMUX_CLEANUP_REPORT_GB=99999 AMUX_CLEANUP_HISTORY_CMD=true AMUX_CLEANUP_CARD_CMD=true AMUX_CLEANUP_OPEN_WRITERS_CMD=false \
    AMUX_CLEANUP_RECLAIM_TRIGGER_CMD="echo 204" AMUX_CLEANUP_ESCALATE_CMD="$FIX/send" AMUX_CLEANUP_DISK_FLOOR_GB="${FLOOR:-0}" "$@" bash "$TICK" 2>&1; }
  printf '#!/bin/sh\necho sent >> %s/sent; [ ! -e %s/hang ] || exec sleep 300\n' "$FIX" "$FIX" > "$FIX/send"; chmod +x "$FIX/send"
  tick > "$FIX/tick1.txt"
  check "the tick leaves the three arms to it"             "yes yes" "$(yn said "$FIX/tick1.txt" 'left to the background pass .*verdict=temp_pass_running') $(yn [ -d "$U/tmp.tickmust1" ])"
  check "starts no second one"                             no  "$(yn said "$FIX/tick1.txt" 'verdict=temp_pass_started')"
  check "and its summary carries the last result"          yes "$(yn said "$FIX/tick1.txt" 'temp pass: running now .*last result: .*verdict=temp_pass_done')"
fi
kill "$live" 2>/dev/null; wait "$live" 2>/dev/null; live=""
bg_pass_report temp > "$FIX/rep3.txt"
check "a pass gone without a result reads as died"         yes "$(yn said "$FIX/rep3.txt" 'verdict=temp_pass_died')"
TEMP_SKIPPED="user tmp"; temp_pass_bg 48 0 > "$FIX/again.txt"
check "and the next one starts, saying so"                 "yes yes" "$(yn said "$FIX/again.txt" 'ended without a result.*verdict=temp_pass_died') $(yn said "$FIX/again.txt" 'verdict=temp_pass_started')"
check "and ends"                                           yes "$(ended)"

echo "5. the closing part has an end"
hang() { echo started; sleep 97.25 | cat; echo never; }
SECONDS=0; TICK_CLOSE_S=8; CLOSING_CUT=""
t0=$(date +%s); closing_step "hung step" 60 0 hang > "$FIX/cl.txt"; rc=$?; took=$(( $(date +%s) - t0 ))
check "a step that hangs is stopped at the limit (took ${took}s)" "1 yes" "$rc $(yn [ "$took" -le 14 ])"
check "it says so"                                         "yes no" "$(yn said "$FIX/cl.txt" 'hung step stopped after .*verdict=tick_closing_step_cut') $(yn said "$FIX/cl.txt" never)"
check "with everything it started"                         no  "$(pgrep -f '^sleep 97.25$' >/dev/null && echo yes || echo no)"
closing_step "late step" 60 0 echo ran > "$FIX/cl2.txt"
check "after the limit nothing starts"                     "yes no" "$(yn said "$FIX/cl2.txt" 'late step skipped: .*verdict=tick_closing_out_of_time') $(yn said "$FIX/cl2.txt" '^ran')"
check "both are carried to the done line"                  "hung_step,late_step" "$CLOSING_CUT"
SECONDS=0; TICK_CLOSE_S=100; t0=$(date +%s); closing_step "quick" 60 0 echo ran > "$FIX/cl3.txt"
check "a quick step costs no wait"                         "yes yes" "$(yn said "$FIX/cl3.txt" '^ran') $(yn [ $(( $(date +%s) - t0 )) -le 20 ])"
# The tick's EXIT trap gives its lock away, so no step may run it.
traps=$(trap 'echo RAN' EXIT; for i in 1 2 3 4 5 6 7 8; do closing_step quick 60 0 true; done; trap - EXIT)
check "no step runs the tick's own exit trap"              ""  "$traps"
if [ "$(uname)" = Darwin ]; then
  : > "$FIX/hang"
  # A disk floor no Mac meets makes one constraint; its send hangs.
  FLOOR=9999999 tick AMUX_CLEANUP_TICK_BUDGET_S=1 AMUX_CLEANUP_TICK_RESERVE_S=1 AMUX_CLEANUP_TEMP_PASS_S=0 ESCALATE_SEND_S=4 > "$FIX/tick2.txt"
  check "a send that hangs is stopped and the tick finishes" "yes yes" "$(yn [ -e "$FIX/sent" ]) $(yn said "$FIX/tick2.txt" 'mac-cleanup: done elapsed=')"
  rm -f -- "${FIX:?}/hang" "${FIX:?}/sent"; rm -rf -- "${FIX:?}/state"
  FLOOR=9999999 tick AMUX_CLEANUP_TICK_BUDGET_S=1 AMUX_CLEANUP_TICK_RESERVE_S=1 AMUX_CLEANUP_TEMP_PASS_S=0 AMUX_CLEANUP_TICK_CLOSE_S=1 > "$FIX/tick3.txt"
  check "past the limit the verdicts still print"          yes "$(yn said "$FIX/tick3.txt" 'mac-cleanup: assess disk=')"
  check "the escalation waits for the next tick, not lost" "yes no" "$(yn said "$FIX/tick3.txt" 'escalation left to the next tick') $(yn [ -e "$FIX/sent" ])"
  check "and the done line names what was cut"             yes "$(yn said "$FIX/tick3.txt" 'closing_cut=[^ ]*rca_bundle,escalation_disk')"
else
  echo "  skip the whole-tick cells (the tick's other probes are macOS commands): not run on $(uname)"
fi

if [ "$fails" -eq 0 ]; then echo "PASS: mac-cleanup-temp-pass: all checks passed"; exit 0; fi
for f in dry real start again tick1 tick2 tick3; do echo "--- $f"; tail -6 "$FIX/$f.txt" 2>/dev/null | cut -c1-600; done
echo "--- first pass log"; tail -12 "$FIX/first.log" 2>/dev/null | cut -c1-400
echo "mac-cleanup-temp-pass: $fails check(s) FAILED"; exit 1
