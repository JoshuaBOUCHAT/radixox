from lib import *
shutil.rmtree('b1',ignore_errors=True)
for name,env,n in (('plain',{},1<<20),('maxmem',{'RADIXOX_MAXMEMORY':'256mb'},20000)):
    s=Srv('b1/'+name,RADIXOX_APPENDONLY='yes',RADIXOX_APPENDFSYNC='always',**env); c=s.conn()
    r=Srv('b1/%s-r'%name); c.cmd('REPLICATE','127.0.0.1',r.port); time.sleep(.5)
    print(c.cmd('SADD','s',b'x'*n),len(c.cmd('SPOP','s')),'maitre',c.cmd('SCARD','s'))
    print('WAIT',c.cmd('WAIT',1,1000),'replica',r.conn().cmd('SCARD','s'))
    s.kill(); s.start(); print(name,'apres redemarrage',s.conn().cmd('SCARD','s'))
