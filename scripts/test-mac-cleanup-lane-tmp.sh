#!/usr/bin/env bash
# test-mac-cleanup-lane-tmp.sh: the cleanup tick's reap_lane_tmp removes
# ~/.amux/tmp/<worker>/<entry> only when nothing inside changed past the floor
# and no process works inside it (2026-10-04: 101 GB idle in lane TMPDIRs),
# and never an entry a live schedule names or a small file (2026-10-06).
set -uo pipefail
. "$(dirname "$0")/mac-cleanup-test-env.sh"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
T="$(mktemp -d "${TMPDIR:-/tmp}/lt.XXXXXX")"; R="$T/root"
mkdir -p "$R/lane1/oldidle/sub" "$R/lane1/fresh" "$R/lane1/oldtopfreshinside/deep" "$R/lane2/inuse" "$R/lane4/scheddir"
# gs12-data, 2026-10-06: a schedule's script and a small kubeconfig, both old.
echo 'echo hi' > "$R/lane4/sched.sh"; echo 'apiVersion: v1' > "$R/lane4/kc"
head -c 2000000 /dev/zero > "$R/lane4/big.bin"
echo x > "$R/lane4/scheddir/run.sh"
touch -t 202609300000 "$R/lane4/sched.sh" "$R/lane4/kc" "$R/lane4/big.bin" "$R/lane4/scheddir/run.sh" "$R/lane4/scheddir"
DB="$T/amux.db"
sqlite3 "$DB" "CREATE TABLE schedules (id TEXT, command TEXT, enabled INTEGER, deleted INTEGER, when_check TEXT);
  INSERT INTO schedules (id, command, enabled, deleted, when_check) VALUES ('S4', 'report it', 1, NULL, 'bash ~/.amux/tmp/lane4/whendir/check.sh');
  INSERT INTO schedules (id, command, enabled, deleted) VALUES ('S1', 'bash ~/.amux/tmp/lane4/sched.sh >> ~/.amux/tmp/lane4/out.jsonl 2>&1', 1, NULL);
  INSERT INTO schedules (id, command, enabled, deleted) VALUES ('S2', 'cd \$HOME/.amux/tmp/lane4/scheddir; ./run.sh', 1, NULL);
  INSERT INTO schedules (id, command, enabled, deleted) VALUES ('S3', 'bash ~/.amux/tmp/lane1/oldidle/x.sh', 0, NULL);"
