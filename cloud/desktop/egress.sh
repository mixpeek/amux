#!/usr/bin/env bash
# Outbound default deny (bootstrap.sh AMUX_EGRESS_DOMAINS). Run as root by edge-harden.sh whenever
# /etc/amux/egress exists: one domain a line, exact ("api.anthropic.com") or with its subdomains
# ("*.example.com"). Idempotent.
#
#   - The workers' user may open connections to this machine only. No name lookups either: a lookup is a
#     message to whoever runs the domain.
#   - Its one way out is Squid on 127.0.0.1:3128, as Squid's own user: CONNECT, port 443, a name on the
#     list, and only where that name is a public address. Every request and refusal is a line in
#     /var/log/squid/access.log. The name is checked before it is looked up.
#   - Everyone else is denied by default too. What gets out: root and apt (80 and 443: updates, Session
#     Manager, CloudWatch, the database copy, images), the sign-in door (443, for AWS's keys), the Microsoft
#     365 connector where there is one (443, cloud/connectors), DNS to this
#     network's resolver, AWS's clock, DHCP.
#   - A customer's app that runs as a user of its own is named in /etc/amux/app-users, one a line, with the
#     ports of this machine it may call: "shop-app 8824", or "shop-web" for none. It answers who calls it and
#     starts nothing else, over IPv4 or IPv6. Without this, a break-in at one app is a way into the next.
#
# One summary line: verdict=egress_locked ... (journalctl -t amux-edge). Anything that stops short says
# verdict=egress_failed and exits 1, with the firewall as closed as it was.
set -uo pipefail
USER_NAME="${AMUX_USER:-amux}"
LIST=/etc/amux/egress
CONF=/etc/squid/squid.conf
PORT=3128
WORKERS_DOOR=3129   # sealed workers' own (sealed_net.rs): the same list without what amux alone may reach
# Google is amux's: it holds the person's grant, and a worker with a way there could write to somebody else's Drive. The
# model provider too, unless the workers sign in to it themselves here (AMUX_MODEL_RELAY=off).
AMUX_ONLY=".google.com .googleapis.com .googleusercontent.com"
grep -qsiE '^AMUX_MODEL_RELAY="?(off|0|false)"?$' "/home/$USER_NAME/.amux/server.env" || AMUX_ONLY+=" .anthropic.com .claude.ai .claude.com"
say() { logger -t amux-edge -- "$*"; echo "$*"; }
die() { say "verdict=egress_failed $*"; exit 1; }
APPS=/etc/amux/app-users
if [[ ! -e "$LIST" ]]; then
  # A server that was locked, or whose workers are sealed, has lost its list. That is not a server without one.
  grep -qs '^# amux-egress begin' /etc/ufw/before.rules && die "$LIST is missing on a server that was locked. The rules in place stay"
  grep -qsE '^AMUX_CUSTOMER_ISOLATION="?enforce' "/home/$USER_NAME/.amux/server.env" && die "$LIST is missing on a server with sealed workers"
  exit 0
fi

# ── The proxy ──
command -v squid >/dev/null || DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends squid >/dev/null 2>&1
command -v squid >/dev/null || die "squid is not installed"
id proxy >/dev/null 2>&1 || die "squid's user (proxy) does not exist"
python3 - "$LIST" "$CONF.new" "$PORT" "$WORKERS_DOOR" "$AMUX_ONLY" <<'PY' || die "/etc/amux/egress holds something that is not a domain"
import re, sys
names, conf, port = [], sys.argv[2], sys.argv[3]
for line in open(sys.argv[1]):
    d = line.split("#")[0].strip().lower().rstrip(".")
    if not d:
        continue
    sub = d.startswith(("*.", "."))
    bare = d.lstrip("*").lstrip(".")
    # At least two labels and a letter in the last one: never an address, never a whole top level domain.
    if not re.fullmatch(r"([a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?\.)+[a-z][a-z0-9-]*[a-z0-9]", bare):
        sys.exit("not a domain: %r" % line.strip())
    names.append(("." if sub else "") + bare)
