from h import *
import sys
def g(m,k): return int(m.get(k,0))
s=S("64mb","allkeys-random","save1",RADIXOX_SAVE_ZSTD=0)
c=C(s.p)
for b in range(400): c.pipe([("SET",f"k{b*1000+i}","v"*200) for i in range(1000)],n=1000)
time.sleep(1); 
def show(l):
    m=s.info(); lim=g(m,"maxmemory_data_limit"); mb=lambda x:round(x/2**20,2)
    print(l,"keys",c("DBSIZE"),"limit",mb(lim),"cible",mb(lim-lim//50),"charged",mb(g(m,"mem_charged_bytes")),"used",mb(g(m,"used_memory")),"live",mb(g(m,"mem_live_estimate")),"held",mb(g(m,"maxmemory_recycle_held")),"credit",mb(g(m,"maxmemory_recycle_credit")),"evicted",g(m,"evicted_keys"),"oom",g(m,"oom_rejected_commands"),flush=True); return m
show("settle"); 
# sans save : combien d'écritures avant la première éviction ?
e0=g(s.info(),"evicted_keys"); n=0
while g(s.info(),"evicted_keys")==e0 and n<200000:
    c.pipe([("SET",f"q{n+i}","v"*200) for i in range(100)]); n+=100
print("écritures sans save avant éviction:",n); show("apres")
time.sleep(1); show("re-settle")
for r in range(3):
    e0=g(s.info(),"evicted_keys"); t=time.time(); print(c("BGSAVE")); d=0; first=None
    while True:
        c.pipe([("SET",f"n{r}:{d+i}","v"*200) for i in range(1000)],n=1000); d+=1000
        m=s.info()
        if first is None and g(m,"evicted_keys")>e0: first=d
        if m["rdb_bgsave_in_progress"]=="0": break
    print(f"save {r}: {time.time()-t:.3f}s ecritures {d} premiere eviction {first} evictions {g(m,'evicted_keys')-e0} dump {os.path.getsize(s.dir+'/dump.rxd')>>20} Mio"); time.sleep(1)
s.rep("fin"); s.stop()
