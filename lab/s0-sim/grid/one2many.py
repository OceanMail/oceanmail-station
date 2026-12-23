# SPDX-License-Identifier: AGPL-3.0-only
# S0 SIMULATOR ONLY: can several Mercury stations hear one unaddressed transmission, and an addressed session?
import sys,os,socket,threading,time,json
sys.path.insert(0,os.path.join(os.path.dirname(os.path.abspath(__file__)),'..'))
import s0lib
prof,slot,seed=sys.argv[1],int(sys.argv[2]),int(sys.argv[3])
N=["A","B","C","D"]; L=[(a,b) for i,a in enumerate(N) for b in N[i+1:]]
rd=os.environ.get('GRID_OUT','/tmp/grid')+"/run-%s-%d"%(prof,seed)
lab=s0lib.Lab(rd,N,L,prof,seed,slot=slot); lab.start()
t0=time.time(); ev=[]
def rec(n,k,x): ev.append((round(time.time()-t0,1),n,k,x)); print(prof,seed,*ev[-1],flush=True)
ctl={};bc={};data={}
def rd_ctl(n,s):
    b=b""
    while True:
        try: d=s.recv(4096)
        except OSError: return
        if not d: return
        b+=d.replace(b"\n",b"\r")
        while b"\r" in b:
            l,b=b.split(b"\r",1); l=l.decode(errors="replace")
            if l and not l.startswith(("IAMALIVE","BUFFER","SN ","BITRATE","PTT","OK","BUSY")): rec(n,"ctl",l)
def rd_bc(n,s):
    b=b""
    while True:
        try: d=s.recv(4096)
        except OSError: return
        if not d: return
        b+=d
        while b.count(b"\xc0")>=2:
            i=b.index(b"\xc0"); j=b.index(b"\xc0",i+1); f=b[i+1:j]; b=b[j:] if j==i+1 else b[j+1:]
            f=f.replace(b"\xdb\xdc",b"\xc0").replace(b"\xdb\xdd",b"\xdb")
            if f: rec(n,"broadcast",(f[0],f[1:].rstrip(b"\0")))
def rd_data(n,s):
    while True:
        try: d=s.recv(4096)
        except OSError: return
        if not d: return
        rec(n,"session-data",d[:60])
for n in N:
    p=lab.ports[n]["mercury"]
    for dct,port,fn in ((ctl,p,rd_ctl),(data,p+1,rd_data),(bc,p+5,rd_bc)):
        s=socket.create_connection(("127.0.0.1",port)); dct[n]=s; threading.Thread(target=fn,args=(n,s),daemon=True).start()
def c(n,x): ctl[n].sendall((x+"\r").encode()); time.sleep(.1)
for n in N: c(n,"MYCALL ST%s"%n); c(n,"LISTEN ON"); c(n,"BEACONMODE 11")
c("D","MONITOR ON"); time.sleep(3)
def kiss(n,cmd,p): bc[n].sendall(b"\xc0"+bytes([cmd])+p.replace(b"\xdb",b"\xdb\xdd").replace(b"\xc0",b"\xdb\xdc")+b"\xc0")
def phase(name,quiet=5):
    rec("-","PHASE",name)
def settle():
    time.sleep(3); lab.wait_quiet(4,90); time.sleep(1)
a0=lab.stats()["airtime_s"]["A"]
def air():
    global a0
    a=lab.stats()["airtime_s"]["A"]; rec("A","airtime_s",round(a-a0,1)); a0=a
phase("1 CQ, addressed to nobody"); c("A","CQFRAME STA 2300"); settle(); air()
phase("2 broadcast message, listen mode"); kiss("A",2,b"EMERG MOB 55.34N 131.64W"); settle(); air()
phase("3 station message on MFSK"); kiss("A",3,b"\xe0"+b"EMERG BOAT STA PERSON OVERBOARD 55.3422N 131.6461W 1912Z KT6"); settle(); air()
phase("4 addressed session A->B"); data["A"].sendall(b""); c("A","CONNECT STA STB")
for _ in range(60):
    if any(e[1]=="A" and str(e[3]).startswith("CONNECTED") for e in ev): break
    time.sleep(1)
data["A"].sendall(b"SESSION-PAYLOAD-EMERGENCY-FOR-B "*4)
for _ in range(60):
    if any(e[1]=="B" and e[2]=="session-data" for e in ev): break
    time.sleep(1)
time.sleep(6); c("A","DISCONNECT"); time.sleep(12); air()
rec("-","sim",{k:lab.stats()[k] for k in("late_blocks","max_late_ms","virtual_s")})
json.dump([list(map(str,e)) for e in ev],open(rd+".json","w")); lab.stop()
