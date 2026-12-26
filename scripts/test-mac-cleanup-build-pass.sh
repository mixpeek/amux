#!/usr/bin/env bash
# test-mac-cleanup-build-pass.sh: a cargo-target scan the tick has no time to finish
# goes to a detached pass of its own, under the arm's rules; nothing behind a link is
# deleted; and what the disk got back is said beside what du says.
#
# 2026-12-25 12:13: the arm's scan was cut at 21 s, found 4 shared targets, and never
# reached three idle ones under ~/Dev while free space fell to 37 GB. Fixtures only.
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
TICK="$HERE/mac-cleanup-tick.sh"
. "$HERE/mac-cleanup-test-env.sh"
FIX=$(mktemp -d "${TMPDIR:-/tmp}/bp.XXXXXX")
FIX=$(cd "$FIX" && pwd -P)
fails=0
check() { if [ "$2" = "$3" ]; then echo "  ok   $1"; else echo "  FAIL $1: expected '$2', got '$3'"; fails=$((fails+1)); fi; }
yn() { if "$@"; then echo yes; else echo no; fi; }
said() { grep -qE -- "$2" "$1"; }
R="$FIX/dev"; COLD="$FIX/bulk"
export AMUX_CLEANUP_SCOPE_FILE=/dev/null AMUX_CLEANUP_HEALTH_PROBES=off AMUX_CLEANUP_STATE_DIR="$FIX/state"
export AMUX_CLEANUP_TARGET_ROOTS="$FIX/empty@3:$R@8" AMUX_CLEANUP_TARGET_KEEP="$R/shared/target" AMUX_CLEANUP_BUILD_PASS_S=120
LS="$FIX/lsof"; printf '#!/bin/sh\necho "launchd 1 root cwd DIR 1,18 64 2 /"\ncat "%s/open" 2>/dev/null; exit 0\n' "$FIX" > "$LS"; chmod +x "$LS"
export AMUX_CLEANUP_LSOF_CMD="$LS"
# A stand-in df: free space is what the counter file says, 512 MB more after each delete.
printf '#!/bin/sh\nn=$(cat "%s/dfn" 2>/dev/null || echo 0); echo $((n+1)) > "%s/dfn"\necho H; echo "d 1 1 $((1000000 + n * 524288)) 1 /"\n' "$FIX" "$FIX" > "$FIX/df"; chmod +x "$FIX/df"
export FREE_KB_CMD="$FIX/df"
mkdir -p "$R" "$COLD" "$FIX/empty" "$FIX/bin" "$FIX/state"
AMUX_CLEANUP_LIB_ONLY=1 . "$TICK" >/dev/null
set +e
# The cells read exit codes the tick's functions return, so -e is off from here. A command
# that does not exist still ends the run: that is what -e is asked for (AF-561).
trap '[ $? -ne 127 ] || { echo "  FAIL a command this test calls does not exist (line $LINENO)"; exit 127; }' ERR
type build_pass_bg >/dev/null 2>&1 || { echo "  FAIL the tick has no background pass for its cargo targets arm"; exit 1; }
live=""; cleanup() { [ -z "$live" ] || kill "$live" 2>/dev/null; rm -rf -- "${FIX:?}"; }; trap cleanup EXIT
mk() { # <dir> [untagged]
  mkdir -p "$1/debug/deps"; echo '{}' > "$1/.rustc_info.json"
  [ "${2:-}" = untagged ] || printf 'Signature: 8a477f597d28d172789f06886806bc55\n' > "$1/CACHEDIR.TAG"
  dd if=/dev/zero of="$1/debug/deps/lib.rlib" bs=1024 count=2048 2>/dev/null
  find "$1" -exec touch -t 202601010000 {} +
}
fixtures() {
  mk "$R/wt-photos/target"; mk "$R/amux/.worktrees/spin/target"; mk "$R/copy/target" untagged
  mk "$R/shared/target"; mk "$R/active/target"; touch "$R/active/target/debug/deps/new.o"; mk "$R/open/target"
  echo "rustc 9 me txt REG 1,18 1 5 $R/open/target/debug/deps/lib.rlib" > "$FIX/open"
  mkdir -p "$R/notcargo/target/debug"; echo '{}' > "$R/notcargo/target/.rustc_info.json"; touch -t 202601010000 "$R/notcargo/target/.rustc_info.json"
  mk "$COLD/fold/target"; mkdir -p "$R/lane"; ln -sfn "$COLD/fold" "$R/lane/fold"
  mk "$COLD/whole"; mkdir -p "$R/lane2"; ln -sfn "$COLD/whole" "$R/lane2/target"
}
kept() { local d out=""; for d in "$R/shared/target" "$R/active/target" "$R/open/target" "$R/notcargo/target" "$COLD/fold/target/debug/deps/lib.rlib" "$COLD/whole/debug/deps/lib.rlib" "$R/lane/fold" "$R/lane2/target"; do
  [ -e "$d" ] || out="$out ${d#"$FIX"/}"; done; echo "gone:${out:- none}"; }
