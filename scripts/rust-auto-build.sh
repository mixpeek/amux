#!/usr/bin/env bash
# Auto-build for the Rust server (the "server adopts every change" seam).
#
# Run by com.amux.server-rs-builder every 60s: when the committed Rust
# source has moved since the last successful build, rebuild release and
# install the binary; the running server notices its own binary changed and
# exits for launchd to relaunch (self-adoption in amux-server/src/lib.rs).
#
# COMMITTED source only — building the working tree would ship half-typed
# code from any session on this shared checkout. A commit is the unit of
# "there is a change to adopt", mirroring how the Python server's file-save
# reload is bounded by whole-file saves.
set -euo pipefail

# launchd does NOT inherit the shell PATH (the restic lesson in ~/Dev/CLAUDE.md
# — same class, same fix): name the toolchain absolutely.
export PATH="$HOME/.cargo/bin:/usr/local/bin:/usr/bin:/bin"

# The repo is wherever this script lives (scripts/ under the checkout), so a
# clone installed via ./install.sh builds ITSELF rather than a hardcoded
# developer path. Env overrides exist for the temp-prefix install self-test.
REPO="${AMUX_REPO:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}"
INSTALL="${AMUX_RS_INSTALL:-$HOME/.local/bin/amux-server-rs}"
STAMP="${AMUX_RS_BUILD_STAMP:-$HOME/.amux/rust-build-stamp}"
LOG="${AMUX_RS_BUILD_LOG:-$HOME/.amux/logs/rust-auto-build.log}"
mkdir -p "$(dirname "$LOG")" "$(dirname "$INSTALL")"

LOCK="${AMUX_RS_BUILD_LOCK:-$HOME/.amux/rust-build.lock}"

# ONE cleanup handler, set once. A second `trap ... EXIT` REPLACES the first
# rather than adding to it, so the worktree trap that used to live inside the
# block below would have silently discarded any lock release installed before
# it — the lock would leak on every run and the second invocation would be
# blocked forever. Everything that needs unwinding goes here.
cleanup() {
  if [ -n "${WORK:-}" ] && [ -z "${WORK_STABLE:-}" ]; then
    git -C "$REPO" worktree remove --force "$WORK" 2>/dev/null || true
    rm -rf "$WORK"
  fi
  [ -n "${BUILD_OUT:-}" ] && rm -f "$BUILD_OUT"
  [ -n "${INSTALL_TMP:-}" ] && rm -f "$INSTALL_TMP"
  [ -n "${LOCK_HELD:-}" ] && rm -rf "$LOCK"
  [ -n "${HB_PID:-}" ] && { kill "$HB_PID" 2>/dev/null || true; }
  return 0   # a falsey last test must not make the trap itself fail under set -e
}
trap cleanup EXIT

# Shell schedule runs still running that started within the last $1 seconds,
# as comma-joined schedule ids (empty when none, or when the server cannot
# be read: an unreadable scheduler must not hold deploys).
shell_runs_in_flight() {
  local window="$1"
  curl -sk --max-time 5 "${AMUX_RS_RUNS_URL:-$(server_api_base)/api/schedules/runs?limit=200}" 2>/dev/null \
    | python3 -c '
import json,sys,time
try: rows=json.load(sys.stdin)
except Exception: raise SystemExit
w=float(sys.argv[1]); now=time.time()
# A cron-fired run carries delivery=null until it finishes; only a manual run
# is stamped "shell" up front. Matching "shell" alone saw no scheduled run at
# all: SCHED-465 was killed by the 03:19 deploy on 2026-10-16 with zero holds.
ids=[r.get("schedule_id","?") for r in rows if isinstance(r,dict) and r.get("status")=="running"
     and r.get("delivery") in ("shell", None) and now-(r.get("ran_at") or 0) < w]
print(",".join(sorted(set(ids))))' "$window" 2>/dev/null || true
}

# Wait for the server to report $1 live, for $2 seconds; sets $waited and
# returns 0 once it does. The server can hold adoption of a new binary while a
# shell schedule run is in flight, for up to AMUX_ADOPT_SHELL_DEFER_MAX_S
# (lib.rs SELF_ADOPT). That defaults to 0 since shell runs survive a restart
# (runtime_jobs/shell_detached.rs, cicd-two-minutes item 1); this wait honours
# whatever the server is set to. Rolling back at $2 during that hold threw
# away good builds: 6 rollbacks from 2026-10-30 to 11-02, c71df3ef9 among
# them while SCHED-662 ran. So past $2 the wait goes on while a shell run is
# in flight, up to $2 plus the hold, and says so once.
# Seconds since the push of $1, from the time the activation authority read off
# its first workflow run (~/.amux/ci-pushed-at), or "unmeasured". push_to_live_s
# counts from the commit, which is before the land gate ran.
from_push_s() {
  local at; at=$(cat "${AMUX_CI_PUSHED_AT_DIR:-$HOME/.amux/ci-pushed-at}/$1" 2>/dev/null)
  case "$at" in ''|*[!0-9]*) echo unmeasured ;; *) echo $(( $(date +%s) - at )) ;; esac
}

# One JSON line per deploy for the server to report (GET /api/pull
# push_to_live): the seconds from the push, or null when unmeasured.
record_deploy_latency() { # <sha> <from_push_s> <kind: restamp|compiled|prebuilt>
  local v="$2"; case "$v" in ''|*[!0-9]*) v=null ;; esac
  printf '{"sha":"%s","at":%s,"from_push_s":%s,"kind":"%s"}\n' "$1" "$(date +%s)" "$v" "${3:-unknown}" \
    >> "${AMUX_DEPLOY_LATENCY_LOG:-$HOME/.amux/deploy-latency.jsonl}" 2>/dev/null || true
}

wait_live_identity() {
  local sha="$1" limit="$2" hold="${AMUX_ADOPT_SHELL_DEFER_MAX_S:-0}" said=0 runs="" released=0
  local grace="${AMUX_ADOPT_POST_HOLD_GRACE_S:-120}"
  case "$hold" in ''|*[!0-9]*) hold=0 ;; esac
  case "$grace" in ''|*[!0-9]*) grace=120 ;; esac
  waited=0
  while :; do
    if measure_live_identity && [ -n "$live" ]; then
      case "$sha" in "$live"*) return 0 ;; esac
    fi
    if [ "$waited" -ge "$limit" ]; then
      [ "$waited" -lt $((limit + hold)) ] || return 1
      if [ "$released" = 0 ]; then
        # Re-read the scheduler every 15s, not every second.
        if [ $(( (waited - limit) % 15 )) = 0 ]; then runs=$(shell_runs_in_flight $((limit + hold))); fi
        if [ -z "$runs" ]; then
          [ "$said" = 1 ] || return 1
          # THE RUN THAT HELD ADOPTION HAS JUST ENDED. The server adopts on its
          # next tick, so judging health in the same second called a good build
          # unhealthy: e5cc110cb on 2026-11-04 was rolled back at 405s, the
          # moment SCHED-706 finished, and the hold that followed pinned deploys
          # for 31 hours. Give the adoption its tick, then judge.
          released=1; limit=$waited; hold=$grace
          echo "== ACTIVATION HOLD RELEASED sha=$sha: no shell run in flight after ${waited}s; allowing ${grace}s for adoption verdict=activation_wait_post_hold"
        fi
      fi
      if [ "$said" = 0 ]; then
        said=1
        echo "== ACTIVATION WAIT EXTENDED sha=$sha: not live after ${limit}s while shell run(s) $runs hold adoption; waiting up to $((limit + hold))s verdict=activation_wait_shell_hold"
      fi
    fi
    sleep 1; waited=$((waited + 1))
  done
}

# THE BASH CLI SHIPS WITH THE SERVER IT TALKS TO. This builder installs only
# amux-server; the bash `amux` in ~/.local/bin and /usr/local/bin was copied
# once by install.sh and then went stale. Measured 2026-09-27: the server
# answered /api/approvals/standing while `amux approvals` said "unknown
# command", and a day earlier the start-through-server launch fix sat on
# origin for hours while every worker restart still used the old CLI.
#
# `amux` is not a build input (the stamp key covers crates/ and Cargo.*), so a
# CLI-only commit never triggers a rebuild. This runs on every authorized tick
# instead: take `amux` from the sha this builder is authorized to activate,
# syntax-check it, and rename it over each installed REGULAR-FILE copy whose
# bytes differ. rename(2) gives a new inode, so a running `amux` finishes on
# the bytes it started with. Symlinks and absent copies are left alone.
#
# ITS HELPERS SHIP WITH IT, the files scripts/install-cli.sh installs beside it.
# Copied alone, the new `amux` ran the old helper: on 2026-12-24 `amux box up
# --provider gke` was on main and live, and the installed amux-box.py, a day
# old, answered "invalid choice: 'gke'". Every file is checked before any is
# replaced, and `amux` goes last, so it never runs ahead of its helpers.
CLI_FILES="scripts/amux-grid.sh scripts/amux-box.py scripts/vision_review.py amux-remote amux-cloud amux"
sync_bash_cli() {
  local sha="$1" tmp dest dir f
  [ "${AMUX_CLI_SYNC:-1}" = "0" ] && return 0
  tmp="$(mktemp -d "${TMPDIR:-/tmp}/amux-cli-sync.XXXXXX")" || return 0
  mkdir -p "$tmp/scripts"
  for f in $CLI_FILES; do
    # A helper the elected commit does not have is left as it is installed.
    if [ "$f" != amux ] && ! git -C "$REPO" cat-file -e "${sha}:$f" 2>/dev/null; then continue; fi
    if ! git -C "$REPO" show "${sha}:$f" > "$tmp/$f" 2>/dev/null || ! case "$f" in
        *.py) python3 -c 'import ast,sys; ast.parse(open(sys.argv[1]).read())' "$tmp/$f" 2>/dev/null ;;
        *) bash -n "$tmp/$f" 2>/dev/null ;;
      esac; then
      echo "== $(date '+%F %T') CLI SYNC SKIPPED sha=$sha file=$f verdict=bash_cli_sync_invalid (git show or the syntax check failed)" >> "$LOG"
      rm -rf "${tmp:?}"; return 0
    fi
    chmod 0755 "$tmp/$f"
  done
  for dest in "${AMUX_CLI_INSTALL:-$HOME/.local/bin/amux}" "${AMUX_CLI_INSTALL_SYSTEM:-/usr/local/bin/amux}"; do
    dir="$(dirname "$dest")"
    [ -f "$dest" ] && [ ! -L "$dest" ] && [ -w "$dir" ] || continue
    for f in $CLI_FILES; do
      [ -f "$tmp/$f" ] || continue
      if [ "$f" = amux ]; then set -- "$dest"; else set -- "$dir/$f"; fi
      [ -L "$1" ] && continue
      cmp -s "$tmp/$f" "$1" && continue
      if mkdir -p "$(dirname "$1")" && cp "$tmp/$f" "$1.new.$$" && chmod 0755 "$1.new.$$" && mv -f "$1.new.$$" "$1"; then
        echo "== $(date '+%F %T') CLI SYNCED sha=$sha dest=$1 verdict=bash_cli_synced" >> "$LOG"
      else
        rm -f "$1.new.$$"
        echo "== $(date '+%F %T') CLI SYNC FAILED sha=$sha dest=$1 verdict=bash_cli_sync_failed" >> "$LOG"
        break
      fi
    done
  done
  rm -rf "${tmp:?}"
}

# THE LAUNCHER SHIPS THROUGH THE SAME GATE. launchd runs a COPY of
# scripts/rust-auto-build-authority.sh that only install.sh wrote, so a change
# to how commits are elected (the CI gate, 2026-10-15) never reached the timer.
# Replace an existing regular-file copy by rename when the elected bytes differ;
# the running launcher finishes on the inode it started with.
sync_authority_launcher() {
  local sha="$1" dest tmp
  dest="${AMUX_AUTHORITY_INSTALL:-$HOME/.amux/bin/amux-build-authority}"
  [ -f "$dest" ] && [ ! -L "$dest" ] && [ -w "$(dirname "$dest")" ] || return 0
  tmp="$(mktemp "$(dirname "$dest")/.authority.XXXXXX")" || return 0
  if ! git -C "$REPO" show "${sha}:scripts/rust-auto-build-authority.sh" > "$tmp" 2>/dev/null || ! bash -n "$tmp" 2>/dev/null; then
    echo "== $(date '+%F %T') AUTHORITY LAUNCHER SYNC SKIPPED sha=$sha verdict=authority_launcher_invalid" >> "$LOG"
    rm -f "$tmp"; return 0
  fi
  if cmp -s "$tmp" "$dest"; then rm -f "$tmp"; printf '%s\n' "$sha" > "${dest}.sha" 2>/dev/null || true; return 0; fi
  # NEVER INSTALL AN OLDER LAUNCHER (2026-10-24). The elected sha is often an
  # older green commit held back behind a red main, and its launcher can predate
  # the installed one. That reverted the 300-deep CI gate to 40 twice in one
  # morning, after which the gate found no green commit and nothing deployed.
  # ${dest}.sha records where the installed copy came from; when the elected sha
  # is an ancestor of it, the installed launcher is the newer one and stays.
  local have
  have=$(cat "${dest}.sha" 2>/dev/null || true)
  if [ -n "$have" ] && [ "$have" != "$sha" ] \
     && git -C "$REPO" merge-base --is-ancestor "$sha" "$have" 2>/dev/null; then
    rm -f "$tmp"
    echo "== $(date '+%F %T') AUTHORITY LAUNCHER KEPT installed=$have is newer than elected sha=$sha verdict=authority_launcher_newer_kept" >> "$LOG"
    return 0
  fi
  if chmod 0755 "$tmp" && mv -f "$tmp" "$dest"; then
    printf '%s\n' "$sha" > "${dest}.sha" 2>/dev/null || true
    echo "== $(date '+%F %T') AUTHORITY LAUNCHER SYNCED sha=$sha dest=$dest verdict=authority_launcher_synced" >> "$LOG"
  else
    rm -f "$tmp"
    echo "== $(date '+%F %T') AUTHORITY LAUNCHER SYNC FAILED sha=$sha verdict=authority_launcher_sync_failed" >> "$LOG"
  fi
}

