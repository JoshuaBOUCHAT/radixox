# fuzz protocole : proto.py SEED SECS ; le serveur doit rester vivant et répondre à PING
import diff,random,threading
from rx import *
seed=int(sys.argv[1]); secs=float(sys.argv[2]); R=random.Random(seed); diff.R=R
EXT=['0','-1','1','','*','**','?','[','[^','\\','(','-','+','inf','-inf','nan','1e30','1e308','-0','18446744073709551615','18446744073709551616','9223372036854775807','-9223372036854775808','4294967295','4294967296','536870912','NX','XX','GT','LT','CH','EX','PX','LIMIT','WITHSCORES','COUNT','MATCH','WEIGHTS','AGGREGATE','BYSCORE','BYLEX','REV','LEFT','RIGHT','BIT','BYTE','RANK','MAXLEN','BEFORE','a','b','s','sa','h','t','l','z','\x00','\xff','x'*200,'x'*70000,'0'*40,'\r\n','0.01','k*','user:*','BEGIN','DATA','END','LISTENING','GETNAME','SETNAME','LIST','INFO','ID','CHANNELS','NUMSUB','NUMPAT','GET','DIGEST','USED_MEMORY','AUTH','2','3','OVERFLOW','ASYNC','MAXMEMORY','TYPE','NOVALUES','WITHVALUES','WITHSCORE','REPLACE','DB']
def allcmds():
    src=open('/home/joshua/rust/radixox-audit/input/radixox-lib/src/cmd.rs').read()
    import re
    i=src.index('const COMMANDS'); t=src[i:src.index('];',i)]
    j=src.index('const INTERNAL_COMMANDS'); t+=src[j:src.index('];',j)]
    return sorted(set(re.findall(r'"([a-z0-9]+)"',t.lower())))
N=[n for n in allcmds() if n not in('shutdown','replicate','replicaof','slaveof','bgsave','bgrewriteaof','save','rxhello','quit','reset')]
CFG=['maxmemory','save-reserve']
def cmd():
    if R.random()<.45:
        c=diff.gen()
    else:
        c=[R.choice(N)]+[R.choice(EXT).encode('latin1') if R.random()<.8 else diff.val() for _ in range(R.choice([0,1,1,2,2,3,3,4,5,8,20]))]
        if c[0]=='config' and len(c)>1: c[1]=b'GET'
        if c[0]=='wait' and len(c)==3 : c[2]=b'1'
    return c
def frame():
    c=cmd(); b=enc(c); x=R.random()
    if x<.03:
        b=bytearray(b)
        for _ in range(R.randint(1,3)):
            p=R.randrange(len(b)); y=R.random()
            if y<.4: b[p]=R.randrange(256)
            elif y<.7: del b[p]
            else: b.insert(p,R.choice(b'\r\n$*-0129 "\'\x00\xff'))
        b=bytes(b)
    elif x<.05: b=R.choice([b'*-1\r\n',b'*0\r\n',b'\r\n',b'*1048577\r\n',b'$-1\r\n',b'*1\r\n$536870913\r\n',b'*2\r\n$3\r\nGET\r\n$536870912\r\nabc',b'"a\r\n',b"'\\x00'\r\n",b'*99999999999999999999\r\n',b'*1\r\n$+3\r\nGET\r\n',b'*1\r\n:3\r\n',b'\n',b'   \r\n',b'get a b\r\n'])
    elif x<.09: b=b' '.join(a if isinstance(a,bytes) else a.encode() for a in c)[:300]+b'\r\n'
    return b
if __name__=='__main__':
    env={}
    if R.random()<.4: env={'RADIXOX_MAXMEMORY':'128mb','RADIXOX_MAXMEMORY_POLICY':R.choice(['noeviction','allkeys-random','volatile-ttl'])}
    s=Srv(env=env,bin=os.environ.get('RXBIN',BIN)); t0=time.time(); n=0; k=0; lost=0; print('seed',seed,env,len(N))
    while time.time()-t0<secs:
        cs=[socket.create_connection(('127.0.0.1',s.port)) for _ in range(R.randint(1,6))]; log=[]
        for c in cs: c.setblocking(False)
        for _ in range(R.randint(1,12)):
            c=R.choice(cs); b=b''.join(frame() for _ in range(R.choice([1,1,3,30,100]))); n+=1
            p=0; step=R.choice([len(b),len(b),1 if len(b)<400 else 997,R.randint(1,5000)])
            log.append(b[:3000])
            while p<len(b):
                try: c.send(b[p:p+step])
                except BlockingIOError: pass
                except OSError: break
                p+=step
                try: c.recv(1<<20)
                except OSError: pass
        for c in cs:
            if R.random()<.5:
                try: c.shutdown(1)
                except OSError: pass
            c.close()
        k+=1
        try:
            for att in range(6):
                try:
                    c=s.conn(20); u=time.time(); r=c('PING'); u=time.time()-u; c.c.close()
                    if r!=b'+PONG': print('PING ->',r[:80])
                    break
                except (ConnectionError,EOFError):
                    lost+=1
                    if not s.alive() or att==5: raise
                    time.sleep(.05)
            if u>1: print('LENT',round(u,2),[l[:120] for l in log][-3:])
        except Exception as e:
            time.sleep(.3); print('!!! seed',seed,type(e).__name__,'vivant' if s.alive() else 'MORT',s.tail()); open('proto-crash-%d'%seed,'wb').write(b'\n====\n'.join(log)); break
        if k%40==0:
            
            try: c=s.conn(20); c('FLUSHALL'); c.c.close()
            except (ConnectionError,EOFError): lost+=1
    print('seed',seed,'lots',n,'tours',k,'reset',lost); s.stop()
