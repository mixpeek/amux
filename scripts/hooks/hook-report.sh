#!/bin/bash
# amux report hook (AMUX-2829). Reads Claude Code's hook payload on STDIN,
# extracts the transcript path, and reports REAL context usage with the state.
#
# WHY THIS EXISTS: the hooks used to POST a fixed body with no tokens, so the
# server never knew any lane's context size. Nothing could emit ContextLow, so
# orchestrator/compaction.rs's policy was NEVER CALLED and lanes ran to the wall
# and stopped. The owner, 2026-08-10: "theres no reason amux should ever stop."
#
# Fails open in every direction: no stdin, no transcript, no python -> report
# the state anyway with tokens omitted. A liveness report is worth more than a
# token count, and this must never be the reason a hook fails.
# MODE is either a main-turn state or one of the two event-driven subagent
# lifecycle modes. Claude Code exposes SubagentStart/SubagentStop directly;
# routing both through this one canonical reporter keeps attribution,
# conversation adoption, endpoint resolution and failure logging identical.
#
# ATE-45: lifecycle delivery is a durable FIFO, and main-turn state is a
# durable latest-wins row. A server rebuild used to turn either into a one-shot
# http=000 log line, leaving the authoritative state false until another hook
# happened or its trust window expired. The detached drain below survives the
# hook invocation and retries the same row after response loss. Lifecycle edges
# keep order; a newer main state replaces the older row so replayed idle can
# never overwrite a later active turn. The hook still always exits zero: amux
# must never block the model.
# NATIVE ARCH (MO-3622). This script runs on every tool call of every lane
# (about 8 times a second across the fleet) and forks ~20 processes per run.
# On an Apple Silicon Mac whose tmux server is an Intel build, the whole pane
# tree inherits x86_64 and runs under Rosetta, where each of those forks costs
# about 12x the CPU of a native one (measured 2026-09-26: 400 spawns = 7.7 CPU-s
# translated, 0.65 native; this script 0.6 s CPU and 0.7 s wall per call
# translated, 0.14 s and 0.17 s native). Re-exec ONCE under `arch -arm64
# -x86_64`: native wherever a native slice exists, unchanged for an Intel-only
# bash. Never on an Intel Mac, whose arch refuses -arm64 and exits 1. stdin and argv pass through untouched, so
# the payload the harness pipes in still reaches the `cat` below. `execfail`
# keeps a failed exec from ending a script whose contract is to never be the
# reason a hook fails; the guard variable stops a loop. AMUX_NATIVE_ARCH=0 opts
# out. The bash builtins $OSTYPE/$HOSTTYPE decide, so a native run pays nothing.
# The launching server's home, so a private test server's workers report to it
# and never to the real server named by ~/.amux/endpoint.json (2026-11-02).
AH="${AMUX_HOME:-$HOME/.amux}"
case "$OSTYPE:$HOSTTYPE" in
  darwin*:x86_64)
    if [ "${AMUX_NATIVE_ARCH:-1}" != 0 ] && [ -z "${_AMUX_NATIVE_REEXEC:-}" ] && [ -x /usr/bin/arch ] \
       && [ "$(/usr/sbin/sysctl -n hw.optional.arm64 2>/dev/null)" = 1 ]; then
      export _AMUX_NATIVE_REEXEC=1
      shopt -s execfail
      exec /usr/bin/arch -arm64 -x86_64 "$BASH" "$0" "$@"
    fi
    ;;
esac
# ONE PROCESS PER STEP (MSG-162392, 2026-12-22). A report started 14 processes and
# runs on every tool call of every lane; it now starts 4. `$(exec cmd)` runs cmd
# in the substitution's own process where `$(cmd 2>/dev/null)` starts a second
# one, and the builtins `read` and `[ -d ]` stand in for sed, printf and mkdir.
if [ "${1:-}" = "--drain-subagents" ]; then
  exec /usr/bin/python3 - "${2:-}" "${3:-}" "${4:-}" "${5:-lifecycle_queue}" <<'PY'
import fcntl,json,os,ssl,sys,tempfile,time,urllib.error,urllib.request
queue,url,session,queue_kind=sys.argv[1:5]
if not queue or not url or not session: raise SystemExit(0)
if queue_kind not in ("lifecycle_queue","state_queue"): queue_kind="lifecycle_queue"
lock=queue+".drain.lock"
os.makedirs(os.path.dirname(queue),mode=0o700,exist_ok=True)
lf=open(lock,"a+")
# A replacement drain can start while the prior drain is between its final
# empty read and releasing this lock. Wait briefly for that handoff instead of
# losing the only wakeup for a final SubagentStop. A drain retrying a real
# outage holds the lock far longer than this bound, so ordinary hooks do not
# accumulate an unbounded pile of waiting processes.
lock_deadline=time.monotonic()+3.0
while True:
    try:
        fcntl.flock(lf,fcntl.LOCK_EX|fcntl.LOCK_NB)
        break
    except BlockingIOError:
        if time.monotonic() >= lock_deadline: raise SystemExit(0)
        time.sleep(.05)

