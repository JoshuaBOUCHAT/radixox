from lib import *
shutil.rmtree('b2',ignore_errors=True)
s=Srv('b2',RADIXOX_APPENDONLY='yes',RADIXOX_APPENDFSYNC='always'); c=s.conn()
N=1100000
c.pipe([['SADD','s']+list(range(i,i+100000)) for i in range(0,N,100000)])
print(len(c.cmd('SPOP','s',N)),c.cmd('SCARD','s'))
s.kill()
try: s.start(); print('redemarre',s.conn().cmd('SCARD','s'))
except Exception as e: print('REFUS',e)
