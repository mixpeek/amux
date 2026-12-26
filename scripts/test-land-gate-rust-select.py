#!/usr/bin/env python3
"""The land gate's Rust leg chooses tests for fixtures, very wide changes and
CLI-only changes, and says when nextest refuses its filter (GitHub #570).

Three cases ran no Rust test in one week: a file under tests/fixtures/ asked
for a test binary called `fixtures`, which made nextest refuse the whole
filter; 688 changed files made a filter too long to parse; and a change to the
`amux` script alone chose no test, although a Rust test reads that script, so
main went red. Builds a fake crate tree and checks each selection."""
import os
import sys
import tempfile
import types

HERE = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(HERE, "scripts"))
import land_gate as g  # noqa: E402

fails = 0


def check(cond, label):
    global fails
    print(("ok   " if cond else "FAIL ") + label)
    fails += 0 if cond else 1


g.LOG = os.path.join(tempfile.mkdtemp(), "land.log")
tree = tempfile.mkdtemp()


def write(rel, body):
    path = os.path.join(tree, rel)
    os.makedirs(os.path.dirname(path), exist_ok=True)
    open(path, "w").write(body)


write("crates/srv/Cargo.toml", 'name = "amux-server"\n')
write("crates/srv/src/lib.rs", "pub mod api;\n")
write("crates/srv/src/api/mod.rs", "pub mod cli;\n")
write("crates/srv/src/api/cli.rs", 'const CLI: &str = include_str!("../../../../amux");\n')
write("crates/srv/tests/golden.rs", 'fn t() { read("tests/fixtures/data.json"); }\n')
write("crates/srv/tests/cli_guard.rs", 'fn t() { let p = repo_root().join("amux"); }\n')
write("crates/srv/tests/unrelated.rs", 'fn t() { let s = "amux"; }\n')
write("crates/srv/tests/suite/main.rs", "mod common;\n")
write("crates/srv/tests/fixtures/data.json", "{}\n")
write("crates/srv/tests/fixtures/orphan.bin", "\n")
write("crates/srv/tests/common/mod.rs", "pub fn h() {}\n")
write("amux", "#!/bin/bash\n")
pkgs = {"srv": "amux-server"}


def sel(files):
    g._src_cache.clear()
    return set(g.rust_filter(files, pkgs, tree)[0].split(" | "))


# 0. any source change runs the check for dead public functions (2026-12-26: it was left to CI as slow, and main went red)
write("crates/srv/tests/dead_pub_api.rs", "fn t() {}\n")
s = sel(["crates/srv/src/api/cli.rs"])
check("(package(=amux-server) & binary(=dead_pub_api))" in s, "a source change runs dead_pub_api: %s" % sorted(s))
check("(package(=amux-server) & binary(=unrelated))" not in s, "and still not a test that names none of it")

# 1. a fixture
s = sel(["crates/srv/tests/fixtures/data.json"])
check("(package(=amux-server) & binary(=golden))" in s, "a fixture runs the test file that names it: %s" % sorted(s))
check(not any("binary(=fixtures)" in c for c in s), "a fixture asks for no binary called fixtures")
check(g.filter_scope(" | ".join(sorted(s)), tree) is not None, "the fixture's filter names only binaries that exist")
s = sel(["crates/srv/tests/fixtures/orphan.bin"])
check(not any("binary(=fixtures)" in c for c in s) and any("kind(test)" in c for c in s),
      "a fixture nothing names runs the crate's integration tests")
s = sel(["crates/srv/tests/common/mod.rs"])
# It runs the binaries that declare `mod common;` (test_file_users), or the
# whole suite when none does; never a binary called common.
check(not any("binary(=common)" in c for c in s) and any("binary(=" in c or "kind(test)" in c for c in s),
      "a test helper module is no binary either: %s" % sorted(s))
s = sel(["crates/srv/tests/suite/main.rs"])
check("(package(=amux-server) & binary(=suite))" in s, "a tests/<dir>/main.rs binary still runs by name")
s = sel(["crates/srv/tests/golden.rs"])
check("(package(=amux-server) & binary(=golden))" in s, "a changed test file still runs")
s = sel(["crates/srv/tests/gone.rs", "crates/srv/tests/golden.rs"])
check(not any("binary(=gone)" in c for c in s) and "(package(=amux-server) & binary(=golden))" in s,
      "a deleted test file is not asked for, and the rest of the change still runs: %s" % sorted(s))
check("verdict=rust_test_file_deleted file=crates/srv/tests/gone.rs" in open(g.LOG).read(), "and the log says so")

# 2. a CLI-only change
s = sel(["amux"])
check("(package(=amux-server) & binary(=cli_guard))" in s, "a change to the amux script runs the test that reads it: %s" % sorted(s))
check("(package(=amux-server) & kind(lib) & test(/^api::cli::/))" in s, "and the unit module that includes it")
check("(package(=amux-server) & binary(=unrelated))" not in s, "a test that only says the word amux is not chosen")
check("verdict=rust_file_readers file=amux readers=2" in open(g.LOG).read(), "the choice is logged")

# 3. a very wide change
for i in range(g.MAX_RUST_CLAUSES + 5):
    write("crates/srv/src/api/m%d.rs" % i, "fn f() {}\n")
expr, skipped = g.rust_filter(["crates/srv/src/api/m%d.rs" % i for i in range(g.MAX_RUST_CLAUSES + 5)], pkgs, tree)
s = set(expr.split(" | "))
check(len(s) <= 3 and "(package(=amux-server) & kind(lib))" in s and any(c.startswith("(package(=amux-server) & kind(test)") for c in s),
      "a change past %d clauses runs the whole crate: %s" % (g.MAX_RUST_CLAUSES, expr[:200]))
check(len(expr) < 1000, "and its filter stays short enough to parse (%d chars)" % len(expr))
check("verdict=rust_filter_widened" in open(g.LOG).read(), "the widening is logged")

# 4. nextest refuses a filter
MIETTE = ("error: failed to parse filterset\n  ┌─ <expression>\n  │\n1 │ " + "(package(=a) & x) | " * 200 +
          "\n  │ " + " " * 3000 + "^^^^^^ operator didn't match any binary names\n")
g.sh = lambda cmd, cwd=None, env=None, timeout=600, check=False: types.SimpleNamespace(
    returncode=94, stdout="", stderr=MIETTE)
g.prebuild_lib_harnesses = lambda *a, **k: []
g.SAFE_CARGO = "/nonexistent"
fails_, detail, _ = g.nextest(tree, "(package(=amux-server) & binary(=fixtures))")
check(fails_ is None and detail.startswith("rust_filter_invalid"), "an invalid filter says rust_filter_invalid: %s" % detail[:120])
check("operator didn't match any binary names" in detail and "failed to parse filterset" in detail,
      "with the parser's message")
check(len(detail) < 1200, "and without the whole expression (%d chars)" % len(detail))
check("verdict=rust_filter_invalid exit=94" in open(g.LOG).read(), "the refusal is logged")
g.rust_filter = lambda files, pkgs, tree: ("(package(=amux-server) & binary(=fixtures))", [])
leg = g.rust_leg(".", tree, ["crates/srv/tests/fixtures/x"], lambda: tree)
check(leg["verdict"] == "rust_unmeasured" and leg.get("why_unmeasured") == "rust_filter_invalid",
      "the Rust leg names why it measured nothing")

print("test-land-gate-rust-select:", "PASS" if not fails else "%d FAILED" % fails)
sys.exit(1 if fails else 0)
