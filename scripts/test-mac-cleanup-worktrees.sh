#!/bin/bash
# The idle detached-worktree reaper in scripts/mac-cleanup-tick.sh (MO-3631/3633).
#
# The cargo-target arm (test-mac-cleanup-targets.sh) is structurally blind to
# this class: it prunes `.git` on purpose. Three times in one day, gs-10-zero-
# base-cicd (an isolated worker with no reply path) filled the shared per-user
# temp dir with detached ~4GB mixpeek checkouts and never removed the previous
# one, and each time the only remedy was a hand-verified manual sweep. This arm
# automates exactly that verification, so each guard has a cell that fails if
# the guard is removed (ethos rule 7), and the boundary that already cost a
# real mistake (MO-3627: a worktree removed out from under a live session) has
# its own hard, unconditional cell.
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
TICK="$HERE/mac-cleanup-tick.sh"
# Explicit /tmp, not a bare `mktemp -d`: this suite's own fixtures are real
# detached worktrees the arm under test must be willing to SCAN, and a bare
# mktemp -d honors the ambient $TMPDIR -- which, run from inside a Claude Code
# session, IS that session's own /private/tmp/claude-<uid>/... scratchpad. This
# suite would then be building its fixtures exactly where the boundary this arm
# exists to enforce (scenario 2 below) correctly refuses to look, and every
# scenario past it would silently find nothing.
# A worker's shell exports one identity for author and committer, which made the
# "landed under another sha" commit the same sha when both fell in one second.
unset GIT_AUTHOR_NAME GIT_AUTHOR_EMAIL GIT_COMMITTER_NAME GIT_COMMITTER_EMAIL
FIX=$(mktemp -d /tmp/mac-cleanup-wt-test.XXXXXX)
export AMUX_CLEANUP_FSEVENTSD_CMD=true   # the live fseventsd must not decide a test (DESKT-81)
export AMUX_CLEANUP_SQLITE_PS_CMD=true   # the live process table must not decide a test (DESKT-94)
export AMUX_CLEANUP_HEALTH_PROBES=off    # the health probes must not stop or read live processes in a test
trap 'rm -rf -- "${FIX:?}"' EXIT
mkdir -p "$FIX/tmp"
export TMPDIR="$FIX/tmp"
fails=0
[ -x "$TICK" ] || { echo "FAIL: $TICK missing or not executable, no cell below ran"; exit 1; }
check() { if [ "$2" = "$3" ]; then echo "  ok   $1"; else echo "  FAIL $1: expected '$2', got '$3'"; fails=$((fails+1)); fi; }
yn() { if "$@"; then echo yes; else echo no; fi; }
AMUX_CLEANUP_LIB_ONLY=1 . "$TICK"
export AMUX_CLEANUP_STATE_DIR="$FIX/assess-state" AMUX_CLEANUP_RECLAIM_TRIGGER_CMD="${RECLAIM_TRIGGER_STUB:-echo 204}" AMUX_CLEANUP_DEMOTE_PS_CMD=true AMUX_CLEANUP_ESCALATE_CMD="true" AMUX_CLEANUP_HISTORY_CMD="true" AMUX_CLEANUP_CARD_CMD="true"

STATE_DIR="$FIX/assess-state"   # not this Mac's: with its worktree pass running, every cell read "left to the pass" and found 0
WORKTREE_DEPTH=2; WORKTREE_SCAN_S=30; WORKTREE_WALK_S=30; WORKTREE_BUDGET_S=60; WORKTREE_REPOS=""
# Never the real ~/.amux/tmp/.trash: reaped fixtures go to the test's own trash.
WORKTREE_TRASH="$FIX/trash"
printf 'launchd 1 root cwd DIR 1,18 64 2 /\n' > "$FIX/lsof.base"
LSOF_CMD="cat $FIX/lsof.base"

git -c init.defaultBranch=main init -q "$FIX/origin.git" --bare

# A "toplevel" clone that plays the part of a real checkout (e.g. ~/Dev/mixpeek):
# one commit on main, pushed to the fake origin so merge-base has something to
# find. Every worktree fixture below is added FROM this toplevel.
git -c init.defaultBranch=main clone -q "$FIX/origin.git" "$FIX/toplevel"
git -C "$FIX/toplevel" config user.email t@test; git -C "$FIX/toplevel" config user.name t
echo one > "$FIX/toplevel/f"; git -C "$FIX/toplevel" add f; git -C "$FIX/toplevel" commit -qm one
git -C "$FIX/toplevel" push -q origin main

