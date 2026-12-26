#!/usr/bin/env python3
"""Check this package without amux. Needs only Python 3 (and openssl for the signatures).

  python3 verify.py

1. Every file listed in manifest.json has the SHA-256 the manifest says.
2. Every ledger row in records.json hashes to the hash it was sealed with.
3. With openssl 3 installed: manifest.json and checkpoint.json were signed by the key in
   public-key.pem. Compare that key with one the organization gave you another way.
"""
import hashlib, json, os, subprocess, sys, tempfile

here = os.path.dirname(os.path.abspath(__file__))
bad = []


def read(name):
    with open(os.path.join(here, name), "rb") as f:
        return f.read()


def row_hash(prev, fields):
    buf = prev
    for f in fields:
        buf += "\x1e" + ("\x00" if f is None else f)
    return hashlib.sha256(buf.encode()).hexdigest()


def signed(message, signature_hex, what):
    with tempfile.TemporaryDirectory() as d:
        m, s = os.path.join(d, "m"), os.path.join(d, "s")
        open(m, "wb").write(message)
        open(s, "wb").write(bytes.fromhex(signature_hex))
        try:
            r = subprocess.run(["openssl", "pkeyutl", "-verify", "-pubin", "-inkey", os.path.join(here, "public-key.pem"),
                                "-rawin", "-in", m, "-sigfile", s], capture_output=True, text=True)
        except FileNotFoundError:
            print(f"signature on {what}: NOT CHECKED (openssl is not installed)")
            return
    out = r.stdout + r.stderr
    if r.returncode == 0:
        print(f"signature on {what}: good")
    elif "Signature Verification Failure" in out:
        bad.append(f"the signature on {what} does not match")
    else:
        print(f"signature on {what}: NOT CHECKED (this openssl cannot check Ed25519: {out.strip().splitlines()[:1]})")


manifest_bytes = read("manifest.json")
manifest = json.loads(manifest_bytes)
for name, want in manifest["files"].items():
    try:
        if hashlib.sha256(read(name)).hexdigest() != want:
            bad.append(f"{name} was changed after the package was made")
    except OSError:
        bad.append(f"{name} is missing")
print(f"files: {len(manifest['files'])} listed")

good = erased = unsealed = 0
for r in json.loads(read("records.json")):
    if r["redacted"]:
        erased += 1
    elif not r["hash"]:
        unsealed += 1
    elif row_hash(r["prev_hash"], r["fields"]) == r["hash"]:
        good += 1
    else:
        bad.append(f"ledger row {r['seq']} does not match the hash it was sealed with")
print(f"ledger rows: {good} match their hash, {erased} had a person's name erased, {unsealed} not sealed yet")

signed(manifest_bytes, read("manifest.sig").decode().strip(), "manifest.json")
if "checkpoint.json" in manifest["files"]:
    cp = json.loads(read("checkpoint.json"))
    if cp.get("signed_message"):
        signed(cp["signed_message"].encode(), cp["signature"], "checkpoint.json")

for b in bad:
    print("PROBLEM:", b)
print("RESULT:", f"{len(bad)} problem(s)" if bad else "nothing in this package was changed")
sys.exit(1 if bad else 0)
