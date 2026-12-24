import sys; sys.path.insert(0,'/p')
from lib import *
import fcntl,threading
A=dict(x.split('=') for x in open('/proc/cmdline').read().split() if '=' in x and x.startswith('w.'))
eng=A.get('w.eng','rx'); fs=A.get('w.fs','ext4'); which=A.get('w.sc','F1,F2,FC,F7').split(',')
DEV='/dev/mapper/d'; SZ=600<<20
class Disk:
    def __init__(s):
        open('/tmp/d.img','wb').close(); os.truncate('/tmp/d.img',SZ); s.l=loop('/tmp/d.img'); mkfs(fs,s.l)
        s.n=SZ//512; SH(f"dmsetup create d --table '0 {s.n} linear {s.l} 0'; dmsetup mknodes"); s.mount()
    def mount(s): os.makedirs('/mnt',exist_ok=True); SH(f'mount -t {fs} {DEV} /mnt')
    def table(s,t): 
        open('/tmp/t','w').write(t); SH('dmsetup reload d /tmp/t && dmsetup suspend --noflush --nolockfs d && dmsetup resume d')
    def ok(s): s.table(f'0 {s.n} linear {s.l} 0\n')
    def bad(s,ranges):
        t='';p=0
        for a,b in sorted(ranges):
            if a>p: t+=f'{p} {a-p} linear {s.l} {p}\n'
            t+=f'{a} {b-a} error\n'; p=b
        s.table(t+f'{p} {s.n-p} linear {s.l} {p}\n')
    def coupure(s): SH('umount /mnt'); shq('echo 3 > /proc/sys/vm/drop_caches'); s.mount()
    def close(s): shq('umount /mnt'); SH('dmsetup remove --retry d; losetup -d '+s.l)
