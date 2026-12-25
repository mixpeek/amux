#!/usr/bin/env bash
# The launchd authority launcher must choose origin/main's detached source even
# when its configured repository is currently on a stale local branch. This
# exercises the shipped launcher and tiny fake builders rather than copying its
# Git selection into a unit test.
set -euo pipefail
# The deploy target directory comes from the environment (server.env reaches
# every process the server starts); a test's fake cargo must never write there.
unset AMUX_DEPLOY_TARGET_DIR
# Their fake cargo writes a few-byte stand-in; the builder refuses those by default.
export AMUX_DEPLOY_MIN_BIN_BYTES=0

ROOT=$(cd "$(dirname "$0")/.." && pwd)
LAUNCHER="$ROOT/scripts/rust-auto-build-authority.sh"
# Never this machine's settings or a real prebuild: the launcher reads deploy
# keys from ~/.amux/server.env and may start a background compile.
export AMUX_SERVER_ENV=/dev/null AMUX_DEPLOY_PREBUILD=0
# The same keys already in the environment: the builder runs this test in its
# local gate with server.env's AMUX_CI_REQUIRED_WORKFLOWS=gate exported.
unset AMUX_CI_REQUIRED_WORKFLOWS AMUX_DEPLOY_CI_GATE AMUX_DEPLOY_LOCAL_GATE AMUX_RS_ACTIVATION_REF AMUX_AUTHORITY_REPO
# Every AMUX_CI_* too: the builder's plist sets AMUX_CI_VERDICT_CMD (a local
# verdict, owner 2026-12-04), and the fake-GitHub cells then got its answer
# (10 failed). Cells that need one set it inline.
for _v in $(compgen -v AMUX_CI_); do unset "$_v"; done
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
AUTH="$TMP/authority"
STALE="$TMP/stale"
WORK="$TMP/activation-source"
MARKER="$TMP/activation-source.authority"
LOG="$TMP/authority.log"
TRACE="$TMP/trace"
PASS=0; FAIL=0
export TRACE
# Self-heal rewrites the launcher that is running; only the cells below that
# point it at a scratch copy may turn it on.
export AMUX_AUTHORITY_SELF_HEAL=0
# The launcher fetches its ref on a timer; the cells below move the ref by hand,
# so only the fetch cells at the end turn it on (with a stamp under $TMP).
export AMUX_AUTHORITY_FETCH=0
# CI verdicts come from a file, one "sha verdict" per line; unlisted = green.
VERDICTS="$TMP/verdicts"; : > "$VERDICTS"
# Every cell writes its gate verdict here, never to the live ~/.amux copy.
export AMUX_ACTIVATION_GATE_STATE="$TMP/gate.json"
export AMUX_CI_PUSHED_AT_DIR="$TMP/pushed-at-default"
printf '#!/usr/bin/env bash\nv=$(awk -v s="$1" '"'"'$1==s {print $2}'"'"' "%s" | tail -1); echo "${v:-green}"\n' "$VERDICTS" > "$TMP/verdict"
chmod +x "$TMP/verdict"

ok() { PASS=$((PASS + 1)); }
bad() { FAIL=$((FAIL + 1)); echo "FAIL: $1"; }
expect() { if "$@"; then ok; else bad "$*"; fi; }

git init -q -b main "$AUTH"
mkdir -p "$AUTH/scripts"
cat > "$AUTH/scripts/rust-auto-build.sh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
printf 'repo=%s sha=%s authority=%s\n' "$AMUX_REPO" "$(git -C "$AMUX_REPO" rev-parse HEAD)" "$(git -C "$AMUX_REPO" rev-parse "$AMUX_RS_ACTIVATION_REF")" >> "$TRACE"
EOF
chmod +x "$AUTH/scripts/rust-auto-build.sh"
(
  cd "$AUTH"
  printf 'elected\n' > source.txt
  git add -A
  git -c user.name=test -c user.email=test@example.com commit -qm elected
)
ELECTED=$(git -C "$AUTH" rev-parse HEAD)
git -C "$AUTH" update-ref refs/remotes/origin/main "$ELECTED"
git clone -q "$AUTH" "$STALE"
(
  cd "$STALE"
  git checkout -qb stale/local
  printf 'stale\n' > local.txt
  git add -A
  git -c user.name=test -c user.email=test@example.com commit -qm stale
)
STALE_SHA=$(git -C "$STALE" rev-parse HEAD)

