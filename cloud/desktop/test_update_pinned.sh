#!/usr/bin/env bash
# A pinned server (bootstrap.sh AMUX_UPDATES=pinned) changes only with `update.sh --to sha256:...`, only
# to an image CI signed, and goes back whole when anything about the new one is wrong. Runs the real
# update.sh, update-pinned.sh, image-verify.sh and door.py as root, against stand-ins for systemd, docker,
# cosign, Caddy and the amux server. An "image" here is a folder; its server binary is a line of text
# naming the commit it was built from.
#
# Needs git, python3 and python3-cryptography in the container, and no network (checks.yml).
set -uo pipefail
[[ $(id -u) == 0 && -e /.dockerenv ]] || { echo "refusing to run: needs root inside a throwaway container" >&2; exit 2; }
W=$(cd "$(dirname "$0")/../.." && pwd)
{ command -v git && python3 -c 'import cryptography'; } >/dev/null 2>&1 || { echo "not run: needs git, python3 and python3-cryptography in the container"; exit 2; }

H=/home/amux; S=/usr/local/sbin; IMG=/srv/images; REMOTE=/srv/remote; CALLS=/srv/calls; STATE=/var/lib/amux-update
useradd -m amux; useradd -r amux-door; useradd -r caddy
mkdir -p $IMG /etc/caddy /etc/amux /etc/amux-door /opt/amux-door /opt/amux/bin /opt/amux/src $H/Dev $H/.local/bin $H/.amux
: > $CALLS; : > /srv/signed; chmod 666 $CALLS
stub() { cat > "$S/$1"; chmod 755 "$S/$1"; }
for c in systemctl logger ufw ss sleep sysctl make npm-real; do printf '#!/bin/sh\nexit 0\n' | stub $c; done
stub npm <<'EOF'
#!/bin/sh
echo "npm $*" >> /srv/calls
[ "$1" = root ] && echo /srv/npmroot
exit 0
EOF
stub docker <<'EOF'
#!/bin/bash
echo "docker $1 $2" >> /srv/calls
case "$1" in
  pull) [[ -d /srv/images/${3#*@} ]] ;;
  create) echo "${2#*@}" ;;
  cp) id=${2%%:/*}; f=/srv/images/$id/$(basename "$2"); [[ "$2" == *package.json ]] && f=/srv/images/$id/cli.json; cp "$f" "$3" ;;
esac
EOF
# caddy refuses a file that holds BROKEN-CADDY, as the real one refuses a bad directive.
stub caddy <<'EOF'
#!/bin/sh
! grep -rqs BROKEN-CADDY /etc/caddy
EOF
# The server on 8824 is whatever binary is installed; the edge is whatever door is.
stub curl <<'EOF'
#!/bin/bash
echo "curl ${*: -1}" >> /srv/calls
url="${*: -1}"; bin=/home/amux/.local/bin/amux-server-rs
case "$url" in
  https://127.0.0.1:8824/health) read -r how commit < $bin; [[ $how == GOOD ]] || exit 7; echo "{\"commit\":\"${commit:0:12}\",\"commit_full\":\"$commit\"}" ;;
  http://127.0.0.1:8890/_door/health) printf 200 ;;
  http://127.0.0.1:8890/_door/check) if grep -q OPEN-DOOR /opt/amux-door/door.py; then printf 200; else printf 401; fi ;;
  https://amux.example.test*/*) if grep -q OPEN-CADDY /etc/caddy/Caddyfile; then printf 200; else printf 403; fi ;;
  *) exit 22 ;;