# Existing worker helpers also ship on authorized ticks without a Rust rebuild.
# Replace only existing regular files: no settings changes or isolated-worker
# hook enrollment. Read exact elected bytes, validate and verify the rename.
sync_observed_edits_hooks() {
  local sha="$1" half rel dest tmp mode verdict
  for half in pre post orchestrate; do
    mode=0755; verdict=observed_hook
    if [ "$half" = orchestrate ]; then
      rel=".claude/commands/orchestrate.md"
      dest="${AMUX_CLAUDE_COMMAND_DIR:-$HOME/.claude/commands}/orchestrate.md"
      mode=0644; verdict=orchestration_command
    else
      rel="scripts/claude-hooks/observed-edits-${half}.py"
      dest="${AMUX_OBSERVED_HOOK_DIR:-$HOME/.amux/hooks}/observed-edits-${half}.py"
    fi
    [ -f "$dest" ] && [ ! -L "$dest" ] && [ -w "$(dirname "$dest")" ] || continue
    tmp="$(mktemp "$(dirname "$dest")/.observed-hook.XXXXXX")" || continue
    if ! git -C "$REPO" show "${sha}:${rel}" > "$tmp" 2>/dev/null \
       || { [ "$half" != orchestrate ] && ! python3 -c 'import ast,sys; ast.parse(open(sys.argv[1]).read())' "$tmp" 2>/dev/null; }; then
      echo "== WORKER HELPER SYNC FAILED sha=$sha half=$half verdict=${verdict}_source_invalid" >> "$LOG"
      rm -f "$tmp"; continue
    fi
    if cmp -s "$tmp" "$dest"; then rm -f "$tmp"; continue; fi
    if chmod "$mode" "$tmp" && mv -f "$tmp" "$dest" \
       && git -C "$REPO" show "${sha}:${rel}" | cmp -s - "$dest"; then
      echo "== WORKER HELPER SYNCED sha=$sha half=$half verdict=${verdict}_synced" >> "$LOG"
    else
      echo "== WORKER HELPER SYNC FAILED sha=$sha half=$half verdict=${verdict}_sync_failed" >> "$LOG"
    fi
    rm -f "$tmp"
  done
}

# The repo's own git hooks follow the activated commit too (AF-1129). A landed
# change to scripts/git-hooks/ reached nothing until someone reran
# install-hooks.sh: .git/hooks/pre-push sat at its Oct 29 bytes while main moved
# on, so the pre-push script-tests leg ran only in fixtures. Only hooks already
# installed are replaced, and a tracked core.hooksPath dir is the repo owner's.
# ~/.amux/hooks follows in sync_worker_hooks below.
sync_repo_git_hooks() {
  local sha="$1" common dir name dest tmp
  [ -z "$(git -C "$REPO" config core.hooksPath 2>/dev/null || true)" ] || return 0
  common="$(git -C "$REPO" rev-parse --path-format=absolute --git-common-dir 2>/dev/null)" || return 0
  dir="$common/hooks"
  for name in pre-commit pre-push post-commit prepare-commit-msg amux-staged-guard append-only-push-guard; do
    dest="$dir/$name"
    [ -f "$dest" ] && [ ! -L "$dest" ] && [ -w "$dir" ] || continue
    tmp="$(mktemp "$dir/.repo-hook.XXXXXX")" || continue
    if ! git -C "$REPO" show "${sha}:scripts/git-hooks/${name}" > "$tmp" 2>/dev/null; then
      rm -f "$tmp"; continue
    fi
    if cmp -s "$tmp" "$dest"; then rm -f "$tmp"; continue; fi
    if head -1 "$tmp" | grep -q python; then
      python3 -c 'import ast,sys; ast.parse(open(sys.argv[1]).read())' "$tmp" 2>/dev/null
    else
      bash -n "$tmp" 2>/dev/null
    fi || {
      echo "== REPO HOOK SYNC FAILED sha=$sha hook=$name verdict=repo_hook_source_invalid" >> "$LOG"
      rm -f "$tmp"; continue
    }
    if chmod 0755 "$tmp" && mv -f "$tmp" "$dest"; then
      echo "== REPO HOOK SYNCED sha=$sha hook=$name verdict=repo_hook_synced" >> "$LOG"
    else
      echo "== REPO HOOK SYNC FAILED sha=$sha hook=$name verdict=repo_hook_sync_failed" >> "$LOG"
      rm -f "$tmp"
    fi
  done
}

# Worker hooks outside any checkout follow the activated commit too (#573).
# They were left to install-hooks.sh, which somebody runs by hand: on
# 2026-12-21 the status report hook, the tenant gate and the shared checkout
# guard were all older than main, and 50e6e234f (a status report fix) had been
# deployed for three days without ever running here. Same rules as the git
# hooks above: only a file that is already installed, only the deployed
# commit's bytes, syntax-checked, swapped in by rename. A copy that matches no
# committed version of its source was edited by hand; it is left alone and
# named once (verdict=worker_hook_hand_edited). The boundary guard and its
# registry are the owner's to install and are never in this list.
sync_worker_hooks() {
  local sha="$1" entry rel dest mode name tmp blob seen history
  seen="${STAMP}.worker-hooks-reported"
  for entry in \
    "scripts/hooks/hook-report.sh|${AMUX_REPORT_HOOK_DEST:-$HOME/.amux/hook-report.sh}|0711" \
    "scripts/tenant-gate.sh|${AMUX_TENANT_GATE_DEST:-$HOME/.amux/hooks/tenant-gate.sh}|0755" \
    "scripts/git-hooks/git-shared-guard.py|${AMUX_SHARED_GUARD_DEST:-$HOME/.amux/hooks/git-shared-guard.py}|0755" \
    "scripts/git-hooks/post-push-verify.py|${AMUX_POST_PUSH_VERIFY_DEST:-$HOME/.amux/hooks/post-push-verify.py}|0755" \
    "scripts/hooks/large-read-guard.py|${AMUX_READ_ROUTER_DEST:-$HOME/.amux/hooks/large-read-guard.py}|0755"; do
    rel="${entry%%|*}"; dest="${entry#*|}"; mode="${dest##*|}"; dest="${dest%|*}"
    name="$(basename "$dest")"
    case "$name" in boundary-guard.py|boundaries.toml) continue ;; esac
    [ -f "$dest" ] && [ ! -L "$dest" ] && [ -w "$(dirname "$dest")" ] || continue
    tmp="$(mktemp "$(dirname "$dest")/.worker-hook.XXXXXX")" || continue
    if ! git -C "$REPO" show "${sha}:${rel}" > "$tmp" 2>/dev/null; then
      rm -f "$tmp"; continue
    fi
    if cmp -s "$tmp" "$dest"; then rm -f "$tmp"; continue; fi
    # A copy that is some earlier committed version is stale and ours to
    # refresh. Anything else is a hand edit, and that is not ours to undo.
    # Read the history whole before matching: `| grep -q` stops reading at
    # the first hit, git dies of SIGPIPE, and under pipefail a match reads as
    # a miss.
    blob="$(git -C "$REPO" hash-object "$dest" 2>/dev/null)" || blob=none
    history="$(git -C "$REPO" log --format= --raw --no-abbrev "$sha" -- "$rel" 2>/dev/null)" || history=""
    if ! printf '%s\n' "$history" | grep -F " $blob " >/dev/null; then
      if ! grep -qxF "$dest $blob" "$seen" 2>/dev/null; then
        echo "== WORKER HOOK LEFT ALONE sha=$sha hook=$name path=$dest verdict=worker_hook_hand_edited (matches no committed version of $rel)" >> "$LOG"
        echo "$dest $blob" >> "$seen"
      fi
      rm -f "$tmp"; continue
    fi
    if head -1 "$tmp" | grep -q python; then
      python3 -c 'import ast,sys; ast.parse(open(sys.argv[1]).read())' "$tmp" 2>/dev/null
    else
      bash -n "$tmp" 2>/dev/null
    fi || {
      echo "== WORKER HOOK SYNC FAILED sha=$sha hook=$name verdict=worker_hook_source_invalid" >> "$LOG"
      rm -f "$tmp"; continue
    }
    if chmod "$mode" "$tmp" && mv -f "$tmp" "$dest" \
       && git -C "$REPO" show "${sha}:${rel}" | cmp -s - "$dest"; then
      echo "== WORKER HOOK SYNCED sha=$sha hook=$name verdict=worker_hook_synced" >> "$LOG"
    else
      echo "== WORKER HOOK SYNC FAILED sha=$sha hook=$name verdict=worker_hook_sync_failed" >> "$LOG"
    fi
    rm -f "$tmp"
  done
}

# The sha that will actually be BUILT — the worktree below is created from
# `rev-parse HEAD`. `$head` is a different thing: the last commit that touched
# the build inputs, used as the rebuild stamp key. They differ routinely on a
# checkout where lanes land work a minute apart, so no log line may print the
# stamp key as if it were what got built.
#
# Computed HERE, before the lock, rather than at first use: the two SKIP lines
# below name a sha, and they run before the build begins. Having them print
# `$head` was the same defect in its cheapest form — a contention log that
# names a commit which is not the one the winning process is building.
head=$(git -C "$REPO" log -1 --format=%H -- crates/ Cargo.toml Cargo.lock 2>/dev/null || echo none)
built_sha=$(git -C "$REPO" rev-parse HEAD 2>/dev/null || echo "$head")
last=$(cat "$STAMP" 2>/dev/null || echo "")

# A build stamp records what this script installed. It is deliberately NOT
# accepted as proof of the running image: another checkout can replace the
# binary after the stamp was written. The ATE-93 takeover had exactly that
# shape — stamp=the elected mainline revision, /api/health=a foreign local
# revision, and the builder exited 0 without touching the live image.
#
# The activation authority is one exact committed ref, not "a commit reachable
# from main". A stale child of main can still include half-finished work, and a
# divergent tip has no ancestry relationship that licenses it to replace the
# fleet. An intentional pin remains possible only by explicitly naming its ref
# at service configuration time; a worker's checkout/branch is never authority.
ACTIVATION_REF="${AMUX_RS_ACTIVATION_REF:-origin/main}"

server_api_base() {
  local api
  api="${AMUX_URL:-}"
  if [ -z "$api" ] && [ -r "$HOME/.amux/endpoint.json" ]; then
    api=$(python3 - "$HOME/.amux/endpoint.json" "$LOG" <<'PY' 2>/dev/null || true
import json,os,sys
try:
    d=json.load(open(sys.argv[1]))
    pid=d.get('pid')
    if isinstance(pid,int) and pid > 0:
        try:
            os.kill(pid,0)
        except ProcessLookupError:
            with open(sys.argv[2],'a') as log:
                log.write(f"== ENDPOINT OWNER EXITED pid={pid} measured=true action=use_configured_server\n")
            raise SystemExit(0)
        except PermissionError:
            pass  # Alive, but owned by another account.
    print(d.get('canonical_url') or d.get('url') or d.get('endpoint') or '')
except Exception:
    pass
PY
)
  fi
  printf '%s\n' "${api:-https://localhost:${AMUX_RS_PORT:-8824}}"
}

