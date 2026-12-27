#!/usr/bin/env bash
# The launchd builder must not execute whichever revision happens to be checked
# out in the shared developer tree. A second checkout can be locally ahead (or
# simply stale) while still pointing its timer at this path; that was the ATE-93
# takeover loop. This launcher is the single normal activation authority: it
# runs the committed builder only from a clean detached worktree at origin/main.
set -euo pipefail

REPO="${AMUX_AUTHORITY_REPO:-}"
REF="${AMUX_RS_ACTIVATION_REF:-origin/main}"
WORK="${AMUX_AUTHORITY_WORKTREE:-$HOME/.amux/activation-source}"
MARKER="${AMUX_AUTHORITY_MARKER:-${WORK}.authority}"
LOG="${AMUX_AUTHORITY_LOG:-$HOME/.amux/logs/rust-auto-build.log}"
mkdir -p "$(dirname "$LOG")"

say() { echo "== !! ACTIVATION AUTHORITY $*" >> "$LOG"; }
refuse() { say "REFUSED — $*"; exit 0; }
# A pass that ends early with no verdict used to leave nothing in the log: on
# 2026-12-04 every pass died at a failed `cat` in early_prebuild under set -e
# for minutes, and the only trace was the gate's GitHub read. Every exit before
# the builder runs either refused (logged) or is an error, so say which line.
handed_off=0
# WATCH THE REF BETWEEN PASSES (2026-12-25). launchd starts a job at most every
# 10 s whatever StartInterval says, so a push waited 8 s at p50 and 13 s at p90
# for the next pass, and a build that finished waited again. A pass that leaves
# nothing to do stays for up to this many seconds, reads the ref once a second
# and starts the next pass the moment it moves. On only under launchd's own job;
# children get 0, since the local gate runs this script's tests.
LINGER_S="${AMUX_AUTHORITY_LINGER_S:-}"
if [ -z "$LINGER_S" ]; then
  case "${XPC_SERVICE_NAME:-}" in com.amux.server-rs-builder*) LINGER_S=45 ;; *) LINGER_S=0 ;; esac
