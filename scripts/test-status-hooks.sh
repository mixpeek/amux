#!/usr/bin/env bash
# Canonical status-hook installation and payload regression cells.
set -Eeuo pipefail
trap 'echo "FAIL status-hook fixture line=$LINENO command=$BASH_COMMAND" >&2' ERR
cd "$(dirname "$0")/.."
# The lane's own home would win over the fixture HOME.
unset AMUX_HOME
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
SETTINGS="$TMP/settings.json"

# Fixture writes participate in the same queue lock as the producer/drain.
# Seeing HTTP capture does not mean the acknowledgement has reached disk.
write_queue_fixture() {
  /usr/bin/python3 - "$1" "$2" <<'PYWRITE'
import fcntl,os,sys,tempfile
path,payload=sys.argv[1:]
with open(path+".lock","a+") as guard:
    fcntl.flock(guard,fcntl.LOCK_EX)
    fd,tmp=tempfile.mkstemp(prefix="fixture.",dir=os.path.dirname(path))
    with os.fdopen(fd,"w") as stream:
        stream.write(payload);stream.flush();os.fsync(stream.fileno())
    os.replace(tmp,path)
print("ok   fixture queue write serialized with durable acknowledgement")
PYWRITE
}

printf '%s\n' '{
  "model": "keep-me",
  "hooks": {
    "Stop": [{"hooks": [
      {"type":"command","command":"echo unrelated"},
      {"type":"command","command":"curl $AMUX_URL/api/sessions/$AMUX_SESSION/report"}
    ]}],
    "PostToolUse": [{"matcher":"Write","hooks":[
      {"type":"command","command":"bash check-format.sh"}
    ]}]
  }
}' > "$SETTINGS"

for _ in 1 2; do
  /usr/bin/python3 scripts/hooks/install-claude-status-hooks.py \
    --settings "$SETTINGS" --hook-path '$HOME/.amux/hook-report.sh' \
    --ask-guard-path '$HOME/.amux/hooks/ask-guard.py' >/dev/null
done

/usr/bin/python3 - "$SETTINGS" <<'PY'
import json, sys
v=json.load(open(sys.argv[1]))
assert v["model"] == "keep-me"
hooks=v["hooks"]
required={"SessionStart","UserPromptSubmit","PostToolUse","Stop","SubagentStart","SubagentStop","Notification"}
assert required <= set(hooks)
rows=[]
for event, groups in hooks.items():
    for group in groups:
        for hook in group.get("hooks", []):
            rows.append((event, group.get("matcher"), hook.get("command", "")))
reports=[r for r in rows if "hook-report.sh" in r[2]]
assert len(reports) == 7, reports
# Notification is the `blocked` producer (AMUX-4723). Named here, not just
# counted: a bumped number would pass on any seventh hook at all.
assert any(r[0]=="Notification" and " blocked " in r[2] for r in reports), reports
assert len([r for r in reports if r[0] == "PostToolUse" and r[1] == ".*"]) == 1
read_guards=[r for r in rows if "large-read-guard.py" in r[2]]
assert sorted((r[0],r[1]) for r in read_guards)==[("PreToolUse","Bash"),("PreToolUse","Read")],read_guards
# AMUX-5234: exactly one anchored AskUserQuestion guard after two installs.
ask_guards=[r for r in rows if "ask-guard.py" in r[2]]
assert [(r[0],r[1]) for r in ask_guards]==[("PreToolUse","^AskUserQuestion$")],ask_guards
assert any(r[2] == "echo unrelated" for r in rows)
assert any(r[2] == "bash check-format.sh" for r in rows)
assert not any("/api/sessions/" in r[2] and "hook-report.sh" not in r[2] for r in rows)
print("ok   installer is idempotent and preserves unrelated hooks/settings")
PY

# The registered ask-guard command must FAIL OPEN when its script is missing
# (exit 2 from `python3 <missing>` is a block to Claude Code) and must still
# pass a real deny through. Run the generated command itself, not a paraphrase.
ASK_CMD="$(/usr/bin/python3 -c 'import json,sys
v=json.load(open(sys.argv[1]))
print([h["command"] for g in v["hooks"]["PreToolUse"] for h in g["hooks"] if "ask-guard.py" in h["command"]][0])' "$SETTINGS")"
mkdir -p "$TMP/askhome/.amux/hooks"
missing_rc=0
HOME="$TMP/askhome" bash -c "$ASK_CMD" </dev/null || missing_rc=$?
printf 'import sys\nsys.stderr.write("denied")\nsys.exit(2)\n' > "$TMP/askhome/.amux/hooks/ask-guard.py"
deny_rc=0
HOME="$TMP/askhome" bash -c "$ASK_CMD" </dev/null 2>/dev/null || deny_rc=$?
[[ "$missing_rc" == 0 ]] || { echo "FAIL ask guard blocks when its script is missing (rc=$missing_rc)"; exit 1; }
grep -q '"verdict":"script_missing"' "$TMP/askhome/.amux/logs/ask-guard.jsonl" || { echo "FAIL missing ask-guard script left no log line"; exit 1; }
[[ "$deny_rc" == 2 ]] || { echo "FAIL ask guard swallowed a deliberate deny (rc=$deny_rc)"; exit 1; }
echo "ok   ask guard fails open on a missing script, logs it, and keeps a real deny"

