# fuzz différentiel : diff.py SEED SECS [mode one|pipe]
from rx import *
import random,re
seed=int(sys.argv[1]); secs=float(sys.argv[2])
R=random.Random(seed)
M='18446744073709551615';I='-9223372036854775808';J='9223372036854775807'
TY='s n h t l z'.split()
bases=['','a','ab','abc','k\x00','k\xff','k\x00\x00','\x00','\xff\xff','x'*63,'x'*64,'x'*65,'x'*300,'{r}','user:1','user:10','user:100']
def key(t=None):
    t=t or R.choice(TY) if R.random()<.93 else R.choice(TY)
    return (t+R.choice(bases)).encode('latin1')
VAL=['','a','b','0','1','-1','10','007','+5',' 1','1 ','1.5','-0','-0.0','abc','x'*14,'x'*15,'x'*16,'x'*64,'x'*3000,'\x00','\xff\xfe','\r\n',J,I,'9223372036854775808','1e3','3.0','inf','nan','é']
def val(): return R.choice(VAL).encode('latin1') if R.random()<.8 else str(R.randint(-1000,1000)).encode()
def mem(): return R.choice(VAL[:22]+['m%d'%i for i in range(12)]).encode('latin1')
def ints(): return R.choice(['0','1','-1','2','-2','3','5','-5','100','-100',J,I,'abc','','1.0','9223372036854775808','-9223372036854775809']) if R.random()<.5 else str(R.randint(-6,6))
def score(): return R.choice(['0','-0','1','2','-1','1.5','inf','-inf','+inf','1e308','-1e308','5e-324','0.1','0.2','0.30000000000000004','1e17','123456789012345678','3.0','nan','abc','','1e400','0x10'][:R.choice([14,14,14,23])])
def bnd(): return R.choice(['','('])+score()
def lex(): return R.choice(['-','+','[','(','[a','(a','[m1','(m5','[x','[\xff','a','']).encode('latin1')
def glob(): return R.choice(['*','s*','*a*','?a','[shz]*','*[^a]','\\s*','t[a-c]*','','*1','user*','s\\','[','[a','[^','x[]a]*','*\x00*','h?*','[c-a]*','[]','[^]*','l[a-]*','**b','*x*x*x*'])
def fl(*o): return [R.choice(o)]
def opt(p,f): return f() if R.random()<p else []
def many(f,n=4): return [f() for _ in range(R.randint(1,n))]
def ttl(): return R.choice(['100','1000','5000','0','-1','abc',J,I,'99999999999'])
G={}
def g(n,w=1): 
    def d(f): G[n]=(f,w); return f
    return d
