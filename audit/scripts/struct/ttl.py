# TTL : expiration paresseuse et évicteur contre un modèle ; vérifié hors d'une marge autour de l'échéance.
import sys; sys.path.insert(0,'/home/joshua/rust/radixox-audit/struct/target/fuzz')
from resp import *
R=random.Random(int(sys.argv[1])); T=float(sys.argv[2]); r,_=start('rx'); t0=time.time(); n=bad=0; M={}; G=2.2
kinds={'s':['SET','v'],'h':['HSET','f','v'],'e':['SADD','m'],'z':['ZADD','1','m'],'l':['RPUSH','x'],'b':['SETBIT','3','1']}
P=[b'',b'a',b'ab',b'\0',b'\xff',b'user:',b'user:1']
def die(*a):
    global bad; bad+=1; print('ECART',*[repr(x)[:200] for x in a],flush=True)
    if bad>4: os._exit(1)
while time.time()-t0<T:
    cs=[]
    for _ in range(200):
        k=R.choice(P)+b'%d'%R.randrange(400) if R.random()<.97 else R.choice(P); x=R.random(); now=time.time()
        if x<.5:
            c=R.choice(list(kinds)); v=kinds[c]; cs+=[['DEL',k],[v[0],k,*v[1:]]]; M[k]=None
            if R.random()<.7: d=R.choice([1,2,3,5,4000]); cs.append(['EXPIRE',k,d]); M[k]=now+d
        elif x<.6: cs.append(['PERSIST',k]); M[k]=None if k in M and (M[k] is None or M[k]>now+G) else M.pop(k,None) and 'flou'
        elif x<.7: cs.append(['DEL',k]); M.pop(k,None)
        elif x<.8:
            j=R.choice(P)+b'%d'%R.randrange(400)
            if k in M and (M[k] is None or (M[k]!='flou' and M[k]>now+G)): cs.append(['RENAME',k,j]); v=M.pop(k); M[j]=v
        else: cs.append(['GET',k])
        if M.get(k,0)=='flou': cs.append(['DEL',k]); M.pop(k)
    a=time.time(); r.pipe(cs); n+=len(cs)
    ks=list(M); got=r.pipe([['EXISTS',k] for k in ks]); tt=r.pipe([['TTL',k] for k in ks]); allk=set(r('KEYS','*')); now=time.time()
    for k,e,t in zip(ks,got,tt):
        ex=M[k]
        if ex is None: ok=e==1 and t==-1 and k in allk
        elif ex>now+G: ok=e==1 and abs(t-(ex-now))<=G and k in allk
        elif ex<a-G: ok=e==0 and t==-2 and k not in allk; M.pop(k)
        else: continue
        if not ok: die(k,'exists',e,'ttl',t,'échéance dans',ex and ex-now)
    x=allk-set(ks)
    x={k for k in x if k not in M}
    if x: die('clés en trop',sorted(x)[:4])
    time.sleep(.05)
time.sleep(1); M={k:v for k,v in M.items() if v is None or v>time.time()+G}
print('ttl',sys.argv[1],n,'commandes','aucun écart' if not bad else bad, 'dbsize',r('DBSIZE'),'modele',len(M))
