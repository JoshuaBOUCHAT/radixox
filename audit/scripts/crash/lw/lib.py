import os,sys,time,socket,subprocess,struct,random,signal,json
def SH(c):
    r=shq(c)
    if r.returncode: raise SystemExit('ECHEC '+c+' : '+r.stdout.decode()+shq('ls -l /dev/mapper; dmesg | tail -5').stdout.decode())
    return r.stdout.decode()
def shq(c): return subprocess.run(c,shell=True,stdout=subprocess.PIPE,stderr=subprocess.STDOUT)
class C:
    def __init__(s,port,t=20):
        s.s=socket.create_connection(('127.0.0.1',port),timeout=t); s.s.setsockopt(6,1,1); s.b=b''
    def send(s,*cmds):
        o=b''
        for c in cmds:
            o+=b'*%d\r\n'%len(c)
            for a in c:
                a=a if isinstance(a,bytes) else str(a).encode(); o+=b'$%d\r\n%s\r\n'%(len(a),a)
        s.s.sendall(o)
    def line(s):
        while b'\r\n' not in s.b:
            d=s.s.recv(65536)
            if not d: raise EOFError
            s.b+=d
        l,s.b=s.b.split(b'\r\n',1); return l
    def rd(s):
        l=s.line(); t,v=l[:1],l[1:]
        if t==b'+': return v
        if t==b'-': return Exception(v.decode())
        if t==b':': return int(v)
        n=int(v)
        if n<0: return None
        if t==b'$':
            while len(s.b)<n+2:
                d=s.s.recv(65536)
                if not d: raise EOFError
                s.b+=d
            r,s.b=s.b[:n],s.b[n+2:]; return r
        return [s.rd() for _ in range(n)]
    def __call__(s,*c): s.send(c); return s.rd()
class Srv:
    def __init__(s,eng,d,mode,port,env={},wait=10,log='/tmp/srv.log'):
        s.port=port; s.log=log; f=open(log,'wb')
        if eng=='rx':
            e=dict(os.environ,RADIXOX_PORT=str(port),RADIXOX_DIR=d,RADIXOX_SAVE='',RADIXOX_MAXCLIENTS='64',RADIXOX_RING_BUFS='16')
            if mode!='dump': e.update(RADIXOX_APPENDONLY='yes',RADIXOX_APPENDFSYNC=mode)
            e.update(env); a=['/p/radixox']
        else:
            e=os.environ; a=['valkey-server','--port',str(port),'--dir',d,'--save','','--maxclients','64']
            if mode!='dump': a+=['--appendonly','yes','--appendfsync',mode]
            for k,v in env.items():
                if not k.startswith('RADIXOX'): a+=['--'+k,v]
        s.p=subprocess.Popen(a,env=e,stdout=f,stderr=f,stdin=subprocess.DEVNULL); s.ok=False; t=time.time()
        while time.time()-t<wait and s.p.poll() is None:
            try:
                c=C(port); r=c('PING')
                if r==b'PONG': s.ok=True; s.c=c; return
            except OSError: pass
            except EOFError: pass
            time.sleep(0.004)
    def kill(s):
        if s.p.poll() is None: s.p.kill()
        s.p.wait()
    def out(s): return open(s.log,errors='replace').read()