S=lambda n,f,w=1: G.__setitem__(n,(f,w))
S('SET',lambda:[key('s'),val()]+opt(.2,lambda:R.choice([['EX',ttl()],['PX','100000'],['NX'],['XX'],['EX','100','NX'],['XX','EX','100'],['FOO'],['EX']])),6)
S('GET',lambda:[key('s')],5);S('GETSET',lambda:[key('s'),val()]);S('GETDEL',lambda:[key('s')]);S('SETNX',lambda:[key('s'),val()])
S('SETEX',lambda:[key('s'),ttl(),val()]);S('PSETEX',lambda:[key('s'),R.choice(['100000','0','-1','x']),val()])
S('MSET',lambda:sum([[key('s'),val()] for _ in range(R.randint(1,4))],[])+opt(.05,lambda:['x']));S('MSETNX',lambda:sum([[key('s'),val()] for _ in range(R.randint(1,3))],[]))
S('MGET',lambda:many(key),2);S('STRLEN',lambda:[key('s')]);S('APPEND',lambda:[key('s'),val()],2)
S('GETRANGE',lambda:[key('s'),ints(),ints()],2);S('SETRANGE',lambda:[key('s'),R.choice(['0','1','5','70','-1','x',I,J,'536870912']),val()],2);S('SUBSTR',lambda:[key('s'),ints(),ints()])
S('INCR',lambda:[key('n')],3);S('DECR',lambda:[key('n')],2);S('INCRBY',lambda:[key('n'),ints()],2);S('DECRBY',lambda:[key('n'),ints()],2)
S('INCRBYFLOAT',lambda:[key('n'),R.choice(['1','0.5','-0.5','3','1e2','inf','nan','x','-1.25'])],1)
S('DEL',lambda:many(key,2));S('UNLINK',lambda:[key()]);S('EXISTS',lambda:many(key));S('TYPE',lambda:[key()]);S('TOUCH',lambda:many(key))
S('RENAME',lambda:[key(),key()]);S('RENAMENX',lambda:[key(),key()]);S('PERSIST',lambda:[key()]);S('TTL',lambda:[key()],2)
S('EXPIRE',lambda:[key(),ttl()]+opt(.4,lambda:fl('NX','XX','GT','LT','ZZ')));S('PEXPIRE',lambda:[key(),R.choice(['100000','0','-1',J,I])]);S('EXPIREAT',lambda:[key(),R.choice(['4000000000','1','0','-1',J])]);S('PEXPIREAT',lambda:[key(),R.choice(['4000000000000','1','-1'])]);S('EXPIRETIME',lambda:[key()])
S('GETEX',lambda:[key('s')]+opt(.7,lambda:R.choice([['PERSIST'],['EX',ttl()],['PX','100000'],['EXAT','4000000000'],['ZZ']])))
S('KEYS',lambda:[glob()],2);S('DBSIZE',lambda:[]);S('RANDOMKEY',lambda:[],.0)
S('HSET',lambda:[key('h')]+sum([[mem(),val()] for _ in range(R.randint(1,4))],[])+opt(.05,lambda:['x']),5);S('HMSET',lambda:[key('h'),mem(),val()]);S('HSETNX',lambda:[key('h'),mem(),val()])
S('HGET',lambda:[key('h'),mem()],3);S('HMGET',lambda:[key('h')]+many(mem));S('HDEL',lambda:[key('h')]+many(mem),2);S('HLEN',lambda:[key('h')]);S('HSTRLEN',lambda:[key('h'),mem()]);S('HEXISTS',lambda:[key('h'),mem()])
S('HGETALL',lambda:[key('h')]);S('HKEYS',lambda:[key('h')]);S('HVALS',lambda:[key('h')]);S('HINCRBY',lambda:[key('h'),mem(),ints()],2);S('HINCRBYFLOAT',lambda:[key('h'),mem(),R.choice(['1','0.5','x','inf'])])
S('SADD',lambda:[key('t')]+many(mem,6),5);S('SREM',lambda:[key('t')]+many(mem),3);S('SISMEMBER',lambda:[key('t'),mem()]);S('SMISMEMBER',lambda:[key('t')]+many(mem));S('SCARD',lambda:[key('t')]);S('SMEMBERS',lambda:[key('t')]);S('SMOVE',lambda:[key('t'),key('t'),mem()])
for c in('SUNION','SINTER','SDIFF'): S(c,lambda:[key('t') for _ in range(R.randint(1,3))]); S(c+'STORE',lambda:[key('t') for _ in range(R.randint(2,4))])
S('SINTERCARD',lambda:[R.choice(['1','2','0','x','3']),key('t'),key('t')]+opt(.3,lambda:['LIMIT',ints()]))
for c in('LPUSH','RPUSH'): S(c,lambda:[key('l')]+many(val),3); S(c+'X',lambda:[key('l')]+many(val))
for c in('LPOP','RPOP'): S(c,lambda:[key('l')]+opt(.4,lambda:[ints()]),2)
S('LLEN',lambda:[key('l')]);S('LRANGE',lambda:[key('l'),ints(),ints()],3);S('LINDEX',lambda:[key('l'),ints()]);S('LSET',lambda:[key('l'),ints(),val()]);S('LTRIM',lambda:[key('l'),ints(),ints()]);S('LREM',lambda:[key('l'),ints(),val()]);S('LINSERT',lambda:[key('l'),R.choice(['BEFORE','AFTER','x']),val(),val()])
S('LPOS',lambda:[key('l'),val()]+opt(.4,lambda:['RANK',ints()])+opt(.4,lambda:['COUNT',ints()])+opt(.3,lambda:['MAXLEN',ints()]));S('LMOVE',lambda:[key('l'),key('l'),R.choice(['LEFT','RIGHT','x']),R.choice(['LEFT','RIGHT'])],2);S('RPOPLPUSH',lambda:[key('l'),key('l')])
S('BLPOP',lambda:[key('l'),key('l'),R.choice(['0.01','x','-1','nan','inf'])],.5);S('BRPOP',lambda:[key('l'),'0.01'],.5);S('BLMOVE',lambda:[key('l'),key('l'),'LEFT','RIGHT','0.01'],.3);S('BZPOPMIN',lambda:[key('z'),'0.01'],.3);S('BRPOPLPUSH',lambda:[key('l'),key('l'),'0.01'],.3)
S('ZADD',lambda:[key('z')]+opt(.35,lambda:R.sample(['NX','XX','GT','LT','CH','INCR'],R.randint(1,2)))+sum([[score(),mem()] for _ in range(R.choice([1,1,2,4]))],[]),6)
S('ZINCRBY',lambda:[key('z'),score(),mem()],2);S('ZREM',lambda:[key('z')]+many(mem),2);S('ZSCORE',lambda:[key('z'),mem()]);S('ZMSCORE',lambda:[key('z')]+many(mem));S('ZCARD',lambda:[key('z')]);S('ZCOUNT',lambda:[key('z'),bnd(),bnd()]);S('ZLEXCOUNT',lambda:[key('z'),lex(),lex()])
for c in('ZRANK','ZREVRANK'): S(c,lambda:[key('z'),mem()]+opt(.3,lambda:['WITHSCORE']))
lim=lambda:['LIMIT',ints(),ints()]; ws=lambda:['WITHSCORES']
S('ZRANGE',lambda:[key('z')]+R.choice([lambda:[ints(),ints()]+opt(.2,lambda:['REV']),lambda:[bnd(),bnd(),'BYSCORE']+opt(.3,lambda:['REV'])+opt(.3,lim),lambda:[lex(),lex(),'BYLEX']+opt(.3,lambda:['REV'])+opt(.3,lim)])()+opt(.4,ws),4)
S('ZREVRANGE',lambda:[key('z'),ints(),ints()]+opt(.4,ws));S('ZRANGEBYSCORE',lambda:[key('z'),bnd(),bnd()]+opt(.4,ws)+opt(.3,lim));S('ZREVRANGEBYSCORE',lambda:[key('z'),bnd(),bnd()]+opt(.4,ws)+opt(.3,lim));S('ZRANGEBYLEX',lambda:[key('z'),lex(),lex()]+opt(.3,lim));S('ZREVRANGEBYLEX',lambda:[key('z'),lex(),lex()])
S('ZREMRANGEBYRANK',lambda:[key('z'),ints(),ints()]);S('ZREMRANGEBYSCORE',lambda:[key('z'),bnd(),bnd()]);S('ZREMRANGEBYLEX',lambda:[key('z'),lex(),lex()])
for c in('ZPOPMIN','ZPOPMAX'): S(c,lambda:[key('z')]+opt(.4,lambda:[ints()]))
def zs(store,diff=0):
    def f():
        n=R.randint(1,3); r=([key('z')] if store else [])+[str(n) if R.random()<.95 else ints()]+[key(R.choice('zzt')) for _ in range(n)]
        if not diff: r+=opt(.4,lambda:['WEIGHTS']+[score() for _ in range(n)])+opt(.4,lambda:['AGGREGATE',R.choice(['SUM','MIN','MAX','x'])])
        if not store: r+=opt(.5,ws)
        return r
    return f
