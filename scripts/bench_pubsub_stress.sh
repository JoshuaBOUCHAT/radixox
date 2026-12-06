#!/bin/bash
# Stress Pub/Sub, RadixOx contre Valkey, un cœur chacun : scénarios qui montent jusqu'à
# faire céder un serveur (débit qui s'effondre, latence qui explose, pertes, abonnés
# déconnectés, mémoire, arrêt). Client : scripts/pubsubload (latence de bout en bout,
# pertes comptées par abonné).
#
#   scripts/bench_pubsub_stress.sh                         # ~3 min (≈18 points × 2 serveurs × ~5 s)
#   SCENARIOS="fanout decoy" TIME=3 scripts/bench_pubsub_stress.sh
#
# Scénarios :
#   fanout     1 canal, 100 / 1 000 / 5 000 abonnés
#   decoy      20 abonnés sur 10 canaux + 1 k / 10 k / 100 k motifs leurres ch:N:evt:*
#   star       idem, leurres *:N:evt (étoile en tête : pire cas d'un arbre de motifs)
#   channels   100 000 canaux (2 000 connexions × 50 canaux), publication au hasard
#   big        messages de 16 Kio, 1 canal, 200 abonnés
#   slow       1 canal, 50 abonnés dont 10 ne lisent pas, messages de 1 Kio
#   churn      20 abonnés + 8 connexions SUBSCRIBE/UNSUBSCRIBE en boucle
#   storm      1 000 abonnés sur 10 canaux + 10 PSUBSCRIBE ch:* + 10 k leurres + churn 4
#
# Conditions : serveurs relancés à vide à chaque point, thread principal sur le CPU 0
# (Valkey io-threads 1, bio sur le CPU 1, limites de sortie par défaut : pubsub
# 32mb 8mb 60), client sur les CPU 2–11, chaque serveur sous MemoryMax=4G.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="${OUT:-$(mktemp -d /tmp/pubsub_stress.XXXX)}"
TIME="${TIME:-4}"
SCENARIOS="${SCENARIOS:-fanout decoy star channels big slow churn storm}"
RX_PORT=6521
VK_PORT=6522
CLIENT_CPUS=2-11
mkdir -p "$OUT"

if [ -z "${RX_BIN:-}" ]; then
  (cd "$ROOT" && cargo nostd -q) || exit 1
  RX_BIN="$ROOT/target/release/radixox-nostd"
fi
(cd "$ROOT/scripts/pubsubload" && cargo build --release -q) || exit 1
LOAD="$ROOT/scripts/pubsubload/target/release/pubsubload"

server_pid() { ss -ltnp | grep ":$1 " | grep -o 'pid=[0-9]*' | head -1 | cut -d= -f2; }
wait_port() {
  for _ in $(seq 50); do redis-cli -p "$1" PING >/dev/null 2>&1 && return 0; sleep 0.1; done
  return 1
}
start() {  # srv
  if [ "$1" = rx ]; then
    systemd-run --user --scope -q -p MemoryMax=4G -p MemorySwapMax=0 \
      env RADIXOX_PORT=$RX_PORT RADIXOX_SAVE= RADIXOX_DIR="$OUT" taskset -c 0 "$RX_BIN" >>"$OUT/rx.log" 2>&1 &
    wait_port $RX_PORT
  else
    systemd-run --user --scope -q -p MemoryMax=4G -p MemorySwapMax=0 \
      taskset -c 0,1 valkey-server --port $VK_PORT --bind 127.0.0.1 --save "" --appendonly no \
      --io-threads 1 --server-cpulist 0 --bio-cpulist 1 --maxclients 20000 --dir "$OUT" >>"$OUT/vk.log" 2>&1 &
    wait_port $VK_PORT
  fi
}
port_of() { [ "$1" = rx ] && echo $RX_PORT || echo $VK_PORT; }

points() {  # scénario → lignes « nom|arguments »
  case "$1" in
    fanout) for s in 100 1000 5000; do echo "fanout-$s|--channels 1 --subs $s --pubs 8 --pipeline 16 --sub-threads 8"; done ;;
    decoy) for d in 1000 10000 100000; do echo "decoy-$d|--channels 10 --subs 20 --decoys $d --decoy-kind prefix"; done ;;
    star) for d in 10000 100000; do echo "star-$d|--channels 10 --subs 20 --decoys $d --decoy-kind star"; done ;;
    channels) echo "channels-100k|--channels 100000 --subs 2000 --chans-per-sub 50 --sub-threads 8" ;;
    big) echo "big-16k|--channels 1 --subs 200 --size 16384 --pubs 4 --pipeline 4 --sub-threads 8" ;;
    slow) echo "slow-10of50|--channels 1 --subs 50 --slow 10 --size 1024" ;;
    churn) echo "churn-8|--channels 10 --subs 20 --churn 8" ;;
    storm) echo "storm|--channels 10 --subs 1000 --psubs 10 --decoys 10000 --churn 4 --sub-threads 8" ;;
  esac
}