def corrupt_note(preserved,exc):
    path=os.path.join(os.environ.get("AMUX_HOME") or os.path.expanduser("~/.amux"),"logs/hook-report-failures.log")
    try:
        os.makedirs(os.path.dirname(path),exist_ok=True)
        with open(path,"a") as stream:
            stream.write(time.strftime("%Y-%m-%dT%H:%M:%SZ",time.gmtime())+
                f" {session} {queue_kind}=corrupt verdict=preserved_corrupt_queue "+
                f"queue={queue} preserved={preserved} error={type(exc).__name__}\n")
    except Exception: pass

def locked_rows(change=None,release_on_empty=False):
    qlock=queue+".lock"
    with open(qlock,"a+") as guard:
        fcntl.flock(guard,fcntl.LOCK_EX)
        try:
            with open(queue) as stream: rows=json.load(stream)
            if not isinstance(rows,list) or any(
                not isinstance(row,dict) or not isinstance(row.get("body"),dict)
                for row in rows
            ):
                raise ValueError("invalid lifecycle queue schema")
        except FileNotFoundError:
            rows=[]
        except Exception as exc:
            preserved=queue+f".corrupt.{time.time_ns()}"
            try: os.replace(queue,preserved)
            except FileNotFoundError: preserved="missing-before-preserve"
            except Exception as move_exc:
                preserved=queue+f":preserve_failed:{type(move_exc).__name__}"
            corrupt_note(preserved,exc)
            rows=[]
        if change is not None:
            rows=change(rows)
            fd,tmp=tempfile.mkstemp(prefix="queue.",dir=os.path.dirname(queue))
            try:
                os.fchmod(fd,0o600)
                with os.fdopen(fd,"w") as stream:
                    json.dump(rows,stream,separators=(",",":")); stream.write("\n")
                    stream.flush(); os.fsync(stream.fileno())
                os.replace(tmp,queue)
            except BaseException:
                try: os.unlink(tmp)
                except FileNotFoundError: pass
                raise
        # Close the enqueue-vs-exit race: release the drain ownership while
        # still holding the queue lock after the definitive empty read. A
        # producer cannot append and launch its replacement until this drain
        # lock is available to that replacement.
        if release_on_empty and not rows:
            fcntl.flock(lf,fcntl.LOCK_UN)
        return rows

def note(kind,row,code,attempt):
    path=os.path.join(os.environ.get("AMUX_HOME") or os.path.expanduser("~/.amux"),"logs/hook-report-failures.log")
    try:
        os.makedirs(os.path.dirname(path),exist_ok=True)
        with open(path,"a") as stream:
            verdict=("non_retryable_http" if kind == "dead_letter" else
                     "replayed_state" if kind == "delivered" else "retryable")
            stream.write(time.strftime("%Y-%m-%dT%H:%M:%SZ",time.gmtime())+
                f" {session} source={row.get('body',{}).get('source','subagent-hook')} url={url} "+
                f"http={code} {queue_kind}={kind} attempt={attempt} verdict={verdict} "+
                f"event_id={row.get('event_id','')} "+
                f"lifecycle_session={row.get('body',{}).get('session_id','')} "+
                f"agent_id={row.get('body',{}).get('agent_id','')} "+
                f"event={row.get('body',{}).get('subagent','')} "+
                f"state={row.get('body',{}).get('state','')}\n")
    except Exception: pass

ctx=ssl._create_unverified_context()
retry_failures=0
while True:
    rows=locked_rows(release_on_empty=True)
    if not rows: raise SystemExit(0)
    row=rows[0]
    attempt=max(0,int(row.get("attempts",0)))+1
    body=dict(row.get("body") or {})
    body["delivery_attempt"]=attempt
    code="000"
    try:
        # The first ATE-45 build persisted the server root in each queue row.
        # A queue surviving that build must heal under the corrected hook, so
        # stale row metadata never overrides this invocation's canonical route.
        req=urllib.request.Request(url,
            data=json.dumps(body,separators=(",",":")).encode(),method="POST",
            headers={"Content-Type":"application/json","X-Amux-Session":session,
                     **({"X-Amux-Worker-Token":os.environ["AMUX_WORKER_TOKEN"]} if os.environ.get("AMUX_WORKER_TOKEN") else {})})
        with urllib.request.urlopen(req,timeout=3,context=ctx) as response:
            code=str(response.status)
            response.read()
    except urllib.error.HTTPError as exc:
        code=str(exc.code)
    except Exception:
        code="000"
    if code.startswith("2"):
        event_id=row.get("event_id","")
        def delivered(current):
            if current and current[0].get("event_id","")==event_id: return current[1:]
            return current
        locked_rows(delivered)
        if queue_kind == "state_queue" and attempt > 1:
            note("delivered",row,code,attempt)
        retry_failures=0
        continue
    retryable_4xx={"408","409","425","429"}
    if code.startswith("4") and code not in retryable_4xx:
        note("dead_letter",row,code,attempt)
        event_id=row.get("event_id","")
        def dead_letter(current):
            if current and current[0].get("event_id","")==event_id: return current[1:]
            return current
        locked_rows(dead_letter)
        retry_failures=0
        continue
    def failed(current):
        if current and current[0].get("event_id","")==row.get("event_id",""):
            current[0]["attempts"]=attempt
        return current
    locked_rows(failed)
    if attempt in (1,5,15,45,90): note("retrying",row,code,attempt)
    retry_failures+=1
    if retry_failures >= 90: raise SystemExit(0)
    time.sleep(2)
