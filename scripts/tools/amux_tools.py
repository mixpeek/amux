#!/usr/bin/env python3
"""Outside apps amux builds and installs (docs/design/external-tools.md).

One module for both ends, so the builder and the installer cannot disagree about
a name: the GitHub workflow (.github/workflows/tools-build.yml) asks `plan` what
to build, and the Mac's installer (scripts/tools/sync.py) asks the same
functions what it should be running.

    amux_tools.py plan [--own-repo OWNER/NAME] [--force]   # the build matrix, as JSON
    amux_tools.py resolve [ID...]                     # each tool's upstream tag and commit
    amux_tools.py web-inputs SRC                      # trunk and fonts SRC's own release uses

A tool's build is named by its upstream commit, never by a date or a run, so
"is this built?" is a lookup by name and a rebuild of the same commit is a no-op.
"""
import json
import os
import re
import sys
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
REGISTRY = os.path.join(HERE, "..", "..", "tools", "registry.json")
API = "https://api.github.com"
CLI_TARGET = "macos-aarch64"


def load_registry(path=None):
    with open(path or os.environ.get("AMUX_TOOLS_REGISTRY") or REGISTRY) as f:
        reg = json.load(f)
    d = reg.get("defaults", {})
    out = {}
    for tid, t in reg["tools"].items():
        if t.get("enabled", True) is False:
            continue
        name = t["repo"].split("/", 1)[1]
        out[tid] = {
            "id": tid,
            "repo": t["repo"],
            "label": t.get("label", tid),
            "group": t.get("group", "other"),
            "track": t.get("track", d.get("track", "latest-release")),
            "cli_package": t.get("cli_package", name + "-cli"),
            "cli_bin": t.get("cli_bin", name + "-cli"),
            "web": t.get("web", d.get("web")),
            "mcp": t.get("mcp", d.get("mcp", [])),
            # False for an app whose CLI takes no folder options (FilmCraft,
            # LightCraft, LoopCraft): its own `mcp` arguments, and no folder flags.
            "confined": t.get("confined", True),
            "bridge": t.get("bridge", d.get("bridge")),
            "native": [e.lower() for e in t.get("native", [])],
            "also": [e.lower() for e in t.get("also", [])],
            # The builds it gets. An app that edits no files (Craft Anything)
            # needs no browser build: ["cli"].
            "kinds": t.get("kinds", ["cli", "web"]),
            # False: workers call it, but the Craft tab and Files never offer it.
            "files": t.get("files", True),
        }
    return out


def artifact_names(tid, sha):
    """The two artifacts one build of `tid` at `sha` makes."""
    s = sha[:12]
    return {"cli": f"tool-{tid}-{s}-cli-{CLI_TARGET}", "web": f"tool-{tid}-{s}-web"}


def gh_get(path, token=None):
    req = urllib.request.Request(API + path, headers={"Accept": "application/vnd.github+json",
                                                     "User-Agent": "amux-tools"})
    tok = token if token is not None else os.environ.get("GH_TOKEN") or os.environ.get("GITHUB_TOKEN")
    if tok:
        req.add_header("Authorization", "Bearer " + tok)
    with urllib.request.urlopen(req, timeout=30) as r:
        return json.load(r)


def resolve(tool, get=gh_get):
    """The upstream tag and commit this tool should be at.

    latest-release: the newest release by publish time, a nightly included
    (GitHub's /releases/latest skips prereleases, and most of these apps ship
    nightlies only). The commit is the one the tag names, read from the tag
    itself so a moved branch cannot change what a tag means."""
    if tool["track"] != "latest-release":
        raise ValueError(f"{tool['id']}: unknown track {tool['track']!r}")
    rels = get(f"/repos/{tool['repo']}/releases?per_page=5")
    rels = [r for r in rels if not r.get("draft")]
    if not rels:
        raise LookupError(f"{tool['id']}: {tool['repo']} has no release")
    rel = max(rels, key=lambda r: r.get("published_at") or "")
    commit = get(f"/repos/{tool['repo']}/commits/{rel['tag_name']}")
    return {"tag": rel["tag_name"], "sha": commit["sha"], "published_at": rel.get("published_at")}


def artifact_exists(own_repo, name, get=gh_get):
    """Whether `own_repo` holds an unexpired artifact called `name`. Asked by
    name: the amux repo keeps thousands of CI artifacts, and paging them all on
    every plan would cost more than the builds it saves."""
    found = get(f"/repos/{own_repo}/actions/artifacts?name={name}&per_page=5")
    return any(not a.get("expired") for a in found.get("artifacts", []))


