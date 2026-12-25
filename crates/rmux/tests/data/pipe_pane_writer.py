import os,re,select,sys,time
LOG=sys.argv[1]; MAXB=int(sys.argv[2]); RAW=sys.argv[3]=='1'; FLUSH=int(sys.argv[4])/1000.0
CSI=re.compile(rb'\x1b\[[0-9;?]*([a-zA-Z])')
def csi(m):
    f=m.group(1)
    if f in b'GCHfd': return b' '
    if f in b'ABEF': return b'\n'
    return b''
OTHER=re.compile(rb'\x1b\]8;[^\x1b]*\x1b\\|\x1b\][^\x07]*\x07|\x1b\][^\x1b]*\x1b\\|\x1b[()][A-Z0-9]|\x1b[\x20-\x2f]*[\x40-\x7e]')
CTL=re.compile(rb'[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]')
PAD=re.compile(rb'(?<=\S)[ \t]{2,}')
fh=open(LOG,'ab',0)
def rot():
    global fh
    if MAXB<=0: return
    try: n=os.fstat(fh.fileno()).st_size
    except OSError: return
    if n<MAXB: return
    try:
        fh.close(); os.replace(LOG,LOG+'.1')
    except OSError: pass
    fh=open(LOG,'ab',0)
    fh.write(b'=== amux log rotated '+time.strftime('%Y-%m-%dT%H:%M:%S').encode()+b' ('+str(n).encode()+b' bytes rolled to .1) ===\n')
prev=None
def emit(seg,redraw):
    global prev
    s=seg
    if RAW:
        try: fh.write(s+b'\n')
        except OSError: return
        rot(); return
    s=PAD.sub(b' ',CTL.sub(b'',OTHER.sub(b'',CSI.sub(csi,s))))
    parts=s.split(b'\n')
    for i,p in enumerate(parts):
        p=p.rstrip()
        if not p.strip(): continue
        if (redraw or i<len(parts)-1) and p==prev: continue
        prev=p
        try: fh.write(p+b'\n')
        except OSError: return
        rot()
if RAW:
    while True:
        c=os.read(0,65536)
        if not c: break
        try: fh.write(c)
        except OSError: break
        rot()
    sys.exit(0)
buf=b''; last_rx=time.monotonic(); held=None; HARD=1<<20
while True:
    r,_,_=select.select([0],[],[],0.25)
    eof=False
    if r:
        c=os.read(0,65536)
        if c: buf+=c; last_rx=time.monotonic()
        else: eof=True
    while buf:
        j=buf.find(b'\n'); k=buf.find(b'\r')
        if j<0 and k<0: break
        if k>=0 and (j<0 or k<j):
            if k==len(buf)-1 and not eof: break
            if buf[k+1:k+2]==b'\n': emit(buf[:k],False); buf=buf[k+2:]
            else: emit(buf[:k],True); buf=buf[k+1:]
        else: emit(buf[:j],False); buf=buf[j+1:]
        held=None
    now=time.monotonic()
    held=(held or now) if buf else None
    if buf:
        if len(buf)>HARD or eof or now-last_rx>=FLUSH:
            emit(buf,True); buf=b''; held=None
        elif now-held>=FLUSH*4:
            i=max(buf.rfind(b' '),buf.rfind(b'\t'))
            if i>=0: emit(buf[:i+1],True); buf=buf[i+1:]; held=now
    if eof: break
if buf: emit(buf,True)
