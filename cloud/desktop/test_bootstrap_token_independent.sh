#!/usr/bin/env bash
# Independent security test for cloud/desktop/bootstrap.sh: invite tokens and curl config lines.
# Usage: bash cloud/desktop/test_bootstrap_token_independent.sh [path to bootstrap.sh]
# Runs as an ordinary user. Talks only to a throwaway python3 server on 127.0.0.1.
# Never runs bootstrap.sh itself and never contacts port 8824.
set -u

HERE=$(cd "$(dirname "$0")" && pwd)
SRC=${1:-$HERE/bootstrap.sh}
case "$SRC" in /*) ;; *) SRC="$PWD/$SRC" ;; esac

PASS=0; FAIL=0; LIVE=0; VOID=0
T=""; SERVER_PID=""

pass() { PASS=$((PASS + 1)); printf 'PASS  %s\n' "$1"; }
fail() { FAIL=$((FAIL + 1)); printf 'FAIL  %s\n' "$1"; [ -z "${2:-}" ] || printf '        why:%s\n' "$2"; }
verdict() { if [ -z "$2" ]; then pass "$1"; else fail "$1" "$2"; fi; }
summary() {
  printf 'plants: %d live, %d void\n' "$LIVE" "$VOID"
  printf '%d passed, %d failed\n' "$PASS" "$FAIL"
  [ "$FAIL" -eq 0 ] || exit 1
  exit 0
}
die() { fail "harness: $1" "${2:-}"; summary; }

cleanup() {
  if [ -n "$SERVER_PID" ]; then kill "$SERVER_PID" 2>/dev/null; wait "$SERVER_PID" 2>/dev/null; fi
  [ -z "$T" ] || rm -rf "$T"
}
trap cleanup EXIT
trap 'exit 130' INT TERM HUP

[ -r "$SRC" ] || die "cannot read $SRC"
PY=$(command -v python3 || true)
REAL_CURL=$(command -v curl || true)   # found before any PATH change
[ -n "$PY" ] || die "python3 not found"
case "$REAL_CURL" in /*) ;; *) die "curl not found" ;; esac

# One scratch folder for everything. Its path must be free of blanks (it goes into unquoted config lines).
base=${TMPDIR:-/tmp}; base=${base%/}
T=$(mktemp -d "$base/amuxtok.XXXXXX") || exit 1
case "$T" in *[[:space:]]*) rm -rf "$T"; T=$(mktemp -d /tmp/amuxtok.XXXXXX) || exit 1 ;; esac
mkdir -p "$T/bin" "$T/home" "$T/secret" "$T/cwd" "$T/drop" "$T/answers"
mkdir -p "$T/home/.amux"; printf 'FRONTDOOR-%s\n' "$$" > "$T/home/.amux/front-door-owner"   # read by member_token

# No proxy and no personal .curlrc may steer the real curl.
unset http_proxy HTTP_PROXY https_proxy HTTPS_PROXY all_proxy ALL_PROXY no_proxy NO_PROXY
: > "$T/home/.curlrc"
export CURL_HOME="$T/home"

MEMBERS="$T/members"
export AMUX_T_DIR="$T" AMUX_T_PY="$PY" AMUX_T_REAL_CURL="$REAL_CURL" AMUX_T_BASH="$BASH"
export AMUX_T_MEMBERS="$MEMBERS" AMUX_T_CANARY="AMUX-CANARY-$$-$RANDOM$RANDOM"
SECRET="$T/secret/host.key"
printf '%s\n' "$AMUX_T_CANARY" > "$SECRET"

# ---- helper: function extraction, address rewrite, curl wrapper, reference (unfixed) line format ----
cat > "$T/h.py" <<'PYEOF'
import json, os, re, subprocess, sys

def rw(b):
    # Only the literal address the code under test uses is rewritten. Every other byte passes through.
    port = os.environ["AMUX_T_PORT"].encode()
    b = re.sub(rb"https://127\.0\.0\.1:8824(?![0-9])", b"http://127.0.0.1:" + port, b)
    return re.sub(rb"(?<![0-9.])127\.0\.0\.1:8824(?![0-9])", b"127.0.0.1:" + port, b)

def wrap(argv):
    tdir = os.environ["AMUX_T_DIR"]
    args = [rw(os.fsencode(a)) for a in argv]
    try:
        data = b"" if os.isatty(0) else rw(sys.stdin.buffer.read())
    except OSError:
        data = b""
    seen = [data]
    # A config named as a file instead of stdin gets the same rewrite, in a scratch copy.
    for i in range(1, len(args)):
        if args[i] in (b"-", b"/dev/stdin"):
            continue
        if args[i - 1] == b"--config" or re.match(rb"-[A-Za-z0-9#]*K$", args[i - 1]):
            try:
                with open(args[i], "rb") as f:
                    body = rw(f.read())
            except OSError:
                continue
            copy = os.path.join(tdir, "cfg.%d.%d" % (os.getpid(), i))
            with open(copy, "wb") as f:
                f.write(body)
            args[i] = os.fsencode(copy)
            seen.append(body)
    # Last line of defence: nothing aimed at :8824 ever reaches the real curl.
    if any(re.search(rb":8824(?![0-9])", x) for x in args + seen):
        with open(os.path.join(tdir, "guard.log"), "a") as f:
            f.write("refused a curl call still aimed at :8824\n")
        sys.exit(97)
    r = subprocess.run([os.environ["AMUX_T_REAL_CURL"]] + args, input=data)
    sys.exit(r.returncode if r.returncode >= 0 else 128 - r.returncode)

def extract(src, name):
    lines = open(src, encoding="utf-8", errors="surrogateescape").read().split("\n")
    pat = re.compile(r"^\s*(function\s+)?" + re.escape(name) + r"\s*\(\)")
    out = None
    for i, line in enumerate(lines):
        if not pat.match(line):
            continue
        one = (line + "\n").encode("utf-8", "surrogateescape")
        bash = os.environ.get("AMUX_T_BASH", "bash")
        if subprocess.run([bash, "-n"], input=one, stderr=subprocess.DEVNULL).returncode == 0:
            out = [line]                      # complete one-line function
        else:
            for j in range(i + 1, len(lines)):
                if lines[j] == "}":           # block ends at a line that is exactly }
                    out = lines[i:j + 1]
                    break
        break
    if not out:
        sys.exit(1)
    sys.stdout.buffer.write(("\n".join(out) + "\n").encode("utf-8", "surrogateescape"))

def oldline(name, value):
    # The config line exactly as the code BEFORE the fix built it.
    v = os.fsencode(value).replace(b"\\", b"\\\\").replace(b'"', b'\\"')
    sys.stdout.buffer.write(os.fsencode(name) + b' = "' + v + b'"\n')

cmd, a = sys.argv[1], sys.argv[2:]
if cmd == "wrap":
    wrap(a)
elif cmd == "rewrite":
    sys.stdout.buffer.write(rw(sys.stdin.buffer.read()))
elif cmd == "extract":
    extract(a[0], a[1])
elif cmd == "oldline":
    oldline(a[0], a[1])
elif cmd == "json":
    with open(a[0], "w") as f:
        json.dump({a[1]: a[2]}, f)
PYEOF

# ---- test server: records every request, answers from files under answers/ ----
cat > "$T/server.py" <<'PYEOF'
import http.server, os, socketserver, sys, threading

T = sys.argv[1]
ANS = os.path.join(T, "answers")
CANARY = os.environ.get("AMUX_T_CANARY", "").encode()
LOCK = threading.Lock()

def answer(name, default):
    try:
        with open(os.path.join(ANS, name), "rb") as f:
            return f.read()
    except OSError:
        return default

def flat(s):
    return "".join(c if (" " <= c and c != "\x7f") else "?" for c in s)

class H(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    timeout = 5

    def log_message(self, *a):
        pass

    def read_body(self):
        if "chunked" in (self.headers.get("Transfer-Encoding") or "").lower():
            out = b""
            while True:
                try:
                    n = int(self.rfile.readline().split(b";")[0].strip() or b"0", 16)
                except ValueError:
                    break
                if n == 0:
                    while self.rfile.readline() not in (b"\r\n", b"\n", b""):
                        pass
                    break
                out += self.rfile.read(n)
                self.rfile.readline()
            return out
        try:
            n = int(self.headers.get("Content-Length") or 0)
        except ValueError:
            n = 0
        return self.rfile.read(n) if n > 0 else b""

    def serve(self):
        body = self.read_body()
        cookie = self.headers.get("Cookie") or ""
        extra = []
        if self.path == "/api/org/invites":
            out = answer("invite.json", b"{}")
            with open(os.path.join(T, "body_invites"), "wb") as f:
                f.write(body)
        elif self.path == "/api/identity":
            want = answer("identity.cookie", None)   # absent: say the same thing to everybody
            if want is None or cookie == want.decode("latin-1"):
                out = answer("identity.json", b"{}")
            else:
                out = answer("identity_else.json", b'{"is_local_member": false}')
        else:
            out = answer("other.txt", b"amux test server\n")
            extra = [("Set-Cookie", "amuxprobe=1; Path=/")]
        if body:
            with open(os.path.join(T, "body_last"), "wb") as f:
                f.write(body)
        # method, path, body length, canary seen in body, Cookie. Written before the answer goes out.
        with LOCK:
            with open(os.path.join(T, "requests.log"), "a", encoding="latin-1") as f:
                f.write("%s\t%s\t%d\t%d\t%s\n" % (self.command, flat(self.path), len(body),
                        1 if CANARY and CANARY in body else 0, flat(cookie)))
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(out)))
        self.send_header("Connection", "close")
        for k, v in extra:
            self.send_header(k, v)
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(out)
        self.close_connection = True
        try:                                   # drain leftovers so the close is clean
            self.connection.setblocking(False)
            while self.connection.recv(65536):
                pass
        except OSError:
            pass

    do_GET = do_POST = do_PUT = do_HEAD = do_DELETE = serve

class S(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True

srv = S(("127.0.0.1", 0), H)
tmp = os.path.join(T, "port.tmp")
with open(tmp, "w") as f:
    f.write(str(srv.server_address[1]))
os.replace(tmp, os.path.join(T, "port"))
srv.serve_forever()
PYEOF

# ---- curl wrapper, first on the child's PATH ----
cat > "$T/bin/curl" <<'SHEOF'
#!/bin/sh
exec "$AMUX_T_PY" "$AMUX_T_DIR/h.py" wrap "$@"
SHEOF
chmod +x "$T/bin/curl"

# ---- child shell that sources the three functions ----
cat > "$T/child.sh" <<'SHEOF'
set -euo pipefail
[ "$(command -v curl)" = "$AMUX_T_DIR/bin/curl" ] || { echo "curl wrapper is not first on PATH" >&2; exit 99; }
log() { printf 'log: %s\n' "$*" >&2; }
chown() { :; }
as_user() { "$@"; }   # the test already runs as an ordinary user
HOME_DIR=$AMUX_T_DIR/home   # holds .amux/front-door-owner, the owner proof the server mints
MEMBERS=$AMUX_T_MEMBERS
. "$AMUX_T_DIR/fns.sh"
mode=$1; shift
case "$mode" in
  line)  curl_line "$@" ;;
  ok)    member_ok "$@" ;;
  token) rc=0; out=$(member_token "$@") || rc=$?; printf '%s' "$out"; exit "$rc" ;;   # captured, as a caller would
esac
SHEOF

# ---- take the three functions out of the file under test ----
: > "$T/fns.sh"
for f in curl_line member_ok member_token; do
  "$PY" "$T/h.py" extract "$SRC" "$f" >> "$T/fns.sh" || die "cannot extract $f from $SRC"
done
"$BASH" -n "$T/fns.sh" 2>/dev/null || die "the extracted functions do not parse"
if grep -v '^[[:space:]]*#' "$T/fns.sh" | grep -Eq '/curl([^A-Za-z0-9_.-]|$)'; then
  die "the functions call curl by path, which would bypass the wrapper and reach port 8824"
fi

# ---- start the server and wait for it, with a limit ----
"$PY" "$T/server.py" "$T" > "$T/server.out" 2>&1 &
SERVER_PID=$!
READY=0; PORT=""; i=0
while [ "$i" -lt 100 ]; do
  if [ -s "$T/port" ]; then
    PORT=$(cat "$T/port")
    if "$REAL_CURL" -s -m 2 -o /dev/null "http://127.0.0.1:$PORT/ready" 2>/dev/null; then READY=1; break; fi
  fi
  kill -0 "$SERVER_PID" 2>/dev/null || break
  sleep 0.1; i=$((i + 1))
done
[ "$READY" = 1 ] || die "test server did not come up within 10 s" " $(head -3 "$T/server.out" 2>/dev/null | tr '\n' ' ')"
case "$PORT" in ''|*[!0-9]*|8824) die "bad test port '$PORT'" ;; esac
export AMUX_T_PORT="$PORT"

U="http://127.0.0.1:$PORT"
D="$T/drop"
USERN=alice; EMAIL=alice@example.com
NL=$'\n'; CR=$'\r'; TAB=$'\t'
ID_GLOBAL='{"is_local_member": true, "access_scope": {"level": "global"}}'
ID_GROUP_DEV='{"is_local_member": true, "access_scope": {"level": "group", "name": "dev"}}'
ID_NONE='{"is_local_member": false, "access_scope": null}'

echo "file under test: $SRC"
echo "real curl: $REAL_CURL ($("$REAL_CURL" --version 2>/dev/null | head -1))"

# ---- per-case plumbing ----
reset_case() {
  rm -rf "$T/cwd" "$T/drop" "$T/answers"
  mkdir -p "$T/cwd" "$T/drop" "$T/answers"
  : > "$T/requests.log"; : > "$MEMBERS"; chmod 600 "$MEMBERS"
  rm -f "$MEMBERS.tmp" "$T/out" "$T/err" "$T/body_last" "$T/body_invites"
}
run_fn() {  # mode args... -> $T/out, $T/err, RC
  RC=0
  ( cd "$T/cwd" && PATH="$T/bin:$PATH" "$BASH" -euo pipefail "$T/child.sh" "$@" ) > "$T/out" 2> "$T/err" < /dev/null || RC=$?
}
set_invite() { "$PY" "$T/h.py" json "$T/answers/invite.json" "$1" "$2"; }   # field value
identity_always() { printf '%s' "$1" > "$T/answers/identity.json"; rm -f "$T/answers/identity.cookie"; }
identity_for() {  # token json: an honest server, a member only with this cookie
  printf '%s' "$2" > "$T/answers/identity.json"
  printf '%s' "$ID_NONE" > "$T/answers/identity_else.json"
  printf 'amux_member=%s' "$1" > "$T/answers/identity.cookie"
}
saw() {  # method path [cookie]
  awk -F'\t' -v m="$1" -v p="$2" -v c="${3-}" -v n="$#" \
    '$1 == m && $2 == p && (n < 3 || $5 == c) { f = 1 } END { exit !f }' "$T/requests.log"
}
saw_path() { awk -F'\t' -v p="$1" '$2 == p { f = 1 } END { exit !f }' "$T/requests.log"; }
invite_hits() { awk -F'\t' 'index($2, "/invite/") == 1 { n++ } END { print n + 0 }' "$T/requests.log"; }
strays() {
  awk -F'\t' '$2 != "/api/org/invites" && $2 != "/api/identity" && index($2, "/invite/") != 1 { printf " %s %s", $1, $2 }' "$T/requests.log"
}
uploaded() { awk -F'\t' '$4 == 1 { f = 1 } END { exit !f }' "$T/requests.log"; }
droppings() { { ls -A "$T/drop"; ls -A "$T/cwd"; } 2>/dev/null | tr '\n' ' '; }

fired() {  # kind arg: did the plant go off?
  case "$1" in
    file)   [ -e "$2" ] ;;
    req)    saw_path "$2" ;;
    upload) uploaded ;;
    *)      return 1 ;;
  esac
}
# Proof that a plant is live here: the config text the unfixed code builds for this value, after the
# wrapper's rewrite, handed straight to the real curl with the same arguments bootstrap.sh uses.
proof() {  # name which(invite|identity) value kind arg -> PLANT=live|void
  local what
  reset_case
  if [ "$2" = invite ]; then
    ( cd "$T/cwd" && "$PY" "$T/h.py" oldline url "https://127.0.0.1:8824/invite/$3" | "$PY" "$T/h.py" rewrite \
        | "$REAL_CURL" -sk -m 10 -K - -o /dev/null -X POST --data-urlencode "email=$EMAIL" --data-urlencode "name=$USERN" ) \
        > /dev/null 2>> "$T/prove.err" < /dev/null
  else
    ( cd "$T/cwd" && "$PY" "$T/h.py" oldline header "Cookie: amux_member=$3" | "$PY" "$T/h.py" rewrite \
        | "$REAL_CURL" -sk -m 5 -K - "$U/api/identity" ) > /dev/null 2>> "$T/prove.err" < /dev/null
  fi
  case "$4" in
    file)   what="writes the named file" ;;
    req)    what="sends a request to $5" ;;
    *)      what="uploads the local file" ;;
  esac
  if fired "$4" "$5"; then
    LIVE=$((LIVE + 1)); PLANT=live
    printf 'LIVE  %s: the same config text, handed straight to the real curl, %s\n' "$1" "$what"
  else
    VOID=$((VOID + 1)); PLANT=void
    printf 'VOID  %s: the same config text does not make this curl do it, so only the refusal is tested\n' "$1"
  fi
}

attack_token() {  # name field(token|url) token kind [arg]: hostile invite answer, server says yes to everything
  local name="$1" field="$2" tok="$3" kind="$4" arg="${5:-}" why="" note="" s
  PLANT=none
  [ "$kind" = none ] || proof "$name" invite "$tok" "$kind" "$arg"
  reset_case
  printf 'bob Other-2\n' > "$MEMBERS"; cp "$MEMBERS" "$T/members.before"
  if [ "$field" = url ]; then set_invite url "https://amux.example/invite/$tok"; else set_invite token "$tok"; fi
  identity_always "$ID_GLOBAL"
  run_fn token "$USERN" "$EMAIL" global
  saw POST /api/org/invites || why="$why (harness) no invite was requested, so the token never arrived;"
  [ "$RC" -ne 0 ] || why="$why exit status 0;"
  [ "$(invite_hits)" = 0 ] || why="$why sent an /invite/ request;"
  s=$(strays); [ -z "$s" ] || why="$why stray request:$s;"
  if uploaded; then why="$why uploaded the local file;"; fi
  s=$(droppings); [ -z "$s" ] || why="$why wrote file: $s;"
  cmp -s "$MEMBERS" "$T/members.before" || why="$why MEMBERS changed;"
  [ "$PLANT" != void ] || note=" (plant void on this curl)"
  verdict "attack member_token: $name is refused$note" "$why"
}

attack_ok() {  # name token kind [arg]: hostile token straight into member_ok, server says yes to everything
  local name="$1" tok="$2" kind="$3" arg="${4:-}" why="" note="" s
  PLANT=none
  [ "$kind" = none ] || proof "$name" identity "$tok" "$kind" "$arg"
  reset_case
  identity_always "$ID_GLOBAL"
  run_fn ok "$tok" global
  [ "$RC" -ne 0 ] || why="$why counted as a member;"
  s=$(strays); [ -z "$s" ] || why="$why stray request:$s;"
  s=$(droppings); [ -z "$s" ] || why="$why wrote file: $s;"
  [ "$PLANT" != void ] || note=" (plant void on this curl)"
  verdict "attack member_ok: $name never counts$note" "$why"
}

bad_identity() {  # name json wanted-scope: ordinary token, hostile identity answer
  local why="" s
  reset_case
  identity_always "$2"
  run_fn ok Good-1_tok "$3"
  [ "$RC" -ne 0 ] || why="$why counted as a member;"
  s=$(strays); [ -z "$s" ] || why="$why stray request:$s;"
  s=$(droppings); [ -z "$s" ] || why="$why wrote file: $s;"
  verdict "attack member_ok: identity answer that $1 never counts" "$why"
}

line_ok() {  # label value: one line out, and the real curl posts the value back byte for byte
  local why="" n
  reset_case
  run_fn line data-raw "$2"
  [ "$RC" -eq 0 ] || why="$why exit status $RC;"
  n=$("$PY" -c 'import sys; b = open(sys.argv[1], "rb").read(); print(b.count(b"\n") if b.endswith(b"\n") else -1)' "$T/out")
  [ "$n" = 1 ] || why="$why output is not exactly one line;"
  "$REAL_CURL" -s -m 5 -o /dev/null -K "$T/out" "$U/echo" 2>/dev/null
  printf '%s' "$2" > "$T/want"
  cmp -s "$T/want" "$T/body_last" 2>/dev/null || why="$why curl read back a different value;"
  verdict "control curl_line: $1" "$why"
}

line_refused() {  # label name value
  local why=""
  reset_case
  run_fn line "$2" "$3"
  [ "$RC" -ne 0 ] || why="$why exit status 0;"
  [ ! -s "$T/out" ] || why="$why printed to stdout;"
  verdict "attack curl_line: a value with $1 is refused" "$why"
}

# ==== harness checks ====
printf 'url = "https://127.0.0.1:8824/a"\r\n\nkeep = "https://example.com/x 127.0.0.1:88240"\nb = 127.0.0.1:8824' > "$T/rw.in"
printf 'url = "http://127.0.0.1:%s/a"\r\n\nkeep = "https://example.com/x 127.0.0.1:88240"\nb = 127.0.0.1:%s' "$PORT" "$PORT" > "$T/rw.want"
"$PY" "$T/h.py" rewrite < "$T/rw.in" > "$T/rw.got"
cmp -s "$T/rw.want" "$T/rw.got" || die "the rewrite changes more than the address or loses line breaks"
pass "harness: the rewrite changes only the address and keeps line breaks"

reset_case
printf 'header = "X-First: 1"\nheader = "Cookie: probe=1"\n' \
  | "$T/bin/curl" -sk -m 5 -K - https://127.0.0.1:8824/api/identity > /dev/null 2>&1
saw GET /api/identity "probe=1" || die "the curl wrapper does not reach the test server"
pass "harness: the curl wrapper sends 127.0.0.1:8824 traffic to the test server"

# ==== contract 1: curl_line, ordinary values ====
line_ok "plain value"            'Abc_123-x'
line_ok "double quotes"          'say "hi" and "" twice'
line_ok "backslashes"            'C:\new\table\\share ends with \'
line_ok "spaces, %, # and ="     '  two  spaces 100% #tag key=val a = b'
line_ok "non-ASCII text"         $'caf\303\251 \346\227\245\346\234\254 \342\234\223'
line_ok "all of them together"   $'"\\" = %41 #\303\274 \\n \\"'

reset_case
run_fn line header "Cookie: amux_member=Abc_123-x"
why=""; [ "$RC" -eq 0 ] || why="$why exit status $RC;"
"$T/bin/curl" -sk -m 5 -K - https://127.0.0.1:8824/api/identity < "$T/out" > /dev/null 2>&1
saw GET /api/identity "amux_member=Abc_123-x" || why="$why the cookie did not arrive;"
verdict "control curl_line: the cookie header line works on stdin with -K -" "$why"

reset_case
run_fn line url "https://127.0.0.1:8824/invite/Abc_123-x"
why=""; [ "$RC" -eq 0 ] || why="$why exit status $RC;"
"$T/bin/curl" -sk -m 5 -K - -o /dev/null -X POST --data-urlencode "email=$EMAIL" < "$T/out" > /dev/null 2>&1
saw POST /invite/Abc_123-x || why="$why the invite URL did not arrive;"
verdict "control curl_line: the invite url line works on stdin with -K -" "$why"

# ==== contract 2: curl_line, control characters ====
line_refused "a line feed that adds an output option" url "$U/x${NL}output = $D/cl${NL}#"
line_refused "a trailing line feed"                   header "Cookie: amux_member=abc${NL}"
line_refused "a carriage return"                      url "abc${CR}def"
line_refused "CR LF and a second header"              header "Cookie: a=b${CR}${NL}X-Evil: 1"
line_refused "a tab"                                  url "abc${TAB}def"
line_refused "ESC (0x1b)"                             url $'abc\033def'
line_refused "BEL (0x07)"                             url $'abc\007def'
line_refused "0x01"                                   url $'abc\001def'
line_refused "0x1f"                                   url $'abc\037def'
line_refused "DEL (0x7f)"                             url $'abc\177def'

# ==== member_ok, honest controls ====
reset_case; identity_for Good-1_tok "$ID_GLOBAL"
run_fn ok Good-1_tok global
why=""; [ "$RC" -eq 0 ] || why="$why exit status $RC;"
saw GET /api/identity "amux_member=Good-1_tok" || why="$why no identity request carrying the cookie;"
verdict "control member_ok: a member with the wanted scope counts" "$why"

reset_case; identity_for Good-1_tok "$ID_GROUP_DEV"
run_fn ok Good-1_tok group:dev
why=""; [ "$RC" -eq 0 ] || why="$why exit status $RC;"
verdict "control member_ok: a group member counts for that group" "$why"

reset_case; identity_for Good-1_tok "$ID_GLOBAL"
run_fn ok Good-1_tok group:dev
why=""; [ "$RC" -ne 0 ] || why="$why counted as a member;"
verdict "control member_ok: the wrong scope does not count" "$why"

reset_case; identity_for Good-1_tok "$ID_GLOBAL"
run_fn ok Other-9_tok global
why=""; [ "$RC" -ne 0 ] || why="$why counted as a member;"
verdict "control member_ok: an unknown token does not count" "$why"

# ==== contract 3: member_token, honest controls ====
reset_case
set_invite token Abc123_x-Y; identity_for Abc123_x-Y "$ID_GLOBAL"
run_fn token "$USERN" "$EMAIL" global
why=""; [ "$RC" -eq 0 ] || why="$why exit status $RC;"
[ "$(cat "$T/out")" = Abc123_x-Y ] || why="$why did not print the token;"
[ "$(cat "$MEMBERS")" = "alice Abc123_x-Y" ] || why="$why MEMBERS is not 'alice Abc123_x-Y';"
saw POST /api/org/invites || why="$why no invite request;"
saw POST /invite/Abc123_x-Y || why="$why invite not accepted;"
saw GET /api/identity "amux_member=Abc123_x-Y" || why="$why membership not verified;"
verdict "control member_token: a fresh ordinary token is accepted, stored and printed" "$why"

reset_case
set_invite url "https://amux.example/invite/Zz9-_tok"; identity_for Zz9-_tok "$ID_GLOBAL"
run_fn token "$USERN" "$EMAIL" global
why=""; [ "$RC" -eq 0 ] || why="$why exit status $RC;"
[ "$(cat "$T/out")" = Zz9-_tok ] || why="$why did not print the token;"
[ "$(cat "$MEMBERS")" = "alice Zz9-_tok" ] || why="$why MEMBERS is not 'alice Zz9-_tok';"
saw POST /invite/Zz9-_tok || why="$why invite not accepted;"
verdict "control member_token: an ordinary token taken from the invite url is accepted" "$why"

reset_case
printf 'alice OldTok_1\nbob Other-2\n' > "$MEMBERS"; cp "$MEMBERS" "$T/members.before"
set_invite token Unused-0; identity_for OldTok_1 "$ID_GLOBAL"
run_fn token "$USERN" "$EMAIL" global
why=""; [ "$RC" -eq 0 ] || why="$why exit status $RC;"
[ "$(cat "$T/out")" = OldTok_1 ] || why="$why did not print the stored token;"
cmp -s "$MEMBERS" "$T/members.before" || why="$why MEMBERS changed;"
if saw POST /api/org/invites; then why="$why asked for a new invite;"; fi
[ "$(invite_hits)" = 0 ] || why="$why sent an /invite/ request;"
verdict "control member_token: a stored token that is still a member is reused" "$why"

reset_case
printf 'alice Stale_1\nbob Other-2\n' > "$MEMBERS"
set_invite token New-Tok_2; identity_for New-Tok_2 "$ID_GLOBAL"
run_fn token "$USERN" "$EMAIL" global
why=""; [ "$RC" -eq 0 ] || why="$why exit status $RC;"
[ "$(cat "$T/out")" = New-Tok_2 ] || why="$why did not print the new token;"
[ "$(sort "$MEMBERS")" = "alice New-Tok_2${NL}bob Other-2" ] || why="$why MEMBERS not rotated correctly;"
verdict "control member_token: a stale stored token is rotated, other users are kept" "$why"

reset_case
set_invite token Grp-5_tok; identity_for Grp-5_tok "$ID_GROUP_DEV"
run_fn token "$USERN" "$EMAIL" group:dev
why=""; [ "$RC" -eq 0 ] || why="$why exit status $RC;"
[ "$(cat "$T/out")" = Grp-5_tok ] || why="$why did not print the token;"
"$PY" -c 'import json, sys
d = json.load(open(sys.argv[1]))
sys.exit(0 if d.get("scope_level") == "group" and d.get("scope_name") == "dev" and d.get("email") == sys.argv[2] else 1)' \
  "$T/body_invites" "$EMAIL" 2>/dev/null || why="$why invite body lacks the group scope;"
verdict "control member_token: a group scope still works" "$why"

reset_case
printf 'bob Other-2\n' > "$MEMBERS"; cp "$MEMBERS" "$T/members.before"
printf '{}' > "$T/answers/invite.json"; identity_always "$ID_NONE"
run_fn token "$USERN" "$EMAIL" global
why=""; [ "$RC" -ne 0 ] || why="$why exit status 0;"
[ "$(invite_hits)" = 0 ] || why="$why sent an /invite/ request;"
cmp -s "$MEMBERS" "$T/members.before" || why="$why MEMBERS changed;"
verdict "control member_token: a refused invite fails and leaves MEMBERS alone" "$why"

reset_case
printf 'bob Other-2\n' > "$MEMBERS"; cp "$MEMBERS" "$T/members.before"
set_invite token Dud-7_tok; identity_always "$ID_NONE"
run_fn token "$USERN" "$EMAIL" global
why=""; [ "$RC" -ne 0 ] || why="$why exit status 0;"
cmp -s "$MEMBERS" "$T/members.before" || why="$why MEMBERS changed;"
verdict "control member_token: an accepted invite that yields no member fails" "$why"

# ==== contract 4: member_token, hostile invite tokens ====
# Each plant ends in a "#" line so the closing quote of the old format lands in a comment.
printf 'output = "/dev/null"\nurl = "%s/fromcfg"\noutput = "%s"\n' "$U" "$D/a6" > "$T/evil.cfg"

attack_token "a line feed adding output"       token "t1${NL}output = /dev/null${NL}url = $U/steal${NL}output = $D/a1${NL}#" file "$D/a1"
attack_token "next plus output"                token "t1${NL}next${NL}url = $U/steal${NL}output = $D/a2${NL}#" file "$D/a2"
attack_token "CR LF line breaks with output"   token "t1${CR}${NL}next${CR}${NL}url = $U/steal${CR}${NL}output = $D/a3${CR}${NL}#" file "$D/a3"
attack_token "upload-file"                     token "t1${NL}next${NL}url = $U/put${NL}upload-file = $SECRET${NL}next${NL}url = $U/after${NL}#" upload
attack_token "data = @file"                    token "t1${NL}next${NL}url = $U/exfil${NL}data = @$SECRET${NL}#" upload
attack_token "config = file"                   token "t1${NL}config = $T/evil.cfg${NL}#" file "$D/a6"
attack_token "trace"                           token "t1${NL}trace = $D/a7${NL}url = $U/tr${NL}#" file "$D/a7"
attack_token "cookie-jar"                      token "t1${NL}cookie-jar = $D/a8${NL}url = $U/ck${NL}#" file "$D/a8"
attack_token "dump-header"                     token "t1${NL}dump-header = $D/a9${NL}url = $U/dh${NL}#" file "$D/a9"
attack_token "a slash-free plant in the invite url, relative output" url "t1${NL}next${NL}url=127.0.0.1:$PORT${NL}output=relmark${NL}#" file "$T/cwd/relmark"
attack_token "../ in the token"                token "../api/org/pwned" req /api/org/pwned
attack_token "a slash in the token"            token "abc/def" req /invite/abc/def
attack_token "a bare carriage return"          token "abc${CR}def" none
attack_token "a tab"                           token "abc${TAB}def" none
attack_token "an ESC character"                token $'abc\033def' none
attack_token "a space"                         token "abc def" none
attack_token "a percent-encoded line feed"     token "abc%0Aoutput%20%3D%20x" none
attack_token "a double quote and a backslash"  token 'abc"\def' none
attack_token "a query and a fragment"          token "abc?x=1#y" none

# ==== contract 5: member_ok, hostile tokens and hostile identity answers ====
attack_ok "a stored token with line breaks adding output" "t1${NL}url=$U/steal${NL}output=$D/o1${NL}#" file "$D/o1"
attack_ok "a token with CR LF and a second header"        "t1${CR}${NL}X-Evil: 1" none
attack_ok "a token ending in a carriage return"           "t1${CR}" none
attack_ok "a token with an ESC character"                 $'t1\033x' none

# The same thing reached through $MEMBERS: several lines for one user become one token with line breaks.
stored="t1${NL}url=$U/steal${NL}output=$D/dup${NL}#"
proof "repeated MEMBERS lines for one user" identity "$stored" file "$D/dup"
reset_case
printf 'alice t1\nalice url=%s/steal\nalice output=%s\nalice #\nbob Other-2\n' "$U" "$D/dup" > "$MEMBERS"
set_invite token Fresh-9_tok; identity_always "$ID_GLOBAL"
run_fn token "$USERN" "$EMAIL" global
out=$(cat "$T/out"); why=""; note=""
s=$(droppings); [ -z "$s" ] || why="$why wrote file: $s;"
s=$(strays); [ -z "$s" ] || why="$why stray request:$s;"
case "$out" in ""|Fresh-9_tok) ;; *) why="$why printed a token that is not ordinary;" ;; esac
if [ "$RC" -eq 0 ]; then
  [ "$out" = Fresh-9_tok ] || why="$why exit status 0 without the fresh token;"
  [ "$(grep '^alice ' "$MEMBERS")" = "alice Fresh-9_tok" ] || why="$why hostile lines survive in MEMBERS;"
fi
[ "$PLANT" != void ] || note=" (plant void on this curl)"
verdict "attack member_token: repeated MEMBERS lines for one user never reach curl$note" "$why"

bad_identity "says not a member"                 '{"is_local_member": false, "access_scope": {"level": "global"}}' global
bad_identity "grants another scope"              "$ID_GROUP_DEV" global
bad_identity "is not JSON"                       "<html>${NL}output = $D/i3${NL}</html>" global
bad_identity "is a JSON list"                    '["is_local_member", true, "global"]' global
bad_identity "has a string for the scope"        '{"is_local_member": true, "access_scope": "global"}' global
bad_identity "hides a line break in the scope"   '{"is_local_member": true, "access_scope": {"level": "group", "name": "dev\noutput = /tmp/x"}}' group:dev
bad_identity "is empty"                          '' global

# ==== wrap up ====
if [ -s "$T/guard.log" ]; then
  fail "harness: a curl call still pointed at port 8824 and was refused, results above are incomplete"
fi
if [ "$LIVE" -eq 0 ]; then
  echo "VOID  no plant could be shown live on this curl, so the file and upload checks prove nothing here"
fi
summary
