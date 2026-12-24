from rx import *
M=1<<20
def go(name,bin,env,setup,cmd,want):
    s=Srv(env=env,bin=bin); c=s.conn(12); c(*setup); t=time.time(); c.c.sendall(enc(cmd)); n=0; k=0
    try:
        while n<want: d=c.c.recv(1<<20); n+=len(d); k+=1
    except Exception as e: print(type(e).__name__,end=' ')
    st=open('/proc/%d/stat'%s.p.pid).read().split(); print('%-22s %-10s %3d Mio en %6.2f s, %5d recv, cpu serveur %.2f s'%(name,'valkey' if bin=='valkey' else 'max='+env.get('RADIXOX_MAXMEMORY',''),n>>20,time.time()-t,k,(int(st[13])+int(st[14]))/100),flush=True); s.stop()
for bin,env in ((BIN,{'RADIXOX_MAXMEMORY':'0'}),(BIN,{'RADIXOX_MAXMEMORY':'128mb'}),('valkey',{})):
    go('MGET 1 Mio x30',bin,env,['SET','v','x'*M],['MGET']+['v']*30,30*M)
    go('MGET 1000 o x30000',bin,env,['SET','v','x'*1000],['MGET']+['v']*30000,30000*1007)
    go('GET 30 Mio',bin,env,['SET','v','x'*(30*M)],['GET','v'],30*M)
