#!/usr/bin/env python3
"""GeoNames' city list as the small table amux names photo places from.

    python3 scripts/photos/build_places.py cities15000.zip ~/.amux/photos/places.tsv

cities15000.zip: every city of 15,000 people or more, from https://download.geonames.org/export/dump/ (CC BY 4.0: credit
GeoNames wherever the names are shown to others). Columns used: 1 name, 4 latitude, 5 longitude, 7 kind, 8 country code,
10 region, 14 people.

People look for "Lisbon", not for the part of Lisbon they stood in. Parts of a city are left out: those GeoNames marks
(PPLX), and any place inside a city of the same region with ten times its people or named after it with a number ("Paris 15 Vaugirard").
"""
import io, math, os, re, sys, zipfile

COUNTRY = {"US": "United States", "GB": "United Kingdom"}


def countries():
    """Country names by code from the system's own list, when it has one."""
    for p in ("/usr/share/zoneinfo/iso3166.tab", "/usr/share/zoneinfo.default/iso3166.tab"):
        if os.path.exists(p):
            with open(p, encoding="utf-8") as f:
                return dict(line.rstrip("\n").split("\t")[:2] for line in f if line.strip() and not line.startswith("#")) | COUNTRY
    return COUNTRY


def rows(lines, names):
    got = []
    for line in lines:
        c = line.rstrip("\n").split("\t")
        if len(c) > 14 and c[1] and c[7] != "PPLX":
            got.append((int(c[14] or 0), float(c[4]), float(c[5]), c[1], c[8], c[10]))
    got.sort(key=lambda r: (-r[0], r[3]))
    out, cities = [], {}  # cities by the whole degree they are in, largest first
    for people, lat, lon, name, country, region in got:
        inside = any(
            place == (country, region) and (size >= 10 * max(people, 1) or re.match(re.escape(city) + r" \d", name))
            # as wide as a city of 5,000 people a square km, 25 km at most
            and 111.2 * math.hypot(lat - la, (lon - lo) * math.cos(math.radians(lat))) < min(25, math.sqrt(size / 15708))
            for y in (-1, 0, 1) for x in (-1, 0, 1)
            for size, la, lo, place, city in cities.get((math.floor(lat) + y, math.floor(lon) + x), ()))
        if inside:
            continue
        if people >= 150000:
            cities.setdefault((math.floor(lat), math.floor(lon)), []).append((people, lat, lon, (country, region), name))
        out.append((lat, lon, f"{name}, {names.get(country, country)}"))
    return out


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