PY
  exit 0   # reached only when the exec itself failed
fi
MODE="${1:-idle}"; SRC="${2:-stop-hook}"
DERIVED=0
# Outside a worker, an unqualified tmux display-message names the last selected
# session, not this process. Never let an intake/helper Claude hook mark an
# unrelated Codex project executor busy or adopt its conversation identity.
if [ -z "$AMUX_SESSION" ] && [ -n "${TMUX_PANE:-}" ]; then
  # MR-43: the var can go missing INSIDE a lane that IS running in its
  # amux-launched pane (spawn always injects it — session_verbs.rs — so this
  # is loss in-process, not absence at launch). Recover it from tmux so the
  # lane is not invisible to its own liveness report, and flag the recovery
  # in the body so /api/logs/analyze can count how often this happens instead
  # of a human noticing a lane that silently never reported.
  TNAME=$(tmux display-message -p -t "$TMUX_PANE" '#S' 2>/dev/null)
  case "$TNAME" in
    amux-*) export AMUX_SESSION="${TNAME#amux-}"; DERIVED=1 ;;
  esac
fi
# AMUX-4033: a STALE $AMUX_SESSION, which the empty check above cannot see.
#
# Renaming a running worker moves its env file and renames its tmux session,
# then re-exports AMUX_SESSION into the tmux SESSION environment — and that only
# reaches panes started afterwards. The agent already running keeps the OLD name
# for its entire life, so every report it sends names a session that no longer
# exists. Measured 2026-09-02, one minute after leadership-coaching became
# leadership-coach: `leadership-coaching source=prompt-hook http=404` and
# `source=stop-hook http=404`, while tmux itself already read leadership-coach.
# The worker looked renamed and was quietly reporting nothing.
#
# The correction is NARROW on purpose: only when the claimed name has NO session
# file AND the pane's own name HAS one. That covers the rename and the typo this
# file's own POST block describes (4h15m as `amax-gtm`, 138 reports, every one a
# 404, zero 200s). It cannot capture a deliberate cross-session claim, because
# there the claimed session exists and this leaves it alone.
CORRECTED=0
if [ -n "$AMUX_SESSION" ] && [ -n "${TMUX_PANE:-}" ] && [ ! -f "$AH/sessions/$AMUX_SESSION.env" ]; then
  _TN=$(tmux display-message -p -t "$TMUX_PANE" '#S' 2>/dev/null)
  case "$_TN" in
    amux-*)
      _TRUE="${_TN#amux-}"
      if [ "$_TRUE" != "$AMUX_SESSION" ] && [ -f "$AH/sessions/$_TRUE.env" ]; then
        STALE_FROM="$AMUX_SESSION"
        export AMUX_SESSION="$_TRUE"
        CORRECTED=1
      fi
      ;;
  esac
fi
[ -n "$AMUX_SESSION" ] || exit 0
# A Chat tab runs its own Claude with AMUX_SESSION=<worker>@chat. It is not a
# worker and has no status the server tracks, so its reports were 404 "is
# <worker>'s Chat tab, not a worker", about 460 a day from 16 tabs (AF-1101).
# Converse's sidecar and the named ones (@converse, @sc-<id>) are the same.
case "$AMUX_SESSION" in *@*) exit 0 ;; esac
# ISOLATED WORKERS (AMUX-3232). An isolated worker has AMUX_SESSION stripped at
# spawn, so DERIVED=1 is the discriminator. But "derived" also covers a real lane
# that lost its env var mid-run (the original MR-43 case). The two are separated
# by CC_ISOLATED in the session file: an isolated worker set it intentionally, a
# real lane that lost its var did not. Skip reporting for isolated workers only —
# a real lane that derived its session still gets a liveness report.
if [ "$DERIVED" = "1" ]; then
  _SF="$AH/sessions/$AMUX_SESSION.env"
  if grep -qE '^CC_ISOLATED="?1"?' "$_SF" 2>/dev/null; then
    exit 0
  fi
fi
IN=$(exec cat 2>/dev/null)
E="$AH/endpoint.json"
C=""; L=""
if [ -r "$E" ]; then
  while IFS= read -r _l || [ -n "$_l" ]; do
    case "$_l" in *'"canonical_url":"'*'"'*) C="${_l##*\"canonical_url\":\"}"; C="${C%%\"*}" ;; esac
    case "$_l" in *'"legacy_port":'*) L="${_l##*\"legacy_port\":}"; L="${L%%[!0-9]*}" ;; esac
  done < "$E"
