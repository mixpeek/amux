#!/usr/bin/env python3
"""Outside apps amux builds and installs (docs/design/external-tools.md).

One module for both ends, so the builder and the installer cannot disagree about
a name: the GitHub workflow (.github/workflows/tools-build.yml) asks `plan` what
to build, and the Mac's installer (scripts/tools/sync.py) asks the same
functions what it should be running.

    amux_tools.py plan [--own-repo OWNER/NAME] [--force]   # the build matrix, as JSON
    amux_tools.py resolve [ID...]                     # the tag and commit each tool is pinned to
    amux_tools.py behind [ID...]                      # each pin beside the newest release, and the diff to read
    amux_tools.py web-inputs SRC                      # trunk and fonts SRC's own release uses
    amux_tools.py guide                               # write docs/craft-apps.md
    amux_tools.py web-unpack DIST OUT                 # the site in DIST's *-web-*.zip, as OUT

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
# The machines a CLI is built for, each with the GitHub runner that builds it
# natively. Linux is built on Ubuntu 22.04 (glibc 2.35), the oldest runner
# GitHub offers, so one build runs on Ubuntu 22.04 and later and on Debian 12;
# an older glibc fails its install check by name. ARM Linux (Hetzner CAX,
# Graviton, a Raspberry Pi 5) is built on GitHub's free ARM runner.
CLI_TARGETS = {"macos-aarch64": "macos-15", "linux-x86_64": "ubuntu-22.04",
               "linux-aarch64": "ubuntu-22.04-arm"}
# The public release the builder's publish job copies every build to, so a
# machine with no GitHub token (any customer box) can still install them.
RELEASE_TAG = "tools-builds"
# Linux libraries the apps' own CI installs before it builds (craft-common-actions gate).
LINUX_BUILD_PACKAGES = ("pkg-config libxkbcommon-dev libwayland-dev libx11-dev libxcb1-dev "
                        "libxcursor-dev libxrandr-dev libxi-dev libfontconfig1-dev libfreetype-dev "
                        "libgl1-mesa-dev libasound2-dev")


def _mac_hardware_is_arm64():
    """True on Apple Silicon even when this process runs translated by Rosetta,
    where platform.machine() says x86_64 (a sync started from an x86 parent,
    such as Homebrew's Intel coreutils, 2026-12-21)."""
    import subprocess
    try:
        r = subprocess.run(["/usr/sbin/sysctl", "-n", "hw.optional.arm64"], capture_output=True, text=True, timeout=5)
        return r.stdout.strip() == "1"
    except Exception:
        return False


def host_target(system=None, machine=None, mac_arm64=None):
    """The CLI build this machine runs, or None when none is built for it.
    `mac_arm64` is whether a Mac's hardware is Apple Silicon (asked of the
    machine when not given), so a Rosetta-translated sync still gets its CLI."""
    import platform
    s = (system or platform.system()).lower()
    m = (machine or platform.machine()).lower()
    m = {"arm64": "aarch64", "amd64": "x86_64"}.get(m, m)
    if s == "darwin" and m == "x86_64" and (mac_arm64 if mac_arm64 is not None else _mac_hardware_is_arm64()):
        m = "aarch64"
    t = f"{'macos' if s == 'darwin' else s}-{m}"
    return t if t in CLI_TARGETS else None


def registry_path():
    """The registry: AMUX_TOOLS_REGISTRY, else the repo's tools/registry.json,
    else the copy beside this file (a sync installs one in ~/.amux/tools/lib,
    so the installed sync.py and the proxy run without a checkout)."""
    if os.environ.get("AMUX_TOOLS_REGISTRY"):
        return os.environ["AMUX_TOOLS_REGISTRY"]
    if os.path.exists(REGISTRY):
        return REGISTRY
    return os.path.join(HERE, "registry.json")


GUIDE = ("use_for", "instead", "saves", "limits")
GROUPS = (("docs", "Documents"), ("design", "Design"), ("image", "Pictures"), ("video", "Video and animation"),
          ("audio", "Sound"), ("3d", "3D"), ("other", "Technical, materials and research"))


def guide_md(tools):
    """docs/craft-apps.md: which app for what, from the registry alone."""
    out = ["# Which Craft app for what", "",
           "Written by `python3 scripts/tools/amux_tools.py guide` from `tools/registry.json`. Edit the registry, "
           "then run it again; `scripts/tools/test_tools.py` fails while the two differ. The Craft tab's Apps view "
           "and the workers' `craft_apps` tool show the same words.", "",
           "Opening a file in one of the listed formats opens its app, once the app is installed (Craft > Apps). On a "
           "phone the built-in viewer comes first, with the app in the ⋯ menu.", "",
           "| You want to | App |", "|---|---|"]
    groups = [(g, title, [t for t in tools.values() if t["group"] == g]) for g, title in GROUPS]
    for _, _, ts in groups:
        out += [f"| {t['use_for'].rstrip('.')} | [{t['label']}](#{t['label'].lower().replace(' ', '-')}) |" for t in ts]
    for _, title, ts in groups:
        out += ["", f"## {title}"]
        for t in ts:
            opens = ", ".join(f"`{e}`" for e in t["native"] + t["also"]) or "none"
            out += ["", f"### {t['label']}", "", t["about"], "", f"- **Use it for:** {t['use_for']}",
                    f"- **Use something else for:** {t['instead']}", f"- **Opens from Files:** {opens}",
                    f"- **Writes:** {t['saves']}"]
            if t["limits"]:
                out.append(f"- **Know first:** {t['limits']}")
            out.append(f"- **Worker id:** `{t['id']}`, files in `~/Craft/{t['id']}`")
    return "\n".join(out) + "\n"


def load_registry(path=None):
    with open(path or registry_path()) as f:
        reg = json.load(f)
    d, pins = reg.get("defaults", {}), reg.get("pins", {})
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
            # The one commit amux builds and installs (resolve). None: neither.
            "pin": pins.get(tid),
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
            # build: amux's tools-build workflow builds it from its repo.
            # download: the vendor's own release, fetched and checked by its
            # published sha256 (Blender). Never built by amux.
            "source": t.get("source", "build"),
            "homepage": t.get("homepage", ""),
            "about": t.get("about", ""),
            # Which app for what (docs/craft-apps.md, the Apps view, craft_apps).
            **{k: t.get(k, "") for k in GUIDE},
        }
        if out[tid]["source"] == "download":
            out[tid]["kinds"] = t.get("kinds", ["app"])
            out[tid]["download"] = t.get("download", {})
    return out


