import socket,subprocess,time,os,sys,shutil,re
BIN=os.environ.get("BIN","/home/joshua/rust/radixox-audit/maxmem/target/release/radixox")
CAP="/home/joshua/rust/radixox-audit/bin/cap"
def port():
    s=socket.socket(); s.bind(("127.0.0.1",0)); p=s.getsockname()[1]; s.close(); return p
class C:
    def __init__(s,p,t=20):
        s.s=socket.create_connection(("127.0.0.1",p)); s.s.settimeout(t); s.f=s.s.makefile("rb",1<<16)
    def enc(s,a):
        a=[x if isinstance(x,bytes) else str(x).encode() for x in a]
        return b"*%d\r\n"%len(a)+b"".join(b"$%d\r\n%s\r\n"%(len(x),x) for x in a)
    def rd(s,skip=False):
        l=s.f.readline()
        if not l: raise EOFError("closed")
        k,r=l[:1],l[1:-2]
        if k==b"+":return r
        if k==b"-":return Exception(r.decode())
        if k==b":":return int(r)
        if k==b"$":
            n=int(r)
            if n<0:return None
            if skip:
                left=n+2
                while left: left-=len(s.f.read(min(left,1<<16)))
                return n
            return s.f.read(n+2)[:-2]
        if k==b"*":
            n=int(r)
            return None if n<0 else [s.rd(skip) for _ in range(n)]
        raise Exception(l)
    def __call__(s,*a,skip=False):
        s.s.sendall(s.enc(a)); return s.rd(skip)
    def pipe(s,cmds,skip=False,n=200):
        out=[];cmds=list(cmds)
        for i in range(0,len(cmds),n):
            s.s.sendall(b"".join(s.enc(c) for c in cmds[i:i+n]))
            out+= [s.rd(skip) for _ in cmds[i:i+n]]
        return out
class S:
    def __init__(s,mm="64mb",pol="noeviction",name="x",**env):
        s.p=port(); s.mm=mm; s.dir=f"{os.getcwd()}/d-{name}-{s.p}"; os.makedirs(s.dir)
        e=dict(os.environ,RADIXOX_PORT=str(s.p),RADIXOX_DIR=s.dir,RADIXOX_SAVE="")
        if mm: e.update(RADIXOX_MAXMEMORY=mm,RADIXOX_MAXMEMORY_POLICY=pol)
        e.update({k:str(v) for k,v in env.items()})
        s.start(e)
    def start(s,e):
        s.e=e; s.log=open(s.dir+"/log","ab")
        s.proc=subprocess.Popen([CAP,"maxmem",BIN],env=e,stdout=s.log,stderr=s.log,cwd=s.dir)
        for _ in range(400):
            try: socket.create_connection(("127.0.0.1",s.p)).close(); break
            except OSError: time.sleep(.025)
            if s.proc.poll() is not None: raise Exception("mort: "+open(s.dir+"/log").read()[-500:])
        time.sleep(.1)
        s.cg="/sys/fs/cgroup"+open(f"/proc/{s.proc.pid}/cgroup").read().strip().split("::")[1]
        assert "scope" in s.cg
    def alive(s): return s.proc.poll() is None
    def rdcg(s,n):
        try: return int(open(f"{s.cg}/{n}").read())/2**20
        except OSError: return -1
    def info(s):
        r=C(s.p)("INFO").decode(); return dict(l.split(":",1) for l in r.split("\r\n") if ":" in l)
    def rep(s,label):
        if not s.alive(): print(f"{label}: SERVEUR MORT code {s.proc.returncode} {open(s.dir+'/log').read()[-300:]}",flush=True); return
        pk,cur=s.rdcg("memory.peak"),s.rdcg("memory.current")
        try: i=s.info()
        except Exception as x: print(label,f"peak={pk:.1f}",repr(x),flush=True);return
        g=lambda k:int(i.get(k,-1))/2**20
        lim=float(s.mm[:-2]) if s.mm else 0
        print(f"{label}: {'*** DEPASSE ' if lim and pk>lim else ''}peak={pk:.1f} cur={cur:.1f} /{s.mm} charged={g('mem_charged_bytes'):.1f} pk={g('mem_charged_peak_bytes'):.1f} viol={i.get('maxmemory_cap_violations')} over={g('maxmemory_cap_over_max'):.1f} oom={i.get('oom_rejected_commands')} evict={i.get('evicted_keys')} keys={C(s.p)('DBSIZE')}",flush=True)
    def stop(s):
        s.proc.kill() if s.alive() else None
        s.proc.wait(); shutil.rmtree(s.dir,ignore_errors=True)
def E(r): return sum(isinstance(x,Exception) for x in r)
