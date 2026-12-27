#!/usr/bin/env bash
# bootstrap.sh for a server behind an AWS load balancer (AMUX_EDGE=aws-alb, AMUX_UPDATES=pinned,
# AMUX_NO_DESKTOP=1, AMUX_NO_SSH=1). Runs the real script as root with stand-ins for the machine around it:
# what it refuses before it changes anything, what a finished server looks like, and that a re-run cannot
# turn it back into an ordinary one.
# Needs jq, git, python3, python3-cryptography, sudo, gettext-base and openssl in the container, and no
# network (checks.yml).
set -uo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
if [[ "$(id -u)" != 0 || ! -e /.dockerenv ]]; then echo "not run: needs root in a throwaway container"; exit 2; fi
for c in jq git python3 sudo envsubst openssl; do command -v $c >/dev/null || { echo "not run: $c is missing in the container"; exit 2; }; done
python3 -c 'import cryptography' 2>/dev/null || { echo "not run: python3-cryptography is missing in the container"; exit 2; }
mkdir -p /srv/boot; cp "$HERE"/* /srv/boot/ 2>/dev/null; chown -R root:root /srv/boot; chmod -R go-w /srv/boot
H=/home/amux; S=/usr/local/sbin; CALLS=/srv/calls
DIGEST=sha256:$(printf 'ab%.0s' {1..32}); echo "$DIGEST" > /srv/signed
useradd -r caddy; useradd -r amux-door
# The home below is laid out for uid 1000, which the script's own useradd must then get. The image
# comes with a user "ubuntu" there, so amux got 1001 and could not write its home.
! id -u ubuntu >/dev/null 2>&1 || userdel ubuntu
mkdir -p /srv/scopes /srv/image /etc/caddy /etc/ssh/sshd_config.d /opt/amux/src/.git /opt/amux/src/cloud/desktop /opt/amux/bin /run/user/1000 $H/Dev/amux/scripts/hooks $H/.amux
cp /srv/boot/*.caddy /srv/boot/*.sh /srv/boot/door.py /opt/amux/src/cloud/desktop/
git init -q $H/Dev/amux; cp "$HERE"/../../scripts/amux-server.service.template $H/Dev/amux/scripts/; : > $H/Dev/amux/scripts/hooks/install-native-status-hooks.py
printf 'AMUX_REPO_DIR=/x\n' > $H/.amux/server.env; printf 'secret-frontdoor\n' > $H/.amux/front-door-owner; chmod 600 $H/.amux/*; chown -R 1000:1000 $H /run/user/1000
printf '#!/bin/sh\necho new\n' | tee /srv/image/amux-server-rs > /srv/image/amux-rs
python3 -c 'import socket; socket.socket(socket.AF_UNIX).bind("/run/user/1000/bus")'
stub() { cat > "$S/$1"; chmod 755 "$S/$1"; }
for c in loginctl caddy adduser sysctl sshd ss sleep make dpkg google-chrome node claude codex gemini npm fallocate mkswap logger curl-real; do printf '#!/bin/sh\nexit 0\n' | stub $c; done
printf '#!/bin/sh\necho /swapfile\n' | stub swapon
printf '#!/bin/sh\necho "10.9.50.4 172.17.0.1 "\n' | stub hostname
for c in systemctl ufw apt-get; do printf '#!/bin/sh\necho "%s $*" >> /srv/calls\nexit 0\n' "$c" | stub $c; done
stub docker <<'EOF'
#!/bin/bash
echo "docker $*" >> /srv/calls
case "$1" in create) echo cid ;; cp) cp "/srv/image/${2##*/}" "$3" ;; image) echo sha256:abcdefabcdefabcdef ;; esac
EOF
stub curl <<'EOF'
#!/bin/bash
cfg=""; all="$*"; body=""
while [ $# -gt 0 ]; do case "$1" in -K) cfg=$(cat) ;; -d) body=$2 ;; esac; shift; done
case "$all $cfg" in
  *api/identity*) t=$(sed -n 's/.*amux_member=\([A-Za-z0-9]*\).*/\1/p' <<< "$cfg"); s=$(cat "/srv/scopes/$t" 2>/dev/null) || { echo '{}'; exit 0; }
    printf '{"is_local_member":true,"access_scope":{"level":"%s","name":"%s"}}\n' "${s%%:*}" "${s#*:}" ;;
  *api/groups/*/config*) g=$(sed -n 's|.*api/groups/\([^/]*\)/config.*|\1|p' <<< "$all")
    case "$all" in *PATCH*) [[ "$cfg" == *X-Amux-Front-Door-Owner* ]] || exit 22; mkdir -p /srv/groups; jq -r .department <<< "$body" > "/srv/groups/$g" ;; *) printf '{"department":"%s","goal":""}\n' "$(cat "/srv/groups/$g" 2>/dev/null)" ;; esac ;;
  # amux itself: nobody joins a group it has never heard of.
  *api/org/invites*) g=$(jq -r 'select(.scope_level=="group").scope_name' <<< "$body"); [[ -z "$g" || -s "/srv/groups/$g" ]] || { echo '{"error":"scope target does not exist"}'; exit 0; }
    t=tok$RANDOM$RANDOM; jq -r 'if .scope_level=="global" then "global" else .scope_level+":"+.scope_name end' <<< "$body" > "/srv/scopes/$t"; echo "{\"token\":\"$t\"}" ;;
  *127.0.0.1:8890/_door/health*) printf 200 ;;
  *127.0.0.1:8890/_door/check*) printf 401 ;;
  *box.example.com*) cat /srv/from-here ;;
  *health*) echo '{"commit":"abc"}' ;;
esac
exit 0
EOF
printf '#!/bin/bash\ngrep -qx "${*: -1:1}" <(sed "s|^|ghcr.io/mixpeek/amux@|" /srv/signed)\n' > /opt/amux/bin/cosign; chmod 755 /opt/amux/bin/cosign
WANT=$(sed -n "s/^ *$(uname -m | sed 's/aarch64/aarch64|arm64/')) .*want=\([0-9a-f]*\).*/\1/p" /srv/boot/image-verify.sh)
printf '#!/bin/sh\n[ "$1" = /opt/amux/bin/cosign ] && { echo "%s  $1"; exit 0; }\nexec /usr/bin/sha256sum "$@"\n' "$WANT" | stub sha256sum
printf 403 > /srv/from-here
# The way out has its own test (test_egress.sh); so does the hardening's other half.
printf '#!/bin/bash\necho "egress.sh $(tr "\\n" " " < /etc/amux/egress)" >> /srv/calls\nexit $(cat /srv/egress-rc)\n' > /srv/boot/egress.sh; echo 0 > /srv/egress-rc
printf '#!/bin/sh\necho "iptables $*" >> /srv/calls\n' | stub iptables
# The updater has its own test (test_update_pinned.sh); here it only says how it was called.
printf '#!/bin/bash\necho "update.sh $*" >> /srv/calls\n' > /srv/boot/update.sh
sed -i 's|^Defaults.*secure_path.*|Defaults secure_path="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"|' /etc/sudoers
export PATH="$S:$PATH"; git config --system --add safe.directory '*'

