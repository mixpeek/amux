#!/usr/bin/env bash
# egress.sh with the real ufw, iptables and Squid: what a worker can reach, and what leaves the machine.
# Everything outside is a stand-in inside this container: a name server that writes down every question,
# a "public" service, and a cable whose far end records each packet that got out.
# Needs root, CAP_NET_ADMIN and CAP_NET_RAW in a throwaway container, with ufw, iptables, iproute2, squid
# and python3 in it, and no network (checks.yml).
set -uo pipefail
if [[ "$(id -u)" != 0 || ! -e /.dockerenv ]]; then echo "not run: needs root in a throwaway container"; exit 2; fi
for c in ufw iptables ip squid python3 setpriv; do command -v $c >/dev/null || { echo "not run: $c is missing in the container"; exit 2; }; done
HERE="$(cd "$(dirname "$0")" && pwd)"; SUT=/root/egress.sh; cp "${1:-$HERE/egress.sh}" $SUT
S=/usr/local/sbin; T=/srv/t; mkdir -p $T /etc/amux; chmod 755 $T
id amux >/dev/null 2>&1 || useradd -m amux; id amux-door >/dev/null 2>&1 || useradd -r amux-door; id caddy >/dev/null 2>&1 || useradd -r caddy
for u in shop-app shop-web; do id $u >/dev/null 2>&1 || useradd -r $u; done
cannot() { echo "CANNOT JUDGE: $*"; exit 2; }

ip link set lo up
for a in 203.0.113.10 10.0.0.5 10.77.0.2; do ip addr add $a/32 dev lo || cannot "address $a"; done
ip link add v0 type veth peer name v1 || cannot "no veth"
ip addr add 198.51.100.1/24 dev v0; ip link set v0 up; ip link set v1 up
ip neigh add 198.51.100.77 lladdr 02:00:00:00:00:01 dev v0; ip route add default via 198.51.100.77
echo "nameserver 10.77.0.2" > /etc/resolv.conf || cannot "resolv.conf"

cat > $T/world.py <<'PY'
import socket, struct, threading
A = "203.0.113.10"
NAMES = {"allowed.test": [A], "api.anthropic.com": [A], "accounts.google.com": [A], "oauth2.googleapis.com": [A], "www.googleapis.com": [A], "gmail.googleapis.com": [A], "x.googleusercontent.com": [A], "a.wide.test": [A], "b.a.wide.test": [A], "evil.test": [A], "allowed.test.evil.test": [A], "notallowed.test": [A],
         "inside.test": ["10.0.0.5"], "meta.test": ["169.254.169.254"], "loop.test": ["127.0.0.1"], "mixed.test": [A, "10.0.0.5"], "gone.test": []}
def dns():
    u = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); u.bind(("10.77.0.2", 53))
    while True:
        q, who = u.recvfrom(1500); i, parts = 12, []
        while q[i]:
            parts.append(q[i + 1:i + 1 + q[i]].decode()); i += q[i] + 1
        name, kind, end = ".".join(parts).lower(), struct.unpack(">H", q[i + 1:i + 3])[0], i + 5
        open("/srv/t/asked", "a").write("%s\n" % name)
        ips = NAMES.get(name, []) if kind == 1 else []
        rr = b"".join(b"\xc0\x0c" + struct.pack(">HHIH", 1, 1, 60, 4) + socket.inet_aton(x) for x in ips)
        u.sendto(q[:2] + struct.pack(">HHHHH", 0x8180 if name in NAMES and NAMES[name] else 0x8183, 1, len(ips), 0, 0) + q[12:end] + rr, who)
def tcp(addr, port):
    s = socket.socket(socket.AF_INET6 if ":" in addr else socket.AF_INET); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1); s.bind((addr, port)); s.listen(50)
    while True:
        c, _ = s.accept(); open("/srv/t/hits", "a").write("%s:%d\n" % (addr, port))
        try: c.sendall(b"HELLO"); c.close()
        except OSError: pass
def cable():   # what reached the far end
    p = socket.socket(socket.AF_PACKET, socket.SOCK_RAW, socket.ntohs(3)); p.bind(("v1", 0))
    while True:
        f, meta = p.recvfrom(2000)
        if meta[2] == 4: continue
        if f[12:14] == b"\x08\x00" and f[23] in (6, 17):
            h = 14 + (f[14] & 15) * 4
            open("/srv/t/left", "a").write("%s %s:%d\n" % ({6: "tcp", 17: "udp"}[f[23]], socket.inet_ntoa(f[30:34]), struct.unpack(">H", f[h + 2:h + 4])[0]))