run_launcher() {
  AMUX_AUTHORITY_REPO="$STALE" \
  AMUX_AUTHORITY_WORKTREE="$WORK" \
  AMUX_AUTHORITY_MARKER="$MARKER" \
  AMUX_AUTHORITY_LOG="$LOG" \
  AMUX_RS_ACTIVATION_REF=origin/main \
  AMUX_CI_VERDICT_CMD="$TMP/verdict" \
  AMUX_RS_HEALTH_URL="file://$TMP/health.json" \
    bash "$LAUNCHER"
}
commit_next() {
  ( cd "$AUTH"; printf '%s\n' "$1" > "$1.txt"; git add -A
    git -c user.name=test -c user.email=test@example.com commit -qm "$1" )
  git -C "$STALE" fetch -q origin main
  git -C "$AUTH" rev-parse HEAD
}

run_launcher
expect test -f "$MARKER"
expect test "$(cat "$MARKER")" = "$STALE"
expect grep -q "repo=$WORK sha=$ELECTED" "$TRACE"
expect test "$(git -C "$WORK" rev-parse HEAD)" = "$ELECTED"
expect grep -q "BUILD $ELECTED from detached origin/main" "$LOG"

# Move only the remote-tracking authority ref. The configured source remains
# on its stale local branch, so a launcher that runs its local HEAD would still
# choose STALE_SHA rather than the newly elected source.
(
  cd "$AUTH"
  printf 'next elected\n' > next.txt
  git add -A
  git -c user.name=test -c user.email=test@example.com commit -qm next
)
NEXT=$(git -C "$AUTH" rev-parse HEAD)
git -C "$STALE" fetch -q origin main
run_launcher
expect grep -q "repo=$WORK sha=$NEXT" "$TRACE"
expect test "$(git -C "$WORK" rev-parse HEAD)" = "$NEXT"
expect test "$(git -C "$STALE" rev-parse HEAD)" = "$STALE_SHA"

