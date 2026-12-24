from rx import *
M=1<<20
def go(name,bin,env,setup,cmd,read=False):
    s=Srv(env=env,bin=bin); c=s.conn(12); r=c(*setup); time.sleep(.3); base=s.peak; s.peak=0; b=enc(cmd); t=time.time(); c.c.sendall(b); note=''
    if read:
        n=0
        want=300*M if 'MGET' in cmd[0] else 5000*60000
        try:
            while n<want: 
                d=c.c.recv(1<<20)
                if not d: note='connexion fermee'; break
                if n==0 and d[:1]==b'-': note=d[:80]; break
                n+=len(d)
        except Exception as e: note=type(e).__name__
        note+=' recu %d Mio'%(n>>20)
    else: time.sleep(1.5)
    pic=s.peak; al=s.alive()
    print('%-30s %-14s cmd %6d o | RSS avant %4d, pic %4d Mio | %s %s %s'%(name,'valkey' if bin=='valkey' else 'rx max='+env.get('RADIXOX_MAXMEMORY',''),len(b),base>>20,pic>>20,'vivant' if al else 'MORT','' if type(r) is not Err else r,note),flush=True); c.c.close(); s.stop()
for bin,env in ((BIN,{'RADIXOX_MAXMEMORY':'128mb'}),('valkey',{}),(BIN,{'RADIXOX_MAXMEMORY':'0'})):
    go('MGET v x300 (1 Mio), non lu',bin,env,['SET','v','x'*M],['MGET']+['v']*300)
    go('HMGET h f x300 (1 Mio), non lu',bin,env,['HSET','h','f','x'*M],['HMGET','h']+['f']*300)
    go('SRANDMEMBER s -5000 (60 Ko)',bin,env,['SADD','s','x'*60000],['SRANDMEMBER','s','-5000'])
go('MGET x300, client qui lit',BIN,{'RADIXOX_MAXMEMORY':'128mb'},['SET','v','x'*M],['MGET']+['v']*300,True)
print('-- doublement : pic selon la taille de la reponse, sans limite')
for n in (100,200,250,270,300): go('MGET v x%d'%n,BIN,{'RADIXOX_MAXMEMORY':'0'},['SET','v','x'*M],['MGET']+['v']*n)
