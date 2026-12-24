import socket,subprocess,sys,os,random,time
BIN=sys.argv[1]; seed=int(sys.argv[2]) if len(sys.argv)>2 else 1
random.seed(seed)
s=socket.socket(); s.bind(("127.0.0.1",0)); port=s.getsockname()[1]; s.close()
env=dict(os.environ,RADIXOX_PORT=str(port),RADIXOX_GC_LOG="1",RADIXOX_SAVE="",RADIXOX_AOF="0",RADIXOX_DIR="/tmp/gc-ztree-%d"%os.getpid())
os.makedirs(env["RADIXOX_DIR"],exist_ok=True)
log=open(env["RADIXOX_DIR"]+"/log","w+")
p=subprocess.Popen([BIN],env=env,cwd=env["RADIXOX_DIR"],stderr=log,stdout=log)
for _ in range(100):
    try: c=socket.create_connection(("127.0.0.1",port)); break
    except OSError: time.sleep(.05)
f=c.makefile("rb",1<<20)
def enc(*a):
    o=[b"*%d\r\n"%len(a)]
    for x in a:
        x=x if isinstance(x,bytes) else str(x).encode(); o.append(b"$%d\r\n%s\r\n"%(len(x),x))
    return b"".join(o)
def rd():
    l=f.readline()
    if not l: raise SystemExit("SERVEUR MORT code=%s\n%s"%(p.wait(),open(log.name).read()[-600:]))
    t,v=l[:1],l[1:-2]
    if t==b"$":
        n=int(v); return None if n<0 else f.read(n+2)[:-2]
    if t==b"*": return [rd() for _ in range(int(v))]
    if t==b"-": raise Exception(v)
    return v
def pipe(cmds):
    c.sendall(b"".join(cmds)); return [rd() for _ in cmds]
def mem(i): return "m%07d"%i
def zadd(k,a,b):
    x=[]
    for i in range(a,b): x+= [i,mem(i)]
    return enc("ZADD",k,*x)
try:
    LOW=400; FILL=1500; HIGH=100; TAIL=450
    for i in range(0,LOW,50): pipe([zadd("low%d"%j,0,130) for j in range(i,i+50)])
    for i in range(0,FILL,50): pipe([zadd("fill%d"%j,0,500) for j in range(i,i+50)])
    n=[random.randrange(860,935) for _ in range(HIGH)]
    for i in range(HIGH): pipe([zadd("high%d"%i,0,n[i])])
    for i in range(TAIL): pipe([zadd('tail%d'%i,0,1000)])
    k=seed; hn=2000; pipe([zadd('help',0,hn)]); at=HIGH-400; lo=0
    cyc=0; bad=0; t0=time.time()
    while cyc<1:
        for i in range(0,FILL,100): pipe([enc("DEL","fill%d"%j) for j in range(i,i+100)])
        cm=[]
        for g in range(int(os.environ.get("G","300"))):
            if lo<LOW and random.random()<.5: cm.append(enc("DEL","low%d"%lo)); lo+=1
            h=random.randrange(HIGH); a=random.randrange(1,25)
            cm.append(zadd("high%d"%h,n[h],n[h]+a)); n[h]+=a
        import threading
        d=socket.create_connection(("127.0.0.1",port)); stop=[0]
        def load():
            q=enc("ZRANGE","help",0,1500)*64
            try:
                while not stop[0]:
                    d.sendall(q); got=0
                    while got<64*1501: got+=d.recv(1<<20).count(b"$")
            except OSError: pass
        th=threading.Thread(target=load); th.start()
        t=time.time()
        while time.time()-t<3 and "slab du B+tree" not in open(log.name).read(): time.sleep(.0002)
        fin='"nœuds du B+tree" '; early='nœuds du B+tree' in open(log.name).read()
        pipe(cm)
        late='nœuds du B+tree' in open(log.name).read(); print('passe finie avant/après les commandes :',early,late)
        time.sleep(1); stop[0]=1; th.join(5)
        try: print("SAVE",pipe([enc("SAVE")]))
        except Exception as e: print("SAVE refuse",e)
        p.kill(); p.wait()
        p=subprocess.Popen([BIN],env=env,cwd=env["RADIXOX_DIR"],stderr=log,stdout=log)
        for _ in range(200):
            try: c=socket.create_connection(("127.0.0.1",port)); break
            except OSError:
                if p.poll() is not None: break
                time.sleep(.05)
        f=c.makefile("rb",1<<20)
        time.sleep(.6); c=socket.create_connection(("127.0.0.1",port)); f=c.makefile("rb",1<<20)
        for i in range(0,HIGH):
            r=pipe([enc("ZRANGE","high%d"%i,0,-1)])[0]
            w=[mem(j).encode() for j in range(n[i])]
            if r!=w:
                bad+=1
                if bad<4: print("FAUX apres SAVE + redemarrage, high%d : %d membres, %d relus (premier %r)"%(i,n[i],len(r),r[:1]))
        if bad: break
        for i in range(0,LOW,50): pipe([zadd("low%d"%j,0,130) for j in range(i,i+50)])
        for i in range(0,FILL,50): pipe([zadd("fill%d"%j,0,500) for j in range(i,i+50)])
        cyc+=1
    print("\n".join("%s" % l for l in open(log.name).read().splitlines() if "compact" in l or "[gc]" in l)); print("cycles",cyc,"faux",bad,"passes B+tree",open(log.name).read().count("trous dans la slab du B+tree"),"%.0f s"%(time.time()-t0))
finally:
    if p.poll() is None: p.kill(); p.wait()
    import shutil; shutil.rmtree(env["RADIXOX_DIR"])
