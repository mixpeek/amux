"""amux's own sign-in look, as Cognito's managed login settings and pictures. Prints nothing secret.

    make.py      writes look.json, logo-light.svg, logo-dark.svg and favicon.svg beside itself

Every color and corner is read from the dashboard's own stylesheet, so the page before the dashboard and the dashboard
cannot drift apart (test_aws.py runs this and compares). What Cognito does not let anybody change is its page's font and
its movement: the mark above the form carries both, with the dashboard's Inter and the sweep of its loader.
"""
import json, os, re
HERE = os.path.dirname(os.path.abspath(__file__))
CSS = os.path.join(HERE, "..", "..", "..", "..", "crates", "amux-dashboard", "static", "app.css")


def tokens(css, block):
    """The first `block { ... }` of the design tokens, names to values."""
    body = css[css.index(block) + len(block):]
    return dict(re.findall(r"--([a-z0-9-]+):\s*([^;]+);", re.sub(r"/\*.*?\*/", "", body[:body.index("\n  }")], flags=re.S)))


def theme(t):
    mix = lambda a, b, k: "#" + "".join("%02x" % round(int(a[i:i + 2], 16) * k + int(b[i:i + 2], 16) * (1 - k)) for i in (1, 3, 5))
    return dict(page=t["bg"], card=t["card"], line=t["border"], text=t["text"], dim=t["dim"], act=t["accent"], on=t["on-accent"], bad=t["red"],
                field=t["bg"], act2=mix(t["accent"], t["text"], .88), soft=mix(t["accent"], t["card"], .10),
                edge=mix(t["dim"], t["border"], .55))   # an empty field has to be found: 3 to 1 on both sides of its line


css = open(CSS, encoding="utf-8").read()
root, light = tokens(css, "  :root {"), tokens(css, "  body.light {")
def corner(name):   # what the dashboard calls it, followed to the size it stands for today
    v = root["radius-" + name]
    while v.startswith("var(--"):
        v = root[v[6:-1]]
    return float(v.rstrip("px"))
CONTROL, DIALOG = corner("control"), corner("dialog")
D, L = theme(root), theme({**root, **light})

both = lambda f: {"lightMode": f(L), "darkMode": f(D)}
c = lambda x: x.lstrip("#") + "ff"
def btn(bg, fg, bd=None): return {"backgroundColor": c(bg), "textColor": c(fg), **({"borderColor": c(bd)} if bd else {})}
quiet = lambda t: {"defaults": btn(t["card"], t["text"], t["line"]), "hover": btn(t["soft"], t["text"], t["act"]), "active": btn(t["soft"], t["text"], t["act"])}
main = lambda t: {"defaults": btn(t["act"], t["on"]), "hover": btn(t["act2"], t["on"]), "active": btn(t["act2"], t["on"])}
S = {
 "categories": {"form": {"displayGraphics": False, "location": {"horizontal": "CENTER", "vertical": "CENTER"}},
                "global": {"colorSchemeMode": "DYNAMIC", "spacingDensity": "REGULAR", "pageHeader": {"enabled": False}, "pageFooter": {"enabled": False}}},
 "components": {
  "pageBackground": {"image": {"enabled": False}, **both(lambda t: {"color": c(t["page"])})},
  "form": {"borderRadius": DIALOG, "backgroundImage": {"enabled": False}, "logo": {"enabled": True, "location": "START", "position": "TOP", "formInclusion": "IN"},
           **both(lambda t: {"backgroundColor": c(t["card"]), "borderColor": c(t["line"])})},
  "pageText": both(lambda t: {"headingColor": c(t["text"]), "bodyColor": c(t["text"]), "descriptionColor": c(t["dim"])}),
  "primaryButton": both(main), "secondaryButton": both(quiet), "idpButton": {"standard": both(quiet)},
  "favicon": {"enabledTypes": ["SVG"]}, "alert": {"borderRadius": CONTROL, **both(lambda t: {"error": {"backgroundColor": c(t["card"]), "borderColor": c(t["bad"])}})}},
 "componentClasses": {
  "buttons": {"borderRadius": CONTROL}, "dropDown": {"borderRadius": CONTROL},
  "input": {"borderRadius": CONTROL, **both(lambda t: {"defaults": {"backgroundColor": c(t["field"]), "borderColor": c(t["edge"])}, "placeholderColor": c(t["dim"])})},
  "inputLabel": both(lambda t: {"textColor": c(t["text"])}), "inputDescription": both(lambda t: {"textColor": c(t["dim"])}),
  "link": both(lambda t: {"defaults": {"textColor": c(t["act"])}, "hover": {"textColor": c(t["act2"])}}),
  "focusState": both(lambda t: {"borderColor": c(t["act"])}), "divider": both(lambda t: {"borderColor": c(t["line"])}),
  "optionControls": both(lambda t: {"defaults": {"backgroundColor": c(t["field"]), "borderColor": c(t["edge"])}, "selected": {"backgroundColor": c(t["act"]), "foregroundColor": c(t["on"])}})}}


