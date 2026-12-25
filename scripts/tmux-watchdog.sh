#!/usr/bin/env bash
# tmux-watchdog: detect tmux server death AND dead worker processes, then recover.
#
# Two failure modes:
#
# 1. tmux SERVER death: macOS can kill tmux under memory pressure because it is
#    "not RunningBoard jetsam managed" (confirmed in system logs 2026-09-25).
#    All workers die instantly. Recovery: restart tmux server, then start-all.
#
# 2. Individual worker death: a Claude process inside a tmux session exits (e.g.
#    account usage limit reached, crash, auth error) while the tmux session
#    stays alive as a bare shell. Nothing restarts it because start-all sees
#    the tmux session and says "already running". Recovery: detect sessions
#    whose Claude process has exited and restart them.
#    (2026-10-17 RCA: trymixpeek.com hit 96% 5h usage, workers rate-limited
#    and exited one by one over ~1 hour. tmux server stayed alive. No recovery
#    fired. 30+ workers stayed stopped until manual intervention.)
#
# Mode 2 only judges Claude workers: a codex or gemini pane never has a claude
# process, so it read as dead and was killed and restarted on every scan.
# Isolated workers are left alone (an owner who exits Claude in that pane meant
# it), and a worker restarted WORKER_RESTART_MAX times inside
# WORKER_RESTART_WINDOW is held for a human instead of being killed every minute.
#
# A SILENT SERVER IS NOT A DEAD ONE (2026-12-21). The Mac stalled, one
# `tmux list-sessions` failed, and Mode 1 ran `tmux new-session`, which replaces
# the socket. The old server was alive with the whole fleet inside and could no
# longer be reached; ~30 workers were started a second time on a Mac that was
# already overloaded, none could finish starting, and the owner rebooted. So
# while the recorded server process is alive this script never starts another:
# it waits, then sends SIGUSR1, on which tmux makes its socket again.
#
# This script is called by com.amux.tmux-watchdog.plist on a 30s interval.
# That plist needs ProcessType Interactive: the tmux started here inherits the job's
# priority, and every worker inherits tmux's (install.sh says why).
# It is idempotent. Test: scripts/test-tmux-watchdog.sh.

set -uo pipefail

AMUX_DIR="${AMUX_WATCHDOG_HOME:-${HOME}/.amux}"
LOG="${AMUX_DIR}/logs/tmux-watchdog.log"
AMUX_BIN="${AMUX_BIN:-$(cd "$(dirname "$0")/.." && pwd)/amux}"
STAGGER="${AMUX_START_ALL_STAGGER:-2}"
COOLDOWN_FILE="${AMUX_DIR}/tmux-watchdog-last-recovery"
COOLDOWN_SECONDS=120
WORKER_CHECK_COOLDOWN_FILE="${AMUX_DIR}/tmux-watchdog-last-worker-check"
WORKER_CHECK_COOLDOWN_SECONDS="${AMUX_WATCHDOG_WORKER_COOLDOWN:-60}"
CC_SESSIONS="${AMUX_DIR}/sessions"
RESTARTS_DIR="${AMUX_DIR}/tmux-watchdog-restarts"
WORKER_RESTART_MAX="${AMUX_WATCHDOG_RESTART_MAX:-3}"
WORKER_RESTART_WINDOW="${AMUX_WATCHDOG_RESTART_WINDOW:-1800}"

mkdir -p "$(dirname "$LOG")"

log() { printf '%s %s\n' "$(date '+%Y-%m-%dT%H:%M:%S%z')" "$*" >> "$LOG"; }

SERVER_PID_FILE="${AMUX_DIR}/tmux-watchdog-server-pid"

# The tmux server's pid, recorded so a REPLACED server is noticed (below).
record_server_pid() {
    local pid
    pid=$(tmux display-message -p '#{pid}' 2>/dev/null || true)
    [[ -n "$pid" ]] && printf '%s\n' "$pid" > "$SERVER_PID_FILE"
    return 0
}