# CI GATE (owner, 2026-10-15: "make sure all the amux shit goes thru cicd").
# A pending tip while the live image IS the newest green: the pending tip is
# never handed to the builder (it re-elects the green one, which it skips).
GREEN=$NEXT
PENDING=$(commit_next pending)
echo "$PENDING pending" >> "$VERDICTS"
echo "{\"commit_full\":\"$GREEN\"}" > "$TMP/health.json"
: > "$TRACE"
run_launcher
expect grep -q "repo=$WORK sha=$GREEN" "$TRACE"
expect test "$(grep -c "sha=$PENDING" "$TRACE")" = 0
: > "$TRACE"
# Live is OLDER than the newest green: activate that green commit, not the tip.
echo "{\"commit_full\":\"$ELECTED\"}" > "$TMP/health.json"
run_launcher
expect grep -q "repo=$WORK sha=$GREEN" "$TRACE"
expect grep -q "CI-GATE tip $PENDING is pending; activating newest green $GREEN .*verdict=ci_gate_held_back" "$LOG"
# The verdict also reaches readers outside the log (amux requests).
expect grep -q "\"verdict\":\"ci_gate_held_back\",\"tip\":\"$PENDING\",\"tip_state\":\"pending\",\"target\":\"$GREEN\",\"target_since\":[0-9][0-9]*,\"held\":1}" "$AMUX_ACTIVATION_GATE_STATE"
# The builder must be told the ELECTED sha, or its own authority check refuses it.
expect grep -q "sha=$GREEN authority=$GREEN" "$TRACE"
# Once the tip goes green it is activated.
echo "$PENDING green" >> "$VERDICTS"
: > "$TRACE"
run_launcher
expect grep -q "repo=$WORK sha=$PENDING" "$TRACE"
expect grep -q "\"verdict\":\"ci_gate_clear\",\"tip\":\"$PENDING\"" "$AMUX_ACTIVATION_GATE_STATE"
# A red tip whose newest green is older than live: hold, never roll back.
RED=$(commit_next red)
echo "$RED red" >> "$VERDICTS"
echo "{\"commit_full\":\"$RED\"}" > "$TMP/health.json"
: > "$TRACE"
run_launcher
expect test ! -s "$TRACE"
expect grep -q "newest green $PENDING is older than the live image $RED.*verdict=ci_gate_no_rollback" "$LOG"
expect grep -q "\"verdict\":\"ci_gate_no_rollback\",\"tip\":\"$RED\",\"tip_state\":\"red\"" "$AMUX_ACTIVATION_GATE_STATE"
# A green commit buried under more than 40 red ones is still found and activated
# (2026-10-24: 56 red commits after the newest green held every deploy, and a
# hand build of a fork stayed live). Logged as ci_gate_green_deep.
DEEP_GREEN=$PENDING
for i in $(seq 1 45); do echo "$(commit_next "deep$i") red" >> "$VERDICTS"; done
echo "{\"commit_full\":\"$ELECTED\"}" > "$TMP/health.json"
: > "$TRACE"; : > "$LOG"
run_launcher
expect grep -q "repo=$WORK sha=$DEEP_GREEN" "$TRACE"
expect grep -q "newest green $DEEP_GREEN is 46 first-parent commits behind.*verdict=ci_gate_green_deep" "$LOG"
: > "$TRACE"
# Nothing green at all: refuse and keep the live image.
for s in $(git -C "$STALE" rev-list origin/main); do echo "$s red" >> "$VERDICTS"; done
echo "{}" > "$TMP/health.json"
run_launcher
expect test ! -s "$TRACE"
expect grep -q "verdict=ci_gate_no_green" "$LOG"
# CI that cannot be read fails closed, even with a green commit behind it.
echo "$RED unmeasured" >> "$VERDICTS"
echo "$ELECTED green" >> "$VERDICTS"
run_launcher
expect test ! -s "$TRACE"
expect grep -q "verdict=ci_gate_unmeasured" "$LOG"

