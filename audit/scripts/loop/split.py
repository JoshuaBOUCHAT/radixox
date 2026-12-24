# découpe l'arbre de travail en commits, un par bug ; --go pour commiter
import subprocess,difflib,re,sys
W='/home/joshua/rust/radixox-audit/loop'
git=lambda *a,inp=None:subprocess.run(['git','-C',W,*a],input=inp,capture_output=True,text=True,check=True).stdout
T="\n\nCo-Authored-By: Claude Opus 5.6 <noreply@anthropic.com>\n"
order=['cancel','park','drained','slot','timers','subs','idle','transient','close','env','dump','fuzz']
# (fichier, regex) -> étiquette, premier trouvé
rules=[
 ('uring/tests.rs',r'recv_cancelled_after','cancel'),('uring/tests.rs',r'parks_again','park'),('uring/tests.rs',r'drained_throttled','drained'),
 ('uring/tests.rs',r'pile_up','timers'),('uring/tests.rs',r'idle_timeout_spares','idle'),('uring/tests.rs',r'subscribe_after_drain','subs'),
 ('uring/tests.rs',r'pending_accepts','slot'),('uring/tests.rs',r'pub\(super\)','fuzz'),('uring/tests.rs',r'Audit de la boucle|fn cmd\(|fn advance','cancel'),
 ('uring/mod.rs','','fuzz'),('uring/conn.rs','','park'),
 ('core/block.rs','','timers'),('core/repl.rs','','timers'),
 ('uring/core.rs',r'stream_wait\)|coupée : sa lecture|o\.job_pending && self\.live','fuzz'),
 ('uring/core.rs',r'pub fn timers_len','slot'),
 ('uring/core.rs',r'wait_timer|Timer::Wait|Timer::Block|self\.timers\.len','timers'),
 ('uring/core.rs',r'set_maxmemory_for_test|pending_len as u32|accept_wait|réserve pendant|take_slot','slot'),
 ('uring/core.rs',r'ni rien lu|let waits','idle'),('uring/core.rs',r'ECANCELED','cancel'),
 ('uring/core.rs',r'vidées depuis','drained'),('uring/core.rs',r"L'époque reste|let epoch = o\.epoch|o\.epoch = epoch|next_epoch",'park'),
 ('uring/core.rs',r'fn live|self\.live\(slot\)|if !live','subs'),
 ('src/server.rs',r'close_queued|settle_closes','close'),('src/server.rs','','transient'),
 ('nostd_rt.rs','','env'),
 ('src/sys.rs',r'NO_DUMP_MIN|reservations_are|map_anon','dump'),('src/sys.rs','','env'),
 ('tests/client.rs','','close'),
]
def label(f,t):
    for e,r,l in rules:
        if f.endswith(e) and re.search(r,t): return l
    return None
files=[l for l in git('diff','--name-only').split()]+['radixox/src/uring/fuzz.rs']
segs={}
for f in files:
    if f.endswith('fuzz.rs'): segs[f]=[('fuzz','',open(f'{W}/{f}').read())]; continue
    a=git('show',f'HEAD:{f}').splitlines(True); b=open(f'{W}/{f}').read().splitlines(True); out=[]
    for tag,i1,i2,j1,j2 in difflib.SequenceMatcher(None,a,b,autojunk=False).get_opcodes():
        x,y=''.join(a[i1:i2]),''.join(b[j1:j2])
        if tag=='equal': out.append((None,x,y)); continue
        if tag=='insert':   # un paragraphe = une étiquette
            ps=[p for p in re.split(r'(?<=\n\n)',y) if p]; ls=[label(f,p) for p in ps]
            for i,p in enumerate(ps):
                l=ls[i] or next((q for q in ls[:i][::-1]+ls[i:] if q),None)
                if not l: raise SystemExit(f'sans étiquette {f}: {y}')
                ls[i]=l; out.append((l,'}\n\n' if 'close_queued: bool' in p else '',p))
        else: out.append((label(f,x+y),x,y))
    segs[f]=out
msgs=dict(eval(open(sys.argv[1]).read()))
for f,s in segs.items():
    for l,x,y in s:
        if l: print(f"{l:10} {f.split('/')[-1]:12} -{x.count(chr(10))} +{y.count(chr(10))}  {(y or x).strip().splitlines()[0][:80]}")
if '--go' in sys.argv:
    for k,l in enumerate(order):
        done=set(order[:k+1])
        for f,s in segs.items():
            if not any(x[0]==l for x in s): continue
            t=''.join(y if (q is None or q in done) else x for q,x,y in s)
            h=git('hash-object','-w','--stdin',inp=t).strip(); git('update-index','--add','--cacheinfo',f'100644,{h},{f}')
        git('commit','-q','-F','-',inp=msgs[l]+T); print(git('log','--oneline','-1').strip())
    print('reste:',git('status','--short'))
