from h import *
# connexion suspendue (budget d'entree) qui execute ensuite un job (KEYS) : reprend-elle ?
for job in (None,"KEYS","HGETALL"):
    s=S("64mb","noeviction","hang"); c=C(s.p)
    c.pipe([("SET",f"k{i}","v") for i in range(100000)],n=1000)
    for i in range(20): c("HSET","h",*sum([(f"{i}:{j}","v"*20) for j in range(500)],()))
    x=C(s.p,6); x.s.sendall(x.enc(("BLPOP","q",0))); time.sleep(.05)
    N=250000; first=x.enc((job,)+(("*",) if job=="KEYS" else ("h",))) if job else b""
    buf=first+b"*1\r\n$4\r\nPING\r\n"*N
    import threading
    th=threading.Thread(target=lambda:x.s.sendall(buf)); th.daemon=True; th.start(); time.sleep(.5)
    i=s.info(); print(job,"suspendues",i["input_budget_throttled_clients"],i["clients_input_bytes"])
    c("RPUSH","q","a"); n=0
    try:
        x.rd()
        if job: print("job:",len(x.rd(True)))
        for n in range(N): assert x.rd()==b"PONG"
        print("ok",n+1)
    except Exception as e: print("BLOQUE apres",n,"PONG",repr(e)); print({k:v for k,v in s.info().items() if "input" in k})
    s.stop()
