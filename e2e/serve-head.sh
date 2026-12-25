#!/usr/bin/env bash
# Build and run amux-server for the e2e harness from COMMITTED HEAD (AMUX-2924).
#
# WHY NOT THE WORKING TREE. This is a SHARED checkout — CLAUDE.md's deploy
# section is about several sessions committing to it at once — and playwright's
# webServer used to run `cargo run -p amux-server` right here in it. So any peer
# who happened to be mid-edit when your suite started failed YOUR run, with a
# Rust compile error, against changes that might be JS-only. That happened on
# 2026-08-11: E0432 out of session_verbs.rs during a run whose diff touched only
# app.js and a .spec.ts. `cargo check` passed 40s later, once the peer saved.
#
# The lost minutes are not the point. The danger is that a red e2e run caused by
# a stranger's half-saved file is INDISTINGUISHABLE from a red run caused by
# your own change, so the natural response — doubt your patch — is aimed at the
# wrong thing. Committed source is also what actually ships (the builder deploys
# HEAD, not the tree), so HEAD is the honest thing to test.
#
# THE TRAP THIS COULD HAVE ADDED, and why the notice below is not decoration:
# defaulting to HEAD means uncommitted work is NOT under test. A developer
# iterating on a fix would watch their change have no effect, which is a
# quieter failure than the one being fixed. So a dirty tree is announced
# loudly, by name, every run — and AMUX_E2E_WORKING_TREE=1 opts back in for
# exactly that workflow.
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# One shared target dir, per CLAUDE.md: per-session scratch dirs cost 10-15GB
# each and filled the volume on 2026-08-10. Cargo's build lock makes a
# concurrent build WAIT and then find the work done, which is cheap.
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/.amux/rust-build-target}"

# FLEET ENV MUST NOT LEAK INTO THE THROWAWAY HOME (AC-404). Every fleet session
# exports the shared ~/.amux/server.env into its shell (AMUX_TASK_GUARD=1 among
# others), and the server's effective_env() falls back to the PROCESS env for any
# key the throwaway home's server.env does not set. So a "fresh" e2e server
# inherited the fleet's behavior toggles: settings_task_guard asserts default-OFF,
# read ON, and reds LOCALLY for every session on this box while clean-env CI
# passes — a red indistinguishable from a code regression (2026-09-01, found
# during AC-403's sweep). Keep only what this harness is parameterized by:
# AMUX_HOME + AMUX_RS_PORT + AMUX_RS_NO_LOOPBACK_BYPASS (per-project, from
# playwright.config.ts's webServer env), AMUX_NO_SELF_ADOPT (pinned below), and
# the AMUX_E2E_* opts. Announce the rest by name, since a scrub nobody can see
# is indistinguishable from no scrub.
#
# THE ALLOWLIST MUST COVER EVERY KEY playwright.config.ts PASSES. The first
# version of this scrub missed AMUX_RS_NO_LOOPBACK_BYPASS and ate it, so every
# CI e2e server auth-bypassed loopback and 6 bad-token assertions became checks
# that cannot pass (run 33525151971, the exact failure the config's own comment
# warns about). tests/e2e_env_allowlist.rs now diffs the config's env keys
# against this case line, so adding a key there without adding it here fails
# the check job instead of failing six unrelated specs.
_scrubbed=""
for _k in ${!AMUX_@}; do
  case "$_k" in
    AMUX_HOME|AMUX_RS_PORT|AMUX_RS_NO_LOOPBACK_BYPASS|AMUX_NO_SELF_ADOPT|AMUX_VAULT_KEYSTORE|AMUX_DASHBOARD_DIR|AMUX_OLLAMA_URL|AMUX_GEMINI_BASE|AMUX_OPENAI_BASE|AMUX_ELEVENLABS_BASE|AMUX_APP_PORTS|AMUX_HOME_DEFAULT|AMUX_CRM_MX_CHECK|AMUX_CHAT_CLAUDE_BIN|AMUX_START_MEM_GATE|AMUX_E2E_*) ;;
    *) unset "$_k"; _scrubbed="$_scrubbed $_k" ;;
  esac
