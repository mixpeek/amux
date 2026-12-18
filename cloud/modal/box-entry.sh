#!/usr/bin/env bash
# The process a Modal box runs (scripts/amux-box-modal.py). A Modal container has no systemd, so
# this starts what cloud/desktop/bootstrap.sh would leave running on an amux Cloud server, in the
# same layout: amux on 127.0.0.1:8824, the door (cloud/desktop/door.py) on 127.0.0.1:8890, and
# Caddy in front. Modal's tunnel terminates TLS and forwards plain HTTP to Caddy on :8080, so
# nothing reaches amux without passing the door first.
#
# Environment (from the box's Modal secret, never baked into the image):
#   AMUX_BOX_OWNER_EMAIL  the owner's sign-in name
#   AMUX_BOX_OWNER_HASH   its password, already hashed in door.py's scrypt format
set -euo pipefail
: "${AMUX_BOX_OWNER_EMAIL:?}" "${AMUX_BOX_OWNER_HASH:?}"
[[ "$AMUX_BOX_OWNER_HASH" =~ ^scrypt\$[A-Za-z0-9+/=]+\$[A-Za-z0-9+/=]+$ ]] || { echo "box-entry: malformed owner hash" >&2; exit 1; }

umask 077
install -d -m 700 /etc/amux-door /var/log/caddy
H=/home/amux
# Anything under $H is the user's: opened as the user, so a link there leads root nowhere.
sudo -u amux -H install -d -m 700 "$H/.amux"
printf '%s %s\n' "$AMUX_BOX_OWNER_EMAIL" "$AMUX_BOX_OWNER_HASH" > /etc/amux-door/users
[[ -s /etc/amux-door/secret ]] || openssl rand -hex 32 > /etc/amux-door/secret
: > /etc/amux-door/members
unset AMUX_BOX_OWNER_HASH

# amux binds loopback only; Caddy is the one door.
# As on an amux Cloud server (bootstrap.sh set_env AMUX_AUTH_TOKEN none): the door is the sign-in, and
# amux, on loopback only, trusts what the door passed.
sudo -u amux -H sh -c "touch ~/.amux/server.env; grep -q '^AMUX_RS_BIND=' ~/.amux/server.env || echo AMUX_RS_BIND=127.0.0.1 >> ~/.amux/server.env; grep -q '^AMUX_AUTH_TOKEN=' ~/.amux/server.env || echo AMUX_AUTH_TOKEN=none >> ~/.amux/server.env; grep -q '^AMUX_RS_PORT=' ~/.amux/server.env || echo AMUX_RS_PORT=8824 >> ~/.amux/server.env"
touch /var/log/amux-server.log; chown amux:amux /var/log/amux-server.log
# 8824, the installer's port and where Caddy and the door look; sudo drops the image's own
# AMUX_RS_PORT, and the server's default is 8823.
sudo -u amux -H env AMUX_RS_BIND=127.0.0.1 AMUX_RS_PORT=8824 nohup /usr/local/bin/amux-server-rs >> /var/log/amux-server.log 2>&1 &

# The owner proof amux mints at startup; the door hands it to amux on the owner's requests.
for _ in $(seq 1 60); do [[ -s "$H/.amux/front-door-owner" ]] && break; sleep 1; done
proof=$(sudo -u amux -H head -c 4096 "$H/.amux/front-door-owner" 2>/dev/null || true)
[[ -n "$proof" ]] && printf '%s' "$proof" | install -m 600 /dev/stdin /etc/amux-door/front-door-owner \
  || echo "box-entry: WARN amux wrote no front-door-owner proof in 60 s" >&2
unset proof

nohup python3 /opt/amux-door/door.py serve > /var/log/amux-door.log 2>&1 &

cat > /etc/caddy/Caddyfile <<'EOF'
{
  auto_https off
  admin off
}
:8080 {
  log {
    output file /var/log/caddy/amux-access.log
    format json
  }
  handle /_door/* {
    reverse_proxy 127.0.0.1:8890
  }
  handle {
   route {
    request_header -X-Amux-Member
    request_header -X-Amux-Front-Door-Owner
    forward_auth 127.0.0.1:8890 {
      uri /_door/check
      copy_headers X-Door-User X-Amux-Member X-Amux-Front-Door-Owner
    }
    @lane header X-Amux-Session *
    request_header @lane X-Amux-Session "{http.request.header.X-Door-User}/{http.request.header.X-Amux-Session}"
    request_header -X-Amux-Worker
    request_header -X-Amux-Worker-Token
    reverse_proxy https://127.0.0.1:8824 {
      transport http {
        tls_insecure_skip_verify
      }
      header_up Host {host}
      header_up Cookie "amux_member={http.request.header.X-Amux-Member}"
      header_up -X-Amux-Member
      header_up -Authorization
      header_up -X-Door-User
      flush_interval -1
    }
   }
  }
}
EOF
caddy validate --config /etc/caddy/Caddyfile --adapter caddyfile >/dev/null
echo "box-entry: amux, the door and Caddy are up"
exec caddy run --config /etc/caddy/Caddyfile --adapter caddyfile
