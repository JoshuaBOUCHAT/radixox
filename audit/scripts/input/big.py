from rx import *
import resource
def rss(s): 
    t=open('/proc/%d/status'%s.p.pid).read(); return [int(l.split()[1])//1024 for l in t.split('\n') if l.startswith(('VmHWM','VmRSS'))]
def go(name,f,env={}):
    s=Srv(env=env)
    s.lim=resource.prlimit(s.p.pid,resource.RLIMIT_AS)
    c=s.conn(12); t=time.time()
    try: r=f(s,c); print(name,'->',str(r)[:120],end=' ')
    except Exception as e: print(name,'EXC',type(e).__name__,end=' ')
    time.sleep(.3)
    print(round(time.time()-t,1),'s', ('pic/actuel Mio %s'%rss(s)) if s.alive() else 'MORT '+s.tail()[-300:],flush=True); s.stop()
def mget(nb,sz):
    def f(s,c):
        c('SET','v','x'*sz); c.c.sendall(enc(['MGET']+['v']*nb)); time.sleep(2.5); return 'pas lu'
    return f
go('MGET 1500 x 1 Mio, client qui ne lit pas',mget(1500,1<<20))
go('idem maxmemory 256mb',mget(1500,1<<20),{'RADIXOX_MAXMEMORY':'256mb'})
def rnd(s,c):
    c('SADD','s','x'*60000); c.c.sendall(enc(['SRANDMEMBER','s','-20000'])); time.sleep(2.5); return 'pas lu'
go('SRANDMEMBER -20000 x 60 Ko, maxmemory 256mb',rnd,{'RADIXOX_MAXMEMORY':'256mb'})
def hv(s,c):
    c('HSET','h','f','x'*(1<<20)); c.c.sendall(enc(['HMGET','h']+['f']*1500)); time.sleep(2.5); return 'pas lu'
go('HMGET 1500 x 1 Mio, maxmemory 256mb',hv,{'RADIXOX_MAXMEMORY':'256mb'})
def name(s,c):
    b=b'\xff'*(300<<20); c.c.sendall(b'*1\r\n$%d\r\n'%len(b)+b+b'\r\n'); return c.rd()[:60]
go('nom de commande de 300 Mio',name)
def key(s,c):
    b=b'k'*(200<<20); r=[c('SET',b,'v'),c('GET',b),c('SET',b[:-5],'w'),c('GET',b),c('SUBSCRIBE',b)[0]]; return r
go('cle de 200 Mio',key)
