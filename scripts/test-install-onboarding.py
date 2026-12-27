#!/usr/bin/env python3
"""The one-line install as a new person runs it: `curl … | bash` in a terminal.

Every check here failed on the installers of 2026-12-25. stdin is the script, so the
old `[[ -t 0 ]]` prompt never appeared and anyone without Rust was turned away; an
interrupted clone was taken for a finished checkout; Linux ended with no server.
The functions are extracted from install.sh, so this cannot pass against a copy.
No network (file:// remotes), no build, no service: git remotes and HOMEs are temporary folders.
"""
import hashlib, json, os, pty, re, select, shutil, subprocess, sys, tempfile, time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SITE, INSTALL = ROOT / "site/install.sh", (ROOT / "install.sh").read_text()
passed = failed = 0


def check(ok, name, detail=""):
    global passed, failed
    passed, failed = passed + bool(ok), failed + (not ok)
    print(("PASS " if ok else "FAIL ") + name + ("" if ok else f": {str(detail)[-400:]}"))


def fn(name):
    m = re.search(rf"^( *){name}\(\) \{{.*?^\1\}}$", INSTALL, re.S | re.M) or re.search(rf"^ *{name}\(\) \{{.*\}}$", INSTALL, re.M)
    assert m, f"{name}() is not in install.sh; renamed?"
    return m.group(0)


def in_terminal(cmd, answers, env, limit=60):
    """Run cmd in a real terminal; type an answer each time a [Y/n] question appears."""
    pid, fd = pty.fork()
    if pid == 0:
        os.execvpe("bash", ["bash", "-c", cmd], env)
    out, seen, end = "", 0, time.time() + limit
    while time.time() < end:
        if not select.select([fd], [], [], 0.5)[0]:
            continue
        try:
            data = os.read(fd, 4096)
        except OSError:
            break
        if not data:
            break
        out += data.decode(errors="replace")
        while out.count("[Y/n] ") > seen:
            seen += 1
            os.write(fd, ((answers.pop(0) if answers else "n") + "\n").encode())
    else:
        os.kill(pid, 9)
    return os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1]), out


def git(*a, cwd=None):
    return subprocess.run(["git", "-c", "user.name=t", "-c", "user.email=t@example.com", *a], cwd=cwd, check=True, capture_output=True, text=True).stdout.strip()