fi
case "$LINGER_S" in *[!0-9]*) LINGER_S=0 ;; esac
export AMUX_AUTHORITY_LINGER_S=0
trap '_rc=$?; [ "$_rc" = 0 ] || [ "$handed_off" = 1 ] || say "EXITED $_rc before reaching the builder (last command near line ${BASH_LINENO[0]:-$LINENO}) verdict=authority_launcher_died"' EXIT
# The gate's last verdict, as JSON, for readers outside this log (`amux
# requests` says why a landed fix is not live). Written by rename so a reader
# never sees half a file; a failed write costs the reader its explanation only.
GATE_STATE="${AMUX_ACTIVATION_GATE_STATE:-$HOME/.amux/activation-gate.json}"
# target_since is when the gate first named this target. It is carried over
# while the target is unchanged, so the server can judge the builder by how
# long a GREEN commit has waited for it, not by how long CI took (AF-1055).
# The last red tip of main, for deploy_urgent.py: what turns it green is not held to batch.
export AMUX_DEPLOY_RED_FILE="$GATE_STATE.red"
gate_state() { # verdict tip tip_state target held
  [ "$3" != red ] || [ -z "${AMUX_DEPLOY_RED_FILE:-}" ] || printf '%s\n' "$2" > "$AMUX_DEPLOY_RED_FILE" 2>/dev/null || true
  local t now since prev
  t=$(mktemp "$GATE_STATE.XXXXXX" 2>/dev/null) || return 0
  now=$(date +%s); since=$now
  prev=$(cat "$GATE_STATE" 2>/dev/null || true)
  if [ -n "$4" ] && [ "$(printf '%s' "$prev" | sed -n 's/.*"target":"\([^"]*\)".*/\1/p')" = "$4" ]; then
    since=$(printf '%s' "$prev" | sed -n 's/.*"target_since":\([0-9][0-9]*\).*/\1/p')
    [ -n "$since" ] || since=$now
  fi
  printf '{"at":%s,"verdict":"%s","tip":"%s","tip_state":"%s","target":"%s","target_since":%s,"held":%s}\n' \
    "$now" "$1" "$2" "$3" "$4" "$since" "${5:-0}" > "$t" && mv -f "$t" "$GATE_STATE" || rm -f "$t"
}

# The deploy settings live in ~/.amux/server.env like every other amux
# setting, but launchd hands this job only its plist's environment, so a gate
# set there was read by nothing (2026-10-29: AMUX_CI_REQUIRED_WORKFLOWS=rust sat
# in server.env while the gate ran its default). Read the deploy keys from it,
# never overriding one the environment already sets, and name what was read.
ENV_FILE="${AMUX_SERVER_ENV:-$HOME/.amux/server.env}"
if [ -r "$ENV_FILE" ]; then
  read_keys=""
  while IFS='=' read -r k v; do
    case "$k" in
      AMUX_CI_REQUIRED_WORKFLOWS|AMUX_DEPLOY_CI_GATE|AMUX_DEPLOY_PREBUILD|AMUX_DEPLOY_FROM_PREBUILD|AMUX_DEPLOY_READY|AMUX_ACTIVATION_ROLLBACK|AMUX_ACTIVATION_HEALTH_S|AMUX_DEPLOY_TARGET_DIR|AMUX_DEPLOY_NICE|AMUX_RS_BUILD_COOLDOWN|AMUX_DEPLOY_CRITICAL_COOLDOWN_S|AMUX_HOST_LOAD_CRITICAL|AMUX_DEPLOY_PREBUILT_DIR|AMUX_AUTHORITY_FETCH|AMUX_AUTHORITY_FETCH_INTERVAL_S|AMUX_AUTHORITY_FETCH_TIMEOUT_S) ;;
      *) continue ;;
    esac
    [ -z "${!k+x}" ] || continue
    v="${v%\"}"; v="${v#\"}"; v="${v%\'}"; v="${v#\'}"
    export "$k=$v"
    read_keys="$read_keys $k"
  done < <(grep -E '^[A-Z_]+=' "$ENV_FILE" 2>/dev/null || true)
  [ -z "$read_keys" ] || [ "$(cat "${GATE_STATE}.env-keys" 2>/dev/null)" = "$read_keys" ] \
    || { say "deploy settings read from $ENV_FILE:$read_keys verdict=authority_env_read"; echo "$read_keys" > "${GATE_STATE}.env-keys" 2>/dev/null || true; }
fi

[ -n "$REPO" ] || refuse "AMUX_AUTHORITY_REPO is unset; no checkout may choose the live image"
# `timeout` is GNU coreutils: macOS has none on launchd's PATH, and the first
# local gate on the Mac failed with "timeout: command not found" (2026-11-12).
# Perl's alarm is on every macOS and Linux this runs on.
bounded() { # <seconds> <cmd...>
  local s="$1"; shift
  if command -v timeout >/dev/null 2>&1; then timeout "$s" "$@"
  elif command -v gtimeout >/dev/null 2>&1; then gtimeout "$s" "$@"
  else perl -e 'alarm shift; exec @ARGV or exit 127' "$s" "$@"; fi
}

# THE UPDATER FETCHES ITS OWN REF (2026-12-23). Until now nothing here fetched:
# the ref moved only when someone on this machine landed amux work or ran
# `git fetch`. A self-hosted install where nobody does either never updated,
# and the gate below kept reporting "current" against a ref that had stopped.
# This fetches ONLY the activation ref's remote-tracking ref, at most once per
# AMUX_AUTHORITY_FETCH_INTERVAL_S (default 300; the timer runs every 5 s), under
# AMUX_AUTHORITY_FETCH_TIMEOUT_S (default 60). A fetch moves no HEAD, index or
# worktree file, so a shared checkout's uncommitted work is never touched. It is
# fast-forward only (no `+` in the refspec): a rewritten remote main is refused
# and logged instead of adopted. Everything after it is unchanged: the CI gate
# still elects the commit and the no-rollback check still holds. A failed fetch
# is logged and the pass carries on with the ref it already has, so the live
# image stays. AMUX_AUTHORITY_FETCH=0 turns it off. A ref that is not
# <remote>/<branch> (a sha, refs/amux/trial) is never fetched.
FETCH_STAMP="${AMUX_AUTHORITY_FETCH_STAMP:-$HOME/.amux/activation-fetch.stamp}"
fetch_activation_ref() {
  local remote branch interval last now before after url https out rc=0
  [ "${AMUX_AUTHORITY_FETCH:-1}" = 1 ] || return 0
  case "$REF" in
    refs/remotes/*/*) remote="${REF#refs/remotes/}" ;;
    */*) remote="$REF" ;;
    *) return 0 ;;
  esac
  branch="${remote#*/}"; remote="${remote%%/*}"
  case "$remote" in refs|"") return 0 ;; esac
  [ -n "$branch" ] && git -C "$REPO" remote 2>/dev/null | grep -qxF "$remote" || return 0
  interval="${AMUX_AUTHORITY_FETCH_INTERVAL_S:-300}"
  now=$(date +%s)
  last=$(cat "$FETCH_STAMP" 2>/dev/null || echo 0)
  case "$last" in ''|*[!0-9]*) last=0 ;; esac
  [ $((now - last)) -ge "$interval" ] || return 0
  mkdir -p "$(dirname "$FETCH_STAMP")" 2>/dev/null || true
  echo "$now" > "$FETCH_STAMP" 2>/dev/null || true
  before=$(git -C "$REPO" rev-parse -q --verify "refs/remotes/$remote/$branch" 2>/dev/null || true)
  local spec="refs/heads/$branch:refs/remotes/$remote/$branch"
  out=$(GIT_TERMINAL_PROMPT=0 bounded "${AMUX_AUTHORITY_FETCH_TIMEOUT_S:-60}" \
        git -C "$REPO" fetch --quiet --no-tags --no-recurse-submodules -- "$remote" "$spec" 2>&1) || rc=$?
  if [ "$rc" != 0 ]; then
    # amux is public: under launchd there is often no SSH agent, so retry an
    # ssh remote over anonymous https, as the Pull button does.
    url=$(git -C "$REPO" remote get-url "$remote" 2>/dev/null || true)
    case "$url" in
      git@*:*) https="${url#git@}"; https="https://${https%%:*}/${https#*:}" ;;
      ssh://git@*) https="https://${url#ssh://git@}" ;;
      *) https="" ;;
    esac
    if [ -n "$https" ]; then
      rc=0
      out=$(GIT_TERMINAL_PROMPT=0 bounded "${AMUX_AUTHORITY_FETCH_TIMEOUT_S:-60}" \
            git -C "$REPO" -c credential.helper= fetch --quiet --no-tags --no-recurse-submodules -- "${https%.git}" "$spec" 2>&1) || rc=$?
    fi
  fi
  if [ "$rc" != 0 ]; then
    say "FETCH of $REF failed (exit $rc: $(printf '%s' "$out" | tr '\n' ' ' | cut -c1-200)); deciding from the ref already here, live image kept verdict=authority_fetch_failed"
    return 0
  fi
  after=$(git -C "$REPO" rev-parse -q --verify "refs/remotes/$remote/$branch" 2>/dev/null || true)
  [ "$before" = "$after" ] || say "FETCHED $REF ${before:0:9} -> ${after:0:9}; the CI gate below decides what goes live verdict=authority_fetch_moved"
}
_pass_t0=$SECONDS   # where this pass's time goes: the builder logs it (deploy_stages_before)
fetch_activation_ref
_pass_fetched=$SECONDS
tip=$(git -C "$REPO" rev-parse --verify -q "${REF}^{commit}" 2>/dev/null) \
  || refuse "cannot resolve $REF in $REPO; refusing an unmeasured activation"

