#!/usr/bin/env python3
"""The daily limit on boxes counts every cloud (docs/design/pipeline-placement.md, step 0).

Before it, Modal boxes had no price, the fleet limit read Google machines only, and one day came to about 176 USD
under a limit of 50 with nothing said.
"""
import contextlib, importlib.util, io, json, os, sys, tempfile, time
import datetime as dt
from pathlib import Path

HERE = Path(__file__).resolve().parent
tmp = tempfile.mkdtemp(prefix="box-day-limit-")
os.environ.update(AMUX_BOX_DIR=tmp, AMUX_BOX_SCOPE="0")
for k in ("AMUX_BOX_MODAL_RATES", "AMUX_BOX_FLEET_USD_DAY_MAX", "AMUX_BOX_PLACE"):
    os.environ.pop(k, None)
spec = importlib.util.spec_from_file_location("amux_box", HERE / "amux-box.py")
B = importlib.util.module_from_spec(spec)
sys.modules["amux_box"] = B
spec.loader.exec_module(B)

n = 0


def ok(what, cond):
    global n
    n += 1
    if not cond:
        print(f"FAIL {what}")
        sys.exit(1)


noon = dt.datetime.now().replace(hour=12, minute=0, second=0, microsecond=0).timestamp()
H = 3600


def world(receipts=(), boxes=()):
    for p in Path(tmp).glob("box-*.json"):
        p.unlink()
    (Path(tmp) / "receipts.jsonl").write_text("".join(json.dumps(r) + "\n" for r in receipts) + "{torn")
    for b in boxes:
        (Path(tmp) / f"{b['id']}.json").write_text(json.dumps(b))


def box(i, created, hours, machine="modal 4 CPU / 16 GiB", usd=None, state="running", **kw):
    return {"id": f"box-{i}", "created": created, "expires": created + hours * H, "machine": machine, "owner": "w", "state": state,
            "quote": {"usd_hour": usd} if usd else {"measured": False}, **kw}


def ask(limit, q, ttl_h, at=noon):
    os.environ["AMUX_BOX_FLEET_USD_DAY_MAX"] = limit
    out, real = io.StringIO(), time.time
    time.time = lambda: at
    try:
        with contextlib.redirect_stdout(out):
            good = B.day_limit_ok("w", q, ttl_h * H, "modal")
    finally:
        time.time = real
        B.spend_unlock()
        os.environ.pop("AMUX_BOX_FLEET_USD_DAY_MAX")
    return good, out.getvalue()


q4 = B.modal_quote(4, 16384, "")
ok("a Modal box has a price with nothing set", q4["measured"] and abs(q4["usd_hour"] - 0.9516) < 1e-6)
ok("a GPU adds its own", abs(B.modal_quote(4, 16384, "A10")["usd_hour"] - 1.9416) < 1e-6)
ok("two GPUs cost two", abs(B.modal_quote(4, 16384, "a10:2")["usd_hour"] - 2.9316) < 1e-6)
ok("a GPU nobody has a price for is unmeasured", not B.modal_quote(4, 16384, "TPU")["measured"])
os.environ["AMUX_BOX_MODAL_RATES"] = "1,1,1"
ok("set rates replace the list", B.modal_quote(2, 2048, "A10")["usd_hour"] == 5)
os.environ.pop("AMUX_BOX_MODAL_RATES")

old = {"id": "box-a", "started": noon - 14 * H, "ended": noon - 10 * H, "machine": "e2-standard-4", "usd_hour": 1.0}
world([old])
ok("only the hours since midnight count", B.spent_today(noon)["used"] == 2.0)
world([dict(old, ended=noon - 13 * H)])
ok("a box that ended yesterday does not count", B.spent_today(noon)["used"] == 0 and B.spent_today(noon)["ended"] == 0)
world([], [box("b", noon - H, 3)])
t = B.spent_today(noon)
ok("a Modal box recorded with no price is priced by its size", (t["used"], t["committed"], t["unpriced"]) == (0.95, 1.9, []))
world([], [box("c", noon - 50 * H, 4, usd=9)])
ok("a record whose time is long up costs nothing now", B.spent_today(noon)["used"] == 0 and B.spent_today(noon)["live"] == 0)
world([{"id": "box-d", "started": noon - H, "ended": noon, "machine": "x", "usd_hour": 2}], [box("d", noon - H, 4, usd=2)])
ok("a box with a receipt is not counted twice", B.spent_today(noon)["used"] == 2 and B.spent_today(noon)["committed"] == 0)
world([], [box("e", noon - H, 100, usd=1)])
ok("nothing past midnight counts for today", B.spent_today(noon)["committed"] == 12)
world([], [box("f", noon - H, 2, machine="mystery-9")])
ok("a running box with no price is named", B.spent_today(noon)["unpriced"] == ["box-f"])

world([], [box("g", noon - H, 5, usd=2)])          # 2 used, 8 may still be used
ok("one that fits is let through", ask("12", q4, 1)[0])
good, said = ask("10.5", q4, 1)
ok("one that could pass the limit is refused, with the numbers", not good and "box_refused_day_limit " in said and "used=2.00 running_may_use=8.00 this_box=0.95 limit=10.50" in said)
ok("a long box late in the day counts only until midnight", ask("12", q4, 72, at=noon + 11.5 * H)[0])
ok("no known price is refused under a limit", ask("999", {"measured": False, "why_unmeasured": "no price"}, 1) == (False, "WARN verdict=box_refused_unpriced owner=w provider=modal: no price\n"))
ok("a limit that is not a number refuses", not ask("fifty", q4, 1)[0])
with contextlib.redirect_stdout(io.StringIO()) as out:
    ok("no limit set lets it through and says so", B.day_limit_ok("w", q4, H, "modal"))
ok("and names the setting", "box_day_limit_unset" in out.getvalue())

os.environ["AMUX_BOX_FLEET_USD_DAY_MAX"] = "100"
with contextlib.redirect_stdout(io.StringIO()):
    B.day_limit_ok("w", q4, H, "modal")
import fcntl
with open(Path(tmp) / ".spend.lock", "a") as f:
    try:
        fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
        held = False
    except OSError:
        held = True
    ok("a second start waits until the first has its record", held)
    B.save(box("h", noon, 1, usd=1))
    fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
    ok("and goes on once it has", True)
print(f"PASS {n} checks (a day's limit over every cloud, from receipts and running boxes)")