# ---- What this machine chose to install (owner, 2026-12-23: "these should all
# be opt-in installs"). The Craft tab's Apps view writes the list through the
# server (POST/DELETE /api/tools/<id>/install); the installer and the worker
# proxy read it. Missing means the machine predates the choice: the installer
# seeds it from what is already installed, so nothing it had is dropped and a
# new machine starts with nothing.

CHOSEN = "chosen.json"


def read_chosen(root):
    """The ids this machine opted into, or None when it never chose."""
    try:
        with open(os.path.join(root, CHOSEN)) as f:
            d = json.load(f)
    except (OSError, ValueError):
        return None
    apps = d.get("apps") if isinstance(d, dict) else None
    return sorted({a for a in apps if isinstance(a, str)}) if isinstance(apps, list) else None


def write_chosen(root, ids):
    os.makedirs(root, exist_ok=True)
    p = os.path.join(root, CHOSEN)
    tmp = p + f".{os.getpid()}"
    with open(tmp, "w") as f:
        json.dump({"apps": sorted(set(ids)), "updated": int(__import__("time").time())}, f)
    os.replace(tmp, p)


def installed_ids(state):
    """Apps with any build installed, from the installer's state.json."""
    return sorted(t for t, st in (state.get("tools") or {}).items()
                  if any(isinstance(st.get(k), dict) for k in ("cli", "web", "app")))


# ---- Vendor downloads (source: download) -------------------------------------

def download_asset_name(tool, system=None, machine=None, mac_arm64=None):
    """The file of this machine's build in the vendor's release, as a pattern
    with {version}, or None when the vendor ships none for it."""
    import platform
    s = (system or platform.system()).lower()
    m = (machine or platform.machine()).lower()
    m = {"arm64": "aarch64", "amd64": "x86_64"}.get(m, m)
    if s == "darwin" and m == "x86_64" and (mac_arm64 if mac_arm64 is not None else _mac_hardware_is_arm64()):
        m = "aarch64"
    key = f"{'macos' if s == 'darwin' else s}-{m}"
    return (tool.get("download") or {}).get("assets", {}).get(key)


def fetch_text(url, timeout=30):
    req = urllib.request.Request(url, headers={"User-Agent": "amux-tools"})
    with urllib.request.urlopen(req, timeout=timeout) as r:
        return r.read().decode("utf-8", "replace")