# Drive the shipped hook against a disposable HTTP endpoint. The endpoint can
# refuse requests or drop a response after reading the body, which exercises
# the durable producer rather than a paraphrase of its JSON encoder.
mkdir -p "$TMP/home/.amux/logs"
CAPTURE="$TMP/requests.jsonl" PORT_FILE="$TMP/port" DOWN="$TMP/down" LOSS="$TMP/loss"
cat > "$TMP/server.py" <<'PY'
import http.server,json,os,socketserver,sys
capture,port_file,down,loss=sys.argv[1:]
class Handler(http.server.BaseHTTPRequestHandler):
    transient_seen=set()
    def do_POST(self):
        raw=self.rfile.read(int(self.headers.get("content-length","0")))
        try: body=json.loads(raw)
        except Exception: body={"invalid":raw.decode(errors="replace")}
        session=self.headers.get("X-Amux-Session","")
        expected=f"/api/sessions/{session}/report"
        row={"body":body,"down":os.path.exists(down),"path":self.path,
             "expected_path":expected,"session":session}
        with open(capture,"a") as stream:
            stream.write(json.dumps(row,separators=(",",":"))+"\n"); stream.flush()
        if self.path != expected:
            self.send_response(405); self.end_headers(); return
        if os.path.exists(down):
            self.send_response(503); self.end_headers(); return
        if body.get("agent_id")=="poison-agent":
            self.send_response(400); self.end_headers(); return
        agent=str(body.get("agent_id", ""))
        if agent.startswith("transient-") and agent not in self.transient_seen:
            self.transient_seen.add(agent)
            self.send_response(int(agent.split("-",1)[1])); self.end_headers(); return
        if os.path.exists(loss):
            os.unlink(loss)
            self.connection.shutdown(2)
            self.connection.close()
            return
        self.send_response(200); self.send_header("content-type","application/json")
        self.end_headers(); self.wfile.write(b'{"ok":true}')
    def log_message(self,*args): pass
class Server(socketserver.TCPServer): allow_reuse_address=True
with Server(("127.0.0.1",0),Handler) as server:
    with open(port_file,"w") as stream: stream.write(str(server.server_address[1]))
    server.serve_forever()
PY
/usr/bin/python3 "$TMP/server.py" "$CAPTURE" "$PORT_FILE" "$DOWN" "$LOSS" &
SERVER_PID=$!
trap 'kill "$SERVER_PID" 2>/dev/null || true; rm -rf "$TMP"' EXIT
for _ in $(seq 1 100); do [ -s "$PORT_FILE" ] && break; sleep .02; done
URL="http://127.0.0.1:$(cat "$PORT_FILE")"

# An external helper has no owning pane. The old fallback would select an
# unrelated project worker and emit a false active hook against it.
mkdir -p "$TMP/bin"
cat > "$TMP/bin/tmux" <<'SH'
#!/bin/sh
printf '%s\n' "$*" >> "$HOOK_TMUX_CALLS"
printf '%s\n' amux-unrelated-project-worker
SH
chmod +x "$TMP/bin/tmux"
HOME="$TMP/home" PATH="$TMP/bin:$PATH" AMUX_URL="$URL" AMUX_SESSION= TMUX_PANE= \
  HOOK_TMUX_CALLS="$TMP/tmux-calls" bash scripts/hooks/hook-report.sh active prompt-hook <<<'{}'
test ! -e "$TMP/tmux-calls"
test ! -e "$CAPTURE"
echo "ok   external helper hook cannot adopt the selected project worker"

wait_for() {
  local expr="$1"
  for _ in $(seq 1 300); do
    /usr/bin/python3 - "$CAPTURE" "$expr" <<'PY' && return 0
import json,sys
try: rows=[json.loads(line) for line in open(sys.argv[1]) if line.strip()]
except FileNotFoundError: rows=[]
raise SystemExit(0 if eval(sys.argv[2],{"rows":rows}) else 1)
PY
    sleep .05
  done
  echo "timed out waiting for hook requests: $expr" >&2
  return 1
}

