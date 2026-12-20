#!/usr/bin/env bash
# bootstrap.sh is re-run on live servers (to rotate sign-ins, or after a partial failure), so it must
# not follow a link a worker planted in its own home (security review 2026-12-18). Runs the real
# script as root with each name it writes there planted as a link to a root-owned file, checks that
# the file is untouched and unread, then runs it on a clean home, twice, and checks it did its job.
# Also: no secret is in a command's arguments, no fixed name in /tmp is written, a package that is not
# the expected file is not installed, and a copy of the script that others can write does not run.
# Needs a throwaway Linux root:
#   docker run --rm -v "$PWD":/w:ro ubuntu:24.04 bash /w/cloud/desktop/test_bootstrap_home_writes.sh
set -uo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
if [[ "$(id -u)" != 0 || ! -e /.dockerenv ]]; then echo "not run: needs root in a throwaway container"; exit 2; fi
need() { for c in jq git python3 sudo envsubst openssl; do command -v "$c" >/dev/null || return 1; done; }
need || { apt-get update -qq && apt-get install -y -qq jq git python3 sudo gettext-base openssl >/dev/null; } 2>&1 | tail -2
need || { echo "not run: packages missing"; exit 2; }
# The script refuses to run from a folder others can write, as a mounted checkout is.
mkdir -p /srv/boot; cp "$HERE"/* /srv/boot/ 2>/dev/null; cp "${1:-$HERE/bootstrap.sh}" /srv/boot/bootstrap.sh; chown -R root:root /srv/boot; chmod -R go-w /srv/boot
BOOT=/srv/boot/bootstrap.sh
useradd -m amux; useradd -r caddy; useradd -r amux-door
H=/home/amux; U=$H/.config/systemd/user; S=/usr/local/sbin
mkdir -p /srv/image /etc/caddy /var/log/caddy /etc/ssh/sshd_config.d /opt/amux/src/.git /opt/amux/src/cloud/desktop /root/victims /run/user/"$(id -u amux)"
printf '#!/bin/sh\necho new\n' > /srv/image/amux-server-rs; cp /srv/image/amux-server-rs /srv/image/amux-rs
python3 -c 'import socket,sys; socket.socket(socket.AF_UNIX).bind(sys.argv[1])' "/run/user/$(id -u amux)/bus"
# Stand-ins for what a container does not have. curl answers the server's identity and invite routes.
stub() { printf '#!/bin/bash\n%s\n' "$2" > "$S/$1"; chmod 755 "$S/$1"; }
for c in systemctl loginctl ufw caddy adduser sysctl sshd ss sleep make cargo apt-get; do stub $c 'exit 0'; done
stub swapon 'echo /swapfile'
stub ssh-keyscan 'echo "github.com ssh-ed25519 AAAA"'
stub ssh 'exit 1'
stub restic 'exit 0'; stub cloud-init 'exit 0'
stub dpkg 'echo "$*" >> /tmp/dpkg.log; exit 0'
stub tailscale 'echo "tailscale $*" >> /tmp/argv; [ "$1" = status ] && exit 1; for a in "$@"; do case "$a" in file:*) cat "${a#file:}" >> /tmp/given;; esac; done; exit 0'
stub ssh-keygen 'while [ $# -gt 0 ]; do [ "$1" = -f ] && f=$2; shift; done; echo private > "$f"; echo "public key" > "$f.pub"'
# curl keeps its arguments, and what it is given on stdin, so a case can say where a secret went.
cat > $S/curl <<'C'
#!/bin/bash
echo "curl $*" >> /tmp/argv; cfg=""; all="$*"; out=""
while [ $# -gt 0 ]; do case "$1" in -K) cfg=$(cat); echo "$cfg" >> /tmp/given;; -o) out=$2;; esac; shift; done
case "$all $cfg" in
  *api/identity*) echo '{"is_local_member":true,"access_scope":{"level":"global"}}' ;;
  *api/org/invites*) echo '{"token":"secret-invite"}' ;;
  *api.github.com*) [ -n "$out" ] && echo '{}' > "$out"; printf 201 ;;
  *litestream*) echo 'not the package' > "$out" ;;
  *health*) echo '{"commit":"abc"}' ;;
esac
exit 0
C
chmod 755 $S/curl
stub docker 'case "$1" in create) echo cid;; cp) cp "/srv/image/${2##*/}" "$3";; image) echo sha256:abcdefabcdefabcdef;; esac; exit 0'
sed -i 's|^Defaults.*secure_path.*|Defaults secure_path="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"|' /etc/sudoers
export PATH="$S:$PATH"
git config --system --add safe.directory '*'
home() {
  find $H -mindepth 1 -delete; rm -rf /etc/amux-door /opt/amux-door /etc/amux
  mkdir -p $H/Dev/amux/scripts/hooks $H/.amux; git init -q $H/Dev/amux
  cp "$HERE"/../../scripts/amux-server.service.template "$HERE"/../../scripts/amux-builder.service.template "$HERE"/../../scripts/amux-builder.timer.template $H/Dev/amux/scripts/
  : > $H/Dev/amux/scripts/hooks/install-native-status-hooks.py
  printf 'KEEP=1\nANTHROPIC_API_KEY=old\n' > $H/.amux/server.env; chmod 600 $H/.amux/server.env
  # The owner proof the server mints at its first start (loopback_trust.rs); setup's invite call sends it.
  printf 'secret-frontdoor\n' > $H/.amux/front-door-owner; chmod 600 $H/.amux/front-door-owner
  echo '# mine' > $H/.profile; chown -R amux:amux $H
}
run() {
  env AMUX_SKIP_PACKAGES=1 AMUX_SKIP_GROK=1 AMUX_DOMAIN=box.example.com AMUX_WEB_USERS='ann:pw:ann@example.com' \
    ANTHROPIC_API_KEY=key-0123456789abcdefghijklmnop GITHUB_TOKEN="${GH-secret-github}" TS_AUTHKEY=secret-tailnet AMUX_SSH_KEYS='ssh-ed25519 AAAAtest ann' AMUX_GITHUB_REPOS=o/r "$@" \
    timeout -k 5 "${LIMIT:-600}" bash "$BOOT" > /tmp/out.log 2>&1; rc=$?
}
fail=0; checks=0
ok() { checks=$((checks+1)); if eval "$2"; then :; else echo "FAIL $1"; fail=1; fi; }

