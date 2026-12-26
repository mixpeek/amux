#!/usr/bin/env bash
# Link the tested executable privately: another checkout can rewrite the shared
# Cargo binary while a suite is running. Dependency artifacts still share the
# sanctioned target. All server state and tmux sockets are disposable fixtures.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
ARTIFACT_DIR="${AMUX_RECOVERY_ARTIFACT_DIR:-$(mktemp -d "${TMPDIR:-/tmp}/amux-recovery.XXXXXX")}"
mkdir -p "$ARTIFACT_DIR"
ARTIFACT_DIR="$(cd "$ARTIFACT_DIR" && pwd)"
BINARY="$ARTIFACT_DIR/amux-server"
scripts/safe-cargo.sh rustc -p amux-server --bin amux-server -- "--emit=link=$BINARY" 2>&1 | tee "$ARTIFACT_DIR/build.log"
python3 - "$BINARY" > "$ARTIFACT_DIR/binary.sha256" <<'PY'
import hashlib, pathlib, sys
p=pathlib.Path(sys.argv[1]); print(hashlib.sha256(p.read_bytes()).hexdigest(), p)
PY
# One failing part does not hide the rest: on 2026-12-26 a connector test ended this script
# for 10 pushes in a row and no scenario below ran. Every part runs, and all failures are named.
failed=()
AMUX_RESTART_BIN="$BINARY" scripts/test-contended.sh -p amux-server --test restart_persistence -- --nocapture 2>&1 | tee "$ARTIFACT_DIR/restart.log" || failed+=(restart_persistence)
# AF-1056: the tmux control-mode client against a PRIVATE tmux server, under the
# shape that crashed the fleet's server on 2026-10-29 (sessions closing under the
# client, the client SIGKILLed mid-command). The server must survive every round,
# or the test names the crash. No TMUX: it must never see the fleet's server.
env -u TMUX scripts/test-contended.sh -p amux-server --test tmux_control_chaos -- --ignored --nocapture 2>&1 | tee "$ARTIFACT_DIR/tmux-control-chaos.log" || failed+=(tmux_control_chaos)
# Each scenario owns its HOME, port and tmux socket (e2e/chaos/harness.mjs), so
# they run side by side. Serially they took about 7 of this job's 13 minutes.
# AMUX_CHAOS_JOBS caps concurrency (default: CPU count, at most 4).
CHAOS_SCENARIOS=(
  e2e/chaos/orchestration-recovery.mjs orchestration
  e2e/chaos/orchestration-pool-recovery.mjs pool
  e2e/chaos/review-capacity-recovery.mjs review-capacity
  e2e/chaos/api-error-background-recovery.mjs api-error
  e2e/chaos/auto-resume-handoff-recovery.mjs auto-resume-handoff
  e2e/chaos/conversation-recycle-recovery.mjs conversation-recycle
  e2e/chaos/maintenance-recovery.mjs maintenance
  e2e/chaos/messages-beside-restart.mjs messages-beside
  e2e/chaos/native-launch.mjs native-launch
  e2e/chaos/observed-edits-identity-recovery.mjs observed-edits
  e2e/chaos/scheduler-dispatch-recovery.mjs scheduler-dispatch
  e2e/chaos/peer-receive-recovery.mjs peer-receive
  e2e/chaos/server-crash.mjs server-crash
  e2e/chaos/request-durability.mjs request-durability
  e2e/chaos/release-durability.mjs release-durability
  e2e/chaos/worker-states.mjs worker-states
  e2e/chaos/worker-group-boundary-recovery.mjs worker-group-boundary
  e2e/chaos/directive-recovery.mjs directive
  e2e/chaos/worker-identity-default.mjs worker-identity-default
  e2e/chaos/anonymous-not-owner.mjs anonymous-not-owner
  e2e/chaos/loopback-not-trusted.mjs loopback-not-trusted
  e2e/chaos/connector-token-scope.mjs connector-token-scope
  e2e/chaos/published-app-api.mjs published-app-api
  e2e/chaos/email-approval-scope.mjs email-approval-scope
  e2e/chaos/ledger.mjs ledger
  e2e/chaos/trace-id.mjs trace-id
  e2e/chaos/cli-otel.mjs cli-otel
  e2e/chaos/ledger-checkpoints.mjs ledger-checkpoints
  e2e/chaos/capabilities.mjs capabilities
  e2e/chaos/approval-cards.mjs approval-cards
  e2e/chaos/schedule-authority.mjs schedule-authority
  e2e/chaos/instruction-provenance.mjs instruction-provenance
  e2e/chaos/agent-commit-identity.mjs agent-commit-identity
  e2e/chaos/cli-sandbox.mjs cli-sandbox
  e2e/chaos/customer-isolation.mjs customer-isolation
  e2e/chaos/encryption-at-rest.mjs encryption-at-rest
  e2e/chaos/audit-governance.mjs audit-governance
  e2e/chaos/sso-mfa-scim.mjs sso-mfa-scim
  e2e/chaos/compliance.mjs compliance
  e2e/chaos/land-startup-recovery.mjs land-startup
  e2e/chaos/land-red-recovery.mjs land-red
  e2e/chaos/sessions-snapshot-restart.mjs sessions-snapshot
  e2e/chaos/versions-recovery.mjs versions-recovery
  e2e/chaos/server-down-workers.mjs server-down-workers
)
CHAOS_JOBS="${AMUX_CHAOS_JOBS:-$(n=$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo 2); echo $(( n > 4 ? 4 : n )))}"
chaos_pids=(); chaos_names=(); chaos_failed=()
chaos_reap() {  # wait for the oldest running scenario and record its status
  local pid="${chaos_pids[0]}" name="${chaos_names[0]}"
  chaos_pids=("${chaos_pids[@]:1}"); chaos_names=("${chaos_names[@]:1}")
  if wait "$pid"; then echo "chaos PASS $name"; else echo "chaos FAIL $name (see $ARTIFACT_DIR/$name.log)"; chaos_failed+=("$name"); fi
}
for ((i = 0; i < ${#CHAOS_SCENARIOS[@]}; i += 2)); do
  script="${CHAOS_SCENARIOS[i]}" name="${CHAOS_SCENARIOS[i+1]}"
  (( ${#chaos_pids[@]} >= CHAOS_JOBS )) && chaos_reap
  AMUX_CHAOS_BINARY="$BINARY" node "$script" > "$ARTIFACT_DIR/$name.log" 2>&1 &
  chaos_pids+=("$!"); chaos_names+=("$name")
done
while (( ${#chaos_pids[@]} )); do chaos_reap; done
for ((i = 1; i < ${#CHAOS_SCENARIOS[@]}; i += 2)); do
  printf '===== %s =====\n' "${CHAOS_SCENARIOS[i]}"; cat "$ARTIFACT_DIR/${CHAOS_SCENARIOS[i]}.log"
done
if (( ${#chaos_failed[@]} )); then failed+=("${chaos_failed[@]}"); fi
python3 scripts/test-orch-pace-scope.py 2>&1 | tee "$ARTIFACT_DIR/scope.log" || failed+=(orch-pace-scope)
bash scripts/test-orch-pace-proof.sh 2>&1 | tee "$ARTIFACT_DIR/pace.log" || failed+=(orch-pace-proof)
python3 - "$BINARY" "$ARTIFACT_DIR/binary.sha256" <<'PY'
import hashlib, pathlib, sys
actual=hashlib.sha256(pathlib.Path(sys.argv[1]).read_bytes()).hexdigest()
expected=pathlib.Path(sys.argv[2]).read_text().split()[0]
assert actual == expected, 'tested binary changed while the recovery suite ran'
print('recovery binary identity: unchanged', actual)
PY
if (( ${#failed[@]} )); then echo "recovery parts failed: ${failed[*]}" >&2; exit 1; fi
printf 'Recovery verification passed; retained artifacts: %s\n' "$ARTIFACT_DIR"
