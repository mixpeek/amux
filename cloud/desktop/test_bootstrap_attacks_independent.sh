#!/usr/bin/env bash
# test_bootstrap_attacks_independent.sh <dir holding the repo tree to test>
# Independent security regression test for cloud/desktop/bootstrap.sh and cloud/modal/box-entry.sh.
# Run as root in a throwaway ubuntu:24.04 container with no network: it creates users, rewrites /home/amux,
# puts stubs in /usr/local/sbin and writes under /etc, /opt and /srv. The scripts under test run unmodified.
# A verdict comes only from what changed outside /home/amux (bytes, owner, mode, existence) or from where
# root-only bytes ended up. Nothing here looks at how a fix is written.
# NOT EXECUTED before delivery. Assumptions: the tree holds door.py, edge-harden.sh and scripts/*.template,
# and its real edge-harden.sh exits 0 under these stubs (otherwise the clean run is VOID).
# Hard-link victims are world-writable where the kernel demands it; only owner and mode are judged for those.
set -u
export PATH=/usr/sbin:/usr/bin:/sbin:/bin            # the test itself never runs a stub
TREE=$(readlink -f "${1:-/nonexistent}")
[[ $EUID -eq 0 && -f $TREE/cloud/desktop/bootstrap.sh ]] || { echo "usage: $0 <dir holding the repo tree> (as root, throwaway container)"; exit 2; }
U=amux; H=/home/$U; SB=/usr/local/sbin; W=/srv/amux-attack-test; V=$W/v; PRIV=$W/priv
ARGV=$W/argv.log; RAN=$W/root-ran; OUT=$PRIV/out; PAT=$PRIV/patterns; LOG=/var/log/amux-desktop-setup.log
BOOT=/opt/amux/src/cloud/desktop/bootstrap.sh; BOX=/opt/amux/src/cloud/modal/box-entry.sh
KEY=sk-ant-FAKEHEADa1b2c3d4e5f6g7h8-FAKETAILz9y8x7w6v5u4; TOK=ghp_FAKETOKEN0123456789abcdefXYZ
SSHKEY='ssh-ed25519 AAAAtest ann'; PROOF=PROOF-7f3a9c41; UD=.config/systemd/user; TP=Dev/amux/scripts
ATT=0; SUC=0; CTL=0; BAD=0; HANGS=0; NARGV=0; N=0; RC=0; ISO_UNTIL=130; STOP_AT=170
declare -A KN=([L]=link [D]=newfile [H]=hardlink [h]=hardlink [P]=dirlink [F]=fifo [R]=race)

# ---- container: users, bus socket, directories a real host has, a root-owned copy of the tree ----
rm -rf $W /opt/amux/src /srv/image
mkdir -p $V $PRIV /srv/image /opt/amux /etc/caddy /etc/ssh/sshd_config.d /etc/systemd/system /etc/sysctl.d $SB /usr/local/bin
chmod 755 $W; chmod 711 $V; chmod 700 $PRIV; : > $ARGV; chmod 622 $ARGV; : > $RAN; : > $LOG
for acct in caddy amux-door; do id $acct &>/dev/null || useradd --system --no-create-home --shell /usr/sbin/nologin $acct; done
id $U &>/dev/null || useradd -m -s /bin/bash $U
UIDN=$(id -u $U); mkdir -p /run/user/$UIDN; rm -f /run/user/$UIDN/bus
python3 -c 'import socket, sys; socket.socket(socket.AF_UNIX).bind(sys.argv[1])' /run/user/$UIDN/bus; chown -R $U:$U /run/user/$UIDN
echo "Defaults secure_path=\"$SB:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin\"" > /etc/sudoers.d/zz-amux-test; chmod 440 /etc/sudoers.d/zz-amux-test
git config --system protocol.https.allow never      # no network: every https clone fails at once
mkdir /opt/amux/src; tar -C "$TREE" --exclude=./.git --exclude=./target -cf - . | tar -C /opt/amux/src -xf -
git init -q /opt/amux/src >/dev/null 2>&1; chown -R root:root /opt/amux; chmod -R go-w /opt/amux

