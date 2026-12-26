#!/usr/bin/env bash
# Keep a standalone amux host (amux Cloud, cloud/start) on the newest tested amux, with no one
# touching it. Run as root by amux-update.timer (bootstrap.sh installs it): every two minutes, and 5
# minutes after boot.
#
#   1. Fast-forward the amux checkout (the bash CLI, this script, the unit templates).
#   2. Compare ghcr.io/mixpeek/amux:latest with the digest installed last time. :latest is built only
#      from a commit whose `rust` run passed (deploy-cloud.yml), so customers wait for the tests
#      (owner, 2026-12-26; before that they followed :main, every push, untested). It is installed
#      only when it comes after the build already running (image-order.sh): never a step back.
#      Urgent fix while main is red: `gh workflow run deploy-cloud.yml` publishes :latest by hand.
#      AMUX_IMAGE_TAG=main puts one server back on every push. Step 1 still follows main.
#   3. New digest: copy its binaries in by rename, restart the server, and require /health to answer
#      within 120 s. Otherwise put the previous binaries back and restart again.
#   4. Make sure the server and Caddy are running even when nothing changed (crash recovery).
#
# A server set up with AMUX_UPDATES=pinned does none of this: see "Pinned" below.
#
# The outcome is written to /var/lib/amux-update/status.json, which amux-door serves at
# /_door/status, so cloud.amux.io's monitor sees a failed or stuck update without logging in.
# Every run logs one line with verdict=... to the journal (journalctl -t amux-update).
set -uo pipefail
USER_NAME="${AMUX_USER:-amux}"
HOME_DIR="$(getent passwd "$USER_NAME" | cut -d: -f6)"
BIN_DIR="$HOME_DIR/.local/bin"
SRC="$HOME_DIR/Dev/amux"
IMAGE_REPO="${AMUX_IMAGE_REPO:-mixpeek/amux}"
STATE=/var/lib/amux-update
STATUS="$STATE/status.json"
install -d -m 755 "$STATE"
exec 9>"$STATE/lock"
flock -n 9 || { echo "another update is running"; [[ "${1:-}" == --to ]] && exit 1; exit 0; }   # a person who named an image is told it did not happen

