exec(open('/tmp/claude-1000/s/514929468158/scratchpad/quad.py').read().split("for n in")[0])
n=400000; ks=[b'k%d'%i for i in range(n)]
T('BLPOP',[enc(['BLPOP']+ks+['0.001'])],1)
T('GET apres BLPOP',[enc(['BLPOP','x','0.2'])]+[enc(['GET','a'])]*n,n+1)
T('MGET 1M x 16 o',[enc(['MGET']+[b'x'*16]*1000000)],1)
T('EXISTS 1M x 60 o',[enc(['EXISTS']+[b'x'*60]*1000000)],1)
