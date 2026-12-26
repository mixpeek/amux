"""Rows come from docs/platform/score.json at the live commit. What each one is worth comes from CI
results and the live source, never from that file: a row there names its evidence and cannot say
that it is met. A source that cannot be read makes the answer "unknown" (exit 2), never "met"."""
import io, json, os, re, ssl, subprocess, sys, urllib.request, zipfile

HOME, REPO = os.path.expanduser("~"), "mixpeek/amux"
# The goal check runs a copy taken from origin/main, since a worker's checkout can be far behind it.
ROOT = os.environ.get("AMUX_GOAL_ROOT") or os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
PLATFORM_PATHS = ["crates", "e2e/platform", "e2e/platform-lifecycle.spec.ts", "docs/platform", ".github/workflows/platform.yml"]


class Unknown(Exception):
    pass


def run(*a, ok=(0,)):
    p = subprocess.run(a, cwd=ROOT, capture_output=True, text=True, timeout=45)
    if p.returncode not in ok:
        raise Unknown(f"{' '.join(a[:3])}: {(p.stderr or p.stdout).strip()[:140]}")
    return p.stdout


def live():
    url = run(HOME + "/.local/bin/amux", "url").strip()
    c = ssl._create_unverified_context()
    with urllib.request.urlopen(url + "/health", timeout=20, context=c) as r:
        return json.load(r)["commit_full"]


def github():
    out = run(HOME + "/.amux/github-app/get-token.sh")
    m = re.search(r"(?:GH_TOKEN|GITHUB_TOKEN)=['\"]?([^'\"\s;]+)", out)
    if not m:
        raise Unknown("no GitHub App token")
    head = {"Authorization": "Bearer " + m[1], "Accept": "application/vnd.github+json", "User-Agent": "amux"}

    def get(path, raw=False):
        try:
            if not raw:
                with urllib.request.urlopen(urllib.request.Request("https://api.github.com" + path, headers=head), timeout=30) as r:
                    return json.load(r)

            class Stay(urllib.request.HTTPRedirectHandler):
                def redirect_request(self, *a):
                    return None
            try:
                urllib.request.build_opener(Stay).open(urllib.request.Request("https://api.github.com" + path, headers=head), timeout=30)
            except urllib.error.HTTPError as e:
                if e.code != 302:
                    raise
                # The download address is signed; the token must not follow it there.
                with urllib.request.urlopen(e.headers["Location"], timeout=60) as r:
                    return r.read()
            raise Unknown("the artifact gave no address")
        except OSError as e:
            raise Unknown(f"GitHub {path.split('?')[0]}: {e}")
    return get


def results(commit):
    """The newest finished platform run whose code is the live code, and its result files."""
    get = github()
    try:
        runs = get(f"/repos/{REPO}/actions/workflows/platform.yml/runs?branch=main&status=completed&per_page=20")["workflow_runs"]
    except Unknown as e:
        if "404" in str(e):
            return None, {}
        raise
    for r in runs:
        sha = r["head_sha"]
        known = subprocess.run(["git", "merge-base", "--is-ancestor", sha, commit], cwd=ROOT, capture_output=True).returncode == 0
        if not known or run("git", "diff", "--name-only", sha, commit, "--", *PLATFORM_PATHS).strip():
            continue
        files = {}
        for a in get(f"/repos/{REPO}/actions/runs/{r['id']}/artifacts")["artifacts"]:
            if a["name"].startswith("platform-") and a["name"].endswith("-results") and not a["expired"]:
                with zipfile.ZipFile(io.BytesIO(get(f"/repos/{REPO}/actions/artifacts/{a['id']}/zip", raw=True))) as z:
                    for n in z.namelist():
                        if n.endswith(".json"):
                            files[os.path.basename(n)] = json.loads(z.read(n))
        return sha, files
    return None, {}


def matching(row, commit):
    out = run("git", "grep", "-lE", row["pattern"], commit, "--", *row["paths"], ok=(0, 1))
    return [f for f in (l.split(":", 1)[1] for l in out.splitlines()) if f not in row.get("keep", [])]


def judge(row, commit, files, since):
    """(met, why). Raises Unknown when its source cannot be read."""
    kind = row["kind"]
    if kind == "lifecycle":
        f = files.get("lifecycle.json")
        s = next((x for x in (f or {}).get("results", []) if x["n"] == row["n"]), None)
        return (s or {}).get("verdict") == "pass", (s or {}).get("verdict", "no result for the live code")
    if kind == "gone":
        # Old code is replaced when nothing matches it any more. `keep` names files that may still match.
        # A pattern that never matched would read as finished on its first day, so that is an error.
        left = matching(row, commit)
        if not left and not matching(row, since):
            raise Unknown(f"row {row['id']} matches nothing even where it started: its pattern is wrong")
        return not left, f"{len(left)} files left"
    if kind == "measure":
        v = (files.get("bench.json") or {}).get("scores", {}).get(row["score"])
        if v is None:
            return False, "not measured"
        ok = v <= row["max"] if "max" in row else v >= row["min"]
        return ok, f"{v}, target {row.get('max', row.get('min'))}"
    if kind == "test":
        v = (files.get("tests.json") or {}).get("tests", {}).get(row["test"])
        return v == "pass", v or "no such test ran"
    raise Unknown(f"row {row['id']} has an unknown kind {kind}")


def main():
    commit = live()
    run("git", "fetch", "-q", "origin", "main")
    score = json.loads(run("git", "show", f"{commit}:docs/platform/score.json"))
    rows = score["rows"]
    sha, files = results(commit)
    left = []
    for row in rows:
        met, why = judge(row, commit, files, score["since"])
        if "-v" in sys.argv:
            print("met " if met else "open", row["id"], "-", why)
        if not met:
            left.append(row["id"])
    done = len(rows) - len(left)
    print(json.dumps({"done": done, "total": len(rows), "summary": f"live {commit[:9]}, results from {(sha or 'none')[:9]}. Next: {', '.join(left[:4]) or 'nothing'}"}))
    return 0 if rows and not left else 1


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (Unknown, OSError, KeyError, ValueError, subprocess.TimeoutExpired) as e:
        print(f"cannot tell: {e}", file=sys.stderr)
        sys.exit(2)