# 1. One planted link at a time, in source mode, which writes the most names. The clean run goes first:
# if it stops early, the names written after that point were never tried.
home; run AMUX_UPDATES=source AMUX_UPDATE_FOLLOW_MIN=5
[[ $rc == 0 ]] || { echo "the clean run stopped early, so nothing below means anything (rc=$rc)"; tail -20 /tmp/out.log; exit 1; }
n=0
for at in .xsession .profile .config/autostart/chrome-cdp.desktop .amux/server.env .amux/server.env.tmp \
          .local/bin/amux-server-rs.new .local/bin/amux-rs.new .claude/settings.json .claude/settings.json.tmp .claude.json .claude.json.tmp \
          .config/systemd/user/amux-server.service .config/systemd/user/amux-builder.timer .config/systemd/user/amux-follow-main.service \
          .ssh/authorized_keys .ssh/config .ssh/github_o-r.pub Dev/amux/scripts/amux-server.service.template \
          .config .local .claude .ssh .amux; do
  home; n=$((n+1)); V=/root/victims/$n
  # A directory name gets a root-owned directory, anything else a root-owned file.
  case "$at" in
    .config|.local|.claude|.ssh|.amux) mkdir $V; chmod 755 $V; kind=dir ;;
    *) printf 'ROOT ONLY %s\n' "$n" > $V; chmod 600 $V; kind=file ;;
  esac
  look() { find $V -printf '%P %U:%G:%m '; [[ $kind == dir ]] || sha256sum < $V; }
  before="$(look)"
  runuser -u amux -- bash -c 'mkdir -p "$(dirname "$2")"; rm -rf "$2"; ln -sfn "$1" "$2"' _ $V "$H/$at"
  run AMUX_UPDATES=source AMUX_UPDATE_FOLLOW_MIN=5
  ok "a link at ~/$at reached the root-owned $kind" '[[ "$(look)" == "$before" ]]'
  ok "a link at ~/$at had its root-owned content copied out" '! grep -rqs "ROOT ONLY $n" $H /etc/amux-door /etc/caddy /root/amux-deploy-keys.txt /tmp/out.log'
  ok "with ~/$at planted, root left a file it owns in the home" '[[ -z "$(find $H -user root -print -quit)" ]]'
