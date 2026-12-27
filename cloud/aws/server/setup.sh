#!/usr/bin/env bash
# The AWS half of an amux server's setup. Run as root by /usr/local/sbin/amux-aws-apply (first-boot.sh.tftpl) from the pinned
# commit's checkout. cloud/desktop/bootstrap.sh installs amux and its front door; this gives it its settings and secrets,
# brings a database back when asked, keeps the continuous copy running and reports to CloudWatch. Safe to run again.
#
# Secrets come from Secrets Manager with the server's own role. They are never in user_data, in Terraform's state or in a
# command line, and only root can reach the role (cloud/desktop/edge-harden.sh closes the metadata address to everyone else).
set -euo pipefail
[[ -n "${AMUX_AWS_LOGGED:-}" ]] || exec > >(tee -a /var/log/amux-aws.log >(logger -t amux-aws)) 2>&1   # a first boot logs already
CONF=${AMUX_AWS_CONF:-/etc/amux/aws.json}
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
STATE=/var/lib/amux-aws
LIB=/usr/local/lib/amux-aws
say() { echo "[amux-aws] $*"; }
trap 'say "verdict=aws_setup_failed line=$LINENO"' ERR
chmod 640 /var/log/amux-aws.log 2>/dev/null || true
conf() { jq -r "$1 // empty" "$CONF"; }

[[ $EUID -eq 0 ]] || { echo "run as root" >&2; exit 1; }
install -d -m 700 "$STATE"; install -d -m 755 "$LIB"
REGION=$(conf .region); BUCKET=$(conf .bucket); LEDGER=$(conf .ledger)
export AWS_REGION="$REGION" AWS_DEFAULT_REGION="$REGION"
INSTANCE=$(cat /sys/devices/virtual/dmi/id/board_asset_tag)   # the instance's own id, from the hardware
[[ "$INSTANCE" =~ ^i-[0-9a-f]+$ ]] || { say "FATAL: verdict=not_an_ec2_instance"; exit 1; }

# ── root work, recorded (root_command.py) ──
# First, so a setup that stops later can still be looked into the recorded way.
install -m 755 "$HERE/root_command.py" "$LIB/root_command.py"
printf '%s\n' "$(conf .audit)" > "$STATE/audit-log"; printf '%s\n' "$REGION" > "$STATE/region"
# This machine's own name, which nothing on this network resolves. sudo looks it up every time.
grep -qE "[[:space:]]$(hostname)([[:space:]]|$)" /etc/hosts || echo "127.0.1.1 $(hostname)" >> /etc/hosts

# ── secrets ──
# They are put in by hand after the server exists (README.md), so a first boot waits for them, for up to an hour.
secret() {  # arn -> value on stdout, or status 3 while it has none
  python3 - "$REGION" "$1" <<'PY'
import sys, boto3
c = boto3.client("secretsmanager", region_name=sys.argv[1])
try:
    v = c.get_secret_value(SecretId=sys.argv[2])["SecretString"].strip()
except c.exceptions.ResourceNotFoundException:
    sys.exit(3)
if not v:
    sys.exit(3)
sys.stdout.write(v)
PY
}
wait_secret() {  # arn, what it is
  local v rc
  for _ in $(seq 1 120); do
    rc=0; v=$(secret "$1") || rc=$?
    if [[ $rc == 0 ]]; then printf '%s' "$v"; return 0; fi
    [[ $rc == 3 ]] || { say "FATAL: verdict=secret_unreadable which=$2" >&2; return 1; }
    say "verdict=waiting_for_secret which=$2: put its value in Secrets Manager" >&2; sleep 30
  done
  say "FATAL: verdict=secret_never_set which=$2" >&2; return 1
}
ANTHROPIC_API_KEY=$(wait_secret "$(conf .secrets.ai_key)" ai-key)
DOOR=$(wait_secret "$(conf .secrets.door)" door-secret)
export ANTHROPIC_API_KEY
install -d -m 770 /etc/amux-door
( umask 077; printf '%s\n' "$DOOR" > /etc/amux-door/secret.new ); mv /etc/amux-door/secret.new /etc/amux-door/secret
unset DOOR