def extents(path,off,ln):
    f=os.open(path,os.O_RDONLY); buf=bytearray(struct.pack('<QQIIII',off,ln,1,0,64,0)+bytes(56*64)); fcntl.ioctl(f,0xC020660B,buf); n=struct.unpack_from('<I',buf,20)[0]; r=[]
    for i in range(n):
        lo,ph,le=struct.unpack_from('<QQQ',buf,32+56*i); s=max(lo,off); e=min(lo+le,off+ln); r.append([(ph+s-lo)//512,(ph+e-lo)//512])
    os.close(f); assert r,path; return r
D='/mnt/appendonlydir'
def man(): 
    try: return open(D+'/manifest').read()
    except OSError: return ''
def info(c): return dict(l.split(':',1) for l in c('INFO','persistence').decode().split('\r\n') if ':' in l)
def fin(path):  # fin logique d'un segment : octets non nuls (préallocation = zéros)
    d=open(path,'rb').read(8<<20); return len(d.rstrip(b'\0'))
def puts(c,a,b,sz=100):
    ok=0; err=None
    for i in range(a,b):
        r=c('SET','k:%d'%i,'%d:'%i+'x'*sz)
        if r==b'OK': ok=i+1
        else: err=r; break
    return ok,err
def big(c):
    for b in range(300): c.send(*[('SET','big:%d'%(b*1000+i),'y'*50) for i in range(1000)]); [c.rd() for _ in range(1000)]
def have(c,n): c.send(*[('EXISTS','k:%d'%i) for i in range(n)]); return [i for i in range(n) if not c.rd()]
def report(name,s,n,extra=''):
    if not s.ok: print(name,': REFUS DE DEMARRER',s.out()[-400:].strip(),extra); return
    m=have(s.c,n); print(name,f': démarré, {len(m)} accusées perdues sur {n}',(m[0],m[-1]) if m else '',extra, '|', ' / '.join(l for l in s.out().split('\n') if 'aof' in l)[-300:])
def wait(f,t=15):
    t0=time.time()
    while time.time()-t0<t:
        if f(): return True
        time.sleep(0.01)
    return False
P=[7300]
def srv(mode,env={}): P[0]+=1; return Srv(eng,'/mnt',mode,P[0],env,log='/tmp/s%d.log'%P[0])
def vkfile():
    import ctypes; p=D+'/'+[f for f in os.listdir(D) if f.endswith('.incr.aof')][0]; f=os.open(p,os.O_WRONLY); n=os.fstat(f).st_size
    l=ctypes.CDLL(None,use_errno=True); assert l.fallocate(f,1,ctypes.c_long(0),ctypes.c_long(8<<20))==0; os.fsync(f); os.close(f); return p,n
def F2v():
    """valkey, même scénario que F2"""
    d=Disk(); s=Srv('vk','/mnt','always',7401,log='/tmp/v1.log'); puts(s.c,0,50); p,e=vkfile(); d.bad(extents(p,(e+4095)//4096*4096,1<<20))
    try: r=puts(s.c,50,51,20000)
    except (EOFError,OSError): r='connexion coupée'
    print('F2v : clé 50 pendant EIO ->',r,s.out()[-160:].strip()); d.ok(); s.kill(); s=Srv('vk','/mnt','always',7402,log='/tmp/v2.log'); print('F2v : redémarré',s.ok, s.c('EXISTS','k:50')); ok,err=puts(s.c,51,100); s.kill(); d.coupure()
    s=Srv('vk','/mnt','always',7403,log='/tmp/v3.log')
    if s.ok: m=[i for i in have(s.c,100) if i!=50]; print('F2v RESULTAT :',len(m),'écritures accusées perdues sur 49 (accusées jusqu’à',ok,')')
    else: print('F2v RESULTAT : REFUS DE DEMARRER après',ok,'accusées :',s.out()[-350:])
    s.kill(); d.close()
def F9():
    """zone abîmée au milieu du dernier segment, écritures suivantes durables et accusées (always)"""
    for e_,z in (('rx',b'\0'*4096),('rx',b'\xa5'*4096),('vk',b'\0'*4096),('vk',b'\xa5'*4096)):
        d=Disk(); P[0]+=1; s=Srv(e_,'/mnt','always',P[0],log='/tmp/f9.log'); puts(s.c,0,400); s.kill(); p=D+'/journal.1.rxj' if e_=='rx' else D+'/'+[f for f in os.listdir(D) if f.endswith('.incr.aof')][0]
        f=os.open(p,os.O_RDWR); os.pwrite(f,z,16384); os.close(f); P[0]+=1; s=Srv(e_,'/mnt','always',P[0],log='/tmp/f9.log'); report(f'F9 RESULTAT {e_} octets {z[:1]}',s,400); s.kill(); d.close()
def F4():
    """everysec, fsync très lent (dm-delay sur flush et écritures : 6 s) : volume accusé non durable"""
    for e_ in ('rx','vk'):
        d=Disk(); P[0]+=1; s=Srv(e_,'/mnt','everysec',P[0],log='/tmp/f4.log'); puts(s.c,0,50); time.sleep(1.5)
        d.table(f'0 {d.n} delay {d.l} 0 0 {d.l} 0 6000\n'); t0=time.time(); n=0; mx=0
        while time.time()-t0<9:
            a=time.time(); s.c('SET','t:%d'%n,time.time()-t0); mx=max(mx,time.time()-a); n+=1; time.sleep(0.02)
        i=info(s.c); print(f'F4 RESULTAT {e_} : {n} écritures accusées en 9 s, plus longue attente {mx:.2f} s', {k:v for k,v in i.items() if 'fsync' in k}); d.ok(); s.kill(); d.close()
def F2():
    """always : EIO sur l'écriture, arrêt, disque réparé, redémarrage SANS coupure, écritures accusées, coupure"""
    d=Disk(); s=srv('always'); puts(s.c,0,50); s1=D+'/journal.1.rxj'; e=fin(s1)
    d.bad(extents(s1,(e+4095)//4096*4096,1<<20))
    try: r=puts(s.c,50,51,20000)
    except (EOFError,OSError) as x: r='connexion coupée'
    s.p.wait(5); print('F2 : clé 50 (20 Kio) pendant EIO ->',r,'| rc',s.p.returncode,s.out()[-150:].strip())
    d.ok(); s=srv('always'); print('F2 : redémarré, clé 50 visible :',s.c('EXISTS','k:50'),s.out()[-250:].strip().replace('\n',' / ')); ok,err=puts(s.c,51,100); print('F2 : accusées jusqu’à',ok,err)
    s.kill(); d.coupure(); s=srv('always'); m=have(s.c,100) if s.ok else None; m=[i for i in m if i!=50] if m is not None else None
    print('F2 RESULTAT :', 'REFUS '+s.out()[-300:] if m is None else f'{len(m)} écritures accusées perdues (hors clé 50) {m[:1]}..{m[-1:]}'); s.kill(); d.close()
def F1():
    """everysec : fsync en échec sur N, réparé, réécriture, coupure entre rotation et publication"""
    d=Disk(); s=srv('everysec',{'RADIXOX_SAVE_CPU_SHARE':'0.01'}); big(s.c)
    puts(s.c,0,50); time.sleep(2.2); s1=D+'/journal.1.rxj'; e=os.path.getsize(s1); e=int(info(s.c)['aof_current_size'])-int(info(s.c)['aof_base_size'])
    d.bad(extents(s1,(e+4095)//4096*4096,1<<20)); r=puts(s.c,50,51,20000); wait(lambda: info(s.c)['aof_last_fsync_status']=='err',5); print('F1 : fsync',info(s.c)['aof_last_fsync_status'],'| écriture refusée :',s.c('SET','a','b')); d.ok()
    s.c.send(('BGREWRITEAOF',)); s.c.rd(); ok=wait(lambda: man().count('incr')==2,10); seg=sorted(os.listdir(D)); print('F1 : N+1 cité avant la base :',ok,seg,'pub' if 'base.2' in man() else 'pas publiée')
    s.kill(); d.coupure(); s=srv('everysec'); report('F1 RESULTAT',s,50); s.kill(); d.close()
def FC():
    """everysec : fsync en échec sur N+1 pendant le BGSAVE ; la publication efface l'erreur ; écritures accusées, coupure"""
    d=Disk(); s=srv('everysec',{'RADIXOX_SAVE_CPU_SHARE':'0.02'}); big(s.c)
    puts(s.c,0,50); s2=D+'/journal.2.rxj'; s.c('BGREWRITEAOF'); wait(lambda: 'journal.2' in man()); d.bad(extents(s2,0,1<<20)); puts(s.c,50,51,20000)
    a=wait(lambda: info(s.c)['aof_last_fsync_status']=='err',5); d.ok(); print('FC : fsync en échec sur N+1 :',a,'publiée avant :', 'base.2' in man())
    wait(lambda: 'base.2' in man(),30); time.sleep(.3); print('FC : après publication',info(s.c)['aof_last_fsync_status']); ok,err=puts(s.c,51,100); print('FC : accusées jusqu’à',ok,err); time.sleep(2.5); print('FC :',{k:v for k,v in info(s.c).items() if 'fsync' in k})
    s.kill(); d.coupure(); s=srv('everysec'); m=have(s.c,100) if s.ok else None
    print('FC RESULTAT :','REFUS '+s.out()[-300:] if m is None else f'accusées > 2 s avant la coupure et perdues : {[i for i in m if i<ok and i>50].__len__()} ; {s.out()[-300:]}'); s.kill(); d.close()
def F7():
    """disque plein : écritures refusées, reprise quand la place revient"""
    for mode in ('everysec','always'):
        global SZ; old=SZ; SZ=230<<20; d=Disk(); s=srv(mode); puts(s.c,0,50); SH('head -c 300M /dev/zero > /mnt/plein || true') if 0 else shq('cat /dev/zero > /mnt/plein')
        n=50; err=None
        try:
            while n<4000 and err is None: ok,err=puts(s.c,n,n+50,60000); n=max(n,ok)
        except (EOFError,OSError) as x: err='connexion coupée'
        print('F7',mode,': accusées',n,'erreur',err,s.out()[-200:].strip().replace('\n',' / ')); os.unlink('/mnt/plein')
        if s.p.poll() is None:
            time.sleep(2.5); ok,e2=puts(s.c,n,n+20); print('F7',mode,': place rendue ->',ok,e2); n=max(n,ok); time.sleep(2.2); s.kill()
        d.coupure(); s=srv(mode); report('F7 RESULTAT '+mode,s,n); s.kill(); d.close(); SZ=old
for w in which: globals()[w]()
