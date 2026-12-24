from rx import *
M=str(2**64-1);I=str(-2**63);J=str(2**63-1)
cases=[
 [('BLPOP','k','1e30')],[('BLPOP','k','18446744073709551000')],[('BLPOP','k','1e18')],[('BRPOPLPUSH','k','d','1e300')],[('BZPOPMIN','k','1e30')],
 [('WAIT','1',M)],[('WAIT','1',J)],[('WAIT',M,'1')],
 [('CONFIG','GET','*a'*12+'b')],[('CONFIG','GET','*'*30+'b')],[('CONFIG','GET','*'*2000000)],
 [('PUBSUB','CHANNELS','['*100000)],[('SUBSCRIBE','a')],[('KEYS','*'*200000+'a')],[('SET','a'*300,'x'),('KEYS','*a'*300+'b')],
 [('KEYS','['*1000000)],[('SCAN','0','MATCH','('*200000)],[('SCAN','0','COUNT',M)],[('KEYS','[z-a]')],[('KEYS','\\')],[('KEYS','[a-')],[('KEYS','[^]')],
 [('RXHELLO','x')],[('RXHELLO','00'*20),('RXLOAD','BEGIN',M),('RXBLOCK','x')],[('RXHELLO','00'*20),('RXTICK',M),('SET','a','b','EX','10')],[('RXBLOCK','x')],[('RXHELLO','00'*20),('RXBLOCK','x'*50)],
 [('BGSAVE','RESERVE',M)],[('CONFIG','SET','maxmemory',M)],[('CONFIG','SET','save-reserve',M),('SET','a','b')],[('CONFIG','SET','maxmemory','1'),('SET','a','b'),('GET','a')],
 [('REPLICATE','..x','99')],[('REPLICATE','127.0.0.1','1')],[('DEBUG','DIGEST',M)],
 [('RPUSH','l','a','b')]+[(c,'l',x) for c in('LPOP','RPOP') for x in(I,J,M,'0')],
 [('RPUSH','l','a','b')]+[('LRANGE','l',x,y) for x in(I,J,'-1') for y in(I,J,'-1')]+[('LINDEX','l',I),('LINDEX','l',J),('LSET','l',I,'x'),('LTRIM','l',I,J),('LREM','l',I,'a'),('LTRIM','l',J,I)],
 [('RPUSH','l','a','b')]+[('LPOS','l','a','RANK',x,'COUNT',y,'MAXLEN',z) for x in(I,J,'-1') for y in('0',J) for z in('0',J)],
 [('ZADD','z','1','a','2','b')]+[('ZRANGE','z',x,y) for x in(I,J) for y in(I,J)]+[('ZRANGE','z','-inf','+inf','BYSCORE','LIMIT',x,y) for x in('0',I,J) for y in(I,J,'-1')]+[('ZRANDMEMBER','z',x) for x in(I,J,'-5')]+[('ZPOPMIN','z',J)],
 [('ZADD','z','inf','a'),('ZINCRBY','z','-inf','a'),('ZADD','z','nan','a'),('ZADD','z','INCR','-inf','a')],
 [('ZADD','z','inf','a'),('ZADD','y','-inf','a'),('ZUNIONSTORE','d','2','z','y'),('ZRANGE','d','0','-1','WITHSCORES'),('ZUNIONSTORE','d','1','z','WEIGHTS','0'),('ZRANGE','d','0','-1','WITHSCORES')],
 [('ZUNIONSTORE','d',M,'a')],[('ZUNION',J,'a')],[('ZINTERCARD','1','a','LIMIT',M)],
 [('SADD','s','a','b')]+[(c,'s',x) for c in('SRANDMEMBER','SPOP') for x in(I,J,'-5')],
 [('HSET','h','a','b')]+[('HRANDFIELD','h',x,'WITHVALUES') for x in(I,J,'-5')],
 [('SETBIT','b',M,'1')],[('SETBIT','b','4294967295','1'),('BITCOUNT','b',I,J),('BITCOUNT','b',I,I,'BIT'),('BITPOS','b','0',I,J,'BIT'),('BITPOS','b','1',J,J)],[('SETBIT','b','4294967295','1'),('BITOP','NOT','d','b'),('BITCOUNT','d')],
 [('SETRANGE','s',M,'a')],[('SETRANGE','s','536870911','a'),('STRLEN','s')],[('SETRANGE','s',I,'a')],
 [('SET','a',I),('DECR','a'),('DECRBY','a',I),('INCRBY','a',I)],[('SET','a','0'),('DECRBY','a',I),('GET','a')],[('DECRBY','q',I)],
 [('HSET','h','f',J),('HINCRBY','h','f','1'),('HINCRBY','h','f',I)],
 [('INCRBYFLOAT','f',x) for x in('inf','nan','1e308','1e-300','1e4000','9'*400,'0.'+'0'*5000+'1','1e-2147483648','1e'+M)]+[('GET','f')],
 [('SET','a','b'),('EXPIRE','a',J),('EXPIRE','a',I),('SET','a','b','EX',M),('SET','a','b','PX',J),('PEXPIRE','a',J),('PEXPIREAT','a',J),('EXPIREAT','a',J),('TTL','a'),('PTTL','a'),('PEXPIRETIME','a')],
 [('GETRANGE','a',I,J),('SET','a','bcd'),('GETRANGE','a',I,J),('GETRANGE','a',J,I),('GETRANGE','a',I,I)],
 [('KRANGE','a','z',M)],[('SET','','x'),('SET','a',''),('KRANGE','','\xff','LIMIT','0',M),('GET',''),('DEL',''),('KEYS','*')],
 [('SET','a','b'),('RENAME','a','a')],[('RPUSH','l','a'),('LMOVE','l','l','LEFT','LEFT'),('LMOVE','l','l','LEFT','RIGHT')],
 [('OBJECT','FREQ','a')],[('CLIENT','NO-EVICT','x')],[('HELLO',M)],[('SELECT',I)],[('SHUTDOWN','X')],
]
s=None
for cs in cases[int(sys.argv[1]):]:
    if s: s.stop()
    s=Srv()
    c=s.conn(4); t=time.time(); last=None
    try:
        if cs[0][0][0]!='S' or True: c('FLUSHALL')
        for last in cs:
            r=c(*last); 
            print(str([str(x)[:40] for x in last])[:130],'->',repr(r)[:110])
    except Exception as e:
        time.sleep(.15)
        print('!!!' if not s.alive() else '...',[str(x)[:60] for x in last],type(e).__name__,round(time.time()-t,2),'alive' if s.alive() else 'DEAD '+s.tail())
        if s.alive():
            try: s.conn(3)('PING')
            except Exception as e: print('   HUNG',e); s.stop()
    if time.time()-t>.5: print('   SLOW',round(time.time()-t,2))
s.stop()