# A RED VERDICT IS RE-ASKED (2026-10-16). A re-run can turn a red commit green;
# the cache used to keep "red" forever and held a green commit back. This path
# runs the real cache with only the GitHub call replaced.
CACHE="$TMP/ci-cache"; FETCHED="$TMP/fetched"; : > "$FETCHED"
# The stub answers in GitHub's workflow-runs shape, so the shipped parser runs.
cat > "$TMP/fetch" <<EOF
#!/usr/bin/env bash
v=\$(awk -v s="\$1" '\$1==s {print \$2}' "$FETCHED" | tail -1)
case "\$v" in red) c=failure ;; *) c=success ;; esac
case "\$v" in green2) a=2 ;; *) a=1 ;; esac
printf '{"workflow_runs":[{"name":"rust","status":"completed","conclusion":"%s","created_at":"1","run_attempt":%s,"head_sha":"%s"},{"name":"checks","status":"completed","conclusion":"success","created_at":"1","run_attempt":1}]}' "\$c" "\$a" "\$1"
EOF
chmod +x "$TMP/fetch"
# rust,checks unless REQUIRED=unset, which leaves the setting to the default
# and to AMUX_SERVER_ENV.
run_cached() {
  local req=(AMUX_CI_REQUIRED_WORKFLOWS=rust,checks)
  [ "${REQUIRED:-}" = unset ] && req=()
  env -u AMUX_CI_REQUIRED_WORKFLOWS ${req[@]+"${req[@]}"} \
  AMUX_AUTHORITY_REPO="$STALE" AMUX_AUTHORITY_WORKTREE="$WORK" AMUX_AUTHORITY_MARKER="$MARKER" \
  AMUX_AUTHORITY_LOG="$LOG" AMUX_RS_ACTIVATION_REF=origin/main AMUX_CI_VERDICT_CACHE="$CACHE" \
  AMUX_CI_FETCH_CMD="$TMP/fetch" AMUX_RS_HEALTH_URL="file://$TMP/health.json" "$@" bash "$LAUNCHER"
}
RERUN=$(commit_next rerun)
echo "{\"commit_full\":\"$ELECTED\"}" > "$TMP/health.json"
echo "$RERUN red" >> "$FETCHED"
: > "$TRACE"
run_cached env
expect test "$(cat "$CACHE/rust_checks/$RERUN")" = red
expect test "$(grep -c "sha=$RERUN" "$TRACE")" = 0
echo "$RERUN green" >> "$FETCHED"
# Inside the re-check window the cached red stands.
run_cached env AMUX_CI_RED_RECHECK_S=3600
expect test "$(grep -c "sha=$RERUN" "$TRACE")" = 0
# Past it, the re-run's green is seen, cached, and activated.
run_cached env AMUX_CI_RED_RECHECK_S=0
expect test "$(cat "$CACHE/rust_checks/$RERUN")" = green
expect grep -q "repo=$WORK sha=$RERUN" "$TRACE"

# THE GATE WITHOUT THE QUEUE (2026-11-12). GitHub has not run `gate` for the tip
# yet (queued behind the runner limit); the launcher runs gate.yml's two steps on
# the commit itself. A pass deploys the tip, a failure holds it, and the push time
# is recorded from the first workflow run.
cat > "$TMP/fetch-queued" <<'EOF'
#!/usr/bin/env bash
printf '{"workflow_runs":[{"name":"gate","status":"queued","conclusion":null,"created_at":"2026-11-12T10:00:00Z","run_attempt":1,"head_sha":"%s"}]}' "$1"
EOF
chmod +x "$TMP/fetch-queued"
( cd "$AUTH"; mkdir -p scripts
  printf '#!/bin/sh\nexit 0\n' > scripts/ci-secret-scan.sh
  printf '#!/bin/sh\n[ -e gate-fails ] && { echo "FAILED a test"; exit 1; }\necho "fast gate: ok (verdict=fast_gate_done)"\n' > scripts/ci-fast-gate.sh
  chmod +x scripts/ci-secret-scan.sh scripts/ci-fast-gate.sh )