fi
U="${AMUX_URL:-$C}"
case "$U" in *localhost:$L|*127.0.0.1:$L) U="${C:-$U}";; esac
# Any other localhost port endpoint.json does not name is stale too (a reboot
# race left every lane on 8823, 2026-10-05); the CLI heals and logs the same.
case "$U" in *://localhost:*|*://127.0.0.1:*) [ -n "$C" ] && U="$C";; esac
U="${U%/}"
REPORT_URL="$U/api/sessions/$AMUX_SESSION/report"
# AMUX-4024: THE SUBAGENT LIFECYCLE PRODUCER.
#
# `subagent_event_post` (session_verbs.rs) has accepted {"subagent":"start"} /
# {"subagent":"stop"} since AMUX-3048, and `FleetSignals::subagents_working`
# has read the resulting count ever since. NOTHING EVER SENT ONE. Measured
# 2026-09-02: `subagents_live` was null for 125 of 125 lanes, so the durable
# signal that whole cluster (AMUX-2646/2904/2959/2952/3022/3030/3047) was
# built around had a reader, a store, a test and no producer — the same shape
# this file's own `active_model` comment describes thirty lines below.
#
# That is also why the count could not simply be switched on: an mtime cannot
# tell "thinking, will write in 90s" from "finished 30s ago", and with no
# events there was nothing better to prefer. Two live specimens, one in each
# direction, on the same afternoon: tailspin read IDLE while blocked on a
# background agent, and mvs-pitr read WORKING with an AGENTS badge over an
# empty composer, its subagents long finished and their transcripts still
# inside the 240s window.
#
# THE MATCHER IS ANCHORED (`^(Task|Agent)$`) and that is load-bearing. Claude
# Code matches the matcher against the TOOL NAME as an unanchored regex, and
# `TaskOutput` and `TaskStop` are separate tools you call WHILE polling
# background work — a bare `Task|Agent` matches both, so every poll of a running
# agent would have incremented the count again and pinned the lane WORKING. That
# is the exact false-WORKING this card is fixing, reintroduced by its own fix.
#
# A subagent event says nothing about the main turn, so this branch skips the
# transcript/token extraction entirely and posts only the lifecycle fact. It
# reuses the POST + failure-logging below rather than adding a second sender,
# so a refused subagent event is visible in the same log as every other
# refused report.
# BOTH SPELLINGS ARE ACCEPTED, and that is not politeness. Two independent
# implementations of this producer landed on the same day: this one uses
# `subagent:start` (colon) and #182 used `subagent-start` (hyphen). The
# settings.json wired on this box and verified live calls the COLON form, so
# dropping it would silently stop the counting — the hook would post
# {"state":"subagent:start"}, the server would refuse it, and the only symptom
# would be lanes reading WORKING for four minutes again.
case "${MODE/subagent-/subagent:}" in
  blocked)
    # NOTIFICATION FIRES FOR SEVERAL THINGS AND ONLY ONE OF THEM IS "a human is
    # being asked" (AMUX-4723). The event's own payload carries the
    # discriminator: `hook_event_name:"Notification" ... notification_type:<t>`,
    # where t is one of permission_prompt, idle_prompt, auth_success,
    # elicitation_dialog, agent_needs_input, agent_completed and others
    # (verified against the installed 2.1.274 bundle, not inferred).
    #
    # `idle_prompt` is the dangerous one: it fires ~60s after Claude finishes
    # when nobody has typed. Reporting THAT as blocked would mark every quiet
    # lane unreachable to automation for the 24h `blocked` trust window
    # (sessions_legacy.rs:137), which is a far worse failure than the one this
    # card fixes. So the state is claimed ONLY on the one type that means it.
    #
    # FAILS CLOSED, deliberately, and this is the direction that matters: an
    # unrecognised or empty payload exits without reporting, leaving today's
    # behaviour exactly as it is. Being unable to prove a human is waiting must
    # never be reported as a human waiting.
    case "$IN" in
      *'"notification_type":"permission_prompt"'*|*'"notification_type": "permission_prompt"'*) ;;
      *) exit 0 ;;
    esac
    ;;
  subagent:reset)
    # SessionStart fires for startup, resume AND compact, and only the first two
    # mean a NEW process. A compact keeps the same process, so its background
    # agents are still running and zeroing the count here would invent the very
    # false-idle this card is fixing. Skip on compact; the payload says which.
    case "$IN" in
      *'"source":"compact"'*|*'"source": "compact"'*) exit 0 ;;
    esac
    ;;
