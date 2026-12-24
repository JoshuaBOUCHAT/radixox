import socket,os,time,struct,sys
P=int(os.environ['PORT']); mode=sys.argv[1]
def conn(): s=socket.create_connection(('127.0.0.1',P)); s.settimeout(3); return s
def count(): return sum(1 for f in os.listdir('/proc/net') if f=='tcp') and sum(1 for l in open('/proc/net/tcp') if l.split()[1].endswith(':%04X'%P) and l.split()[3]!='0A')
cs=[]
for i in range(40):
    c=conn(); c.setblocking(False)
    v=b"x"*150000
    try:
        if mode=='partial': c.send(b"*3\r\n$3\r\nSET\r\n$1\r\na\r\n$150000\r\n"+v[:100000])
        else: c.send(b"BLPOP nokey 0\r\n"+b"PING\r\n"*20000)
    except OSError: pass
    cs.append(c)
time.sleep(.5)
for c in cs: c.setsockopt(socket.SOL_SOCKET,socket.SO_LINGER,struct.pack('ii',1,0)); c.close()
t=time.time()
for _ in range(5):
    time.sleep(1)
    try:
        c=conn(); c.sendall(b"PING\r\n"); r=c.recv(100); c.sendall(b"SET z "+b"y"*3000+b"\r\n"); r2=c.recv(100)
        c.sendall(b"INFO\r\n"); time.sleep(.1); i=c.recv(1<<20).decode(); thr=[l for l in i.split('\r\n') if 'throttl' in l or 'blocked' in l]
    except Exception as e: r=r2=repr(e); thr=''
    print(round(time.time()-t,1),r,r2,thr, 'fds', len(os.listdir(f"/proc/{os.environ['SRV']}/fd")))
