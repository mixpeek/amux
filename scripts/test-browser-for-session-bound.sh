#!/usr/bin/env bash
# `amux browser for` on a device-bound site (google.com) points at the owner's
# Chrome, not at route start on a profile whose synced cookies never count
# (mxp-brand-a-day, 12-07). Stubs the server reply.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
# shellcheck source=/dev/null
source "$ROOT/amux"
set +e
pass=0; fail=0
ok() { if eval "$2"; then echo "  PASS  $1"; pass=$((pass+1)); else echo "  FAIL  $1"; fail=$((fail+1)); fi; }
TMP=$(mktemp -d); trap 'rm -rf "$TMP"' EXIT
AMUX_API=http://stub.invalid
reply=""
_curl() { printf '%s' "$reply"; }

reply='{"profile":"ethan","site":"google.com","session_bound":true,"signed_in":false,"why":"device-bound","selection":{}}'
(cmd_browser for https://drive.google.com) >"$TMP/o" 2>"$TMP/e"
ok "a device-bound site says start it with amux cdp open" 'grep -q "start it: amux cdp open https://drive.google.com .*verdict=browser_for_session_bound" "$TMP/e"'
ok "and does not offer route start" '! grep -q "route start" "$TMP/e" || grep -q "route start on ethan stops at the sign-in page" "$TMP/e"'
ok "it names the OAuth state-cookie step" 'grep -q "Network.setCookie" "$TMP/e"'

reply='{"profile":"ethan","site":"github.com","signed_in":true,"why":"cookies","selection":{}}'
(cmd_browser for https://github.com) >"$TMP/o" 2>"$TMP/e"
ok "an ordinary site still says route start" 'grep -q "start it: amux browser route start" "$TMP/e" && ! grep -q "cdp open" "$TMP/e"'

echo "VERDICT: $([[ $fail -eq 0 ]] && echo PASS || echo FAIL) ($pass passed, $fail failed)"
[[ $fail -eq 0 ]]
