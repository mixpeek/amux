#!/usr/bin/env bash
# amux-consulting-ops, 2026-12-23: Chrome restarted and came back sharing another
# profile, and `amux cdp list` did not say so; pages in a worker's minimized
# window stalled. This checks that list names the profile and says when it
# changed, and that a worker's own tabs keep focus while others are left alone.
#
# Needs full Chromium (headless): the headless shell reports every tab focused,
# so it cannot tell the two apart. Never the owner's Chrome. Exit 0 = all pass.
set -euo pipefail
cd "$(dirname "$0")/.."
PASS=0; FAIL=0
CHROME=$(ls "$HOME"/Library/Caches/ms-playwright/chromium-*/*/*.app/Contents/MacOS/* \
  "$HOME"/.cache/ms-playwright/chromium-*/chrome-linux*/chrome 2>/dev/null | tail -1) || true
if [ -z "$CHROME" ]; then
  [ "${AMUX_REQUIRE_CHROMIUM:-}" = 1 ] && { echo "FAIL: no full Playwright Chromium, and AMUX_REQUIRE_CHROMIUM=1"; exit 1; }
  echo "SKIP: no full Playwright Chromium on this machine"; echo "  population: 0 cells (unmeasured)"; exit 0
fi
TMP=$(mktemp -d); CH_PID=""; WEB_PID=""
# Chromium has ignored TERM on a loaded Mac and held this test for 23 minutes.
stop() {
  [ -n "$1" ] || return 0
  kill "$1" 2>/dev/null || true
  for _ in $(seq 1 50); do kill -0 "$1" 2>/dev/null || break; sleep 0.2; done
  kill -KILL "$1" 2>/dev/null || true
  wait "$1" 2>/dev/null || true
}
cleanup() { local rc=$?; set +e; stop "$CH_PID"; stop "$WEB_PID"; rm -rf "$TMP" 2>/dev/null || { sleep 1; rm -rf "$TMP" 2>/dev/null; }; exit "$rc"; }
trap cleanup EXIT
launch() { # <profile dir>: Chromium on its own data dir, its port file written by itself
  # The mock keychain, as Playwright does: with the Mac's own, Chromium waited on it
  # and loaded no page at all (2026-12-23), and it can prompt on the owner's screen.
  rm -f "$TMP/data/DevToolsActivePort"
  "$CHROME" --headless=new --no-sandbox --use-mock-keychain --password-store=basic --remote-debugging-port=0 --user-data-dir="$TMP/data" --profile-directory="$1" --no-first-run about:blank >"$TMP/chrome.log" 2>&1 &
  CH_PID=$!
  for _ in $(seq 1 300); do [ -s "$TMP/data/DevToolsActivePort" ] && return 0; sleep 0.1; done
  echo "FAIL: Chromium wrote no port file within 30 s"; tail -5 "$TMP/chrome.log"; exit 1
}
cat > "$TMP/srv.mjs" <<'JS'
import http from 'node:http';
const s = http.createServer((q, r) => { r.writeHead(200, { 'content-type': q.method === 'POST' ? 'application/json' : 'text/html' }); r.end(q.method === 'POST' ? '{"ok":true}' : '<title>t</title>hi'); });
s.listen(0, '127.0.0.1', () => console.log(s.address().port));
JS
node "$TMP/srv.mjs" > "$TMP/web.port" & WEB_PID=$!
for _ in $(seq 1 50); do [ -s "$TMP/web.port" ] && break; sleep 0.1; done
WEB="http://127.0.0.1:$(head -1 "$TMP/web.port")/"
mkdir -p "$TMP/bin"; printf '#!/bin/sh\n[ "$1" = url ] && echo "%s"\n' "${WEB%/}" > "$TMP/bin/amux"; chmod +x "$TMP/bin/amux"
# This Chromium stands in for the owner's Chrome, where a worker needs the owner's message.
cdp() { AMUX_CDP_REASON="MSG-1: a test of the owner Chrome" PATH="$TMP/bin:$PATH" XDG_RUNTIME_DIR="$TMP/run" CDP_PORT= AMUX_PROFILE= CDP_PORT_FILE="$TMP/data/DevToolsActivePort" CDP_NO_RELAY=1 CDP_PROFILE_SYNC=0 AMUX_URL="${WEB%/}" AMUX_SESSION="$1" node skills/chrome-cdp/scripts/cdp.mjs "${@:2}"; }
check() { if [ "$2" = 0 ]; then PASS=$((PASS+1)); echo "  ok    $1"; else FAIL=$((FAIL+1)); echo "  FAIL  $1  ($3)"; fi; }

launch Default
cdp w1 list > "$TMP/out" 2> "$TMP/err" || true
grep -q 'Chrome profile: ".*" (Default' "$TMP/err" && r=0 || r=1; check "list names the profile" $r "$(cat "$TMP/err")"
grep -q 'Chrome profile' "$TMP/out" && r=1 || r=0; check "on stderr, so the list itself still parses" $r "$(cat "$TMP/out")"
grep -q 'chrome://version' "$TMP/run/cdp/pages.json" && r=1 || r=0; check "the page it asked is not left in the list" $r "$(cat "$TMP/run/cdp/pages.json")"
a=$(cat "$TMP/run/cdp/chrome-profile.json"); cdp w1 list >/dev/null 2>"$TMP/err" || true
[ "$a" = "$(cat "$TMP/run/cdp/chrome-profile.json")" ] && grep -q '(Default' "$TMP/err" && r=0 || r=1; check "asked once per launch, then remembered" $r "$(cat "$TMP/err")"

own=$(cdp "" open "$WEB" --no-wait 2>/dev/null | awk '{print $4}') || true
mine=$(cdp w1 open "$WEB" 2>/dev/null | awk '{print $4}') || true
cdp "" open "${WEB}front" --no-wait >/dev/null 2>&1 || true   # something else is in front now
foc=$(cdp w1 eval "$mine" 'document.hasFocus()' 2>&1) || true
[ "$foc" = true ] && r=0 || r=1; check "a worker's own tab keeps focus behind another" $r "$foc"
foc=$(cdp w1 eval "$own" 'document.hasFocus()' 2>&1) || true
[ "$foc" = false ] && r=0 || r=1; check "a tab the worker did not open is left alone" $r "$foc"
cdp w1 nav "$own" "$WEB" >/dev/null 2>&1 || true
foc=$(cdp w1 eval "$own" 'document.hasFocus()' 2>&1) || true
[ "$foc" = true ] && r=0 || r=1; check "until the worker navigates it" $r "$foc"
cdp w1 stop >/dev/null 2>&1 || true

stop "$CH_PID"; CH_PID=""; launch "Profile 7"
cdp w1 list >/dev/null 2>"$TMP/err" || true
grep -q '(Profile 7' "$TMP/err" && grep -q 'verdict=cdp_chrome_profile_changed: it was ".*" (Default' "$TMP/err" && r=0 || r=1; check "after a restart into another profile, list says it changed" $r "$(cat "$TMP/err")"

echo "cdp chrome profile: $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ]
