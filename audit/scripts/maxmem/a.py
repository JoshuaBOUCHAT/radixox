from h import *
import sys
T={}
def t(f): T[f.__name__]=f; return f
def fillup(c,n=200000,sz=200,pre="f"):
    k=0
    for b in range(0,n,1000):
        r=c.pipe([("SET",f"{pre}{b+i}","v"*sz) for i in range(1000)],n=1000)
        k+=1000-E(r)
        if E(r)>500: break
    return k
@t
def setrange(s,c): print(str(c("SETRANGE","k",200_000_000,"x"))[:80])
@t
def setrange_many(s,c): print([str(c("SETRANGE",f"k{i}",5_000_000,"x"))[:30] for i in range(40)][-3:])
@t
def append(s,c):
    print(c("SET","a","x"*(12<<20)))
    print([str(c("APPEND","a","y"))[:40] for i in range(3)])
@t
def append_grow(s,c):
    r=[c("APPEND","a","y"*(1<<20)) for i in range(60)]; print(E(r),str(r[-1])[:50])
@t
def getrange_conns(s,c):
    print(c("SET","a","x"*(8<<20))); cs=[C(s.p) for _ in range(12)]
    for x in cs: x.s.sendall(x.enc(("GETRANGE","a",0,-1)))
    print([str(x.rd(True))[:40] for x in cs])
@t
def setbit(s,c):
    r=c.pipe([("SETBIT","b",i*5003,1) for i in range(400000)],n=1000); print("err",E(r))
@t
def setbit0_keys(s,c):
    fillup(c); s.rep(" plein")
    r=c.pipe([("SETBIT",f"zb{i}",i,0) for i in range(300000)],n=1000); print("err",E(r))
@t
def bitop(s,c):
    print(E(c.pipe([("SETBIT","b",i*300000,1) for i in range(14000)],n=1000)))
    s.rep(" avant")
    print(str(c("BITOP","NOT","d","b"))[:80]); s.rep(" apres NOT")
@t
def bitop_or(s,c):
    print(E(c.pipe([("SETBIT","b",i*400,1) for i in range(700000)],n=1000)))
    s.rep(" avant")
    print([str(c("BITOP","OR",f"d{i}","b"))[:60] for i in range(12)])
@t
def zunionstore(s,c):
    r=[c("ZADD","z",*sum([(i*100+j,f"{i*100+j:06d}"+"m"*1500) for j in range(100)],())) for i in range(150)]
    print(E(r)); s.rep(" avant")
    print([str(c("ZUNIONSTORE",f"d{i}",1,"z"))[:60] for i in range(4)])
@t
def zunionstore_set(s,c):
    r=[c("SADD","z",*[f"{i*100+j:06d}"+"m"*100 for j in range(100)]) for i in range(1200)]
    print(E(r)); s.rep(" avant")
    print([str(c("ZUNIONSTORE",f"d{i}",1,"z"))[:60] for i in range(4)])
@t
def zunion(s,c):
    r=[c("ZADD","z",*sum([(i*100+j,f"{i*100+j:06d}"+"m"*100) for j in range(100)],())) for i in range(1000)]
    print(E(r)); s.rep(" avant")
    print(str(len(c("ZUNION",1,"z",skip=True))))
@t
def mget(s,c):
    print(c("SET","a","x"*15000)); print(len(c("MGET",*["a"]*10000,skip=True)))
@t
def hmget(s,c):
    print(c("HSET","a","f","x"*15000)); print(len(c("HMGET","a",*["f"]*10000,skip=True)))
def coll(c,cmd,sz=100,n=1500):
    r=[c(cmd,"z",*[f"{i*100+j:06d}"+"m"*sz for j in range(100)]) for i in range(n)]; return E(r)
@t
def srandmember(s,c):
    print(coll(c,"SADD",n=10)); r=c("SRANDMEMBER","z",-2_000_000,skip=True); print(str(r)[:60] if isinstance(r,Exception) else len(r))
@t
def spop(s,c):
    print(coll(c,"SADD")); s.rep(" avant"); print(len(c("SPOP","z",1000000,skip=True)))
@t
def lpop(s,c):
    print(coll(c,"RPUSH")); s.rep(" avant"); print(len(c("LPOP","z",1000000,skip=True)))
@t
def scan(s,c):
    print(fillup(c,sz=1)); s.rep(" avant"); print(len(c("SCAN",0,"COUNT",100000000,skip=True)[1]))
@t
def sscan(s,c):
    print(coll(c,"SADD")); s.rep(" avant"); print(len(c("SSCAN","z",0,"COUNT",100000000,skip=True)[1]))