TICK=$(getconf CLK_TCK)
: >"$OUT/results.txt"
i=0
for sc in $SCENARIOS; do
  while IFS='|' read -r name args; do
    i=$((i + 1))
    order="rx vk"; [ $((i % 2)) = 0 ] && order="vk rx"
    for srv in $order; do
      start "$srv" || { echo "$name $srv : serveur absent"; continue; }
      port=$(port_of "$srv"); pid=$(server_pid "$port")
      c0=$(awk '{print $14 + $15}' "/proc/$pid/stat")
      # shellcheck disable=SC2086
      line=$(timeout 120 taskset -c $CLIENT_CPUS "$LOAD" --port "$port" --time "$TIME" $args 2>"$OUT/${name}_$srv.err")
      if kill -0 "$pid" 2>/dev/null; then
        c1=$(awk '{print $14 + $15}' "/proc/$pid/stat")
        hwm=$(awk '/VmHWM/ {printf "%d", $2 / 1024}' "/proc/$pid/status")
        alive=1
        redis-cli -p "$port" SHUTDOWN NOSAVE >/dev/null 2>&1
      else
        c1=$c0; hwm=0; alive=0
      fi
      for _ in $(seq 50); do kill -0 "$pid" 2>/dev/null || break; sleep 0.1; done
      kill -9 "$pid" 2>/dev/null
      echo "$name $srv $line cpu_ms=$(( (c1 - c0) * 1000 / TICK )) rss_peak_mb=$hwm alive=$alive" | tee -a "$OUT/results.txt"
    done
  done < <(points "$sc")
done

python3 - "$OUT/results.txt" <<'EOF' | tee "$OUT/summary.txt"
import sys
rows = {}
order = []
for l in open(sys.argv[1]):
    f = l.split()
    if len(f) < 3:
        continue
    kv = dict(x.split("=", 1) for x in f[2:] if "=" in x)
    if f[0] not in rows:
        order.append(f[0])
    rows.setdefault(f[0], {})[f[1]] = kv
def k(v):
    v = float(v)
    return f"{v/1e6:.2f}M" if v >= 1e6 else f"{v/1e3:.0f}k"
def cell(kv):
    if not kv:
        return "—"
    if kv.get("alive") == "0":
        return "ARRÊTÉ " + kv.get("errors", "")[:40]
    if "error" in kv:
        return "erreur " + kv["error"]
    cpu = float(kv["cpu_ms"]) / 1000
    per_cpu = float(kv["delivered"]) / cpu if cpu > 0 else 0
    s = f"pub {k(kv['pub_rate'])}/s  livr {k(kv['deliv_rate'])}/s  p99 {int(kv['lat_p99_us'])/1000:.2f} ms  p99.9 {int(kv['lat_p999_us'])/1000:.2f}  max {int(kv['lat_max_us'])/1000:.1f}  livr/s CPU {k(per_cpu)}  RSS {kv['rss_peak_mb']} Mo"
    if kv["lost"] != "0": s += f"  PERDUS {kv['lost']}"
    if kv["dropped_fast"] != "0": s += f"  rapides déconnectés {kv['dropped_fast']}"
    if kv["dropped_slow"] != "0/0": s += f"  lents déconnectés {kv['dropped_slow']}"
    if kv["churn_rate"] != "0": s += f"  churn {k(kv['churn_rate'])}/s"
    if kv["errors"] != "none": s += f"  erreurs {kv['errors'][:60]}"
    return s
for n in order:
    r = rows[n]
    print(n)
    print("  rx :", cell(r.get("rx")))
    print("  vk :", cell(r.get("vk")))
    a, b = r.get("rx"), r.get("vk")
    if a and b and "deliv_rate" in a and "deliv_rate" in b and float(b["deliv_rate"]) > 0:
        print(f"  livraisons rx/vk : {float(a['deliv_rate'])/float(b['deliv_rate']):.2f}")
EOF
echo "résultats : $OUT"
