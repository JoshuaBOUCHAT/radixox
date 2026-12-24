from rx import *
for first in (['BLPOP','k','0'],['PING'],None):
    s=Srv(); bad={}
    for i in range(3000):
        a=socket.create_connection(('127.0.0.1',s.port))
        if first: a.sendall(enc(first))
        a.close(); c=s.conn(3)
        try: c('PING')
        except Exception as e: bad[type(e).__name__]=bad.get(type(e).__name__,0)+1
        c.c.close()
    print(first,'connexions perdues',bad,'/3000 vivant',s.alive()); s.stop()
