#!/usr/bin/env bash
# test-mac-cleanup-deadline.sh: the cleanup tick keeps inside one deadline.
#
# 2026-10-14: the scheduler killed six ticks in a row at 600s under load 133,
# each before the verdicts ran, because the per-arm budgets alone add up past
# 600s. tick_arm shrinks each arm's budget to what the tick has left before its
# verdict reserve, and skips (and names) an arm with nothing left.
set -euo pipefail
export AMUX_CLEANUP_OPEN_WRITERS_CMD=false   # a disk bundle must not read the live lsof
export AMUX_CLEANUP_TARGET_KEEP=/nonexistent/amux-test-keep   # never prune the live shared target
HERE=$(cd "$(dirname "$0")" && pwd)
TICK="$HERE/mac-cleanup-tick.sh"
FIX=$(mktemp -d "${TMPDIR:-/tmp}/dl.XXXXXX")
trap 'rm -rf -- "${FIX:?}"' EXIT
fails=0
check() { if [ "$2" = "$3" ]; then echo "  ok   $1"; else echo "  FAIL $1: expected '$2', got '$3'"; fails=$((fails+1)); fi; }
has() { printf '%s' "$1" | grep -qE -- "$2" && echo yes || echo no; }

export AMUX_CLEANUP_SCOPE_FILE=/dev/null AMUX_CLEANUP_HEALTH_PROBES=off
echo "1. tick_arm shrinks a budget to what is left, and skips an arm once nothing is"
got=$(TICK_PATH="$TICK" bash -c '
  AMUX_CLEANUP_LIB_ONLY=1 . "$TICK_PATH"
  TICK_BUDGET_S=100; TICK_RESERVE_S=20; SECONDS=50; BIG=200; SMALL=10
  tick_arm "first arm" BIG SMALL; rc1=$?
  SECONDS=90; out=$(tick_arm "late arm" BIG); rc2=$?
  tick_arm "late arm" BIG >/dev/null
  printf "%s|%s|%s|%s|%s|%s" "$rc1" "$BIG" "$SMALL" "$rc2" "$TICK_SKIPPED" "$out"')
IFS='|' read -r rc1 big small rc2 skipped out <<<"$got"
check "an arm with time left runs"                    0   "$rc1"
check "its budget is cut to the time left"            yes "$([ "$big" -le 30 ] && [ "$big" -ge 28 ] && echo yes || echo no)"
check "a budget already inside the time left stays"   10  "$small"
check "an arm past the reserve does not run"          1   "$rc2"
check "the skipped arm is recorded by name"           late_arm "$skipped"
check "and the skip is said, with its verdict"        yes "$(has "$out" 'late arm skipped: .*verdict=tick_out_of_time')"

echo "1a. under load the last budgeted arm still runs (Mac self RCA 20261020-005306)"
# Replays the 23:54 tick of 2026-10-19: 25s before the first arm, every budgeted
# arm spending its whole cap, and the unbudgeted ones their measured seconds. A
# cap of "whatever is left" let the first arms take it all and skipped worktrees.
got=$(TICK_PATH="$TICK" bash -c '
  AMUX_CLEANUP_LIB_ONLY=1 . "$TICK_PATH" >/dev/null
  SECONDS=25; t=25
  spend() { t=$(( t + $1 )); SECONDS=$t; }
  tick_arm "cargo targets" TARGET_SCAN_S TARGET_BUDGET_S >/dev/null && spend $(( TARGET_SCAN_S + TARGET_BUDGET_S ))
  c=$TICK_ARM_SHARE
  tick_arm "superseded artifacts" TARGET_SCAN_S TARGET_BUDGET_S >/dev/null && spend $(( TARGET_SCAN_S + TARGET_BUDGET_S ))
  tick_arm "vm images" >/dev/null && spend 2
  tick_arm "vm trim" >/dev/null && spend 70
  tick_arm "claude tmp" >/dev/null && spend "$TICK_ARM_SHARE"
  ct=$TICK_ARM_SHARE
  tick_arm "user tmp" >/dev/null && spend 4
  tick_arm "lane tmp" LANE_TMP_BUDGET_S >/dev/null && spend "$LANE_TMP_BUDGET_S"
  out=$(tick_arm "worktrees" WORKTREE_BUDGET_S); rc=$?
  tick_arm "worktrees" WORKTREE_BUDGET_S >/dev/null
  printf "%s|%s|%s|%s|%s|%s" "$rc" "${TICK_SKIPPED:-none}" "$WORKTREE_BUDGET_S" "$c" "$t" "$ct"')
IFS='|' read -r rc skipped wt cargo used ct <<<"$got"
check "the last budgeted arm runs"                    0    "$rc"
check "no arm is skipped"                             none "$skipped"
check "it keeps a working budget (its runs took 3-13s)" yes "$([ "$wt" -ge 8 ] && echo yes || echo no)"
# Re-measured 2026-12-08: the cargo targets arm took 17-25s in the last 12
# ticks (it was 54-95s in October). 5492e0bdf gave user tmp a share and this
# arm's fell from 70s+ to 66s, which the old 70s floor read as a regression.
# The floor is twice the slowest recent run.
check "the first arm keeps twice its measured 17-25s"  yes "$([ "$cargo" -ge 50 ] && echo yes || echo no)"
check "claude tmp is not squeezed below the arms after it" yes "$([ "$ct" -ge 45 ] && echo yes || echo no)"
check "and the arms still end inside the verdict reserve" yes "$([ "$used" -le 360 ] && echo yes || echo no)"
out=$(TICK_PATH="$TICK" bash -c 'AMUX_CLEANUP_LIB_ONLY=1 . "$TICK_PATH" >/dev/null; SECONDS=25; TARGET_SCAN_S=90; tick_arm "cargo targets" TARGET_SCAN_S TARGET_BUDGET_S')
check "a binding share is said, with its verdict"     yes  "$(has "$out" 'cargo targets capped at [0-9]+s of the 335s left.*verdict=tick_arm_share')"

echo "1c. a slow health check still leaves worktrees and the fseventsd census their time (Mac self RCA 20261108-050521)"
# Replays the 03:01 tick of 2026-11-08: vm cpu caps 21s and health 106s before the
# first arm, every budgeted arm spending its whole share, the unbudgeted ones their
# measured seconds. The census ran last then, and was skipped; since
# 2026-12-25 it runs before all of it, and its share must hold a whole 20 s sample.
got=$(TICK_PATH="$TICK" bash -c '
  AMUX_CLEANUP_LIB_ONLY=1 . "$TICK_PATH" >/dev/null
  spend() { t=$(( t + $1 )); SECONDS=$t; }
  SECONDS=5; t=5
  tick_arm "fseventsd churn census" CHURN_BUDGET_S >/dev/null; rc=$?
  SECONDS=127; t=127
  tick_arm "cargo targets" TARGET_SCAN_S TARGET_BUDGET_S >/dev/null && spend $(( TARGET_SCAN_S + TARGET_BUDGET_S ))
  tick_arm "superseded artifacts" TARGET_SCAN_S TARGET_BUDGET_S >/dev/null && spend $(( TARGET_SCAN_S + TARGET_BUDGET_S ))
  tick_arm "vm images" >/dev/null && spend 4
  tick_arm "vm trim" >/dev/null && spend 11
  tick_arm "claude tmp" >/dev/null && spend "$TICK_ARM_SHARE"
  tick_arm "user tmp" >/dev/null && spend 13
  tick_arm "lane tmp" LANE_TMP_BUDGET_S >/dev/null && spend "$LANE_TMP_BUDGET_S"
  tick_arm "worktrees" WORKTREE_BUDGET_S >/dev/null && spend "$WORKTREE_BUDGET_S"
  wt=$WORKTREE_BUDGET_S
  printf "%s|%s|%s|%s" "$rc" "${TICK_SKIPPED:-none}" "$wt" "$CHURN_BUDGET_S"')
IFS='|' read -r rc skipped wt churn <<<"$got"
check "the census runs"                               0    "$rc"
check "no arm is skipped"                             none "$skipped"
check "worktrees keeps a working budget (3-13s)"      yes  "$([ "$wt" -ge 8 ] && echo yes || echo no)"
check "the census keeps its whole 20s sample"         yes  "$([ "$churn" -ge 20 ] && echo yes || echo no)"

check "the tick samples before its first slow arm"    yes  "$(awk '/^  if needs_reboot .*then fse_census; fi$/{c=NR} /tick_arm "vm cpu caps" &&|^system_health "\$DRY"$/{if(!a)a=NR} END{print (c && a && c<a) ? "yes" : "no"}' "$TICK")"

echo "1d. no arm runs past its share, and one that does is named (Mac self RCA 20261127-095953)"
# 2026-11-27: worktrees took 68-70s on a 23-28s share (only its budget was capped,
# its 60s scan was not) and lane tmp 196s on 81s (five 20s steps per entry), and
# the census after them was skipped by 3 ticks in 24h.
got=$(TICK_PATH="$TICK" bash -c '
  AMUX_CLEANUP_LIB_ONLY=1 . "$TICK_PATH" >/dev/null
  SECONDS=300
  tick_arm "worktrees" WORKTREE_SCAN_S WORKTREE_BUDGET_S >/dev/null
  printf "%s|%s|%s" "$TICK_ARM_SHARE" "$WORKTREE_SCAN_S" "$WORKTREE_BUDGET_S"')
IFS='|' read -r share scan wtb <<<"$got"
check "the worktree scan and budget together fit its share" yes "$([ $(( scan + wtb )) -le $(( share + 2 )) ] && echo yes || echo no)"
# Every call of the worktree arm, wherever the tick puts it: bb97508c2 moved it
# into a disk-floor block (indented) and after `[ ... ] ||`, and a check anchored
# at the line start found neither while both still passed the scan.
wt_calls=$(grep -oE 'tick_arm "worktrees"[^&;|}]*' "$TICK" | sed 's/[[:space:]]*$//' | sort -u)
check "the tick gives the scan to tick_arm"           yes "$([ -n "$wt_calls" ] && ! grep -qv '^tick_arm "worktrees" WORKTREE_SCAN_S WORKTREE_BUDGET_S$' <<<"$wt_calls" && echo yes || echo no)"
roots=$(TICK_PATH="$TICK" bash -c 'AMUX_CLEANUP_LIB_ONLY=1 . "$TICK_PATH" >/dev/null; echo "$WORKTREE_ROOTS"')
check "the user temp dir is scanned after the real worktree roots" yes "$(has "$roots" 'worktrees@1:[^:]*/\.amux/tmp@3:[^:]*@2$')"
out=$(TICK_PATH="$TICK" bash -c '
  AMUX_CLEANUP_LIB_ONLY=1 . "$TICK_PATH" >/dev/null
  SECONDS=200; tick_arm "lane tmp" LANE_TMP_BUDGET_S >/dev/null; cap=$TICK_ARM_SHARE
  SECONDS=$(( 200 + cap + 115 )); tick_mark "worktrees"
  SECONDS=$(( SECONDS + 5 )); tick_mark end
  echo "overran=${TICK_OVERRAN:-none}"')
check "an arm past its share is named, with its verdict" yes "$(has "$out" 'lane tmp overran its share: took [0-9]+s of [0-9]+s \(verdict=tick_arm_overran\)')"
check "and carried to the done line"                  yes "$(has "$out" 'overran=lane_tmp:[0-9]+/[0-9]+')"
out=$(TICK_PATH="$TICK" bash -c '
  AMUX_CLEANUP_LIB_ONLY=1 . "$TICK_PATH" >/dev/null
  SECONDS=200; tick_arm "lane tmp" LANE_TMP_BUDGET_S >/dev/null; cap=$TICK_ARM_SHARE
  SECONDS=$(( 200 + cap )); tick_mark "worktrees"; tick_mark end
  echo "overran=${TICK_OVERRAN:-none}"')
check "an arm inside its share is not"                no  "$(has "$out" 'verdict=tick_arm_overran')"
check "a done line with no overrun says none"         yes "$(grep -q 'overran=${TICK_OVERRAN:-none}' "$TICK" && echo yes || echo no)"
# The lane tmp arm stops a slow step at what its budget has left. A git that
# hangs stands in for a large checkout under load: two 20s walks before.
LT="$FIX/lt1"; mkdir -p "$LT/root/w/co" "$LT/bin" "$LT/state"
echo "gitdir: /nonexistent" > "$LT/root/w/co/.git"
touch -t 202601010000 "$LT/root/w/co/.git" "$LT/root/w/co" "$LT/root/w"
printf '#!/bin/sh\nexec sleep 30\n' > "$LT/bin/git"; chmod +x "$LT/bin/git"
sqlite3 "$LT/s.db" "CREATE TABLE schedules(command TEXT, enabled INT, deleted TEXT, when_check TEXT)"
t0=$(date +%s)
out=$(TICK_PATH="$TICK" LTR="$LT" bash -c '
  AMUX_CLEANUP_LIB_ONLY=1 . "$TICK_PATH" >/dev/null
  PATH="$LTR/bin:$PATH"   # after the tick puts its own dirs first
  LANE_TMP_ROOT="$LTR/root"; LANE_TMP_SCHED_DB="$LTR/s.db"; STATE_DIR="$LTR/state"; LANE_TMP_BUDGET_S=3; LANE_TMP_WALK_S=20; LANE_TMP_STEP_MIN_S=1
  reap_lane_tmp 1' 2>&1)
took=$(( $(date +%s) - t0 ))
check "a hung step ends near the arm budget, not after two 20s walks (took ${took}s)" yes "$([ "$took" -le 12 ] && echo yes || echo no)"
check "the step reached the checkout and kept it as unjudged" yes "$(has "$out" 'lane tmp kept .*/w/co: a git checkout with unsaved work')"
check "and the entry it could not judge is kept"      yes "$([ -e "$LT/root/w/co" ] && echo yes || echo no)"
# An idle entry whose size cannot be read is kept and named as such, apart
# from the entries whose idle walk ran out (land review F2).
LU="$FIX/lt2"; mkdir -p "$LU/root/w/big" "$LU/bin" "$LU/state"
for i in $(seq 1 70); do : > "$LU/root/w/big/f$i"; done
touch -t 202601010000 "$LU/root/w/big"/* "$LU/root/w/big" "$LU/root/w"
printf '#!/bin/sh\nexit 1\n' > "$LU/bin/du"; chmod +x "$LU/bin/du"
sqlite3 "$LU/s.db" "CREATE TABLE schedules(command TEXT, enabled INT, deleted TEXT, when_check TEXT)"
out=$(TICK_PATH="$TICK" LTR="$LU" bash -c '
  AMUX_CLEANUP_LIB_ONLY=1 . "$TICK_PATH" >/dev/null
  PATH="$LTR/bin:$PATH"
  LANE_TMP_ROOT="$LTR/root"; LANE_TMP_SCHED_DB="$LTR/s.db"; STATE_DIR="$LTR/state"
  reap_lane_tmp 0' 2>&1)
check "an idle entry that cannot be sized is kept"    yes "$([ -d "$LU/root/w/big" ] && echo yes || echo no)"
check "and counted as unsized, not as an unknown idle walk" yes "$(has "$out" 'kept 1 idle whose size could not be read \(verdict=lane_tmp_size_unmeasured\)')"
check "the idle-walk count does not take it"          no  "$(has "$out" 'whose idle walk ran past')"

echo "1b. the deadline sits under the warning, and the done line names the slowest section"
got=$(TICK_PATH="$TICK" bash -c '
  AMUX_CLEANUP_LIB_ONLY=1 . "$TICK_PATH"
  printf "%s|%s" "$TICK_BUDGET_S" "$TICK_WARN_S"')
IFS='|' read -r budget warn <<<"$got"
check "the default deadline is under the warning"      yes "$([ "$budget" -lt "$warn" ] && echo yes || echo no)"
got=$(TICK_PATH="$TICK" AMUX_CLEANUP_TICK_BUDGET_S=540 bash -c 'AMUX_CLEANUP_LIB_ONLY=1 . "$TICK_PATH" >/dev/null; echo "$TICK_BUDGET_S"')
check "a deadline at or over the warning is clamped"   510 "$got"
out=$(TICK_PATH="$TICK" AMUX_CLEANUP_TICK_BUDGET_S=540 bash -c 'AMUX_CLEANUP_LIB_ONLY=1 . "$TICK_PATH"' | head -1)
check "and the clamp says so"                         yes "$(has "$out" 'verdict=tick_budget_clamped')"
got=$(TICK_PATH="$TICK" bash -c '
  AMUX_CLEANUP_LIB_ONLY=1 . "$TICK_PATH"
  SECONDS=0;  tick_mark "cargo targets"
  SECONDS=40; tick_mark "claude tmp"
  SECONDS=55; tick_mark verdicts
  SECONDS=200; tick_mark end
  echo "$TICK_SLOWEST ${TICK_SECTIONS:-}"')
check "the slowest section is named with its seconds"  verdicts:145s "${got%% *}"
check "every timed section is listed for the done line" "cargo_targets:40,claude_tmp:15,verdicts:145" "${got#* }"

echo "2. a tick out of time still reaches its verdicts and names what it skipped (macOS only)"
if [ "$(uname)" = Darwin ]; then
  run() { AMUX_CLEANUP_HEALTH_PS_CMD=true AMUX_CLEANUP_ORPHAN_PS_CMD=true AMUX_CLEANUP_SQLITE_PS_CMD=true \
        AMUX_CLEANUP_FSEVENTSD_CMD=true AMUX_CLEANUP_STATE_DIR="$FIX/tick" AMUX_CLEANUP_TARGET_ROOTS="$FIX/none" \
        AMUX_CLEANUP_PURGE_CMD=true AMUX_CLEANUP_CLAUDE_TMP_ROOT="$FIX/none" AMUX_CLEANUP_LANE_TMP_ROOT="$FIX/none" \
        AMUX_CLEANUP_USER_TMP=0 AMUX_CLEANUP_WORKTREE_ROOTS="$FIX/none" AMUX_CLEANUP_CHURN_ROOTS="$FIX/none" \
        AMUX_CLEANUP_DISK_FLOOR_GB=0 AMUX_CLEANUP_VM_LIST_CMD=true AMUX_CLEANUP_VM_IMAGE_PRUNE_CMD=true AMUX_CLEANUP_SESSIONS_CMD=false \
        AMUX_CLEANUP_AGENTS="" AMUX_CLEANUP_REPORT_GB=99999 AMUX_CLEANUP_HISTORY_CMD=true AMUX_CLEANUP_CARD_CMD=true \
        AMUX_CLEANUP_RECLAIM_TRIGGER_CMD="${RECLAIM_TRIGGER_STUB:-echo 204}" AMUX_CLEANUP_DEMOTE_PS_CMD=true AMUX_CLEANUP_ESCALATE_CMD=true "$@" bash "$TICK" --dry-run 2>&1; }
  out=$(run env AMUX_CLEANUP_TICK_BUDGET_S=1 AMUX_CLEANUP_TICK_RESERVE_S=1); rc=$?
  check "the tick exits cleanly"                      0   "$rc"
  for arm in "cargo targets" "lane tmp" "worktrees" "claude tmp"; do
    check "the $arm arm is skipped and says so"       yes "$(has "$out" "mac-cleanup: $arm skipped: ")"
  done
  check "the verdicts still run"                      yes "$(has "$out" 'mac-cleanup: assess disk=')"
  check "the done line names the skipped arms"        yes "$(has "$out" 'skipped=cargo_targets,.*claude_tmp,.*lane_tmp,worktrees')"
  # Session scratch is reached before the cursor-resumable lane tmp (Mac self RCA 20261019-175342).
  check "claude tmp is reached before user and lane tmp" yes "$(printf '%s\n' "$out" | grep -o 'mac-cleanup: [a-z ]* skipped: ' | tr '\n' '|' | grep -q 'claude tmp skipped: |.*lane tmp skipped: ' && echo yes || echo no)"
  out=$(run env); rc=$?
  check "with the default budget nothing is skipped"  yes "$(has "$out" ' skipped=none ')"
  check "and no arm says it ran out of time"          no  "$(has "$out" 'verdict=tick_out_of_time')"
else
  echo "  skip macOS-only cell (the tick's other probes are macOS commands): not run on $(uname)"
fi

echo "the reserve leaves the arms room and the verdicts their worst case (RCA self 20261101-164758)"
vals=$(AMUX_CLEANUP_LIB_ONLY=1 bash -c '. "$0"; echo $(( TICK_BUDGET_S - TICK_RESERVE_S )) $TICK_RESERVE_S' "$TICK" 2>/dev/null | tail -1)
arms=${vals% *}; reserve=${vals#* }
check "arms get past the 335 s that skipped them" yes "$([ "$arms" -gt 350 ] && echo yes || echo no)"
check "the worst verdicts (145 s) finish before the 600 s kill" yes "$([ $(( arms + 145 )) -lt 600 ] && echo yes || echo no)"
warn=$(AMUX_CLEANUP_LIB_ONLY=1 bash -c '. "$0"; echo $TICK_WARN_S' "$TICK" 2>/dev/null | tail -1)
check "the warning sits above the designed worst case and below the kill" yes "$([ $(( arms + 145 )) -lt "$warn" ] && [ "$warn" -lt 600 ] && echo yes || echo no)"
# Purge between the two readings must not talk the idle-VM arm out of running.
vmfn=$(awk '/^vm_arm_pressure\(\) \{/,/^}$/' "$TICK")
vmp() { bash -c "$vmfn"'
vm_arm_pressure "$1" "$2"' _ "$1" "$2" 2>/dev/null; }
vmlog() { bash -c "$vmfn"'
vm_arm_pressure "$1" "$2"' _ "$1" "$2" 2>&1 >/dev/null; }
check "pressure 2 before purge still reaches the VM arm" 2 "$(vmp 2 1)"
check "and it says so, with its verdict"                 yes "$(has "$(vmlog 2 1)" 'verdict=vm_arm_start_pressure')"
check "a later, worse reading wins"                      1 "$(vmp 0 1)"
check "an unreadable first reading uses the later one"   1 "$(vmp x 1)"
check "the VM arm reads through it"                      yes "$(grep -qE 'vm_level=.\(vm_arm_pressure ' "$TICK" && echo yes || echo no)"
check "the reserve is not smaller than the usual verdicts" yes "$([ "$reserve" -ge 60 ] && echo yes || echo no)"

echo
if [ "$fails" -eq 0 ]; then echo "PASS: mac-cleanup-deadline — all checks passed"; exit 0; fi
echo "mac-cleanup-deadline: $fails check(s) FAILED"; exit 1