GATE_OK=$(commit_next gate-ok)
PUSHED="$TMP/pushed-at"
# launchd's PATH: no Homebrew, so no GNU timeout on a Mac (the first live local
# gate failed with "timeout: command not found").
run_gate() {
  env PATH=/usr/bin:/bin AMUX_LOCAL_GATE_PATH= AMUX_CI_REQUIRED_WORKFLOWS=gate AMUX_CI_PUSHED_AT_DIR="$PUSHED" \
  AMUX_AUTHORITY_REPO="$STALE" AMUX_AUTHORITY_WORKTREE="$WORK" AMUX_AUTHORITY_MARKER="$MARKER" \
  AMUX_AUTHORITY_LOG="$LOG" AMUX_RS_ACTIVATION_REF=origin/main AMUX_CI_VERDICT_CACHE="$CACHE" \
  AMUX_CI_FETCH_CMD="$TMP/fetch-queued" AMUX_RS_HEALTH_URL="file://$TMP/health.json" "$@" bash "$LAUNCHER"
}
: > "$TRACE"; : > "$LOG"
run_gate
expect grep -q "repo=$WORK sha=$GATE_OK" "$TRACE"
expect grep -q "LOCAL GATE $GATE_OK green.*verdict=local_gate_green" "$LOG"
# ...and is cached as the gate's verdict, so the next pass does not ask GitHub again.
expect test "$(cat "$CACHE/gate/$GATE_OK" 2>/dev/null)" = green
expect test "$(cat "$PUSHED/$GATE_OK")" = 1794477600
expect test -z "$(git -C "$STALE" worktree list | grep amux-local-gate)"
# A failing gate holds the tip, once per sha: the next pass does not rerun it.
( cd "$AUTH"; : > gate-fails )
GATE_BAD=$(commit_next gate-bad)
: > "$TRACE"; : > "$LOG"
run_gate
expect test "$(grep -c "sha=$GATE_BAD" "$TRACE")" = 0
expect grep -q "LOCAL GATE $GATE_BAD failed.*FAILED a test.*verdict=local_gate_failed" "$LOG"
: > "$LOG"; run_gate
expect test "$(grep -c "LOCAL GATE" "$LOG")" = 0
# Off: GitHub's verdict alone, as before.
( cd "$AUTH"; rm -f gate-fails )
GATE_OFF=$(commit_next gate-off)
: > "$TRACE"; : > "$LOG"
run_gate AMUX_DEPLOY_LOCAL_GATE=0
expect test "$(grep -c "sha=$GATE_OFF" "$TRACE")" = 0
expect test "$(grep -c "LOCAL GATE" "$LOG")" = 0

# THE GATE'S DEFAULT IS checks (2026-10-29): a commit whose rust run failed but
# whose checks passed is elected when nothing sets the gate.
DEF=$(commit_next default-gate)
echo "$DEF red" >> "$FETCHED"
: > "$LOG"
REQUIRED=unset run_cached env
expect grep -q "BUILD $DEF" "$LOG"
# And a gate set in server.env is read (launchd hands this job none of it).
ENVF="$TMP/server.env"; printf 'OTHER=1\nAMUX_CI_REQUIRED_WORKFLOWS=rust,checks\n' > "$ENVF"
STRICT=$(commit_next strict-gate)
echo "$STRICT red" >> "$FETCHED"
: > "$LOG"
REQUIRED=unset run_cached env AMUX_SERVER_ENV="$ENVF" AMUX_ACTIVATION_GATE_STATE="$TMP/gate.json"
expect grep -q "verdict=authority_env_read" "$LOG"
expect grep -q "AMUX_CI_REQUIRED_WORKFLOWS" "$LOG"
expect test "$(grep -c "BUILD $STRICT" "$LOG")" = 0
# The environment wins over the file.
: > "$LOG"
REQUIRED=unset run_cached env AMUX_SERVER_ENV="$ENVF" AMUX_CI_REQUIRED_WORKFLOWS=checks
expect grep -q "BUILD $STRICT" "$LOG"

# A CANCELLED VERDICT IS RE-ASKED TOO (2026-10-24). f83afc792's checks run was
# cancelled, so the cache held "none" as final and never read its re-run; the
# Mac stayed 79 commits behind main. A cached none is re-asked like a red.
REVIVED=$(commit_next revived)
echo "{\"commit_full\":\"$RERUN\"}" > "$TMP/health.json"
mkdir -p "$CACHE/rust_checks"; echo none > "$CACHE/rust_checks/$REVIVED"
echo "$REVIVED green2" >> "$FETCHED"
: > "$TRACE"
run_cached env AMUX_CI_RED_RECHECK_S=3600
expect test "$(cat "$CACHE/rust_checks/$REVIVED")" = none
expect test "$(grep -c "sha=$REVIVED" "$TRACE")" = 0
run_cached env AMUX_CI_RED_RECHECK_S=0
expect test "$(cat "$CACHE/rust_checks/$REVIVED")" = green
expect grep -q "repo=$WORK sha=$REVIVED" "$TRACE"
# It went green on a re-run, which the builder log says once, by commit.
expect grep -q "WARN CI-GATE ${REVIVED:0:9} green only after a re-run (rust attempt 2) verdict=ci_green_after_rerun" "$LOG"
expect test "$(grep -c "ci_green_after_rerun" "$LOG")" = 1

