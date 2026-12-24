#!/usr/bin/env bash
# Deploy the custom-domain service (worker.mjs, README.md) to Cloudflare Workers.
#   cloud/domains/deploy.sh                              deploy, keeping the enrolled servers
#   cloud/domains/deploy.sh enroll NAME ORIGIN [SUFFIX...]   add or re-key a server, then deploy
# Reads from ~/.amux/server.env: AMUX_CLOUD_WORKER_TOKEN (deploys), AMUX_CLOUD_CF_TOKEN (the
# service's own token: SSL and DNS edit on the zone). AMUX_DOMAINS_ZONE picks another zone.
# The server list keeps only a hash of each key. A new key is written once, 0600, to
# ~/.amux/cloud/domains-NAME.key: put it in that server's server.env as AMUX_DOMAINS_KEY.
set -euo pipefail
cd "$(dirname "$0")"
envv() { grep -E "^(export )?$1=" "$HOME/.amux/server.env" | head -1 | cut -d= -f2- | tr -d "\"'" || true; }
ZONE="${AMUX_DOMAINS_ZONE:-amux.io}"; HOST="domains.$ZONE"; FALLBACK="domains-fallback.$ZONE"
CLOUDFLARE_API_TOKEN="$(envv AMUX_CLOUD_WORKER_TOKEN)"; CF_TOKEN="$(envv AMUX_CLOUD_CF_TOKEN)"; export CLOUDFLARE_API_TOKEN CF_TOKEN
[[ -n "$CLOUDFLARE_API_TOKEN" && -n "$CF_TOKEN" ]] || { echo "FATAL: AMUX_CLOUD_WORKER_TOKEN and AMUX_CLOUD_CF_TOKEN must be in server.env" >&2; exit 1; }
S="$HOME/.amux/cloud"; mkdir -p "$S"; chmod 700 "$S"; LIST="$S/domains-servers.json"; umask 077
[[ -s "$LIST" ]] || echo '{}' > "$LIST"
if [[ "${1:-}" == enroll ]]; then
  [[ $# -ge 3 ]] || { echo "usage: deploy.sh enroll NAME ORIGIN [SUFFIX...]" >&2; exit 1; }
  python3 - "$LIST" "$S/domains-$2.key" "${@:2}" <<'PY'
import hashlib, json, os, secrets, sys
path, keyfile, name, origin, *suffixes = sys.argv[1:]
servers, key = json.load(open(path)), secrets.token_urlsafe(40)
servers[name] = {"sha256": hashlib.sha256(key.encode()).hexdigest(), "origin": origin, "suffixes": suffixes}
open(keyfile, "w").write(key + "\n")
open(path + ".new", "w").write(json.dumps(servers, indent=1)); os.replace(path + ".new", path)
print(f"enrolled {name}; its key is in {keyfile}")
PY
fi
api() { curl -fsS -X "$1" -H "Authorization: Bearer $CF_TOKEN" -H 'content-type: application/json' ${3:+--data "$3"} "https://api.cloudflare.com/client/v4/$2"; }
ZID=$(api GET "zones?name=$ZONE" | python3 -c 'import json,sys;print(json.load(sys.stdin)["result"][0]["id"])')
# Custom hostnames need a fallback origin. It is a dead address on purpose: every name carries its own server.
if ! api GET "zones/$ZID/custom_hostnames/fallback_origin" 2>/dev/null | grep -q "\"$FALLBACK\""; then
  api GET "zones/$ZID/dns_records?name=$FALLBACK" | grep -q "\"$FALLBACK\"" \
    || api POST "zones/$ZID/dns_records" "{\"type\":\"A\",\"name\":\"$FALLBACK\",\"content\":\"192.0.2.1\",\"proxied\":true,\"comment\":\"amux custom domains: fallback origin, a dead address on purpose\"}" >/dev/null
  api PUT "zones/$ZID/custom_hostnames/fallback_origin" "{\"origin\":\"$FALLBACK\"}" >/dev/null; echo "fallback origin set"
fi
T=$(mktemp -d); trap 'rm -rf "$T"' EXIT; cp worker.mjs "$T/"
cat > "$T/wrangler.json" <<JSON
{"name":"amux-domains","main":"worker.mjs","compatibility_date":"2026-12-01","workers_dev":false,"observability":{"enabled":true},
 "routes":[{"pattern":"$HOST","custom_domain":true}],"vars":{"ZONE":"$ZONE","CF_ZONE_ID":"$ZID","MAX_HOSTNAMES":"95"}}
JSON
(cd "$T" && npx --yes wrangler@4 deploy --config wrangler.json 2>&1 | tail -4)
python3 -c 'import json,os,sys;print(json.dumps({"CF_TOKEN":os.environ["CF_TOKEN"],"SERVERS":json.dumps(json.load(open(sys.argv[1])))}))' "$LIST" > "$T/secrets.json"
(cd "$T" && npx --yes wrangler@4 secret bulk secrets.json --name amux-domains >/dev/null) && echo "secrets set"
curl -fsS --retry 8 --retry-all-errors --retry-delay 5 --max-time 10 "https://$HOST/health"; echo