esac
BODY=$(exec /usr/bin/python3 -c '
import json,sys,os,time,uuid
raw=sys.stdin.read()
mode,src=sys.argv[1],sys.argv[2]
norm=mode.replace("subagent-","subagent:",1)
if norm.startswith("subagent:"):
    out={"subagent":norm.split(":",1)[1],"source":src}
else:
    out={"state":mode,"source":src}
out["provider"]="claude"
h={}; tp=""; nlines=0; err=""
try:
    h=json.loads(raw) if raw.strip() else {}
    tp=h.get("transcript_path") or ""
    m=h.get("model") or {}
    if isinstance(m,dict): m=m.get("id") or m.get("display_name") or ""
    if m: out["model"]=m
    # CONVERSATION ID (AMUX-2936, 2026-08-15). Free: already in the payload we
    # parse. It closes the blind-cotenant window in the staged-commit guard.
    #
    # The guard calls a lane BLIND when it cannot resolve that lane transcript,
    # and blind is the ONLY class where a commit absorbing another session work
    # passes silently: foreign exits 1 and blocks, unclaimed does not. Measured
    # 2026-08-15, 321 blind warnings in 8h53m on ~/Dev/mixpeek, 304 naming ONE
    # running lane whose meta carried an empty cc_conversation_id. The server
    # was scanning 162 transcript files to re-derive an id the harness hands us
    # on stdin and we dropped on the floor.
    #
    # Sent from HERE because the server cannot derive it safely: ~/Dev/mixpeek
    # hosts ~30 lanes, so "newest jsonl in the project dir" is whichever
    # neighbour spoke last. On 2026-08-09 that stamped the amux lane with the
    # LIVE conversation of amux-rust. The harness knows; nothing else does.
    #
    # NO APOSTROPHES ANYWHERE IN THIS BLOCK. The whole python program is a
    # single-quoted shell argument, so one apostrophe ends it and the file dies
    # with "unexpected EOF while looking for matching )". Adding this comment
    # did exactly that on the first attempt, and a broken hook-report.sh breaks
    # state reporting for every already-running lane, since amux-report.sh
    # execs this path.
    sid=h.get("session_id") or ""
    if not sid and tp and tp.endswith(".jsonl"):
        sid=os.path.basename(tp)[:-6]
    if sid: out["session_id"]=sid
    # TOOL AUDIT (2026-10-27). A PostToolUse payload names the tool and its
    # input; the server writes one _amux_tool_events row from it, so every
    # Bash, Edit or WebFetch call a worker makes can be triaged later. Only
    # a short summary of the input goes out (the command, the path, the url),
    # never the tool output. tool_response is present only after the call.
    tn=h.get("tool_name") or ""
    if tn and "tool_response" in h and "subagent" not in out:
        ti=h.get("tool_input") if isinstance(h.get("tool_input"),dict) else {}
        keys=("command","file_path","path","url","pattern","query","description","notebook_path","skill","subagent_type")
        summ=" ".join(str(ti.get(k)) for k in keys if ti.get(k) not in (None,""))
        if not summ: summ="keys:"+",".join(sorted(ti.keys()))[:120]
        tr=h.get("tool_response")
        bad=isinstance(tr,dict) and bool(tr.get("is_error") or tr.get("interrupted") or tr.get("error"))
        code=None
        if isinstance(tr,dict):
            for k in ("exit_code","exitCode","returnCode","code"):
                if isinstance(tr.get(k),int): code=tr.get(k); break
        if code not in (None,0): bad=True
        out["tool"]={"name":tn,"input":summ[:400],"ok":not bad,"exit_code":code,"use_id":h.get("tool_use_id") or "","agent_id":h.get("agent_id") or ""}
    if "subagent" in out:
        sub=out.get("subagent") or ""
        aid=h.get("agent_id") or h.get("agentId") or ""
        if aid: out["agent_id"]=str(aid)
        out["event_ts"]=time.time()
        native=h.get("event_id") or h.get("eventId") or ""
        if native:
            event_id=str(native)
        elif sub != "reset" and sid and aid:
            # Provider lifecycle identity: stable across a duplicate hook
            # callback and across a response-loss retry.
            event_id=f"{sid}:{aid}:{sub}"
        elif sub == "reset":
            # The same conversation may be resumed by a NEW process. Each
            # SessionStart is therefore a distinct reset; response-loss retries
            # keep this generated id in the durable queue row below.
            event_id=(sid or os.environ.get("AMUX_SESSION",""))+f":reset:{time.time_ns()}"
        else:
            # No provider identity means no safe equivalence relation. Two
            # empty-payload starts may be two concurrent agents, so each hook
            # invocation gets a distinct id; retries reuse the queued body.
            event_id=f"anonymous:{time.time_ns()}:{os.getpid()}:{uuid.uuid4().hex}"
        out["event_id"]=event_id
except Exception as e:
    err="payload:"+type(e).__name__
# Malformed provider JSON is still one lifecycle invocation. It must not fall
# through with an empty dedupe key, because two malformed starts may represent
# two concurrent agents just as two valid empty objects do.
if "subagent" in out and not out.get("event_id"):
    out["event_ts"]=time.time()
    out["event_id"]=f"anonymous:{time.time_ns()}:{os.getpid()}:{uuid.uuid4().hex}"
# TRANSCRIPT READ GETS ITS OWN try (2026-08-11). It used to sit inside the outer
# one, so a missing or unreadable transcript threw straight past the diagnostic
# below — skipping the log in exactly the case the log exists to explain. Caught
# by building a failing payload and checking the log stayed empty, which is the
# only way that class of hole shows up: everything looked like it ran.
if tp and "subagent" not in out:
    try:
        tot=0
        # MODEL FROM THE TRANSCRIPT, not only from the hook payload: the payload
        # shape is the harness own and may or may not carry it, while every
        # assistant message records the model it was produced by. This is the
        # field /api/sessions turns into active_model (AMUX-2828) — the consumer
        # has always existed (sessions_legacy.rs:1292); nothing ever sent it, so
        # the dashboard fell back to CC_FLAGS, the model amux ASKED for at spawn.
        # social-media showed "opus" while running Fable 5 AND rate-limited on it.
        # FROM THE END (2026-12-26). Only the last model and the last usage are wanted,
        # and this read every line from the first: up to 1.26 GB for one report, on every
        # tool call of every worker, on a Mac at load 222. Lines are taken newest first in
        # blocks, and the read stops when it has both, or after 64 MB.
        def newest(path,block=262144,most=67108864):
            with open(path,"rb") as f:
                at=f.seek(0,2); low=max(0,at-most); rest=b""
                while at>low:
                    n=min(block,at-low); at-=n; f.seek(at)
                    parts=(f.read(n)+rest).split(b"\n"); rest=parts[0]
                    for x in reversed(parts[1:]): yield x
                    block=min(block*2,8388608)
                if at==0: yield rest
        gotm=gotu=False
        for l in newest(tp):
            if gotm and gotu: break
            if not l.strip(): continue
            nlines+=1
            if b"\"model\"" not in l and b"\"usage\"" not in l: continue
            try:
                d=json.loads(l)
                msg=d.get("message") or {}
                mm=msg.get("model")
                u=msg.get("usage") or d.get("usage")
            except Exception: continue
            if mm and not gotm: out["model"]=mm; gotm=True
            if isinstance(u,dict) and not gotu:
                tot=(u.get("input_tokens",0)+u.get("cache_read_input_tokens",0)
                     +u.get("cache_creation_input_tokens",0)+u.get("output_tokens",0)); gotu=True
        if tot: out["tokens"]=tot
    except Exception as e:
        err="transcript:"+type(e).__name__
# WHY-IT-FAILED DIAGNOSTIC. model reached 2 of 42 reporting lanes and tokens 1
# of 42, and nothing could say WHICH step dropped them: absent transcript_path,
# unreadable file, and a transcript carrying neither field all produced the
# identical empty report. Written only when something is missing, so it
# self-extinguishes as this gets fixed instead of growing across 47 lanes.
if "subagent" not in out and (not out.get("model") or not out.get("tokens")):
    try:
        d2={"s":os.environ.get("AMUX_SESSION",""),"src":src,"keys":sorted(h.keys())[:12],
            "tp":bool(tp),"tp_exists":bool(tp) and os.path.exists(tp),"lines":nlines,
            "err":err,"got_model":bool(out.get("model")),"got_tokens":bool(out.get("tokens"))}
        lg=os.path.join(os.environ.get("AMUX_HOME") or os.path.expanduser("~/.amux"),"logs/hook-extract.jsonl")
        if os.path.exists(lg) and os.path.getsize(lg)>2000000: os.remove(lg)
        with open(lg,"a") as f: f.write(json.dumps(d2)+"\n")
    except Exception: pass
print(json.dumps(out))
' "$MODE" "$SRC" <<<"$IN" 2>/dev/null)
# One parser above now owns both subagent spellings, reset, conversation
# attribution, and main-turn reports. Keeping a fast hand-built JSON branch for
# subagents dropped the hook payload's session_id and made subagent status less
# attributable than the parent status it augments.
[ -n "$BODY" ] || BODY="{\"state\":\"$MODE\",\"source\":\"$SRC\"}"
# Surgery, not a third JSON encoder: BODY is always a flat object ending in
# "}" (python's json.dumps above, or the fallback literal on this same line),
# so appending before the final brace is safe and avoids a second place this
# script can break on stdin shape (MR-43).
[ "$DERIVED" = "1" ] && BODY="${BODY%\}}, \"amux_session_derived\": true}"
# Same surgery, same reason: a rename that silently de-attributed a lane should
# be COUNTABLE in /api/logs/analyze, not something a human notices weeks later
# by wondering why a worker stopped reporting (ethos rule 4).
[ "$CORRECTED" = "1" ] && BODY="${BODY%\}}, \"amux_session_corrected_from\": \"$STALE_FROM\"}"
# Lifecycle facts are ordered and durable. Main-turn state uses a separate
# singleton queue below: latest-wins replacement prevents an old queued idle
# heartbeat from overwriting a newer active turn.
QD="$AH/hook-report-queue"
QF="$QD/$AMUX_SESSION.json"
case "${MODE/subagent-/subagent:}" in
  subagent:*)
    [ -d "$QD" ] || { mkdir -p "$QD" 2>/dev/null; chmod 700 "$QD" 2>/dev/null || true; }
    QUEUE_NOTE=$(exec /usr/bin/python3 - "$QF" "$BODY" "$REPORT_URL" <<'PY'
import fcntl,json,os,sys,tempfile,time,uuid
path,raw,url=sys.argv[1:4]
try: body=json.loads(raw)
except Exception: raise SystemExit(0)
event_id=str(body.get("event_id") or "")
if not event_id:
    event_id=f"queue-anonymous:{time.time_ns()}:{os.getpid()}:{uuid.uuid4().hex}"
    body["event_id"]=event_id
with open(path+".lock","a+") as guard:
    fcntl.flock(guard,fcntl.LOCK_EX)
    try:
        with open(path) as stream: rows=json.load(stream)
        if not isinstance(rows,list) or any(
            not isinstance(row,dict) or not isinstance(row.get("body"),dict)
            for row in rows
        ):
            raise ValueError("invalid lifecycle queue schema")
    except FileNotFoundError:
        rows=[]
    except Exception as exc:
        preserved=path+f".corrupt.{time.time_ns()}"
        try: os.replace(path,preserved)
        except FileNotFoundError: preserved="missing-before-preserve"
        except Exception as move_exc:
            preserved=path+f":preserve_failed:{type(move_exc).__name__}"
        log=os.path.join(os.environ.get("AMUX_HOME") or os.path.expanduser("~/.amux"),"logs/hook-report-failures.log")
        try:
            os.makedirs(os.path.dirname(log),exist_ok=True)
            with open(log,"a") as stream:
                stream.write(time.strftime("%Y-%m-%dT%H:%M:%SZ",time.gmtime())+
                    f" {os.environ.get('AMUX_SESSION','')} lifecycle_queue=corrupt "+
                    f"verdict=preserved_corrupt_queue queue={path} preserved={preserved} "+
                    f"error={type(exc).__name__}\n")
        except Exception: pass
        rows=[]
    if not any(str(row.get("event_id") or "")==event_id for row in rows):
        rows.append({"event_id":event_id,"body":body,"url":url,"attempts":0})
    try: limit=max(1,min(128,int(os.environ.get("AMUX_HOOK_QUEUE_LIMIT","128"))))
    except Exception: limit=128
    dropped=max(0,len(rows)-limit)
    if dropped: rows=rows[-limit:]
    fd,tmp=tempfile.mkstemp(prefix="queue.",dir=os.path.dirname(path))
    try:
        os.fchmod(fd,0o600)
        with os.fdopen(fd,"w") as stream:
            json.dump(rows,stream,separators=(",",":")); stream.write("\n")
            stream.flush(); os.fsync(stream.fileno())
        os.replace(tmp,path)
    except BaseException:
        try: os.unlink(tmp)
        except FileNotFoundError: pass
        raise
print(f"{len(rows)} {dropped} {limit}")
PY
    )
    if [ -z "$QUEUE_NOTE" ]; then
      D="$AH/logs"; mkdir -p "$D" 2>/dev/null
      printf '%s %s source=%s lifecycle_queue=enqueue_failed fallback=immediate\n' \
        "$(date -u '+%Y-%m-%dT%H:%M:%SZ')" "$AMUX_SESSION" "$SRC" \
        >> "$D/hook-report-failures.log" 2>/dev/null
    else
      set -- $QUEUE_NOTE
    if [ "${2:-0}" -gt 0 ] 2>/dev/null; then
      D="$AH/logs"; mkdir -p "$D" 2>/dev/null
      printf '%s %s source=%s lifecycle_queue=overflow pending=%s dropped=%s limit=%s\n' \
        "$(date -u '+%Y-%m-%dT%H:%M:%SZ')" "$AMUX_SESSION" "$SRC" "${1:-0}" "${2:-0}" "${3:-128}" \
        >> "$D/hook-report-failures.log" 2>/dev/null
    fi
    nohup bash "$0" --drain-subagents "$QF" "$REPORT_URL" "$AMUX_SESSION" \
      </dev/null >/dev/null 2>&1 &
    exit 0
    fi
    ;;
