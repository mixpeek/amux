#!/usr/bin/env python3
"""GeoNames' city list as the small table amux names photo places from.

    python3 scripts/photos/build_places.py cities15000.zip ~/.amux/photos/places.tsv

cities15000.zip: every city of 15,000 people or more, from https://download.geonames.org/export/dump/ (CC BY 4.0: credit
GeoNames wherever the names are shown to others). Columns used: 1 name, 4 latitude, 5 longitude, 8 country code, 14 people.
"""
import io, os, sys, zipfile

COUNTRY = {"US": "United States", "GB": "United Kingdom"}


def countries():
    """Country names by code from the system's own list, when it has one."""
    for p in ("/usr/share/zoneinfo/iso3166.tab", "/usr/share/zoneinfo.default/iso3166.tab"):
        if os.path.exists(p):
            with open(p, encoding="utf-8") as f:
                return dict(line.rstrip("\n").split("\t")[:2] for line in f if line.strip() and not line.startswith("#")) | COUNTRY
    return COUNTRY


def rows(lines, names):
    out = []
    for line in lines:
        c = line.rstrip("\n").split("\t")
        if len(c) > 14 and c[1]:
            out.append((-int(c[14] or 0), float(c[4]), float(c[5]), f"{c[1]}, {names.get(c[8], c[8])}"))
    return [r[1:] for r in sorted(out)]


def main():
    src, dst = sys.argv[1], os.path.expanduser(sys.argv[2])
    with zipfile.ZipFile(src) as z, z.open(next(n for n in z.namelist() if n.startswith("cities") and n.endswith(".txt"))) as f:
        got = rows(io.TextIOWrapper(f, encoding="utf-8"), countries())
    os.makedirs(os.path.dirname(dst), exist_ok=True)
    with open(dst + ".part", "w", encoding="utf-8") as f:
        f.writelines(f"{a:.4f}\t{b:.4f}\t{n}\n" for a, b, n in got)
    os.replace(dst + ".part", dst)
    print(len(got), "cities,", round(os.path.getsize(dst) / 1e6, 1), "MB")


if __name__ == "__main__":
    main()