for f in ("asked", "hits", "left"): open("/srv/t/" + f, "a").close()
for t, a in [(dns, ()), (cable, ())] + [(tcp, x) for x in ((A, 443), (A, 80), (A, 8443), ("10.0.0.5", 443), ("127.0.0.1", 443), ("127.0.0.1", 9999), ("127.0.0.1", 8890), ("127.0.0.1", 8824), ("::1", 8824), ("::1", 9999))]:
    threading.Thread(target=t, args=a).start()
PY
python3 $T/world.py & W=$!; trap 'kill $W; pkill squid' EXIT; sleep 1

# connect HOST PORT [udp]: what happened, in a word. through HOST:PORT: Squid's answer, and what came down the tunnel.
cat > $T/connect.py <<'PY'
import socket, sys
h, p, udp = sys.argv[1], int(sys.argv[2]), len(sys.argv) > 3
s = socket.socket(socket.AF_INET6 if ":" in h else socket.AF_INET, socket.SOCK_DGRAM if udp else socket.SOCK_STREAM); s.settimeout(1.5)
try:
    s.connect((h, p))
    if udp: s.send(b"\0" * 12); s.recv(10)
    print("open", (s.recv(9).decode() if not udp else ""))
except socket.timeout: print("silence")
except OSError as e: print("refused", e.errno)
PY
cat > $T/through.py <<'PY'
import socket, sys
to = int(sys.argv[2]) if len(sys.argv) > 2 else 3128
line = sys.argv[1] if " " in sys.argv[1] else "CONNECT %s HTTP/1.1\r\nHost: %s" % (sys.argv[1], sys.argv[1])
s = socket.create_connection(("127.0.0.1", to), timeout=3); s.sendall((line + "\r\nUser-Agent: worker-7\r\nConnection: close\r\n\r\n").encode()); b = b""
try:
    while True:
        d = s.recv(4096)
        if not d: break
        b += d
except OSError: pass
print(b.split(b" ")[1].decode() if b else "nothing", "HELLO" if b.endswith(b"HELLO") else "")
PY
cat > $S/systemctl <<'EOF'
#!/bin/bash
case "$*" in
  *is-active*systemd-resolved*) exit 1 ;;
  *is-active*squid*) pgrep -x squid >/dev/null ;;
  *restart*squid*) pkill -x squid; for _ in $(seq 50); do pgrep -x squid >/dev/null || break; sleep 0.1; done; mkdir -p /run/squid /var/log/squid /var/spool/squid; chown proxy /var/log/squid /run/squid; squid -f /etc/squid/squid.conf ;;
esac
EOF
printf '#!/bin/sh\nexit 0\n' > $S/logger; chmod 755 $S/systemctl $S/logger; export PATH="$S:$PATH"

pass=0; fail=0
ok() { if eval "$2"; then pass=$((pass+1)); else fail=$((fail+1)); echo "FAIL $1   [$2]   got: ${got:-}"; fi; }
as() { local u=$1; shift; setpriv --reuid "$u" --regid "$(id -g "$u")" --clear-groups python3 "$@" 2>&1; }
via() { got=$(as amux $T/through.py "$@"); }
fresh() { sleep 0.3; : > $T/left; : > $T/hits; : > $T/asked; }

ufw default deny incoming >/dev/null; ufw default allow outgoing >/dev/null; ufw --force enable >/dev/null || cannot "ufw does not start here"
fresh; got=$(as amux $T/connect.py 198.51.100.77 443); sleep 0.3
[[ "$got" == silence ]] && grep -q "tcp 198.51.100.77:443" $T/left || cannot "a packet does not leave before the rules, so nothing below would mean anything: $got"
got=$(as amux $T/connect.py 203.0.113.10 443); [[ "$got" == "open HELLO" ]] || cannot "the service does not answer: $got"

printf 'allowed.test\napi.anthropic.com\naccounts.google.com\n*.googleapis.com\nx.googleusercontent.com\n*.wide.test\ninside.test\nmeta.test\nloop.test\nmixed.test\ngone.test\n' > /etc/amux/egress
got=$(bash $SUT); ok "the lock" '[[ $? == 0 && "$got" == *verdict=egress_locked*domains=11* ]]'; [[ $fail == 0 ]] || { echo "$got"; tail -5 /var/log/squid/cache.log; exit 1; }