@t
def hscan(s,c):
    print(E([c("HSET","z",*sum([(f"{i*100+j:06d}","m"*100) for j in range(100)],())) for i in range(1500)])); s.rep(" avant"); print(len(c("HSCAN","z",0,"COUNT",100000000,skip=True)[1]))
@t
def expire(s,c):
    k=fillup(c); s.rep(" plein"); r=c.pipe([("EXPIRE",f"f{i}",1000) for i in range(k)],n=1000); print(k,E(r))
@t
def rename(s,c):
    k=fillup(c); s.rep(" plein"); r=c.pipe([("RENAME",f"f{i}",f"{i:06d}"+"r"*4000) for i in range(min(k,40000))],n=50); print(k,E(r))
@t
def subscribe(s,c):
    fillup(c); s.rep(" plein"); x=C(s.p)
    for b in range(300):
        x.s.sendall(x.enc(["SUBSCRIBE"]+[f"{b*1000+i:07d}"+"c"*200 for i in range(1000)]))
        for i in range(1000): x.rd()
    s.x=x
@t
def lmove(s,c):
    print(E([c("RPUSH","l",*["e"*1000]*100) for i in range(250)])); s.rep(" plein")
    r=c.pipe([("LMOVE","l",f"d{i}","LEFT","RIGHT") for i in range(20000)],n=500); print(E(r))
@t
def smove(s,c):
    print(E([c("SADD","l",*[f"{i*100+j:08d}" for j in range(100)]) for i in range(4000)])); s.rep(" plein")
    r=c.pipe([("SMOVE","l",f"d{i}",f"{i:08d}") for i in range(100000)],n=500); print(E(r))
@t
def incr(s,c):
    r=c.pipe([("INCR",f"some:long:prefix:{i*7919}") for i in range(600000)],n=1000); print(E(r))
@t
def hset_small(s,c):
    r=c.pipe([("HSET",f"h{i}","f",i) for i in range(400000)],n=1000); print(E(r))
@t
def zadd_small(s,c):
    r=c.pipe([("ZADD",f"h{i}",1,i) for i in range(400000)],n=1000); print(E(r))
@t
def lpush_small(s,c):
    r=c.pipe([("LPUSH",f"h{i}",i) for i in range(400000)],n=1000); print(E(r))
@t
def mset_big(s,c):
    r=[c("MSET",*sum([(f"m{b}:{i}","v"*50) for i in range(5000)],())) for b in range(100)]; print(E(r))
@t
def lrange_conns(s,c):
    print(E([c("RPUSH","l",*["e"*15000]*100) for i in range(20)])); s.rep(" avant")
    cs=[C(s.p) for _ in range(20)]
    for x in cs: x.s.sendall(x.enc(("LRANGE","l",0,250)))
    print([len(x.rd(True)) for x in cs])
@t
def echo(s,c):
    cs=[C(s.p) for _ in range(30)]
    n=1<<20
    for x in cs:
        try: x.s.sendall(x.enc(("ECHO","e"*n)))
        except OSError as e: print(e)
    print([str(x.rd(True))[:30] for x in cs][-3:])
@t
def setbit_dense(s,c):
    r=c.pipe([("SETBIT","b",i*150,1) for i in range(1700000)],n=2000); print("err",E(r))
@t
def setbit_migr(s,c):
    import random; random.seed(1)
    r=c.pipe([("SETBIT","b",random.randrange(1<<27),1) for i in range(1800000)],n=2000); print("err",E(r))
@t
def expire_tiny(s,c):
    k=0
    for b in range(0,3000000,2000):
        r=c.pipe([("SET",f"{b+i:x}",1) for i in range(2000)],n=2000); k+=2000-E(r)
        if E(r)>1000: break
    s.rep(" plein"); r=c.pipe([("EXPIRE",f"{i:x}",1000) for i in range(k)],n=2000); print(k,E(r))
@t
def blpop_keys(s,c):
    fillup(c); s.rep(" plein"); s.x=[]
    for j in range(20):
        x=C(s.p); s.x.append(x); x.s.sendall(x.enc(["BLPOP"]+[f"{j}:{i}"+"k"*2000 for i in range(400)]+[0]))
    time.sleep(1)
if __name__=="__main__":
    for n in (sys.argv[2:] or T):
        for pol in sys.argv[1].split(","):
            s=S(os.environ.get("MM","64mb"),pol,n)
            try:
                print(f"--- {n} {pol}")
                T[n](s,C(s.p))
            except Exception as x: print("EXC",repr(x)[:200])
            s.rep(f"== {n} {pol}")
            s.stop()
