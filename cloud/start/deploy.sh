#!/usr/bin/env bash
# Deploy the amux Cloud signup function (cloud/start/worker.mjs) to Cloudflare Workers.
#
#   cloud/start/deploy.sh live    # amux-cloud at https://cloud.amux.io, live Stripe
#   cloud/start/deploy.sh test    # amux-cloud-test at https://amux-cloud-test.<sub>.workers.dev, Stripe test mode
#   cloud/start/deploy.sh live-prepare   # only set up amux Cloud's own Stripe account; deploys nothing
#
# Which live Stripe account: AMUX_CLOUD_STRIPE_ACCOUNT in server.env. Unset or "shared" is the
# account amux Cloud shares with Mixpeek (STRIPE_LIVE_SECRET_KEY); "amux" is its own account
# (AMUX_CLOUD_STRIPE_LIVE_SECRET_KEY). Setting it to amux and deploying is the cutover step of
# cloud/start/STRIPE-ACCOUNT-MOVE.md, so set it only there.
#
# Reads from ~/.amux/server.env: AMUX_CLOUD_WORKER_TOKEN (Workers + DNS on amux.io), HCLOUD_TOKEN,
# STRIPE_LIVE_SECRET_KEY / STRIPE_TEST_SECRET_KEY. Keeps generated secrets in ~/.amux/cloud (600):
# the Stripe webhook signing secret per mode and the test mode's key. Gmail as hello@amux.io comes
# from ~/.amux/gmail-tokens. No secret is printed.
set -euo pipefail
# New orders: live is closed unless this runs with SALES=on. Closed since 2026-12-26, while new servers move to another host.
MODE="${1:?usage: deploy.sh live|test|live-prepare}"
PREPARE=; [[ "$MODE" == live-prepare ]] && { PREPARE=1; MODE=live; }
HERE="$(cd "$(dirname "$0")" && pwd)"
envv() { grep -E "^(export )?$1=" "$HOME/.amux/server.env" | head -1 | cut -d= -f2- | tr -d '"' || true; }
log() { echo "[start-deploy] $*"; }
CF="$(envv AMUX_CLOUD_WORKER_TOKEN)"; HC="$(envv HCLOUD_TOKEN)"
[[ -n "$CF" && -n "$HC" ]] || { log "FATAL: AMUX_CLOUD_WORKER_TOKEN and HCLOUD_TOKEN must be in server.env"; exit 1; }
cfapi() { curl -fsS -H "Authorization: Bearer $CF" "$@"; }
read -r ZID ACCT < <(cfapi "https://api.cloudflare.com/client/v4/zones?name=amux.io" | python3 -c 'import json,sys;z=json.load(sys.stdin)["result"][0];print(z["id"],z["account"]["id"])')
SUB=$(cfapi "https://api.cloudflare.com/client/v4/accounts/$ACCT/workers/subdomain" | python3 -c 'import json,sys;print(json.load(sys.stdin)["result"]["subdomain"])')
S="$HOME/.amux/cloud"; mkdir -p "$S"; chmod 700 "$S"
if [[ "$MODE" == live ]]; then
  NAME=amux-cloud; URL="https://cloud.amux.io"
  ACCOUNT="$(envv AMUX_CLOUD_STRIPE_ACCOUNT)"; [[ -n "$PREPARE" ]] && ACCOUNT=amux
  case "${ACCOUNT:-shared}" in
    shared) KEYVAR=STRIPE_LIVE_SECRET_KEY; TAG= ;;
    amux)   KEYVAR=AMUX_CLOUD_STRIPE_LIVE_SECRET_KEY; TAG=-amux ;;
    *) log "FATAL: AMUX_CLOUD_STRIPE_ACCOUNT=$ACCOUNT (want shared or amux)"; exit 1 ;;
  esac
  KEY="$(envv "$KEYVAR")"
  [[ "$KEY" == sk_live_* || "$KEY" == rk_live_* ]] || { log "FATAL: $KEYVAR missing"; exit 1; }
  log "stripe account: ${ACCOUNT:-shared} ($KEYVAR)"
