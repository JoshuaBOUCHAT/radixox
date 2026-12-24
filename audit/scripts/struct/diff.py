import sys,faulthandler; faulthandler.dump_traceback_later(int(float(sys.argv[3]))+15,exit=True); sys.path.insert(0,'/home/joshua/rust/radixox-audit/struct/target/fuzz')
from resp import *
fam=sys.argv[1]; seed=int(sys.argv[2]); T=float(sys.argv[3]); 
R=random.Random(seed); CUR=''; BUGS=0; hist=[]; 
r,_=start('rx'); v,_=start('vk')
A=[b'',b'a',b'b',b'\0',b'\xff',b':',b'ab',b'0']
def key(): return b''.join(R.choice(A) for _ in range(R.randrange(0,5)))
KS=list({key() for _ in range(6)})
big=R.choice([8,20,40,200,700,3000])
def mem():
    x=R.random()
    if x<.75: return b'm%d'%R.randrange(big)
    if x<.95: return key()
    return b'L'*R.choice([54,55,56,62,63,64,65,254,255,256,257])+b'%d'%R.randrange(4)
def sc():
    if fam=='zlex': return '7'
    return R.choice([str(R.randrange(-5,6)),str(R.randrange(100000)),'0','-0','inf','-inf','0.1','1.5','-2.25','1e20','3.0e-10','123456789012','1e300','4294967296','2147483648','-32769','32768','16777217'] )
def lim(): return R.choice([str(R.randrange(-5,6)),'(%d'%R.randrange(-5,6),'-inf','+inf','(inf','(-inf','0.1','(0','-0','5000','(70000','nan'] if R.random()<.02 else [str(R.randrange(-5,6)),'(%d'%R.randrange(-5,6),'-inf','+inf','(0','0.1','20000','(70000'])
def lex(): return R.choice([b'-',b'+',b'['+mem(),b'('+mem(),b'['+mem(),b'('+mem()])
def ix(): return R.choice([0,-1,1,-2,R.randrange(-big-3,big+3),R.randrange(-40,40),10**10,-10**10])
def many(f,mx=None):
    n=R.choice([1,1,1,2,3,8,mx or 60]); o=[]
    for _ in range(n): o+=f()
    return o
def opt(p,*a): return list(a) if R.random()<p else []
def K(): return R.choice(KS)
def limit(): return opt(.3,'LIMIT',R.randrange(0,9),R.randrange(-1,9))
def nk(): 
    n=R.randrange(1,4); return [n]+[K() for _ in range(n)]