# 1. Through the proxy: a listed name, and nothing else.
for n in allowed.test:443 a.wide.test:443 b.a.wide.test:443 ALLOWED.test:443; do via $n; ok "$n through the proxy" '[[ "$got" == "200 HELLO" ]]'; done
# The sealed workers' door: the same list, and never the model provider.
via api.anthropic.com:443; ok "the model provider for amux itself" '[[ "$got" == "200 HELLO" ]]'
via allowed.test:443 3129; ok "a listed name through the sealed workers' door" '[[ "$got" == "200 HELLO" ]]'
GOOGLE="accounts.google.com oauth2.googleapis.com www.googleapis.com gmail.googleapis.com x.googleusercontent.com"
for n in $GOOGLE; do via $n:443; ok "$n for amux itself" '[[ "$got" == "200 HELLO" ]]'; done
fresh   # what is let through is counted above; from here every request is refused, and nothing may arrive
for n in $GOOGLE; do via $n:443 3129; ok "$n through the sealed workers' door" '[[ "$got" == 403* ]]'; done
for n in api.anthropic.com:443 API.anthropic.com:443 claude.ai:443 evil.test:443; do via $n 3129; ok "$n through the sealed workers' door" '[[ "$got" == 403* ]]'; done
for n in evil.test:443 evil.test.:443 notallowed.test:443 notallowed.test.:443 203.0.113.10 203.0.113.10.:443 allowed.test.evil.test:443 wide.testx:443 203.0.113.10:443 169.254.169.254:443 169.254.169.254:80 127.0.0.1:443 10.0.0.5:443 \
         "[::1]:443" "[::ffff:203.0.113.10]:443" 0xcb00710a:443 3405803786:443 allowed.test:80 allowed.test:8443 allowed.test:22 \
         "GET http://allowed.test/ HTTP/1.1" "GET http://169.254.169.254/latest/meta-data/ HTTP/1.1" "GET http://127.0.0.1:3128/squid-internal-mgr/info HTTP/1.1"; do
  via "$n"; ok "$n was not refused" '[[ "$got" == 403* ]]'
done
ok "a refused name was looked up, which tells its owner" '! grep -qE "evil|notallowed|testx" $T/asked'
for n in inside.test meta.test loop.test mixed.test; do via $n:443; ok "$n, a listed name with a private address, was not refused" '[[ "$got" == 403* ]]'; done
ok "a refused request reached something" '[[ ! -s $T/hits && ! -s $T/left ]]'
L=/var/log/squid/access.log
ok "a refusal is not in the log with who asked for what" 'grep -q "TCP_DENIED/403 CONNECT evil.test:443 agent=\"worker-7\"" $L && grep -qE "client=127.0.0.1:[0-9]+ TCP_DENIED/403 CONNECT meta.test:443" $L'

# 2. Around the proxy: nothing leaves, by any road.
fresh
for a in "198.51.100.77 443" "198.51.100.77 80" "198.51.100.77 22" "169.254.169.254 80" "169.254.169.254 443" "198.51.100.77 5000 udp" "198.51.100.77 53 udp" "198.51.100.77 443 udp" "169.254.169.123 123 udp"; do
  got=$(as amux $T/connect.py $a); ok "a worker straight to $a" '[[ "$got" == refused* ]]'
done
for a in "10.77.0.2 53 udp" "10.77.0.2 53"; do got=$(as amux $T/connect.py $a); ok "a worker asking the name server ($a)" '[[ "$got" == refused* ]]'; done
ok "a worker's name lookup" '! as amux -c "import socket; socket.getaddrinfo(\"secret-data.evil.test\", 443)" >/dev/null'
sleep 0.4; ok "a worker's packet left the machine, or its question did" '[[ ! -s $T/left && ! -s $T/asked ]]'
got=$(as amux $T/connect.py 127.0.0.1 9999); ok "a worker cannot reach this machine's own services" '[[ "$got" == "open HELLO" ]]'
got=$(as amux $T/connect.py 127.0.0.1 8890); ok "a worker reaches the sign-in door, which believes its caller" '[[ "$got" == refused* ]]'
got=$(as nobody $T/connect.py 127.0.0.1 8890); ok "an app with a user of its own reaches the sign-in door" '[[ "$got" == refused* ]]'
door_said() { iptables -vnxL ufw-before-output | awk '/AMUX DOOR/ {print $1}'; }
n=$(door_said); got="${n:-no such rule}"; ok "a refused caller at the sign-in door is not in the log" '[[ "${n:-0}" -ge 2 ]]'
got=$(as nobody $T/connect.py 127.0.0.1 9999); ok "and that user reaches nothing else on this machine" '[[ "$got" == open* ]]'
got=$(python3 $T/connect.py 127.0.0.1 8890 2>&1); ok "root, who checks it is up, cannot reach the sign-in door" '[[ "$got" == "open HELLO" ]]'
got=$(as caddy $T/connect.py 127.0.0.1 8890); ok "Caddy cannot reach the sign-in door" '[[ "$got" == "open HELLO" ]]'
sleep 0.3; got=$(door_said); ok "the log names a caller that was let in" '[[ "$got" == "$n" ]]'

