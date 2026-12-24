from rx import *
s=Srv(); c=s.conn(1)
try: print(c('BLPOP','k','1e30'))
except Exception as e: print(e)
print(s.alive(), open('/proc/%d/stat'%s.p.pid).read()[:60]); print(s.tail())
t0=open('/proc/%d/stat'%s.p.pid).read().split()[13:15]; time.sleep(1); print(t0,open('/proc/%d/stat'%s.p.pid).read().split()[13:15])
os.system('for t in /proc/%d/task/*; do cat $t/comm $t/wchan; echo; grep State $t/status; done'%s.p.pid)
s.stop()
