#!/usr/bin/env python3
"""The call bridge: amux asks for a call, Twilio places it, and xAI's realtime
voice model holds the conversation (docs/design/phone-calls.md).

    amux ── POST /<secret>/calls ──▶ bridge ── Twilio REST ──▶ phone
                                       ▲  │ call audio (Twilio Media Streams, μ-law 8 kHz)
                                       │  ▼
                                    xAI realtime voice (audio/pcmu, no transcoding)
    amux ◀── events, result (transcript, outcome) ── bridge

It runs where Twilio can reach a WebSocket: the amux tunnel is HTTP long-poll,
so either this runs on a cloud host, or it runs on the Mac with `--tunnel`, where
Tailscale Funnel gives it a public address for as long as it lives (amux starts
that one itself, api/calls_bridge.rs). amux only ever connects OUT to the bridge: it
places a call, long-polls `GET /<secret>/calls/<id>` for the live state and the
result, and posts what to do mid-call to `/control`. amux sends no credential, so
the bridge's address carries a secret path segment (AMUX_CALL_BRIDGE_URL =
https://<host>/<BRIDGE_SECRET>). Twilio's requests carry a per-call key instead.

Mid-call the agent can press keys (phone menus), ask the owner a question and
hold for the answer, and hand the call to the owner's phone.

Environment:
  XAI_API_KEY, TWILIO_ACCOUNT_SID, TWILIO_AUTH_TOKEN
  BRIDGE_PUBLIC_URL   https://<host> as Twilio reaches this bridge
  BRIDGE_SECRET       the path segment amux's requests carry
  BRIDGE_PORT         default 8790
  BRIDGE_FAKE_DIAL=1  tests: no Twilio REST; the test plays the phone over /media
  XAI_REALTIME_MODEL  default grok-voice-latest
  XAI_REALTIME_URL    default wss://api.x.ai/v1/realtime (tests point it at a stand-in)
  XAI_REASONING       high or none; unset leaves the model's default
  BRIDGE_IDLE_EXIT_S  exit after this long with no call (amux's on-demand bridge)
  XAI_SUMMARY_MODEL   default grok-4.3

Every line it logs about a call starts with `verdict=` so a sweep finds it.
"""
import asyncio
import base64
import json
import logging
import math
import os
import re
import secrets
import shutil
import signal
import socket
import sys
import time

from xml.sax.saxutils import escape

import aiohttp
from aiohttp import web

log = logging.getLogger("call-bridge")
XAI = "https://api.x.ai/v1"
TWILIO = "https://api.twilio.com/2010-04-01"
RESULT_STATUSES = {"completed", "no_answer", "busy", "failed", "canceled"}
# Twilio's CallStatus, as amux names it.
TWILIO_END = {"completed": "completed", "busy": "busy", "no-answer": "no_answer", "failed": "failed", "canceled": "canceled"}

END_CALL_TOOL = {
    "type": "function",
    "name": "end_call",
    "description": "Hang up. Call this once the goal is done or cannot be done, after saying goodbye.",
    "parameters": {
        "type": "object",
        "properties": {
            "outcome": {"type": "string", "description": "One line: what was achieved, e.g. 'Booked: table for 2, Fri 7pm, under the owner'."},
            "summary": {"type": "string", "description": "Two or three sentences on how the call went and anything the worker must follow up."},
        },
        "required": ["outcome"],
    },
}


PRESS_KEYS_TOOL = {
    "type": "function",
    "name": "press_keys",
    "description": "Press phone keys, for an automated menu or an extension. Say nothing while the tones play.",
    "parameters": {
        "type": "object",
        "properties": {"keys": {"type": "string", "description": "0-9, * and #. Use w for a half second pause, e.g. '1w204#'."}},
        "required": ["keys"],
    },
}
ASK_WORKER_TOOL = {
    "type": "function",
    "name": "ask_worker",
    "description": ("Look up a fact in the records behind this call: the amux worker you are calling for knows the "
                    "background, files and history. Use it before saying you do not know. Tell the other side you are "
                    "checking; the answer arrives as a message, usually within half a minute."),
    "parameters": {
        "type": "object",
        "properties": {"question": {"type": "string", "description": "One self-contained question."}},
        "required": ["question"],
    },
}
ASK_OWNER_TOOL = {
    "type": "function",
    "name": "ask_owner",
    "description": ("Ask the person you are calling for to decide something you were not told you may agree to. First tell the other "
                    "side you need a moment to check. The answer arrives as a message; until then keep them company briefly."),
    "parameters": {
        "type": "object",
        "properties": {"question": {"type": "string", "description": "One short question that can be answered in a few words."}},
        "required": ["question"],
    },
}
TRANSFER_TOOL = {
    "type": "function",
    "name": "transfer_to_owner",
    "description": ("Hand this call to the person you are calling for, on their own phone. Use it when the other side "
                    "insists on speaking to them. Tell the other side you are connecting them first."),
    "parameters": {"type": "object", "properties": {}},
}
ASK_TIMEOUT_S = 90
KEEP_FINISHED_S = 3600        # a finished call stays readable: the Mac may be asleep when it ends

