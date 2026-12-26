#!/usr/bin/env bash
# `amux browser for` on a device-bound site (google.com): the profile's synced
# cookies never count as a login there (mxp-brand-a-day, 12-07), so it says to
# expect a sign-in page and who signs in. It pointed at the owner's Chrome over CDP
# until 0d94ed73f (12-25) took CDP out of the ladder. Stubs the server reply.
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
ok "a device-bound site starts in the profile, and says to expect a sign-in page" 'grep -q "start it: amux browser route start .*https://drive.google.com.*ethan.*expect a sign-in page.*verdict=browser_for_session_bound" "$TMP/e"'
ok "it says who signs in, how often and where" 'grep -q "the owner signs in there once, in the dashboard Browser tab" "$TMP/e"'
ok "its cookies are not called a login" 'grep -q "cookie evidence does not mean signed in" "$TMP/e"'
ok "and it does not send a worker to CDP" '! grep -qi "cdp" "$TMP/e"'

reply='{"profile":"ethan","site":"github.com","signed_in":true,"why":"cookies","selection":{}}'
(cmd_browser for https://github.com) >"$TMP/o" 2>"$TMP/e"
ok "an ordinary site still says route start" 'grep -q "start it: amux browser route start" "$TMP/e" && ! grep -qi "cdp\|expect a sign-in page" "$TMP/e"'

echo "VERDICT: $([[ $fail -eq 0 ]] && echo PASS || echo FAIL) ($pass passed, $fail failed)"
[[ $fail -eq 0 ]]