ARGS=(AMUX_DOMAIN=box.example.com AMUX_EDGE=aws-alb AMUX_UPDATES=pinned AMUX_NO_DESKTOP=1 AMUX_NO_SSH=1 "AMUX_IMAGE=ghcr.io/mixpeek/amux@$DIGEST"
  AMUX_ALB_ARN=arn:aws:elasticloadbalancing:us-east-2:123456789012:loadbalancer/app/example/50dc6c495c0c9188 AMUX_ALB_CLIENT_ID=exampleclientid1
  AMUX_ALB_ISSUER=https://cognito-idp.us-east-2.amazonaws.com/us-east-2_Example AMUX_ALB_REGION=us-east-2
  "AMUX_ALB_LOGOUT_URL=https://example.test/logout?client_id=a&logout_uri=b" AMUX_VPC_CIDR=10.9.0.0/16 AMUX_ALB_CIDRS=10.9.1.0/24,10.9.2.0/24 "AMUX_EGRESS_DOMAINS=api.anthropic.com,*.example.org"
  AMUX_STAFF_USERS=dana,lee AMUX_OWNER_EMAILS=owner@example.com,second@example.com
  "AMUX_MEMBERS=Dana@example.com:global lee@example.com:group:ops" ANTHROPIC_API_KEY=key-0123456789abcdefghijklmnop)