def _vkey(v):
    return tuple(int(x) for x in re.findall(r"\d+", v))


def resolve_download(tool, fetch=fetch_text, asset=None):
    """The newest release that has this machine's build, from the vendor's
    index: {tag: version, sha: its published sha256, url, asset}. Blender's
    index is release/Blender<major.minor>/ holding blender-<v>-<platform>.<ext>
    and blender-<v>.sha256. At most four series are read, newest first."""
    dl = tool.get("download") or {}
    pattern = asset or download_asset_name(tool)
    if not pattern:
        raise LookupError(f"{tool['id']}: the vendor ships no build for this machine")
    base = dl["index"].rstrip("/") + "/"
    series = sorted(set(re.findall(dl["series"], fetch(base))), key=_vkey, reverse=True)
    for ser in series[:4]:
        page = fetch(base + ser + "/")
        names = set(re.findall(r'href="([^"/]+)"', page))
        versions = sorted({m.group(1) for n in names for m in [re.match(dl["version"], n)] if m}, key=_vkey, reverse=True)
        for v in versions:
            name = pattern.format(version=v)
            sums = dl["sha256"].format(version=v)
            if name not in names or sums not in names:
                continue
            for line in fetch(base + ser + "/" + sums).splitlines():
                parts = line.split()
                if len(parts) == 2 and parts[1].lstrip("*") == name and re.fullmatch(r"[0-9a-f]{64}", parts[0]):
                    return {"tag": v, "sha": parts[0], "url": base + ser + "/" + name, "asset": name}
            raise LookupError(f"{tool['id']}: {sums} has no sha256 for {name}")
    raise LookupError(f"{tool['id']}: no release in the newest series has {pattern}")


def artifact_names(tid, sha, target):
    """The artifacts one build of `tid` at `sha` makes for a machine of `target`
    (a CLI_TARGETS key; None for a machine no CLI is built for, so "cli" is None)."""
    s = sha[:12]
    return {"cli": f"tool-{tid}-{s}-cli-{target}" if target else None, "web": f"tool-{tid}-{s}-web"}


def gh_get(path, token=None):
    req = urllib.request.Request(API + path, headers={"Accept": "application/vnd.github+json",
                                                     "User-Agent": "amux-tools"})
    tok = token if token is not None else os.environ.get("GH_TOKEN") or os.environ.get("GITHUB_TOKEN")
    if tok:
        req.add_header("Authorization", "Bearer " + tok)
    with urllib.request.urlopen(req, timeout=30) as r:
        return json.load(r)


def resolve(tool, get=gh_get):
    """The commit this tool is built from and installed at: its pin in the registry.

    A Craft app's page runs on the dashboard's own origin, so its code can act as
    the signed-in person. Until it has an origin of its own, a build reaches a
    machine only through a commit here that moves the pin, made after the change
    was read (mixpeek-security, 2026-12-25). `newest` finds what a pin could move to."""
    pin = tool.get("pin") or {}
    if not re.fullmatch(r"[0-9a-f]{40}", pin.get("sha") or ""):
        raise LookupError(f"{tool['id']}: no pinned commit in tools/registry.json, so it is not built or installed")
    return {"tag": pin.get("tag") or pin["sha"][:12], "sha": pin["sha"]}


def newest(tool, get=gh_get):
    """The newest upstream release's tag and commit: what a pin could move to.

    latest-release: by publish time, a nightly included (GitHub's /releases/latest
    skips prereleases, and most of these apps ship nightlies only). The commit is
    the one the tag names, read from the tag itself so a moved branch cannot
    change what a tag means."""
    if tool["track"] != "latest-release":
        raise ValueError(f"{tool['id']}: unknown track {tool['track']!r}")
    rels = get(f"/repos/{tool['repo']}/releases?per_page=5")
    rels = [r for r in rels if not r.get("draft")]
    if not rels:
        raise LookupError(f"{tool['id']}: {tool['repo']} has no release")
    rel = max(rels, key=lambda r: r.get("published_at") or "")
    commit = get(f"/repos/{tool['repo']}/commits/{rel['tag_name']}")
    return {"tag": rel["tag_name"], "sha": commit["sha"], "published_at": rel.get("published_at")}


