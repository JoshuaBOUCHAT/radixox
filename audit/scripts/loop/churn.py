import socket,struct,sys,time,os
port=int(sys.argv[1]); dur=float(sys.argv[2]); nr=int(sys.argv[3]); np=int(sys.argv[4])
L=struct.pack('ii',1,0)
def rst(end):
    while time.time()<end:
        cs=[]
        for _ in range(20):
            s=socket.socket(); s.setsockopt(socket.SOL_SOCKET,socket.SO_LINGER,L)
            try: s.connect(('127.0.0.1',port))
            except OSError: continue
            cs.append(s)
        for s in cs:
            try: s.send(b"SET a b\r\n")
            except OSError: pass
        for s in cs: s.close()
def ping(end,w):
    n=bad=0; kinds={}
    while time.time()<end:
        s=socket.socket(); s.settimeout(3)
        try:
            s.connect(('127.0.0.1',port)); s.sendall(b"PING\r\n"); r=s.recv(100)
            k='ok' if r==b"+PONG\r\n" else repr(r)
        except Exception as e: k=repr(e)
        n+=1
        if k!='ok': bad+=1; kinds[k]=kinds.get(k,0)+1
        s.setsockopt(socket.SOL_SOCKET,socket.SO_LINGER,L); s.close()
    os.write(w,f"{n} {bad} {kinds}\n".encode())
end=time.time()+dur; r,w=os.pipe(); pids=[]
for i in range(nr+np):
    p=os.fork()
    if p==0:
        rst(end) if i<nr else ping(end,w)
        os._exit(0)
    pids.append(p)
os.close(w)
for p in pids: os.waitpid(p,0)
print(os.read(r,65536).decode())