# Is pid $1 a live tmux process? A pid reused by another program is not.
tmux_alive() {
    [[ "${1:-}" =~ ^[0-9]+$ ]] || return 1
    local name
    name=$(ps -p "$1" -o ucomm= 2>/dev/null) || return 1
    [[ "${name//[[:space:]]/}" == tmux* ]]
}

UNANSWERED_FILE="${AMUX_DIR}/tmux-watchdog-unanswered"
# Scans (30s apart) a live server may go unanswered before its socket is remade.
UNANSWERED_BEFORE_RECONNECT="${AMUX_WATCHDOG_UNANSWERED:-3}"
# A worker this young is still loading its shell, so no claude is not death.
WORKER_START_GRACE="${AMUX_WATCHDOG_START_GRACE:-180}"

# Ask server $1 to make its socket again, and check that it is the one answering.
reconnect_server() {
    kill -USR1 "$1" 2>/dev/null || return 1
    sleep 1
    [[ "$(tmux display-message -p '#{pid}' 2>/dev/null)" == "$1" ]]
}

tell_dashboard() {
    curl -sk --max-time 5 -X POST -H 'Content-Type: application/json' \
        -d '{"level":"warn","message":"tmux-watchdog: '"$1"'","source":"tmux-watchdog"}' \
        "$("$AMUX_BIN" url 2>/dev/null || echo "https://localhost:8824")/api/log" >/dev/null 2>&1 || true
}

# The fleet restart both recovery paths run: start every worker, then report.
# $1 says why, for the dashboard log ("was dead", "was replaced").
recover_fleet() {
    date +%s > "$COOLDOWN_FILE"
    # Record the server the fleet is about to start in, so the next scan does
    # not read the server Mode 1 just started as a replacement.
    record_server_pid

    base="$("$AMUX_BIN" url 2>/dev/null || echo "https://localhost:8824")"
    curl -sk --max-time 5 -X POST -H 'Content-Type: application/json' \
        -d '{"level":"warn","message":"tmux-watchdog: tmux server '"$1"', restarting fleet","source":"tmux-watchdog"}' \
        "$base/api/log" >/dev/null 2>&1 || true

    export AMUX_START_ALL_STAGGER="$STAGGER"
    summary=$("$AMUX_BIN" start-all 2>&1 | sed 's/\x1b\[[0-9;]*m//g')
    rc=$?

    printf '%s\n' "$summary" >> "$LOG"
    log "start-all exited rc=$rc"

    if curl -sk --max-time 5 "$base/health" 2>/dev/null | grep -q '"status":"ok"'; then
        running=$(curl -sk --max-time 10 "$base/api/sessions" 2>/dev/null \
            | python3 -c "import json,sys; ss=json.load(sys.stdin); print(len([s for s in ss if not s.get('archived') and s.get('running')]))" 2>/dev/null || echo '?')
        total=$(curl -sk --max-time 10 "$base/api/sessions" 2>/dev/null \
            | python3 -c "import json,sys; ss=json.load(sys.stdin); print(len([s for s in ss if not s.get('archived')]))" 2>/dev/null || echo '?')
        log "verdict: ${running}/${total} non-archived workers running after recovery"
    fi

    log "=== tmux recovery complete ==="
    return "$rc"
}

# ---- Mode 1: tmux server is dead ----
# amux's own terminals (crates/rmux) have no shared server to lose: each is
# a process, and the server's terminal-recovery job starts a worker whose
# terminal died. Only the dead-worker scan below applies to them.
term_dir="${AMUX_DIR}/shims/rmux"
[[ -x "$term_dir/tmux" ]] && PATH="$term_dir:$PATH"
own_terminals=0
[[ "$(tmux -V 2>/dev/null)" == *rmux* ]] && own_terminals=1

