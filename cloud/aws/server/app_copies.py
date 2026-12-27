#!/usr/bin/env python3
"""The apps' own databases, in the same continuous copy as amux's (setup.sh).

  app_copies.py config OUT REGION BUCKET INSTANCE     write Litestream's settings; exit 0 changed, 3 the same
  app_copies.py take                                  the minute's copy of each app's database, for root alone
  app_copies.py restore REGION BUCKET FROM [AT]       bring every app's database back from server FROM

Each app keeps its data in ~/.amux/pages/<app>/page.db. Runs as root, in a folder AI workers own, so a name is a
plain word and a link is never followed: neither the app's folder nor its database. Looking first and opening later would
not do: a worker can put a link there in between. So the amux user reads each database, in a view where
nothing but that app's folder is there, and hands root its contents through a pipe. Root keeps them in a folder of its own, and that is what goes to S3.

An app with a user of its own keeps its data where no worker can go. Whoever installs it names it in
/etc/amux/app-databases, which only root writes: one a line, "shop /var/lib/shop/data/shop.db". On a new server its
newest copy waits in /var/lib/amux-aws/app-data/<name>.db, for root alone, until the app is installed there.
"""
import json, os, re, shutil, sqlite3, stat, subprocess, sys, tempfile

HOME = os.environ.get("AMUX_COPIES_HOME", "/home/amux")
PAGES = HOME + "/.amux/pages"
NAME = re.compile(r"[a-z0-9][a-z0-9-]{0,47}")
LISTED = os.environ.get("AMUX_COPIES_LIST", "/etc/amux/app-databases")
TAKEN = os.environ.get("AMUX_COPIES_TAKEN", "/var/lib/amux-aws/app-copies")
MOST = 2 << 30   # bytes of one app's database
WAITING = os.environ.get("AMUX_COPIES_WAITING", "/var/lib/amux-aws/app-data")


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


# As the amux user, who can read no more than the workers can: the whole database as it is this moment, to stdout.
READ = """import os, sqlite3, sys
c = sqlite3.connect("file:" + sys.argv[1] + "?mode=ro", uri=True, timeout=20)
sys.stdout.buffer.write(c.serialize())"""


def only(folder):
    """A view with that one folder and the system's programs in it. A worker owns the folder and could make page.db a link to
    amux's own database, which the amux user may read: here such a link leads nowhere, whenever it is put there."""
    return ["bwrap", "--unshare-all", "--die-with-parent", "--clearenv", "--setenv", "PATH", "/usr/bin:/bin", "--ro-bind", "/usr", "/usr", "--symlink", "usr/bin", "/bin",
            "--symlink", "usr/lib", "/lib", "--symlink", "usr/lib64", "/lib64", "--dev", "/dev", "--tmpfs", "/tmp", "--bind", folder, "/app"]


def take_one(name, as_amux, view=only):
    folder = f"{PAGES}/{name}"
    at = "/app" if view is only else folder
    r = subprocess.run(as_amux + view(folder) + ["python3", "-I", "-c", READ, at + "/page.db"], capture_output=True, timeout=120)
    if r.returncode or not r.stdout or len(r.stdout) > MOST:
        return "not read: " + (r.stderr.decode(errors="replace").strip().splitlines() or ["empty or too large"])[-1][:200]
    new = sqlite3.connect(":memory:")
    kept = sqlite3.connect(f"{TAKEN}/{name}.db", timeout=20)
    try:
        # Bytes 18 and 19 say that a log file stands beside the database. What was read holds the log's contents already.
        new.deserialize(r.stdout[:18] + b"\x01\x01" + r.stdout[20:])
        kept.execute("PRAGMA journal_mode=WAL")
        if list(new.iterdump()) != list(kept.iterdump()):   # nothing new, nothing sent
            new.backup(kept)
    except (sqlite3.Error, UnicodeDecodeError) as e:
        return "not kept: %s" % e
    finally:
        kept.close()
        new.close()


def take(as_amux=("runuser", "-u", "amux", "--", "env", "HOME=" + HOME), view=only):
    os.makedirs(TAKEN, mode=0o700, exist_ok=True)
    bad = 0
    for n in apps():
        why = take_one(n, list(as_amux), view)
        if why:
            bad += 1
            print(f"verdict=app_copy_not_taken app={n} why={why}", file=sys.stderr)
    return bad


