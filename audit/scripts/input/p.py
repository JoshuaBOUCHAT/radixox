s=open('/home/joshua/rust/radixox-audit/crash/target/crashvm/lw/run.py').read()
s=s.replace("(s.p.terminate(),s.p.wait())\n","(s.p.terminate(),s.p.wait()); o1=s.out()\n").replace("why='second redémarrage : '+s.out()[-300:]","why='second redémarrage : SET -> %s | premier : %s | second : %s'%(r,o1[-500:],s.out()[-300:])")
open('/home/joshua/rust/radixox-audit/crash/target/crashvm/lw/run.py','w').write(s)
