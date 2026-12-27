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
  job-image                              stdin {"ref"}: an image from a registry, by digest, warmed; {"image_id","secs"}
  job-create                             stdin {"id","ref"|"image_id","ttl_s","cpu","memory_mb","gpu","volumes","tags"}: a machine
                                         with that image and nothing else: no secret, no port, no amux
  freeze SANDBOX_ID                      its files as they are now, as an image: {"image_id","secs"}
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
JOBS_APP = os.environ.get("AMUX_BOX_MODAL_JOBS_APP", "amux-jobs")
# :main, as every other cloud server follows (cloud-image-main.yml). :latest moves only with a full
# cloud deploy, so a box could be older than this Mac, whose settings it then refused to import
# ("bundle schema 207 is newer than this server's 206", 2026-12-21).
BASE = os.environ.get("AMUX_BOX_MODAL_BASE_IMAGE", "ghcr.io/mixpeek/amux:main")
ENTRY = REPO / "cloud" / "modal" / "box-entry.sh"
DOOR = REPO / "cloud" / "desktop" / "door.py"
STATE = Path(os.environ.get("AMUX_BOX_DIR") or Path.home() / ".amux" / "boxes") / "modal-image.json"
PORT = 8080


def out(d):
    print(json.dumps(d), flush=True)


def base_digest() -> str:
    """The digest BASE points at now, from the registry, or "" when it cannot be read. The image
    cache keyed on BASE's NAME alone kept serving the amux of whenever it was first built, so a box
    ran yesterday's amux after main moved (2026-12-15); the digest makes a new amux a new image."""
    import urllib.request
    ref = BASE.split("@", 1)[0]
    host, _, rest = ref.partition("/")
    repo, _, tag = rest.rpartition(":") if ":" in rest.split("/")[-1] else (rest, "", "latest")
    try:
        with urllib.request.urlopen(f"https://{host}/token?scope=repository:{repo}:pull", timeout=15) as r:
            token = json.load(r).get("token", "")
        req = urllib.request.Request(f"https://{host}/v2/{repo}/manifests/{tag}", method="HEAD", headers={
            "Authorization": f"Bearer {token}",
            "Accept": ", ".join(("application/vnd.oci.image.index.v1+json",
                                 "application/vnd.docker.distribution.manifest.list.v2+json",
                                 "application/vnd.docker.distribution.manifest.v2+json",
                                 "application/vnd.oci.image.manifest.v1+json"))})
        with urllib.request.urlopen(req, timeout=15) as r:
            return r.headers.get("Docker-Content-Digest", "")
    except Exception as e:  # noqa: BLE001 - said on stderr; the cached image is used
        print(f"WARN verdict=box_modal_base_digest_unmeasured base={BASE}: {str(e)[:160]}", file=sys.stderr)
        return ""


def recipe_key(digest: str = "") -> str:
    h = hashlib.sha256()
    h.update(BASE.encode())
    h.update(digest.encode())
    for p in (ENTRY, DOOR):
        h.update(p.read_bytes())
    return h.hexdigest()[:16]


def build_image(digest: str = ""):
    # Built from the exact digest the key names, so the image is the amux the key says it is.
    src = BASE.split("@", 1)[0].rsplit(":", 1)[0] + "@" + digest if digest else BASE
    return (modal.Image.from_registry(src)
            .apt_install("caddy", "gh", "openssl", "curl", "rsync", "sudo")
            # The amux Cloud layout: amux runs as the `amux` user, root runs the door and Caddy, so
            # every `sudo -u amux -H ...` step amux-box.py uses on Google Cloud works here unchanged.
            .run_commands("id amux >/dev/null 2>&1 || useradd -m -s /bin/bash amux")
            .add_local_file(str(DOOR), "/opt/amux-door/door.py", copy=True)
            .add_local_file(str(ENTRY), "/opt/amux-box/box-entry.sh", copy=True)
            .run_commands("chmod 755 /opt/amux-box/box-entry.sh /opt/amux-door/door.py"))


def image(app):
    """The box image, built once per recipe and reused by id after that."""
    try:
        saved = json.loads(STATE.read_text())
    except (OSError, ValueError):
        saved = {}
    digest = base_digest()
    if not digest and saved.get("image_id"):
        # The registry could not be read: the last image is better than none, and it is said.
        print(f"WARN verdict=box_modal_image_unverified image={saved['image_id']} base_digest={saved.get('base_digest') or '?'}",
              file=sys.stderr)
        return modal.Image.from_id(saved["image_id"]), True
    key = recipe_key(digest)
    if saved.get("key") == key and saved.get("image_id"):
        return modal.Image.from_id(saved["image_id"]), True
    img = build_image(digest)
    img.build(app)
    STATE.parent.mkdir(parents=True, exist_ok=True)
    STATE.write_text(json.dumps({"key": key, "image_id": img.object_id, "base": BASE, "base_digest": digest,
                                 "built": int(time.time())}))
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
    if req.get("tags"):
        # Who is responsible and what it is for, visible in Modal's own console (owner, 2026-12-15).
        try:
            sb.set_tags({k: str(v)[:256] for k, v in req["tags"].items() if v})
        except Exception as e:  # noqa: BLE001 - tags are labels; the box still runs
            print(f"WARN verdict=box_modal_tags_failed: {str(e)[:160]}", file=sys.stderr)
    url = ""
    deadline = time.time() + 120
    while time.time() < deadline:
        tun = sb.tunnels()
        if PORT in tun:
            url = tun[PORT].url
            break
        time.sleep(2)
    out({"sandbox_id": sb.object_id, "url": url, "image_id": img.object_id, "image_reused": reused})