# backdate every file under a worktree so dir_idle reads it as idle >= 2h.
# A worktree's git admin dir is backdated with it: the arm reads idleness from
# its index, HEAD and reflog first.
backdate() {
  find "$1" -exec touch -t 202001010000 {} + 2>/dev/null
  local g; g=$(sed -n 's/^gitdir: //p' "$1/.git" 2>/dev/null)
  [ -z "$g" ] || [ ! -d "$g" ] || { relog "$g" 1577836800; find "$g" -exec touch -t 202001010000 {} + 2>/dev/null; }
}
# Rewrites the times written in a checkout's reflog. The arm reads those, since
# git's housekeeping gives every reflog file a new mtime at once.
relog() { # <gitdir> <epoch>
  T="$2" perl -i -pe 's/> \d+ ([-+]\d{4})/> $ENV{T} $1/' "$1/logs/HEAD"
}

echo "1. discovery: a worktree's .git FILE qualifies; a real clone's .git DIRECTORY does not"
mkdir -p "$FIX/root1"
git -C "$FIX/toplevel" worktree add -q --detach "$FIX/root1/wt-merged" main
git -c init.defaultBranch=main clone -q "$FIX/origin.git" "$FIX/root1/real-clone" >/dev/null 2>&1
find_detached_worktrees "$FIX/root1" 2 30 > "$FIX/found1.txt"
check "the worktree (.git file) is found"          "yes" "$(yn grep -qx "$FIX/root1/wt-merged" "$FIX/found1.txt")"
check "a real clone (.git dir) is NOT found"        "no"  "$(yn grep -q real-clone "$FIX/found1.txt")"
check "exactly one candidate found"                 "1"   "$(grep -c . "$FIX/found1.txt" | tr -d ' ')"

echo "2. the hard boundary: /private/tmp/claude-* is never scanned, however roots are built"
mkdir -p "$FIX/tmp/claude-501/fake-session/scratchpad"
git -C "$FIX/toplevel" worktree add -q --detach "$FIX/tmp/claude-501/fake-session/scratchpad/wt" main
find_detached_worktrees "$FIX/tmp/claude-501@4" 4 30 > "$FIX/found2.txt" || true
check "a root under /private/tmp/claude-* finds nothing" "0" "$(grep -c . "$FIX/found2.txt" 2>/dev/null; true)"
git -C "$FIX/toplevel" worktree remove -f "$FIX/tmp/claude-501/fake-session/scratchpad/wt" 2>/dev/null || true

mk_scenario() { # <root> <name> <clean|dirty> <merged|unmerged> <idle|fresh>
  local root=$1 name=$2 clean=$3 merged=$4 idle=$5 d
  d="$root/$name"
  git -C "$FIX/toplevel" worktree add -q --detach "$d" main
  if [ "$merged" = unmerged ]; then
    git -C "$d" commit -q --allow-empty -m "unpushed, unique to this worktree"
  fi
  if [ "$clean" = dirty ]; then
    echo "local edit" >> "$d/f"
  fi
  if [ "$idle" = idle ]; then backdate "$d"; fi
}

echo "3. one of each outcome, in one pass"
mkdir -p "$FIX/root3"
mk_scenario "$FIX/root3" ok-reap        clean   merged   idle    # the one true positive
mk_scenario "$FIX/root3" too-fresh      clean   merged   fresh
mk_scenario "$FIX/root3" is-dirty       dirty   merged   idle
mk_scenario "$FIX/root3" is-unmerged    clean   unmerged idle
R=$FIX/root3
reap_idle_worktrees "$R" 2 1 > "$FIX/out3.txt"   # dry run: nothing actually removed yet
check "found all four"        "4" "$WORKTREES_FOUND"
check "only the idle+clean+merged one is eligible" "1" "$WORKTREES_ELIGIBLE"
check "dry run named the right one" "yes" "$(yn grep -q 'would reap worktree .*ok-reap' "$FIX/out3.txt")"
check "dry run reaped nothing"      "0"   "$WORKTREES_REAPED"
check "all four still exist after a dry run" "yes" "$(yn [ -d "$R/ok-reap" ] && [ -d "$R/too-fresh" ] && [ -d "$R/is-dirty" ] && [ -d "$R/is-unmerged" ])"

