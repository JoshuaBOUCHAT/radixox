from h import *
s=S("64mb","noeviction","inp")
bl=[]
for i in range(4):
    x=C(s.p); x.s.sendall(x.enc(("BLPOP","rien",0))); time.sleep(.05); x.s.setblocking(False); bl.append(x)
buf=b"*1\r\n$4\r\nPING\r\n"*300000
for _ in range(20):
    for x in bl:
        try: x.s.send(buf)
        except BlockingIOError: pass
    time.sleep(.01)
i=s.info(); print({k:v for k,v in i.items() if "input" in k},i["oom_rejected_commands"])
bad=0
for n in range(20):
    v=C(s.p); v.s.sendall(b"*1\r\n$4\r\nPI"); time.sleep(.02)
    try: v.s.sendall(b"NG\r\n"); r=v.rd()
    except Exception as e: r=e
    bad+= r!=b"PONG"
    if n<2: print("victime:",r)
print("victimes fermees",bad,"/20"); s.rep("fin"); s.stop()
