"""Données de départ de scripts/bench_prod.sh, en RESP pour `redis-cli --pipe`.

Usage : bench_prod_fill.py SESSIONS USERS QUEUES QUEUE_LEN PLAYERS > fill.resp

- sess:N   chaîne de 200 à 800 o, EX 1800 (session web)
- user:N   hash de 4 champs (profil : name, email, visits, plan)
- queue:N  liste de QUEUE_LEN éléments de 256 o (file de tâches)
- lb       ZSet de PLAYERS membres player:N (classement)
"""
import random
import sys

sessions, users, queues, queue_len, players = map(int, sys.argv[1:6])
rnd = random.Random(42)
out = sys.stdout.buffer
ALPHA = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789"
BLOB = bytes(rnd.choice(ALPHA) for _ in range(4096))


def cmd(*args):
    parts = [b"*%d\r\n" % len(args)]
    for a in args:
        a = a if isinstance(a, bytes) else str(a).encode()
        parts.append(b"$%d\r\n%s\r\n" % (len(a), a))
    out.write(b"".join(parts))


def blob(n):
    o = rnd.randrange(0, len(BLOB) - n)
    return BLOB[o:o + n]


for i in range(1, sessions + 1):
    cmd(b"SET", b"sess:%d" % i, blob(rnd.randint(200, 800)), b"EX", b"1800")
for i in range(1, users + 1):
    cmd(b"HSET", b"user:%d" % i, b"name", blob(rnd.randint(8, 24)), b"email", blob(rnd.randint(16, 40)),
        b"visits", str(rnd.randint(0, 5000)), b"plan", rnd.choice([b"free", b"pro", b"team"]))
for q in range(1, queues + 1):
    for _ in range(queue_len):
        cmd(b"LPUSH", b"queue:%d" % q, blob(256))
for i in range(1, players + 1):
    cmd(b"ZADD", b"lb", str(rnd.randint(0, 1_000_000)), b"player:%d" % i)
