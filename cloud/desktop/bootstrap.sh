#!/usr/bin/env bash
# Dedicated amux host on a plain Linux VM (Hetzner CPX31 or larger): one
# customer (or one person) per box, reachable from another amux by URL plus
# username/password.
#
# What you get:
#   * amux-server under systemd as the `amux` user, from the CI-built binary.
#   * Caddy on 443 with a real Let's Encrypt cert for $AMUX_DOMAIN, gating
#     everything with HTTP basic auth. Each basic-auth user is an identity:
#     Caddy overwrites X-Amux-User-Email with the authenticated name and logs
#     every request (who, method, path, status) to /var/log/caddy/amux-access.log.
#     amux itself admits loopback peers, so Caddy is the only door.
#   * Claude Code configured with ANTHROPIC_API_KEY (pre-approved, no prompts).
#   * An XFCE desktop over RDP, with Chrome holding a loopback CDP port so
#     agents drive the browser a human can watch. RDP is not public: reach it
#     with `ssh -L 3389:localhost:3389 root@<ip>`, or over Tailscale if
#     TS_AUTHKEY was given.
#
# Run as root on a fresh Ubuntu 24.04:
#   AMUX_DOMAIN=contoso.amux.io \
#   AMUX_WEB_USERS='ethan:<pw>:owner@x.com morgan:<pw>:morgan@y.com:group=contoso' \
#   ANTHROPIC_API_KEY=sk-ant-... \
#   bash bootstrap.sh          (from a folder only root can write, such as /root)
# Optional: AMUX_UPDATES=source (self-updating source install, see below),
# AMUX_UPDATE_FOLLOW_MIN (with source: fetch main every n minutes),
# TS_AUTHKEY, AMUX_PASSWORD (the RDP/unix password), SWAP_GB,
# CLAUDE_CODE_OAUTH_TOKEN (workers use the subscription; the API key then stays out),
# AMUX_SSH_KEYS, AMUX_SSH_PASSWORD_AUTH=1, AMUX_GITHUB_REPOS + GITHUB_TOKEN, AMUX_GIT_NAME,
# AMUX_GIT_EMAIL, AMUX_CLAUDE_ROTATE=1, AMUX_BEHIND_CLOUDFLARE=1 (web from Cloudflare only;
# the DNS record must be proxied). cloud/desktop/provision-gcp.sh creates the VM and DNS
# and runs this with all of them from one env file.
# AMUX_IMAGE, AMUX_TENANT=0 (keeps the server's ops-health cards on the board).
# A DNS A record for AMUX_DOMAIN must point at this box before Caddy can get a
# certificate. A user listed without a password gets a random one, printed once.
#
# Idempotent: safe to re-run after a partial failure, and re-running with a
# new AMUX_WEB_USERS or ANTHROPIC_API_KEY rotates them. On a live server re-run the
# root-owned copy: bash /opt/amux/src/cloud/desktop/bootstrap.sh. Every worker can edit the
# user's checkout, so a copy that anyone but root can write refuses to run.
#
# amux Cloud fleet mode (docs/design/cloud-self-service.md): when cloud-init
# has written /etc/amux/fleet.env (AMUX_SLUG, AMUX_OWNER_EMAIL, AMUX_FLEET_SECRET,
# AMUX_CONTROL_URL), the domain is <slug>.amux.io, the owner is a member by
# email with no password (they arrive through cloud.amux.io's door token), and
# Caddy serves the Cloudflare Origin CA certificate the fleet agent fetched into
# /etc/amux/origin.{crt,key} instead of asking Let's Encrypt.
# AMUX_SKIP_PACKAGES=1 skips package installation on a prepared golden image.
# AMUX_IMAGE_BUILD=1 prepares that golden image: packages, the amux binaries,
# litestream, restic, the door and the fleet agent, then stops before anything
# that belongs to one customer (cloud/control/build_image.py snapshots it).
# AMUX_PRIVATE=1 is a standalone server with no public address (`amux box`, BYO cloud: reached
# only through an IAP or Tailscale SSH forward). Everything else is the same as an amux.io/start
# server: the door, the owner login, self-updates. The difference is the edge: AMUX_DOMAIN defaults
# to localhost, Caddy signs with its internal CA (no Let's Encrypt without a public name) and binds
# 127.0.0.1, amux and RDP bind loopback, and ufw opens no web port.
# AMUX_EDGE=aws-alb is a server in a private network behind an AWS load balancer that signs people in
# with Cognito (docs/ops/identity-sso-mfa-scim.md). It needs AMUX_ALB_ARN, AMUX_ALB_CLIENT_ID,
# AMUX_ALB_ISSUER, AMUX_ALB_REGION, AMUX_ALB_LOGOUT_URL, AMUX_VPC_CIDR, AMUX_ALB_CIDRS (comma list, the
# load balancer's subnets: nothing else may connect, this machine included), AMUX_EGRESS_DOMAINS (comma
# list, the only names a worker can reach: egress.sh) and AMUX_OWNER_EMAILS (comma list). AMUX_STAFF_USERS
# (comma list) makes a Linux user per person for AWS Session Manager, without sudo. AMUX_MEMBERS adds people ("dana@x.com:global lee@x.com:group:ops"). There are no passwords on
# the server: the load balancer's signed statement is the only sign-in, so AMUX_WEB_USERS,
# AMUX_IP_ALLOWLIST and AMUX_ENTRY_SECRET are refused with it. People come from AMUX_MEMBERS alone:
# re-run with a name removed and that person is out.
# AMUX_UPDATES=pinned installs exactly the signed image AMUX_IMAGE names by digest and never changes it:
# no timer, no builder. A person moves it with `update.sh --to sha256:...`, which checks CI's signature.
# AMUX_NO_DESKTOP=1 leaves out XFCE and RDP (Chrome stays, headless). AMUX_NO_SSH=1 turns sshd off and
# closes port 22; have another way in first (AWS Session Manager, a console).
set -euo pipefail

export DEBIAN_FRONTEND=noninteractive
USER_NAME="${AMUX_USER:-amux}"
SWAP_GB="${SWAP_GB:-8}"
IMAGE="${AMUX_IMAGE:-ghcr.io/mixpeek/amux:latest}"
REPO="${AMUX_REPO:-https://github.com/mixpeek/amux.git}"
DOMAIN="${AMUX_DOMAIN:-}"
# How this host gets new amux: "image" copies the CI-built binary from the
# published image on every run; "source" keeps a checkout plus amux's own
# auto-builder, so "Pull from remote" in the dashboard (or the builder's
# origin/main authority) updates it like any source install.
UPDATES="${AMUX_UPDATES:-image}"
# With source updates, AMUX_UPDATE_FOLLOW_MIN=<n> also fetches origin main every
# n minutes so the host follows main by itself. The builder never fetches on its
# own (freshness is a deliberate act), so this is that act, set once by whoever
# provisions the host. 0 or unset: updates happen when someone presses Pull.
FOLLOW_MIN="${AMUX_UPDATE_FOLLOW_MIN:-0}"
WEB_USERS="${AMUX_WEB_USERS:-}"
FLEET_ENV=/etc/amux/fleet.env
FLEET=0
if [[ -f "$FLEET_ENV" ]]; then
  set -a; . "$FLEET_ENV"; set +a
  FLEET=1
  DOMAIN="${AMUX_SLUG:?fleet.env has no AMUX_SLUG}.${AMUX_CUSTOMER_DOMAIN:-amux.io}"
fi
LOG=/var/log/amux-desktop-setup.log
PRIVATE="${AMUX_PRIVATE:-0}"
if [[ "$PRIVATE" == 1 && -z "$DOMAIN" ]]; then DOMAIN=localhost; fi

EDGE="${AMUX_EDGE:-}"
NO_DESKTOP="${AMUX_NO_DESKTOP:-0}"
NO_SSH="${AMUX_NO_SSH:-0}"

log() { echo "[amux-desktop] $(date '+%H:%M:%S') $*" | tee -a "$LOG"; }
[[ $EUID -eq 0 ]] || { echo "run as root" >&2; exit 1; }
# Root's own record, new or left by an earlier run: the amux user (every worker) must not read it (Mythos 12-20 F3).
touch "$LOG"; chmod 600 "$LOG"
# What root runs or installs comes from beside this script, or from a checkout only root can write
# (update.sh keeps it current), never from the user's checkout.
ROOT_SRC=/opt/amux/src
root_src() {
  install -d -o root -g root -m 755 /opt/amux
  for _ in 1 2 3; do
    [[ -d "$ROOT_SRC/.git" ]] && break
    rm -rf "$ROOT_SRC"; git clone -q --depth 1 --branch main https://github.com/mixpeek/amux.git "$ROOT_SRC" || sleep 5
  done
  [[ -d "$ROOT_SRC/.git" ]] || { echo "FATAL: could not clone the root-owned checkout to $ROOT_SRC; run this again" >&2; return 1; }
  chown -R root:root "$ROOT_SRC"; chmod -R go-w "$ROOT_SRC"
}
SELF_DIR=""; [[ -f "$0" ]] && SELF_DIR="$(dirname "$(readlink -f "$0")")"
beside() {  # the path of one cloud/desktop file root may use
  if [[ -n "$SELF_DIR" && -f "$SELF_DIR/$1" ]]; then echo "$SELF_DIR/$1"; return; fi
  root_src && echo "$ROOT_SRC/cloud/desktop/$1"
}
others_can_write() {  # prints the first of a path and the folders above it that anyone but root can change
  local p="$1"
  while :; do
    if [[ "$(stat -c %u "$p")" != 0 || -n "$(find "$p" -maxdepth 0 -perm /022)" ]]; then echo "$p"; return 0; fi
    [[ "$p" == / ]] && return 1
    p="$(dirname "$p")"
  done
}
if [[ -n "$SELF_DIR" ]] && { bad="$(others_can_write "$(readlink -f "$0")")" || bad="$(others_can_write "$(readlink -f "$(dirname "$0")")")"; }; then
  # A new server's first boot starts this from the image's checkout before anyone can sign in: go on
  # from the root-owned copy. Once a sign-in exists, refuse.
  if [[ ! -s /etc/amux-door/users && -z "${AMUX_BOOTSTRAP_HANDED:-}" ]]; then
    log "verdict=bootstrap_handed_to_root_copy: someone other than root can write $bad"
    root_src; export AMUX_BOOTSTRAP_HANDED=1
    exec bash "$ROOT_SRC/cloud/desktop/bootstrap.sh"
  fi
  log "FATAL: verdict=bootstrap_refused_writable_path: someone other than root can write $bad. Run: bash $ROOT_SRC/cloud/desktop/bootstrap.sh"
  exit 1
