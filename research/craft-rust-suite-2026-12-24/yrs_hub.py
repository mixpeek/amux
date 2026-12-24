import sys,base64
from pycrdt import Doc
d=Doc()
for l in sys.stdin:
    c,_,b=l.rstrip("\n").partition(" "); raw=base64.b64decode(b)
    try:
        if c=="u": d.apply_update(raw); r="ok"
        else: r=base64.b64encode(d.get_update(raw) if raw else d.get_update()).decode()
    except Exception as e: r="ERR "+repr(e)
    print(r,flush=True)
