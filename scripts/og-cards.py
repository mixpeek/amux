#!/usr/bin/env python3
"""Social preview cards for amux.io, one per page.

Every indexable site/**/index.html gets a 1200x630 card at site/og/<slug>.jpg
showing the page's own headline beside one of the site's shift prints, and its <head> is pointed at it: og:image
with width, height and alt, twitter:image, any JSON-LD "image" naming the retired
shared /og-image.png or another page's card, plus any of og:title,
og:description, og:url, og:type, og:site_name, twitter:card, twitter:title and
twitter:description that were missing, and a WebPage JSON-LD on pages with
none.

  python3 scripts/og-cards.py            # cards for pages that lack their own
  python3 scripts/og-cards.py --all      # re-render every card
  python3 scripts/og-cards.py --all --part=2/4   # a quarter of them; run the four at once
  python3 scripts/og-cards.py --check    # exit 1 if any page lacks its own card
  python3 scripts/og-cards.py site/compare/amux-vs-x/index.html   # just these

Run it after adding a page. A page copied from another one carries that page's
card, and --check names it. Pages with noindex or a meta refresh are left alone.
Business pages (Concierge, the industry pages, problems) get the same card with
"Concierge" and the software they work in as tags, not the coding agents.
Needs Playwright with Chrome (channel="chrome").
"""
import glob, html, json, os, re, sys

ROOT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "site")
ROOT = os.path.normpath(ROOT)
OGDIR = os.path.join(ROOT, "og")
W, H = 1200, 630

SECTIONS = {
    "guides": "Guide", "compare": "Compare", "blog": "Blog", "glossary": "Glossary",
    "use-cases": "Use case", "solutions": "Solutions", "for": "For you", "docs": "Docs",
    "lists": "List", "demos": "Demo", "features": "Features", "pricing": "Pricing",
    "faq": "FAQ", "problems": "Problem", "tools": "Tools", "changelog": "Changelog",
    "release-notes": "Release notes", "walkthrough": "Walkthrough", "start": "amux Cloud",
    "cloud": "amux Cloud", "security": "Security", "own-your-data": "Your data",
    "press": "Press", "concierge": "Concierge", "downloads": "Download",
    "privacy": "Privacy", "terms": "Terms",
}

# Brand v4, "the night shift" (amux-GTM brand/THESIS.md): print paper, one of the site's shift prints on the right
# (the page's own rail print when it has one), a two-tone headline in IBM Plex. No other color or font belongs here.
TEMPLATE = """<!doctype html><html><head><meta charset="utf-8">
<style>
__FONTS__
*{box-sizing:border-box;margin:0}
html,body{width:1200px;height:630px;overflow:hidden}
body{background:linear-gradient(95deg,#E3EEEB,#FCF0DF);color:#17191A;font-family:'IBM Plex Sans',sans-serif;position:relative}
#art{position:absolute;right:0;top:0;width:430px;height:630px}
#art svg{width:100%;height:100%;display:block}
.wrap{position:absolute;left:60px;top:54px;bottom:52px;width:670px;display:flex;flex-direction:column}
.top{display:flex;align-items:center;gap:20px}
.top svg{height:44px;width:auto;display:block}
.chip{display:flex;align-items:center;gap:10px;font-size:21px;font-weight:500;color:#0D7377}
.chip::before{content:"";width:20px;height:8px;border-radius:9px;background:#0D7377}
.main{flex:1;min-height:0;display:flex;flex-direction:column;justify-content:center}
h1{font-weight:500;letter-spacing:-.045em;line-height:1;font-size:76px;text-wrap:balance}
h1 .acc{display:block;color:#64676A}
p.sub{margin-top:22px;font-size:25px;line-height:1.36;color:#4A4D4E}
.foot{display:flex;flex-direction:column;gap:14px}
.tags{display:flex;gap:18px;font-size:19px;color:#64676A}
.url{font-size:22px;font-weight:500;color:#0D7377;white-space:nowrap;overflow:hidden;text-overflow:ellipsis}
</style></head><body>
<div id="art"></div>
<div class="wrap">
  <div class="top">__LOCKUP__<div class="chip" id="chip"></div></div>
  <div class="main"><h1 id="h"></h1><p class="sub" id="sub"></p></div>
  <div class="foot"><div class="tags" id="tags"></div><div class="url" id="url"></div></div>
</div>
</body></html>"""