# One measurement owns both the decision and its receipt. A later successful
# curl must never be used to explain an earlier timeout (AMUX-4225).
measure_live_identity() {
  local url body rc=0
  url="${AMUX_RS_HEALTH_URL:-$(server_api_base)/api/health}"
  body=$(curl -sk --max-time 4 "$url" 2>/dev/null) || rc=$?
  live=""
  identity_reason="curl_exit=$rc"
  if [ "$rc" != 0 ]; then return 1; fi
  live=$(printf '%s' "$body" | python3 -c '
import json,re,sys
try:
    d=json.load(sys.stdin)
    commit=d.get("commit_full") or d.get("commit", "")
    # A "-dirty" identity is a MEASURED image too: a server built from an
    # uncommitted checkout. It passes through so the caller can tell a dirty
    # build of the elected commit (defer) from a foreign one (rebuild).
    if not isinstance(commit,str) or not re.fullmatch(r"[0-9a-f]{12,40}(-dirty)?",commit):
        raise ValueError("invalid commit")
    print(commit)
except Exception:
    raise SystemExit(1)
' 2>/dev/null) || { identity_reason="invalid_commit"; return 1; }
}

# A COMMIT WITH NO COMPILE-INPUT CHANGE NEEDS NO COMPILE (2026-11-08).
#
# The server compiles its commit in, so a docs or scripts commit read as
# "STAMP DRIFT" and rebuilt amux-server at the deploy profile: 80 to 185 s
# measured, the largest share of push-to-live, for bytes identical to the ones
# already running. 182 of 269 commits in the week to 2026-11-07 changed no
# Rust source. The server now takes its commit from the receipt beside the
# binary when the receipt names its own bytes (activation.rs `served`), and
# re-executes when the receipt changes. So when nothing the compile reads has
# changed since the installed bytes were compiled, write the receipt for the
# new commit and let the server adopt it.
#
# "What the compile reads" is crates/, Cargo.*, the toolchain files and every
# include_str!/include_bytes! target outside crates/ (scripts/ci-rust-key.mjs
# lists them; the bash CLI and the hooks are among them). Any doubt compiles:
# no receipt, a receipt for other bytes, a running server that does not read
# receipts (no `build_commit` in /health) or runs other bytes, an unreadable
# include list, or an earlier restamp of this commit that was not adopted.
# AMUX_RS_RESTAMP=0 turns it off.
#
# The dashboard (crates/amux-dashboard/static/) is compiled in by rust-embed,
# but nothing else the compile reads depends on it. When it is the only
# compile input that changed, its files at this commit are copied to a
# snapshot directory (AMUX_RS_DASHBOARD_SNAPSHOTS, one per git tree) and the
# receipt names it as `dashboard_dir`; the server serves that directory
# instead of its embedded copy. This needs a server that reports
# `dashboard_source` in /health, and a server that cannot read the snapshot
# reports its compiled commit, which reads here as not adopted: the receipt is
# restored and the same run compiles.
DASH_STATIC=crates/amux-dashboard/static
# Keep the snapshot being served and the three newest others (a rollback
# target); a snapshot is about 12 MB.
prune_dashboard_snapshots() {
  local keep="$1" d n=0
  [ -d "$DASH_SNAPSHOTS" ] || return 0
  for d in $(ls -1t "$DASH_SNAPSHOTS" 2>/dev/null); do
    [ "$DASH_SNAPSHOTS/$d" = "$keep" ] && continue
    n=$((n + 1))
    [ "$n" -le 3 ] && continue
    rm -rf "${DASH_SNAPSHOTS:?}/${d:?}"
    echo "== DASHBOARD SNAPSHOT PRUNED $d verdict=dashboard_snapshot_pruned"
  done
}
DASH_SNAPSHOTS="${AMUX_RS_DASHBOARD_SNAPSHOTS:-$HOME/.amux/dashboard-snapshots}"
# Every file outside crates/ that the compile reads, one per line; fails when it
# cannot be read. scripts/ci-rust-key.mjs parses all of the Rust source for this,
# 13.2 s at load 113 (2026-12-25), on every deploy including a docs one. The list
# depends only on the .rs files and that script, so it is kept until one changes.
# The launcher reads the same file (rust-auto-build-authority.sh compile_inputs_differ).
compile_includes() { # <sha>
  local cache="${STAMP}.includes" key list
  key=$( { git -C "$REPO" ls-tree -r "$1" -- crates | grep '\.rs$'
           git -C "$REPO" ls-tree "$1" -- scripts/ci-rust-key.mjs; } 2>/dev/null | git -C "$REPO" hash-object --stdin) || return 1
  if [ "$(head -1 "$cache" 2>/dev/null)" = "$key" ]; then sed 1d "$cache"; return 0; fi
  list=$(cd "$REPO" && node scripts/ci-rust-key.mjs --json --rustc none 2>/dev/null | python3 -c '
import json,sys
d=json.load(sys.stdin)
if d.get("unresolved"): raise SystemExit(1)
print("\n".join(sorted({i["path"] for i in d["includes"] if not i["path"].startswith("crates/")})))') || return 1
  printf '%s\n%s\n' "$key" "$list" > "$cache.new.$$" 2>/dev/null && mv -f "$cache.new.$$" "$cache" || rm -f "$cache.new.$$"
  printf '%s\n' "$list"
}
restamp_without_compile() {
  local sha="$1" stamped body compiled dash_cap extra changed others dash_tree="" dash_dir="" tmp_snap
  local paths=()
  [ "${AMUX_RS_RESTAMP:-1}" = 1 ] || { echo "== RESTAMP OFF sha=$sha (AMUX_RS_RESTAMP=0) verdict=restamp_off"; return 1; }
  if [ -f "${STAMP}.restamp_failed" ] && [ "$(cat "${STAMP}.restamp_failed" 2>/dev/null)" = "$sha" ]; then
    echo "== RESTAMP NOT APPLICABLE sha=$sha: an earlier restamp of it was not adopted; compiling verdict=restamp_retry_compiles"
    return 1
  fi
  body=$(curl -sk --max-time 4 "${AMUX_RS_HEALTH_URL:-$(server_api_base)/api/health}" 2>/dev/null) || {
    echo "== RESTAMP NOT APPLICABLE sha=$sha: /health unreadable verdict=restamp_unmeasured"; return 1; }
  compiled=$(python3 - "$INSTALL" "${INSTALL}.identity.json" "$body" <<'PYRESTAMP' 2>&1
import hashlib,json,re,sys
try:
    d=json.load(open(sys.argv[2]))
except (OSError,ValueError):
    raise SystemExit('no readable receipt')
with open(sys.argv[1],'rb') as f: build=hashlib.sha256(f.read()).hexdigest()[:16]
if d.get('build')!=build: raise SystemExit('the receipt is not for the installed binary')
try: h=json.loads(sys.argv[3])
except ValueError: raise SystemExit('/health is not JSON')
if 'build_commit' not in h: raise SystemExit('the running server does not read receipts')
if h.get('build')!=build: raise SystemExit('the running server is not the installed binary')
c=d.get('compiled_at') or d.get('sha','')
if not re.fullmatch(r'[0-9a-f]{40}',c): raise SystemExit('the receipt names no compiled commit')
print(c, 'dash' if 'dashboard_source' in h else 'nodash')
PYRESTAMP
) || { echo "== RESTAMP NOT APPLICABLE sha=$sha: $compiled verdict=restamp_not_applicable"; return 1; }
  dash_cap=${compiled#* }; compiled=${compiled%% *}
  extra=$(compile_includes "$sha") || {
    echo "== RESTAMP NOT APPLICABLE sha=$sha: the include list is unreadable (scripts/ci-rust-key.mjs) verdict=restamp_includes_unmeasured"; return 1; }
  while IFS= read -r p; do [ -n "$p" ] && paths+=("$p"); done <<EOF
$extra
EOF
  git -C "$REPO" cat-file -e "${compiled}^{commit}" 2>/dev/null || {
    echo "== RESTAMP NOT APPLICABLE sha=$sha: compiled commit $compiled is not in $REPO verdict=restamp_not_applicable"; return 1; }
  changed=$(git -C "$REPO" diff --name-only "$compiled" "$sha" -- crates Cargo.toml Cargo.lock rust-toolchain rust-toolchain.toml .cargo ${paths[@]+"${paths[@]}"} 2>&1) || {
    echo "== RESTAMP NOT APPLICABLE sha=$sha: diff failed verdict=restamp_not_applicable"; return 1; }
  others=$(printf '%s\n' "$changed" | grep -v "^$DASH_STATIC/" | grep -v '^$' || true)
  if [ -n "$others" ]; then
    echo "== RESTAMP NOT APPLICABLE sha=$sha: compile inputs changed since $compiled ($(printf '%s' "$others" | head -3 | tr '\n' ' ')) verdict=restamp_inputs_changed"
    return 1
  fi
  # The dashboard at this commit, when it is not the one compiled in.
  dash_tree=$(git -C "$REPO" rev-parse -q --verify "$sha:$DASH_STATIC" 2>/dev/null || true)
  if [ -n "$dash_tree" ] && [ "$dash_tree" != "$(git -C "$REPO" rev-parse -q --verify "$compiled:$DASH_STATIC" 2>/dev/null)" ]; then
    case "$dash_cap" in
      dash) ;;
      *) echo "== RESTAMP NOT APPLICABLE sha=$sha: the dashboard changed and the running server cannot serve a snapshot (no dashboard_source in /health) verdict=restamp_dashboard_unsupported"; return 1 ;;
    esac
    dash_dir="$DASH_SNAPSHOTS/$dash_tree"
    if [ ! -d "$dash_dir" ]; then
      tmp_snap="$DASH_SNAPSHOTS/.tmp.$$"
      rm -rf "${tmp_snap:?}"; mkdir -p "$tmp_snap"
      if ! git -C "$REPO" archive "$sha" "$DASH_STATIC" | tar -x -C "$tmp_snap" \
         || ! mv "$tmp_snap/$DASH_STATIC" "$dash_dir"; then
        rm -rf "${tmp_snap:?}"
        echo "== RESTAMP NOT APPLICABLE sha=$sha: the dashboard snapshot could not be written to $dash_dir verdict=restamp_dashboard_unwritable"; return 1
      fi
      rm -rf "${tmp_snap:?}"
    fi
  fi
  # Local until it is live: a re-stamp that is not adopted must not leave its
  # fields (dashboard_dir, restamped) in the receipt the compile writes next.
  stamped=$(python3 - "${INSTALL}.identity.json" "$PROV_JSON" "$head" "$compiled" "$dash_dir" <<'PYSTAMP'
import json,sys
old=json.load(open(sys.argv[1])); new=json.loads(sys.argv[2])
new.update(build=old['build'], trigger=sys.argv[3], compiled_at=sys.argv[4], restamped=True)
if sys.argv[5]: new['dashboard_dir']=sys.argv[5]
print(json.dumps(new))
PYSTAMP
) || return 1
  cp -p "${INSTALL}.identity.json" "${INSTALL}.identity.json.rollback"
  printf '%s\n' "$stamped" > "${INSTALL}.identity.json.new.$$"
  mv -f "${INSTALL}.identity.json.new.$$" "${INSTALL}.identity.json"
  if [ -n "$dash_dir" ]; then
    echo "== ACTIVATION RESTAMPED identity=$stamped: only the dashboard changed since $compiled; serving snapshot $dash_dir (${#paths[@]} includes outside crates/ checked) verdict=activation_restamped dashboard=snapshot"
  else
    echo "== ACTIVATION RESTAMPED identity=$stamped: no compile input changed since $compiled (${#paths[@]} includes outside crates/ checked) verdict=activation_restamped"
  fi
  if wait_live_identity "$sha" "${AMUX_ACTIVATION_HEALTH_S:-300}"; then
    echo "$head" > "$STAMP"
    date +%s > "${STAMP}.adopted_at"
    PROV_JSON=$stamped
    printf '%s\n' "$PROV_JSON" > "$PROV_FILE" 2>/dev/null || true
    rm -f "${INSTALL}.identity.json.rollback"
    prune_dashboard_snapshots "$dash_dir"
    echo "== ACTIVATION HEALTHY sha=$sha after ${waited}s push_to_live_s=$(( $(date +%s) - $(git -C "$REPO" log -1 --format=%ct "$sha" 2>/dev/null || date +%s) )) from_push_s=$(from_push_s "$sha") restamped=1 verdict=activation_healthy"
    record_deploy_latency "$sha" "$(from_push_s "$sha")" restamp
    return 0
  fi
  mv -f "${INSTALL}.identity.json.rollback" "${INSTALL}.identity.json"
  echo "$sha" > "${STAMP}.restamp_failed"
  echo "== !! ACTIVATION RESTAMP UNADOPTED sha=$sha: not live after ${waited}s; the receipt is restored; compiling now verdict=activation_restamp_unadopted"
  return 1
}

activation_authorized() {
  local authority
  authority=$(git -C "$REPO" rev-parse --verify -q "${ACTIVATION_REF}^{commit}" 2>/dev/null) || {
    echo "== !! ACTIVATION AUTHORITY UNMEASURED $built_sha — cannot resolve $ACTIVATION_REF; refusing installation" >> "$LOG"
    return 1
  }
  if [ "$built_sha" != "$authority" ]; then
    echo "== !! ACTIVATION AUTHORITY REFUSED $built_sha — authority is $ACTIVATION_REF ($authority); a checkout-local or stale revision may not replace the elected image" >> "$LOG"
    return 1
  fi
  return 0
}

# Provenance and disk-only seams never install or restart anything. Keeping
# them outside the authority gate lets their hermetic fixtures stay about the
# operation they actually exercise.
if [ "${AMUX_RS_BUILD_PROVENANCE_ONLY:-}" != "1" ] \
   && [ "${AMUX_RS_DISK_CLEAR_ONLY:-}" != "1" ] \
   && ! activation_authorized; then
  exit 0
fi

# ── SINGLE-INSTANCE LOCK (AMUX-2927) ────────────────────────────────────────
# Two invocations — the 60s launchd cycle and a human running this by hand —
# built 68d7114 simultaneously and one died with E0432 on a half-evicted
# artifact. Cargo's own build lock is NOT what was missing: it already
# serialises concurrent `cargo build`s (measured in CLAUDE.md: two
# concurrent incremental builds finish in 1.65s vs 1.48s alone, because the
# second waits and then finds the work done). What is outside that lock is the
# DISK GUARD's `rm -rf` of the shared target dir — one invocation can delete
# the tree the other is mid-build against, which is exactly what an
# unresolved-import error on a vanished rlib looks like.
#
# So the lock must cover the guard and the build TOGETHER, which is why it
# wraps the whole block rather than just the cargo call.
#
# mkdir, not flock: flock is a Linux utility and does not exist on macOS, where
# this runs. mkdir is atomic on POSIX and needs no helper binary.
mkdir -p "$(dirname "$LOCK")"
if ! mkdir "$LOCK" 2>/dev/null; then
  owner=$(cat "$LOCK/pid" 2>/dev/null || echo "")
  # An EMPTY pid file is a holder between its mkdir and its pid write (the
  # prebuild writes the pid one step after mkdir), not a dead one: breaking
  # it there ran two builds and let the disk guard's rm race a live build
  # (implicit state machines inventory 2026-10-31, #22). Empty counts as
  # stale only once the lock is over a minute old.
  # GNU form first (AF-1125): on Linux `stat -f` is filesystem mode, prints a
  # "File: ..." block into lock_mtime, and the arithmetic below then aborts on
  # `File: unbound variable`. BSD `stat -c` fails with nothing on stdout.
  lock_mtime=$(stat -c %Y "$LOCK" 2>/dev/null || stat -f %m "$LOCK" 2>/dev/null || echo 0)
  if [ -z "$owner" ] && [ $(( $(date +%s) - lock_mtime )) -lt 60 ]; then
    echo "== $(date '+%F %T') SKIP $built_sha — lock just taken, its pid not written yet verdict=build_lock_young" >> "$LOG"
    exit 0
  fi
  if [ -n "$owner" ] && kill -0 "$owner" 2>/dev/null; then
    # Log the contention rather than exiting silently: a skip that leaves no
    # trace is indistinguishable from a cycle that found nothing to do, and
    # THAT ambiguity is what made this bug take three occurrences to spot.
    echo "== $(date '+%F %T') SKIP $built_sha — build already running (pid $owner)" >> "$LOG"
    exit 0
  fi
  echo "== $(date '+%F %T') breaking stale lock (pid ${owner:-unknown} is gone)" >> "$LOG"
  rm -rf "$LOCK"
  mkdir "$LOCK" 2>/dev/null || { echo "== $(date '+%F %T') SKIP $built_sha — lost the lock race" >> "$LOG"; exit 0; }
fi
LOCK_HELD=1
echo $$ > "$LOCK/pid"
_at_lock=$SECONDS

# RE-READ THE STAMP NOW THAT WE HOLD THE LOCK. The check above ran before the
# wait, so a build we queued behind may have just installed this very sha —
# rebuilding it is the wasted-cycle half of the reported bug ("each next SOLO
# cycle built the identical sha fine").
last=$(cat "$STAMP" 2>/dev/null || echo "")
if [ "${AMUX_RS_BUILD_PROVENANCE_ONLY:-}" != "1" ] \
   && [ "${AMUX_RS_DISK_CLEAR_ONLY:-}" != "1" ]; then
  # A process can have waited behind a different checkout's build. Re-check both
  # authority and the observed image after taking the global lock; otherwise a
  # pre-lock answer can become a false permission while we were waiting.
  if ! activation_authorized; then
    exit 0
  fi
  # A held build is passed over every 40 s or so, and each of those passes has synced: 196 s at
  # load 110 for nothing when its time came. Not twice within 10 minutes for the same one.
  _synced=""; _synced_at=0
  { read -r _synced _synced_at < "${STAMP}.synced"; } 2>/dev/null || true
  case "$_synced_at" in ''|*[!0-9]*) _synced_at=0 ;; esac
  if [ -z "${AMUX_DEPLOY_ATTEMPT_FILE:-}" ] || [ "$_synced" != "$built_sha" ] || [ $(( $(date +%s) - _synced_at )) -ge 600 ]; then
    sync_bash_cli "$built_sha"
    sync_authority_launcher "$built_sha"
    sync_observed_edits_hooks "$built_sha"
    sync_repo_git_hooks "$built_sha"
    sync_worker_hooks "$built_sha"
    { echo "$built_sha $(date +%s)" > "${STAMP}.synced"; } 2>/dev/null || true
  fi
  # ADOPTION COOLDOWN: batch rapid commits from multiple lanes into fewer
  # rebuilds. Each self-adoption kills all SSE connections (6-12s of
  # "Worker updates unavailable" on every client). With 28 lanes committing
  # independently, the builder was firing 50 times/day. This skips a tick
  # when a successful adoption happened recently, letting the next tick
  # build the accumulated changes in one pass.
  #
  # LONGER WHILE THE HOST IS CRITICAL (2026-12-26). Each restart that day read 25 GB or more
  # from a saturated disk, and they came every 10 to 15 minutes. At AMUX_HOST_LOAD_CRITICAL
  # (load per core, the host guard's own line) what lands waits up to
  # AMUX_DEPLOY_CRITICAL_COOLDOWN_S after the last restart and ships as one. A revert, a commit
  # that turns a red main green and a change set to First go at once (deploy_urgent.py).
  # AMUX_RS_BUILD_COOLDOWN=0 turns both holds off.
  COOLDOWN_S="${AMUX_RS_BUILD_COOLDOWN:-120}"
  _hold_why=quiet
  if [ "$COOLDOWN_S" -gt 0 ] 2>/dev/null; then
    _l1="${AMUX_TEST_LOAD1:-$(/usr/sbin/sysctl -n vm.loadavg 2>/dev/null | awk '{print $2}' || true)}"
    [ -n "$_l1" ] || _l1=$(cut -d' ' -f1 /proc/loadavg 2>/dev/null || echo 0)
    _cores="${AMUX_TEST_CORES:-$(/usr/sbin/sysctl -n hw.ncpu 2>/dev/null || getconf _NPROCESSORS_ONLN 2>/dev/null || echo 1)}"
    _crit="${AMUX_DEPLOY_CRITICAL_COOLDOWN_S:-1800}"
    if [ "$_crit" -gt "$COOLDOWN_S" ] 2>/dev/null && awk -v l="$_l1" -v c="$_cores" -v t="${AMUX_HOST_LOAD_CRITICAL:-2.5}" 'BEGIN{exit !(c>0 && t>0 && l/c >= t)}'; then
      COOLDOWN_S=$_crit; _hold_why="host critical, load $_l1 on $_cores cores"
    fi
  fi
  COOLDOWN_FILE="${STAMP}.adopted_at"
  if [ "$head" != "$last" ] && [ -f "$COOLDOWN_FILE" ] && [ "$COOLDOWN_S" -gt 0 ] 2>/dev/null; then
    adopted_at=$(cat "$COOLDOWN_FILE" 2>/dev/null || echo 0)
    now_epoch=$(date +%s)
    elapsed=$(( now_epoch - adopted_at ))
    if [ "$elapsed" -lt "$COOLDOWN_S" ]; then
      remaining=$(( COOLDOWN_S - elapsed ))
      # Could not be asked: not urgent, and the hold is bounded anyway.
      _urgent=$(python3 -B "$REPO/scripts/deploy_urgent.py" "$REPO" "$last" "$built_sha" "${AMUX_DEPLOY_RED_FILE:-}" 2>> "$LOG" || true)
      if [ -z "$_urgent" ]; then
        echo "== $(date '+%F %T') COOLDOWN $built_sha — last adoption ${elapsed}s ago, waiting ${remaining}s more (cooldown=${COOLDOWN_S}s, $_hold_why) verdict=deploy_held_to_batch" >> "$LOG"
        # Meanwhile, beside this and at low priority: its check, unpacking and signing.
        if [ -f "$REPO/scripts/deploy_ready.py" ]; then
          sed 1d "${STAMP}.includes" > "${STAMP}.ready_includes" 2>/dev/null || : > "${STAMP}.ready_includes"
          _live=$(sed -n 's/.*"sha": *"\([0-9a-f]\{40\}\)".*/\1/p' "${INSTALL}.identity.json" 2>/dev/null | head -1 || true)
          perl -MPOSIX -e 'POSIX::setsid(); exec @ARGV or exit 127' nice -n 10 python3 -B "$REPO/scripts/deploy_ready.py" prepare \
            --repo "$REPO" --sha "$built_sha" --includes "${STAMP}.ready_includes" --live "$_live" </dev/null >> "$LOG" 2>&1 &
          disown 2>/dev/null || true
        fi
        exit 0
      fi
      echo "== $(date '+%F %T') COOLDOWN SKIPPED $built_sha ${elapsed}s after the last adoption: $_urgent verdict=deploy_urgent" >> "$LOG"
    fi
  fi
  # A DEPLOY USED TO WAIT FOR AN IN-FLIGHT SHELL SCHEDULE (RCA self
  # 20261015-182512): a restart closed a shell run's output pipes and the run
  # was recorded "server restarted before the shell result was recorded". A
  # shell run is now a detached process the next server adopts
  # (runtime_jobs/shell_detached.rs), so the hold defaults to 0 and a deploy
  # waits for nothing (cicd-two-minutes item 1: this held 16 of 109 deploys,
  # up to 530s). AMUX_RS_SHELL_DEFER_MAX_S=<s> brings it back.
  if [ "$head" != "$last" ]; then
    SHELL_DEFER_MAX_S="${AMUX_RS_SHELL_DEFER_MAX_S:-0}"
    SHELL_DEFER_FILE="${STAMP}.shell_defer_since"
    in_flight=""
    if [ "$SHELL_DEFER_MAX_S" -gt 0 ] 2>/dev/null; then in_flight=$(shell_runs_in_flight "$SHELL_DEFER_MAX_S"); fi
    if [ -n "$in_flight" ] && [ "$SHELL_DEFER_MAX_S" -gt 0 ] 2>/dev/null; then
      now_epoch=$(date +%s)
      since=$(cat "$SHELL_DEFER_FILE" 2>/dev/null || echo "$now_epoch")
      [ -f "$SHELL_DEFER_FILE" ] || echo "$now_epoch" > "$SHELL_DEFER_FILE"
      held=$(( now_epoch - since ))
      if [ "$held" -lt "$SHELL_DEFER_MAX_S" ]; then
        echo "== $(date '+%F %T') SHELL-RUN DEFER $built_sha — shell schedule run(s) in flight: $in_flight; held ${held}s of ${SHELL_DEFER_MAX_S}s verdict=activation_deferred_shell_run" >> "$LOG"
        exit 0
      fi
      echo "== $(date '+%F %T') SHELL-RUN DEFER EXPIRED $built_sha — still in flight after ${held}s: $in_flight; deploying verdict=activation_shell_defer_expired" >> "$LOG"
    fi
    rm -f "$SHELL_DEFER_FILE"
  fi
  if [ "$head" = "$last" ]; then
    if ! measure_live_identity; then
      echo "== $(date '+%F %T') !! ACTIVATION IDENTITY UNMEASURED expected=$built_sha trigger=$head $identity_reason measured=false action=defer — unavailable health is not evidence of image drift" >> "$LOG"
      exit 0
    fi
    # A dirty build of the ELECTED commit is someone's local experiment on the
    # right base: leave it. A dirty build of any OTHER commit pinned the live
    # server 176 commits behind main for an hour on 2026-10-02 (62a149c3-dirty),
    # because it used to read as unmeasured and defer forever. It is drift.
    case "$live" in
      *-dirty)
        case "$built_sha" in
          "${live%-dirty}"*)
            echo "== $(date '+%F %T') !! ACTIVATION IDENTITY DIRTY expected=$built_sha live=$live same_commit=true measured=true action=defer" >> "$LOG"
            exit 0 ;;
        esac ;;
    esac
    case "$built_sha" in
      "$live"*)
        echo "== $(date '+%F %T') ACTIVATION IDENTITY MATCH expected=$built_sha live=$live measured=true action=skip" >> "$LOG"
        exit 0 ;;
      *)
        # The elected bytes may already be installed while the old process is
        # awaiting its next adoption tick. Recompiling them cannot help it.
        if python3 - "$INSTALL" "${INSTALL}.identity.json" "$built_sha" <<'PYINSTALLED' 2>/dev/null
