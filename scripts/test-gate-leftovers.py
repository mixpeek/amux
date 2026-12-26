#!/usr/bin/env python3
"""scripts/gate-leftovers.py: a killed run's temp folders go, and nobody else's do. Real processes, a temp folder of its own."""
import importlib.util, os, shutil, signal, subprocess, sys, tempfile, time, unittest
from unittest import mock

SCRIPT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "gate-leftovers.py")


class Base(unittest.TestCase):
    def setUp(self):
        self.t = os.path.realpath(tempfile.mkdtemp(prefix="glt-", dir="/tmp"))
        self.home = os.path.join(self.t, "home")
        self.tmp = os.path.join(self.t, "tmp")
        os.makedirs(self.home)
        os.makedirs(self.tmp)
        self.env = dict({k: v for k, v in os.environ.items() if not k.startswith("AMUX_") and k not in ("TMUX", "TMUX_PANE")}, HOME=self.home, TMPDIR=self.tmp,
                        AMUX_GATE_LEFTOVERS_EVERY_S="0.001")
        self.procs = []
        self.addCleanup(subprocess.run, ["rm", "-rf", self.t])
        self.addCleanup(lambda: [p.kill() or p.wait() for p in self.procs])

    def folder(self, name, hours=5):
        d = os.path.join(self.tmp, name)
        os.makedirs(os.path.join(d, "inside"))
        with open(os.path.join(d, "inside", "f"), "w") as f:
            f.write("x" * 5000)
        os.utime(d, (time.time() - hours * 3600,) * 2)
        return d

    def start(self, *cmd, **kw):
        p = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, **kw)
        self.procs.append(p)
        return p

    def left(self):
        return sorted(os.listdir(self.tmp))

    def log(self):
        try:
            with open(os.path.join(self.home, ".amux/logs/gate-leftovers.log")) as f:
                return f.read()
        except OSError:
            return ""

    def sweep(self, **env):
        subprocess.run([sys.executable, SCRIPT, "sweep"], env=dict(self.env, **env), check=True, timeout=120)


class Leftovers(Base):
    def test_the_sweep_takes_only_old_folders_with_the_exact_names(self):
        for n in ("amux-e2e-desktop-AbC123", "amux-e2e-ios-safari-x_1-user", "amux-script-tests-42-zz", "amux-e2e-mobile-Q.gone"):
            self.folder(n)
        kept = ["amux-e2e-desktop-young", "amux-e2e-dialogs-AbC", "amux-script-tests", "amux-spa-gate-1", "other"]
        self.folder(kept[0], hours=1)
        for n in kept[1:]:
            self.folder(n)
        os.symlink(self.home, os.path.join(self.tmp, "amux-e2e-desktop-link"))
        self.sweep()
        self.assertEqual(self.left(), sorted(kept + ["amux-e2e-desktop-link"]))
        self.assertRegex(self.log(), r"verdict=gate_leftovers_swept n=4 gb=\d+\.\d\d free_change_gb=-?\d+\.\d\d kept_in_use=0 not_reached=0")

    def test_a_folder_a_process_uses_stays_under_its_own_name(self):
        cwd, opened, named = (self.folder("amux-script-tests-1-" + n) for n in ("cwd", "open", "named"))
        self.folder("amux-script-tests-1-idle")
        self.start("sleep", "120", cwd=cwd)
        with open(os.path.join(opened, "inside", "f")) as f:
            self.start("sleep", "120", stdin=f)
        self.start(sys.executable, "-c", "import time; time.sleep(120)", named)
        self.sweep()
        self.assertEqual(self.left(), ["amux-script-tests-1-cwd", "amux-script-tests-1-named", "amux-script-tests-1-open"])
        self.assertIn("n=1 ", self.log())
        self.assertIn("kept_in_use=3", self.log())

    def test_nothing_goes_when_open_files_cannot_be_read(self):
        self.folder("amux-script-tests-1-idle")
        os.makedirs(os.path.join(self.t, "bin"))
        with open(os.path.join(self.t, "bin", "lsof"), "w") as f:
            f.write("#!/bin/sh\nexit 1\n")
        os.chmod(f.name, 0o755)
        self.sweep(PATH=os.path.join(self.t, "bin") + ":" + os.environ["PATH"])
        self.assertEqual(self.left(), ["amux-script-tests-1-idle"])
        self.assertIn("verdict=gate_leftovers_unmeasured measured=false", self.log())

    def test_one_sweep_in_twenty_minutes(self):
        self.sweep(AMUX_GATE_LEFTOVERS_EVERY_S="1200")
        self.folder("amux-script-tests-1-idle")
        self.sweep(AMUX_GATE_LEFTOVERS_EVERY_S="1200")
        self.assertEqual(self.left(), ["amux-script-tests-1-idle"])

    def test_a_killed_run_loses_its_folders_and_no_other_run_does(self):
        run = self.start("sleep", "600")
        mine = "amux-script-tests-%d-" % run.pid
        self.folder(mine + "a", hours=0)
        self.folder(mine + "b", hours=0)
        self.folder("amux-script-tests-1-other", hours=0)
        subprocess.run([sys.executable, SCRIPT, "run", str(run.pid), mine + "*"], env=self.env, check=True, timeout=30)
        time.sleep(12)
        self.assertEqual(len(self.left()), 3, "a run that is alive keeps them")
        run.send_signal(signal.SIGKILL)
        run.wait()
        for _ in range(90):
            if len(self.left()) == 1:
                break
            time.sleep(1)
        self.assertEqual(self.left(), ["amux-script-tests-1-other"])
        self.assertIn("verdict=gate_folders_removed n=2", self.log())


