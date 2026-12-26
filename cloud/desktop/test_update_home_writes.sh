#!/usr/bin/env bash
# Root must not follow a link a worker planted in its own home (security review 2026-12-18). Runs the
# real update.sh as root with each name it writes there planted as a link to a root-owned file, and
# checks that the file is untouched, then runs it on a clean home and checks it still does its job.
# The agent CLI's own settings file is not covered here. Needs a throwaway Linux root:
#   docker run --rm -v "$PWD":/w:ro ubuntu:24.04 bash /w/cloud/desktop/test_update_home_writes.sh
set -uo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
if [[ "$(id -u)" != 0 || ! -e /.dockerenv ]]; then echo "not run: needs root in a throwaway container"; exit 2; fi
command -v jq >/dev/null && command -v git >/dev/null && command -v python3 >/dev/null \
  || { apt-get update -qq && apt-get install -y -qq jq git python3 make >/dev/null; } 2>&1 | tail -2
useradd -m amux; useradd -r amux-door; useradd -r caddy
H=/home/amux; S=/usr/local/sbin; IMG=/srv/image; mkdir -p $IMG /etc/caddy /etc/amux-door /opt/amux/src/.git $H/Dev /root/victims
printf '#!/bin/sh\necho new\n' > $IMG/amux-server-rs; cp $IMG/amux-server-rs $IMG/amux-rs
# Stand-ins for what a container does not have. curl answers /health and the registry.
stub() { printf '#!/bin/bash\n%s\n' "$2" > "$S/$1"; chmod 755 "$S/$1"; }
for c in logger systemctl sysctl npm ufw flock caddy make; do stub $c 'exit 0'; done
stub git 'case "$*" in *rev-parse*--verify*) echo "${*: -1}";; *rev-parse*) echo abc1234;; *merge-base*) exit "$(cat /srv/not-newer 2>/dev/null || echo 0)";; esac; exit 0'
stub curl 'echo "$*" >> /srv/curl.log; case "$*" in *127.0.0.1:8824/health*) echo "{\"commit\":\"abc1234\"}";; *ghcr.io/token*) echo "{\"token\":\"t\"}";; *manifests*) echo "docker-content-digest: sha256:$(cat /srv/digest)";; *) exit 1;; esac'
stub docker 'echo "$*" >> /srv/docker.log; case "$1" in image) [[ $2 == inspect ]] && cat /srv/revision;; create) echo cid;; cp) b=${2##*/}; cp "/srv/image/$b" "$3";; esac; exit 0'
printf '%040d\n' 7 > /srv/revision
export PATH="$S:$PATH" AMUX_IMAGE_VERIFY=off AMUX_UPDATE_REEXEC=1
cat > /etc/caddy/Caddyfile <<'C'
box.example.com {
  handle {
    reverse_proxy https://127.0.0.1:8824
  }
}
C
home() {
  rm -rf /home/amux/.amux /home/amux/.local /var/lib/amux-update; mkdir -p $H/.amux $H/.local/bin
  printf 'KEEP=1\nAMUX_RS_BIND=0.0.0.0\n' > $H/.amux/server.env; chmod 600 $H/.amux/server.env
  printf 'proof-1' > $H/.amux/front-door-owner
  for b in amux-server-rs amux-rs; do printf '#!/bin/sh\necho old\n' > $H/.local/bin/$b; chmod 755 $H/.local/bin/$b; done
  chown -R amux:amux $H; rm -f /etc/amux-door/front-door-owner
}
fail=0; checks=0
ok() { checks=$((checks+1)); if eval "$2"; then :; else echo "FAIL $1"; fail=1; fi; }
run() { echo "$1" > /srv/digest; bash "$HERE/update.sh" > /tmp/out.log 2>&1; }

# 1. One planted link at a time, so one refusal cannot hide the next.
n=0
for at in .amux/server.env .amux/server.env.prev-bind .amux/server.env.tmp .amux/front-door-owner \
          .local/bin/amux-server-rs.new .local/bin/amux-rs.new .local/bin/amux-server-rs.prev .local/bin/amux-rs.prev; do
  home; n=$((n+1)); V=/root/victims/$n; printf 'ROOT ONLY %s\n' "$n" > $V; chmod 600 $V
  before="$(sha256sum < $V) $(stat -c '%u:%g:%a' $V)"
  runuser -u amux -- ln -sfn $V $H/$at
  run "planted$n"
  ok "a link at ~/$at reached the root-owned file" '[[ "$(sha256sum < $V) $(stat -c "%u:%g:%a" $V)" == "$before" ]]'
  ok "a link at ~/$at had its root-owned content copied out" '! grep -rqs "ROOT ONLY $n" $H/.amux $H/.local /etc/amux-door /var/lib/amux-update'
  ok "with ~/$at planted, root left a file it owns in the home" '[[ -z "$(find $H/.amux $H/.local -user root -print -quit)" ]]'
  case $at in *.prev-bind|*.env.tmp)
    ok "with ~/$at planted, the failed bind change was reported as done" 'grep -q verdict=amux_loopback_bind_unwritten /tmp/out.log && ! grep -q verdict=amux_bound_to_loopback /tmp/out.log';;
  esac