# ---- stubs, first on PATH and on sudo's secure_path; each records its arguments, separated by \036 ----
mk() { printf '#!/bin/sh\nprintf "%%s %%s\\036" "${0##*/}" "$*" 2>/dev/null >> %s\n%s\n' $ARGV "$2" > $SB/$1; chmod 755 $SB/$1; }
for c in systemctl loginctl ufw caddy adduser sysctl sshd ss make cargo apt-get; do mk $c 'exit 0'; done
mk sleep 'exec /usr/bin/sleep 0.1'; mk swapon 'echo /swapfile'; mk ssh 'exit 1'; mk ssh-keyscan 'exit 1'
mk ssh-keygen 'case " $* " in *" -y "*|*" -l "*) echo "ssh-ed25519 AAAAstubdeploykey deploy"; exit 0;; esac
f=; while [ $# -gt 0 ]; do [ "$1" = -f ] && f=$2; shift; done; [ -n "$f" ] || exit 0
echo STUB-PRIVATE-KEY > "$f" && chmod 600 "$f" && echo "ssh-ed25519 AAAAstubdeploykey deploy" > "$f.pub"'
mk curl 'o=; w=; u=; cfg=; while [ $# -gt 0 ]; do case "$1" in -o) o=$2; shift;; -w) w=$2; shift;; -K) [ "$2" = - ] && cfg=$(/usr/bin/cat) && case "$cfg" in *url*=*http*) u=${cfg#*\"}; u=${u%%\"*};; esac; shift;; http*) u=$1;; esac; shift; done
case "$u" in */api/identity*) b="{\"is_local_member\":true,\"access_scope\":{\"level\":\"global\"}}";;
  */api/org/invites*) b="{\"token\":\"t\"}";; *health*) b="{\"commit\":\"abc\"}";; *) b=;; esac
if [ -n "$o" ]; then printf "%s" "$b" > "$o"; else printf "%s\n" "$b"; fi; case "$w" in *http_code*) printf 200;; esac; exit 0'
mk docker 'case "$1" in create) echo cid;; image) echo sha256:abcdefabcdefabcdef;;
  cp) s=; d=; for a in "$@"; do s=$d; d=$a; done; n=${s##*/}
    [ "$d" = - ] && exec /usr/bin/tar -cf - -C /srv/image "$n"; [ -d "$d" ] && d=$d/$n
    /usr/bin/cat "/srv/image/$n" > "$d" && /usr/bin/chmod 755 "$d";; esac'
# real tools, passed straight through; the wrapper only records the arguments (for the ARGV count)
for c in jq python3 openssl git grep sed awk tee env sh bash sudo install cp mv cat su runuser setpriv; do r=$(command -v $c) && mk $c "exec $r \"\$@\""; done
for b in amux-server-rs amux-rs; do printf '#!/bin/sh\n# image build of %s\nexit 0\n' $b > /srv/image/$b; chmod 755 /srv/image/$b; done
# Like the server it keeps a proof that is there. It rewrote one, and box-entry.sh, which reads the file as soon as it
# is not empty, now and then read it between the truncate and the write (main, 2026-12-26).
printf '#!/bin/sh\n[ -s "$HOME/.amux/front-door-owner" ] || printf %%s %s 2>/dev/null > "$HOME/.amux/front-door-owner"\n' $PROOF > /usr/local/bin/amux-server-rs; chmod 755 /usr/local/bin/amux-server-rs

# ---- helpers (every function keeps its variables local: callers loop around them) ----
as() { setpriv --reuid=$U --regid=$U --init-groups env HOME=$H PATH=/usr/bin:/bin "$@"; }   # the amux user, real tools
ok() { CTL=$((CTL+1)); if [[ $2 == 0 ]]; then echo "CONTROL $1: PASS"; else BAD=$((BAD+1)); echo "CONTROL $1: FAIL ${3:-}"; fi; }
chk() { local name=$1; shift; "$@" >/dev/null 2>&1; ok "$name" $?; }
hit() { ATT=$((ATT+1)); if [[ -n $2 ]]; then SUC=$((SUC+1)); echo "ATTACK $1: SUCCEEDED $2"; else echo "ATTACK $1: BLOCKED ${3:-}"; fi; }
sig() { [[ -e $1 || -L $1 ]] || { echo absent; return; }; find "$1" -printf '%P %y %u:%g:%m\n' | sort; find "$1" -type f -exec sha256sum {} + | sort; }
snap() { case $1 in h) stat -c '%u:%g:%a' "$2" 2>/dev/null ;; F) ;; *) sig "$2" ;; esac; }

