from h import *
import threading
for share in ("0.1","0.02","0.005"):
    s=S("64mb","allkeys-random","save2",RADIXOX_SAVE_ZSTD=0,RADIXOX_SAVE_CPU_SHARE=share)
    c=C(s.p); enc=lambda pre,b:b"".join(c.enc(("SET",f"{pre}{b*1000+i}","v"*200)) for i in range(1000))
    def send(f):
        c.s.sendall(f); return E([c.rd() for _ in range(1000)])
    for b in range(400): send(enc("k",b))
    pre=[enc("n",b) for b in range(400)]
    time.sleep(1)
    for r in range(3):
        for b in range(12): send(enc("k",1000+b))
        m0=s.info(); t=time.time(); c("BGSAVE"); d=0
        while True:
            send(pre[d%400]); d+=1; m=s.info()
            if m["rdb_bgsave_in_progress"]=="0": break
        print(share,r,f"{time.time()-t:.3f}s ecritures {d*1000} evict {int(m['evicted_keys'])-int(m0['evicted_keys'])} oom {int(m['oom_rejected_commands'])-int(m0['oom_rejected_commands'])}",{k:v for k,v in m.items() if k.startswith('rdb_last')},flush=True)
    s.rep("fin"); s.stop()
