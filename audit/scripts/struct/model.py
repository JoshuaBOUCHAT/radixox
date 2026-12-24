# Modèle Python : bits, arbre des clés (KRANGE/KEYS/SCAN), SSCAN/HSCAN/ZSCAN sous écritures.
import sys; sys.path.insert(0,'/home/joshua/rust/radixox-audit/struct/target/fuzz')
from resp import *
import fnmatch
mode=sys.argv[1]; R=random.Random(int(sys.argv[2])); T=float(sys.argv[3]); r,_=start('rx'); t0=time.time(); n=0; bad=0
def die(*a):
    global bad; bad+=1; print('ECART',*[repr(x)[:300] for x in a],flush=True)
    if bad>=4: print(mode,sys.argv[2],n,'arrêt'); os._exit(1)
def eq(w,got,want):
    if got!=want: die(w,'rx',got,'modele',want)
if mode=='bit':
    M={b'x':set(),b'y':set(),b'z':set()}
    def ln(s): return max(s)//8+1 if s else 0
    while time.time()-t0<T:
        k=R.choice(list(M)); s=M[k]; span=R.choice([64,4096,70000,3000000]); cs=[]; w=[]
        for _ in range(R.choice([1,50,300])):
            o=R.randrange(span); v=R.random()<R.choice([.3,.9])
            cs.append(['SETBIT',k,o,int(v)]); w.append(int(o in s)); (s.add if v else s.discard)(o)
        eq((k,'setbit'),r.pipe(cs),w); n+=len(cs)
        if R.random()<.15:
            op=R.choice(['AND','OR','XOR','NOT']); d=R.choice(list(M)); src=[R.choice(list(M)) for _ in range(1 if op=='NOT' else R.randrange(1,4))]
            L=max(ln(M[x]) for x in src); a=set(M[src[0]])
            if op=='NOT': a=set(range(L*8))-a if L<20000 else None
            else:
                for x in src[1:]: a={'AND':a.__and__,'OR':a.__or__,'XOR':a.__xor__}[op](M[x])
            if a is not None: eq((op,d,src),r('BITOP',op,d,*src),L); M[d]=set(a); s=M[k]
        if R.random()<.1: r('DEL',k); s.clear()
        srt=sorted(s)
        eq((k,'count'),r('BITCOUNT',k),len(s)); eq((k,'exists'),r('EXISTS',k),int(bool(s)))
        for _ in range(5):
            u=R.choice(['BYTE','BIT']); tot=ln(s)*(1 if u=='BYTE' else 8); a,b=[R.randrange(-tot-3,tot+4) for _ in 'ab']
            x=max(0,a+tot if a<0 else a); y=max(0,b+tot if b<0 else b); y=min(y,tot-1); m=8 if u=='BYTE' else 1
            vide=x>y or not s; lo,hi=x*m,(y+1)*m
            eq((k,'count',a,b,u),r('BITCOUNT',k,a,b,u),0 if vide or (a<0 and b<0 and a>b) else sum(lo<=q<hi for q in srt))
            if s: eq((k,'pos1',a,b,u),r('BITPOS',k,1,a,b,u),-1 if vide else next((q for q in srt if lo<=q<hi),-1)); eq((k,'pos0',a,b,u),r('BITPOS',k,0,a,b,u),-1 if vide else next((q for q in range(lo,hi) if q not in s),-1))
        n+=16