# A worker of a private server reports to that server. HOME still names the real
# install, whose endpoint.json used to win over AMUX_URL for any localhost URL.
mkdir -p "$TMP/private/logs"
printf '{"canonical_url":"%s","legacy_port":8822}' "$URL" > "$TMP/private/endpoint.json"
printf '{"canonical_url":"http://127.0.0.1:9","legacy_port":8822}' > "$TMP/home/.amux/endpoint.json"
HOME="$TMP/home" AMUX_HOME="$TMP/private" AMUX_URL="$URL" AMUX_SESSION=probe \
  bash scripts/hooks/hook-report.sh subagent-start subagent-start-hook \
  <<<'{"session_id":"private-1","agent_id":"private-home"}'
wait_for 'any(r["body"].get("agent_id")=="private-home" for r in rows)'
rm -f "$TMP/home/.amux/endpoint.json"
echo "ok   a private server's worker reports to its own server, with the real endpoint.json present"

# A Chat tab (AMUX_SESSION=<worker>@chat) is not a worker: it reports nothing
# (AF-1101). The worker's own report below is the twin that still arrives.
HOME="$TMP/home" AMUX_URL="$URL" AMUX_SESSION=probe@chat \
  bash scripts/hooks/hook-report.sh subagent-start subagent-start-hook \
  <<<'{"session_id":"chat-1","agent_id":"chat-agent"}'
HOME="$TMP/home" AMUX_URL="$URL" AMUX_SESSION=probe \
  bash scripts/hooks/hook-report.sh subagent-start subagent-start-hook \
  <<<'{"session_id":"abc-123","agent_id":"explore-1"}'
wait_for 'any(r["body"].get("agent_id")=="explore-1" for r in rows)'
/usr/bin/python3 - "$CAPTURE" <<'PY'
import json,sys
v=next(json.loads(line)["body"] for line in open(sys.argv[1]) if "explore-1" in line)
assert v["subagent"] == "start" and "state" not in v, v
assert v["source"] == "subagent-start-hook" and v["session_id"] == "abc-123", v
assert v["event_id"] == "abc-123:explore-1:start", v
assert v["delivery_attempt"] == 1, v
print("ok   SubagentStart carries session, agent and stable event identity")
PY
/usr/bin/python3 - "$CAPTURE" <<'PY'
import json,sys
rows=[json.loads(line) for line in open(sys.argv[1]) if line.strip()]
assert not any("@chat" in r["path"] or "chat-agent" in json.dumps(r["body"]) for r in rows), rows
print("ok   a Chat tab reports nothing; the worker's report arrives")
PY
/usr/bin/python3 - "$CAPTURE" <<'PY'
import json,sys
rows=[json.loads(line) for line in open(sys.argv[1])]
assert all(r["path"]==r["expected_path"] for r in rows),rows
assert rows[-1]["path"]=="/api/sessions/probe/report",rows[-1]
print("ok   durable lifecycle delivery uses the exact session report route")
PY

# Two identity-less callbacks with identical payloads are two real agents, not
# duplicate delivery. Only retries of each queued row reuse its minted id.
for _ in 1 2; do
  HOME="$TMP/home" AMUX_URL="$URL" AMUX_SESSION=probe \
    bash scripts/hooks/hook-report.sh subagent-start subagent-start-hook <<<'{}'
done
wait_for 'len([r for r in rows if str(r["body"].get("event_id","")).startswith("anonymous:")]) >= 2'
/usr/bin/python3 - "$CAPTURE" <<'PY'
import json,sys
ids=[json.loads(line)["body"].get("event_id","") for line in open(sys.argv[1])]
ids=[i for i in ids if i.startswith("anonymous:")]
assert len(ids)>=2 and len(set(ids[-2:]))==2, ids
print("ok   two empty-payload starts mint distinct identities")
PY

# Malformed provider payloads are still distinct hook invocations. The hook
# fails open, emits valid lifecycle JSON, and never falls back to an empty key.
for _ in 1 2; do
  HOME="$TMP/home" AMUX_URL="$URL" AMUX_SESSION=probe \
    bash scripts/hooks/hook-report.sh subagent-start malformed-hook <<<'{broken'
done
wait_for 'len([r for r in rows if r["body"].get("source")=="malformed-hook"]) >= 2'
/usr/bin/python3 - "$CAPTURE" <<'PY'
import json,sys
rows=[json.loads(line)["body"] for line in open(sys.argv[1])]
ids=[r.get("event_id","") for r in rows if r.get("source")=="malformed-hook"]
assert len(ids)>=2 and all(i.startswith("anonymous:") for i in ids[-2:]),ids
assert len(set(ids[-2:]))==2,ids
print("ok   malformed lifecycle payloads mint distinct nonempty identities")
PY