run() { : > $CALLS; env "${ARGS[@]}" "$@" timeout 300 bash /srv/boot/bootstrap.sh > /tmp/out.log 2>&1; rc=$?; }
fail=0; checks=0
ok() { checks=$((checks+1)); if eval "$2"; then :; else echo "FAIL $1   [$2]"; fail=1; fi; }
state() { find /etc/amux /etc/amux-door /etc/caddy /opt/amux-door /etc/systemd/system $H -printf '%p %s %T@\n' 2>/dev/null | sort | /usr/bin/sha256sum; }

# 1. Refused before anything changes.
was=$(state)
for bad in AMUX_ALB_ARN= AMUX_ALB_CLIENT_ID= AMUX_ALB_ISSUER= AMUX_ALB_REGION= AMUX_ALB_LOGOUT_URL= AMUX_VPC_CIDR= AMUX_OWNER_EMAILS= \
           AMUX_WEB_USERS=a:b:c@d.e AMUX_IP_ALLOWLIST=1 AMUX_ENTRY_SECRET=x AMUX_VPC_CIDR=0.0.0.0/0 AMUX_VPC_CIDR=10.0.0.0/8 AMUX_VPC_CIDR=8.8.0.0/16 \
           AMUX_ALB_CIDRS= AMUX_ALB_CIDRS=10.8.1.0/24 AMUX_ALB_CIDRS=10.9.0.0/16 AMUX_ALB_CIDRS=10.9.50.0/24 AMUX_ALB_CIDRS=0.0.0.0/0 AMUX_ALB_CIDRS=x \
           AMUX_EGRESS_DOMAINS= AMUX_EGRESS_DOMAINS=10.0.0.1 AMUX_EGRESS_DOMAINS=com 'AMUX_EGRESS_DOMAINS=*' 'AMUX_EGRESS_DOMAINS=a.b;id' \
           AMUX_STAFF_USERS=root AMUX_STAFF_USERS=amux AMUX_STAFF_USERS=daemon 'AMUX_STAFF_USERS=-x' AMUX_GITHUB_REPOS=o/r TS_AUTHKEY=x \
           AMUX_VPC_CIDR=nonsense AMUX_EDGE=alb AMUX_UPDATES=pined AMUX_IMAGE=ghcr.io/mixpeek/amux:latest "AMUX_IMAGE=ghcr.io/other/amux@$DIGEST" \
           "AMUX_MEMBERS=dana@example.com" "AMUX_MEMBERS=dana@example.com:owner" 'AMUX_MEMBERS=d;id@example.com:global' AMUX_PRIVATE=1 \
           AMUX_SERVER_BINARY=/srv/image/amux-rs AMUX_SKIP_PACKAGES=1 'AMUX_DOMAIN=box.example.com|x'; do
  run "$bad"; ok "$bad was not refused cleanly" '[[ $rc == 1 && "$(state)" == "$was" && ! -s $CALLS ]]'
done
: > /srv/signed; run; echo "$DIGEST" > /srv/signed
ok "an unsigned image went further" '[[ $rc == 1 ]] && grep -q verdict=image_signature_refused /tmp/out.log && ! grep -q "^docker " $CALLS'

