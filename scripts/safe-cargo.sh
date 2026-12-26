#!/usr/bin/env bash
# Run cargo in its OWN systemd scope, isolated from whatever pane invoked it.
#
# Root cause this exists for (AMUX-70, frustrations.md 2026-09-01, confirmed
# live via journalctl + dmesg): every process in an interactive amux pane —
# including the Claude Code session itself — shares ONE systemd scope,
# `tmux-spawn-<uuid>.scope`. When a `cargo check`/`clippy`/`build`/`test` run
# directly in that pane gets OOM-killed, systemd does not just reap the
# offending process — it marks the WHOLE SCOPE `Failed with result
# 'oom-kill'`, and whatever supervises the pane tears it down and starts a
# brand-new one. The entire interactive session restarts mid-conversation,
# not just the build.
#
# `systemd-run --user --scope` gives the cargo invocation a SIBLING scope
# instead (verified: `run-p<pid>-i<id>.scope`, distinct from
# `tmux-spawn-*.scope`) — an OOM kill inside it can no longer cascade into
# the pane hosting the session.
#
# This does NOT replace remote offload (see CLAUDE.md / the offload-builds
# convention) — always prefer building on remote hardware for anything
# beyond a quick syntax check. Use this script only for the cases that
# genuinely need to run locally, so a local run is contained instead of
# risky by default.
#
# Usage: scripts/safe-cargo.sh <cargo subcommand and args...>
#   scripts/safe-cargo.sh check -p amux-server
#   scripts/safe-cargo.sh clippy -p amux-server --all-targets -- -D warnings
# RUN NATIVE (MSG-160038, 2026-12-21). python3 on this Mac is an Intel build, and
# whatever it starts inherits x86_64, so a script started through it ran under
# Rosetta with everything below it. A translated bash fork cost 9 ms of CPU
# against 1.2 ms native, and a build waiting its turn polls for as long as the
# queue lasts. Bash's own $OSTYPE/$HOSTTYPE decide, so a native run starts
# nothing. exec keeps the pid, so the marker stops a loop where no native slice
# exists and is stale for a child that inherits it. AMUX_NATIVE_ARCH=0 opts out.
# Only on Apple silicon: an Intel Mac's arch refuses -arm64 and exits 1.
if [ "${OSTYPE%%[0-9]*}:$HOSTTYPE" = darwin:x86_64 ] && [ "${AMUX_NATIVE_ARCH:-1}" != 0 ] \
   && [ "${_AMUX_NATIVE_PID:-}" != "$$" ] && [ "${BASH_SOURCE[0]}" = "$0" ] && [ -x /usr/bin/arch ] \
   && [ "$(/usr/sbin/sysctl -n hw.optional.arm64 2>/dev/null)" = 1 ]; then
  export _AMUX_NATIVE_PID=$$
  shopt -s execfail
  exec /usr/bin/arch -arm64 -x86_64 "$BASH" "$0" "$@"
  shopt -u execfail
fi

# OWN CPU GROUP (2026-12-24, crates/amux-server/src/tool_host.rs). macOS shares CPU by
# group, and every worker runs under one tmux server, so the whole fleet was one group: a
# process in it got 0.08 of a core while a third of the machine sat idle, and 0.93 outside.
# A worker started since then has its commands in a group of its own already
# (AMUX_TOOL_IN_GROUP); this moves the build there for a worker started before.
# AMUX_WORKER_OWN_GROUP=0 (Scope tab) turns it off. The marker stops a loop when the
# helper cannot start and runs this script directly.
_group_runner="${HOME:-}/.amux/bin/amux-tool-runner"
if [ "${OSTYPE%%[0-9]*}" = darwin ] && [ -z "${AMUX_TOOL_IN_GROUP:-}${AMUX_TOOL_TRIED:-}" ] \
   && [ "${BASH_SOURCE[0]}" = "$0" ] && [ -x "$_group_runner" ]; then
  export AMUX_TOOL_TRIED=1
  shopt -s execfail
  exec "$_group_runner" tool-run --exec "$BASH" "$0" "$@"
  shopt -u execfail
fi

set -euo pipefail

# A concurrency slot bounds invocations, not rustc's internal parallelism or
# libtest's threads. Cargo otherwise defaults to every CPU on the host, per
# invocation. Avoid full DWARF and incremental trees for routine fleet checks.
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"
export RUST_TEST_THREADS="${RUST_TEST_THREADS:-2}"
export CARGO_INCREMENTAL="${CARGO_INCREMENTAL:-0}"
export CARGO_PROFILE_DEV_DEBUG="${CARGO_PROFILE_DEV_DEBUG:-0}"
export CARGO_PROFILE_TEST_DEBUG="${CARGO_PROFILE_TEST_DEBUG:-0}"

# NO SYSTEMD AT ALL means the hazard above cannot happen (AMUX-4022).
#
# The whole reason this wrapper exists is that a cargo OOM inside the pane's
# `tmux-spawn-*.scope` makes systemd fail the WHOLE SCOPE and tear the session
# down. A machine that does not run systemd has no scope to fail, so there is
# nothing to isolate from and running cargo directly is the CORRECT behaviour
# rather than a compromise.
#
# This mattered: the unconditional refusal below took the macOS auto-builder
# down from the moment it shipped. `rust-auto-build.sh` builds through this
# script, so every release build failed with "systemd-run not found" and NO
# COMMIT FROM ANY LANE DEPLOYED — silently, because the builder's failure only
# shows up as /health's `commit` quietly not moving.
#
# `/run/systemd/system` is the canonical "is systemd the init system" test, so a
# Linux box that HAS systemd but is missing systemd-run still gets the refusal:
# that is a real misconfiguration and the original judgement about it stands.
# A `test` run writes a RECEIPT, and a receipt can only be written after the
# run — so this wrapper does not `exec` for `test`. Every other subcommand keeps
# exec: rust-auto-build.sh builds through this script, and an extra shell in the
# builder's process tree is a change nobody asked for.
#
# WHY THIS WRAPPER WRITES ONE AT ALL (AF-478). CLAUDE.md names two sanctioned
# local paths and they were in conflict: run tests with `test-contended.sh`, and
# put any local cargo run through this script. Only the first wrote a receipt,
# so following the safety instruction produced a commit whose pre-commit hook
# reported the bytes as untested and cited a run from twenty hours earlier.
# There was no sequence of sanctioned commands that made the hook right.
#
# `_TC_RECEIPT` is set by test-contended.sh, which writes its own receipt at the
# end of its run. Two identical receipts would be harmless and confusing.

