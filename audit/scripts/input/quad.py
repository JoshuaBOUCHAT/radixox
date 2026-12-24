from rx import *
def T(name,parts,reps,srvargs={}):
    s=Srv(env=srvargs); c=s.conn(40)
    try:
        b=b''.join(parts); 
        import threading
        t=time.time(); th=threading.Thread(target=lambda:c.c.sendall(b)); th.start()
        lat=0; o=s.conn(40)
        u0=time.time(); o('PING'); lat=time.time()-u0
        r=[c.rd() for _ in range(reps)]; th.join(); f=open('/proc/%d/stat'%s.p.pid).read().split()
        print('%-34s %.2fs cpu %.2fs ping-autre %.2fs'%(name,time.time()-t,(int(f[13])+int(f[14]))/100,lat), repr(r[-1])[:50],flush=True)
    except Exception as e: print(name,'EXC',type(e).__name__,s.alive(),round(time.time()-t,1),s.tail()[-200:],flush=True)
    s.stop()
for n in (100000,400000):
    ks=[b'k%d'%i for i in range(n)]
    T('BLPOP %d'%n,[enc(['BLPOP']+ks+['0.001'])],1)
    T('SUBSCRIBE %d'%n,[enc(['SUBSCRIBE']+ks)],n)
    T('UNSUBSCRIBE',[enc(['SUBSCRIBE']+ks),enc(['UNSUBSCRIBE'])],n*2)
    T('PSUBSCRIBE',[enc(['PSUBSCRIBE']+ks),enc(['PUNSUBSCRIBE'])],n*2)
    T('MGET',[enc(['MGET']+ks)],1); T('DEL',[enc(['MSET']+sum([[k,b'v'] for k in ks],[])),enc(['DEL']+ks)],2)
    T('ZUNION',[enc(['ZUNION',n]+ks)],1); T('ZINTER',[enc(['ZADD','k0',1,'a']),enc(['ZINTER',n]+[b'k0']*n)],2)
    T('SADD+SREM',[enc(['SADD','s']+ks),enc(['SREM','s']+ks)],2); T('HSET+HDEL',[enc(['HSET','s']+sum([[k,b'v'] for k in ks],[])),enc(['HDEL','s']+ks)],2)
    T('ZADD+ZREM',[enc(['ZADD','s']+sum([[b'1',k] for k in ks],[])),enc(['ZREM','s']+ks)],2)
    T('RPUSH+LREM',[enc(['RPUSH','s']+ks),enc(['LREM','s',0,'k5'])],2)
    T('CONFIG SET',[enc(['CONFIG','SET']+ks)],1)
    T('PING apres KEYS',[enc(['KEYS','*'])]+[enc(['PING'])]*n,n+1)
    T('GET apres BLPOP',[enc(['BLPOP','x','0.2'])]+[enc(['GET','a'])]*n,n+1)
    T('SPOP n',[enc(['SADD','s']+ks),enc(['SPOP','s',str(n)])],2)
