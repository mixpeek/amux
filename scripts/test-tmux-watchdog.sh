#!/usr/bin/env bash
# Runs scripts/tmux-watchdog.sh against fake tmux/pgrep/ps/amux binaries and a
# fake ~/.amux, and checks what Mode 2 restarts:
#   - a Claude worker whose pane is a bare shell: restarted
#   - a Claude worker with a live claude process: left alone
#   - a codex worker (never has a claude process): left alone
#   - an isolated Claude worker with a bare shell: left alone
#   - a worker that keeps dying: restarted WORKER_RESTART_MAX times, then held
#     with one HOLD line, not restarted every scan
#   - a scan starts the same few processes however many workers there are, and
#     judges nobody when the process list does not answer (MSG-162392)
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
T="$(mktemp -d "${TMPDIR:-/tmp}/watchdog-test.XXXXXX")"
trap 'rm -rf -- "${T:?}"' EXIT
mkdir -p "$T/bin" "$T/home/sessions" "$T/home/logs"
CALLS="$T/calls"
: > "$CALLS"

w() { printf '%s\n' "${@:2}" > "$T/home/sessions/$1.env"; }
w dead     'CC_PROVIDER="claude"'
w alive    'CC_PROVIDER=claude'
w codexer  'CC_PROVIDER="codex"'
w iso      'CC_PROVIDER="claude"' 'CC_ISOLATED="1"'

# Every worker has a tmux session. Pane pids: dead=101 alive=102 codexer=103 iso=104.
cat > "$T/bin/tmux" <<'EOF'
#!/usr/bin/env bash
case "$1" in
  list-sessions) echo "amux-x: 1 windows"; exit 0 ;;
  has-session) exit 0 ;;
  # A second window that is not the active one (109) must not be judged.
  list-panes) printf '%s\n' '0 amux-alive 1 109' '1 amux-dead 1 101' '1 amux-alive 1 102' '1 amux-codexer 1 103' '1 amux-iso 1 104' ;;
  kill-session) echo "kill $3" >> "$CALLS" ;;
esac
EOF
# The process table: alive's claude is wrapped in a shell, as amux starts it.
# The caller's own row is in it, unless $PSDEAD says ps does not answer.
cat > "$T/bin/ps" <<'EOF'
#!/usr/bin/env bash
[[ ! -e "$PSDEAD" ]] || exit 1
case "$*" in *ax*) /bin/ps -axo pid= | sed 's/$/ 1 other/'; printf '%s\n' '101 1 bash' '102 1 bash' '2001 102 /bin/sh -c x' '2002 2001 /usr/local/bin/claude --resume' ;; esac
exit 0
EOF
export PSDEAD="$T/psdead"
cat > "$T/bin/amux" <<'EOF'
#!/usr/bin/env bash
case "$1" in url) echo "https://localhost:1";; start) echo "start $2" >> "$CALLS";; esac
EOF
printf '#!/usr/bin/env bash\nexit 0\n' > "$T/bin/curl"
printf '#!/usr/bin/env bash\nexit 0\n' > "$T/bin/sleep"
printf '#!/usr/bin/env bash\necho "System-wide memory free percentage: 50%%"\n' > "$T/bin/memory_pressure"
chmod +x "$T/bin/"*

run() {
  CALLS="$CALLS" PATH="$T/bin:$PATH" AMUX_WATCHDOG_HOME="$T/home" AMUX_BIN="$T/bin/amux" \
    AMUX_WATCHDOG_WORKER_COOLDOWN=0 AMUX_START_ALL_STAGGER=0 bash "$HERE/tmux-watchdog.sh"
}

fail=0
check() { if eval "$2"; then echo "PASS $1"; else echo "FAIL $1"; fail=1; fi; }
starts() { grep -c "^start $1\$" "$CALLS"; }

touch "$PSDEAD"; run; rm -f "${T:?}/psdead"
check "no worker is judged when the process list does not answer" '[[ ! -s "$CALLS" ]] && grep -q "verdict=watchdog_ps_unread measured=false" "$T/home/logs/tmux-watchdog.log"'
run
check "a Claude worker with a bare shell is restarted" '[[ $(starts dead) == 1 ]]'
check "a Claude worker with a live claude is left alone" '[[ $(starts alive) == 0 ]]'
check "a codex worker is not judged by the claude check" '[[ $(starts codexer) == 0 ]]'
check "an isolated worker is left to its owner" '[[ $(starts iso) == 0 ]]'
check "the detection line names what was not judged" 'grep -q "not judged: 1 non-claude, 1 isolated" "$T/home/logs/tmux-watchdog.log"'