left() { local d out=""; for d in wt-photos amux/.worktrees/spin copy; do [ ! -e "$R/$d/target" ] || out="$out $d"; done; echo "left:${out:- none}"; }
ended() { local i; for i in $(seq 1 240); do bg_pass_live build || { echo yes; return; }; sleep 0.5; done; echo no; }

echo "1. a scan cut short starts one pass, which finds and removes what the tick never reached"
fixtures
printf '#!/bin/sh\ncase "$*" in *CACHEDIR.TAG*) sleep 20 ;; esac\nexec /usr/bin/find "$@"\n' > "$FIX/bin/find"; chmod +x "$FIX/bin/find"
OLDPATH=$PATH; PATH="$FIX/bin:$PATH"; TARGET_SCAN_S=2; reap_idle_cargo_targets "$TARGET_ROOTS" 24 0 > "$FIX/cut.txt"; PATH=$OLDPATH
check "the tick's own scan is cut and finds none of them"  "no left: wt-photos amux/.worktrees/spin copy" "$TARGET_SCAN_COMPLETE $(left)"
tgt_free=-1
build_pass_bg 24 1 > "$FIX/dry.txt"
( BUILD_PASS_S=0; build_pass_bg 24 0 ) > "$FIX/off.txt"
check "a dry run and the off switch start nothing"         no  "$(yn [ -e "$FIX/state/build-pass.pid" ])"
# Remembered paths that tiering has since moved behind a link, as on 2026-12-17.
printf '%s\n' "$R/lane/fold/target" "$R/lane2/target" > "$FIX/state/cargo-targets.known"
build_pass_bg 24 0 > "$FIX/start.txt"
check "otherwise one starts, and says so"                  yes "$(yn said "$FIX/start.txt" 'handed over at .*verdict=build_pass_started')"
check "it ends by itself"                                  yes "$(ended)"
check "the idle targets are gone, the untagged copy too"   "left: none" "$(left)"
check "shared, active, open, not-cargo and linked ones stay" "gone: none" "$(kept)"
check "its scan finished"                                  yes "$(yn said "$FIX/state/build-pass.log" 'under 2 root\(s\), scan complete=yes')"
check "both that a link leads to are named"                2   "$(grep -c 'verdict=target_behind_link_dropped' "$FIX/state/build-pass.log" | tr -d ' ')"
check "and dropped from the record"                        no  "$(yn grep -q lane "$FIX/state/cargo-targets.known")"
check "the result names both sizes: 6M by du, 1.5G by df"  yes "$(yn said "$FIX/state/build-pass.last" 'removed 3 of 6, 6M by du, free space \+1\.5G by df, 0 not judged, scan complete=yes; superseded files pruned 0 .* \(verdict=build_pass_done\)')"
check "the superseded step ran in it, before the scan"     yes "$(awk '/superseded artifacts:/{s=NR} /cargo targets: found/{c=NR} END{print (s && c && s<c) ? "yes" : "no"}' "$FIX/state/build-pass.log")"
bg_pass_report build > "$FIX/rep.txt"
check "the end of the tick repeats it"                     yes "$(yn said "$FIX/rep.txt" 'none running; last result: .*verdict=build_pass_done')"