else
  NAME=amux-cloud-test; KEY="$(envv STRIPE_TEST_SECRET_KEY)"; URL="https://amux-cloud-test.$SUB.workers.dev"
  [[ "$KEY" == sk_test_* || "$KEY" == rk_test_* ]] || { log "FATAL: STRIPE_TEST_SECRET_KEY missing"; exit 1; }
  [[ -s "$S/start-test-key" ]] || { python3 -c 'import secrets;print(secrets.token_urlsafe(24))' > "$S/start-test-key"; chmod 600 "$S/start-test-key"; }
fi
# Stripe: products, prices, the FIRSTMONTH code, and this function's webhook (secret shown once).
WF="$S/stripe-$MODE${TAG:-}-webhook-secret-worker"; PF="$S/stripe-$MODE${TAG:-}-portal-config"
NEW=$(STRIPE_TEST_SECRET_KEY="$KEY" STRIPE_LIVE_SECRET_KEY="$KEY" python3 "$HERE/../control/stripe_setup.py" \
      --control "$URL" --portal-out "$PF" $([[ "$MODE" == live ]] && echo --live) )
if [[ -n "$NEW" ]]; then (umask 077; printf '%s\n' "$NEW" > "$WF"); fi
# The old control plane's secret belongs to the shared account only.
if [[ ! -s "$WF" && "$MODE" == live && -z "${TAG:-}" && -s "$S/stripe-live-webhook-secret-cloud" ]]; then
  cp "$S/stripe-live-webhook-secret-cloud" "$WF"; chmod 600 "$WF"   # same URL the control plane registered
fi
[[ -s "$WF" ]] || { log "FATAL: the $MODE webhook exists but its secret is not in $WF"; exit 1; }
if [[ -n "$PREPARE" ]]; then log "prepared amux Cloud's own Stripe account (webhook secret in $WF); the live function is unchanged"; exit 0; fi
GOLDEN=$(curl -fsS -H "Authorization: Bearer $HC" 'https://api.hetzner.cloud/v1/images?type=snapshot&label_selector=amux-golden&sort=created:desc' | python3 -c 'import json,sys;print(json.load(sys.stdin)["images"][0]["id"])')
# Rate limits for the mail endpoints (/api/billing, /api/delete): one KV namespace per mode, found or
# created here and bound as RATE_KV. Without it the Worker counts per isolate only and logs
# ratelimit.memory_only; the deploy goes on, with a warning.
KVT="amux-cloud-rate-$MODE"
KVID=$(cfapi "https://api.cloudflare.com/client/v4/accounts/$ACCT/storage/kv/namespaces?per_page=100" 2>/dev/null |
  python3 -c 'import json,sys;print(next((n["id"] for n in json.load(sys.stdin)["result"] if n["title"]==sys.argv[1]),""))' "$KVT" || true)
if [[ -z "$KVID" ]]; then
  KVID=$(cfapi -X POST -H 'Content-Type: application/json' "https://api.cloudflare.com/client/v4/accounts/$ACCT/storage/kv/namespaces" \
    -d "{\"title\":\"$KVT\"}" 2>/dev/null | python3 -c 'import json,sys;print(json.load(sys.stdin)["result"]["id"])' || true)
  [[ -n "$KVID" ]] && log "created KV namespace $KVT"
fi
[[ -n "$KVID" ]] || log "WARN no KV namespace $KVT (does AMUX_CLOUD_WORKER_TOKEN have Workers KV Storage edit?): rate limits count per isolate only"
# The admin page's one-time sign-in links are spent in a Durable Object (once.mjs). Its class needs a
# migration the first time; the test Worker also carries the retired Ledger class (prepaid AI credits,
# removed 2026-12-19: customers bring their own AI), which that migration deletes.
DO_CLASSES=$(cfapi "https://api.cloudflare.com/client/v4/accounts/$ACCT/workers/durable_objects/namespaces?per_page=100" |
  python3 -c 'import json,sys;print(" ".join(sorted(n.get("class","") for n in json.load(sys.stdin)["result"] if n.get("script")==sys.argv[1])))' "$NAME")
