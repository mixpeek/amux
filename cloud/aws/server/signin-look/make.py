"""amux's own sign-in look (cloud/desktop/door.py's page) as Cognito's managed login settings. Prints nothing secret."""
import json
A = '#1d4ed8'
def both(l, d): return {"lightMode": l, "darkMode": d}
c = lambda x: x.lstrip('#') + 'ff'
def btn(bg, fg, bd=None):
    v = {"backgroundColor": c(bg), "textColor": c(fg)}
    if bd: v["borderColor"] = c(bd)
    return v
L = dict(page='#f4f5f6', card='#ffffff', line='#dfe2e6', text='#1b1f23', dim='#57606a', field='#ffffff', edge='#8a929b', act=A, on='#ffffff', act2='#1e40af', soft='#e8eefc')
D = dict(page='#1e2125', card='#282b30', line='#4a5059', text='#f1f4f9', dim='#c0c5ce', field='#1e2125', edge='#8a929b', act='#93b4ff', on='#0b1220', act2='#b3caff', soft='#343a44')
quiet = lambda t: {"defaults": btn(t['card'], t['text'], t['edge']), "hover": btn(t['soft'], t['text'], t['act']), "active": btn(t['soft'], t['text'], t['act'])}
main = lambda t: {"defaults": btn(t['act'], t['on']), "hover": btn(t['act2'], t['on']), "active": btn(t['act2'], t['on'])}
S = {
 "categories": {"form": {"displayGraphics": False, "location": {"horizontal": "CENTER", "vertical": "CENTER"}}, "global": {"colorSchemeMode": "DYNAMIC", "spacingDensity": "REGULAR", "pageHeader": {"enabled": False}, "pageFooter": {"enabled": False}}},
 "components": {
  "pageBackground": {"image": {"enabled": False}, **both({"color": c(L['page'])}, {"color": c(D['page'])})},
  "form": {"borderRadius": 16.0, "backgroundImage": {"enabled": False}, "logo": {"enabled": True, "location": "START", "position": "TOP", "formInclusion": "IN"}, **both(*[{"backgroundColor": c(t['card']), "borderColor": c(t['line'])} for t in (L, D)])},
  "pageText": both(*[{"headingColor": c(t['text']), "bodyColor": c(t['text']), "descriptionColor": c(t['dim'])} for t in (L, D)]),
  "primaryButton": both(main(L), main(D)), "secondaryButton": both(quiet(L), quiet(D)), "idpButton": {"standard": both(quiet(L), quiet(D))},
  "favicon": {"enabledTypes": ["SVG"]}, "alert": {"borderRadius": 10.0}},
 "componentClasses": {
  "buttons": {"borderRadius": 10.0}, "dropDown": {"borderRadius": 10.0},
  "input": {"borderRadius": 10.0, **both(*[{"defaults": {"backgroundColor": c(t['field']), "borderColor": c(t['edge'])}, "placeholderColor": c(t['dim'])} for t in (L, D)])},
  "inputLabel": both(*[{"textColor": c(t['text'])} for t in (L, D)]), "inputDescription": both(*[{"textColor": c(t['dim'])} for t in (L, D)]),
  "link": both(*[{"defaults": {"textColor": c(t['act'])}, "hover": {"textColor": c(t['act2'])}} for t in (L, D)]),
  "focusState": both(*[{"borderColor": c(t['act'])} for t in (L, D)]), "divider": both(*[{"borderColor": c(t['line'])} for t in (L, D)]),
  "optionControls": both(*[{"defaults": {"backgroundColor": c(t['field']), "borderColor": c(t['edge'])}, "selected": {"backgroundColor": c(t['act']), "foregroundColor": c(t['on'])}} for t in (L, D)])}}
import os
json.dump(S, open(os.path.join(os.path.dirname(os.path.abspath(__file__)), 'look.json'), 'w'), indent=1)
def lum(h): f = lambda x: x/12.92 if x <= .03928 else ((x+.055)/1.055)**2.4; r = [f(int(h[i:i+2], 16)/255) for i in (1, 3, 5)]; return .2126*r[0]+.7152*r[1]+.0722*r[2]
def con(a, b): a, b = sorted((lum(a), lum(b)), reverse=True); return (a+.05)/(b+.05)
for n, t in (('light', L), ('dark', D)):
    for a, b, need in (('text', 'card', 4.5), ('dim', 'card', 4.5), ('dim', 'field', 4.5), ('on', 'act', 4.5), ('on', 'act2', 4.5), ('act', 'card', 4.5), ('edge', 'field', 3), ('edge', 'card', 3)):
        r = con(t[a], t[b]); 
        if r < need: raise SystemExit(f'{n}: {a} on {b} is {r:.1f}, needs {need}')