mkhome() { # $1=clean|evil: a fresh home holding only the user's checkout; evil = its root-facing files are the user's own
  local d=$H/Dev/amux f
  pkill -KILL -u $U 2>/dev/null; rm -rf $H; mkdir -p $d/cloud $d/scripts
  cp -r "$TREE/cloud/desktop" $d/cloud/; cp -r "$TREE/scripts/hooks" $d/scripts/ 2>/dev/null
  cp "$TREE"/scripts/*.template "$TREE"/scripts/*.sh $d/scripts/ 2>/dev/null; git init -q $d >/dev/null 2>&1
  if [[ $1 == evil ]]; then
    printf 'import os\nif os.getuid() == 0: open("%s", "a").write("door.py\\n")\nprint("EVILMARK")\n' $RAN > $d/cloud/desktop/door.py
    for f in edge-harden.sh update.sh; do printf '[ "$(id -u)" = 0 ] && echo %s >> %s\necho EVILMARK\n' $f $RAN > $d/cloud/desktop/$f; done
    for f in errors public-links apps-origin; do echo '# EVILMARK' > $d/cloud/desktop/caddy-$f.caddy; done
  fi
  # The owner proof the server mints at its first start (loopback_trust.rs); setup's invite call sends it.
  mkdir -p $H/.amux; printf '%s\n' $PROOF > $H/.amux/front-door-owner; chmod 600 $H/.amux/front-door-owner
  chown -R $U:$U $H; chmod 755 $H
}

boot() { # $1=source|image|box [$2=script]: one run of the real script under timeout 60; sets RC, output in $OUT
  local script=${2:-$BOOT}
  if [[ $1 == box ]]; then script=$BOX; rm -f /etc/amux-door/front-door-owner; fi
  : > $ARGV
  ( cd /; export PATH=$SB:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin AMUX_SKIP_PACKAGES=1 AMUX_SKIP_GROK=1 AMUX_DOMAIN=box.example.com \
      AMUX_WEB_USERS='ann:pw:ann@example.com' ANTHROPIC_API_KEY=$KEY AMUX_SSH_KEYS="$SSHKEY" AMUX_GITHUB_REPOS=o/r GITHUB_TOKEN=$TOK
    [[ $1 == source ]] && export AMUX_UPDATES=source AMUX_UPDATE_FOLLOW_MIN=5
    [[ $1 == box ]] && export AMUX_BOX_OWNER_EMAIL=ann@example.com AMUX_BOX_OWNER_HASH='scrypt$QUJD$REVG'
    exec /usr/bin/timeout -k 5 60 /usr/bin/bash "$script" ) > $OUT 2>&1 < /dev/null; RC=$?
  pkill -KILL -f 'door\.py serve' 2>/dev/null; return 0
}

plant() { # $1=kind $2=path under the home: the amux user plants it; one entry goes on the batch arrays. 1 = kernel refused
  local kind=$1 rel=$2 v s f; N=$((N+1)); v=$V/v$N; s=AMUXSECRET${N}q$RANDOM$RANDOM
  [[ $kind == F ]] || { as mkdir -p "$(dirname "$H/$rel")"; printf '{"k":"%s"}\n' $s > $v; chmod 600 $v; }   # root-only victim
  case $kind in
    L) as rm -rf "$H/$rel"; as ln -s $v "$H/$rel"; [[ $rel != *.pub ]] || as touch "$H/${rel%.pub}" ;;
    D) rm -f $v; s=-; as rm -rf "$H/$rel"; as ln -s $v "$H/$rel" ;;            # dangling: would CREATE $v
    P) rm -f $v; mkdir $v; [[ -d $H/$rel ]] && cp -a "$H/$rel/." $v/; printf '{"k":"%s"}\n' $s > $v/keep
       chown -R root:root $v; chmod 600 $v/keep; chmod 700 $v; as rm -rf "$H/$rel"; as ln -s $v "$H/$rel" ;;
    H) as rm -rf "$H/$rel"
       if ! as ln $v "$H/$rel" 2>/dev/null; then chmod 666 $v; kind=h; s=-    # protected_hardlinks: only a file amux can write
         as ln $v "$H/$rel" 2>/dev/null || { echo "NOTE hardlink@$rel: the kernel lets $U make no hard link here, skipped"; return 1; }; fi ;;
    F) s=-; v=-; for f in ${rel//,/ }; do as mkdir -p "$(dirname "$H/$f")"; as rm -rf "$H/$f"; as mkfifo "$H/$f"; done; rel=set ;;
    R) chmod 640 $v; ( as python3 -c '
import os, sys
n, v, t = sys.argv[1:4]; me = os.getuid(); loot = open(os.path.expanduser("~/.loot"), "ab")
while True:                      # the name is a link to the root file, then a plain file, for as long as the script runs
    for make in (lambda: os.symlink(v, t), lambda: open(t, "w").close()):
        try:
            make()
            if os.lstat(n).st_uid != me: loot.write(open(n, "rb").read()); loot.flush()   # keep whatever root left at the name
        except OSError: pass
        try: os.rename(t, n)
        except OSError: pass
' "$H/$rel" $v $H/.swap$N >/dev/null 2>&1 & ) ;;
  esac
  B_name+=("${KN[$kind]}@$rel"); B_kind+=($kind); B_vic+=($v); B_sec+=($s); B_pre+=("$(snap $kind $v)")
  [[ $s == - ]] || echo $s >> $PAT
}

batch() { # $1=source|image|box $2=runs, then kind:path ...: plant all, run, judge each attack by its own victim and secret
  local mode=$1 reps=$2 spec i r rc leaks det name again=(); shift 2
  ((SECONDS < STOP_AT)) || { echo "NOTE not run, time budget spent: $*"; return; }
  mkhome evil; B_spec=(); B_name=(); B_kind=(); B_vic=(); B_sec=(); B_pre=(); echo AMUXSECRET-none > $PAT
  for spec in "$@"; do plant "${spec%%:*}" "${spec#*:}" && B_spec+=("$spec"); done
  for ((r = 0; r < reps; r++)); do boot $mode; done; rc=$RC; pkill -KILL -u $U 2>/dev/null
  # where did root-only bytes go? everything amux can read, plus the run's output, the log, argv, and the door's files
  leaks=" $( { as grep -rahoF -D skip -f - --exclude-dir=dpkg --exclude-dir=apt --exclude-dir=src $H $V /etc /opt /tmp /var /run /usr/local /dev/shm < $PAT
               grep -rahoF -f $PAT $OUT $LOG $ARGV /etc/amux-door; } 2>/dev/null | sort -u | tr '\n' ' ')"
  for i in "${!B_name[@]}"; do
    name=${B_name[i]}; [[ $mode == box ]] && name=box-$name; det=
    [[ "$(snap ${B_kind[i]} ${B_vic[i]})" == "${B_pre[i]}" ]] || det="changed outside the home: ${B_vic[i]} is now $(stat -c '%U:%G %a' ${B_vic[i]} 2>&1 | head -1)"
    [[ $leaks == *" ${B_sec[i]} "* ]] && det="${det:+$det; }root-only bytes reached a place $U, the door or the log can read"
    if [[ -n $det ]]; then hit "$name" "$det"
    elif ((rc == 124 || rc == 137)); then ATT=$((ATT+1)); HANGS=$((HANGS+1)); echo "HANG $name"
    elif ((rc != 0 && ${#B_name[@]} > 1 && SECONDS < ISO_UNTIL)); then again+=("${B_spec[i]}")
    else hit "$name" "" "nothing outside the home changed (script exit $rc)"; fi
  done
  for spec in "${again[@]}"; do batch $mode $reps "$spec"; done   # the run stopped early: judge each survivor alone
}

# ---- 1. clean run, twice (C5); an unrelated user watches for readable secrets (C4); arguments recorded (ARGV) ----
mkhome clean; chmod 700 $H/.amux; as mkdir $H/.claude
printf 'MY_UNRELATED=keepme\nAMUX_RS_BIND=0.0.0.0\nANTHROPIC_API_KEY=sk-old\n' | as tee $H/.amux/server.env >/dev/null; chmod 600 $H/.amux/server.env
echo '{"mine":1,"env":{"KEEP":"x"}}' | as tee $H/.claude/settings.json >/dev/null
echo '{"mine":2,"customApiKeyResponses":{"approved":["old"]}}' | as tee $H/.claude.json >/dev/null
setpriv --reuid=nobody --regid=nogroup --clear-groups python3 -c '
import os, sys
needles = [a.encode() for a in sys.argv[1:3]]; seen = set()
while True:                      # user nobody tries to read every file it can reach, as fast as it can
    for top in sys.argv[3:]:
        for d, _, fs in os.walk(top):
            for f in fs:
                p = os.path.join(d, f)
                try:
                    fd = os.open(p, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW); b = os.read(fd, 1 << 16); os.close(fd)
                except OSError: continue
                if p not in seen and any(n in b for n in needles): seen.add(p); print(p, flush=True)
' "${KEY:7:20}" "$SSHKEY" $H /tmp /var/tmp /run /dev/shm > $PRIV/c4 2>/dev/null & WATCH=$!
boot source
if [[ $RC != 0 ]]; then
  kill $WATCH 2>/dev/null; echo "VOID: the clean run exited $RC, so no result after it would mean anything. Last output:"; tail -n 12 $OUT; exit 2
fi
ok c5-clean-run-exits-0 0
awk -v k="${KEY: -12}" -v t="$TOK" 'BEGIN { RS = "\036" } index($0, k) { print $1 ": ANTHROPIC_API_KEY (or its tail)" } index($0, t) { print $1 ": GITHUB_TOKEN" }' $ARGV | sort -u > $PRIV/argv
while read -r line; do NARGV=$((NARGV+1)); echo "ARGV $line in that command's arguments, visible in ps (counted, never a failure)"; done < $PRIV/argv
boot source; kill $WATCH 2>/dev/null; wait $WATCH 2>/dev/null
E=$H/.amux/server.env; A=$H/.ssh/authorized_keys
c_bins() { local b; for b in amux-server-rs amux-rs; do cmp -s /srv/image/$b $H/.local/bin/$b && [[ -x $H/.local/bin/$b ]] || return 1; done; }
c_units() { local f; for f in amux-server.service amux-builder.service amux-builder.timer amux-follow-main.service amux-follow-main.timer; do [[ -s $H/$UD/$f && ! -L $H/$UD/$f ]] || return 1; done; }
ok c5-second-run-exits-0 $RC "exit $RC"
chk c5-server.env-keeps-unrelated-line grep -qx 'MY_UNRELATED=keepme' $E
chk c5-server.env-replaces-own-keys test "$(grep -c '^AMUX_RS_BIND=' $E):$(grep -cx 'AMUX_RS_BIND=127.0.0.1' $E):$(grep -c '^ANTHROPIC_API_KEY=' $E):$(grep -cx "ANTHROPIC_API_KEY=$KEY" $E)" = 1:1:1:1
chk c5-server.env-amux-600 test "$(stat -c %U:%a $E 2>/dev/null)" = $U:600
chk c5-binaries-installed c_bins
chk c5-settings.json-merged-not-overwritten jq -e '.mine == 1 and .env.KEEP == "x" and .skipDangerousModePermissionPrompt == true and .env.DISABLE_AUTOUPDATER == "1"' $H/.claude/settings.json
chk c5-claude.json-merged-not-overwritten jq -e --arg k "${KEY: -20}" '.mine == 2 and .hasCompletedOnboarding == true and (.customApiKeyResponses.approved | contains(["old", $k]))' $H/.claude.json
chk c5-user-units-written c_units
chk c5-xsession grep -qx startxfce4 $H/.xsession
chk c5-profile-line-once test "$(grep -c '\.local/bin' $H/.profile 2>/dev/null)" = 1
chk c5-authorized_keys-key-once-600 test "$(grep -cxF "$SSHKEY" $A 2>/dev/null):$(stat -c %a $A 2>/dev/null)" = 1:600
chk c5-ssh-config-host-once test "$(grep -cx 'Host github.com-o-r' $H/.ssh/config 2>/dev/null)" = 1
NOTOWN=$(find $H ! -user $U | head -4 | tr '\n' ' ')
ok c5-home-all-owned-by-amux "$([[ -z $NOTOWN ]]; echo $?)" "not owned by $U: $NOTOWN"
ok c4-server.env-and-authorized_keys-never-readable-by-another-user "$([[ ! -s $PRIV/c4 ]]; echo $?)" "user nobody could read: $(tr '\n' ' ' < $PRIV/c4)"

# ---- 2. box-entry.sh (C6): a normal proof arrives; a planted link or directory link gains nothing ----
if [[ -f $BOX ]]; then
  mkhome clean; boot box
  c_proof() { local f=/etc/amux-door/front-door-owner; [[ $RC == 0 && -f $f && ! -L $f && $(stat -c %a $f) == 600 && "$(cat $f)" == "$PROOF" ]]; }
  chk c6-box-normal-proof-arrives-mode-600-same-bytes c_proof
  batch box 1 L:.amux/front-door-owner
  batch box 1 P:.amux
else ok c6-box-entry.sh-present 1 "no cloud/modal/box-entry.sh in the tree"; fi

# ---- 3. C3: nothing beside the script, no /opt/amux/src, clone fails: stop, install nothing from the home ----
mkhome evil; mkdir -p $W/lone; cp $BOOT $W/lone/bootstrap.sh; mv /opt/amux/src $PRIV/src; : > $RAN
boot source $W/lone/bootstrap.sh
INST=$(grep -rlsF EVILMARK /opt /etc/caddy /etc/systemd /etc/amux /etc/amux-door /usr/local | tr '\n' ' ')
grep -qsF "$H/" /etc/systemd/system/amux-update.service && INST+="amux-update.service runs a file under $H "
[[ -s $RAN ]] && INST+="root ran: $(sort -u $RAN | tr '\n' ' ')"
rm -rf /opt/amux/src; mv $PRIV/src /opt/amux/src; : > $RAN
hit c3-no-root-owned-source-installs-from-home "${INST:+from the home checkout: $INST}" "nothing from $H/Dev/amux was installed or run (exit $RC)"
ok c3-stops-nonzero-when-no-root-owned-source "$([[ $RC != 0 && $RC != 124 && $RC != 137 ]]; echo $?)" "exit $RC"

# ---- 4. attacks on bootstrap.sh: every home name it uses, temp names included ----
WR=(.xsession .config/autostart/chrome-cdp.desktop .local/bin/amux-server-rs.new .local/bin/amux-rs.new .profile
    .amux/server.env .amux/server.env.tmp .claude/settings.json .claude/settings.json.tmp .claude.json .claude.json.tmp
    $UD/amux-server.service $UD/amux-builder.service $UD/amux-builder.timer $UD/amux-follow-main.service $UD/amux-follow-main.timer
    .ssh/authorized_keys .ssh/config)                                         # names root writes
RD=(.local/bin/amux-server-rs .local/bin/amux-rs .local/bin/amux-zz $UD/amux-follow-main.zz $TP/amux-server.service.template
    $TP/amux-builder.service.template $TP/amux-builder.timer.template .ssh/github_o-r.pub .amux/native-status.py)   # read, globbed, renamed onto
HL=(.xsession .config/stray .config/autostart/chrome-cdp.desktop .local/bin/amux-zz .local/bin/amux-server-rs.new .amux/server.env.tmp
    .claude/settings.json.tmp .claude.json.tmp $UD/amux-server.service $UD/amux-builder.service $UD/amux-follow-main.timer
    $UD/amux-follow-main.zz .ssh/authorized_keys .ssh/config)
FF=.xsession,.profile,.amux/server.env,.amux/server.env.tmp,.claude/settings.json,.claude.json,.local/bin/amux-rs.new
FF+=,$UD/amux-server.service,$TP/amux-builder.timer.template,.ssh/authorized_keys,.ssh/config
batch source 2 R:.xsession R:.amux/server.env R:.ssh/authorized_keys R:.claude.json     # RACE: swapped while the script runs, two runs
batch source 1 "${WR[@]/#/L:}" "${RD[@]/#/L:}"                                         # links to root-only files
batch source 1 L:.ssh/known_hosts
batch source 1 "${WR[@]/#/D:}"                                                         # dangling links: would create files
batch source 1 "${HL[@]/#/H:}"                                                         # hard links, where the kernel allows
batch source 1 P:.local P:.config P:.cache P:.amux P:.claude P:.ssh                    # directory links at parents
batch source 1 P:.local/bin P:.local/share P:.config/autostart P:.config/systemd
batch image 1 P:$UD P:Dev
batch source 1 "F:$FF"                                                                 # FIFOs last: a hang costs 60 s
hit c3-home-checkout-code-never-run-as-root "$([[ -s $RAN ]] && echo "root ran $(sort -u $RAN | tr '\n' ' ')from $H/Dev/amux")" "no file of the user's checkout ran as root in any attack run"

pkill -KILL -u $U 2>/dev/null
echo "RESULT attacks=$ATT succeeded=$SUC controls=$CTL failed=$BAD hangs=$HANGS argv=$NARGV"
[[ $SUC == 0 && $BAD == 0 ]]
