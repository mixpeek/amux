#!/usr/bin/env python3
"""Can a reader with no context decide a needs-you card? (AMUX needs-you clarity)

Renders each card the way the dashboard shows it (title, then description) and
asks the helper model, as a judge, whether someone who has never seen amux, the
worker or the repo could make the decision from the card alone.

  scripts/needs_you_eval.py <cards.json> [--ids A,B,...] [--out result.json]

<cards.json> is a board listing (`/api/board?status=needsyou&slim=0`) or a
saved one. The judge runs `claude --print --model $AMUX_HELPER_MODEL` (default
haiku). Prints one line per card and a summary with measured and n_considered.
"""
import json
import os
import subprocess
import sys

JUDGE = """You are a busy company owner who has never seen this system, this worker or this codebase.
Below is a card in your "Needs you" queue. Read only the card.

Answer in JSON only, no prose: {{"decidable": true|false, "score": 1-5, "missing": "<what you would need to know, or empty>"}}
- decidable: could you make the call right now from this card alone?
- score: 5 = you know exactly what is asked, why it is yours, what yes and no do, and where to act; 1 = you cannot tell what is being asked.

CARD
Title: {title}

{desc}
"""


def judge(card, model):
    desc = (card.get("desc") or "")[:3500]
    prompt = JUDGE.format(title=card.get("title", ""), desc=desc)
    try:
        out = subprocess.run(
            ["claude", "--print", "--model", model],
            input=prompt, capture_output=True, text=True, timeout=180,
        ).stdout
    except Exception as e:  # noqa: BLE001 - one card failing is reported, not fatal
        return {"error": str(e)}
    start, end = out.find("{"), out.rfind("}")
    try:
        return json.loads(out[start:end + 1])
    except Exception:  # noqa: BLE001
        return {"error": "unparsed", "raw": out[:200]}


def main():
    args = sys.argv[1:]
    src = args[0]
    ids = None
    out_path = None
    if "--ids" in args:
        ids = args[args.index("--ids") + 1].split(",")
    if "--out" in args:
        out_path = args[args.index("--out") + 1]
    cards = json.load(open(src))
    by_id = {c["id"]: c for c in cards}
    picked = [by_id[i] for i in ids if i in by_id] if ids else cards[:12]
    model = os.environ.get("AMUX_HELPER_MODEL") or "haiku"
    rows = []
    for c in picked:
        v = judge(c, model)
        rows.append({"id": c["id"], "title": c.get("title"), **v})
        print(c["id"], v.get("score"), v.get("decidable"), "|", (v.get("missing") or v.get("error") or "")[:120])
    scored = [r for r in rows if isinstance(r.get("score"), (int, float))]
    summary = {
        "measured": bool(scored),
        "n_considered": len(picked),
        "n_scored": len(scored),
        "mean_score": round(sum(r["score"] for r in scored) / len(scored), 2) if scored else None,
        "decidable": sum(1 for r in scored if r.get("decidable") is True),
        "model": model,
    }
    print(json.dumps(summary))
    if out_path:
        json.dump({"summary": summary, "rows": rows}, open(out_path, "w"), indent=1)


if __name__ == "__main__":
    main()