for c in('ZUNION','ZINTER'): S(c,zs(0)); S(c+'STORE',zs(1))
S('ZDIFF',zs(0,1));S('ZDIFFSTORE',zs(1,1));S('ZINTERCARD',lambda:['2',key('z'),key('z')]+opt(.3,lambda:['LIMIT',ints()]));S('ZRANGESTORE',lambda:[key('z'),key('z'),ints(),ints()])
S('ECHO',lambda:[val()]);S('PING',lambda:opt(.5,lambda:[val()]));S('FLUSHDB',lambda:[],.03);S('SELECT',lambda:['0'],.1)
UNORD={'KEYS','SMEMBERS','SUNION','SINTER','SDIFF','HKEYS','HVALS','HGETALL'}
for c in('SUNION','SINTER','SDIFF','SUNIONSTORE','SINTERSTORE','SDIFFSTORE','SINTERCARD','ZRANGESTORE'): G.pop(c)
names=list(G); ws_=[G[n][1] for n in names]
def norm(cmd,r):
    n=cmd[0]
    if isinstance(r,Err): 
        return 'ERR' if '-m' not in sys.argv else r
    if n in('ZSCORE','ZINCRBY') or 0: 
        try: return float(r)
        except: return r
    if n in UNORD and isinstance(r,list):
        if n=='HGETALL': return sorted(zip(r[::2],r[1::2]))
        return sorted(r)
    if isinstance(r,list): return [norm(('',),x) if isinstance(x,list) else fnum(x) for x in r]
    return r