# Whatever amux sends, the person who answers hears first that this is an AI.
DISCLOSE = ("\n\nRule of this line: your first sentence on the call says plainly that you are an AI assistant "
            "and on whose behalf you are calling, using the words \"AI assistant\".\n"
            "If a recording or an automated menu answers, listen to the options and use press_keys. If it is voicemail, "
            "wait for the tone, leave one short message with who you are calling for and why, then call end_call "
            "with an outcome that starts \"Voicemail:\". On hold music, stay silent until a person speaks.")


def env(k, d=""):
    return os.environ.get(k, d).strip()


class Call:
    def __init__(self, req):
        self.id = req["call_id"]
        self.to = req["to"]
        self.frm = req.get("from") or env("TWILIO_FROM")
        self.instructions = req.get("instructions") or ""
        self.voice = (req.get("voice") or "ara").lower()
        self.max_minutes = float(req.get("max_minutes") or 10)
        # Optional: an amux with a public address can also be told. The result it
        # can always fetch is the one in the snapshot.
        self.result_url = req.get("result_url") or ""
        self.events_url = req.get("events_url") or (self.result_url.rsplit("/", 1)[0] + "/events" if self.result_url else "")
        self.token = req.get("result_token") or ""
        self.worker = req.get("worker") or ""
        self.transfer_to = req.get("transfer_to") or ""
        self.key = secrets.token_urlsafe(24)
        self.sid = ""
        self.answered_at = None
        self.media_on = 0             # media streams open now: a failed transfer opens a second one
        self.phase = "dialing"
        self.rev = 0
        self.changed = asyncio.Event()
        self.result = None
        self.xai = None               # the live model session, while there is one
        self.responding = False       # the model is generating; response.create waits for it
        self.want_response = False
        self.question = None          # {id, text}: what the agent is waiting on
        self.transfer = ""            # "", ringing, failed, connected
        self.tones_until = 0.0
        self.t0 = time.time()
        self.transcript = []          # [{who, text, t}]
        self.outcome = ""
        self.summary = ""
        self.reported = False
        self.error = ""
        self.end_status = ""          # Twilio's own word for how the call ended, when it said
        self.hangup = asyncio.Event()

    def touch(self):
        self.rev += 1
        self.changed.set()
        self.changed = asyncio.Event()

    def act(self, action, text="", **extra):
        """A thing that happened on the call that nobody said."""
        self.transcript.append({"who": "action", "action": action, "text": text, "t": round(time.time() - self.t0, 1), **extra})
        self.touch()

    def snapshot(self):
        return {"call_id": self.id, "rev": self.rev, "phase": self.phase, "transcript": self.transcript,
                "question": self.question, "transfer": self.transfer, "result": self.result}


CALLS: dict[str, Call] = {}
TASKS = set()


def keep(coro):
    """A task nobody awaits, held so it is not collected mid-flight."""
    t = asyncio.ensure_future(coro)
    TASKS.add(t)
    t.add_done_callback(TASKS.discard)
    return t


def live_calls():
    return sum(1 for c in CALLS.values() if not c.result)


async def post_amux(call, url, body):
    if not url:
        return 0
    headers = {"Authorization": f"Bearer {call.token}", "X-Amux-Call-Token": call.token}
    try:
        async with aiohttp.ClientSession(timeout=aiohttp.ClientTimeout(total=20)) as s:
            async with s.post(url, json=body, headers=headers, ssl=False) as r:
                text = await r.text()
                if r.status >= 300:
                    log.warning("verdict=amux_report_refused call=%s url=%s http=%s body=%s", call.id, url, r.status, text[:200])
                return r.status
    except Exception as e:  # noqa: BLE001 - logged, the call goes on
        log.warning("verdict=amux_report_failed call=%s url=%s error=%s", call.id, url, e)
        return 0


async def event(call, name):
    if name == "answered" and call.phase in ("dialing", "ringing"):
        call.phase = "in_progress"
        call.touch()
    elif name == "ringing" and call.phase == "dialing":
        call.phase = "ringing"
        call.touch()
    await post_amux(call, call.events_url, {"event": name})


async def twilio(method, path, data=None):
    sid, tok = env("TWILIO_ACCOUNT_SID"), env("TWILIO_AUTH_TOKEN")
    auth = aiohttp.BasicAuth(sid, tok)
    async with aiohttp.ClientSession(timeout=aiohttp.ClientTimeout(total=20)) as s:
        async with s.request(method, f"{TWILIO}/Accounts/{sid}{path}", data=data, auth=auth) as r:
            body = await r.json(content_type=None)
            if r.status >= 300:
                raise RuntimeError(body.get("message") or f"Twilio HTTP {r.status}")
            return body


async def hang_up(call, why):
    log.info("verdict=call_hangup call=%s why=%s", call.id, why)
    call.hangup.set()
    if call.sid and not env("BRIDGE_FAKE_DIAL"):
        try:
            await twilio("POST", f"/Calls/{call.sid}.json", {"Status": "completed"})
        except Exception as e:  # noqa: BLE001
            log.warning("verdict=call_hangup_failed call=%s error=%s", call.id, e)


