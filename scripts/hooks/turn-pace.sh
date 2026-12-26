#!/bin/sh
# Claude PostToolUse hook: a lower-priority worker waits a little after each step,
# so it spends tokens more slowly. The server decides who and how long
# (crates/amux-server/src/runtime_jobs/turn_pace.rs), writes it every 30 s, and
# installs this file. Anything missing, odd or older than 5 minutes means no wait.
# An isolated worker has no AMUX_SESSION, so no hook of ours acts on it (A9).
[ -n "${AMUX_SESSION:-}" ] || exit 0
f="${AMUX_HOME:-$HOME/.amux}/run/turn-pace/$AMUX_SESSION.step"
[ -f "$f" ] || exit 0
[ -n "$(find "$f" -mmin -5 2>/dev/null)" ] || exit 0
read -r s < "$f" || exit 0
case "$s" in ''|*[!0-9]*) exit 0 ;; esac
[ "$s" -le 60 ] || s=60
sleep "$s"
: > "${f%.step}.waited"   # the pace job warns about a slowed worker that never does this
exit 0