# ONLY CI-GREEN COMMITS GO LIVE (owner, 2026-10-15: "make sure all the amux
# shit goes thru cicd"). Until then this activated $REF's tip about a minute
# after any push, while its CI was still running or already red. Now the target
# is the newest first-parent commit of $REF whose required push workflows
# (AMUX_CI_REQUIRED_WORKFLOWS, default checks) all completed with success.
# The default was rust,checks until 2026-10-29: rust runs the whole e2e suite,
# about 50 minutes, and each push cancelled the queued run, so on a busy main
# nothing went green for hours while fixes sat undeployed. The owner chose the
# fast gate ("ok do that", best practice: a fast required gate, the slow suite
# after deploy); scripts/main-ci-watch.sh (SCHED-713) still cards a red rust
# run, and a deploy that does not come up healthy is rolled back
# (AMUX_ACTIVATION_ROLLBACK in rust-auto-build.sh, on by default since then). A tip that is pending or red leaves the last green image
# running; a commit that never had CI (an inner commit of a multi-commit push)
# is passed over. Verdicts come from GitHub check runs through the App token;
# final ones are cached per sha so a 60s timer costs about one API call while a
# run is in flight. Opt out with AMUX_DEPLOY_CI_GATE=0.
CI_CACHE="${AMUX_CI_VERDICT_CACHE:-$HOME/.amux/ci-verdicts-v2}"  # v2: workflow-run verdicts; v1 judged check runs
# One cache per set of required workflows: a verdict is about that set, and
# with one shared cache a commit judged green under `checks` stayed green after
# the gate went back to `rust,checks` (found 2026-10-29, changing the gate).
CI_CACHE="$CI_CACHE/$(printf %s "${AMUX_CI_REQUIRED_WORKFLOWS:-checks}" | tr -c 'A-Za-z0-9' '_')"
# How far back the walk looks for a green commit. It was 40, and on 2026-10-24
# main had 56 commits after its newest green one: the gate refused every tick
# (ci_gate_no_green), the builder never ran, and a hand-installed build of a
# 2026-10-07 fork stayed live for hours. Verdicts are cached per sha, so a deep
# walk costs API calls once. A green found deeper than CI_DEEP_WARN is still
# activated and logged as ci_gate_green_deep: main has been red that long.
PUSHED_AT="${AMUX_CI_PUSHED_AT_DIR:-$HOME/.amux/ci-pushed-at}"; mkdir -p "$PUSHED_AT" 2>/dev/null || true
CI_DEPTH="${AMUX_CI_GATE_DEPTH:-300}"
CI_DEEP_WARN="${AMUX_CI_GATE_DEEP_WARN:-40}"
# The push workflow runs for one sha, as GitHub's JSON. AMUX_CI_FETCH_CMD
# stands in for the network in tests; everything after it (the judging below
# and the verdict cache) is the shipped path.
ci_runs_json() {
  local sha="$1" token
  if [ -n "${AMUX_CI_FETCH_CMD:-}" ]; then "$AMUX_CI_FETCH_CMD" "$sha"; return; fi
  token=$(GH_TOKEN= "$HOME/.amux/github-app/get-token.sh" --min-remaining 300 2>/dev/null \
    | sed -n 's/^export GH_TOKEN=//p' | tr -d "'\"") || true
  local url="https://api.github.com/repos/${AMUX_CI_REPO:-mixpeek/amux}/actions/runs?head_sha=$sha&event=push&per_page=100"
  if [ -z "$token" ]; then
    # No App token (an amux Cloud box has none): a public repo's runs read without
    # one, 60 requests an hour per address. Without this the sandbox logged
    # ci_gate_unmeasured on every pass and ran a build hours behind a green main
    # (2026-10-26). AMUX_CI_ANON=0 keeps the old refusal.
    [ "${AMUX_CI_ANON:-1}" = 1 ] || return 1
    echo "ci gate: no App token, reading $sha's runs unauthenticated verdict=ci_gate_anonymous_read" >> "$LOG"
    curl -sf --max-time 15 -H "Accept: application/vnd.github+json" "$url"
    return
  fi
  curl -sf --max-time 15 -H "Authorization: Bearer $token" -H "Accept: application/vnd.github+json" "$url"
}
# Judge by WORKFLOW RUNS, not check runs (2026-10-15): 6325024c7 went live
# with its rust run cancelled by the next push before any job started, so it
# had no failing check run and "every check run passed" was true of the
# checks workflow alone. Each required workflow must have completed with
# success; a cancelled or skipped one leaves the commit without a verdict
# (none), so the walk passes it over to an older, fully tested commit.
# Kept at top level: the Python below is indentation-sensitive, and indenting
# it inside a block made every verdict "unmeasured" (2026-10-16, 162e78e03).
ci_judge_runs() {
  AMUX_CI_REQUIRED="${AMUX_CI_REQUIRED_WORKFLOWS:-checks}" python3 -c '
import json,os,sys
runs=json.load(sys.stdin)["workflow_runs"]
need=[w.strip() for w in os.environ["AMUX_CI_REQUIRED"].split(",") if w.strip()]
if not runs: print("none"); raise SystemExit
states=[]
for w in need:
    mine=sorted([r for r in runs if r["name"]==w], key=lambda r: r["created_at"])
    if not mine: states.append("none"); continue
    r=mine[-1]
    if r["status"]!="completed": states.append("pending")
    elif r["conclusion"]=="success": states.append("green")
    elif r["conclusion"] in ("cancelled","skipped","stale"): states.append("none")
    else: states.append("red")
for v in ("red","pending","none"):
    if v in states: print(v); raise SystemExit
# Green only on a re-run means a flaky test let it through: say so where a
# sweep looks (the builder log), once per commit, since green is cached.
again=[w+" attempt "+str(r.get("run_attempt",1)) for w in need for r in [sorted([x for x in runs if x["name"]==w], key=lambda x: x["created_at"])[-1]] if r.get("run_attempt",1)>1]
if again: print("WARN CI-GATE "+runs[0].get("head_sha","?")[:9]+" green only after a re-run ("+", ".join(again)+") verdict=ci_green_after_rerun", file=sys.stderr)
print("green")'
}
# When <sha> was PUSHED: the created_at of its first workflow run, from GitHub's
# JSON. The commit time is before the land gate ran, so push_to_live counted from it
# read p50 342 s for deploys that took 35 s from the push.
record_pushed_at() { # <sha> <runs json>
  local sha="$1"
  [ ! -s "$PUSHED_AT/$sha" ] || return 0
  printf '%s' "$2" | python3 -c '
import json,sys,datetime as dt
r=json.load(sys.stdin).get("workflow_runs") or []
if r: print(int(min(dt.datetime.fromisoformat(x["created_at"].replace("Z","+00:00")).timestamp() for x in r)))' \
    > "$PUSHED_AT/.$sha" 2>/dev/null && [ -s "$PUSHED_AT/.$sha" ] && mv -f "$PUSHED_AT/.$sha" "$PUSHED_AT/$sha" \
    || rm -f "$PUSHED_AT/.$sha"
}
# The first read of a new tip is often seconds after the push, before GitHub has
# created a run, and once the local gate has passed nothing read GitHub for that
# commit again: 18 of the 50 deploys to 2026-12-25 had no push time and reported
# from_push_s=unmeasured. Ask again after the gate, at most 5 times per commit.
ensure_pushed_at() { # <sha>
  local sha="$1" n runs
  [ -z "${AMUX_CI_VERDICT_CMD:-}" ] && [ ! -s "$PUSHED_AT/$sha" ] || return 0
  [ ! -e "$CI_CACHE/$sha.localonly" ] || return 0
  [ $(( $(date +%s) - $(git -C "$REPO" log -1 --format=%ct "$sha") )) -lt 86400 ] || return 0
  n=$(cat "$PUSHED_AT/.$sha.tries" 2>/dev/null | wc -c | tr -d ' ' || true)
  [ "${n:-0}" -lt 5 ] || return 0
  printf x >> "$PUSHED_AT/.$sha.tries" 2>/dev/null || return 0
  runs=$(ci_runs_json "$sha") || return 0
  record_pushed_at "$sha" "$runs"
  [ ! -s "$PUSHED_AT/$sha" ] || rm -f "$PUSHED_AT/.$sha.tries"
}
ci_verdict() {   # green | red | pending | none | unmeasured
  local sha="$1" cached
  # A COMMIT ON NO REMOTE BRANCH HAS NO GITHUB RUNS (2026-12-04). A local ref
  # such as refs/amux/trial (main plus unpushed fork branches, merged here) is
  # never pushed, so asking GitHub about it only spends the anonymous quota:
  # one read per pass took it from 60 to 0 within minutes, and every pass then
  # refused as unmeasured before the local gate could run. Answer from what we
  # know: green once the local gate passed it, else none, which runs the gate.
  if ! git -C "$REPO" for-each-ref --contains "$sha" --count=1 --format=x refs/remotes 2>/dev/null | grep -q x; then
    if [ ! -e "$CI_CACHE/$sha.localonly" ]; then
      mkdir -p "$CI_CACHE" && : > "$CI_CACHE/$sha.localonly"
      say "CI-GATE $sha is on no remote branch, so GitHub has no runs for it; the local gate decides verdict=ci_gate_local_only"
    fi
    grep -x green "$CI_CACHE/$sha" 2>/dev/null || echo none
    return
  fi
  if [ -n "${AMUX_CI_VERDICT_CMD:-}" ]; then "$AMUX_CI_VERDICT_CMD" "$sha"; return; fi
  cached=$(cat "$CI_CACHE/$sha" 2>/dev/null || true)
  case "$cached" in
    green) echo "$cached"; return ;;
    red|none)
      # A re-run can turn red green (2026-10-16: 3067a22da's rust run passed on
      # attempt 2 at 11:36, the cache had said red since 11:13, and the gate
      # held a server fix back for an hour while the fleet ran out of quota).
      # A cancelled run can be re-run too: on 2026-10-24 f83afc792's checks run
      # was cancelled, its re-run was never read because "none" was cached as
      # final, and the Mac stayed 79 commits behind main.
      # Ask again every AMUX_CI_RED_RECHECK_S until the commit is a day old.
      local cache_age commit_age
      cache_age=$(python3 -c 'import os,sys,time; print(int(time.time()-os.path.getmtime(sys.argv[1])))' "$CI_CACHE/$sha" 2>/dev/null || echo 0)
      commit_age=$(( $(date +%s) - $(git -C "$REPO" log -1 --format=%ct "$sha") ))
      if [ "$cache_age" -lt "${AMUX_CI_RED_RECHECK_S:-600}" ] || [ "$commit_age" -gt 86400 ]; then
        echo "$cached"; return
      fi ;;
  esac
  local v runs
  if runs=$(ci_runs_json "$sha"); then
    v=$(printf '%s' "$runs" | ci_judge_runs 2>>"$LOG") || v=unmeasured
    record_pushed_at "$sha" "$runs"
  else
    v=unmeasured
  fi
  # "none" is only final once the commit is old enough that CI would have started.
  if [ "$v" = green ] || [ "$v" = red ] || { [ "$v" = none ] && \
     [ $(( $(date +%s) - $(git -C "$REPO" log -1 --format=%ct "$sha") )) -gt 3600 ]; }; then
    mkdir -p "$CI_CACHE" && echo "$v" > "$CI_CACHE/$sha"
  fi
  echo "$v"
}

