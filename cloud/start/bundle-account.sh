#!/usr/bin/env bash
# account.mjs and its packages as one Workers module: bundle-account.sh <out>
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
"$HERE/../../node_modules/.bin/esbuild" "$HERE/account.mjs" --bundle --format=esm --platform=neutral --target=es2022 \
  --main-fields=module,main --conditions=workerd,worker,import --external:'node:*' --external:'cloudflare:*' --minify --log-level=warning --outfile="$1" --allow-overwrite
echo "account.mjs bundled: $(wc -c < "$1" | tr -d ' ') bytes, $(gzip -c "$1" | wc -c | tr -d ' ') gzipped"