def fnum(x):
    if isinstance(x,bytes) and re.fullmatch(rb'-?(inf|\d+(\.\d+)?([eE][+-]?\d+)?)',x):
        return float(x)
    return x
def dump(c):
    d={}
    for k in sorted(c('KEYS','*')):
        t=c('TYPE',k)
        d[k]=(t,{b'+string':lambda:c('GET',k),b'+hash':lambda:norm(('HGETALL',),c('HGETALL',k)),b'+set':lambda:sorted(c('SMEMBERS',k)),b'+list':lambda:c('LRANGE',k,0,-1),b'+zset':lambda:[fnum(x) for x in c('ZRANGE',k,0,-1,'WITHSCORES')]}.get(t,lambda:None)(),c('TTL',k)>=0)
    return d
FEW='-few' in sys.argv; NM=int(os.environ.get('NM','45'))
if FEW:
    bases[:]=['','a','ab','x'*70]
    def mem(): return b'm%d'%R.randint(0,NM)
    def score(): return R.choice(['0','0','0','1','1','2'])
    many_=many
    def many(f,n=4): return [f() for _ in range(R.choice([1,1,2,5,30]))]
    def zadd(): return [key('z')]+opt(.15,lambda:R.sample(['NX','XX','GT','LT','CH'],1))+sum([[score(),mem()] for _ in range(R.choice([1,1,1,2,8,40,NM]))],[])
    S('ZADD',zadd,10);S('ZREM',lambda:[key('z')]+many(mem),5);S('SADD',lambda:[key('t')]+many(mem),5);S('SREM',lambda:[key('t')]+many(mem),4)
    S('HSET',lambda:[key('h')]+sum([[mem(),val()] for _ in range(R.choice([1,1,2,30]))],[]),5);S('HDEL',lambda:[key('h')]+many(mem),4)
    S('RPUSH',lambda:[key('l')]+many(val),4);S('DEL',lambda:many_(key,2),3);S('RENAME',lambda:[key(),key()],2);S('FLUSHDB',lambda:[],.1)
    S('ZPOPMIN',lambda:[key('z'),R.choice(['1','3','20','60'])],2);S('ZINCRBY',lambda:[key('z'),R.choice(['0','1','-1']),mem()],4)
    S('ZREMRANGEBYRANK',lambda:[key('z'),ints(),ints()],1.5);S('PEXPIRE',lambda:[key(),R.choice(['0','-1','100000'])],2)
    names=list(G); ws_=[G[n][1] for n in names]