fi
# Scratch space only root can write (the user may read it), never a fixed name in /tmp.
STAGE=$(mktemp -d /var/lib/amux-bootstrap.XXXXXX); chmod 755 "$STAGE"; CID=""
trap '[[ -z "$CID" ]] || docker rm -f "$CID" >/dev/null 2>&1 || true; rm -rf "$STAGE"' EXIT
# NO SECRET IS EVER AN ARGUMENT: every worker can read every process's arguments. curl takes one as a
# config line on stdin: curl_line header "Cookie: ..." | curl -K - ...
# A value holding a line break is refused: the next line would be an option of its own, and
# "output = /etc/cron.d/x" is a file written by root.
curl_line() {
  [[ "$2" != *[[:cntrl:]]* ]] || { echo "FATAL: verdict=curl_line_refused: a control character in a curl $1" >&2; return 1; }
  local v="${2//\\/\\\\}"; printf '%s = "%s"\n' "$1" "${v//\"/\\\"}"
}
IMAGE_BUILD="${AMUX_IMAGE_BUILD:-0}"
[[ -n "$DOMAIN" || "$IMAGE_BUILD" == 1 ]] || { echo "AMUX_DOMAIN is required (the name Caddy gets a cert for)" >&2; exit 1; }
[[ -z "$EDGE" || "$EDGE" == aws-alb ]] || { echo "AMUX_EDGE must be aws-alb or unset" >&2; exit 1; }
case "$UPDATES" in image|source|pinned) ;; *) echo "AMUX_UPDATES must be image, source or pinned" >&2; exit 1 ;; esac
# Checked before the first change, so a typo never leaves half a server, and a re-run that forgot a
# setting never turns a locked server back into an ordinary one.
if [[ "$EDGE" != aws-alb && -e /etc/amux-door/alb.json ]]; then
  echo "verdict=alb_mode_downgrade_refused: people sign in to this server through its load balancer; re-run with AMUX_EDGE=aws-alb" >&2; exit 1
fi
if [[ "$UPDATES" != pinned && -s /etc/amux/updates ]]; then
  echo "verdict=pinned_downgrade_refused: this server is pinned (/etc/amux/updates); re-run with AMUX_UPDATES=pinned" >&2; exit 1
fi
if [[ "$EDGE" == aws-alb ]]; then
  [[ "$FLEET" == 0 && "$PRIVATE" == 0 && "$IMAGE_BUILD" == 0 ]] || { echo "AMUX_EDGE=aws-alb is a standalone server of its own" >&2; exit 1; }
  for v in AMUX_ALB_ARN AMUX_ALB_CLIENT_ID AMUX_ALB_ISSUER AMUX_ALB_REGION AMUX_ALB_LOGOUT_URL AMUX_VPC_CIDR AMUX_ALB_CIDRS AMUX_EGRESS_DOMAINS AMUX_OWNER_EMAILS; do
    [[ -n "${!v:-}" ]] || { echo "AMUX_EDGE=aws-alb needs $v" >&2; exit 1; }
  done
  for v in AMUX_WEB_USERS AMUX_IP_ALLOWLIST AMUX_ENTRY_SECRET AMUX_GITHUB_REPOS AMUX_SSH_KEYS TS_AUTHKEY; do
    [[ -z "${!v:-}" ]] || { echo "$v does not work on a server behind the load balancer; leave it out" >&2; exit 1; }
  done
  [[ "$DOMAIN" =~ ^[a-z0-9.-]+$ ]] || { echo "AMUX_DOMAIN is not a plain host name" >&2; exit 1; }
  python3 -c 'import ipaddress,sys; n=ipaddress.ip_network(sys.argv[1]); sys.exit(0 if n.version==4 and n.is_private and n.prefixlen>=16 else 1)' "$AMUX_VPC_CIDR" 2>/dev/null \
    || { echo "AMUX_VPC_CIDR must be a private IPv4 range, /16 or smaller" >&2; exit 1; }
  ALB_CIDRS="${AMUX_ALB_CIDRS//,/ }"
  # Inside the network, and never a range this server's own address is in: a worker that calls the
  # server by that address would look like the load balancer.
  # shellcheck disable=SC2086
  python3 -c 'import ipaddress as i, sys