# ── amux itself ──
while IFS= read -r -d '' pair; do export "${pair?}"; done < <(jq -j '.env | to_entries[] | "\(.key)=\(.value)\u0000"' "$CONF")
bootstrap() { bash "$HERE/../../desktop/bootstrap.sh"; }
as_amux() { runuser -u amux -- env HOME=/home/amux "$@"; }
amux_unit() { as_amux XDG_RUNTIME_DIR="/run/user/$(id -u amux)" DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$(id -u amux)/bus" systemctl --user "$@"; }

# ── Litestream: the same pinned package bootstrap.sh installs on amux Cloud servers ──
if ! command -v litestream >/dev/null; then
  LV=v0.3.13; LV_SHA=9b05043523c1fb1c4f9800623adf0015683da7fdd55e19b9fe5d28f63fae96b4
  TMP=$(mktemp -d)
  curl -fsSL --retry 5 -o "$TMP/litestream.deb" "https://github.com/benbjohnson/litestream/releases/download/$LV/litestream-$LV-linux-amd64.deb"
  echo "$LV_SHA  $TMP/litestream.deb" | sha256sum -c --status || { say "FATAL: verdict=litestream_checksum_mismatch"; exit 1; }
  # apt, for it waits for the lock and dpkg does not: AWS's Inspector installs itself at the same minute on a first start.
  apt-get -o DPkg::Lock::Timeout=600 install -y -qq --no-install-recommends "$TMP/litestream.deb" >/dev/null; rm -rf "$TMP"
fi

# ── a database to bring back? Once per instance, before amux starts on it ──
FROM=$(conf .restore.from); AT=$(conf .restore.at)
if [[ -n "$FROM" && "$FROM" != "$INSTANCE" && ! -e "$STATE/restored-$INSTANCE" ]]; then
  say "verdict=restore_started from=$FROM at=${AT:-newest}"
  systemctl stop amux-database-copy.service 2>/dev/null || true
  id amux &>/dev/null || bootstrap     # a new image has no amux yet, and the database needs somewhere to go
  amux_unit stop amux-server.service || true
  rm -f "$STATE"/restore.db*
  # A settings file, because an s3:// address alone makes Litestream ask us-east-1 which region the bucket is in. This network
  # does not resolve that name, and this server's role may not ask it.
  printf 'dbs:\n  - path: %s\n    replicas:\n      - {type: s3, bucket: %s, path: db/%s, region: %s}\n' "$STATE/restore.db" "$BUCKET" "$FROM" "$REGION" > "$STATE/restore.yml"
  if ! litestream restore -config "$STATE/restore.yml" -o "$STATE/restore.db" ${AT:+-timestamp "$AT"} "$STATE/restore.db"; then
    amux_unit start amux-server.service || true   # on the database it has, so there is a server to look at
    say "FATAL: verdict=restore_failed from=$FROM at=${AT:-newest}: amux runs on the database it had before"; exit 1
  fi
  python3 - "$STATE/restore.db" <<'PY'
import sqlite3, sys
c = sqlite3.connect(sys.argv[1])
ok = c.execute("PRAGMA integrity_check").fetchone()[0]
n = c.execute("SELECT count(*) FROM sqlite_master WHERE type='table'").fetchone()[0]
print("[amux-aws] restored database: integrity=%s tables=%d" % (ok, n))
sys.exit(0 if ok == "ok" and n > 0 else 1)
PY
  # As the amux user: root never writes to a path in a home that AI workers can put a link in.
  as_amux bash -c 'umask 077; cat > ~/.amux/amux.db.restored && rm -f ~/.amux/amux.db-wal ~/.amux/amux.db-shm && mv -fT ~/.amux/amux.db.restored ~/.amux/amux.db' < "$STATE/restore.db"
  rm -f "$STATE"/restore.db*
  # Then each app's own database. One that can't be brought back is named and keeps what the image had: amux's own is in place.
  python3 "$HERE/app_copies.py" restore "$REGION" "$BUCKET" "$FROM" "$AT" || say "verdict=some_apps_not_restored from=$FROM: the lines above name them"
  touch "$STATE/restored-$INSTANCE"
  say "verdict=restore_done from=$FROM at=${AT:-newest}"
fi
bootstrap
unset ANTHROPIC_API_KEY
# The image names the commit it was built from, and bootstrap.sh leaves the checkout there. Another commit in the settings
# means the rest of this file would come from one version and what it installs from another.
IS=$(git -C "$HERE" rev-parse HEAD)
[[ "$IS" == "$(conf .commit)" ]] || { say "FATAL: verdict=commit_is_not_the_images commit=$(conf .commit) image_commit=$IS: set amux_commit to the commit the image was built from"; exit 1; }

# ── the continuous copy ──
# Each server writes under its own id. A server made from a backup would otherwise copy yesterday's database over the
# newest one at boot, before anyone could restore it. For the same reason the unit checks it is still on the server it was
# set up on: on a new one it stays off until this script has run there.
echo "$INSTANCE" > "$STATE/instance"
# An app keeps its data in a database of its own. The list is made again every minute, so a new app is in it before long.
install -m 755 "$HERE/app_copies.py" "$LIB/app_copies.py"
install -d -m 700 /var/lib/amux-aws/app-copies
python3 -I "$LIB/app_copies.py" config /etc/amux/database-copy.yml "$REGION" "$BUCKET" "$INSTANCE" || [[ $? == 3 ]]
cat > "$LIB/same-server" <<'EOF'
#!/bin/sh
[ "$(cat /sys/devices/virtual/dmi/id/board_asset_tag)" = "$(cat /var/lib/amux-aws/instance)" ]
EOF
chmod 755 "$LIB/same-server"
cat > /etc/systemd/system/amux-database-copy.service <<EOF
[Unit]
Description=amux: the database, copied to S3 every minute (cloud/aws/server/setup.sh)
After=network-online.target
Wants=network-online.target
[Service]
ExecCondition=$LIB/same-server
ExecStart=/usr/bin/litestream replicate -config /etc/amux/database-copy.yml
Restart=always
RestartSec=5
# Root, because only root may use the server's AWS role. A worker owns the folder the database is in and could leave a link
# there, so everything outside that folder is read-only to this process.
ProtectSystem=strict
ReadWritePaths=/home/amux/.amux /var/lib/amux-aws/app-copies
PrivateTmp=yes
PrivateDevices=yes
NoNewPrivileges=yes
ProtectKernelTunables=yes
ProtectControlGroups=yes
CapabilityBoundingSet=CAP_DAC_OVERRIDE CAP_CHOWN CAP_FOWNER
[Install]
WantedBy=multi-user.target
EOF

cat > /etc/systemd/system/amux-app-copies.service <<EOF
[Unit]
Description=amux: apps made since the last minute join the database copy
[Service]
Type=oneshot
ExecCondition=$LIB/same-server
ExecStart=/bin/sh -c '/usr/bin/python3 -I $LIB/app_copies.py take; /usr/bin/python3 -I $LIB/app_copies.py config /etc/amux/database-copy.yml $REGION $BUCKET $INSTANCE; r=\$\$?; [ \$\$r = 3 ] && exit 0; [ \$\$r = 0 ] && exec systemctl restart amux-database-copy.service; exit \$\$r'
EOF
cat > /etc/systemd/system/amux-app-copies.timer <<'EOF'
[Unit]
Description=amux: apps made since the last minute join the database copy
[Timer]
OnBootSec=3min
OnUnitActiveSec=1min
AccuracySec=5s
[Install]
WantedBy=timers.target
EOF

# ── the ledger's signed checkpoints, copied where this server can't delete them ──
install -m 755 "$HERE/ledger_copy.py" "$LIB/ledger_copy.py"
cat > /etc/systemd/system/amux-ledger-copy.service <<EOF
[Unit]
Description=amux: signed ledger checkpoints to S3
After=network-online.target
[Service]
Type=oneshot
ExecStart=/usr/bin/python3 -I $LIB/ledger_copy.py $REGION $LEDGER $INSTANCE
EOF
cat > /etc/systemd/system/amux-ledger-copy.timer <<'EOF'
[Unit]
Description=amux: signed ledger checkpoints to S3, hourly
[Timer]
OnBootSec=10min
OnUnitActiveSec=1h
[Install]
WantedBy=timers.target
EOF

# ── the clock ──
# The door believes a sign-in for two minutes by this clock, so a wrong one refuses everybody. chrony follows AWS's.
cat > "$LIB/clock.py" <<'EOF'
import subprocess, sys, boto3
region, name, instance = sys.argv[1:]
# chronyc -c tracking: comma separated; field 5 is how far the system clock is from the true time, in seconds.
f = subprocess.run(["chronyc", "-c", "tracking"], capture_output=True, text=True, check=True).stdout.strip().split(",")
# How wrong this clock can be: its distance from chrony's estimate, and how unsure that estimate is, which grows for as long as
# no time source answers. With no source at all it reports an hour.
off = 3600.0 if f[-1] == "Not synchronised" or f[0] in ("", "00000000", "7F7F0101") else abs(float(f[4])) + float(f[11]) + float(f[10]) / 2
boto3.client("cloudwatch", region_name=region).put_metric_data(Namespace=name + "/server", MetricData=[{"MetricName": "ClockOffset", "Unit": "Seconds", "Value": off, "Dimensions": [{"Name": "InstanceId", "Value": instance}]}])
print("verdict=clock_reported offset_seconds=%.6f" % off)
EOF
cat > /etc/systemd/system/amux-clock.service <<EOF
[Unit]
Description=amux: how far this clock is from AWS's
[Service]
Type=oneshot
ExecStart=/usr/bin/python3 -I $LIB/clock.py $REGION $(conf .name) $INSTANCE
EOF
cat > /etc/systemd/system/amux-clock.timer <<'EOF'
[Unit]
Description=amux: report the clock every minute
[Timer]
OnBootSec=2min
OnUnitActiveSec=1min
AccuracySec=5s
[Install]
WantedBy=timers.target
EOF

# ── CloudWatch: disk, memory and the server's own logs ──
if [[ ! -x /opt/aws/amazon-cloudwatch-agent/bin/amazon-cloudwatch-agent-ctl ]]; then
  TMP=$(mktemp -d); CW=https://amazoncloudwatch-agent.s3.amazonaws.com
  curl -fsSL --retry 5 -o "$TMP/agent.deb" "$CW/ubuntu/amd64/latest/amazon-cloudwatch-agent.deb"
  curl -fsSL --retry 5 -o "$TMP/agent.sig" "$CW/ubuntu/amd64/latest/amazon-cloudwatch-agent.deb.sig"
  curl -fsSL --retry 5 -o "$TMP/key.gpg" "$CW/assets/amazon-cloudwatch-agent.gpg"
  export GNUPGHOME="$TMP/gnupg"; install -d -m 700 "$GNUPGHOME"
  gpg --batch -q --import "$TMP/key.gpg"
  # The fingerprint AWS publishes in the CloudWatch User Guide, so a swapped key fails with a swapped package.
  gpg --batch --status-fd 1 --verify "$TMP/agent.sig" "$TMP/agent.deb" 2>/dev/null | grep -q '^\[GNUPG:\] VALIDSIG .*937616F3450B7D806CBD9725D58167303B789C72' \
    || { say "FATAL: verdict=cloudwatch_agent_signature_refused"; exit 1; }
  unset GNUPGHOME
  apt-get -o DPkg::Lock::Timeout=600 install -y -qq --no-install-recommends "$TMP/agent.deb" >/dev/null; rm -rf "$TMP"
fi
jq '{agent: {metrics_collection_interval: 60, run_as_user: "root"},
     metrics: {namespace: (.name + "/server"), append_dimensions: {InstanceId: "${aws:InstanceId}"},
       metrics_collected: {disk: {measurement: ["used_percent"], resources: ["/"], drop_device: true}, mem: {measurement: ["mem_used_percent"]}, swap: {measurement: ["swap_used_percent"]}}},
     logs: {logs_collected: {files: {collect_list: [
       {file_path: "/var/log/amux-aws.log"}, {file_path: "/var/log/amux-desktop-setup.log"}, {file_path: "/var/log/caddy/amux-access.log"},
       {file_path: "/var/log/auth.log"}, {file_path: "/var/log/syslog"}, {file_path: "/var/lib/amux-update/history.jsonl"}]}}}}
    | .logs.logs_collected.files.collect_list |= map(. + {log_group_name: $group, log_stream_name: ("{instance_id}" + (.file_path | gsub("/var/(log|lib)"; "")))})' \
  --arg group "$(conf .logs)" "$CONF" > /etc/amux/cloudwatch-agent.json