export LANE_TMP_SCHED_DB="$DB"
# A check an enabled schedule runs first, in a big old folder.
mkdir -p "$R/lane4/whendir"; head -c 2000000 /dev/zero > "$R/lane4/whendir/data"; echo 'exit 0' > "$R/lane4/whendir/check.sh"
touch -t 202609300000 "$R/lane4/whendir"/* "$R/lane4/whendir"
# Tiering's link to a folder it moved to the cold drive, and a lane's own old link.
mkdir -p "$T/cold/tier/ro" "$T/elsewhere" "$R/lane9"; head -c 2000000 /dev/zero > "$T/cold/tier/ro/f"; head -c 2000000 /dev/zero > "$T/elsewhere/f"
ln -s "$T/cold/tier/ro" "$R/lane9/ro"; ln -s "$T/elsewhere" "$R/lane9/ownlink"
touch -h -t 202609300000 "$R/lane9/ro" "$R/lane9/ownlink"; touch -t 202609300000 "$T/cold/tier/ro/f" "$T/elsewhere/f"
printf '{\n  "cold_root": "%s",\n  "folders": []\n}\n' "$T/cold/tier" > "$T/tiering.json"
export LANE_TMP_TIERING="$T/tiering.json"
# A cell with STATE_DIR tells lanes about held entries; never a real amux send.
export LANE_TMP_NOTICE_CMD="true TARGET FILE"
# The cells below use a few small files to stand for idle build output, so they
# pin the directory keep at 1.5 MB; the lane7 cell checks the 64 MB default.
export LANE_TMP_KEEP_DIR_KB=1500
# Reapable content is BIG: a build artifact. A directory of a few small files
# is now kept (next cell), so a one-byte file no longer stands for "idle junk".
head -c 2000000 /dev/zero > "$R/lane1/oldidle/sub/f"; echo y > "$R/lane1/oldtopfreshinside/deep/new"
# mxp-gs12, 2026-10-17: a manual gate a production promote waits on, in a dir.
mkdir -p "$R/lane6/mvs-drill"; echo ok > "$R/lane6/mvs-drill/standby_ok"; echo 'echo go' > "$R/lane6/mvs-drill/promote.sh"
touch -t 202609300000 "$R/lane6/mvs-drill/standby_ok" "$R/lane6/mvs-drill/promote.sh" "$R/lane6/mvs-drill"
# Many small files is a dependency or build tree, not a gate: still reaped.
mkdir -p "$R/lane6/many"; for i in $(seq 1 80); do echo $i > "$R/lane6/many/f$i"; done
touch -t 202609300000 "$R/lane6/many"/* "$R/lane6/many"
touch -t 202609300000 "$R/lane1/oldidle/sub/f" "$R/lane1/oldidle/sub" "$R/lane1/oldidle" "$R/lane1/oldtopfreshinside" "$R/lane2/inuse"
# The holder lives until the end of the test, which kills it: a run takes 22s
# on a quiet Mac and 53s on a loaded one, and a 30s holder ended mid-run and
# failed the in-use checks (the pre-push of 519c18cf1).
(cd "$R/lane2/inuse" && exec sleep 600) & holder=$!
trap 'kill "$holder" 2>/dev/null' EXIT
sleep 1
F="$(mktemp "${TMPDIR:-/tmp}/ltf.XXXXXX")"
sed -n '/^reap_lane_tmp() {/,/^}/p' "$ROOT/scripts/mac-cleanup-tick.sh" > "$F"
fail=0
[ -s "$F" ] || { echo "FAIL reap_lane_tmp is not in the tick"; exit 1; }
out="$(LANE_TMP_ROOT="$R" LANE_TMP_IDLE_MIN=1440 bash -c ". '$F'; reap_lane_tmp 0")"
[ ! -e "$R/lane1/oldidle" ] && echo "ok   an entry with nothing changed in a day is removed" || { echo "FAIL old idle entry kept"; fail=1; }
[ -d "$R/lane1/fresh" ] && echo "ok   a fresh entry is kept" || { echo "FAIL fresh entry removed"; fail=1; }
[ -d "$R/lane1/oldtopfreshinside" ] && echo "ok   an old directory with a fresh file deep inside is kept" || { echo "FAIL in-use cargo-style dir removed"; fail=1; }
[ -d "$R/lane2/inuse" ] && echo "ok   an old entry a process works in is kept" || { echo "FAIL cwd entry removed"; fail=1; }
printf '%s' "$out" | grep -q 'lane tmp: removed 4 entries' && echo "ok   the tick logs the count" || { echo "FAIL log: $out"; fail=1; }
[ -f "$R/lane6/mvs-drill/standby_ok" ] && echo "ok   a directory of a few small files (a manual gate) is kept" || { echo "FAIL small gate dir reaped"; fail=1; }
[ ! -e "$R/lane6/many" ] && echo "ok   a directory of many small files is still reaped" || { echo "FAIL many-small-files dir kept"; fail=1; }
printf '%s' "$out" | grep -q '1 small dir(s)' && echo "ok   kept small dirs are counted in the log" || { echo "FAIL small dir count: $out"; fail=1; }
[ -f "$R/lane4/sched.sh" ] && [ -d "$R/lane4/scheddir" ] && echo "ok   entries an enabled schedule names are kept (~ and \$HOME forms)" || { echo "FAIL a schedule's file was reaped"; fail=1; }
[ -f "$R/lane4/whendir/check.sh" ] && echo "ok   a folder an enabled schedule's when check is in is kept" || { echo "FAIL a when check's folder was reaped"; fail=1; }
[ -L "$R/lane9/ro" ] && printf '%s' "$out" | grep -q '1 moved to the cold drive (verdict=lane_tmp_cold_link_kept)' && echo "ok   tiering's link to a cold folder is kept and counted" || { echo "FAIL cold link reaped: $out"; fail=1; }
[ ! -L "$R/lane9/ownlink" ] && echo "ok   a lane's own old link is still reaped" || { echo "FAIL own link kept"; fail=1; }
[ -f "$R/lane4/kc" ] && echo "ok   a small old file is kept" || { echo "FAIL small file reaped"; fail=1; }
[ ! -e "$R/lane4/big.bin" ] && echo "ok   a large old file is still reaped" || { echo "FAIL large idle file kept"; fail=1; }
printf '%s' "$out" | grep -q 'kept 3 named by an enabled schedule, 1 small file' && echo "ok   the keeps are counted in the log" || { echo "FAIL keep counts: $out"; fail=1; }
# 2026-11-16: S1-investigation results, a few files over 1 MB in a 9-12 MB dir,
# were reaped. With the default keep they stay; a dir past 64 MB still goes.
mkdir -p "$R/lane7/s1-blast" "$R/lane7/extract"
head -c 3000000 /dev/urandom > "$R/lane7/s1-blast/annotated.json"; head -c 3000000 /dev/urandom > "$R/lane7/s1-blast/api-view.jsonl"
head -c 70000000 /dev/zero > "$R/lane7/extract/blob"
touch -t 202609300000 "$R/lane7/s1-blast"/* "$R/lane7/s1-blast" "$R/lane7/extract/blob" "$R/lane7/extract"
out7="$(env -u LANE_TMP_KEEP_DIR_KB LANE_TMP_ROOT="$R" LANE_TMP_IDLE_MIN=1440 bash -c ". '$F'; reap_lane_tmp 0")"
[ -f "$R/lane7/s1-blast/annotated.json" ] && echo "ok   a few results files over 1 MB in a small dir are kept" || { echo "FAIL results dir reaped: $out7"; fail=1; }
[ ! -e "$R/lane7/extract" ] && echo "ok   a dir past 64 MB is still reaped" || { echo "FAIL big extract kept"; fail=1; }
printf '%s' "$out7" | grep -q 'under 65536K in all' && echo "ok   the log states the directory keep" || { echo "FAIL keep wording: $out7"; fail=1; }
# mxp-decomp, 2026-12-05: data only READ (matrix-data) and a venv run between
# runs looked idle. An entry a process has a file open in, or names in its
# arguments, is kept; the same entry with neither is still reaped.
mkdir -p "$R/lane8/readonly" "$R/lane8/venv" "$R/lane8/idle"
for d in readonly venv idle; do head -c 2000000 /dev/zero > "$R/lane8/$d/blob"; touch -t 202609300000 "$R/lane8/$d/blob" "$R/lane8/$d"; done
( exec 3< "$R/lane8/readonly/blob"; exec sleep 600 ) >/dev/null 2>&1 & rdr=$!
perl -e 'sleep 600' "$R/lane8/venv/bin/python" >/dev/null 2>&1 & arg=$!
trap 'kill "$holder" "$rdr" "$arg" 2>/dev/null' EXIT
sleep 1
out8="$(LANE_TMP_ROOT="$R" LANE_TMP_IDLE_MIN=1440 bash -c ". '$F'; reap_lane_tmp 0")"
[ -d "$R/lane8/readonly" ] && echo "ok   an idle entry a process holds a file open in is kept" || { echo "FAIL open-file entry reaped: $out8"; fail=1; }
[ -d "$R/lane8/venv" ] && echo "ok   an idle entry a running command names is kept" || { echo "FAIL argv-named entry reaped: $out8"; fail=1; }
[ ! -e "$R/lane8/idle" ] && echo "ok   the same entry with neither is reaped" || { echo "FAIL idle lane8 kept"; fail=1; }
printf '%s' "$out8" | grep -q '2 open or named by a running process' && echo "ok   the in-use keeps are counted" || { echo "FAIL in-use count: $out8"; fail=1; }
kill "$rdr" "$arg" 2>/dev/null
mkdir -p "$R/lane5/old"; touch -t 202609300000 "$R/lane5/old"
# DESKT-95: lsof that cannot run must remove NOTHING. An empty in-use list used
# to read as "nothing is in use" and lane2/inuse was deleted.
outn="$(LANE_TMP_ROOT="$R" LANE_TMP_IDLE_MIN=1440 AMUX_CLEANUP_LSOF_BIN=/nonexistent/lsof bash -c ". '$F'; reap_lane_tmp 0")"
[ -d "$R/lane5/old" ] && [ -d "$R/lane2/inuse" ] && printf '%s' "$outn" | grep -q 'lane_tmp_cwd_unmeasured' && echo "ok   with no lsof nothing is removed, and it says so" || { echo "FAIL no-lsof: $outn"; fail=1; }
out3="$(LANE_TMP_SCHED_DB="$T/missing.db" LANE_TMP_ROOT="$R" LANE_TMP_IDLE_MIN=1440 bash -c ". '$F'; reap_lane_tmp 0")"
[ -d "$R/lane5/old" ] && printf '%s' "$out3" | grep -q 'lane_tmp_schedules_unmeasured' && echo "ok   unreadable schedules reap nothing and say so" || { echo "FAIL unreadable schedules: $out3"; fail=1; }
mkdir -p "$R/lane3/a" "$R/lane3/b" "$R/lane3/c"; touch -t 202609300000 "$R/lane3/a" "$R/lane3/b" "$R/lane3/c"
out2="$(LANE_TMP_ROOT="$R" LANE_TMP_IDLE_MIN=1440 LANE_TMP_MAX=2 bash -c ". '$F'; reap_lane_tmp 0")"
left=$(ls "$R/lane3" | wc -l | tr -d ' ')
[ "$left" = 1 ] && printf '%s' "$out2" | grep -q 'capped at 2' && echo "ok   a pass removes at most LANE_TMP_MAX entries and says it was capped" || { echo "FAIL cap: left=$left out=$out2"; fail=1; }
grep -q 'AMUX_CLEANUP_LANE_TMP=0' "$ROOT/scripts/test-mac-cleanup-tick.sh" && echo "ok   the full-tick test never reaps the live lane temp dirs" || { echo "FAIL full-tick test does not disable the lane reaper"; fail=1; }
# 2026-10-14: an unbounded find over a lane's 23 build checkouts ran the whole
# tick past the scheduler's 600s kill, six ticks in a row. A `find` stub that is
# slow for chosen entries stands in for a huge tree under load.
# macOS checks every newly written executable the first time it runs, and on
# this host that check took 0.5-60s under load (measured 12-12, a two-line sh
# script). The cells below time their stubs against 1-10s budgets, so a stub's
# first exec landing inside a cell failed it on main for a reason the tick never
# saw. warm runs each stub once, untimed, as soon as it is written, and says so
# when the check was slow.
warm() {
  local f t0 dt
  for f in "$@"; do
    t0=$SECONDS; perl -e 'alarm shift; exec @ARGV' 180 "$f" --amux-warm </dev/null >/dev/null 2>&1 || true
    dt=$(( SECONDS - t0 )); [ "$dt" -ge 2 ] && echo "note: macOS first-exec check held $(basename "$f") for ${dt}s before it ran (verdict=test_stub_first_exec_slow)"
  done
  return 0
}
STUB="$T/stub"; mkdir -p "$STUB"
cat > "$STUB/find" <<'SH'
#!/bin/bash
# Its own stdout is not the pipe: a find killed at its alarm ends the read, as a real one does.
case "$*" in *SLOW*) sleep "${SLOW_FIND_S:-5}" </dev/null >/dev/null 2>&1 ;; esac
exec /usr/bin/find "$@"
SH
chmod +x "$STUB/find"; warm "$STUB/find"
R6="$T/root6"; mkdir -p "$R6/lane/aSLOW" "$R6/lane/bold"; touch -t 202609300000 "$R6/lane/aSLOW" "$R6/lane/bold"
out6="$(PATH="$STUB:$PATH" LANE_TMP_ROOT="$R6" LANE_TMP_IDLE_MIN=1440 LANE_TMP_WALK_S=1 bash -c ". '$F'; reap_lane_tmp 0")"
[ -d "$R6/lane/aSLOW" ] && echo "ok   an entry whose idle walk runs past the walk limit is kept" || { echo "FAIL a slow-walk entry was removed"; fail=1; }
[ ! -e "$R6/lane/bold" ] && echo "ok   and the pass goes on to judge the next entry" || { echo "FAIL the pass stopped at the slow entry: $out6"; fail=1; }
printf '%s' "$out6" | grep -q 'kept 1 whose idle walk ran past 1s' && echo "ok   the unknown entry is counted in the log" || { echo "FAIL unknown count: $out6"; fail=1; }
# A 10s step floor: these cells test where the pass stops and resumes, not
# timing, and with the 5s default two 2s stubbed finds under a loaded pre-push
# (12 suites at once, load 22-28) ran out of floor and kept the entry (12-08).
R7="$T/root7"; ST7="$T/state7"; mkdir -p "$R7/lane/aSLOW" "$R7/lane/bSLOW" "$R7/lane/cSLOW"
touch -t 202609300000 "$R7/lane/aSLOW" "$R7/lane/bSLOW" "$R7/lane/cSLOW"
out7="$(PATH="$STUB:$PATH" SLOW_FIND_S=2 LANE_TMP_STEP_MIN_S=10 STATE_DIR="$ST7" LANE_TMP_ROOT="$R7" LANE_TMP_IDLE_MIN=1440 LANE_TMP_WALK_S=10 LANE_TMP_BUDGET_S=1 bash -c ". '$F'; reap_lane_tmp 0")"
[ ! -e "$R7/lane/aSLOW" ] && [ -d "$R7/lane/bSLOW" ] && [ -d "$R7/lane/cSLOW" ] && echo "ok   a pass stops judging once its budget is spent" || { echo "FAIL budget: $(ls "$R7/lane" | tr '\n' ' ') $out7"; fail=1; }
printf '%s' "$out7" | grep -q '2 not reached inside the 1s budget, the next tick starts at lane/bSLOW' && echo "ok   and says where the next tick resumes" || { echo "FAIL budget log: $out7"; fail=1; }
mkdir -p "$R7/lane/0first"; touch -t 202609300000 "$R7/lane/0first"
PATH="$STUB:$PATH" SLOW_FIND_S=2 LANE_TMP_STEP_MIN_S=10 STATE_DIR="$ST7" LANE_TMP_ROOT="$R7" LANE_TMP_IDLE_MIN=1440 LANE_TMP_WALK_S=10 LANE_TMP_BUDGET_S=1 bash -c ". '$F'; reap_lane_tmp 0" >/dev/null
[ ! -e "$R7/lane/bSLOW" ] && [ -d "$R7/lane/0first" ] && echo "ok   the next pass resumes at the cursor, ahead of an earlier entry" || { echo "FAIL cursor: $(ls "$R7/lane" | tr '\n' ' ')"; fail=1; }
# Mac self RCA 20261130-140620: once the budget was spent, each step of the
# entry in progress still got a 5s floor, so one slow entry ran the arm 51-63s
# of a 21-27s share. Its steps now share ONE floor from when the entry began.
# dSLOW's two finds take 4s each: the old pass spent 8s+ on it, now about 5s.
R7b="$T/root7b"; ST7b="$T/state7b"; mkdir -p "$R7b/lane/dSLOW/x"; head -c 2000000 /dev/zero > "$R7b/lane/dSLOW/x/big"
touch -t 202609300000 "$R7b/lane/dSLOW/x/big" "$R7b/lane/dSLOW/x" "$R7b/lane/dSLOW"
# The timing is the step floor's, so a stub lsof keeps the full open-file scan
# (about 1s on a busy Mac) out of it.
printf '#!/bin/sh\nprintf "p1\\nn/\\n"\n' > "$T/fast-lsof"; chmod +x "$T/fast-lsof"; warm "$T/fast-lsof"
s7b=$SECONDS
out7b="$(LSOF_BIN="$T/fast-lsof" PATH="$STUB:$PATH" SLOW_FIND_S=4 STATE_DIR="$ST7b" LANE_TMP_ROOT="$R7b" LANE_TMP_IDLE_MIN=1440 LANE_TMP_WALK_S=10 LANE_TMP_BUDGET_S=1 LANE_TMP_STEP_MIN_S=5 bash -c ". '$F'; reap_lane_tmp 0")"
e7b=$(( SECONDS - s7b ))
# Under 10s, which is two 5s floors: one floor per step would take at least
# that long. The old bound of 6s left 1s for a loaded host and failed a
# pre-push at 7s on 12-12 (load ~30) with the code working.
[ "$e7b" -lt 10 ] && echo "ok   past its budget, the entry in progress gets one step floor in all, not one per step (${e7b}s)" || { echo "FAIL step floor: ${e7b}s for one slow entry; $(printf '%s' "$out7b" | tail -1 | cut -c1-200)"; fail=1; }
# backend, 2026-11-03: hand labels beside big embeddings were removed with only
# a count logged. Each removal names its path, size and floor, in the output
# and in a ledger; a .amux-keep file at an entry's top keeps the entry.
R8="$T/root8"; ST8="$T/state8"; mkdir -p "$R8/w/evalset2" "$R8/w/scratchbuild"
echo '[]' > "$R8/w/evalset2/labelled.json"; head -c 2000000 /dev/zero > "$R8/w/evalset2/emb.npz"; : > "$R8/w/evalset2/.amux-keep"
head -c 2000000 /dev/zero > "$R8/w/scratchbuild/out.o"
touch -t 202609300000 "$R8/w/evalset2"/* "$R8/w/evalset2/.amux-keep" "$R8/w/evalset2" "$R8/w/scratchbuild/out.o" "$R8/w/scratchbuild"
outd="$(STATE_DIR="$ST8" LANE_TMP_ROOT="$R8" LANE_TMP_IDLE_MIN=1440 bash -c ". '$F'; reap_lane_tmp 1")"
printf '%s' "$outd" | grep -qF "lane tmp would remove $R8/w/scratchbuild (1M" && [ -d "$R8/w/scratchbuild" ] && [ ! -s "$ST8/lane-tmp-removed.log" ] && echo "ok   a dry run names each entry it would remove and touches nothing" || { echo "FAIL dry run: $outd"; fail=1; }
out8="$(STATE_DIR="$ST8" LANE_TMP_ROOT="$R8" LANE_TMP_IDLE_MIN=1440 bash -c ". '$F'; reap_lane_tmp 0")"
[ -f "$R8/w/evalset2/labelled.json" ] && printf '%s' "$out8" | grep -q '1 marked .amux-keep' && echo "ok   a directory marked .amux-keep is kept and counted" || { echo "FAIL keep marker: $out8"; fail=1; }
[ ! -e "$R8/w/scratchbuild" ] && printf '%s' "$out8" | grep -qF "lane tmp held $R8/w/scratchbuild at $R8/.held/w/scratchbuild." && printf '%s' "$out8" | grep -qF "(1M, nothing changed in 1440 min; deleted after 48 h) (verdict=lane_tmp_entry_held)" && echo "ok   each removal is logged with its path, size and floor" || { echo "FAIL per-entry line: $out8"; fail=1; }
grep -qF "$(printf 'w/scratchbuild\t')" "$ST8/lane-tmp-removed.log" 2>/dev/null && ! grep -q evalset2 "$ST8/lane-tmp-removed.log" && echo "ok   and appended to the removal ledger" || { echo "FAIL ledger: $(cat "$ST8/lane-tmp-removed.log" 2>&1)"; fail=1; }
# amux, 2026-11-12: a worktree with a tested, uncommitted fix idled past the
# floor and was removed. A checkout with edited tracked files or commits on no
# remote is kept and named; a clean checkout of pushed commits still goes.
R9="$T/root9"; mkdir -p "$R9/w"
# The CI runner has no git identity, so without one the seed commit fails and
# root9 stays empty: the gate's only reds on 8eefef59f, 4b22ba9c4, 2857482b7.
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@t GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@t
git init -q "$T/seed9" && git -C "$T/seed9" commit -q --allow-empty -m base && git clone -q --bare "$T/seed9" "$T/origin9"
for d in dirty ahead clean; do git clone -q "$T/origin9" "$R9/w/$d"; head -c 2000000 /dev/zero > "$R9/w/$d/big.bin"; done
git -C "$R9/w/dirty" add big.bin && git -C "$R9/w/dirty" commit -q -m big && git -C "$R9/w/dirty" push -q origin HEAD 2>/dev/null
echo edit >> "$R9/w/dirty/big.bin"
git -C "$R9/w/ahead" add big.bin && git -C "$R9/w/ahead" commit -q -m local
find "$R9/w" -exec touch -t 202609300000 {} +
out9="$(LANE_TMP_ROOT="$R9" LANE_TMP_IDLE_MIN=1440 bash -c ". '$F'; reap_lane_tmp 0")"
[ -d "$R9/w/dirty" ] && printf '%s' "$out9" | grep -qF "lane tmp kept $R9/w/dirty: a git checkout with unsaved work (uncommitted changes) (verdict=lane_tmp_unsaved_work_kept)" && echo "ok   a checkout with uncommitted changes is kept and named" || { echo "FAIL dirty checkout: $out9"; fail=1; }
[ -d "$R9/w/ahead" ] && printf '%s' "$out9" | grep -qF "(commits on no remote)" && echo "ok   a checkout with commits on no remote is kept" || { echo "FAIL unpushed checkout: $out9"; fail=1; }
[ ! -e "$R9/w/clean" ] && printf '%s' "$out9" | grep -q '2 git checkout(s) with unsaved work' && echo "ok   a clean checkout of pushed commits is still reaped, and the kept ones counted" || { echo "FAIL clean checkout: $out9"; fail=1; }
# mixpeek-research, 2026-11-15: a 1.3 GB read-only cache was removed three
# times; reads change no mtime. An idle entry at or over LANE_TMP_NOTICE_KB is
# given notice first, its lane is told, and it goes only after the notice.
R10="$T/root10"; ST10="$T/state10"; SENT="$T/sent10"; mkdir -p "$R10/lab/cache" "$R10/lab/build" "$R10/lab/live" "$SENT"
head -c 2000000 /dev/zero > "$R10/lab/cache/sim.bin"; head -c 1300000 /dev/zero > "$R10/lab/build/o.bin"; head -c 2000000 /dev/zero > "$R10/lab/live/w.bin"
find "$R10" -exec touch -t 202609300000 {} +
rec="cp FILE $SENT/TARGET.\$\$.msg"
tick10() { LANE_TMP_KEEP_DIR_KB=1000 LANE_TMP_ROOT="$R10" LANE_TMP_IDLE_MIN=1440 STATE_DIR="$ST10" LANE_TMP_NOTICE_KB=1500 LANE_TMP_NOTICE_CMD="$rec" "$@" bash -c ". '$F'; reap_lane_tmp 0"; }
o1="$(tick10)"
[ -d "$R10/lab/cache" ] && [ -d "$R10/lab/live" ] && printf '%s' "$o1" | grep -qF "lane tmp gave notice for $R10/lab/cache (1M): removed after 360 min if still idle (verdict=lane_tmp_notice_given)" \
  && echo "ok   a large idle entry is given notice, not removed" || { echo "FAIL notice: $o1"; fail=1; }
[ ! -e "$R10/lab/build" ] && echo "ok   an idle entry under the notice size is removed at once" || { echo "FAIL small entry kept: $o1"; fail=1; }
m1=$(cat "$SENT"/lab.*.msg 2>/dev/null)
[ "$(ls "$SENT" | wc -l | tr -d ' ')" = 1 ] && printf '%s' "$m1" | grep -qF -- "- $R10/lab/cache (1M" && printf '%s' "$m1" | grep -qF -- "- $R10/lab/live (1M" && printf '%s' "$m1" | grep -qF '.amux-keep' \
  && printf '%s' "$m1" | grep -qF -- "- $R10/lab/build (1M) is now $R10/.held/lab/build." \
  && printf '%s' "$o1" | grep -qF 'lane tmp told lab about 2 entr(ies) and 1 held entr(ies) (verdict=lane_tmp_notice_sent)' && echo "ok   the lane gets one message naming each entry, where the held one went, and how to keep them" || { echo "FAIL message: $(ls "$SENT") $m1 $o1"; fail=1; }
o2="$(tick10)"
[ -d "$R10/lab/cache" ] && [ "$(ls "$SENT" | wc -l | tr -d ' ')" = 1 ] && printf '%s' "$o2" | grep -qF '2 large entr(ies) inside their 360 min notice' \
  && echo "ok   inside its notice an entry is kept and the lane is not told again" || { echo "FAIL second tick: $o2"; fail=1; }
touch "$R10/lab/live/w.bin"; tick10 >/dev/null
! grep -q '^lab/live' "$ST10/lane-tmp-notice.tsv" && grep -q '^lab/cache' "$ST10/lane-tmp-notice.tsv" && echo "ok   a write during the notice withdraws it" || { echo "FAIL withdraw: $(cat "$ST10/lane-tmp-notice.tsv")"; fail=1; }
o4="$(tick10 env LANE_TMP_NOTICE_MIN=0)"
[ ! -e "$R10/lab/cache" ] && [ -d "$R10/lab/live" ] && ! grep -q '^lab/cache' "$ST10/lane-tmp-notice.tsv" && printf '%s' "$o4" | grep -qF "lane tmp removed $R10/lab/cache" \
  && echo "ok   after its notice a still-idle entry is removed and its notice cleared" || { echo "FAIL after notice: $o4"; fail=1; }
mkdir -p "$R10/iso/cache"; head -c 2000000 /dev/zero > "$R10/iso/cache/x.bin"; find "$R10/iso" -exec touch -t 202609300000 {} +
o5="$(LANE_TMP_ROOT="$R10" LANE_TMP_IDLE_MIN=1440 STATE_DIR="$ST10" LANE_TMP_NOTICE_KB=1500 LANE_TMP_NOTICE_CMD=false bash -c ". '$F'; reap_lane_tmp 0")"
[ -d "$R10/iso/cache" ] && printf '%s' "$o5" | grep -qF 'could not tell iso about 1 entr(ies); they still wait 360 min (verdict=lane_tmp_notice_undelivered)' \
  && echo "ok   a lane that cannot be told is logged and its entry still waits" || { echo "FAIL undelivered: $o5"; fail=1; }
# 2026-12-09: a lane outside the sender's groups was refused every hour, and
# each refusal reached it and filed the owner a grant ask. A refusal at the
# group boundary is remembered for a week; the notice goes into the lane's
# TMPDIR instead of being sent again.
mkdir -p "$R10/far/cache"; head -c 2000000 /dev/zero > "$R10/far/cache/x.bin"; find "$R10/far" -exec touch -t 202609300000 {} +
SENT12="$T/sent12"; mkdir -p "$SENT12"
refuse="cp FILE $SENT12/TARGET.\$\$.msg; echo 'refused (worker_group_boundary)' >&2; false"
tick12() { LANE_TMP_ROOT="$R10" LANE_TMP_IDLE_MIN=1440 STATE_DIR="$ST10" LANE_TMP_NOTICE_KB=1500 LANE_TMP_NOTICE_CMD="$refuse" bash -c ". '$F'; reap_lane_tmp 0"; }
rm -f "$ST10/lane-tmp-notice.tsv"; o6="$(tick12)"; rm -f "$ST10/lane-tmp-notice.tsv"; o7="$(tick12)"
[ "$(ls "$SENT12" | grep -c '^far\.')" = 1 ] && grep -q '^far	' "$ST10/lane-tmp-unreachable.tsv" && [ -s "$R10/far/CLEANUP-NOTICE.txt" ] \
  && printf '%s' "$o7" | grep -qF 'did not message far about 1 entr(ies): the group boundary refused it in the last 30 days' \
  && echo "ok   a lane the group boundary refused is not messaged again for 30 days; its notice is in its TMPDIR" || { echo "FAIL unreachable: $(ls "$SENT12") $o6 $o7"; fail=1; }
# A refusal older than the window is tried again: a group the owner changed
# reaches the lane on the next tick after it.
printf 'far\t%s\n' "$(( $(date +%s) - 31*86400 ))" > "$ST10/lane-tmp-unreachable.tsv"; rm -f "$ST10/lane-tmp-notice.tsv"; o8="$(tick12)"
[ "$(ls "$SENT12" | grep -c '^far\.')" = 2 ] && printf '%s' "$o8" | grep -qF 'could not tell far' \
  && echo "ok   a boundary refusal older than 30 days is tried again" || { echo "FAIL unreachable expiry: $(ls "$SENT12") $o8"; fail=1; }
# mxp-presales, 2026-11-28: burst.HnLZ (103 MB, a customer proof's only raw
# evidence) idled 13 h and was deleted with no word to its lane. An entry under
# the notice size is held in .held for LANE_TMP_HOLD_H, its lane is told where,
# and it is deleted only when the hold is over.
R11="$T/root11"; ST11="$T/state11"; SENT11="$T/sent11"; mkdir -p "$R11/pre/burst.X/html" "$SENT11"
for i in $(seq 1 80); do head -c 30000 /dev/urandom > "$R11/pre/burst.X/html/p$i.html"; done
find "$R11" -exec touch -t 202609300000 {} +
tick11() { LANE_TMP_ROOT="$R11" LANE_TMP_IDLE_MIN=1440 STATE_DIR="$ST11" LANE_TMP_NOTICE_CMD="cp FILE $SENT11/TARGET.\$\$.msg" "$@" bash -c ". '$F'; reap_lane_tmp 0"; }
o11="$(tick11)"
held=$(ls -d "$R11"/.held/pre/burst.X.* 2>/dev/null | head -1)
[ ! -e "$R11/pre/burst.X" ] && [ -f "$held/html/p80.html" ] && printf '%s' "$o11" | grep -qF "lane tmp held $R11/pre/burst.X at $held (" && printf '%s' "$o11" | grep -q 'verdict=lane_tmp_entry_held' \
  && echo "ok   an idle entry under the notice size is held, whole, not deleted" || { echo "FAIL hold: $o11"; fail=1; }
grep -qF "$(printf 'held=%s' "$held")" "$ST11/lane-tmp-removed.log" 2>/dev/null && grep -qF -- "- $R11/pre/burst.X (" "$SENT11"/pre.*.msg 2>/dev/null && grep -qF "is now $held" "$SENT11"/pre.*.msg \
  && echo "ok   the ledger and the lane's message both say where it went" || { echo "FAIL hold record: $(cat "$ST11/lane-tmp-removed.log" "$SENT11"/* 2>&1)"; fail=1; }
o11b="$(tick11)"
[ -d "$held" ] && ! printf '%s' "$o11b" | grep -q 'lane_tmp_held_purged' && echo "ok   inside its hold a held entry stays and is not judged as a lane entry" || { echo "FAIL early purge: $o11b"; fail=1; }
old="${held%.*}.1000"; mv "$held" "$old"
o11c="$(tick11)"
[ ! -e "$old" ] && printf '%s' "$o11c" | grep -qF "lane tmp deleted held $old after its 48 h hold (verdict=lane_tmp_held_purged)" && grep -q 'purged_after_h=48' "$ST11/lane-tmp-removed.log" \
  && echo "ok   past its hold a held entry is deleted and the ledger says so" || { echo "FAIL purge: $o11c"; fail=1; }
mkdir -p "$R11/pre/now/html"; for i in $(seq 1 80); do echo $i > "$R11/pre/now/html/p$i"; done; find "$R11/pre" -exec touch -t 202609300000 {} +
o11d="$(tick11 env LANE_TMP_HOLD_H=0)"
[ ! -e "$R11/pre/now" ] && ! ls -d "$R11"/.held/pre/now.* >/dev/null 2>&1 && printf '%s' "$o11d" | grep -qF "lane tmp removed $R11/pre/now" \
  && echo "ok   LANE_TMP_HOLD_H=0 deletes at once, as before" || { echo "FAIL hold off: $o11d"; fail=1; }
# Mac self RCA 20261208-014626: the budget started after the held purge and the
# two open-file scans, which had no bound of their own, so the arm took 73s of
# an 8s share and the worktrees arm after it was skipped in three ticks. Setup
# now spends the same budget: a slow lsof waits one step floor and reaps
# nothing, and held entries past their hold wait once the budget is spent.
printf '#!/bin/sh\n[ "$1" = --amux-warm ] && exit 0\nexec sleep 20\n' > "$T/slow-lsof"; chmod +x "$T/slow-lsof"; warm "$T/slow-lsof"
s12=$SECONDS
o12="$(tick11 env LSOF_BIN="$T/slow-lsof" LANE_TMP_BUDGET_S=1 LANE_TMP_STEP_MIN_S=2)"
e12=$(( SECONDS - s12 ))
[ "$e12" -le 6 ] && printf '%s' "$o12" | grep -q 'verdict=lane_tmp_cwd_unmeasured' \
  && echo "ok   a slow open-file scan waits what the budget leaves, one step floor, and reaps nothing (${e12}s)" || { echo "FAIL setup bound: ${e12}s; $(printf '%s' "$o12" | tail -1 | cut -c1-200)"; fail=1; }
mkdir -p "$R11/.held/pre/a.1000" "$R11/.held/pre/b.1000"
o12b="$(tick11 env LSOF_BIN="$T/fast-lsof" LANE_TMP_BUDGET_S=0)"
[ -d "$R11/.held/pre/a.1000" ] && [ -d "$R11/.held/pre/b.1000" ] && printf '%s' "$o12b" | grep -qF '2 held past 48 h left for the next tick, the 0s budget spent (verdict=lane_tmp_held_purge_deferred)' \
  && printf '%s' "$o12b" | grep -qE 'setup \(held purge, schedules, open files\) [0-9]+s of the 0s budget' \
  && echo "ok   held entries past their hold wait for the next tick once the budget is spent, and the summary says so" || { echo "FAIL held purge bound: $(printf '%s' "$o12b" | tail -1 | cut -c1-300)"; fail=1; }
o12c="$(tick11 env LSOF_BIN="$T/fast-lsof")"
[ ! -e "$R11/.held/pre/a.1000" ] && [ ! -e "$R11/.held/pre/b.1000" ] && echo "ok   the next tick with time deletes them" || { echo "FAIL deferred purge never ran: $(printf '%s' "$o12c" | tail -1 | cut -c1-200)"; fail=1; }
# One delete is bounded too: on 12-08 08:43Z six held trees took the arm to
# 275s of 47s. An rm that hangs is cut at the step floor and the entry waits.
RMSTUB="$T/rmstub"; mkdir -p "$RMSTUB"
printf '#!/bin/sh\ncase "$*" in *SLOWRM*) exec sleep 20 ;; esac\nexec /bin/rm "$@"\n' > "$RMSTUB/rm"; chmod +x "$RMSTUB/rm"; warm "$RMSTUB/rm"
mkdir -p "$R11/.held/pre/SLOWRM.1000/x"
s13=$SECONDS
o13="$(tick11 env PATH="$RMSTUB:$PATH" LSOF_BIN="$T/fast-lsof" LANE_TMP_BUDGET_S=1 LANE_TMP_STEP_MIN_S=2)"
e13=$(( SECONDS - s13 ))
[ "$e13" -le 8 ] && [ -d "$R11/.held/pre/SLOWRM.1000" ] && printf '%s' "$o13" | grep -qF '1 held past 48 h left for the next tick' \
  && ! printf '%s' "$o13" | grep -qF 'deleted held '"$R11"'/.held/pre/SLOWRM' \
  && echo "ok   a held entry whose delete hangs is cut at the step floor and left for the next tick (${e13}s)" || { echo "FAIL purge rm bound: ${e13}s; $(printf '%s' "$o13" | tail -1 | cut -c1-200)"; fail=1; }
o13b="$(tick11 env LSOF_BIN="$T/fast-lsof")"
[ ! -e "$R11/.held/pre/SLOWRM.1000" ] && printf '%s' "$o13b" | grep -qF "deleted held $R11/.held/pre/SLOWRM.1000" && echo "ok   the next tick deletes it" || { echo "FAIL slow purge never finished: $(printf '%s' "$o13b" | tail -1 | cut -c1-200)"; fail=1; }
# amux-app, 2026-12-17: worktrees made straight in the root (~/.amux/tmp/wt-x)
# were read as lanes, and their idle folders were held one by one mid-land.
R14="$T/root14"; mkdir -p "$R14/wt-x/node_modules/pkg" "$R14/lane/junk"
echo 'gitdir: /nowhere' > "$R14/wt-x/.git"
head -c 2000000 /dev/zero > "$R14/wt-x/node_modules/pkg/big"; head -c 2000000 /dev/zero > "$R14/lane/junk/big"
find "$R14" -exec touch -t 202609300000 {} +
o14="$(LANE_TMP_ROOT="$R14" LANE_TMP_IDLE_MIN=1440 bash -c ". '$F'; reap_lane_tmp 0")"
[ -f "$R14/wt-x/node_modules/pkg/big" ] && [ ! -e "$R14/lane/junk" ] && [ "$(printf '%s\n' "$o14" | grep -c 'verdict=lane_tmp_checkout_left_whole')" = 1 ] \
  && echo "ok   a checkout sitting in the root is left whole and named once; a lane's junk still goes" || { echo "FAIL checkout taken apart: $o14"; fail=1; }
# 2026-12-23: 3,060 links to folders on the cold drive each cost a find, a grep
# and a readlink, every hour, to be kept. More of them, or of entries somebody
# is writing, must not start more programs. Counted at perl and grep, the two an
# entry used to go through.
CSTUB="$T/countstub"; mkdir -p "$CSTUB"
for p in perl grep; do printf '#!/bin/sh\necho x >> "%s/calls"\nexec %s "$@"\n' "$T" "$(command -v $p)" > "$CSTUB/$p"; chmod +x "$CSTUB/$p"; warm "$CSTUB/$p"; done
calls15() { # <cold links> <entries just written, and as many old small files>: programs started
  local r="$T/root15.$1" i; mkdir -p "$r/lane"
  for ((i=0; i<$1; i++)); do ln -s "$T/cold/tier/ro" "$r/lane/cold$i"; done
  touch -h -t 202609300000 "$r"/lane/cold*
  for ((i=0; i<$2; i++)); do mkdir "$r/lane/new$i"; echo note > "$r/lane/small $i.txt"; touch -t 202609300000 "$r/lane/small $i.txt"; done
  mkdir "$r/lane/junk"; head -c 2000000 /dev/zero > "$r/lane/junk/big"; touch -t 202609300000 "$r/lane/junk/big" "$r/lane/junk"
  : > "$T/calls"
  PATH="$CSTUB:$PATH" LSOF_BIN="$T/fast-lsof" LANE_TMP_ROOT="$r" LANE_TMP_IDLE_MIN=1440 bash -c ". '$F'; reap_lane_tmp 0" > "$T/o15" 2>&1
  wc -l < "$T/calls" | tr -d ' '
}
few=$(calls15 1 1); many=$(calls15 40 40)
[ "$few" -gt 0 ] && [ "$many" -le $((few + 2)) ] && grep -q '40 moved to the cold drive (verdict=lane_tmp_cold_link_kept)' "$T/o15" \
  && [ -L "$T/root15.40/lane/cold39" ] && [ -d "$T/root15.40/lane/new39" ] && [ -f "$T/root15.40/lane/small 39.txt" ] && grep -q '40 small file(s)' "$T/o15" && [ ! -e "$T/root15.40/lane/junk" ] \
  && echo "ok   117 more kept entries start $((many - few)) more programs, and junk among them still goes" || { echo "FAIL per-entry programs: $few then $many; $(tail -1 "$T/o15" | cut -c1-300)"; fail=1; }
grep -q '; 121 entries, 1 need a full look and 1 got one, 0 not judged yet,' "$T/o15" && ! grep -q lane_tmp_batch_lookup_failed "$T/o15" \
  && echo "ok   the summary counts what was set aside and what was looked into" || { echo "FAIL set-aside count: $(tail -1 "$T/o15" | cut -c1-900)"; fail=1; }
# A lookup that fails is said out loud, and the pass still keeps what it should.
printf '#!/bin/sh\ncase "$*" in *NAMED*) exit 3 ;; esac\nexec %s "$@"\n' "$(command -v perl)" > "$CSTUB/perl"; warm "$CSTUB/perl"
calls15 5 5 > /dev/null
grep -q 'WARN the one-program look at all entries failed (rc=3), so they are asked one by one with programs of their own (verdict=lane_tmp_batch_lookup_failed)' "$T/o15" \
  && [ -L "$T/root15.5/lane/cold4" ] && [ -d "$T/root15.5/lane/new4" ] && [ -f "$T/root15.5/lane/small 4.txt" ] && [ ! -e "$T/root15.5/lane/junk" ] \
  && echo "ok   a failed lookup is named, and nothing it would have kept is removed" || { echo "FAIL failed lookup: $(tail -2 "$T/o15" | cut -c1-400)"; fail=1; }
# Verdicts are remembered: the next pass reuses them, looks at what is new, and
# removes what is idle junk even when most of the folder was not looked at again.
R16="$T/root16"; S16="$T/state16"; mkdir -p "$R16/lane/junk1"
for ((i=0; i<30; i++)); do echo note > "$R16/lane/s$i"; done
pass16() { LSOF_BIN="$T/fast-lsof" STATE_DIR="$S16" LANE_TMP_ROOT="$R16" LANE_TMP_IDLE_MIN=1440 bash -c ". '$F'; reap_lane_tmp 0" 2>&1; }
head -c 2000000 /dev/zero > "$R16/lane/junk1/big"; find "$R16/lane" -exec touch -t 202609300000 {} +
o16="$(pass16)"; k16=$(grep -c . "$S16/lane-tmp.kept")
mkdir "$R16/lane/junk2"; head -c 2000000 /dev/zero > "$R16/lane/junk2/big"; touch -t 202609300000 "$R16/lane/junk2/big" "$R16/lane/junk2"
o16b="$(pass16)"
[ "$k16" = 30 ] && [ ! -e "$R16/lane/junk1" ] && printf '%s' "$o16" | grep -q ' 0 kept on an earlier verdict;' \
  && [ ! -e "$R16/lane/junk2" ] && [ -f "$R16/lane/s29" ] && printf '%s' "$o16b" | grep -q '30 small file(s).* 30 kept on an earlier verdict;' \
  && echo "ok   verdicts are reused, and new junk beside them still goes" || { echo "FAIL reuse: $k16; $(printf '%s' "$o16b" | tail -1 | cut -c1-900)"; fail=1; }
# A remembered verdict only keeps: one for a file since grown large delays it, and expires.
printf 's\t%s\tlane/grown\n' "$(date +%s)" >> "$S16/lane-tmp.kept"; head -c 2000000 /dev/zero > "$R16/lane/grown"; touch -t 202609300000 "$R16/lane/grown"
pass16 > /dev/null; g1=$([ -e "$R16/lane/grown" ] && echo kept || echo gone)
awk -F'\t' 'BEGIN { OFS="\t" } { $2=1; print }' "$S16/lane-tmp.kept" > "$S16/k" && mv "$S16/k" "$S16/lane-tmp.kept"
pass16 > /dev/null; g2=$([ -e "$R16/lane/grown" ] && echo kept || echo gone)
[ "$g1 $g2" = "kept gone" ] && [ -f "$R16/lane/s0" ] && echo "ok   an old verdict delays a removal and then expires" || { echo "FAIL expiry: $g1 $g2"; fail=1; }
kill "$holder" 2>/dev/null; wait 2>/dev/null
rm -f "$F"; rm -rf -- "${T:?}"
exit $fail
