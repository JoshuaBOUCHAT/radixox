from h import *
s=S("64mb","noeviction","mg"); c=C(s.p); c("SET","a","x"*15000)
def st(t):
    i=s.info(); print(t,"rss",int(i["mem_rss_bytes"])>>20,"anon",int(i["mem_rss_anon_bytes"])>>20,"charged",int(i["mem_charged_bytes"])>>20,"held",int(i["mem_large_held_bytes"])>>20,flush=True); s.rep(t)
st("avant")
print(len(c("MGET",*["a"]*10000,skip=True)))
for t in (0,.2,1,3,8): time.sleep(t); st(f"+{t}")
print(open(s.cg+"/memory.stat").read()[:700] if hasattr(s,"cg") else "")
s.stop()
