#!/usr/bin/env bash
# Compile main's tip while its CI runs, so going live is not a build.
#
#   scripts/rust-prebuild.sh <repo> <sha>
#
# Owner, 2026-10-29: "we need to speed up how this works". The activation
# authority deploys the newest commit CI passed, and only then did the builder
# compile it: 4 to 6 minutes (267s and 374s that day) between CI going green
# and the server running it. The authority now starts this script for a tip
# that is still pending. It compiles that commit in the builder's own stable
# directory with the builder's own settings, so when the commit goes green the
# builder's `cargo build` there finds nothing left to do (the stable directory
# keeps cargo's fingerprints; scripts/rust-auto-build.sh "ONE STABLE BUILD
# DIRECTORY"). It installs nothing, writes no stamp and changes no live state:
# the worst a bad prebuild costs is CPU, niced.
#
# It takes the builder's lock (the same mkdir lock, same pid file), so it never
# compiles beside the builder or the disk guard, and skips when the lock is
# held. It skips when disk is below the builder's floor, and it never starts a
# second time for the same commit (the done file). Every outcome is one log
# line with a verdict: prebuild_started, prebuild_done, prebuild_failed,
# prebuild_skipped. A commit is marked done only once it compiled; a failure
# is retried after AMUX_PREBUILD_RETRY_S (600).
set -euo pipefail

# The launcher runs a copy of this file; bash has it open, so it can go now.
[ -z "${AMUX_PREBUILD_SELF:-}" ] || [ "$AMUX_PREBUILD_SELF" != "$0" ] || rm -f -- "$0"

REPO="${1:?repo}"
SHA="${2:?sha}"
LOG="${AMUX_RS_BUILD_LOG:-$HOME/.amux/logs/rust-auto-build.log}"
LOCK="${AMUX_RS_BUILD_LOCK:-$HOME/.amux/rust-build.lock}"
STABLE="${AMUX_DEPLOY_SRC:-$HOME/.amux/deploy-build-src}"
TARGET="${AMUX_DEPLOY_TARGET_DIR:-$HOME/.amux/rust-build-target}"
DONE="${AMUX_PREBUILD_DONE:-$HOME/.amux/prebuild-done}"
export PATH="$HOME/.cargo/bin:/usr/local/bin:/usr/bin:/bin"
mkdir -p "$(dirname "$LOG")"

say() { echo "== $(date '+%F %T') PREBUILD $SHA $*" >> "$LOG"; }

[ "$(cat "$DONE" 2>/dev/null)" != "$SHA" ] || exit 0
# A failure is retried, but not every pass: a commit that does not compile would
# otherwise recompile every minute until its CI resolves (land review F2).
# GNU stat first: GNU `stat -f` means --file-system, exits 0 and prints "File: ...",
# which broke the arithmetic below on Linux CI (unbound variable File).
FAILED="$DONE.failed"
if [ "$(cat "$FAILED" 2>/dev/null)" = "$SHA" ] \
   && [ $(( $(date +%s) - $(stat -c %Y "$FAILED" 2>/dev/null || stat -f %m "$FAILED" 2>/dev/null || echo 0) )) -lt "${AMUX_PREBUILD_RETRY_S:-600}" ]; then
  exit 0
fi
free_gb=$(df -Pk "$HOME" | awk 'NR==2{print int($4/1048576)}')
if [ "${free_gb:-0}" -lt "${AMUX_BUILD_MIN_FREE_GB:-25}" ]; then
  say "skipped: ${free_gb}GB free is under the builder's floor verdict=prebuild_skipped reason=disk"
  exit 0
fi
if ! mkdir "$LOCK" 2>/dev/null; then
  say "skipped: the builder's lock is held (pid $(cat "$LOCK/pid" 2>/dev/null || echo '?')) verdict=prebuild_skipped reason=lock"
  exit 0
fi
OUT=$(mktemp "${TMPDIR:-/tmp}/amux-prebuild.XXXXXX")
trap 'rm -rf "$LOCK"; rm -f "$OUT"' EXIT
echo $$ > "$LOCK/pid"

# The same snapshot the builder makes: hard-reset and cleaned, then the commit.
if [ -d "$STABLE" ] && git -C "$STABLE" rev-parse --is-inside-work-tree >/dev/null 2>&1; then
  git -C "$STABLE" reset -q --hard && git -C "$STABLE" clean -qfdx && git -C "$STABLE" checkout -q --detach "$SHA" \
    || { echo "$SHA" > "$FAILED"; say "skipped: could not check out $SHA in $STABLE verdict=prebuild_skipped reason=checkout"; exit 0; }
else
  git -C "$REPO" worktree add --detach "$STABLE" "$SHA" >/dev/null 2>&1 \
    || { echo "$SHA" > "$FAILED"; say "skipped: could not create $STABLE verdict=prebuild_skipped reason=checkout"; exit 0; }
fi

