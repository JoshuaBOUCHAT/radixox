import sys,pickle; sys.path.insert(0,'/home/joshua/rust/radixox-audit/struct/target/fuzz')
from resp import *
p=port(); d=f'{ROOT}/target/fuzz/gdb'; os.makedirs(d,exist_ok=True)
e=dict(os.environ,RADIXOX_PORT=str(p),RADIXOX_BIND='127.0.0.1')
g=subprocess.Popen(['gdb','-q','-batch','-ex','set debuginfod enabled off','-ex','handle SIGPIPE nostop','-ex','run','-ex','bt 25','-ex','info registers','-ex','x/6i $pc','-ex','kill',ROOT+'/target/profiling/radixox'],env=e,cwd=d,stdin=subprocess.DEVNULL,stdout=open(d+'/out','w'),stderr=subprocess.STDOUT,preexec_fn=pd)
c=None
for _ in range(400):
    try: c=C(p); break
    except OSError: time.sleep(.05)
c.s.settimeout(8)
try:
    for k,b in pickle.load(open(ROOT+'/target/fuzz/min.pkl','rb')):
        c.send(b); [c.rd() for _ in b]
    print('pas de panne')
except (OSError,EOFError) as x: print(repr(x))
try: g.wait(25)
except subprocess.TimeoutExpired: g.kill()
