#!/usr/bin/env bash
# A renamed worker keeps its old AMUX_SESSION and AMUX_WORKER until it restarts.
# The CLI corrects AMUX_SESSION from the pane name; AMUX_WORKER, which sends put
# in X-Amux-Worker and the server reads first, stayed stale, so the renamed
# worker sent as a name with no groups (contosolabs-tenant, 2026-12-23).
# Runs the real CLI with a stub tmux that names the pane, and a throwaway CC_HOME.
set -euo pipefail
cd "$(dirname "$0")/.." || exit 1
AMUX_BIN="${AMUX_TEST_CLI:-./amux}"   # not AMUX_BIN: a worker env points that at the installed copy
PASS=0; FAIL=0
ok()  { echo "  ok   $1"; PASS=$((PASS+1)); }
bad() { echo "  FAIL $1"; [ -n "${2:-}" ] && echo "       $2"; FAIL=$((FAIL+1)); }
WORK=$(mktemp -d); trap 'rm -rf "$WORK"' EXIT
CC="$WORK/home/.amux"; mkdir -p "$CC/sessions" "$WORK/bin"
: > "$CC/sessions/new-name.env"; : > "$CC/sessions/other.env"
printf '#!/usr/bin/env bash\n[[ "$1" == display-message ]] && echo amux-new-name\nexit 0\n' > "$WORK/bin/tmux"; chmod +x "$WORK/bin/tmux"
who() { env -u AMUX_URL AMUX_API=https://127.0.0.1:9 PATH="$WORK/bin:$PATH" HOME="$WORK/home" CC_HOME="$CC" \
  TMUX=/x,1,0 TMUX_PANE=%1 AMUX_SESSION="$1" AMUX_WORKER="$2" bash "$AMUX_BIN" whoami 2>&1; }

out=$(who old-name old-name)
grep -q 'AMUX_SESSION : new-name' <<<"$out" && ok "a renamed AMUX_SESSION reads the pane's name" || bad "AMUX_SESSION not corrected" "$out"
grep -q 'AMUX_WORKER  : new-name (corrected from old-name' <<<"$out" && ok "a renamed AMUX_WORKER reads the pane's name too" || bad "AMUX_WORKER not corrected" "$out"
out=$(who new-name other)
grep -q 'AMUX_WORKER  : other$' <<<"$out" && ok "a worker name that has a session file is left alone" || bad "an existing AMUX_WORKER was overwritten" "$out"
echo "$PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