# --- LIB TESTS FIRST (family RCA 20261201-142110) ----------------------------
# A workspace test build (`test --workspace`, and `nextest run --workspace`,
# which runs `cargo test --no-run --workspace`) compiles amux-server's library
# and its library test harness side by side, each near 9 GB: 17.3 GB in one
# process family on the Mac, over the cleanup tick's 15% share, twice in a
# week (20261127-110050, 20261201-142110). No job count separates them. So a
# workspace test build first runs `cargo test --no-run --workspace --lib`,
# which builds the library test harnesses alone; the full build then reuses
# them and compiles the plain library, so at most one heavy compile runs at a
# time (measured 2026-12-01: step 2 compiled lib and bins, and lib --test was
# fresh).
# `test -p amux-server` does the same pair unless it asks for only one of them:
# `--lib --test vault_spend_limits` ran 11.3 GB beside 8.5 GB (family RCA
# 20261223-191820). It is split the same way, with `-p amux-server` for
# `--workspace`. A command with its own profile or features is left whole: the
# first step would build something the second cannot reuse.
# `check` and `clippy` with `--all-targets` (or `--tests`) compile the same pair:
# 10.6 GB beside 7.4 GB from a commit hook's workspace clippy (family RCA
# 20261224-041728). The same command with `--lib` in place of its targets goes
# first; its result is the one the full command then finds fresh.
# On by default when two ~10 GB compiles would pass 15% of this host's RAM
# (under 133 GB); AMUX_CARGO_SPLIT_LIB_TESTS=1 forces it, 0 turns it off.
# The first step runs right before the full command, in the turn that command
# holds: as a call of its own it stood in the build line twice, 2,608 s and then
# 2,142 s on 2026-12-24.
_split="${AMUX_CARGO_SPLIT_LIB_TESTS:-auto}"
_first=(); _first_says=""
if [ "$_split" != 0 ]; then
  _sub=""; _ws=0; _lib=0; _srv=0; _other=0; _own=0; _all=0; _prev=""
  for _a in "$@"; do
    case "$_a" in --all-targets|--tests) _all=1 ;; esac
    case "$_a" in
      --) break ;;
      --workspace|--all) _ws=1 ;;
      --lib|--no-run=lib) _lib=1 ;;
      --test|--test=*|--tests|--bin|--bin=*|--bins|--all-targets|--example|--example=*|--examples|--bench|--bench=*|--benches|--doc) _other=1 ;;
      --release|-r|--profile|--profile=*|--cargo-profile|--cargo-profile=*|--features|--features=*|-F*|--all-features|--no-default-features|--target|--target=*) _own=1 ;;
      -pamux-server|--package=amux-server) _srv=1 ;;
      amux-server) case "$_prev" in -p|--package) _srv=1 ;; esac ;;
    esac
    _prev="$_a"
  done
  # Which of the two compiles the package build needs: the library tests alone
  # (--lib), the plain library alone (--test x), or both (both, or neither named).
  _pair=0
  [ "$_srv" = 1 ] && [ "$_ws" = 0 ] && [ "$_own" = 0 ] && [ "$_lib" = "$_other" ] && _pair=1
  case "${1:-}" in
    test) _sub=test ;;
    nextest) [ "${2:-}" = run ] && _sub=nextest ;;
    check|clippy) [ "$_all" = 1 ] && [ "$_own" = 0 ] && [ "$_ws$_srv" != 00 ] && _sub=check ;;
  esac
  if [ "$_split" = auto ]; then
    _hm="${AMUX_CARGO_HOST_MB:-$(( $( { /usr/sbin/sysctl -n hw.memsize || sysctl -n hw.memsize; } 2>/dev/null || awk '/^MemTotal:/ {printf "%.0f", $2*1024}' /proc/meminfo 2>/dev/null || echo 0) / 1048576 ))}"
    case "$_hm" in ''|*[!0-9]*) _hm=0 ;; esac
    [ "$_hm" -gt 0 ] && [ "$_hm" -lt 136192 ] || _sub=""
  fi
  if [ "$_sub" = check ]; then
    _put=0; _past=0
    for _a in "$@"; do
      if [ "$_past" = 0 ]; then
        case "$_a" in
          --) _past=1 ;;
          --all-targets|--tests|--lib|--bins|--examples|--benches) [ "$_put" = 1 ] || _first[${#_first[@]}]=--lib; _put=1; continue ;;
        esac
      fi
      _first[${#_first[@]}]="$_a"
    done
    _first_says="ran ${1} on the libraries first|cargo_lib_check_first"
  elif [ -n "$_sub" ] && { [ "$_ws$_lib" = 10 ] || [ "$_pair" = 1 ]; }; then
    if [ "$_pair" = 1 ]; then _scope=(-p amux-server); else _scope=(--workspace); fi
    _first=(test --no-run "${_scope[@]}" --lib --quiet)
    _first_says="built the library test harnesses first|cargo_lib_tests_first"
  fi
fi

# --- CONCURRENCY THROTTLE (AMUX-4288, 2026-09-09) ---------------------------
# Confirmed live: enough lanes invoking this wrapper AT ONCE (each a full
# workspace check/clippy/test) pinned every core on this 4-thread box and ran
# it into swap -- load average hit 60-67. That was not just a slow build: it
# starved the LIVE production amux-server's DB read pool (every store.read()
# has to actually get scheduled on a CPU), turning a local build storm into
# `read_pool_exhausted` on the real running service. CLAUDE.md already tells
# every lane to run local cargo through this wrapper instead of bare cargo;
# this is the enforcement point, not a new rule anyone has to remember.
#
# mkdir-based lock, not `flock` -- this box (macOS) does not ship the flock(1)
# binary, and there is no portable way to hold a flock'd fd across the `exec`
# this script used to do unconditionally (bash 3.2 here has no `exec {fd}>`
# dynamic allocation either). So this wrapper no longer execs at all: it runs
# the guarded command as a child and releases the slot in a trap after it
# exits. One extra bash frame in the process tree is a smaller cost than the
# thing it prevents.
#
# STALE-SLOT RECLAIM: an mkdir lock does not release itself if its holder is
# SIGKILLed (an OOM kill is exactly the failure mode the rest of this script
# exists to contain) -- unlike flock, the kernel does not clean it up. Each
# slot records its holder's pid; a blocked acquirer that finds a dead pid
# reclaims the slot instead of queuing behind a lock nobody will ever release.
# --- SIZED TO THE HOST (2026-10-27) -------------------------------------------
# The defaults below were sized for the 64 GB Mac: two builds at once, each
# allowed 12 GB. On a 7.7 GB amux Cloud server that budget is larger than the
# machine. Measured on the sandbox: the builder's deploy build, a worker's
# clippy and a cargo test ran together, the box hit memory pressure level 4
# with load 54 and 18 MB free, the kernel OOM-killed three compilers, and
# amux-server stopped answering so nobody could reach their workers.
#
# So a host under 16 GB runs one build at a time, and every build is capped at
# 70% of the host's RAM (never above 12 GB), with swap up to half the cap. The
# sandbox's deploy build of amux-server peaks at 4.3-5.8 GB (budget log), so
# 5.4 GB of RAM plus 2.7 GB of swap fits it and still leaves 2.3 GB of RAM for
# the server and workers.
#
# On systemd the kernel enforces it on the build's own scope, at 85% of the
# host rather than the 70% budget. At 70% (MemoryMax until 2026-10-28) the
# sandbox's deploy build failed every time for a day: the final link of
# amux-server is ONE rustc process at 5.5 GB anon RSS, the cgroup OOM-killed it
# at 5.4 GB (kernel log, task=rustc), and the box stayed on an old build.
# MemoryHigh was tried instead and is wrong here: it throttles rather than
# kills, so a runaway build crawls until the hour-long timeout. Above the
# line the build is killed, and it is the kernel's first choice under host
# pressure anyway (cargo-budget.py sets its oom_score_adj to 900). AMUX_CARGO_HOST_MB
# stands in for the measured size (tests, and hosts that cannot report one).
_host_mb="${AMUX_CARGO_HOST_MB:-}"
if [ -z "$_host_mb" ]; then
  if [ -r /proc/meminfo ]; then
    _host_mb=$(awk '/^MemTotal:/ {print int($2/1024)}' /proc/meminfo 2>/dev/null || true)
  else
    # Absolute path: the builder's PATH omits /usr/sbin, so a bare `sysctl`
    # read nothing and every deploy build fell back to the fixed 12 GB cap
    # (64 of 64 runs logged cargo_host_sized measured=false, 2026-12-04). The
    # deploy build peaked at 12.0-13.2 GB and was killed each time, so nothing
    # newer than 8991a0fce could activate while main was green.
    _host_mb=$(( $( { /usr/sbin/sysctl -n hw.memsize || sysctl -n hw.memsize; } 2>/dev/null || echo 0) / 1048576 ))
  fi
fi
case "$_host_mb" in ''|*[!0-9]*) _host_mb=0 ;; esac
if [ "$_host_mb" -gt 0 ]; then
  # The ceiling scales with the host: 12 GB is right for the 16 GB sandbox, and
  # on a 96 GB Mac a warm-cache `cargo check --workspace --all-targets` peaked at
  # 12.9 GB and was killed (pre-commit, 2026-11-17), refusing three commits as
  # an unattributable "clippy failure". A sixth of the host, two builds at a
  # time, is a third of RAM at most.
  #
  # A QUARTER, not a sixth (12-05): an amux-server test build now peaks at
  # 17-20 GB by this budget's count, so the sixth (16 GB on this Mac) stopped
  # every amux-server land gate as rust_unmeasured (14 receipts since 11-24,
  # "cargo_budget_stopped" reason=memory), and no amux-server change could be
  # judged. Two builds at a time are now half of RAM at most.
  _ceil=$(( _host_mb / 4 )); [ "$_ceil" -ge 12288 ] || _ceil=12288
  _host_cap=$(( _host_mb * 70 / 100 ))
  [ "$_host_cap" -le "$_ceil" ] || _host_cap=$_ceil
  export AMUX_CARGO_MAX_RSS_MB="${AMUX_CARGO_MAX_RSS_MB:-$_host_cap}"
  if [ "$_host_mb" -lt 16384 ]; then
    export AMUX_CARGO_MAX_CONCURRENT="${AMUX_CARGO_MAX_CONCURRENT:-1}"
  fi
  echo "safe-cargo.sh: host ${_host_mb} MB: ${AMUX_CARGO_MAX_CONCURRENT:-2} build(s) at a time," \
       "each capped at ${AMUX_CARGO_MAX_RSS_MB} MB (verdict=cargo_host_sized measured=true)" >&2
else
  echo "safe-cargo.sh: host memory unreadable; using the fixed defaults" \
       "(verdict=cargo_host_sized measured=false)" >&2
fi

_throttle_max="${AMUX_CARGO_MAX_CONCURRENT:-2}"
case "$_throttle_max" in
  ''|*[!0-9]*|0) echo 'cargo_budget_refused: AMUX_CARGO_MAX_CONCURRENT must be positive' >&2; exit 75 ;;
esac
[ "$_throttle_max" -gt 0 ] || { echo 'cargo_budget_refused: concurrency must be positive' >&2; exit 75; }

# A CRITICAL HOST RUNS ONE BUILD WITH ONE JOB (mixpeek-meta-worker, 12-14
# 17:1xZ). Two slots of two jobs each held 13.7 GB of clippy-drivers while
# the Mac sat at load 3.3 per core, memory 98% and swap 5.6 of 7 GB, and
# every lane's land precheck queued behind them: push to production's p90
# went from 34.7 to 46.2 min. Critical is the resources boundary's test
# (5-min load per core at or above 2.5), read here without a server call.
# AMUX_CARGO_LOAD_PER_CORE stands in for the measured load (tests).
#
# READ AGAIN ON EVERY POLL WHILE WAITING (12-18). It was read once, before the
# wait, so a build that began waiting on a critical host kept the one-build
# rule after the load fell: it needed both slots empty in the same poll, and
# newer builds on the calm host kept taking them. AMUX_CARGO_LOAD_FILE names a
# file holding the load, for a test that changes it during a wait.
#
# A WAITER SPAWNS NOTHING WHILE IT WAITS (amux lane, 12-21 13:14). Each 2 s poll
# forked sysctl twice, awk twice, date, cat, mkdir and sleep: 22 waiters were
# the parent of 197 of the 1,148 processes born in 30 s, at load 124 with the
# CPU 31% idle and 40% in the kernel, so the queue kept the host critical and
# held itself in one-build mode. Now a poll is builtins only: the load file and
# pid files are read with `read`, the clock is $SECONDS, a slot that exists is
# not re-created, and the wait is `read -t` on a private pipe. The system load
# is read at most every AMUX_CARGO_LOAD_RECHECK_S (30) seconds.
# _hund "4.29" sets _h=429 (hundredths); fails on anything that is not a number.
_hund() {
  local i="${1%%.*}" f=0
  case "$1" in *.*) f="${1#*.}" ;; esac
  f="${f}00"; f="${f:0:2}"; i="${i:-0}"
  case "$i$f" in ''|*[!0-9]*) return 1 ;; esac
  _h=$(( 10#$i * 100 + 10#$f ))
}
_ncpu=""; _sys_lpc=""; _sys_at=-999999; _load_reads=0
_load_recheck="${AMUX_CARGO_LOAD_RECHECK_S:-30}"
case "$_load_recheck" in ''|*[!0-9]*) _load_recheck=30 ;; esac
# The 5-minute load per core, as "3.52", from the system at most every
# _load_recheck seconds. Sets _sys_lpc ("" when unreadable).
_sys_load() {
  [ $(( SECONDS - _sys_at )) -ge "$_load_recheck" ] || return 0
  _sys_at=$SECONDS; _load_reads=$(( _load_reads + 1 ))
  local raw="" a="" b="" c=""
  if [ -r /proc/loadavg ]; then
    read -r a b c < /proc/loadavg || true
    [ -n "$_ncpu" ] || _ncpu=$(nproc 2>/dev/null || echo 1)
  else
    raw=$({ /usr/sbin/sysctl -n vm.loadavg || sysctl -n vm.loadavg; } 2>/dev/null || true)
    raw="${raw//[\{\}]/}"
    read -r a b c <<< "$raw" || true
    [ -n "$_ncpu" ] || _ncpu=$({ /usr/sbin/sysctl -n hw.ncpu || sysctl -n hw.ncpu; } 2>/dev/null || echo 0)
  fi
  _sys_lpc=""
  case "$_ncpu" in ''|*[!0-9]*|0) return 0 ;; esac
  _hund "$b" || return 0
  local p=$(( _h / _ncpu )) f
  f=$(( p % 100 )); [ "$f" -ge 10 ] || f="0$f"
  _sys_lpc="$(( p / 100 )).$f"
}
# Sets _lpc to the load per core: AMUX_CARGO_LOAD_PER_CORE or the file named by
# AMUX_CARGO_LOAD_FILE (tests; the file is read on every poll), else the system.
_load_per_core() {
  _lpc="${AMUX_CARGO_LOAD_PER_CORE:-}"
  if [ -n "${AMUX_CARGO_LOAD_FILE:-}" ]; then
    _lpc=""; read -r _lpc < "$AMUX_CARGO_LOAD_FILE" 2>/dev/null || true
  elif [ -z "$_lpc" ]; then
    _sys_load; _lpc="$_sys_lpc"
  fi
}
_crit_pc="${AMUX_CARGO_CRITICAL_LOAD_PER_CORE:-2.5}"
_crit_single=0
_calm_max="$_throttle_max"; _calm_jobs="${CARGO_BUILD_JOBS:-2}"; _calm_threads="${RUST_TEST_THREADS:-2}"
_is_critical() {
  local l c
  _hund "$1" || return 1; l=$_h
  _hund "$_crit_pc" || return 1; c=$_h
  [ "$l" -ge "$c" ]
}
_judge_load() {
  if [ "${_is_deploy:-0}" = 1 ]; then _throttle_max=1; return 0; fi
  _load_per_core
  local l="$_lpc"
  if [ -n "$l" ] && _is_critical "$l"; then
    [ "$_crit_single" = 0 ] || return 0
    _throttle_max=1
    _crit_single=1
    if [ "$_calm_jobs" -gt 1 ] 2>/dev/null; then export CARGO_BUILD_JOBS=1; fi
    if [ "$_calm_threads" -gt 1 ] 2>/dev/null; then export RUST_TEST_THREADS=1; fi
    echo "safe-cargo.sh: the host is critical (load ${l} per core, limit ${_crit_pc}); one build at a time with ${CARGO_BUILD_JOBS} job (verdict=cargo_host_critical_single_slot)" >&2
    echo "safe-cargo.sh: to run it later instead, amux wait resources and end your turn: it wakes you once when the host leaves critical" >&2
  elif [ "$_crit_single" = 1 ]; then
    _throttle_max="$_calm_max"
    _crit_single=0
    export CARGO_BUILD_JOBS="$_calm_jobs" RUST_TEST_THREADS="$_calm_threads"
    echo "safe-cargo.sh: the host is no longer critical (load ${l:-unread} per core, limit ${_crit_pc}); ${_throttle_max} build(s) at a time again (verdict=cargo_host_calm_again)" >&2
  fi
  return 0
}
_throttle_dir="$HOME/.amux/cargo-throttle"
mkdir -p "$_throttle_dir" 2>/dev/null || true
_throttle_slot=""
_throttle_announced=0
# A LAND GATE'S BUILD TAKES THE NEXT FREE TURN (velocity audit 2026-12-21).
# Turns went to whichever process polled first, so a gate holding one of the
# two land slots waited behind lanes' own clippy and test runs until its time
# limit ran out: two gates spent 298 minutes and measured nothing, with up to
# 15 lands in line. A waiting gate leaves gate-waiting-<pid>; other builds take
# no turn while one is alive, for at most AMUX_CARGO_GATE_YIELD_MAX_S each.
# Past that limit turns ALTERNATE (2026-12-22): every old lane build stopped
# yielding at once and raced for a critical host's one turn, and both land gates
# waited over an hour behind them. A build past its limit goes only when a gate
# had the last turn; past four times the limit it goes regardless, so a gate that
# is alive and cannot start holds nobody for good.
# AMUX_CARGO_GATE_FIRST=0 on a build ignores the markers and leaves none.
_gate_first="${AMUX_CARGO_GATE_FIRST:-1}"
_gate_yield_max="${AMUX_CARGO_GATE_YIELD_MAX_S:-1800}"
case "$_gate_yield_max" in ''|*[!0-9]*) _gate_yield_max=1800 ;; esac
_is_gate=0
case "${CARGO_TARGET_DIR:-}" in */land-gate-target|*/land-gate-target/) _is_gate=1 ;; esac
# THE DEPLOY BUILD WAITS FOR NOBODY (owner, 2026-12-22: "theres a massive
# backlog of shit that hasn't been released yet"). It is the build that makes
# every landed commit live, and it stood in line as one more lane build: it
# yielded to land gates for 1800 s, then raced every waiter's poll. That day it
# waited 3,752 s for a turn with 28 commits on main behind it. The builder sets
# AMUX_CARGO_DEPLOY_TURN=1 and takes slot-deploy, a turn of its own beside the
# numbered ones, at the job count the builder chose. On a critical host the
# other builds wait for it, as they wait for any other slot.
_is_deploy=0
# Only the build that makes a deploy: `build --profile deploy`. On 2026-12-22 a
# lane set the variable for its test and clippy runs at 12 jobs. They passed the
# line on a critical host, compiled the amux-server library beside its 12 GB
# test crate (17.0 GB in one family) and held the turn a real deploy needs.
if [ "${AMUX_CARGO_DEPLOY_TURN:-0}" = 1 ]; then
  case " $* " in
    " build "*"--profile deploy "*|" build "*"--profile=deploy "*) _is_deploy=1 ;;
    *) echo "safe-cargo.sh: AMUX_CARGO_DEPLOY_TURN is for the deploy build (build --profile deploy); this '${1:-}' waits in line like any other (verdict=cargo_deploy_turn_refused)" >&2 ;;
  esac