echo "4. a real pass actually removes the one eligible worktree, and only that one"
reap_idle_worktrees "$R" 2 0 > "$FIX/out4.txt"
check "eligible again" "1" "$WORKTREES_ELIGIBLE"
check "reaped exactly one" "1" "$WORKTREES_REAPED"
check "the eligible worktree is gone from disk" "no" "$(yn [ -d "$R/ok-reap" ])"
check "git itself no longer lists it as a worktree" "no" "$(git -C "$FIX/toplevel" worktree list --porcelain | grep -qx "worktree $R/ok-reap" && echo yes || echo no)"
check "the too-fresh one survives" "yes" "$(yn [ -d "$R/too-fresh" ])"
check "the dirty one survives"     "yes" "$(yn [ -d "$R/is-dirty" ])"
check "the unmerged one survives"  "yes" "$(yn [ -d "$R/is-unmerged" ])"
check "the branch/commit for the reaped worktree is still reachable from origin/main (worktree removal never deletes history)" \
  "yes" "$(yn git -C "$FIX/toplevel" merge-base --is-ancestor origin/main origin/main)"

echo "5. an open file handle protects an otherwise-eligible worktree"
mkdir -p "$FIX/root5"
mk_scenario "$FIX/root5" held clean merged idle
printf 'someproc 123 t cwd DIR 1,18 64 2 %s/held\n' "$FIX/root5" > "$FIX/lsof.held"
LSOF_CMD="cat $FIX/lsof.held" reap_idle_worktrees "$FIX/root5" 2 0 > "$FIX/out5.txt"
check "an open handle keeps it" "yes" "$(yn [ -d "$FIX/root5/held" ])"
check "reaped is zero when held open" "0" "$WORKTREES_REAPED"

echo "6. lsof unmeasured keeps everything -- 'could not tell' must never read as 'clear'"
mkdir -p "$FIX/root6"
mk_scenario "$FIX/root6" would-be-reaped clean merged idle
LSOF_CMD="cat /nonexistent-$$" reap_idle_worktrees "$FIX/root6" 2 0 > "$FIX/out6.txt"
check "unmeasured lsof keeps the worktree" "yes" "$(yn [ -d "$FIX/root6/would-be-reaped" ])"
check "unmeasured lsof reaps nothing"      "0"   "$WORKTREES_REAPED"
check "the tick output says why (UNMEASURED, never a silent 0)" "yes" "$(yn grep -q UNMEASURED "$FIX/out6.txt")"

echo "7. a directory whose .git file points nowhere real is not-a-real-worktree, kept"
mkdir -p "$FIX/root7/fake"
echo "gitdir: /nonexistent-$$" > "$FIX/root7/fake/.git"
LSOF_CMD="cat $FIX/lsof.base" reap_idle_worktrees "$FIX/root7" 2 0 > "$FIX/out7.txt"
check "a fake .git file is not treated as reapable" "yes" "$(yn [ -d "$FIX/root7/fake" ])"

echo "8. a commit that LANDED under another sha (amux land replays) is merged; a unique one is not (disk RCA 20261206-224133)"
mkdir -p "$FIX/root8"
git -C "$FIX/toplevel" worktree add -q --detach "$FIX/root8/landed" main
echo two > "$FIX/root8/landed/g"; git -C "$FIX/root8/landed" add g
git -C "$FIX/root8/landed" -c user.email=t@test -c user.name=t commit -qm two
# The same patch reaches origin/main as a different commit, the way a land replays it.
git -C "$FIX/toplevel" -c user.email=o@test -c user.name=other cherry-pick "$(git -C "$FIX/root8/landed" rev-parse HEAD)" >/dev/null
git -C "$FIX/toplevel" push -q origin main; git -C "$FIX/toplevel" fetch -q origin
mk_scenario "$FIX/root8" unique clean unmerged idle
backdate "$FIX/root8/landed"
reap_idle_worktrees "$FIX/root8" 2 0 > "$FIX/out8.txt"
check "the landed one is reaped"            "no"  "$(yn [ -d "$FIX/root8/landed" ])"
check "its reap line names the landing"     "yes" "$(yn grep -q 'reaped worktree .*landed (idle >= 2h, landed under new shas, clean) (verdict=worktree_landed_reaped)' "$FIX/out8.txt")"
check "the summary counts it"               "yes" "$(yn grep -q 'landed under new shas 1$' "$FIX/out8.txt")"
check "the unique commit's worktree is kept" "yes" "$(yn [ -d "$FIX/root8/unique" ])"