META=$(mktemp); SCRYPT=$(mktemp); ACCOUNT_JS=$(mktemp); trap 'rm -f "$META" "$SCRYPT" "$ACCOUNT_JS"' EXIT; chmod 600 "$META"
# One amux Cloud account (account.mjs): off unless the deploy runs with ACCOUNTS=on, like NUDGES. It
# needs a D1 database for its users and sessions, and its packages bundled into one module.
D1ID=
if [[ "${ACCOUNTS:-}" == on ]]; then
  D1N="amux-cloud-accounts-$MODE"; D1API="https://api.cloudflare.com/client/v4/accounts/$ACCT/d1/database"
  D1ID=$(cfapi "$D1API?name=$D1N" | python3 -c 'import json,sys;print(next((d["uuid"] for d in json.load(sys.stdin)["result"] if d["name"]==sys.argv[1]),""))' "$D1N")
  [[ -n "$D1ID" ]] || { D1ID=$(cfapi -X POST -H 'Content-Type: application/json' "$D1API" -d "{\"name\":\"$D1N\"}" | python3 -c 'import json,sys;print(json.load(sys.stdin)["result"]["uuid"])'); log "created D1 database $D1N"; }
  (cd "$HERE" && npm ci --ignore-scripts --no-audit --no-fund >/dev/null && bash bundle-account.sh "$ACCOUNT_JS")
fi
# The admin page hashes a new server's password in the browser with the signup page's own code.
python3 - "$HERE/../../site/start/scrypt.js" > "$SCRYPT" <<'EOF'
import json, sys
js = open(sys.argv[1]).read() + """
;window.amuxPwHash = async pw => {
  const b64 = u => btoa(String.fromCharCode(...u)), salt = crypto.getRandomValues(new Uint8Array(16));
  return 'scrypt$' + b64(salt) + '$' + b64(await scrypt.scrypt(new TextEncoder().encode(pw.normalize('NFKC')), salt, 16384, 8, 1, 32));
};
"""
print("export default " + json.dumps(js) + ";")
EOF
ACCOUNT_D1="$D1ID" ADMIN_EMAILS="$(envv AMUX_CLOUD_ADMIN_EMAILS)" DO_CLASSES="$DO_CLASSES" RATE_KV_ID="$KVID" APPLE_BUNDLE_ID="$(envv APPLE_BUNDLE_ID)" POSTHOG_KEY="$(envv POSTHOG_PERSONAL_API_KEY)" python3 - "$META" "$MODE" "$URL" "$KEY" "$(cat "$WF")" "$HC" "$CF" "$ZID" "$GOLDEN" "$HERE/../control/plans.json" "$S" "$(cat "$PF")" <<'EOF'
import base64, json, os, sys
meta, mode, url, key, whs, hc, cf, zid, golden, plans, s, portal = sys.argv[1:]
gt = os.path.expanduser("~/.amux/gmail-tokens/hello@amux.io.json")
b = [{"type": "secret_text", "name": "STRIPE_SECRET_KEY", "text": key},
     {"type": "secret_text", "name": "STRIPE_WEBHOOK_SECRET", "text": whs},
     {"type": "secret_text", "name": "HCLOUD_TOKEN", "text": hc},
     {"type": "secret_text", "name": "CF_TOKEN", "text": cf},
     {"type": "plain_text", "name": "CF_ZONE_ID", "text": zid},
     {"type": "plain_text", "name": "MODE", "text": mode},
     {"type": "plain_text", "name": "SELF_URL", "text": url},
     {"type": "plain_text", "name": "GOLDEN_IMAGE", "text": golden},
     {"type": "plain_text", "name": "PORTAL_CONFIG", "text": portal},
     {"type": "plain_text", "name": "PLANS", "text": json.dumps(json.load(open(plans)))}]
# Mail: the service account key (domain-wide delegation, gmail.send as hello@amux.io) never expires.
# The hello@amux.io user grant is the fallback; the amux.io session policy ends it within a day.
sa = os.path.join(s, "gmail-sa.json")
if os.path.exists(sa):
    b.append({"type": "secret_text", "name": "GMAIL_SA", "text": base64.b64encode(open(sa, "rb").read()).decode()})