run; run; run; run
check "a worker that keeps dying is restarted 3 times, then held" '[[ $(starts dead) == 3 ]]'
check "the hold is logged once, not every scan" '[[ $(grep -c "HOLD dead:" "$T/home/logs/tmux-watchdog.log") == 1 ]]'

# A scan's cost does not grow with the fleet (2026-12-22): it asked about each
# worker with its own grep, sed, tmux, pgrep and ps, 1,311 processes a scan.
# In its own home, so nothing here has to be taken out of the one above.
B="$T/big"; mkdir -p "$B/sessions" "$B/logs" "$T/shim"; : > "$T/started"
for i in $(seq 1 30); do
  printf 'CC_PROVIDER="claude"\nCC_ARCHIVED="1"\n' > "$B/sessions/quiet$i.env"
  printf 'CC_PROVIDER="claude"\n' > "$B/sessions/live$i.env"
done
for n in tmux ps pgrep grep sed awk basename head tail cat date; do
  real="$(PATH="$T/bin:$PATH" command -v "$n")"
  printf '#!/bin/sh\necho %s >> "%s"\nexec "%s" "$@"\n' "$n" "$T/started" "$real" > "$T/shim/$n"
done
chmod +x "$T/shim/"*
CALLS="$CALLS" PATH="$T/shim:$T/bin:$PATH" AMUX_WATCHDOG_HOME="$B" AMUX_BIN="$T/bin/amux" \
  AMUX_WATCHDOG_WORKER_COOLDOWN=0 AMUX_START_ALL_STAGGER=0 bash "$HERE/tmux-watchdog.sh"
started=$(wc -l < "$T/started" | tr -d ' ')
check "a scan over 60 workers starts at most 20 processes (it started $started)" '(( started > 0 && started <= 20 ))'

# A REPLACED server (2026-10-29): tmux crashed and another process started a
# new one before the next scan, so list-sessions answered and Mode 1 never ran.
# A changed server pid recovers the fleet once; an unchanged one does not.
cat > "$T/bin/tmux" <<'EOF'
#!/usr/bin/env bash
case "$1" in
  list-sessions) echo "amux-x: 1 windows"; exit 0 ;;
  display-message) cat "$PIDF" ;;
  has-session) exit 0 ;;
  list-panes) echo '1 amux-alive 1 102' ;;
esac
EOF
cat > "$T/bin/amux" <<'EOF'
#!/usr/bin/env bash
case "$1" in url) echo "https://localhost:1";; start-all) echo "start-all" >> "$CALLS";; start) echo "start $2" >> "$CALLS";; esac
EOF
chmod +x "$T/bin/tmux" "$T/bin/amux"
export PIDF="$T/pid"
: > "$CALLS"; rm -f "$T/home/tmux-watchdog-server-pid"
echo 500 > "$PIDF"; run
check "the first scan only records the server's pid" '[[ $(grep -c "^start-all$" "$CALLS") == 0 ]]'
run
check "the same pid does not recover" '[[ $(grep -c "^start-all$" "$CALLS") == 0 ]]'
echo 501 > "$PIDF"; run
check "a replaced server recovers the fleet" '[[ $(grep -c "^start-all$" "$CALLS") == 1 ]]'
check "the replacement is logged with both pids" 'grep -q "tmux server was REPLACED (pid 500 -> 501)" "$T/home/logs/tmux-watchdog.log"'
run
check "it recovers once, not every scan" '[[ $(grep -c "^start-all$" "$CALLS") == 1 ]]'

# A DEAD server that Mode 1 restarts is recovered once. The server it starts
# has a new pid, and the next scan must not read that as a replacement.
cat > "$T/bin/tmux" <<'EOF'
#!/usr/bin/env bash
case "$1" in
  list-sessions) [[ -f "$UP" ]] || exit 1; echo "keepalive: 1 windows" ;;
  new-session) touch "$UP"; echo 777 > "$PIDF" ;;
  display-message) [[ -f "$UP" ]] && cat "$PIDF" ;;
  has-session) exit 0 ;;
  list-panes) echo '1 amux-alive 1 102' ;;