def behind(tools, get=gh_get):
    """Each built app's pin beside its newest release, with the page to read
    before moving it."""
    for tid, t in sorted(tools.items()):
        if t["source"] != "build":
            continue
        pin = (t.get("pin") or {}).get("sha")
        try:
            up = newest(t, get)
        except Exception as e:
            yield {"id": tid, "verdict": "tool_newest_failed", "error": str(e)}
            continue
        yield {"id": tid, "verdict": "tool_pin_newest" if pin == up["sha"] else "tool_pin_behind" if pin else "tool_unpinned",
               "pin": pin, "newest": up["sha"], "tag": up["tag"],
               **({"read": f"https://github.com/{t['repo']}/compare/{pin}...{up['sha']}"} if pin and pin != up["sha"] else {})}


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
        if t.get("source", "build") != "build":
            continue  # a vendor download (Blender): amux builds nothing for it
        try:
            up = resolve(t, get)
        except Exception as e:  # one unreachable repo must not stop the others
            report.append({"id": tid, "verdict": "tool_resolve_failed", "error": str(e)})
            continue
        kinds = t.get("kinds", ("cli", "web"))
        # One CLI per target machine, one browser build for all of them.
        wanted = [("cli", tg, artifact_names(tid, up["sha"], tg)["cli"]) for tg in CLI_TARGETS if "cli" in kinds]
        if "web" in kinds:
            wanted.append(("web", "", artifact_names(tid, up["sha"], None)["web"]))
        missing = [w for w in wanted if force or not exists(w[2])]
        report.append({"id": tid, "tag": up["tag"], "sha": up["sha"],
                       "verdict": "tool_build_needed" if missing else "tool_build_current",
                       "missing": [f"{k}-{tg}" if tg else k for k, tg, _ in missing],
                       # Every build this commit should have, built or not: the publish
                       # job copies any the public release lacks (RELEASE_TAG).
                       "wanted": [w[2] for w in wanted]})
        for kind, target, name in missing:
            rows.append({"id": tid, "kind": kind, "target": target,
                         "runs_on": CLI_TARGETS.get(target, "ubuntu-latest"),
                         "packages": LINUX_BUILD_PACKAGES if target.startswith("linux") else "",
                         "repo": t["repo"], "sha": up["sha"], "tag": up["tag"],
                         "artifact": name, "cli_package": t["cli_package"],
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


def web_unpack(dist, out):
    """Put the site an app's package.sh zipped into `out`. Most apps zip one
    folder (<app>-web-<version>/); AniCraft zips the site itself. Anything else
    is refused by name, so a changed layout never installs as an empty app."""
    import glob
    import shutil
    import zipfile
    zips = sorted(glob.glob(os.path.join(dist, "*-web-*.zip")))
    if len(zips) != 1:
        raise LookupError(f"expected one *-web-*.zip in {dist}, found {[os.path.basename(z) for z in zips]}")
    tmp = out + ".unpack"
    shutil.rmtree(tmp, ignore_errors=True)
    os.makedirs(tmp)
    with zipfile.ZipFile(zips[0]) as z:
        z.extractall(tmp)
    tops = os.listdir(tmp)
    site = tmp if "index.html" in tops else os.path.join(tmp, tops[0]) if len(tops) == 1 else ""
    if not site or not os.path.isfile(os.path.join(site, "index.html")):
        raise LookupError(f"{os.path.basename(zips[0])} has no index.html at its top or in its one folder: {sorted(tops)[:8]}")
    os.rename(site, out)
    shutil.rmtree(tmp, ignore_errors=True)


def main(argv):
    if not argv or argv[0] not in ("plan", "resolve", "behind", "web-inputs", "web-unpack", "guide"):
        print(__doc__.strip(), file=sys.stderr)
        return 2
    if argv[0] == "guide":
        with open(os.path.join(HERE, "..", "..", "docs", "craft-apps.md"), "w") as f:
            f.write(guide_md(load_registry()))
        return 0
    if argv[0] == "web-unpack":
        try:
            web_unpack(argv[1], argv[2])
        except LookupError as e:
            print(f"::error::{e}", file=sys.stderr)
            return 1
        return 0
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
        # With no names: every app amux builds. A vendor download (Blender) has no pin.
        failed = 0
        for tid in argv[1:] or sorted(t for t in tools if tools[t]["source"] == "build"):
            try:
                print(json.dumps({"id": tid, **resolve(tools[tid])}))
            except LookupError as e:  # one without a pin does not hide the rest
                failed = 1
                print(json.dumps({"id": tid, "verdict": "tool_resolve_failed", "error": str(e)}))
        return failed
    if argv[0] == "behind":
        for row in behind({k: v for k, v in tools.items() if not argv[1:] or k in argv[1:]}):
            print(json.dumps(row))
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
