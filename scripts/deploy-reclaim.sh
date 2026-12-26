# shellcheck shell=bash
# Sourced, never run: how the builder clears build caches. rust-auto-build.sh uses it before a
# build when the disk is short, deploy-housekeeping.sh after an activation. Needs REPO, the
# checkout whose cargo-target-guard.py decides.
# ATE-92 supersedes AF-415: disk pressure never authorizes deleting a live
# build. Guard and mutate in ONE process, holding the shared lifetime lease
# and Cargo locks through cleanup. A failed probe is a deferral too.
reclaim_target() {
  local root="$1" candidate="$2" result
  # Existing deterministic test seam may force a refusal, never bypass a real
  # process/lock check by setting the override empty.
  RECLAIM_DEFERRED=1
  # Test seam: a peer that "finishes" when the test deletes this file.
  local peer_override="${AMUX_BUILD_PEER_PIDS_OVERRIDE:-}"
  if [ -n "${AMUX_BUILD_PEER_PIDS_FILE:-}" ] && [ -s "$AMUX_BUILD_PEER_PIDS_FILE" ]; then
    peer_override=$(cat "$AMUX_BUILD_PEER_PIDS_FILE")
  fi
  if [ -n "$peer_override" ]; then
    [ "${RECLAIM_QUIET:-0}" = 1 ] || echo "== WARN cargo_reclaim_deferred DEFERRED: peer build(s) in flight (pid $peer_override); retry after builds finish."
    return 0
  fi
  local guard_cmd=(python3 "$REPO/scripts/cargo-target-guard.py" clear --target "$root" --path "$candidate")
  [ "${AMUX_RS_DISK_CLEAR_DRYRUN:-}" != 1 ] || guard_cmd+=(--dry-run)
  RECLAIM_LAST=""
  if result=$("${guard_cmd[@]}"); then
    RECLAIM_DEFERRED=0
    echo "== cargo_reclaim_result path=$candidate $result"
  else
    RECLAIM_LAST="$result"
    [ "${RECLAIM_QUIET:-0}" = 1 ] || echo "== WARN cargo_reclaim_deferred DEFERRED path=$candidate $result; retry after builds finish."
  fi
}
# One try per builder run lost every time on 2026-10-27: a lane ran cargo
# back to back, the debug lock was held at each 60s run, and debug/ grew to
# 64G while the Mac fell to 5.8G free. Retrying the same guarded clear every
# 2s found a gap within minutes. So while debug/ is over its cap, keep
# trying for a bounded window (it delays this run's build by at most that
# window, and only while the cache is oversized). The guard still decides:
# nothing is cleared while a build holds the target.
reclaim_debug_with_retries() { # <root> <path>
  local tries=0 window=${AMUX_BUILD_RECLAIM_WINDOW_S:-45} poll=${AMUX_BUILD_RECLAIM_POLL_S:-2} started=$SECONDS
  while :; do
    tries=$((tries+1))
    RECLAIM_QUIET=1 reclaim_target "$1" "$2"
    [ "$RECLAIM_DEFERRED" = 1 ] || { echo "== cargo_reclaim_retry verdict=cleared attempts=$tries waited_s=$((SECONDS-started))"; return 0; }
    [ "${AMUX_RS_DISK_CLEAR_DRYRUN:-}" != 1 ] || break
    [ $((SECONDS-started)) -lt "$window" ] || break
    sleep "$poll"
  done
  echo "== WARN cargo_reclaim_deferred DEFERRED path=$2 attempts=$tries waited_s=$((SECONDS-started)) verdict=cargo_reclaim_retry_exhausted last=${RECLAIM_LAST:-peer override}; the guard refused for the whole window, the next run retries."
}
# The cap must sit ABOVE one workspace test build (33-36G measured
# 2026-11-14). At 32 every builder run after a land gate cleared it, the
# next gate rebuilt all of it cold, and the host's free space swung ~35G per
# cycle, which the disk tick escalated three times as an 18-20G/h burn
# (RCAs 20261114-032649, -122821). 44 keeps the warm build and stays under
# the 64G AMUX_CARGO_MAX_TARGET_GB with deploy/ and release/ beside it.
# After the activation, not before the build (2026-12-25): sizing debug/ is a
# 4 s walk at load 113 and a refused clear retries for 45 s, all of it in front
# of a deploy it does nothing for. On low disk it still goes first: clearing it
# is what can spare the shared target below.
reclaim_oversized_debug() {
  local dir="$HOME/.amux/rust-build-target/debug" gb
  [ -d "$dir" ] || return 0
  gb=$(du -sk "$dir" 2>/dev/null | awk '{print int($1/1048576)}')
  if [ "${gb:-0}" -gt "${AMUX_BUILD_DEBUG_CLEAR_ABOVE_GB:-44}" ]; then
    echo "== DEBUG ARTIFACTS: ${gb:-?}GB in $dir. Clearing eligible artifacts only after the Cargo safety guard permits it."
    reclaim_debug_with_retries "$HOME/.amux/rust-build-target" "$dir"
  fi
}