# 2. The finished server, then the same again.
for pass in first second; do
  run; ok "$pass run finished" '[[ $rc == 0 ]]'; [[ $rc == 0 ]] || tail -5 /tmp/out.log
  ok "$pass: a desktop package was installed" '! grep -qE "xfce|xrdp|xorg|dbus-x11" $CALLS && [[ ! -e $H/.xsession && ! -e $H/.config/autostart ]]'
  ok "$pass: the signature library is missing" 'grep -q "apt-get install .*python3-cryptography" $CALLS'
  ok "$pass: the workers' user can sign in or use sudo" '[[ "$(passwd -S amux | cut -d" " -f2)" =~ ^L ]] && ! id -nG amux | grep -qwE "sudo|docker|adm"'
  ok "$pass: the firewall opens more than the load balancer's network" '! grep -E "^ufw allow" $CALLS | grep -vqE "^ufw allow proto tcp from 10.9.[12].0/24 to any port 443,8443 comment amux-alb$" && grep -q "from 10.9.1.0/24" $CALLS && grep -q "from 10.9.2.0/24" $CALLS'
  ok "$pass: sshd is still on" 'grep -q "systemctl disable --now ssh.service" $CALLS && grep -q "systemctl mask ssh.socket" $CALLS && grep -q "ufw --force delete allow 22/tcp" $CALLS'
  ok "$pass: somebody besides root can list how the server is set up" '[[ "$(stat -c "%U %a" /etc/amux)" == "root 700" ]]'
  ok "$pass: root's record of the modes" '[[ "$(cat /etc/amux/edge /etc/amux/ssh /etc/amux/updates | tr "\n" " ")" == "aws-alb off pinned " ]] && grep -qx "ALB=10.9.1.0/24 10.9.2.0/24" /etc/amux/alb-edge'
  ok "$pass: something still updates by itself" '[[ ! -e /etc/systemd/system/amux-update.timer && ! -e $H/.config/systemd/user/amux-builder.timer ]] && ! grep -q AMUX_REPO_DIR $H/.amux/server.env'
  ok "$pass: the updater was not given the digest" 'grep -qx "update.sh --to $DIGEST" $CALLS'
  ok "$pass: the door's config" '[[ "$(stat -c "%U:%G %a" /etc/amux-door/alb.json)" == "root:amux-door 640" ]] && jq -e ".alb_cidrs == [\"10.9.1.0/24\",\"10.9.2.0/24\"] and .owners == [\"owner@example.com\",\"second@example.com\"] and .region == \"us-east-2\"" /etc/amux-door/alb.json >/dev/null'
  ok "$pass: the unit does not name the mode" '[[ "$(grep -A1 "^User=amux-door" /etc/systemd/system/amux-door.service | tail -1)" == Environment=DOOR_MODE=alb ]]'
  ok "$pass: a password account exists" '[[ -e /etc/amux-door/users && ! -s /etc/amux-door/users ]]'
  ok "$pass: the members" '[[ "$(cut -d" " -f1 /etc/amux-door/members | tr "\n" " ")" == "dana@example.com lee@example.com " && "$(cat /srv/scopes/$(sed -n "s/^lee@example.com //p" /etc/amux-door/members))" == group:ops ]]'
  ok "$pass: the owner proof" '[[ "$(cat /etc/amux-door/front-door-owner)" == secret-frontdoor && "$(stat -c "%U %a" /etc/amux-door/front-door-owner)" == "amux-door 600" ]]'
  ok "$pass: the way out was not closed" 'grep -qx "egress.sh api.anthropic.com \*.example.org " $CALLS'
  ok "$pass: the workers are not told about the proxy" 'for k in HTTPS_PROXY https_proxy; do grep -qx "$k=http://127.0.0.1:3128" $H/.amux/server.env || exit 9; done && grep -qx NO_PROXY=localhost,127.0.0.1,::1 $H/.amux/server.env'
  for u in dana lee ssm-user; do
    ok "$pass: $u can use sudo or a password" 'id $u >/dev/null 2>&1 && ! id -nG $u | grep -qwE "sudo|adm|docker|root" && [[ "$(passwd -S $u | cut -d" " -f2)" =~ ^L ]] && ! sudo -l -U $u 2>/dev/null | grep -q "may run"'
  done
  ok "$pass: AWS's agent would give ssm-user sudo" '! grep -v "^#" /etc/sudoers.d/ssm-agent-users | grep -q .'
  [[ $pass == first ]] && { echo "ssm-user ALL=(ALL) NOPASSWD:ALL" > /etc/sudoers.d/ssm-agent-users; usermod -aG sudo dana; }   # undone by the second run
  ok "$pass: Caddy's file" 'grep -q "^box.example.com {" /etc/caddy/Caddyfile && grep -q "trusted_proxies static 10.9.1.0/24 10.9.2.0/24" /etc/caddy/Caddyfile && [[ $(grep -c "@outside not remote_ip 10.9.1.0/24 10.9.2.0/24" /etc/caddy/Caddyfile) == 3 ]] && ! grep -q "@DOMAIN@\|@ALB@" /etc/caddy/Caddyfile'