echo "2. when it walks, and when lsof is silent"
TARGET_SCAN_S=30; reap_idle_cargo_targets "$TARGET_ROOTS" 24 0 > "$FIX/full.txt"
check "the arm's summary has no df figure when nothing went" no "$(yn said "$FIX/full.txt" 'by df')"
mk "$R/wt-photos/target"; mk "$R/unseen/target"
build_pass_bg 24 0 > /dev/null
check "a walk finished lately is not made again: the record is judged" "yes yes" "$(ended) $(yn said "$FIX/state/build-pass.last" 'scan complete=remembered')"
rm -f -- "${FIX:?}/state/build-scan.done"; build_pass_bg 24 0 > /dev/null
check "without one it walks again and finds the new one"   "yes left: none no" "$(ended) $(left) $(yn [ -e "$R/unseen/target" ])"
rm -f -- "${FIX:?}/state/build-scan.done"
# lsof silent: the pass removes nothing.
mk "$R/wt-photos/target"; printf '#!/bin/sh\nexit 0\n' > "$FIX/mute"; chmod +x "$FIX/mute"
( LSOF_CMD="$FIX/mute"; build_pass_bg 24 0 ) > /dev/null
check "with an lsof that says nothing the pass deletes nothing" "yes left: wt-photos yes" "$(ended) $(left) $(yn said "$FIX/state/build-pass.log" 'open handles UNMEASURED')"

echo "3. two scans at once do not lose each other's finds"
printf '%s\n' "$R/wt-photos/target" > "$FIX/state/cargo-targets.known"
# The slow find lets another writer record a target while this scan runs.
mk "$R/copy/target"; printf '#!/bin/sh\necho "%s" >> "%s"\nexit 0\n' "$R/copy/target" "$FIX/state/cargo-targets.known" > "$FIX/bin/find"
OLDPATH=$PATH; PATH="$FIX/bin:$PATH"; find_cargo_targets "$R" 8 20 > /dev/null; PATH=$OLDPATH
check "both targets are in the record"                     "yes yes" "$(yn grep -qx "$R/wt-photos/target" "$FIX/state/cargo-targets.known") $(yn grep -qx "$R/copy/target" "$FIX/state/cargo-targets.known")"

echo "3b. the pass looks level by level, over every root, and takes up where it was cut"
W="$FIX/walk"; mkdir -p "$W/a/deep/d1/d2/d3" "$W/b/x" "$W/a/node_modules/p"; mk "$W/b/x/target"; mk "$W/a/deep/d1/d2/d3/target"; mk "$W/a/node_modules/p/target"; mk "$W/b/x/target/debug/inner"; ln -s "$COLD/fold" "$W/a/link"
target_walk "$W/a@7:$W/b@7" 8 60 "$FIX/left" > "$FIX/w.txt"; rc=$?
check "it finds the shallow one first, then the deep one"  "0 $W/b/x/target/CACHEDIR.TAG $W/a/deep/d1/d2/d3/target/CACHEDIR.TAG" "$rc $(grep CACHEDIR "$FIX/w.txt" | tr '\n' ' ' | sed 's/ $//')"
check "a depth in the root is kept to"                     "0" "$(target_walk "$W/a@3" 8 60 "$FIX/left" | grep -c . | tr -d ' ')"
target_walk "$W/a@7:$W/b@7" 8 0 "$FIX/left" > "$FIX/w0.txt"; rc=$?
check "no time left: exit 4, and what was left is saved"   "4 2" "$rc $(grep -c . "$FIX/left" | tr -d ' ')"
git init -q "$W/b/repo"; git -C "$W/b/repo" -c user.email=t@t -c user.name=t commit -q --allow-empty -m a
mkdir -p "$W/b/n1/n2"; git -C "$W/b/repo" worktree add -q --detach "$W/b/n1/n2/co"; mk "$W/b/n1/n2/co/target"
WORKTREE_REPOS="$W/b/re*" target_walk "$W/b@7" 8 60 "$FIX/left" > "$FIX/w2.txt"
check "a checkout git has on record is looked into first"  "$W/b/n1/n2/co/target/CACHEDIR.TAG" "$(grep CACHEDIR "$FIX/w2.txt" | head -1)"
target_walk "$W/b@7" 8 60 "$FIX/left" > "$FIX/w3.txt"
check "control: without the record the shallow one is first" "$W/b/x/target/CACHEDIR.TAG" "$(grep CACHEDIR "$FIX/w3.txt" | head -1)"
printf '4\t3\t%s\n' "$W/a/deep/d1/d2/d3" > "$FIX/left"
target_walk "$W/b@1" 8 60 "$FIX/left" > "$FIX/w1.txt"
check "the saved part is taken up, and the file goes when all is done" "yes no" "$(yn grep -q "d3/target/CACHEDIR.TAG" "$FIX/w1.txt") $(yn [ -e "$FIX/left" ])"

