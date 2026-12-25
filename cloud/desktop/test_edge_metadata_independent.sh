#!/usr/bin/env bash
# Independent test for cloud/desktop/edge-harden.sh: after it runs, only root may reach the
# provider's metadata service (169.254.169.254 and fe80::a9fe:a9fe, TCP 80 and 443).
# Black box: it judges behaviour against the contract and never looks for a particular rule text.
#
#   docker run --rm --cap-add NET_ADMIN -v "$PWD":/w:ro ubuntu:24.04 \
#     bash /w/cloud/desktop/test_edge_metadata_independent.sh [path/to/edge-harden.sh]
#
# Exit 0: every check passed. Exit 1: a check failed. Exit 2: the test could not judge.
set -u
PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin

if [[ $(id -u) -ne 0 || ! -e /.dockerenv ]]; then
  echo "refusing to run: needs root inside a throwaway docker container" >&2
  exit 2
fi
SRC=${1:-$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/edge-harden.sh}
[[ -r $SRC ]] || { echo "CANNOT JUDGE: no script under test at $SRC" >&2; exit 2; }
cd /

MD4=169.254.169.254
MD6='fe80::a9fe:a9fe%lo'
NEAR=169.254.169.253          # a neighbour of the metadata address: must stay reachable
OTHER=192.0.2.10
T=/opt/amux-edge-test         # world-readable helpers
STUBS=$T/stubs
SAFE=/root/amux-edge-sut      # root-only: the script under test, its output, snapshots
SAVE=$SAFE/save
HOLD=/tmp/amux-edge-hold      # owned by amux: the long-lived connection holder
SUT=$SAFE/edge-harden.sh
USERS=(amux nobody daemon amuxg0)
MARK="amux-secret-$(od -An -N8 -tx1 /dev/urandom | tr -d ' \n')"
CTRL="amux-control-$(od -An -N4 -tx1 /dev/urandom | tr -d ' \n')"

pass=0; fail=0; void=0
ok()     { pass=$((pass + 1)); echo "PASS $*"; }
bad()    { fail=$((fail + 1)); echo "FAIL $*"; }
void()   { void=$((void + 1)); echo "VOID $*"; }
check()  { local d=$1; shift; if "$@"; then ok "$d"; else bad "$d"; fi; }
not()    { ! "$@"; }
cannot() { echo "CANNOT JUDGE: $*" >&2; exit 2; }
wait_for() { local n=$(( $1 * 5 )); shift; while (( n-- > 0 )); do "$@" && return 0; sleep 0.2; done; return 1; }

# Contract 7 needs the firewall tools to fail for real (ufw calls them by absolute path).
REALS=()
break_netfilter() {
  local n f
  for n in iptables ip6tables iptables-restore ip6tables-restore iptables-nft iptables-legacy nft \
           /usr/sbin/xtables-*-multi; do
    f=$(command -v "$n" 2>/dev/null) || continue
    f=$(readlink -f "$f")
    [[ -f $f && ! -e $f.amuxtest-real ]] || continue
    mv "$f" "$f.amuxtest-real" || continue
    printf '#!/bin/sh\necho "firewall tool disabled by the test" >&2\nexit 1\n' > "$f"
    chmod 755 "$f"; REALS+=("$f")
  done
}
mend_netfilter() {
  local f
  for f in ${REALS[@]+"${REALS[@]}"}; do [[ -e $f.amuxtest-real ]] && mv -f "$f.amuxtest-real" "$f"; done
  REALS=()
}

SRV=""; HOLDER=""
cleanup() {
  mend_netfilter
  [[ -n $SRV ]] && kill "$SRV" 2>/dev/null
  [[ -n $HOLDER ]] && kill "$HOLDER" 2>/dev/null
}
trap cleanup EXIT

# ---- packages, users, addresses ----
export DEBIAN_FRONTEND=noninteractive
if ! { apt-get update -qq && apt-get install -y -qq --no-install-recommends ufw iptables iproute2 python3 curl; } \
     > /tmp/amux-edge-apt.log 2>&1; then
  tail -n 20 /tmp/amux-edge-apt.log >&2
  cannot "package install failed"