fi
_gate_marker=""
_yielded_from=""; _yielded_s=0; _last_turn=""; _alternate_said=0
_wait_from=$SECONDS
_polls=0
# The wait between polls is `read -t` on a pipe nobody writes, which sleeps in
# this process. `sleep` is the fallback when the pipe cannot be made.
_nap_fd=0
_nap_fifo="$_throttle_dir/.nap-$$"
if mkfifo "$_nap_fifo" 2>/dev/null && { exec 9<>"$_nap_fifo"; } 2>/dev/null; then _nap_fd=1; fi
rm -f "$_nap_fifo" 2>/dev/null || true
_nap() {
  if [ "$_nap_fd" = 1 ]; then read -r -t "$1" -u 9 _ 2>/dev/null || true; else sleep "$1"; fi
}
# A WORKER'S PRIORITY ORDERS THE LINE (owner, 2026-12-25: "anything that worker does
# (code, cicd, permissions, etc.) is elevated"). AMUX_WORKER_PRIORITY is read once, here,
# by scripts/worker_priority.py. A waiting build leaves prio-waiting-<class>-<pid>
# holding its worker's name, and a build takes no turn while one of a better class is
# alive: 1 high, 2 normal, 3 low, 4 background. Each build yields for at most
# AMUX_CARGO_PRIORITY_YIELD_MAX_S (1800) in all, so nobody starves. A high build goes
# ahead of land gates too. A land gate is never below normal: it holds one of the
# machine's few gate slots, and its worker's place was decided in that line.
# AMUX_CARGO_PRIORITY=0 on a build ignores all this and leaves no marker.
_prio=normal; _prio_who=""; _prio_class=2; _prio_marker=""
_prio_from=""; _prio_over=0; _bw_who=""; _bw_class=""
_prio_on="${AMUX_CARGO_PRIORITY:-1}"; [ "$_is_deploy" = 0 ] || _prio_on=0
_prio_max="${AMUX_CARGO_PRIORITY_YIELD_MAX_S:-1800}"
case "$_prio_max" in ''|*[!0-9]*) _prio_max=1800 ;; esac
if [ "$_prio_on" != 0 ]; then
  read -r _prio _ _prio_who <<< "$(python3 "$(dirname "$0")/worker_priority.py" 2>/dev/null || true)" || true
