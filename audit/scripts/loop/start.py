import subprocess,os,sys,time,socket
def one(b):
    s=socket.socket(); s.bind(('127.0.0.1',0)); p=s.getsockname()[1]; s.close()
    t=time.perf_counter(); q=subprocess.Popen([b],env={**os.environ,'RADIXOX_PORT':str(p),'RADIXOX_SAVE':'','RADIXOX_DIR':sys.argv[3]},stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
    while True:
        try: socket.create_connection(('127.0.0.1',p)).close(); break
        except OSError: time.sleep(.0002)
    d=time.perf_counter()-t; q.kill(); q.wait(); return d*1000
r={b:[] for b in sys.argv[1:3]}
for _ in range(25):
    for b in r: r[b].append(one(b))
for b,v in r.items(): v.sort(); print(os.path.basename(b),'demarrage median ms',round(v[12],2),'min',round(v[0],2))