# THE GATE WITHOUT THE QUEUE (owner, 2026-11-12: "iterate until full amux cicd is
# less than 2 mins"). gate.yml takes about 20 s to run but waits for one of the
# repo's 20 concurrent runners behind the ~75 jobs every push starts: 137 s at
# p90, 1269 s at worst. When the gate is the only required workflow and GitHub
# has not answered for the tip yet, run gate.yml's two steps here, on the
# commit, in a scratch worktree. A pass is the gate's verdict; a failure or an
# error says nothing, and the walk waits for GitHub as before. Once per sha.
# AMUX_DEPLOY_LOCAL_GATE=0 turns it off.
# Start rust-prebuild.sh on <sha> in the background when it changes something the
# compile reads, so the deploy compile overlaps the local gate. Off switch, once per
# sha, a failed one rests 10 minutes.
#
# IN ITS OWN SESSION (2026-12-25). launchd kills what is left of a job's process
# group when the job exits, and nohup does not leave the group: of 581 prebuilds
# started, 1 finished. Every other one compiled for the length of the gate, was
# killed when the pass ended, and the builder started the same compile again.
start_prebuild() { # <sha> <what for> <verdict>
  local sha="$1" done pre
  [ "${AMUX_DEPLOY_PREBUILD:-1}" = 1 ] && [ -f "$WORK/scripts/rust-prebuild.sh" ] || return 0
  # Absent until the first prebuild finishes; under set -e a bare failed
  # `cat` killed every pass with a pending tip on a host that never prebuilt.
  done=$(cat "$HOME/.amux/prebuild-done" 2>/dev/null || true)
  [ "$done" != "$sha" ] || return 0
  { [ "$(cat "$HOME/.amux/prebuild-done.failed" 2>/dev/null)" = "$sha" ] \
      && [ -n "$(find "$HOME/.amux/prebuild-done.failed" -mmin -10 2>/dev/null)" ]; } && return 0
  [ -n "$done" ] && ! compile_inputs_differ "$done" "$sha" && return 0
  # A docs, script or dashboard commit goes live on the binary already
  # installed (rust-auto-build.sh restamp_without_compile). Compiling it holds
  # the builder's lock against that and gives nothing back.
  local installed
  installed=$(sed -n 's/.*"compiled_at": *"\([0-9a-f]\{40\}\)".*/\1/p' "${AMUX_RS_INSTALL:-$HOME/.local/bin/amux-server-rs}.identity.json" 2>/dev/null || true)
  if [ -n "$installed" ] && ! compile_inputs_differ "$installed" "$sha"; then return 0; fi
  # Its command line is the copy's path below, then the repo and the sha.
  pgrep -f "amux-prebuild-sh.*$sha" >/dev/null 2>&1 && return 0
  # From a copy of the target's script: this worktree moves on the next pass,
  # and bash reads a running script by offset. The copy removes itself.
  pre=$(mktemp "${TMPDIR:-/tmp}/amux-prebuild-sh.XXXXXX") || return 0
  cp "$WORK/scripts/rust-prebuild.sh" "$pre"
  AMUX_PREBUILD_SELF="$pre" perl -MPOSIX -e 'POSIX::setsid(); exec @ARGV or exit 127' \
    bash "$pre" "$REPO" "$sha" </dev/null >/dev/null 2>&1 &
  disown 2>/dev/null || true
  say "PREBUILD tip $sha $2 (pid $!) verdict=$3"
}
# Whether two commits differ in anything the compile reads apart from the
# dashboard, which is served from a snapshot. The includes outside crates/ are
# the list the builder last read (rust-auto-build.sh compile_includes); without
# it only crates/ and the manifests count. An unreadable commit counts as differing.
compile_inputs_differ() { # <a> <b>
  local paths=() p
  while IFS= read -r p; do [ -n "$p" ] && paths+=("$p"); done \
    < <(sed 1d "${AMUX_RS_BUILD_STAMP:-$HOME/.amux/rust-build-stamp}.includes" 2>/dev/null || true)
  ! git -C "$REPO" diff --quiet "$1" "$2" -- crates Cargo.toml Cargo.lock rust-toolchain rust-toolchain.toml .cargo \
    ${paths[@]+"${paths[@]}"} ':(exclude)crates/amux-dashboard/static' 2>/dev/null
}