esac
EOF
# cosign says yes only to the signer, the digest and the commit the ledger names.
cat > /opt/amux/bin/cosign <<'EOF'
#!/bin/bash
echo "cosign $*" >> /srv/calls
id="" sha=""; ref="${*: -1}"
while (( $# )); do case "$1" in --certificate-identity) id=$2 ;; --certificate-github-workflow-sha) sha=$2 ;; esac; shift; done
[[ "$id" == 'https://github.com/mixpeek/amux/.github/workflows/cloud-image-main.yml@refs/heads/main' ]] || exit 1
grep -q "^${ref#*@} ${sha:-.*}\$" /srv/signed
EOF
chmod 755 /opt/amux/bin/cosign
# image-verify.sh checks cosign's own checksum on every run: answer for the stand-in, and only for it.
WANT=$(sed -n "s/^ *$(uname -m | sed 's/aarch64/aarch64|arm64/')) .*want=\([0-9a-f]*\).*/\1/p" "$W/cloud/desktop/image-verify.sh")
[[ -n "$WANT" ]] || { echo "CANNOT JUDGE: no cosign checksum for $(uname -m)"; exit 2; }
stub sha256sum <<EOF
#!/bin/sh
[ "\$1" = /opt/amux/bin/cosign ] && { echo "$WANT  \$1"; exit 0; }
exec /usr/bin/sha256sum "\$@"
EOF

# ── the source at several commits, and an image built from each ──
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@example.com GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@example.com
git config --global --add safe.directory '*'; su amux -s /bin/bash -c "git config --global --add safe.directory '*'"
git init -q $REMOTE; git -C $REMOTE config uploadpack.allowAnySHA1InWant true
mkdir -p $REMOTE/cloud $REMOTE/scripts; cp -r "$W/cloud/desktop" $REMOTE/cloud/; echo one > $REMOTE/version
printf '#!/bin/sh\necho "edge-harden" >> /srv/calls\n! grep -qs "[L]EAKS" "$0"\n' > $REMOTE/cloud/desktop/edge-harden.sh
commit() { git -C $REMOTE add -A; git -C $REMOTE commit -qm "$1"; git -C $REMOTE rev-parse HEAD; }
digest() { printf 'sha256:%064d' "$1"; }
image() {   # number, GOOD|DEAD, commit it says, commit it was signed for ("" = unsigned)
  local d; d=$(digest "$1"); mkdir -p "$IMG/$d"; echo "$2 $3" > "$IMG/$d/amux-server-rs"; echo "cli $1" > "$IMG/$d/amux-rs"
  echo '{"version":"9.9.'"$1"'"}' > "$IMG/$d/cli.json"; [[ -z "$4" ]] || echo "$d $4" >> /srv/signed
}
C1=$(commit one)
echo two > $REMOTE/version; echo '# two' >> $REMOTE/cloud/desktop/door.py; C2=$(commit two)
sed -i 's/"alb-check"/"no-such-verb"/' $REMOTE/cloud/desktop/door.py; COLD=$(commit "a door without the load balancer mode"); git -C $REMOTE reset -q --hard "$C2"
echo '# BROKEN-CADDY' >> $REMOTE/cloud/desktop/caddy-aws-alb.caddy; CCADDY=$(commit caddy); git -C $REMOTE reset -q --hard "$C2"
echo '# OPEN-DOOR' >> $REMOTE/cloud/desktop/door.py; COPEN=$(commit open); git -C $REMOTE reset -q --hard "$C2"
echo '# OPEN-CADDY' >> $REMOTE/cloud/desktop/caddy-aws-alb.caddy; CLOOP=$(commit loop); git -C $REMOTE reset -q --hard "$C2"
echo '# LEAKS' >> $REMOTE/cloud/desktop/edge-harden.sh; CLEAK=$(commit leak); git -C $REMOTE reset -q --hard "$C2"
git -C $REMOTE rm -q cloud/desktop/update-pinned.sh; CNOPIN=$(commit "before pinned servers"); git -C $REMOTE reset -q --hard "$C2"
# Every commit stays reachable for a fetch by id.
for c in $C1 $COLD $CCADDY $COPEN $CNOPIN $CLOOP $CLEAK; do git -C $REMOTE branch "keep-${c:0:8}" "$c"; done
image 1 GOOD "$C1" "$C1"; image 2 GOOD "$C2" "$C2"; image 3 DEAD "$C2" "$C2"; image 4 GOOD "$C2" "$C1"; image 5 GOOD "$COLD" "$COLD"
image 6 GOOD "$CCADDY" "$CCADDY"; image 7 GOOD "$COPEN" "$COPEN"; image 8 GOOD "$C1" ""; image 9 GOOD "$CNOPIN" "$CNOPIN"
image 10 GOOD "$CLOOP" "$CLOOP"; image 11 GOOD "$CLEAK" "$CLEAK"

# ── the server as bootstrap.sh leaves it ──
export AMUX_ROOT_SRC_REMOTE="file://$REMOTE"
git clone -q "file://$REMOTE" /opt/amux/src; git -C /opt/amux/src reset -q --hard "$C1"
chown -R amux:amux $H
su amux -s /bin/bash -c "git clone -q file://$REMOTE $H/Dev/amux"
echo pinned > /etc/amux/updates; echo aws-alb > /etc/amux/edge; printf 'DOMAIN=amux.example.test\nALB=10.9.1.0/24 10.9.2.0/24\n' > /etc/amux/alb-edge
cat > /etc/amux-door/alb.json <<'EOF'
{"alb_arn":"arn:aws:elasticloadbalancing:us-east-2:123456789012:loadbalancer/app/example/50dc6c495c0c9188","client_id":"exampleclientid1",
 "issuer":"https://cognito-idp.us-east-2.amazonaws.com/us-east-2_Example","region":"us-east-2","logout_url":"https://example.test/logout","alb_cidrs":["10.9.1.0/24"],"owners":["owner@example.com"]}
EOF
chown -R amux:amux $H; chgrp amux-door /opt/amux-door /etc/amux-door /etc/amux-door/alb.json; chmod 750 /opt/amux-door; chmod 770 /etc/amux-door; chmod 640 /etc/amux-door/alb.json
printf 'proof-1' | su amux -s /bin/bash -c "umask 077; cat > $H/.amux/front-door-owner"
UP=/opt/amux/src/cloud/desktop/update.sh

pass=0; fail=0
ok() { if eval "$2"; then pass=$((pass+1)); echo "PASS $1"; else fail=$((fail+1)); echo "FAIL $1   [$2]"; fi; }
run() { : > $CALLS; bash $UP "$@" > /srv/out 2>&1; rc=$?; }
shot() { sha256sum $H/.local/bin/* /opt/amux-door/door.py /etc/caddy/* $STATE/digest 2>/dev/null; git -C /opt/amux/src rev-parse HEAD; }
verdict() { python3 -c 'import json;print(json.load(open("/var/lib/amux-update/status.json"))["verdict"])'; }
at() { [[ "$(cat $H/.local/bin/amux-server-rs)" == "GOOD $1" && "$(git -C /opt/amux/src rev-parse HEAD)" == "$1" ]]; }

run; ok "no arguments: says it is pinned and does nothing" '[[ $rc == 0 && ! -s $CALLS ]] && grep -q pinned_no_auto_update /srv/out'
run --to main; ok "a tag is refused" '[[ $rc == 2 && ! -s $CALLS ]]'
run --to; ok "no digest is refused" '[[ $rc == 2 && ! -s $CALLS ]]'
run --to "$(digest 8)"; ok "an unsigned image is refused before docker sees it" '[[ $rc == 1 && $(verdict) == failed_unverified ]] && ! grep -q ^docker $CALLS && [[ ! -e $H/.local/bin/amux-server-rs ]]'
mv /opt/amux/bin/cosign /srv/cosign; run --to "$(digest 1)"; mv /srv/cosign /opt/amux/bin/cosign
ok "no cosign means no update" '[[ $rc == 1 && $(verdict) == failed_unverified ]] && ! grep -q ^docker $CALLS'

run --to "$(digest 1)"; ok "the first signed image installs" '[[ $rc == 0 && $(verdict) == updated && $(cat $STATE/digest) == $(digest 1) ]] && at $C1' ; [[ $rc == 0 ]] || cat /srv/out
ok "the door and Caddy come from its commit" 'cmp -s /opt/amux-door/door.py /opt/amux/src/cloud/desktop/door.py && grep -q "^amux.example.test {" /etc/caddy/Caddyfile && grep -q "trusted_proxies static 10.9.1.0/24 10.9.2.0/24" /etc/caddy/Caddyfile'
ok "the owner proof reaches the door" '[[ $(cat /etc/amux-door/front-door-owner) == proof-1 && $(stat -c "%U %a" /etc/amux-door/front-door-owner) == "amux-door 600" ]]'
ok "the agent CLIs are the image's versions, never latest" 'grep -q "npm install -g --no-fund --no-audit @anthropic-ai/claude-code@9.9.1" $CALLS && ! grep -q latest $CALLS'
ok "the amux user's checkout follows" '[[ $(su amux -s /bin/bash -c "git -C $H/Dev/amux rev-parse HEAD") == $C1 ]]'

printf '#!/bin/sh\necho "pre-update $1 $2" >> /srv/calls\n' > /etc/amux/pre-update; chmod 755 /etc/amux/pre-update
run --to "$(digest 2)"; ok "the next one installs, after the backup step" '[[ $rc == 0 && $(verdict) == updated ]] && at $C2 && grep -q "pre-update $(digest 1) $(digest 2)" $CALLS'
before=$(shot)
printf '#!/bin/sh\nexit 1\n' > /etc/amux/pre-update; run --to "$(digest 1)"; ok "a failed backup step stops the update" '[[ $rc == 1 && $(verdict) == failed_pre_update && $(shot) == "$before" ]] && ! grep -q ^docker $CALLS'
rm /etc/amux/pre-update
for n in "3:a server that does not answer" "4:an image whose signature names another commit" "5:a commit whose door has no load balancer mode" \
         "6:Caddy files Caddy refuses" "7:a door that lets a stranger in" "9:a commit from before pinned servers" \
         "10:Caddy files that answer this machine" "11:a firewall that did not close"; do
  run --to "$(digest "${n%%:*}")"
  ok "${n#*:} is rolled back whole" '[[ $rc == 1 && $(verdict) == failed_rolled_back && $(shot) == "$before" ]]'
  ok "  and says the previous version is back" 'python3 -c "import json;d=json.load(open(\"$STATE/status.json\"))[\"detail\"];assert d.endswith(\"previous version restored\"),d"'
done
ok "every attempt is in the history, in order" '[[ $(python3 -c "import json;print(\" \".join(json.loads(l)[\"verdict\"] for l in open(\"$STATE/history.jsonl\")))") == "failed_unverified failed_unverified updated updated failed_pre_update failed_rolled_back failed_rolled_back failed_rolled_back failed_rolled_back failed_rolled_back failed_rolled_back failed_rolled_back failed_rolled_back" ]]'
( exec 8>$STATE/lock; flock 8; run --to "$(digest 1)"; exit $rc ); locked=$?; ok "an update already running is an error for a person" '[[ $locked == 1 && $(shot) == "$before" ]]'
run; ok "and a stray timer still does nothing" '[[ $rc == 0 && ! -s $CALLS && $(shot) == "$before" ]]'
rm /etc/amux/updates; run --to "$(digest 1)"; ok "--to does nothing on a server that follows main" '[[ $rc == 2 && $(shot) == "$before" ]]'

echo "$pass passed, $fail failed"; [[ $fail == 0 ]]