# BEGIN deploy-hosted-setting (the same block is in rust-auto-build.sh; test-deploy-hosted.py compares them)
# THE HOSTED BUILD (scripts/deploy_hosted.py, .github/workflows/mac-server.yml). Off unless
# AMUX_DEPLOY_HOSTED=1, in the environment or in server.env (read here because the installed
# launcher passes on only the keys it knows). Prints the head start in seconds and returns 0
# when this Mac may use it: none on a quiet Mac, where the local compile starts at once as it
# always did; AMUX_DEPLOY_HOSTED_HEADSTART_S (420) counted from the push on a strained one.
deploy_hosted_head_start() { # <1 when the host is strained>
  local k v f="${AMUX_SERVER_ENV:-$HOME/.amux/server.env}" on="${AMUX_DEPLOY_HOSTED:-}" hs="${AMUX_DEPLOY_HOSTED_HEADSTART_S:-}"
  if [ -r "$f" ]; then
    while IFS='=' read -r k v; do
      v="${v%\"}"; v="${v#\"}"
      case "$k" in
        AMUX_DEPLOY_HOSTED) on="${on:-$v}" ;;
        AMUX_DEPLOY_HOSTED_HEADSTART_S) hs="${hs:-$v}" ;;
      esac
    done < <(grep -E '^AMUX_DEPLOY_HOSTED(_HEADSTART_S)?=' "$f" 2>/dev/null || true)
  fi
  [ "$on" = 1 ] || return 1
  [ "${AMUX_TEST_HOSTED_MAC:-$(/usr/sbin/sysctl -n hw.optional.arm64 2>/dev/null || echo 0)}" = 1 ] || return 1
  case "$hs" in ''|*[!0-9]*) hs=420 ;; esac
  [ "${1:-0}" = 1 ] || hs=0
  echo "$hs"
}
# END deploy-hosted-setting

# The builder's settings (rust-auto-build.sh "THE DEPLOY PROFILE ONLY PAYS OFF
# WITH ITS OWN SETTINGS"): every core on a Mac, niced so the fleet wins.
if [ -n "${AMUX_DEPLOY_JOBS:-}" ]; then JOBS="$AMUX_DEPLOY_JOBS"
elif [ "$(uname -s)" = Darwin ]; then JOBS="$(/usr/sbin/sysctl -n hw.ncpu 2>/dev/null || echo 2)"
else JOBS="${CARGO_BUILD_JOBS:-2}"; fi
NICE="${AMUX_DEPLOY_NICE:-10}"
# On a strained host, the builder's own yield (rust-auto-build.sh strained-yield).
# Until 2026-12-25 a prebuild was killed within a minute, so this never mattered.
LOAD1="${AMUX_TEST_LOAD1:-$(/usr/sbin/sysctl -n vm.loadavg 2>/dev/null | awk '{print $2}' || cut -d' ' -f1 /proc/loadavg 2>/dev/null)}"
CORES="${AMUX_TEST_CORES:-$(/usr/sbin/sysctl -n hw.ncpu 2>/dev/null || getconf _NPROCESSORS_ONLN 2>/dev/null || echo 1)}"
if awk -v l="${LOAD1:-0}" -v c="${CORES:-1}" -v t="${AMUX_DEPLOY_STRAINED_LOAD_PER_CORE:-1.5}" 'BEGIN{exit !(c>0 && t>0 && l/c >= t)}'; then
  STRAINED=1
  [ "${NICE:-0}" -lt 10 ] 2>/dev/null && NICE=10
  HALF=$(( CORES / 2 )); [ "$HALF" -lt 2 ] && HALF=2
  [ "${JOBS:-0}" -gt "$HALF" ] 2>/dev/null && JOBS="$HALF"
fi
# The committed wrapper at this commit, never the shared checkout's.
CARGO="${AMUX_PREBUILD_CARGO:-$STABLE/scripts/safe-cargo.sh}"
say "started jobs=$JOBS nice=$NICE load=${LOAD1:-unread} verdict=prebuild_started"
t0=$(date +%s)
# The hosted build of this commit, beside this one: when it is ready first, this compile
# stops and gives the lock back, and the builder installs that file (it checks the
# attestation again). Nothing is installed from here.
RACE=()
if HEAD_START=$(deploy_hosted_head_start "${STRAINED:-0}") && [ -f "$STABLE/scripts/deploy_hosted.py" ]; then
  sed 1d "${AMUX_RS_BUILD_STAMP:-$HOME/.amux/rust-build-stamp}.includes" > "$OUT.includes" 2>/dev/null || : > "$OUT.includes"
  RACE=(python3 "$STABLE/scripts/deploy_hosted.py" race --repo "$STABLE" --sha "$SHA" --includes "$OUT.includes"
        --head-start "$HEAD_START" --out "$TARGET/hosted/prebuild" --)
fi
rc=0
(cd "$STABLE" && AMUX_CARGO_DEPLOY_TURN=1 CARGO_TARGET_DIR="$TARGET" CARGO_INCREMENTAL=1 CARGO_BUILD_JOBS="$JOBS" ${RACE[@]+"${RACE[@]}"} nice -n "$NICE" "$CARGO" build --profile deploy -p amux-server) > "$OUT" 2>&1 || rc=$?
rm -f "$OUT.includes"
grep -aE '^== .*verdict=deploy_|^== deploy hosted detail' "$OUT" >> "$LOG" || true
if [ "$rc" = 10 ] && [ "${#RACE[@]}" -gt 0 ]; then
  rm -f "$TARGET/hosted/prebuild"
  echo "$SHA" > "$DONE"; rm -f "$FAILED"
  say "done elapsed_s=$(( $(date +%s) - t0 )) source=hosted verdict=prebuild_done"
elif [ "$rc" = 0 ]; then
  echo "$SHA" > "$DONE"; rm -f "$FAILED"
  say "done elapsed_s=$(( $(date +%s) - t0 )) verdict=prebuild_done"
else
  echo "$SHA" > "$FAILED"
  say "failed elapsed_s=$(( $(date +%s) - t0 )) verdict=prebuild_failed (retried after ${AMUX_PREBUILD_RETRY_S:-600}s): $(grep -m1 -E '^error' "$OUT" | cut -c1-200)"
fi
