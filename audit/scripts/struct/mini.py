import sys,pickle; sys.path.insert(0,'/home/joshua/rust/radixox-audit/struct/target/fuzz')
from resp import *
L=[b for k,b in pickle.load(open(ROOT+'/target/fuzz/hang.pkl','rb')) if k=='rx']
print(len(L),'lots')
# on repart du dernier FLUSHALL
def run(L,verbose=False):
    c,p=start('rx'); c.s.settimeout(1.5)
    try:
        for i,b in enumerate(L):
            c.send(b)
            for x in b: c.rd()
        return None
    except (OSError,EOFError) as e:
        if verbose: print(repr(e)[:80], open(f'/proc/{p.pid}/syscall').read())
        return i
    finally: p.kill(); p.wait()
print('rejeu',run(L,True))
f=[i for i,b in enumerate(L)]
# réduction par lots puis commandes
def ddmin(items,test,t0,lim=45):
    n=2
    while len(items)>1 and time.time()-t0<lim:
        k=max(1,len(items)//n); ok=False
        for i in range(0,len(items),k):
            c=items[:i]+items[i+k:]
            if c and test(c): items=c; n=max(n-1,2); ok=True; break
        if not ok:
            if k==1: break
            n=min(n*2,len(items))
    return items
t=time.time()
L=ddmin(L,lambda x:run(x) is not None,t,60); print('lots',len(L))
if len(L)==1:
    c=ddmin(L[0],lambda x:run([x]) is not None,t,100); print(len(c),'commandes'); L=[c]
pickle.dump([('rx',b) for b in L],open(ROOT+'/target/fuzz/min.pkl','wb'))
for b in L: print('LOT',len(b)); [print('  ',repr(x)[:300]) for x in b]