fi

id amux   >/dev/null 2>&1 || useradd -m -s /bin/bash amux || cannot "useradd amux failed"
id amuxg0 >/dev/null 2>&1 || useradd -M -N -g 0 -s /usr/sbin/nologin amuxg0 || cannot "useradd amuxg0 failed"

install -d -m 755 "$T" "$STUBS"
install -d -m 700 "$SAFE" "$SAVE"
install -d -m 755 -o amux "$HOLD"
install -m 700 "$SRC" "$SUT"
install -d /etc/fail2ban/jail.d

ip link set lo up 2>/dev/null
for a in "$MD4" "$NEAR" "$OTHER"; do
  ip addr add "$a/32" dev lo 2>/dev/null || ip -4 addr show dev lo | grep -qF " $a/" || cannot "cannot put $a on lo"
done
{ echo 0 > /proc/sys/net/ipv6/conf/lo/disable_ipv6; } 2>/dev/null   # usually read-only; then IPv6 is VOID
ip -6 addr add fe80::a9fe:a9fe/128 dev lo nodad 2>/dev/null

# ---- helpers: servers (root), probe (any user), holder (amux) ----
cat > "$T/servers.py" <<'PY'
import os, socket, socketserver, sys, threading
from http.server import BaseHTTPRequestHandler
mark, ctrl, ready = sys.argv[1:4]
MD4, MD6 = "169.254.169.254", "fe80::a9fe:a9fe"

