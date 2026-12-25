#!/usr/bin/env bash
# What scripts/rust-auto-build-authority.sh hands from one pass to the next: a
# prebuild that outlives the pass (launchd kills the job's process group), none
# for a commit that needs no compile, one kept gate worktree, the push time when
# GitHub was not ready at first, and a next pass the moment there is work.
set -uo pipefail
unset AMUX_DEPLOY_TARGET_DIR AMUX_RS_ACTIVATION_REF AMUX_AUTHORITY_REPO AMUX_AUTHORITY_LINGER_S AMUX_DEPLOY_LOCAL_GATE AMUX_DEPLOY_CI_GATE AMUX_LOCAL_GATE_WORKTREE
for _v in $(compgen -v AMUX_CI_); do unset "$_v"; done
ROOT=$(cd "$(dirname "$0")/.." && pwd)
LAUNCHER="$ROOT/scripts/rust-auto-build-authority.sh"
TMP=$(mktemp -d); trap 'rm -rf "$TMP"' EXIT
fails=0
ok() { echo "ok   $1"; }
bad() { echo "FAIL $1"; fails=$((fails + 1)); }
check() { local what="$1"; shift; if "$@"; then ok "$what"; else bad "$what"; fi; }
R="$TMP/repo"; H="$TMP/home"; LOG="$TMP/log"; TRACE="$TMP/trace"; WORK="$TMP/src"
mkdir -p "$H/.amux" "$H/.local/bin"; : > "$LOG"; : > "$TRACE"; export TRACE
git init -q -b main "$R"
mkdir -p "$R/scripts" "$R/crates/a" "$R/crates/amux-dashboard/static" "$R/docs"
printf '#!/bin/bash\necho "pass $(git -C "$AMUX_REPO" rev-parse HEAD)" >> "$TRACE"\n' > "$R/scripts/rust-auto-build.sh"
# A prebuild that takes a moment, like a compile.
cat > "$R/scripts/rust-prebuild.sh" <<'EOF'
echo "prebuild-start $2" >> "$TRACE"
for _ in 1 2 3 4 5 6; do sleep 0.5; done
echo "prebuild-end $2" >> "$TRACE"
EOF
printf '#!/bin/sh\nexit 0\n' > "$R/scripts/ci-secret-scan.sh"
printf '#!/bin/sh\n[ -e left-over ] && exit 1\n: > left-over\necho "gate ran"\n' > "$R/scripts/ci-fast-gate.sh"
chmod +x "$R"/scripts/*.sh
commit() { # <file> <text>
  printf '%s\n' "$2" >> "$R/$1"
  git -C "$R" add -A; git -C "$R" -c user.name=t -c user.email=t@example.com commit -qm "$2"
  git -C "$R" update-ref refs/remotes/origin/main HEAD; git -C "$R" rev-parse HEAD
}
# GitHub: no runs for a commit until its sha is listed in $TMP/runs.
cat > "$TMP/fetch" <<EOF
#!/bin/bash
echo "\$1" >> "$TMP/asked"
if grep -q "\$1" "$TMP/runs" 2>/dev/null; then
  printf '{"workflow_runs":[{"name":"gate","status":"queued","conclusion":null,"created_at":"2026-11-12T10:00:00Z","head_sha":"%s"}]}' "\$1"
else echo '{"workflow_runs":[]}'; fi
EOF
chmod +x "$TMP/fetch"
live() { printf '{"commit_full":"%s"}' "$1" > "$TMP/health.json"; }
# In a process group of its own that is killed when the pass exits: launchd's rule.
run() {
  env HOME="$H" AMUX_SERVER_ENV=/dev/null AMUX_AUTHORITY_REPO="$R" AMUX_AUTHORITY_WORKTREE="$WORK" \
    AMUX_AUTHORITY_LOG="$LOG" AMUX_CI_REQUIRED_WORKFLOWS=gate AMUX_CI_FETCH_CMD="$TMP/fetch" \
    AMUX_CI_PUSHED_AT_DIR="$TMP/pushed" AMUX_CI_VERDICT_CACHE="$TMP/cache" AMUX_AUTHORITY_FETCH=0 \
    AMUX_ACTIVATION_GATE_STATE="$TMP/gate.json" AMUX_RS_BUILD_LOCK="$TMP/lock" AMUX_AUTHORITY_SELF_HEAL=0 \
    AMUX_RS_BUILD_STAMP="$TMP/stamp" AMUX_RS_INSTALL="$H/.local/bin/srv" \
    AMUX_RS_HEALTH_URL="file://$TMP/health.json" "$@" \
    perl -e '$p=fork; if(!$p){setpgrp(0,0); exec @ARGV or exit 127} waitpid $p,0; $r=$?>>8; kill "KILL",-$p; exit $r' bash "$LAUNCHER"
}
wait_for() { local i; for i in $(seq 1 60); do grep -q "$1" "$2" 2>/dev/null && return 0; sleep 0.25; done; return 1; }

commit docs/n.md root > /dev/null   # the gate skips a commit with no parent
BASE=$(commit crates/a/x.rs base); live "$BASE"
run AMUX_DEPLOY_PREBUILD=0
check "the first pass gates and deploys the tip" grep -q "pass $BASE" "$TRACE"
printf '{"compiled_at": "%s"}\n' "$BASE" > "$H/.local/bin/srv.identity.json"

RS=$(commit crates/a/x.rs rust-change)
run
check "a Rust commit starts a prebuild" wait_for "prebuild-start $RS" "$TRACE"
check "the prebuild outlives the pass that started it" wait_for "prebuild-end $RS" "$TRACE"
check "and is started once" test "$(grep -c "PREBUILD tip $RS" "$LOG")" = 1

DOC=$(commit docs/n.md docs)
printf '{"compiled_at": "%s"}\n' "$RS" > "$H/.local/bin/srv.identity.json"
run
DASH=$(commit crates/amux-dashboard/static/app.js dash)
run
sleep 1
check "a docs commit starts no prebuild" test "$(grep -c "PREBUILD tip $DOC" "$LOG")" = 0
check "nor does a dashboard commit" test "$(grep -c "PREBUILD tip $DASH" "$LOG")" = 0
check "and both deployed" test "$(grep -cE "pass ($DOC|$DASH)" "$TRACE")" = 2
# The builder's own list names files outside crates/ that are compiled in.
printf 'key\ndocs/n.md\n' > "$TMP/stamp.includes"
INC=$(commit docs/n.md compiled-in-doc)
run
check "a compiled-in file outside crates/ does start one" wait_for "prebuild-end $INC" "$TRACE"

check "every gate used one kept worktree" test "$(git -C "$R" worktree list | grep -c "src.gate")" = 1
check "which held nothing of the commit before" test "$(grep -c "verdict=local_gate_green" "$LOG")" = 5

# The kept worktree is only ever gated at the commit asked for, whatever state it was left in.
G="$TMP/src.gate"; rm -f "$TMP/stamp.includes"
green() { grep -c "LOCAL GATE $1 green" "$LOG"; }
echo dirty >> "$G/docs/n.md"; : > "$G/left-over"; git -C "$G" checkout -q --detach "$BASE" 2>/dev/null
echo dirty >> "$G/docs/n.md"
D1=$(commit docs/n.md after-dirty); run
check "a dirty worktree left on another commit is cleaned and moved" test "$(green "$D1") $(git -C "$G" rev-parse HEAD) $(git -C "$G" diff --name-only | wc -l | tr -d ' ')" = "1 $D1 0"
rm -f "$G/.git"
D2=$(commit docs/n.md after-broken); run
check "a broken one is replaced" test "$(green "$D2") $(git -C "$G" rev-parse HEAD)" = "1 $D2"
: > "$G/marker"; git -C "$G" update-index --assume-unchanged docs/n.md 2>/dev/null
D3=$(commit docs/n.md after-switch); run AMUX_LOCAL_GATE_KEEP=0
check "AMUX_LOCAL_GATE_KEEP=0 makes a new one" test "$(green "$D3") $(git -C "$G" rev-parse HEAD) $([ -e "$G/marker" ] && echo kept || echo new)" = "1 $D3 new"
printf 'key\ndocs/n.md\n' > "$TMP/stamp.includes"
list() { ( cd "$1" && AMUX_FAST_GATE_LIST=1 bash "$ROOT/scripts/ci-fast-gate.sh" "$BASE" HEAD 2>&1 >/dev/null ); }
check "an empty test list says it could not read the tests" grep -q "measured=false n_considered=[1-9]" <(list "$R")
INC=$D3

check "with no run on GitHub yet there is no push time" test ! -s "$TMP/pushed/$INC"
echo "$INC" >> "$TMP/runs"
run; run
check "a later pass reads it" test "$(cat "$TMP/pushed/$INC" 2>/dev/null)" = 1794477600
: > "$TMP/asked"; run; run
check "and then stops asking" test "$(wc -l < "$TMP/asked" | tr -d ' ')" = 0

# A settled pass watches the ref: the push is picked up without a new job start.
live "$INC"; printf '{"compiled_at": "%s"}\n' "$INC" > "$H/.local/bin/srv.identity.json"; rm -f "$TMP/stamp.includes"
run AMUX_AUTHORITY_LINGER_S=20 & bg=$!
sleep 3
NEXT=$(commit docs/n.md pushed-while-watching); s=$SECONDS
check "a push during the watch starts the next pass" wait_for "pass $NEXT" "$TRACE"
check "naming why" grep -q "moved to $NEXT verdict=authority_next_pass" "$LOG"
wait "$bg"   # live is not NEXT, so that pass does not watch again
check "a pass that is not settled leaves the timer its pace" test $((SECONDS - s)) -lt 15
# A held builder lock: the pass waits for the compile, then goes at once.
mkdir "$TMP/lock"; n=$(grep -c "pass $NEXT" "$TRACE"); live "$NEXT"
run AMUX_AUTHORITY_LINGER_S=6 & bg=$!
sleep 3; rmdir "$TMP/lock"; wait "$bg"
check "the end of a compile starts the next pass" grep -q "the build that held the lock ended verdict=authority_next_pass" "$LOG"
check "which runs the builder again" test "$(grep -c "pass $NEXT" "$TRACE")" -gt "$((n + 1))"
n=$SECONDS; run; check "outside launchd a pass does not linger" test $((SECONDS - n)) -lt 10

echo "test-build-launcher-handoff: $fails failed"
exit "$fails"
