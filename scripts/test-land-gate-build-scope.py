#!/usr/bin/env python3
"""The land gate builds only the test binaries a rerun names (Mac RCA
20261212-061124). A base rerun of two amux-server integration tests ran
`nextest run --workspace`, which compiled amux-server's unit-test harness
beside its library: two ~10 GB rustc processes, 19.3 GB, over the 15% family
share. Checks the target flags, the fallbacks, and the command and log line."""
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


bs = g.build_scope
two = g.by_test_expr(["amux-server::board_contract_filters a", "amux-server::rename_covers_every_session_table b"])
check(bs(two) == ["-p", "amux-server", "--test", "board_contract_filters", "--test", "rename_covers_every_session_table"],
      "two integration failures build those two binaries only, not the unit-test harness")
check(bs(g.by_test_expr(["amux-server api::x::tests::y", "amux-server api::z::tests::w"])) == ["-p", "amux-server", "--lib"],
      "unit-test failures build the library's harness once")
check(bs(g.by_test_expr(["amux-cli::bin/amux t"])) == ["-p", "amux-cli", "--bin", "amux"], "a bin failure builds that bin")
check(bs(g.by_test_expr(["amux-server::a t", "amux-core::b u"])) == ["--workspace"], "two packages fall back to the workspace")
check(bs("(package(=amux-server) & kind(lib))") == ["--workspace"], "a first-pass filter keeps the workspace build")
check(bs(two + " | (package(=amux-server) & kind(test))") == ["--workspace"],
      "a filter it cannot read in full keeps the workspace build")

LOGP = os.path.join(tempfile.mkdtemp(), "land.log")
g.LOG = LOGP
seen = []
g.sh = lambda cmd, **kw: (seen.append(cmd), types.SimpleNamespace(
    returncode=0, stdout="     Summary [   1.0s] 2 tests run: 2 passed\n", stderr=""))[1]
g.nextest("tree", two)
check("--workspace" not in seen[-1] and seen[-1][seen[-1].index("run") + 1:][:2] == ["-p", "amux-server"],
      "the rerun command carries the scope in place of --workspace")
check("verdict=rust_build_scoped targets=-p amux-server --test board_contract_filters" in open(LOGP).read(),
      "the scoped build is logged with its verdict")
n0 = len(seen)
g.nextest("tree", "(package(=amux-server) & kind(lib) & test(/^api::x::tests::/)) | (package(=amux-server) & kind(test))")
first = seen[n0:]
check(len(first) == 2 and first[0][first[0].index("test"):] == ["test", "--no-run", "-p", "amux-server", "--lib"],
      "a first pass that wants unit tests builds that package's harness alone first (Mac RCA 20261213-001140)")
check("--workspace" in first[-1] and "nextest" in first[-1], "then the first pass builds the workspace")
check("verdict=rust_lib_harness_prebuilt packages=amux-server built=amux-server" in open(LOGP).read(),
      "the prebuild is logged with its verdict")
n1 = len(seen)
g.nextest("tree", two)
check(len(seen) - n1 == 1, "a scoped rerun prebuilds nothing")
n2 = len(seen)
g.nextest("tree", "(package(=amux-cli) & kind(test))")
check(len(seen) - n2 == 1, "a pass with no unit tests prebuilds nothing")

tree = tempfile.mkdtemp()
for rel, body in [("crates/amux-server/Cargo.toml", '[package]\nname = "amux-server"\n'),
                  ("crates/amux-server/src/lib.rs", ""), ("crates/amux-server/tests/a_guard.rs", ""),
                  ("crates/amux-server/tests/board_api.rs", ""), ("crates/amux-server/tests/why_api/main.rs", ""),
                  ("crates/amux-cli/Cargo.toml", '[package]\nname = "amux-cli"\n'),
                  ("crates/amux-cli/src/main.rs", ""), ("crates/amux-cli/tests/version.rs", "")]:
    os.makedirs(os.path.dirname(os.path.join(tree, rel)), exist_ok=True)
    open(os.path.join(tree, rel), "w").write(body)
srv = "(package(=amux-server) & kind(lib) & test(/^api::x::tests::/))"
check(bs(srv + " | (package(=amux-server) & binary(=a_guard)) | (package(=amux-cli) & binary(=version))", tree)
      == ["-p", "amux-cli", "-p", "amux-server", "--lib", "--test", "a_guard", "--test", "version"],
      "a first pass builds the named packages' harness and only the binaries it can run")
check(bs("(package(=amux-server) & kind(test) & !binary(=board_api))", tree)
      == ["-p", "amux-server", "--test", "a_guard", "--test", "why_api"],
      "kind(test) builds every test target but the excluded ones")
check(bs("(package(=amux-server) & binary(=gone))", tree) == ["--workspace"], "a name with no target keeps the workspace")
check(bs("(package(=amux-cli) & kind(lib))", tree) == ["--workspace"], "kind(lib) without a library keeps the workspace")
check(bs(srv + " | (package(=amux-server) & deps(x))", tree) == ["--workspace"], "an unknown clause keeps the workspace")

check(g.LAND_GATE_TARGET != "~/.amux/rust-build-target" and "land-gate" in g.LAND_GATE_TARGET,
      "the gate builds in its own target directory, not the one every lane's cargo shares")

print("%d failed" % fails)
sys.exit(1 if fails else 0)