# Response loss after the server read the event must retry the same identity.
touch "$LOSS"
HOME="$TMP/home" AMUX_URL="$URL" AMUX_SESSION=probe \
  bash scripts/hooks/hook-report.sh subagent-stop subagent-stop-hook \
  <<<'{"session_id":"abc-123","agent_id":"explore-loss"}'
wait_for 'len([r for r in rows if r["body"].get("agent_id")=="explore-loss"]) >= 2'
/usr/bin/python3 - "$CAPTURE" <<'PY'
import json,sys
rows=[json.loads(line)["body"] for line in open(sys.argv[1])]
rows=[r for r in rows if r.get("agent_id")=="explore-loss"]
assert rows[-2]["event_id"]==rows[-1]["event_id"], rows[-2:]
assert rows[-2]["delivery_attempt"]==1 and rows[-1]["delivery_attempt"]==2, rows[-2:]
print("ok   response-loss retry preserves event identity")
PY

# Outage recovery is FIFO: start reaches the rebuilt endpoint before stop.
touch "$DOWN"
for mode in start stop; do
  HOME="$TMP/home" AMUX_URL="$URL" AMUX_SESSION=probe \
    bash scripts/hooks/hook-report.sh "subagent-$mode" "subagent-$mode-hook" \
    <<EOF
{"session_id":"abc-123","agent_id":"ordered-agent"}
EOF
done
sleep .1; rm "$DOWN"
wait_for 'len([r for r in rows if not r["down"] and r["body"].get("agent_id")=="ordered-agent"]) >= 2'
/usr/bin/python3 - "$CAPTURE" <<'PY'
import json,sys
rows=[json.loads(line) for line in open(sys.argv[1])]
events=[r["body"]["subagent"] for r in rows if not r["down"] and r["body"].get("agent_id")=="ordered-agent"]
assert events[:2]==["start","stop"], events
print("ok   lifecycle start/stop replay in FIFO order after outage")
PY

# A permanent 4xx is a poison event, not an outage: dead-letter it with full
# identity and continue to the valid row behind it.
for agent in poison-agent after-poison; do
  HOME="$TMP/home" AMUX_URL="$URL" AMUX_SESSION=probe \
    bash scripts/hooks/hook-report.sh subagent-start subagent-start-hook \
    <<EOF
{"session_id":"abc-123","agent_id":"$agent"}
EOF
done
wait_for 'any(r["body"].get("agent_id")=="after-poison" for r in rows)'
grep -q 'lifecycle_queue=dead_letter.*verdict=non_retryable_http.*agent_id=poison-agent.*event=start' \
  "$TMP/home/.amux/logs/hook-report-failures.log"
echo "ok   poison 4xx dead-letters and does not head-of-line block the next event"

# Transient 4xx classes stay at the FIFO head and retry with the same identity.
for code in 408 409 425 429; do
  HOME="$TMP/home" AMUX_URL="$URL" AMUX_SESSION=probe \
    bash scripts/hooks/hook-report.sh subagent-start subagent-start-hook \
    <<EOF
{"session_id":"abc-123","agent_id":"transient-$code"}
EOF
  wait_for "len([r for r in rows if r[\"body\"].get(\"agent_id\")==\"transient-$code\"]) >= 2"
done
/usr/bin/python3 - "$CAPTURE" <<'PY'
import json,sys
rows=[json.loads(line)["body"] for line in open(sys.argv[1])]
for code in (408,409,425,429):
    got=[r for r in rows if r.get("agent_id")==f"transient-{code}"]
    assert [r["delivery_attempt"] for r in got[:2]]==[1,2],got
    assert got[0]["event_id"]==got[1]["event_id"],got
print("ok   transient 408/409/425/429 responses retry without reordering")
PY

# Main-turn reports are latest-wins, but still durable. Reproduce Wingtip at
# 15:22: active was already stored, Stop got http=000 during a rebuild, and the
# prompt stayed WORKING until the active trust window expired. The detached
# drain must replay the idle row without a later hook, while the older active
# attempt may never land after the endpoint returns.
touch "$DOWN"
HOME="$TMP/home" AMUX_URL="$URL" AMUX_SESSION=state-replay \
  bash scripts/hooks/hook-report.sh active state-outage-hook <<<'{}'
sleep .15
HOME="$TMP/home" AMUX_URL="$URL" AMUX_SESSION=state-replay \
  bash scripts/hooks/hook-report.sh idle state-outage-hook <<<'{}'
sleep .15
rm "$DOWN"
wait_for 'any(not r["down"] and r["body"].get("source")=="state-outage-hook" for r in rows)'
/usr/bin/python3 - "$CAPTURE" "$TMP/home/.amux/hook-report-queue/state-replay.state.json" <<'PY'
import json,sys,time
rows=[json.loads(line) for line in open(sys.argv[1])]
delivered=[r["body"]["state"] for r in rows
           if not r["down"] and r["body"].get("source")=="state-outage-hook"]