if (( ! own_terminals )); then
if ! tmux list-sessions &>/dev/null; then
    live_pid=$(cat "$SERVER_PID_FILE" 2>/dev/null || true)
    if tmux_alive "$live_pid"; then
        misses=$(cat "$UNANSWERED_FILE" 2>/dev/null || echo 0)
        [[ "$misses" =~ ^[0-9]+$ ]] || misses=0
        misses=$((misses + 1))
        echo "$misses" > "$UNANSWERED_FILE"
        if (( misses < UNANSWERED_BEFORE_RECONNECT )); then
            log "tmux server ${live_pid} is alive but did not answer (scan ${misses}); not starting another (verdict=tmux_server_unanswered)"
        elif reconnect_server "$live_pid"; then
            rm -f "$UNANSWERED_FILE"
            log "tmux server ${live_pid} answers again after remaking its socket; no worker was restarted (verdict=tmux_server_reconnected)"
            tell_dashboard "tmux server stopped answering and was reconnected; no worker restarted"
        else
            log "tmux server ${live_pid} is alive and still not answering after ${misses} scans; not starting another (verdict=tmux_server_unreachable)"
            (( misses == UNANSWERED_BEFORE_RECONNECT )) && tell_dashboard "tmux server ${live_pid} is alive but not answering; workers cannot be reached"
        fi
        exit 0
    fi
    if [[ -f "$COOLDOWN_FILE" ]]; then
        last_recovery=$(cat "$COOLDOWN_FILE" 2>/dev/null || echo 0)
        now=$(date +%s)
        elapsed=$(( now - last_recovery ))
        if (( elapsed < COOLDOWN_SECONDS )); then
            log "tmux still down, but last recovery was ${elapsed}s ago (cooldown ${COOLDOWN_SECONDS}s) -- skipping"
            exit 1
        fi
    fi

    log "=== tmux server is DOWN -- starting recovery ==="
    log "memory_pressure: $(memory_pressure 2>/dev/null | grep 'free percentage' || echo 'unavailable')"
    log "swap: $(sysctl -n vm.swapusage 2>/dev/null || echo 'unavailable')"

    tmux new-session -d -s keepalive 'exec bash' 2>/dev/null
    sleep 1

    if ! tmux list-sessions &>/dev/null; then
        log "FAILED to restart tmux server -- cannot recover"
        exit 1
    fi

    session_count=$(tmux list-sessions 2>/dev/null | wc -l | tr -d ' ')
    log "tmux server restored (${session_count} sessions). Starting fleet..."

    recover_fleet "was dead"
    exit $?
fi

# A REPLACED tmux server is a dead one too (2026-10-29). The fleet's server
# segfaulted at 20:10:55 (tmux 3.6a, control_notify_session_closed) and 46
# workers died with it. Three seconds later board-drive started a new server
# for the four workers it had cards for, so `tmux list-sessions` answered on
# every later scan and Mode 1 never ran: 42 workers stayed down until the
# owner noticed. The server's pid is recorded each scan; a different pid means
# the old server is gone, so the fleet is recovered as for a dead server.
#
# Unless the old server is still alive: then the new one only took its socket,
# and starting the fleet again would run every worker twice. Take it back.
rm -f "$UNANSWERED_FILE"
prev_pid=$(cat "$SERVER_PID_FILE" 2>/dev/null || true)
now_pid=$(tmux display-message -p '#{pid}' 2>/dev/null || true)
if [[ -n "$now_pid" && "$now_pid" != "$prev_pid" ]] && tmux_alive "$prev_pid"; then
    stray=$(tmux list-sessions -F '#{session_name}' 2>/dev/null | tr '\n' ' ')
    if reconnect_server "$prev_pid"; then
        log "tmux server ${now_pid} had taken the socket of live server ${prev_pid}; took it back, no worker restarted. Left running in ${now_pid}: ${stray}(verdict=tmux_server_socket_taken_back)"
        tell_dashboard "a second tmux server ${now_pid} had hidden the fleet; reconnected to ${prev_pid}"
    else
        log "tmux server ${now_pid} took the socket of live server ${prev_pid}, which did not take it back; not restarting the fleet (verdict=tmux_server_split)"
        tell_dashboard "two tmux servers are running (${prev_pid} and ${now_pid}); workers in ${prev_pid} cannot be reached"
    fi
    exit 0