fi
case "$_prio" in high) _prio_class=1 ;; low) _prio_class=3 ;; background) _prio_class=4 ;; *) _prio=normal ;; esac
if [ "$_is_gate" = 1 ] && [ "$_prio_class" -gt 2 ]; then _prio_class=2; fi
_prio_name() { case "$1" in 1) echo high ;; 2) echo normal ;; 3) echo low ;; *) echo background ;; esac; }
_prio_mark() {
  [ "$_prio_on" != 0 ] && [ -z "$_prio_marker" ] || return 0
  _prio_marker="$_throttle_dir/prio-waiting-$_prio_class-$$"
  printf '%s\n' "${_prio_who:--}" > "$_prio_marker" 2>/dev/null || true
}
_prio_unmark() { [ -z "$_prio_marker" ] || rm -f "$_prio_marker" 2>/dev/null || true; _prio_marker=""; }
# A live waiter of a better class than this build's: sets _bw_who and _bw_class.
_better_waiting() {
  local c=1 m p
  while [ "$c" -lt "$_prio_class" ]; do
    for m in "$_throttle_dir/prio-waiting-$c-"*; do
      [ -e "$m" ] || continue
      p="${m##*-}"
      if kill -0 "$p" 2>/dev/null; then
        _bw_class=$c; _bw_who=""; read -r _bw_who < "$m" 2>/dev/null || true
        return 0
      fi
      rm -f "$m" 2>/dev/null || true   # its build was killed
    done
    c=$(( c + 1 ))
  done
  return 1
}
trap 'rm -f "${_gate_marker:-}" "${_prio_marker:-}"' EXIT
_prio_mark
if [ "$_gate_first" != 0 ] && [ "$_is_gate" = 1 ]; then
  _gate_marker="$_throttle_dir/gate-waiting-$$"
  : > "$_gate_marker" 2>/dev/null || true