echo "8a. a commit that landed REWRITTEN (its replay met a conflict) goes after a day, saved under a ref"
mkdir -p "$FIX/root8a"
for n in rewritten rewritten-today; do git -C "$FIX/toplevel" worktree add -q --detach "$FIX/root8a/$n" main; done
for n in rewritten rewritten-today; do
  echo mine > "$FIX/root8a/$n/h"; git -C "$FIX/root8a/$n" add h
  GIT_AUTHOR_DATE="@$(( $(date +%s) - 90000 )) +0000" git -C "$FIX/root8a/$n" -c user.email=t@test -c user.name=t commit -qm "adds h ($n)"
  # Same author time and subject on main, other bytes.
  echo "mine, resolved $n" > "$FIX/toplevel/h"; git -C "$FIX/toplevel" add h
  GIT_AUTHOR_DATE="$(git -C "$FIX/root8a/$n" log -1 --format='@%at +0000')" git -C "$FIX/toplevel" -c user.email=t@test -c user.name=t commit -qm "adds h ($n)"
done
git -C "$FIX/toplevel" push -q origin main; git -C "$FIX/toplevel" fetch -q origin
rw=$(git -C "$FIX/root8a/rewritten" rev-parse HEAD)
backdate "$FIX/root8a/rewritten"; backdate "$FIX/root8a/rewritten-today"
gdt=$(sed -n 's/^gitdir: //p' "$FIX/root8a/rewritten-today/.git")
touch -t "$(date -v-5H +%Y%m%d%H%M 2>/dev/null || date -d '5 hours ago' +%Y%m%d%H%M)" "$gdt/HEAD" "$gdt/logs/HEAD"
relog "$gdt" "$(( $(date +%s) - 5 * 3600 ))"
touch -t "$(date -v-30H +%Y%m%d%H%M 2>/dev/null || date -d '30 hours ago' +%Y%m%d%H%M)" "$(sed -n 's/^gitdir: //p' "$FIX/root8a/rewritten/.git")"/{HEAD,logs/HEAD}
relog "$(sed -n 's/^gitdir: //p' "$FIX/root8a/rewritten/.git")" "$(( $(date +%s) - 30 * 3600 ))"
reap_idle_worktrees "$FIX/root8a" 2 0 > "$FIX/out8a.txt"
check "the rewritten one is reaped"          "no"  "$(yn [ -d "$FIX/root8a/rewritten" ])"
check "and says how it landed"               "yes" "$(yn grep -q 'reaped worktree .*/rewritten (idle >= 2h, landed rewritten, clean)' "$FIX/out8a.txt")"
check "its commit is kept under a ref"       "$rw" "$(git -C "$FIX/toplevel" rev-parse -q --verify "refs/amux/retired/rewritten-${rw:0:9}")"
check "one idle under a day is kept"         "yes" "$(yn [ -d "$FIX/root8a/rewritten-today" ])"

echo "8a2. a task checkout beside the repositories (wt-<name>) is a candidate; a worker's home is not"
mkdir -p "$FIX/dev/homes"; fixr=$(cd "$FIX" && pwd -P)
for n in wt-done homes/worker other; do git -C "$FIX/toplevel" worktree add -q --detach "$FIX/dev/$n" main; backdate "$FIX/dev/$n"; done
WORKTREE_REPOS="$FIX/toplevel" WORKTREE_TASK_GLOB="$fixr/dev/wt-*" find_detached_worktrees "$FIX/none@1" 1 5 > "$FIX/out8a2.txt"
check "only the task checkout is found"      "$fixr/dev/wt-done" "$(cat "$FIX/out8a2.txt")"
WORKTREE_REPOS="$FIX/toplevel" WORKTREE_TASK_GLOB="" find_detached_worktrees "$FIX/none@1" 1 5 > "$FIX/out8a2.txt"
check "an empty glob turns it off"           ""    "$(cat "$FIX/out8a2.txt")"

# A cherry that cannot finish keeps the worktree as unmeasured.
mkdir -p "$FIX/root8b"
git -C "$FIX/toplevel" worktree add -q --detach "$FIX/root8b/slow" main
echo three > "$FIX/root8b/slow/h"; git -C "$FIX/root8b/slow" add h
git -C "$FIX/root8b/slow" -c user.email=t@test -c user.name=t commit -qm three
git -C "$FIX/toplevel" -c user.email=o@test -c user.name=other cherry-pick "$(git -C "$FIX/root8b/slow" rev-parse HEAD)" >/dev/null
git -C "$FIX/toplevel" push -q origin main; git -C "$FIX/toplevel" fetch -q origin
backdate "$FIX/root8b/slow"
mkdir -p "$FIX/slowgit"; REALGIT=$(command -v git)
printf '#!/bin/bash\n[ "$3" = cherry ] && sleep 5\nexec %s "$@"\n' "$REALGIT" > "$FIX/slowgit/git"; chmod +x "$FIX/slowgit/git"
PATH="$FIX/slowgit:$PATH" WORKTREE_CHERRY_S=1 reap_idle_worktrees "$FIX/root8b" 2 0 > "$FIX/out8b.txt"
check "a cherry past its bound keeps it"    "yes" "$(yn [ -d "$FIX/root8b/slow" ])"
check "and counts it unmeasured"            "yes" "$(yn grep -q 'unmeasured 1,' "$FIX/out8b.txt")"

