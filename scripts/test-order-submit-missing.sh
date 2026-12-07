#!/usr/bin/env bash
# AF-1617: `amux order --auto-submit` that filled the form but did not submit
# returned 1 with no word about why (the function ended on `[[ ... ]] && echo`).
# Stubs the server reply; no vault, no browser.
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

reply='{"ok":true,"filled":["number","exp"],"submit":{"submitted":false,"reason":"no submit button found in the payment frame","where":"js.stripe.com"}}'
cmd_order --amount 25 --merchant M --purpose p --url https://x.test --auto-submit >"$TMP/o" 2>"$TMP/e"; rc=$?
ok "a fill with no submit returns 1" '[ "$rc" = 1 ]'
ok "and says why, with a verdict" 'grep -q "filled but NOT submitted: no submit button found in the payment frame (verdict=order_submit_missing)" "$TMP/e"'

reply='{"ok":true,"filled":["number"],"submit":{"submitted":true,"where":"js.stripe.com"}}'
cmd_order --amount 25 --merchant M --purpose p --url https://x.test --auto-submit >"$TMP/o" 2>"$TMP/e"; rc=$?
ok "a submitted order returns 0 and says so" '[ "$rc" = 0 ] && grep -q "^order submitted$" "$TMP/o"'

reply='{"ok":true,"filled":["number"]}'
cmd_order --amount 25 --merchant M --purpose p --url https://x.test >"$TMP/o" 2>"$TMP/e"; rc=$?
ok "a fill without --auto-submit returns 0" '[ "$rc" = 0 ] && ! grep -q "NOT submitted" "$TMP/e"'

reply='{"ok":true,"filled":["number"],"submit":{"submitted":true,"where":"js.stripe.com","errors":["Your address is incomplete."]}}'
cmd_order --amount 25 --merchant M --purpose p --url https://x.test --auto-submit >"$TMP/o" 2>"$TMP/e"; rc=$?
ok "a click the form refused returns 1 and quotes the form" '[ "$rc" = 1 ] && grep -q "payment form shows: Your address is incomplete. (verdict=order_submit_rejected)" "$TMP/e" && ! grep -q "^order submitted$" "$TMP/o"'

echo "VERDICT: $([[ $fail -eq 0 ]] && echo PASS || echo FAIL) ($pass passed, $fail failed)"
[[ $fail -eq 0 ]]