@unittest.skipUnless(shutil.which("tmux"), "CANNOT RUN: tmux")
class TerminalServers(Base):
    """A dead run's own terminal server is ended by its own socket. The shared one is a stand-in this
    test starts. The `tmux` the script finds writes down each call and sends one with no -S to that stand-in, as a real
    one would reach the shared server; so not even a broken script can touch a server of this machine."""

    def setUp(self):
        super().setUp()
        self.real = shutil.which("tmux")
        self.shared = os.path.join(self.t, "shared")
        self.shared_sock = os.path.join(self.shared, "default")
        self.calls = os.path.join(self.t, "calls")
        bin_ = os.path.join(self.t, "bin")
        os.makedirs(self.shared, mode=0o700)
        os.makedirs(bin_)
        open(self.calls, "w").close()
        with open(os.path.join(bin_, "tmux"), "w") as f:   # writes down every call, then makes it
            f.write('#!/bin/sh\necho "${TMUX-}${TMUX_TMPDIR-}$*" >> "%s"\n[ "$1" = -S ] || set -- -S "%s" "$@"\nexec "%s" "$@"\n'
                    % (self.calls, self.shared_sock, self.real))
        os.chmod(f.name, 0o755)
        self.env.update(PATH=bin_ + ":" + os.environ["PATH"], TMUX_TMPDIR=self.shared)
        self.assertEqual(self.tmux(self.shared_sock, "new-session", "-d", "sleep 300"), 0)
        self.addCleanup(self.tmux, self.shared_sock, "kill-server")

    def tmux(self, sock, *a):
        env = {k: v for k, v in self.env.items() if not k.startswith("TMUX")}
        return subprocess.run([self.real, "-S", sock, *a], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode

    def home_with_server(self, name="amux-e2e-desktop-dead"):
        d = self.folder(name)
        s = os.path.join(d, "tmux", "tmux-%d" % os.getuid())
        os.makedirs(s, mode=0o700)
        sock = os.path.join(s, "default")
        self.assertEqual(self.tmux(sock, "new-session", "-d", "sleep 300"), 0)
        self.addCleanup(self.tmux, sock, "kill-server")
        os.utime(d, (time.time() - 5 * 3600,) * 2)
        return d, sock

    def alive(self, sock=None):
        return self.tmux(sock or self.shared_sock, "list-sessions") == 0

    def called(self):
        with open(self.calls) as f:
            return f.read().splitlines()

    def close(self, path, **env):
        spec = importlib.util.spec_from_file_location("gate_leftovers", SCRIPT)
        m = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(m)
        with mock.patch.dict(os.environ, dict(self.env, **env), clear=True):
            return m.close_tmux(path)

    def test_a_dead_runs_own_server_is_ended_by_its_own_socket_and_the_shared_one_lives(self):
        d, sock = self.home_with_server()
        self.sweep()
        self.assertEqual(self.called(), ["-S %s kill-server" % sock])
        self.assertTrue(sock.startswith(d + os.sep))
        self.assertTrue(self.alive(), "the shared server must live")
        self.assertEqual(self.left(), [])

    def test_a_missing_or_empty_path_does_nothing(self):
        # An empty path must not mean the current folder, where a server of the same layout is running.
        d, sock = self.home_with_server()
        self.addCleanup(os.chdir, os.getcwd())
        os.chdir(d)
        for path in ("", None, ".", os.path.join(self.tmp, "amux-e2e-desktop-none"), self.shared, "/"):
            self.assertEqual(self.close(path), 0, path)
        self.assertEqual(self.called(), [])
        self.assertTrue(self.alive() and self.alive(sock))

    def test_started_from_a_terminal_of_the_shared_server_it_ends_only_the_dead_runs(self):
        # As from any worker: TMUX names the shared server's socket.
        d, sock = self.home_with_server()
        self.sweep(TMUX=self.shared_sock + ",1,0")
        self.assertTrue(self.alive(), "the shared server must live")
        self.assertFalse(self.alive(sock), "the dead run's server ends")
        self.assertEqual(self.called(), ["-S %s kill-server" % sock], "with TMUX and TMUX_TMPDIR taken out")
        self.assertEqual(self.left(), [])

    def test_the_terminals_of_a_run_whose_server_is_alive_stay(self):
        d, sock = self.home_with_server()
        server = os.path.join(self.t, "amux-server")
        shutil.copy(os.path.realpath("/bin/sh"), server)
        with open(os.path.join(d, "inside", "f")) as f:
            self.start(server, "-c", "while :; do sleep 1; done", stdin=f)
        self.sweep()
        self.assertEqual(self.called(), [])
        self.assertTrue(self.alive(sock))
        self.assertEqual(self.left(), [os.path.basename(d)])

    def test_a_link_to_the_shared_socket_is_not_followed(self):
        d = self.folder("amux-e2e-desktop-link")
        os.makedirs(os.path.join(d, "tmux"))
        os.symlink(self.shared, os.path.join(d, "tmux", "tmux-1"))
        self.assertEqual(self.close(d), 0)
        self.assertEqual(self.called(), [])
        self.assertTrue(self.alive())


if __name__ == "__main__":
    unittest.main()
