import socket,subprocess,os,time,random,shutil,ctypes,signal
BIN='/home/joshua/rust/radixox-audit/aof/target/release/radixox'
def freeport():
    while True:
        p=random.randrange(20000,31999)
        s=socket.socket()
        try: s.bind(('127.0.0.1',p)); s.close(); return p
        except OSError: s.close()
def pd(): ctypes.CDLL(None).prctl(1,signal.SIGKILL)
class Srv:
    def __init__(s,d,port=None,log=None,**env):
        s.dir=d; s.port=port or freeport(); os.makedirs(d,exist_ok=True); s.log=log or d+'/log'; s.env=env; s.start()
    def start(s):
        for _ in range(400):
            k=socket.socket(); k.setsockopt(socket.SOL_SOCKET,socket.SO_REUSEADDR,1)
            try: k.bind(('127.0.0.1',s.port)); k.close(); break
            except OSError: k.close(); time.sleep(.025)
        e=dict(os.environ,RADIXOX_PORT=str(s.port),RADIXOX_DIR=s.dir,RADIXOX_SAVE='',**s.env)
        s.p=subprocess.Popen([BIN],env=e,stdout=open(s.log,'ab'),stderr=subprocess.STDOUT,preexec_fn=pd)
        for _ in range(1200):
            if s.p.poll() is not None: raise Exception('exit %s: %s'%(s.p.returncode,open(s.log).read()[-600:]))
            try: socket.create_connection(('127.0.0.1',s.port)).close(); return
            except OSError: time.sleep(.025)
        raise Exception('no start')
    def kill(s,sig=9): s.p.send_signal(sig); s.p.wait()
    def conn(s): return C(s.port)
class C:
    def __init__(s,port): s.s=socket.create_connection(('127.0.0.1',port)); s.s.settimeout(30); s.f=s.s.makefile('rb',1<<20)
    @staticmethod
    def enc(a):
        o=[b'*%d\r\n'%len(a)]
        for x in a:
            if not isinstance(x,bytes): x=str(x).encode()
            o.append(b'$%d\r\n%s\r\n'%(len(x),x))
        return b''.join(o)
    def send(s,*a): s.s.sendall(s.enc(a))
    def read(s):
        l=s.f.readline()
        if not l: raise EOFError
        t,v=l[:1],l[1:-2]
        if t==b'+': return v
        if t==b'-': return Exception(v.decode())
        if t==b':': return int(v)
        n=int(v)
        if n<0: return None
        if t==b'$': return s.f.read(n+2)[:-2]
        return [s.read() for _ in range(n)]
    def cmd(s,*a): s.send(*a); return s.read()
    def pipe(s,cmds):
        import threading
        b=b''.join(s.enc(c) for c in cmds)
        t=threading.Thread(target=s.s.sendall,args=(b,)); t.start()
        r=[s.read() for _ in cmds]; t.join(); return r