def plan(tools, exists, force=False, get=gh_get):
    """Which tools need building: those whose upstream commit has no unexpired
    artifact of each kind (`exists(name)`). Returns (matrix rows, per-tool report)."""
    rows, report = [], []
    for tid, t in sorted(tools.items()):
        try:
            up = resolve(t, get)
        except Exception as e:  # one unreachable repo must not stop the others
            report.append({"id": tid, "verdict": "tool_resolve_failed", "error": str(e)})
            continue
        names = artifact_names(tid, up["sha"])
        missing = [k for k, n in names.items() if k in t.get("kinds", ("cli", "web")) and (force or not exists(n))]
        report.append({"id": tid, "tag": up["tag"], "sha": up["sha"],
                       "verdict": "tool_build_needed" if missing else "tool_build_current",
                       "missing": missing})
        for kind in missing:
            rows.append({"id": tid, "kind": kind, "repo": t["repo"], "sha": up["sha"], "tag": up["tag"],
                         "artifact": names[kind], "cli_package": t["cli_package"],
                         "cli_bin": t["cli_bin"], "web": t["web"] or ""})
    return rows, report


# The Trunk releases a build may use, each with its published sha256. An app that
# asks for another one fails by name until its checksum is added here.
TRUNK_SHA256 = {
    "0.21.14": "f2b4680cd239693a646a2795e4633c625328d7b2a044fbe749fa3a2fe9e7036b",
    "0.22.2": "26fca8a9952e46cd7d8b8b9a2e2c1786c090fc14b8e10b6678ab4d0f9f1a385f",
}
# craft-common-actions release.yml's default, used by every app that names none.
TRUNK_DEFAULT = "0.21.14"


def web_inputs(release_yml):
    """The Trunk version and craft-fonts commit an app's own release builds its
    browser version with, read from its release workflow.

    One Trunk for every app broke two of them in turn: MaterialCraft and
    TextureCraft need 0.22.2, and PhotoCraft's package script expects the file
    names 0.21.14 writes. FilmCraft's refuses a build without the fonts."""
    def value(key):
        m = re.search(rf"^\s*{key}:\s*[\"']?([^\s\"'#]+)", release_yml, re.M)
        return m.group(1) if m else None
    trunk = value("trunk-version") or TRUNK_DEFAULT
    if trunk not in TRUNK_SHA256:
        raise LookupError(f"this app's release uses Trunk {trunk}; add its sha256 to TRUNK_SHA256 in scripts/tools/amux_tools.py")
    fonts = value("craft-fonts-ref") if value("web-craft-fonts") == "true" else None
    if fonts and not re.fullmatch(r"[0-9a-f]{40}", fonts):
        raise LookupError(f"craft-fonts-ref is not a commit: {fonts}")
    return {"trunk_version": trunk, "trunk_sha256": TRUNK_SHA256[trunk], "fonts_ref": fonts or ""}


def main(argv):
    if not argv or argv[0] not in ("plan", "resolve", "web-inputs"):
        print(__doc__.strip(), file=sys.stderr)
        return 2
    if argv[0] == "web-inputs":
        path = os.path.join(argv[1], ".github", "workflows", "release.yml")
        text = ""
        if os.path.exists(path):
            with open(path) as f:
                text = f.read()
        else:
            print(f"::warning::{path} is missing; using Trunk {TRUNK_DEFAULT} and no fonts", file=sys.stderr)
        try:
            got = web_inputs(text)
        except LookupError as e:
            print(f"::error::{e}", file=sys.stderr)
            return 1
        print("".join(f"{k}={v}\n" for k, v in got.items()), end="")
        return 0
    tools = load_registry()
    if argv[0] == "resolve":
        for tid in argv[1:] or sorted(tools):
            print(json.dumps({"id": tid, **resolve(tools[tid])}))
        return 0
    own = argv[argv.index("--own-repo") + 1] if "--own-repo" in argv else os.environ.get("GITHUB_REPOSITORY", "mixpeek/amux")
    only = os.environ.get("AMUX_TOOLS_ONLY", "").split(",")
    if any(only):
        tools = {k: v for k, v in tools.items() if k in only}
    rows, report = plan(tools, lambda n: artifact_exists(own, n), force="--force" in argv)
    for r in report:
        print(json.dumps(r), file=sys.stderr)
    print(json.dumps({"include": rows}))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
