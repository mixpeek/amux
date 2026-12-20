#!/usr/bin/env bash
# Independent static test for cloud/desktop/bootstrap.sh: the setup log and the team invite.
#
# Finding: /var/log/amux-desktop-setup.log is created world-readable and the generated web
# passwords (CREDS_OUT) are logged into it. Contracts checked here, from the text alone:
#   1. the log file is created (or tightened) mode 600 before the first line that writes to it;
#   2. no line that writes to the log (log, tee to it, a redirect to it) expands CREDS_OUT, directly
#      or through a variable built from it, and no bare echo/printf of it goes to stdout (which on a
#      cloud VM lands in the console and cloud-init output);
#   3. the POST to /api/org/invites carries an owner proof (X-Amux-Front-Door-Owner) on curl's stdin
#      via -K -, never on argv where any local user can read it from ps.
# Written from the finding and the origin/main text; the fix was not seen. Never runs bootstrap.sh.
#
# Usage: bash cloud/desktop/test_bootstrap_log_independent.sh [path to bootstrap.sh]
set -u
HERE=$(cd "$(dirname "$0")" && pwd)
SRC=${1:-$HERE/bootstrap.sh}
[ -r "$SRC" ] || { echo "FAIL  cannot read $SRC"; exit 1; }
command -v python3 >/dev/null || { echo "FAIL  python3 not found"; exit 1; }

python3 - "$SRC" <<'PY'
import re, sys

src = open(sys.argv[1], encoding="utf-8").read()
raw = src.split("\n")

# Logical lines: join backslash continuations, keep the first physical line number.
logical = []
i = 0
while i < len(raw):
    start, buf = i + 1, raw[i]
    while buf.endswith("\\") and i + 1 < len(raw):
        i += 1
        buf = buf[:-1] + " " + raw[i].lstrip()
    logical.append((start, buf))
    i += 1

def code(line):
    """The line without a trailing comment (good enough for this script's style)."""
    s = line.lstrip()
    if s.startswith("#"):
        return ""
    return re.sub(r"\s#\s.*$", "", line)

PASS = FAIL = 0
def verdict(name, why):
    global PASS, FAIL
    if why:
        FAIL += 1
        print(f"FAIL  {name}\n        why: {why}")
    else:
        PASS += 1
        print(f"PASS  {name}")

# Which name holds the log path.
log_vars = {m.group(1) for _, l in logical for m in [re.match(r"\s*(\w+)=[\"']?/var/log/amux-desktop-setup\.log", l)] if m}
if not log_vars:
    verdict("the setup log path is assigned to a variable", "no NAME=/var/log/amux-desktop-setup.log line")
    print(f"{PASS} passed, {FAIL} failed"); sys.exit(1)
lv = "|".join(map(re.escape, sorted(log_vars)))
LOGREF = rf"(?:\$\{{?(?:{lv})\}}?|/var/log/amux-desktop-setup\.log)"

def writes_log(l):
    c = code(l)
    if re.search(rf"\btee\b[^|;]*{LOGREF}", c) or re.search(rf">>?\s*[\"']?{LOGREF}", c):
        return True
    return False

def defines_log(l):
    return re.match(r"\s*(?:function\s+)?log\s*\(\)", code(l)) is not None

def calls_log(l):
    c = code(l)
    if defines_log(l):
        return False
    return re.search(r"(?:^|[;&|{(]|\bthen|\belse|\bdo|&&|\|\|)\s*log\s+[\"'$]", c) is not None

def tightens_log(l):
    c = code(l)
    if re.search(rf"\binstall\b[^;|&]*-m\s*0?600\b[^;|&]*{LOGREF}", c):
        return True
    if re.search(rf"\bchmod\s+(?:0?600|u=rw,go=|go-rwx|og-rwx|g-r,o-r|go=)\s+[^;|&]*{LOGREF}", c):
        return True
    return False

# ---- 1. mode 600 before the first write ----
first_write = next((n for n, l in logical if calls_log(l) or (writes_log(l) and not defines_log(l))), None)
tighten = next((n for n, l in logical if tightens_log(l)), None)
umask_before = next((n for n, l in logical if re.match(r"\s*umask\s+0?0?77\b", code(l))), None)
if first_write is None:
    verdict("the setup log is mode 600 before its first line", "found no line that writes to the log")
elif tighten is not None and tighten < first_write:
    verdict(f"the setup log is mode 600 (line {tighten}) before its first line (line {first_write})", "")
else:
    why = f"first write at line {first_write}; " + (
        f"mode 600 set only at line {tighten}" if tighten else "no chmod 600 / install -m 600 on the log anywhere")
    if umask_before and umask_before < first_write:
        why += f" (a umask at line {umask_before} does not tighten a log left world-readable by an earlier run)"
    verdict("the setup log is mode 600 before its first line", why)

