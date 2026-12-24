import sys; sys.path.insert(0,'/p')
from lib import *
import threading
A=dict(x.split('=') for x in open('/proc/cmdline').read().split() if '=' in x and x.startswith('w.'))
g=lambda k,d:type(d)(A.get('w.'+k,d))
eng,mode,fs=g('eng','rx'),g('mode','always'),g('fs','ext4'); N=g("n",150); OPS=g('ops',4000); seed=g('seed',1); PIPE=g('pipe',8); VAL=g('val',100)
ENV={}
if g('direct',0): ENV['RADIXOX_MAXMEMORY']='268435456'
if g('raw',0): ENV['RADIXOX_SAVE_ZSTD']='0'
P_=[7100]
def port(): P_[0]+=1; return P_[0]
AS=g('as',mode)
def cmds(i): v='%d:'%i+'x'*(VAL+i*37%VAL); return [('INCR','ctr'),('RPUSH','l',i),('SET','k:%d'%(i%701),v),('HSET','h',i%97,i)]
def check(c):
    """n = nombre de groupes complets ; erreur si l'état n'est pas un préfixe"""
    ctr=int(c('GET','ctr') or 0); L=[int(x) for x in c('LRANGE','l',0,-1)]
    if L!=list(range(1,len(L)+1)): return None,'liste trouée len %d'%len(L)
    if len(L) not in (ctr,ctr-1): return None,'ctr %d liste %d'%(ctr,len(L))
    full_l=len(L); c.send(*[('GET','k:%d'%j) for j in range(701)]); K=[c.rd() for _ in range(701)]
    c.send(*[('HGET','h',j) for j in range(97)]); H=[c.rd() for _ in range(97)]
    # k et h : derniers i vus ; n_k ∈ {n, n-1}
    def last(arr,mod,val,n):
        for m in (n,n-1):
            if m<0: continue
            ok=all((arr[j]==(val(i) if (i:=m-((m-j)%mod))>=1 else None)) for j in range(mod))
            if ok: return m
        return None
    nk=last(K,701,lambda i:cmds(i)[2][2].encode(),full_l); 
    if nk is None: return None,'k: pas un préfixe (n=%d)'%full_l
    nh=last(H,97,lambda i:b'%d'%i,nk)
    if nh is None: return None,'h: pas un préfixe'
    if (ctr>full_l)+(full_l>nk)+(nk>nh)>1: return None,'ordre'
    return nh,None
rng=random.Random(seed); R=Rec(fs,g("mb",600)<<20)
acks=[0]*(OPS+1); acked=[0]; t0=time.monotonic(); stop=[0]
def marker():
    while not stop[0]: R.mark(n=acked[0]); time.sleep(0.004)
