"""Synthèse de scripts/bench_prod.sh. Usage : bench_prod_summary.py OUT ROUNDS TEST_TIME "PROFILS"

Par profil : débit, latences (ms), part d'un cœur occupée par le serveur, opérations par
seconde de CPU serveur ; médiane des rounds. Puis mémoire après chargement et en fin.
"""
import json
import statistics
import sys
from pathlib import Path

out, rounds, test_time = Path(sys.argv[1]), int(sys.argv[2]), float(sys.argv[3])
profiles = sys.argv[4].split()
NAMES = {"rx": "RadixOx", "vk": "Valkey"}


def run(p, srv, r):
    j = json.loads((out / f"run_{p}_{srv}_r{r}.json").read_text())["ALL STATS"]
    t = j["Totals"]
    lat = t["Percentile Latencies"]
    cpu_ms = int((out / f"cpu_{p}_{srv}_r{r}.txt").read_text())
    return {
        "ops": t["Ops/sec"],
        "p50": lat["p50.00"], "p99": lat["p99.00"], "p999": lat["p99.90"], "p9999": lat["p99.99"],
        "core": cpu_ms / 1000 / test_time,
        "eff": t["Ops/sec"] * test_time / (cpu_ms / 1000) if cpu_ms else float("nan"),
    }


def med(runs, k):
    return statistics.median(x[k] for x in runs)


print(f"{rounds} round(s) de {test_time:.0f} s par profil et par serveur, un cœur chacun ; latences en ms\n")
hdr = f"{'profil':12} {'serveur':8} {'ops/s':>10} {'p50':>7} {'p99':>7} {'p99.9':>7} {'p99.99':>7} {'cœur':>5} {'ops/s CPU':>10}"
print(hdr)
print("-" * len(hdr))
ratios = []
for p in profiles:
    res = {}
    for srv in ("rx", "vk"):
        runs = [run(p, srv, r) for r in range(1, rounds + 1)]
        res[srv] = {k: med(runs, k) for k in runs[0]}
        x = res[srv]
        extra = ""
        subs = out / f"run_{p}_{srv}_r1.subs"
        if subs.exists():
            extra = f"  abonnés vivants {subs.read_text().strip()}"
        print(f"{p if srv == 'rx' else '':12} {NAMES[srv]:8} {x['ops']:>10,.0f} {x['p50']:7.3f} {x['p99']:7.3f}"
              f" {x['p999']:7.3f} {x['p9999']:7.3f} {x['core']:5.2f} {x['eff']:>10,.0f}{extra}")
    r, v = res["rx"], res["vk"]
    ratios.append((p, r["ops"] / v["ops"], r["p99"] / v["p99"], r["eff"] / v["eff"]))
    print()

print(f"{'profil':12} {'débit rx/vk':>12} {'p99 rx/vk':>10} {'ops/CPU rx/vk':>14}")
for p, o, l, e in ratios:
    print(f"{p:12} {o:12.2f} {l:10.2f} {e:14.2f}")
print()
for srv in ("rx", "vk"):
    fill = (out / f"rss_fill_{srv}.txt").read_text().strip()
    end = (out / f"rss_end_{srv}.txt").read_text().strip()
    print(f"RSS {NAMES[srv]:8} après chargement {fill:>5} Mo, en fin {end:>5} Mo")