# 3. Everyone else: only what they need.
leaves() { : > $T/left; as "$@" >/dev/null; sleep 0.3; }
leaves root $T/connect.py 198.51.100.77 443; ok "root cannot fetch updates" 'grep -q "tcp 198.51.100.77:443" $T/left'
leaves _apt $T/connect.py 198.51.100.77 80; ok "apt cannot reach its mirror" 'grep -q "tcp 198.51.100.77:80" $T/left'
leaves amux-door $T/connect.py 198.51.100.77 443; ok "the door cannot fetch AWS's keys" 'grep -q "tcp 198.51.100.77:443" $T/left'
leaves proxy $T/connect.py 198.51.100.77 443; ok "the proxy cannot get out" 'grep -q "tcp 198.51.100.77:443" $T/left'
leaves nobody $T/connect.py 169.254.169.123 123 udp; ok "the clock is unreachable" 'grep -q "udp 169.254.169.123:123" $T/left'
: > $T/asked; as nobody -c 'import socket; socket.getaddrinfo("allowed.test", 443)' >/dev/null; ok "names do not resolve for the system" 'grep -qx allowed.test $T/asked'
: > $T/left
for w in "root 198.51.100.77 22" "root 198.51.100.77 5000 udp" "nobody 198.51.100.77 443" "amux-door 198.51.100.77 80" "amux-door 169.254.169.254 443" "proxy 169.254.169.254 443" "proxy 198.51.100.77 80"; do
  read -r who rest <<< "$w"; as $who $T/connect.py $rest >/dev/null
done
got=$(as proxy $T/connect.py 10.0.0.5 443); ok "the proxy's user reached a private address" '[[ "$got" == refused* ]]'
sleep 0.4; got=$(cat $T/left); ok "something else got out" '[[ -z "$got" ]]'

# 3b. A customer's apps, each a user of its own: one may call amux, the other answers and calls nobody.
printf '# the apps\nshop-app 8824\nshop-web\n' > /etc/amux/app-users
got=$(as shop-web $T/connect.py 127.0.0.1 9999); ok "before its rule an app reaches another port, or this proves nothing" '[[ "$got" == "open HELLO" ]]'
got=$(as shop-web $T/connect.py ::1 9999); ok "the same over IPv6" '[[ "$got" == "open HELLO" ]]'
got=$(bash $SUT); ok "the lock with apps" '[[ $? == 0 && "$got" == *verdict=egress_locked*apps=2* ]]'
got=$(as shop-app $T/connect.py 127.0.0.1 8824); ok "the app cannot call amux" '[[ "$got" == "open HELLO" ]]'
fresh
for w in "shop-app 127.0.0.1 9999" "shop-app 127.0.0.1 3128" "shop-app 127.0.0.1 443" "shop-app 127.0.0.1 8890" "shop-app 10.77.0.2 8824" "shop-app ::1 8824" "shop-app ::1 9999" "shop-app 198.51.100.77 443" \
         "shop-app 169.254.169.254 80" "shop-app 10.77.0.2 53 udp" "shop-web 127.0.0.1 8824" "shop-web 127.0.0.1 9999" "shop-web 127.0.0.1 3128" "shop-web 127.0.0.1 8890" "shop-web ::1 8824" "shop-web ::1 9999" \
         "shop-web 198.51.100.77 443" "shop-web 10.77.0.2 53 udp"; do
  read -r who rest <<< "$w"; got=$(as $who $T/connect.py $rest); ok "$w" '[[ "$got" == refused* ]]'
