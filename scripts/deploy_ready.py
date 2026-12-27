#!/usr/bin/env python3
"""Get a held build ready while it waits, so that its install is a hash, a swap and a health check.

    deploy_ready.py prepare --repo <checkout> --sha <40 hex> [--includes <file>] [--live <40 hex>]
    deploy_ready.py take    --sha <40 hex> --out <file>

On 2026-12-26 a finished build waited 80 minutes and then took 16 more to install at load 110: 271 s
for the attestation check, 44 to unpack, 134 to sign. `prepare` does those three during the wait, on
GitHub's file for the commit that deploy_hosted.py has downloaded.

WHAT IS TRUSTED LATER. The check's result is kept for one exact program only: ready.json names the
commit, the commit GitHub built, the workflow, and the SHA-256 of the signed copy. It lives in
~/.amux/deploy-ready, a folder only this user can open; one that others could write is refused.
`take` hands the copy over once: it moves it out, reads its hash there and prints that hash, and the
builder reads it again right before the swap. Anything that does not match is deleted, and the
builder does the whole check from the start, as it did before this file.

`prepare` also deletes what is of no use any more: another commit's copy, and any the live server
already contains.
"""
import argparse
import fcntl
import hashlib
import json
import os
import re
import shutil
import stat
import subprocess
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import deploy_hosted as H  # noqa: E402

SIGNER = "%s/.github/workflows/%s@%s" % (H.REPO, H.WORKFLOW, H.REF)
SHA = re.compile("[0-9a-f]{40}")


def root():
    return os.environ.get("AMUX_DEPLOY_READY_DIR") or os.path.expanduser("~/.amux/deploy-ready")


def private(d):
    """A real folder, ours, that nobody else can open."""
    try:
        s = os.lstat(d)
    except OSError:
        return False
    return stat.S_ISDIR(s.st_mode) and s.st_uid == os.getuid() and not s.st_mode & 0o077


def digest(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for b in iter(lambda: f.read(1 << 20), b""):
            h.update(b)
    return h.hexdigest()


def say(msg):
    print("== DEPLOY READY " + msg, flush=True)


def sign(path):
    """As the builder signs it (rust-auto-build.sh); '-' when this host has no such identity, and
    the builder then does its own step."""
    who = os.environ.get("AMUX_CODESIGN_IDENTITY") or "amux-dev"
    try:
        have = subprocess.run(["security", "find-identity", "-v", "-p", "codesigning"], capture_output=True, text=True, timeout=60)
        if who not in have.stdout:
            return "-"
        r = subprocess.run(["codesign", "--force", "--sign", who, "--identifier", "com.amux.server-rs", "--timestamp=none", path],
                           capture_output=True, text=True, timeout=600)
        return who if r.returncode == 0 else "-"
    except (OSError, subprocess.SubprocessError):
        return "-"


def passed(repo, sha, live):
    """Does the live server already contain it?"""
    return bool(live) and (sha == live or H.git(repo, "merge-base", "--is-ancestor", sha, live).returncode == 0)


def prune(d, keep, repo="", live=""):
    for n in os.listdir(d):
        p = os.path.join(d, n)
        if n == ".lock":
            continue
        if n != keep or passed(repo, n, live):
            shutil.rmtree(p, ignore_errors=True)


def prepare(repo, sha, includes, cache, live=""):
    d = root()
    os.makedirs(d, mode=0o700, exist_ok=True)
    if not private(d):
        say("%s can be opened by others; nothing is prepared there verdict=deploy_ready_folder_refused" % d)
        return 1
    with open(os.path.join(d, ".lock"), "w") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError:
            return 0                            # the pass before this one is still at it
        prune(d, sha, repo, live)
        if os.path.exists(os.path.join(d, sha, "ready.json")) or passed(repo, sha, live):
            return 0
        built = next((c for c in (H.candidates(repo, sha, includes) if includes else [sha])
                      if os.path.isfile(os.path.join(cache, c, H.FILE))), "")
        if not built:
            return 0                            # nothing of GitHub's here to get ready
        tmp = os.path.join(d, ".making")
        shutil.rmtree(tmp, ignore_errors=True)
        os.mkdir(tmp, 0o700)
        try:
            # Its own copy first: what is checked is what is unpacked, whatever happens to the cache.
            z, b = os.path.join(tmp, H.FILE), os.path.join(tmp, "amux-server")
            shutil.copyfile(os.path.join(cache, built, H.FILE), z)
            H.verify(z, os.path.join(cache, built, H.BUNDLE), built)
            H.unpack_binary(z, b)
            os.unlink(z)
            signed = sign(b)
            facts = {"sha": sha, "built": built, "workflow": SIGNER, "sha256": digest(b), "signed": signed}
            with open(os.path.join(tmp, "ready.json"), "w") as f:
                json.dump(facts, f)
            os.rename(tmp, os.path.join(d, sha))
        except (H.Refused, OSError) as e:
            shutil.rmtree(tmp, ignore_errors=True)
            say("%s could not be got ready (%s); its install does every step itself verdict=deploy_ready_failed"
                % (sha, getattr(e, "reason", type(e).__name__)))
            return 1
        say("%s is verified, unpacked and signed (%s) while it waits sha256=%s verdict=deploy_ready_prepared"
            % (sha, signed, facts["sha256"][:16]))
    return 0


def take(sha, out):
    """Prints "<sha256> <signed as> <commit built>". The copy is gone from here afterwards."""
    d = root()
    own = os.path.join(d, sha)
    if not os.path.exists(own):
        return 1
    try:
        if not (private(d) and private(own)):
            raise ValueError("a folder others can open")
        with open(os.path.join(own, "ready.json")) as f:
            facts = json.load(f)
        if facts.get("sha") != sha or facts.get("workflow") != SIGNER or not SHA.fullmatch(str(facts.get("built"))):
            raise ValueError("checked for another commit or workflow")
        os.makedirs(os.path.dirname(out), exist_ok=True)
        os.replace(os.path.join(own, "amux-server"), out)
        if digest(out) != facts.get("sha256"):
            raise ValueError("not the program that was checked")
        os.chmod(out, 0o755)
    except (OSError, ValueError) as e:
        if os.path.exists(out):
            os.unlink(out)
        say("WARN the copy of %s is refused: %s; every step is done again verdict=deploy_ready_refused" % (sha, e))
        return 1
    finally:
        shutil.rmtree(own, ignore_errors=True)
    print("%s %s %s" % (facts["sha256"], facts.get("signed") or "-", facts["built"]))
    return 0


def main(argv):
    ap = argparse.ArgumentParser()
    sub = ap.add_subparsers(dest="cmd", required=True)
    p = sub.add_parser("prepare")
    p.add_argument("--repo", required=True)
    p.add_argument("--includes", default="")
    p.add_argument("--live", default="")
    t = sub.add_parser("take")
    t.add_argument("--out", required=True)
    for x in (p, t):
        x.add_argument("--sha", required=True)
    a = ap.parse_args(argv)
    if not SHA.fullmatch(a.sha):
        ap.error("--sha is 40 hex digits")
    os.umask(0o077)
    if a.cmd == "take":
        return take(a.sha, a.out)
    inc = []
    if a.includes and os.path.isfile(a.includes):
        inc = [l.strip() for l in open(a.includes) if l.strip()]
    cache = os.environ.get("AMUX_DEPLOY_HOSTED_DIR") or os.path.expanduser("~/.amux/hosted-server")
    return prepare(a.repo, a.sha, inc, cache, a.live if SHA.fullmatch(a.live) else "")


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