vpc, own = i.ip_network(sys.argv[1]), [i.ip_address(a) for a in sys.argv[2].split() if ":" not in a]
nets = [i.ip_network(n) for n in sys.argv[3:]]
sys.exit(0 if nets and all(n.subnet_of(vpc) and not any(a in n for a in own) for n in nets) else 1)' "$AMUX_VPC_CIDR" "$(hostname -I 2>/dev/null)" $ALB_CIDRS 2>/dev/null \
    || { echo "AMUX_ALB_CIDRS must list subnets of $AMUX_VPC_CIDR that this server is not in" >&2; exit 1; }
  for d in ${AMUX_EGRESS_DOMAINS//,/ }; do
    [[ "$d" =~ ^(\*\.)?([a-z0-9]([a-z0-9-]*[a-z0-9])?\.)+[a-z][a-z0-9-]*[a-z0-9]$ ]] || { echo "AMUX_EGRESS_DOMAINS: '$d' is not a domain" >&2; exit 1; }
  done
  for m in ${AMUX_MEMBERS:-}; do
    [[ "$m" =~ ^[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+:(global|group[:=][A-Za-z0-9_-]+)$ ]] \
      || { echo "AMUX_MEMBERS: '$m' is not email:global or email:group:<name>" >&2; exit 1; }
  done
  for u in ${AMUX_STAFF_USERS//,/ }; do
    [[ "$u" =~ ^[a-z][a-z0-9-]{1,30}$ && ! "$u" =~ ^(root|amux|amux-door|ssm-user|proxy|caddy|ubuntu)$ ]] && { ! id "$u" &>/dev/null || [[ $(id -u "$u") -ge 1000 ]]; } \
      || { echo "AMUX_STAFF_USERS: '$u' is not a name for a person's Linux user" >&2; exit 1; }
  done
  AMUX_SKIP_GROK="${AMUX_SKIP_GROK:-1}"   # its installer is a script piped from the web, at whatever version it is that day
fi
if [[ "$UPDATES" == pinned ]]; then
  [[ "$IMAGE" =~ ^ghcr\.io/mixpeek/amux@sha256:[0-9a-f]{64}$ ]] \
    || { echo "AMUX_UPDATES=pinned needs AMUX_IMAGE=ghcr.io/mixpeek/amux@sha256:<digest>, never a tag" >&2; exit 1; }
  [[ -z "${AMUX_SERVER_BINARY:-}" && "${AMUX_SKIP_PACKAGES:-0}" != 1 ]] || { echo "AMUX_UPDATES=pinned installs the signed image only" >&2; exit 1; }
fi
[[ -n "$WEB_USERS" || "$FLEET" == 1 || "$IMAGE_BUILD" == 1 || "$EDGE" == aws-alb ]] || { echo "AMUX_WEB_USERS is required, e.g. 'ethan:pw:owner@x.com morgan:pw:morgan@y.com'" >&2; exit 1; }
[[ "$FLEET" == 0 || -n "${AMUX_OWNER_EMAIL:-}" ]] || { echo "fleet.env has no AMUX_OWNER_EMAIL" >&2; exit 1; }

# ── Swap ──
# The Linux amux box OOM-killed chromium and rustc with zero swap configured
# (scripts/amux-xvfb.service.template). An 8 GB VM running XFCE, Chrome and a
# few Claude processes needs the headroom.
if ! swapon --show | grep -q /swapfile; then
  log "creating ${SWAP_GB}G swapfile"
  fallocate -l "${SWAP_GB}G" /swapfile
  chmod 600 /swapfile
  mkswap /swapfile >/dev/null
  swapon /swapfile
  grep -q '^/swapfile' /etc/fstab || echo '/swapfile none swap sw 0 0' >> /etc/fstab
fi

# ── Packages ──
if [[ "${AMUX_SKIP_PACKAGES:-0}" == 1 ]]; then
  log "packages: skipped (AMUX_SKIP_PACKAGES=1, prepared image)"
else
log "installing desktop, xrdp, caddy and amux runtime deps"
# Wait for the dpkg lock instead of failing on it: a new cloud VM runs its own first-boot apt
# (guest agent, unattended upgrades, a Tailscale install) while this starts.
echo 'DPkg::Lock::Timeout "600";' > /etc/apt/apt.conf.d/90amux-lock-wait
# No recommended extras: they pulled 735 packages into a server (printers, iPhone USB, speech
# recognition) and one of them, usbmuxd, failed dpkg on a fresh Hetzner Ubuntu 24.04 and stopped the
# golden image build (2026-10-14). One repair-and-retry covers a transient dpkg failure.
apt_install() {
  apt-get install -y -qq --no-install-recommends "$@" && return 0
  log "apt install failed once; repairing and retrying: $*"
  dpkg --configure -a || true
  apt-get -f install -y -qq --no-install-recommends || true
  apt-get install -y -qq --no-install-recommends "$@"
}
apt-get update -qq
DESKTOP_PKGS="xfce4 xfce4-terminal xfce4-goodies dbus-x11 xrdp xorgxrdp"
if [[ "$NO_DESKTOP" == 1 ]]; then DESKTOP_PKGS=""; log "no desktop (AMUX_NO_DESKTOP=1): XFCE and RDP are left out"; fi
# ffmpeg and pip are left out of a customer's own server: amux runs without them there (a video or HEIC preview says no
# converter is installed), and Ubuntu fixes ffmpeg's weaknesses for its paying subscribers only.
MEDIA_PKGS="python3-pip ffmpeg"
if [[ "$EDGE" == aws-alb ]]; then DESKTOP_PKGS+=" squid iptables"; MEDIA_PKGS=""; fi   # squid: egress.sh
# shellcheck disable=SC2086  # a list of package names
apt_install $DESKTOP_PKGS $MEDIA_PKGS dbus-user-session python3-cryptography \
  tmux git curl wget jq unzip python3 python3-yaml ripgrep procps \
  openssh-client gettext-base build-essential ca-certificates gnupg ufw docker.io bubblewrap socat \
  debian-keyring debian-archive-keyring apt-transport-https \
  fonts-noto fonts-noto-color-emoji

if [[ "$EDGE" == aws-alb ]] && dpkg -s ffmpeg python3-pip 2>/dev/null | grep -q '^Status: install ok'; then
  # A server built before they were left out. What they alone brought goes with them.
  { apt-get purge -y -qq ffmpeg python3-pip && apt-get autoremove -y -qq --purge; } >/dev/null \
    && log "verdict=unused_packages_removed: ffmpeg, python3-pip" || log "WARN: verdict=unused_packages_kept: apt could not remove ffmpeg and python3-pip"
fi

if ! command -v caddy &>/dev/null; then
  curl -fsSL https://dl.cloudsmith.io/public/caddy/stable/gpg.key | gpg --dearmor -o /usr/share/keyrings/caddy-stable-archive-keyring.gpg
  curl -fsSL https://dl.cloudsmith.io/public/caddy/stable/debian.deb.txt > /etc/apt/sources.list.d/caddy-stable.list
  apt-get update -qq && apt_install caddy
fi

# The system libraries the Craft apps' Linux command-line builds load (update.sh re-runs this when
# the list changes). From beside this script, else the root-owned checkout.
deps="$SELF_DIR/../../scripts/tools/linux-runtime-deps.sh"
[[ -n "$SELF_DIR" && -f "$deps" ]] || { root_src && deps="$ROOT_SRC/scripts/tools/linux-runtime-deps.sh"; }
bash "$deps" >/dev/null || log "WARN: the Craft apps' system libraries did not install; update.sh retries"

# Google Chrome from Google's repo. Ubuntu's chromium is a snap, and snaps
# misbehave inside an xrdp session.
if ! command -v google-chrome &>/dev/null; then
  log "installing Google Chrome"
  curl -fsSL https://dl.google.com/linux/linux_signing_key.pub | gpg --dearmor -o /usr/share/keyrings/google-chrome.gpg
  echo "deb [arch=amd64 signed-by=/usr/share/keyrings/google-chrome.gpg] https://dl.google.com/linux/chrome/deb/ stable main" \
    > /etc/apt/sources.list.d/google-chrome.list
  apt-get update -qq && apt_install google-chrome-stable
fi

# Node 22 + Claude Code CLI
if ! command -v node &>/dev/null; then
  log "installing Node 22"
  curl -fsSL https://deb.nodesource.com/setup_22.x | bash - >/dev/null
  apt_install nodejs
fi
command -v claude &>/dev/null || npm install -g @anthropic-ai/claude-code >/dev/null
# The other coding CLIs a customer can sign in to (plan 8.4).
command -v codex &>/dev/null || npm install -g @openai/codex >/dev/null
command -v gemini &>/dev/null || npm install -g @google/gemini-cli >/dev/null
fi

# Codex runs every worker command inside its own bubblewrap sandbox, which needs an unprivileged
# user namespace. Ubuntu 24.04 blocks those through AppArmor, so on a Cloud server every Codex
# command failed, even `pwd` ("bwrap: loopback: Failed RTM_NEWADDR", codex e2e round 3, C6-3).
# The server is single tenant, so allow them and let Codex's sandbox work. update.sh does the same for existing servers.
if [[ -f /proc/sys/kernel/apparmor_restrict_unprivileged_userns ]]; then
  echo 'kernel.apparmor_restrict_unprivileged_userns = 0' > /etc/sysctl.d/60-amux-codex-sandbox.conf
  sysctl -q -p /etc/sysctl.d/60-amux-codex-sandbox.conf || echo "WARN: user namespaces still restricted; Codex workers cannot run commands"
fi

# ── User ──
if ! id "$USER_NAME" &>/dev/null; then
  log "creating user $USER_NAME"
  if [[ "$NO_DESKTOP" == 1 ]]; then
    # Nobody signs in as this user, and it is every AI worker: no password, no sudo.
    useradd -m -s /bin/bash "$USER_NAME"
  else
  useradd -m -s /bin/bash -G sudo "$USER_NAME"
  PW="${AMUX_PASSWORD:-$(openssl rand -base64 18)}"
  echo "$USER_NAME:$PW" | chpasswd
  # Never into the log (mixpeek-dev, 2026-10-31: the log printed it in the clear).
  if [[ -z "${AMUX_PASSWORD:-}" ]]; then
    install -m 600 /dev/null /root/amux-rdp-password && printf '%s\n' "$PW" > /root/amux-rdp-password
    log "RDP password for $USER_NAME written to /root/amux-rdp-password (root only)"
  fi
  fi
fi
HOME_DIR=$(getent passwd "$USER_NAME" | cut -d: -f6)
as_user() { sudo -u "$USER_NAME" -H "$@"; }
# ROOT NEVER OPENS A PATH UNDER THE USER'S HOME, as in update.sh (security review 2026-12-18). This
# script is re-run on live servers, where every worker runs as that user and can put a link at any
# name there. These helpers do the work as the user. test_bootstrap_home_writes.sh checks it.
user_has() { as_user grep -q "$@" 2>/dev/null; }
user_append() { printf '%s\n' "$2" | as_user tee -a "$1" >/dev/null; }
user_put() {  # stdin becomes this file, mode $2; whatever held the name is replaced, never followed
  as_user bash -c 'set -e; umask 077; rm -f -- "$1.new"; cat > "$1.new"; chmod "$2" "$1.new"; mv -fT -- "$1.new" "$1"' _ "$1" "${2:-644}"
}
# A named pipe or a device where one of these files belongs would leave setup waiting on it for ever.
user_plain_files() {
  local f
  for f in "$@"; do
    as_user test ! -e "$HOME_DIR/$f" || as_user test -f "$HOME_DIR/$f" || {
      echo "FATAL verdict=bootstrap_refused_not_a_file: $HOME_DIR/$f is not a regular file; remove it, then run this again" >&2; return 1; }
  done
}
user_jq() {  # file, then jq's own arguments
  as_user bash -c 'set -e; f=$1; shift; [ -s "$f" ] || echo "{}" > "$f"; jq "$@" "$f" > "$f.tmp"; mv -fT -- "$f.tmp" "$f"' _ "$@"
}
# Every directory under the user's home is the USER's, including parents. A root-owned ~/.local made
# Chrome die with "mkdir ~/.local/share: Permission denied" (first run).
user_plain_files .profile .gitconfig .claude.json .claude.json.tmp .claude/settings.json .claude/settings.json.tmp \
  .amux/server.env .amux/server.env.tmp .ssh/authorized_keys .ssh/known_hosts .ssh/config || exit 1
for d in .local .local/bin .local/share .config .cache; do as_user mkdir -p "$HOME_DIR/$d"; done

# ── Grok Build CLI: xAI's own installer into the user's ~/.grok, linked onto the system PATH that
# the server's systemd unit sees (claude, codex and gemini are npm globals in /usr/bin). ──
if [[ "${AMUX_SKIP_GROK:-0}" != 1 ]]; then
  if [[ -x "$HOME_DIR/.grok/bin/grok" ]] || as_user bash -c 'curl -fsSL https://x.ai/cli/install.sh | bash' >/dev/null 2>&1; then
    ln -sf "$HOME_DIR/.grok/bin/grok" /usr/local/bin/grok
    log "grok: installed at $HOME_DIR/.grok/bin/grok"
  else
    log "WARN: grok install failed (curl -fsSL https://x.ai/cli/install.sh | bash, as $USER_NAME)"
  fi
fi

# ── xrdp → XFCE ──
if [[ "$NO_DESKTOP" != 1 ]]; then
echo "startxfce4" | user_put "$HOME_DIR/.xsession"
# xrdp reads the TLS key through the ssl-cert group.
adduser xrdp ssl-cert >/dev/null 2>&1 || true
# Private: RDP on loopback only, reached through the same SSH forward as everything else.
if [[ "$PRIVATE" == 1 && -f /etc/xrdp/xrdp.ini ]]; then
  sed -i '0,/^port=/s#^port=.*#port=tcp://127.0.0.1:3389#' /etc/xrdp/xrdp.ini
  systemctl restart xrdp >/dev/null 2>&1 || true
fi
systemctl enable --now xrdp >/dev/null

# Chrome opens on login with a CDP port on loopback, so an agent on this box
# drives the browser you see (`amux cdp`, playwright connectOverCDP). One
# profile dir, so sign-ins persist across reconnects.
as_user mkdir -p "$HOME_DIR/.config/autostart"
user_put "$HOME_DIR/.config/autostart/chrome-cdp.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=Chrome (CDP 9222)
Exec=google-chrome --remote-debugging-address=127.0.0.1 --remote-debugging-port=9222 --user-data-dir=$HOME_DIR/.config/chrome-amux --no-first-run https://localhost:8824
X-GNOME-Autostart-enabled=true
EOF
fi

# ── Tailscale (optional) ──
if [[ -n "${TS_AUTHKEY:-}" ]]; then
  command -v tailscale &>/dev/null || curl -fsSL https://tailscale.com/install.sh | sh >/dev/null
  if ! tailscale status &>/dev/null; then
    install -m 600 /dev/null "$STAGE/ts-key"; printf '%s' "$TS_AUTHKEY" > "$STAGE/ts-key"
    tailscale up --auth-key "file:$STAGE/ts-key" --hostname "amux-${DOMAIN%%.*}" --ssh
    rm -f "$STAGE/ts-key"
  fi
fi

# ── Firewall: public SSH + HTTPS only. amux's 8824 and RDP's 3389 stay closed;
# Caddy reaches amux on loopback, and RDP goes through an SSH tunnel. ──
ufw default deny incoming >/dev/null
ufw default allow outgoing >/dev/null
if [[ "$NO_SSH" != 1 ]]; then ufw allow 22/tcp >/dev/null; fi   # edge-harden.sh closes it otherwise
if [[ "$EDGE" == aws-alb ]]; then
  # Only the subnets the load balancer is in. The security group says the same; this holds without it.
  for n in $ALB_CIDRS; do ufw allow proto tcp from "$n" to any port 443,8443 comment amux-alb >/dev/null; done
elif [[ "$PRIVATE" != 1 ]]; then   # private: no web port at all, SSH is the only way in
ufw allow 80/tcp >/dev/null    # ACME http-01 challenge + redirect to 443
ufw allow 443/tcp >/dev/null
ufw allow 8443/tcp >/dev/null   # apps inside amux, on their own origin (caddy-apps-origin.caddy)
fi
ip link show tailscale0 &>/dev/null && ufw allow in on tailscale0 >/dev/null
ufw --force enable >/dev/null

# ── amux: prebuilt binaries from the CI image, never compiled here ──
# A release build of amux-server takes ~27 minutes and several GB of RAM on a
# 4-thread box (CLAUDE.md, offloading section). The ghcr image already carries
# the CI-built binary, linked against bookworm's glibc 2.36, which runs here.
BIN_DIR="$HOME_DIR/.local/bin"
as_user mkdir -p "$BIN_DIR"
# Any prepared golden image already has them: a fleet server and a standalone amux Cloud server
# (cloud/start, 2026-10-17) both skip the docker pull.
if [[ "${AMUX_SKIP_PACKAGES:-0}" == 1 && -x "$BIN_DIR/amux-server-rs" ]]; then
  log "binaries: baked into the image"
  IMAGE_ID=baked
else
if [[ "$UPDATES" == pinned ]]; then
  # Checked before anything from it runs, and there is no way to skip it.
  VERIFY_SH="$(beside image-verify.sh)"
  # shellcheck source=/dev/null
  . "$VERIFY_SH"
  amux_image_signed "${IMAGE#*@}" || { log "FATAL: verdict=image_signature_refused: ${IMAGE#*@} is not an image amux's CI built and signed"; exit 1; }
  log "verdict=image_signature_verified digest=${IMAGE#*sha256:}"
fi
log "pulling $IMAGE for its binaries"
docker pull -q "$IMAGE" >/dev/null
CID=$(docker create "$IMAGE")
install_bin() {  # source name: staged where only root can write, then renamed into place as the user
  install -m 755 "$1" "$STAGE/$2"
  as_user rm -f "$BIN_DIR/$2.new"
  as_user install -m 755 "$STAGE/$2" "$BIN_DIR/$2.new"
  as_user mv -fT "$BIN_DIR/$2.new" "$BIN_DIR/$2"
}
for b in amux-server-rs amux-rs; do
  # Source mode: the auto-builder owns the installed binary once it exists;
  # the image only seeds a first boot. Overwriting it here would put an older
  # server back on every re-run of this script.
  if [[ "$UPDATES" == source && -x "$BIN_DIR/$b" ]]; then continue; fi
  docker cp "$CID:/usr/local/bin/$b" "$STAGE/from-image"
  install_bin "$STAGE/from-image" "$b"
done
# A box running a build that is not on the published image yet (a branch
# under test) names it here, so a re-run does not silently put the image's
# older server back.
if [[ -n "${AMUX_SERVER_BINARY:-}" && "$UPDATES" != source ]]; then
  [[ -x "$AMUX_SERVER_BINARY" ]] || { log "FATAL: AMUX_SERVER_BINARY=$AMUX_SERVER_BINARY is not an executable"; exit 1; }
  install_bin "$AMUX_SERVER_BINARY" amux-server-rs
  log "server binary from AMUX_SERVER_BINARY=$AMUX_SERVER_BINARY ($(sha256sum "$AMUX_SERVER_BINARY" | cut -c1-12)), not the image"
fi
IMAGE_ID=$(docker image inspect -f '{{.Id}}' "$IMAGE" | cut -c8-19)
fi

# Checkout for the bash CLI, worker templates and the systemd unit template.
SRC="$HOME_DIR/Dev/amux"
[[ -d "$SRC/.git" ]] || as_user git clone -q "$REPO" "$SRC"
as_user make -C "$SRC" install-cli BIN_DIR="$BIN_DIR" >/dev/null
user_has '.local/bin' "$HOME_DIR/.profile" || user_append "$HOME_DIR/.profile" 'export PATH="$HOME/.local/bin:$PATH"'

# ── Golden image: backup tools, the door and the fleet agent, then stop ──
if [[ "$IMAGE_BUILD" == 1 || "$FLEET" == 1 ]]; then
  command -v restic &>/dev/null || apt_install restic >/dev/null
  # "Add to my tailnet" in Settings drives tailscale as the amux user (plan 8.5).
  command -v tailscale &>/dev/null || curl -fsSL https://tailscale.com/install.sh | sh >/dev/null
  systemctl enable --now tailscaled >/dev/null 2>&1 || true
  if [[ "$FLEET" == 1 ]]; then
    tailscale set --operator="$USER_NAME" >/dev/null 2>&1 || log "WARN: tailscale set --operator failed; Add to my tailnet will report it"
  fi
  if ! command -v litestream &>/dev/null; then
    # Installing a package runs its scripts as root, so only this exact file is installed. A new
    # version needs its own sha256 (the release publishes none; taken from the file 2026-12-18).
    LV=v0.3.13; LV_SHA=9b05043523c1fb1c4f9800623adf0015683da7fdd55e19b9fe5d28f63fae96b4
    curl -fsSL -o "$STAGE/litestream.deb" "https://github.com/benbjohnson/litestream/releases/download/$LV/litestream-$LV-linux-amd64.deb"
    echo "$LV_SHA  $STAGE/litestream.deb" | sha256sum -c --status \
      || { log "FATAL: verdict=litestream_checksum_mismatch: $LV is not the file this script expects; not installed"; exit 1; }
    apt-get install -y -qq --no-install-recommends "$STAGE/litestream.deb" >/dev/null   # apt waits for the lock (above), dpkg does not
  fi
  install -d -m 755 /opt/amux /etc/amux
  for f in bootstrap.sh door.py fleet_agent.py; do
    # Fleet mode runs from /opt/amux itself; install refuses to copy a file onto itself, and
    # under set -e that failed every first boot (second real customer run, 2026-10-14).
    [[ -f "$SELF_DIR/$f" && "$SELF_DIR/$f" -ef "/opt/amux/$f" ]] && continue
    [[ -f "$SELF_DIR/$f" ]] && install -m 755 "$SELF_DIR/$f" "/opt/amux/$f"
  done
  cat > /etc/systemd/system/litestream.service <<'UNIT'
[Unit]
Description=litestream: amux.db to this server's own R2 bucket every 60 s
After=network-online.target
ConditionPathExists=/etc/amux/litestream.yml
[Service]
ExecStart=/usr/bin/litestream replicate -config /etc/amux/litestream.yml
Restart=always
RestartSec=5
[Install]
WantedBy=multi-user.target
UNIT
  cat > /etc/systemd/system/amux-fleet-agent.service <<'UNIT'
[Unit]
Description=amux Cloud fleet agent (heartbeat, certificate, backups, releases)
After=network-online.target
Wants=network-online.target
ConditionPathExists=/etc/amux/fleet.env
[Service]
ExecStart=/usr/bin/python3 /opt/amux/fleet_agent.py run
Restart=always
RestartSec=10
[Install]
WantedBy=multi-user.target
UNIT
  systemctl daemon-reload
  systemctl enable amux-fleet-agent.service litestream.service >/dev/null 2>&1 || true
fi
if [[ "$IMAGE_BUILD" == 1 ]]; then
  # Nothing customer-specific may be in the snapshot: cloud-init runs again on
  # first boot and writes fleet.env; host keys and machine-id are regenerated.
  cloud-init clean --logs >/dev/null 2>&1 || true
  rm -f /etc/ssh/ssh_host_* /etc/amux/fleet.env /etc/amux/origin.* /var/lib/amux-fleet/* 2>/dev/null || true
  # The builder's SSH key must not ride into every customer server (found on the fifth image,
  # 2026-10-14). Customer servers get keys from the control plane at creation, if at all.
  rm -f /root/.ssh/authorized_keys /home/*/.ssh/authorized_keys 2>/dev/null || true
  truncate -s 0 /etc/machine-id
  # A builder created without an SSH key gets a root password Hetzner marks expired; the snapshot
  # would keep it and refuse every non-interactive SSH login on customer servers.
  chage -d "$(date +%F)" -M 99999 root 2>/dev/null || true
  # Never run the server binary here: it has no --version flag and would start serving, so the
  # build would never reach poweroff (the third real build hung exactly there, 2026-10-14).
  log "golden image prepared: amux-server-rs $(sha256sum "$BIN_DIR/amux-server-rs" | cut -c1-12)"
  exit 0
fi

# ── server.env: credentials and tenant settings, read by the server at start ──
AMUX_HOME_DIR="$HOME_DIR/.amux"
as_user install -d -m 700 "$AMUX_HOME_DIR"
ENV_FILE="$AMUX_HOME_DIR/server.env"
as_user bash -c 'umask 077; touch "$1"' _ "$ENV_FILE"
env_without() {  # drop KEY, then add whatever arrives on stdin (a value is never an argument)
  as_user bash -c 'set -e; umask 077; { grep -v "^$2=" "$1" || true; cat; } > "$1.tmp"; mv -fT -- "$1.tmp" "$1"' _ "$ENV_FILE" "$1"
}
set_env() { printf '%s=%s\n' "$1" "$2" | env_without "$1"; }  # replace-or-append one KEY=value line
# CLAUDE LOGIN: a subscription token wins. A key in server.env reaches every worker's
# environment and Claude Code bills it (mixpeek-dev, 2026-10-31: workers hit the key's workspace
# cap while a subscription token sat unused), so with both given the key stays out of the
# workers' environment. AMUX_PREFER_API_KEY=1 keeps the key.
API_KEY_FOR_WORKERS="${ANTHROPIC_API_KEY:-}"
if [[ -n "${CLAUDE_CODE_OAUTH_TOKEN:-}" ]]; then
  set_env CLAUDE_CODE_OAUTH_TOKEN "$CLAUDE_CODE_OAUTH_TOKEN"
  if [[ "${AMUX_PREFER_API_KEY:-0}" != 1 ]]; then
    API_KEY_FOR_WORKERS=""
    env_without ANTHROPIC_API_KEY </dev/null
    log "Claude: workers use the subscription token (ANTHROPIC_API_KEY left out; AMUX_PREFER_API_KEY=1 to bill the key)"
  fi
fi
[[ -n "$API_KEY_FOR_WORKERS" ]] && set_env ANTHROPIC_API_KEY "$API_KEY_FOR_WORKERS"
# A customer box: the server's own invariant/disk cards are operator noise on
# the customer's board (same reasoning as the cloud image, AMUX-3014).
[[ "${AMUX_TENANT:-1}" == "1" ]] && set_env AMUX_OPS_HEALTH_CARDS 0
# Caddy is the only door, and it reaches amux from loopback. With amux's own
# bearer token on, the server treats every proxied browser as local, injects
# the token into the page, and the SPA then sends "Authorization: Bearer ..."
# on every API call, which replaces the browser's Basic credentials, so Caddy
# 401s the whole dashboard (first real run). Same arrangement as the cloud
# containers behind their gateway: amux auth off, 8824 closed by ufw.
set_env AMUX_AUTH_TOKEN none
# amux on loopback on every host. Caddy reaches it at 127.0.0.1 either way, and with auth off
# behind the door a public bind left ufw as the only layer between the internet and owner access
# on 8824/8825 (security review 2026-12-14 #3).
set_env AMUX_RS_BIND 127.0.0.1
# amux Cloud: Settings links the owner to billing and account deletion (the signup sets it).
[[ -n "${AMUX_ACCOUNT_URL:-}" ]] && set_env AMUX_ACCOUNT_URL "$AMUX_ACCOUNT_URL"
# The address workers build links from (static_files/public_links.rs): without it a worker
# handed the owner a link on the raw IP (sandbox, 2026-10-25).
[[ -n "$DOMAIN" && "$PRIVATE" != 1 ]] && set_env AMUX_PUBLIC_URL "https://$DOMAIN"
# Where Google and Slack send the browser back after a connector sign-in: the domain, since
# nothing reaches this server at localhost (sandbox, 2026-10-28: "i cant connect gmail").
[[ -n "$DOMAIN" && "$PRIVATE" != 1 ]] && set_env AMUX_OAUTH_ORIGIN "https://$DOMAIN"
# Apps inside amux run on their own origin (static_files/apps_origin.rs): Caddy serves the
# apps listener (amux's port + 1) at https://<domain>:8443.
[[ -n "$DOMAIN" && "$PRIVATE" != 1 ]] && set_env AMUX_APPS_URL "https://$DOMAIN:8443"
# The workers' one way out (egress.sh). In server.env, so the server and every worker it starts have it.
if [[ "$EDGE" == aws-alb ]]; then
  for v in HTTPS_PROXY https_proxy; do set_env $v http://127.0.0.1:3128; done
  for v in NO_PROXY no_proxy; do set_env $v localhost,127.0.0.1,::1; done
  set_env NODE_USE_ENV_PROXY 1   # Node reads the two above only when told to
  # Every check amux ships as "report first" refuses here from the start: a customer's new server has no old habits to break.
  # A worker proves itself with its own token, an app with its own, and being on this machine proves nothing.
  for v in WORKER_IDENTITY LOOPBACK_TRUST CONNECTOR_TOKEN_SCOPE PUBLISHED_APP_API EMAIL_APPROVAL_SCOPE CAPABILITIES SCHEDULE_AUTHORITY CUSTOMER_ISOLATION; do
    set_env "AMUX_$v" enforce
  done
  # Each worker runs where the rest of the home, and all of amux's own files, are not there: the owner's proof above all.
  # Folders two workers share are granted by name (AMUX_CAP_FOLDERS), routes of amux's API beyond the short list by
  # AMUX_CAP_ROUTES. No program may type into a terminal it was started from.
  echo 'dev.tty.legacy_tiocsti = 0' > /etc/sysctl.d/61-amux-terminal.conf
  sysctl -q -p /etc/sysctl.d/61-amux-terminal.conf || echo "WARN: this kernel does not have the terminal input setting"
  as_user bash -c 'set -e; f=~/.amux/amux.env; umask 077; touch "$f"; grep -q "^AMUX_CAP_ISOLATION=" "$f" || echo AMUX_CAP_ISOLATION=boundary >> "$f"'
fi
# A pinned server changes only through update.sh --to, never from the dashboard's Pull button.
if [[ "$UPDATES" == pinned ]]; then env_without AMUX_REPO_DIR </dev/null; env_without AMUX_ACTIVATION_ROLLBACK </dev/null; fi
# Source mode: the Pull button and the served-commit check find the checkout.
[[ "$UPDATES" == source ]] && set_env AMUX_REPO_DIR "$SRC"
# One owner, one checkout: Pull from remote sends local amux changes upstream as a pull
# request (amux contribute), then replaces them with remote main.
set_env AMUX_PULL_SENDS_LOCAL_AS_PR 1
# Source mode follows main's tip as it lands (owner, 2026-10-27), without waiting for CI: the
# builder activates each new commit and puts the previous binary back if the server does not
# report the new commit healthy (scripts/rust-auto-build.sh, AMUX_ACTIVATION_ROLLBACK).
if [[ "$UPDATES" == source ]]; then
  set_env AMUX_DEPLOY_CI_GATE 0
  set_env AMUX_ACTIVATION_ROLLBACK 1
fi
as_user chmod 600 "$ENV_FILE"

# ── Claude Code first-run gates ──
# 1. The --dangerously-skip-permissions acceptance screen (no persisted answer
#    without this flag; a fresh pane would sit there forever, AC-346).
# 2. The "use this API key?" prompt: approval is stored as the key's last 20
#    characters in ~/.claude.json. Merged, never clobbered.
as_user mkdir -p "$HOME_DIR/.claude"
CS="$HOME_DIR/.claude/settings.json"
# 3. Claude's own updater: the CLIs are installed as root, so it can only fail and say so to the
#    customer. update.sh updates all three agent CLIs daily instead.
user_jq "$CS" '. * {"skipDangerousModePermissionPrompt": true, "env": {"DISABLE_AUTOUPDATER": "1"}}'
CJ="$HOME_DIR/.claude.json"; user_jq "$CJ" .
if [[ -n "$API_KEY_FOR_WORKERS" ]]; then
  user_jq "$CJ" --arg k "${API_KEY_FOR_WORKERS: -20}" \
    '.hasCompletedOnboarding = true
     | .customApiKeyResponses.approved = ((.customApiKeyResponses.approved // []) + [$k] | unique)
     | .customApiKeyResponses.rejected = (.customApiKeyResponses.rejected // [])'
fi

# Claude status hooks, as install.sh registers them, so workers report their state from the first
# launch (update.sh re-applies this hourly and says why Codex is left out).
as_user python3 "$SRC/scripts/hooks/install-native-status-hooks.py" --provider claude \
  --settings "$HOME_DIR/.claude/settings.json" --script "$HOME_DIR/.amux/native-status.py" >/dev/null \
  || log "WARN: Claude status hooks not installed"

# ── Server as a systemd user unit, from the same template install.sh uses ──
UNIT_DIR="$HOME_DIR/.config/systemd/user"
as_user mkdir -p "$UNIT_DIR"
# The templates are in the user's checkout, so the user reads them too.
user_template() {  # template variables NAME=value...
  local t="$1" vars="$2"; shift 2
  as_user env "$@" bash -c 'envsubst "$1" < "$2"' _ "$vars" "$SRC/scripts/$t"
}
# The template reads five variables; leaving any out ships a literal
# "$AMUX_HOME" that systemd rejects as a non-absolute path.
user_template amux-server.service.template '$BIN_DIR $SCRIPT_DIR $AMUX_HOME $PORT $HOME' \
  BIN_DIR="$BIN_DIR" SCRIPT_DIR="$SRC" AMUX_HOME="$AMUX_HOME_DIR" PORT=8824 HOME="$HOME_DIR" \
  | user_put "$UNIT_DIR/amux-server.service"
if as_user grep -n '\$[A-Z_]' "$UNIT_DIR/amux-server.service" | grep -v '^[0-9]*:#'; then
  log "FATAL: unsubstituted variable left in amux-server.service (above)"; exit 1
fi
# Without linger a user unit stops at logout and never starts at boot.
loginctl enable-linger "$USER_NAME"
UID_N=$(id -u "$USER_NAME")
# Linger only schedules the user manager. On a fresh box it is not up yet, and
# `systemctl --user` then fails with "Failed to connect to bus", which under
# set -e killed the first real run of this script. Start it and wait for the
# bus socket rather than racing it.
systemctl start "user@$UID_N.service"
for _ in $(seq 1 30); do [[ -S "/run/user/$UID_N/bus" ]] && break; sleep 1; done
[[ -S "/run/user/$UID_N/bus" ]] || { log "FATAL: user manager bus never appeared at /run/user/$UID_N/bus"; exit 1; }
ucl() { as_user XDG_RUNTIME_DIR="/run/user/$UID_N" DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$UID_N/bus" systemctl --user "$@"; }
ucl daemon-reload
ucl enable amux-server.service >/dev/null
ucl restart amux-server.service   # restart, not start: picks up a rotated server.env

# ── Source mode: Rust toolchain + amux's own auto-builder ──
# The builder (scripts/rust-auto-build-authority.sh) builds origin/main in a
# clean detached worktree, installs ~/.local/bin/amux-server-rs, and the server
# adopts its own new binary. "Pull from remote" fetches origin, so a press is a
# deploy. First build on a CPX/CX 4-vCPU box: ~10-15 minutes, then incremental.
if [[ "$UPDATES" == source ]]; then
  apt-get install -y -qq cmake perl pkg-config >/dev/null
  if [[ ! -x "$HOME_DIR/.cargo/bin/cargo" ]]; then
    log "installing the Rust toolchain for $USER_NAME"
    as_user bash -c 'curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal >/dev/null 2>&1'
  fi
  as_user git -C "$SRC" config pull.ff only
  # The builder unit runs scripts from this checkout, so bring it to origin/main
  # first (fast-forward only; a dirty or diverged checkout is left as is).
  as_user git -C "$SRC" pull -q --ff-only 2>/dev/null || log "WARN: checkout $SRC did not fast-forward; builder runs its current scripts"
  for t in amux-builder.service amux-builder.timer; do
    user_template "$t.template" '$SCRIPT_DIR $HOME' SCRIPT_DIR="$SRC" HOME="$HOME_DIR" | user_put "$UNIT_DIR/$t"
  done
  if [[ "$FOLLOW_MIN" =~ ^[1-9][0-9]*$ ]]; then
    user_put "$UNIT_DIR/amux-follow-main.service" <<EOF
[Unit]
Description=amux: fetch origin main so the builder can adopt it
[Service]
Type=oneshot
ExecStart=/usr/bin/git -C $SRC fetch -q origin main
EOF
    user_put "$UNIT_DIR/amux-follow-main.timer" <<EOF
[Unit]
Description=amux: follow origin main every ${FOLLOW_MIN} min
[Timer]
OnBootSec=2min
OnUnitActiveSec=${FOLLOW_MIN}min
[Install]
WantedBy=timers.target
EOF
  else
    as_user rm -f "$UNIT_DIR/amux-follow-main.service" "$UNIT_DIR/amux-follow-main.timer"
  fi
  ucl daemon-reload
  ucl enable --now amux-builder.timer >/dev/null
  if [[ -f "$UNIT_DIR/amux-follow-main.timer" ]]; then
    ucl enable --now amux-follow-main.timer >/dev/null
  else
    ucl disable --now amux-follow-main.timer >/dev/null 2>&1 || true
  fi
  log "follow main: $([[ -f "$UNIT_DIR/amux-follow-main.timer" ]] && echo "every ${FOLLOW_MIN}m ($(ucl is-active amux-follow-main.timer))" || echo "off (updates on Pull)")"
  log "source updates on: builder timer $(ucl is-active amux-builder.timer), checkout $SRC at $(as_user git -C "$SRC" rev-parse --short HEAD)"
fi

# ── Identity: one amux member per web user ──
# Each AMUX_WEB_USERS entry is user:password:email. The email becomes an amux
# invited member (org_invites/org_members, global scope), the server's own
# human identity: it is verified from the amux_member cookie on every request,
# feeds the request log and the board, and is revoked by deleting the member.
# Caddy holds each member's cookie and attaches it after basic auth, so the
# password a person types IS their amux identity, and a browser never sees a
# token it could hand to someone else.
for _ in $(seq 1 30); do curl -sk -m 2 -o /dev/null https://127.0.0.1:8824/health && break; sleep 1; done
# Member tokens live with amux-door, which returns the verified user's token to
# Caddy as X-Amux-Member and re-validates it every minute (cloud/desktop/door.py).
id amux-door &>/dev/null || useradd --system --no-create-home --shell /usr/sbin/nologin amux-door
install -d -m 770 -o root -g amux-door /etc/amux-door
MEMBERS=/etc/amux-door/members           # "user-or-email token" per line
if [[ ! -s "$MEMBERS" && -s /etc/caddy/amux-members ]]; then cp /etc/caddy/amux-members "$MEMBERS"; fi
touch "$MEMBERS"; chown amux-door:amux-door "$MEMBERS"; chmod 600 "$MEMBERS"
member_ok() {  # token still a verified member WITH the wanted scope ("global" or "group:<name>")?
  curl_line header "Cookie: amux_member=$1" | curl -sk -m 5 -K - https://127.0.0.1:8824/api/identity \
    | python3 -c '
import json,sys
d=json.load(sys.stdin); s=d.get("access_scope") or {}
have = "global" if s.get("level")=="global" else "%s:%s" % (s.get("level"), s.get("name"))
sys.exit(0 if d.get("is_local_member") and have==sys.argv[1] else 1)' "${2:-global}" 2>/dev/null
}
member_token() {  # user email scope -> token (reuse when the scope matches, else invite + accept)
  local u="$1" email="$2" scope="${3:-global}" tok body
  tok=$(awk -v u="$u" '$1==u{print $2}' "$MEMBERS")
  if [[ -n "$tok" ]] && member_ok "$tok" "$scope"; then echo "$tok"; return; fi
  # A changed scope goes through a fresh invite: accepting it updates the
  # existing member row (org.rs accept_invite), so the grant really changes.
  if [[ "$scope" == global ]]; then
    body="{\"email\":\"$email\",\"scope_level\":\"global\",\"grant_host_access\":true}"
  else
    body="{\"email\":\"$email\",\"scope_level\":\"${scope%%:*}\",\"scope_name\":\"${scope#*:}\"}"
  fi
  # Organization administration is the owner's (org.rs owner_administers): root proves it with the
  # front-door owner secret the server minted, on stdin, never as an argument (Mythos 12-20 F2).
  # Read as the user, as update.sh does: a link planted there must not make root read another file.
  local proof; proof=$(as_user head -c 4096 "$HOME_DIR/.amux/front-door-owner" 2>/dev/null | tr -d '[:space:]' || true)
  [[ -n "$proof" ]] || { log "FATAL: verdict=owner_proof_missing: $HOME_DIR/.amux/front-door-owner is empty or absent"; exit 1; }
  tok=$(curl_line header "X-Amux-Front-Door-Owner: $proof" \
    | curl -sk -m 10 -K - -X POST -H 'Content-Type: application/json' -d "$body" \
    https://127.0.0.1:8824/api/org/invites \
    | python3 -c 'import json,sys; d=json.load(sys.stdin); print(d.get("token") or d.get("url","").rsplit("/",1)[-1])')
  [[ -n "$tok" ]] || { log "FATAL: invite for $u ($email) was refused" >&2; exit 1; }
  # What answers on 8824 runs as the user, so a worker can be the one answering.
  [[ "$tok" =~ ^[A-Za-z0-9_-]+$ ]] || { log "FATAL: verdict=invite_token_refused: the invite for $u is not a token" >&2; exit 1; }
  curl_line url "https://127.0.0.1:8824/invite/$tok" \
    | curl -sk -m 10 -K - -o /dev/null -X POST --data-urlencode "email=$email" --data-urlencode "name=$u"
  member_ok "$tok" "$scope" || { log "FATAL: accepted invite for $u did not yield a member with scope $scope" >&2; exit 1; }
  awk -v u="$u" '$1!=u' "$MEMBERS" > "$MEMBERS.tmp" || true   # a name, never a pattern: "a.b" is not "a_b"
  echo "$u $tok" >> "$MEMBERS.tmp"; mv "$MEMBERS.tmp" "$MEMBERS"; chown amux-door:amux-door "$MEMBERS"; chmod 600 "$MEMBERS"
  echo "$tok"
}

# ── amux-door: the sign-in (form + cookie for browsers, Basic for the CLI) ──
# Caddy asks it about every request (forward_auth). Browsers get a sign-in
# page and a 30-day cookie; another amux's Settings > Connect > Connections
# signs in by posting to it. Basic auth keeps working for scripts. See
# cloud/desktop/door.py for why a URL with embedded credentials cannot work.
install -d -m 750 -o root -g amux-door /opt/amux-door
if [[ "$FLEET" == 1 ]]; then chgrp amux-door "$FLEET_ENV"; chmod 640 "$FLEET_ENV"; fi   # the door verifies tokens with it
DOOR_PY="$(beside door.py)"   # beside this script, else the root-owned checkout's copy
install -m 755 "$DOOR_PY" /opt/amux-door/door.py
[[ -s /etc/amux-door/secret ]] || openssl rand -hex 32 > /etc/amux-door/secret
chown root:amux-door /etc/amux-door/secret; chmod 640 /etc/amux-door/secret
# amux Cloud's app sign-in (Sign in with Apple through cloud.amux.io): the Worker signs a two-minute
# link with this server's key, which it sent in user_data. Fleet servers use fleet.env instead.
if [[ -n "${AMUX_ENTRY_SECRET:-}" && -n "$DOMAIN" ]]; then
  printf 'AMUX_SLUG=%s\nAMUX_FLEET_SECRET=%s\n' "${DOMAIN%%.*}" "$AMUX_ENTRY_SECRET" > /etc/amux-door/entry.new
  chown root:amux-door /etc/amux-door/entry.new; chmod 640 /etc/amux-door/entry.new
  mv /etc/amux-door/entry.new /etc/amux-door/entry
fi
if [[ "$EDGE" == aws-alb ]]; then
  AMUX_ALB_ARN="$AMUX_ALB_ARN" AMUX_ALB_CLIENT_ID="$AMUX_ALB_CLIENT_ID" AMUX_ALB_ISSUER="$AMUX_ALB_ISSUER" \
  AMUX_ALB_COMPANY="${AMUX_ALB_COMPANY:-}" AMUX_ALB_REGION="$AMUX_ALB_REGION" AMUX_ALB_LOGOUT_URL="$AMUX_ALB_LOGOUT_URL" AMUX_OWNER_EMAILS="$AMUX_OWNER_EMAILS" AMUX_ALB_CIDRS="$ALB_CIDRS" \
  python3 - /etc/amux-door/alb.json.new <<'PY'
import json, os, sys
e = os.environ
company, _, domains = e["AMUX_ALB_COMPANY"].partition(":")
json.dump({**({"company": {"name": company, "domains": [d for d in domains.split(",") if d]}} if company else {}), "alb_arn": e["AMUX_ALB_ARN"], "client_id": e["AMUX_ALB_CLIENT_ID"], "issuer": e["AMUX_ALB_ISSUER"],
           "region": e["AMUX_ALB_REGION"], "logout_url": e["AMUX_ALB_LOGOUT_URL"], "alb_cidrs": e["AMUX_ALB_CIDRS"].split(),
           "owners": [x.strip() for x in e["AMUX_OWNER_EMAILS"].split(",") if x.strip()]}, open(sys.argv[1], "w"), indent=1)
PY
  chown root:amux-door /etc/amux-door/alb.json.new; chmod 640 /etc/amux-door/alb.json.new
  # As the door's own user, so a file it could not read fails here and not at the first visitor.
  sudo -u amux-door env DOOR_ALB=/etc/amux-door/alb.json.new python3 /opt/amux-door/door.py alb-check \
    || { log "FATAL: verdict=door_alb_config_refused: the load balancer settings do not pass door.py alb-check"; exit 1; }
  mv /etc/amux-door/alb.json.new /etc/amux-door/alb.json
  # The owner proof amux minted. Without it the door refuses the owner rather than guess.
  proof=""
  for _ in $(seq 1 30); do
    proof=$(as_user head -c 4096 "$HOME_DIR/.amux/front-door-owner" 2>/dev/null | tr -d '[:space:]' || true)
    [[ -n "$proof" ]] && break; sleep 1
  done
  [[ -n "$proof" ]] || { log "FATAL: verdict=owner_proof_missing: $HOME_DIR/.amux/front-door-owner is empty or absent"; exit 1; }
  printf '%s' "$proof" | install -m 600 -o amux-door -g amux-door /dev/stdin /etc/amux-door/front-door-owner; unset proof
fi
cat > /etc/systemd/system/amux-door.service <<'UNIT'
[Unit]
Description=amux-door sign-in for the dedicated amux host
After=network.target
[Service]
User=amux-door
ExecStart=/usr/bin/python3 /opt/amux-door/door.py serve
Restart=always
RestartSec=2
[Install]
WantedBy=multi-user.target
UNIT
# The unit names the mode as well as the file: a config that goes missing then closes the door, it
# does not bring back a password form.
if [[ "$EDGE" == aws-alb ]]; then sed -i 's|^User=amux-door$|User=amux-door\nEnvironment=DOOR_MODE=alb|' /etc/systemd/system/amux-door.service; fi

# ── Caddy: TLS + door sign-in + member identity + access log ──
CREDS_OUT=""
: > /etc/amux-door/users.new
for entry in $WEB_USERS; do
  IFS=: read -r u p email grant <<<"$entry"
  # Optional 4th field: group=<name> (or worker=<name>) limits the account to
  # those workers, their cards and files. Absent means global access. `owner`
  # is the host owner (amux Cloud's paying customer): no member token, so amux
  # treats them as the owner and Settings lets them invite teammates.
  case "${grant:-}" in
    "") scope=global ;;
    owner) scope=owner ;;
    group=*|worker=*) scope="${grant%%=*}:${grant#*=}" ;;
    *) echo "user $u: 4th field must be group=<name> or worker=<name>" >&2; exit 1 ;;
  esac
  # An email is a valid username: amux Cloud signs people in with the address they paid with.
  [[ "$u" =~ ^[a-zA-Z0-9._+@-]+$ ]] || { echo "bad username: $u" >&2; exit 1; }
  [[ "$email" == *@*.* ]] || { echo "user $u needs an email: user:password:email" >&2; exit 1; }
  [[ -n "$p" ]] || { p=$(openssl rand -base64 18); CREDS_OUT+=" $u:$p"; }
  if [[ "$p" == scrypt\$* ]]; then
    # Already hashed (door.py's scrypt format): amux Cloud's signup page hashes in the browser,
    # so the password itself never leaves the customer's machine.
    [[ "$p" =~ ^scrypt\$[A-Za-z0-9+/=]+\$[A-Za-z0-9+/=]+$ ]] || { echo "user $u: malformed password hash" >&2; exit 1; }
    printf '%s %s\n' "$u" "$p" >> /etc/amux-door/users.new
  else
    printf '%s\n' "$p" | python3 /opt/amux-door/door.py hash "$u" >> /etc/amux-door/users.new
  fi
  if [[ "$scope" == owner ]]; then
    awk -v u="$u" '$1!=u' "$MEMBERS" > "$MEMBERS.tmp" || true; mv "$MEMBERS.tmp" "$MEMBERS"
    chown amux-door:amux-door "$MEMBERS"; chmod 600 "$MEMBERS"
  else
    member_token "$u" "$email" "$scope" >/dev/null
  fi
done
if [[ "$EDGE" == aws-alb ]]; then
  # The people are exactly AMUX_MEMBERS and those Team settings added or turned off since (cloud/aws/server/people.py,
  # whose word is the later one). Anyone else in the door's list goes.
  PEOPLE=$(python3 -I - "${AMUX_MEMBERS:-}" /etc/amux/people.json <<'PY'
import json, re, sys
want = {}
for m in sys.argv[1].split():
    e, _, scope = m.partition(":")
    want[e.lower()] = scope.replace("=", ":", 1)
try:
    said = json.load(open(sys.argv[2]))["people"]
except FileNotFoundError:
    said = {}
for e, p in said.items():
    if p.get("off"):
        want.pop(e, None)
    elif re.fullmatch(r"[a-z0-9._%+-]+@[a-z0-9.-]+", e) and re.fullmatch(r"global|group:[a-z0-9][a-z0-9_-]{0,63}", p.get("scope") or ""):
        want[e] = p["scope"]
print(" ".join("%s:%s" % x for x in want.items()))
PY
  ) || { log "FATAL: verdict=people_unreadable: /etc/amux/people.json"; exit 1; }
  want=" "; for m in $PEOPLE; do want+="$(tr '[:upper:]' '[:lower:]' <<< "${m%%:*}") "; done
  awk -v want="$want" 'index(want, " " $1 " ")' "$MEMBERS" > "$MEMBERS.tmp" || true
  mv "$MEMBERS.tmp" "$MEMBERS"; chown amux-door:amux-door "$MEMBERS"; chmod 600 "$MEMBERS"
  # amux adds nobody to a group it has never heard of, and a new server has no workers to make one known.
  for g in $(grep -oE ':group[:=][^ ]+' <<< " $PEOPLE" | sed -E 's/^:group[:=]//' | sort -u); do
    [[ "$g" =~ ^[a-z0-9][a-z0-9_-]{0,63}$ ]] || { log "FATAL: verdict=bad_group_name: $g"; exit 1; }
    known=$(curl_line header "X-Amux-Front-Door-Owner: $(cat /etc/amux-door/front-door-owner)" | curl -sk -m 10 -K - "https://127.0.0.1:8824/api/groups/$g/config" | jq -r '.department + .goal' 2>/dev/null || true)
    [[ -n "$known" ]] || curl_line header "X-Amux-Front-Door-Owner: $(cat /etc/amux-door/front-door-owner)" \
      | curl -fsSk -m 10 -K - -o /dev/null -X PATCH -H 'Content-Type: application/json' -d "{\"department\":\"$g\"}" "https://127.0.0.1:8824/api/groups/$g/config" \
      || { log "FATAL: verdict=group_not_made: $g"; exit 1; }
  done
  for m in $PEOPLE; do
    email=$(tr '[:upper:]' '[:lower:]' <<< "${m%%:*}"); scope="${m#*:}"
    member_token "$email" "$email" "${scope/=/:}" >/dev/null
  done
  log "people: $(tr ',' '\n' <<< "$AMUX_OWNER_EMAILS" | grep -c @) owner(s), $(wc -l < "$MEMBERS" | tr -d ' ') member(s)"
fi
if [[ "$FLEET" == 1 ]]; then
  member_token "$AMUX_OWNER_EMAIL" "$AMUX_OWNER_EMAIL" global >/dev/null   # the paying customer, by email
fi
chown root:amux-door /etc/amux-door/users.new; chmod 640 /etc/amux-door/users.new
mv /etc/amux-door/users.new /etc/amux-door/users
# Address allowlist chosen at signup (cloud/start: "only my address"): AMUX_IP_ALLOWLIST is the
# address the owner signed up from, or "1" to let each account's first sign-in add its address.
# Set once: after that the owner edits it at /_door/allowlist.
if [[ -n "${AMUX_IP_ALLOWLIST:-}" && ! -f /etc/amux-door/allowlist.json ]]; then
  python3 /opt/amux-door/door.py allowlist on >/dev/null
  if [[ "$AMUX_IP_ALLOWLIST" != 1 ]]; then
    python3 /opt/amux-door/door.py allowlist add "$AMUX_IP_ALLOWLIST" "${WEB_USERS%%:*}" "signed up from here" >/dev/null \
      || log "WARN: allowlist address $AMUX_IP_ALLOWLIST was not added; first sign-in will add one"
  fi
  log "address allowlist on ($(python3 -c 'import json;print(len(json.load(open("/etc/amux-door/allowlist.json"))["entries"]))') address(es))"
fi
systemctl daemon-reload
systemctl enable amux-door >/dev/null
systemctl restart amux-door
install -d -o caddy -g caddy /var/log/caddy
TLS_LINE=""
BIND_LINE=""
GLOBAL_OPTS=""
if [[ "$PRIVATE" == 1 ]]; then
  # No public name, so no ACME: Caddy's own CA signs localhost, it listens on loopback only, and no
  # HTTP redirect listener opens on :80.
  TLS_LINE="  tls internal"
  BIND_LINE="  bind 127.0.0.1"
  GLOBAL_OPTS=$'{\n  auto_https disable_redirects\n}'
  log "TLS: private server, Caddy's internal CA on 127.0.0.1 (reach it through an SSH forward)"
elif [[ "$FLEET" == 1 && "${AMUX_TLS_MODE:-origin}" == acme ]]; then
  log "TLS: Caddy gets its own Let's Encrypt certificate (DNS-only record; Origin CA was not available)"
elif [[ "$FLEET" == 1 ]]; then
  [[ -s /etc/amux/origin.crt && -s /etc/amux/origin.key ]] || { log "FATAL: fleet mode needs /etc/amux/origin.{crt,key} from the fleet agent"; exit 1; }
  chgrp caddy /etc/amux/origin.key; chmod 640 /etc/amux/origin.key
  TLS_LINE="  tls /etc/amux/origin.crt /etc/amux/origin.key"
fi
# The "amux is restarting" page for 502/503/504 (update.sh keeps it current).
ERR_PAGE="$(beside caddy-errors.caddy)"   # beside this script, else the root-owned checkout's copy
if [[ -f "$ERR_PAGE" ]]; then install -m 644 "$ERR_PAGE" /etc/caddy/amux-errors.caddy; else : > /etc/caddy/amux-errors.caddy; fi
# Public links (/pub/<id>/) skip the door; amux itself checks the link (update.sh keeps it current).
PUB_PAGE="$(beside caddy-public-links.caddy)"   # beside this script, else the root-owned checkout's copy
if [[ -f "$PUB_PAGE" ]]; then install -m 644 "$PUB_PAGE" /etc/caddy/amux-public-links.caddy; else : > /etc/caddy/amux-public-links.caddy; fi
# Apps inside amux on their own origin, :8443 (update.sh keeps it current).
APPS_PAGE="$(beside caddy-apps-origin.caddy)"   # beside this script, else the root-owned checkout's copy
if [[ -f "$APPS_PAGE" ]]; then install -m 644 "$APPS_PAGE" /etc/caddy/amux-apps-origin.caddy; else echo 'respond "Not found" 404' > /etc/caddy/amux-apps-origin.caddy; fi
if [[ "$EDGE" == aws-alb ]]; then
  # A file of its own, whole: update.sh --to renders the same one.
  sed -e "s|@DOMAIN@|$DOMAIN|g" -e "s|@ALB@|$ALB_CIDRS|g" "$(beside caddy-aws-alb.caddy)" > /etc/caddy/Caddyfile
else
cat > /etc/caddy/Caddyfile <<EOF
# Generated by amux cloud/desktop/bootstrap.sh. Re-run the script to change users.
# Member tokens live in /etc/amux-door/members, not here.
$GLOBAL_OPTS
$DOMAIN {
$TLS_LINE
$BIND_LINE
  log {
    output file /var/log/caddy/amux-access.log {
      roll_size 50MiB
      roll_keep 20
    }
    format json
  }
  # The sign-in page itself is public.
  handle /_door/* {
    reverse_proxy 127.0.0.1:8890
  }
  import /etc/caddy/amux-public-links.caddy
  handle {
   # route keeps this block in the order written. Without it Caddy runs
   # request_header after forward_auth and strips the door's own X-Amux-Member,
   # so no member token reaches amux (found by a real-Caddy test, 2026-10-14).
   route {
    # Cookie, Basic or a cloud.amux.io token, checked by amux-door. On success
    # X-Door-User is the verified person and X-Amux-Member their amux member
    # token. Anything the client sent under either name is removed first.
    # For the owner the door also returns X-Amux-Front-Door-Owner, the secret
    # amux checks so it can tell the owner from a local process (governance
    # PR 3); a client's own copy is removed here the same way.
    request_header -X-Amux-Member
    request_header -X-Amux-Front-Door-Owner
    forward_auth 127.0.0.1:8890 {
      uri /_door/check
      copy_headers X-Door-User X-Amux-Member X-Amux-Front-Door-Owner
    }
    log_append door_user {http.request.header.X-Door-User}
    # A client that names its own lane (the amux CLI from another machine
    # sends X-Amux-Session) keeps it, prefixed with the verified user. A
    # browser sends none and gets none: a bare user name there reads as a
    # WORKER and the board refuses its writes (cross_board_create_forbidden).
    @lane header X-Amux-Session *
    request_header @lane X-Amux-Session "{http.request.header.X-Door-User}/{http.request.header.X-Amux-Session}"
    request_header -X-Amux-Worker
    request_header -X-Amux-Worker-Token
    reverse_proxy https://127.0.0.1:8824 {
      transport http {
        tls_insecure_skip_verify
      }
      # The ONLY cookie amux sees is the member cookie for the verified user,
      # so a client cannot present someone else's (and amux_door stays here).
      # Caddy sends an HTTPS upstream its own address as Host by default; amux builds the links it
      # hands out (team invites) from Host, so keep the public name (codex e2e round 2).
      header_up Host {host}
      header_up Cookie "amux_member={http.request.header.X-Amux-Member}"
      header_up -X-Amux-Member
      header_up -Authorization
      header_up -X-Door-User
      flush_interval -1
    }
   }
  }
  import /etc/caddy/amux-errors.caddy
}
$DOMAIN:8443 {
$TLS_LINE
$BIND_LINE
  import /etc/caddy/amux-apps-origin.caddy
}
EOF
fi
# Validate AS the caddy user: validate opens the log writer, and run as root it
# leaves a root-owned access log the service then cannot open (first real run).
chown root:caddy /etc/caddy/Caddyfile; chmod 640 /etc/caddy/Caddyfile   # holds member tokens
chown -R caddy:caddy /var/log/caddy
sudo -u caddy caddy validate --config /etc/caddy/Caddyfile --adapter caddyfile >/dev/null
systemctl enable caddy >/dev/null
systemctl reload caddy 2>/dev/null || systemctl restart caddy

# ── Edge: SSH limits, fail2ban, security upgrades, the visitor's real address for the door, and
# with AMUX_BEHIND_CLOUDFLARE=1 web ports open to Cloudflare only (cloud/desktop/edge-harden.sh;
# update.sh re-runs it so Cloudflare's list stays current). ──
install -d /etc/amux
if [[ "${AMUX_BEHIND_CLOUDFLARE:-0}" == 1 ]]; then echo cloudflare > /etc/amux/edge; fi
# update.sh reads this too: a private server never gets a web port opened.
if [[ "$PRIVATE" == 1 ]]; then echo private > /etc/amux/edge; fi
if [[ "$EDGE" == aws-alb ]]; then
  echo aws-alb > /etc/amux/edge
  printf 'DOMAIN=%s\nALB=%s\n' "$DOMAIN" "$ALB_CIDRS" > /etc/amux/alb-edge   # read by edge-harden.sh and update.sh --to
  tr ', ' '\n\n' <<< "$AMUX_EGRESS_DOMAINS" | sed '/^$/d' > /etc/amux/egress
  tr ', ' '\n\n' <<< "${AMUX_STAFF_USERS:-}" | sed '/^$/d' > /etc/amux/staff
fi
# Read on every hardening run too, so nothing brings sshd back.
if [[ "$NO_SSH" == 1 ]]; then echo off > /etc/amux/ssh; else rm -f /etc/amux/ssh; fi
EDGE_SH="$(beside edge-harden.sh)"   # beside this script, else the root-owned checkout's copy
if [[ "$EDGE" == aws-alb ]]; then
  # Here it decides whether the server is finished, so a step that failed stops the setup.
  bash "$EDGE_SH" > "$STAGE/edge.log" 2>&1 || { while read -r l; do log "$l"; done < "$STAGE/edge.log"; log "FATAL: verdict=edge_not_locked"; exit 1; }
  while read -r l; do log "$l"; done < "$STAGE/edge.log"
elif [[ -f "$EDGE_SH" ]]; then bash "$EDGE_SH" | while read -r l; do log "$l"; done; else log "WARN: edge-harden.sh not found; host not hardened"; fi

# ── Self-updates for a standalone host (amux Cloud, cloud/start) ──
# No control plane reaches these servers, so each one keeps itself current: every two minutes it
# follows the newest tested image and main's checkout, rolls back (and holds) a build that fails /health,
# and restarts a dead server (cloud/desktop/update.sh). AMUX_AUTO_UPDATE=0 turns it off.
# Source mode too: its server is built by the builder, but the door, Caddy snippets and CLIs come
# from this script, so a source-mode host left without it never got their fixes.
if [[ "$UPDATES" == pinned ]]; then
  # Root's own record of the mode. update.sh reads it first and refuses every run without --to, so a
  # timer or a cron job left behind by anything cannot move this server to main.
  echo pinned > /etc/amux/updates
  systemctl disable --now amux-update.timer >/dev/null 2>&1 || true
  rm -f /etc/systemd/system/amux-update.timer /etc/systemd/system/amux-update.service
  ucl disable --now amux-builder.timer amux-follow-main.timer >/dev/null 2>&1 || true
  as_user rm -f "$UNIT_DIR"/amux-builder.{service,timer} "$UNIT_DIR"/amux-follow-main.{service,timer}
  systemctl daemon-reload; ucl daemon-reload
  root_src
  # Bring everything root runs (the door, the Caddy files, the hardening) to the commit the image was
  # built from, as an update would, and record the result.
  bash "$(beside update.sh)" --to "${IMAGE#*@}" \
    || { log "FATAL: verdict=pinned_install_failed: see /var/lib/amux-update/history.jsonl"; exit 1; }
  log "updates: pinned to ${IMAGE#*@}, update timers left: $(systemctl list-timers --all --no-legend 2>/dev/null | grep -c amux-update || true)"
elif [[ "$FLEET" == 0 && "${AMUX_AUTO_UPDATE:-1}" == 1 ]]; then
  # Root runs the updater from a clone only root can write (security review 2026-12-14 #4), never
  # from the amux user's checkout, which any worker can edit. update.sh keeps it current.
  root_src
  UPDATER="$ROOT_SRC/cloud/desktop/update.sh"
  cat > /etc/systemd/system/amux-update.service <<UNIT
[Unit]
Description=amux: follow the newest CI-green amux and keep the server up (cloud/desktop/update.sh)
After=network-online.target docker.service
Wants=network-online.target
[Service]
Type=oneshot
ExecStart=/bin/bash $UPDATER
TimeoutStartSec=900
UNIT
  cat > /etc/systemd/system/amux-update.timer <<'UNIT'
[Unit]
Description=amux: follow the newest tested build, checked every two minutes, and health check
[Timer]
OnBootSec=5min
OnUnitActiveSec=2min
RandomizedDelaySec=20s
Persistent=true
[Install]
WantedBy=timers.target
UNIT
  systemctl daemon-reload
  systemctl enable --now amux-update.timer >/dev/null
  # One run now, so a new server starts on the newest green build and its status page has a
  # verdict before cloud.amux.io calls it ready (the Worker waits for one).
  systemctl start amux-update.service || true
  log "self-updates: amux-update.timer $(systemctl is-active amux-update.timer), first run: $(python3 -c 'import json;print(json.load(open("/var/lib/amux-update/status.json"))["verdict"])' 2>/dev/null || echo none)"
fi

# ── SSH: keys only. A public box sees thousands of password guesses a day (sandbox: 6,767 failed
# attempts in one day, 2026-10-29). AMUX_SSH_PASSWORD_AUTH=1 keeps passwords. AMUX_SSH_KEYS
# (newline-separated public keys) lets them log in as $USER_NAME. ──
if [[ -n "${AMUX_SSH_KEYS:-}" ]]; then
  as_user install -d -m 700 "$HOME_DIR/.ssh"
  while IFS= read -r k; do
    if [[ -n "$k" ]] && ! user_has -xF -- "$k" "$HOME_DIR/.ssh/authorized_keys" </dev/null; then
      user_append "$HOME_DIR/.ssh/authorized_keys" "$k"
    fi
  done <<< "$AMUX_SSH_KEYS"
  as_user chmod 600 "$HOME_DIR/.ssh/authorized_keys"
fi
if [[ "$NO_SSH" == 1 ]]; then
  log "ssh: off (service $(systemctl is-active ssh.service 2>/dev/null || true), socket $(systemctl is-active ssh.socket 2>/dev/null || true), listeners on 22: $(ss -tln | grep -cE ':22 ' || true))"
elif [[ "${AMUX_SSH_PASSWORD_AUTH:-0}" != 1 && "$FLEET" == 0 ]]; then
  printf '# amux bootstrap: keys only. Revert: delete this file, systemctl reload ssh.\nPasswordAuthentication no\nKbdInteractiveAuthentication no\n' \
    > /etc/ssh/sshd_config.d/00-amux-no-password.conf
  sshd -t && systemctl reload ssh 2>/dev/null || systemctl reload sshd 2>/dev/null || true
  log "ssh: password logins off ($(sshd -T 2>/dev/null | grep -i '^passwordauthentication' || echo unread))"
fi

# ── GitHub: AMUX_GITHUB_REPOS="owner/repo owner/other" gives $USER_NAME push access to each repo
# with its own deploy key (GitHub allows a deploy key on one repo only), an SSH alias per repo
# (github.com-<owner>-<repo>) and a clone in ~/Dev/<repo>. With GITHUB_TOKEN (admin on the repos)
# the keys are registered with write access; without it they are written to
# /root/amux-deploy-keys.txt to add by hand, and the clone waits for the next run.
# AMUX_GIT_NAME / AMUX_GIT_EMAIL set the commit identity. ──
if [[ -n "${AMUX_GIT_NAME:-}" ]]; then as_user git config --global user.name "$AMUX_GIT_NAME"; fi
if [[ -n "${AMUX_GIT_EMAIL:-}" ]]; then as_user git config --global user.email "$AMUX_GIT_EMAIL"; fi
if [[ -n "${AMUX_GITHUB_REPOS:-}" ]]; then
  as_user install -d -m 700 "$HOME_DIR/.ssh" "$HOME_DIR/Dev"
  as_user bash -c 'ssh-keyscan -t ed25519 github.com >> ~/.ssh/known_hosts 2>/dev/null; sort -u -o ~/.ssh/known_hosts ~/.ssh/known_hosts'
  : > /root/amux-deploy-keys.txt; chmod 600 /root/amux-deploy-keys.txt
  for repo in $AMUX_GITHUB_REPOS; do
    slug="${repo//\//-}"; key="$HOME_DIR/.ssh/github_$slug"; alias="github.com-$slug"
    [[ -f "$key" ]] || as_user ssh-keygen -q -t ed25519 -N "" -C "$DOMAIN deploy key for $repo" -f "$key"
    pub=$(as_user cat "$key.pub")
    user_has "^Host $alias\$" "$HOME_DIR/.ssh/config" || user_append "$HOME_DIR/.ssh/config" \
      "$(printf 'Host %s\n  HostName github.com\n  User git\n  IdentityFile %s\n  IdentitiesOnly yes' "$alias" "$key")"
    as_user chmod 600 "$HOME_DIR/.ssh/config"
    registered=no
    if [[ -n "${GITHUB_TOKEN:-}" ]]; then
      rm -f "$STAGE/deploy-key.json"
      code=$(curl_line header "Authorization: Bearer $GITHUB_TOKEN" | curl -s -K - -o "$STAGE/deploy-key.json" -w '%{http_code}' -X POST \
        -H 'Accept: application/vnd.github+json' "https://api.github.com/repos/$repo/keys" \
        -d "$(jq -n --arg t "$DOMAIN" --arg k "$pub" '{title:$t,key:$k,read_only:false}')" || true)
      if [[ "$code" == 201 ]] || grep -q 'key is already in use' "$STAGE/deploy-key.json" 2>/dev/null; then registered=yes; fi
    fi
    [[ "$registered" == yes ]] || printf '%s (write access): %s\n' "$repo" "$pub" >> /root/amux-deploy-keys.txt
    if as_user ssh -o BatchMode=yes -T "$alias" 2>&1 | grep -q "successfully authenticated"; then
      dir="$HOME_DIR/Dev/${repo#*/}"
      [[ -d "$dir/.git" ]] || as_user git clone -q "git@$alias:$repo.git" "$dir" || log "WARN: clone of $repo failed"
      log "github: $repo ready at $dir (deploy key, alias $alias)"
    else
      log "github: $repo deploy key not active yet; add it from /root/amux-deploy-keys.txt and re-run"
    fi
  done
fi

# ── Claude account rotation (AMUX_CLAUDE_ROTATE=1): scripts/claude-rotate.py switches the box's
# Claude login among the subscription accounts before one runs out. Each account signs in once
# into its own folder (cloud/desktop/claude-accounts.sh, run from a machine with a browser), which
# then drops CLAUDE_CODE_OAUTH_TOKEN from server.env: a fixed token would pin every worker to one
# account. After that, switches need no browser. ──
if [[ "${AMUX_CLAUDE_ROTATE:-0}" == 1 && -f "$SRC/scripts/claude-rotate-install.sh" ]]; then
  as_user env CLAUDE_ROTATE_ENABLE=1 bash "$SRC/scripts/claude-rotate-install.sh" >/dev/null 2>&1 \
    && log "claude-rotate: installed and on (sign accounts in with cloud/desktop/claude-accounts.sh)" \
    || log "WARN: claude-rotate install failed; run scripts/claude-rotate-install.sh as $USER_NAME"
fi

# ── Verify: every line below is computed, none asserted ──
sleep 4
LOCAL=$(curl -sk --max-time 5 https://127.0.0.1:8824/health | jq -r '.commit // empty' 2>/dev/null || true)
ANON=$(curl -s -o /dev/null -w '%{http_code}' --max-time 10 --resolve "$DOMAIN:443:127.0.0.1" "https://$DOMAIN/api/sessions" || true)
if [[ "$EDGE" == aws-alb ]]; then
  # From this machine Caddy refuses everything, which is the point, so the sign-in is asked directly,
  # as Caddy asks it for a visitor who came through the load balancer without signing in.
  ANON=$(curl -sk -o /dev/null -w '%{http_code}' --max-time 10 --resolve "$DOMAIN:443:127.0.0.1" "https://$DOMAIN/api/sessions" || true)
  APPS_ANON=$(curl -sk -o /dev/null -w '%{http_code}' --max-time 10 --resolve "$DOMAIN:8443:127.0.0.1" "https://$DOMAIN:8443/app/00000000000000000000000000000000/" || true)
  HEALTH=$(curl -s -o /dev/null -w '%{http_code}' --max-time 10 http://127.0.0.1:8890/_door/health || true)
  DOOR=$(curl -s -o /dev/null -w '%{http_code}' --max-time 10 -H "X-Amux-Peer: ${ALB_CIDRS%%/*}" http://127.0.0.1:8890/_door/check || true)
  log "health for the load balancer: HTTP $HEALTH (200 expected); a visitor with no signed statement: $DOOR (401 expected); from this machine: dashboard $ANON, apps $APPS_ANON (403 expected)"
  [[ "$ANON" == 403 && "$APPS_ANON" == 403 && "$DOOR" == 401 && "$HEALTH" == 200 ]] \
    || { log "FATAL: verdict=alb_edge_wrong: from_here=$ANON/$APPS_ANON unsigned=$DOOR health=$HEALTH"; exit 1; }
fi
KEY_SET=$(as_user grep -c '^ANTHROPIC_API_KEY=.' "$ENV_FILE" || true)
log "image: $IMAGE ($IMAGE_ID)"
log "amux /health on loopback, commit: ${LOCAL:-UNREACHABLE}"
log "https://$DOMAIN/api/sessions without credentials: HTTP $ANON (401 expected; 000 = no cert yet, check DNS)"
log "ANTHROPIC_API_KEY lines in server.env: $KEY_SET, CLAUDE_CODE_OAUTH_TOKEN lines: $(as_user grep -c '^CLAUDE_CODE_OAUTH_TOKEN=.' "$ENV_FILE" || true)"
log "xrdp listeners on 3389: $(ss -tln | grep -c ':3389 ' || true)"
log "edge: $(cat /etc/amux/edge 2>/dev/null || echo direct), web rules open to anyone: $(ufw status | grep -cE '^(80|443|8443)/tcp( \(v6\))? +ALLOW +Anywhere' || true)"
if [[ -n "$CREDS_OUT" ]]; then
  # Into a root-only file as the RDP password is, never into the log or stdout (Mythos 12-20 F3).
  ( umask 077; printf '%s\n' $CREDS_OUT > /root/amux-web-credentials )
  log "generated web credentials: /root/amux-web-credentials (root only)"
fi
log "connect from another amux: AMUX_API=https://<user>:<pw>@$DOMAIN amux ls"