local_gate() { # <sha>: prints green when gate.yml's steps pass here
  local sha="$1" mark d rc t0 parent
  [ "${AMUX_DEPLOY_LOCAL_GATE:-1}" = 1 ] || return 0
  [ "${AMUX_CI_REQUIRED_WORKFLOWS:-checks}" = gate ] || return 0
  mark="$CI_CACHE/$sha.local"
  if [ -f "$mark" ]; then cat "$mark"; return 0; fi
  parent=$(git -C "$REPO" rev-parse -q --verify "$sha^1" 2>/dev/null) || return 0
  # ONE KEPT WORKTREE, moved to each commit (2026-12-25). A new one per gate cost
  # 19.9 s to create and 14.5 s to delete at load 113, for a gate whose own checks
  # took seconds. Reset and cleaned first, so nothing of the last commit remains.
  # AMUX_LOCAL_GATE_KEEP=0 goes back to a new worktree for each commit.
  d="${AMUX_LOCAL_GATE_WORKTREE:-${WORK}.gate}"
  t0=$(date +%s)
  if ! { [ "${AMUX_LOCAL_GATE_KEEP:-1}" = 1 ] && [ -e "$d/.git" ] && git -C "$d" reset -q --hard && git -C "$d" clean -qffdx \
         && git -C "$d" checkout -q --detach "$sha"; } 2>/dev/null; then
    rm -rf -- "${d:?}"; git -C "$REPO" worktree prune 2>/dev/null || true
    git -C "$REPO" worktree add --detach -q "$d" "$sha" 2>/dev/null || true
  fi
  if [ "$(git -C "$d" rev-parse HEAD 2>/dev/null)" = "$sha" ] \
     && [ -x "$d/scripts/ci-fast-gate.sh" ] && [ -x "$d/scripts/ci-secret-scan.sh" ]; then
    # launchd gives this job /usr/bin:/bin:/usr/sbin:/sbin; the gate's script
    # tests expect the tools a CI runner has (node, Homebrew's coreutils).
    # A test over AMUX_FAST_GATE_S is named and does not fail the gate (checks.yml runs
    # it in full); here the budget is shorter, since this gate only decides the deploy.
    if (cd "$d" && PATH="${AMUX_LOCAL_GATE_PATH-/opt/homebrew/bin:/usr/local/bin:$HOME/.local/bin}:$PATH" \
          AMUX_FAST_GATE_S="${AMUX_LOCAL_GATE_BUDGET_S:-30}" \
          bounded "${AMUX_LOCAL_GATE_TIMEOUT_S:-150}" bash -c \
          'scripts/ci-secret-scan.sh && scripts/ci-fast-gate.sh "$1" "$2"' _ "$parent" "$sha") > "$d.log" 2>&1; then
      rc=green
    else
      rc=failed
    fi
    mkdir -p "$CI_CACHE" && echo "$rc" > "$mark"
    # A local pass IS the gate's verdict for this sha: cache it where GitHub's answer
    # goes, so later passes stop asking GitHub about it. The sandbox reads GitHub
    # without a token (60 requests an hour); asking about a passed tip on every pass
    # would spend that and read "unmeasured", which refuses every deploy.
    [ "$rc" = green ] && echo green > "$CI_CACHE/$sha"
    say "LOCAL GATE $sha $rc in $(( $(date +%s) - t0 ))s ($(tail -1 "$d.log" | cut -c1-160)) verdict=local_gate_$rc"
  else
    say "LOCAL GATE $sha could not check out the commit; waiting for GitHub verdict=local_gate_unmeasured"
  fi
  [ "${rc:-}" = green ] && echo green
  return 0
}

