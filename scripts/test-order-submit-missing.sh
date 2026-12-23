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
ok "a click from a server without the outcome check returns 0 and says it was not checked" '[ "$rc" = 0 ] && grep -q "^order submitted (this server does not check the page after submit" "$TMP/o"'

# AF-1831: a click is not a payment; only a confirmed page says so.
reply='{"ok":true,"filled":["number"],"submit":{"submitted":true,"outcome":"confirmed","url_after":"https://x.test/thanks","heading":"Thank you"}}'
cmd_order --amount 25 --merchant M --purpose p --url https://x.test --auto-submit >"$TMP/o" 2>"$TMP/e"; rc=$?
ok "a confirmed order returns 0 and names the page" '[ "$rc" = 0 ] && grep -q "^order submitted and confirmed by the page (https://x.test/thanks Thank you)$" "$TMP/o"'

reply='{"ok":true,"filled":["number"],"submit":{"submitted":true,"outcome":"unconfirmed","url_after":"https://x.test/pay"}}'
cmd_order --amount 25 --merchant M --purpose p --url https://x.test --auto-submit >"$TMP/o" 2>"$TMP/e"; rc=$?
ok "an unconfirmed order returns 1, says it is uncertain, and never says it is not paid" '[ "$rc" = 1 ] && grep -q "uncertain: check the merchant before retrying" "$TMP/e" && grep -q "verdict=order_submit_uncertain" "$TMP/e" && ! grep -qi "not paid" "$TMP/e" && ! grep -q "^order submitted" "$TMP/o"'

# MF-5243: an unconfirmed submit says what the checkout showed, verdict last.
reply='{"ok":true,"filled":["number"],"submit":{"submitted":true,"outcome":"unconfirmed","url_after":"https://x.test/pay","button":"Subscribe","testid":"hosted-payment-submit-button","pending":{"submit_buttons":[{"label":"Processing","disabled":true,"busy":true}],"challenges":["newassets.hcaptcha.com/captcha/v1/abc/static/hcaptcha.html"],"dialogs":["Enter the code sent to your phone"]},"fields":[{"name":"phoneNumber","label":"Phone","empty":true}]}}'
cmd_order --amount 25 --merchant M --purpose p --url https://x.test --auto-submit >"$TMP/o" 2>"$TMP/e"; rc=$?
ok "an unconfirmed order names what the checkout was showing" '[ "$rc" = 1 ] && grep -q "clicked: Subscribe \[hosted-payment-submit-button\]" "$TMP/e" && grep -q "submit button now: Processing \[disabled, busy\]" "$TMP/e" && grep -q "challenge showing: newassets.hcaptcha.com" "$TMP/e" && grep -q "dialog open: Enter the code sent to your phone" "$TMP/e" && grep -q "field phoneNumber \"Phone\" \[empty\]" "$TMP/e"'
ok "and ends on the verdict, so a tail of the output keeps it" '[ "$(tail -1 "$TMP/e" | grep -c "verdict=order_submit_uncertain")" = 1 ]'

# 12-23: an uncertain submit (Link text left on a page that moved, or no
# answer in time) says check the merchant, names the hold, ends on the verdict.
reply='{"ok":true,"filled":["number"],"submit":{"submitted":true,"outcome":"uncertain","url_after":"https://x.test/dash","notices":["Use Link to check out","Sign in"],"hold":"hold_abc"}}'
cmd_order --amount 25 --merchant M --purpose p --url https://x.test --auto-submit >"$TMP/o" 2>"$TMP/e"; rc=$?
ok "an uncertain order returns 1 and names its hold" '[ "$rc" = 1 ] && grep -q "refused until the owner clears hold hold_abc" "$TMP/e" && ! grep -q "order_submit_rejected" "$TMP/e"'
ok "and lists Link text as page text, never as a refusal" 'grep -q "page text (not a refusal): Use Link to check out" "$TMP/e" && [ "$(tail -1 "$TMP/e" | grep -c "verdict=order_submit_uncertain")" = 1 ]'

reply='{"ok":true,"filled":["number"],"submit":{"submitted":true,"outcome":"rejected","url_after":"https://x.test/failed"}}'
cmd_order --amount 25 --merchant M --purpose p --url https://x.test --auto-submit >"$TMP/o" 2>"$TMP/e"; rc=$?
ok "a rejected order returns 1 with its verdict" '[ "$rc" = 1 ] && grep -q "verdict=order_submit_rejected" "$TMP/e"'