def known(c,x,y):
    n=c[0]; a=c[1:]
    if n in('TTL','EXPIRETIME') and isinstance(x,int) and isinstance(y,int) and abs(x-y)<=1 and x>0: return 1
    if n=='LPOS' and I.encode() in a: return 1
    if n=='KEYS' and b'[a-]' in a[0]: return 1
    if n in('INCR','DECR','INCRBY','DECRBY','HINCRBY') and isinstance(y,Err) and b'integer' in y and isinstance(x,int): return 1
    if n in('INCRBYFLOAT','HINCRBYFLOAT') and not isinstance(x,Err) and not isinstance(y,Err): return 1
    if n=='ZADD' and isinstance(x,bytes) and isinstance(y,bytes) and not isinstance(x,Err) and not isinstance(y,Err) and float(x)==float(y): return 1
    if n=='LREM' and a[1:2]==[I.encode()]: return 1
    if n in('LPOP','RPOP','ZPOPMIN','ZPOPMAX') and a[-1]==b'9223372036854775808': return 1
    if n=='LINDEX' and y is None and isinstance(x,Err): return 1
    if n=='DECRBY' and a[1]==I.encode(): return 1
    if any(z in(b'0x10',b'(0x10',b'1e400',b'(1e400') for z in a): return 1
    return 0
def gen():
    n=R.choices(names,ws_)[0]; a=G[n][0]()
    if 'LEX' in n or 'BYLEX' in a: a[0]='Y'+R.choice(['','a'])
    elif R.random()<.06 and not FEW: n='ZADD'; a=['Y'+R.choice(['','a'])]+sum([['0',mem()] for _ in range(3)],[])
    if R.random()<.01 and a: a=a[:-1]
    return [n]+[x.encode('latin1') if isinstance(x,str) else x for x in a]
if __name__=='__main__':
    A=Srv(bin=os.environ.get('RXBIN',BIN)); B=Srv(bin='valkey'); a=A.conn(8); b=B.conn(8); t0=time.time(); n=0; seen={}; hist=[]
    while time.time()-t0<secs:
        W=R.choice([64,200,400] if FEW else [1,2,8,64,200]); cs=[gen() for _ in range(W)]; hist=(hist+cs)[-400:]
        p=b''.join(map(enc,cs))
        try: a.c.sendall(p); ra=[a.rd() for _ in cs]
        except Exception as e: 
            time.sleep(.1); print('CRASH/HANG seed',seed,type(e),A.alive(),A.tail()); open('crash-%d'%seed,'wb').write(repr(hist).encode()); break
        b.c.sendall(p); rb=[b.rd() for _ in cs]; n+=W; bad=False
        for c,x,y in zip(cs,ra,rb):
            if norm(c,x)!=norm(c,y):
                bad=True
                if known(c,x,y): break
                k=(c[0],str(norm(c,x))[:25] if isinstance(x,Err) or isinstance(y,Err) else 'val')
                kk=(c[0],isinstance(x,Err),isinstance(y,Err)); seen[kk]=seen.get(kk,0)+1
                if seen[kk]<=2: print(c[0],[bytes(z)[:30] for z in c[1:]],'\n    RX',repr(x)[:160],'\n    VK',repr(y)[:160],flush=True)
                break
        if not bad and R.random()<.05:
            da,db=dump(a),dump(b)
            if da!=db:
                bad=True; print('STATE',[(k,da.get(k),db.get(k)) for k in set(da)|set(db) if da.get(k)!=db.get(k)][:2])
        if bad: a('FLUSHALL'); b('FLUSHALL')
    print('seed',seed,'n',n,{k:v for k,v in seen.items()}); A.stop(); B.stop()