# A gate that cannot measure cannot vouch for its own replacement either: the
# installed launcher is refreshed only after an activation, so a launcher whose
# CI judge broke could never be replaced by its fix (2026-10-16: 162e78e03
# indented the judge's Python, every pass logged ci_gate_unmeasured for about
# 2.5h, and the fix in 29fa4caf9 was installed by hand). When unmeasured, adopt
# $REF's launcher if it differs from this file, parses, and passes the launcher
# test from that same commit, run here with self-heal off so it cannot recurse.
# One attempt per tip, so an unhealable state does not rerun the test every pass.
self_heal_launcher() {
  local self="${AMUX_AUTHORITY_SELF:-$0}" tried tmp tdir
  [ "${AMUX_AUTHORITY_SELF_HEAL:-1}" = 1 ] || return 0
  [ -f "$self" ] && [ ! -L "$self" ] && [ -w "$(dirname "$self")" ] || return 0
  tried="${self}.heal-tried"
  [ "$(cat "$tried" 2>/dev/null)" = "$tip" ] && return 0
  tmp=$(mktemp "$(dirname "$self")/.authority-heal.XXXXXX") || return 0
  if ! git -C "$REPO" show "$tip:scripts/rust-auto-build-authority.sh" > "$tmp" 2>/dev/null || ! bash -n "$tmp" 2>/dev/null \
     || cmp -s "$tmp" "$self"; then
    rm -f "$tmp"; return 0
  fi
  echo "$tip" > "$tried" 2>/dev/null || true
  tdir=$(mktemp -d)
  if git -C "$REPO" archive "$tip" scripts | tar -x -C "$tdir" 2>/dev/null \
     && (cd "$tdir" && AMUX_AUTHORITY_SELF_HEAL=0 ${AMUX_AUTHORITY_HEAL_TEST_CMD:-bash scripts/test-build-activation-launcher.sh} >/dev/null 2>&1) \
     && chmod 0755 "$tmp" && mv -f "$tmp" "$self"; then
    say "LAUNCHER SELF-HEALED from $tip: the gate could not measure CI, and that commit's launcher passed its own test; the next pass runs it verdict=authority_launcher_self_healed"
  else
    rm -f "$tmp"
    say "LAUNCHER SELF-HEAL REFUSED for $tip: its launcher did not pass its own test, kept this one verdict=authority_launcher_self_heal_refused"
  fi
  rm -rf "$tdir"
}

# A FINISHED PREBUILD GOES LIVE BEFORE A NEWER COMMIT IS COMPILED (2026-12-26). A build
# takes about 15 minutes and main moves meanwhile, so the pass after a prebuild elected
# the newer tip, compiled that, and threw the finished binary away: 7 of the 11 that
# finished in 48 h, each keeping its change off the server for a median 18 minutes more.
# Prints that commit when it is on main, newer than what is live and its checks passed. The
# builder then finds nothing left to compile and installs it as it installs any other:
# signature, health check, rollback. Its one restart is per finished build: each is tried
# once, whatever comes of it. AMUX_DEPLOY_FROM_PREBUILD=0 turns it off.
#
# WAITING IS NOT TRYING. At 20:08 on 2026-12-26 the hold after a restart refused 8f5aa0a9f with
# 180 s to go. It was already marked as tried, so the next pass compiled a newer commit here for
# 55 minutes at load 100 to 250, and the finished build went live 80 minutes late. The builder
# itself now marks it, when it starts on it. Until then every pass names it again, and so
# starts no compile of anything newer.
finished_prebuild() {
  local mark="$HOME/.amux/prebuild-done" p live hp="" hc="" u="$WORK/scripts/deploy_urgent.py" first=""
  [ "${AMUX_DEPLOY_PREBUILD:-1}" = 1 ] && [ "${AMUX_DEPLOY_FROM_PREBUILD:-1}" = 1 ] || return 0
  p=$(cat "$mark" 2>/dev/null || true)
  [[ "$p" =~ ^[0-9a-f]{40}$ ]] && [ "$p" != "$tip" ] && [ "$(cat "$mark.deployed" 2>/dev/null || true)" != "$p" ] || return 0
  [ ! -d "${AMUX_RS_BUILD_LOCK:-$HOME/.amux/rust-build.lock}" ] || return 0
  # Still what the build folder holds: a later build there has begun to overwrite it.
  # GitHub's file for it, downloaded and verified, is as good (deploy_hosted.py keeps it, and the
  # builder checks it again); after a compile gave way to it, the folder holds the older commit.
  read -r hp hc < "$mark.hosted" 2>/dev/null || true
  [ "$hp" = "$p" ] || hc="$p"
  [ -s "${AMUX_DEPLOY_HOSTED_DIR:-$HOME/.amux/hosted-server}/$hc/amux-server.zst" ] \
    || [ "$(git -C "${AMUX_DEPLOY_SRC:-$HOME/.amux/deploy-build-src}" rev-parse HEAD 2>/dev/null || true)" = "$p" ] || return 0
  git -C "$REPO" merge-base --is-ancestor "$p" "$tip" 2>/dev/null || return 0
  # The tip needs no compile past this build: go to it directly.
  compile_inputs_differ "$p" "$tip" || return 0
  live=$(curl -sk --max-time 4 "${AMUX_RS_HEALTH_URL:-https://localhost:${AMUX_RS_PORT:-8824}/api/health}" 2>/dev/null \
    | python3 -c 'import json,sys; print((json.load(sys.stdin).get("commit_full") or "").replace("-dirty",""))' 2>/dev/null || true)
  [[ "$live" =~ ^[0-9a-f]{40}$ ]] && [ "$live" != "$p" ] && git -C "$REPO" merge-base --is-ancestor "$live" "$p" 2>/dev/null || return 0
  compile_inputs_differ "$live" "$p" || return 0
  [ "$(ci_verdict "$p")" = green ] || return 0
  # (-B: a __pycache__ left in $WORK would make it "dirty", and a dirty $WORK refuses every deploy.)
  # Something urgent landed after it (a revert, a red main made green, a change set to First):
  # that goes out now, and not behind a build it may be undoing.
  if [ -f "$u" ]; then
    first=$(python3 -B "$u" "$REPO" "$live" "$tip" "${AMUX_DEPLOY_RED_FILE:-}" 2>/dev/null || true)
    if [ -n "$first" ] && [ -z "$(python3 -B "$u" "$REPO" "$live" "$p" "${AMUX_DEPLOY_RED_FILE:-}" 2>/dev/null || true)" ]; then
      say "PREBUILT $p steps aside for the newest commit: $first verdict=deploy_from_prebuild_urgent"
      return 0
    fi
  fi
  echo "$p"
}

