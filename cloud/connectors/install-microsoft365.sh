#!/usr/bin/env bash
# Install or update the Microsoft 365 connector on a customer's amux server. Run as root. Safe to run again: the
# certificate and what was already copied are kept.
#   install-microsoft365.sh SETTINGS.JSON
# SETTINGS.JSON is README.md's example: tenant, client_id, site, library, folders, mailboxes, send_to, must_not_read.
# Before the customer's administrator has made the app, leave client_id empty: this makes the certificate they need.
set -euo pipefail
trap 'echo "verdict=m365_install_failed line=$LINENO"' ERR
here=$(cd "$(dirname "$0")" && pwd); U=amux-m365; E=/etc/amux-m365; S=/srv/m365; V=/var/lib/amux-m365; W="${AMUX_USER:-amux}"
[[ -f "${1:-}" ]] || { echo "usage: install-microsoft365.sh SETTINGS.JSON" >&2; exit 2; }
python3 -c 'import cryptography' 2>/dev/null || DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends python3-cryptography >/dev/null
id $U >/dev/null 2>&1 || useradd -r -M -d /nonexistent -s /usr/sbin/nologin $U
install -d -m 750 -o root -g $U $E; install -d -m 700 -o $U -g $U $V
# What came from Microsoft is the connector's to write and the workers' to read. What goes up is the app's to write.
install -d -m 755 -o root -g root $S
install -d -m 2750 -o $U -g "$W" $S/down $S/mail
install -d -m 2750 -o "$W" -g $U $S/up
if [[ ! -s $E/certificate.pem ]]; then
  umask 077; T=$(mktemp -d)
  openssl req -x509 -newkey rsa:3072 -nodes -days 730 -subj "/CN=amux Microsoft 365 connector" -keyout "$T/key" -out "$T/crt" 2>/dev/null
  cat "$T/key" "$T/crt" > "$T/pem"; install -m 400 -o $U -g $U "$T/pem" $E/certificate.pem; install -m 444 "$T/crt" $E/public.crt; rm -rf "$T"; umask 022
fi
[[ -s $E/app.key ]] || { (umask 077; openssl rand -hex 32 > $E/app.key); chown $U:$U $E/app.key; }
install -m 555 -o root -g root "$here/microsoft365.py" $E/microsoft365.py
python3 -I - "$1" $E/config.json $S $V <<'PY'
import json, os, re, sys
src, out, S, V = sys.argv[1:]
c = json.load(open(src))
if not re.fullmatch(r"https://[a-z0-9-]+\.sharepoint\.com/sites/[^/?#]+/?", c.get("site", "")):
    sys.exit("site: https://<company>.sharepoint.com/sites/<site>")
safe = lambda s: re.sub(r"[^\w.-]+", "-", s).strip("-.") or "folder"
for f in c.get("folders", []):
    if f.get("way") not in ("up", "down") or not f.get("there"):
        sys.exit("each folder needs a way (up or down) and there")
    f["here"] = f"{S}/{f['way']}/{safe(f['there'])}"
for m in c.get("mailboxes", []):
    m["here"] = f"{S}/mail/{safe(m['address'])}"
for k in ("login_url", "graph_url", "transfer_hosts"):   # only its tests may point it anywhere else
    c.pop(k, None)
c.update(certificate="/etc/amux-m365/certificate.pem", app_key="/etc/amux-m365/app.key", state=f"{V}/state.db", port=8895)
open(out, "w").write(json.dumps(c, indent=1))
PY
chown root:$U $E/config.json; chmod 440 $E/config.json
python3 -I -c 'import json; [print(f["here"]) for f in json.load(open("/etc/amux-m365/config.json"))["folders"] if f["way"] == "up"]' | while read -r d; do install -d -m 2750 -o "$W" -g $U "$d"; done
cat > /etc/systemd/system/amux-m365.service <<UNIT
[Unit]
Description=amux: Microsoft 365 (their mailboxes and SharePoint site)
After=network-online.target
[Service]
User=$U
ExecStart=/usr/bin/python3 -I $E/microsoft365.py $E/config.json serve
Restart=always
RestartSec=20
NoNewPrivileges=yes
ProtectSystem=strict
ReadWritePaths=$V $S/down $S/mail
ProtectHome=yes
PrivateTmp=yes
PrivateDevices=yes
ProtectKernelTunables=yes
ProtectControlGroups=yes
RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX
CapabilityBoundingSet=
MemoryMax=512M
[Install]
WantedBy=multi-user.target
UNIT
# Its one way out: 443, to the names this server can look up (egress.sh; sharepoint_host in the stack's settings).
[[ -e /etc/amux/egress ]] && bash "$here/../desktop/egress.sh" | tail -1
systemctl daemon-reload
if [[ -z "$(python3 -I -c 'import json; print(json.load(open("/etc/amux-m365/config.json")).get("client_id") or "")')" ]]; then
  systemctl disable --now amux-m365 >/dev/null 2>&1 || true
  echo "verdict=m365_waiting_for_app Give their administrator this certificate (it is public):"; cat $E/public.crt; exit 0
fi
systemctl enable amux-m365 >/dev/null 2>&1; systemctl restart amux-m365
runuser -u $U -- python3 -I $E/microsoft365.py $E/config.json check || true
echo "verdict=m365_installed service=$(systemctl is-active amux-m365)"