done
# No live credential in the developer's shell may reach a test server. The server
# falls back to its process env for any key the throwaway server.env does not set,
# so a worker pane's exports (Stripe live, OpenAI, Gemini, Granola, connector
# tokens) made every connector read as configured with a real key, and a spec
# whose stub base was lost would spend it. CI has none of these; this makes a
# local run match. Same name rule as e2e/chaos/harness.mjs CREDENTIAL_NAME.
for _k in $(compgen -e); do
  [[ "$_k" == AMUX_* ]] && continue
  _u=$(printf '%s' "$_k" | tr '[:lower:]' '[:upper:]')
  if [[ "$_u" =~ (KEY|TOKEN|SECRET|PASSWORD|PASSWD|CREDENTIALS?|_SID)(_|$) ]]; then
    unset "$_k"; _scrubbed="$_scrubbed $_k"
  fi
done
[ -n "$_scrubbed" ] && echo "[e2e] ENV: scrubbed fleet vars:$_scrubbed (a throwaway home must not inherit fleet toggles)"

# A test server answers this machine only. The server binds every interface by
# default (AMUX_RS_BIND, docs/self-hosting.md), and on the owner's Mac each e2e
# run left one listening on the Wi-Fi and tailnet addresses, where the network
# watch reported it. Specs reach it as localhost, which already lands on IPv4.
export AMUX_RS_BIND=127.0.0.1

# WHICH DASHBOARD BYTES THIS SERVER SERVES. CI may boot a server binary main
# compiled (rust.yml server-bin cache) for a PR that changed only the
# dashboard; AMUX_DASHBOARD_DIR then points the server at the PR's static/
# (crates/amux-dashboard/src/lib.rs). It is let through the scrub above, and
# checked here, because a bad path would otherwise surface as a panic inside
# the server rather than as this harness's own error. Unset: the binary's
# embedded copy, as in production. Printed either way (AF-182: an output with
# two states names the one it took).
if [ -n "${AMUX_DASHBOARD_DIR:-}" ]; then
  for _f in app.js sw.js index.html; do
    [ -f "$AMUX_DASHBOARD_DIR/$_f" ] || { echo "[e2e] AMUX_DASHBOARD_DIR=$AMUX_DASHBOARD_DIR has no $_f; refusing to serve a partial dashboard" >&2; exit 1; }
  done
  echo "[e2e] DASHBOARD: served from AMUX_DASHBOARD_DIR=$AMUX_DASHBOARD_DIR, NOT the binary's embedded copy."
else
  echo "[e2e] DASHBOARD: the copy embedded in the server binary."
fi

# AEAB-52. THIS SCRIPT EXISTS TO PIN A SPECIFIC BUILD, so a server that hot-swaps
# itself mid-suite is running a different binary from the one the suite chose.
#
# playwright.config.ts starts THREE of these (desktop 18823, mobile 18833,
# ios-safari 18843). Each builds, every build rewrites the shared binary, and the
# server's 5s SELF_ADOPT loop sees its own mtime move and exec's — refusing
# connections for ~1s. Whichever specs are mid-`page.goto` fail with
# ERR_CONNECTION_REFUSED. That was three days of "flaky" desktop failures: 3, then
# 9 on a re-run of the SAME commit, then 2, then 2.
#
# The signature, execs per port against start order in run 32645871348:
#     18823 desktop (1st) -> 2      18833 mobile (2nd) -> 1      18843 ios (3rd) -> 0
# Each server exec's once per server started after it; the last never does.
#
# Set here rather than in playwright.config.ts because THIS is the script that
# pins the build — anything else launching a pinned server gets it for free, and
# the config cannot forget.
#
# A SECOND COPY WAS ADDED TO playwright.config.ts AND REMOVED AGAIN (AF-185). It
# was written from a CI log that predated this line by twenty minutes, which is
# the trap worth naming: a failure you can read in a job log is not a failure the
# current tree has, and the log gives no hint that the tree moved. The copy was
# also INERT — this `export` runs inside the process the config launches, so it
# overrides whatever the config passed in, and the redundant setting could never
# have taken effect even if the two disagreed. If you are here because a run
# shows `binary changed on disk`, check the run's created_at against this line's
# commit before patching anything.
export AMUX_NO_SELF_ADOPT=1

# A throwaway home is not enough isolation: tmux, process tables, hook files and
# provider credentials are host-wide. Without the process-wide fleet switch,
# three browser-test servers run cleanup/autofix/invariant loops against the real
# machine and write those findings into their temporary boards. The registry
# keeps every suppressed job visible with this exact reason, so isolation does
# not turn monitoring into a silent absence.
export AMUX_ISOLATED=1

