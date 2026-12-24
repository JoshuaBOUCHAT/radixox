from h import *
s=S("64mb","noeviction","gl"); c=C(s.p,8); t=time.time()
for k in (8,12,14):
    t=time.time()
    try: c("CONFIG","GET","*"*k+"z"); print(k,round(time.time()-t,3))
    except Exception as e: print(k,"BLOQUE",repr(e))
s.stop()
