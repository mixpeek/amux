#!/usr/bin/env bash
# GitHub #469: `amux cdp open` waits for the page to load, a worker's tabs are
# recorded and `close-mine` closes them, and a tab id dropped from the shared
# page cache by another caller is found again instead of "No target matching".
#
# Runs cdp.mjs against a headless Chromium on its own port with its own runtime
# dir, never the owner's Chrome. Exit 0 = all pass, 1 = a failure.
set -euo pipefail
cd "$(dirname "$0")/.."
PASS=0; FAIL=0
TMP=$(mktemp -d)
CHROME=$(ls -d "$HOME"/Library/Caches/ms-playwright/chromium_headless_shell-*/*/chrome-headless-shell \
  "$HOME"/.cache/ms-playwright/chromium_headless_shell-*/*/chrome-headless-shell \
  "$HOME"/.cache/ms-playwright/chromium_headless_shell-*/*/headless_shell 2>/dev/null | tail -1) || true
if [ -z "$CHROME" ]; then
  # CI installs the shell first and sets this, so a missing browser is a failure there.
  [ "${AMUX_REQUIRE_CHROMIUM:-}" = 1 ] && { echo "FAIL: no Playwright headless Chromium, and AMUX_REQUIRE_CHROMIUM=1"; exit 1; }
  echo "SKIP: no Playwright headless Chromium on this machine"
  echo "  population: 0 cells (unmeasured)"
  exit 0
fi
PORT=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')
# --no-sandbox: Ubuntu's CI runners refuse Chromium's user-namespace sandbox,
# and Chromium then exits before it opens the port (checks red 11-30). This
# drives a local test page only, never the owner's Chrome.
"$CHROME" --headless --no-sandbox --disable-popup-blocking --remote-debugging-port="$PORT" --user-data-dir="$TMP/profile" about:blank >"$TMP/chrome.log" 2>&1 &
CH_PID=$!
# Cleanup must never change the verdict. The run's own status is kept and
# re-raised: under set -e any failing command in an EXIT trap becomes the
# script's status. A failed kill did that on main's checks 11-30, and a failed
# rm did it on PR 516 twice (12-04): Chromium was still writing its profile
# under $TMP when rm ran, so "9 passed, 0 failed" exited 1. Wait for the
# processes to go, and say so when the scratch dir still cannot be removed.
cleanup() {
  local rc=$?
  set +e
  kill "$CH_PID" ${WEB_PID:+"$WEB_PID"} 2>/dev/null
  wait "$CH_PID" ${WEB_PID:+"$WEB_PID"} 2>/dev/null
  rm -rf "$TMP" 2>/dev/null || { sleep 1; rm -rf "$TMP" 2>/dev/null; } \
    || echo "warn: could not remove $TMP after the run (verdict=cdp_test_cleanup_incomplete); the result above stands" >&2
  exit "$rc"
}
trap cleanup EXIT
up=0
for _ in $(seq 1 200); do curl -s "http://127.0.0.1:$PORT/json/version" >/dev/null && { up=1; break; }; sleep 0.1; done
if [ "$up" != 1 ]; then
  # One named failure beats nine that all say "no target": every case below
  # needs the browser.
  echo "FAIL: headless Chromium did not open port $PORT within 20 s"
  sed 's/^/  chrome: /' "$TMP/chrome.log" | tail -20
  echo "cdp worker tabs: 0 passed, 1 failed"
  exit 1
fi

# A page whose load event fires 1.5 s after the document arrives.
cat > "$TMP/slow.html" <<'HTML'
<html><body>slow<img src="http://127.0.0.1:PORT2/img"></body></html>
HTML
cat > "$TMP/srv.mjs" <<'JS'
import http from 'node:http';
import { readFileSync } from 'node:fs';
const page = readFileSync(process.argv[2], 'utf8');
let asked = 0, images = 0;
const srv = http.createServer((req, res) => {
  // amux's outbound hold (cdp.mjs asks it before eval and type): these pages
  // are not a messaging site, so it lets every write through, and counts them.
  if (req.method === 'POST' && req.url === '/api/outbound/check') { asked++; res.writeHead(200, {'content-type': 'application/json'}); return res.end('{"ok":true}'); }
  if (req.url === '/asked') { res.writeHead(200); return res.end(String(asked)); }
  if (req.url === '/img') return setTimeout(() => { images++; res.writeHead(200, {'content-type': 'image/gif'}); res.end(); }, 1500);
  if (req.url === '/images') { res.writeHead(200); return res.end(String(images)); }
  if (req.url === '/hang') { res.writeHead(200, {'content-type': 'text/html'}); return res.end(`<img src="http://127.0.0.1:${srv.address().port}/never">`); }
  if (req.url === '/never') return; // accepted, never answered
  res.writeHead(200, {'content-type': 'text/html'}); res.end(page.replace('PORT2', String(srv.address().port)));
});
srv.listen(0, '127.0.0.1', () => console.log(srv.address().port));
JS
node "$TMP/srv.mjs" "$TMP/slow.html" > "$TMP/web.port" &
WEB_PID=$!
# The cleanup trap set above also stops this server (it reads WEB_PID).
for _ in $(seq 1 50); do [ -s "$TMP/web.port" ] && break; sleep 0.1; done
WEB="http://127.0.0.1:$(head -1 "$TMP/web.port")/"
# cdp.mjs finds amux with `amux url`, which on a Mac with amux installed is the
# live server. A stand-in amux on PATH sends it to this server instead, the
# same on every machine and in CI.
mkdir -p "$TMP/bin"
printf '#!/bin/sh\n[ "$1" = url ] && echo "%s"\n' "${WEB%/}" > "$TMP/bin/amux"; chmod +x "$TMP/bin/amux"

cdp() { PATH="$TMP/bin:$PATH" XDG_RUNTIME_DIR="$TMP/run" CDP_PORT="$PORT" CDP_NO_RELAY=1 AMUX_URL="${WEB%/}" AMUX_SESSION="$1" node skills/chrome-cdp/scripts/cdp.mjs "${@:2}"; }
check() { if [ "$2" = 0 ]; then PASS=$((PASS+1)); echo "  ok    $1"; else FAIL=$((FAIL+1)); echo "  FAIL  $1  ($3)"; fi; }

out=$(cdp w1 open "$WEB" 2>"$TMP/err1") || true; t1=$(echo "$out" | awk '{print $4}')
# The page's load event waits for an image this server holds back, so ask the
# server. The tool's own "loaded in" starts after the tab exists: a slow runner
# was 1.2 s into the load by then, and 316 ms read as "returned early".
images=$(curl -s --max-time 5 "${WEB}images")
echo "$out" | grep -q "loaded in" && [ "$images" = 1 ] && r=0 || r=1; check "open returns after the load event, not before" $r "$out"
state=$(cdp w1 eval "$t1" 'document.readyState' 2>&1) || true
[ "$state" = complete ] && r=0 || r=1; check "the page is loaded when open returns" $r "$state"
start=$(date +%s)
hung=$(CDP_OPEN_LOAD_TIMEOUT_MS=1500 cdp w1 open "${WEB}hang" 2>&1) || true
[ $(( $(date +%s) - start )) -lt 20 ] && echo "$hung" | grep -q "did not finish loading within" && r=0 || r=1; check "a page that never loads times out instead of hanging" $r "$hung"
cdp w1 open "$WEB" --no-wait >/dev/null 2>&1 || true
t3=$(cdp w2 open about:blank 2>/dev/null | awk '{print $4}') || true
# Another caller rewrites the shared cache without w1's first tab.
python3 -c "import json,sys; p=sys.argv[1]; d=json.load(open(p)); json.dump([x for x in d if not x['targetId'].startswith(sys.argv[2])], open(p,'w'))" "$TMP/run/cdp/port-$PORT/pages.json" "$t1"
got=$(cdp w1 eval "$t1" '1+1' 2>"$TMP/err2") || true
[ "$got" = 2 ] && r=0 || r=1; check "a tab dropped from the shared cache is found again" $r "$got $(cat "$TMP/err2")"
grep -q "cdp_page_cache_refreshed" "$TMP/err2" && r=0 || r=1; check "and says the cache was refreshed" $r "$(cat "$TMP/err2")"
closed=$(cdp w1 close-mine 2>"$TMP/err3") || true
echo "$closed" | grep -q "Closed 3 tab" && r=0 || r=1; check "close-mine closes the worker's three tabs" $r "$closed"
grep -q "verdict=cdp_tabs_closed worker=w1 closed=3" "$TMP/err3" && r=0 || r=1; check "and logs cdp_tabs_closed" $r "$(cat "$TMP/err3")"
cdp w2 eval "$t3" '1' >/dev/null 2>&1 && r=0 || r=1; check "another worker's tab stays open" $r "w2 tab closed"
gone=$(cdp w1 eval "$t1" '1' 2>&1) || true
echo "$gone" | grep -q "is not open in Chrome any more" && r=0 || r=1; check "a closed tab is named as gone" $r "$gone"
asked=$(curl -s "${WEB}asked"); [ "${asked:-0}" -gt 0 ] && r=0 || r=1; check "the writes asked this test's outbound hold, not a live amux" $r "asked=$asked"

# AF-1947: a sign-in popup the worker's tab opened is a target it never
# recorded; close-mine used to leave it open, where it looked like the owner's.
t4=$(cdp w3 open "$WEB" 2>/dev/null | awk '{print $4}') || true
cdp w3 eval "$t4" "window.open('${WEB}?popup', 'login', 'popup'); 1" >/dev/null 2>&1 || true
sleep 1
popups=$(curl -s "http://127.0.0.1:$PORT/json/list" | python3 -c 'import json,sys; print(sum(1 for t in json.load(sys.stdin) if t["type"]=="page" and "popup" in t["url"]))')
closed=$(cdp w3 close-mine 2>"$TMP/err4") || true
after=$(curl -s "http://127.0.0.1:$PORT/json/list" | python3 -c 'import json,sys; print(sum(1 for t in json.load(sys.stdin) if t["type"]=="page" and "popup" in t["url"]))')
[ "$popups" = 1 ] && [ "$after" = 0 ] && echo "$closed" | grep -q "Closed 2 tab" && r=0 || r=1
check "close-mine also closes a popup the worker's tab opened" $r "popups before=$popups after=$after: $closed $(cat "$TMP/err4")"
cdp w2 eval "$t3" '1' >/dev/null 2>&1 && r=0 || r=1; check "and still leaves another worker's tab" $r "w2 tab closed"

echo "cdp worker tabs: $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ]
