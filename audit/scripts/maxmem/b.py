# scénarios système : AOF, réécriture, réplica, connexions, CONFIG SET, politiques
from h import *
import threading,random
def writers(p,n,secs,sizes=(200,),space=400000,ttl=False):
    st=[0,0,0,0]
    def w(k):
        r=random.Random(k); c=C(p,30); end=time.time()+secs
        try:
            while time.time()<end:
                cm=[]
                for _ in range(300):
                    a=["SET",f"w{r.randrange(space)}","v"*r.choice(sizes)]
                    if ttl: a+=["EX",3600]
                    cm.append(a)
                for x in c.pipe(cm,n=300):
                    st[1 if isinstance(x,Exception) else 0]+=1
        except Exception as e: st[2]+=1; print("client",repr(e)[:80],flush=True)
    t=[threading.Thread(target=w,args=(k,)) for k in range(n)]; [x.start() for x in t]; [x.join() for x in t]; return st[:3]
T={}
def t(f): T[f.__name__]=f; return f
POL=os.environ.get("POL","allkeys-random"); MM=os.environ.get("MM","64mb")
@t
def aof():
    s=S(MM,POL,"aof",RADIXOX_APPENDONLY="yes"); print(writers(s.p,3,6)); s.rep("aof"); 
    print(C(s.p)("BGREWRITEAOF")); print(writers(s.p,3,5)); s.rep("aof+réécriture"); s.stop()
@t
def save():
    s=S(MM,POL,"sv"); print(writers(s.p,3,3)); s.rep("avant"); c=C(s.p)
    for i in range(3): print(str(c("BGSAVE"))[:80]); print(writers(s.p,3,2))
    s.rep("bgsave"); print("SAVE",str(c("SAVE"))[:80]); s.rep("save"); s.stop()
@t
def repl():
    r=S("",POL,"rp"); s=S(MM,POL,"pr",RADIXOX_REPLICATE=f"127.0.0.1:{r.p}",RADIXOX_REPL_BACKLOG_MB=4,RADIXOX_REPL_ONLINE_LAG_MB=2)
    print(writers(s.p,3,5)); s.rep("1 réplica branché"); 
    r2=S("",POL,"rp2"); print(str(C(r2.p)("REPLICAOF","127.0.0.1",s.p))[:60]); print(writers(s.p,3,5)); s.rep("synchro en charge")
    time.sleep(1.5); print("tailles",C(s.p)("DBSIZE"),C(r.p)("DBSIZE"),C(r2.p)("DBSIZE")); [x.stop() for x in (s,r,r2)]
@t
def conns():
    s=S(MM,POL,"cn"); print(writers(s.p,2,3)); s.rep("plein"); cs=[]; ok=ko=0
    for i in range(600):
        try:
            x=C(s.p,3); x.s.sendall(x.enc(["SET",f"cc{i}","z"*3000])); r=x.rd(); ok+=r==b"OK"; ko+=r!=b"OK"; cs.append(x)
        except Exception as e: ko+=1
    print("ok",ok,"refus",ko); print(writers(s.p,1,1)); s.rep("connexions"); s.stop()
@t
def cfg():
    s=S("256mb",POL,"cf"); print(writers(s.p,3,4,space=900000)); s.rep("256"); c=C(s.p); n=c("DBSIZE"); t0=time.time(); print(c("CONFIG","SET","maxmemory","64mb"))
    m=0
    for _ in range(400):
        a=time.time(); c("PING"); m=max(m,time.time()-a); i=s.info()
        if int(i["mem_charged_bytes"])<64<<20: break
        time.sleep(.01)
    print("descendu en %.2fs, PING max %.1f ms"%(time.time()-t0,m*1e3),n,c("DBSIZE")); print("cur",s.rdcg("memory.current")); print(writers(s.p,3,3)); print("cur",s.rdcg("memory.current"),"over",int(s.info()["maxmemory_cap_over_max"])>>20); s.stop()
@t
def mixed():
    s=S(MM,POL,"mx"); print(writers(s.p,4,8,sizes=(10,100,300,1000,3000,15000,40000),ttl="volatile" in POL)); s.rep("mixte "+POL); s.stop()
def stat(s):
    d=dict(l.split() for l in open(s.cg+"/memory.stat")); i=s.info()
    print({k:round(int(d[k])/2**20,2) for k in ("anon","file","kernel","pagetables","sock","slab")},"charged",int(i["mem_charged_bytes"])>>20,"rss",int(i["mem_rss_bytes"])>>20,"limit",int(i["maxmemory_data_limit"])>>20,flush=True)
@t
def giga():
    for mm in ("256mb","1gb"):
        s=S(mm.replace("1gb","1024mb"),"noeviction","gg"); stat(s); c=C(s.p,60); k=0
        while True:
            r=c.pipe([("SET",f"{k+i:012d}","v"*4000) for i in range(1000)],n=1000); k+=1000
            if E(r)>500: break
        stat(s); s.rep(mm); s.stop()
if __name__=="__main__":
    for n in sys.argv[1:]:
        print("---",n,POL,flush=True)
        try: T[n]()
        except Exception as e: print("EXC",repr(e)[:200],flush=True)
