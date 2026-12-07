#!/usr/bin/env python3
"""Social preview cards for amux.io, one per page.

Every indexable site/**/index.html gets a 1200x630 card at site/og/<slug>.jpg
showing the page's own headline, in the style of the concierge card
(site/concierge/og-concierge.png), and its <head> is pointed at it: og:image
with width, height and alt, twitter:image, any JSON-LD "image" naming the retired
shared /og-image.png or another page's card, plus any of og:title,
og:description, og:url, og:type, og:site_name, twitter:card, twitter:title and
twitter:description that were missing, and a WebPage JSON-LD on pages with
none.

  python3 scripts/og-cards.py            # cards for pages that lack their own
  python3 scripts/og-cards.py --all      # re-render every card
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

TEMPLATE = """<!doctype html><html><head><meta charset="utf-8">
<style>
__FONTS__
*{box-sizing:border-box;margin:0}
html,body{width:1200px;height:630px;overflow:hidden}
body{background:#f8f5ee;color:#1c1a17;font-family:Inter,sans-serif;position:relative}
body::before{content:"";position:absolute;inset:0;background:radial-gradient(ellipse 60% 55% at 12% 0%,#f6e3d3 0%,transparent 70%)}
.wrap{position:absolute;inset:0;padding:62px 64px 56px;display:flex;flex-direction:column}
.top{display:flex;align-items:center;gap:16px}
.logo{width:44px;height:44px;border-radius:11px;background:#f4dccb;border:1.5px solid #e9bfa3;display:grid;place-items:center}
.logo i{display:block;width:8px;height:22px;border-radius:2px;background:#d4622f}
.name{font:700 28px/1 Inter,sans-serif;letter-spacing:-.02em}
.chip{margin-left:6px;padding:8px 16px;border-radius:999px;background:#f4dccb;border:1.5px solid #e9bfa3;color:#c4572a;font:600 15px/1 'JetBrains Mono',monospace;letter-spacing:.12em;text-transform:uppercase}
.main{flex:1;display:flex;flex-direction:column;justify-content:center;max-width:820px}
h1{font-family:Fraunces,Georgia,serif;font-weight:800;letter-spacing:-.025em;line-height:1.02;font-size:72px}
h1 .acc{display:block;background:linear-gradient(90deg,#c9502a,#e08a3c);-webkit-background-clip:text;background-clip:text;color:transparent}
p.sub{margin-top:24px;font:400 26px/1.35 Inter,sans-serif;color:#4a453e;max-width:760px}
.foot{display:flex;justify-content:space-between;align-items:flex-end;gap:24px}
.tags{display:flex;gap:10px}
.tags span{padding:9px 14px;border-radius:8px;background:#efe8dc;border:1px solid #e2d8c8;font:500 16px/1 'JetBrains Mono',monospace;color:#3f3a33;white-space:nowrap}
.url{font:600 22px/1 'JetBrains Mono',monospace;color:#c4572a;white-space:nowrap;max-width:560px;overflow:hidden;text-overflow:ellipsis}
.phone{position:absolute;right:64px;top:150px;width:214px;height:330px;border-radius:38px;background:#1c1b19;padding:14px;box-shadow:0 30px 60px -25px rgba(40,25,10,.45)}
.screen{height:100%;border-radius:26px;background:#24221e;padding:22px 18px}
.bar{display:flex;align-items:center;gap:9px;color:#efe8dc;font:500 16px/1 Inter,sans-serif;margin-bottom:22px}
.bar i{width:5px;height:18px;border-radius:2px;background:#e08a3c}.bar b{margin-left:auto;width:9px;height:9px;border-radius:50%;background:#7fb069}
.row{display:flex;align-items:center;gap:9px;margin:0 0 15px}
.row .d{width:9px;height:9px;border-radius:50%}
.row .l{height:9px;border-radius:5px;background:#4a453c}
.ok{margin:6px 0 18px;padding:11px 0;border-radius:10px;background:#28432a;border:1px solid #3d6b3f;color:#a9d49b;text-align:center;font:500 15px/1 Inter,sans-serif}
</style></head><body>
<div class="wrap">
  <div class="top"><div class="logo"><i></i></div><div class="name">amux</div><div class="chip" id="chip"></div></div>
  <div class="main"><h1 id="h"></h1><p class="sub" id="sub"></p></div>
  <div class="foot"><div class="tags" id="tags"></div><div class="url" id="url"></div></div>
</div>
<div class="phone"><div class="screen">
  <div class="bar"><i></i>amux<b></b></div>
  <div class="row"><span class="d" style="background:#7fb069"></span><span class="l" style="width:110px"></span></div>
  <div class="row"><span class="d" style="background:#e0a03c"></span><span class="l" style="width:84px"></span></div>
  <div class="ok">approve &#10003;</div>
  <div class="row"><span class="d" style="background:#7fb069"></span><span class="l" style="width:96px"></span></div>
  <div class="row"><span class="d" style="background:#8a8378"></span><span class="l" style="width:70px"></span></div>
</div></div>
</body></html>"""

FILL = """([chip, head, acc, sub, url, tags]) => {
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
  let size = 72;
  h.style.fontSize = size + 'px';
  while (size > 34 && (main.scrollHeight > main.clientHeight || h.getBoundingClientRect().height > 300)) {
    size -= 2; h.style.fontSize = size + 'px';
  }
  // A headline past three lines gets the card to itself; the subtitle would crowd the footer.
  if (main.scrollHeight > main.clientHeight || h.getBoundingClientRect().height > 230) p.style.display = 'none';
  return size;
}"""


FONTS_CSS = ("https://fonts.googleapis.com/css2?family=Fraunces:opsz,wght@9..144,800"
             "&family=Inter:wght@400;500;700&family=JetBrains+Mono:wght@500;600&display=block")
CACHE = os.path.expanduser("~/.cache/amux-og-fonts.css")


def fonts():
    """Google Fonts CSS with every font inlined as a data URL, cached.

    Fetched with urllib rather than by the page, so rendering needs no network
    from the browser and every card uses the same bytes."""
    if os.path.exists(CACHE):
        return open(CACHE).read()
    import base64, urllib.request
    ua = {"User-Agent": "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 Chrome/120 Safari/537.36"}
    get = lambda u: urllib.request.urlopen(urllib.request.Request(u, headers=ua), timeout=60).read()
    css = get(FONTS_CSS).decode()
    # Latin only: the cards are English, and the other subsets would triple the size.
    blocks = re.findall(r"/\* ([a-z-]+) \*/\s*(@font-face\s*{[^}]*})", css)
    keep = [b for sub, b in blocks if sub == "latin"] or [b for _, b in blocks]
    out = []
    for b in keep:
        u = re.search(r"url\((https://[^)]+)\)", b).group(1)
        data = base64.b64encode(get(u)).decode()
        out.append(b.replace(u, "data:font/woff2;base64," + data))
    css = "\n".join(out)
    os.makedirs(os.path.dirname(CACHE), exist_ok=True)
    open(CACHE, "w").write(css)
    return css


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
# not make (Ethan, 2026-12-07: "fix all preview images across every page").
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
        name = html.unescape(alt.group(1)) if alt else ""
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
            todo.append((f, src, (chip, h, acc, sub, shown, tags), alt, url_path, img, name))
    if check:
        for u in missing:
            print("no own social card:", u)
        print("%d page(s) without their own card" % len(missing))
        return 1 if missing else 0
    if not todo:
        print("every page has its own card")
        return 0
    from playwright.sync_api import sync_playwright
    os.makedirs(OGDIR, exist_ok=True)
    with sync_playwright() as p:
        b = p.chromium.launch(channel="chrome")
        pg = b.new_page(viewport={"width": W, "height": H})
        pg.route("**/*", lambda r: r.abort())
        pg.set_content(TEMPLATE.replace("__FONTS__", fonts()), wait_until="load")
        pg.evaluate("document.fonts.ready.then(() => document.fonts.size)")
        for f, src, fields, alt, url_path, img, name in todo:
            pg.evaluate(FILL, list(fields))
            pg.screenshot(path=os.path.join(OGDIR, name), type="jpeg", quality=86)
            new = patch_head(src, url_path, img, alt)
            if new != src:
                open(f, "w", encoding="utf-8").write(new)
            print("card", url_path)
        b.close()
    print("%d card(s) written to site/og/" % len(todo))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