def as_text(call):
    return "\n".join(f"({t['action']}) {t['text']}" if t.get("action") else f"{t['who']}: {t['text']}" for t in call.transcript)


# ── What the model hears mid-call ──

async def respond(call):
    """Ask the model to speak, once it is not already speaking."""
    if call.xai is None or call.xai.closed:
        return
    if call.responding:
        call.want_response = True
        return
    call.want_response = False
    call.responding = True
    await call.xai.send_json({"type": "response.create"})


async def tell_model(call, text):
    if call.xai is None or call.xai.closed:
        return False
    await call.xai.send_json({"type": "conversation.item.create", "item": {
        "type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]}})
    await respond(call)
    return True


async def ask(call, who, question):
    q = {"id": secrets.token_hex(4), "text": question[:500], "to": who}
    call.question = q
    call.act("asked", q["text"], qid=q["id"], to=who)
    log.info("verdict=call_asked call=%s qid=%s to=%s", call.id, q["id"], who)

    async def expire():
        await asyncio.sleep(ASK_TIMEOUT_S)
        if call.question and call.question["id"] == q["id"] and not call.result:
            call.question = None
            call.act("replied", "", qid=q["id"], result="expired")
            log.info("verdict=call_ask_expired call=%s qid=%s", call.id, q["id"])
            await tell_model(call, "[note from the line, not the other person] No answer came. Say you will check and "
                                   "follow up, finish what you can without it, and end politely.")
    keep(expire())


async def start_transfer(call):
    if not call.transfer_to:
        return False, "there is no number to transfer to (AMUX_OWNER_PHONE)"
    if call.transfer in ("ringing", "connected"):
        return False, "already transferring"
    call.transfer = "ringing"
    base = env("BRIDGE_PUBLIC_URL").rstrip("/")
    twiml = (f'<Response><Dial timeout="25" action="{base}/transfer/{call.id}/{call.key}">'
             f'<Number>{escape(call.transfer_to)}</Number></Dial></Response>')
    call.act("transfer", "ringing", result="ringing")
    log.info("verdict=call_transfer call=%s", call.id)
    if env("BRIDGE_FAKE_DIAL"):
        return True, ""
    try:
        await twilio("POST", f"/Calls/{call.sid}.json", {"Twiml": twiml})
    except Exception as e:  # noqa: BLE001
        call.transfer = "failed"
        call.act("transfer", "", result="failed")
        log.warning("verdict=call_transfer_refused call=%s error=%s", call.id, e)
        return False, str(e)
    return True, ""


# ── Keypad tones, in the call's own μ-law ──

DTMF = {k: (row, col) for row, keys in ((697, "123"), (770, "456"), (852, "789"), (941, "*0#"))
        for col, k in zip((1209, 1336, 1477), keys)}


def mulaw(x):
    """One 16-bit sample as G.711 μ-law."""
    sign = 0x80 if x < 0 else 0
    x = min(abs(int(x)), 32635) + 132
    exp = max(x.bit_length() - 8, 0)
    return ~(sign | exp << 4 | (x >> (exp + 3)) & 0x0F) & 0xFF


def tones(keys):
    """μ-law 8 kHz for a key sequence: 160 ms on, 100 ms off, w = 500 ms pause."""
    out = bytearray()
    for k in keys:
        if k in DTMF:
            lo, hi = DTMF[k]
            out += bytes(mulaw(9000 * math.sin(2 * math.pi * lo * n / 8000) + 9000 * math.sin(2 * math.pi * hi * n / 8000))
                         for n in range(1280))
            out += b"\xff" * 800
        elif k in "wW,":
            out += b"\xff" * 4000
    return bytes(out)


async def summarize(call):
    """When the model hung up without saying how it went (or never got to), the
    outcome is read from the transcript."""
    lines = as_text(call)
    if not lines.strip():
        return "", ""
    prompt = ("A phone call an AI assistant made. Its goal:\n" + call.instructions[-1500:] + "\n\nTranscript:\n" + lines +
              "\n\nAnswer as JSON {\"outcome\": one line saying what was achieved, \"summary\": two or three sentences}.")
    try:
        async with aiohttp.ClientSession(timeout=aiohttp.ClientTimeout(total=40)) as s:
            async with s.post(f"{XAI}/chat/completions", headers={"Authorization": f"Bearer {env('XAI_API_KEY')}"},
                              json={"model": env("XAI_SUMMARY_MODEL", "grok-4.3"), "response_format": {"type": "json_object"},
                                    "messages": [{"role": "user", "content": prompt}]}) as r:
                d = await r.json(content_type=None)
        out = json.loads(d["choices"][0]["message"]["content"])
        return str(out.get("outcome", "")), str(out.get("summary", ""))
    except Exception as e:  # noqa: BLE001
        log.warning("verdict=call_summary_failed call=%s error=%s", call.id, e)
        return "", ""


async def report(call, status, error=""):
    if call.reported:
        return
    call.reported = True
    if status == "completed" and not call.outcome:
        call.outcome, s = await summarize(call)
        call.summary = call.summary or s
    dur = round(time.time() - call.answered_at) if call.answered_at else 0
    call.question = None
    body = {"status": status, "outcome": call.outcome, "summary": call.summary, "transcript": call.transcript, "duration_s": dur}
    if error:
        body["error"] = error
    # The snapshot first: it is what amux reads, and a push that hangs must not hold it.
    call.result, call.phase = body, "ended"
    call.touch()
    await event(call, "ended")
    code = await post_amux(call, call.result_url, body)
    log.info("verdict=call_reported call=%s status=%s turns=%d duration_s=%d amux_http=%s", call.id, status, len(call.transcript), dur, code)
    asyncio.get_running_loop().call_later(KEEP_FINISHED_S, CALLS.pop, call.id, None)


# ── amux → bridge ──

def from_amux(request):
    s = env("BRIDGE_SECRET")
    return bool(s) and secrets.compare_digest(request.match_info["secret"].encode(), s.encode())


async def read_call(request):
    """The call as it stands. `?rev=N&wait=S` holds until it is newer than N."""
    call = CALLS.get(request.match_info["call_id"]) if from_amux(request) else None
    if not call:
        return web.json_response({"error": "no such call"}, status=404)
    try:
        rev, wait = int(request.query.get("rev", "-1")), min(float(request.query.get("wait", "0")), 25)
    except ValueError:
        return web.json_response({"error": "bad rev or wait"}, status=400)
    if call.rev <= rev and not call.result:
        try:
            await asyncio.wait_for(call.changed.wait(), wait)
        except asyncio.TimeoutError:
            pass
    return web.json_response(call.snapshot())


async def control(request):
    """What amux does to a live call: hangup, answer, context, transfer."""
    call = CALLS.get(request.match_info["call_id"]) if from_amux(request) else None
    if not call:
        return web.json_response({"error": "no such call"}, status=404)
    if call.result:
        return web.json_response({"error": "the call has ended"}, status=409)
    try:
        body = await request.json()
    except ValueError:
        return web.json_response({"error": "bad json"}, status=400)
    action, text = body.get("action"), str(body.get("text") or "").strip()[:2000]
    if action == "hangup":
        call.outcome = call.outcome or "Hung up from amux."
        call.end_status = call.end_status or ("completed" if call.answered_at else "canceled")
        await hang_up(call, "amux")
        if not call.media_on:
            keep(report(call, call.end_status))
        return web.json_response({"ok": True})
    if action == "transfer":
        ok, why = await start_transfer(call)
        return web.json_response({"ok": ok, **({"error": why} if why else {})}, status=200 if ok else 409)
    if action not in ("answer", "context"):
        return web.json_response({"error": "action must be hangup, answer, context or transfer"}, status=400)
    if not text:
        return web.json_response({"error": "text is empty"}, status=400)
    if call.xai is None or call.xai.closed:
        return web.json_response({"error": "nobody is on the call yet"}, status=409)
    if action == "answer":
        q = call.question
        if not q or (body.get("qid") and body["qid"] != q["id"]):
            return web.json_response({"error": "the call is not waiting on that question any more"}, status=409)
        call.question = None
        call.act("replied", text, qid=q["id"], result="answered")
        await tell_model(call, f"[from {'the records' if q['to'] == 'worker' else 'the person you are calling for'}, not the other side] You asked: {q['text']} The answer: {text}")
    else:
        call.act("shared", text)
        await tell_model(call, f"[from the person you are calling for, not the other side] Use this on the call: {text}")
    return web.json_response({"ok": True})


async def create_call(request):
    if not from_amux(request):
        return web.json_response({"error": "not found"}, status=404)
    try:
        call = Call(await request.json())
    except (KeyError, ValueError) as e:
        return web.json_response({"error": f"bad request: {e}"}, status=400)
    if not call.to.startswith("+"):
        return web.json_response({"error": "to must be E.164"}, status=400)
    if call.id in CALLS:
        return web.json_response({"error": "this call was already placed"}, status=409)
    CALLS[call.id] = call
    base = env("BRIDGE_PUBLIC_URL").rstrip("/")
    ws = base.replace("https://", "wss://").replace("http://", "ws://")
    if env("BRIDGE_FAKE_DIAL"):
        call.sid = "FAKE" + call.key[:12]
    else:
        twiml = f'<Response><Connect><Stream url="{ws}/media/{call.id}/{call.key}"/></Connect></Response>'
        try:
            d = await twilio("POST", "/Calls.json", {
                "To": call.to, "From": call.frm, "Twiml": twiml,
                "StatusCallback": f"{base}/status/{call.id}/{call.key}",
                "StatusCallbackEvent": ["initiated", "ringing", "answered", "completed"],
                "TimeLimit": str(int(call.max_minutes * 60) + 30),
            })
        except Exception as e:  # noqa: BLE001
            CALLS.pop(call.id, None)
            log.warning("verdict=call_dial_refused call=%s error=%s", call.id, e)
            return web.json_response({"error": str(e)}, status=502)
        call.sid = d["sid"]
    log.info("verdict=call_dialing call=%s sid=%s to=%s***", call.id, call.sid, call.to[:5])
    asyncio.get_running_loop().call_later(call.max_minutes * 60 + 120, lambda: asyncio.ensure_future(report(call, "failed", "the call never reported an end")))
    return web.json_response({"provider_sid": call.sid, "media_path": f"/media/{call.id}/{call.key}"})


# ── Twilio → bridge ──

def lookup(request):
    call = CALLS.get(request.match_info["call_id"])
    if not call or not secrets.compare_digest(call.key, request.match_info["key"]):
        return None
    return call


async def status_callback(request):
    call = lookup(request)
    if not call:
        return web.Response(status=404)
    st = (await request.post()).get("CallStatus", "")
    log.info("verdict=call_status call=%s twilio_status=%s", call.id, st)
    if st == "ringing":
        await event(call, "ringing")
    elif st == "in-progress":
        call.answered_at = call.answered_at or time.time()
        await event(call, "answered")
    elif st in TWILIO_END:
        if not call.error:
            call.end_status = TWILIO_END[st]
        call.hangup.set()
        # A call with a conversation reports from the media handler, after the transcript closes.
        if not call.media_on:
            await report(call, call.end_status, call.error)
    return web.Response(text="ok")


async def transfer_done(request):
    """Twilio, when the owner's leg ends: they talked, or they never picked up."""
    call = lookup(request)
    if not call:
        return web.Response(status=404)
    st = (await request.post()).get("DialCallStatus", "")
    log.info("verdict=call_transfer_result call=%s dial_status=%s", call.id, st)
    if st in ("completed", "answered"):
        call.transfer = "connected"
        call.outcome = call.outcome or "Transferred to the owner."
        call.act("transfer", "", result="connected")
        return web.Response(text="<Response><Hangup/></Response>", content_type="text/xml")
    call.transfer = "failed"
    call.act("transfer", "", result="failed")
    ws = env("BRIDGE_PUBLIC_URL").rstrip("/").replace("https://", "wss://").replace("http://", "ws://")
    return web.Response(text=f'<Response><Connect><Stream url="{ws}/media/{call.id}/{call.key}"/></Connect></Response>',
                        content_type="text/xml")


async def media(request):
    call = lookup(request)
    if not call or call.result:
        return web.Response(status=404)
    tw = web.WebSocketResponse()
    await tw.prepare(request)
    call.media_on += 1
    resumed = call.transfer == "failed"
    stream_sid = None
    xai_ws = None
    sess = aiohttp.ClientSession()
    goodbye = asyncio.Event()   # Twilio played the last of the agent's audio
    callee_at = {}          # item_id -> its line in the transcript: xAI resends a turn's text as it grows
    agent_text = {}         # response/item id -> agent text so far
    ending = False
    seen = {}

    def said(who, text, item=None):
        text = (text or "").strip()
        if not text:
            return
        if item and item in callee_at:
            callee_at[item]["text"] = text
            call.touch()
            return
        turn = {"who": who, "text": text, "t": round(time.time() - call.t0, 1)}
        call.transcript.append(turn)
        if item:
            callee_at[item] = turn
        call.touch()

    async def finish_call():
        """Hang up once the goodbye has been heard: Twilio echoes a mark when
        the audio before it has played. Ten seconds is the most it can take."""
        await tw.send_json({"event": "mark", "streamSid": stream_sid, "mark": {"name": "goodbye"}})
        try:
            await asyncio.wait_for(goodbye.wait(), 10)
        except asyncio.TimeoutError:
            log.warning("verdict=call_goodbye_unconfirmed call=%s", call.id)
        await hang_up(call, "end_call")

    async def run_tool(e):
        nonlocal ending
        name = e.get("name")
        try:
            a = json.loads(e.get("arguments") or "{}")
        except ValueError:
            a = {}
        out = {"ok": True}
        if name == "end_call":
            call.outcome, call.summary = str(a.get("outcome", "")), str(a.get("summary", ""))
            ending = True
        elif name == "press_keys":
            keys = re.sub(r"[^0-9*#wW,]", "", str(a.get("keys", "")))[:40]
            audio = tones(keys)
            if audio:
                call.tones_until = max(call.tones_until, time.time()) + len(audio) / 8000
                await tw.send_json({"event": "media", "streamSid": stream_sid,
                                    "media": {"payload": base64.b64encode(audio).decode()}})
                call.act("pressed", keys)
            else:
                out = {"ok": False, "error": "no keys to press"}
        elif name in ("ask_owner", "ask_worker") and call.question:
            out = {"ok": False, "error": "still waiting for the answer to your last question"}
        elif name in ("ask_owner", "ask_worker") and str(a.get("question", "")).strip():
            await ask(call, name[4:], str(a["question"]).strip())
            out = {"ok": True, "note": "Asked. The answer arrives as a message. Ask the other side to hold for a moment."}
        elif name == "transfer_to_owner":
            ok, why = await start_transfer(call)
            out = {"ok": ok, **({"error": why} if why else {})}
        else:
            out = {"ok": False, "error": f"unknown tool or empty arguments: {name}"}
        await xai_ws.send_json({"type": "conversation.item.create", "item": {
            "type": "function_call_output", "call_id": e.get("call_id"), "output": json.dumps(out)}})
        if ending:
            keep(finish_call())
        elif name != "press_keys" or not out["ok"]:
            # After keys the menu speaks next, not the agent.
            await respond(call)

    async def from_xai():
        nonlocal ending
        async for msg in xai_ws:
            if msg.type != aiohttp.WSMsgType.TEXT:
                continue
            e = json.loads(msg.data)
            t = e.get("type", "")
            seen[t] = seen.get(t, 0) + 1
            if t in ("response.output_audio.delta", "response.audio.delta") and stream_sid:
                await tw.send_json({"event": "media", "streamSid": stream_sid, "media": {"payload": e["delta"]}})
            elif t == "response.created":
                call.responding = True
            elif t == "response.done":
                call.responding = False
                if call.want_response:
                    await respond(call)
            elif t == "input_audio_buffer.speech_started" and stream_sid and not ending and time.time() > call.tones_until:
                # Not during keypad tones: a menu talks straight through them, and clearing would swallow the keys.
                await tw.send_json({"event": "clear", "streamSid": stream_sid})   # the callee talks over the agent
            elif t.startswith("conversation.item.input_audio_transcription."):
                said("callee", e.get("transcript") or e.get("text") or "", e.get("item_id") or None)
            elif t in ("response.output_audio_transcript.done", "response.audio_transcript.done"):
                said("agent", e.get("transcript", ""))
            elif t in ("response.output_audio_transcript.delta", "response.audio_transcript.delta"):
                k = e.get("item_id") or e.get("response_id") or ""
                agent_text[k] = agent_text.get(k, "") + e.get("delta", "")
            elif t == "response.function_call_arguments.done":
                await run_tool(e)
            elif t == "error":
                call.responding = False
                log.warning("verdict=xai_error call=%s error=%s", call.id, json.dumps(e)[:300])
        if not call.hangup.is_set() and not ending and call.transfer != "ringing":
            # The voice is gone and the person is still there: end it rather than leave dead air.
            log.warning("verdict=xai_dropped call=%s code=%s", call.id, xai_ws.close_code)
            call.error, call.end_status = "the voice model's connection dropped mid-call", "failed"
            await hang_up(call, "xai_dropped")

    async def open_xai():
        nonlocal xai_ws
        model = env("XAI_REALTIME_MODEL", "grok-voice-latest")
        base = env("XAI_REALTIME_URL", "wss://api.x.ai/v1/realtime")
        xai_ws = await sess.ws_connect(f"{base}?model={model}",
                                       headers={"Authorization": f"Bearer {env('XAI_API_KEY')}"}, heartbeat=20)
        instructions = call.instructions + DISCLOSE
        if resumed:
            instructions += ("\n\nThis call is already under way. You tried to transfer the other side and nobody picked up; "
                             "apologize, offer that they will be called back, and carry on. Do not introduce yourself again. "
                             "So far:\n" + as_text(call)[-6000:])
        effort = env("XAI_REASONING")
        await xai_ws.send_json({"type": "session.update", "session": {
            **({"reasoning": {"effort": effort}} if effort in ("high", "none") else {}),
            "instructions": instructions,
            "voice": call.voice,
            "turn_detection": {"type": "server_vad", "idle_timeout_ms": 12000},
            "audio": {"input": {"format": {"type": "audio/pcmu"}, "transcription": {"model": "grok-transcribe"}},
                      "output": {"format": {"type": "audio/pcmu"}}},
            "tools": [END_CALL_TOOL, PRESS_KEYS_TOOL, ASK_OWNER_TOOL] + ([ASK_WORKER_TOOL] if call.worker else []) + ([TRANSFER_TOOL] if call.transfer_to and not resumed else []),
        }})
        call.xai, call.responding, call.want_response = xai_ws, False, False
        if resumed:
            await respond(call)
        return asyncio.ensure_future(from_xai())

    reader = None
    limit = asyncio.get_running_loop().call_later(call.max_minutes * 60, lambda: asyncio.ensure_future(hang_up(call, "max_minutes")))
    try:
        async for msg in tw:
            if msg.type != aiohttp.WSMsgType.TEXT:
                continue
            m = json.loads(msg.data)
            ev = m.get("event")
            if ev == "start":
                stream_sid = m["start"]["streamSid"]
                if not call.answered_at:
                    call.answered_at = time.time()
                    call.t0 = call.answered_at
                keep(event(call, "answered"))
                try:
                    reader = await open_xai()
                except Exception as e:  # noqa: BLE001 - reported as the call's error
                    call.error, call.end_status = f"the voice model refused the call: {e}"[:300], "failed"
                    log.warning("verdict=xai_refused call=%s error=%s", call.id, e)
                    await hang_up(call, "xai_refused")
                    break
                log.info("verdict=call_media_started call=%s", call.id)
            elif ev == "media" and xai_ws is not None and not xai_ws.closed:
                await xai_ws.send_json({"type": "input_audio_buffer.append", "audio": m["media"]["payload"]})
            elif ev == "mark" and (m.get("mark") or {}).get("name") == "goodbye":
                goodbye.set()
            elif ev == "stop":
                break
            if call.hangup.is_set() and env("BRIDGE_FAKE_DIAL"):
                break
    finally:
        limit.cancel()
        for k, txt in agent_text.items():
            if txt.strip() and not any(x["who"] == "agent" and txt.strip() in x["text"] for x in call.transcript):
                said("agent", txt)
        if xai_ws is not None:
            await xai_ws.close()
        if reader:
            reader.cancel()
        await sess.close()
        if not tw.closed:
            await tw.close()
        call.media_on -= 1
        call.xai = None
        call.transcript.sort(key=lambda x: x["t"])
        if call.transfer == "ringing" and not call.end_status and not call.hangup.is_set():
            # The other side is hearing the owner's phone ring. Twilio's transfer
            # callback says what came of it, and its status callback ends the call.
            log.info("verdict=call_media_handed_over call=%s", call.id)
            return tw
        # Twilio's status callback usually lands just after the stream stops; a
        # call that failed mid-conversation must not be reported as completed.
        if not env("BRIDGE_FAKE_DIAL"):
            for _ in range(20):
                if call.end_status:
                    break
                await asyncio.sleep(0.25)
        log.info("verdict=call_media_ended call=%s ended_by_agent=%s xai_events=%s", call.id, ending,
                 ",".join(f"{k}:{v}" for k, v in sorted(seen.items())))
        await report(call, call.end_status or "completed", call.error or ("" if call.end_status in ("", "completed") else f"Twilio ended the call: {call.end_status}"))
    return tw


async def fake_calls(request):
    """Tests only (BRIDGE_FAKE_DIAL): where each call's media stream is, so the
    test can be the phone for a call amux placed."""
    if not env("BRIDGE_FAKE_DIAL") or not from_amux(request):
        return web.json_response({"error": "not found"}, status=404)
    return web.json_response({c.id: f"/media/{c.id}/{c.key}" for c in CALLS.values() if not c.result})


BOOT = secrets.token_hex(8)   # which process answered, so a stale address is not mistaken for this one


async def health(_):
    return web.json_response({"ok": True, "boot": BOOT, "calls": live_calls(), "public_url": env("BRIDGE_PUBLIC_URL"), "fake_dial": bool(env("BRIDGE_FAKE_DIAL"))})


def app():
    a = web.Application()
    a.add_routes([
        web.get("/health", health),
        web.post("/{secret}/calls", create_call),
        web.get("/{secret}/calls", fake_calls),
        web.get("/{secret}/calls/{call_id}", read_call),
        web.post("/{secret}/calls/{call_id}/control", control),
        web.post("/transfer/{call_id}/{key}", transfer_done),
        web.post("/status/{call_id}/{key}", status_callback),
        web.get("/media/{call_id}/{key}", media),
    ])
    return a


# ── The on-demand bridge: a public address for as long as this process lives ──

def tailscale():
    app = "/Applications/Tailscale.app/Contents/MacOS/Tailscale"
    return env("TAILSCALE") or shutil.which("tailscale") or (app if os.path.exists(app) else "")


async def run(*argv):
    p = await asyncio.create_subprocess_exec(*argv, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.STDOUT)
    out, _ = await asyncio.wait_for(p.communicate(), 15)
    return p.returncode, out.decode(errors="replace")


async def open_tunnel(port):
    """Tailscale Funnel: this machine's own https name, public only while the
    `tailscale funnel` process lives. A Cloudflare quick tunnel was tried first
    (2026-12-23): three of three never got a public DNS record.
    Returns (process, public address)."""
    exe = tailscale()
    if not exe:
        raise SystemExit("call-bridge: Tailscale is not installed, and Twilio needs a public address "
                         "(or run the bridge on a server and set AMUX_CALL_BRIDGE_URL)")
    code, out = await run(exe, "status", "--json")
    try:
        name = json.loads(out)["Self"]["DNSName"].rstrip(".")
    except (ValueError, KeyError, TypeError):
        raise SystemExit(f"call-bridge: Tailscale is not signed in: {out.strip()[:200]}") from None
    # A port something else already serves is left alone.
    _, out = await run(exe, "serve", "status", "--json")
    try:
        cfg = json.loads(out or "{}") or {}
    except ValueError:
        cfg = {}
    used = set((cfg.get("TCP") or {})) | {p for f in (cfg.get("Foreground") or {}).values() for p in (f.get("TCP") or {})}
    pub = next((p for p in ("443", "8443", "10000") if p not in used), "")
    if not pub:
        raise SystemExit("call-bridge: Tailscale already serves something on 443, 8443 and 10000")
    p = await asyncio.create_subprocess_exec(exe, "funnel", f"--https={pub}", f"http://127.0.0.1:{port}",
                                             stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.STDOUT,
                                             start_new_session=True)
    said = []

    async def drain():
        async for line in p.stdout:
            said.append(line.decode(errors="replace").strip())
            del said[:-20]
        code = await p.wait()
        log.warning("verdict=tunnel_gone code=%s said=%s", code, " ".join(said)[-300:])
        os.kill(os.getpid(), signal.SIGTERM)   # calls cannot be placed any more; amux starts a new one
    task = keep(drain())
    url = f"https://{name}" + ("" if pub == "443" else f":{pub}")
    try:
        await reachable(name, int(pub), task)
    except BaseException as e:
        await close_tunnel(p)
        raise SystemExit(f"call-bridge: {url} is not reachable from the internet: {e} {' '.join(said)[-300:]}") from None
    return p, url


async def close_tunnel(p):
    """The whole group: `tailscale` on a Mac is a shell wrapper, and ending only
    the wrapper leaves this machine public with nobody holding the switch."""
    if p.returncode is None:
        for sig in (signal.SIGTERM, signal.SIGKILL):
            try:
                os.killpg(p.pid, sig)
                await asyncio.wait_for(p.wait(), 5)
                break
            except ProcessLookupError:
                break
            except asyncio.TimeoutError:
                continue


class PublicDNS(aiohttp.abc.AbstractResolver):
    """Names as the rest of the world sees them. Asked over HTTPS, never through
    this machine: MagicDNS answers with the private address, and a miss is
    cached here for minutes."""

    async def resolve(self, host, port=0, family=0):
        async with aiohttp.ClientSession(timeout=aiohttp.ClientTimeout(total=5)) as s:
            async with s.get("https://dns.google/resolve", params={"name": host, "type": "A"}) as r:
                ips = [a["data"] for a in (await r.json(content_type=None)).get("Answer") or [] if a.get("type") == 1]
        if not ips:
            raise OSError(f"{host} is not in public DNS yet")
        return [{"hostname": host, "host": ip, "port": port, "family": socket.AF_INET, "proto": 0, "flags": 0} for ip in ips]

    async def close(self):
        pass


async def reachable(name, port, tunnel):
    """Fetch our own health page the way Twilio would, before any call is
    dialed: a call that connects to nothing is silence in someone's ear."""
    t, why, good = time.time(), "timed out", 0
    async with aiohttp.ClientSession(connector=aiohttp.TCPConnector(resolver=PublicDNS(), force_close=True, use_dns_cache=False), timeout=aiohttp.ClientTimeout(total=8)) as s:
        while time.time() - t < 60:
            if tunnel.done():
                raise RuntimeError("the tunnel closed")
            try:
                async with s.get(f"https://{name}:{port}/health") as r:
                    if r.status == 200 and (await r.json()).get("boot") == BOOT:
                        good += 1
                        if good == 4:   # the first answers after the name appears come and go
                            log.info("verdict=tunnel_ready waited_s=%.1f", time.time() - t)
                            return
                        await asyncio.sleep(0.3)
                        continue
                    why = f"HTTP {r.status}"
            except (aiohttp.ClientError, asyncio.TimeoutError, OSError, ValueError) as e:
                why = str(e) or type(e).__name__
            good = 0
            await asyncio.sleep(1)
    raise RuntimeError(why)


async def serve(tunnel):
    port = int(env("BRIDGE_PORT", "8790"))
    runner = web.AppRunner(app())
    await runner.setup()
    await web.TCPSite(runner, env("BRIDGE_HOST", "127.0.0.1"), port).start()
    stop, proc = asyncio.Event(), None
    for sig in (signal.SIGTERM, signal.SIGINT):
        asyncio.get_running_loop().add_signal_handler(sig, stop.set)
    try:
        if tunnel:
            proc, os.environ["BRIDGE_PUBLIC_URL"] = await open_tunnel(port)
        log.info("verdict=bridge_up port=%s public=%s", port, env("BRIDGE_PUBLIC_URL"))
        idle_s, idle_since = float(env("BRIDGE_IDLE_EXIT_S", "0")), time.time()
        while not stop.is_set():
            try:
                await asyncio.wait_for(stop.wait(), 5)
            except asyncio.TimeoutError:
                pass
            if live_calls():
                idle_since = time.time()
            elif idle_s and time.time() - idle_since > idle_s:
                log.info("verdict=bridge_idle_exit")
                break
    finally:
        if proc:
            await close_tunnel(proc)
        await runner.cleanup()


if __name__ == "__main__":
    logging.basicConfig(level=logging.INFO, format="%(asctime)s %(name)s %(message)s")
    TUNNEL = "--tunnel" in sys.argv
    missing = [k for k in ("XAI_API_KEY", "BRIDGE_SECRET") if not env(k)]
    if not TUNNEL and not env("BRIDGE_PUBLIC_URL"):
        missing.append("BRIDGE_PUBLIC_URL")
    if not env("BRIDGE_FAKE_DIAL"):
        missing += [k for k in ("TWILIO_ACCOUNT_SID", "TWILIO_AUTH_TOKEN") if not env(k)]
    if missing:
        raise SystemExit("call-bridge: missing " + ", ".join(missing))
    asyncio.run(serve(TUNNEL))