R.mark(n=0); th=threading.Thread(target=marker,daemon=True); th.start()
s=Srv(eng,'/mnt',mode,7001,ENV); assert s.ok,s.out()
i=0; nrw=g('rw',4); nkill=g('kills',2); saves=[]
rw=set(OPS*(j+1)//(nrw+1) for j in range(nrw)); ks=set(int(OPS*(j+0.7)/(nkill+0.3)) for j in range(nkill)) if nkill else set()
if mode!='always': ks=set()   # kill -9 : perte permise hors always, fausserait le compteur
PACE=g('pace',0.0)
while i<OPS:
    b=list(range(i+1,min(i+PIPE,OPS)+1))
    s.c.send(*[c for j in b for c in cmds(j)])
    for j in b:
        for _ in range(4):
            r=s.c.rd(); assert not isinstance(r,Exception),(r,s.out())
        acked[0]=j; acks[j]=time.monotonic()
    i=b[-1]
    if PACE: time.sleep(PACE)
    if rw&set(b): print('rewrite',s.c('BGSAVE' if mode=='dump' else 'BGREWRITEAOF'))
    if mode=='dump':
        while rw&set(b) and b'rdb_bgsave_in_progress:1' in s.c('INFO','persistence'): time.sleep(0.002)
        if rw&set(b): saves.append((i,time.monotonic()))
    if ks&set(b): s.kill(); s=Srv(eng,'/mnt',mode,7001,ENV); assert s.ok,s.out(); n,e=check(s.c); assert e is None and n==i,(n,e,i)
time.sleep(0.05); T1=time.monotonic(); s.kill(); stop[0]=1; th.join(); R.end()
fl=sum(1 for e in R.ent if e[2]&1); print(f'{eng} {mode} {fs} direct={ENV} : {OPS*4} cmd en {T1-t0:.1f}s, {len(R.ent)} entrées, {fl} flush, {len(R.marks)} marques'); 
bad=0; k=0; maxloss=0; lossops=0; tm=time.monotonic(); kinds={}
for c,m,img in states(R,N,rng,tear=bool(g('tear',1))):
    k+=1; l=loop(img)
    r=shq(f'mount -t {fs} {l} /mnt')
    if r.returncode:
        kinds['fs non montable']=kinds.get('fs non montable',0)+1; shq('losetup -d '+l); continue
    s=Srv(eng,'/mnt',mode,port(),ENV); need=0; why=None
    M=R.marks[m] if m>=0 else dict(n=0,t=t0)
    if not s.ok: why='REFUS '+s.out()[-400:]
    else:
        n,e=check(s.c)
        if e: why=e
        elif AS=='always':
            if n<M['n']: why=f"PERTE n={n} accusé={M['n']}"
        elif mode=='dump':
            need=max([a for a,t in saves if t<=M['t']],default=0)
            if n<need or n not in [0]+[a for a,_ in saves]: why=f'dump n={n} attendu>={need}'
        else:
            if n<M['n']: maxloss=max(maxloss,M['t']-acks[n+1]); lossops=max(lossops,M['n']-n)
        if not why and mode!='dump':     # une écriture puis un second redémarrage
            r=s.c('SET','apres','1'); (s.kill() if mode=='always' else (s.p.terminate(),s.p.wait())); o1=s.out()
            s=Srv(eng,'/mnt',mode,port(),ENV)
            if not s.ok or s.c('GET','apres')!=b'1' or check(s.c)[0]!=n: why='second redémarrage : SET -> %s | premier : %s | second : %s'%(r,o1[-500:],s.out()[-300:])
    if why:
        bad+=1; w=why[:40]; kinds[w]=kinds.get(w,0)+1
        if bad<=g('show',4): print('MAUVAIS cut',c,'marque',m,why); print(shq('ls -la /mnt /mnt/appendonlydir').stdout.decode())
    s.kill(); shq('umount /mnt'); shq('losetup -d '+l)
if g('nest',0):   # panne PENDANT la reprise d'un état déjà en panne
    tot=nb=0
    for c,m,img in states(R,g('nest',0),random.Random(seed+99)):
        size=R.size; im0='/tmp/n0.img'; sparse(img,im0,size); l=loop(im0)
        if shq(f'mount -t {fs} {l} /mnt').returncode: shq('losetup -d '+l); continue
        s=Srv(eng,'/mnt',mode,port(),ENV); n0=check(s.c)[0] if s.ok else None; s.kill(); shq('umount /mnt'); shq('losetup -d '+l)
        if n0 is None: print('NEST refus initial'); nb+=1; continue
        R2=Rec(fs,size,img,tag='2'); s=Srv(eng,'/mnt',mode,port(),ENV); s.kill(); R2.end()
        for c2,m2,im2 in states(R2,g('nsub',12),random.Random(c)):
            tot+=1; l=loop(im2)
            if shq(f'mount -t {fs} {l} /mnt').returncode: shq('losetup -d '+l); tot-=1; continue
            s=Srv(eng,'/mnt',mode,port(),ENV); n=check(s.c) if s.ok else ('REFUS',s.out()[-200:]); s.kill(); shq('umount /mnt'); shq('losetup -d '+l)
            if n[1] or n[0]!=n0: nb+=1; print('MAUVAIS NEST',c,c2,n,'attendu',n0)
        R2.f.close()
    print(f'RESULTAT NEST {eng} {mode} {fs} : {tot} pannes pendant la reprise, {nb} mauvaises')
print(f'RESULTAT {eng} {mode} {fs} seed={seed} : {k} états, {bad} mauvais, {kinds}, perte max {maxloss*1000:.0f} ms / {lossops} groupes, {time.monotonic()-tm:.0f}s')