# A NEWER ONE TAKES ITS PLACE IN THE SAME WAIT. While <sha> waits for its time, GitHub may finish
# a later commit. Installing the older would restart the server and begin the later one's wait
# from nothing. So the newest green commit after <sha> whose hosted file is downloaded and verified
# becomes the finished build. The hold runs from the last restart and the bound from the first
# build that waited, so neither starts again. Asked at most every 2 minutes.
newer_takes_the_wait() { # <sha>
  local p="$1" c t="" got="" asked=0 f="$HOME/.amux/prebuild-done.newer_asked" w="" since=""
  asked=$(cat "$f" 2>/dev/null || echo 0); case "$asked" in ''|*[!0-9]*) asked=0 ;; esac
  [ $(( $(date +%s) - asked )) -ge "${AMUX_DEPLOY_NEWER_ASK_S:-120}" ] || return 0
  date +%s > "$f"
  { [ -f "$WORK/scripts/deploy_hosted.py" ] && bash -n "$WORK/scripts/deploy-hosted-setting.sh" 2>/dev/null \
      && . "$WORK/scripts/deploy-hosted-setting.sh" && deploy_hosted_head_start 0 >/dev/null; } || return 0
  for c in $(git -C "$REPO" rev-list --first-parent -n "${CI_DEPTH:-40}" "$p..$tip" 2>/dev/null); do
    if [ "$(ci_verdict "$c")" = green ]; then t="$c"; break; fi
  done
  [ -n "$t" ] && compile_inputs_differ "$p" "$t" || return 0
  sed 1d "${AMUX_RS_BUILD_STAMP:-$HOME/.amux/rust-build-stamp}.includes" > "$f.includes" 2>/dev/null || : > "$f.includes"
  got=$(bounded "${AMUX_DEPLOY_NEWER_FETCH_S:-300}" python3 -B "$WORK/scripts/deploy_hosted.py" newest --repo "$REPO" --sha "$p" --target "$t" --includes "$f.includes" 2>/dev/null || true)
  [[ "$got" =~ ^$t\ [0-9a-f]{40}$ ]] || return 0
  [ "$(ci_verdict "$t")" = green ] || return 0
  read -r w since < "$HOME/.amux/prebuild-done.waiting" 2>/dev/null || true
  echo "$got" > "$HOME/.amux/prebuild-done.hosted"
  echo "$t ${since:-$(date +%s)}" > "$HOME/.amux/prebuild-done.waiting"
  echo "$t" > "$HOME/.amux/prebuild-done"
  say "PREBUILT $t takes the place of $p, which it contains, in the same wait: its hosted file is here and verified verdict=deploy_from_prebuild_newer"
}

target="$tip"
unset AMUX_DEPLOY_ATTEMPT_FILE   # the pass before this one may have set it, for another commit
from_prebuild=$(finished_prebuild || true)
if [ -n "$from_prebuild" ]; then
  target="$from_prebuild"
  export AMUX_DEPLOY_ATTEMPT_FILE="$HOME/.amux/prebuild-done.deployed"
  gate_state deploy_from_prebuild "$tip" waiting "$target" "$(git -C "$REPO" rev-list --first-parent --count "$target..$tip" 2>/dev/null || echo 0)"
  say "PREBUILT $target is finished, green and newer than the live server; installing it before the newest commit $tip verdict=deploy_from_prebuild_started"
elif [ "${AMUX_DEPLOY_CI_GATE:-1}" != "0" ]; then
  target=""; tip_state=""; passed=0
  for sha in $(git -C "$REPO" rev-list --first-parent -n "$CI_DEPTH" "$tip"); do
    v=$(ci_verdict "$sha")
    if [ "$sha" = "$tip" ] && { [ "$v" = pending ] || [ "$v" = none ]; }; then
      # Compile while the gate runs, not after it: with the gate local and
      # synchronous, the prebuild below (which waits for a pending verdict) started
      # only once the gate had passed, so 73c7a9f32 gated for 101 s and then compiled.
      start_prebuild "$sha" "alongside the local gate" prebuild_launched_early
      _lg=$(local_gate "$sha"); [ "$_lg" != green ] || v=green
      [ "$_lg" != red ] || [ -z "${AMUX_DEPLOY_RED_FILE:-}" ] || printf '%s\n' "$sha" > "$AMUX_DEPLOY_RED_FILE" 2>/dev/null || true
    fi
    [ -n "$tip_state" ] || tip_state="$v"
    if [ "$v" = green ]; then target="$sha"; break; fi
    if [ "$v" = unmeasured ]; then
      gate_state ci_gate_unmeasured "$tip" unmeasured "" "$passed"
      self_heal_launcher
      refuse "CI-GATE unmeasured for $sha (no App token and no anonymous read, GitHub unreachable or rate-limited); keeping the live image verdict=ci_gate_unmeasured"
    fi
    passed=$((passed + 1))
  done
  if [ -n "$target" ] && [ "$passed" -ge "$CI_DEEP_WARN" ]; then
    say "WARN CI-GATE newest green $target is $passed first-parent commits behind $REF tip $tip; main has been red or pending that long verdict=ci_gate_green_deep"
  fi
  [ -n "$target" ] || gate_state ci_gate_no_green "$tip" "$tip_state" "" "$passed"
  [ -n "$target" ] || refuse "CI-GATE no green commit in the last $CI_DEPTH of $REF (tip $tip is $tip_state); keeping the live image verdict=ci_gate_no_green"
  if [ "$target" != "$tip" ]; then
    # NEVER ROLL BACK. If the live image already contains the newest green
    # commit, holding it is the gate's whole effect: activating the older green
    # commit would run an old binary over a newer schema (migrations only go
    # forward) and undo work nobody asked to undo.
    live=$(curl -sk --max-time 4 "${AMUX_RS_HEALTH_URL:-https://localhost:${AMUX_RS_PORT:-8824}/api/health}" 2>/dev/null \
      | python3 -c 'import json,sys; d=json.load(sys.stdin); print((d.get("commit_full") or d.get("commit") or "").replace("-dirty",""))' 2>/dev/null || true)
    if [ -n "$live" ] && live_full=$(git -C "$REPO" rev-parse --verify -q "${live}^{commit}" 2>/dev/null) \
       && [ "$live_full" != "$target" ] && git -C "$REPO" merge-base --is-ancestor "$target" "$live_full"; then
      gate_state ci_gate_no_rollback "$tip" "$tip_state" "$target" "$passed"
      refuse "CI-GATE tip $tip is $tip_state; newest green $target is older than the live image $live_full, holding it rather than rolling back verdict=ci_gate_no_rollback"
    fi
    gate_state ci_gate_held_back "$tip" "$tip_state" "$target" "$passed"
    say "CI-GATE tip $tip is $tip_state; activating newest green $target ($passed newer commit(s) not yet green) verdict=ci_gate_held_back"
  else
    gate_state ci_gate_clear "$tip" green "$tip" 0
  fi
fi

