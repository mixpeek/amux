#!/usr/bin/env bash
# Give a customer their data: amux's own export (workers, board, schedules, messages; crates/amux-server/src/api/move_bundle.rs)
# and the files in the amux user's home. Run as root by the <name>-export document. Both go to export/ in the backup bucket,
# which forgets them after 30 days.
#
# No credential goes in. amux's export names the tables it carries and refuses the rest, and the file list below leaves out
# keys, sign-ins and the raw database.
set -euo pipefail
CONF=/etc/amux/aws.json
REGION=$(jq -r .region "$CONF"); BUCKET=$(jq -r .bucket "$CONF")
INSTANCE=$(cat /sys/devices/virtual/dmi/id/board_asset_tag)
TO="export/$INSTANCE/$(date -u +%Y%m%dT%H%M%SZ)"
trap 'echo "verdict=export_failed line=$LINENO"' ERR
as_amux() { runuser -u amux -- env HOME=/home/amux "$@"; }
upload() {  # stdin -> s3://$BUCKET/$TO/$1
  python3 -I -c 'import sys, boto3
boto3.client("s3", region_name=sys.argv[1]).upload_fileobj(sys.stdin.buffer, sys.argv[2], sys.argv[3], ExtraArgs={"ChecksumAlgorithm": "SHA256"})' "$REGION" "$BUCKET" "$TO/$1"
}

BUNDLE=$(mktemp); chmod 600 "$BUNDLE"; trap 'rm -f "$BUNDLE"' EXIT
# The owner's proof goes in on stdin, never as an argument other processes can read.
printf 'header = "X-Amux-Front-Door-Owner: %s"\n' "$(cat /etc/amux-door/front-door-owner)" \
  | curl -fsSk -K - -o "$BUNDLE" https://127.0.0.1:8824/api/move/export
jq -e '.tables | type == "object" and length > 0' "$BUNDLE" >/dev/null || { echo "verdict=export_failed: amux's export has no tables"; exit 1; }
upload amux.json < "$BUNDLE"

# Read as the amux user, so a link to a file that user can't read stays unread. tar answers 1 when a file changed while it was
# being read, which on a working server is always. Anything worse is a failure.
files() { as_amux tar -C /home/amux --warning=no-file-changed -czf - \
  --exclude=./.ssh --exclude=./.aws --exclude=./.gnupg --exclude=./.claude --exclude=./.claude.json --exclude=./.codex --exclude=./.gemini \
  --exclude=./.config --exclude=./.cache --exclude=./.npm --exclude=./.cargo --exclude=./.rustup --exclude=./.local --exclude=./Dev/amux \
  --exclude='./.amux/*.env*' --exclude='./.amux/amux.db*' --exclude='./.amux/.amux.db-litestream' --exclude='./.amux/logs' --exclude='./.amux/tmp' \
  --exclude='./.amux/*token*' --exclude='./.amux/*key*' --exclude='./.amux/*secret*' --exclude='./.amux/vault*' --exclude='./.amux/front-door-owner' \
  . || [[ $? == 1 ]]; }
files | upload files.tar.gz

echo "verdict=export_done"
echo "s3://$BUCKET/$TO/amux.json"
echo "s3://$BUCKET/$TO/files.tar.gz"
