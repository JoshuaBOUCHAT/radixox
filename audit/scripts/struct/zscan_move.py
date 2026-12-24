
import sys; sys.path.insert(0,"/home/joshua/rust/radixox-audit/struct/target/fuzz")
from resp import *
for w in ("rx","vk"):
    r,_=start(w); r.pipe([["ZADD","k",i,"m%d"%i] for i in range(1000)])
    cur,got=b"0",[]; first=True
    while 1:
        cur,ks=r("ZSCAN","k",cur,"COUNT",10); got+=ks[::2]
        if first: r("ZADD","k",-1,"m900"); first=False   # présent tout le long, score baissé
        if cur==b"0": break
    print(w,"m900 rendu",got.count(b"m900"),"fois ; total",len(got))