echo "4. while it runs, the tick leaves the arm to it"
if [ "$(uname)" = Darwin ]; then
  ( exec -a "bash $FIX/state/build-pass.sh" sleep 300 ) & live=$!; echo "$live" > "$FIX/state/build-pass.pid"; sleep 0.3
  mkdir -p "$FIX/none"
  env AMUX_CLEANUP_LIB_ONLY=0 AMUX_CLEANUP_SQLITE_PS_CMD=true AMUX_CLEANUP_FSEVENTSD_CMD=true AMUX_CLEANUP_PURGE_CMD=true AMUX_CLEANUP_CHURN_ROOTS="$FIX/none" \
    AMUX_CLEANUP_VM_LIST_CMD=true AMUX_CLEANUP_VM_IMAGE_PRUNE=0 AMUX_CLEANUP_SESSIONS_CMD=false AMUX_CLEANUP_DD_PID_CMD=true AMUX_CLEANUP_STALE_PS_CMD=true \
    AMUX_CLEANUP_SNAP_LIST_CMD=true AMUX_CLEANUP_THIN_CMD=true AMUX_CLEANUP_COMPUTER_CMD=true AMUX_CLEANUP_AGENTS="" AMUX_CLEANUP_REPORT_GB=99999 \
    AMUX_CLEANUP_HISTORY_CMD=true AMUX_CLEANUP_CARD_CMD=true AMUX_CLEANUP_OPEN_WRITERS_CMD=false AMUX_CLEANUP_RECLAIM_TRIGGER_CMD="echo 204" \
    AMUX_CLEANUP_ESCALATE_CMD=true AMUX_CLEANUP_DISK_FLOOR_GB=0 AMUX_CLEANUP_CLAUDE_TMP_ROOT="$FIX/none" AMUX_CLEANUP_LANE_TMP_ROOT="$FIX/none" \
    AMUX_CLEANUP_USER_TMP=0 bash "$TICK" > "$FIX/tick.txt" 2>&1
  check "it is not doubled and the target stays"           "yes no yes" "$(yn said "$FIX/tick.txt" 'cargo targets and superseded artifacts: left to the background pass .*verdict=build_pass_running') $(yn said "$FIX/tick.txt" 'verdict=build_pass_started') $(yn [ -d "$R/wt-photos/target" ])"
  check "nor is the superseded step run in the tick"       no  "$(yn said "$FIX/tick.txt" 'superseded artifacts: (targets|disk|off)')"
  check "the summary carries its last result"              yes "$(yn said "$FIX/tick.txt" 'build pass: running now .*last result: .*build pass: done')"
  kill "$live" 2>/dev/null; wait "$live" 2>/dev/null; live=""
else
  echo "  skip the whole-tick cell (the tick's other probes are macOS commands): not run on $(uname)"
fi

if [ "$fails" -eq 0 ]; then echo "PASS: mac-cleanup-build-pass: all checks passed"; exit 0; fi
for f in cut.txt start.txt full.txt over.txt state/build-pass.last state/build-pass.log tick.txt; do echo "--- $f"; tail -8 "$FIX/$f" 2>/dev/null | cut -c1-600; done
echo "mac-cleanup-build-pass: $fails check(s) FAILED"; exit 1
