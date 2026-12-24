from rx import *
import random
pol=sys.argv[1]
s=Srv(env={'RADIXOX_MAXMEMORY':'256mb','RADIXOX_MAXMEMORY_POLICY':pol})
c=s.conn(20)
print(s.tail()[-300:])
N=100000
for i in range(0,N,1000): c('ZADD','big',*sum([[str(j),'member:%08d'%j] for j in range(i,i+1000)],[]))
c('SET','ctr','0')
print([l for l in c('INFO').decode().split('\r\n') if 'mem' in l][:12])
f=0; bad=0; exp=0; ooms=0; waits=0
R=random.Random(1)
for r in range(3000):
    # remplir près de la limite
    p=[['SET','f%d'%(f+i),'x'*R.choice([100,900,3000])] for i in range(60)]; f+=60
    c.c.sendall(b''.join(map(enc,p))); rr=[c.rd() for _ in p]; o=sum(isinstance(x,Err) for x in rr); ooms+=o
    if o and pol=='noeviction': 
        for i in range(f-3000,f-1500): c('DEL','f%d'%i)
    q=[['ZUNIONSTORE','d%d'%(r%3),'1','big']]+[['INCR','ctr'],['INCR','ctr'],['INCR','ctr']]
    c.c.sendall(b''.join(map(enc,q))); rr=[c.rd() for _ in q]
    if isinstance(rr[1],Err): continue
    base=rr[1]
    if rr[0]!=N and not isinstance(rr[0],Err) and rr[0]!=0 or not(rr[1]+1==rr[2]==rr[3]-1): bad+=1; print(r,rr) if bad<5 else 0
    got=c('GET','ctr')
    if got is not None and int(got)!=rr[3]: print('CTR',got,rr); bad+=1
    if c('EXISTS','big')==0:
        for i in range(0,N,1000): c('ZADD','big',*sum([[str(j),'member:%08d'%j] for j in range(i,i+1000)],[]))
    if time.time()%100<0: break
    if bad>5: break
print('tours',r+1,'bad',bad,'oom',ooms,[l for l in c('INFO').decode().split('\r\n') if 'wait' in l or 'evict' in l or 'oom' in l])
s.stop()