# Squid refuses a list where one entry covers another.
wide = {n for n in names if n.startswith(".")}
keep = sorted({n for n in names if not any(w != n and ("." + n.lstrip(".")).endswith(w) for w in wide)})
if not keep:
    keep = ["nothing.invalid"]
open(conf, "w").write(f"""# Written by amux cloud/desktop/egress.sh from /etc/amux/egress. Edit that file and run it again.
http_port 127.0.0.1:{port}
http_port 127.0.0.1:{sys.argv[4]} name=workers
visible_hostname amux-egress
logformat amux %tl client=%>a:%>p %Ss/%03>Hs %rm %ru agent="%{{User-Agent}}>h"
access_log stdio:/var/log/squid/access.log amux
cache_log /var/log/squid/cache.log
cache deny all
via off
forwarded_for delete
shutdown_lifetime 1 seconds
acl tunnel method CONNECT
acl https port 443
acl literal url_regex -i ^[0-9.]+(:|$) ^0x ^\\[
# -n: a name is compared as written, never looked up to be compared.
acl allowed dstdomain -n {" ".join(keep)}
acl workers myportname workers
acl amux_only dstdomain -n {sys.argv[5]}
acl private dst 0.0.0.0/8 10.0.0.0/8 100.64.0.0/10 127.0.0.0/8 169.254.0.0/16 172.16.0.0/12 192.0.0.0/24 192.168.0.0/16 198.18.0.0/15 224.0.0.0/4 240.0.0.0/4
acl private6 dst ::1/128 64:ff9b::/96 fc00::/7 fe80::/10 ff00::/8
http_access deny !tunnel
http_access deny !https
http_access deny literal
http_access deny workers amux_only
http_access deny !allowed
http_access deny private
http_access deny private6
http_access allow allowed
http_access deny all
""")
print(len(keep))
PY
squid -k parse -f "$CONF.new" >/dev/null 2>&1 || { rm -f "$CONF.new"; die "squid does not accept its configuration"; }
if ! cmp -s "$CONF.new" "$CONF"; then mv "$CONF.new" "$CONF"; systemctl restart squid; else rm -f "$CONF.new"; fi
systemctl enable squid >/dev/null 2>&1
systemctl is-active -q squid || systemctl restart squid
up=0; for _ in $(seq 1 40); do (exec 3<>"/dev/tcp/127.0.0.1/$PORT" 4<>"/dev/tcp/127.0.0.1/$WORKERS_DOOR") 2>/dev/null && { up=1; break; }; sleep 0.5; done
[[ $up == 1 ]] || die "squid does not answer on 127.0.0.1:$PORT and $WORKERS_DOOR"

# ── Names ──
# systemd-resolved looks up names for any process that asks it over D-Bus or its own socket, which no
# firewall rule sees. Off, every lookup is a packet from whoever asked.
if systemctl is-active -q systemd-resolved 2>/dev/null; then
  servers=$(awk '$1=="nameserver" && $2 ~ /^[0-9.]+$/ {print $2}' /run/systemd/resolve/resolv.conf 2>/dev/null | sort -u)
  [[ -n "$servers" ]] || die "this network's name server is unknown"
  cp -P /etc/resolv.conf /etc/resolv.conf.amux-prev; rm -f /etc/resolv.conf
  while read -r ns; do echo "nameserver $ns"; done <<< "$servers" > /etc/resolv.conf
  systemctl disable --now systemd-resolved >/dev/null 2>&1; systemctl mask systemd-resolved >/dev/null 2>&1
  if ! getent hosts github.com >/dev/null; then
    systemctl unmask systemd-resolved >/dev/null 2>&1; systemctl enable --now systemd-resolved >/dev/null 2>&1
    rm -f /etc/resolv.conf; mv /etc/resolv.conf.amux-prev /etc/resolv.conf
    die "names do not resolve without systemd-resolved; put back"
  fi
  systemctl restart squid   # it read the old file