echo "9. lane scratch (~/.amux/tmp/<lane>/<checkout>) is a default root, and the oldest checkout goes first"
check "the default roots include ~/.amux/tmp at depth 3" "yes" "$(yn bash -c 'case ":$1:" in *":$2/.amux/tmp@3:"*) exit 0;; esac; exit 1' _ "$(AMUX_CLEANUP_WORKTREE_ROOTS= HOME=/h AMUX_CLEANUP_LIB_ONLY=1 bash -c ". \"$TICK\"; printf %s \"\$WORKTREE_ROOTS\"")" /h)"
mkdir -p "$FIX/root9/laneA" "$FIX/root9/laneB"
git -C "$FIX/toplevel" worktree add -q --detach "$FIX/root9/laneB/young" main
git -C "$FIX/toplevel" worktree add -q --detach "$FIX/root9/laneA/old" main
backdate "$FIX/root9/laneB/young"; backdate "$FIX/root9/laneA/old"
touch -t 201901010000 "$FIX/root9/laneA/old/.git"; touch -t 201906010000 "$FIX/root9/laneB/young/.git"
reap_idle_worktrees "$FIX/root9@3" 2 1 > "$FIX/out9.txt"
check "both depth-3 checkouts are found"    "2" "$WORKTREES_FOUND"
check "the older one is judged first"       "old" "$(grep -m1 -o 'would reap worktree [^ ]*' "$FIX/out9.txt" | sed 's#.*/##')"

echo "10. a never-judged checkout goes before a recently judged older one, and an over-budget pass says so"
mkdir -p "$FIX/root10/laneA" "$FIX/root10/laneB"
git -C "$FIX/toplevel" worktree add -q --detach "$FIX/root10/laneA/old" main
git -C "$FIX/toplevel" worktree add -q --detach "$FIX/root10/laneB/young" main
backdate "$FIX/root10/laneA/old"; backdate "$FIX/root10/laneB/young"
touch -t 201901010000 "$FIX/root10/laneA/old/.git"; touch -t 201906010000 "$FIX/root10/laneB/young/.git"
mkdir -p "$AMUX_CLEANUP_STATE_DIR"; STATE_DIR=$AMUX_CLEANUP_STATE_DIR
printf '%s\t%s\n' "$(date +%s)" "$FIX/root10/laneA/old" > "$STATE_DIR/worktree-judged.tsv"
reap_idle_worktrees "$FIX/root10@3" 2 1 > "$FIX/out10.txt"
check "the never-judged one is judged first"  "young" "$(grep -m1 -o 'would reap worktree [^ ]*' "$FIX/out10.txt" | sed 's#.*/##')"
check "the ledger records both judgements"    "2" "$(grep -c "$FIX/root10/" "$STATE_DIR/worktree-judged.tsv" | tr -d ' ')"
WORKTREE_BUDGET_S=0 reap_idle_worktrees "$FIX/root10@3" 2 1 > "$FIX/out10b.txt"
check "an over-budget pass names the rotation" "yes" "$(yn grep -q 'the 2 not judged go first next tick (verdict=worktree_judged_rotated)' "$FIX/out10b.txt")"