# AMUX_ISOLATED stops the loops, not the fleet reads. Started from a worker's
# pane, this server inherited $TMUX and the fleet shim on PATH, so it listed
# and captured every real worker's pane (about 15 wrapper processes a sweep,
# 274% CPU averaged over 30s on 2026-10-26, cpu RCA 20261026-100223) and made
# any session a test created in the fleet's own tmux server. It gets a private
# tmux server in its throwaway home instead.
unset TMUX TMUX_PANE
export TMUX_TMPDIR="$AMUX_HOME/tmux"
mkdir -p "$TMUX_TMPDIR"
echo "[e2e] tmux: a private server under $TMUX_TMPDIR, so the fleet's panes are not read or written (verdict=e2e_tmux_private)."
# A spec that needs a live pane (sidecars, real worker starts) asks for spawns with
# AMUX_E2E_TMUX_SPAWN=1. They land on the private server above, never the fleet's, which is the
# isolation the throwaway-home refusal (backend/tmux_health.rs SPAWN_OVERRIDE) exists to demand.
if [ "${AMUX_E2E_TMUX_SPAWN:-}" = 1 ]; then
  export AMUX_ALLOW_TMUX_SPAWN_FROM_TEST_HOME=1
  echo "[e2e] tmux: spawns allowed on the private server (AMUX_E2E_TMUX_SPAWN=1, verdict=e2e_tmux_spawn_allowed)."
fi

dirty="$(git -C "$REPO" status --porcelain -- crates/ Cargo.toml Cargo.lock 2>/dev/null || true)"

# CI builds the server ONCE per run (rust.yml `server-bin`) and hands every
# e2e shard the binary. Each shard used to compile it itself, about 6 of a
# shard's ~20 minutes, seven times over.
# THE SERVER'S HOME IS A THROWAWAY TOO. With the developer's own, each test server
# read their Claude history (20,792 conversations, up to 14 s, and the first worker
# list waits for it) and each test worker loaded their shell setup (up to 57 s), so
# worker specs timed out on a fleet Mac and never in CI (2026-12-19). Only the
# server gets it: cargo and the build cache above still use the real one. Beside
# AMUX_HOME, since amux never publishes a file inside its own folder.
serve() {
  mkdir -p "$AMUX_HOME-user"
  # CI's checkout belongs to another user and git trusts it only through the real home's
  # safe.directory, so with this home git refused it and every repository read as "not a
  # repository" (create-worktree-optout, red on main from 5523597af to edba20a4d).
  # Two runs can share this home, so a failed write (the config is locked) warns
  # instead of stopping the server.
  HOME="$AMUX_HOME-user" git config --global --get-all safe.directory 2>/dev/null | grep -qxF "$REPO" \
    || HOME="$AMUX_HOME-user" git config --global --add safe.directory "$REPO" \
    || echo "[e2e] could not mark $REPO safe for git in $AMUX_HOME-user (verdict=e2e_safe_directory_unset)" >&2
  echo "[e2e] HOME: $AMUX_HOME-user for the server and its workers (verdict=e2e_home_private)."
  HOME="$AMUX_HOME-user" exec "$1"
}

if [ -n "${AMUX_E2E_SERVER_BIN:-}" ]; then
  [ -x "$AMUX_E2E_SERVER_BIN" ] || { echo "[e2e] AMUX_E2E_SERVER_BIN is not an executable: $AMUX_E2E_SERVER_BIN" >&2; exit 1; }
  echo "[e2e] SOURCE: prebuilt server $AMUX_E2E_SERVER_BIN (built once for this CI run)."
  serve "$AMUX_E2E_SERVER_BIN"
fi
if [ "${AMUX_E2E_WORKING_TREE:-0}" = "1" ]; then
  echo "[e2e] SOURCE: the WORKING TREE at $REPO — NOT committed HEAD (AMUX_E2E_WORKING_TREE=1)."
  echo "[e2e] A peer mid-edit in this shared checkout can fail this run; that is the trade you asked for."
  exec cargo run -p amux-server
fi