assert delivered and delivered[0]=="idle",delivered
assert "active" not in delivered,delivered
for _ in range(100):
    try:
        if json.load(open(sys.argv[2]))==[]: break
    except FileNotFoundError: break
    time.sleep(.02)
else: raise AssertionError("state replay row did not clear")
print("ok   lost Stop report replays latest idle without a later hook")
PY
grep -q 'state-replay source=state-outage-hook.*state_queue=retrying.*state=active' \
  "$TMP/home/.amux/logs/hook-report-failures.log"
grep -q 'state-replay source=state-outage-hook.*state_queue=delivered.*verdict=replayed_state.*state=idle' \
  "$TMP/home/.amux/logs/hook-report-failures.log"
echo "ok   successful state replay is sweep-visible with identity and verdict"

# One tool-call report starts four commands: cat, the parser, the queue writer
# and the drain (MSG-162392, 2026-12-22). It runs on every tool call of every
# lane, and it also ran sed twice, mkdir and chmod, 14 processes in all with the
# subshells around them. The python path is absolute in the hook, so the copy
# under test names the counting one.
mkdir -p "$TMP/count-bin"
for n in cat sed mkdir chmod date grep tr head tail wc curl python3; do
  real="$(command -v "$n")"; [ "$n" != python3 ] || real=/usr/bin/python3
  printf '#!/bin/sh\necho %s >> "%s"\nexec "%s" "$@"\n' "$n" "$TMP/count" "$real" > "$TMP/count-bin/$n"
done
chmod +x "$TMP/count-bin/"*
sed "s#/usr/bin/python3#$TMP/count-bin/python3#g" scripts/hooks/hook-report.sh > "$TMP/hook-counted.sh"
printf '{"canonical_url":"%s","legacy_port":8822}' "$URL" > "$TMP/private/endpoint.json"
mkdir -p "$TMP/private/hook-report-queue"
HOME="$TMP/home" AMUX_HOME="$TMP/private" PATH="$TMP/count-bin:$PATH" AMUX_URL= AMUX_SESSION=counted \
  bash "$TMP/hook-counted.sh" active counted-hook <<<'{"session_id":"abc-123","tool_name":"Bash","tool_input":{"command":"ls"},"tool_response":{},"tool_use_id":"count-1"}'
wait_for 'any(r["body"].get("source")=="counted-hook" and (r["body"].get("tool") or {}).get("use_id")=="count-1" for r in rows)'
STARTED=$(wc -l < "$TMP/count" | tr -d ' ')
[ "$STARTED" -ge 3 ] && [ "$STARTED" -le 4 ] || {
  echo "FAIL one tool-call report started $STARTED commands, at most 4 expected: $(sort "$TMP/count" | uniq -c | tr '\n' ' ')" >&2; exit 1; }
echo "ok   one tool-call report starts $STARTED commands and still delivers its tool record"

# A queue left by an expired drain is awakened by an ordinary prompt hook.
QF="$TMP/home/.amux/hook-report-queue/probe.json"
/usr/bin/python3 - "$QF" "$URL" <<'PY'
import json,os,sys
os.makedirs(os.path.dirname(sys.argv[1]),exist_ok=True)
body={"subagent":"start","source":"survivor","session_id":"abc-123",
      "agent_id":"surviving-queue","event_id":"surviving:event","event_ts":1.0}
json.dump([{"event_id":"surviving:event","body":body,"url":sys.argv[2],"attempts":90}],open(sys.argv[1],"w"))
PY
HOME="$TMP/home" AMUX_URL="$URL" AMUX_SESSION=probe \
  bash scripts/hooks/hook-report.sh active prompt-hook <<<'{}'
wait_for 'any(r["body"].get("agent_id")=="surviving-queue" for r in rows)'
wait_for 'any(r["body"].get("state")=="active" for r in rows)'
echo "ok   ordinary state hook wakes and route-corrects a surviving legacy queue"

# Corruption is evidence, not an empty queue. Preserve the exact bad bytes,
# announce the verdict, and let the new event proceed in a fresh atomic file.
write_queue_fixture "$QF" '{not-json'
HOME="$TMP/home" AMUX_URL="$URL" AMUX_SESSION=probe \
  bash scripts/hooks/hook-report.sh subagent-start corrupt-successor \
  <<<'{"session_id":"abc-123","agent_id":"after-corrupt"}'
