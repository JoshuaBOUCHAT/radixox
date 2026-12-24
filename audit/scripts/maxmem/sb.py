from h import *
s=S("64mb","noeviction","sb"); c=C(s.p); last=0
for b in range(0,1700000,2000):
    r=c.pipe([("SETBIT","b",i*150,1) for i in range(b,b+2000)],n=2000)
    i=s.info(); ch=int(i["mem_charged_bytes"])>>20
    if abs(ch-last)>=2 or (E(r) and b%200000==0): print(b,"charged",ch,"err",E(r),"viol",i["maxmemory_cap_violations"],"count",c("BITCOUNT","b"),"limit",int(i["maxmemory_data_limit"])>>20,flush=True); last=ch
s.stop()