def num(): return R.choice(['1','-1','5','9223372036854775807','-9223372036854775808','9223372036854775806','-7','0'])
def val(): return R.choice([num(),mem(),b'x'*R.choice([1,14,15,16,17,300]),'1.5','3e2',' 1','1 ','']+(['007','+4','-0'] if BUGS else [])+['1.5'])
F={}
def d(f,w,g): F.setdefault(f,[]).append((w,g))
d('str',4,lambda:['SET',K(),val()]);d('str',1,lambda:['SET',K(),val(),R.choice(['NX','XX'])])
d('str',1,lambda:['APPEND',K(),val()]);d('str',1,lambda:['SETRANGE',K(),R.choice([0,1,5,20,70]),val()]);d('str',1,lambda:['GETRANGE',K(),ix(),ix()])
d('str',1,lambda:['STRLEN',K()]);d('str',2,lambda:['INCRBY',K(),num()]);d('str',2,lambda:['DECRBY',K(),R.choice(['1','-1','5','9223372036854775807','-7'])]);d('str',1,lambda:[R.choice(['INCR','DECR']),K()])
0 and d('str',1,lambda:['INCRBYFLOAT',K(),R.choice(['1.5','-0.1','3e5','1e17','5'])]);d('str',1,lambda:['GETSET',K(),val()]);d('str',1,lambda:['GETDEL',K()])
d('str',1,lambda:['MSET']+many(lambda:[K(),val()],5));d('str',1,lambda:['MSETNX']+many(lambda:[K(),val()],3));d('str',1,lambda:['SETNX',K(),val()])
d('hash',5,lambda:['HSET',K()]+many(lambda:[mem(),val()]));d('hash',5,lambda:['HDEL',K()]+many(lambda:[mem()]));d('hash',2,lambda:['HGET',K(),mem()])
d('hash',1,lambda:['HMGET',K()]+many(lambda:[mem()]));d('hash',1,lambda:['HLEN',K()]);d('hash',1,lambda:['HINCRBY',K(),mem(),num()]);d('hash',1,lambda:['HSETNX',K(),mem(),val()])
d('hash',1,lambda:['HEXISTS',K(),mem()]);d('hash',1,lambda:['HSTRLEN',K(),mem()]);0 and d('hash',1,lambda:['HINCRBYFLOAT',K(),mem(),R.choice(['1.5','-0.1','3e5'])])
d('set',5,lambda:['SADD',K()]+many(lambda:[mem()]));d('set',5,lambda:['SREM',K()]+many(lambda:[mem()]));d('set',1,lambda:['SISMEMBER',K(),mem()]);d('set',1,lambda:['SCARD',K()])
d('set',1,lambda:['SMISMEMBER',K()]+many(lambda:[mem()]));d('set',2,lambda:['SMOVE',K(),K(),mem()]);d('set',2,lambda:['SPOP',K()])
d('zset',6,lambda:['ZADD',K()]+many(lambda:[sc(),mem()]));d('zset',2,lambda:['ZADD',K()]+R.choice([['NX'],['XX'],['GT'],['LT'],['XX','GT'],['CH','XX','LT'],['CH']])+many(lambda:[sc(),mem()]))
d('zset',1,lambda:['ZADD',K(),'INCR',sc(),mem()]);d('zset',5,lambda:['ZREM',K()]+many(lambda:[mem()]));d('zset',1,lambda:['ZINCRBY',K(),sc(),mem()])
d('zset',1,lambda:['ZSCORE',K(),mem()]);d('zset',1,lambda:['ZMSCORE',K()]+many(lambda:[mem()]));d('zset',2,lambda:[R.choice(['ZRANK','ZREVRANK']),K(),mem()]+opt(.5,'WITHSCORE'))
d('zset',2,lambda:['ZRANGE',K(),ix(),ix()]+opt(.5,'REV')+opt(.5,'WITHSCORES'));d('zset',2,lambda:['ZRANGE',K(),lim(),lim(),'BYSCORE']+opt(.5,'REV')+limit()+opt(.5,'WITHSCORES'))
d('zlex',2,lambda:['ZRANGE',K(),lex(),lex(),'BYLEX']+opt(.5,'REV')+limit());d('zset',1,lambda:['ZCOUNT',K(),lim(),lim()]);d('zlex',2,lambda:['ZLEXCOUNT',K(),lex(),lex()])
d('zset',1,lambda:['ZREMRANGEBYRANK',K(),ix(),ix()] if R.random()<.3 else ['ZREMRANGEBYRANK',K(),R.randrange(big),R.randrange(big)]);d('zset',.5,lambda:['ZREMRANGEBYSCORE',K(),lim(),lim()]);d('zlex',1,lambda:['ZREMRANGEBYLEX',K(),lex(),lex()])
d('zset',1,lambda:[R.choice(['ZPOPMIN','ZPOPMAX']),K()]+opt(.5,R.randrange(0,20)))
def zop():
    o=R.choice(['ZUNION','ZINTER','ZDIFF']); st=R.random()<.6; n=nk()
    c=[o+('STORE' if st else '')]+([K()] if st else [])+n
    if o!='ZDIFF': c+=opt(.4,'WEIGHTS',*[R.choice(['1','2','-1','0.5']) for _ in n[1:]])+opt(.4,'AGGREGATE',R.choice(['MIN','MAX','SUM']))
    return c+([] if st else opt(.7,'WITHSCORES'))
d('zset',1.5,zop);d('zset',.5,lambda:['ZINTERCARD']+nk()+opt(.5,'LIMIT',R.randrange(0,20)))
d('zset',.4,lambda:['SADD',K()]+many(lambda:[mem()]))
d('list',4,lambda:[R.choice(['LPUSH','RPUSH','LPUSHX','RPUSHX']),K()]+many(lambda:[mem()]));d('list',3,lambda:[R.choice(['LPOP','RPOP']),K()]+opt(.5,R.randrange(0,40)))
d('list',4,lambda:['LINSERT',K(),R.choice(['BEFORE','AFTER']),mem(),mem()]);d('list',3,lambda:['LREM',K(),R.randrange(-4,5),mem()]);d('list',2,lambda:['LSET',K(),ix(),mem()])
d('list',2,lambda:['LINDEX',K(),ix()]);d('list',2,lambda:['LRANGE',K(),ix(),ix()]);d('list',.6,lambda:['LTRIM',K(),R.randrange(0,30),-R.randrange(1,30)] if R.random()<.8 else ['LTRIM',K(),ix(),ix()])
d('list',2,lambda:['LPOS',K(),mem()]+opt(.5,'RANK',R.choice([1,-1,2,-2,3]))+opt(.5,'COUNT',R.randrange(0,4))+opt(.3,'MAXLEN',R.randrange(0,50)));d('list',1,lambda:['LLEN',K()])
d('list',2,lambda:['LMOVE',K(),K(),R.choice(['LEFT','RIGHT']),R.choice(['LEFT','RIGHT'])])
d('zlex',6,lambda:['ZADD',K()]+many(lambda:[sc(),mem()]));d('zlex',5,lambda:['ZREM',K()]+many(lambda:[mem()]));d('zlex',2,lambda:[R.choice(['ZRANK','ZREVRANK']),K(),mem()])
d('zlex',.5,lambda:[R.choice(['ZPOPMIN','ZPOPMAX']),K()]+opt(.5,R.randrange(0,20)))
def off(): return R.choice([R.randrange(64),R.randrange(5000),R.randrange(200000),R.randrange(3000000)][:R.choice([1,2,3,4])])
def bs(): return [R.randrange(-30,30) if R.random()<.5 else R.randrange(-40000,40000) for _ in 'ab']
d('bit',10,lambda:['SETBIT',K(),off(),R.choice([1,1,1,0])]);d('bit',2,lambda:['GETBIT',K(),off()]);d('bit',1,lambda:['BITCOUNT',K()]+R.choice([[],bs(),bs()+['BIT'],bs()+['BYTE']]))
d('bit',2,lambda:['BITPOS',K(),R.randrange(2)]+R.choice([[],bs()[:1],bs(),bs()+['BIT']]));d('bit',.5,lambda:['BITOP',R.choice(['AND','OR','XOR']),K()]+[K() for _ in range(R.randrange(1,4))])
d('bit',.2,lambda:['BITOP','NOT',K(),K()])
gen=[('DEL',lambda:['DEL',K()]),('TYPE',lambda:['TYPE',K()]),('EXISTS',lambda:['EXISTS',K(),K()]),('RENAME',lambda:['RENAME',K(),K()]),('RENAMENX',lambda:['RENAMENX',K(),K()]),
 ('EXPIRE',lambda:['EXPIRE',K(),R.choice([1000,5000,3000,-1][R.randrange(3):])]+opt(.4,R.choice(['NX','XX','LT']))),('TTL',lambda:['TTL',K()]),('PERSIST',lambda:['PERSIST',K()]),('DBSIZE',lambda:['DBSIZE'])]
