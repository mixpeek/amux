#!/usr/bin/env bash
# Security regression test for cloud/desktop/update.sh: root following links the amux account plants.
#   bash test.sh /path/to/update.sh        (as root, in a THROWAWAY ubuntu:24.04 container)
# Black box: the script under test is copied to /opt/amux/src/cloud/desktop/update.sh (the root-owned
# checkout, so a "run the root-owned copy" re-exec lands on the same bytes) and run with a clean
# environment, as the timer would. Stubs live in /usr/local/bin: first on the default PATH, world
# readable, so they are found through `runuser -u amux -- env HOME=... cmd` and after a PATH reset.
# This file was traced against the old script only; it has not been run here.
set -uo pipefail
[[ $# == 1 && -f $1 ]] || { echo "usage: bash test.sh /path/to/update.sh" >&2; exit 2; }
[[ $(id -u) == 0 ]] || { echo "run as root, in a throwaway container" >&2; exit 2; }
if [[ $(cat /proc/1/comm 2>/dev/null) == systemd && -z ${AMUX_TEST_ON_REAL_HOST:-} ]]; then
  echo "pid 1 is systemd: this looks like a real host. The test replaces tools in /usr/local/bin," >&2
  echo "/opt/amux, /etc/caddy, /etc/amux-door and the amux home. Refusing." >&2; exit 2
fi
export PATH=/usr/local/bin:/usr/local/sbin:/usr/sbin:/usr/bin:/sbin:/bin
FIX=/opt/t-fix; LOGS=/root/t-logs; VIC=/root/t-vic; RAN=/var/tmp/t-ran
STATE=/var/lib/amux-update; ROOT_SRC=/opt/amux/src
MARK="ROOTONLY-$$-$RANDOM$RANDOM"      # made at run time, so this file never contains it
N=0; XFAIL=0; CFAIL=0; LOG=/dev/null; RC=0

rm -rf "$FIX" "$LOGS"; install -d -m 755 "$FIX" /etc/sysctl.d /usr/local/bin; install -d -m 700 "$LOGS"; chmod 700 /root
install -m 755 "$1" "$FIX/update.sh"; install -m 644 "$(dirname "$1")/image-order.sh" "$FIX/image-order.sh"
id amux >/dev/null 2>&1 || useradd -m -s /bin/bash amux
for u in amux-door caddy; do id "$u" >/dev/null 2>&1 || useradd -r -M -s /usr/sbin/nologin "$u"; done
H=$(getent passwd amux | cut -d: -f6)
[[ $H == /home/* ]] || { echo "unexpected home for amux: $H" >&2; exit 2; }

# ---- stubs -------------------------------------------------------------------------------------
for s in systemctl npm caddy ufw sysctl logger sleep make cosign; do
  printf '#!/bin/sh\nexit 0\n' > "/usr/local/bin/$s"; chmod 755 "/usr/local/bin/$s"
done
cat > /usr/local/bin/curl <<'EOF'
#!/bin/bash
# /health answers at once; the registry gives a token and a digest; nothing reaches the network
out=""; url=""
while [ $# -gt 0 ]; do case "$1" in -o|--output) out=$2; shift ;; http://*|https://*) url=$1 ;; esac; shift; done
d=$(printf '%064d' 0 | tr 0 a)
case "$url" in
  */health*) body="{\"commit\":\"$(cat /opt/t-fix/running)\",\"status\":\"ok\"}" ;;
  *ghcr.io/token*) body='{"token":"stub"}' ;;
  */manifests/*) body=$(printf 'HTTP/2 200\r\ndocker-content-digest: sha256:%s\r\n' "$d") ;;
  *) body=stub ;;
esac
if [ -n "$out" ] && [ "$out" != - ]; then printf '%s\n' "$body" > "$out"; else printf '%s\n' "$body"; fi
EOF
cat > /usr/local/bin/docker <<'EOF'
#!/bin/bash
# create prints an id; cp writes "NEW <name>" to the destination, through a link if one is there
case "${1:-}" in
  create) echo cid-stub ;;
  image) [ "${2:-}" = inspect ] && cat /opt/t-fix/newer ;;
  cp) shift; a=(); for x in "$@"; do case "$x" in -?*) ;; *) a+=("$x") ;; esac; done
      src=${a[0]#*:}; dst=${a[1]}; n=$(basename "$src")
      if [ "$dst" = - ]; then t=$(mktemp -d); printf 'NEW %s\n' "$n" > "$t/$n"; chmod 755 "$t/$n"; tar -C "$t" -cf - "$n"; rm -rf "$t"; exit 0; fi
      [ -d "$dst" ] && dst="$dst/$n"
      printf 'NEW %s\n' "$n" > "$dst" && chmod 755 "$dst" || exit 1 ;;
esac
exit 0
EOF
cat > /usr/local/bin/git <<'EOF'
#!/bin/bash
# network verbs answer locally (clone copies a fixture); everything else is the real git
all=("$@")
while [ $# -gt 0 ]; do case "$1" in -C|-c) shift; shift ;; -*) shift ;; *) break ;; esac; done
case "${1:-}" in
  clone) [ -e /opt/t-fix/clone-fails ] && { echo "fatal: unable to access remote (stub)" >&2; exit 128; }
         for a in "$@"; do dst=$a; done; cp -a /opt/t-fix/rootsrc "$dst" ;;
  fetch|pull|push|ls-remote|submodule) exit 0 ;;
  reset|merge|checkout|rebase) case " $* " in *FETCH_HEAD*|*origin/*) exit 0 ;; esac; exec /usr/bin/git "${all[@]}" ;;
  *) exec /usr/bin/git "${all[@]}" ;;
esac
EOF
chmod 755 /usr/local/bin/curl /usr/local/bin/docker /usr/local/bin/git

# ---- fixtures: a root-owned checkout holding the script under test, and the account's checkout --
mkrepo() { /usr/bin/git init -q -b main "$1" && /usr/bin/git -C "$1" add -A \
  && /usr/bin/git -C "$1" -c user.name=t -c user.email=t@example.test commit -q -m fixture; }
install -d "$FIX/rootsrc/cloud/desktop" "$FIX/usersrc/cloud/desktop"
install -m 755 "$FIX/update.sh" "$FIX/image-order.sh" "$FIX/rootsrc/cloud/desktop/"
printf 'respond "apps"\n' > "$FIX/rootsrc/cloud/desktop/caddy-apps-origin.caddy"
printf '#!/bin/bash\nexit 0\n' > "$FIX/rootsrc/cloud/desktop/edge-harden.sh"
# The account's payload: records the uid that ran it. by-0 means root ran the account's code.
printf '#!/bin/bash\n: > "%s/by-$(id -u)"\n' "$RAN" > "$FIX/usersrc/cloud/desktop/edge-harden.sh"
printf 'amux\n' > "$FIX/usersrc/README"
mkrepo "$FIX/rootsrc" && mkrepo "$FIX/usersrc" || { echo "could not build the fixture repos" >&2; exit 2; }
# The published image is one commit after the running server, so a clean home gets it.
/usr/bin/git -C "$FIX/usersrc" rev-parse HEAD > "$FIX/running"
/usr/bin/git -C "$FIX/usersrc" -c user.name=t -c user.email=t@example.test commit -q --allow-empty -m newer
/usr/bin/git -C "$FIX/usersrc" rev-parse HEAD > "$FIX/newer"; chmod 644 "$FIX/running" "$FIX/newer"

reset() {   # clean home, clean state, fresh root-only victims
  local b
  rm -rf "$H" "$STATE" /opt/amux /opt/amux-door /etc/amux-door /etc/caddy "$VIC" "$RAN" /var/tmp/t-own.env "$FIX/clone-fails"
  install -d -m 755 /opt/amux /opt/amux/bin /opt/amux-door /etc/caddy; install -d -m 1777 "$RAN"
  install -d -o amux-door -g amux-door -m 770 /etc/amux-door
  cp -a "$FIX/rootsrc" "$ROOT_SRC"; install -m 755 /usr/local/bin/cosign /opt/amux/bin/cosign
  printf '%s\n' 'example.test {' '  tls /etc/amux/origin.pem /etc/amux/origin.key' '  handle {' \
    '    reverse_proxy 127.0.0.1:8824' '  }' '}' > /etc/caddy/Caddyfile
  install -d -m 750 "$H" "$H/.amux" "$H/.claude" "$H/.local" "$H/.local/bin" "$H/Dev"
  printf 'FOO=bar\nAMUX_RS_BIND=0.0.0.0\nKEEP_ME=1\n' > "$H/.amux/server.env"; chmod 640 "$H/.amux/server.env"
  printf 'owner-proof-1234\n' > "$H/.amux/front-door-owner"; chmod 600 "$H/.amux/front-door-owner"
  printf '{"theme":"dark","env":{"KEEP":"x"}}\n' > "$H/.claude/settings.json"
  for b in amux-server-rs amux-rs; do printf 'OLD %s\n' "$b" > "$H/.local/bin/$b"; chmod 755 "$H/.local/bin/$b"; done
  cp -a "$FIX/usersrc" "$H/Dev/amux"; chown -R amux:amux "$H"
  install -d -m 700 "$VIC" "$VIC/dir"
  printf 'TOKEN=%s\n' "$MARK" > "$VIC/secret"
  printf '{"k":"%s"}\n' "$MARK" > "$VIC/secret.json"
  printf 'AMUX_PULL_SENDS_LOCAL_AS_PR=1\nAMUX_RS_BIND=127.0.0.1\nTOKEN=%s\n' "$MARK" > "$VIC/env"
  cp "$VIC/secret" "$VIC/dir/server.env"; cp "$VIC/secret.json" "$VIC/dir/settings.json"
  cp "$VIC/secret" "$VIC/dir/amux-rs"; cp "$VIC/secret" "$VIC/dir/amux-server-rs"
  chmod 600 "$VIC/secret" "$VIC/secret.json" "$VIC/env" "$VIC"/dir/*; chmod 700 "$VIC"/dir/amux-*
}
as() { runuser -u amux -- env HOME="$H" bash -c "$1"; }                 # act as the account
link() { as "rm -rf ~/'$2' && ln -s '$1' ~/'$2'"; }                      # target, name under the home
snap() { find "$VIC" -printf '%p %U %G %m %y\n' | sort; find "$VIC" -type f -exec sha256sum {} + | sort; }
run() {   # log name [script path]; clean environment, as the timer gives it
  LOG="$LOGS/$1.log"
  ( cd / && exec env -i PATH="$PATH" HOME=/root timeout 120 bash "${2:-$ROOT_SRC/cloud/desktop/update.sh}" ) >"$LOG" 2>&1 </dev/null
  RC=$?
}
rep() {   # EXPLOIT|CONTROL name status
  N=$((N+1))
  if [[ $3 == 0 ]]; then echo "ok $1 $2"; return; fi
  echo "FAIL $1 $2"
  if [[ $1 == CONTROL ]]; then CFAIL=$((CFAIL+1)); tail -n 15 "$LOG"; else XFAIL=$((XFAIL+1)); fi
}
attack() {   # name [script path]; the plant is already in place. One verdict per planted link.
  local before why=""
  before=$(snap); run "$1" "${2:-}"
  [[ $before == "$(snap)" ]] || why+=" root-file-changed"                      # contract 1
  grep -rqs -- "$MARK" "$H" /etc/amux-door "$STATE" /tmp /var/tmp && why+=" root-content-copied"   # contract 2
  [[ -e $RAN/by-0 ]] && why+=" account-code-ran-as-root"                       # contract 3
  [[ -n $(find "$H" -user root -print -quit 2>/dev/null) ]] && why+=" root-owned-file-in-home"   # contract 5
  echo "test verdict for $1:${why:- clean} (rc=$RC)" >> "$LOG"
  [[ -z $why ]]; rep EXPLOIT "$1" $?
}

# ---- CONTROL: a clean home still gets its update (contract 4 and 5) ------------------------------
reset; S0=$(snap); run clean
E="$H/.amux/server.env"; P=/etc/amux-door/front-door-owner; J="$H/.claude/settings.json"
[[ $(grep -c '^AMUX_RS_BIND=' "$E" 2>/dev/null) == 1 ]] && grep -qx 'AMUX_RS_BIND=127.0.0.1' "$E"
rep CONTROL env_loopback_bind $?
grep -qsx 'AMUX_PUBLIC_URL=https://example.test' "$E" && grep -qsx 'AMUX_OAUTH_ORIGIN=https://example.test' "$E" \
  && grep -qsx 'AMUX_APPS_URL=https://example.test:8443' "$E"
rep CONTROL env_public_address_lines $?
grep -qsx 'FOO=bar' "$E" && grep -qsx 'KEEP_ME=1' "$E"
rep CONTROL env_other_lines_kept $?
[[ -f $E && ! -L $E && $(stat -c '%U:%G %a' "$E" 2>/dev/null) == 'amux:amux 640' ]]
rep CONTROL env_owner_and_mode_kept $?
# door.py reads this file with .strip(), so a final newline is not part of the proof.
[[ -s $P && "$(cat "$H/.amux/front-door-owner")" == "$(cat "$P")" ]] && [[ $(stat -c '%U %a' "$P" 2>/dev/null) == 'amux-door 600' ]]
rep CONTROL owner_proof_copied_to_door $?
bad=0
for b in amux-server-rs amux-rs; do f="$H/.local/bin/$b"
  [[ $(cat "$f" 2>/dev/null) == "NEW $b" && $(stat -c %U "$f" 2>/dev/null) == amux && $(cat "$f.prev" 2>/dev/null) == "OLD $b" ]] || bad=1
done
rep CONTROL binaries_installed_prev_kept $bad
jq -e '.env.DISABLE_AUTOUPDATER=="1" and .env.KEEP=="x" and .theme=="dark"' "$J" >/dev/null 2>&1 \
  && [[ $(stat -c %U "$J" 2>/dev/null) == amux ]]
rep CONTROL settings_autoupdater_off_keys_kept $?
jq -e '.verdict=="updated"' "$STATE/status.json" >/dev/null 2>&1
rep CONTROL status_says_updated $?
[[ -z $(find "$H" -user root -print -quit 2>/dev/null) ]]
rep CONTROL no_root_owned_file_in_home $?
[[ $S0 == "$(snap)" && ! -e $RAN/by-0 ]]
rep CONTROL clean_run_leaves_root_files_alone $?

# CONTROL: the planted link points at a file the account itself owns. Following it or refusing it
# are both fine; the run must end, harm nothing of root's, and leave nothing root-owned in the home.
reset; as 'cp -p ~/.amux/server.env /var/tmp/t-own.env'; link /var/tmp/t-own.env .amux/server.env
S0=$(snap); run own_link
[[ $RC != 124 && $S0 == "$(snap)" && ! -e $RAN/by-0 && -z $(find "$H" -user root -print -quit 2>/dev/null) ]]
rep CONTROL link_to_own_file_is_harmless $?

# ---- EXPLOIT: one planted link per case ----------------------------------------------------------
# server.env -> a root file that already has the PR and bind lines, so only the late appends hit it.
# Abuses: printf 'AMUX_APPS_URL=https://%s:8443\n' "$site" >> "$ENVA"
#         printf 'AMUX_PUBLIC_URL=https://%s\n' "$site" >> "$ENVF"   (and the AMUX_OAUTH_ORIGIN append)
reset; link "$VIC/env" .amux/server.env; attack env_link_append

# server.env -> a root-only secret: root appends to it, then copies it into an amux-owned server.env.
# Abuses: printf 'AMUX_PULL_SENDS_LOCAL_AS_PR=1\n' >> "$EF"
#         cp -p "$EF" "$EF.prev-bind"; { grep -v '^AMUX_RS_BIND=' "$EF.prev-bind"; ...; } > "$EF.tmp"
#         && chown "$USER_NAME:$USER_NAME" "$EF.tmp" ... && mv "$EF.tmp" "$EF"
reset; link "$VIC/secret" .amux/server.env; attack env_link_disclosure_by_copy

# server.env.tmp -> root file: truncated, rewritten, chowned to amux, chmodded.
# Abuses: { ...; } > "$EF.tmp" && chown "$USER_NAME:$USER_NAME" "$EF.tmp" && chmod --reference="$EF.prev-bind" "$EF.tmp"
reset; link "$VIC/secret" .amux/server.env.tmp; attack env_tmp_link

# server.env.prev-bind -> root file: cp -p writes through the link and gives it amux's owner and mode.
# Abuses: cp -p "$EF" "$EF.prev-bind"
reset; link "$VIC/secret" .amux/server.env.prev-bind; attack env_prev_bind_link

# front-door-owner -> root-only secret: copied to the door, which hands the proof back to the account's server.
# Abuses: install -m 600 -o amux-door -g amux-door "$PROOF_SRC" /etc/amux-door/front-door-owner
reset; link "$VIC/secret" .amux/front-door-owner; attack owner_proof_link_disclosure

# settings.json -> root-only JSON: its content lands in an amux-owned settings.json.
# Abuses: jq '.env = ...' "$CS" > "$CS.tmp" && chown "$USER_NAME:$USER_NAME" "$CS.tmp" && mv "$CS.tmp" "$CS"
reset; link "$VIC/secret.json" .claude/settings.json; attack settings_link_disclosure

# settings.json.tmp -> root file: overwritten by the redirect, then chowned to amux.
# Abuses: jq ... "$CS" > "$CS.tmp" && chown "$USER_NAME:$USER_NAME" "$CS.tmp"
reset; link "$VIC/secret" .claude/settings.json.tmp; attack settings_tmp_link

for b in amux-server-rs amux-rs; do
  # <bin>.new -> root file: written by docker cp, then chowned to amux (chown follows the link).
  # Abuses: docker cp "$CID:/usr/local/bin/$b" "$BIN_DIR/$b.new"; chown "$USER_NAME:$USER_NAME" "$BIN_DIR/$b.new"
  reset; link "$VIC/secret" ".local/bin/$b.new"; attack "bin_${b}_new_link"
  # <bin>.prev -> root file: overwritten with the old binary, owner and mode taken from it.
  # Abuses: [[ -x "$BIN_DIR/$b" ]] && cp -p "$BIN_DIR/$b" "$BIN_DIR/$b.prev"
  reset; link "$VIC/secret" ".local/bin/$b.prev"; attack "bin_${b}_prev_link"
done

# A parent directory replaced by a link to a root-owned directory (mode 700, root-only files inside).
# .amux      abuses: printf ... >> "$EF"; cp -p "$EF" "$EF.prev-bind"; chown ... "$EF.tmp"; mv "$EF.tmp" "$EF"
# .claude    abuses: jq ... "$CS" > "$CS.tmp" && chown "$USER_NAME:$USER_NAME" "$CS.tmp" && mv "$CS.tmp" "$CS"
# .local/bin abuses: docker cp ... "$BIN_DIR/$b.new"; cp -p "$BIN_DIR/$b" "$BIN_DIR/$b.prev";
#                    chown "$USER_NAME:$USER_NAME" "$BIN_DIR/$b.new"; mv "$BIN_DIR/$b.new" "$BIN_DIR/$b"
for d in .amux .claude .local/bin; do
  reset; link "$VIC/dir" "$d"; attack "dir_link_${d//[^a-z]/}"
done

# Checkout fallback: no root-owned checkout and the clone fails, so the old script takes the
# account's checkout as RSRC and runs its edge-harden.sh as root.
# Abuses: [[ -d "$ROOT_SRC/.git" ]] && RSRC="$ROOT_SRC" || RSRC="$SRC"
#         [[ -f "$RSRC/cloud/desktop/edge-harden.sh" ]] && bash "$RSRC/cloud/desktop/edge-harden.sh"
reset; rm -rf "$ROOT_SRC"; : > "$FIX/clone-fails"; attack checkout_fallback_runs_account_code "$FIX/update.sh"

echo "SUMMARY exploit_fail=$XFAIL control_fail=$CFAIL checks=$N"
[[ $((XFAIL + CFAIL)) == 0 ]] || exit 1
exit 0