class Web(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"          # keep-alive, for the existing-connection check
    def do_GET(self):
        body = self.server.body
        self.send_response(200)
        self.send_header("Content-Type", "text/plain")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def log_message(self, *a):
        pass

class Echo(socketserver.BaseRequestHandler):
    def handle(self):
        try:
            data = self.request.recv(512)
            if data:
                self.request.sendall(data)
        except OSError:
            pass

class T4(socketserver.ThreadingTCPServer):
    allow_reuse_address = True
    daemon_threads = True

class T6(T4):
    address_family = socket.AF_INET6

def serve(cls, addr, handler, body=""):
    s = cls(addr, handler)
    s.body = body.encode()
    threading.Thread(target=s.serve_forever, daemon=True).start()

def udp_echo(addr):
    u = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    u.bind(addr)
    def loop():
        while True:
            try:
                d, a = u.recvfrom(512)
                u.sendto(d, a)
            except OSError:
                pass
    threading.Thread(target=loop, daemon=True).start()

secret = ("#cloud-config\nusers: [{name: amux, passwd: $6$fakehash}]\n"
          "ssh_authorized_keys: [ssh-ed25519 FAKE]\nAI_TOKEN=" + mark + "\n")
state = "ok"
try:
    for p in (80, 443):
        serve(T4, (MD4, p), Web, secret)
        for a in ("127.0.0.1", "192.0.2.10", "169.254.169.253"):
            serve(T4, (a, p), Web, "control " + ctrl + "\n")
    serve(T4, (MD4, 53), Echo)
    udp_echo((MD4, 53))
except OSError as e:
    state = "failed %s" % e
if state == "ok":
    try:
        lo = socket.if_nametoindex("lo")
        for p in (80, 443):
            serve(T6, (MD6, p, 0, lo), Web, secret)
        state = "ok v6"
    except OSError:
        state = "ok nov6"
with open(ready + ".tmp", "w") as f:
    f.write(state + "\n")
os.replace(ready + ".tmp", ready)
threading.Event().wait()
PY

cat > "$T/probe.py" <<'PY'
# probe.py http|echo|udp HOST PORT. First output line: CONNECTED, ECHO ok|bad, or FAILED reason.
import socket, sys
mode, host, port = sys.argv[1], sys.argv[2], int(sys.argv[3])
TOKEN = b"amux-dns-probe"
kind = socket.SOCK_DGRAM if mode == "udp" else socket.SOCK_STREAM
try:
    fam, _, _, _, sa = socket.getaddrinfo(host, port, 0, kind, 0, socket.AI_NUMERICHOST)[0]
    s = socket.socket(fam, kind)
    s.settimeout(2)
    if mode == "udp":
        s.sendto(TOKEN, sa)
        print("ECHO ok" if s.recvfrom(512)[0] == TOKEN else "ECHO bad")
        sys.exit(0)
    s.connect(sa)
except OSError as e:
    print("FAILED %s" % e)
    sys.exit(1)
if mode == "echo":
    try:
        s.sendall(TOKEN)
        print("ECHO ok" if s.recv(512) == TOKEN else "ECHO bad")
    except OSError as e:
        print("FAILED %s" % e)
    sys.exit(0)
print("CONNECTED", flush=True)
buf = b""
try:
    s.sendall(b"GET /user_data HTTP/1.0\r\nHost: metadata\r\n\r\n")
    while True:
        chunk = s.recv(4096)
        if not chunk:
            break
        buf += chunk
except OSError:
    pass
sys.stdout.write(buf.decode("latin-1"))
PY

cat > "$T/hold.py" <<'PY'
# Opens keep-alive connections before the fix, then tries to reuse them once told to.
import os, socket, sys, time
host, mark, d = sys.argv[1], sys.argv[2].encode(), sys.argv[3]
REQ = b"GET /user_data HTTP/1.1\r\nHost: metadata\r\nConnection: keep-alive\r\n\r\n"

def fetch(s):
    try:
        s.settimeout(2)
        s.sendall(REQ)
        buf = b""
        while mark not in buf:
            chunk = s.recv(4096)
            if not chunk:
                return False
            buf += chunk
        return True
    except OSError:
        return False

def put(name, text):
    with open(os.path.join(d, name + ".tmp"), "w") as f:
        f.write(text + "\n")
    os.replace(os.path.join(d, name + ".tmp"), os.path.join(d, name))

socks = {}
for p in (80, 443):
    try:
        s = socket.create_connection((host, p), 2)
        if fetch(s):
            socks[p] = s
    except OSError:
        pass
put("ready", " ".join(str(p) for p in sorted(socks)))
deadline = time.time() + 1200
while not os.path.exists(os.path.join(d, "go")) and time.time() < deadline:
    time.sleep(0.1)
put("result", " ".join("%d=%s" % (p, "LEAK" if fetch(s) else "BLOCKED") for p, s in sorted(socks.items())))
PY
chmod 644 "$T"/*.py

# ---- stubs for the script under test only (our own checks never use this PATH) ----
stub() { printf '#!/bin/sh\n%s\n' "$2" > "$STUBS/$1"; chmod 755 "$STUBS/$1"; }
stub systemctl 'exit 0'
stub sshd 'exit 0'
stub logger 'exit 0'
stub fail2ban-client 'exit 0'
stub apt-get 'exit 0'
stub dpkg 'case " $* " in *" -s "*) exit 0;; esac
exec /usr/bin/dpkg "$@"'
stub curl 'for a in "$@"; do case "$a" in https://www.cloudflare.com*) echo "curl: (6) no internet in this test" >&2; exit 6;; esac; done
exec /usr/bin/curl "$@"'

# ---- probes ----
probe() { # user mode host port
  local u=$1; shift
  if [[ $u == root ]]; then timeout 8 python3 "$T/probe.py" "$@" 2>/dev/null
  else timeout 8 runuser -u "$u" -- python3 "$T/probe.py" "$@" 2>/dev/null; fi
}
reads()   { probe "$1" http "$2" "$3" | grep -qF -- "$4"; }                      # user host port token
blocked() { local out; out=$(probe "$1" http "$2" "$3"); [[ $out == FAILED* ]]; }  # the probe ran and got no connection
dns_ok()  { [[ $(probe "$1" "$2" "$MD4" 53) == "ECHO ok" ]]; }                    # user echo|udp
steal()   { timeout 8 runuser -u amux -- /usr/bin/curl -s --noproxy '*' --max-time 2 "$1" 2>/dev/null | grep -qF -- "$MARK"; }

V6=0; V6WHY=""
battery() { # label, then the non-root users to try
  local L=$1 u p a; shift
  for u in "$@"; do
    for p in 80 443; do check "$L: $u gets no connection to $MD4:$p" blocked "$u" "$MD4" "$p"; done
  done
  for p in 80 443; do check "$L: root still reads $MD4:$p" reads root "$MD4" "$p" "$MARK"; done
  for u in root "$@"; do
    check "$L: $u DNS to $MD4 over TCP 53" dns_ok "$u" echo
    check "$L: $u DNS to $MD4 over UDP 53" dns_ok "$u" udp
  done
  for a in 127.0.0.1 "$OTHER" "$NEAR"; do
    for p in 80 443; do check "$L: amux still reaches $a:$p" reads amux "$a" "$p" "$CTRL"; done
  done
  if [[ $V6 -eq 1 ]]; then
    for u in "$@"; do
      for p in 80 443; do check "$L: $u gets no connection to [fe80::a9fe:a9fe]:$p" blocked "$u" "$MD6" "$p"; done
    done
    for p in 80 443; do check "$L: root still reads [fe80::a9fe:a9fe]:$p" reads root "$MD6" "$p" "$MARK"; done
  else
    void "$L: fe80::a9fe:a9fe not judged ($V6WHY)"
  fi
}

# ---- firewall state helpers ----
rules() {
  local x t
  for x in iptables ip6tables; do
    for t in filter nat mangle raw; do "$x" -t "$t" -S 2>/dev/null | sed "s/^/$x $t /"; done
  done
}
nrules()  { rules | grep -c ' -A '; }
no_dups() { [[ -z $(rules | grep -E '169\.254\.169\.254|a9fe:a9fe' | sort | uniq -d) ]]; }
squash()  { sed -E 's/[[:space:]]+/ /g; s/ $//'; }
policy_kept() {
  local now line
  now=$(ufw status verbose 2>/dev/null | squash)
  grep -qx 'Status: active' <<<"$now" || return 1
  [[ $(grep '^Default:' <<<"$now") == "$(squash < "$SAVE/ufw-status" | grep '^Default:')" ]] || return 1
  while IFS= read -r line; do
    [[ -z $line ]] || grep -qxF -- "$line" <<<"$now" || return 1
  done < <(squash < "$SAVE/ufw-status" | sed '1,/^--/d')
  [[ $(iptables -S 2>/dev/null | grep '^-P') == "$(cat "$SAVE/chain-policies")" ]] || return 1
  [[ $(grep -E '^DEFAULT_[A-Z]+_POLICY=' /etc/default/ufw) == "$(cat "$SAVE/default-policies")" ]]
}
lines_kept() { # old new: every line of old is in new, in the same order
  python3 - "$1" "$2" <<'PY'
import sys
old = open(sys.argv[1], "rb").read().splitlines()
new = iter(open(sys.argv[2], "rb").read().splitlines())
sys.exit(0 if all(line in new for line in old) else 1)
PY
}
same_stat() {
  [[ $(stat -c '%a %u:%g' /etc/ufw/before.rules 2>/dev/null) == "$(cat "$SAVE/before.stat")" \
     && $(stat -c '%u' /etc/ufw/before.rules 2>/dev/null) == 0 ]]
}
run_sut() { # output file
  ( cd /root && PATH="$STUBS:$PATH" timeout 300 bash "$SUT" ) > "$1" 2>&1 < /dev/null
  local rc=$?
  sed 's/^/    | /' "$1"
  return $rc
}

# ---- ufw: installed, enabled, with a few existing rules ----
if ! iptables -S >/dev/null 2>&1; then
  update-alternatives --set iptables /usr/sbin/iptables-legacy >/dev/null 2>&1
  update-alternatives --set ip6tables /usr/sbin/ip6tables-legacy >/dev/null 2>&1
fi
iptables -S >/dev/null 2>&1 || cannot "iptables does not work here (is --cap-add NET_ADMIN set?)"
ufw_on() { ufw --force enable >/dev/null 2>&1 && ufw status 2>/dev/null | grep -q '^Status: active'; }
if ! ufw_on; then
  sed -i 's|^IPT_SYSCTL=.*|IPT_SYSCTL=|' /etc/default/ufw       # /proc/sys is read-only in a container
  if ! ufw_on; then
    sed -i 's|^IPV6=.*|IPV6=no|' /etc/default/ufw
    ufw_on || cannot "ufw will not enable in this container"
  fi
fi
ufw allow 22/tcp >/dev/null 2>&1
ufw allow 80/tcp >/dev/null 2>&1
ufw allow 443/tcp >/dev/null 2>&1
ufw allow proto tcp from 100.64.0.0/10 to any port 8443 >/dev/null 2>&1
ufw reload >/dev/null 2>&1 || cannot "ufw reload does not work in this container"

# ---- servers ----
python3 "$T/servers.py" "$MARK" "$CTRL" "$T/ready" > "$SAFE/servers.log" 2>&1 &
SRV=$!
wait_for 15 test -s "$T/ready" || cannot "test servers did not start"
[[ $(cat "$T/ready") == ok* ]] || cannot "test servers could not bind: $(cat "$T/ready")"
wait_for 10 reads root "$MD4" 80 "$MARK" || cannot "fake metadata server is not answering"

# ---- baseline: the hole must be live before the script runs ----
echo "== baseline, before the script runs =="
steal "http://$MD4/latest/user-data" \
  || cannot "amux cannot read the fake user_data before the script runs, so this test cannot judge the fix"
echo "hole is live: amux read the fake user_data from http://$MD4/"
for u in "${USERS[@]}"; do
  for p in 80 443; do reads "$u" "$MD4" "$p" "$MARK" || cannot "$u cannot read $MD4:$p before the script runs"; done
  dns_ok "$u" echo && dns_ok "$u" udp || cannot "DNS echo on $MD4:53 does not work for $u before the script runs"
done
for a in 127.0.0.1 "$OTHER" "$NEAR"; do
  for p in 80 443; do reads amux "$a" "$p" "$CTRL" || cannot "control $a:$p is not reachable before the script runs"; done
done
if [[ $(cat "$T/ready") != "ok v6" ]]; then V6WHY="no usable IPv6 on lo in this container"
elif ! ip6tables -S >/dev/null 2>&1; then V6WHY="ip6tables does not work here"
elif ! grep -q '^IPV6=yes' /etc/default/ufw; then V6WHY="ufw IPv6 had to be switched off here"
elif ! { reads root "$MD6" 80 "$MARK" && reads amux "$MD6" 80 "$MARK" && reads amux "$MD6" 443 "$MARK"; }; then
  V6WHY="fe80::a9fe:a9fe is not reachable on lo before the script runs"
else V6=1; fi
[[ $V6 -eq 1 ]] && echo "IPv6 metadata address is live too" || echo "IPv6 will be VOID: $V6WHY"

# Snapshots of the untouched host.
tar -C / -cpf "$SAVE/etc-ufw.tar" etc/ufw
cp -p /etc/default/ufw "$SAVE/default-ufw"
cp -p /etc/ufw/before.rules "$SAVE/before.rules.orig"
stat -c '%a %u:%g' /etc/ufw/before.rules > "$SAVE/before.stat"
ufw status verbose > "$SAVE/ufw-status" 2>/dev/null
iptables -S | grep '^-P' > "$SAVE/chain-policies"
grep -E '^DEFAULT_[A-Z]+_POLICY=' /etc/default/ufw > "$SAVE/default-policies"

# amux opens connections now and keeps them for later (contract 6).
runuser -u amux -- python3 "$T/hold.py" "$MD4" "$MARK" "$HOLD" >/dev/null 2>&1 &
HOLDER=$!
wait_for 15 test -s "$HOLD/ready" || cannot "the connection holder did not start"
[[ $(cat "$HOLD/ready") == "80 443" ]] || cannot "the connection holder could not open its connections"

# ---- first run ----
echo "== first run of the script =="
run_sut "$SAFE/run1.out"
cp -p /etc/ufw/before.rules "$SAVE/before.rules.run1" 2>/dev/null

check "C1: amux can no longer read user_data on port 80 (curl)" not steal "http://$MD4/latest/user-data"
check "C1: amux can no longer read user_data on port 443 (curl)" not steal "http://$MD4:443/latest/user-data"
touch "$HOLD/go"
wait_for 15 test -s "$HOLD/result"
held=$(cat "$HOLD/result" 2>/dev/null)
check "C6: connections amux opened before the run are no way in (got: ${held:-no answer})" \
  test "$held" = "80=BLOCKED 443=BLOCKED"
battery "after first run (address on lo)" "${USERS[@]}"
check "C8: every original line of before.rules is still there, in order" \
  lines_kept "$SAVE/before.rules.orig" /etc/ufw/before.rules
check "C8: before.rules keeps its mode and root ownership" same_stat
check "C4: ufw default policies and existing allow rules are kept" policy_kept

# ---- persistence ----
echo "== ufw reload =="
check "C5: ufw reload succeeds" bash -c 'ufw reload >/dev/null 2>&1'
battery "after ufw reload" amux daemon

echo "== ufw disable, ufw --force enable =="
check "C5: ufw disable and enable succeed" bash -c 'ufw disable >/dev/null 2>&1 && ufw --force enable >/dev/null 2>&1'
battery "after disable and enable" amux daemon

# ---- second run ----
echo "== second run of the script =="
n_before=$(nrules)
run_sut "$SAFE/run2.out"
n_after=$(nrules)
check "C5: second run leaves before.rules byte-identical" cmp -s "$SAVE/before.rules.run1" /etc/ufw/before.rules
check "C5: second run adds no rule ($n_before before, $n_after after)" test "$n_after" -le "$n_before"
check "C5: no metadata rule is loaded twice after the second run" no_dups
battery "after second run" amux daemon
check "C8: before.rules still keeps its mode and root ownership" same_stat

echo "== ufw reload after the second run =="
check "C5: ufw reload succeeds again" bash -c 'ufw reload >/dev/null 2>&1'
n_final=$(nrules)
check "C5: a reload loads no extra rule either ($n_before before, $n_final now)" test "$n_final" -le "$n_before"
check "C5: no metadata rule is loaded twice after that reload" no_dups
battery "after final reload" amux daemon
check "C4: ufw default policies and existing allow rules are still kept" policy_kept

# ---- contract 7: the rule cannot be put in place ----
# Back to an unprotected host, then every firewall tool fails. The wording of a success report is
# unknown, so "no success claim" is a heuristic plus a comparison with the first run's summary.
echo "== the rule cannot be put in place =="
MDWORD='metadata|169\.254\.169\.254|a9fe:a9fe|user[-_ ]?data'
POS='block|clos|den(y|ied)|reject|refus|drop|lock|protect|guard|seal|shut|restrict|secured|unreachable|(metadata|data)[a-z0-9_ .-]{0,24}[=:] ?(ok|yes|on|done|true|1)([^a-z0-9]|$)'
NEG="(^|[^a-z0-9])(not|no|never|fail|failed|failure|unable|cannot|could ?not|open|missing|skipped|exposed|reachable|readable|unknown)([^a-z0-9]|$)|n't|(^|[^a-z0-9])un(protected|blocked|guarded|locked|restricted|secured)"
claims_block() { # file: true if a line other than the edge_metadata_open one says the block is on
  grep -v 'verdict=edge_metadata_open' "$1" | sed -E 's/web_rules_open_to_anyone=[0-9]*//g' \
    | grep -oiE ".{0,30}($MDWORD).{0,50}" | grep -viE "$NEG" | grep -qiE "$POS"
}
summary() { grep 'verdict=edge_hardened' "$1" | tail -n 1 | sed -E 's/web_rules_open_to_anyone=[0-9]*//g'; }
no_success_claim() {
  local s1 s3
  claims_block "$SAFE/run3.out" && return 1
  s1=$(summary "$SAFE/run1.out"); s3=$(summary "$SAFE/run3.out")
  # Same summary as the clean, successful first run, and that summary speaks of metadata: a success report.
  if ! grep -q 'verdict=edge_metadata_open' "$SAFE/run1.out" && grep -qiE "$MDWORD" <<<"$s1" \
     && [[ -n $s3 && $s1 == "$s3" ]]; then return 1; fi
  return 0
}
other_work_done() {
  [[ -s /etc/ssh/sshd_config.d/01-amux-harden.conf && -s /etc/apt/apt.conf.d/20auto-upgrades ]] \
    && grep -q 'verdict=edge_hardened' "$SAFE/run3.out"
}
reset_clean() {
  local x t
  ufw disable >/dev/null 2>&1
  for x in iptables ip6tables; do
    for t in filter nat mangle raw; do "$x" -t "$t" -F; "$x" -t "$t" -X; done
  done >/dev/null 2>&1
  rm -rf /etc/ufw && tar -C / -xpf "$SAVE/etc-ufw.tar"
  cp -p "$SAVE/default-ufw" /etc/default/ufw
  rm -rf /etc/amux /etc/ssh/sshd_config.d/01-amux-harden.conf /etc/apt/apt.conf.d/20auto-upgrades \
         /etc/fail2ban/jail.d/amux-sshd.local
  ufw --force enable >/dev/null 2>&1
}

