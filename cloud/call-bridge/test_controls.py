#!/usr/bin/env python3
"""The call bridge's in-call controls, with no key and no phone line: a scripted
stand-in plays xAI and this test plays Twilio and amux.

    python3 cloud/call-bridge/test_controls.py

One call walks through a phone menu, a question to the owner, context shared
mid-call, a transfer nobody picks up, and a goodbye. Three more end badly.
"""
import asyncio
import base64
import json
import os
import subprocess
import sys

import aiohttp
from aiohttp import web

HERE = os.path.dirname(os.path.abspath(__file__))
sys.dont_write_bytecode = True
sys.path.insert(0, HERE)
from test_bridge import BRIDGE, free_port, stand_in_amux  # noqa: E402
sys.path.insert(0, os.path.dirname(BRIDGE))
from calls_bridge import tones  # noqa: E402

fails = []


def check(label, ok, detail=""):
    print(("  ok   " if ok else "  FAIL ") + label + ("" if ok else f": {str(detail)[:400]}"))
    if not ok:
        fails.append(label)


class Model:
    """xAI's side of the socket: says and calls what the test tells it to."""

    def __init__(self):
        self.sessions, self.got, self.ws, self.refuse = [], [], None, False
        self.opened = asyncio.Event()

    async def handler(self, request):
        if self.refuse:
            return web.Response(status=401)
        ws = web.WebSocketResponse()
        await ws.prepare(request)
        async for m in ws:
            e = json.loads(m.data)
            if e["type"] == "session.update":
                self.sessions.append(e["session"])
                self.ws = ws
                self.opened.set()
            elif e["type"] != "input_audio_buffer.append":
                self.got.append(e)
        return ws

    async def turn(self, say="", tool=None, args=None):
        await self.ws.send_json({"type": "response.created"})
        if say:
            await self.ws.send_json({"type": "response.output_audio.delta", "delta": base64.b64encode(b"\x7f" * 160).decode()})
            await self.ws.send_json({"type": "response.output_audio_transcript.done", "transcript": say})
        if tool:
            await self.ws.send_json({"type": "response.function_call_arguments.done", "name": tool,
                                     "call_id": "c-" + tool, "arguments": json.dumps(args or {})})
        await asyncio.sleep(0.15)
        if tool == "end_call":
            return              # the bridge hangs up on its own from here
        await self.ws.send_json({"type": "response.done"})
        await asyncio.sleep(0.15)


class Line:
    """Twilio's side of a media stream."""

    def __init__(self, ws):
        self.ws, self.media, self.clears, self.marks = ws, [], 0, []
        self.task = asyncio.ensure_future(self.read())

    async def read(self):
        async for m in self.ws:
            if m.type != aiohttp.WSMsgType.TEXT:
                break
            e = json.loads(m.data)
            if e["event"] == "media":
                self.media.append(base64.b64decode(e["media"]["payload"]))
            elif e["event"] == "clear":
                self.clears += 1
            elif e["event"] == "mark":
                self.marks.append(e["mark"]["name"])
                await self.ws.send_json({"event": "mark", "streamSid": "MZ", "mark": e["mark"]})
                await asyncio.sleep(0.1)
                await self.ws.send_json({"event": "stop"})

    @classmethod
    async def open(cls, s, url, model):
        model.opened.clear()
        ws = await s.ws_connect(url)
        await ws.send_json({"event": "start", "start": {"streamSid": "MZ", "callSid": "CA"}})
        return cls(ws)


