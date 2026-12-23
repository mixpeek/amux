#!/usr/bin/env python3
"""A gate's Rust time limit counts its own build turn, never the wait for one.

Runs the real safe-cargo.sh in a private HOME with `--version`, and a stub that
takes a turn the same way, so nothing is built."""
import importlib.util, os, subprocess, sys, tempfile, time

HERE = os.path.dirname(os.path.abspath(__file__))
spec = importlib.util.spec_from_file_location("land_gate", os.path.join(HERE, "land_gate.py"))
g = importlib.util.module_from_spec(spec)
spec.loader.exec_module(g)
D = tempfile.mkdtemp()
LOGP = g.LOG = os.path.join(D, "land.log")
fails = 0


def check(cond, label):
    global fails
    print(("ok   " if cond else "FAIL ") + label)
    fails += 0 if cond else 1


turn = os.path.join(D, "turn")
env = dict(os.environ, **{g.TURN_ENV: turn})


def run(script, timeout):
    t0 = time.time()
    try:
        return g.sh(["bash", "-c", script], env=env, timeout=timeout), None, time.time() - t0
    except subprocess.TimeoutExpired as e:
        return None, e, time.time() - t0


take = ': > "$AMUX_CARGO_TURN_FILE"; '
r, e, _ = run("sleep 8; " + take + "echo out; echo err >&2; exit 3", 6)
check(e is None and (r.returncode, r.stdout, r.stderr) == (3, "out\n", "err\n"),
      "a wait longer than the limit is not charged to the run, and its output and exit code come back")
r, e, secs = run(take + "sleep 60", 2)
check(e is not None and e.got_turn and secs < 30, "a run past its limit after its turn is stopped")
check(g.ran_out(e, 2) == "nextest did not finish in 2s", "and says so: %s" % g.ran_out(e, 2))
g.TURN_WAIT_S = 2
r, e, secs = run("sleep 60", 600)
check(e is not None and not e.got_turn and secs < 30, "a build that never gets a turn is stopped at the wait limit")
check("got no build turn" in g.ran_out(e, 600), "and says it never ran: %s" % g.ran_out(e, 600))
said = open(LOGP).read()
check("verdict=gate_build_ran_out" in said and "verdict=gate_build_no_turn" in said, "both are logged with a verdict")
e.waited_s, e.got_turn = 4000, True
check(g.ran_out(e, 5400) == "nextest did not finish in 5400s of its own turn, after waiting 4000s for it",
      "a run that waited names the wait beside its own time")
check(g.sh(["bash", "-c", "echo plain"]).stdout == "plain\n", "a command with no turn file runs as before")

# The other half: safe-cargo.sh marks the turn when it has one, not before.
home = os.path.join(D, "home")
slots = os.path.join(home, ".amux", "cargo-throttle")
os.makedirs(os.path.join(slots, "slot-1"))
holder = subprocess.Popen(["sleep", "300"])
open(os.path.join(slots, "slot-1.pid"), "w").write("%d\n" % holder.pid)
real = os.path.expanduser("~")
os.unlink(turn) if os.path.exists(turn) else None
p = subprocess.Popen(["bash", os.path.join(HERE, "safe-cargo.sh"), "--version"], stdout=subprocess.PIPE,
                     stderr=subprocess.PIPE, text=True, env=dict(
                         env, HOME=home, AMUX_CARGO_LOAD_PER_CORE="1.0", AMUX_CARGO_MAX_CONCURRENT="1",
                         RUSTUP_HOME=os.environ.get("RUSTUP_HOME", real + "/.rustup"),
                         CARGO_HOME=os.environ.get("CARGO_HOME", real + "/.cargo"), CARGO_TARGET_DIR=os.path.join(D, "t")))
time.sleep(6)
check(p.poll() is None and not os.path.exists(turn), "safe-cargo.sh waiting in line has marked no turn")
holder.kill()
holder.wait()
try:
    p.communicate(timeout=60)
except subprocess.TimeoutExpired:
    p.kill()
check(p.returncode == 0 and os.path.exists(turn), "it marks the turn once it has one")

print("land gate turn clock: %d failed" % fails)
sys.exit(1 if fails else 0)