SEC=512
def loop(f): return SH('losetup -f --show --direct-io=off '+f).strip()
def mkfs(fs,dev): SH({'ext4':'mkfs.ext4 -q -E lazy_itable_init=0,lazy_journal_init=0 -J size=8 ','xfs':'mkfs.xfs -q -f ','btrfs':'mkfs.btrfs -q -f '}[fs]+dev)
class Rec:
    """enregistre fn(dir) sur un système de fichiers au-dessus de dm-log-writes"""
    def __init__(s,fs,size,img=None,tag='',mp='/mnt'):
        s.fs=fs; s.size=size; s.d=f'/tmp/data{tag}.img'; s.l=f'/tmp/log{tag}.img'; s.tag=tag; s.dm='lw'+tag; s.mp=mp
        for f,z in ((s.d,size),(s.l,1<<33)):
            open(f,'wb').close(); os.truncate(f,z)
        if img: sparse(img,s.d,size)
        s.ld=loop(s.d); s.ll=loop(s.l)
        if not img: mkfs(fs,s.ld)
        SH('sync'); s.base=f'/tmp/base{tag}.img'; sparse(s.d,s.base,size)
        SH(f"dmsetup create {s.dm} --table '0 {size//SEC} log-writes {s.ld} {s.ll}'; dmsetup mknodes")
        os.makedirs(mp,exist_ok=True); SH(f'mount -t {fs} /dev/mapper/{s.dm} {mp}')
        s.marks=[]
    def mark(s,**k):
        s.marks.append(dict(k,t=time.monotonic())); SH(f'dmsetup message {s.dm} 0 mark m{len(s.marks)-1}')
    def end(s):
        shq('umount '+s.mp); SH('dmsetup remove --retry '+s.dm); SH('losetup -d '+s.ld); SH('losetup -d '+s.ll)
        s.f=open(s.l,'rb'); mg,v,n,ss=struct.unpack('<QQQI',s.f.read(28)); assert mg==0x6a736677736872,hex(mg)
        s.ent=[]; pos=ss
        for _ in range(n):
            s.f.seek(pos); h=s.f.read(ss); sec,ns,fl,dl=struct.unpack('<QQQQ',h[:32]); pos+=ss
            mk=h[32:32+dl].rstrip(b'\0').decode() if fl&8 else None
            s.ent.append((sec*ss,ns*ss,fl,pos,mk))
            if not fl&4: pos+=ns*ss
        return s
    def data(s,e): s.f.seek(e[3]); return s.f.read(e[1])
def sparse(a,b,size):
    fa=os.open(a,os.O_RDONLY); fb=os.open(b,os.O_RDWR|os.O_CREAT|os.O_TRUNC); os.ftruncate(fb,size); p=0
    while True:
        try: st=os.lseek(fa,p,os.SEEK_DATA)
        except OSError: break
        en=os.lseek(fa,st,os.SEEK_HOLE); p=en
        while st<en:
            n=os.copy_file_range(fa,fb,min(en-st,1<<26),st,st) if 0 else os.pwrite(fb,os.pread(fa,min(en-st,1<<22),st),st); st+=n
    os.close(fa); os.close(fb)
def states(rec,n,rng,tear=True,after=0):
    """génère (cut, image) : tout ce qui précède le dernier FLUSH, FUA ≤ cut, sous-ensemble du reste"""
    E=rec.ent; cur=f'/tmp/cur{rec.tag}.img'; sparse(rec.base,cur,rec.size); f=os.open(cur,os.O_RDWR); done=0
    cuts=sorted(rng.sample(range(after,len(E)+1),min(n,len(E)+1-after)))
    for c in cuts:
        fl=max([i for i in range(done,c) if E[i][2]&1],default=-1)
        def put(fd,e,d=None):
            if e[2]&4: 
                if e[1]: 
                    z=e[1]; o=e[0]
                    while z>0: k=min(z,1<<22); os.pwrite(fd,bytes(k),o) if 0 else None; z-=k
            elif e[1]: os.pwrite(fd,rec.data(e) if d is None else d,e[0])
        while done<fl+1:
            if not E[done][2]&8: put(f,E[done])
            done+=1
        st=f'/tmp/st{rec.tag}.img'; sparse(cur,st,rec.size); g=os.open(st,os.O_RDWR); p=rng.choice([0,0.2,0.5,0.8,1]); k=0
        for i in range(done,c):
            e=E[i]
            if e[2]&12 or not e[1]: continue
            if e[2]&2: put(g,e); continue
            if rng.random()<p:
                d=rec.data(e); k+=1
                if tear and rng.random()<0.15 and len(d)>512:   # écriture déchirée au secteur
                    for o in range(0,len(d),512):
                        if rng.random()<0.5: os.pwrite(g,d[o:o+512],e[0]+o)
                    continue
                os.pwrite(g,d,e[0])
        os.close(g)
        m=-1
        for i in range(c-1,-1,-1):
            if E[i][2]&8 and E[i][4].startswith('m'): m=int(E[i][4][1:]); break
        yield c,m,st
    os.close(f)