if [ -n "$dirty" ]; then
  echo "[e2e] ─────────────────────────────────────────────────────────────────"
  echo "[e2e] BUILDING FROM COMMITTED HEAD ($(git -C "$REPO" rev-parse --short HEAD))."
  echo "[e2e] These UNCOMMITTED rust changes are NOT under test:"
  echo "$dirty" | sed 's/^/[e2e]   /'
  echo "[e2e] Commit them, or re-run with AMUX_E2E_WORKING_TREE=1 to test the tree."
  echo "[e2e] ─────────────────────────────────────────────────────────────────"
fi

# A STABLE worktree, re-pointed at HEAD each run rather than created per run:
# `worktree add` costs real time and a per-run temp dir leaks when playwright
# kills this process (it kills the server, it does not run our cleanup).
WT="${AMUX_E2E_WORKTREE_DIR:-$HOME/.amux/e2e-worktree}"
SHA="$(git -C "$REPO" rev-parse HEAD 2>/dev/null || true)"

# FALL BACK TO THE TREE RATHER THAN FAILING TO START. `set -e` plus a git that
# cannot make a worktree — a shallow CI checkout, a read-only $HOME, a git too
# old — would otherwise kill this script, and playwright reports that as
# "Process from config.webServer was not able to start", which reads as a
# broken harness rather than a git problem. On CI the tree IS HEAD, so the
# fallback is exact there; locally it is the old behaviour with a loud line
# saying so. Degrading to the previous behaviour beats refusing to run.

# ONE WORKTREE, MANY COMMITS: THE LOCK COVERS CHECKOUT, BUILD AND COPY.
#
# Three copies of this script start per playwright run (one server per project),
# and every lane's land gate runs one from its own composed tree, each at a
# different HEAD. They all share $WT. The lock used to cover only the git
# checkout, and `cargo run` then built whatever $WT held by the time cargo read
# it. So a second gate re-pointing $WT between our checkout and our build handed
# us ITS server, with ITS dashboard embedded, and every spec for the code under
# test failed while the older specs passed (2026-10-31: two gates for different
# changes, four new specs red in each, all green when rerun alone). The script
# also gave up waiting after 120s and proceeded unlocked.
#
# Now the holder checks out, builds and copies the binary to a per-commit path
# under the lock, and exec's that copy. A later run for the same commit (the
# other two projects, a retry) finds the copy and skips the lock entirely; a run
# for another commit waits for the build. A copy, because the target dir's
# binary is rewritten by the next build while this server still needs to start.
#
# mkdir, not flock: `flock(1)` is util-linux and is NOT on macOS, where most of
# this fleet runs. mkdir is atomic on every POSIX filesystem. The holder touches
# the lock while it builds, so a lock untouched for 5 minutes belongs to a run
# that was killed and is reclaimed.
LOCK="${WT}.lock"
BIN_CACHE="${AMUX_E2E_HEAD_BIN_DIR:-$HOME/.amux/e2e-head-bin}"
BIN="$BIN_CACHE/$SHA/amux-server"
LOCK_WAIT_MAX="${AMUX_E2E_LOCK_WAIT_S:-1800}"
acquire_lock() {
  local waited=0
  while ! mkdir "$LOCK" 2>/dev/null; do
    [ -x "$BIN" ] && return 2
    if [ -n "$(find "$LOCK" -maxdepth 0 -mmin +5 2>/dev/null)" ]; then
      echo "[e2e] stale worktree lock (untouched >5min), reclaiming: $LOCK ($(cat "$LOCK/holder" 2>/dev/null || echo 'no holder'))"
      rm -rf "$LOCK"
      continue
    fi
    if [ $((waited % 30)) -eq 0 ]; then
      echo "[e2e] waiting for the HEAD build lock, held by: $(cat "$LOCK/holder" 2>/dev/null || echo unknown) (${waited}s)"
    fi
    sleep 1
    waited=$((waited + 1))
    if [ "$waited" -ge "$LOCK_WAIT_MAX" ]; then
      # Building unlocked is the race this lock exists to stop, so refuse.
      echo "[e2e] the HEAD build lock was held ${waited}s by a live run; refusing to build $SHA unlocked (verdict=e2e_head_lock_timeout)" >&2
      exit 1
    fi
  done
  echo "$$ $SHA $(date +%s) $REPO" > "$LOCK/holder"
  return 0
}

# Release only a lock this process holds, and disarm the trap that calls this:
# a fallback path returns with the trap still set, and by the time the script
# exits another run may hold the lock (land review F1).
_unlock() {
  trap - EXIT INT TERM
  [ -n "${_toucher:-}" ] && kill "$_toucher" 2>/dev/null
  _toucher=""
  [ "$(cut -d' ' -f1 "$LOCK/holder" 2>/dev/null)" = "$$" ] && rm -rf "$LOCK"
  return 0
}

