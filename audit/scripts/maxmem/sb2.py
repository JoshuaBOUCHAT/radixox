from h import *
import random
for name,f in (("pas 5003",lambda i:i*5003),("pas 150 desc",lambda i:(400000-i)*20011),("alea 2^31",lambda i:random.randrange(1<<31))):
    s=S("","","sb2"); c=C(s.p); a=s.info()
    c.pipe([("SETBIT","b",f(i)%(1<<32),1) for i in range(400000)],n=2000); time.sleep(.5); b=s.info()
    print(name,{k:(int(b[k])-int(a.get(k,0)))>>10 for k in b if k.startswith("mem_") and b[k].isdigit() and int(b[k])-int(a.get(k,0))>1<<20},flush=True); s.stop()
