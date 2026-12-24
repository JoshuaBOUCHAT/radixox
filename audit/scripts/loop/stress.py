import socket,struct,sys,time,os,random,json,traceback
port=int(sys.argv[1]); dur=float(sys.argv[2]); seed=int(sys.argv[3]) if len(sys.argv)>3 else 1
L=struct.pack('ii',1,0)
def enc(*a):
    o=b"*%d\r\n"%len(a)
    for x in a:
        x=x if isinstance(x,bytes) else str(x).encode(); o+=b"$%d\r\n%s\r\n"%(len(x),x)
    return o
class C:
    def __init__(s,to=15):
        s.s=socket.socket(); s.s.settimeout(to); s.s.connect(('127.0.0.1',port)); s.s.setsockopt(6,1,1); s.b=b''
    def send(s,*a): s.s.sendall(enc(*a))
    def line(s):
        while True:
            i=s.b.find(b"\r\n")
            if i>=0: l=s.b[:i]; s.b=s.b[i+2:]; return l
            d=s.s.recv(65536)
            if not d: raise EOFError
            s.b+=d
    def read(s):
        l=s.line(); t=l[:1]
        if l.startswith(b'-ERR max number'): raise ConnectionRefusedError(l)
        if t in b'+-': return l
        if t==b':': return int(l[1:])
        if t==b'$':
            n=int(l[1:])
            if n<0: return None
            while len(s.b)<n+2:
                d=s.s.recv(65536)
                if not d: raise EOFError
                s.b+=d
            r=s.b[:n]; s.b=s.b[n+2:]; return r
        if t==b'*':
            n=int(l[1:]); return None if n<0 else [s.read() for _ in range(n)]
        raise ValueError(l)
    def call(s,*a): s.send(*a); return s.read()
    def rst(s): s.s.setsockopt(socket.SOL_SOCKET,socket.SO_LINGER,L); s.s.close()
def plain(R,end,i,out):          # client sage : tout exact
    c=C(); model={}; n=0
    while time.time()<end:
        batch=[];exp=[]
        for _ in range(R.randrange(1,200)):
            k=f"p{i}:{R.randrange(300)}"; o=R.randrange(5)
            if o<2: v=os.urandom(4).hex()*R.choice([1,1,1,50,3000]); batch.append(enc("SET",k,v)); model[k]=v.encode(); exp.append(b"+OK")
            elif o<4: batch.append(enc("GET",k)); exp.append(model.get(k))
            else: batch.append(enc("DEL",k)); exp.append(1 if model.pop(k,None) is not None else 0)
        data=b''.join(batch); c.s.settimeout(20)
        import threading
        t=threading.Thread(target=c.s.sendall,args=(data,)); t.start()
        for e in exp:
            g=c.read(); assert g==e,(i,str(g)[:80],str(e)[:80]); n+=1
        t.join()
    out['plain']=n
def killer(R,end,i,out):         # coupe n'importe quand
    n=0
    while time.time()<end:
        cs=[]
        for _ in range(R.randrange(1,12)):
            try: cs.append(C(5))
            except OSError: pass
        for c in cs:
            m=R.randrange(9)
            try:
                c.s.setblocking(False)
                if m==0: c.s.send(enc("SET",f"k{i}","x"*R.randrange(200000))[:-R.randrange(1,50)])
                elif m==1: c.s.send(enc("GET","big")*R.randrange(1,60))
                elif m==2: c.s.send(enc("KEYS","*")*3)
                elif m==3: c.s.send(enc("BLPOP","rude","nokey","0")+enc("PING")*50)
                elif m==4: c.s.send(enc("SUBSCRIBE","ch0","ch1")+enc("PSUBSCRIBE","ch*"))
                elif m==5: c.s.send(enc("UNLINK","zz*")+enc("PING"))
                elif m==6: c.s.send(enc("SMEMBERS","set")*5)
                elif m==7: c.s.send(enc("BLPOP","rude","0")); c.s.shutdown(socket.SHUT_WR)
                else: c.s.send(b"PING\r\n"*R.randrange(5000))
            except OSError: pass
        if R.randrange(2): time.sleep(R.random()*0.01)
        for c in cs:
            n+=1
            if R.randrange(3): c.rst()
            else: c.s.close()
    out['killed']=n