import hashlib,json,sys
try:
    d=json.load(open(sys.argv[2]))
    with open(sys.argv[1], 'rb') as f: digest=hashlib.sha256(f.read()).hexdigest()[:16]
    raise SystemExit(0 if d.get('sha') == sys.argv[3] and d.get('build') == digest else 1)
except (OSError,ValueError):
    raise SystemExit(1)
PYINSTALLED
        then
          echo "== $(date '+%F %T') !! ACTIVATION AWAITING ADOPTION expected=$built_sha live=$live installed_match=true measured=true action=skip_rebuild" >> "$LOG"
          exit 0
        fi
        echo "== $(date '+%F %T') !! ACTIVATION STAMP DRIFT $built_sha live=$live measured=true action=rebuild — measured foreign image" >> "$LOG"
        RESTAMP_CANDIDATE=1 ;;
    esac
  fi
fi

# A COMMITTED stale-base tip can still be unsafe to adopt.  The real ATE-93
# specimen was exactly that: 7c6f7b80 was not a revert of 31768303; it was a
# divergent unpushed tip whose automatic adoption replaced the live image.
#
# Ask the currently running server about the COMMIT'S attributed worker, not
# this launchd process.  A linked non-owner cannot deploy while the semantic
# concern remains pending.  The first binary that introduces this endpoint
# naturally sees a 404 from its predecessor; that one bootstrap adoption is
# named in the log, while any later unknown answer REFUSES adoption rather than
# treating an unmeasured permit as permission.
overlap_deploy_permitted() {
  local lane api reply code body allowed
  # These seams exit before compilation/install. Requiring a live permit here
  # made disk-cleanup diagnostics silently stop on hosts without an amux server.
  if [ "${AMUX_RS_BUILD_PROVENANCE_ONLY:-}" = "1" ] \
     || [ "${AMUX_RS_DISK_CLEAR_ONLY:-}" = "1" ]; then
    echo "== OVERLAP GUARD NOT APPLICABLE $built_sha — diagnostic-only run cannot install a binary (provenance=${AMUX_RS_BUILD_PROVENANCE_ONLY:-0}, disk-clear=${AMUX_RS_DISK_CLEAR_ONLY:-0})" >> "$LOG"
    return 0
  fi
  lane=$(git -C "$REPO" log -1 --format='%(trailers:key=Amux-Session,valueonly,separator=)' "$built_sha" 2>/dev/null | head -n1)
  case "$lane" in
    ""|"(human)") return 0 ;;
  esac
  api=$(server_api_base)
  reply=$(curl -sk --max-time 8 -w $'\n%{http_code}' \
    "$api/api/board/overlap/deployment-permit?session=$lane" 2>/dev/null) || {
      echo "== !! OVERLAP GUARD UNMEASURED $built_sha — permit probe failed for $lane; refusing adoption" >> "$LOG"
      return 1
    }
  code=${reply##*$'\n'}
  body=${reply%$'\n'*}
  if [ "$code" = "404" ]; then
    echo "== !! OVERLAP GUARD BOOTSTRAP $built_sha — running server predates permit endpoint; allowing first adoption only" >> "$LOG"
    return 0
  fi
  if [ "$code" != "200" ]; then
    echo "== !! OVERLAP GUARD REFUSED $built_sha — permit HTTP $code for $lane: ${body:0:300}" >> "$LOG"
    return 1
  fi
  allowed=$(printf '%s' "$body" | python3 -c 'import json,sys; print("yes" if json.load(sys.stdin).get("allowed") is True else "no")' 2>/dev/null || echo no)
  if [ "$allowed" != yes ]; then
    echo "== !! OVERLAP GUARD REFUSED $built_sha — $lane is a linked non-owner; reconcile/scope-split before deployment: ${body:0:500}" >> "$LOG"
    return 1
  fi
  return 0
}