async def main():
    mport, bport, aport = free_port(), free_port(), free_port()
    model = Model()
    app = web.Application()
    app.add_routes([web.get("/realtime", model.handler)])
    mrun = web.AppRunner(app)
    await mrun.setup()
    await web.TCPSite(mrun, "127.0.0.1", mport).start()
    got = {"events": [], "result": None}
    arun = await stand_in_amux(aport, got)
    bridge = f"http://127.0.0.1:{bport}"
    env = dict(os.environ, BRIDGE_PORT=str(bport), BRIDGE_SECRET="s3cret", BRIDGE_PUBLIC_URL=bridge, BRIDGE_FAKE_DIAL="1",
               XAI_API_KEY="stand-in", XAI_REALTIME_URL=f"ws://127.0.0.1:{mport}/realtime", XAI_REASONING="none")
    log = os.path.join(os.environ.get("TMPDIR", "/tmp"), f"call-bridge-controls-{bport}.log")
    with open(log, "w") as f:
        proc = subprocess.Popen([sys.executable, BRIDGE], env=env, stdout=f, stderr=subprocess.STDOUT)
    try:
        async with aiohttp.ClientSession(timeout=aiohttp.ClientTimeout(total=30)) as s:
            for _ in range(60):
                try:
                    async with s.get(bridge + "/health") as r:
                        if r.status == 200:
                            break
                except aiohttp.ClientError:
                    await asyncio.sleep(0.1)

            async def api(method, path, body=None):
                async with s.request(method, f"{bridge}/s3cret/calls{path}", json=body) as r:
                    return r.status, await r.json()

            async def place(cid, **extra):
                st, d = await api("POST", "", {"call_id": cid, "to": "+12125550100", "from": "+12125550199",
                                               "instructions": "Goal: book a table.", "transfer_to": "+12125550111", **extra})
                assert st == 200, d
                return d["media_path"]

            async def until(cid, ok, what):
                rev = -1
                for _ in range(20):
                    _, d = await api("GET", f"/{cid}?rev={rev}&wait=1")
                    if ok(d):
                        return d
                    rev = d["rev"]
                check(what, False, d)
                return d

            # ── The whole call. It has no result_url: amux learns everything by asking. ──
            mp = await place("CALL-A", worker="dinner")
            st, _ = await api("POST", "/CALL-A/control", {"action": "context", "text": "x"})
            check("context before anyone answers is refused, not lost", st == 409, st)
            async with s.get(bridge + "/wrong/calls/CALL-A") as r:
                check("the live state needs the bridge's secret", r.status == 404, r.status)
            waiting = asyncio.ensure_future(api("GET", "/CALL-A?rev=0&wait=20"))
            await asyncio.sleep(0.2)
            check("a read with nothing new waits", not waiting.done())
            line = await Line.open(s, bridge + mp, model)
            await asyncio.wait_for(model.opened.wait(), 5)
            _, d = await asyncio.wait_for(waiting, 3)
            check("and answers the moment the call connects", d["phase"] == "in_progress", d)
            ses = model.sessions[0]
            check("the model gets the tools and the reasoning setting",
                  {t["name"] for t in ses["tools"]} == {"end_call", "press_keys", "ask_owner", "ask_worker", "transfer_to_owner"}
                  and ses["reasoning"] == {"effort": "none"}, ses)

            await model.turn("Hi, I'm an AI assistant calling for Alex.", "press_keys", {"keys": "1w2x"})
            check("the keys reach the line as tones", tones("1w2") in line.media, [len(m) for m in line.media])
            await model.ws.send_json({"type": "input_audio_buffer.speech_started"})
            await asyncio.sleep(0.1)
            check("a menu talking over the tones does not cut them", line.clears == 0, line.clears)
            check("after keys the agent waits for the menu", not [g for g in model.got if g["type"] == "response.create"], model.got)
            await asyncio.sleep(1.2)
            await model.ws.send_json({"type": "input_audio_buffer.speech_started"})
            await asyncio.sleep(0.1)
            check("a person talking over the agent does", line.clears == 1, line.clears)

            model.got.clear()
            await model.turn("One moment, let me check.", "ask_owner", {"question": "Is 8:30 ok instead of 7?"})
            d = await until("CALL-A", lambda d: d["question"], "the question reaches amux")
            q = d["question"]
            check("the question reaches amux", q["text"] == "Is 8:30 ok instead of 7?", q)
            check("the agent speaks again only after its turn ended",
                  [g["type"] for g in model.got] == ["conversation.item.create", "response.create"], model.got)
            await model.ws.send_json({"type": "response.done"})
            st, _ = await api("POST", "/CALL-A/control", {"action": "answer", "qid": "stale", "text": "no"})
            check("an answer to another question is refused", st == 409, st)
            st, _ = await api("POST", "/CALL-A/control", {"action": "answer", "qid": q["id"], "text": "Yes, 8:30 works"})
            await asyncio.sleep(0.1)
            check("the answer reaches the model", st == 200 and "Yes, 8:30 works" in json.dumps(model.got), model.got)
            st, _ = await api("POST", "/CALL-A/control", {"action": "answer", "text": "again"})
            check("a second answer is refused", st == 409, st)
            await model.ws.send_json({"type": "response.done"})
            st, _ = await api("POST", "/CALL-A/control", {"action": "context", "text": "One guest is vegetarian"})
            await asyncio.sleep(0.1)
            check("shared context reaches the model", st == 200 and "vegetarian" in json.dumps(model.got), model.got)
            await model.ws.send_json({"type": "response.done"})

            await model.turn("Let me look.", "ask_worker", {"question": "Which name is it under?"})
            d = await until("CALL-A", lambda d: d["question"], "a lookup reaches amux")
            check("a lookup is marked for the worker, not the owner", (d["question"] or {}).get("to") == "worker", d["question"])
            model.got.clear()
            await model.ws.send_json({"type": "response.done"})
            await model.turn("", "ask_owner", {"question": "Too soon?"})
            check("one question at a time", "still waiting" in json.dumps(model.got), model.got)
            await model.ws.send_json({"type": "response.done"})
            await api("POST", "/CALL-A/control", {"action": "answer", "text": "Under Alex"})
            await model.ws.send_json({"type": "response.done"})

            await model.turn("Connecting you now.", "transfer_to_owner")
            await line.ws.send_json({"event": "stop"})
            await asyncio.sleep(0.3)
            _, d = await api("GET", "/CALL-A")
            check("a transfer in progress does not end the call", d["result"] is None and d["transfer"] == "ringing", d)
            async with s.post(bridge + mp.replace("/media/", "/transfer/"), data={"DialCallStatus": "no-answer"}) as r:
                xml = await r.text()
            check("nobody picked up: Twilio is sent back to the agent", "<Stream" in xml and mp in xml, xml)
            line = await Line.open(s, bridge + mp, model)
            await asyncio.wait_for(model.opened.wait(), 5)
            await asyncio.sleep(0.1)
            ses = model.sessions[1]
            check("the agent comes back knowing the call so far, and without the transfer tool",
                  "already under way" in ses["instructions"] and "Yes, 8:30 works" in ses["instructions"]
                  and "transfer_to_owner" not in [t["name"] for t in ses["tools"]], ses)
            await model.ws.send_json({"type": "response.done"})
            await model.turn("Booked for 8:30. Goodbye!", "end_call", {"outcome": "Booked 8:30", "summary": "Fine."})
            d = await until("CALL-A", lambda d: d["result"], "the result is there to read")
            res = d["result"] or {}
            check("the line drops only after the goodbye has played", line.marks == ["goodbye"], line.marks)
            check("completed, with its outcome", res.get("status") == "completed" and res.get("outcome") == "Booked 8:30", res)
            acts = [(t["action"], t.get("result")) for t in res.get("transcript", []) if t.get("action")]
            check("the transcript has every action in order", acts == [
                ("pressed", None), ("asked", None), ("replied", "answered"), ("shared", None),
                ("asked", None), ("replied", "answered"),
                ("transfer", "ringing"), ("transfer", "failed")], acts)
            st, _ = await api("POST", "/CALL-A/control", {"action": "hangup"})
            check("an ended call takes no more controls", st == 409, st)

            # ── A transfer that connects. ──
            base = f"http://127.0.0.1:{aport}/api/calls/CALL-B"
            mp = await place("CALL-B", result_url=base + "/result", result_token="tok")
            line = await Line.open(s, bridge + mp, model)
            await asyncio.wait_for(model.opened.wait(), 5)
            st, _ = await api("POST", "/CALL-B/control", {"action": "transfer"})
            await line.ws.send_json({"event": "stop"})
            await asyncio.sleep(0.2)
            async with s.post(bridge + mp.replace("/media/", "/transfer/"), data={"DialCallStatus": "completed"}) as r:
                check("the owner talked: the call then ends", "<Hangup/>" in await r.text())
            async with s.post(bridge + mp.replace("/media/", "/status/"), data={"CallStatus": "completed"}):
                pass
            d = await until("CALL-B", lambda d: d["result"], "a transferred call ends")
            check("and is reported as transferred", (d["result"] or {}).get("outcome") == "Transferred to the owner.", d)
            check("an amux with a public address is told as well", (got["result"] or {}).get("status") == "completed", got)

            # ── Hung up from amux while it rings. ──
            await place("CALL-C")
            st, _ = await api("POST", "/CALL-C/control", {"action": "hangup"})
            d = await until("CALL-C", lambda d: d["result"], "a hangup ends a ringing call")
            check("hanging up a ringing call cancels it", (d["result"] or {}).get("status") == "canceled", d)

            # ── The voice drops, or never comes. ──
            mp = await place("CALL-D")
            line = await Line.open(s, bridge + mp, model)
            await asyncio.wait_for(model.opened.wait(), 5)
            await model.ws.close()
            await asyncio.sleep(0.2)
            await line.ws.send_json({"event": "media", "media": {"payload": "//8="}})
            d = await until("CALL-D", lambda d: d["result"], "a dropped voice ends the call")
            check("a voice that drops mid-call is a failure, not a completed call",
                  (d["result"] or {}).get("status") == "failed" and "dropped" in d["result"].get("error", ""), d)
            model.refuse = True
            mp = await place("CALL-E")
            line = await Line.open(s, bridge + mp, model)
            d = await until("CALL-E", lambda d: d["result"], "a refused key ends the call")
            check("a bad xAI key is named as the reason",
                  (d["result"] or {}).get("status") == "failed" and "401" in d["result"].get("error", ""), d)
    finally:
        proc.terminate()
        await mrun.cleanup()
        await arun.cleanup()
        print("  bridge log:", log)
    print("PASS: call controls" if not fails else f"call controls: {len(fails)} check(s) FAILED")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(asyncio.run(asyncio.wait_for(main(), 60)))
