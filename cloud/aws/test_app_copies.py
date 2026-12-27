#!/usr/bin/env python3
"""cloud/aws/server/app_copies.py. Run: python3 cloud/aws/test_app_copies.py
With LITESTREAM=/path/to/litestream it also copies and restores a real app's database."""
import importlib.util, json, os, shutil, signal, sqlite3, subprocess, sys, tempfile, time, unittest

HERE = os.path.dirname(os.path.abspath(__file__))
spec = importlib.util.spec_from_file_location("app_copies", HERE + "/server/app_copies.py")
M = importlib.util.module_from_spec(spec)
spec.loader.exec_module(M)


def bare(folder):
    """No view of its own: the tests of what is copied run anywhere."""
    return []


def bwrap_works():
    return bool(shutil.which("bwrap")) and subprocess.run(["bwrap", "--unshare-all", "--ro-bind", "/", "/", "true"], capture_output=True).returncode == 0


class Copies(unittest.TestCase):
    def setUp(self):
        self.t = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, self.t)
        M.HOME, M.PAGES = self.t, self.t + "/.amux/pages"
        os.makedirs(M.PAGES)
        M.LISTED, M.WAITING, M.TAKEN = self.t + "/app-databases", self.t + "/waiting", self.t + "/taken"

    def app(self, name, rows=1):
        os.makedirs(f"{M.PAGES}/{name}", exist_ok=True)
        c = sqlite3.connect(f"{M.PAGES}/{name}/page.db")
        c.execute("PRAGMA journal_mode=WAL")
        c.execute("CREATE TABLE IF NOT EXISTS v (n)")
        c.executemany("INSERT INTO v VALUES (?)", [(i,) for i in range(rows)])
        c.commit()
        c.close()

    def test_every_app_is_copied_and_a_link_is_not_followed(self):
        self.app("board")
        self.app("desk")
        self.app(".trash")
        os.makedirs(M.PAGES + "/no-data")
        os.symlink("/etc", M.PAGES + "/linked")
        os.makedirs(M.PAGES + "/linked-db")
        os.symlink("/etc/passwd", M.PAGES + "/linked-db/page.db")
        self.assertEqual(M.take([], bare), 0)
        c = json.loads(M.config("r", "b", "i-1"))
        self.assertEqual([d["path"][len(self.t):] for d in c["dbs"]], ["/.amux/amux.db", "/taken/board.db", "/taken/desk.db"])
        self.assertEqual([d["replicas"][0]["path"] for d in c["dbs"]], ["db/i-1", "db/i-1.apps/board", "db/i-1.apps/desk"])

    def rows(self, name):
        c = sqlite3.connect(f"{M.TAKEN}/{name}.db")
        try:
            return c.execute("SELECT count(*) FROM v").fetchone()[0]
        finally:
            c.close()

    def test_the_copy_follows_the_app_and_is_written_only_when_something_changed(self):
        self.app("board", 3)
        M.take([], bare)
        self.assertEqual(self.rows("board"), 3)
        size = lambda: os.stat(M.TAKEN + "/board.db").st_mtime_ns
        before = size()
        M.take([], bare)
        self.assertEqual(size(), before)
        self.app("board", 2)
        M.take([], bare)
        self.assertEqual(self.rows("board"), 5)
        c = sqlite3.connect(M.TAKEN + "/board.db")
        self.addCleanup(c.close)
        self.assertEqual(c.execute("PRAGMA journal_mode").fetchone()[0], "wal", "what copies it to S3 reads its log")

    def test_a_link_put_there_after_the_look_gives_root_nothing(self):
        """What the reader's user cannot read stays unread, since root never opens the path."""
        self.app("board", 1)
        M.take([], bare)
        os.remove(M.PAGES + "/board/page.db")
        with open(self.t + "/roots", "w") as f:
            f.write("not for them")
        os.symlink(self.t + "/roots", M.PAGES + "/board/page.db")
        why = M.take_one("board", [], bare)   # the name was looked at before the link was there
        self.assertTrue(why.startswith("not read"), why)
        self.assertEqual(self.rows("board"), 1)

    def test_the_reader_sees_one_apps_folder_and_nothing_of_amuxs(self):
        v = M.only("/home/amux/.amux/pages/board")
        self.assertEqual([v[i + 1] for i, x in enumerate(v) if x in ("--bind", "--ro-bind")], ["/usr", "/home/amux/.amux/pages/board"])
        self.assertIn("--unshare-all", v)

    @unittest.skipUnless(bwrap_works(), "no bwrap that works here")
    def test_a_link_to_amuxs_own_database_leads_nowhere(self):
        self.app("board", 2)
        self.assertEqual((M.take([]), self.rows("board")), (0, 2))
        self.app("amuxs", 9)
        os.remove(M.PAGES + "/board/page.db")
        os.symlink(M.PAGES + "/amuxs/page.db", M.PAGES + "/board/page.db")
        self.assertTrue(M.take_one("board", []).startswith("not read"))
        self.assertEqual(self.rows("board"), 2)

    def test_an_app_that_keeps_its_own_data_is_copied_when_root_names_it(self):
        os.makedirs(self.t + "/shop")
        for n in ("shop.db", "secret"):
            open(f"{self.t}/shop/{n}", "w").close()
        os.symlink(self.t + "/shop/secret", self.t + "/shop/link.db")
        with open(M.LISTED, "w") as f:
            f.write(f"# apps\nshop {self.t}/shop/shop.db\nlinked {self.t}/shop/link.db\ngone {self.t}/shop/none.db\n../x {self.t}/shop/shop.db\nup {self.t}/shop/../shop/shop.db\nrel shop.db\n\n")
        self.app("board")
        M.take([], bare)
        d = json.loads(M.config("r", "b", "i-1"))["dbs"]
        self.assertEqual([(x["path"][len(self.t):], x["replicas"][0]["path"]) for x in d[1:]], [("/taken/board.db", "db/i-1.apps/board"), ("/shop/shop.db", "db/i-1.data/shop")])

    def test_its_data_waits_for_root_alone(self):
        os.makedirs(M.WAITING)
        os.symlink(self.t + "/elsewhere", M.WAITING + "/shop.db.new")
        with open(self.t + "/got", "w") as f:
            f.write("rows")
        with self.assertRaises(OSError):
            M.put_aside("shop", self.t + "/got")
        os.remove(M.WAITING + "/shop.db.new")
        self.assertIsNone(M.put_aside("shop", self.t + "/got"))
        self.assertEqual((open(M.WAITING + "/shop.db").read(), os.stat(M.WAITING + "/shop.db").st_mode & 0o777, os.stat(M.WAITING).st_mode & 0o777), ("rows", 0o600, 0o700))
        self.assertFalse(os.path.exists(self.t + "/elsewhere"))

    def test_the_copy_restarts_only_when_the_list_changes(self):
        out = self.t + "/c.yml"
        self.assertTrue(M.write_config(out, "r", "b", "i-1"))
        self.assertFalse(M.write_config(out, "r", "b", "i-1"))
        self.app("new-app")
        M.take([], bare)
        self.assertTrue(M.write_config(out, "r", "b", "i-1"))

    @unittest.skipUnless(os.environ.get("LITESTREAM"), "LITESTREAM names no binary")
    def test_an_apps_data_comes_back(self):
        ls = os.environ["LITESTREAM"]
        self.app("board", 500)
        self.app("desk", 3)
        M.take([], bare)
        def where(n):
            return {"type": "file", "path": f"{self.t}/copies/{n}"}
        with open(self.t + "/c.yml", "w") as f:
            json.dump({"dbs": [{"path": f"{M.TAKEN}/{n}.db", "replicas": [{**where(n), "sync-interval": "200ms"}]} for n in M.apps()]}, f)
        p = subprocess.Popen([ls, "replicate", "-config", self.t + "/c.yml"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        time.sleep(3)
        self.app("board", 250)      # written while the copy runs
        M.take([], bare)
        time.sleep(3)
        p.send_signal(signal.SIGINT)
        p.wait(20)
        shutil.rmtree(M.PAGES + "/board")
        with open(M.PAGES + "/desk/page.db", "wb") as f:
            f.write(b"ruined")
        os.makedirs(self.t + "/bin")
        os.symlink(ls, self.t + "/bin/litestream")
        os.environ["PATH"] = self.t + "/bin:" + os.environ["PATH"]
        bad = M.restore(["board", "desk", "never-copied"], where, as_amux=("env", "HOME=" + self.t))
        self.assertEqual(list(bad), ["never-copied"])
        count = lambda n: sqlite3.connect(f"{M.PAGES}/{n}/page.db").execute("SELECT count(*) FROM v").fetchone()[0]
        self.assertEqual((count("board"), count("desk")), (750, 3))


if __name__ == "__main__":
    unittest.main()