# A GATE THAT CANNOT MEASURE HEALS ITS OWN LAUNCHER (2026-10-16): 162e78e03
# broke the CI judge, every pass refused as unmeasured, and the fixed launcher
# could only arrive through an activation it was refusing. With CI unreadable,
# the elected ref's launcher replaces the running one when it passes its test.
SELF="$TMP/bin/amux-build-authority"; mkdir -p "$TMP/bin"
printf '#!/usr/bin/env bash\n# the broken installed launcher\n' > "$SELF"
( cd "$AUTH"; printf '#!/usr/bin/env bash\n# the fixed launcher\n' > scripts/rust-auto-build-authority.sh
  git add -A; git -c user.name=test -c user.email=test@example.com commit -qm fixed-launcher )
git -C "$AUTH" update-ref refs/remotes/origin/main "$(git -C "$AUTH" rev-parse HEAD)"
git -C "$STALE" fetch -q origin main
HEALTIP=$(git -C "$STALE" rev-parse origin/main)
echo "$HEALTIP unmeasured" >> "$VERDICTS"
heal_run() { AMUX_AUTHORITY_SELF_HEAL=1 AMUX_AUTHORITY_SELF="$SELF" AMUX_AUTHORITY_HEAL_TEST_CMD="$1" run_launcher; }
# Its test fails: the running launcher is kept and the refusal is logged.
heal_run false
expect grep -q "the broken installed launcher" "$SELF"
expect grep -q "verdict=authority_launcher_self_heal_refused" "$LOG"
# Same tip again: not retried (one attempt per tip).
: > "$LOG"; heal_run true
expect grep -q "the broken installed launcher" "$SELF"
expect test "$(grep -c 'SELF-HEAL' "$LOG")" = 0
# A new tip whose launcher passes: installed, logged, and the pass still refuses.
rm -f "$SELF.heal-tried"; : > "$LOG"; heal_run true
expect grep -q "the fixed launcher" "$SELF"
expect grep -q "verdict=authority_launcher_self_healed" "$LOG"
expect grep -q "verdict=ci_gate_unmeasured" "$LOG"
# Already identical: nothing to do.
: > "$LOG"; rm -f "$SELF.heal-tried"; heal_run true
expect test "$(grep -c 'SELF-HEAL' "$LOG")" = 0

# A PENDING TIP ON A HOST THAT NEVER PREBUILT (2026-12-04). With the prebuild
# on and no ~/.amux/prebuild-done, early_prebuild's `cat` failed under set -e
# and every pass died silently. The pass must go on to elect the newest green
# commit, and a pass that does die must say so.
( cd "$AUTH"; printf '#!/usr/bin/env bash\nexit 0\n' > scripts/rust-prebuild.sh; chmod +x scripts/rust-prebuild.sh
  git add -A; git -c user.name=test -c user.email=test@example.com commit -qm prebuild-script )