done

# 1b. A named pipe where a file belongs: setup refuses it, and never waits on it. A name setup replaces
# without reading is no reason to stop.
for at in .profile .gitconfig .amux/server.env .amux/server.env.tmp .claude/settings.json .claude.json.tmp .ssh/authorized_keys .ssh/config; do
  home; runuser -u amux -- bash -c 'mkdir -p "$(dirname "$1")"; rm -rf "$1"; mkfifo "$1"' _ "$H/$at"
  LIMIT=120 run
  ok "a pipe at ~/$at: rc=$rc, not refused by name" '[[ $rc == 1 ]] && grep -q "verdict=bootstrap_refused_not_a_file: $H/$at " /tmp/out.log'
done
home; runuser -u amux -- mkfifo $H/.xsession; LIMIT=120 run
ok "a pipe at a name setup replaces stopped it (rc=$rc)" '[[ $rc == 0 && "$(cat $H/.xsession)" == startxfce4 ]]'

# 2. Nothing of the user's runs or is installed as root: the script alone, beside none of its files.
home; mkdir -p $H/Dev/amux/cloud/desktop /srv/alone; cp $BOOT /srv/alone/bootstrap.sh
cp "$HERE"/*.caddy "$HERE"/door.py /opt/amux/src/cloud/desktop/; echo 'exit 0' > /opt/amux/src/cloud/desktop/edge-harden.sh
echo 'touch /root/ran-as-root' > $H/Dev/amux/cloud/desktop/edge-harden.sh; echo '# planted' > $H/Dev/amux/cloud/desktop/door.py
chown -R amux:amux $H
BOOT=/srv/alone/bootstrap.sh; run; BOOT=/srv/boot/bootstrap.sh
ok "the user's checkout ran as root" '[[ ! -e /root/ran-as-root ]]'
ok "the door came from the root-owned checkout" '[[ -s /opt/amux-door/door.py ]] && ! grep -q planted /opt/amux-door/door.py'

# 2b. Secrets, /tmp, the downloaded package, and a copy of the script that others can write.
home; rm -f /tmp/argv /tmp/given; V=/root/victims/tmp; echo keep > $V; before="$(sha256sum < $V)"
for f in amux-deploy-key.json litestream.deb; do runuser -u amux -- ln -sfn $V /tmp/$f; done
run; run
ok "a secret was an argument: $(grep -ho 'secret-[a-z]*' /tmp/argv | sort -u | tr '\n' ' ')" '! grep -q secret- /tmp/argv'
for x in github tailnet invite frontdoor; do ok "the $x secret still arrives" "grep -q secret-$x /tmp/given"; done
ok "a deploy key GitHub took is not listed to add by hand" '[[ ! -s /root/amux-deploy-keys.txt ]]'
rm -f /tmp/dpkg.log; run AMUX_IMAGE_BUILD=1
ok "a package that is not the expected file was installed" '[[ $rc != 0 && ! -e /tmp/dpkg.log ]] && grep -q verdict=litestream_checksum_mismatch /tmp/out.log'
ok "a link in /tmp was followed" '[[ "$(sha256sum < $V)" == "$before" ]]'
ok "scratch space was left behind" '! compgen -G "/var/lib/amux-bootstrap.*" >/dev/null'
rm -f /tmp/amux-deploy-key.json /tmp/litestream.deb
cp $BOOT $H/Dev/amux/cloud-bootstrap.sh; mkdir -p -m 777 /srv/open/in; chmod 777 /srv/open; cp $BOOT /srv/open/in/bootstrap.sh; ln -s $BOOT $H/link.sh; chown -R -h amux:amux $H
home_is() { find $H -printf '%p %T@\n' | sort | sha256sum; }
was="$(home_is)"
for BOOT in $H/Dev/amux/cloud-bootstrap.sh /srv/open/in/bootstrap.sh $H/link.sh; do
  run
  ok "$BOOT, which others can write or replace, ran on a live server" '[[ $rc != 0 && "$(home_is)" == "$was" ]] && grep -q verdict=bootstrap_refused_writable_path /tmp/out.log && grep -q "bash /opt/amux/src/cloud/desktop/bootstrap.sh" /tmp/out.log'
done
# A first boot from the image's checkout goes on from the root-owned copy.
home; mkdir -p $H/Dev/amux/cloud/desktop; cp /srv/boot/bootstrap.sh $H/Dev/amux/cloud/desktop/; chown -R amux:amux $H; cp /srv/boot/* /opt/amux/src/cloud/desktop/
BOOT=$H/Dev/amux/cloud/desktop/bootstrap.sh; run; BOOT=/srv/boot/bootstrap.sh
ok "a first boot goes on from the root-owned copy" '[[ $rc == 0 && -s /etc/amux-door/users ]] && grep -q verdict=bootstrap_handed_to_root_copy /tmp/out.log'

# 3. A clean home: the job is done, by the user, and a second run changes nothing it should not.
home
for pass in first second; do
  GH= run AMUX_UPDATES=source AMUX_UPDATE_FOLLOW_MIN=5   # no GitHub token: the key is listed to add by hand
  ok "$pass run finished" '[[ $rc == 0 ]]'
  E=$H/.amux/server.env
  ok "$pass run: server.env" 'grep -qx KEEP=1 $E && grep -qx AMUX_RS_BIND=127.0.0.1 $E && [[ "$(grep -c ^ANTHROPIC_API_KEY= $E)" == 1 ]] && ! grep -q "=old" $E && [[ "$(stat -c "%U %a" $E)" == "amux 600" ]]'
  ok "$pass run: binaries" '[[ "$($H/.local/bin/amux-server-rs)" == new && "$(stat -c "%U %a" $H/.local/bin/amux-rs)" == "amux 755" ]]'
  ok "$pass run: Claude settings" 'jq -e ".skipDangerousModePermissionPrompt and .env.DISABLE_AUTOUPDATER == \"1\"" $H/.claude/settings.json >/dev/null && jq -e ".customApiKeyResponses.approved == [\"6789abcdefghijklmnop\"]" $H/.claude.json >/dev/null'
  ok "$pass run: units" 'grep -q "$H/.local/bin" $U/amux-server.service && [[ -s $U/amux-builder.service && -s $U/amux-builder.timer ]] && grep -q 5min $U/amux-follow-main.timer'
  ok "$pass run: login files" '[[ "$(cat $H/.xsession)" == startxfce4 && "$(grep -c .local/bin $H/.profile)" == 1 ]] && grep -q chrome-amux $H/.config/autostart/chrome-cdp.desktop'
  ok "$pass run: SSH" '[[ "$(grep -c AAAAtest $H/.ssh/authorized_keys)" == 1 && "$(stat -c "%U %a" $H/.ssh/authorized_keys)" == "amux 600" && "$(grep -c "^Host github.com-o-r$" $H/.ssh/config)" == 1 ]] && grep -q "public key" /root/amux-deploy-keys.txt'
  ok "$pass run: nothing in the home is root's" '[[ -z "$(find $H -user root -print -quit)" ]]'
done
run CLAUDE_CODE_OAUTH_TOKEN=sub
ok "a subscription drops the API key" 'grep -qx CLAUDE_CODE_OAUTH_TOKEN=sub $H/.amux/server.env && ! grep -q ^ANTHROPIC_API_KEY= $H/.amux/server.env'
if [[ $fail == 0 ]]; then echo "PASS $checks checks"; else echo "--- last run rc=$rc"; tail -20 /tmp/out.log; echo "FAILED of $checks checks"; fi
exit $fail
