# arrêt sous charge : tout SET confirmé avant le signal doit être dans le dump ; SIGSTOP/SIGCONT pendant l'arrêt
import os,signal,socket,subprocess,sys,time,threading
B,D=sys.argv[1:3]; ok=0
def fp():
    s=socket.socket(); s.bind(('127.0.0.1',0)); p=s.getsockname()[1]; s.close(); return p
def start():
    p=fp(); q=subprocess.Popen([B],env={**os.environ,'RADIXOX_DIR':D,'RADIXOX_PORT':str(p),'RADIXOX_MAXMEMORY':'1gb'},stdout=subprocess.DEVNULL,stderr=open(D+'/err','w'))
    for _ in range(500):
        try: return p,q,socket.create_connection(('127.0.0.1',p))
        except OSError: time.sleep(.01)
    raise SystemExit('pas démarré')
for r in range(6):
    p,q,c=start(); acked=[0]
    def load():
        try:
            i=0
            while True:
                c.sendall(b''.join(b'SET r%d:%d %d\r\n'%(r,i+j,i+j) for j in range(100))); n=0
                while n<100:
                    d=c.recv(65536)
                    if not d: return
                    n+=d.count(b'+OK')
                i+=100; acked[0]=i
        except OSError: pass
    ths=threading.Thread(target=load); ths.start(); idle=[socket.create_connection(('127.0.0.1',p)) for _ in range(20)]
    for s in idle[:10]: s.sendall(b'BLPOP nokey 0\r\n')
    time.sleep(.4); q.send_signal(signal.SIGTERM); n=0
    while q.poll() is None and n<4000:
        if r%2: q.send_signal(signal.SIGSTOP); q.send_signal(signal.SIGCONT)
        n+=1; time.sleep(.0005)
    if q.poll() is None: print('BLOQUÉ'); q.kill()
    ths.join(); a=acked[0]
    p2,q2,c2=start(); c2.sendall(b'GET r%d:%d\r\n'%(r,a-1)); got=c2.recv(100); print('tour',r,'code',q.returncode,'confirmés',a,'dernier relu',got); q2.kill(); q2.wait()