fi
record_server_pid
cur_pid=$(cat "$SERVER_PID_FILE" 2>/dev/null || true)
if [[ -n "$cur_pid" && -n "$prev_pid" && "$cur_pid" != "$prev_pid" ]]; then
    log "=== tmux server was REPLACED (pid ${prev_pid} -> ${cur_pid}): the old server died and another process started a new one; recovering fleet ==="
    log "memory_pressure: $(memory_pressure 2>/dev/null | grep 'free percentage' || echo 'unavailable')"
    recover_fleet "was replaced (pid ${prev_pid} -> ${cur_pid})"
    exit $?
fi

fi

# ---- Mode 2: tmux is alive, check for dead worker processes ----

# Cooldown: don't scan every 30s, once per minute is enough.
now=$(date +%s)
if [[ -f "$WORKER_CHECK_COOLDOWN_FILE" ]]; then
    last_check=$(cat "$WORKER_CHECK_COOLDOWN_FILE" 2>/dev/null || echo 0)
    elapsed=$(( now - last_check ))
    if (( elapsed < WORKER_CHECK_COOLDOWN_SECONDS )); then
        exit 0
    fi
fi
echo "$now" > "$WORKER_CHECK_COOLDOWN_FILE"

# For each registered, non-archived, non-paused worker: check if its tmux
# session exists AND has a live Claude process. If the session exists but
# Claude is dead (pane is just a shell), kill the session and restart the worker.
#
# ONE tmux AND ONE ps FOR THE WHOLE FLEET (MSG-162392, 2026-12-22). This asked
# basename, grep, sed, tmux, pgrep and ps about each worker in turn: 1,311
# processes a scan at 252 env files and 48 live workers, about once a minute,
# and the scan itself took most of that minute. The env files are read with
# builtins, and the panes and the process table are read once.
dead_workers=()
skipped_provider=0
skipped_isolated=0
shopt -s nullglob
env_files=("$CC_SESSIONS"/*.env)
shopt -u nullglob

nl=$'\n'
# The first pane of each session's active window: "<session> <created> <pid>".
panes="$nl$(tmux list-panes -a -F '#{window_active} #{session_name} #{session_created} #{pane_pid}' 2>/dev/null | sed -n 's/^1 //p')$nl"
# Panes with a claude child or grandchild (claude may be wrapped in /bin/sh -c):
# "<pane shell pid>" lines, after a first line "ok" that says ps listed this
# script itself. Without it ps did not answer, and nobody is judged dead on that.
claude_parents="$nl$(ps -axo pid=,ppid=,command= 2>/dev/null | LC_ALL=C awk -v me="$$" '
    { pid = $1; up[pid] = $2; if (pid == me) seen = 1
      line = $0; sub(/^[ \t]*[0-9]+[ \t]+[0-9]+[ \t]*/, "", line)
      if (index(line, "claude")) hit[pid] = 1 }
    END { if (seen) print "ok"
          for (p in hit) { print up[p]; if (up[p] in up) print up[up[p]] } }')$nl"
if [[ "$claude_parents" != "${nl}ok${nl}"* ]]; then
    log "the process list did not answer, so no worker was judged this scan (verdict=watchdog_ps_unread measured=false)"
    exit 0
fi

for f in ${env_files[@]+"${env_files[@]}"}; do
    [[ -f "$f" ]] || continue
    name="${f##*/}"; name="${name%.env}"

    archived=0; paused=0; isolated=0; provider=""
    while IFS= read -r line || [[ -n "$line" ]]; do
        case "$line" in
            CC_ARCHIVED=1*|CC_ARCHIVED=\"1*) archived=1; break ;;
            CC_PAUSED=1*|CC_PAUSED=\"1*) paused=1; break ;;
            CC_ISOLATED=1*|CC_ISOLATED=\"1*) isolated=1 ;;
            CC_PROVIDER=*) provider="${line#CC_PROVIDER=}"; provider="${provider#\"}"; provider="${provider%\"}" ;;
        esac
    done < "$f" 2>/dev/null

    # Skip archived/paused workers
    if (( archived || paused )); then continue; fi
    # Only a Claude pane has a claude process to look for.
    if [[ -n "$provider" && "$provider" != "claude" ]]; then
        skipped_provider=$((skipped_provider + 1)); continue
    fi
    if (( isolated )); then
        skipped_isolated=$((skipped_isolated + 1)); continue
    fi

    tmux_name="amux-${name}"

    # If tmux session doesn't exist, start-all will handle it. We only care
    # about sessions that exist but have a dead Claude process.
    [[ "$panes" == *"$nl$tmux_name "* ]] || continue
    row="${panes#*"$nl$tmux_name "}"; row="${row%%"$nl"*}"
    created="${row%% *}"; pane_pid="${row##* }"

    # Still starting: killing it here restarts the same slow start forever.
    if [[ "$created" =~ ^[0-9]+$ ]] && (( now - created < WORKER_START_GRACE )); then
        continue
    fi
    [[ "$pane_pid" =~ ^[0-9]+$ ]] || continue

    if [[ "$claude_parents" != *"$nl$pane_pid$nl"* ]]; then
        dead_workers+=("$name")
    fi