fi
_gate_is_waiting() {
  local m p
  for m in "$_throttle_dir"/gate-waiting-*; do
    [ -e "$m" ] || continue
    p="${m##*-}"
    if kill -0 "$p" 2>/dev/null; then return 0; fi
    rm -f "$m" 2>/dev/null || true   # its gate was killed
  done
  return 1
}
# A BUILD THAT CANNOT START TAKES NO TURN (owner, 2026-12-22: "theres a massive
# backlog of shit that hasn't been released yet"). One build runs at a time in a
# target folder: cargo locks it. A build given the only turn sat 60 minutes on
# that lock, held by a cargo started outside this wrapper, while seven land
# gates that build in another folder waited for the turn. So with a turn free,
# a build first tries the lock of its own folder; if another cargo has it, the
# turn stays free for the next in line. Tried at most every 10 s, and only when
# a turn is free, so a waiter still starts nothing. Not tried: the deploy build
# (its own turn) and a cargo call that builds nothing.
_lock_at=-10; _lock_busy=0; _lock_said=0
_folder_locked() {
  [ "$_is_deploy" = 0 ] && [ "${AMUX_CARGO_LOCK_CHECK:-1}" != 0 ] || return 1
  if [ $(( SECONDS - _lock_at )) -ge 10 ]; then
    _lock_at=$SECONDS; _lock_busy=0
    local f="${CARGO_TARGET_DIR:-target}/debug/.cargo-lock"
    if [ -f "$f" ]; then
      # flock(2), as cargo takes it; released as this perl exits. Anything but
      # "another process has it" reads as free.
      perl -e 'use Fcntl ":flock"; open(my $h, "+<", $ARGV[0]) or exit 0; exit(flock($h, LOCK_EX|LOCK_NB) ? 0 : 9)' "$f" 2>/dev/null
      [ $? != 9 ] || _lock_busy=1
    fi
  fi
  [ "$_lock_busy" = 1 ] || return 1
  if [ "$_lock_said" = 0 ]; then
    _lock_said=1
    echo "safe-cargo.sh: another cargo is building in ${CARGO_TARGET_DIR:-target}, so this build leaves its turn to the next in line until that ends (verdict=cargo_folder_locked_no_turn)" >&2
  fi
}
_unowned_at=-30
while [ -z "$_throttle_slot" ]; do
  _polls=$(( _polls + 1 ))
  _judge_load
  if [ "$_prio_on" != 0 ] && [ "$_prio_over" = 0 ] && _better_waiting; then
    if [ -z "$_prio_from" ]; then
      _prio_from=$SECONDS
      _bw_class="$(_prio_name "$_bw_class")"
      echo "safe-cargo.sh: ${_bw_who} is waiting to build at ${_bw_class} priority and goes first; this ${_prio} priority build of ${_prio_who:--} yields for at most ${_prio_max}s (verdict=cargo_yields_to_priority worker=${_prio_who:--} priority=${_prio} to=${_bw_who} to_priority=${_bw_class})" >&2
    fi
    if [ $(( SECONDS - _prio_from )) -lt "$_prio_max" ]; then _nap 2; continue; fi
    _prio_over=1
    echo "safe-cargo.sh: yielded to higher priority builds for ${_prio_max}s, the most a build gives; ${_prio_who:--} takes turns with everyone now (verdict=cargo_priority_yield_over worker=${_prio_who:--} priority=${_prio})" >&2
  fi
  if [ "$_gate_first" != 0 ] && [ "$_is_gate" = 0 ] && [ "$_is_deploy" = 0 ] && [ "$_prio_class" -gt 1 ] && _gate_is_waiting; then
    if [ -z "$_yielded_from" ]; then
      _yielded_from=$SECONDS
      echo "safe-cargo.sh: a land gate is waiting to build and goes first; this build yields for at most ${_gate_yield_max}s (verdict=cargo_yields_to_gate)" >&2
    fi
    _yielded_s=$(( SECONDS - _yielded_from )); _last_turn=""
    [ "$_yielded_s" -lt "$_gate_yield_max" ] || read -r _last_turn < "$_throttle_dir/last-turn" 2>/dev/null || true
    if [ "$_yielded_s" -lt "$_gate_yield_max" ] || { [ "$_last_turn" = lane ] && [ "$_yielded_s" -lt $(( _gate_yield_max * 4 )) ]; }; then
      if [ "$_yielded_s" -ge "$_gate_yield_max" ] && [ "$_alternate_said" = 0 ]; then
        _alternate_said=1
        echo "safe-cargo.sh: yielded ${_yielded_s}s; a lane's build had the last turn, so the next is the land gate's and this build's comes after it (verdict=cargo_turns_alternate)" >&2
      fi
      _nap 2
      continue
    fi
  fi
  _n=1
  while [ "$_n" -le "$_throttle_max" ]; do
    _cand="$_throttle_dir/slot-$_n"
    [ "$_is_deploy" = 0 ] || _cand="$_throttle_dir/slot-deploy"
    _pidfile="$_cand.pid"
    if [ ! -d "$_cand" ] && _folder_locked; then break; fi
    if [ ! -d "$_cand" ] && mkdir "$_cand" 2>/dev/null; then
      _throttle_slot="$_cand"
      break
    elif [ -f "$_pidfile" ]; then
      _holder=""; read -r _holder < "$_pidfile" 2>/dev/null || true
      if [ -n "$_holder" ] && ! kill -0 "$_holder" 2>/dev/null; then
        rmdir "$_cand" 2>/dev/null || true
        rm -f "$_pidfile" 2>/dev/null || true
        if mkdir "$_cand" 2>/dev/null; then
          _throttle_slot="$_cand"
          break
        fi
      fi
    elif [ $(( SECONDS - _unowned_at )) -ge 30 ]; then
      # A slot with no pid file belongs to a build about to write one, or to one
      # killed before it could, and that slot was lost for good: only a pid file
      # was ever checked. Over a minute old means killed. Checked every 30 s.
      _unowned_at=$SECONDS
      if [ -n "$(find "$_cand" -maxdepth 0 -mmin +1 2>/dev/null)" ] && [ ! -f "$_pidfile" ] && rmdir "$_cand" 2>/dev/null; then
        echo "safe-cargo.sh: ${_cand##*/} had no owner for over a minute; taken back (verdict=cargo_slot_unowned_reclaimed)" >&2
        if mkdir "$_cand" 2>/dev/null; then
          _throttle_slot="$_cand"
          break
        fi
      fi
    fi
    _n=$((_n + 1))
  done
  # On a critical host one build means one: slot 1 alone does not wait for a
  # build still running in a higher slot, so give it back and wait for that.
  if [ -n "$_throttle_slot" ] && [ "${_crit_single:-0}" = 1 ]; then
    for _o in "$_throttle_dir"/slot-*; do
      [ -d "$_o" ] && [ "$_o" != "$_throttle_slot" ] || continue
      _oh=""; read -r _oh < "$_o.pid" 2>/dev/null || true
      if [ -n "$_oh" ] && kill -0 "$_oh" 2>/dev/null; then
        rmdir "$_throttle_slot" 2>/dev/null || true
        _throttle_slot=""
        break
      fi
    done
  fi
  if [ -z "$_throttle_slot" ]; then
    # A build that cannot start (its folder is locked) holds nobody behind it.
    if [ "$_lock_busy" = 1 ]; then _prio_unmark; else _prio_mark; fi
    if [ "$_throttle_announced" -eq 0 ] && [ "$_lock_busy" = 0 ]; then
      echo "safe-cargo.sh: $_throttle_max concurrent local cargo build(s) already running" \
           "through this wrapper -- waiting for a slot (AMUX-4288: unthrottled concurrent" \
           "builds drove this box's load average past 60 and starved the production DB" \
           "pool). Set AMUX_CARGO_MAX_CONCURRENT to change the cap." >&2
      _throttle_announced=1
    fi
    _nap 2
  fi