def job_image(app, req):
    if req.get("image_id"):
        return modal.Image.from_id(req["image_id"])
    ref = req["ref"]
    if "@sha256:" not in ref:
        raise SystemExit(f"a job image is named by its digest, not by a tag that can move: {ref}")
    img = modal.Image.from_registry(ref)
    img.build(app)
    return img


def cmd_job_image():
    req = json.loads(sys.stdin.read())
    t = time.time()
    img = job_image(modal.App.lookup(JOBS_APP, create_if_missing=True), {"ref": req["ref"]})
    out({"image_id": img.object_id, "secs": round(time.time() - t, 1)})


def cmd_job_create():
    """A bare machine (docs/design/pipeline-placement.md, "One job, one answer"). It gets the image it asked for, and
    whatever it may cost is bounded: the CPU and memory asked for are the most it can use."""
    req = json.loads(sys.stdin.read())
    app = modal.App.lookup(JOBS_APP, create_if_missing=True)
    t = time.time()
    img = job_image(app, req)
    cpu, mem = float(req["cpu"]), int(req["memory_mb"])
    kw = dict(image=img, app=app, timeout=int(req["ttl_s"]), cpu=(cpu, cpu), memory=(mem, mem), name=req["id"])
    if req.get("gpu"):
        kw["gpu"] = req["gpu"]
    vols = {}
    for v in req.get("volumes") or []:
        vol = modal.Volume.from_name(v["name"], create_if_missing=True)
        vols[v["path"]] = vol if v.get("write") else vol.read_only()
    if vols:
        kw["volumes"] = vols
    sb = modal.Sandbox.create("sleep", "infinity", **kw)
    if req.get("tags"):
        try:
            sb.set_tags({k: str(v)[:256] for k, v in req["tags"].items() if v})
        except Exception as e:  # noqa: BLE001 - tags are labels; the job still runs
            print(f"WARN verdict=box_modal_tags_failed: {str(e)[:160]}", file=sys.stderr)
    out({"sandbox_id": sb.object_id, "image_id": img.object_id, "secs": round(time.time() - t, 1)})


# Modal's stdin writer holds 2 MiB between drains and raises BufferError past it: `--dir` with a
# 436 MB folder failed on its first write (2026-12-21).
STDIN_CHUNK = 1 << 20


def send_stdin(src, dst) -> int:
    """Everything `src` has, to a Modal process's stdin, drained every chunk; returns the bytes sent."""
    n = 0
    while chunk := src.read(STDIN_CHUNK):
        dst.write(chunk)
        dst.drain()
        n += len(chunk)
    return n


def cmd_exec(sid, argv):
    sb = modal.Sandbox.from_id(sid)
    # Bytes both ways: `amux box pull` streams a tar archive out, `--dir` streams one in.
    p = sb.exec("bash", "-lc", " ".join(argv) if len(argv) != 1 else argv[0], text=False)
    if not sys.stdin.isatty():
        send_stdin(sys.stdin.buffer, p.stdin)
    p.stdin.write_eof()
    p.stdin.drain()
    for chunk in p.stdout:
        sys.stdout.buffer.write(chunk)
        sys.stdout.buffer.flush()   # a log is read while the work runs
    sys.stderr.buffer.write(p.stderr.read())
    p.wait()
    sys.stdout.buffer.flush()
    return p.returncode or 0


def cmd_status(sid):
    sb = modal.Sandbox.from_id(sid)
    rc = sb.poll()
    out({"running": rc is None, "returncode": rc})


def cmd_freeze(sid):
    t = time.time()
    img = modal.Sandbox.from_id(sid).snapshot_filesystem(timeout=1500)
    out({"image_id": img.object_id, "secs": round(time.time() - t, 1)})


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
    elif c == "job-image":
        cmd_job_image()
    elif c == "job-create":
        cmd_job_create()
    elif c == "exec":
        rest = argv[2:]
        if rest[:1] == ["--"]:
            rest = rest[1:]
        return cmd_exec(argv[1], rest)
    elif c == "status":
        cmd_status(argv[1])
    elif c == "freeze":
        cmd_freeze(argv[1])
    elif c == "terminate":
        cmd_terminate(argv[1])
    else:
        print(__doc__)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