UID_N=$(id -u "$USER_NAME")
as_user() { runuser -u "$USER_NAME" -- env HOME="$HOME_DIR" "$@"; }
ucl() { as_user XDG_RUNTIME_DIR="/run/user/$UID_N" DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$UID_N/bus" systemctl --user "$@"; }
# ROOT NEVER OPENS A PATH UNDER THE USER'S HOME (security review 2026-12-18). Every worker runs as
# that user and can put a link at any name there, so a root write, chmod or chown follows it out of
# the home, and a root read copies what it points at. These helpers do the work as the user; root
# touches only what it owns. test_update_home_writes.sh plants the links and checks.
user_has() { as_user grep -q "$@" 2>/dev/null; }
user_append() { printf '%s\n' "$2" | as_user tee -a "$1" >/dev/null; }
say() { logger -t amux-update -- "$*"; echo "$*"; }
health() { curl -sk --max-time 5 https://127.0.0.1:8824/health; }

# Codex runs every worker command inside its own bubblewrap sandbox, which needs an unprivileged
# user namespace. Ubuntu 24.04 blocks those through AppArmor, so on a Cloud server every Codex
# command failed, even `pwd` ("bwrap: loopback: Failed RTM_NEWADDR", codex e2e round 3, C6-3).
# The server is single tenant, so allow them and let Codex's sandbox work.
USERNS=/proc/sys/kernel/apparmor_restrict_unprivileged_userns
if [[ -f "$USERNS" && "$(cat "$USERNS")" != 0 ]]; then
  echo 'kernel.apparmor_restrict_unprivileged_userns = 0' > /etc/sysctl.d/60-amux-codex-sandbox.conf
  if sysctl -q -p /etc/sysctl.d/60-amux-codex-sandbox.conf; then
    say "verdict=userns_allowed for the Codex sandbox"
  else
    say "verdict=userns_allow_failed Codex workers cannot run commands until user namespaces are allowed"
  fi
fi
commit_of() { health | python3 -c 'import json,sys
try: print(json.load(sys.stdin).get("commit",""))
except Exception: print("")'; }
wait_healthy() {
  for _ in $(seq 1 60); do [[ -n "$(commit_of)" ]] && return 0; sleep 2; done
  return 1
}
write_status() {  # verdict, detail
  python3 - "$STATUS" "$1" "$2" "$(cat "$STATE/digest" 2>/dev/null)" "$(commit_of)" "$(as_user git -C "$SRC" rev-parse --short HEAD 2>/dev/null)" <<'PY'
import json, os, sys, time
path, verdict, detail, digest, commit, checkout = sys.argv[1:]
old = {}
try: old = json.load(open(path))
except Exception: pass
now = int(time.time())
s = {"verdict": verdict, "detail": detail[:300], "checked_at": now, "digest": digest[:19],
     "commit": commit, "checkout": checkout,
     "updated_at": now if verdict == "updated" else old.get("updated_at", 0),
     "last_failure_at": now if verdict.startswith("failed") else old.get("last_failure_at", 0)}
tmp = path + ".tmp"; json.dump(s, open(tmp, "w")); os.chmod(tmp, 0o644); os.replace(tmp, path)
PY
  say "verdict=$1 commit=$(commit_of) $2"
}

install_worker_hooks() {   # from the user's checkout, as the user
# Claude status hooks, as install.sh registers them on a local install. Without them no Claude
# worker reports its state and its lane reads "unknown" (codex e2e round 3: the first worker never
# got its start prompt). Idempotent: the installer replaces only amux's own entries. Codex hooks are
# left out on purpose: Codex holds new hooks behind a "Hooks need review" screen until a person
# trusts them, which would stop every new Codex worker; its lanes are read from the screen instead.
HOOKS="$SRC/scripts/hooks/install-native-status-hooks.py"
# The worker boundaries (boundaries.toml), as install.sh installs them on a local install: the
# guard and its registry beside it, wired as a PreToolUse hook. Cloud servers never ran install.sh,
# so until 2026-11-06 no boundary was enforced on them (`amux boundaries`: installed=False
# wired=False on the sandbox), and workers used Claude's own scheduler instead of `amux wake`.
GUARD_ARGS=()
if [[ -f "$SRC/scripts/hooks/boundary-guard.py" && -f "$SRC/boundaries.toml" ]]; then
  as_user mkdir -p "$HOME_DIR/.amux/hooks"
  as_user install -m 755 "$SRC/scripts/hooks/boundary-guard.py" "$HOME_DIR/.amux/hooks/boundary-guard.py.new" \
    && as_user mv "$HOME_DIR/.amux/hooks/boundary-guard.py.new" "$HOME_DIR/.amux/hooks/boundary-guard.py"
  as_user install -m 644 "$SRC/boundaries.toml" "$HOME_DIR/.amux/hooks/boundaries.toml.new" \
    && as_user mv "$HOME_DIR/.amux/hooks/boundaries.toml.new" "$HOME_DIR/.amux/hooks/boundaries.toml"
  GUARD_ARGS=(--boundary-guard "$HOME_DIR/.amux/hooks/boundary-guard.py")
  # The read-only gate the tenant-workload-gate refusal tells a worker to run, by this path.
  # install.sh copied it and this script did not, so mixpeek-dev booted with the guard
  # refusing toward a gate that was not there (2026-11-24 01:07Z).
  GATE="$HOME_DIR/.amux/hooks/tenant-gate.sh"
  if [[ -f "$SRC/scripts/tenant-gate.sh" ]] \
      && as_user install -m 755 "$SRC/scripts/tenant-gate.sh" "$GATE.new" && as_user mv "$GATE.new" "$GATE"; then
    say "verdict=tenant_gate_installed path=$GATE"
  else
    say "verdict=tenant_gate_missing path=$GATE source=$SRC/scripts/tenant-gate.sh: the guard names a gate that is not there"
  fi
fi
# The other hooks scripts/install-hooks.sh installs, refreshed where a copy is already installed
# (this never wires a new hook). mixpeek-dev's git-shared-guard.py was the Nov 1 copy on 11-29
# while its checkout was at main, so the merge-queue push refusal (1a5f07905) never reached its
# lanes, and mixpeek's own graft-push refusal binds only the worktrees that carry it.
for pair in "scripts/git-hooks/git-shared-guard.py:git-shared-guard.py" \
            "scripts/hooks/large-read-guard.py:large-read-guard.py" \
            "scripts/git-hooks/post-push-verify.py:post-push-verify.py"; do
  src="$SRC/${pair%%:*}"; dest="$HOME_DIR/.amux/hooks/${pair##*:}"
  [[ -f "$dest" && -f "$src" ]] || continue
  if cmp -s "$src" "$dest"; then
    continue
  elif as_user install -m 755 "$src" "$dest.new" && as_user mv "$dest.new" "$dest"; then
    say "verdict=installed_hook_refreshed path=$dest source=${pair%%:*}"
  else
    say "verdict=installed_hook_refresh_failed path=$dest source=${pair%%:*}: it stays on its old copy"
  fi
done
if [[ -f "$HOOKS" ]]; then
  if as_user python3 "$HOOKS" --provider claude --settings "$HOME_DIR/.claude/settings.json" \
      --script "$HOME_DIR/.amux/native-status.py" "${GUARD_ARGS[@]}" >/dev/null; then
    say "verdict=status_hooks_installed provider=claude boundary_guard=${GUARD_ARGS[1]:+wired}"
  else
    say "verdict=status_hooks_install_failed provider=claude workers will not report state"
  fi
fi
}
install_owner_proof() {    # the secret amux minted, to the door
PROOF_SRC="$HOME_DIR/.amux/front-door-owner"
proof=$(as_user head -c 4096 "$PROOF_SRC" 2>/dev/null)
if [[ -n "$proof" && "$proof" != "$(cat /etc/amux-door/front-door-owner 2>/dev/null)" ]]; then
  printf '%s' "$proof" | install -m 600 -o amux-door -g amux-door /dev/stdin /etc/amux-door/front-door-owner \
    && say "verdict=front_door_owner_proof_installed"
fi
unset proof
}

# ── Pinned (bootstrap.sh AMUX_UPDATES=pinned) ──
# This server runs one signed image and changes only when a person names another:
#   sudo bash /opt/amux/src/cloud/desktop/update.sh --to sha256:<digest>
# Nothing below this block runs on a pinned server: no fetch of main, no pull of the checkout, no
# "newest" of anything. The mode is root's file, so no worker can lift it, and an unreadable or
# unexpected value counts as pinned.
PINNED_FILE=/etc/amux/updates
if [[ -e "$PINNED_FILE" || "${1:-}" == --to ]]; then
  if [[ "${1:-}" != --to ]]; then
    say "verdict=pinned_no_auto_update: this server changes only with update.sh --to sha256:<digest>"
    exit 0
  fi
  if [[ ! -e "$PINNED_FILE" ]]; then
    say "verdict=pinned_only: --to is for a server set up with AMUX_UPDATES=pinned"; exit 2
  fi
  PIN_SH="$(dirname "$(readlink -f "$0")")/update-pinned.sh"
  # shellcheck source=/dev/null
  . "$PIN_SH"
  pinned_update "${2:-}"; exit $?
fi

# 0. ROOT RUNS ONLY ROOT-OWNED CODE (security review 2026-12-14 #4). Everything this script runs
# or installs as root (itself, the door, the Caddy files and their migration, edge hardening) comes
# from ROOT_SRC, a clone only root can write, fetched from GitHub. The amux user's checkout ($SRC)
# is still updated for the bash CLI and the user-side hooks, which run as that user anyway; a worker
# that edits it gains nothing. Before this, any worker could edit $SRC and be root within minutes.
ROOT_SRC=/opt/amux/src
ROOT_REMOTE="${AMUX_ROOT_SRC_REMOTE:-https://github.com/mixpeek/amux.git}"
install -d -o root -g root -m 755 /opt/amux
if [[ ! -d "$ROOT_SRC/.git" ]]; then
  rm -rf "$ROOT_SRC.new"
  if git clone -q --depth 1 --branch main "$ROOT_REMOTE" "$ROOT_SRC.new" && mv "$ROOT_SRC.new" "$ROOT_SRC"; then
    say "verdict=root_src_cloned from $ROOT_REMOTE"
  else
    say "WARN verdict=root_src_unavailable: could not clone $ROOT_REMOTE; nothing from the checkout runs as root until it can"
  fi
elif git -C "$ROOT_SRC" fetch -q --depth 1 origin main && git -C "$ROOT_SRC" reset -q --hard FETCH_HEAD; then
  :
else
  say "WARN verdict=root_src_fetch_failed: keeping $ROOT_SRC at $(git -C "$ROOT_SRC" rev-parse --short HEAD 2>/dev/null)"
fi
chown -R root:root "$ROOT_SRC" 2>/dev/null; chmod -R go-w "$ROOT_SRC" 2>/dev/null
# Never $SRC in its place: that would run the user's files as root.
RSRC="$ROOT_SRC"
# The system libraries the Craft apps' Linux command-line builds load (docs/design/external-tools.md).
# Installed again whenever the list changes, so a server set up before it gets them too.
DEPS="$RSRC/scripts/tools/linux-runtime-deps.sh"
if [[ -f "$DEPS" ]]; then
  DEPS_SUM=$(sha256sum "$DEPS" | cut -c1-16)
  if [[ "$(cat "$STATE/runtime-deps" 2>/dev/null)" != "$DEPS_SUM" ]]; then
    if bash "$DEPS" >/dev/null 2>&1; then
      echo "$DEPS_SUM" > "$STATE/runtime-deps"; say "verdict=runtime_deps_installed list=$DEPS_SUM"
    else
      say "WARN verdict=runtime_deps_failed: the Craft apps' command-line builds may not start; retried next run"
    fi
  fi
fi
# The timer runs this script from ROOT_SRC; a server set up before this still points at $SRC.
UNIT=/etc/systemd/system/amux-update.service
# Only once that copy exists: a first clone that failed would otherwise leave the timer on a missing file.
if [[ -f "$ROOT_SRC/cloud/desktop/update.sh" && -f $UNIT ]] && grep -q "^ExecStart=/bin/bash $SRC/cloud/desktop/update.sh" $UNIT; then
  sed -i "s|^ExecStart=/bin/bash $SRC/cloud/desktop/update.sh|ExecStart=/bin/bash $ROOT_SRC/cloud/desktop/update.sh|" $UNIT \
    && systemctl daemon-reload && say "verdict=update_unit_runs_root_owned_copy"
fi

# 1. Checkout (fast-forward only; a diverged checkout is reported, never forced).
SELF="$RSRC/cloud/desktop/update.sh"
before=$(sha256sum "$SELF" 2>/dev/null | cut -c1-64)
# The builder's launcher self-heals by writing a version of itself from main into this checkout
# (scripts/rust-auto-build-authority.sh). That left the checkout dirty, the pull below refused,
# and this run went on with the old update.sh, whose image step then put an older server over a
# source-mode build (sandbox, 2026-10-27). The file is main's either way, so take it back first.
AUTH=scripts/rust-auto-build-authority.sh
if ! as_user git -C "$SRC" diff --quiet -- "$AUTH" 2>/dev/null; then
  as_user git -C "$SRC" checkout -- "$AUTH" && say "verdict=authority_selfheal_reset $AUTH taken back to the checkout's own before the pull"
fi
if ! as_user git -C "$SRC" pull -q --ff-only 2>/dev/null; then
  say "WARN checkout $SRC did not fast-forward; keeping its current scripts"
fi
# This run is executing the bytes it started with. If the pull changed this script, run the new
# one now (once), so a fix in it lands in this run rather than an hour later.
if [[ -z "${AMUX_UPDATE_REEXEC:-}" && -f "$SELF" && "$(sha256sum "$SELF" | cut -c1-64)" != "$before" ]]; then
  say "update.sh changed in the pull; running the new version"
  exec 9>&-
  AMUX_UPDATE_REEXEC=1 exec bash "$SELF"
fi
as_user make -C "$SRC" install-cli BIN_DIR="$BIN_DIR" >/dev/null 2>&1 || say "WARN install-cli failed"

# The sign-in (door.py) ships from the checkout too, so its fixes arrive with the scripts.
# The door writes its own state there (the address allowlist, sign-in counts); older hosts made it 750.
[[ -d /etc/amux-door ]] && chmod 770 /etc/amux-door
if [[ -f "$RSRC/cloud/desktop/door.py" ]] && ! cmp -s "$RSRC/cloud/desktop/door.py" /opt/amux-door/door.py; then
  install -m 755 "$RSRC/cloud/desktop/door.py" /opt/amux-door/door.py.new && mv /opt/amux-door/door.py.new /opt/amux-door/door.py
  systemctl restart amux-door && say "door.py updated from the checkout"
fi

# An installed claude-rotate follows the checkout too; it is a copy, so the pull alone leaves it
# behind (2026-11-05: mixpeek-dev ran a day-old rotator).
REFRESH="$SRC/scripts/claude-rotate-refresh.sh"
if [[ -f "$REFRESH" ]]; then
  say "$(as_user bash "$REFRESH" "$SRC/scripts/claude-rotate.py" "$HOME_DIR/.amux/claude-rotate/claude-rotate.py" 2>&1 | tail -1)"
fi

install_worker_hooks

# Follow main within minutes: servers set up before 2026-10-27 checked hourly. Rewrite the timer
# once (bootstrap.sh writes the same unit); the new cadence applies from its next run.
TIMER=/etc/systemd/system/amux-update.timer
if [[ -f "$TIMER" ]] && grep -q '^OnUnitActiveSec=1h' "$TIMER"; then
  sed -i -e 's/^OnUnitActiveSec=1h/OnUnitActiveSec=2min/' -e 's/^RandomizedDelaySec=10min/RandomizedDelaySec=20s/' \
         -e 's/^Description=amux: hourly self-update and health check/Description=amux: follow main every two minutes, and health check/' "$TIMER"
  systemctl daemon-reload && say "verdict=update_timer_every_2min"
fi

# Pull from remote sends local amux changes upstream as a pull request before replacing them
# (bootstrap.sh sets it on new servers). Added once; an owner who sets it to 0 keeps 0.
EF="$HOME_DIR/.amux/server.env"
if as_user test -f "$EF" && ! user_has '^AMUX_PULL_SENDS_LOCAL_AS_PR=' "$EF"; then
  user_append "$EF" 'AMUX_PULL_SENDS_LOCAL_AS_PR=1' && say "verdict=pull_sends_local_as_pr_enabled"
fi

# amux on loopback on every host (security review 2026-12-14 #3; bootstrap.sh sets it on new ones).
# Caddy reaches it at 127.0.0.1, so nothing legitimate needs the public bind. Restarted here only
# when the line changed, and checked: a server that does not answer on loopback afterwards gets its
# previous env back.
if as_user test -f "$EF" && ! user_has -x 'AMUX_RS_BIND=127.0.0.1' "$EF"; then
  if ! as_user bash -c 'set -e; umask 077; cp -p "$1" "$1.prev-bind"
    { grep -v "^AMUX_RS_BIND=" "$1.prev-bind" || true; echo "AMUX_RS_BIND=127.0.0.1"; } > "$1.tmp"
    chmod --reference="$1.prev-bind" "$1.tmp"; mv "$1.tmp" "$1"' _ "$EF"; then
    # Nothing changed, so no restart: the old public bind answers on 127.0.0.1 too and would read as done.
    say "WARN verdict=amux_loopback_bind_unwritten: $EF could not be rewritten as $USER_NAME"
  else
    ucl restart amux-server.service
    ok=0; for _ in $(seq 1 60); do [[ -n "$(commit_of)" ]] && { ok=1; break; }; sleep 2; done
    if [[ $ok == 1 ]]; then
      say "verdict=amux_bound_to_loopback"
    else
      as_user mv "$EF.prev-bind" "$EF"; ucl restart amux-server.service
      say "verdict=amux_loopback_bind_reverted: the server did not answer on 127.0.0.1 after the change"
    fi
  fi
fi

# Config fixes that bootstrap.sh now writes, applied to servers bootstrapped before them. Each is
# idempotent, validated before it is used, and reverted if Caddy rejects it.
CF=/etc/caddy/Caddyfile
if [[ -f $CF ]] && grep -q 'header_up Cookie "amux_member=' $CF && ! grep -q 'header_up Host {host}' $CF; then
  cp -p $CF $CF.prev
  sed -i 's|^\( *\)header_up Cookie "amux_member=|\1header_up Host {host}\n\1header_up Cookie "amux_member=|' $CF
  if runuser -u caddy -- caddy validate --config $CF --adapter caddyfile >/dev/null 2>&1 && systemctl reload caddy; then
    say "caddy: amux now sees the public Host (team invite links)"
  else
    mv $CF.prev $CF; systemctl reload caddy; say "WARN caddy Host migration rejected; previous Caddyfile kept"
  fi
fi

# The oldest Caddyfiles map the door's user to a member token in a static `map` block, so anyone
# who joins later gets an empty member cookie and amux serves them as the owner. Move the map's
# names into the door's members file and forward the door's X-Amux-Member instead, as
# bootstrap.sh writes it (caddy_member_map_migrate.py). Validated, reverted if Caddy refuses it.
MIGRATE="$RSRC/cloud/desktop/caddy_member_map_migrate.py"
DOOR_MEMBERS=/etc/amux-door/members
if [[ -f $CF && -f "$MIGRATE" ]] && grep -q '^ *map {http.request.header.X-Door-User} {amux_member} {' $CF; then
  cp -p $CF $CF.prev; had=$([[ -f $DOOR_MEMBERS ]] && echo 1 || echo 0)
  [[ $had == 1 ]] && cp -p $DOOR_MEMBERS $DOOR_MEMBERS.prev
  if out=$(python3 "$MIGRATE" $CF $DOOR_MEMBERS --write) \
     && chown amux-door:amux-door $DOOR_MEMBERS && chmod 600 $DOOR_MEMBERS \
     && runuser -u caddy -- caddy validate --config $CF --adapter caddyfile >/dev/null 2>&1 && systemctl reload caddy; then
    say "$out"
  else
    mv $CF.prev $CF
    if [[ $had == 1 ]]; then mv $DOOR_MEMBERS.prev $DOOR_MEMBERS; else rm -f $DOOR_MEMBERS; fi
    systemctl reload caddy; say "WARN verdict=caddy_member_map_rejected ${out:-} previous Caddyfile kept; a teammate who joins is served as the owner until this is fixed"
  fi
fi

# The front-door owner proof (governance PR 3, api/loopback_trust.rs): amux mints the secret at
# ~/.amux/front-door-owner; the door returns it to Caddy for the owner and Caddy forwards it, so
# amux can tell the owner from a local process. Copied to the door (0600, amux-door) when it
# changes; an older Caddyfile gains the strip and copy lines once, validated, reverted if refused.
install_owner_proof
if [[ -f $CF ]] && grep -q 'copy_headers X-Door-User X-Amux-Member$' $CF; then
  cp -p $CF $CF.prev
  sed -i -e 's|^\( *\)request_header -X-Amux-Member$|\1request_header -X-Amux-Member\n\1request_header -X-Amux-Front-Door-Owner|' \
         -e 's|copy_headers X-Door-User X-Amux-Member$|copy_headers X-Door-User X-Amux-Member X-Amux-Front-Door-Owner|' $CF
  if runuser -u caddy -- caddy validate --config $CF --adapter caddyfile >/dev/null 2>&1 && systemctl reload caddy; then
    say "verdict=caddy_front_door_owner_proof_forwarded"
  else
    mv $CF.prev $CF; systemctl reload caddy; say "WARN verdict=caddy_front_door_owner_proof_rejected previous Caddyfile kept"
  fi
fi

# The "amux is restarting" page instead of a bare 502 (C14). The snippet is refreshed from the
# checkout every run; a Caddyfile from before it gains the import line once.
if [[ -f $CF && -f "$RSRC/cloud/desktop/caddy-errors.caddy" ]] && ! cmp -s "$RSRC/cloud/desktop/caddy-errors.caddy" /etc/caddy/amux-errors.caddy; then
  had=$([[ -f /etc/caddy/amux-errors.caddy ]] && echo 1 || echo 0)
  cp -p $CF $CF.prev; [[ $had == 1 ]] && cp -p /etc/caddy/amux-errors.caddy /etc/caddy/amux-errors.caddy.prev
  install -m 644 "$RSRC/cloud/desktop/caddy-errors.caddy" /etc/caddy/amux-errors.caddy
  grep -q 'import /etc/caddy/amux-errors.caddy' $CF || sed -i '$ s|^}$|  import /etc/caddy/amux-errors.caddy\n}|' $CF
  if runuser -u caddy -- caddy validate --config $CF --adapter caddyfile >/dev/null 2>&1 && systemctl reload caddy; then
    say "verdict=caddy_error_page_installed"
  else
    mv $CF.prev $CF
    if [[ $had == 1 ]]; then mv /etc/caddy/amux-errors.caddy.prev /etc/caddy/amux-errors.caddy; else rm -f /etc/caddy/amux-errors.caddy; fi
    systemctl reload caddy; say "WARN verdict=caddy_error_page_rejected previous Caddyfile kept"
  fi
fi

# Public links (/pub/<id>/, `amux publish`): the snippet that lets them past the door, refreshed
# from the checkout every run; a Caddyfile from before it gains the import line once.
PUB="$RSRC/cloud/desktop/caddy-public-links.caddy"
if [[ -f $CF && -f "$PUB" ]] && { ! cmp -s "$PUB" /etc/caddy/amux-public-links.caddy || ! grep -q 'import /etc/caddy/amux-public-links.caddy' $CF; }; then
  had=$([[ -f /etc/caddy/amux-public-links.caddy ]] && echo 1 || echo 0)
  cp -p $CF $CF.prev; [[ $had == 1 ]] && cp -p /etc/caddy/amux-public-links.caddy /etc/caddy/amux-public-links.caddy.prev
  install -m 644 "$PUB" /etc/caddy/amux-public-links.caddy
  grep -q 'import /etc/caddy/amux-public-links.caddy' $CF \
    || sed -i '0,/^  handle {$/s||  import /etc/caddy/amux-public-links.caddy\n  handle {|' $CF
  if runuser -u caddy -- caddy validate --config $CF --adapter caddyfile >/dev/null 2>&1 && systemctl reload caddy; then
    say "verdict=caddy_public_links_installed"
  else
    mv $CF.prev $CF
    if [[ $had == 1 ]]; then mv /etc/caddy/amux-public-links.caddy.prev /etc/caddy/amux-public-links.caddy; else rm -f /etc/caddy/amux-public-links.caddy; fi
    systemctl reload caddy; say "WARN verdict=caddy_public_links_rejected previous Caddyfile kept"
  fi
fi

# Apps inside amux on their own origin (https://<domain>:8443, caddy-apps-origin.caddy), for
# servers bootstrapped before it: the snippet refreshed from the checkout, a :8443 site block
# added once, port 8443 opened, and AMUX_APPS_URL set. Validated before reload; rolled back if
# Caddy rejects it.
APPS="$RSRC/cloud/desktop/caddy-apps-origin.caddy"
if [[ -f $CF && -f "$APPS" ]]; then
  site=$(grep -m1 -E '^[A-Za-z0-9.-]+\.[A-Za-z]{2,} *\{' $CF | cut -d' ' -f1)
  if [[ -n "$site" ]] && { ! cmp -s "$APPS" /etc/caddy/amux-apps-origin.caddy || ! grep -q "^$site:8443 {" $CF; }; then
    had=$([[ -f /etc/caddy/amux-apps-origin.caddy ]] && echo 1 || echo 0)
    cp -p $CF $CF.prev; [[ $had == 1 ]] && cp -p /etc/caddy/amux-apps-origin.caddy /etc/caddy/amux-apps-origin.caddy.prev
    install -m 644 "$APPS" /etc/caddy/amux-apps-origin.caddy
    if ! grep -q "^$site:8443 {" $CF; then
      tls=$(grep -m1 -E '^ *tls /etc/amux/origin' $CF || true)
      printf '%s:8443 {\n%s\n  import /etc/caddy/amux-apps-origin.caddy\n}\n' "$site" "$tls" >> $CF
    fi
    if runuser -u caddy -- caddy validate --config $CF --adapter caddyfile >/dev/null 2>&1 && systemctl reload caddy; then
      say "verdict=caddy_apps_origin_installed site=$site:8443"
    else
      mv $CF.prev $CF
      if [[ $had == 1 ]]; then mv /etc/caddy/amux-apps-origin.caddy.prev /etc/caddy/amux-apps-origin.caddy; else rm -f /etc/caddy/amux-apps-origin.caddy; fi
      systemctl reload caddy; say "WARN verdict=caddy_apps_origin_rejected previous Caddyfile kept"
    fi
  fi
  # Behind Cloudflare, edge-harden.sh owns the web ports (Cloudflare's ranges only); a private
  # server (bootstrap.sh AMUX_PRIVATE=1) opens none.
  [[ "$(cat /etc/amux/edge 2>/dev/null)" =~ ^(cloudflare|private)$ ]] || { command -v ufw >/dev/null && ufw status 2>/dev/null | grep -q '^8443/tcp' || ufw allow 8443/tcp >/dev/null 2>&1 || true; }
  ENVA="$HOME_DIR/.amux/server.env"
  if [[ -n "$site" ]] && as_user test -f "$ENVA" && ! user_has '^AMUX_APPS_URL=' "$ENVA"; then
    user_append "$ENVA" "AMUX_APPS_URL=https://$site:8443" && say "verdict=apps_url_set url=https://$site:8443"
  fi
fi

# The address workers build their links from, for servers bootstrapped before bootstrap.sh wrote
# it: the site name Caddy serves. Read per call by the server, so no restart is needed.
ENVF="$HOME_DIR/.amux/server.env"
if [[ -f $CF ]] && as_user test -f "$ENVF" && ! user_has '^AMUX_PUBLIC_URL=' "$ENVF"; then
  site=$(grep -m1 -E '^[A-Za-z0-9.-]+\.[A-Za-z]{2,} *\{' $CF | cut -d' ' -f1)
  if [[ -n "$site" ]]; then
    user_append "$ENVF" "AMUX_PUBLIC_URL=https://$site" && say "verdict=public_url_set url=https://$site"
  fi
fi
# Where connector sign-ins (Google, Slack) return, for servers bootstrapped before bootstrap.sh
# wrote it. Taken from AMUX_PUBLIC_URL, which the block above guarantees on a Caddy server.
if [[ -f $CF ]] && as_user test -f "$ENVF" && ! user_has '^AMUX_OAUTH_ORIGIN=' "$ENVF"; then
  pub=$(as_user grep -m1 '^AMUX_PUBLIC_URL=' "$ENVF" | cut -d= -f2-)
  if [[ $pub == https://* ]]; then
    user_append "$ENVF" "AMUX_OAUTH_ORIGIN=$pub" && say "verdict=oauth_origin_set url=$pub"
  fi
fi

# The agent CLIs, once a day. bootstrap.sh installs them globally as root, so they cannot update
# themselves (Claude Code showed "Auto-update failed: no write permission to npm prefix" to the
# customer) and stayed at whatever the golden image had. Updating them here keeps every server on
# the current Claude Code, Codex and Gemini CLI. A running worker keeps its loaded version until it
# restarts. Claude's own updater is switched off in its settings, because it can never succeed here.
CLI_PKGS=(@anthropic-ai/claude-code @openai/codex @google/gemini-cli)
cli_versions() { npm ls -g --depth=0 "${CLI_PKGS[@]}" 2>/dev/null | grep -oE '@[a-z-]+/[a-z-]+@[0-9][^ ]*' | tr '\n' ' '; }
if command -v npm >/dev/null && [[ -z $(find "$STATE/clis-updated" -mmin -1380 2>/dev/null) ]]; then
  before=$(cli_versions)
  if timeout 600 npm install -g --no-fund --no-audit "${CLI_PKGS[@]/%/@latest}" >/dev/null 2>&1; then
    touch "$STATE/clis-updated"; after=$(cli_versions)
    if [[ "$before" == "$after" ]]; then say "verdict=agent_clis_current $after"; else say "verdict=agent_clis_updated from: $before to: $after"; fi
  else
    say "WARN verdict=agent_clis_update_failed still: $before"
  fi
fi
CS="$HOME_DIR/.claude/settings.json"
if as_user test -s "$CS" && ! as_user jq -e '.env.DISABLE_AUTOUPDATER == "1"' "$CS" >/dev/null 2>&1; then
  as_user bash -c 'jq ".env = ((.env // {}) + {\"DISABLE_AUTOUPDATER\": \"1\"})" "$1" > "$1.tmp" && mv "$1.tmp" "$1"' _ "$CS" \
    && say "verdict=claude_self_update_off the agent CLIs are updated by this script"
fi

# 2. Newest tested image. A source-mode server (bootstrap.sh AMUX_UPDATES=source, which sets
# AMUX_REPO_DIR) builds main itself with rust-auto-build.sh and has no image to follow; this script
# still keeps its checkout, door, Caddy snippets and agent CLIs current (sandbox, 2026-10-27: the
# public-links Caddy change never reached it because nothing ran this script there).
if user_has '^AMUX_REPO_DIR=' "$HOME_DIR/.amux/server.env"; then
  VERDICT="source_mode"; DETAIL="the builder follows main here (scripts/rust-auto-build.sh); no image to install"
else
TOKEN=$(curl -fsS --max-time 20 "https://ghcr.io/token?scope=repository:$IMAGE_REPO:pull" | python3 -c 'import json,sys;print(json.load(sys.stdin)["token"])' 2>/dev/null)
digest_of() {
  curl -fsSI --max-time 20 -H "Authorization: Bearer $TOKEN" \
    -H 'Accept: application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.docker.distribution.manifest.v2+json' \
    "https://ghcr.io/v2/$IMAGE_REPO/manifests/$1" 2>/dev/null | awk 'tolower($1)=="docker-content-digest:"{print $2}' | tr -d '\r'
}
TAG="${AMUX_IMAGE_TAG:-latest}"
LATEST=$(digest_of "$TAG")
if [[ -z "$LATEST" && "$TAG" != latest ]]; then TAG=latest; LATEST=$(digest_of latest); fi
CURRENT=$(cat "$STATE/digest" 2>/dev/null || true)
# An image that failed /health is not tried again (every two minutes it would restart the server
# each time); the next one is.
FAILED=$(cat "$STATE/failed_digest" 2>/dev/null || true)
# What runs now, kept for the runs in which the server is down and cannot say.
RUNNING=$(commit_of)
if [[ -n "$RUNNING" ]]; then echo "$RUNNING" > "$STATE/running_commit"; else RUNNING=$(cat "$STATE/running_commit" 2>/dev/null || true); fi
# The commit an image was built from (its revision label), read once per image: a held image is
# looked at every two minutes and must not be downloaded each time. "none" for one without a label.
image_commit() {
  local ref="ghcr.io/$IMAGE_REPO@$1" d="" c=""
  read -r d c 2>/dev/null < "$STATE/image_commit"
  if [[ "$d" != "$1" ]]; then
    docker pull -q "$ref" >/dev/null || return 1
    c=$(docker image inspect -f '{{index .Config.Labels "org.opencontainers.image.revision"}}' "$ref" 2>/dev/null)
    [[ "$c" =~ ^[0-9a-f]{40}$ ]] || c=none
    echo "$1 $c" > "$STATE/image_commit"
  fi
  echo "$c"
}
ORDER=""; IMG_COMMIT=""
if [[ -n "$LATEST" && "$LATEST" != "$CURRENT" && "$LATEST" != "$FAILED" ]]; then
  if IMG_COMMIT=$(image_commit "$LATEST"); then
    # shellcheck source=/dev/null
    . "$(dirname "$(readlink -f "$0")")/image-order.sh"
    ORDER=$(image_order "$RUNNING" "$IMG_COMMIT" as_user git -C "$SRC")
  else ORDER=nopull; fi
fi

if [[ -z "$LATEST" ]]; then
  VERDICT="failed_registry"; DETAIL="could not read the $TAG image digest from ghcr.io"
elif [[ "$LATEST" == "$CURRENT" ]]; then
  VERDICT="current"; DETAIL="already on the newest $TAG image"
elif [[ "$LATEST" == "$FAILED" ]]; then
  VERDICT="held_failed_image"; DETAIL="${LATEST:7:12} failed /health before; waiting for a newer $TAG image"
elif [[ "$ORDER" == nopull ]]; then
  VERDICT="failed_pull"; DETAIL="docker could not pull ${LATEST:7:12}"
elif [[ "$ORDER" == same ]]; then
  echo "$LATEST" > "$STATE/digest"
  VERDICT="current"; DETAIL="already on the commit the newest $TAG image was built from"
elif [[ "$ORDER" != newer ]]; then
  docker image rm "ghcr.io/$IMAGE_REPO@$LATEST" >/dev/null 2>&1
  if [[ "$ORDER" == older ]]; then
    VERDICT="held_older_image"; DETAIL="the newest $TAG image (${IMG_COMMIT:0:9}) is not after the running build (${RUNNING:0:9}); waiting for the next one"
  else
    VERDICT="held_unordered_image"; DETAIL="could not tell whether the $TAG image (${IMG_COMMIT:0:9}) is after the running build (${RUNNING:0:9}); not installed"
  fi
else
  # 2b. Is this image one CI built and signed? (security review 2026-12-14 #5: an image at the tag
  # went to root on every server unverified.) The images are signed keylessly by the two image
  # workflows on main. AMUX_IMAGE_VERIFY: report (default, stage one) installs and says what it
  # found; enforce refuses an image that does not verify; off skips the check.
  VERIFY_MODE="${AMUX_IMAGE_VERIFY:-report}"
  verify_image() {   # 0 verified, 1 failed verification, 2 could not check
    local cos=/opt/amux/bin/cosign want arch
    if [[ ! -x $cos ]]; then
      case "$(uname -m)" in
        x86_64) arch=amd64; want=318a99ade4156a0c4113aa983b46c0a0830fa7896a096c63121ee47b610a94c6 ;;
        aarch64|arm64) arch=arm64; want=bbb2ebc765f483cf9fac42da8763dddc2b55b350ee12ea0c44a520a6d6d52334 ;;
        *) return 2 ;;
      esac
      install -d -o root -g root -m 755 /opt/amux/bin
      curl -fsSL --max-time 60 -o $cos.new "https://github.com/sigstore/cosign/releases/download/v3.1.6/cosign-linux-$arch" || return 2
      if [[ "$(sha256sum $cos.new | cut -c1-64)" != "$want" ]]; then rm -f $cos.new; say "WARN verdict=cosign_checksum_mismatch"; return 2; fi
      chmod 755 $cos.new && mv $cos.new $cos
    fi
    $cos verify --certificate-oidc-issuer https://token.actions.githubusercontent.com \
      --certificate-identity-regexp '^https://github.com/mixpeek/amux/\.github/workflows/(cloud-image-main|deploy-cloud)\.yml@refs/heads/main$' \
      "ghcr.io/$IMAGE_REPO@$1" >/dev/null 2>&1 && return 0
    return 1
  }
  SIG=skipped
  if [[ "$VERIFY_MODE" != off ]]; then
    verify_image "$LATEST"; case $? in 0) SIG=verified ;; 1) SIG=unverified ;; *) SIG=unmeasured ;; esac
    say "verdict=image_signature_$SIG mode=$VERIFY_MODE digest=${LATEST:7:12}"
  fi
  if [[ "$VERIFY_MODE" == enforce && "$SIG" != verified ]]; then
    VERDICT="failed_unverified"; DETAIL="image ${LATEST:7:12} signature $SIG; not installed (AMUX_IMAGE_VERIFY=enforce)"
  else

  # 3. Install by rename, keep the previous binaries for rollback.
  CID=""
  cleanup() { [[ -n "$CID" ]] && docker rm -f "$CID" >/dev/null 2>&1; }
  trap cleanup EXIT
  if docker pull -q "ghcr.io/$IMAGE_REPO@$LATEST" >/dev/null && CID=$(docker create "ghcr.io/$IMAGE_REPO@$LATEST"); then
    ok=1
    # Out of the image into a directory only root can write, then into the home as the user.
    STAGE="$STATE/stage"; rm -rf "$STAGE"; install -d -o root -g root -m 755 "$STAGE"
    for b in amux-server-rs amux-rs; do
      { docker cp "$CID:/usr/local/bin/$b" "$STAGE/$b" && chmod 755 "$STAGE/$b" \
        && as_user rm -f "$BIN_DIR/$b.new" && as_user install -m 755 "$STAGE/$b" "$BIN_DIR/$b.new"; } || ok=0
    done
    rm -rf "$STAGE"
    if [[ $ok == 1 ]]; then
      for b in amux-server-rs amux-rs; do
        as_user test -x "$BIN_DIR/$b" && as_user cp -p "$BIN_DIR/$b" "$BIN_DIR/$b.prev"
        as_user mv "$BIN_DIR/$b.new" "$BIN_DIR/$b"
      done
      ucl restart amux-server.service
      if wait_healthy; then
        echo "$LATEST" > "$STATE/digest"
        VERDICT="updated"; DETAIL="installed ${LATEST:7:12}"
      else
        for b in amux-server-rs amux-rs; do as_user test -x "$BIN_DIR/$b.prev" && as_user mv "$BIN_DIR/$b.prev" "$BIN_DIR/$b"; done
        ucl restart amux-server.service; wait_healthy
        echo "$LATEST" > "$STATE/failed_digest"
        VERDICT="failed_rolled_back"; DETAIL="${LATEST:7:12} did not pass /health in 120 s; previous binaries restored and that image held"
      fi
    else
      as_user rm -f "$BIN_DIR/amux-server-rs.new" "$BIN_DIR/amux-rs.new"
      VERDICT="failed_copy"; DETAIL="image ${LATEST:7:12} is missing a binary"
    fi
  else
    VERDICT="failed_pull"; DETAIL="docker could not pull ${LATEST:7:12}"
  fi
  [[ "$SIG" != verified && "$SIG" != skipped ]] && DETAIL="$DETAIL; image signature $SIG (report mode)"
  fi   # AMUX_IMAGE_VERIFY
  docker image prune -af >/dev/null 2>&1 || true
