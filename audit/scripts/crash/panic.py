# panic.py <binaire du moteur> <mode> <tours> [direct] [fs] : client HORS de la VM, panique noyau (ou SIGKILL de QEMU un tour sur 3)
import sys,os,random,subprocess,time,signal,shutil,tempfile
sys.path.insert(0,'lw'); from lib import C
eng,mode,N=sys.argv[1],sys.argv[2],int(sys.argv[3]); direct=sys.argv[4] if len(sys.argv)>4 else '0'; fs=sys.argv[5] if len(sys.argv)>5 else 'ext4'
S='/tmp/claude-1000/s/514929468158/scratchpad/crashA/'; W=tempfile.mkdtemp(dir=S); img=W+'/disk'; open(img,'w').close(); os.truncate(img,900<<20)
subprocess.run(f"mkdir -p {W}/r && cp -a pan {W}/r/p && cd {W}/r && find p | cpio -o -H newc --quiet | zstd -1 -q > {W}/p.z && cat {os.getcwd()}/base.cpio.zst {W}/p.z > {W}/i && rm -rf {W}/r {W}/p.z",shell=True,check=True)
rng=random.Random(int(os.environ.get('SEED','1'))); port=rng.randrange(18000,28000); done=0; bad=0; worst=0
def grp(i): return [('INCR','ctr'),('RPUSH','l',i),('SET','k:%d'%(i%701),'%d:'%i+'x'*80)]
acks={}
for r in range(N+1):
    port+=1; T=rng.uniform(1.0,2.8); last=r==N; hard=r%3==2
    q=subprocess.Popen(['qemu-system-x86_64','-enable-kvm','-cpu','host','-smp','2','-m','1024','-nographic','-no-reboot','-kernel','/boot/vmlinuz-linux-cachyos-eac','-initrd',W+'/i','-append',f'console=ttyS0 quiet loglevel=1 panic=-1 w.eng={eng} w.mode={mode} w.t={30 if last else T+(5 if hard else 0)} w.mkfs={int(r==0)} w.direct={direct} w.fs={fs}','-drive',f'file={img},if=virtio,format=raw,cache=unsafe','-nic',f'user,model=virtio-net-pci,hostfwd=tcp:127.0.0.1:{port}-10.0.2.15:7000','-serial',f'file:{W}/s{r}','-monitor','none'],stdin=subprocess.DEVNULL)
    c=None; t=time.time()
    while time.time()-t<12 and q.poll() is None:
        try:
            c=C(port,0.25)
            if eng=='rx': c('AUTH','x')
            if c('PING')==b'PONG': c.s.settimeout(3); break
            c=None
        except Exception: c=None; time.sleep(0.03)
    if c is None: print('tour',r,'NE DEMARRE PAS :',open(f'{W}/s{r}',errors='replace').read()[-900:]); bad+=1; q.kill(); q.wait(); break
    ctr=int(c('GET','ctr') or 0); L=[int(x) for x in c('LRANGE','l',0,-1)]; n=len(L); ks=all((c('GET','k:%d'%j) or b'0:').split(b':')[0]==b'%d'%(m if (m:=n-((n-j)%701))>=1 else 0) for j in rng.sample(range(701),40))
    pre=L==list(range(1,n+1)) and ctr in (n,n+1); loss=max(0,done-n); age=(tcrash-acks[n+1]) if loss else 0; worst=max(worst,age)
    # k peut avoir un groupe de retard (préfixe à la commande près)
    ok=pre and (mode!='always' or loss==0)
    if not ok: bad+=1
    if r: print(f'tour {r} [{how}] : accusés {done}, relus {n}, préfixe {pre}, k {ks}'+(f', perte {loss} groupes, {age*1000:.0f} ms' if loss else '')+('' if ok else '  <<< MAUVAIS'))
    if last: q.kill(); q.wait(); break
    if ctr==n+1: c('RPUSH','l',n+1); c('SET','k:%d'%((n+1)%701),'%d:'%(n+1)+'x'*80); n+=1
    i=n; done=n; how='SIGKILL QEMU' if hard else 'panique noyau'; end=time.time()+T-0.5; rw=time.time()+rng.uniform(0,0.8)
    try:
        while not hard or time.time()<end:
            b=range(i+1,i+5); c.send(*[x for j in b for x in grp(j)])
            for j in b:
                for _ in range(3): c.rd()
                done=j; acks[j]=time.time()
            i=b[-1]
            if time.time()>rw: c.send(('BGREWRITEAOF',)); c.rd(); rw+=1
            time.sleep(0.002)
    except Exception: pass
    if hard: q.kill()
    tcrash=time.time() if hard else acks.get(done,time.time()); q.wait()
print(f'RESULTAT panique {eng} {mode} direct={direct} {fs} : {N} coupures, {bad} mauvaises, perte max {worst*1000:.0f} ms, {done} groupes'); shutil.rmtree(W)
