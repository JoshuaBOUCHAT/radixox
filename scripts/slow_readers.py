#!/usr/bin/env python3
"""Clients lents : envoient des GET en continu sur les clés chaudes, lisent au compte-gouttes.

    slow_readers.py port nb_clients durée_s [lecture_Kio_s] [clé_max]

Chaque client envoie des lots de 100 GET (non bloquant : tant que le serveur lit) et ne
lit que `lecture_Kio_s` par seconde. Ce que le serveur ne peut pas envoyer s'accumule
chez lui : un serveur sans borne de sortie grossit, un serveur borné arrête de lire ou
ferme. Affiche à la fin : octets envoyés, reçus, connexions fermées par le serveur.
"""
import random
import select
import socket
import sys
import time

port, n, dur = int(sys.argv[1]), int(sys.argv[2]), float(sys.argv[3])
rate = int(sys.argv[4] if len(sys.argv) > 4 else 32) * 1024
kmax = int(sys.argv[5] if len(sys.argv) > 5 else 1000)

socks = []
for _ in range(n):
    s = socket.socket()
    s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 16 << 10)
    s.connect(("127.0.0.1", port))
    s.setblocking(False)
    socks.append(s)

def batch():
    return b"".join(b"GET key:%d\r\n" % random.randint(1, kmax) for _ in range(100))

pending = {s: batch() for s in socks}
sent = recv = closed = 0
alive = set(socks)
t0 = last = time.monotonic()
budget = 0.0
while alive and time.monotonic() - t0 < dur:
    now = time.monotonic()
    budget += (now - last) * rate * len(alive)
    last = now
    _, w, _ = select.select([], list(alive), [], 0.01)
    for s in w:
        try:
            k = s.send(pending[s])
        except (BlockingIOError, InterruptedError):
            continue
        except OSError:
            alive.discard(s); closed += 1
            continue
        sent += k
        pending[s] = pending[s][k:] or batch()
    # lecture lente, répartie sur les clients
    per = int(budget / max(1, len(alive)))
    if per >= 4096:
        for s in list(alive):
            try:
                d = s.recv(per)
            except (BlockingIOError, InterruptedError):
                continue
            except OSError:
                alive.discard(s); closed += 1
                continue
            if not d:
                alive.discard(s); closed += 1
                continue
            recv += len(d)
            budget -= len(d)
    time.sleep(0.005)
print(f"lents : {n} clients, envoyé {sent >> 10} Kio, reçu {recv >> 10} Kio, fermés par le serveur {closed}")
