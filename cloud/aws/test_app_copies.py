#!/usr/bin/env python3
"""cloud/aws/server/app_copies.py. Run: python3 cloud/aws/test_app_copies.py
With LITESTREAM=/path/to/litestream it also copies and restores a real app's database."""
import importlib.util, json, os, shutil, signal, sqlite3, subprocess, sys, tempfile, time, unittest

HERE = os.path.dirname(os.path.abspath(__file__))
spec = importlib.util.spec_from_file_location("app_copies", HERE + "/server/app_copies.py")
M = importlib.util.module_from_spec(spec)
spec.loader.exec_module(M)


class Copies(unittest.TestCase):
    def setUp(self):
        self.t = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, self.t)
        M.HOME, M.PAGES = self.t, self.t + "/.amux/pages"
        os.makedirs(M.PAGES)
        M.LISTED, M.WAITING = self.t + "/app-databases", self.t + "/waiting"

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
        c = json.loads(M.config("r", "b", "i-1"))
        self.assertEqual([d["path"][len(self.t):] for d in c["dbs"]], ["/.amux/amux.db", "/.amux/pages/board/page.db", "/.amux/pages/desk/page.db"])
        self.assertEqual([d["replicas"][0]["path"] for d in c["dbs"]], ["db/i-1", "db/i-1.apps/board", "db/i-1.apps/desk"])

    def test_an_app_that_keeps_its_own_data_is_copied_when_root_names_it(self):
        os.makedirs(self.t + "/shop")
        for n in ("shop.db", "secret"):
            open(f"{self.t}/shop/{n}", "w").close()
        os.symlink(self.t + "/shop/secret", self.t + "/shop/link.db")
        with open(M.LISTED, "w") as f:
            f.write(f"# apps\nshop {self.t}/shop/shop.db\nlinked {self.t}/shop/link.db\ngone {self.t}/shop/none.db\n../x {self.t}/shop/shop.db\nup {self.t}/shop/../shop/shop.db\nrel shop.db\n\n")
        self.app("board")
        d = json.loads(M.config("r", "b", "i-1"))["dbs"]
        self.assertEqual([(x["path"][len(self.t):], x["replicas"][0]["path"]) for x in d[1:]], [("/.amux/pages/board/page.db", "db/i-1.apps/board"), ("/shop/shop.db", "db/i-1.data/shop")])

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
        self.assertTrue(M.write_config(out, "r", "b", "i-1"))

    @unittest.skipUnless(os.environ.get("LITESTREAM"), "LITESTREAM names no binary")
    def test_an_apps_data_comes_back(self):
        ls = os.environ["LITESTREAM"]
        self.app("board", 500)
        self.app("desk", 3)
        def where(n):
            return {"type": "file", "path": f"{self.t}/copies/{n}"}
        with open(self.t + "/c.yml", "w") as f:
            json.dump({"dbs": [{"path": f"{M.PAGES}/{n}/page.db", "replicas": [{**where(n), "sync-interval": "200ms"}]} for n in M.apps()]}, f)
        p = subprocess.Popen([ls, "replicate", "-config", self.t + "/c.yml"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        time.sleep(3)
        self.app("board", 250)      # written while the copy runs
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
