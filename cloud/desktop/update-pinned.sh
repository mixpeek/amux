# shellcheck shell=bash
# shellcheck disable=SC2154  # HOME_DIR, BIN_DIR, SRC, STATE and the helpers are update.sh's
# `update.sh --to sha256:<digest>`: move a pinned server (bootstrap.sh AMUX_UPDATES=pinned) to one signed
# image. Sourced by update.sh, which holds the lock and defines say, as_user, ucl, commit_of,
# wait_healthy, write_status, install_worker_hooks and install_owner_proof. Root runs it from
# /opt/amux/src, which only root can write.
#
#   1. The digest is one cloud-image-main.yml built and signed on main (image-verify.sh). No exception.
#   2. /etc/amux/pre-update, when root put one there (a backup), succeeds first.
#   3. The server's binaries come out of that image; /health must answer.
#   4. Everything else amux installs comes from the commit the image was built from. The server names
#      it, and it counts only when the image's own signature says the same commit.
#   5. The door, the Caddy files and the hardening are installed from it, and the edge is asked: a
#      request with no statement is refused, the health check passes.
#   6. Any failure from 3 on puts back the previous binaries and files, and is checked again.
#
# The database is not rolled back: a migration the new server ran stays. Restore the pre-update backup
# if the previous server cannot read it.
#
# The outcome goes to status.json, as for every update, and one line per attempt is added to
# /var/lib/amux-update/history.jsonl: who, when, from, to, commit, verdict.
ROOT_SRC=/opt/amux/src
ROOT_REMOTE="${AMUX_ROOT_SRC_REMOTE:-https://github.com/mixpeek/amux.git}"
PIN_BINARIES="amux-server-rs amux-rs"
PIN_CID=""

pin_record() {   # verdict detail
  write_status "$1" "$2"
  python3 - "$STATE/history.jsonl" "$1" "$2" "$PIN_FROM" "$PIN_TO" "$PIN_COMMIT" "${SUDO_USER:-$(id -un)}" <<'PY'
import json, os, sys, time
path, verdict, detail, frm, to, commit, by = sys.argv[1:]
with open(path, "a") as f:
    f.write(json.dumps({"at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()), "by": by, "from": frm, "to": to,
                        "commit": commit, "verdict": verdict, "detail": detail[:300]}) + "\n")
os.chmod(path, 0o644)
PY
}

pin_edge() { cat /etc/amux/edge 2>/dev/null; }

pin_put_binaries() {   # a directory only root writes -> the user's bin, by rename
  local b
  for b in $PIN_BINARIES; do
    [[ -s "$1/$b" ]] || return 1
    as_user rm -f "$BIN_DIR/$b.new" && as_user install -m 755 "$1/$b" "$BIN_DIR/$b.new" \
      && as_user mv -fT "$BIN_DIR/$b.new" "$BIN_DIR/$b" || return 1
  done
}

