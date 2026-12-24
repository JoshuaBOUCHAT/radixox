import resource; resource.setrlimit(resource.RLIMIT_CORE,(1,1))
import atexit,shutil,ctypes,signal
import threading
import socket,subprocess,os,time,sys
BIN='/home/joshua/rust/radixox-audit/input/target/release/radixox'
def free_port():
    s=socket.socket(); s.bind(('127.0.0.1',0)); p=s.getsockname()[1]; s.close(); return p
class Srv:
    def __init__(s,env={},bin=BIN,args=[]):
        s.port=free_port(); e=dict(os.environ); e.update(RADIXOX_SAVE='',RADIXOX_MAXMEMORY='1gb',RADIXOX_PORT=str(s.port),RADIXOX_BIND='127.0.0.1'); e.update(env)
        s.dir='/mnt/audit-ram/input/fuzzdir-%d-%d'%(os.getpid(),s.port); os.makedirs(s.dir,exist_ok=True)
        s.log=open(s.dir+'/log','w+b')
        if bin=='valkey': cmd=['valkey-server','--port',str(s.port),'--bind','127.0.0.1','--save','','--appendonly','no','--dir',s.dir]
        else: cmd=[bin]+args
        s.p=subprocess.Popen(cmd,env=e,cwd=s.dir,stdout=s.log,stderr=s.log,preexec_fn=lambda:ctypes.CDLL(None).prctl(1,signal.SIGKILL)); atexit.register(s.stop)
        threading.Thread(target=s.watch,daemon=True).start()
        for _ in range(200):
            try: socket.create_connection(('127.0.0.1',s.port)).close(); break
            except OSError: time.sleep(.02)
    def conn(s,t=5):
        c=socket.create_connection(('127.0.0.1',s.port)); c.settimeout(t); c.setsockopt(socket.IPPROTO_TCP,socket.TCP_NODELAY,1); return C(c)
    def watch(s):
        s.peak=0
        while s.p.poll() is None:
            try: r=int(open('/proc/%d/statm'%s.p.pid).read().split()[1])*4096
            except (OSError,IndexError): return
            s.peak=max(s.peak,r)
            if r>1536<<20: print('*** RSS > 1,5 Gio : serveur arrete par le harnais',flush=True); s.p.kill(); return
            time.sleep(.005)
    def alive(s): return s.p.poll() is None
    def tail(s): s.log.flush(); return open(s.dir+'/log','rb').read()[-700:].decode('utf8','replace')
    def stop(s):
        if s.alive(): s.p.kill()
        s.p.wait(); s.log.close(); shutil.rmtree(s.dir,ignore_errors=True)
def enc(a): 
    a=[x if isinstance(x,bytes) else str(x).encode() for x in a]
    return b'*%d\r\n'%len(a)+b''.join(b'$%d\r\n%s\r\n'%(len(x),x) for x in a)
class Err(bytes): pass
class C:
    def __init__(s,c): s.c=c; s.b=b''; s.pos=0
    def more(s):
        d=s.c.recv(1<<20)
        if not d: raise EOFError
        s.b=s.b[s.pos:]+d; s.pos=0
    def line(s):
        while True:
            i=s.b.find(b'\r\n',s.pos)
            if i>=0: l=s.b[s.pos:i]; s.pos=i+2; return l
            s.more()
    def rd(s):
        l=s.line(); t=l[:1]
        if t==b'-': return Err(l)
        if t==b'+': return l
        if t==b':': return int(l[1:])
        if t==b'$':
            n=int(l[1:])
            if n<0: return None
            while len(s.b)-s.pos<n+2: s.more()
            r=s.b[s.pos:s.pos+n]; s.pos+=n+2; return ('$',r) if 0 else r
        if t==b'*':
            n=int(l[1:]); return None if n<0 else [s.rd() for _ in range(n)]
        raise ValueError(l[:80])
    def __call__(s,*a): s.c.sendall(enc(a)); return s.rd()