PB_GREEN=$(git -C "$AUTH" rev-parse HEAD)
# One green pass first, so the activation worktree holds rust-prebuild.sh as
# it does on a live host (early_prebuild returns before the `cat` without it).
git -C "$AUTH" update-ref refs/remotes/origin/main "$PB_GREEN"
git -C "$STALE" fetch -q origin main
run_launcher
expect test -f "$WORK/scripts/rust-prebuild.sh"
PB_TIP=$(commit_next never-prebuilt)
git -C "$AUTH" update-ref refs/remotes/origin/main "$PB_TIP"
git -C "$STALE" fetch -q origin main
echo "$PB_TIP none" >> "$VERDICTS"
echo "{\"commit_full\":\"$ELECTED\"}" > "$TMP/health.json"
mkdir -p "$TMP/home"; : > "$LOG"; : > "$TRACE"
pb_rc=0
HOME="$TMP/home" AMUX_DEPLOY_PREBUILD=1 run_launcher || pb_rc=$?
expect test "$pb_rc" = 0
expect test ! -e "$TMP/home/.amux/prebuild-done"
expect grep -q "repo=$WORK sha=$PB_GREEN" "$TRACE"
expect test "$(grep -c 'verdict=authority_launcher_died' "$LOG")" = 0
# The log signal: a pass that fails before the builder names it.
: > "$LOG"
AMUX_AUTHORITY_REPO="$TMP/no-such-repo" AMUX_AUTHORITY_LOG="$LOG" AMUX_RS_ACTIVATION_REF=origin/main \
  AMUX_AUTHORITY_WORKTREE="$WORK" AMUX_AUTHORITY_MARKER="$MARKER" bash "$LAUNCHER" >/dev/null 2>&1 || true
expect grep -q "REFUSED" "$LOG"
expect test "$(grep -c 'verdict=authority_launcher_died' "$LOG")" = 0

# A LOCAL-ONLY TIP IS NEVER ASKED ABOUT (2026-12-04). A commit on no remote
# branch (the trial ref) has no GitHub runs; asking every pass spent the
# anonymous quota and every pass refused as unmeasured. The verdict command
# stands in for GitHub here and must not hear about it, while a pushed commit
# still goes to it.
LO_PARENT=$(git -C "$STALE" rev-parse origin/main)
( cd "$STALE"; git checkout -q --detach "$LO_PARENT"; printf 'local only\n' > lo.txt; git add -A
  git -c user.name=test -c user.email=test@example.com commit -qm local-only )
LO_TIP=$(git -C "$STALE" rev-parse HEAD)
git -C "$STALE" update-ref refs/amux/test-trial "$LO_TIP"
git -C "$STALE" checkout -q stale/local
printf '#!/usr/bin/env bash\necho "$1" >> "%s"\necho green\n' "$TMP/asked" > "$TMP/verdict-asked"; chmod +x "$TMP/verdict-asked"
: > "$TMP/asked"; : > "$LOG"; : > "$TRACE"
echo "{\"commit_full\":\"$ELECTED\"}" > "$TMP/health.json"
lo_run() { AMUX_AUTHORITY_REPO="$STALE" AMUX_AUTHORITY_WORKTREE="$WORK" AMUX_AUTHORITY_MARKER="$MARKER" \
  AMUX_AUTHORITY_LOG="$LOG" AMUX_RS_ACTIVATION_REF=refs/amux/test-trial AMUX_CI_VERDICT_CMD="$TMP/verdict-asked" \
  AMUX_CI_VERDICT_CACHE="$TMP/ci-cache" AMUX_RS_HEALTH_URL="file://$TMP/health.json" bash "$LAUNCHER"; }
lo_run; lo_run
expect test "$(grep -c -x "$LO_TIP" "$TMP/asked")" = 0
expect grep -q -x "$LO_PARENT" "$TMP/asked"
expect test "$(grep -c "$LO_TIP is on no remote branch.*verdict=ci_gate_local_only" "$LOG")" = 1
expect grep -q "repo=$WORK sha=$LO_PARENT" "$TRACE"
# Once the local gate has passed it, it is green without asking anyone.
echo green > "$TMP/ci-cache/checks/$LO_TIP"; : > "$TRACE"; : > "$TMP/asked"
lo_run
expect grep -q "repo=$WORK sha=$LO_TIP" "$TRACE"
expect test "$(grep -c -x "$LO_TIP" "$TMP/asked")" = 0