pin_apply_root_files() {   # what root installs, from ROOT_SRC as it stands now
  local d="$ROOT_SRC/cloud/desktop" f
  for f in door.py update.sh update-pinned.sh image-verify.sh edge-harden.sh caddy-errors.caddy \
           caddy-public-links.caddy caddy-apps-origin.caddy egress.sh; do
    [[ -s "$d/$f" ]] || { say "verdict=pinned_commit_too_old: $f is not in it, so this server could not be kept as it is"; return 1; }
  done
  install -m 755 "$d/door.py" /opt/amux-door/door.py.new || return 1
  if [[ "$(pin_edge)" == aws-alb ]]; then
    # A door without the load balancer mode would show a password form instead: it stops here.
    if ! runuser -u amux-door -- env DOOR_ALB=/etc/amux-door/alb.json python3 /opt/amux-door/door.py.new alb-check >/dev/null 2>&1; then
      rm -f /opt/amux-door/door.py.new; say "verdict=pinned_door_refused: the door in this commit does not pass alb-check"; return 1
    fi
  fi
  # Caddy: staged beside the live files, checked as the caddy user, and put back whole if refused.
  local keep="$STATE/caddy.prev" c=/etc/caddy
  rm -rf "$keep"; install -d -m 700 "$keep"
  for f in Caddyfile amux-errors.caddy amux-public-links.caddy amux-apps-origin.caddy; do
    [[ -f "$c/$f" ]] && cp -p "$c/$f" "$keep/$f"
  done
  install -m 644 "$d/caddy-errors.caddy" "$c/amux-errors.caddy"
  install -m 644 "$d/caddy-public-links.caddy" "$c/amux-public-links.caddy"
  install -m 644 "$d/caddy-apps-origin.caddy" "$c/amux-apps-origin.caddy"
  if [[ "$(pin_edge)" == aws-alb ]]; then
    local dom nets; dom=$(sed -n 's/^DOMAIN=//p' /etc/amux/alb-edge); nets=$(sed -n 's/^ALB=//p' /etc/amux/alb-edge)
    if [[ ! "$dom" =~ ^[a-z0-9.-]+$ || ! "$nets" =~ ^[0-9./\ ]+$ || ! -s "$d/caddy-aws-alb.caddy" ]]; then
      cp -p "$keep"/* "$c"/; rm -f /opt/amux-door/door.py.new; say "verdict=pinned_edge_unknown: /etc/amux/alb-edge or the Caddy template is missing"; return 1
    fi
    sed -e "s|@DOMAIN@|$dom|g" -e "s|@ALB@|$nets|g" "$d/caddy-aws-alb.caddy" > "$c/Caddyfile.new" \
      && chown root:caddy "$c/Caddyfile.new" && chmod 640 "$c/Caddyfile.new" && mv "$c/Caddyfile.new" "$c/Caddyfile"
  fi
  if ! runuser -u caddy -- caddy validate --config "$c/Caddyfile" --adapter caddyfile >/dev/null 2>&1; then
    cp -p "$keep"/* "$c"/; rm -f /opt/amux-door/door.py.new; say "verdict=pinned_caddy_refused previous Caddy files kept"; return 1
  fi
  mv /opt/amux-door/door.py.new /opt/amux-door/door.py
  systemctl restart amux-door && { systemctl reload caddy || systemctl restart caddy; } || return 1
  # On a server behind a load balancer this says whether the ways in and out are still shut.
  if ! bash "$d/edge-harden.sh" >/dev/null 2>&1 && [[ "$(pin_edge)" == aws-alb ]]; then say "verdict=pinned_edge_not_locked"; return 1; fi
  local deps="$ROOT_SRC/scripts/tools/linux-runtime-deps.sh" sum
  if [[ -f "$deps" ]]; then
    sum=$(sha256sum "$deps" | cut -c1-16)
    [[ "$(cat "$STATE/runtime-deps" 2>/dev/null)" == "$sum" ]] || { bash "$deps" >/dev/null 2>&1 && echo "$sum" > "$STATE/runtime-deps"; } \
      || say "WARN verdict=runtime_deps_failed: the Craft apps' command-line builds may not start"
  fi
  return 0
}

pin_edge_answers() {   # for up to 40 s: the door as Caddy asks it, and Caddy as this machine sees it
  [[ "$(pin_edge)" == aws-alb ]] || return 0
  local dom peer anon apps ok out; dom=$(sed -n 's/^DOMAIN=//p' /etc/amux/alb-edge); peer=$(sed -n 's/^ALB=\([0-9.]*\).*/\1/p' /etc/amux/alb-edge)
  for _ in $(seq 1 20); do
    ok=$(curl -s -o /dev/null -w '%{http_code}' --max-time 5 http://127.0.0.1:8890/_door/health)
    anon=$(curl -s -o /dev/null -w '%{http_code}' --max-time 5 -H "X-Amux-Peer: $peer" http://127.0.0.1:8890/_door/check)
    out=$(curl -sk -o /dev/null -w '%{http_code}' --max-time 5 --resolve "$dom:443:127.0.0.1" "https://$dom/api/sessions")
    apps=$(curl -sk -o /dev/null -w '%{http_code}' --max-time 5 --resolve "$dom:8443:127.0.0.1" "https://$dom:8443/app/00000000000000000000000000000000/")
    [[ "$ok$anon$out$apps" == 200401403403 ]] && return 0
    sleep 2
  done
  say "verdict=pinned_edge_wrong health=$ok unsigned=$anon dashboard_from_here=$out apps_from_here=$apps (200 401 403 403 expected)"
  return 1
}

pin_source_at() {   # root's checkout at one commit, and nothing else in it
  git -C "$ROOT_SRC" fetch -q --depth 1 "$ROOT_REMOTE" "$1" && git -C "$ROOT_SRC" reset -q --hard "$1" \
    && git -C "$ROOT_SRC" clean -qfdx && chown -R root:root "$ROOT_SRC" && chmod -R go-w "$ROOT_SRC" \
    && [[ "$(git -C "$ROOT_SRC" rev-parse HEAD)" == "$1" ]]
}

pin_image_commit() {   # the commit this image was built from: the server names one, the signature confirms it
  local c
  for c in $(health | python3 -c 'import json,sys
d = json.load(sys.stdin)
print(d.get("build_commit") or "", d.get("commit_full") or "")' 2>/dev/null); do
    if [[ "$c" =~ ^[0-9a-f]{40}$ ]] && amux_image_signed "$PIN_TO" "$c"; then echo "$c"; return 0; fi
  done
  return 1
}

pin_roll_back() {   # why
  local how="previous version restored"
  if [[ -s "$STATE/installed/amux-server-rs" ]]; then
    pin_put_binaries "$STATE/installed" || how="PREVIOUS BINARIES COULD NOT BE PUT BACK"
    if [[ -n "$PIN_OLD_SRC" && "$(git -C "$ROOT_SRC" rev-parse HEAD 2>/dev/null)" != "$PIN_OLD_SRC" ]]; then
      git -C "$ROOT_SRC" reset -q --hard "$PIN_OLD_SRC" && pin_apply_root_files || how="$how, BUT NOT ITS DOOR AND CADDY FILES"
    fi
    ucl restart amux-server.service
    wait_healthy && pin_edge_answers || how="$how, AND IT DOES NOT ANSWER"
  else
    how="there is no previous version to restore"
  fi
  pin_record failed_rolled_back "$1; $how"
  return 1
}

pin_agent_clis() {   # the versions the signed image carries, never "latest"
  command -v npm >/dev/null || return 0
  local p v have
  for p in @anthropic-ai/claude-code @openai/codex @google/gemini-cli; do
    docker cp "$PIN_CID:/usr/lib/node_modules/$p/package.json" "$STATE/stage/cli.json" >/dev/null 2>&1 || { say "WARN verdict=agent_cli_not_in_image package=$p"; continue; }
    v=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["version"])' "$STATE/stage/cli.json" 2>/dev/null)
    have=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["version"])' "$(npm root -g)/$p/package.json" 2>/dev/null)
    [[ "$v" =~ ^[0-9][0-9A-Za-z.+-]*$ && "$v" != "$have" ]] || continue
    if timeout 600 npm install -g --no-fund --no-audit "$p@$v" >/dev/null 2>&1; then say "verdict=agent_cli_pinned $p@$v was=${have:-none}"
    else say "WARN verdict=agent_cli_update_failed $p@$v still=${have:-none}"; fi
  done
}

pinned_update() {
  PIN_TO="$1"; PIN_FROM=$(cat "$STATE/digest" 2>/dev/null || true); PIN_COMMIT=""
  PIN_OLD_SRC=$(git -C "$ROOT_SRC" rev-parse HEAD 2>/dev/null || true)
  local here b f commit; here="$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")"
  if [[ ! "$PIN_TO" =~ ^sha256:[0-9a-f]{64}$ ]]; then
    say "verdict=pinned_bad_digest: name the image by digest, sha256: and 64 hex characters, never a tag"; return 2
  fi
  # shellcheck source=/dev/null
  . "$here/image-verify.sh"
  if ! amux_image_signed "$PIN_TO"; then
    pin_record failed_unverified "${PIN_TO:7:12} is not an image amux's CI built and signed on main, or that could not be checked; nothing changed"; return 1
  fi
  say "verdict=image_signature_verified digest=${PIN_TO:7:12}"
  if [[ -e /etc/amux/pre-update ]]; then
    if [[ "$(stat -c %u /etc/amux/pre-update)" != 0 || ! -x /etc/amux/pre-update ]] || ! /etc/amux/pre-update "$PIN_FROM" "$PIN_TO"; then
      pin_record failed_pre_update "the pre-update step (/etc/amux/pre-update) did not succeed; nothing changed"; return 1
    fi
  fi

  trap '[[ -n "$PIN_CID" ]] && docker rm -f "$PIN_CID" >/dev/null 2>&1' EXIT
  rm -rf "$STATE/stage"; install -d -o root -g root -m 755 "$STATE/stage"
  if ! docker pull -q "ghcr.io/mixpeek/amux@$PIN_TO" >/dev/null || ! PIN_CID=$(docker create "ghcr.io/mixpeek/amux@$PIN_TO"); then
    pin_record failed_pull "docker could not pull ${PIN_TO:7:12}; nothing changed"; return 1
  fi
  for b in $PIN_BINARIES; do
    if ! docker cp "$PIN_CID:/usr/local/bin/$b" "$STATE/stage/$b" >/dev/null || ! chmod 755 "$STATE/stage/$b"; then
      pin_record failed_copy "image ${PIN_TO:7:12} is missing $b; nothing changed"; return 1
    fi
  done

  pin_put_binaries "$STATE/stage" || { pin_roll_back "the new binaries could not be installed"; return 1; }
  ucl restart amux-server.service
  wait_healthy || { pin_roll_back "${PIN_TO:7:12} did not answer /health in 120 s"; return 1; }
  commit=$(pin_image_commit) || { pin_roll_back "the commit ${PIN_TO:7:12} was built from could not be confirmed against its signature"; return 1; }
  PIN_COMMIT="$commit"
  pin_source_at "$commit" || { pin_roll_back "the source of ${commit:0:12} could not be fetched"; return 1; }
  install_owner_proof
  pin_apply_root_files || { pin_roll_back "the files of ${commit:0:12} were refused"; return 1; }
  pin_edge_answers || { pin_roll_back "the sign-in of ${commit:0:12} did not answer as it should"; return 1; }

  # From here nothing decides whether the server is safe to use, so a failure is reported, not undone.
  # The user's checkout copies root's, which the signature vouched for: the user needs no way out for it.
  for f in "$ROOT_SRC" "$ROOT_SRC/.git"; do
    git config --system --get-all safe.directory 2>/dev/null | grep -qx -- "$f" || git config --system --add safe.directory "$f"
  done
  if as_user git -C "$SRC" fetch -q --update-shallow "$ROOT_SRC" HEAD && as_user git -C "$SRC" checkout -q --detach --force "$commit"; then
    as_user make -C "$SRC" install-cli BIN_DIR="$BIN_DIR" >/dev/null 2>&1 || say "WARN install-cli failed"
    install_worker_hooks
  else
    say "WARN verdict=pinned_user_checkout_stale: $SRC could not move to ${commit:0:12}; the amux command and the worker hooks keep their previous version"
  fi
  pin_agent_clis
  # Readable by the user, who installs from it if the next update goes back; writable by root alone.
  rm -rf "$STATE/installed.new" && install -d -o root -g root -m 755 "$STATE/installed.new" \
    && cp -p "$STATE"/stage/amux-* "$STATE/installed.new/" && rm -rf "$STATE/installed" && mv "$STATE/installed.new" "$STATE/installed"
  rm -rf "$STATE/stage"
  echo "$PIN_TO" > "$STATE/digest"
  pin_record updated "installed ${PIN_TO:7:12}, built from ${commit:0:12}, signature verified"
  docker rm -f "$PIN_CID" >/dev/null 2>&1; PIN_CID=""; docker image prune -af >/dev/null 2>&1 || true
  return 0
}
