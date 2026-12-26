#!/usr/bin/env bash
# What a deploy leaves to clean up, after it is live: superseded incremental trees and an
# oversized debug cache. Started by rust-auto-build.sh from a temporary copy, in a session of
# its own.
#
#   deploy-housekeeping.sh <repo> <target> <build start> <sha> <log> <build lock>
#
# It holds no lock a build needs. When a build takes the lock it stops at the next tree and
# leaves the rest for after that deploy.
set -uo pipefail
REPO="${1:?repo}"; TARGET="${2:?target}"; SINCE="${3:?since}"; SHA="${4:?sha}"; LOG="${5:?log}"; LOCK="${6:?lock}"
# Background CPU and disk priority from the first instruction, for everything below.
if [ -x /usr/sbin/taskpolicy ] && [ -z "${AMUX_HOUSEKEEPING_BG:-}" ]; then
  AMUX_HOUSEKEEPING_BG=1 exec /usr/sbin/taskpolicy -b /usr/bin/nice -n 19 bash "$0" "$@"
fi
[ -z "${AMUX_HOUSEKEEPING_SELF:-}" ] || [ "$AMUX_HOUSEKEEPING_SELF" != "$0" ] || rm -f -- "$0"
export PATH="$HOME/.cargo/bin:/usr/local/bin:/usr/bin:/bin"
say() { echo "== $(date '+%F %T') HOUSEKEEPING $SHA $*" >> "$LOG"; }
ONE="$HOME/.amux/deploy-housekeeping.lock"; [ -d "$HOME/.amux" ] || exit 0
if ! mkdir "$ONE" 2>/dev/null; then
  before=$(cat "$ONE/pid" 2>/dev/null || true)
  if [ -n "$before" ] && kill -0 "$before" 2>/dev/null; then say "skipped: the one before is still running verdict=deploy_housekeeping_skipped"; exit 0; fi
  rm -rf "$ONE"; mkdir "$ONE" 2>/dev/null || exit 0
fi
echo $$ > "$ONE/pid"; trap 'rm -rf "$ONE"' EXIT
t0=$(date +%s); yielded=0
out=$(AMUX_PRUNE_STOP_FOR="$LOCK" bash "$REPO/scripts/prune-superseded-incremental.sh" "$TARGET/deploy/incremental" "$SINCE" 2>&1 | tail -1); say "$out"
t1=$(date +%s)
if [ -d "$LOCK" ]; then yielded=1
elif [ -f "$REPO/scripts/deploy-reclaim.sh" ] && bash -n "$REPO/scripts/deploy-reclaim.sh" 2>/dev/null; then
  . "$REPO/scripts/deploy-reclaim.sh"
  reclaim_oversized_debug >> "$LOG" 2>&1
fi
deploy_gb=$(du -sk "$TARGET/deploy" 2>/dev/null | awk '{print int($1/1048576)}')
say "done after the activation: prune_s=$(( t1 - t0 )) debug_s=$(( $(date +%s) - t1 )) yielded_to_a_build=$yielded deploy_cache_gb=${deploy_gb:-unmeasured} free_gb=$(df -Pk "$HOME" | awk 'NR==2{print int($4/1048576)}') verdict=deploy_housekeeping_done"
