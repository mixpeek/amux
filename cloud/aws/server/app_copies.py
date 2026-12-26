#!/usr/bin/env python3
"""The apps' own databases, in the same continuous copy as amux's (setup.sh).

  app_copies.py config OUT REGION BUCKET INSTANCE     write Litestream's settings; exit 0 changed, 3 the same
  app_copies.py restore REGION BUCKET FROM [AT]       bring every app's database back from server FROM

Each app keeps its data in ~/.amux/pages/<app>/page.db. Runs as root, in a folder AI workers own, so a name is a
plain word and a link is never followed: neither the app's folder nor its database.
"""
import json, os, re, sqlite3, stat, subprocess, sys, tempfile

HOME = os.environ.get("AMUX_COPIES_HOME", "/home/amux")
PAGES = HOME + "/.amux/pages"
NAME = re.compile(r"[a-z0-9][a-z0-9-]{0,47}")


def own(path, kind):
    try:
        return kind(os.lstat(path).st_mode)
    except OSError:
        return False


def apps():
    """The apps with a database of their own, by name."""
    if not own(PAGES, stat.S_ISDIR):
        return []
    return [n for n in sorted(os.listdir(PAGES)) if NAME.fullmatch(n) and own(f"{PAGES}/{n}", stat.S_ISDIR) and own(f"{PAGES}/{n}/page.db", stat.S_ISREG)]


def replica(region, bucket, path):
    return {"type": "s3", "region": region, "bucket": bucket, "path": path}


def config(region, bucket, instance):
    """Litestream reads YAML, and JSON is YAML."""
    # The bucket forgets old files (backup.tf). This server is not allowed to, so it is told never to try.
    keep = {"sync-interval": "60s", "snapshot-interval": "24h", "retention": "87600h"}
    dbs = [{"path": HOME + "/.amux/amux.db", "replicas": [{**replica(region, bucket, f"db/{instance}"), **keep}]}]
    # Beside amux's own copy and not under it, so counting one never counts the other.
    dbs += [{"path": f"{PAGES}/{n}/page.db", "replicas": [{**replica(region, bucket, f"db/{instance}.apps/{n}"), **keep}]} for n in apps()]
    return json.dumps({"dbs": dbs}, indent=1) + "\n"


def write_config(out, region, bucket, instance):
    text = config(region, bucket, instance)
    try:
        with open(out) as f:
            if f.read() == text:
                return False
    except FileNotFoundError:
        pass
    with open(out + ".new", "w") as f:
        f.write(text)
    os.replace(out + ".new", out)
    print("verdict=app_copies_listed apps=%d" % (text.count('"path": "db/') - 1))
    return True


def copied(region, bucket, source):
    """The apps server `source` copied."""
    import boto3
    pages = boto3.client("s3", region_name=region).get_paginator("list_objects_v2").paginate(Bucket=bucket, Prefix=f"db/{source}.apps/", Delimiter="/")
    names = [p["Prefix"].rstrip("/").rsplit("/", 1)[1] for page in pages for p in page.get("CommonPrefixes", [])]
    return [n for n in names if NAME.fullmatch(n)]


# As the amux user: root never writes to a path in a home that AI workers can put a link in.
PUT = 'umask 077; d=~/.amux/pages/"$1"; mkdir -p "$d"; [ ! -L "$d" ]; cat > "$d/page.db.restored"; rm -f "$d/page.db-wal" "$d/page.db-shm"; mv -f "$d/page.db.restored" "$d/page.db"'


def restore_one(name, settings, target, at, as_amux):
    cmd = ["litestream", "restore", "-config", settings, "-o", target] + (["-timestamp", at] if at else []) + [target]
    r = subprocess.run(cmd, capture_output=True, text=True)
    if r.returncode or not os.path.exists(target):
        return "no copy: " + ((r.stderr or r.stdout).strip().splitlines() or ["nothing said"])[-1][:200]
    c = sqlite3.connect(target)
    try:
        if c.execute("PRAGMA integrity_check").fetchone()[0] != "ok":
            return "damaged"
    except sqlite3.DatabaseError as e:
        return "damaged: %s" % e
    finally:
        c.close()
    with open(target, "rb") as f:
        r = subprocess.run(as_amux + ["bash", "-ec", PUT, "put", name], stdin=f, capture_output=True, text=True)
    return "not put in place: " + r.stderr.strip()[:200] if r.returncode else None


def restore(names, spec, at="", as_amux=("runuser", "-u", "amux", "--", "env", "HOME=" + HOME)):
    """Every app is tried. One that fails keeps the database the server came with, and is named."""
    bad = {}
    for n in names:
        with tempfile.TemporaryDirectory(prefix="amux-app-") as t:
            settings, target = t + "/restore.yml", t + "/page.db"
            with open(settings, "w") as f:
                json.dump({"dbs": [{"path": target, "replicas": [spec(n)]}]}, f)
            why = restore_one(n, settings, target, at, list(as_amux))
        if why:
            bad[n] = why
            print(f"verdict=app_restore_failed app={n} why={why}")
    print(f"verdict=app_restore_done apps={len(names)} restored={len(names) - len(bad)} failed={len(bad)}")
    return bad


def main(a):
    if a[0] == "config":
        return 0 if write_config(*a[1:]) else 3
    region, bucket, source = a[1:4]
    names = copied(region, bucket, source)
    return 1 if restore(names, lambda n: replica(region, bucket, f"db/{source}.apps/{n}"), a[4] if len(a) > 4 else "") else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