_pass_gated=$SECONDS
if [ -e "$WORK" ]; then
  [ -f "$MARKER" ] || refuse "$WORK exists without this launcher's marker"
  [ "$(cat "$MARKER")" = "$REPO" ] || refuse "$WORK marker names a different source repository"
  git -C "$WORK" rev-parse --is-inside-work-tree >/dev/null 2>&1 \
    || refuse "$WORK is not a Git worktree"
  [ -z "$(git -C "$WORK" status --porcelain --untracked-files=all)" ] \
    || refuse "$WORK is dirty; preserving it instead of activating unknown bytes"
  git -C "$WORK" checkout --detach -q "$target" \
    || refuse "could not advance clean authority worktree to $target"
else
  mkdir -p "$(dirname "$WORK")"
  git -C "$REPO" worktree add --detach "$WORK" "$target" >/dev/null \
    || refuse "could not create authority worktree at $WORK"
  printf '%s\n' "$REPO" > "$MARKER"
fi

# BUILD WHILE CI RUNS (owner, 2026-10-29: "we need to speed up how this
# works"). With the tip still pending, compile it now in the builder's stable
# directory, so when it goes green its activation finds nothing to compile.
# AMUX_DEPLOY_PREBUILD=0 turns it off.
if [ "$target" != "$tip" ] && [ "${tip_state:-}" = pending ]; then
  start_prebuild "$tip" "while its CI runs" prebuild_launched
fi
export AMUX_PASS_STAGES="fetch_s=$(( _pass_fetched - _pass_t0 )) gate_s=$(( _pass_gated - _pass_fetched )) checkout_s=$(( SECONDS - _pass_gated ))"
say "BUILD $target from detached $REF worktree=$WORK (source checkout=$REPO)"
# The builder's own authority check compares against this ref, so hand it the
# ELECTED sha: passing $REF made it refuse every held-back green commit.
rc=0
handed_off=1
ensure_pushed_at "$target" &
pushed_pid=$!
AMUX_REPO="$WORK" AMUX_RS_ACTIVATION_REF="$target" "$WORK/scripts/rust-auto-build.sh" || rc=$?
wait "$pushed_pid" 2>/dev/null || true   # one bounded read; ending here would kill it

next_pass() { # <why>
  say "NEXT PASS now: $1 verdict=authority_next_pass"
  AMUX_AUTHORITY_LINGER_S="$LINGER_S" exec bash "$0"
}
ref_now() { # the ref's sha: its loose file without a fork, else git
  local v=""
  [ -z "$ref_file" ] || read -r v < "$ref_file" 2>/dev/null || true
  [ -n "$v" ] || v=$(git -C "$REPO" rev-parse -q --verify "${REF}^{commit}" 2>/dev/null || true)
  printf '%s' "$v"
}
linger() {
  local lock="${AMUX_RS_BUILD_LOCK:-$HOME/.amux/rust-build.lock}" ref_file="" common held=0 end live now
  [ "$LINGER_S" -gt 0 ] || return 0
  common=$(git -C "$REPO" rev-parse --path-format=absolute --git-common-dir 2>/dev/null || true)
  case "$REF" in
    refs/*) ref_file="$common/$REF" ;;
    */*) ref_file="$common/refs/remotes/$REF" ;;
  esac
  if [ -d "$lock" ]; then
    held=1   # a prebuild is compiling: the next pass installs it when it ends
  else
    # Anything else unfinished (a cooldown, a deferral, a refusal) keeps the
    # timer's own pace.
    live=$(curl -sk --max-time 4 "${AMUX_RS_HEALTH_URL:-https://localhost:${AMUX_RS_PORT:-8824}/api/health}" 2>/dev/null \
      | python3 -c 'import json,sys; d=json.load(sys.stdin); print(d.get("commit_full") or "")' 2>/dev/null || true)
    [ "$live" = "$target" ] || return 0
  fi
  end=$((SECONDS + LINGER_S))
  while [ "$SECONDS" -lt "$end" ]; do
    now=$(ref_now)
    if [ -n "$now" ] && [ "$now" != "$tip" ]; then next_pass "$REF moved to $now"; fi
    if [ "$held" = 1 ] && [ ! -d "$lock" ]; then next_pass "the build that held the lock ended"; fi
    sleep 1
  done
}
if [ -n "$from_prebuild" ]; then
  live=$(curl -sk --max-time 4 "${AMUX_RS_HEALTH_URL:-https://localhost:${AMUX_RS_PORT:-8824}/api/health}" 2>/dev/null \
    | python3 -c 'import json,sys; print(json.load(sys.stdin).get("commit_full") or "")' 2>/dev/null || true)
  tried=$(cat "$HOME/.amux/prebuild-done.deployed" 2>/dev/null || true)
  if [ "$live" != "$target" ] && [ "$tried" != "$target" ]; then
    # The builder would not start on it yet. Bounded, so that a build nothing ever starts on
    # does not keep every newer commit from the server.
    waiting="$HOME/.amux/prebuild-done.waiting"; since=""; w=""
    read -r w since < "$waiting" 2>/dev/null || true
    case "$since" in ''|*[!0-9]*) w="" ;; esac
    [ "$w" = "$target" ] || { since=$(date +%s); echo "$target $since" > "$waiting"; }
    if [ $(( $(date +%s) - since )) -lt "${AMUX_DEPLOY_PREBUILT_HOLD_MAX_S:-5400}" ]; then
      say "PREBUILT $target waits for its time ($(( $(date +%s) - since ))s so far, builder rc=$rc); nothing newer is compiled here meanwhile verdict=deploy_from_prebuild_waits"
      newer_takes_the_wait "$target" || true
      exit "$rc"
    fi
    echo "$target" > "$HOME/.amux/prebuild-done.deployed"
    say "WARN PREBUILT $target was never started on in $(( $(date +%s) - since ))s; the newest commit goes first now verdict=deploy_from_prebuild_wait_expired"
    next_pass "a finished prebuild waited too long"
  fi
  echo "$target" > "$HOME/.amux/prebuild-done.deployed"
  if [ "$live" = "$target" ]; then
    at=$(cat "$PUSHED_AT/$target" 2>/dev/null || true); from="the push"
    case "$at" in ''|*[!0-9]*) at=$(git -C "$REPO" log -1 --format=%ct "$target"); from="its commit time" ;; esac
    say "PREBUILT $target is live push_to_live_s=$(( $(date +%s) - at )) counted from $from verdict=deploy_from_prebuild"
  else
    say "WARN PREBUILT $target did not go live (serving ${live:-unmeasured}, builder rc=$rc); it is not tried again verdict=deploy_from_prebuild_failed"
  fi
  next_pass "the newest commit is next after a finished prebuild"
fi
[ "$rc" != 0 ] || linger

exit "$rc"