wait_for 'any(r["body"].get("agent_id")=="after-corrupt" for r in rows)'
CORRUPT=$(find "$TMP/home/.amux/hook-report-queue" -name 'probe.json.corrupt.*' -print -quit)
test -n "$CORRUPT"
test "$(cat "$CORRUPT")" = '{not-json'
write_queue_fixture "$QF" '{}'
HOME="$TMP/home" AMUX_URL="$URL" AMUX_SESSION=probe \
  bash scripts/hooks/hook-report.sh subagent-start corrupt-schema-successor \
  <<<'{"session_id":"abc-123","agent_id":"after-schema-corrupt"}'
wait_for 'any(r["body"].get("agent_id")=="after-schema-corrupt" for r in rows)'
test "$(find "$TMP/home/.amux/hook-report-queue" -name 'probe.json.corrupt.*' | wc -l | tr -d ' ')" -ge 2
grep -q 'lifecycle_queue=corrupt.*verdict=preserved_corrupt_queue.*preserved=' \
  "$TMP/home/.amux/logs/hook-report-failures.log"
echo "ok   corrupt queue bytes and schemas are preserved and diagnosed before recovery"

# A replacement drain that starts while another process owns the drain lock
# waits for the bounded handoff instead of losing the only wakeup.
RACE_Q="$TMP/home/.amux/hook-report-queue/race.json"
RACE_MARK="$TMP/race-lock-held"
/usr/bin/python3 - "$RACE_Q.drain.lock" "$RACE_MARK" <<'PY' &
import fcntl,sys,time
with open(sys.argv[1],"a+") as lock:
    fcntl.flock(lock,fcntl.LOCK_EX)
    open(sys.argv[2],"w").close()
    time.sleep(.5)
PY
RACE_HOLDER=$!
for _ in $(seq 1 100); do [ -e "$RACE_MARK" ] && break; sleep .01; done
HOME="$TMP/home" AMUX_URL="$URL" AMUX_SESSION=race \
  bash scripts/hooks/hook-report.sh subagent-start race-hook \
  <<<'{"session_id":"race-session","agent_id":"race-agent"}'
wait "$RACE_HOLDER"
wait_for 'any(r["body"].get("agent_id")=="race-agent" for r in rows)'
echo "ok   drain-lock handoff cannot lose the final enqueue wakeup"

# Compact is not a process reset; startup is. Pin both paths.
before=$(wc -l < "$CAPTURE")
HOME="$TMP/home" AMUX_URL="$URL" AMUX_SESSION=probe \
  bash scripts/hooks/hook-report.sh subagent-reset session-start-hook <<<'{"source":"compact","session_id":"abc-123"}'
sleep .1
test "$(wc -l < "$CAPTURE")" -eq "$before"
HOME="$TMP/home" AMUX_URL="$URL" AMUX_SESSION=probe \
  bash scripts/hooks/hook-report.sh subagent-reset session-start-hook <<<'{"source":"startup","session_id":"abc-123"}'
wait_for 'any(r["body"].get("subagent")=="reset" for r in rows)'
echo "ok   startup resets subagents while compact preserves them"

# The producer queue remains bounded under a prolonged outage and announces
# overflow in the hook failure log. Recover afterward so no drain is orphaned.
touch "$DOWN"
for _ in $(seq 1 12); do
  HOME="$TMP/home" AMUX_URL="$URL" AMUX_SESSION=bounded AMUX_HOOK_QUEUE_LIMIT=8 \
    bash scripts/hooks/hook-report.sh subagent-start subagent-start-hook <<<'{}'
done
/usr/bin/python3 - "$TMP/home/.amux/hook-report-queue/bounded.json" <<'PY'
import json,sys
rows=json.load(open(sys.argv[1])); assert len(rows)==8,len(rows)
assert len({r["event_id"] for r in rows})==8
print("ok   durable lifecycle queue obeys its bounded cap with distinct events")
PY
grep -q 'lifecycle_queue=overflow.*limit=8' "$TMP/home/.amux/logs/hook-report-failures.log"
rm "$DOWN"
for _ in $(seq 1 400); do
  pending=$(/usr/bin/python3 - "$TMP/home/.amux/hook-report-queue/bounded.json" <<'PY'
import json,sys
try: print(len(json.load(open(sys.argv[1]))))
except Exception: print(0)
PY
  )
  [ "$pending" -eq 0 ] && break
  sleep .05
done
test "$pending" -eq 0

# Successes and dead letters do not consume the retry budget: one drain must
# empty every row allowed by the production queue bound, not stop at row 90.
BULK_Q="$TMP/home/.amux/hook-report-queue/bulk.json"
/usr/bin/python3 - "$BULK_Q" "$URL/api/sessions/bulk/report" <<'PY'
import json,os,sys
rows=[]
for i in range(128):
    event_id=f"bulk:{i}"
    body={"subagent":"start","source":"bulk-test","session_id":"bulk-session",
          "agent_id":f"bulk-{i}","event_id":event_id,"event_ts":i+1}
    rows.append({"event_id":event_id,"body":body,"url":sys.argv[2],"attempts":0})