/opt/aws/amazon-cloudwatch-agent/bin/amazon-cloudwatch-agent-ctl -a fetch-config -m ec2 -s -c file:/etc/amux/cloudwatch-agent.json >/dev/null

systemctl daemon-reload
# Team settings adds and turns off people through this. Only root may use the server's AWS role, and only amux may ask.
install -m 755 "$HERE/people.py" "$LIB/people.py"
cat > /etc/systemd/system/amux-people.service <<EOF
[Unit]
Description=amux: the people who may sign in
After=network-online.target
[Service]
Environment=AWS_DEFAULT_REGION=$REGION "PEOPLE_SUPPORT=$(conf .env.AMUX_SUPPORT)" "PEOPLE_PASSWORD_DAYS=$(conf .password_days)"
RuntimeDirectory=amux-people
RuntimeDirectoryMode=0755
ExecStart=/usr/bin/python3 -I $LIB/people.py /run/amux-people/sock
Restart=always
RestartSec=5
NoNewPrivileges=yes
ProtectSystem=strict
ReadWritePaths=/etc/amux /etc/amux-door
ProtectHome=yes
PrivateTmp=yes
PrivateDevices=yes
RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6
MemoryMax=256M
[Install]
WantedBy=multi-user.target
EOF
systemctl enable amux-people.service amux-database-copy.service amux-app-copies.timer amux-ledger-copy.timer amux-clock.timer >/dev/null 2>&1
systemctl restart amux-people.service amux-database-copy.service amux-app-copies.timer amux-ledger-copy.timer amux-clock.timer
sleep 5
say "verdict=aws_setup_done instance=$INSTANCE commit=$(conf .commit) image=${AMUX_IMAGE#*@} database_copy=$(systemctl is-active amux-database-copy.service || true) cloudwatch_agent=$(systemctl is-active amazon-cloudwatch-agent.service || true)"
[[ "$(systemctl is-active amux-database-copy.service || true)" == active ]] || { say "FATAL: verdict=database_copy_not_running"; exit 1; }