done
if [ "$_nap_fd" = 1 ]; then exec 9<&-; fi
# The pid marker is a SIBLING file, not inside the slot dir: `rmdir` only
# removes EMPTY directories, so a pid file living inside it would make every
# release (and every stale-slot reclaim, which runs the identical rmdir) a
# silent no-op forever -- confirmed live in testing before this shipped, the
# exact bug this comment is here to stop someone re-introducing.
echo $$ > "$_throttle_slot.pid" 2>/dev/null || true
if [ "$_is_deploy" = 0 ]; then if [ "$_is_gate" = 1 ]; then echo gate; else echo lane; fi > "$_throttle_dir/last-turn" 2>/dev/null || true; fi
[ "$_is_deploy" = 0 ] || echo "safe-cargo.sh: the deploy build runs in its own turn, ahead of every waiting build (verdict=cargo_deploy_turn waited_s=$(( SECONDS - _wait_from )))" >&2
[ -z "$_gate_marker" ] || rm -f "$_gate_marker" 2>/dev/null || true
_prio_unmark
# Who this turn went ahead of: every live waiter of a lower class.
if [ "$_prio_on" != 0 ]; then
  _passed=""; _c=$(( _prio_class + 1 ))
  while [ "$_c" -le 4 ]; do
    for _m in "$_throttle_dir/prio-waiting-$_c-"*; do
      [ -e "$_m" ] && kill -0 "${_m##*-}" 2>/dev/null || continue
      _w=""; read -r _w < "$_m" 2>/dev/null || true
      _passed="$_passed${_passed:+,}${_w:--}"
    done
    _c=$(( _c + 1 ))
  done
  [ -z "$_passed" ] || echo "safe-cargo.sh: ${_prio_who:--} builds now at ${_prio} priority, ahead of ${_passed}, still waiting at a lower one (verdict=cargo_priority_turn worker=${_prio_who:--} priority=${_prio} ahead_of=${_passed})" >&2