def taken():
    """The apps whose copy is in root's folder."""
    return [n for n in apps() if own(f"{TAKEN}/{n}.db", stat.S_ISREG)]


def listed():
    """{name: path} for each app that keeps its data itself. One that is not there yet is left out, and said."""
    out = {}
    try:
        lines = open(LISTED).read().splitlines()
    except FileNotFoundError:
        return out
    for line in lines:
        name, _, path = line.split("#")[0].strip().partition(" ")
        path = path.strip()
        if not name:
            continue
        if not NAME.fullmatch(name) or not path.startswith("/") or os.path.normpath(path) != path:
            print("verdict=app_database_line_refused line=%r" % line[:80], file=sys.stderr)
        elif not own(path, stat.S_ISREG):
            print("verdict=app_database_missing app=%s" % name, file=sys.stderr)
        else:
            out[name] = path
    return out


def replica(region, bucket, path):
    return {"type": "s3", "region": region, "bucket": bucket, "path": path}


def config(region, bucket, instance):
    """Litestream reads YAML, and JSON is YAML."""
    # The bucket forgets old files (backup.tf). This server is not allowed to, so it is told never to try.
    keep = {"sync-interval": "60s", "snapshot-interval": "24h", "retention": "87600h"}
    dbs = [{"path": HOME + "/.amux/amux.db", "replicas": [{**replica(region, bucket, f"db/{instance}"), **keep}]}]
    # Beside amux's own copy and not under it, so counting one never counts the other.
    dbs += [{"path": f"{TAKEN}/{n}.db", "replicas": [{**replica(region, bucket, f"db/{instance}.apps/{n}"), **keep}]} for n in taken()]
    dbs += [{"path": p, "replicas": [{**replica(region, bucket, f"db/{instance}.data/{n}"), **keep}]} for n, p in listed().items()]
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


def copied(region, bucket, source, kind="apps"):
    """The apps server `source` copied."""
    import boto3
    pages = boto3.client("s3", region_name=region).get_paginator("list_objects_v2").paginate(Bucket=bucket, Prefix=f"db/{source}.{kind}/", Delimiter="/")
    names = [p["Prefix"].rstrip("/").rsplit("/", 1)[1] for page in pages for p in page.get("CommonPrefixes", [])]
    return [n for n in names if NAME.fullmatch(n)]


# As the amux user: root never writes to a path in a home that AI workers can put a link in.
PUT = 'umask 077; d=~/.amux/pages/"$1"; mkdir -p "$d"; [ ! -L "$d" ]; cat > "$d/page.db.restored"; rm -f "$d/page.db-wal" "$d/page.db-shm"; mv -f "$d/page.db.restored" "$d/page.db"'


def put_aside(name, target):
    """Root's own folder: the app's user may not exist yet, and nobody else may read it."""
    os.makedirs(WAITING, mode=0o700, exist_ok=True)
    os.chmod(WAITING, 0o700)
    new = f"{WAITING}/{name}.db.new"
    with open(target, "rb") as f, open(os.open(new, os.O_WRONLY | os.O_CREAT | os.O_TRUNC | os.O_NOFOLLOW, 0o600), "wb") as g:
        shutil.copyfileobj(f, g)
    os.replace(new, f"{WAITING}/{name}.db")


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
    if as_amux is None:
        return put_aside(name, target)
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
            why = restore_one(n, settings, target, at, as_amux and list(as_amux))
        if why:
            bad[n] = why
            print(f"verdict=app_restore_failed app={n} why={why}")
    print(f"verdict=app_restore_done apps={len(names)} restored={len(names) - len(bad)} failed={len(bad)}")
    return bad


def main(a):
    if a[0] == "take":
        return 1 if take() else 0
    if a[0] == "config":
        return 0 if write_config(*a[1:]) else 3
    region, bucket, source = a[1:4]
    at = a[4] if len(a) > 4 else ""
    bad = restore(copied(region, bucket, source), lambda n: replica(region, bucket, f"db/{source}.apps/{n}"), at)
    bad.update(restore(copied(region, bucket, source, "data"), lambda n: replica(region, bucket, f"db/{source}.data/{n}"), at, as_amux=None))
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