# A log() that writes with an open mode a later edit could widen is still fine; but a log line before
# the tightening that runs on every boot would re-create it 644, so also require the tightening to run
# unconditionally (not inside an if/&& guard on the file being absent).
if tighten is not None:
    l = dict(logical)[tighten]
    guarded = re.search(r"\[\[?\s*!?\s*-[efs]\s", code(l)) is not None
    verdict("the log tightening also covers a log left by an earlier run",
            f"line {tighten} is guarded by a file test: {l.strip()}" if guarded else "")

# ---- 2. CREDS_OUT never reaches the log or stdout ----
tainted = {"CREDS_OUT"}
changed = True
while changed:
    changed = False
    for _, l in logical:
        for m in re.finditer(r"(?:^|[\s;])(?:local\s+)?(\w+)=([^\s;]*|\"[^\"]*\")", code(l)):
            var, val = m.group(1), m.group(2)
            if var not in tainted and any(re.search(rf"\$\{{?{t}\b", val) for t in tainted):
                tainted.add(var); changed = True
def split_commands(c):
    """Split on ; && || { } ( ) outside quotes (so a log message's own parentheses stay in it)."""
    out, cur, q, i = [], "", None, 0
    while i < len(c):
        ch = c[i]
        if q:
            cur += ch
            if ch == "\\" and q == '"' and i + 1 < len(c):
                cur += c[i + 1]; i += 1
            elif ch == q:
                q = None
        elif ch in "\"'":
            q = ch; cur += ch
        elif c.startswith(("&&", "||"), i):
            out.append(cur); cur = ""; i += 1
        elif ch in ";{}()":
            if ch == "(" and cur.endswith("$"):
                cur += ch  # $( ... ) stays inside its command
            else:
                out.append(cur); cur = ""
        else:
            cur += ch
        i += 1
    out.append(cur)
    return [re.sub(r"^\s*(?:then|else|do)\s+", "", s) for s in out]
def expands(c):
    return [t for t in tainted if re.search(rf"\$\{{?{t}\b", c)]
leaks = []
for n, l in logical:
    c = code(l)
    hit = expands(c)
    if not hit:
        continue
    # One command at a time, so `printf $CREDS_OUT > /root/file; log "written"` is judged per command.
    for seg in split_commands(c):
        h = expands(seg)
        if not h:
            continue
        if re.match(r"\s*log\s", seg) or writes_log(seg):
            leaks.append(f"line {n} writes {','.join(h)} to the log: {seg.strip()[:160]}")
        elif re.search(r"\b(?:echo|printf)\b", seg) and not re.search(r">\s*[\"']?(?:/|\$)", seg):
            leaks.append(f"line {n} prints {','.join(h)} to stdout: {seg.strip()[:160]}")
verdict("no line writes the generated passwords (CREDS_OUT) to the log or stdout", "; ".join(leaks))

# ---- 3. the invite POST carries the owner proof on stdin, not argv ----
inv = [(n, l) for n, l in logical if "/api/org/invites" in code(l) and re.search(r"\bcurl\b", code(l))]
posts = [(n, l) for n, l in inv if re.search(r"-X\s*POST|(?:^|\s)(?:-d|--data\S*)\s", code(l))]
if not posts:
    verdict("the invite POST is found", "no curl line POSTing to /api/org/invites")
for n, l in posts:
    c = code(l)
    # The curl that hits the URL: the last `curl` before the URL in its pipeline.
    url_at = c.index("/api/org/invites")
    curl_at = max(m.start() for m in re.finditer(r"\bcurl\b", c[:url_at]))
    feeder, argv = c[:curl_at], c[curl_at:]
    why = []
    if not re.search(r"(?:^|\s)(?:-K|--config)\s*-(?:\s|$)", argv):
        why.append("curl does not read a config from stdin (-K -)")
    if not (re.search(r"front.door.owner", feeder, re.I) and feeder.rstrip().endswith("|")):
        why.append("nothing piped into that curl carries X-Amux-Front-Door-Owner")
    if re.search(r"front.door.owner|Authorization", argv.split("|")[0], re.I):
        why.append("the owner proof is on curl's argv")
    verdict(f"the invite POST (line {n}) sends the owner proof via curl -K - on stdin", "; ".join(why))
    # And the proof must not be expanded into any process argv on the way (e.g. echo is a builtin, cat is not
    # a problem, but `env X=$(cat proof) curl` or `curl -H "$(cat ...)"` are).
    bad = re.search(r"(?:\benv\b|\bsudo\b|\bruncmd\b)[^|]*front.door.owner", feeder, re.I)
    verdict(f"the owner proof (line {n}) is not passed through another command's argv",
            f"argv-visible: {feeder.strip()[:160]}" if bad else "")

print(f"{PASS} passed, {FAIL} failed")
sys.exit(1 if FAIL else 0)
PY
