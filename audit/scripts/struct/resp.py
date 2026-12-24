import socket,subprocess,time,os,random,sys,signal,ctypes
PIDS=[]; LOG=[]
ROOT='/home/joshua/rust/radixox-audit/struct'
class Err(str): pass
class C:
    def __init__(s,port):
        s.s=socket.create_connection(('127.0.0.1',port)); s.s.setsockopt(6,1,1); s.f=s.s.makefile('rb')
    def enc(s,a):
        a=[x if isinstance(x,bytes) else str(x).encode() for x in a]
        return b'*%d\r\n'%len(a)+b''.join(b'$%d\r\n%s\r\n'%(len(x),x) for x in a)
    def send(s,cmds): s.s.sendall(b''.join(s.enc(c) for c in cmds))
    def rd(s):
        l=s.f.readline()
        if not l: raise EOFError('serveur parti')
        t,l=l[:1],l[1:-2]
        if t==b'+': return ('st',l)
        if t==b'-': return Err(l.decode('latin1'))
        if t==b':': return int(l)
        if t==b'$':
            n=int(l)
            if n<0: return None
            d=s.f.read(n+2); return d[:-2]
        if t==b'*':
            n=int(l)
            return None if n<0 else [s.rd() for _ in range(n)]
        raise ValueError(t+l)
    def __call__(s,*a): s.send([a]); return s.rd()
    def pipe(s,cmds):
        LOG.append((s.kind,cmds)); s.s.settimeout(6); s.send(cmds); o=[]
        for c in cmds:
            try: o.append(s.rd())
            except (TimeoutError,OSError) as e:
                import pickle; pickle.dump(LOG,open(f'{ROOT}/target/fuzz/hang.pkl','wb'))
                
                try: q=C(s.s.getpeername()[1]); q.s.settimeout(2); print('autre connexion:',q('PING'))
                except Exception as z: print('autre connexion:',repr(z))
                try: s.s.sendall(b'PING\r\n'); print('relance:',repr(s.rd())[:200])
                except Exception as z: print('relance:',repr(z))
                print('BLOQUE sur',s.kind,'lots',len(LOG),s.s.getpeername(),len(o),'/',len(cmds),repr(c)[:600],'suite',repr(cmds[len(o)+1:][:2])[:300],repr(e),flush=True)
                for q in PIDS[:1]:
                    os.system(f'cat /proc/{q}/wchan; echo; cat /proc/{q}/syscall; for t in /proc/{q}/task/*; do echo $t $(cat $t/comm $t/wchan $t/syscall); done; ls -t {ROOT}/target/fuzz/d*/log | head -2 | xargs tail -5; ls -l /proc/{q}/fd | tail -20')
                for q in PIDS: print(q, open(f'/proc/{q}/stat').read().split()[2:3], open(f'/proc/{q}/stat').read().split()[13:15],flush=True)
                os._exit(3)
        return o
def port():
    while 1:
        p=random.SystemRandom().randrange(14000,19000)
        x=socket.socket()
        try: x.bind(('127.0.0.1',p)); x.close(); return p
        except OSError: pass
import resource
def pd(): resource.setrlimit(resource.RLIMIT_CORE,(1,1)); ctypes.CDLL(None).prctl(1,signal.SIGKILL)
def start(kind,env={}):
    p=port()
    if kind=='rx':
        d=f'{ROOT}/target/fuzz/d{p}'; os.makedirs(d,exist_ok=True)
        e=dict(os.environ,RADIXOX_PORT=str(p),RADIXOX_BIND='127.0.0.1',**{'RADIXOX_MAXMEMORY':'1gb',**env})
        pr=subprocess.Popen([os.environ.get('RX',ROOT+'/target/release/radixox')],env=e,cwd=d,stdout=open(d+'/log','w'),stderr=subprocess.STDOUT,preexec_fn=pd)
    else:
        pr=subprocess.Popen(['valkey-server','--port',str(p),'--save','','--appendonly','no','--bind','127.0.0.1'],stdout=subprocess.DEVNULL,preexec_fn=pd)
    PIDS.append(pr.pid)
    for _ in range(200):
        try: c=C(p); c.kind=kind; return c,pr
        except OSError: time.sleep(.02)
    raise SystemExit('pas de serveur '+kind)