# A grant sealed at rest (governance PR 18) is no use to the Worker: skip it and say so.
gt_sealed = os.path.exists(gt) and b'"amux_at_rest"' in open(gt, "rb").read(64)
if gt_sealed:
    print("WARN the hello@amux.io grant is encrypted at rest; not sent. The service account (gmail-sa.json) is the mail path", file=sys.stderr)
elif os.path.exists(gt):
    b.append({"type": "secret_text", "name": "GMAIL_OAUTH", "text": base64.b64encode(open(gt, "rb").read()).decode()})
if not (os.path.exists(sa) or (os.path.exists(gt) and not gt_sealed)):
    print("WARN no mail credential: billing, deletion and operator emails will fail", file=sys.stderr)
# Sign in with Apple from the iOS app: the Worker checks Apple's token against the app's bundle id
# and signs each server's two-minute sign-in link with a key derived from DOOR_ENTRY_SECRET.
de = os.path.join(s, f"door-entry-secret-{mode}")
if not os.path.exists(de):
    import secrets
    fd = os.open(de, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    os.write(fd, secrets.token_hex(32).encode()); os.close(fd)
b.append({"type": "secret_text", "name": "DOOR_ENTRY_SECRET", "text": open(de).read().strip()})
bundle = os.environ.get("APPLE_BUNDLE_ID", "")
if bundle:
    b.append({"type": "plain_text", "name": "APPLE_BUNDLE_ID", "text": bundle})
else:
    print("WARN APPLE_BUNDLE_ID unset: the iOS app's Sign in with Apple will be refused", file=sys.stderr)
# The operator audit: its report endpoint's key, and PostHog for the signup funnel (one HogQL query a day).
ok = os.path.join(s, f"ops-key-{mode}")
if not os.path.exists(ok):
    import secrets
    fd = os.open(ok, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    os.write(fd, secrets.token_urlsafe(24).encode()); os.close(fd)
b.append({"type": "secret_text", "name": "OPS_KEY", "text": open(ok).read().strip()})
if os.environ.get("POSTHOG_KEY"):
    b.append({"type": "secret_text", "name": "POSTHOG_KEY", "text": os.environ["POSTHOG_KEY"]})
    b.append({"type": "plain_text", "name": "POSTHOG_PROJECT", "text": "378145"})   # PostHog project "amux"
# Activation emails to customers (no model after a day, no worker after three). Off unless the deploy
# runs with NUDGES=on, because a deploy replaces every binding: say it each time you mean it.
if os.environ.get("RATE_KV_ID"):
    b.append({"type": "kv_namespace", "name": "RATE_KV", "namespace_id": os.environ["RATE_KV_ID"]})
b.append({"type": "plain_text", "name": "NUDGES", "text": "on" if os.environ.get("NUDGES") == "on" else "off"})
b += [{"type": "plain_text", "name": "ADMIN_EMAILS", "text": os.environ.get("ADMIN_EMAILS") or "hello@amux.io"},
      {"type": "plain_text", "name": "SALES", "text": "on" if mode == "test" or os.environ.get("SALES") == "on" else "off"},   # live sells only when the deploy says SALES=on
      {"type": "plain_text", "name": "PROMO_CODES", "text": "on" if os.environ.get("PROMO_CODES") == "on" else "off"},
      {"type": "durable_object_namespace", "name": "ONCE", "class_name": "Once"}]
accounts = os.environ.get("ACCOUNT_D1", "")
b.append({"type": "plain_text", "name": "ACCOUNTS", "text": "on" if accounts else "off"})
if accounts:
    b.append({"type": "d1", "name": "ACCOUNT_DB", "id": accounts})
    sec = os.path.join(s, f"account-secret-{mode}")
    if not os.path.exists(sec):
        import secrets
        fd = os.open(sec, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        os.write(fd, secrets.token_hex(32).encode()); os.close(fd)
    b.append({"type": "secret_text", "name": "ACCOUNT_SECRET", "text": open(sec).read().strip()})
    # Google, GitHub and Apple buttons show only for a provider whose pair is in server.env.
    want = {f"AMUX_CLOUD_{p}_CLIENT_{k}": f"{p}_CLIENT_{k}" for p in ("GOOGLE", "GITHUB", "APPLE") for k in ("ID", "SECRET")}
    for line in open(os.path.expanduser("~/.amux/server.env")):
        k, _, v = line.strip().removeprefix("export ").partition("=")
        if k in want and v.strip('"'):
            b.append({"type": "secret_text", "name": want[k], "text": v.strip('"')})
have = set(os.environ.get("DO_CLASSES", "").split())
migration = None
if "Once" not in have:
    migration = {"new_tag": "once1", "new_sqlite_classes": ["Once"]}
    if "Ledger" in have:
        migration.update(old_tag="ledger1", deleted_classes=["Ledger"])
if mode == "test":
    b.append({"type": "secret_text", "name": "TEST_KEY", "text": open(os.path.join(s, "start-test-key")).read().strip()})
json.dump({"main_module": "worker.mjs", "compatibility_date": "2026-10-01", "bindings": b,
           **({"compatibility_flags": ["nodejs_compat"]} if accounts else {}),
           **({"migrations": migration} if migration else {}),
           "observability": {"enabled": True}}, open(meta, "w"))
EOF
A="https://api.cloudflare.com/client/v4/accounts/$ACCT/workers/scripts/$NAME"
cfapi -X PUT "$A" -F "metadata=@$META;type=application/json" -F "worker.mjs=@$HERE/worker.mjs;type=application/javascript+module" \
  -F "once.mjs=@$HERE/once.mjs;type=application/javascript+module" \
  -F "admin.mjs=@$HERE/admin.mjs;type=application/javascript+module" \
  -F "scrypt-text.mjs=@$SCRYPT;type=application/javascript+module;filename=scrypt-text.mjs" \
  ${D1ID:+-F "account.mjs=@$ACCOUNT_JS;type=application/javascript+module;filename=account.mjs"} >/dev/null
log "uploaded $NAME (golden image $GOLDEN)"
cfapi -X PUT -H 'Content-Type: application/json' "$A/schedules" -d '[{"cron":"* * * * *"}]' >/dev/null
cfapi -X POST -H 'Content-Type: application/json' "$A/subdomain" -d '{"enabled":true}' >/dev/null
if [[ "$MODE" == live ]]; then
  # cloud.amux.io belongs to this function. A plain DNS record on the name (the old control plane)
  # blocks the custom domain, so it goes first. The custom domain's own record is read-only and
  # Cloudflare refuses to delete it with a 400, which failed every redeploy after the first.
  for rid in $(cfapi "https://api.cloudflare.com/client/v4/zones/$ZID/dns_records?name=cloud.amux.io" | python3 -c 'import json,sys;print(" ".join(r["id"] for r in json.load(sys.stdin)["result"] if r["type"] in ("A","AAAA","CNAME") and not (r.get("meta") or {}).get("read_only")))'); do
    cfapi -X DELETE "https://api.cloudflare.com/client/v4/zones/$ZID/dns_records/$rid" >/dev/null; log "removed DNS record $rid for cloud.amux.io"
  done
  # A few tries before failing the whole deploy over one API error.
  for try in 1 2 3 4 5; do
    cfapi -X PUT -H 'Content-Type: application/json' "https://api.cloudflare.com/client/v4/accounts/$ACCT/workers/domains" \
      -d "{\"hostname\":\"cloud.amux.io\",\"service\":\"$NAME\",\"zone_id\":\"$ZID\",\"environment\":\"production\"}" >/dev/null && break
    [[ $try == 5 ]] && { log "FATAL: custom domain cloud.amux.io not attached after 5 tries"; exit 1; }
    log "custom domain PUT failed (try $try), retrying"; sleep $((try * 5))
  done
fi
for _ in $(seq 1 30); do curl -fsS "$URL/health" >/dev/null 2>&1 && break; sleep 3; done
log "health: $(curl -fsS "$URL/health" || echo UNREACHABLE)"
if [[ -n "$D1ID" ]]; then log "accounts: $(curl -fsS -X POST -H "x-ops-key: $(cat "$S/ops-key-$MODE")" "$URL/account/migrate")"; else log "accounts: off"; fi
log "url: $URL"