esac
# A durable queue may outlive the detached drain retry window. Any later hook
# is proof the worker is alive and an opportunity to heal it; do not wait for
# another subagent lifecycle edge that may never occur after the final stop.
if [ -s "$QF" ]; then
  nohup bash "$0" --drain-subagents "$QF" "$REPORT_URL" "$AMUX_SESSION" \
    </dev/null >/dev/null 2>&1 &
fi
# Main-turn state has the same outage problem as lifecycle. Wingtip returned to
# a prompt at 15:22, but its Stop hook received http=000 during a rebuild; the
# preceding active report remained authoritative for another 139 seconds. A
# one-row atomic queue preserves the newest state through that outage. The
# shared drain's compare-by-event-id removal means a drain posting an older row
# cannot delete or overtake a newer replacement.
SF="$QD/$AMUX_SESSION.state.json"
[ -d "$QD" ] || { mkdir -p "$QD" 2>/dev/null; chmod 700 "$QD" 2>/dev/null || true; }
STATE_NOTE=$(exec /usr/bin/python3 - "$SF" "$BODY" <<'PY'
import fcntl,json,os,sys,tempfile,time,uuid
path,raw=sys.argv[1:3]
try: body=json.loads(raw)
except Exception: raise SystemExit(0)
event_id=f"state:{time.time_ns()}:{os.getpid()}:{uuid.uuid4().hex}"
with open(path+".lock","a+") as guard:
    fcntl.flock(guard,fcntl.LOCK_EX)
    previous=[]
    try:
        with open(path) as stream: previous=json.load(stream)
        if not isinstance(previous,list) or any(
            not isinstance(row,dict) or not isinstance(row.get("body"),dict)
            for row in previous
        ):
            raise ValueError("invalid state queue schema")
    except FileNotFoundError:
        pass
    except Exception as exc:
        preserved=path+f".corrupt.{time.time_ns()}"
        try: os.replace(path,preserved)
        except FileNotFoundError: preserved="missing-before-preserve"
        except Exception as move_exc:
            preserved=path+f":preserve_failed:{type(move_exc).__name__}"
        log=os.path.join(os.environ.get("AMUX_HOME") or os.path.expanduser("~/.amux"),"logs/hook-report-failures.log")
        try:
            os.makedirs(os.path.dirname(log),exist_ok=True)
            with open(log,"a") as stream:
                stream.write(time.strftime("%Y-%m-%dT%H:%M:%SZ",time.gmtime())+
                    f" {os.environ.get('AMUX_SESSION','')} state_queue=corrupt "+
                    f"verdict=preserved_corrupt_queue queue={path} preserved={preserved} "+
                    f"error={type(exc).__name__}\n")
        except Exception: pass
        previous=[]
    attempts=max(0,int(previous[0].get("attempts",0))) if previous else 0
    # Latest-wins is right for the state, wrong for the tool audit: a burst
    # of tool calls before the drain runs would keep only the last one. Carry
    # every undelivered tool record forward (the server skips a tool_use_id
    # it already has, so a row sent just before this replacement is not
    # counted twice). Capped so a long outage cannot grow the row unbounded.
    carried=[]
    for prev in previous:
        pb=prev.get("body") or {}
        carried+= [t for t in (pb.get("tools_pending") or []) if isinstance(t,dict)]
        if isinstance(pb.get("tool"),dict): carried.append(pb["tool"])
    if carried:
        if len(carried)>200:
            body["tools_dropped"]=int(pb.get("tools_dropped") or 0)+len(carried)-200
        body["tools_pending"]=carried[-200:]
    row={"event_id":event_id,"body":body,"attempts":attempts}
    fd,tmp=tempfile.mkstemp(prefix="state.",dir=os.path.dirname(path))
    try:
        os.fchmod(fd,0o600)
        with os.fdopen(fd,"w") as stream:
            json.dump([row],stream,separators=(",",":")); stream.write("\n")
            stream.flush(); os.fsync(stream.fileno())
        os.replace(tmp,path)
    except BaseException:
        try: os.unlink(tmp)
        except FileNotFoundError: pass
        raise
print(event_id)
PY
)
if [ -n "$STATE_NOTE" ]; then
  nohup bash "$0" --drain-subagents "$SF" "$REPORT_URL" "$AMUX_SESSION" state_queue \
    </dev/null >/dev/null 2>&1 &
  exit 0
