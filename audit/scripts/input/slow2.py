from rx import *
M=1<<20
def go(name,bin,env,setup,cmd,want):
    s=Srv(env=env,bin=bin); c=s.conn(12); c(*setup); t=time.time(); c.c.sendall(enc(cmd)); n=0; k=0
    try:
        while n<want: d=c.c.recv(1<<20); n+=len(d); k+=1
    except Exception as e: print(type(e).__name__,end=' ')
    st=open('/proc/%d/stat'%s.p.pid).read().split(); print('%-22s %-10s %3d Mio en %6.2f s, %5d recv, cpu serveur %.2f s'%(name,'valkey' if bin=='valkey' else 'max='+env.get('RADIXOX_MAXMEMORY',''),n>>20,time.time()-t,k,(int(st[13])+int(st[14]))/100),flush=True); s.stop()
for mem in ('128mb','1gb'):
    for kb in ('','32','64','128','256'):
        env={'RADIXOX_MAXMEMORY':mem}
        if kb: env['RADIXOX_SOCKET_SNDBUF_KB']=kb
        go('MGET 1 Mio x10 snd=%s'%(kb or 'defaut'),BIN,env,['SET','v','x'*M],['MGET']+['v']*10,10*M)
s=Srv(env={'RADIXOX_MAXMEMORY':'128mb'}); c=s.conn(12); print(c('SET','v','x'*(30*M)),c('GET','v')); s.stop()