FILL = """([chip, head, acc, sub, url, tags, art]) => {
  document.getElementById('art').innerHTML = art;
  document.querySelector('#art svg').setAttribute('preserveAspectRatio', 'xMidYMid slice');
  document.getElementById('chip').textContent = chip;
  const t = document.getElementById('tags'); t.textContent = '';
  for (const x of tags) { const s = document.createElement('span'); s.textContent = x; t.appendChild(s); }
  const h = document.getElementById('h');
  h.textContent = head;
  if (acc) { const s = document.createElement('span'); s.className = 'acc'; s.textContent = acc; h.appendChild(s); }
  const p = document.getElementById('sub'); p.textContent = sub; p.style.display = sub ? '' : 'none';
  document.getElementById('url').textContent = url;
  const main = document.querySelector('.main');
  // Shrink the headline until headline plus subtitle fit the space above the footer.
  let size = 76;
  h.style.fontSize = size + 'px';
  while (size > 34 && (main.scrollHeight > main.clientHeight || h.getBoundingClientRect().height > 330)) {
    size -= 2; h.style.fontSize = size + 'px';
  }
  // A headline past three lines gets the card to itself; the subtitle would crowd the footer.
  if (main.scrollHeight > main.clientHeight || h.getBoundingClientRect().height > 250) p.style.display = 'none';
  return size;
}"""


PRINTS = os.path.join(ROOT, "art", "prints")
SECTION_PRINT = {"": "lanes-3", "pricing": "sunrise-3", "start": "sunrise-1", "cloud": "sunrise-1", "concierge": "converge-1", "docs": "handoff-2",
                 "demos": "hours-2", "features": "handoff-1", "faq": "dial-2", "changelog": "hours-3", "walkthrough": "lanes-4", "security": "dial-3",
                 "guides": "handoff-1", "compare": "versus-2", "blog": "sunrise-2", "glossary": "dial-1", "use-cases": "converge-2", "for": "hours-1", "lists": "rank-1"}


def fonts():
    """IBM Plex Sans from site/fonts/, inlined: a render needs no network and every card uses the same bytes."""
    import base64
    data = base64.b64encode(open(os.path.join(ROOT, "fonts", "ibm-plex-sans.woff2"), "rb").read()).decode()
    return "@font-face{font-family:'IBM Plex Sans';font-weight:100 700;src:url(data:font/woff2;base64,%s) format('woff2')}" % data


def lockup():
    return re.sub(r"<!--.*?-->|<\?xml.*?\?>", "", open(os.path.join(ROOT, "brand", "logo", "lockup-light.svg")).read(), flags=re.S)