def lum(h): f = lambda x: x / 12.92 if x <= .03928 else ((x + .055) / 1.055) ** 2.4; r = [f(int(h[i:i + 2], 16) / 255) for i in (1, 3, 5)]; return .2126 * r[0] + .7152 * r[1] + .0722 * r[2]
def con(a, b): a, b = sorted((lum(a), lum(b)), reverse=True); return (a + .05) / (b + .05)
for n, t in (("light", L), ("dark", D)):
    for a, b, need in (("text", "card", 4.5), ("dim", "card", 4.5), ("dim", "field", 4.5), ("on", "act", 4.5), ("on", "act2", 4.5), ("act", "card", 4.5), ("bad", "card", 4.5), ("edge", "field", 3), ("edge", "card", 3)):
        if con(t[a], t[b]) < need: raise SystemExit(f"{n}: {a} on {b} is {con(t[a], t[b]):.1f}, needs {need}")

# "amux" in the dashboard's Inter, as outlines: a picture cannot load a font. (crates/amux-dashboard/static/vendor/fonts/inter.woff2, weight 650)
WORD = "M125.5 53.7Q122.3 53.7 119.7 52.5Q117.1 51.4 115.7 49.1Q114.2 46.9 114.2 43.5Q114.2 40.7 115.2 38.8Q116.3 36.9 118.1 35.7Q119.9 34.6 122.2 34Q124.5 33.4 127 33.2Q130 32.9 131.8 32.6Q133.6 32.4 134.4 31.8Q135.3 31.3 135.3 30.1V30Q135.3 28.4 134.7 27.4Q134 26.3 132.8 25.7Q131.5 25.1 129.7 25.1Q127.8 25.1 126.5 25.7Q125.1 26.3 124.2 27.2Q123.4 28.1 123 29.2L115.1 27.8Q116.1 24.8 118.1 22.8Q120.2 20.8 123.2 19.8Q126.1 18.7 129.7 18.7Q132.2 18.7 134.7 19.3Q137.3 19.9 139.3 21.3Q141.3 22.6 142.6 24.9Q143.8 27.1 143.8 30.3V53H135.7V48.3H135.4Q134.6 49.8 133.3 51Q131.9 52.3 130 53Q128.1 53.7 125.5 53.7ZM127.8 47.6Q130.1 47.6 131.8 46.7Q133.5 45.8 134.4 44.2Q135.4 42.7 135.4 40.9V37Q135 37.3 134.1 37.6Q133.2 37.9 132.2 38.1Q131.1 38.3 130.1 38.4Q129 38.6 128.3 38.7Q126.5 38.9 125.2 39.4Q123.9 40 123.1 40.9Q122.3 41.9 122.3 43.3Q122.3 44.7 123 45.7Q123.8 46.6 125 47.1Q126.2 47.6 127.8 47.6ZM150.6 53V19.2H158.5L158.9 27.4H158.3Q159 24.4 160.6 22.4Q162.1 20.5 164.1 19.6Q166.2 18.6 168.4 18.6Q172.1 18.6 174.3 20.9Q176.6 23.3 177.6 27.9H176.6Q177.3 24.8 179 22.7Q180.7 20.6 183 19.6Q185.4 18.6 188 18.6Q191.1 18.6 193.5 20Q195.9 21.3 197.3 23.9Q198.8 26.4 198.8 30.2V53H190.3V31.6Q190.3 28.6 188.6 27.2Q187 25.8 184.7 25.8Q182.9 25.8 181.5 26.6Q180.2 27.3 179.5 28.7Q178.8 30.1 178.8 32V53H170.6V31.3Q170.6 28.8 169 27.3Q167.5 25.8 165.1 25.8Q163.4 25.8 162 26.5Q160.7 27.3 159.9 28.8Q159.1 30.2 159.1 32.4V53ZM217.2 53.4Q213.7 53.4 211.1 51.9Q208.5 50.4 207 47.5Q205.6 44.7 205.6 40.7V19.2H214.1V39.3Q214.1 42.6 215.8 44.4Q217.5 46.3 220.5 46.3Q222.5 46.3 224 45.4Q225.6 44.5 226.5 42.9Q227.3 41.2 227.3 38.9V19.2H235.8V53H227.8L227.7 44.6H228.3Q226.9 48.9 224.1 51.2Q221.4 53.4 217.2 53.4ZM240.1 53 253.2 32.3 253.2 38.9 240.7 19.2H249.9L253.2 24.7Q254.7 27.3 255.9 29.8Q257 32.3 258.2 34.7H254.9Q256.2 32.3 257.3 29.8Q258.4 27.3 260 24.7L263.3 19.2H272.4L259.7 39V32.6L272.9 53H263.7L259.8 46.4Q258.2 43.8 257.1 41.4Q255.9 38.9 254.6 36.6H258Q256.8 38.9 255.7 41.4Q254.6 43.8 253.1 46.4L249.1 53Z"
# The sweep of the dashboard's loader (app.css, amux-loader), twice while the page settles, and then it rests.
MOVE = """<style>g.d rect{animation:s 2s cubic-bezier(.65,0,.35,1) 2 both}g.d g:nth-child(2) rect{animation-delay:.2s}g.d g:nth-child(3) rect{animation-delay:.4s}.w{animation:i .3s ease-out both}
@keyframes s{0%{transform:translateX(-11px)}25%,60%{transform:none}80%{transform:translateX(11px)}80.01%{transform:translateX(-11px)}100%{transform:none}}@keyframes i{from{opacity:0}}
@media (prefers-reduced-motion:reduce){g.d rect,.w{animation:none}}</style>"""
MARK = '<rect x="-22" y="-22" width="108" height="108" rx="24" fill="#212121"/><path mask="url(#a)" d="M32 9 L11 55 M32 9 L53 55" stroke="#EEEEEE" stroke-width="7" stroke-linecap="round" stroke-linejoin="round" fill="none"/>'
MASK = '<mask id="a"><rect width="64" height="64" fill="#fff"/><rect x="9.5" y="34" width="45" height="12" rx="6" fill="#000"/></mask>'
AT = ("12", "26.5", "41")
dash = lambda x, clip="": f'<rect x="{x}" y="36.5" width="11" height="7" rx="3.5" fill="#14FFEC"{clip}/>'
clips = "".join(f'<clipPath id="c{i}">{dash(x)}</clipPath>' for i, x in enumerate(AT))
moving = '<g class="d">' + "".join(f'<g clip-path="url(#c{i})">{dash(x)}</g>' for i, x in enumerate(AT)) + "</g>"
faint = "".join(dash(x, ' opacity=".22"') for x in AT)


def files():
    out = {"look.json": json.dumps(S, indent=1), "favicon.svg": f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="-22 -22 108 108"><defs>{MASK}</defs>{MARK}{"".join(map(dash, AT))}</svg>'}
    for n, t in (("light", L), ("dark", D)):
        out[f"logo-{n}.svg"] = (f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="-22 -22 400 108" width="148" height="40"><title>amux</title>{MOVE}<defs>{MASK}{clips}</defs>'
                                f'{MARK}{faint}{moving}<path class="w" fill="{t["text"]}" d="{WORD}"/></svg>')
    return out


if __name__ == "__main__":
    for name, text in files().items():
        with open(os.path.join(HERE, name), "w") as f:
            f.write(text)