done

if (( ${#dead_workers[@]} == 0 )); then
    exit 0
fi

log "=== dead worker processes detected: ${dead_workers[*]} (not judged: ${skipped_provider} non-claude, ${skipped_isolated} isolated) ==="
log "memory_pressure: $(memory_pressure 2>/dev/null | grep 'free percentage' || echo 'unavailable')"

base="$("$AMUX_BIN" url 2>/dev/null || echo "https://localhost:8824")"
curl -sk --max-time 5 -X POST -H 'Content-Type: application/json' \
    -d "{\"level\":\"warn\",\"message\":\"tmux-watchdog: ${#dead_workers[@]} worker(s) have dead Claude processes, restarting: ${dead_workers[*]}\",\"source\":\"tmux-watchdog\"}" \
    "$base/api/log" >/dev/null 2>&1 || true

restarted=0
failed=0
held=0
mkdir -p "$RESTARTS_DIR"
now=$(date +%s)
for name in "${dead_workers[@]}"; do
    tmux_name="amux-${name}"
    # Backoff: a worker that dies again right after each restart (usage limit,
    # bad auth) is held for a human rather than restarted every minute.
    rfile="${RESTARTS_DIR}/${name}"
    recent=$(awk -v now="$now" -v w="$WORKER_RESTART_WINDOW" 'now - $1 < w' "$rfile" 2>/dev/null | wc -l | tr -d ' ')
    if (( recent >= WORKER_RESTART_MAX )); then
        held=$((held + 1))
        if [[ ! -f "${rfile}.held" ]]; then
            touch "${rfile}.held"
            log "HOLD $name: ${recent} restarts in ${WORKER_RESTART_WINDOW}s, not restarting again (verdict=worker_restart_held)"
            curl -sk --max-time 5 -X POST -H 'Content-Type: application/json' \
                -d "{\"level\":\"warn\",\"message\":\"tmux-watchdog: $name died after each of ${recent} restarts; held for a human\",\"source\":\"tmux-watchdog\"}" \
                "$("$AMUX_BIN" url 2>/dev/null || echo "https://localhost:8824")/api/log" >/dev/null 2>&1 || true
        fi
        continue
    fi
    rm -f "${rfile}.held"
    awk -v now="$now" -v w="$WORKER_RESTART_WINDOW" 'now - $1 < w' "$rfile" 2>/dev/null > "${rfile}.tmp"
    echo "$now" >> "${rfile}.tmp"
    mv "${rfile}.tmp" "$rfile"
    # Kill the dead tmux session so start can create a fresh one
    tmux kill-session -t "=${tmux_name}" 2>/dev/null || true
    sleep 1

    if "$AMUX_BIN" start "$name" --detach 2>>"$LOG"; then
        log "restarted $name"
        restarted=$((restarted + 1))
    else
        log "FAILED to restart $name"
        failed=$((failed + 1))
    fi

    # Stagger restarts
    local_stagger="${AMUX_START_ALL_STAGGER:-2}"
    [[ "$local_stagger" != "0" ]] && sleep "$local_stagger"
done

log "=== worker recovery complete: ${restarted} restarted, ${failed} failed, ${held} held ==="
exit 0