bitf=fam=='bit'
def unord(c,x):
    return sorted(x,key=repr) if isinstance(x,list) else x
def norm(c,x):
    if isinstance(x,Err): return 'ERR '+x.split(' ')[0]
    if c[0] in('SMEMBERS',): return unord(c,x)
    if c[0]=='HGETALL' and isinstance(x,list): return sorted(zip(x[::2],x[1::2]))
    if c[0]=='TTL' and x>0: return (x+5)//10
    return fl(x)
def fl(x):
    if isinstance(x,list): return [fl(y) for y in x]
    if isinstance(x,bytes) and (fam=='zset' or 'FLOAT' in CUR):
        try: return float('%.14g'%float(x))+0.0
        except ValueError: return x
    return x
def dump():
    st=r.pipe([['TYPE',k] for k in KS])
    cs=[]
    for k,t in zip(KS,st):
        t=t[1]
        if t==b'hash': cs.append(['HGETALL',k])
        elif t==b'set': cs.append(['SMEMBERS',k]); cs.append(['SCARD',k])
        elif t==b'zset': cs.append(['ZRANGE',k,0,-1,'WITHSCORES'])
        elif t==b'list': cs.append(['LRANGE',k,0,-1]);cs.append(['LLEN',k])
        elif t==b'string': cs.append(['GET',k])
        elif t==b'none': cs.append(['EXISTS',k])
        else: cs.append(['BITCOUNT',k])
        cs.append(['TTL',k])
    return cs
seen={}; hist=[]; n=0; t0=time.time(); W,G=zip(*F[fam])
def cmp(cs):
    global n,CUR
    a,b=r.pipe(cs),v.pipe(cs); n+=len(cs); bad=False
    for c,x,y in zip(cs,a,b):
        CUR=str(c[0]); hist.append((c,x))
        if norm(c,x)!=norm(c,y):
            sig=(c[0],repr(type(x)),repr(type(y)))
            seen[sig]=seen.get(sig,0)+1; bad=True
            if seen[sig]<=2: print('DIFF',c if len(repr(c))<400 else repr(c)[:400],'rx=',repr(x)[:200],'vk=',repr(y)[:200],flush=True); print('   avant:',repr([h for h in hist[:-1] if set(map(repr,h[0]))&set(map(repr,[q for q in c if q in KS]))][-6:])[:1500])
            return True
    return bad
def reset():
    hist.clear()
    r('FLUSHALL');v('FLUSHALL')
while time.time()-t0<T:
    if R.random()<.02: big=R.choice([8,20,33,40,130,200,700,3000]); KS=list({key() for _ in range(R.choice([2,6]))}); reset()
    bad=False
    for _ in range(4):
        if bad: break
        cs=[]
        for _ in range(R.choice([1,5,30])):
            c=R.choice(gen)[1]() if R.random()<.06 else R.choices(G,W)[0]()
            if c[0]=='SPOP':
                bad|=cmp(cs); cs=[]
                x=r(*c)
                if isinstance(x,bytes): 
                    if v('SREM',c[1],x)!=1: print('SPOP faux',c,x); bad=True
                elif isinstance(x,Err) or v('EXISTS',c[1]): 
                    if v('TYPE',c[1])[1]==b'set': print('SPOP faux',c,x); bad=True
            else:
                cs.append(c)
                if 'STORE' in c[0]: cs.append(['ZRANGE',c[1],0,-1,'WITHSCORES'])
        bad|=cmp(cs)
    bad=bad or cmp(dump())
    if bad: reset()
print(fam,seed,n,'commandes',seen or 'aucun écart')