def slow(R,end,i,out):           # ne lit pas, puis lit tout
    n=0
    while time.time()<end:
        c=C(20); q=R.randrange(5,80); c.s.sendall(enc("GET","big")*q+enc("PING"))
        time.sleep(R.random()*0.5)
        for _ in range(q): r=c.read(); assert len(r)==100000,r[:80]
        assert c.read()==b"+PONG"; c.s.shutdown(socket.SHUT_WR); assert c.s.recv(10)==b''; c.s.close(); n+=1
    out['slow']=n
def push(R,end,i,out):
    c=C(); n=r=0
    while time.time()<end:
        for _ in range(R.randrange(1,30)):
            n+=1; c.send("LPUSH","polite",f"{i}:{n}"); 
            if R.randrange(2): r+=1; c.send("LPUSH","rude",f"{i}:{r}"); c.read()
            c.read()
        if R.randrange(4)==0: time.sleep(R.random()*0.002)
    out['pushed']=n
def pop(R,end,i,out):
    got=[]; c=C(); 
    while True:
        r=c.call("BRPOP","polite",R.choice(["0.05","1","0.001"]))
        if r is None:
            if time.time()>end+1.5: break
        else: got.append(r[1].decode())
        if R.randrange(200)==0: c.s.close(); c=C()
    out['popped']=got
def sub(R,end,i,out):
    n=0
    while time.time()<end:
        c=C(); c.send("SUBSCRIBE","ch0"); assert c.read()[0]==b"subscribe"; last=None
        for _ in range(R.randrange(1,3000)):
            if time.time()>end: break
            try: m=c.read()
            except socket.timeout: raise AssertionError("abonné muet")
            v=int(m[2]); assert last is None or v==last+1,(last,v); last=v; n+=1
        c.rst()
    out['msgs']=n
def pub(R,end,i,out):
    c=C(); n=0
    while time.time()<end+1:
        n+=1; c.call("PUBLISH","ch0",n); c.call("PUBLISH","ch1","x"*R.randrange(5000))
    out['pubs']=n
a=C(); a.call("SET","big","b"*100000)
for j in range(20): a.call("SADD","set",*[f"m{j}:{x}" for x in range(500)])
end=time.time()+dur; procs=[]
for f,k in ((plain,3),(killer,4),(slow,2),(push,2),(pop,4),(sub,3),(pub,1)):
    for i in range(k):
        r,w=os.pipe(); p=os.fork()
        if p==0:
            os.close(r); out={}
            try: f(random.Random(f"{seed}{f.__name__}{i}"),end,i,out)
            except BaseException as e: out['ERR']=f"{f.__name__}{i}: "+traceback.format_exc()[-400:]
            with os.fdopen(w,'w') as o: json.dump(out,o)
            os._exit(0)
        os.close(w); procs.append((p,r))
res={}; popped=[]; errs=[]
for p,r in procs:
    d=json.load(os.fdopen(r)); os.waitpid(p,0)
    for k,v in d.items():
        if k=='ERR': errs.append(v)
        elif k=='popped': popped+=v
        else: res[k]=res.get(k,0)+v
print(res,'popped',len(popped),'dups',len(popped)-len(set(popped)))
for e in errs: print("ERR",e)
rest=a.call("LRANGE","polite","0","-1") or []
print("conservation", "OK" if res.get('pushed')==len(set(popped))+len(rest) and len(popped)==len(set(popped)) else f"KO reste {len(rest)}")
time.sleep(1)
info=a.call("INFO").decode()
print([l for l in info.split("\r\n") if l.split(":")[0] in("connected_clients","blocked_clients","used_memory","used_memory_rss","pubsub_channels","pubsub_patterns","total_commands_processed")])