fi
D="$AH/logs"; mkdir -p "$D" 2>/dev/null
printf '%s %s source=%s state_queue=enqueue_failed fallback=immediate\n' \
  "$(date -u '+%Y-%m-%dT%H:%M:%SZ')" "$AMUX_SESSION" "$SRC" \
  >> "$D/hook-report-failures.log" 2>/dev/null
# X-Amux-Session stamps the write server-side (AMUX-1768). report_post's own
# comment names its absence as the standing residual: "the shipped hooks send no
# header, so an UNSTAMPED write is still accepted". This IS the shipped hook.
# Status, NOT exit code (AF-100). `curl -s` exits 0 for an HTTP 404 — a 404 is a
# successful HTTP transaction — so `if ! curl` caught only TRANSPORT failures and
# treated every server REJECTION as a delivered report. On 2026-08-19 a lane ran
# for 4h15m with AMUX_SESSION=amax-gtm (a typo for amux-gtm): 138 reports, every
# one a 404 "session not found", zero 200s, and nothing logged here. The block
# below calls itself "THE ONE FAILURE NOTHING ELSE CAN SEE" and could not see it.
#
# `%{http_code}` prints 000 when the transfer never completed, so one branch now
# covers both classes: 000 = could not reach the server (the AMUX-3046 stranded-
# port case this was written for), 4xx/5xx = reached it and was refused.
# Contract rule 10 (AH-387): the lane's minted identity, when it has one.
ID_HDR=()
[ -n "${AMUX_WORKER_TOKEN:-}" ] && ID_HDR=(-H "X-Amux-Worker-Token: $AMUX_WORKER_TOKEN")
CODE=$(curl -sk -m 3 -o /dev/null -w '%{http_code}' \
  -X POST -H 'Content-Type: application/json' ${ID_HDR[@]+"${ID_HDR[@]}"} \
  -H "X-Amux-Session: $AMUX_SESSION" -d "$BODY" \
  "$REPORT_URL" 2>/dev/null) || CODE=000
case "$CODE" in
  2*) ;;
  *)
  # A successful report is visible twice over — in the structured request log and
  # in the stored report's `source` — but a report that never landed reaches no
  # server, so "the hook never ran" and "the hook ran and was refused" are the
  # same silence. That is what a lane stranded on the retired port looks like
  # (AMUX-3046), and it is the reason AMUX-2936 sat unmeasurable: the degraded
  # verdict went back to the hook and was recorded nowhere.
  #
  # Still fails OPEN — this logs and exits 0. A hook that blocks a turn because
  # amux is unreachable would be worse than the silence it replaces.
  D="$AH/logs"; [ -d "$D" ] || mkdir -p "$D" 2>/dev/null
  F="$D/hook-report-failures.log"
  printf '%s %s source=%s url=%s http=%s\n' "$(date -u '+%Y-%m-%dT%H:%M:%SZ')" \
    "$AMUX_SESSION" "$SRC" "$U" "$CODE" >> "$F" 2>/dev/null
  if [ "$(wc -l < "$F" 2>/dev/null || echo 0)" -gt 2000 ]; then
    tail -n 500 "$F" > "$F.tmp" 2>/dev/null && mv "$F.tmp" "$F" 2>/dev/null
  fi
  ;;
esac
exit 0