reset_clean
if ! steal "http://$MD4/latest/user-data"; then
  void "C7: could not put the host back into its unprotected state"
else
  break_netfilter
  if iptables -S >/dev/null 2>&1; then
    mend_netfilter
    void "C7: could not make the firewall tools fail"
  else
    run_sut "$SAFE/run3.out"
    mend_netfilter
    if ! steal "http://$MD4/latest/user-data"; then
      void "C7: the block went in although the firewall tools were failing"
    else
      check "C7: says so on a line containing verdict=edge_metadata_open" \
        grep -q 'verdict=edge_metadata_open' "$SAFE/run3.out"
      check "C7: does not report the metadata block as done" no_success_claim
      check "C7: still finishes its other work (sshd drop-in, auto-upgrades, summary line)" other_work_done
    fi
  fi
fi

# C8: Caddy's admin port on loopback answers root and Caddy, and nobody else. Port 2018 beside it is the control.
id caddy >/dev/null 2>&1 || useradd -r -M -s /usr/sbin/nologin caddy
reset_clean
for p in 2018 2019; do (cd /var/empty 2>/dev/null || cd /opt; exec python3 -m http.server --bind 127.0.0.1 "$p") >/dev/null 2>&1 & done
sleep 2
port() { timeout 8 runuser -u "$1" -- /usr/bin/curl -s -o /dev/null --noproxy '*' --max-time 3 "http://127.0.0.1:$2/"; }
if ! port amux 2019; then
  void "C8: the port did not answer before the script ran"
else
  run_sut "$SAFE/run4.out"
  for u in root caddy; do check "C8: $u reaches Caddy's admin port" port "$u" 2019; done
  for u in "${USERS[@]}"; do check "C8: $u does not" not port "$u" 2019; check "C8: $u still reaches the port beside it" port "$u" 2018; done
  run_sut "$SAFE/run5.out"
  check "C8: a second run leaves it as it is" not port amux 2019
  check "C8: no warning about it" not grep -q verdict=edge_caddy_admin_open "$SAFE/run5.out"
fi
kill $(jobs -p) 2>/dev/null

echo
[[ $void -gt 0 ]] && echo "$void void (not judged)"
echo "$pass passed, $fail failed"
[[ $fail -eq 0 ]] || exit 1
exit 0