esac
EOF
chmod +x "$T/bin/tmux"
export UP="$T/up"
: > "$CALLS"; rm -f "$UP" "$T/home/tmux-watchdog-last-recovery"
echo 501 > "$T/home/tmux-watchdog-server-pid"
run
check "a dead server is recovered" '[[ $(grep -c "^start-all$" "$CALLS") == 1 ]]'
run
check "the server Mode 1 started is not read as a replacement" '[[ $(grep -c "^start-all$" "$CALLS") == 1 ]]'

# A server that is ALIVE but silent is never replaced (2026-12-21), against a
# real tmux on a private socket: the failure is in how tmux treats its socket.
REAL="$(PATH="${PATH//$T\/bin:/}" command -v tmux || true)"
if [[ -z "$REAL" ]]; then
  echo "FAIL no real tmux on PATH; the live-server checks did not run"; fail=1
else
  SOCK="$T/s"; rt() { env -u TMUX "$REAL" -S "$SOCK" "$@"; }
  printf '#!/usr/bin/env bash\n[[ -f "%s" ]] && [[ "$1" == list-sessions ]] && exit 1\nexec env -u TMUX "%s" -S "%s" "$@"\n' "$T/silent" "$REAL" "$SOCK" > "$T/bin/tmux"
  rm -f "${T:?}/bin/ps" "${T:?}/bin/sleep"
  rm -f "$T/home/tmux-watchdog-server-pid" "$T/home/tmux-watchdog-last-recovery" "$T/home/sessions/"*.env
  LOGF="$T/home/logs/tmux-watchdog.log"
  rt new-session -d -s fleet 'exec sleep 300'; ONE=$(rt display-message -p '#{pid}'); TWO=""
  trap 'kill "$ONE" ${TWO:+"$TWO"} 2>/dev/null; rm -rf -- "${T:?}"' EXIT
  run; : > "$CALLS"
  touch "$T/silent"; run; rm -f "$T/silent"
  check "one unanswered scan starts no second server" '[[ $(rt display-message -p "#{pid}") == "$ONE" && ! -s "$CALLS" ]]'
  check "it is logged as unanswered" 'grep -q "verdict=tmux_server_unanswered" "$LOGF"'
  mv "$SOCK" "$T/lost"; run; run; run
  check "a lost socket is remade and the fleet's sessions are back" '[[ $(rt list-sessions -F "#{session_name}" 2>/dev/null) == fleet ]]'
  check "no worker was started for it" '[[ ! -s "$CALLS" ]] && grep -q "verdict=tmux_server_reconnected" "$LOGF"'
  mv "$SOCK" "$T/lost2"; rt new-session -d -s intruder 'exec sleep 300'; TWO=$(rt display-message -p '#{pid}')
  run
  check "a live server whose socket was taken gets it back" '[[ "$TWO" != "$ONE" && $(rt display-message -p "#{pid}") == "$ONE" ]]'
  check "the fleet is not started twice" '[[ ! -s "$CALLS" ]] && grep -q "verdict=tmux_server_socket_taken_back" "$LOGF"'
  w fresh 'CC_PROVIDER="claude"'; rt new-session -d -s amux-fresh 'exec sleep 300'
  run
  check "a worker still starting is not killed" '[[ $(starts fresh) == 0 ]] && rt has-session -t =amux-fresh'
  AMUX_WATCHDOG_START_GRACE=0 run
  check "past the grace a worker with no claude is restarted" '[[ $(starts fresh) == 1 ]]'
  kill "$ONE" "$TWO"; while kill -0 "$ONE" 2>/dev/null; do sleep 0.1; done
  rm -f "$T/home/tmux-watchdog-last-recovery"; : > "$CALLS"; run; ONE=$(rt display-message -p '#{pid}')
  check "a server that really died is still recovered" '[[ $(grep -c "^start-all$" "$CALLS") == 1 ]]'
fi

echo "kill/start calls:"; sed 's/^/  /' "$CALLS"
if (( fail )); then echo "test-tmux-watchdog: FAILED"; exit 1; fi
echo "test-tmux-watchdog: all 25 checks passed"