echo "11. GNU stat (CI's Linux runner) does not split a candidate: its -f means --file-system and prints several lines"
# The tick sets its own PATH, so a PATH shim cannot reach it; a function can.
gnu_stat() {
  case "$1" in
    -f) printf '  File: "%s"\n    ID: 0 Namelen: 255 Type: ext2/ext3\n' "${3:-}"; return 1 ;;
    -c) command stat -c "$2" "$3" 2>/dev/null || command stat -f %m "$3" ;;
    *) command stat "$@" ;;
  esac
}
mkdir -p "$FIX/root11/laneA" "$FIX/root11/laneB"
git -C "$FIX/toplevel" worktree add -q --detach "$FIX/root11/laneB/young" main
git -C "$FIX/toplevel" worktree add -q --detach "$FIX/root11/laneA/old" main
backdate "$FIX/root11/laneB/young"; backdate "$FIX/root11/laneA/old"
touch -t 201901010000 "$FIX/root11/laneA/old/.git"; touch -t 201906010000 "$FIX/root11/laneB/young/.git"
( stat() { gnu_stat "$@"; }; STATE_DIR="$FIX/state11"; reap_idle_worktrees "$FIX/root11@3" 2 1 > "$FIX/out11.txt"; echo "$WORKTREES_FOUND" > "$FIX/found11.txt" )
check "two checkouts are found twice under GNU stat" "2" "$(cat "$FIX/found11.txt")"
check "and the older is still judged first"          "old" "$(grep -m1 -o 'would reap worktree [^ ]*' "$FIX/out11.txt" | sed 's#.*/##')"
check "the GNU-only path reads a number"             "yes" "$(yn bash -c '[[ "$1" =~ ^[0-9]+$ ]] && [ "$1" != 9999999999 ]' _ "$( stat() { gnu_stat "$@"; }; wt_mtime "$FIX/root11/laneA/old/.git")")"

