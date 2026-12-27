#!/usr/bin/env python3
"""Every macOS framework name amux's own code links has a stand-in in scripts/mac-stubs.

GitHub builds the Mac server on Linux, where the frameworks do not exist, so the linker reads
those files (scripts/mac-server-build.sh). A new framework or function without one fails that
build only after main has it: 19ef5f7da did on 2026-12-27, and every deploy compiled on the Mac."""
import glob
import os
import re
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BLOCK = re.compile(r'#\[link\(name = "(\w+)", kind = "framework"\)\]\s*(?:unsafe )?extern "C" \{(.*?)\n\s*\}', re.S)
NAME = re.compile(r"\b(?:fn|static(?: mut)?)\s+(\w+)\s*[(:]")


def missing(root):
    used, gone = 0, []
    for f in sorted(glob.glob(os.path.join(root, "crates/*/src/**/*.rs"), recursive=True)):
        text = re.sub(r"//[^\n]*", "", open(f, encoding="utf-8").read())
        links = len(re.findall(r'#\[link\([^)]*kind = "framework"', text))
        blocks = BLOCK.findall(text)
        if links != len(blocks):
            gone.append("%s: %d framework link(s), %d read by this test" % (os.path.relpath(f, root), links, len(blocks)))
        for lib, body in blocks:
            tbd = os.path.join(root, "scripts/mac-stubs/%s.framework/%s.tbd" % (lib, lib))
            have = set(re.findall(r"\b_(\w+)", open(tbd).read().split("exports:")[1])) if os.path.exists(tbd) else set()
            for n in NAME.findall(body):
                used += 1
                if n not in have:
                    gone.append("%s: %s from %s is not in scripts/mac-stubs" % (os.path.relpath(f, root), n, lib))
    return used, gone


if __name__ == "__main__":
    used, gone = missing(sys.argv[1] if len(sys.argv) > 1 else ROOT)
    print("\n".join(gone))
    ok = used > 0 and not gone
    print("%s: %d framework name(s) used, %d missing" % ("PASS" if ok else "FAIL", used, len(gone)))
    sys.exit(0 if ok else 1)