fi
# A caller with a time limit on the build itself counts from here
# (land_gate.py sh_from_turn). Not passed on: what the build starts has no turn.
if [ -n "${AMUX_CARGO_TURN_FILE:-}" ]; then : > "$AMUX_CARGO_TURN_FILE" 2>/dev/null || true; unset AMUX_CARGO_TURN_FILE; fi
_waited_s=$(( SECONDS - _wait_from ))
if [ "$_waited_s" -ge 30 ]; then
  echo "safe-cargo.sh: waited ${_waited_s}s for a build turn (verdict=cargo_turn_waited waited_s=${_waited_s} gate=${_is_gate} deploy=${_is_deploy} polls=${_polls} load_reads=${_load_reads} quiet_wait=${_nap_fd} measured=true)" >&2
fi
_throttle_release() { rm -f "${_SC_SOURCE_SNAPSHOT:-}"; rmdir "$_throttle_slot" 2>/dev/null || true; rm -f "$_throttle_slot.pid" 2>/dev/null || true; _tmux_release; }
_tmux_release() { :; }
trap '_throttle_release' EXIT

# TESTS GET A PRIVATE TMUX SERVER, NEVER THE FLEET'S (cpu RCA 2026-12-03).
# A test run inherits the pane's $TMUX and the default socket, so any test that
# lists sessions through the real router reached the LIVE fleet server: land
# gates running worker_types_e2e and trailing_slash_roots spawned 13 tmux
# capture-pane shims at a time, each ~75% of a core, one per real worker, and
# the server's own fleet build went from 20 s to 241 s while the 1-minute load
# reached 141 on 28 cores. A test that wants a server of its own still sets
# TMUX_TMPDIR itself and wins; AMUX_TEST_LIVE_TMUX=1 keeps the caller's.
case "${1:-}" in
  test|nextest)
    if [ "${AMUX_TEST_LIVE_TMUX:-0}" != 1 ]; then
      _SC_TMUX_DIR=$(mktemp -d "${TMPDIR:-/tmp}/safe-cargo-tmux.XXXXXX") || _SC_TMUX_DIR=""
      if [ -n "$_SC_TMUX_DIR" ]; then
        unset TMUX TMUX_PANE
        export TMUX_TMPDIR="$_SC_TMUX_DIR"
        # A test that started a server on this socket and never killed it would
        # otherwise outlive the run as an orphan (25 found on 2026-12-01).
        _tmux_release() {
          [ -n "${_SC_TMUX_DIR:-}" ] || return 0
          TMUX_TMPDIR="$_SC_TMUX_DIR" tmux kill-server >/dev/null 2>&1 || true
          rm -rf -- "$_SC_TMUX_DIR"
        }
        echo "safe-cargo.sh: tests use a private tmux server in $_SC_TMUX_DIR, not the fleet's (verdict=cargo_test_tmux_isolated)" >&2
      fi
    fi
    ;;
esac

_receipt=""
if [ "${1:-}" = "test" ] && [ -z "${_TC_RECEIPT:-}" ]; then
  _receipt="$(cd "$(dirname "$0")" && pwd)/write-test-receipt.sh"
  [ -x "$_receipt" ] || _receipt=""
  if [ -n "$_receipt" ]; then
    _SC_SOURCE_SNAPSHOT=$(mktemp) || _SC_SOURCE_SNAPSHOT=""
    if [ -n "$_SC_SOURCE_SNAPSHOT" ]; then "$_receipt" --snapshot "$_SC_SOURCE_SNAPSHOT"; fi
    export AMUX_TEST_SOURCE_SNAPSHOT="$_SC_SOURCE_SNAPSHOT"
  fi
fi

_target_guard="$(cd "$(dirname "$0")" && pwd)/cargo-target-guard.py"
_budget="$(cd "$(dirname "$0")" && pwd)/cargo-budget.py"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/.amux/rust-build-target}"
# Which checkout is building, for build scripts to depend on
# (crates/amux-server/build_script.rs): the shared folder holds one compiled
# copy of each script and otherwise reuses another checkout's.
# Asked without git's own variables: in a hook they name the repository being
# pushed, so every checkout built from one would read as that one.
AMUX_CARGO_CHECKOUT="$(env -u GIT_DIR -u GIT_WORK_TREE -u GIT_INDEX_FILE -u GIT_COMMON_DIR git rev-parse --show-toplevel 2>/dev/null || pwd -P)"
export AMUX_CARGO_CHECKOUT
# A hand-built server names its commit, which src/main.rs alone reads, so only the binary is
# made again for it. A deploy build does not: its receipt names the commit, and without this
# the same source is the same bytes.
_plain_git() { env -u GIT_DIR -u GIT_WORK_TREE -u GIT_INDEX_FILE -u GIT_COMMON_DIR git "$@" 2>/dev/null; }
case "${1:-}" in
  build|run)
    if [ -z "${AMUX_SOURCE_COMMIT:-}" ] && [ "$_is_deploy" = 0 ]; then
      AMUX_SOURCE_COMMIT="$(_plain_git rev-parse HEAD || true)"
      if [ -n "$AMUX_SOURCE_COMMIT" ]; then
        _src="$AMUX_CARGO_CHECKOUT"
        [ -z "$(_plain_git status --porcelain -- "$_src/crates" "$_src/Cargo.toml" "$_src/Cargo.lock" || true)" ] \
          || AMUX_SOURCE_COMMIT="$AMUX_SOURCE_COMMIT-dirty"
        export AMUX_SOURCE_COMMIT
      else unset AMUX_SOURCE_COMMIT; fi
    fi ;;
esac
_guard_cmd=(python3 "$_target_guard" run --target "$CARGO_TARGET_DIR")
if [ "${1:-}" = "clean" ]; then _guard_cmd+=(--exclusive-run); fi
# Cargo's explicit --target-dir wins over the environment. Lease both roots.
_next_target=0
for _arg in "$@"; do
  if [ "$_next_target" = 1 ]; then _guard_cmd+=(--target "$_arg"); _next_target=0; fi
  case "$_arg" in
    --target-dir) _next_target=1 ;;
    --target-dir=*) _guard_cmd+=(--target "${_arg#--target-dir=}") ;;
  esac
done

