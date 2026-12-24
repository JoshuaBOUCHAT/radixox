# Convergence sur le binaire sans libc : maître (AOF) -> réplica (AOF), redémarrages kill -9, éviction.
import sys; sys.path.insert(0,'/home/joshua/rust/radixox-audit/aof/target/w')
from lib import *
import re
src=open('/home/joshua/rust/radixox-audit/aof/radixox/src/uring/tests/journal_audit.rs').read()
T=re.findall(r'"((?:[^"\\]|\\.)*)"',src[src.index('const TEMPLATES'):src.index('/// Bloquantes')])
B=re.findall(r'"([^"]*)"',src[src.index('const BLOCKING'):src.index('fn fill(')])
K=["s","s1","s12","l","l1","l2","z","z1","z12","h","h1","b","b1","k","k1","k12","k13"]
def fill(r,t,maxm):
    def one(m):
        c=m.group(1)
        if c in 'kslzhb':
            a,n={'k':(0,17),'s':(0,3),'l':(3,3),'z':(6,3),'h':(9,2),'b':(11,2)}[c]
            k=K[a+r.randrange(n)]; return k+(':%d'%r.randrange(400) if maxm else '')
        if c=='m': return 'm%d'%r.randrange(30)
        if c=='v': return r.choice([str(r.randrange(1000)),'x'*r.randrange(1,3000),'v%d'%r.randrange(8),'v%d'%r.randrange(8), 'y'*20000 if r.random()<.3 else 'q'])
        if c=='G': return 'g'*(20000+r.randrange(3))
        if c=='n': return str(r.randrange(9)-3)
        if c=='f': return r.choice(["0.1","-2.5","1e10","3","0.30000000000000004","-0"])
        if c=='t': return str(1+r.randrange(4))
        if c=='T': return str(int(time.time())+r.randrange(6)-1)
        if c=='o': return str(r.randrange(70))
    return re.sub(r'\{(\w)\}',one,t).split(' ')
def dump(c):
    ks=sorted(c.cmd('KEYS','*')); out={}
    for k in ks:
        t=c.cmd('TYPE',k)
        v={b'none':lambda:None,b'bitset':lambda:c.pipe([['BITCOUNT',k]]+[['GETBIT',k,i] for i in list(range(70))+[100*j for j in range(70)]]),b'string':lambda:c.cmd('GET',k),b'hash':lambda:sorted(zip(*[iter(c.cmd('HGETALL',k))]*2)),b'set':lambda:sorted(c.cmd('SMEMBERS',k)),
           b'list':lambda:c.cmd('LRANGE',k,0,-1),b'zset':lambda:c.cmd('ZRANGE',k,0,-1,'WITHSCORES')}[t]()
        out[k]=(t,v,c.cmd('EXPIRETIME',k))
    return out
def diff(a,b): 
    d=[k for k in set(a)|set(b) if a.get(k)!=b.get(k)]
    return [(k,str(a.get(k))[:120],str(b.get(k))[:120]) for k in d[:4]],len(d)
def info(c):
    x=c.cmd('INFO')
    if isinstance(x,Exception): raise Exception('INFO refusé : %s'%x)
    return dict(l.split(':',1) for l in x.decode().split('\r\n') if ':' in l)
def info_(c):
    return dict(l.split(':',1) for l in c.cmd('INFO').decode().split('\r\n') if ':' in l)
def run(seed,secs,maxm,fsync):
    r=random.Random(seed); D='/tmp/claude-1000/aof-fuzz-%d'%os.getpid(); shutil.rmtree(D,ignore_errors=True)
    env=dict(RADIXOX_APPENDONLY='yes',RADIXOX_APPENDFSYNC=fsync,RADIXOX_AUTO_AOF_REWRITE_PERCENTAGE='100',RADIXOX_AUTO_AOF_REWRITE_MIN_SIZE='3mb')
    if maxm: env.update(RADIXOX_MAXMEMORY='96mb',RADIXOX_MAXMEMORY_POLICY=r.choice(['allkeys-random','volatile-ttl']),RADIXOX_REPL_BACKLOG_MB='2')
    rp=freeport(); m=Srv(D+'/m',RADIXOX_REPLICATE='127.0.0.1:%d'%rp,**env)
    renv=dict(RADIXOX_APPENDONLY='yes',RADIXOX_APPENDFSYNC=fsync); rep=Srv(D+'/r',port=rp,**renv)
    c=[m.conn() for _ in range(3)]; b=m.conn(); end=time.time()+secs; n=0; errs={}; killed=0
    try:
        while time.time()<end:
            for x in c:
                cm=[fill(r,r.choice(T),maxm) for _ in range(r.randrange(1,60))]
                if maxm: cm+=[['SET','k:%d'%r.randrange(200000),'w'*r.randrange(400,1400)]+(['EX','1000'] if r.random()<.5 else []) for _ in range(200)]
                n+=len(cm); rr=x.pipe(cm)
                for q in rr:
                    if isinstance(q,Exception): errs[str(q)[:40]]=errs.get(str(q)[:40],0)+1
            if r.random()<.3 : b.cmd(*fill(r,r.choice(B)[:-1]+'0.01',maxm))
            if r.random()<.01: c[0].cmd('BGREWRITEAOF')
            if r.random()<.004 and killed<4: rep.kill(); rep.start(); killed+=1
        cc=c[0]; rc=rep.conn()
        for i in range(600):
            a=info(cc); q=info(rc)
            if a.get('connected_replicas')=='1' and a.get('repl_seq')==q.get('repl_seq') and a['aof_pending_bytes']=='0': break
            time.sleep(.1)
        else: return 'PAS A JOUR %s %s'%({k:v for k,v in a.items() if 'repl' in k},{k:v for k,v in q.items() if 'repl' in k})
        # plus rien n'expire : on garde l'état après la dernière échéance courte
        time.sleep(6); cc.cmd('DEL','rien'); cc.cmd('SADD','horloge','1'); cc.cmd('WAIT',1,5000); A=dump(cc); R=dump(rc)
        if A!=R: return 'REPLICA %s'%(diff(A,R),)
        ev=a.get('evicted_keys'); sz=(a.get('sync_full'),a.get('sync_partial_ok'))
        cc.cmd('CONFIG','SET','x','y') 
        m.kill(); rep.kill(); m.env.pop('RADIXOX_REPLICATE'); m.start(); rep.start()
        for name,s in (('MAITRE relu',m),('REPLICA relu',rep)):
            X=dump(s.conn())
            if X!=A: return '%s %s'%(name,diff(A,X))
        return 'ok %d commandes, %d clés, évincées %s, syncs %s, réplica tué %d'%(n,len(A),ev,sz,killed)
    finally:
        for s in (m,rep):
            if s.p.poll() is None: s.kill()
        shutil.rmtree(D,ignore_errors=True)
for i in range(int(sys.argv[1]),int(sys.argv[2])):
    print(i,run(i,float(sys.argv[3]),i%2==1,['always','everysec','continuous'][i%3]),flush=True)
