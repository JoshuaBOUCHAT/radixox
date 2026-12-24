# AMAC contre chemin normal : mêmes pipelines, réponses et état égaux. amacdiff.py SEED SECS -few
import sys,os,time
import diff,random
from rx import *
seed=int(sys.argv[1]); secs=float(sys.argv[2]); R=random.Random(seed); diff.R=R
b0=os.environ.get('RXBIN',BIN)
A=Srv(bin=b0); B=Srv(bin=b0,env={'RADIXOX_AMAC':'0'}); 
L='K'*66000
def tw(c):
    if R.random()<.02: return R.choice([['SET',R.choice(['s'+L,'s'+L+'a','s'+L[:-3]]),'v'],['GET','s'+L],['DEL','s'+L[:-3]]])
    if R.random()<.02: return ['SET',diff.key('s'),b'v','EX','1']
    if R.random()<.02: return ['EXPIRE',diff.key(),'1']
    return c
IGN={'TTL','PTTL','EXPIRETIME','PEXPIRETIME','EXPIRE'}
t0=time.time(); n=0; late=0; exp=0; served=0
def run(S,p,nr,bl):
    q=None
    if bl:
        q=S.conn(.25); q.c.sendall(enc(bl)); time.sleep(.01)
    c=S.conn(15); cut=R.random
    c.c.sendall(p); r=[c.rd() for _ in range(nr)]; c.c.close(); g=None
    if q:
        try: g=q.rd()
        except TimeoutError: g='rien'
        q.c.close()
    return r,g
while time.time()-t0<secs:
    cs=[tw(diff.gen()) for _ in range(R.choice([2,16,64,200,400]))]
    cs=[c for c in cs if c[0] not in('BLPOP','BRPOP','BLMOVE','BZPOPMIN','BRPOPLPUSH')] or [['PING']]
    p=b''.join(map(enc,cs)); bl=None
    if R.random()<.1: bl=R.choice([['BLPOP',diff.key('l'),diff.key('l'),'0'],['BZPOPMIN',diff.key('z'),'0'],['BLMOVE',diff.key('l'),diff.key('l'),'LEFT','RIGHT','0']])
    while time.time()%1>.8: time.sleep(.02)
    sec=int(time.time())
    try:
        ra,ga=run(A,p,len(cs),bl); rb,gb=run(B,p,len(cs),bl)
    except Exception as e:
        time.sleep(.3); print('CRASH',seed,type(e),e,'A',A.alive(),A.tail()[-300:],'B',B.alive(),B.tail()[-300:]); open('amac-crash-%d'%seed,'wb').write(repr((bl,cs)).encode()); break
    n+=len(cs)
    if int(time.time())!=sec: late+=1; [S.conn()('FLUSHALL') for S in (A,B)]; continue
    bad=ga!=gb; served+=ga not in(None,'rien')
    if bad: print('BLOQUE',bl,ga,gb)
    for i,(c,x,y) in enumerate(zip(cs,ra,rb)):
        if x!=y and c[0] not in IGN and diff.norm(c,x)!=diff.norm(c,y):
            print('DIFF',seed,i,'/',len(cs),[str(z)[:40] for z in c],repr(x)[:120],repr(y)[:120]); bad=True; open('amac-diff-%d'%seed,'wb').write(repr((bl,cs)).encode()); break
    if R.random()<.02: time.sleep(2.1); exp+=1
    if R.random()<.05 or bad:
        while time.time()%1>.7: time.sleep(.02)
        ca,cb=A.conn(),B.conn(); da,db=ca('DEBUG','DIGEST',str(int(time.time()))),cb('DEBUG','DIGEST',str(int(time.time())))
        if ca('DBSIZE')*0==0 and da!=db:
            x,y=diff.dump(ca),diff.dump(cb)
            if x!=y: print('ETAT',[(k[:30],str(x.get(k))[:100],str(y.get(k))[:100]) for k in set(x)|set(y) if x.get(k)!=y.get(k)][:3]); bad=True
        if bad: ca('FLUSHALL'); cb('FLUSHALL')
print('seed',seed,'n',n,'expirations',exp,'servis',served,'lots ecartes (seconde franchie)',late); A.stop(); B.stop()