done

# 2. A clean home: the job is still done, by the user.
UNIT=/etc/systemd/system/amux-update.service; mkdir -p ${UNIT%/*} /opt/amux/src/cloud/desktop
unit() { echo "ExecStart=/bin/bash $H/Dev/amux/cloud/desktop/update.sh" > $UNIT; }
home; unit; echo : > /opt/amux/src/cloud/desktop/update.sh; run clean
ok "the timer runs the root-owned copy" 'grep -qx "ExecStart=/bin/bash /opt/amux/src/cloud/desktop/update.sh" $UNIT'
ok "a written bind is reported as done" 'grep -q verdict=amux_bound_to_loopback /tmp/out.log'
ok "loopback bind written" 'grep -qx AMUX_RS_BIND=127.0.0.1 $H/.amux/server.env && grep -qx KEEP=1 $H/.amux/server.env && ! grep -q 0.0.0.0 $H/.amux/server.env'
ok "server.env keeps owner and mode" '[[ "$(stat -c "%U %a" $H/.amux/server.env)" == "amux 600" ]]'
ok "public address written" 'grep -qx AMUX_PUBLIC_URL=https://box.example.com $H/.amux/server.env && grep -qx AMUX_OAUTH_ORIGIN=https://box.example.com $H/.amux/server.env'
ok "owner proof copied to the door" '[[ "$(cat /etc/amux-door/front-door-owner)" == proof-1 && "$(stat -c "%U %a" /etc/amux-door/front-door-owner)" == "amux-door 600" ]]'
ok "new binaries installed, old ones kept" '[[ "$($H/.local/bin/amux-server-rs)" == new && "$($H/.local/bin/amux-rs.prev)" == old && "$(stat -c %U $H/.local/bin/amux-rs)" == amux ]]'
ok "outcome recorded" 'grep -q "\"updated\"" /var/lib/amux-update/status.json'

# 2b. Only a tested build that comes after the running one is installed.
ok "the tested tag is the one followed" 'grep -q "manifests/latest" /srv/curl.log && ! grep -q "manifests/main" /srv/curl.log'
home; echo 1 > /srv/not-newer; : > /srv/docker.log; run older
ok "an older image was installed" '[[ "$($H/.local/bin/amux-server-rs)" == old ]] && grep -q "\"held_older_image\"" /var/lib/amux-update/status.json'
run older
ok "a held image is downloaded once, not every run" '[[ $(grep -c "^pull" /srv/docker.log) == 1 ]]'
rm /srv/not-newer; run older
ok "the same image, once it is newer, is installed" '[[ "$($H/.local/bin/amux-server-rs)" == new ]]'
home; cp /srv/revision /srv/revision.keep; echo > /srv/revision; run unlabelled
ok "an image that names no commit was installed" '[[ "$($H/.local/bin/amux-server-rs)" == old ]] && grep -q "\"held_unordered_image\"" /var/lib/amux-update/status.json'
mv /srv/revision.keep /srv/revision

# 3. No root-owned checkout: nothing of the user's runs as root in its place.
home; mkdir -p $H/Dev/amux/cloud/desktop; echo 'touch /root/ran-as-root' > $H/Dev/amux/cloud/desktop/edge-harden.sh; chown -R amux:amux $H
mv /opt/amux/src /opt/amux/src.off; stub git 'case "$*" in *clone*) exit 1;; *rev-parse*) echo abc1234;; esac; exit 0'; unit; run noroot
ok "the timer was pointed at a copy that does not exist" 'grep -q "$H/Dev/amux/cloud/desktop/update.sh" $UNIT'
ok "the user's checkout ran as root" '[[ ! -e /root/ran-as-root ]]'
if [[ $fail == 0 ]]; then echo "PASS $checks checks"; else echo "--- last run"; tail -20 /tmp/out.log; fi
exit $fail