# THE UPDATER FETCHES ITS OWN REF (2026-12-23). A self-hosted install where
# nobody lands amux work never moved origin/main, so it never updated. Main
# moves on the remote ONLY (no hand fetch); the launcher must fetch it, build
# it, and leave the configured checkout's HEAD, index and files alone.
echo "{\"commit_full\":\"$ELECTED\"}" > "$TMP/health.json"
git -C "$STALE" checkout -q stale/local
FETCH_BASE=$(git -C "$STALE" rev-parse origin/main)
F1=$(cd "$AUTH" && echo f1 > f1.txt && git add -A && git -c user.name=test -c user.email=test@example.com commit -qm f1 && git rev-parse HEAD)
echo "uncommitted" > "$STALE/dirty.txt"; git -C "$STALE" add dirty.txt
fetch_run() { AMUX_AUTHORITY_FETCH="${FETCH_ON:-1}" AMUX_AUTHORITY_FETCH_STAMP="$TMP/fetch.stamp" \
  AMUX_AUTHORITY_FETCH_INTERVAL_S="${FETCH_INTERVAL:-300}" run_launcher; }
# Off switch first: nothing fetched, the old ref is built.
: > "$LOG"; : > "$TRACE"; rm -f "$TMP/fetch.stamp"
FETCH_ON=0 fetch_run
expect test "$(git -C "$STALE" rev-parse origin/main)" = "$FETCH_BASE"
expect test "$(grep -c "sha=$F1" "$TRACE")" = 0
expect test ! -e "$TMP/fetch.stamp"
# On: fetched, logged, and the new commit is what the gate elects.
: > "$LOG"; : > "$TRACE"
fetch_run
expect test "$(git -C "$STALE" rev-parse origin/main)" = "$F1"
expect grep -q "repo=$WORK sha=$F1" "$TRACE"
expect grep -q "FETCHED origin/main .*verdict=authority_fetch_moved" "$LOG"
# Fetch only: the checkout's branch, staged file and worktree are untouched.
expect test "$(git -C "$STALE" rev-parse HEAD)" = "$STALE_SHA"
expect test "$(git -C "$STALE" diff --cached --name-only)" = dirty.txt
expect test ! -e "$STALE/f1.txt"
# Bounded: within the interval the next pass does not fetch again.
F2=$(cd "$AUTH" && echo f2 > f2.txt && git add -A && git -c user.name=test -c user.email=test@example.com commit -qm f2 && git rev-parse HEAD)
: > "$LOG"
fetch_run
expect test "$(git -C "$STALE" rev-parse origin/main)" = "$F1"
# Past the interval it does.
FETCH_INTERVAL=0 fetch_run
expect test "$(git -C "$STALE" rev-parse origin/main)" = "$F2"
# A failed fetch is logged and the pass goes on with the ref it has.
git -C "$STALE" remote set-url origin "$TMP/no-such-remote"
: > "$LOG"; : > "$TRACE"
FETCH_INTERVAL=0 fetch_run
expect grep -q "FETCH of origin/main failed.*verdict=authority_fetch_failed" "$LOG"
expect grep -q "repo=$WORK sha=$F2" "$TRACE"
# Fast-forward only: a rewritten remote main is refused, never adopted.
git -C "$STALE" remote set-url origin "$AUTH"
REWRITE=$(cd "$AUTH" && git checkout -q --detach "$F1" && echo rw > rw.txt && git add -A \
  && git -c user.name=test -c user.email=test@example.com commit -qm rewrite && git rev-parse HEAD)
git -C "$AUTH" update-ref refs/heads/main "$REWRITE"; git -C "$AUTH" checkout -q main
: > "$LOG"
FETCH_INTERVAL=0 fetch_run
expect test "$(git -C "$STALE" rev-parse origin/main)" = "$F2"
expect grep -q "verdict=authority_fetch_failed" "$LOG"
git -C "$STALE" reset -q dirty.txt; rm -f "$STALE/dirty.txt"

echo "test-build-activation-launcher: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