def print_for(url_path, src):
    """The page's own rail print; a business page's by its name; otherwise its section's."""
    m = re.search(r'class="rail-print" src="/art/prints/([a-z0-9-]+)\.svg"', src)
    parts = url_path.strip("/").split("/")
    name = m.group(1) if m else SECTION_PRINT.get(parts[0])
    if not name or (not m and parts[0] in ("solutions", "problems", "demos") and len(parts) > 1):
        fams = ["rank", "sunrise", "converge", "hours", "lanes", "handoff", "dial"]
        n = sum(ord(c) * (i + 3) for i, c in enumerate(url_path))
        name = "%s-%d" % (fams[n % len(fams)], 1 + n // 7 % 4)
    svg = open(os.path.join(PRINTS, name + ".svg")).read()
    return re.sub(r'<defs>.*?</defs><rect [^>]*fill="url\(#g\)"/>', "", svg, flags=re.S)     # the card has the paper already


def meta(head, attr, key):
    m = re.search(r'<meta\s+%s="%s"\s+content="([^"]*)"' % (attr, re.escape(key)), head)
    return html.unescape(m.group(1)) if m else None


def text_of(fragment):
    return re.sub(r"\s+", " ", html.unescape(re.sub(r"<[^>]+>", "", fragment))).strip()


def card_text(path, src, head):
    rel = os.path.relpath(path, ROOT).replace(os.sep, "/")
    url_path = "/" + rel[: -len("index.html")]
    sec = url_path.strip("/").split("/")[0]
    chip = SECTIONS.get(sec, "amux") if sec else "Agent control plane"
    m = re.search(r"<h1[^>]*>(.*?)</h1>", src, re.S)
    title = text_of(m.group(1)) if m else ""
    if not title:
        title = re.sub(r"\s*\|\s*amux.*$", "", text_of(re.search(r"<title>(.*?)</title>", head, re.S).group(1)))
    head_txt, acc = title, ""
    for sep in (": ", "? ", ". "):
        if sep in title:
            a, b = title.split(sep, 1)
            if 8 <= len(a) and len(b) >= 8:
                head_txt, acc = a + sep.strip() if sep != ": " else a, b
                break
    desc = re.sub(r"\s*[\u2014\u2013]\s*", ", ", meta(head, "name", "description") or "")
    # The first sentence that does not just repeat the headline.
    first = ""
    for sent in re.split(r"(?<=[.!?])\s", desc)[:2]:
        if not sent.lower().startswith(head_txt.lower()[:30]):
            first = sent
            break
    if len(first) > 130:
        first = first[:130].rsplit(" ", 1)[0].rstrip(",;:") + "\u2026"
    if acc and len(head_txt) + len(acc) > 110:
        first = ""
    shown = "amux.io" + (url_path if url_path != "/" else "")
    if is_business(url_path, src):
        chip = "Concierge"
    return chip, head_txt, acc, first, shown.rstrip("/"), tags_for(url_path, src), title, url_path


# Cards for business buyers (Concierge, the industry pages, problems) name the
# software they already use, not the coding agents a developer page names. The
# hand-made concierge card that used to cover all of them said "Dental, Skilled
# nursing" on every industry page and "HIPAA-compliant", a claim the site does
# not make (owner, 2026-12-07: "fix all preview images across every page").
DEV_TAGS = ["Claude Code", "Codex", "Gemini CLI"]
BUSINESS_TAGS = ["Done for you", "Your own logins", "You approve"]


def is_business(url_path, src):
    return url_path.startswith(("/concierge/", "/problems/")) or url_path in ("/solutions/", "/solutions/by-team/") \
        or 'class="lchips"' in src


def tags_for(url_path, src):
    if not is_business(url_path, src):
        return DEV_TAGS
    m = re.search(r'<ul class="lchips"[^>]*>(.*?)</ul>', src, re.S)
    names = []
    for li in (re.findall(r"<li[^>]*>(.*?)</li>", m.group(1), re.S) if m else []):
        alt = re.search(r'alt="([^"]+)"', li)
        if alt:
            name = html.unescape(alt.group(1))
        else:
            # a lettermark chip (site/ix): the name is the visible text, the
            # aria-hidden letter beside it is decoration
            vis = re.sub(r'<span[^>]*aria-hidden="true"[^>]*>.*?</span>', "", li, flags=re.S)
            name = html.unescape(re.sub(r"<[^>]+>", "", vis)).strip()
        if name and len(name) <= 18 and name not in names:
            names.append(name)
    return names[:3] if len(names) >= 2 else BUSINESS_TAGS


def slug(url_path):
    s = url_path.strip("/").replace("/", "-")
    return s or "home"


def set_meta(head, attr, key, value, after=None):
    tag = '<meta %s="%s" content="%s">' % (attr, key, html.escape(value, quote=True))
    rx = re.compile(r'<meta\s+%s="%s"\s+content="[^"]*"\s*/?>' % (attr, re.escape(key)))
    if rx.search(head):
        return rx.sub(lambda m: tag, head, count=1)
    anchor = re.search(r'<meta\s+property="og:image"[^>]*>', head) if after == "image" else None
    if anchor:
        return head[: anchor.end()] + "\n  " + tag + head[anchor.end():]
    i = head.rfind("</head>")
    return head[:i] + "  " + tag + "\n" + head[i:]


# JSON-LD "image" values naming the retired shared card or any page's card. On a
# page copied from another one they name the source page's card.
CARD_IMAGE = re.compile(r'("image"\s*:\s*)"(https://amux\.io/(?:og-image\.png|og/[^"]+\.jpg))"')


def patch_head(src, url_path, img, alt):
    src = CARD_IMAGE.sub(lambda m: m.group(1) + json.dumps(img), src)
    i = src.find("</head>")
    head, rest = src[: i + 7], src[i + 7:]
    canon = re.search(r'<link\s+rel="canonical"\s+href="([^"]+)"', head)
    url = canon.group(1) if canon else "https://amux.io" + url_path
    title = re.sub(r"\s+", " ", html.unescape(re.search(r"<title>(.*?)</title>", head, re.S).group(1))).strip()
    desc = meta(head, "name", "description") or ""
    head = set_meta(head, "property", "og:image", img)
    for k, v in (("og:image:width", str(W)), ("og:image:height", str(H)), ("og:image:alt", alt)):
        head = set_meta(head, "property", k, v, after="image")
    if not meta(head, "property", "og:title"):
        head = set_meta(head, "property", "og:title", title)
    if not meta(head, "property", "og:description") and desc:
        head = set_meta(head, "property", "og:description", desc)
    if not meta(head, "property", "og:url"):
        head = set_meta(head, "property", "og:url", url)
    if not meta(head, "property", "og:type"):
        head = set_meta(head, "property", "og:type", "website")
    if not meta(head, "property", "og:site_name"):
        head = set_meta(head, "property", "og:site_name", "amux")
    head = set_meta(head, "name", "twitter:card", "summary_large_image")
    head = set_meta(head, "name", "twitter:image", img)
    if not meta(head, "name", "twitter:title"):
        head = set_meta(head, "name", "twitter:title", meta(head, "property", "og:title") or title)
    if not meta(head, "name", "twitter:description") and desc:
        head = set_meta(head, "name", "twitter:description", meta(head, "property", "og:description") or desc)
    if "application/ld+json" not in src:
        ld = {"@context": "https://schema.org", "@type": "WebPage", "name": title, "description": desc,
              "url": url, "image": img,
              "isPartOf": {"@type": "WebSite", "name": "amux", "url": "https://amux.io/"},
              "publisher": {"@type": "Organization", "name": "Mixpeek", "url": "https://mixpeek.com"}}
        j = head.rfind("</head>")
        head = head[:j] + '  <script type="application/ld+json">%s</script>\n' % json.dumps(ld, ensure_ascii=False) + head[j:]
    return head + rest


def pages(args):
    files = [a for a in args if a.endswith(".html")] or glob.glob(os.path.join(ROOT, "**", "index.html"), recursive=True)
    out = []
    for f in sorted(os.path.abspath(x) for x in files):
        rel = os.path.relpath(f, ROOT)
        if rel.startswith(("home" + os.sep, "og" + os.sep)):
            continue
        src = open(f, encoding="utf-8").read()
        head = src.split("</head>")[0]
        if re.search(r'name="robots"\s+content="[^"]*noindex', head) or 'http-equiv="refresh"' in head:
            continue
        out.append((f, src, head))
    return out


def main(argv):
    redo, check = "--all" in argv, "--check" in argv
    part = next((a.split("=")[1] for a in argv if a.startswith("--part=")), "1/1").split("/")   # --part=2/4: the second quarter
    todo, missing = [], []
    for f, src, head in pages(argv):
        chip, h, acc, sub, shown, tags, alt, url_path = card_text(f, src, head)
        name = slug(url_path) + ".jpg"
        img = "https://amux.io/og/" + name
        own = (meta(head, "property", "og:image") == img and os.path.exists(os.path.join(OGDIR, name))
               and all(m.group(2) == img for m in CARD_IMAGE.finditer(src)))
        if not own:
            missing.append(url_path)
        if redo or not own:
            todo.append((f, src, (chip, h, acc, sub, shown, tags, print_for(url_path, src)), alt, url_path, img, name))
    if check:
        for u in missing:
            print("no own social card:", u)
        print("%d page(s) without their own card" % len(missing))
        return 1 if missing else 0
    todo = todo[int(part[0]) - 1::int(part[1])]
    if not todo:
        print("every page has its own card")
        return 0
    from playwright.sync_api import sync_playwright
    os.makedirs(OGDIR, exist_ok=True)
    with sync_playwright() as p:
        cdp = os.environ.get("OG_CDP")   # reuse a running Chrome, e.g. http://127.0.0.1:9333
        b = p.chromium.connect_over_cdp(cdp) if cdp else p.chromium.launch(channel="chrome")
        pg = b.new_page(viewport={"width": W, "height": H})
        pg.route("**/*", lambda r: r.abort())
        pg.set_content(TEMPLATE.replace("__FONTS__", fonts()).replace("__LOCKUP__", lockup()), wait_until="load")
        pg.evaluate("document.fonts.ready.then(() => document.fonts.size)")
        for f, src, fields, alt, url_path, img, name in todo:
            pg.evaluate(FILL, list(fields))
            pg.screenshot(path=os.path.join(OGDIR, name), type="jpeg", quality=86)
            new = patch_head(src, url_path, img, alt)
            if new != src:
                open(f, "w", encoding="utf-8").write(new)
            print("card", url_path)
        pg.close()
        if not cdp:
            b.close()
    print("%d card(s) written to site/og/" % len(todo))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
