#!/usr/bin/env python3
"""At every boot: did this Mac stop on its own, why, and who fixes it.

Reads what survives a crash and writes one report per unclean stop:

  * wtmp. A real restart writes a "shutdown time" record; a crash cannot. The
    guard this replaces called any gap under ten minutes "CLEAN", so the hard
    reset of 2026-12-26 03:45 (41 s gap, no shutdown record) paged nobody.
  * the panic report and ResetCounter. macOS writes them minutes after boot,
    so this waits for them.
  * the black box (~/.server-guard/blackbox.log): load, memory, free disk and
    stuck processes in the run-up.

Then it pages the owner and wakes the host-health worker with the report, so a
crash always has someone fixing its cause. --dry-run prints and does neither.
"""
import argparse, datetime, glob, json, os, re, subprocess, sys, time

DIR = os.environ.get("AMUX_BLACKBOX_DIR") or os.path.expanduser("~/.server-guard")
REPORTS = os.environ.get("AMUX_DIAG_DIR") or "/Library/Logs/DiagnosticReports"
HERE = os.path.dirname(os.path.abspath(__file__))
LOW_DISK_MB = 40 * 1024


def boot_epoch():
    if os.environ.get("AMUX_RCA_BOOT"):
        return int(os.environ["AMUX_RCA_BOOT"])
    out = subprocess.run(["/usr/sbin/sysctl", "-n", "kern.boottime"], capture_output=True, text=True).stdout
    return int(re.search(r"\{ sec = (\d+), usec", out).group(1))


def human(at):
    return datetime.datetime.fromtimestamp(at).strftime("%Y-%m-%d %H:%M:%S")


def shutdown_record(boot, last_alive, text):
    """(clean, what was found). clean is None when wtmp's lines could not be read,
    which must not pass for a crash: every boot leaves at least a reboot line."""
    lines = re.findall(r"^(?:shutdown|reboot) .*$", text, re.M)
    read, last = 0, None
    for line in lines:
        m = re.match(r"(shutdown|reboot) time\s+\w{3} (\w{3} +\d+ \d\d:\d\d)\s*$", line)
        if not m:
            continue
        year = datetime.datetime.fromtimestamp(boot).year
        for y in (year, year - 1):  # wtmp prints no year
            try:
                at = datetime.datetime.strptime("%d %s" % (y, m.group(2)), "%Y %b %d %H:%M").timestamp()
            except ValueError:
                continue
            if at <= boot + 60:
                read += 1
                if m.group(1) == "shutdown":
                    if at >= last_alive - 120:
                        return True, "at " + human(at)
                    last = max(last or 0, at)
                break
    if not lines or read < len(lines):  # an unread line may be the shutdown we look for
        return None, "could not be read (%d lines from `last reboot`, %d understood)" % (len(lines), read)
    return False, "none for this stop (%d of %d records read, last shutdown %s)" % (read, len(lines), human(last) if last else "not on file")


def first_after(pattern, since):
    # The first one, within a day, so an old boot does not claim a later crash's report.
    hits = [f for f in glob.glob(os.path.join(REPORTS, pattern)) if since <= os.path.getmtime(f) < since + 86400]
    return min(hits, key=os.path.getmtime) if hits else None


def samples(boot):
    """Black box samples before the boot, oldest first, and the stuck and largest processes near the end."""
    rows, tail = [], []
    for name in ("blackbox.log.1", "blackbox.log"):
        try:
            with open(os.path.join(DIR, name), errors="replace") as fh:
                at = 0
                for line in fh:
                    m = re.match(r"(HB|SNAP) (\d{4}-\d\d-\d\d \d\d:\d\d:\d\d [+-]\d{4})", line)
                    if m:
                        at = datetime.datetime.strptime(m.group(2), "%Y-%m-%d %H:%M:%S %z").timestamp()
                    if at >= boot:
                        break
                    if m and m.group(1) == "HB":
                        kv = dict(re.findall(r"(\w+)=([\d.]+)", line))
                        rows.append((at, {k: float(v) for k, v in kv.items() if v.count(".") < 2}))
                    elif at > boot - 7200:
                        tail.append((at, line.rstrip()))
        except OSError:
            continue
    return rows, tail


