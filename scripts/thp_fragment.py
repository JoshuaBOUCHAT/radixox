#!/usr/bin/env python3
"""Fragmente la mémoire libre en trous de 4 Kio (scripts/thp_bench.sh, FRAGMENT_GB).

Prend GB Gio en pages de 4 Kio (MADV_NOHUGEPAGE), les touche toutes, puis rend une page
sur deux : la mémoire libre existe encore, mais plus en blocs de 2 Mio. Les blocs de 2 Mio
restés libres sont ensuite pris en huge pages. Une faute en huge page doit alors compacter
(ou reprendre du cache). Garde tout jusqu'à SIGTERM.

    thp_fragment.py GB READY_FILE
"""
import mmap
import signal
import sys
import time

PAGE = 4096
gb = float(sys.argv[1])
ready = sys.argv[2]
size = int(gb * (1 << 30)) // (2 << 20) * (2 << 20)

m = mmap.mmap(-1, size, flags=mmap.MAP_PRIVATE | mmap.MAP_ANONYMOUS)
m.madvise(mmap.MADV_NOHUGEPAGE)
for off in range(0, size, PAGE):
    m[off] = 1
# une page sur deux rendue : trous de 4 Kio entre des pages prises
for off in range(PAGE, size, 2 * PAGE):
    m.madvise(mmap.MADV_DONTNEED, off, PAGE)


def free_huge_bytes():
    """Blocs libres d'ordre ≥ 9 (2 Mio et plus), toutes zones."""
    total = 0
    for line in open("/proc/buddyinfo"):
        counts = [int(x) for x in line.split()[4:]]
        for order, n in enumerate(counts):
            if order >= 9:
                total += n * (PAGE << order)
    return total


# Les blocs de 2 Mio encore libres sont pris en huge pages (sans compactage : ils sont
# libres) : il n'en reste presque plus pour le serveur.
keep = []
for _ in range(16):
    left = free_huge_bytes() // (2 << 20) * (2 << 20)
    if left < (8 << 20):
        break
    h = mmap.mmap(-1, left, flags=mmap.MAP_PRIVATE | mmap.MAP_ANONYMOUS)
    h.madvise(mmap.MADV_HUGEPAGE)
    for off in range(0, left, PAGE):
        h[off] = 1
    keep.append(h)
open(ready, "w").write(f"ok {free_huge_bytes() >> 20} Mio\n")

signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
while True:
    time.sleep(3600)
