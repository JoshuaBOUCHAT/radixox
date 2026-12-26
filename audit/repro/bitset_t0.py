"""Bits écrits après T0 dans le dump ? usage : bitset_t0.py <binaire> <tours>
BGSAVE, puis dans le même envoi DEL d'un tiers des bitsets et SETBIT sur les autres ;
redémarrage sur le dump : chaque bitset doit avoir exactement ses bits d'avant BGSAVE."""
import os, random, shutil, signal, socket, subprocess, sys, time
binary, rounds = sys.argv[1], int(sys.argv[2])
NB, BITS, STEP, UNIT = 24, 800000, 40, 4096
def port():
    s = socket.socket(); s.bind(("127.0.0.1", 0)); p = s.getsockname()[1]; s.close(); return p
def enc(*a):
    return b"*%d\r\n" % len(a) + b"".join(b"$%d\r\n%s\r\n" % (len(x), x) for x in (str(v).encode() for v in a))
class C:
    def __init__(s, p):
        for _ in range(1500):
            try: s.s = socket.create_connection(("127.0.0.1", p)); break
            except OSError: time.sleep(.02)
        else: raise SystemExit("serveur absent")
        s.f = s.s.makefile("rb")
    def one(s):
        l = s.f.readline()
        if not l: raise SystemExit("connexion fermée")
        if l[:1] == b"$" and l != b"$-1\r\n": return s.f.read(int(l[1:]) + 2)[:-2]
        return l.strip()
    def __call__(s, cmds):
        s.s.sendall(b"".join(enc(*c) for c in cmds)); return [s.one() for _ in cmds]
d = f"{os.environ['TMPD']}/bits-{os.getpid()}"
def start():
    p = port()
    env = dict(os.environ, RADIXOX_PORT=str(p), RADIXOX_DIR=d, RADIXOX_SAVE="", RADIXOX_MAXMEMORY="256mb")
    q = subprocess.Popen([binary], env=env, stdout=open(d + ".log", "a"), stderr=subprocess.STDOUT); return q, C(p)
bad = 0
FILL = [b"".join(enc("SETBIT", "b00", (i + j) * STEP, 1) for j in range(5000)) for i in range(0, BITS, 5000)]
for r in range(rounds):
    shutil.rmtree(d, ignore_errors=True); os.makedirs(d)
    q, c = start()
    for x in FILL:
        c.s.sendall(x)
        for _ in range(5000): c.f.readline()
    c([("BITOP", "OR", f"b{b:02}", "b00") for b in range(1, NB)])
    t0 = [int(x[1:]) for x in c([("BITCOUNT", f"b{b:02}") for b in range(NB)])]
    assert t0 == [BITS] * NB
    # Le parcours entame b00 (pause), puis des bitsets supprimés remplissent la pile au-delà
    # des tampons de la save, puis une écriture par tranche de b00 (une tranche déjà vidée
    # est protégée), étalées pendant que la pile s'écrit.
    random.seed(r)
    assert b"started" in c([("BGSAVE",)])[0]
    time.sleep(random.uniform(.0005, .006))
    c([("DEL", f"b{b:02}") for b in random.sample(range(1, NB), 12)])
    post = [("SETBIT", "b00", u * UNIT + 7, 1) for u in range(BITS * STEP // UNIT)]
    random.shuffle(post)
    for k in range(0, len(post), 200): c(post[k:k + 200])
    for _ in range(4000):
        i = c([("INFO",)])[0]
        if b"rdb_bgsave_in_progress:0" in i: break
        time.sleep(.005)
    assert b"rdb_last_bgsave_status:ok" in i
    q.send_signal(signal.SIGKILL); q.wait()
    q, c = start()
    got = [int(x[1:]) for x in c([("BITCOUNT", f"b{b:02}") for b in range(NB)])]
    wrong = {f"b{b:02}": got[b] - t0[b] for b in range(NB) if got[b] != t0[b]}
    bad += bool(wrong)
    if wrong: print("tour", r, "écarts", wrong)
    q.kill(); q.wait()
shutil.rmtree(d, ignore_errors=True)
print(f"{binary} : {bad} dumps faux sur {rounds}")