def judge(panic, faults, low_disk, compressed, load):
    """(cause, what to do). Says what the evidence shows and where it stops."""
    strain = []
    if low_disk is not None and low_disk < LOW_DISK_MB:
        strain.append("free disk fell to %.0f GB" % (low_disk / 1024))
    # Not free memory: macOS keeps that near zero on a healthy machine.
    if compressed is not None and compressed > 40 * 1024:
        strain.append("compressed memory reached %.0f GB" % (compressed / 1024))
    if load and load > 2 * (os.cpu_count() or 8):
        strain.append("load reached %.0f" % load)
    under = " Beforehand " + ", ".join(strain) + "." if strain else " The black box shows no strain beforehand."
    if panic and "watchdog timeout" in panic:
        return ("The machine stalled until the kernel watchdog restarted it: " + panic + "." + under,
                "Find what filled the disk or memory and bound it." if strain else "Find what blocked the named service.")
    if panic:
        return ("Kernel panic: " + panic + "." + under, "A kernel fault. Check for a macOS update that fixes it, and for a driver in the backtrace.")
    if "btn_rst" in faults:
        return ("Hard reset with no panic. The power chip recorded a power-button reset, so macOS did not choose this." + under,
                "Ask whether someone held the power button. If nobody did, suspect the button or its board and run Apple Diagnostics.")
    return ("Hard stop with no panic and no shutdown record: power loss or a hardware reset." + under,
            "Check the outlet, UPS and power cable, then run Apple Diagnostics.")


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--dry-run", action="store_true")
    ap.add_argument("--wait", type=int, default=240, help="seconds to wait for macOS to write its reports")
    args = ap.parse_args()
    boot = boot_epoch()
    state = os.path.join(DIR, "last-rca-boot")
    if not args.dry_run and os.path.exists(state) and open(state).read().strip() == str(boot):
        print("crash-rca: boot %s already judged (verdict=already_judged)" % human(boot))
        return 0
    rows, tail = samples(boot)
    if not rows:
        print("crash-rca: no black box sample before this boot, so it cannot be judged (verdict=unmeasured)")
        return 1
    alive = rows[-1][0]
    wtmp = os.environ.get("AMUX_RCA_WTMP")
    if wtmp is None:
        # `last shutdown` prints nothing on macOS; `last reboot` lists both kinds.
        wtmp = subprocess.run(["/usr/bin/last", "reboot"], capture_output=True, text=True,
                              env=dict(os.environ, LC_ALL="C")).stdout
    clean, record = shutdown_record(boot, alive, wtmp)
    if clean:
        if not args.dry_run:
            with open(state, "w") as fh:
                fh.write(str(boot))
        print("crash-rca: boot %s followed a recorded shutdown (verdict=clean)" % human(boot))
        return 0
    deadline = time.time() + (0 if args.dry_run else args.wait)
    while not first_after("ResetCounter*.diag", boot) and time.time() < deadline:
        time.sleep(5)
    panic_file, reset_file = first_after("*.panic", boot - 120), first_after("ResetCounter*.diag", boot)
    panic, faults = "", ""
    if panic_file:
        try:
            with open(panic_file, errors="replace") as fh:
                panic = json.loads(fh.read().split("\n", 1)[1])["panicString"].split("\n")[0][:300]
        except (OSError, ValueError, KeyError, IndexError):
            panic = "unreadable report " + panic_file
    if reset_file:
        with open(reset_file, errors="replace") as fh:
            m = re.search(r"^Boot faults: (.*)$", fh.read(), re.M)
            faults = m.group(1) if m else ""
    run_up = [r for at, r in rows if at >= alive - 3600]
    low = lambda k: min((r[k] for r in run_up if k in r), default=None)
    load = max((r["load"] for r in run_up if "load" in r), default=None)
    compressed = max((r["compMB"] for r in run_up if "compMB" in r), default=None)
    cause, action = judge(panic, faults, low("diskfreeMB"), compressed, load)
    if clean is None and not panic:
        cause = "Possibly a normal restart: the shutdown record could not be read. If it was a crash: " + cause
        action = "Run `last reboot` and fix shutdown_record in crash-rca.py to read it. Then: " + action
    near = [l for at, l in tail if at >= alive - 300]
    report = ["# Mac crash, back up %s" % human(boot), "", "Last alive: %s. Down %d s." % (human(alive), boot - alive), "",
              "**Cause:** " + cause, "", "**Next:** " + action, "", "## Evidence", "",
              "- Shutdown record: " + record, "- Panic report: %s" % (panic_file or "none"),
              "- Power chip flags: %s" % (faults or "not recorded"),
              "- Last hour: lowest free disk %s MB, most compressed memory %s MB, highest load %s" % (low("diskfreeMB"), compressed, load),
              "", "## Last five minutes of the black box", "", "```"] + near[-60:] + ["```", ""]
    if args.dry_run:
        print("\n".join(report))
        return 0
    os.makedirs(os.path.join(DIR, "rca"), exist_ok=True)
    path = os.path.join(DIR, "rca", datetime.datetime.fromtimestamp(boot).strftime("%Y-%m-%d-%H%M") + ".md")
    with open(path, "w") as fh:
        fh.write("\n".join(report))
    with open(os.path.join(DIR, "incidents.log"), "a") as fh:
        fh.write("=== CRASH  boot=%s  down=%ds\n    %s\n    report: %s\n" % (human(boot), boot - alive, cause, path))
    with open(state, "w") as fh:
        fh.write(str(boot))
    amux = os.environ.get("AMUX_BIN", "amux")
    paged = subprocess.run([amux, "alert", "The Mac crashed and is back up. %s Report: %s" % (cause, path), "unplanned restart"],
                           capture_output=True, text=True)
    woke = subprocess.run([os.path.join(HERE, "host-responder.sh"), "mac-crash", "warn",
                           "The Mac crashed. Read %s, confirm the cause, fix it so it cannot recur, and add what you fixed to that file." % path],
                          capture_output=True, text=True)
    print("crash-rca: report=%s page_rc=%d responder=%s (verdict=crash_reported)" % (path, paged.returncode, woke.stdout.strip()[-200:]))
    return 0


if __name__ == "__main__":
    sys.exit(main())