json.dump(rows,open(sys.argv[1],"w"))
PY
HOME="$TMP/home" bash scripts/hooks/hook-report.sh --drain-subagents \
  "$BULK_Q" "$URL/api/sessions/bulk/report" bulk
/usr/bin/python3 - "$BULK_Q" "$CAPTURE" <<'PY'
import json,sys
assert json.load(open(sys.argv[1]))==[]
rows=[json.loads(line) for line in open(sys.argv[2])]
got=[r for r in rows if r["body"].get("source")=="bulk-test"]
assert len(got)==128,len(got)
assert all(r["path"]=="/api/sessions/bulk/report" for r in got)
print("ok   one drain empties all 128 bounded FIFO rows")
PY

/usr/bin/python3 - "$CAPTURE" <<'PY'
import json,sys
rows=[json.loads(line) for line in open(sys.argv[1])]
bad=[r for r in rows if r["path"]!=r["expected_path"]]
assert not bad,bad
print("ok   every captured hook request used its exact worker report path")
PY

# AMUX-4723: the missing producer for `blocked`, and the filter that keeps it
# from being worse than the bug. Notification fires for several types; only
# permission_prompt means a human is being asked. Reporting idle_prompt as
# blocked would park every quiet lane behind the 409 automation guard for the
# 24h `blocked` trust window.
#
# The two negatives are asserted against a BARRIER: the permission report is
# sent last and waited for, so "no row appeared" is a real absence rather than
# a race that had not finished yet.
HOME="$TMP/home" AMUX_URL="$URL" AMUX_SESSION=probe \
  bash scripts/hooks/hook-report.sh blocked notif-idle \
  <<<'{"hook_event_name":"Notification","notification_type":"idle_prompt","message":"waiting"}'
HOME="$TMP/home" AMUX_URL="$URL" AMUX_SESSION=probe \
  bash scripts/hooks/hook-report.sh blocked notif-empty <<<'{}'
HOME="$TMP/home" AMUX_URL="$URL" AMUX_SESSION=probe \
  bash scripts/hooks/hook-report.sh blocked notif-perm \
  <<<'{"hook_event_name":"Notification","notification_type":"permission_prompt","message":"Claude needs your permission to use Bash"}'
wait_for 'any(r["body"].get("source")=="notif-perm" for r in rows)'
/usr/bin/python3 - "$CAPTURE" <<'PY2'
import json,sys
rows=[json.loads(line)["body"] for line in open(sys.argv[1])]
perm=[r for r in rows if r.get("source")=="notif-perm"]
assert perm and all(r.get("state")=="blocked" for r in perm), perm
print("ok   a permission_prompt Notification is the first thing to ever report blocked")
idle=[r for r in rows if r.get("source")=="notif-idle"]
assert not idle, f"idle_prompt must NOT report blocked, or every quiet lane is unreachable: {idle}"
print("ok   an idle_prompt Notification reports nothing")
empty=[r for r in rows if r.get("source")=="notif-empty"]
assert not empty, f"an unreadable payload must fail CLOSED, not claim a human is waiting: {empty}"
print("ok   an unrecognised payload reports nothing")
PY2

# The producer has to be installed, not merely supported. `blocked` was
# accepted by the server, read by lane_is_blocked and covered by a test for the
# whole life of the feature while nothing emitted it.
/usr/bin/python3 - <<'PY2'
import importlib.util,sys
spec=importlib.util.spec_from_file_location("inst","scripts/hooks/install-claude-status-hooks.py")
m=importlib.util.module_from_spec(spec); spec.loader.exec_module(m)
c=m.canonical("/tmp/hook-report.sh")
assert "Notification" in c, sorted(c)
cmd=c["Notification"]["hooks"][0]["command"]
assert " blocked " in cmd, cmd
# Clearing edges must stay installed: an approval runs the tool (PostToolUse ->
# active) and a rejection or ended turn reports idle (Stop). Without BOTH, a
# blocked lane could never return.
assert " active " in c["PostToolUse"]["hooks"][0]["command"], c["PostToolUse"]
assert " idle " in c["Stop"]["hooks"][0]["command"], c["Stop"]
print("ok   Notification is installed as the blocked producer, with both clearing edges intact")
PY2

# AMUX-4783. Wiring an event and shipping its handler are two different
# commands, and on 2026-09-18 they came apart for ~4h: Notification wired
# against a 2026-09-04 script with no notification_type, so every notification
# type reported blocked. The installer now refuses that combination.
/usr/bin/python3 - <<'PY2'
import importlib.util, json, subprocess, sys, tempfile
from pathlib import Path

