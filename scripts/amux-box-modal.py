#!/usr/bin/env python3
"""Modal as a cloud for `amux box` (owner, 2026-12-14: "add modal as a provider for amux box", and
"create an image with amux and anything else and use that moving forward").

scripts/amux-box.py calls this for every Modal step, so the box logic (goal check, TTL, reaper,
receipts, settings copy, files, grants) is the same as on Google Cloud. A Modal box is a Sandbox:

- its image is the published amux image (amux, Claude Code, Codex, Gemini, node, git) plus Caddy,
  the door and cloud/modal/box-entry.sh. It is built once and reused: its id is kept in
  ~/.amux/boxes/modal-image.json, keyed by a hash of what goes into it, and rebuilt when that changes;
- it runs box-entry.sh: amux on 127.0.0.1, the door, and Caddy on :8080 behind Modal's TLS tunnel,
  so its one address answers only through the door;
- Modal ends it at its timeout (the box's TTL) and after its idle timeout.

Commands (JSON on stdout; anything secret arrives on stdin, never argv):
  image                                  build or reuse the image; prints {"image_id", "reused"}
  create                                 stdin {"id","ttl_s","idle_s","cpu","memory_mb","gpu","owner_email","owner_hash"}
  exec SANDBOX_ID -- CMD                 run CMD with bash -lc; stdin is passed through; exit code is CMD's
  status SANDBOX_ID                      {"running": bool, "returncode": int|null}
  terminate SANDBOX_ID
"""
import hashlib
import json
import os
import sys
import time
from pathlib import Path

os.environ.setdefault("MODAL_IMAGE_BUILDER_VERSION", "2025.06")
import modal  # noqa: E402

REPO = Path(__file__).resolve().parents[1]
APP = os.environ.get("AMUX_BOX_MODAL_APP", "amux-box")
BASE = os.environ.get("AMUX_BOX_MODAL_BASE_IMAGE", "ghcr.io/mixpeek/amux:latest")
ENTRY = REPO / "cloud" / "modal" / "box-entry.sh"
DOOR = REPO / "cloud" / "desktop" / "door.py"
STATE = Path(os.environ.get("AMUX_BOX_DIR") or Path.home() / ".amux" / "boxes") / "modal-image.json"
PORT = 8080


def out(d):
    print(json.dumps(d), flush=True)


def recipe_key() -> str:
    h = hashlib.sha256()
    h.update(BASE.encode())
    for p in (ENTRY, DOOR):
        h.update(p.read_bytes())
    return h.hexdigest()[:16]


def build_image():
    return (modal.Image.from_registry(BASE)
            .apt_install("caddy", "gh", "openssl", "curl", "rsync", "sudo")
            # The amux Cloud layout: amux runs as the `amux` user, root runs the door and Caddy, so
            # every `sudo -u amux -H ...` step amux-box.py uses on Google Cloud works here unchanged.
            .run_commands("id amux >/dev/null 2>&1 || useradd -m -s /bin/bash amux")
            .add_local_file(str(DOOR), "/opt/amux-door/door.py", copy=True)
            .add_local_file(str(ENTRY), "/opt/amux-box/box-entry.sh", copy=True)
            .run_commands("chmod 755 /opt/amux-box/box-entry.sh /opt/amux-door/door.py"))


def image(app):
    """The box image, built once per recipe and reused by id after that."""
    key = recipe_key()
    try:
        saved = json.loads(STATE.read_text())
    except (OSError, ValueError):
        saved = {}
    if saved.get("key") == key and saved.get("image_id"):
        return modal.Image.from_id(saved["image_id"]), True
    img = build_image()
    img.build(app)
    STATE.parent.mkdir(parents=True, exist_ok=True)
    STATE.write_text(json.dumps({"key": key, "image_id": img.object_id, "base": BASE, "built": int(time.time())}))
    return img, False


def cmd_image():
    app = modal.App.lookup(APP, create_if_missing=True)
    img, reused = image(app)
    out({"image_id": img.object_id, "reused": reused})


def cmd_create():
    req = json.loads(sys.stdin.read())
    app = modal.App.lookup(APP, create_if_missing=True)
    img, reused = image(app)
    secret = modal.Secret.from_dict({"AMUX_BOX_OWNER_EMAIL": req["owner_email"], "AMUX_BOX_OWNER_HASH": req["owner_hash"]})
    kw = dict(image=img, app=app, timeout=int(req["ttl_s"]), encrypted_ports=[PORT], secrets=[secret],
              cpu=float(req.get("cpu") or 4), memory=int(req.get("memory_mb") or 16384), name=req["id"])
    if req.get("idle_s"):
        kw["idle_timeout"] = int(req["idle_s"])
    if req.get("gpu"):
        kw["gpu"] = req["gpu"]
    sb = modal.Sandbox.create("/opt/amux-box/box-entry.sh", **kw)
    url = ""
    deadline = time.time() + 120
    while time.time() < deadline:
        tun = sb.tunnels()
        if PORT in tun:
            url = tun[PORT].url
            break
        time.sleep(2)
    out({"sandbox_id": sb.object_id, "url": url, "image_id": img.object_id, "image_reused": reused})


def cmd_exec(sid, argv):
    sb = modal.Sandbox.from_id(sid)
    # Bytes both ways: `amux box pull` streams a tar archive out, `--dir` streams one in.
    p = sb.exec("bash", "-lc", " ".join(argv) if len(argv) != 1 else argv[0], text=False)
    data = sys.stdin.buffer.read() if not sys.stdin.isatty() else b""
    if data:
        p.stdin.write(data)
    p.stdin.write_eof()
    p.stdin.drain()
    for chunk in p.stdout:
        sys.stdout.buffer.write(chunk)
    sys.stderr.buffer.write(p.stderr.read())
    p.wait()
    sys.stdout.buffer.flush()
    return p.returncode or 0


def cmd_status(sid):
    sb = modal.Sandbox.from_id(sid)
    rc = sb.poll()
    out({"running": rc is None, "returncode": rc})


def cmd_terminate(sid):
    sb = modal.Sandbox.from_id(sid)
    sb.terminate()
    out({"terminated": sid})


def main(argv):
    if not argv:
        print(__doc__)
        return 2
    c = argv[0]
    if c == "image":
        cmd_image()
    elif c == "create":
        cmd_create()
    elif c == "exec":
        rest = argv[2:]
        if rest[:1] == ["--"]:
            rest = rest[1:]
        return cmd_exec(argv[1], rest)
    elif c == "status":
        cmd_status(argv[1])
    elif c == "terminate":
        cmd_terminate(argv[1])
    else:
        print(__doc__)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