done
sleep 0.4; got=$(cat $T/hits $T/left $T/asked); ok "an app reached something" '[[ -z "$got" ]]'
cat > $T/answer.py <<'PY'
import socket, sys
s = socket.socket(socket.AF_INET6 if ":" in sys.argv[1] else socket.AF_INET); s.bind((sys.argv[1], 8896)); s.listen(5); s.settimeout(15)
c, _ = s.accept(); c.sendall(b"HELLO"); c.close()
PY
for h in 127.0.0.1 ::1; do as shop-web $T/answer.py $h & sleep 1; got=$(as caddy $T/connect.py $h 8896); ok "an app cannot answer who calls it on $h" '[[ "$got" == "open HELLO" ]]'; wait $! 2>/dev/null; done
got=$(as amux $T/connect.py 127.0.0.1 9999); ok "the apps' rules changed what a worker may do" '[[ "$got" == "open HELLO" ]]'
for bad in 'nobody-here 8824' 'root 8824' 'amux 8824' 'shop-app 88x' 'shop-app 8824;x' 'shop-app -j'; do
  echo "$bad" > /etc/amux/app-users; got=$(bash $SUT); ok "'$bad' as an app" '[[ $? != 0 && "$got" == *verdict=egress_failed* ]]'
done
got=$(as shop-web $T/connect.py 127.0.0.1 9999); ok "a bad line took the apps' rules down" '[[ "$got" == refused* ]]'
printf 'shop-app 8824\nshop-web\n' > /etc/amux/app-users; bash $SUT >/dev/null

# 4. Again, a changed list, and a bad one.
was=$(iptables -S | sort); bash $SUT >/dev/null; ok "a second run changed the rules" '[[ "$(iptables -S | sort)" == "$was" && $(grep -c "amux-egress begin" /etc/ufw/before.rules) == 1 ]]'
printf 'a.wide.test\n*.wide.test\nwide.test\n' > /etc/amux/egress; got=$(bash $SUT); via a.wide.test:443; ok "one entry inside another" '[[ "$got" == "200 HELLO" ]]'
via allowed.test:443; ok "a name taken off the list still works" '[[ "$got" == 403* ]]'
for bad in com 10.0.0.1 '*' 'a b.test' 'x.test;y' '*.*.test' 'http://x.test'; do
  echo "$bad" > /etc/amux/egress; got=$(bash $SUT); ok "'$bad' as a domain" '[[ $? != 0 && "$got" == *verdict=egress_failed* ]]'
done
via a.wide.test:443; ok "a bad list took the working one down" '[[ "$got" == "200 HELLO" ]]'
: > /etc/amux/egress; bash $SUT >/dev/null; via a.wide.test:443; ok "an empty list lets something out" '[[ "$got" == 403* ]]'
fresh; as amux $T/connect.py 198.51.100.77 443 >/dev/null; sleep 0.3; ok "after all that a worker can leave" '[[ ! -s $T/left ]]'
mv /etc/amux/egress /etc/amux/was; got=$(bash $SUT); ok "a list that is gone was taken for a server without one" '[[ $? != 0 && "$got" == *verdict=egress_failed* ]]'
fresh; as amux $T/connect.py 198.51.100.77 443 >/dev/null; sleep 0.3; ok "a list that is gone let a worker leave" '[[ ! -s $T/left ]]'
cp /etc/ufw/before.rules $T/keep; sed -i '/amux-egress begin/,/amux-egress end/d' /etc/ufw/before.rules
bash $SUT; ok "a server that never had a list is left alone" '[[ $? == 0 ]]'
mkdir -p /home/amux/.amux; echo 'AMUX_CUSTOMER_ISOLATION=enforce' > /home/amux/.amux/server.env
got=$(bash $SUT); ok "sealed workers with no list" '[[ $? != 0 && "$got" == *"sealed workers"* ]]'
rm /home/amux/.amux/server.env; cp $T/keep /etc/ufw/before.rules; mv /etc/amux/was /etc/amux/egress
# Where the workers sign in to the model themselves, their door leads there, and Google stays amux's.
printf 'api.anthropic.com\naccounts.google.com\n' > /etc/amux/egress; echo 'AMUX_MODEL_RELAY=off' > /home/amux/.amux/server.env; bash $SUT >/dev/null
via api.anthropic.com:443 3129; ok "the model provider, with the relay off" '[[ "$got" == "200 HELLO" ]]'
via accounts.google.com:443 3129; ok "Google through the workers' door, with the relay off" '[[ "$got" == 403* ]]'
rm /home/amux/.amux/server.env; bash $SUT >/dev/null; via api.anthropic.com:443 3129; ok "the model provider, with the relay back on" '[[ "$got" == 403* ]]'
echo "$pass passed, $fail failed"; [[ $fail == 0 ]]
