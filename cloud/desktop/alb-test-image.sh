#!/usr/bin/env bash
# The container the AWS load balancer server's tests run in: built once per machine, by
# whichever test asks first. Everything they need goes in here; each then runs with no
# network. One checks.yml step built it for the four after it, and the shards run steps
# on different machines, so three or four of them found no image (exit 125).
#   usage: IMAGE="$(bash cloud/desktop/alb-test-image.sh)"
set -euo pipefail
IMAGE=amux-alb-test
if ! docker image inspect "$IMAGE" >/dev/null 2>&1; then
  D="$(mktemp -d "${TMPDIR:-/tmp}/alb-image.XXXXXX")"; trap 'rm -rf -- "${D:?}"' EXIT
  curl -fsSL --retry 3 -o "$D/caddy.tgz" https://github.com/caddyserver/caddy/releases/download/v2.11.9/caddy_2.11.9_linux_amd64.tar.gz
  echo "0e85544340290a16ce4bfb76fe7d65e9de1bf3a6e67f5ccfff30b30d27ea4c73e078077b7bf3e58ae60b6b12e44327705287059c775bca5782e8ee85ea7edd75  $D/caddy.tgz" | sha512sum -c - >&2
  printf '%s\n' 'FROM ubuntu:24.04' \
    'RUN apt-get update -qq && apt-get install -y -qq --no-install-recommends curl jq git python3 python3-cryptography sudo gettext-base openssl ufw iptables iproute2 squid procps >/dev/null' \
    'ADD caddy.tgz /opt/caddy/' > "$D/Dockerfile"
  docker build -q -t "$IMAGE" "$D" >&2
fi
echo "$IMAGE"