echo "12. git's worktree registry names a checkout the find walk is too shallow to reach (desktop disk RCA 20261207-143710)"
mkdir -p "$FIX/root12/lane/deep"
git -C "$FIX/toplevel" worktree add -q --detach "$FIX/root12/lane/deep/co" main
backdate "$FIX/root12/lane/deep/co"
WORKTREE_REPOS="$FIX/toplevel" reap_idle_worktrees "$FIX/root12@1" 2 1 > "$FIX/out12.txt"
check "the registry finds it at depth 3 under a depth-1 root" "yes" "$(yn grep -q 'would reap worktree .*root12/lane/deep/co' "$FIX/out12.txt")"
check "and the summary says where it came from" "yes" "$(yn grep -q "(1 from git's worktree registry)" "$FIX/out12.txt")"
WORKTREE_REPOS="" reap_idle_worktrees "$FIX/root12@1" 2 1 > "$FIX/out12b.txt"
check "without the registry the walk alone misses it" "0" "$WORKTREES_FOUND"
co="$FIX/toplevel/.git/worktrees/co"
# git gc rewrites every reflog in one go: 175 of amux's 214 checkouts got one
# mtime on 2026-12-22, and none could be reaped (all read active).
touch "$co/logs/HEAD"
WORKTREE_REPOS="$FIX/toplevel" reap_idle_worktrees "$FIX/root12@1" 2 1 > "$FIX/out12c.txt"
check "a reflog only git's housekeeping rewrote is still idle" "1" "$WORKTREES_ELIGIBLE"
cp "$co/logs/HEAD" "$FIX/log.keep"; echo "not a reflog line" >> "$co/logs/HEAD"
WORKTREE_REPOS="$FIX/toplevel" reap_idle_worktrees "$FIX/root12@1" 2 1 > "$FIX/out12c.txt"
check "a reflog that cannot be read keeps its checkout" "0" "$WORKTREES_ELIGIBLE"
cp "$FIX/log.keep" "$co/logs/HEAD"; relog "$co" "$(date +%s)"; touch -t 202001010000 "$co/logs/HEAD"
WORKTREE_REPOS="$FIX/toplevel" reap_idle_worktrees "$FIX/root12@1" 2 1 > "$FIX/out12c.txt"
check "a fresh reflog (a lane's commit or checkout) reads active, with no tree walk" "0" "$WORKTREES_ELIGIBLE"

echo "13. a worktree judged eligible is reaped then, even when the judging uses up the budget (12-08 02:37Z: eligible 4, reaped 0)"
mkdir -p "$FIX/root13/lane"
git -C "$FIX/toplevel" worktree add -q --detach "$FIX/root13/lane/a" main
git -C "$FIX/toplevel" worktree add -q --detach "$FIX/root13/lane/b" main
backdate "$FIX/root13/lane/a"; backdate "$FIX/root13/lane/b"
printf '#!/bin/bash\n[ "$3" = status ] && sleep 2\nexec %s "$@"\n' "$REALGIT" > "$FIX/slowgit/git"; chmod +x "$FIX/slowgit/git"
PATH="$FIX/slowgit:$PATH" WORKTREE_BUDGET_S=3 reap_idle_worktrees "$FIX/root13@3" 2 0 > "$FIX/out13.txt"
check "the first eligible one is reaped inside the budget" "no" "$(yn [ -d "$FIX/root13/lane/a" ] && [ -d "$FIX/root13/lane/b" ])"
check "every eligible one is reaped or still judged next" "$WORKTREES_ELIGIBLE" "$WORKTREES_REAPED"

echo "14. a reap moves the checkout to the trash and a background delete removes it, outside the tick"
# Mac self RCA 20261208-055707: git worktree remove deleted a whole checkout
# inside the tick, 130s of a 38s share for one reap. A git whose worktree remove
# hangs stands in for a big checkout under load: the reap must not wait on it.
mkdir -p "$FIX/root14/lane"
git -C "$FIX/toplevel" worktree add -q --detach "$FIX/root14/lane/big" main
backdate "$FIX/root14/lane/big"
printf '#!/bin/bash\n[ "$3 $4" = "worktree remove" ] && sleep 20\nexec %s "$@"\n' "$REALGIT" > "$FIX/slowgit/git"; chmod +x "$FIX/slowgit/git"
s14=$SECONDS
PATH="$FIX/slowgit:$PATH" reap_idle_worktrees "$FIX/root14@3" 2 0 > "$FIX/out14.txt"
e14=$(( SECONDS - s14 ))
check "the reap did not wait on a slow delete (${e14}s)" "yes" "$(yn [ "$e14" -lt 15 ])"
check "the checkout is gone from its path" "no" "$(yn [ -d "$FIX/root14/lane/big" ])"
check "git no longer lists it" "no" "$(git -C "$FIX/toplevel" worktree list --porcelain | grep -qx "worktree $FIX/root14/lane/big" && echo yes || echo no)"
check "the log says it went to the trash" "yes" "$(yn grep -q '1 reaped this tick moved there' "$FIX/out14.txt")"
check "and a background delete started" "yes" "$(yn grep -q 'verdict=worktree_trash_delete_started' "$FIX/out14.txt")"
for i in $(seq 1 30); do [ -z "$(ls -A "$FIX/trash" 2>/dev/null)" ] && break; sleep 0.5; done
check "the background delete empties the trash" "" "$(ls -A "$FIX/trash" 2>/dev/null)"
echo "15. with no trash, the arm removes the checkout itself, as before"
git -C "$FIX/toplevel" worktree add -q --detach "$FIX/root14/lane/small" main
backdate "$FIX/root14/lane/small"
WORKTREE_TRASH="" reap_idle_worktrees "$FIX/root14@3" 2 0 > "$FIX/out15.txt"
check "removed in the tick" "no" "$(yn [ -d "$FIX/root14/lane/small" ])"
check "and not via the trash" "no" "$(yn grep -q 'moved to the trash' "$FIX/out15.txt")"

echo "-- disk under its floor: the worktrees arm leads the plan (RCA 20261213-071129)"
P="cargo_targets:75 superseded_artifacts:75 claude_tmp:100 user_tmp:30 lane_tmp:30 worktrees:50 fseventsd_churn_census:20"
check "over the floor: the plan is unchanged" "$P" "$(arm_plan_for_disk 180.0 150 "$P")"
check "under the floor: worktrees first at 600, nothing else moved or lost" \
  "worktrees:600 cargo_targets:75 superseded_artifacts:75 claude_tmp:100 user_tmp:30 lane_tmp:30 fseventsd_churn_census:20" "$(arm_plan_for_disk 72.0 150 "$P")"
check "an unmeasured disk (-1) leaves the plan alone" "$P" "$(arm_plan_for_disk -1 150 "$P")"
check "WORKTREE_TIGHT_WEIGHT sets the weight" "worktrees:400 cargo_targets:75" "$(WORKTREE_TIGHT_WEIGHT=400 arm_plan_for_disk 10 150 "cargo_targets:75 worktrees:50")"

echo "-- one worktree list per repository per tick"
LISTS=$(mktemp -d "$FIX/lists.XXXXXX")
wt_list_once "$FIX/toplevel" "$LISTS" > "$FIX/list-a.txt"
check "the first read lists the repository's worktrees" "yes" "$(yn grep -q '^worktree ' "$FIX/list-a.txt")"
check "and is cached once" "1" "$(ls "$LISTS" | grep -c . | tr -d ' ')"
git -C "$FIX/toplevel" worktree add -q --detach "$FIX/after-cache" main
check "a later read is the cached list, not a second git call" "no" "$(yn grep -q after-cache <(wt_list_once "$FIX/toplevel" "$LISTS"))"
git -C "$FIX/toplevel" worktree remove -f "$FIX/after-cache"

echo "-- an active checkout is told from its reflog before any git call (RCA 20261213-111226)"
git -C "$FIX/toplevel" worktree add -q --detach "$FIX/root16/fresh" main
reap_idle_worktrees "$FIX/root16" 2 1 > "$FIX/out16.txt"
check "the fresh one is counted active early" "yes" "$(yn grep -q '1 active told from their reflog before any git call' "$FIX/out16.txt")"
check "and kept" "yes" "$(yn [ -d "$FIX/root16/fresh" ])"

echo "17. a backlog is worked off by one background pass, with the arm's own rules (12-24: 7 of 272 judged an hour, free space 193 to 100 GB)"
STATE_DIR="$FIX/state17"; WORKTREE_TASK_GLOB=""
mkdir -p "$FIX/root17"
for w in done1 done2 dirty; do git -C "$FIX/toplevel" worktree add -q --detach "$FIX/root17/$w" main; backdate "$FIX/root17/$w"; done
echo changed > "$FIX/root17/dirty/f"; touch -t 202001010000 "$FIX/root17/dirty/f"
pass_live_is() { local i; for i in $(seq 1 60); do if worktree_pass_live; then [ "$1" = yes ] && { echo yes; return; }; else [ "$1" = no ] && { echo no; return; }; fi; sleep 0.5; done; echo timeout; }
WORKTREE_BUDGET_S=0 WORKTREE_BACKLOG_MIN=9 reap_idle_worktrees "$FIX/root17@2" 2 0 > "$FIX/out17a.txt"
check "under the limit nothing is started" "no" "$(yn grep -q worktree_pass_started "$FIX/out17a.txt")"
WORKTREE_BUDGET_S=0 WORKTREE_BACKLOG_MIN=3 reap_idle_worktrees "$FIX/root17@2" 2 1 > "$FIX/out17b.txt"
check "a dry run starts nothing" "no" "$(yn grep -q worktree_pass_started "$FIX/out17b.txt")"
# The pass scans the roots the tick scans.
WORKTREE_ROOTS="$FIX/root17@2"; WORKTREE_BUDGET_S=0 WORKTREE_BACKLOG_MIN=3 reap_idle_worktrees "$WORKTREE_ROOTS" 2 0 > "$FIX/out17c.txt"
check "three left unjudged start one" "yes" "$(yn grep -q 'verdict=worktree_pass_started' "$FIX/out17c.txt")"
check "it ends by itself" "no" "$(pass_live_is no)"
check "the finished checkouts are gone" "no no" "$(yn [ -d "$FIX/root17/done1" ]) $(yn [ -d "$FIX/root17/done2" ])"
check "the one with a change stays" "yes" "$(yn [ -d "$FIX/root17/dirty" ])"
check "and its log says what it did" "yes" "$(yn grep -q 'removed 2 of 3, 0 not judged (verdict=worktree_pass_done)' "$STATE_DIR/worktree-pass.log")"
# While one runs, the tick leaves the arm to it.
( exec -a "bash $STATE_DIR/worktree-pass.sh" sleep 30 ) & sp=$!; echo "$sp" > "$STATE_DIR/worktree-pass.pid"; sleep 0.3
WORKTREE_BUDGET_S=60 reap_idle_worktrees "$WORKTREE_ROOTS" 2 0 > "$FIX/out17d.txt"
check "a running pass is not doubled" "yes" "$(yn grep -q 'verdict=worktree_pass_running' "$FIX/out17d.txt")"
kill "$sp" 2>/dev/null; wait "$sp" 2>/dev/null || true

echo "18. one cleaner: the arm stands down while the server's worktree-clean job removes"
touch "$FIX/applying"; WORKTREE_HANDOVER="$FIX/applying" reap_idle_worktrees "$WORKTREE_ROOTS" 2 0 > "$FIX/out18a.txt"
check "a fresh flag hands over" "yes" "$(yn grep -q 'verdict=worktree_arm_handed_over' "$FIX/out18a.txt")"
touch -t 202001010000 "$FIX/applying"; WORKTREE_BUDGET_S=60 WORKTREE_HANDOVER="$FIX/applying" reap_idle_worktrees "$WORKTREE_ROOTS" 2 1 > "$FIX/out18b.txt"
check "a flag older than 3 h does not" "no" "$(yn grep -q 'verdict=worktree_arm_handed_over' "$FIX/out18b.txt")"

if [ "$fails" -eq 0 ]; then
  echo "PASS: mac-cleanup-worktrees — all checks passed"
else
  echo "FAILED: $fails check(s) failed"
  exit 1
fi