if [ -d /run/systemd/system ]; then
  if ! command -v systemd-run >/dev/null 2>&1; then
    echo "safe-cargo.sh: systemd-run not found on a systemd host — refusing to run cargo unisolated." \
         "Offload remotely instead, or run systemd-run --user --scope by hand." >&2
    exit 1
  fi
  _scope_limits=()
  if [ -n "${AMUX_CARGO_MAX_RSS_MB:-}" ]; then
    # The budget's sampled RSS check can overshoot between probes; the cgroup
    # cannot. Swap is held to half the cap: room for a deploy build's peak,
    # bounded so a capped build cannot thrash the disk everyone pages from.
    _scope_max=$(( _host_mb > 0 ? _host_mb * 85 / 100 : AMUX_CARGO_MAX_RSS_MB ))
    [ "$_scope_max" -ge "$AMUX_CARGO_MAX_RSS_MB" ] || _scope_max=$AMUX_CARGO_MAX_RSS_MB
    _scope_limits=(-p "MemoryMax=${_scope_max}M"
                   -p "MemorySwapMax=$(( AMUX_CARGO_MAX_RSS_MB / 2 ))M")
    # With the kernel holding RAM to the cap, the budget's sampled check is
    # only a backstop. It sums RSS over the build's processes, which counts
    # shared pages twice (the deploy build has read 5.8 GB that way), so at
    # the same number it would stop builds the cgroup lets finish.
    echo "safe-cargo.sh: kernel stops the build at ${_scope_max} MB RAM + $(( AMUX_CARGO_MAX_RSS_MB / 2 )) MB swap" \
         "(verdict=cargo_scope_capped)" >&2
    export AMUX_CARGO_MAX_RSS_MB=$(( AMUX_CARGO_MAX_RSS_MB * 3 / 2 ))
  fi
  CMD=(systemd-run --user --scope --quiet ${_scope_limits[@]+"${_scope_limits[@]}"}
       --working-directory="$(pwd)"
       --setenv=CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/.amux/rust-build-target}"
       --setenv=PATH="$PATH"
       --setenv=HOME="$HOME"
       -- "${_guard_cmd[@]}" -- python3 "$_budget" -- cargo "$@")
else
  echo "safe-cargo.sh: no systemd on this host — running cargo directly." \
       "There is no pane scope for an OOM to cascade into here." >&2
  CMD=("${_guard_cmd[@]}" -- python3 "$_budget" -- cargo "$@")
fi

# CARGO RUNS AT NICE 10 (cpu RCA 20261201-111538). Every lane's commit hook
# runs a workspace clippy and check through this script, and lanes build and
# test through it too, all at normal priority: the amux lane alone held 236%
# of the Mac's CPU at full priority while the 15-minute load stood at 141% of
# 28 cores. The deploy builder and the land gate already run at nice 10; a
# build here now yields the same way. AMUX_CARGO_NICE sets the target
# niceness (0 keeps the caller's); a caller already at or above it is left
# alone, so a land gate's nice 10 is not pushed to 20.
_want="${AMUX_CARGO_NICE:-10}"
case "$_want" in ''|*[!0-9]*) _want=10 ;; esac
_have="$(ps -o nice= -p $$ 2>/dev/null | tr -d ' ')"
case "$_have" in ''|*[!0-9-]*) _have=0 ;; esac
if [ "$_want" -gt "$_have" ]; then
  CMD=(nice -n "$(( _want - _have ))" "${CMD[@]}")
  echo "safe-cargo.sh: cargo runs at nice $_want (was $_have; AMUX_CARGO_NICE=0 keeps the caller's) (verdict=cargo_niced)" >&2
fi

# TESTS RUN WITHOUT THE LANE'S AMUX SCOPE ENV, AS CI DOES (12-05). A lane's
# scoped switches reach the tests through the process env: the amux lane runs
# with its board off (AMUX_DISPATCH_BACKLOG_WHEN_IDLE=0, AMUX_BOARD_*=0,
# AMUX_TASK_GUARD*), and 29 board and session tests failed in its land gates
# (receipts 16045d64, 5dd30da7, 93e64388), passed in CI, and failed the same
# way on origin/main here. Every AMUX_* is dropped for test and nextest except
# this script's own (AMUX_CARGO_*, AMUX_TEST_*) and the target guard's
# (AMUX_CLEANUP_SUPERSEDED_KEEP, AMUX_RS_DISK_CLEAR_ONLY).
# AMUX_TEST_KEEP_ENV=1 keeps them all.
case "${1:-}" in
  test|nextest)
    if [ "${AMUX_TEST_KEEP_ENV:-0}" != 1 ]; then
      _sc_drop=()
      while IFS= read -r _k; do
        case "$_k" in
          AMUX_CARGO_*|AMUX_TEST_*|AMUX_CLEANUP_SUPERSEDED_KEEP|AMUX_RS_DISK_CLEAR_ONLY) ;;
          AMUX_*) _sc_drop+=(-u "$_k") ;;
        esac
      done < <(env | sed -n 's/^\(AMUX_[A-Za-z0-9_]*\)=.*/\1/p' | sort -u)
      if [ "${#_sc_drop[@]}" -gt 0 ]; then
        CMD=(env "${_sc_drop[@]}" "${CMD[@]}")
        echo "safe-cargo.sh: tests run without $(( ${#_sc_drop[@]} / 2 )) AMUX_* variable(s) of the caller's scope, as CI does (AMUX_TEST_KEEP_ENV=1 keeps them) (verdict=cargo_test_env_scrubbed n=$(( ${#_sc_drop[@]} / 2 )))" >&2
      fi
    fi
    ;;
esac

# No more `exec` here (see the throttle comment above) -- the EXIT trap that
# releases this invocation's concurrency slot has to actually run, and `exec`
# would replace this process before it could.
if [ -n "$_first_says" ]; then
  # CMD ends with the caller's own arguments; the first step has its own.
  _t0=$(date +%s); _src=0; _out="$(mktemp "${TMPDIR:-/tmp}/safe-cargo-first.XXXXXX")"
  "${CMD[@]:0:$(( ${#CMD[@]} - $# ))}" "${_first[@]}" >"$_out" 2>&1 || _src=$?
  echo "safe-cargo.sh: ${_first_says%%|*} in $(( $(date +%s) - _t0 ))s (rc $_src), so one heavy compile runs at a time (verdict=${_first_says##*|})" >&2
  # A library that does not pass fails the full command too, and with no result to
  # reuse that one compiled the pair side by side again (15.1 GB, 2026-12-24).
  if [ "$_src" != 0 ] && [ "${_first_says##*|}" = cargo_lib_check_first ]; then
    cat "$_out" >&2; rm -f "$_out"
    echo "safe-cargo.sh: the libraries did not pass ${1}, so the rest was not run (rc $_src, verdict=cargo_lib_check_failed)" >&2
    exit "$_src"
  fi
  rm -f "$_out"
fi
rc=0
"${CMD[@]}" || rc=$?
if [ -n "$_receipt" ]; then
  "$_receipt" "$rc" "$@"
fi
exit "$rc"