# Build $SHA into $BIN under the lock. Returns non-zero only when no worktree
# can be made, so the caller falls back to the working tree.
build_head() {
  [ -n "$SHA" ] || return 1
  local rc=0
  acquire_lock || rc=$?
  [ "$rc" -eq 2 ] && return 0
  [ -x "$BIN" ] && { _unlock; return 0; }
  trap '_unlock' EXIT INT TERM
  ( while kill -0 $$ 2>/dev/null; do touch "$LOCK" 2>/dev/null; sleep 20; done ) </dev/null >/dev/null 2>&1 &
  _toucher=$!
  if [ ! -e "$WT/.git" ]; then
    rm -rf "$WT"
    git -C "$REPO" worktree add --detach "$WT" "$SHA" >/dev/null 2>&1 || { _unlock; return 1; }
  else
    git -C "$WT" checkout --detach "$SHA" >/dev/null 2>&1 || {
      git -C "$REPO" worktree remove --force "$WT" >/dev/null 2>&1 || rm -rf "$WT"
      git -C "$REPO" worktree add --detach "$WT" "$SHA" >/dev/null 2>&1 || { _unlock; return 1; }
    }
  fi
  [ -f "$WT/Cargo.toml" ] || { _unlock; return 1; }
  # The worktree build gets its OWN target dir (AMUX-2961). Sharing the fleet's
  # dir looked like the rule — but cargo dep-info records ABSOLUTE source paths,
  # so after a worktree build, a `cargo build` from the repo compares mtimes of
  # the WORKTREE's files, sees them unchanged, and no-ops in 0.13s — silently
  # handing back HEAD's binary while the caller believes they built their tree.
  # One extra bounded cache dir is the price of the two source trees never
  # sharing fingerprints.
  local target="${AMUX_E2E_HEAD_TARGET_DIR:-$HOME/.amux/rust-build-target-e2e-head}"
  echo "[e2e] building $SHA in $WT"
  ( cd "$WT" && CARGO_TARGET_DIR="$target" cargo build -p amux-server ) || { _unlock; echo "[e2e] cargo build of $SHA failed" >&2; exit 1; }
  local built
  built="$(git -C "$WT" rev-parse HEAD 2>/dev/null || true)"
  if [ "$built" != "$SHA" ]; then
    _unlock
    echo "[e2e] the worktree moved to ${built:-?} during the build of $SHA; refusing to serve it (verdict=e2e_head_build_moved)" >&2
    exit 1
  fi
  mkdir -p "$BIN_CACHE/$SHA"
  cp "$target/debug/amux-server" "$BIN.tmp.$$" && mv -f "$BIN.tmp.$$" "$BIN"
  # Keep the eight newest commits' servers; each is one debug binary.
  ls -1t "$BIN_CACHE" 2>/dev/null | tail -n +9 | while read -r old; do rm -rf "${BIN_CACHE:?}/$old"; done
  _unlock
  return 0
}

if build_head; then
  # SAY WHICH SOURCE THIS RUN ACTUALLY BUILT, ALWAYS (AF-182, third instance).
  # This script has three sources: committed HEAD, the working tree via
  # AMUX_E2E_WORKING_TREE=1, and the working tree via the fallback below. All
  # three look the same in the common case, so the run's own log has to say
  # which one it took (ethos rule 4).
  echo "[e2e] SOURCE: committed HEAD $(git -C "$REPO" rev-parse --short HEAD) (server $BIN, built in worktree $WT)."
  # The server reads its working directory (self_update, fs), and it always ran
  # from the worktree.
  cd "$WT" 2>/dev/null || cd "$REPO"
  serve "$BIN"
fi
echo "[e2e] WARNING: could not prepare a HEAD worktree at $WT — falling back to the WORKING TREE."
echo "[e2e] On CI the tree is HEAD so this is exact; on a shared checkout a peer mid-edit can fail this run."
# Same line as the success branch, deliberately — a reader grepping SOURCE finds
# one of the two in every run, rather than finding it only when things went well.
echo "[e2e] SOURCE: the WORKING TREE at $REPO — NOT committed HEAD."
exec cargo run -p amux-server
