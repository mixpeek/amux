#!/usr/bin/env python3
"""Move a Caddyfile off the static member map onto the door's X-Amux-Member header.

Servers bootstrapped before 2026-10-14 map the door's verified user to an amux member token
in the Caddyfile itself:

    copy_headers X-Door-User
    map {http.request.header.X-Door-User} {amux_member} {
      ethan "<token>"
      default ""
    }
    ...
    header_up Cookie "amux_member={amux_member}"

Anyone who joins after that (a teammate redeeming an invite at /_door/join) is not in the map,
so Caddy sends amux an EMPTY member cookie and amux serves them as the host owner. The door
already answers /_door/check with that person's own token in X-Amux-Member; the Caddyfile
bootstrap.sh writes today forwards it. This rewrites the old shape into that one:

  1. every name in the map goes into the door's members file ("name token" lines), so the
     people the map named keep the same amux identity (the map's token wins, since it is the
     one amux has been seeing);
  2. the handle block that calls the door is wrapped in `route` (Caddy otherwise runs
     request_header after forward_auth and strips the door's own header), the client's copies
     of X-Amux-Member and X-Amux-Front-Door-Owner are removed before the door is asked, and the
     door's answers are copied and forwarded as the member cookie.

    caddy_member_map_migrate.py CADDYFILE MEMBERS_FILE [--write]

Prints one verdict line. Without --write it changes nothing and prints the new Caddyfile.
Exit 0 when migrated or nothing to do, 1 when the old shape is present but not recognised
(the caller keeps the Caddyfile and warns).
"""

from __future__ import annotations

import os
import re
import sys

MAP_RE = re.compile(
    r"^[ \t]*map \{http\.request\.header\.X-Door-User\} \{amux_member\} \{\n(?P<body>.*?)^[ \t]*\}\n",
    re.M | re.S,
)
ENTRY_RE = re.compile(r'^\s*(?P<name>\S+)\s+"(?P<tok>[^"]*)"\s*$')
OLD_COPY = re.compile(r"^(?P<ind>[ \t]*)copy_headers X-Door-User[ \t]*$", re.M)
OLD_COOKIE = re.compile(r'^(?P<ind>[ \t]*)header_up Cookie "amux_member=\{amux_member\}"[ \t]*$', re.M)


def map_entries(body: str) -> dict[str, str]:
    out = {}
    for line in body.splitlines():
        m = ENTRY_RE.match(line)
        if m and m["name"] != "default":
            out[m["name"]] = m["tok"]
    return out


def read_members(path: str) -> dict[str, str]:
    out = {}
    try:
        with open(path) as f:
            for line in f:
                parts = line.split()
                if len(parts) == 2:
                    out[parts[0]] = parts[1]
    except FileNotFoundError:
        pass
    return out


def door_handle_span(text: str) -> tuple[int, int] | None:
    """(start of the body, index of the closing brace) of the `handle {` that calls the door."""
    at = text.find("forward_auth 127.0.0.1:8890")
    if at < 0:
        return None
    opens = [m for m in re.finditer(r"^[ \t]*handle \{[ \t]*\n", text[:at], re.M)]
    if not opens:
        return None
    start = opens[-1].end()
    depth = 1
    for i in range(start, len(text)):
        if text[i] == "{":
            depth += 1
        elif text[i] == "}":
            depth -= 1
            if depth == 0:
                return start, i
    return None


def migrate(text: str) -> tuple[str, dict[str, str]] | None:
    """The new Caddyfile and the map's entries, or None when the text is not the old shape."""
    m = MAP_RE.search(text)
    if not m or not OLD_COPY.search(text) or not OLD_COOKIE.search(text):
        return None
    entries = map_entries(m["body"])
    text = text[: m.start()] + text[m.end():]
    text = OLD_COPY.sub(lambda c: f"{c['ind']}copy_headers X-Door-User X-Amux-Member X-Amux-Front-Door-Owner", text, count=1)
    text = OLD_COOKIE.sub(
        lambda c: f'{c["ind"]}header_up Cookie "amux_member={{http.request.header.X-Amux-Member}}"\n'
        f"{c['ind']}header_up -X-Amux-Member",
        text,
        count=1,
    )
    span = door_handle_span(text)
    if not span:
        return None
    start, end = span
    body = text[start:end]
    fa = re.search(r"^([ \t]*)forward_auth 127\.0\.0\.1:8890", body, re.M)
    if not fa:
        return None
    ind = fa.group(1)
    strip = f"{ind}request_header -X-Amux-Member\n{ind}request_header -X-Amux-Front-Door-Owner\n"
    body = body[: fa.start()] + strip + body[fa.start():]
    close_ind = re.search(r"([ \t]*)$", text[:end]).group(1)
    text = text[:start] + f"{ind}route {{\n" + body.rstrip(" \t") + f"{ind}}}\n" + close_ind + text[end:]
    return text, entries


def main(argv: list[str]) -> int:
    if len(argv) < 2:
        print(__doc__.strip().splitlines()[0], file=sys.stderr)
        return 2
    cf, members_path, write = argv[0], argv[1], "--write" in argv[2:]
    with open(cf) as f:
        text = f.read()
    if not MAP_RE.search(text):
        print("verdict=caddy_member_map_absent")
        return 0
    got = migrate(text)
    if got is None:
        print("verdict=caddy_member_map_unrecognised")
        return 1
    new, entries = got
    members = read_members(members_path)
    added = sorted(n for n in entries if members.get(n) != entries[n])
    members.update(entries)
    if not write:
        sys.stdout.write(new)
        print(f"verdict=caddy_member_map_dry_run names={len(entries)} members_changed={len(added)}", file=sys.stderr)
        return 0
    tmp = members_path + ".tmp"
    with open(tmp, "w") as f:
        f.write("".join(f"{k} {v}\n" for k, v in members.items()))
    os.chmod(tmp, 0o600)
    os.replace(tmp, members_path)
    with open(cf, "w") as f:
        f.write(new)
    print(f"verdict=caddy_member_map_migrated names={len(entries)} members_changed={len(added)}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