spec = importlib.util.spec_from_file_location("inst", "scripts/hooks/install-claude-status-hooks.py")
m = importlib.util.module_from_spec(spec); spec.loader.exec_module(m)

# The pure seam, both directions. A handler missing the discriminator is
# unsupported; one carrying it is not.
assert m.unsupported_events("case $notification_type in") == [], "a handler WITH the discriminator must be accepted"
assert m.unsupported_events("no discriminator here") == ["Notification"], "a handler without it must be refused"
# Unreadable is not silently 'fine': read_hook_source reports None and the
# caller decides, rather than this function inventing an empty source.
assert m.read_hook_source("/nonexistent/hook-report.sh") is None
print("ok   the handler-support seam accepts and refuses on the discriminator")

with tempfile.TemporaryDirectory() as d:
    d = Path(d)
    settings = d / "settings.json"
    old, new = d / "old.sh", d / "new.sh"
    old.write_text("#!/bin/sh\necho old\n")
    new.write_text("#!/bin/sh\ncase $notification_type in permission_prompt) : ;; esac\n")

    settings.write_text("{}")
    r = subprocess.run([sys.executable, "scripts/hooks/install-claude-status-hooks.py",
                        "--settings", str(settings), "--hook-path", str(old)],
                       capture_output=True, text=True)
    assert r.returncode != 0, r
    assert "refusing to wire Notification" in r.stderr, r.stderr
    assert "install.sh" in r.stderr, "the remedy must name the command that ships the handler"
    assert settings.read_text() == "{}", "a refusal must not half-write settings"
    print("ok   an unsupported handler is refused BEFORE settings are written")

    settings.write_text("{}")
    r = subprocess.run([sys.executable, "scripts/hooks/install-claude-status-hooks.py",
                        "--settings", str(settings), "--hook-path", str(new)],
                       capture_output=True, text=True)
    assert r.returncode == 0, r
    hooks = json.loads(settings.read_text())["hooks"]
    assert "Notification" in hooks, sorted(hooks)
    print("ok   a supported handler still wires Notification")
PY2

# MO-3622: on an Apple Silicon Mac whose pane tree is translated, the hook
# re-execs natively so its ~20 forks stop paying the Rosetta tax (12x CPU each,
# measured). The probe is a fake tmux that records whether ITS OWN process is
# translated: tmux is the one child the hook always starts on this path, and the
# universal `sysctl` it runs inherits the hook's architecture preference. Only
# meaningful when this test itself runs translated on arm64 hardware; anywhere
# else there is nothing to prove, and saying so beats a vacuous pass.
if [ "$(/usr/sbin/sysctl -n sysctl.proc_translated 2>/dev/null || echo 0)" = 1 ] \
   && [ "$(/usr/sbin/sysctl -n hw.optional.arm64 2>/dev/null || echo 0)" = 1 ]; then
  mkdir -p "$TMP/probe-bin"
  cat > "$TMP/probe-bin/tmux" <<'SH'
#!/bin/sh
printf '%s\n' "$(/usr/sbin/sysctl -n sysctl.proc_translated)" >> "$HOOK_TMUX_CALLS"
printf '%s\n' amux-nativearch
SH
  chmod +x "$TMP/probe-bin/tmux"
  for mode in native optout; do
    rm -f "$TMP/arch-calls"
    if [ "$mode" = optout ]; then OPT=0; else OPT=1; fi
    HOME="$TMP/home" PATH="$TMP/probe-bin:$PATH" AMUX_URL="$URL" AMUX_SESSION= TMUX_PANE=%1 \
      AMUX_NATIVE_ARCH=$OPT HOOK_TMUX_CALLS="$TMP/arch-calls" \
      bash scripts/hooks/hook-report.sh active prompt-hook <<<'{}'
    got="$(head -1 "$TMP/arch-calls")"
    if [ "$mode" = native ]; then
      [ "$got" = 0 ] || { echo "FAIL hook children still translated (proc_translated=$got); the native re-exec did not take" >&2; exit 1; }
    else
      [ "$got" = 1 ] || { echo "FAIL AMUX_NATIVE_ARCH=0 must restore the inherited (translated) arch, got proc_translated=$got" >&2; exit 1; }
    fi
  done
  echo "ok   hook re-execs natively on a translated tree, and AMUX_NATIVE_ARCH=0 opts out"
else
  echo "skip hook native re-exec: this run is not a translated shell on arm64 hardware, so there is no Rosetta tax to remove"
fi

echo "ok   all shipped status-hook durability regressions passed"