fi
mapfile -t NS < <(awk '$1=="nameserver" && $2 ~ /^[0-9.]+$/ && $2 !~ /^127\./ {print $2}' /etc/resolv.conf | sort -u)
[[ ${#NS[@]} -gt 0 ]] || die "/etc/resolv.conf names no server on this network"

# ── The firewall, in ufw's own files so it holds from boot ──
uid() { id -u "$1" 2>/dev/null; }
WORKERS=$(uid "$USER_NAME") || die "no user $USER_NAME"
uid caddy >/dev/null || die "no user caddy: the door would answer nobody"
# name:uid:ports, for each app with a user of its own. One that is not there is said: its rule would hold nobody.
apps=""
if [[ -e "$APPS" ]]; then
  while read -r who ports; do
    [[ -z "$who" || "$who" == \#* ]] && continue
    [[ "$who" =~ ^[a-z_][a-z0-9_-]{0,31}$ && "$ports" =~ ^([0-9]{1,5}( [0-9]{1,5})*)?$ ]] || die "$APPS holds a line that is not a user and ports"
    u=$(uid "$who") || die "$APPS names $who, who is not a user here"
    [[ "$u" != 0 && "$u" != "$WORKERS" ]] || die "$APPS names $who, who is not an app's own user"
    apps+="${apps:+;}$u:${ports// /,}"
  done < "$APPS"
fi
changed=$(APPS="$apps" python3 - "$WORKERS" "$(uid proxy)" "$(uid amux-door)" "$(uid _apt)" "$(uid amux-m365)" "$(uid caddy)" "${NS[@]}" <<'PY'
import os, re, sys
workers, proxy, door, apt, m365, caddy, ns = sys.argv[1], sys.argv[2], sys.argv[3], sys.argv[4], sys.argv[5], sys.argv[6], sys.argv[7:]
PRIVATE4 = ["0.0.0.0/8", "10.0.0.0/8", "100.64.0.0/10", "127.0.0.0/8", "169.254.0.0/16", "172.16.0.0/12", "192.0.0.0/24", "192.168.0.0/16", "198.18.0.0/15", "224.0.0.0/4", "240.0.0.0/4"]
PRIVATE6 = ["::1/128", "64:ff9b::/96", "fc00::/7", "fe80::/10", "ff00::/8"]
def rules(chain, private, v4):
    a = "-A %s " % chain
    # Port 53 on this machine too: whatever answers there would look the name up for them.
    out = [a + "-m owner --uid-owner %s -p %s --dport 53 -j REJECT" % (workers, p) for p in ("udp", "tcp")]
    # The door believes what Caddy says about where a request came from, so nothing a worker runs may talk to it.
    # Nor may anything else here that is not Caddy or root: an app may have a user of its own.
    out += [a + "-o lo -p tcp --dport 8890 -m owner --uid-owner %s -j ACCEPT" % who for who in filter(None, ("0", door, caddy))]
    # Said before it is refused, with the caller's uid: journalctl -k | grep "AMUX DOOR". Only the packet that asks
    # for a connection: the last one of a permitted connection has no owner any more and would be said as well.
    out.append(a + '-p tcp --syn --dport 8890 -m limit --limit 30/min -j LOG --log-prefix "[AMUX DOOR] " --log-uid')
    out.append(a + "-p tcp --dport 8890 -j REJECT")
    out += [a + '! -o lo -m owner --uid-owner %s -m limit --limit 30/min -j LOG --log-prefix "[AMUX EGRESS] " --log-uid' % workers,
            a + "! -o lo -m owner --uid-owner %s -j REJECT" % workers]
    for app in filter(None, os.environ["APPS"].split(";")):
        who, ports = app.split(":")
        out.append(a + "-m owner --uid-owner %s -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT" % who)
        if v4:
            out += [a + "-o lo -d 127.0.0.1 -p tcp --dport %s -m owner --uid-owner %s -j ACCEPT" % (p, who) for p in filter(None, ports.split(","))]
        out += [a + '-m owner --uid-owner %s -m limit --limit 30/min -j LOG --log-prefix "[AMUX APP] " --log-uid' % who,
                a + "-m owner --uid-owner %s -j REJECT" % who]
    for who in filter(None, (proxy, door, m365)):
        # This machine's own addresses included: neither has business with a port 443 here.
        out += [a + "-d %s -p tcp --dport 443 -m owner --uid-owner %s -j REJECT" % (net, who) for net in private]
        out.append(a + "-p tcp --dport 443 -m owner --uid-owner %s -j ACCEPT" % who)
    out += [a + "-p tcp -m multiport --dports 80,443 -m owner --uid-owner %s -j ACCEPT" % who for who in filter(None, ("0", apt))]
    if v4:
        out += [a + "-d %s -p %s --dport 53 -j ACCEPT" % (s, p) for s in ns for p in ("udp", "tcp")]
        out += [a + "-d 169.254.169.123 -p udp --dport 123 -j ACCEPT", a + "-p udp --sport 68 --dport 67 -j ACCEPT"]
    return out
out = "unchanged"
for path, chain, private, v4 in (("/etc/ufw/before.rules", "ufw-before-output", PRIVATE4, True), ("/etc/ufw/before6.rules", "ufw6-before-output", PRIVATE6, False)):
    old = open(path).read()
    s = re.sub(r"# amux-egress begin\n.*?# amux-egress end\n", "", old, flags=re.S)
    block = "# amux-egress begin\n" + "\n".join(rules(chain, private, v4)) + "\n# amux-egress end\n"
    # After the metadata rule, before everything of ufw's own (it accepts loopback and known connections).
    m = re.search(r"# amux-metadata end\n", s)
    at = m.end() if m else re.search(r"^-A %s " % chain, s, re.M).start()
    s = s[:at] + block + s[at:]
    if s != old:
        with open(path + ".amux", "w") as f:
            f.write(s)
        os.chmod(path + ".amux", os.stat(path).st_mode & 0o777)
        os.replace(path + ".amux", path)
        out = "changed"
print(out)
PY
) || die "ufw's files could not be written"
grep -q '^DEFAULT_OUTPUT_POLICY="DROP"' /etc/default/ufw || { ufw default deny outgoing >/dev/null || die "ufw refused the outbound default"; changed=changed; }
if [[ "$changed" == changed ]]; then ufw reload >/dev/null 2>&1 || die "ufw did not load the rules"; fi

# ── What is loaded, not what was written ──
for t in "iptables ufw-before-output" "ip6tables ufw6-before-output"; do
  read -r cmd chain <<< "$t"
  $cmd -C $chain ! -o lo -m owner --uid-owner "$WORKERS" -j REJECT 2>/dev/null || die "the workers' rule is not loaded ($cmd)"
  $cmd -C $chain -p tcp --dport 8890 -j REJECT 2>/dev/null || die "the sign-in door's rule is not loaded ($cmd)"
  for a in ${apps//;/ }; do $cmd -C $chain -m owner --uid-owner "${a%%:*}" -j REJECT 2>/dev/null || die "the rule of the app with user ${a%%:*} is not loaded ($cmd)"; done
  policy=$($cmd -S OUTPUT 2>/dev/null | head -1)
  [[ "$policy" == "-P OUTPUT DROP" ]] || die "the outbound default is '$policy' ($cmd)"
done
say "verdict=egress_locked domains=$(grep -m1 '^acl allowed' "$CONF" | wc -w | awk '{print $1-4}') proxy=127.0.0.1:$PORT resolvers=${#NS[@]} apps=$(tr ';' '\n' <<< "$apps" | grep -c :) workers=loopback_only default=drop"
