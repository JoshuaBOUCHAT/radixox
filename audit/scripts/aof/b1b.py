from lib import *
shutil.rmtree('b1b',ignore_errors=True)
s=Srv('b1b/m',RADIXOX_APPENDONLY='yes',RADIXOX_APPENDFSYNC='always'); c=s.conn(); r=Srv('b1b/r')
c.cmd('SET','t',1); c.cmd('REPLICATE','127.0.0.1',r.port); t=time.time(); time.sleep(.5)
print(c.cmd('SADD','s',b'x'*(1<<20)),'WAIT avant',c.cmd('WAIT',1,8000),'%.1fs'%(time.time()-t),'replica',r.conn().cmd('SCARD','s'))
print(len(c.cmd('SPOP','s')))
for i in range(4): print('WAIT',c.cmd('WAIT',1,1000),'%.1fs'%(time.time()-t),'replica',r.conn().cmd('SCARD','s'),r.conn().cmd('GET','t'))
print(c.cmd('INFO').decode()[c.cmd('INFO').decode().find('# Repl'):][:600])
print(open('b1b/m/log').read()); print(open('b1b/r/log').read())
