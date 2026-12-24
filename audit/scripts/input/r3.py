from rx import *
for cmd in (['BLPOP','k','1e30'],['BLPOP','k','9223372036854775'],['BLPOP','k','1e15'],['WAIT','1','18446744073709551615'],['BLPOP','k','9223372036854780']):
    s=Srv(); c=s.conn(.5)
    try: print(cmd,c(*cmd))
    except Exception as e: print(cmd,type(e).__name__)
    c.c.close(); time.sleep(.2)
    try: print('   ping',s.conn(2)('PING'))
    except Exception as e: print('   ping',type(e).__name__, s.alive(), s.tail()[-300:])
    s.stop()