_at_synced=$SECONDS
if ! overlap_deploy_permitted; then
  # Do not advance the stamp: a later explicit reconciliation must make this
  # exact committed tree eligible again, and the refusal line above is a sweep
  # signal rather than a silent no-op.
  exit 0
fi

# PROVENANCE (AEAB-12). Provenance still records whether this checkout happens
# to be on main, but it is no longer an activation decision. ATE-93 showed why:
# a valid-looking local stamp and an off-main live image can coexist after a
# foreign builder runs. The exact `ACTIVATION_REF` gate above is the sole normal
# activation authority. This script does not fetch. The launcher in front of it
# (rust-auto-build-authority.sh) fetches only the activation ref's
# remote-tracking ref, at a bounded interval and fast-forward only, so a
# self-hosted install with nobody landing work still sees main move; a fetch
# that fails leaves the ref where it was and the gate fails closed on it,
# never adopting a checkout-local commit.
on_main=no
if git -C "$REPO" merge-base --is-ancestor HEAD main 2>/dev/null \
   || git -C "$REPO" merge-base --is-ancestor HEAD origin/main 2>/dev/null; then
  on_main=yes
fi
head_ref=$(git -C "$REPO" rev-parse --abbrev-ref HEAD 2>/dev/null || echo "?")
# A file rather than only a log line, because ~/.amux/logs/rust-auto-build.log is
# not somewhere anyone looks — a tag in a store the reader never opens is the same
# failure as no tag. The SessionStart freshness hook reads this and says it at the
# one moment a session is about to build on it.
#
# AEAB-50: COMPUTED here, WRITTEN after a successful install. It used to be written
# right here, before the build, and nowhere else — so it recorded the sha this run
# was ABOUT TO ATTEMPT, not the one running. Three consequences, and the third is
# the one that matters:
#   1. wrong for the whole duration of every build. Every build on this machine is
#      cold right now (free space sits under the cache threshold), so that window
#      is ~1.5-2 min out of every 60s tick.
#   2. observed 2026-08-23: the file read {"sha":"9ef46b1f","on_main":"yes"} while
#      both servers reported commit 23ddb8d1d91d, an unmerged branch, because the
#      correcting build was still running. I read it as "the fleet is corrected"
#      and it was not.
#   3. a FAILED build left the file permanently asserting a deploy that never
#      happened, with nothing to correct it. The failure branch below already says
#      "running server keeps the last good build" — so the file must keep
#      describing THAT build, and now it does: on failure it is not touched.
# The freshness hook quotes this as "the RUNNING SERVER is N behind; built <sha>",
# the line a session uses to decide whether its merge has deployed. That sentence
# was false whenever the last build failed or was in flight.
PROV_FILE="${AMUX_RS_BUILD_PROVENANCE:-$HOME/.amux/rust-build-provenance.json}"
PROV_JSON=$(printf '{"sha":"%s","ref":"%s","on_main":"%s","built_at":"%s"}' \
  "$built_sha" "$head_ref" "$on_main" "$(date '+%F %T')")

# A seam so the predicate above is TESTABLE against real repos rather than
# restated in a test that could not notice it changing. Everything before this
# point is cheap and touches no network; a cargo build is neither, which is why
# scripts/test-build-provenance.sh stops here instead of asserting on a copy of
# the logic.
if [ "${AMUX_RS_BUILD_PROVENANCE_ONLY:-}" = "1" ]; then
  # The seam still WRITES, because what it exists to test is the predicate that
  # produces these fields, and a test that cannot read the output tests nothing.
  # The real path deliberately does not write here — see AEAB-50 above.
  printf '%s\n' "$PROV_JSON" > "$PROV_FILE" 2>/dev/null || true
  [ "$on_main" = "yes" ] || echo "OFF-MAIN $head_ref $built_sha"
  exit 0
fi

# Every gate above has run (authority, cooldown, shell defer, overlap).
_at_permitted=$SECONDS
# A crates/ commit can still be one that only changed the dashboard. A
# disk-clear diagnostic run never installs anything, so it never re-stamps.
[ "$head" != "$last" ] && RESTAMP_CANDIDATE=1
[ "${AMUX_RS_DISK_CLEAR_ONLY:-}" = 1 ] && RESTAMP_CANDIDATE=0
# The launcher names a finished build only when its compile inputs differ from the live server's.
[ -n "${AMUX_DEPLOY_ATTEMPT_FILE:-}" ] && RESTAMP_CANDIDATE=0
if [ "${RESTAMP_CANDIDATE:-0}" = 1 ] && restamp_without_compile "$built_sha" >> "$LOG" 2>&1; then
  exit 0
fi

