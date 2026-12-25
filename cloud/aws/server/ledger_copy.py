"""Copy amux's signed ledger checkpoints to S3 when they have changed. Run hourly as root (setup.sh).

amux writes one checkpoint an hour to ~/.amux/ledger-checkpoints.jsonl (crates/amux-server/src/api/ledger_checkpoint.rs). A
worker on the server could rewrite that file. The copy goes where this server may add and never delete, so a rewrite shows.
amux's own S3 sink needs a stored access key, and this server has none by design. The bucket is locked in compliance mode
(backup.tf), which AWS accepts a write to only with a checksum on it.

  ledger_copy.py REGION BUCKET INSTANCE
"""
import hashlib
import subprocess
import sys
import time

FILE = "/home/amux/.amux/ledger-checkpoints.jsonl"
MARK = "/var/lib/amux-aws/ledger-copied"


def read():
    """As the amux user: root opens nothing in a home where a worker can leave a link."""
    r = subprocess.run(["runuser", "-u", "amux", "--", "head", "-c", "50000000", FILE], capture_output=True)
    return r.stdout if r.returncode == 0 else b""


def main(region, bucket, instance):
    body = read()
    if not body:
        print("verdict=ledger_copy_nothing_yet")
        return 0
    digest = hashlib.sha256(body).hexdigest()
    try:
        with open(MARK) as f:
            if f.read().strip() == digest:
                print("verdict=ledger_copy_unchanged")
                return 0
    except FileNotFoundError:
        pass
    import boto3
    key = "%s/%s.jsonl" % (instance, time.strftime("%Y/%m/%d/%H%M%S", time.gmtime()))
    boto3.client("s3", region_name=region).put_object(Bucket=bucket, Key=key, Body=body, ChecksumAlgorithm="SHA256")
    with open(MARK, "w") as f:
        f.write(digest)
    print("verdict=ledger_copy_done key=%s lines=%d" % (key, body.count(b"\n")))
    return 0


if __name__ == "__main__":
    sys.exit(main(*sys.argv[1:4]))