reply='{"ok":true,"filled":["number"]}'
cmd_order --amount 25 --merchant M --purpose p --url https://x.test >"$TMP/o" 2>"$TMP/e"; rc=$?
ok "a fill without --auto-submit returns 0" '[ "$rc" = 0 ] && ! grep -q "NOT submitted" "$TMP/e"'

reply='{"ok":true,"filled":["number"],"submit":{"submitted":true,"where":"js.stripe.com","errors":["Your address is incomplete."]}}'
cmd_order --amount 25 --merchant M --purpose p --url https://x.test --auto-submit >"$TMP/o" 2>"$TMP/e"; rc=$?
ok "a click the form refused returns 1 and quotes the form" '[ "$rc" = 1 ] && grep -q "payment form shows: Your address is incomplete. (verdict=order_submit_rejected)" "$TMP/e" && ! grep -q "^order submitted$" "$TMP/o"'

# 12-23: an empty fill that gave the approval back says so; a Link confirm
# step prints the manual steps; an unknown --item lists the active items.
reply='{"ok":false,"error":"the checkout is showing Link'"'"'s \"Confirm it'"'"'s you\" step","filled":[],"not_found":["number"],"submitted":false,"approval_restored":true,"verdict":"order_link_gate_blocked","manual_steps":["click \"Pay without Link\"","choose Card"]}'
cmd_order --amount 25 --merchant M --purpose p --url https://x.test --auto-submit >"$TMP/o" 2>"$TMP/e"; rc=$?
ok "a blocked Link step returns 1 with numbered manual steps" '[ "$rc" = 1 ] && grep -q "verdict=order_link_gate_blocked" "$TMP/e" && grep -q "1. click \"Pay without Link\"" "$TMP/e" && grep -q "2. choose Card" "$TMP/e"'
ok "and says the approval was given back" 'grep -q "verdict=vault_approval_restored" "$TMP/e"'
reply='{"error":"no active vault item has the id or a name containing '"'"'vlt_x'"'"'","available":[{"id":"vlt_fake1","name":"Fake card"}]}'
cmd_order --amount 25 --merchant M --purpose p --item vlt_x >"$TMP/o" 2>"$TMP/e"; rc=$?
ok "an unknown --item lists the active items by id" '[ "$rc" = 1 ] && grep -q "active item: vlt_fake1  Fake card" "$TMP/e"'

# 12-23 (Eventbrite): --ticket reaches the server as ticket_label; a CAPTCHA
# prints the hand-off steps with its own verdict.
_curl() { printf '%s' "$*" >"$TMP/req"; printf '%s' "$reply"; }
reply='{"ok":false,"error":"a CAPTCHA is showing (hcaptcha.com)","filled":[],"captcha":["hcaptcha.com"],"verdict":"order_captcha_blocked","manual_steps":["amux never solves or bypasses a CAPTCHA","run amux order again WITHOUT --url"]}'
cmd_order --amount 25 --merchant M --purpose p --url https://x.test --ticket "VIP Pass" --quantity 2 >"$TMP/o" 2>"$TMP/e"; rc=$?
ok "--ticket is sent as ticket_label" 'grep -q "\"ticket_label\": \"VIP Pass\"" "$TMP/req" && grep -q "\"quantity\": 2" "$TMP/req"'
ok "a CAPTCHA returns 1 with its hand-off steps" '[ "$rc" = 1 ] && grep -q "verdict=order_captcha_blocked" "$TMP/e" && grep -q "2. run amux order again WITHOUT --url" "$TMP/e"'
_curl() { printf '%s' "$reply"; }

# AF-1948: a short fill names its case and the next step.
reply='{"ok":false,"error":"no payment field","filled":[],"case":"link_saved_card","next":"click Pay without Link, then rerun without --url"}'
cmd_order --amount 25 --merchant M --purpose p --url https://x.test --auto-submit >"$TMP/o" 2>"$TMP/e"; rc=$?
ok "a short fill prints its case and next step" '[ "$rc" = 1 ] && grep -q "case:       link_saved_card (verdict=order_case)" "$TMP/e" && grep -q "next:       click Pay without Link" "$TMP/e"'

echo "VERDICT: $([[ $fail -eq 0 ]] && echo PASS || echo FAIL) ($pass passed, $fail failed)"
[[ $fail -eq 0 ]]
