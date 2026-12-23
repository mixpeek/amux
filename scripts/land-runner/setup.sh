#!/usr/bin/env bash
# Turns a fresh Ubuntu 24.04 machine into an amux-land runner pool. Run it as root; every step is
# safe to repeat, so rerun it to change the slots or the hook. scripts/land-runner/provision.py
# creates the machine and runs this over SSH (docs/design/land-runner-pool.md).
#
#   setup.sh SLOTS HOOK_FILE     a one-hour runner registration token on stdin, or empty stdin
#                                when every slot is already registered
set -euo pipefail
say() { echo "land-runner: $*"; }
trap 'say "verdict=land_runner_setup_failed line=$LINENO"' ERR
export DEBIAN_FRONTEND=noninteractive
REPO_URL=https://github.com/mixpeek/amux
RUNNER_V=2.339.1
RUNNER_SHA=54f810059f43463d2caf9d57fec2fc04fab8f57fd207c6d77be57ff7f07ba11f
SLOTS=$1 HOOK=$2
read -r token || true

if [ ! -e /var/lib/land-runner.packages ]; then
  apt-get update -q
  curl -fsSL https://deb.nodesource.com/setup_22.x | bash -
  apt-get install -yq build-essential pkg-config libssl-dev git curl jq tmux sqlite3 shellcheck ripgrep \
    zsh lsof rsync zstd python3-yaml nodejs procps iproute2 unzip
  npx -y playwright@1.62.1 install-deps chromium
  touch /var/lib/land-runner.packages
fi
if ! swapon --show | grep -q /swapfile; then
  [ -e /swapfile ] || { fallocate -l 32G /swapfile; chmod 600 /swapfile; mkswap /swapfile >/dev/null; }
  swapon /swapfile
  grep -q '^/swapfile ' /etc/fstab || echo '/swapfile none swap sw 0 0' >> /etc/fstab
fi

install -d -m 755 /opt/land-runner
cp "$HOOK" /opt/land-runner/job-started.new
# No hook, no runner: the hook is what keeps a stranger's workflow off this machine.
bash -n /opt/land-runner/job-started.new && grep -q land_runner_job_refused /opt/land-runner/job-started.new
install -m 755 /opt/land-runner/job-started.new /opt/land-runner/job-started.sh

T=/opt/land-runner/runner-$RUNNER_V.tar.gz
if ! echo "$RUNNER_SHA  $T" | sha256sum -c --quiet 2>/dev/null; then
  curl -fsSL -o "$T" "https://github.com/actions/runner/releases/download/v$RUNNER_V/actions-runner-linux-x64-$RUNNER_V.tar.gz"
  echo "$RUNNER_SHA  $T" | sha256sum -c --quiet
fi

for n in $(seq 1 "$SLOTS"); do
  u=land$n h=/home/land$n
  # Each slot is its own user with no sudo: its own target directory, tmux server and home.
  id "$u" >/dev/null 2>&1 || useradd -m -s /bin/bash "$u"
  chmod 700 "$h"
  # scripts/safe-cargo.sh caps a build's memory with `systemd-run --user`, which needs a user
  # session that exists without a login.
  loginctl enable-linger "$u"
  if [ ! -x "$h/.cargo/bin/cargo-nextest" ]; then
    sudo -u "$u" -H bash -c 'set -e; cd ~
      curl --proto "=https" -fsSL https://sh.rustup.rs | sh -s -- -y -q --profile minimal
      curl -fsSL https://get.nexte.st/latest/linux | tar zxf - -C ~/.cargo/bin
      git config --global user.name ci; git config --global user.email ci@amux.test'
  fi
  if [ ! -x "$h/runner/run.sh" ]; then
    sudo -u "$u" mkdir -p "$h/runner"
    sudo -u "$u" tar xzf "$T" -C "$h/runner"
    "$h/runner/bin/installdependencies.sh" >/dev/null
  fi
  if [ ! -e "$h/runner/.runner" ]; then
    [ -n "$token" ] || { say "verdict=land_runner_needs_token slot=$n"; continue; }
    (cd "$h/runner" && sudo -u "$u" -H ./config.sh --unattended --replace --url "$REPO_URL" --token "$token" \
      --name "$(hostname)-$n" --labels amux-land --no-default-labels)
  fi
  unit=/etc/systemd/system/land-runner-$n.service
  cat > "$unit.new" <<UNIT
[Unit]
Description=amux land check runner, slot $n
After=network-online.target
Wants=network-online.target
[Service]
User=$u
WorkingDirectory=$h/runner
Environment=ACTIONS_RUNNER_HOOK_JOB_STARTED=/opt/land-runner/job-started.sh
Environment=PATH=$h/.cargo/bin:/usr/local/bin:/usr/bin:/bin
Environment=XDG_RUNTIME_DIR=/run/user/$(id -u "$u")
Environment=CARGO_BUILD_JOBS=8
Environment=NEXTEST_TEST_THREADS=8
ExecStart=$h/runner/run.sh
Restart=always
RestartSec=5
NoNewPrivileges=yes
PrivateTmp=yes
LimitNOFILE=65536
[Install]
WantedBy=multi-user.target
UNIT
  # Restarted only when its unit changed: a restart ends the check the slot is running.
  if cmp -s "$unit.new" "$unit"; then rm "$unit.new"; else mv "$unit.new" "$unit"; changed="${changed:-} land-runner-$n"; fi
done
systemctl daemon-reload
for c in ${changed:-}; do systemctl try-restart "$c"; done
for n in $(seq 1 "$SLOTS"); do
  if [ -e "/etc/systemd/system/land-runner-$n.service" ]; then systemctl enable -q --now "land-runner-$n"; fi
done
sleep 5
say "verdict=land_runner_ready slots=$SLOTS active=$(systemctl is-active $(seq -f 'land-runner-%g' 1 "$SLOTS") | grep -c '^active$' || true) registered=$(ls /home/land*/runner/.runner 2>/dev/null | wc -l)"