{
  # BUILT sha first, trigger second, and both LABELLED. This line printed `$head`
  # — the stamp key, i.e. the last commit that touched the build inputs — which
  # is exactly what the comment at `built_sha` above forbids, because the
  # worktree is created from `rev-parse HEAD` and those two commits differ
  # routinely on a checkout where lanes land work a minute apart. On 2026-08-24
  # it logged `building d55b7a63` twice while the binaries stamped
  # AMUX_BUILD_COMMIT=2b428975, and a peer reading this line used it as evidence
  # that two same-source builds had compiled different trees — nearly disproving
  # a correct non-reproducibility finding with a sha this script had disclaimed
  # forty lines earlier. The comment was right and the code contradicted it,
  # which is the shape where reading EITHER one alone leaves you confident and
  # wrong. The trigger is still worth printing; it just may not pose as the
  # thing that got built.
  # A bad committed source used to rebuild every 60-second launchd tick. Bound
  # repeated attempts, but retry immediately when the build inputs change.
  retry_s="${AMUX_BUILD_FAILURE_RETRY_SECS:-900}"
  case "$retry_s" in
    ''|*[!0-9]*|0) echo '== cargo_build_retry_invalid: retry seconds must be positive'; exit 1 ;;
  esac
  failed_head=''; failed_at=0
  if [ -r "${STAMP}.failed" ]; then
    read -r failed_head failed_at < "${STAMP}.failed" || true
    case "$failed_at" in ''|*[!0-9]*) failed_at=0 ;; esac
  fi
  retry_now=$(date +%s)
  # ROLLED BACK (AMUX_ACTIVATION_ROLLBACK, below): that commit built but did not
  # come up healthy. Retrying it on the failure cooldown would take the server
  # down again every 15 minutes, so it is held until the build inputs move.
  rolled_head=''
  [ -r "${STAMP}.rolled_back" ] && read -r rolled_head _ < "${STAMP}.rolled_back" || true
  # A hold whose commit has the SAME build inputs as the binary that was put
  # back (the stamp names the inputs of what is installed) protects nothing:
  # the restored binary is that code. Such a hold only clears when crates/ next
  # changes, which held deploys from 2026-11-04 05:53Z for 31 hours while every
  # newer main commit touched only scripts and docs. Clear it, and say so.
  if [ -n "$rolled_head" ] && [ "$rolled_head" = "$head" ] && [ "$last" = "$head" ]; then
    rm -f "${STAMP}.rolled_back"
    echo "== WARN activation_rollback_hold_cleared trigger=$head: the restored binary was built from the same inputs, so holding this commit protects nothing verdict=activation_rollback_hold_same_inputs"
    rolled_head=''
  fi
  if [ "${AMUX_RS_DISK_CLEAR_ONLY:-0}" != 1 ] && [ -n "$rolled_head" ] && [ "$rolled_head" = "$head" ]; then
    echo "== activation_rollback_hold trigger=$head: rolled back as unhealthy; waiting for a newer commit verdict=activation_rollback_hold"
    exit 0
  fi
  if [ "${AMUX_RS_DISK_CLEAR_ONLY:-0}" != 1 ] && [ "$failed_head" = "$head" ] \
      && [ "$failed_at" -le "$retry_now" ] && [ "$((retry_now - failed_at))" -lt "$retry_s" ]; then
    echo "== cargo_build_backoff trigger=$head retry_in_s=$((retry_s - retry_now + failed_at))"
    exit 0
  fi
  # WAIT FOR THE BINARY ANOTHER HOST IS BUILDING (Z4). With a prebuilt directory set,
  # the build host is compiling this sha too, and a local compile here is the one that
  # OOMs on the sandbox. Each pass that finds no binary yet comes back on the next one,
  # for at most AMUX_DEPLOY_PREBUILT_WAIT_S (600); past that it compiles here and says so.
  if [ -n "${AMUX_DEPLOY_PREBUILT_DIR:-}" ] && [ "${AMUX_RS_DISK_CLEAR_ONLY:-0}" != 1 ] \
     && [ ! -s "$AMUX_DEPLOY_PREBUILT_DIR/$built_sha/amux-server" ]; then
    _pw="${STAMP}.prebuilt_wait.$built_sha"
    [ -f "$_pw" ] || date +%s > "$_pw"
    _waited=$(( $(date +%s) - $(cat "$_pw" 2>/dev/null || date +%s) ))
    if [ "$_waited" -lt "${AMUX_DEPLOY_PREBUILT_WAIT_S:-600}" ]; then
      echo "== $(date '+%F %T') waiting ${_waited}s for the prebuilt binary of $built_sha verdict=deploy_prebuilt_waiting"
      exit 0
    fi
    echo "== WARN no prebuilt binary for $built_sha after ${_waited}s; compiling here verdict=deploy_prebuilt_timeout"
  fi
  # Every hold is behind it: from here on the launcher's finished build has had its try.
  [ -z "${AMUX_DEPLOY_ATTEMPT_FILE:-}" ] || echo "$built_sha" > "$AMUX_DEPLOY_ATTEMPT_FILE" 2>/dev/null || true
  echo "== $(date '+%F %T') building $built_sha (trigger: $head, previous stamp: ${last:-none})"
  # What stood between the launcher waking and this line. 194 s of it had no name on 2026-12-26:
  # GitHub's file for 255b664c9 was ready and the deploy had not begun.
  echo "== deploy stages before the build sha=$built_sha ${AMUX_PASS_STAGES:-launcher=none} lock_s=$_at_lock sync_s=$(( _at_synced - _at_lock )) permit_s=$(( _at_permitted - _at_synced )) restamp_s=$(( SECONDS - _at_permitted )) verdict=deploy_stages_before"
  if [ "$on_main" != "yes" ]; then
    echo "== !! OFF-MAIN: $built_sha is on '$head_ref', which is not contained in main."
    echo "==    Installing it makes it the live build for the WHOLE FLEET within ~5s,"
    echo "==    with no CI and no review. Intentional pin? fine. Accident? put"
    echo "==    $REPO back on main — develop in a git worktree, not the build source."
  fi
  # DISK GUARD (AMUX-2754). Runs BEFORE the worktree checkout below, because
  # that checkout writes 1000+ files — freeing space after consuming it is the
  # wrong order when the whole point is that the volume is nearly full. The shared target dir has no GC — cargo never
  # reclaims — so it grows without bound, and on 2026-08-10 the volume hit
  # 741MB free with a 50-session fleet and writes failing with ENOSPC.
  #
  # The trigger is FREE DISK, deliberately not target-dir size. Disk-full is
  # the thing that actually broke the fleet; dir size is a proxy for it whose
  # threshold would be a guess, and the same 28GB is fine on this volume and
  # fatal on a smaller one. Free space is the condition that is absent in the
  # healthy state, which is the signal worth tripping on.
  #
  # Clearing the cache costs one cold build (~3min, once). That is the cheap
  # side of this trade by a wide margin: the expensive side is every lane
  # failing to write.
  # CLEAR THE IDLE CACHE FIRST, AND THE ONE THIS BUILD NEEDS ONLY AS A LAST
  # RESORT. Until 2026-08-19 this deleted `rust-build-target` unconditionally —
  # the cache it was ABOUT TO FILL on the very next line — while
  # `rust-build-target-e2e-head` sat untouched beside it at 4.2GB. Measured that
  # day: the clear fired 16 times, free space still reached 1GB, and each pass
  # freed ~2GB that the immediately-following cold build put straight back. A
  # treadmill that burns a cold build every 60s and never relieves the pressure,
  # while four times as much reclaimable space sat one directory over.
  #
  # So: order by what this build does NOT need, re-measure between steps, and
  # stop as soon as the floor is cleared. `-e2e-head` belongs to e2e/serve-head.sh
  # and is regenerable; clearing it costs a cold e2e build the next time someone
  # runs e2e locally, which is far rarer than this 60s tick.
  # `df -Pk` / `du -sk`, NOT `df -g` / `du -sg`. The -g forms are BSD-only: GNU
  # coreutils rejects them with "df: invalid option -- 'g'", FREE_GB comes back
  # EMPTY, `${FREE_GB:-999}` substitutes 999, and the guard silently never fires.
  # A disk guard that is a no-op on Linux while reporting nothing is the shape
  # this repo keeps finding — it does not fail, it just quietly does not run.
  # Caught by scripts/test-build-disk-clear.sh on its first CI run; the Rust side
  # already had it right (storage::disk_free_bytes uses `df -Pk`), so this was
  # one convention drifting from another inside the same codebase.
  # TWO THRESHOLDS, BECAUSE THERE ARE TWO QUESTIONS (AEAB-35). The first cut of
  # this used one number for both and the keep-warm exit below became DEAD CODE:
  # it fired only once free space reached AMUX_BUILD_MIN_FREE_GB (25GB), on a
  # volume sitting at 4GB, so after reclaiming the idle cache the condition was
  # still false and the shared cache was destroyed anyway. Measured: zero
  # "reclaimed to" lines, ever. A stop condition above the achievable maximum is
  # not a stop condition — the mirror of "a threshold below the baseline is not a
  # detector", and it reads perfectly sensibly in review.
  #
  #   AMUX_BUILD_MIN_FREE_GB (25)             — is the FLEET at ENOSPC risk?
  #                                             Right number for that; AMUX-2754
  #                                             is 741MB free with lanes failing
  #                                             to write. It decides whether to
  #                                             reclaim AT ALL.
  #   AMUX_BUILD_SACRIFICE_CACHE_BELOW_GB (8) — can THIS BUILD proceed while
  #                                             keeping its cache? A cargo build
  #                                             plus a ~5GB target dir needs
  #                                             single-digit GB, not 25.
  #
  # Between the two, reclaim the idle caches and let the build stay warm. Below
  # the lower one, the shared cache genuinely is worth a cold build.
  # DEBUG ARTIFACT CLEANUP (2026-08-29). This script ONLY builds --release, but
  # cargo check/test runs from fleet sessions land in debug/ using the same
  # CARGO_TARGET_DIR. Debug artifacts are never reused by this script and can
  # accumulate without bound — 229 GB was observed on 2026-08-29. The threshold
  # is 32 GB: full workspace tests legitimately exceeded the old 10 GB limit,
  # so every release build destroyed their cache and forced another cold build.
  # safe-cargo now reduces debug data and enforces a 40 GB target ceiling while
  # running. This idle cleanup stays below that ceiling; the floor is
  # measured BEFORE clearing so the log line is honest.
  #
  # Not found, or broken: nothing is reclaimed on this run, and the build goes on.
  _reclaim="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/deploy-reclaim.sh"
  if ! { bash -n "$_reclaim" 2>/dev/null && . "$_reclaim"; }; then
    reclaim_target() { :; }; reclaim_oversized_debug() { :; }
    echo "== WARN no usable deploy-reclaim.sh beside the builder; no cache is cleared verdict=deploy_reclaim_missing"
  fi
  FREE_GB=$(df -Pk "$HOME" | awk 'NR==2{print int($4/1048576)}')
  if [ "${AMUX_RS_DISK_CLEAR_ONLY:-}" = 1 ] || [ "${FREE_GB:-999}" -lt "${AMUX_BUILD_MIN_FREE_GB:-25}" ]; then
    # Short of space (a statfs, never a du): what no build reads goes first.
    AMUX_PRUNE_ANY_AGE=1 bash "$REPO/scripts/prune-superseded-incremental.sh" "${AMUX_DEPLOY_TARGET_DIR:-$HOME/.amux/rust-build-target}/deploy/incremental" 0 2>&1 | sed 's/^/== before the build, disk short: /' || true
    reclaim_oversized_debug
    FREE_GB=$(df -Pk "$HOME" | awk 'NR==2{print int($4/1048576)}')
  fi
  if [ "${FREE_GB:-999}" -lt "${AMUX_BUILD_MIN_FREE_GB:-25}" ]; then
    for cand in "$HOME/.amux/rust-build-target-e2e-head" "$HOME/.amux/rust-build-target"; do
      [ -d "$cand" ] || continue
      if [ "$cand" = "$HOME/.amux/rust-build-target" ]; then
        # LAST RESORT. Only sacrifice the cache this build needs when free space
        # is below the level at which the build could keep it.
        if [ "${FREE_GB:-0}" -ge "${AMUX_BUILD_SACRIFICE_CACHE_BELOW_GB:-8}" ]; then
          echo "== reclaimed to ${FREE_GB}GB free (>= ${AMUX_BUILD_SACRIFICE_CACHE_BELOW_GB:-8}GB) — keeping the shared target dir, so this build stays warm."
          break
        fi
      fi
      CAND_GB=$(du -sk "$cand" 2>/dev/null | awk '{print int($1/1048576)}')
      if [ "$cand" = "$HOME/.amux/rust-build-target" ]; then
        echo "== DISK LOW: ${FREE_GB}GB free (< ${AMUX_BUILD_SACRIFICE_CACHE_BELOW_GB:-8}GB). Clearing the ${CAND_GB:-?}GB SHARED target dir only if idle — EVERY lane's next build goes cold."
      else
        echo "== DISK LOW: ${FREE_GB}GB free. Clearing the ${CAND_GB:-?}GB idle e2e target dir first, subject to the same Cargo safety guard."
      fi
      reclaim_target "$cand" "$cand"
      # Re-measure between candidates: what the idle cache freed is what decides
      # whether the shared one survives. Under dry-run there is nothing to
      # re-measure, so keep listing candidates to show the full order.
      if [ "${AMUX_RS_DISK_CLEAR_DRYRUN:-}" != "1" ]; then
        FREE_GB=$(df -Pk "$HOME" | awk 'NR==2{print int($4/1048576)}')
        if [ "${FREE_GB:-999}" -ge "${AMUX_BUILD_MIN_FREE_GB:-25}" ]; then
          echo "== reclaimed to ${FREE_GB}GB free — above the fleet floor, nothing further to clear."
          break
        fi
      fi
    done
  fi
  if [ "${AMUX_RS_DISK_CLEAR_ONLY:-}" = "1" ]; then exit 0; fi

  # Build from a clean, committed snapshot: a worktree of HEAD, so nobody's
  # uncommitted edits (or a mid-edit broken tree) can poison the deploy.
  #
  # ONE STABLE BUILD DIRECTORY, reset to the commit each time (2026-09-27).
  # This used to be a fresh `mktemp -d` worktree per build, and the comment
  # here claimed the shared target dir made that incremental. It did not:
  # cargo keys workspace crates by their source PATH, so a new directory
  # recompiled amux-server from scratch every deploy (5m45s to 9m40s
  # measured). A stable directory, hard-reset and cleaned to the committed
  # snapshot, keeps the same isolation from anyone's uncommitted edits and
  # lets the `deploy` profile rebuild only what changed (14s to 63s).
  # Falls back to a throwaway worktree if the stable one cannot be prepared.
  # GOT READY WHILE IT WAITED (deploy_ready.py): checked, unpacked and signed already. Taken once;
  # whatever does not match exactly is deleted there and everything below runs as ever.
  READY_SHA256=""; READY_SIGNED=""; READY_BIN="${AMUX_DEPLOY_TARGET_DIR:-$HOME/.amux/rust-build-target}/hosted/ready"
  if [ -f "$REPO/scripts/deploy_ready.py" ]; then
    _r=$(python3 -B "$REPO/scripts/deploy_ready.py" take --sha "$built_sha" --out "$READY_BIN" 2>&1) || { [ -z "$_r" ] || echo "$_r"; _r=""; }
    read -r READY_SHA256 READY_SIGNED _built <<< "$_r" || true
    [[ "$READY_SHA256" =~ ^[0-9a-f]{64}$ ]] || { READY_SHA256=""; READY_SIGNED=""; }
  fi
  BUILD_SHA="$(git -C "$REPO" rev-parse HEAD)"
  STABLE="${AMUX_DEPLOY_SRC:-$HOME/.amux/deploy-build-src}"
  if [ -n "$READY_SHA256" ]; then
    WORK="$REPO"; WORK_STABLE=1   # nothing is compiled, so no source is checked out for it
  elif [ -d "$STABLE" ] && git -C "$STABLE" rev-parse --is-inside-work-tree >/dev/null 2>&1 \
      && git -C "$STABLE" reset -q --hard && git -C "$STABLE" clean -qfdx \
      && git -C "$STABLE" checkout -q --detach "$BUILD_SHA"; then
    WORK="$STABLE"; WORK_STABLE=1
  else
    rm -rf "${STABLE:?}"; git -C "$REPO" worktree prune 2>/dev/null || true
    if git -C "$REPO" worktree add --detach "$STABLE" "$BUILD_SHA" >/dev/null 2>&1; then
      WORK="$STABLE"; WORK_STABLE=1
    else
      echo "== stable build dir $STABLE unavailable; building in a throwaway worktree (cold, slow)"
      WORK=$(mktemp -d /tmp/amux-rs-build.XXXXXX)
      git -C "$REPO" worktree add --detach "$WORK" "$BUILD_SHA" >/dev/null
    fi
  fi
  [ "$(git -C "$WORK" rev-parse HEAD)" = "$BUILD_SHA" ] || { echo "== build dir is not at $BUILD_SHA; refusing"; exit 1; }
  # The deploy profile's output. The remote-build path produces a release
  # binary at the release path, so it sets BUILT_BIN to that below.
  # The deploy build's own target directory, shared with rust-prebuild.sh,
  # which already honoured AMUX_DEPLOY_TARGET_DIR while this hardcoded the
  # fleet's directory: cargo locks a whole target directory, so a lane's
  # `cargo test` there held a deploy compile (423 s against a usual 130 s,
  # 2026-11-12). Default unchanged.
  DEPLOY_TARGET="${AMUX_DEPLOY_TARGET_DIR:-$HOME/.amux/rust-build-target}"
  BUILT_BIN="$DEPLOY_TARGET/deploy/amux-server"
  # CAPTURE THE WHOLE BUILD, THEN DECIDE WHAT TO KEEP (AMUX-2927).
  #
  # This was `cargo build ... 2>&1 | tail -3`, and on a FAILURE cargo's last
  # three lines are the summary — "error: could not compile ... due to N
  # previous errors" and a warning — while the line that names the actual
  # problem (`error[E0432]: unresolved import ...`, with its file and line) is
  # thousands of lines earlier and was thrown away. Every build failure was
  # therefore undiagnosable from the log it wrote, which is ethos rule 4: the
  # instrument could not express the discriminator.
  #
  # Success still logs three lines — terseness there is the point, and this
  # runs every 60s. Only the failing path pays for detail, which is the path
  # that needs it.
  BUILD_OUT=$(mktemp /tmp/amux-rs-buildout.XXXXXX)
  # REMOTE BUILD, opt-in via AMUX_REMOTE_BUILD_HOST (~/.amux/server.env,
  # private — never a hostname in this public script). Same output contract
  # as the local branch below: on success the binary lands at the SAME
  # conventional path ($HOME/.amux/rust-build-target/release/amux-server),
  # so the `install` line after this block is unchanged for either path.
  #
  # Falls back to LOCAL on any remote failure (host unreachable, context
  # misconfigured, remote build itself failed) rather than treating remote
  # unavailability as a hard stop — this machine's own remote link has
  # measured real, if infrequent, outages (a site-to-site netbird flake,
  # not this script's problem to fix), and a fleet with no live deploy at
  # all is worse than one that occasionally pays the local-build memory
  # cost it was built to avoid. The fallback is LOGGED, never silent — see
  # AMUX-48's frustrations.md entry for why a silent wrong-path here would
  # cost exactly what it already cost once.
  # THE DEPLOY PROFILE ONLY PAYS OFF WITH ITS OWN SETTINGS (2026-09-27).
  # safe-cargo defaults CARGO_INCREMENTAL=0 and CARGO_BUILD_JOBS=2 for routine
  # fleet checks. The env var overrides `incremental = true` in
  # [profile.deploy], and a 2-slot jobserver runs its 256 codegen units two at
  # a time, so a one-crate rebuild measured 14-63s by hand took 7m50s-8m31s
  # here. On a Mac the builder takes every core; elsewhere it keeps
  # safe-cargo's default unless AMUX_DEPLOY_JOBS says otherwise, because the
  # small Linux box is memory-bound. safe-cargo's RSS budget still applies.
  if [ -n "${AMUX_DEPLOY_JOBS:-}" ]; then
    DEPLOY_JOBS="$AMUX_DEPLOY_JOBS"
  elif [ "$(uname -s)" = Darwin ]; then
    # Absolute path: this script's PATH (line 17) omits /usr/sbin, and a bare
    # `sysctl` silently fell back to 2 on the first live run (dd36d783, 355s).
    DEPLOY_JOBS="$(/usr/sbin/sysctl -n hw.ncpu 2>/dev/null || getconf _NPROCESSORS_ONLN 2>/dev/null || true)"
    if [ -z "$DEPLOY_JOBS" ]; then
      DEPLOY_JOBS=2
      echo "== WARN deploy_jobs_fallback could not read the core count; building with jobs=2"
    fi
  else
    DEPLOY_JOBS="${CARGO_BUILD_JOBS:-2}"
  fi
  # NICED, so the fleet's own work wins the CPU when they contend
  # (mixpeek-override, 2026-10-03 13:08Z: rustc at ~810% CPU and nice 0 beside
  # a 13-member land hold at load 50-60 on 28 cores). An idle host still gives
  # the build every core, so a quiet deploy is no slower. AMUX_DEPLOY_NICE
  # (default 10; 0 disables).
  DEPLOY_NICE="${AMUX_DEPLOY_NICE:-10}"
  # A STRAINED MAC GETS A POLITE BUILD (Mac cpu RCA 20261211-111132).
  # server.env sets AMUX_DEPLOY_NICE=0 so a quiet Mac deploys fast (bfc81b6d5),
  # but that also ran every deploy at nice 0 on all 28 cores while load sat at
  # 40-58 with swap nearly full: 12 builds that day, ~1.8 h, ~10.5 GB peak
  # each, on top of every lane. When load per core is at the resource guard's
  # strained mark (AMUX_DEPLOY_STRAINED_LOAD_PER_CORE, default 1.5) as the
  # build starts, it runs at nice 10 on half the cores, and says so.
  # BEGIN strained-yield (scripts/test-deploy-strained-yield.sh runs this block)
  DEPLOY_STRAINED_AT="${AMUX_DEPLOY_STRAINED_LOAD_PER_CORE:-1.5}"
  DEPLOY_LOAD1="${AMUX_TEST_LOAD1:-$(/usr/sbin/sysctl -n vm.loadavg 2>/dev/null | awk '{print $2}' || cut -d' ' -f1 /proc/loadavg 2>/dev/null)}"
  DEPLOY_CORES="${AMUX_TEST_CORES:-$(/usr/sbin/sysctl -n hw.ncpu 2>/dev/null || getconf _NPROCESSORS_ONLN 2>/dev/null || echo 1)}"
  if awk -v l="${DEPLOY_LOAD1:-0}" -v c="${DEPLOY_CORES:-1}" -v t="${DEPLOY_STRAINED_AT:-1.5}" 'BEGIN{exit !(c>0 && t>0 && l/c >= t)}'; then
    DEPLOY_STRAINED=1
    DEPLOY_NICE_WAS="$DEPLOY_NICE"; DEPLOY_JOBS_WAS="$DEPLOY_JOBS"
    [ "${DEPLOY_NICE:-0}" -lt 10 ] 2>/dev/null && DEPLOY_NICE=10
    HALF=$(( ${DEPLOY_CORES:-2} / 2 )); [ "$HALF" -lt 2 ] && HALF=2
    [ "${DEPLOY_JOBS:-0}" -gt "$HALF" ] 2>/dev/null && DEPLOY_JOBS="$HALF"
    echo "== deploy build on a strained host load1=$DEPLOY_LOAD1 cores=$DEPLOY_CORES threshold_per_core=$DEPLOY_STRAINED_AT nice $DEPLOY_NICE_WAS->$DEPLOY_NICE jobs $DEPLOY_JOBS_WAS->$DEPLOY_JOBS verdict=deploy_build_yielded_to_strained_host"
  fi
  # END strained-yield
  DEPLOY_T0=$(date +%s)
  DEPLOY_PREPARE_S=$(( DEPLOY_T0 - retry_now ))
  echo "== deploy build settings incremental=1 jobs=$DEPLOY_JOBS nice=$DEPLOY_NICE load=$(/usr/sbin/sysctl -n vm.loadavg 2>/dev/null | awk '{print $2}' || cut -d' ' -f1 /proc/loadavg 2>/dev/null)"
  # A HEARTBEAT WHILE CARGO RUNS (AMUX-6530). The build writes to $BUILD_OUT,
  # so a long one left this log silent: on 2026-10-28 a 21-minute build under
  # load 70 read as a dead builder (deploy.builder_is_ticking, 600 s budget),
  # 1171 failures since 09-20. One line per AMUX_BUILD_HEARTBEAT_S while the
  # build runs; the loop also exits on its own if this script is gone.
  _builder_pid=$$
  ( while sleep "${AMUX_BUILD_HEARTBEAT_S:-60}"; do
      kill -0 "$_builder_pid" 2>/dev/null || exit 0
      echo "== deploy build running elapsed_s=$(( $(date +%s) - DEPLOY_T0 )) verdict=deploy_build_running"
    done ) &
  HB_PID=$!
  BUILD_OK=0
  # A BINARY ANOTHER HOST ALREADY BUILT FOR THIS COMMIT (docs/design/cicd-two-minutes.md,
  # Z4). The sandbox cannot compile main at all: one rustc peaks at 6.8 GB against its
  # 6.5 GB limit at any job count. mixpeek-dev builds each main commit from a warm cache
  # (43 to 46 s) and pushes it here through scripts/amux-prebuilt-receive.sh. It is used
  # only for this exact sha, only when it is a real executable, and it goes through the
  # same install, identity stamp, health check and rollback as a local build. Absent, the
  # build below runs as before.
  PREBUILT="${AMUX_DEPLOY_PREBUILT_DIR:+$AMUX_DEPLOY_PREBUILT_DIR/$built_sha/amux-server}"
  if [ -n "$READY_SHA256" ]; then
    BUILD_OK=1; BUILT_BIN="$READY_BIN"; DEPLOY_KIND=prebuilt
    echo "== deploy build was got ready while it waited: $built_sha, built by GitHub at $_built, signed $READY_SIGNED verdict=deploy_ready_used" | tee -a "$BUILD_OUT"
  elif [ -n "$PREBUILT" ] && [ -f "$PREBUILT" ] && [ -x "$PREBUILT" ] \
     && [ "$(wc -c < "$PREBUILT" | tr -d ' ')" -gt 1048576 ]; then
    mkdir -p "$DEPLOY_TARGET/deploy"
    cp -f "$PREBUILT" "$DEPLOY_TARGET/deploy/amux-server.prebuilt.$$" \
      && mv -f "$DEPLOY_TARGET/deploy/amux-server.prebuilt.$$" "$DEPLOY_TARGET/deploy/amux-server" \
      && BUILD_OK=1 && BUILT_BIN="$DEPLOY_TARGET/deploy/amux-server" && DEPLOY_KIND=prebuilt
    echo "== deploy build used the prebuilt binary for $built_sha ($(wc -c < "$PREBUILT" | tr -d ' ') bytes) ok=$BUILD_OK verdict=deploy_prebuilt_used" | tee -a "$BUILD_OUT"
  elif [ -n "$PREBUILT" ]; then
    echo "== deploy build: no prebuilt binary for $built_sha in $AMUX_DEPLOY_PREBUILT_DIR; compiling here verdict=deploy_prebuilt_missing"
  fi
  # Whether GitHub's build may be used is decided in one file, from the commit being built.
  if ! { bash -n "$REPO/scripts/deploy-hosted-setting.sh" 2>/dev/null && . "$REPO/scripts/deploy-hosted-setting.sh"; }; then
    deploy_hosted_head_start() { return 1; }
    echo "== hosted build off: no usable scripts/deploy-hosted-setting.sh in $REPO; compiling here verdict=deploy_hosted_setting_missing"
  fi
  if [ "$BUILD_OK" = 1 ]; then
    :
  elif [ -n "${AMUX_REMOTE_BUILD_HOST:-}" ]; then
    if "$REPO/scripts/rust-remote-build.sh" "$WORK" \
        "$DEPLOY_TARGET/release/amux-server" > "$BUILD_OUT" 2>&1; then
      BUILD_OK=1
      BUILT_BIN="$DEPLOY_TARGET/release/amux-server"
    else
      { echo "== remote build on '$AMUX_REMOTE_BUILD_HOST' failed, falling back to local:"; \
        cat "$BUILD_OUT"; } > "${BUILD_OUT}.remote" 2>&1
      mv "${BUILD_OUT}.remote" "$BUILD_OUT"
      # AMUX-70: run the local fallback through its own systemd scope, not
      # this script's — this unit already gets one via systemd (defense in
      # depth for the case where rust-auto-build.sh is invoked directly
      # from an interactive pane instead of via the timer).
      if (cd "$WORK" && AMUX_CARGO_DEPLOY_TURN=1 CARGO_TARGET_DIR="$DEPLOY_TARGET" CARGO_INCREMENTAL=1 CARGO_BUILD_JOBS="$DEPLOY_JOBS" nice -n "$DEPLOY_NICE" "$REPO/scripts/safe-cargo.sh" build --profile deploy -p amux-server) >> "$BUILD_OUT" 2>&1; then
        BUILD_OK=1
      fi
    fi
  elif HOSTED_HEAD_START=$(deploy_hosted_head_start "${DEPLOY_STRAINED:-0}"); then
    # What GitHub built from this commit, or what is compiled here: whichever is ready
    # first. Exit 10 is a hosted file whose attestation was checked; it then takes the
    # same install, signing, health check and rollback as a compiled one.
    _inc="$BUILD_OUT.includes"; compile_includes "$built_sha" > "$_inc" 2>/dev/null || : > "$_inc"
    _rc=0
    (cd "$WORK" && CARGO_TARGET_DIR="$DEPLOY_TARGET" CARGO_INCREMENTAL=1 CARGO_BUILD_JOBS="$DEPLOY_JOBS" \
      python3 "$REPO/scripts/deploy_hosted.py" race --repo "$REPO" --sha "$built_sha" --includes "$_inc" \
        --head-start "$HOSTED_HEAD_START" --out "$DEPLOY_TARGET/hosted/amux-server" -- \
        env AMUX_CARGO_DEPLOY_TURN=1 nice -n "$DEPLOY_NICE" "$REPO/scripts/safe-cargo.sh" build --profile deploy -p amux-server) > "$BUILD_OUT" 2>&1 || _rc=$?
    rm -f "$_inc"
    case "$_rc" in
      0) BUILD_OK=1 ;;
      10) BUILD_OK=1; BUILT_BIN="$DEPLOY_TARGET/hosted/amux-server"; DEPLOY_KIND=prebuilt ;;
    esac
    grep -aE '^== .*verdict=deploy_|^== deploy hosted detail' "$BUILD_OUT" || true
    if [ "$_rc" = 11 ]; then
      # Not a failure of this commit: no retry stamp, no cooldown. The newer one is a finished
      # build from here on, so while it waits for its time nothing newer is compiled either.
      sed -n 's/.*verdict=deploy_superseded to=\([0-9a-f]\{40\}\) file=\([0-9a-f]\{40\}\).*/\1 \2/p' "$BUILD_OUT" | tail -1 > "$HOME/.amux/prebuild-done.hosted"
      cut -d' ' -f1 "$HOME/.amux/prebuild-done.hosted" > "$HOME/.amux/prebuild-done"
      echo "== $(date '+%F %T') SUPERSEDED $built_sha: a newer commit's hosted build is ready verdict=deploy_build_superseded"
      exit 0
    fi
  else
    if (cd "$WORK" && AMUX_CARGO_DEPLOY_TURN=1 CARGO_TARGET_DIR="$DEPLOY_TARGET" CARGO_INCREMENTAL=1 CARGO_BUILD_JOBS="$DEPLOY_JOBS" nice -n "$DEPLOY_NICE" "$REPO/scripts/safe-cargo.sh" build --profile deploy -p amux-server) > "$BUILD_OUT" 2>&1; then
      BUILD_OK=1
    fi
  fi
  # A STALE INCREMENTAL CACHE FAILS THE LINK, NOT THE COMPILE (AF-1012). On
  # 2026-10-29 two green commits in a row (496d9cff6, ed0421bf3) failed to
  # deploy with "ld: symbol(s) not found" for a function that compiles fine,
  # and backoff retried the same cache every ~13 minutes: the server stayed
  # 11 commits behind until the amux_server incremental trees were cleared by
  # hand. Clear them through the target guard (it defers while another build
  # holds the target) and build once more; dependency caches stay.
  if [ "$BUILD_OK" = 0 ] && grep -aqE 'symbol\(s\) not found|Undefined symbols for architecture|undefined reference to' "$BUILD_OUT"; then
    echo "== WARN deploy link failed on unresolved symbols; clearing the amux_server incremental trees and retrying once verdict=deploy_incremental_link_retry"
    for _inc in "$DEPLOY_TARGET/deploy/incremental"/amux_server-*; do
      [ -d "$_inc" ] || continue
      python3 "$REPO/scripts/cargo-target-guard.py" clear --target "$DEPLOY_TARGET" --path "$_inc" 2>&1 | sed 's/^/== /' || true
    done
    if (cd "$WORK" && AMUX_CARGO_DEPLOY_TURN=1 CARGO_TARGET_DIR="$DEPLOY_TARGET" CARGO_INCREMENTAL=1 CARGO_BUILD_JOBS="$DEPLOY_JOBS" nice -n "$DEPLOY_NICE" "$REPO/scripts/safe-cargo.sh" build --profile deploy -p amux-server) >> "$BUILD_OUT" 2>&1; then
      BUILD_OK=1
    fi
    echo "== deploy_incremental_link_retry ok=$BUILD_OK"
  fi
  # Explicit exit-code-derived flag, NOT a file-existence check: a stale
  # binary from an earlier successful build sitting at this same path would
  # make `[ -x ... ]` true even after a genuine failure, silently
  # re-installing old code and reporting success — the exact "wrong answer,
  # not wrong-looking" shape ethos rule 4 exists to catch.
  # Under set -e: a heartbeat that already exited makes `kill` fail, and
  # `wait` on a killed one returns 143. Either would abort the deploy itself.
  kill "$HB_PID" 2>/dev/null || true; wait "$HB_PID" 2>/dev/null || true; HB_PID=
  DEPLOY_ELAPSED=$(( $(date +%s) - DEPLOY_T0 ))
  # NEVER INSTALL A STAND-IN. A real amux-server is over 100 MB; the builder tests'
  # fake cargo writes a 35-byte script, and one landed in the Mac's real deploy
  # directory on 2026-11-12 (3283eeb11). Anything under 1 MB is a failed build.
  if [ "$BUILD_OK" = 1 ] && [ "$(wc -c < "$BUILT_BIN" 2>/dev/null | tr -d ' ' || echo 0)" -le "${AMUX_DEPLOY_MIN_BIN_BYTES:-1048576}" ]; then
    echo "== ERROR deploy build produced $(wc -c < "$BUILT_BIN" 2>/dev/null | tr -d ' ' || echo 0) bytes at $BUILT_BIN, not a server; refusing to install it verdict=deploy_binary_too_small"
    BUILD_OK=0
  fi
  echo "== deploy build elapsed_s=$DEPLOY_ELAPSED ok=$BUILD_OK jobs=$DEPLOY_JOBS"
  # Cargo says when another build holds the target directory; that wait is
  # part of elapsed_s, and BUILD_OUT is deleted, so name it here.
  if grep -q "Blocking waiting for file lock" "$BUILD_OUT" 2>/dev/null; then
    echo "== WARN deploy build waited for another cargo on $DEPLOY_TARGET (set AMUX_DEPLOY_TARGET_DIR to give deploys their own) verdict=deploy_build_lock_wait"
  fi
  # A slow build is the regression this block exists to prevent, and nothing
  # else would say so: the deploy still lands, just minutes late.
  if [ "$BUILD_OK" = 1 ] && [ "$DEPLOY_ELAPSED" -gt "${AMUX_DEPLOY_SLOW_S:-180}" ]; then
    echo "== WARN deploy_build_slow elapsed_s=$DEPLOY_ELAPSED threshold_s=${AMUX_DEPLOY_SLOW_S:-180} jobs=$DEPLOY_JOBS incremental=1 (a cold cache or a dependency bump is expected to be slow once)"
  fi
  if [ "$BUILD_OK" = 1 ]; then
    tail -3 "$BUILD_OUT"
    # Build the complete replacement beside the live executable, including its
    # final signature, and expose it with ONE atomic rename. `install` used to
    # truncate the executable that the running server was watching and then
    # `codesign` changed it a second time. On macOS that creates a real interval
    # where the path names an invalid/partially-signed program. The self-adopter
    # can observe that interval, fail its exec, exit, and leave launchd stuck at
    # EX_CONFIG until somebody manually re-registers the agent. From a phone the
    # symptom is simply that the canonical Tailscale URL stays offline.
    INSTALL_TMP="${INSTALL}.new.$$"
    _t_copy=$(date +%s)
    # A clone where the disk can make one: this was one of three writes of 240 MB.
    { [ "$(uname -s)" = Darwin ] && cp -c "$BUILT_BIN" "$INSTALL_TMP" 2>/dev/null && chmod 0755 "$INSTALL_TMP"; } || install -m 0755 "$BUILT_BIN" "$INSTALL_TMP"
    _t_sign=$(date +%s)
    # STABLE CODE IDENTITY, or say why there is not one (AMUX-3527).
    #
    # cargo/rustc emit a LINKER-SIGNED ADHOC binary: `Signature=adhoc`,
    # `TeamIdentifier=not set`. macOS TCC has no stable identity to key an
    # approval to for such a binary, so it keys on the cdhash — a content hash
    # of the executable. This script replaces that executable on every commit
    # that touches crates/: 743 times between 2026-08-09 and 08-23, ~53 a day.
    # Each replacement is therefore a program macOS has never seen, and every
    # approval the human granted the previous one is void.
    #
    # What that looks like from outside: the "amux-server-rs would like to
    # access data from other apps" dialog, forever, several times a day, with
    # clicking Allow having no lasting effect — because the thing that was
    # allowed no longer exists. The owner reported it as getting the prompt "a
    # billion times" and asked to just allow it; the honest answer is that
    # allowing CANNOT stick until the identity is stable, which is this block.
    # (The read that trips it is `~/Library/Application Support/Google/Chrome/
    # Local State` in integrations/browser.rs — another app's data directory,
    # which is exactly the service the dialog names.)
    #
    # Signing is OPT-IN and silent-by-absence on purpose: this script is the
    # deploy path for the whole fleet, so the change must be incapable of
    # stopping an install. Every signing command below is guarded; with no
    # identity present the completed temp binary is atomically installed
    # unchanged, plus one line saying why it remains ad-hoc signed.
    #
    # Creating the identity is a KEYCHAIN action and therefore the human's:
    #   Keychain Access ▸ Certificate Assistant ▸ Create a Certificate…
    #     name: amux-dev   type: Self Signed Root   Code Signing
    # then it is picked up here automatically on the next build.
    if [ -n "$READY_SIGNED" ] && [ "$READY_SIGNED" = "${AMUX_CODESIGN_IDENTITY:-amux-dev}" ]; then
      echo "== signed as '$READY_SIGNED' while it waited"
    elif [ "$(uname -s)" = "Darwin" ]; then
      READY_SHA256=""   # signed here, so its bytes are new ones
      CS_ID="${AMUX_CODESIGN_IDENTITY:-amux-dev}"
      if security find-identity -v -p codesigning 2>/dev/null | grep -qF "$CS_ID"; then
        # --identifier IS LOAD-BEARING, and leaving it out silently defeats the
        # whole fix. Measured: signing two copies of the same binary produced
        # `amux-server-rs-55554944c0c5…` for one and `amux_server-f10e2da7…` for
        # the other — codesign derives the identifier from the file when it has
        # no better source, so it drifts with the filename and with whatever
        # rustc last embedded. TCC matches on identifier AND certificate, so a
        # drifting identifier re-prompts exactly like a drifting cdhash, and the
        # signing would look like it was working. Pinned, both copies came back
        # `com.amux.server-rs` regardless of filename or content.
        if codesign --force --sign "$CS_ID" --identifier com.amux.server-rs \
                    --timestamp=none "$INSTALL_TMP" 2>&1; then
          echo "== signed as '$CS_ID' — TCC approvals survive this rebuild"
        else
          echo "== WARN codesign as '$CS_ID' FAILED; binary stays adhoc and macOS will re-prompt"
        fi
      else
        echo "== WARN binary is ADHOC-signed (no '$CS_ID' codesigning identity): macOS treats" \
             "every rebuild as a new program, so TCC re-prompts and 'Allow' cannot stick." \
             "Create the identity (see AMUX-3527) or set AMUX_CODESIGN_IDENTITY."
      fi
    fi
    _t_receipt=$(date +%s)
    PROV_JSON=$(python3 - "$INSTALL_TMP" "$PROV_JSON" "$head" "$READY_SHA256" <<'PYIDENTITY'
import hashlib,json,sys
with open(sys.argv[1], 'rb') as f:
    full=hashlib.file_digest(f, 'sha256').hexdigest() if hasattr(hashlib, 'file_digest') else hashlib.sha256(f.read()).hexdigest()
if sys.argv[4] and full!=sys.argv[4]: raise SystemExit(3)
build=full[:16]
d=json.loads(sys.argv[2]); d.update(build=build, trigger=sys.argv[3], compiled_at=d['sha'])
print(json.dumps(d))
PYIDENTITY
) || {
      # The last look before the swap: these are not the bytes that were checked. Nothing is
      # installed, this was no try, and the next pass checks GitHub's file from the start.
      echo "== !! the copy got ready for $built_sha changed before the swap; not installed verdict=deploy_ready_changed"
      rm -f "$INSTALL_TMP" "$READY_BIN"; INSTALL_TMP=""
      [ -z "${AMUX_DEPLOY_ATTEMPT_FILE:-}" ] || rm -f "$AMUX_DEPLOY_ATTEMPT_FILE"
      exit 0
    }
    # AMUX_ACTIVATION_ROLLBACK=1 (amux Cloud, which deploys main's tip without
    # waiting for CI): keep what is live, so a build that installs but does not
    # come up healthy is put back below.
    if [ "${AMUX_ACTIVATION_ROLLBACK:-1}" = 1 ] && [ -f "$INSTALL" ]; then
      { [ "$(uname -s)" = Darwin ] && cp -cp "$INSTALL" "${INSTALL}.rollback" 2>/dev/null; } || cp -p "$INSTALL" "${INSTALL}.rollback" 2>/dev/null || rm -f "${INSTALL}.rollback"
      if [ -f "${INSTALL}.identity.json" ]; then cp -p "${INSTALL}.identity.json" "${INSTALL}.identity.json.rollback"; else rm -f "${INSTALL}.identity.json.rollback"; fi
    fi
    # Publish identity before the executable. Readers require its hash to
    # match the candidate, so neither half of the rename pair can lie.
    printf '%s\n' "$PROV_JSON" > "${INSTALL}.identity.json.new.$$"
    mv -f "${INSTALL}.identity.json.new.$$" "${INSTALL}.identity.json"

    # Strip com.apple.provenance so macOS Gatekeeper doesn't show a
    # "Verifying..." progress dialog on every launch. The xattr survives
    # codesign and mv, and on macOS 26+ triggers verification even for
    # properly-signed local builds.
    xattr -d com.apple.provenance "$INSTALL_TMP" 2>/dev/null || true

    if cmp -s "$INSTALL_TMP" "$INSTALL"; then
      echo "== ACTIVATION IDENTICAL BINARY sha=$built_sha action=skip_install — keeping executable inode and mtime; no self-adoption"
      rm -f "$INSTALL_TMP"
      # The live binary may still carry com.apple.provenance from a prior
      # install that predates the stripping above. Strip it here too so the
      # skip path doesn't leave a stale provenance that Gatekeeper re-verifies
      # on every launch (root cause of the recurring TCC dialog, AMUX-3527).
      xattr -d com.apple.provenance "$INSTALL" 2>/dev/null || true
      install_action=unchanged
    else
      mv -f "$INSTALL_TMP" "$INSTALL"
      install_action=replaced
    fi
    INSTALL_TMP=""
    echo "$head" > "$STAMP"
    date +%s > "${STAMP}.adopted_at"
    rm -f "${STAMP}.failed"
    printf '%s\n' "$PROV_JSON" > "$PROV_FILE" 2>/dev/null || true
    echo "== ACTIVATION INSTALLED identity=$PROV_JSON"
    # AEAB-50: only NOW is this true. Written after the atomic install so the
    # file means "what is installed" rather than "what was attempted". On the
    # failure branch below it is left alone, so it keeps naming the last good
    # build — which is exactly what that branch says is still running.
    # Where the seconds of this deploy went, for the next person asking why it was slow.
    echo "== deploy stages sha=$built_sha prepare_s=$DEPLOY_PREPARE_S build_s=$DEPLOY_ELAPSED install_s=$(( $(date +%s) - DEPLOY_T0 - DEPLOY_ELAPSED )) copy_s=$(( _t_sign - _t_copy )) sign_s=$(( _t_receipt - _t_sign )) receipt_s=$(( $(date +%s) - _t_receipt )) kind=${DEPLOY_KIND:-compiled} verdict=deploy_stages"
    echo "== installation action=$install_action; running server will verify identity before adoption"
    if [ "${AMUX_ACTIVATION_ROLLBACK:-1}" = 1 ] && [ "$install_action" = replaced ] && [ -f "${INSTALL}.rollback" ]; then
      limit="${AMUX_ACTIVATION_HEALTH_S:-300}"; waited=0; healthy=0
      case "$limit" in ''|*[!0-9]*) limit=300 ;; esac
      if wait_live_identity "$built_sha" "$limit"; then healthy=1; fi
      if [ "$healthy" = 1 ]; then
        echo "== ACTIVATION HEALTHY sha=$built_sha after ${waited}s push_to_live_s=$(( $(date +%s) - $(git -C "$WORK" log -1 --format=%ct "$built_sha" 2>/dev/null || date +%s) )) from_push_s=$(from_push_s "$built_sha") verdict=activation_healthy"
        record_deploy_latency "$built_sha" "$(from_push_s "$built_sha")" "${DEPLOY_KIND:-compiled}"
        rm -f "${INSTALL}.rollback" "${INSTALL}.identity.json.rollback" "${STAMP}.rolled_back"
      else
        # Identity before the executable, the same order as the install.
        if [ -f "${INSTALL}.identity.json.rollback" ]; then mv -f "${INSTALL}.identity.json.rollback" "${INSTALL}.identity.json"; else rm -f "${INSTALL}.identity.json"; fi
        mv -f "${INSTALL}.rollback" "$INSTALL"
        if [ -n "$last" ]; then echo "$last" > "$STAMP"; else rm -f "$STAMP"; fi
        rb_next="this commit is held until a newer one"
        if [ "$last" = "$head" ]; then
          rb_next="this commit is retried after the ${retry_s}s build backoff, not held"
          # Same build inputs as the binary just restored: the code is not what
          # failed, so do not hold it until crates/ changes (see
          # activation_rollback_hold_same_inputs). Retry on the bounded build
          # backoff instead, so a server that never adopts is not rebuilt
          # every tick.
          printf '%s %s\n' "$head" "$(date +%s)" > "${STAMP}.failed"
          echo "== WARN activation_unadopted_same_inputs sha=$built_sha trigger=$head: not held; retried after the ${retry_s}s backoff, since the restored binary is the same code verdict=activation_unadopted_same_inputs"
        else
          printf '%s %s\n' "$head" "$(date +%s)" > "${STAMP}.rolled_back"
        fi
        echo "== !! ACTIVATION ROLLED BACK sha=$built_sha: the server did not report it healthy within ${waited}s" \
             "(live: ${live:-unmeasured}); the previous binary is back and $rb_next verdict=activation_rolled_back"
      fi
    fi
  else
    printf '%s %s\n' "$head" "$(date +%s)" > "${STAMP}.failed"
    echo "== BUILD FAILED for $head — running server keeps the last good build"
    echo "-- diagnostics (every error, with context) ---------------------------"
    grep -nE '^error(\[E[0-9]+\])?:|^error: ' -A 8 "$BUILD_OUT" | head -200 || true
    echo "-- last 20 lines of cargo output -------------------------------------"
    tail -20 "$BUILD_OUT"
    echo "-- end diagnostics ($(wc -l < "$BUILD_OUT" | tr -d ' ') lines total) ---"
    # Successful stamp is NOT updated: retry after the bounded cooldown, or
    # immediately for changed build inputs. A failed build never
    # takes the fleet down (the AC-309 class: a bad save must not crash-loop
    # the server).
  fi
} >> "$LOG" 2>&1

# HOUSEKEEPING COMES AFTER THE DEPLOY, NEVER INSIDE IT (2026-12-26). 96c9494f0 was verified and
# ready, and then 351 s of its 1,082 went by before it was live: the prune of old incremental
# trees walked every file of 5.6 GB on a busy disk, in front of the signing. It now runs in a
# process of its own, at background priority, with the build lock already given back.
if [ "$BUILD_OK" = 1 ]; then
  rm -rf "$LOCK"; LOCK_HELD=""
  _keep="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/deploy-housekeeping.sh"
  if [ -f "$_keep" ]; then
    _keep_copy=$(mktemp "${TMPDIR:-/tmp}/amux-housekeeping.XXXXXX") && cp "$_keep" "$_keep_copy" \
      && AMUX_HOUSEKEEPING_SELF="$_keep_copy" perl -MPOSIX -e 'POSIX::setsid(); exec @ARGV or exit 127' \
        bash "$_keep_copy" "$REPO" "$DEPLOY_TARGET" "$DEPLOY_T0" "$built_sha" "$LOG" "$LOCK" </dev/null >/dev/null 2>&1 &
    disown 2>/dev/null || true
  fi
fi