with tempfile.TemporaryDirectory() as td:
    t = Path(td)
    base = {k: v for k, v in os.environ.items() if not k.startswith(("AMUX_", "GIT_"))} | {"HOME": str(t / "home"), "TERM": "xterm"}
    (t / "home").mkdir()

    # ---- questions, asked through the pipe the homepage command makes ----
    asker = "log_line() { :; }\n" + fn("can_ask") + "\n" + fn("ask") + "\nif ask 'Install Rust now?'; then echo SAID_YES; else echo SAID_NO; fi\n"
    (t / "ask.sh").write_text(asker)
    piped = f"cat '{t}/ask.sh' | bash"
    for answer, want in (("y", "SAID_YES"), ("", "SAID_YES"), ("n", "SAID_NO")):
        _, out = in_terminal(piped, [answer], base)
        check("Install Rust now?" in out and want in out, f"piped into bash, the question is asked and {answer!r} means {want}", out)
    r = subprocess.run(piped, shell=True, env=base, capture_output=True, text=True, start_new_session=True, timeout=60)
    check("SAID_NO" in r.stdout and "[Y/n]" not in r.stdout + r.stderr, "with no terminal nothing is asked or assumed", r.stdout + r.stderr)
    r = subprocess.run(piped, shell=True, env=base | {"AMUX_YES": "1"}, capture_output=True, text=True, start_new_session=True, timeout=60)
    check("SAID_YES" in r.stdout, "AMUX_YES=1 answers yes with no terminal", r.stdout)
    check("-t 0" not in re.sub(r"^\s*#.*$", "", INSTALL + SITE.read_text(), flags=re.M), "no prompt is gated on stdin being a terminal")

    # ---- site/install.sh: getting the source ----
    up = t / "up"
    (up / "site").mkdir(parents=True)
    (up / "install.sh").write_text("#!/usr/bin/env bash\necho REAL_INSTALLER_RAN\n")
    (up / "install.sh").chmod(0o755)
    (up / "site/big.html").write_text("x")
    git("init", "-q", "-b", "main", cwd=up)
    git("config", "uploadpack.allowFilter", "true", cwd=up)
    git("config", "uploadpack.allowAnySHA1InWant", "true", cwd=up)
    git("add", "-A", cwd=up); git("commit", "-qm", "one", cwd=up)
    get = f"cat '{SITE}' | bash"
    env = base | {"AMUX_REPO_URL": f"file://{up}"}
    dest = t / "home/Dev/amux"
    code, out = in_terminal(get, [], env)
    check(code == 0 and "REAL_INSTALLER_RAN" in out, "a new install downloads the source and runs its installer", out)
    check((dest / "install.sh").exists() and not (dest / "site").exists(), "without the website's files")
    check(git("rev-list", "--count", "HEAD", cwd=dest) == "1" and not git("status", "--porcelain", cwd=dest), "as a clean checkout with its history")

    (up / "new.txt").write_text("new"); git("add", "-A", cwd=up); git("commit", "-qm", "two", cwd=up)
    code, out = in_terminal(get, ["n"], env)
    check("Update it first?" in out and git("rev-list", "--count", "HEAD", cwd=dest) == "1", "an old checkout is not moved when the answer is no", out)
    code, out = in_terminal(get, ["y"], env)
    check((dest / "new.txt").exists() and "REAL_INSTALLER_RAN" in out, "and is updated when the answer is yes", out)
    (up / "new.txt").write_text("newer"); git("commit", "-qam", "three", cwd=up)
    (dest / "install.sh").write_text((dest / "install.sh").read_text() + "# mine\n")
    code, out = in_terminal(get, ["y"], env)
    check("Update it first?" not in out and "uncommitted changes" in out, "a checkout with edits is never offered the update", out)

    bad = t / "home/bad"
    r = subprocess.run(get, shell=True, env=env | {"AMUX_REPO_URL": f"file://{t}/nothing", "AMUX_CHECKOUT": str(bad)}, capture_output=True, text=True, timeout=60)
    check(r.returncode and not list((t / "home").glob("bad*")), "a failed download leaves nothing the next run mistakes for a checkout", r.stderr)
    bad.mkdir(); (bad / "mine.txt").write_text("keep")
    r = subprocess.run(get, shell=True, env=env | {"AMUX_CHECKOUT": str(bad)}, capture_output=True, text=True, timeout=60)
    check(r.returncode and "not an amux checkout" in r.stderr and (bad / "mine.txt").exists(), "a folder of someone's own files is refused and kept", r.stderr)
    half = SITE.read_text()[: len(SITE.read_text()) * 2 // 3]
    r = subprocess.run(["bash"], input=half, env=env | {"AMUX_CHECKOUT": str(t / "home/half")}, capture_output=True, text=True, timeout=60)
    check(not (t / "home/half").exists() and "Downloading" not in r.stdout, "a script cut off in transit runs nothing", r.stdout)

    # ---- the build CI made: fetched, verified, and the only thing the updater moves to ----
    tool, pub, got = ROOT / "scripts/amux-prebuilt.sh", t / "pub", t / "got"
    pub.mkdir(); got.mkdir()
    sha = "ab" * 20
    plat = subprocess.run([str(tool), "platform"], capture_output=True, text=True, check=True).stdout.strip()

    def publish(cli="#!/bin/sh\necho amux-rs 1\n", target=plat, **over):
        (pub / "amux-server").write_text("#!/bin/sh\necho server\n"); (pub / "amux-rs").write_text(cli)
        name = "amux-abab-x.tar.gz"
        subprocess.run(["tar", "-czf", str(pub / name), "-C", str(pub), "amux-server", "amux-rs"], check=True)
        entry = {"name": name, "sha256": hashlib.sha256((pub / name).read_bytes()).hexdigest()} | over
        (pub / "manifest.json").write_text(json.dumps({"commit": sha, "files": {target: entry}}))

    penv = base | {"AMUX_PREBUILT_URL": f"file://{pub}", "AMUX_HOME": str(t / "phome"), "AMUX_PREBUILT_REFRESH_S": "0"}
    fetch = lambda: subprocess.run([str(tool), "fetch", str(got)], env=penv, capture_output=True, text=True, timeout=60)
    ask_updater = lambda c: subprocess.run([str(tool), c], env=penv, capture_output=True, text=True, timeout=60).stdout.strip()
    publish()
    r = fetch()
    check(r.stdout.strip() == sha and os.access(got / "amux-server", os.X_OK), "the published build is downloaded and its commit named", r.stdout + r.stderr)
    check(ask_updater(sha) == "green" and (t / f"phome/prebuilt/{sha}/amux-server").exists(), "the updater may move to the published commit, with its build in place")
    check(ask_updater("cd" * 20) == "none", "and to no other commit, which it would have to compile")
    update = lambda: subprocess.run([str(tool), "update", "echo", "LAUNCHER_RAN"], env=penv, capture_output=True, text=True, timeout=60).stdout.strip()
    (t / "phome/install-prebuilt").write_text(sha + "\n")
    check(update() == "", "the updater does nothing while the published build is the installed one")
    (t / "phome/install-prebuilt").write_text("cd" * 20 + "\n")
    check(update() == "LAUNCHER_RAN", "and runs the launcher once a new one is published")
    ident = t / "home/.local/bin/amux-server-rs.identity.json"
    ident.parent.mkdir(parents=True, exist_ok=True)
    ident.write_text(json.dumps({"sha": sha, "trigger": "cd" * 20}))
    check(update() == "", "and nothing again after the updater installed it")
    for why, kw, verdict in (("a file that is not the one named", {"sha256": "0" * 64}, "prebuilt_checksum_mismatch"),
                             ("a build that does not run here", {"cli": "#!/bin/sh\nexit 1\n"}, "prebuilt_does_not_run"),
                             ("a manifest without this platform", {"target": "plan9-mips"}, "prebuilt_no_platform"),
                             ("a file name that leaves the release", {"name": "../x.tar.gz"}, "prebuilt_no_platform")):
        for n in ("amux-server", "amux-rs"):
            (got / n).unlink(missing_ok=True)
        publish(**kw)
        r = fetch()
        check(r.returncode == 1 and verdict in r.stderr and not (got / "amux-server").exists(), f"{why} is refused and leaves nothing", r.stdout + r.stderr)
    (pub / "manifest.json").unlink()
    check(fetch().returncode == 1, "no published build at all falls back quietly to compiling")

    # ---- install.sh: PATH ----
    for shell, rc in (("/bin/zsh", ".zshrc"), ("/bin/bash", ".bashrc")):
        script = f"set -euo pipefail; OS=Linux\n{fn('add_to_path')}\nadd_to_path '/x/bin dir'; add_to_path '/x/bin dir'\n"
        r = subprocess.run(["bash", "-c", script], env=base | {"SHELL": shell}, capture_output=True, text=True, timeout=30)
        text = (t / "home" / rc).read_text() if (t / "home" / rc).exists() else ""
        check(r.returncode == 0 and text.count('export PATH="/x/bin dir:$PATH"') == 1, f"{rc} gets the PATH line once, however often it runs", r.stderr + text)

    # ---- install.sh: systemd units, without envsubst or tmux ----
    units = t / "units"; units.mkdir()
    script = (f"set -euo pipefail; fail() {{ echo \"$@\" >&2; exit 1; }}; detail() {{ :; }}\nSCRIPT_DIR='{ROOT}' SYSTEMD_DIR='{units}' BIN_DIR=/b PORT=9 AMUX_HOME=/h\n"
              f"{fn('render_unit')}\nfor f in \"$SCRIPT_DIR\"/scripts/*.service.template \"$SCRIPT_DIR\"/scripts/*.timer.template; do n=$(basename \"$f\"); render_unit \"$n\" \"${{n%.template}}\"; done\n")
    r = subprocess.run(["bash", "-c", script], env=base, capture_output=True, text=True, timeout=60)
    made = {p.name: "\n".join(l for l in p.read_text().splitlines() if not l.startswith("#")) for p in units.iterdir()}
    left = [n for n, s in made.items() if re.search(r"\$(BIN_DIR|PORT|AMUX_HOME|SCRIPT_DIR|HOME)\b", s)]
    check(r.returncode == 0 and "amux-server.service" in made and not left, "every unit is filled in", r.stderr + str(left))
    unit = made.get("amux-server.service", "")
    pre = re.search(r"^ExecStartPre=/bin/sh -c '(.*)'$", unit, re.M)
    r = subprocess.run(["sh", "-c", pre.group(1).replace("/usr/bin/tmux", str(t / "no-tmux"))], capture_output=True, text=True) if pre else None
    check(r is not None and r.returncode == 0, "the server unit starts on a machine without tmux", r)
    check(re.search(r'^Environment="PATH=/b:', unit, re.M), "the server's PATH has the amux CLI on it", unit)
    check("envsubst" not in re.sub(r"^\s*#.*$", "", INSTALL, flags=re.M), "the installer needs no envsubst")
    linux = INSTALL[INSTALL.index("render_unit amux-server.service.template"):INSTALL.index("mkdir -p \"$PLIST_DIR\"")]
    check("restart amux-server" in linux and "wait_healthy" in linux, "Linux starts the server and waits for it")

    # ---- a new install starts closed; an existing one is left as it is ----
    def closed(name, first, before=None, db=False):
        h = t / name; h.mkdir()
        if before is not None: (h / "server.env").write_text(before)
        if db: (h / "amux.db").write_text("x")
        subprocess.run(["bash", "-c", f"set -euo pipefail; say() {{ :; }}; log_line() {{ :; }}; FIRST_INSTALL={first}; AMUX_HOME='{h}'\n{fn('secure_new_install')}\nsecure_new_install \"$AMUX_HOME/server.env\"; secure_new_install \"$AMUX_HOME/server.env\""], check=True, env=base)
        return (h / "server.env").read_text() if (h / "server.env").exists() else ""
    both = "AMUX_RS_BIND=127.0.0.1\nAMUX_LOOPBACK_TRUST=enforce\n"
    got = closed("new", 1, "AMUX_REPO_DIR=/x\n")
    check(got == "AMUX_REPO_DIR=/x\n" + both, "a new install answers on this computer only and asks for a credential, set once", got)
    got = closed("chosen", 1, "export AMUX_RS_BIND=0.0.0.0\n")
    check(got == "export AMUX_RS_BIND=0.0.0.0\nAMUX_LOOPBACK_TRUST=enforce\n", "a network choice already made is kept", got)
    check(closed("upgrade", 0, "A=1\n") == "A=1\n", "an upgrade changes neither setting")
    check(closed("moved", 1, "A=1\n", db=True) == "A=1\n", "a reinstall over existing data changes neither setting")

    # ---- amux lan ----
    lan = t / "lan"; (lan / "bin").mkdir(parents=True); (lan / "server.env").write_text("KEY=secret\nexport AMUX_RS_BIND=127.0.0.1\n")
    for n in ("launchctl", "systemctl"):
        (lan / "bin" / n).write_text(f'#!/bin/sh\necho {n} "$@" >> "{lan}/calls"\n'); (lan / "bin" / n).chmod(0o755)
    def run_lan(*a, **e):
        r = subprocess.run(["bash", str(ROOT / "amux"), "lan", *a], capture_output=True, text=True, timeout=60, env=base | {"AMUX_HOME": str(lan), "CC_HOME": str(lan), "PATH": f"{lan}/bin:{base['PATH']}"} | e)
        return r.returncode, r.stdout + r.stderr
    check(run_lan("status")[1].startswith("off:"), "amux lan status reads a closed server", run_lan("status"))
    rc, out = run_lan("on"); text = (lan / "server.env").read_text()
    check(rc == 0 and text == "KEY=secret\nAMUX_RS_BIND=0.0.0.0\n" and (lan / "server.env").stat().st_mode & 0o77 == 0, "amux lan on opens it, keeps every other setting and stays private", out + text)
    check(" amux-server" in (lan / "calls").read_text() or "com.amux.server-rs" in (lan / "calls").read_text(), "amux lan on restarts the server")
    log = lan / "logs/lan.log"; line = log.read_text() if log.exists() else ""
    check(line.count("\n") == 1 and all(x in line for x in ("verdict=lan_access_changed", "from=127.0.0.1 to=0.0.0.0", "by=", "restarted=yes")), "amux lan on records who opened it, from what, and the restart", line)
    for n in ("launchctl", "systemctl"): (lan / "bin" / n).write_text("#!/bin/sh\nexit 1\n")
    run_lan("off"); check("from=0.0.0.0 to=127.0.0.1" in log.read_text() and log.read_text().rstrip().endswith("restarted=no"), "a restart that failed is recorded as one", log.read_text())
    run_lan("status"); check(log.read_text().count("\n") == 2, "reading the status records nothing")
    check((lan / "server.env").read_text() == "KEY=secret\nAMUX_RS_BIND=127.0.0.1\n", "amux lan off closes it")
    rc, out = run_lan("on", AMUX_SESSION="w"); check(rc != 0 and "127.0.0.1" in (lan / "server.env").read_text(), "a worker cannot open the server to the network", out)

    # ---- uninstall.sh ----
    ubin = t / "home/.local/bin"; (ubin / "scripts").mkdir(parents=True, exist_ok=True)
    for n in ("amux-server-rs", "amux-rs", "amux", "amux-remote", "scripts/amux-grid.sh", "not-ours"):
        (ubin / n).write_text("x")
    data = t / "home/.amux"; data.mkdir(exist_ok=True); (data / "amux.db").write_text("data")
    r = subprocess.run(["bash", str(ROOT / "uninstall.sh")], capture_output=True, text=True, timeout=60,
                       env=base | {"AMUX_LAUNCHD_LABEL": "com.amux.test-onboarding", "AMUX_LAUNCHD_DIR": str(t / "agents")})
    check(r.returncode == 0 and [p.name for p in ubin.iterdir()] == ["not-ours"], "uninstall removes everything the installer put in the bin folder, and nothing else", r.stderr + str(list(ubin.iterdir())))
    check((data / "amux.db").read_text() == "data", "uninstall keeps the data")

print(f"test-install-onboarding: {passed} passed, {failed} failed")
sys.exit(1 if failed else 0)