done
run AMUX_STAFF_USERS=lee; ok "someone who left can still open a session" '[[ $rc == 0 && "$(getent passwd dana | cut -d: -f7)" == */nologin && "$(chage -l dana | sed -n "s/^Account expires.*: //p")" != never && "$(getent passwd lee | cut -d: -f7)" == /bin/bash ]]'
echo 1 > /srv/egress-rc; run; ok "a server whose way out is open was called finished" '[[ $rc == 1 ]] && grep -q verdict=edge_not_locked /tmp/out.log'; echo 0 > /srv/egress-rc
printf 401 > /srv/from-here; run; ok "a Caddy that answers this machine was called finished" '[[ $rc == 1 ]] && grep -q verdict=alb_edge_wrong /tmp/out.log'; printf 403 > /srv/from-here
for v in WORKER_IDENTITY LOOPBACK_TRUST CONNECTOR_TOKEN_SCOPE PUBLISHED_APP_API EMAIL_APPROVAL_SCOPE CAPABILITIES SCHEDULE_AUTHORITY CUSTOMER_ISOLATION; do
  ok "AMUX_$v does not refuse on a customer's server" 'grep -qx "AMUX_$v=enforce" /home/amux/.amux/server.env'
done
ok "workers are not kept to their own folders" '[[ "$(grep -c "^AMUX_CAP_ISOLATION=boundary$" /home/amux/.amux/amux.env)" == 1 ]]'
echo Kept > /srv/groups/ops; run; ok "a group's own settings were written over" '[[ "$(cat /srv/groups/ops)" == Kept ]]'
run "AMUX_ALB_COMPANY=Company:example.com,example.org"; ok "the customer's own sign-in did not reach the door with its domains" '[[ $rc == 0 && "$(jq -c .company /etc/amux-door/alb.json)" == "{\"name\":\"Company\",\"domains\":[\"example.com\",\"example.org\"]}" ]]'
run "AMUX_ALB_COMPANY=Company:"; ok "a customer's sign-in for any address was accepted" '[[ $rc != 0 ]]'
run; ok "a door with no company sign-in names one" '[[ "$(jq -c .company /etc/amux-door/alb.json)" == null ]]'
run "AMUX_MEMBERS=lee@example.com:group:ops"; ok "a person taken off the list is still in" '[[ $rc == 0 && "$(cut -d" " -f1 /etc/amux-door/members)" == lee@example.com ]]'

# 3. No way back by accident.
was=$(state)
run AMUX_EDGE= AMUX_WEB_USERS=ann:pw:ann@example.com; ok "a re-run without the load balancer brought passwords back" '[[ $rc == 1 && "$(state)" == "$was" ]] && grep -q alb_mode_downgrade_refused /tmp/out.log'
run AMUX_UPDATES=image; ok "a re-run without pinned follows main again" '[[ $rc == 1 && "$(state)" == "$was" ]] && grep -q pinned_downgrade_refused /tmp/out.log'
if [[ $fail == 0 ]]; then echo "PASS $checks checks"; else echo "FAILED of $checks checks"; fi
exit $fail