fi

fi

# Apps on hostnames of their own (caddy-app-domains.caddy): a catch-all site for every host no
# other site here names, on a server enrolled with the domain service (AMUX_DOMAINS_KEY).
# Validated before reload; rolled back if Caddy rejects it.
DOMS="$RSRC/cloud/desktop/caddy-app-domains.caddy"
if [[ -f $CF && -f "$DOMS" ]] && user_has '^AMUX_DOMAINS_KEY=.' "$HOME_DIR/.amux/server.env" \
   && { ! cmp -s "$DOMS" /etc/caddy/amux-app-domains.caddy || ! grep -q '^# amux-app-domains begin' $CF; }; then
  had=$([[ -f /etc/caddy/amux-app-domains.caddy ]] && echo 1 || echo 0)
  cp -p $CF $CF.prev; [[ $had == 1 ]] && cp -p /etc/caddy/amux-app-domains.caddy /etc/caddy/amux-app-domains.caddy.prev
  install -m 644 "$DOMS" /etc/caddy/amux-app-domains.caddy
  grep -q '^# amux-app-domains begin' $CF \
    || printf '# amux-app-domains begin\n:443 {\n  import /etc/caddy/amux-app-domains.caddy\n}\n# amux-app-domains end\n' >> $CF
  if runuser -u caddy -- caddy validate --config $CF --adapter caddyfile >/dev/null 2>&1 && systemctl reload caddy; then
    say "verdict=caddy_app_domains_installed"
  else
    mv $CF.prev $CF
    if [[ $had == 1 ]]; then mv /etc/caddy/amux-app-domains.caddy.prev /etc/caddy/amux-app-domains.caddy; else rm -f /etc/caddy/amux-app-domains.caddy; fi
    systemctl reload caddy; say "WARN verdict=caddy_app_domains_rejected previous Caddyfile kept"
  fi
fi

# Edge hardening, re-run every update: Cloudflare's address list moves, and a host bootstrapped
# before cloud/desktop/edge-harden.sh existed gains it here.
[[ -f "$RSRC/cloud/desktop/edge-harden.sh" ]] && bash "$RSRC/cloud/desktop/edge-harden.sh" >/dev/null 2>&1

# 4. Recovery, whatever happened above.
if [[ -z "$(commit_of)" ]]; then
  ucl restart amux-server.service
  if wait_healthy; then DETAIL="$DETAIL; server was down and was restarted"
  else VERDICT="failed_server_down"; DETAIL="$DETAIL; amux-server does not answer /health after a restart"; fi
fi
systemctl is-active -q caddy || systemctl restart caddy
systemctl is-active -q amux-door 2>/dev/null || systemctl restart amux-door 2>/dev/null || true
write_status "$VERDICT" "$DETAIL"
