# SPDX-License-Identifier: AGPL-3.0-only
# S0 SIMULATOR ONLY. Five stations: S (sender), D (destination), R1 R2 (reach both), R3 (hears S, cannot reach D, wrongly
# believes it can, so it goes first). Relay election by waiting + carrier sense, over Mercury one-to-many station frames.
# rule A: a relay cancels when it hears another relay forward.  rule B: it only holds, and cancels on evidence of receipt.
import sys,os,socket,threading,time,json,random
sys.path.insert(0,os.path.join(os.path.dirname(os.path.abspath(__file__)),'..'))
import s0lib
rule,topo,prof,seed,slot=sys.argv[1],sys.argv[2],sys.argv[3],int(sys.argv[4]),int(sys.argv[5])
LIMIT=float(os.environ.get("LIMIT","110"))
N=["S","R1","R2","R3","D"]
L=[("S","R1"),("S","R2"),("S","R3"),("R1","D"),("R2","D")]
if topo=="hear": L+=[("R1","R2"),("R2","R3"),("R1","R3")]     # relays hear each other
else: L+=[("R1","R3")]                                          # hidden: R1-R2 and R2-R3 deaf to each other
tag="%s-%s-%s-%d"%(rule,topo,prof,seed); rd=os.environ.get('GRID_OUT','/tmp/grid')+"/r5-"+tag
lab=s0lib.Lab(rd,N,L,prof,seed*100,slot=slot); lab.start()
rng=random.Random(seed); ev=[]; t0=time.time(); lk=threading.Lock()
SLOT=4.8   # one DATAC3 frame (3.8 s) plus turnaround: a station can hear slot n before it commits to slot n+1
def slot_wait(lo,hi): return .5+SLOT*rng.randint(lo,hi)+rng.uniform(0,.4)
def now(): return time.time()-t0
def rec(n,k,x=""):
    with lk: ev.append((round(now(),1),n,k,x))
class Node:
    def __init__(s,n):
        s.n=n; p=lab.ports[n]["mercury"]; s.timer=None; s.job=None; s.fwd=False; s.done=False; s.rc=False; s.got=False; s.l=threading.RLock()
        s.c=socket.create_connection(("127.0.0.1",p)); s.b=socket.create_connection(("127.0.0.1",p+5))
        for x in ("MYCALL ST%s"%n,"LISTEN ON","BEACONMODE 1"): s.c.sendall((x+"\r").encode()); time.sleep(.05)
        threading.Thread(target=s.drain,daemon=True).start(); threading.Thread(target=s.rx,daemon=True).start()
    def drain(s):
        try:
            while s.c.recv(4096): pass
        except OSError: pass
    def tx(s,m):
        rec(s.n,"TX",m); s.b.sendall(b"\xc0\x03\xe0"+m.encode()+b"\xc0")
    def rx(s):
        b=b""
        while True:
            try: d=s.b.recv(4096)
            except OSError: return
            if not d: return
            b+=d
            while b.count(b"\xc0")>=2:
                i=b.index(b"\xc0"); j=b.index(b"\xc0",i+1); f=b[i+1:j]; b=b[j:] if j==i+1 else b[j+1:]
                if len(f)>2: 
                    m=f[2:].rstrip(b"\0").decode(errors="replace"); rec(s.n,"RX",m)
                    with s.l: s.on(m.split("|"))
    def arm(s,dt,job,fn):
        if s.timer: s.timer.cancel()
        s.job=job; s.timer=threading.Timer(dt,s.fire,(fn,)); s.timer.start()
    def fire(s,fn):
        with s.l: s.job=None; fn()
    def cancel(s,why):
        if s.job: rec(s.n,"CANCEL",s.job+" because "+why)
        if s.timer: s.timer.cancel()
        s.job=None
    def on(s,m):
        k,src=m[0],m[1]
        if s.n=="D":
            if k=="EMERG":
                first=not s.got; s.got=True
                if first: rec("D","DELIVERED","via "+src)
                s.arm(0.8,"receipt",lambda:s.tx("RCPT|D"))
        elif s.n=="S":
            if k=="RCPT" and s.done and not s.job: s.arm(.8,"done again",lambda:s.tx("DONE|S"))
            if k=="RCPT" and not s.done:
                s.done=True; rec("S","KNOWS","via "+src); s.arm(0.8,"done",lambda:s.tx("DONE|S"))
        else:
            if k=="DONE": s.done=True; s.cancel("sender said done"); return
            if s.done: return
            if k=="RCPT":
                s.rc_seen=True
                if s.job=="forward": s.cancel("receipt heard")
                if src!="D": s.cancel("another relay passed the receipt on"); s.rc=True
                elif not s.rc: s.rc=True; s.arm(slot_wait(0,2),"pass receipt on",s.passon)
            elif k=="EMERG" and not s.rc:
                if src=="S" and not s.fwd and not s.job:
                    w=slot_wait(0,0) if s.n=="R3" else slot_wait(1,4)
                    s.arm(w,"forward",s.forward)
                elif src!="S" and not s.fwd and s.job=="forward":
                    if rule=="A": s.cancel("heard %s forward"%src)
                    else:
                        w=slot_wait(2,5); rec(s.n,"HOLD","heard %s forward, wait %.0fs for receipt"%(src,w)); s.arm(w,"forward",s.forward)
    def passon(s,k=1):
        s.tx("RCPT|"+s.n)                      # until the sender says DONE, at most 4 times
        if k<4: s.arm(4+slot_wait(2,5),"repeat receipt",lambda:s.passon(k+1))
    def forward(s,k=1):
        s.fwd=True; s.tx("EMERG|"+s.n+"|PERSON OVERBOARD 55.3422N 131.6461W 1912Z")
        if rule=="B" and k<3: s.arm(4+slot_wait(2,6),"forward",lambda:s.forward(k+1))   # no receipt yet: try again
X={n:Node(n) for n in N}; time.sleep(3); t0=time.time(); del ev[:]
X["S"].tx("EMERG|S|PERSON OVERBOARD 55.3422N 131.6461W 1912Z")
while now()<LIMIT:
    time.sleep(1)
    if X["S"].done and now()>next(e[0] for e in ev if e[1]=="S" and e[2]=="KNOWS")+16: break
st=lab.stats(); dl=[e for e in ev if e[2]=="DELIVERED"]; kn=[e for e in ev if e[2]=="KNOWS"]
r=dict(tag=tag,delivered_s=dl[0][0] if dl else None,via=dl[0][3] if dl else None,sender_knows_s=kn[0][0] if kn else None,
 forwards=[e[1] for e in ev if e[2]=="TX" and e[3].startswith("EMERG") and e[1]!="S"],tx=sum(e[2]=="TX" for e in ev),
 airtime=round(sum(st["airtime_s"].values()),1),late=st["late_blocks"])
json.dump(dict(r,events=ev),open(rd+".json","w"),indent=0); print(json.dumps(r),flush=True)
for x in X.values(): x.cancel("end")
lab.stop(); os._exit(0)