elif mode=='keys':
    A=[b'',b'a',b'b',b'\0',b'\xff',b'a:',b'ab',b'long-prefix-commun-']
    big=[bytes([i]) for i in range(256)]
    def key():
        x=b''.join(R.choice(A) for _ in range(R.randrange(0,5)))
        return x+R.choice(big) if R.random()<.5 else x
    M={}
    while time.time()-t0<T:
        cs=[]
        for _ in range(R.choice([5,60,400])):
            k=key(); x=R.random()
            if x<.5: cs.append(['SET',k,b'v'+k]); M[k]=b'v'+k
            elif x<.55: cs.append(['HSET',k,'f','v']) if k not in M else None; M.setdefault(k,None)
            elif x<.93: cs.append(['DEL',k]); M.pop(k,None)
            else:
                b=key()
                if k in M: cs.append(['RENAME',k,b]); v=M.pop(k); M[b]=v
        cs=[c for c in cs if c]; r.pipe(cs); n+=len(cs)
        eq('dbsize',r('DBSIZE'),len(M)); srt=sorted(M); strs=[k for k in srt if M[k] is not None]
        for _ in range(4):
            p=R.choice([b'',key(),key()[:R.randrange(3)]]); f=R.choice([b'',key(),R.choice(srt) if srt else b'']); c=R.choice([1,2,7,64,1000])
            for rev in (0,1):
                want=[k for k in strs if k.startswith(p) and (not f or (k<f if rev else k>f))]
                if rev: want.reverse()
                want=want[:c]; got=r('KREVRANGE' if rev else 'KRANGE',p,f,c)
                if isinstance(got,Err): die('krange',got); continue
                if got and isinstance(got[0],list): got=[y for x in got for y in x]
                eq(('krange',p,f,c,rev),got,[y for k in want for y in (k,M[k])])
            # glob au hasard : (motif, expression régulière équivalente)
            import re
            g=[]; 
            for _ in range(R.randrange(1,5)):
                c0=R.choice([b'a',b'b',b':',b'\0',b'\xff',b'-',b'l']); z=R.random()
                if z<.3: g.append((b'*',b'(?s:.*)'))
                elif z<.45: g.append((b'?',b'(?s:.)'))
                elif z<.6: g.append((b'[ab:]',b'[ab:]'))
                elif z<.7: g.append((b'[^a]',b'[^a]'))
                elif z<.8: g.append((b'[z-a]',b'[a-z]'))
                else: g.append((b'\\'+c0,re.escape(c0)))
            pat=b''.join(x for x,_ in g); rx=re.compile(b''.join(x for _,x in g)); want=[k for k in srt if rx.fullmatch(k)]
            eq(('keys',pat),sorted(r('KEYS',pat)),want)
            cu,go=b'0',[]
            while 1:
                cu,ks=r('SCAN',cu,'MATCH',pat,'COUNT',500); go+=ks
                if cu==b'0': break
            eq(('scan match',pat),go,want)
        cur,got,g=b'0',[],0
        cnt=R.choice([1,3,50,5000])
        if cnt>1 or len(M)<400:
            while 1:
                cur,ks=r('SCAN',cur,'COUNT',cnt); got+=ks; g+=1
                if cur==b'0' or g>len(M)+5: break
            eq(('scan',cnt),got,srt); n+=g
        if R.random()<.03: r('FLUSHALL'); M.clear()
elif mode=='scan':
    while time.time()-t0<T:
        N=R.choice([5,40,300,3000]); K=R.choice(['SSCAN','HSCAN','ZSCAN','SCAN']); r('FLUSHALL')
        def add(m): return {'SSCAN':['SADD','k',m],'HSCAN':['HSET','k',m,'v'],'ZSCAN':['ZADD','k',R.choice([1,2,hash(m)%1000]),m],'SCAN':['SET',m,'v']}[K]
        def rem(m): return {'SSCAN':['SREM','k',m],'HSCAN':['HDEL','k',m],'ZSCAN':['ZREM','k',m],'SCAN':['DEL',m]}[K]
        stable=[b'%s%d'%(R.choice([b's',b'\0',b'\xff']),i) for i in range(N)]; r.pipe([add(m) for m in stable]); live=set()
        cur,got,g=b'0',[],0; cnt=R.choice([1,3,10,100])
        while 1:
            a=['SCAN',cur] if K=='SCAN' else [K,'k',cur]; x=r(*a,'COUNT',cnt)
            if isinstance(x,Err): die(K,x); break
            cur,ks=x; got+=ks[::2] if K in('HSCAN','ZSCAN') else ks; g+=1
            if cur==b'0': break
            if g>4*N+500: die(K,'sans fin',N,cnt,g); break
            if g<2*N:
                w=[]
                for _ in range(R.choice([0,1,6,200 if g%50==0 else 0])):
                    m=b'v%d'%R.randrange(N); w.append(add(m) if R.random()<.5 else rem(m))
                if w: r.pipe(w); n+=len(w)
        n+=g; miss=set(stable)-set(got)
        if miss: die(K,'membres stables oubliés',N,cnt,sorted(miss)[:5],len(miss))
        dup=[m for m in stable if got.count(m)>1] if N<=300 else []
        if dup: die(K,'doublons',N,cnt,dup[:5])
print(mode,sys.argv[2],n,'commandes','aucun écart' if not bad else bad)
