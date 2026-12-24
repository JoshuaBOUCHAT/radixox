from lib import *
shutil.rmtree('b3',ignore_errors=True)
s=Srv('b3',RADIXOX_MAXMEMORY='64mb',RADIXOX_MAXMEMORY_POLICY='noeviction'); c=s.conn()
for i in range(0,60000,1000): c.pipe([['ZADD','z',j,'m%d'%j] for j in range(i,i+1000)])
bad=0;n=0
for rnd in range(6):
    i=0
    while True:
        r=c.pipe([['SET','r%d:%d'%(rnd,i+j),'v'*(100+37*rnd)] for j in range(500)]); i+=500
        if any(isinstance(x,Exception) for x in r) or i>400000: break
    c.pipe([['DEL','r%d:%d'%(rnd,j)] for j in range(0,i,1) if j%5])
    for t in range(40):
        k='c%d'%n; n+=1
        r=c.pipe([['ZUNIONSTORE','d',1,'z']]+[['INCR',k]]*8+[['DEL','d']])
        g=int(c.cmd('GET',k) or 0)
        ok=[x for x in r[1:9] if not isinstance(x,Exception)]
        if g!=len(ok) or ok!=list(range(1,len(ok)+1)): bad+=1; print('ANOMALIE',rnd,t,r,g) if bad<4 else 0
    print(rnd,i,'bad',bad,'/',n,str(r[0])[:60])
    c.pipe([['DEL','r%d:%d'%(rnd,j)] for j in range(0,i,1)])
