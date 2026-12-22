#!/usr/bin/env bash
# `amux start-all` with one worker whose folder was deleted. cmd_start reports
# that with `die` (exit 1), which ended the whole loop: after a reboot on
# 2026-12-14, 11 of 87 workers came up and the other 76 were never tried or
# counted, because one merged branch's worktree was gone.
#
# Runs the real CLI against a PRIVATE tmux server and a throwaway CC_HOME, with
# a stub `claude` that just sleeps, so no real worker is touched.
#
#   a (good), b (folder gone), c (good)
#   d (stopped by amux for being idle)
#   -> a and c run, b is named as failed, d stays stopped, rc=1
# plus a negative control: the CLI without the subshell never reaches c.
set -euo pipefail
cd "$(dirname "$0")/.." || exit 1
AMUX_BIN="${AMUX_BIN:-./amux}"
command -v tmux >/dev/null || { echo "tmux is required for this test" >&2; exit 1; }
PASS=0; FAIL=0
ok()  { echo "  ok   $1"; PASS=$((PASS+1)); }
bad() { echo "  FAIL $1"; [ -n "${2:-}" ] && echo "       $2"; FAIL=$((FAIL+1)); }

WORK=$(mktemp -d)
export TMUX_TMPDIR="$WORK/tmux"
unset TMUX TMUX_PANE
SOCK="$TMUX_TMPDIR/tmux-$(id -u)/default"
mkdir -p "$TMUX_TMPDIR"; mkdir -m 700 "${SOCK%/*}"
t() { tmux -S "$SOCK" "$@"; }
cleanup() { t kill-server >/dev/null 2>&1 || true; rm -rf "$WORK"; }
trap cleanup EXIT

CC="$WORK/home/.amux"
mkdir -p "$CC/sessions" "$WORK/a" "$WORK/c" "$WORK/bin"
for n in a b c; do
  printf 'CC_DIR="%s"\nCC_PROVIDER="claude"\n' "$WORK/$n" > "$CC/sessions/$n.env"
done
# d was stopped by amux for being idle: a boot leaves it stopped.
mkdir -p "$WORK/d"; printf 'CC_DIR="%s"\nCC_PROVIDER="claude"\n' "$WORK/d" > "$CC/sessions/d.env"
printf '{"idle_stopped_at":1796800000,"cc_conversation_id":"x"}' > "$CC/sessions/d.meta.json"
printf '#!/usr/bin/env bash\nexec sleep 300\n' > "$WORK/bin/claude"
chmod +x "$WORK/bin/claude"

# AMUX_API names a port nothing listens on, so no launch reaches a live server.
run_all() {
  t kill-server >/dev/null 2>&1 || true
  RC=0
  env -u AMUX_URL -u AMUX_HOME AMUX_API=https://127.0.0.1:9 PATH="$WORK/bin:$PATH" \
    HOME="$WORK/home" CC_HOME="$CC" AMUX_SESSION=t AMUX_WORKER=t AMUX_START_ALL_STAGGER=0 \
    bash "$1" start-all >"$WORK/out" 2>&1 || RC=$?
  OUT=$(cat "$WORK/out")
}
up() { t has-session -t "=amux-$1" 2>/dev/null; }

run_all "$AMUX_BIN"
if up a && up c; then ok "the workers on both sides of the bad one start"
else bad "a worker with a good folder did not start" "$OUT"; fi
if up b; then bad "b started without its folder"; else ok "the bad worker does not start"; fi
if grep -q "2 started.*1 failed" <<<"$OUT" && grep -q "failed:.* b$" <<<"$OUT"; then
  ok "the summary counts it and names it"
else bad "the summary is missing or wrong" "$OUT"; fi
if ! up d && grep -q "1 idle (left stopped)" <<<"$OUT"; then ok "the idle-stopped worker stays stopped and is counted"
else bad "the idle-stopped worker was started or not counted" "$OUT"; fi
if [ "$RC" -eq 1 ]; then ok "rc=1 reports the failure"; else bad "rc=$RC, want 1"; fi

# Negative control: without the subshell the same fleet stops at b.
sed 's/if ( cmd_start "\$name" --detach ); then/if cmd_start "$name" --detach; then/' "$AMUX_BIN" > "$WORK/amux-old"
if cmp -s "$AMUX_BIN" "$WORK/amux-old"; then bad "control: the subshell line was not found"
else
  run_all "$WORK/amux-old"
  if up a && ! up c && ! grep -q "start-all:" <<<"$OUT"; then ok "control: without the subshell, c is never tried"
  else bad "control: the old loop did not reproduce the bug" "$OUT"; fi
fi

echo "passed=$PASS failed=$FAIL"
[ "$FAIL" -eq 0 ]
