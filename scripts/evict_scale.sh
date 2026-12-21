#!/bin/bash
# Cache sous maxmemory à plusieurs tailles, RadixOx contre Valkey réglé « comme en prod » :
# pour chaque taille B, RadixOx tourne avec maxmemory = B (sa limite couvre tout le
# processus, tampons noyau compris) ; Valkey avec le plus grand maxmemory dont le pic de
# mémoire réel (memory.peak du cgroup, tout compris) tient dans B, cherché par essais.
#
#   scripts/evict_scale.sh                       # 64 Mio, 256 Mio, 1 Gio, 4 Gio : ~15 min
#   SIZES="64 256" scripts/evict_scale.sh         # tailles en Mio
#   VK_MEM_64=40 scripts/evict_scale.sh           # maxmemory Valkey imposé (Mio), sans recherche
#   RX_ONLY=1 scripts/evict_scale.sh              # RadixOx seul (Valkey inchangé) : ~6 min
#
# SLOW_SIZES (défaut 512) : à ces tailles, une passe de plus pour chacun, avec le même
# maxmemory, et 7 clients lents en plus des 60 (scripts/slow_readers.py : GET en continu
# sur les clés chaudes, lecture à 32 Kio/s) pendant la chauffe et la mesure.
#
# Charge : remplissage pipeliné (1,2 × la capacité en clés de 100 o), puis Zipf 0,99 sur
# ~4 × la capacité, 1:4 SET:GET, 60 clients sans pipeline : chauffe 10 s, mesure 8 s.
# Placement comme readme_bench.sh : serveur CPU 0 (bio de Valkey sur 1), memtier 3–5, 9–11.
set -euo pipefail
export RADIXOX_SAVE=""

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SIZES="${SIZES:-64 256 512 1024 4096}"
SLOW_SIZES="${SLOW_SIZES:-512}"
POLICY="${POLICY:-allkeys-lru}"
WARM="${WARM:-10}"
TEST_TIME="${TEST_TIME:-8}"
DIR="${DIR:-$ROOT/target/evict-scale}"
RX_BIN="${RX_BIN:-$ROOT/target/evict/release/radixox}"
CLIENT_CPUS=3-5,9-11
PORT=6611
mkdir -p "$DIR"
SUM="$DIR/summary.txt"
: >"$SUM"
say() { echo "$*" | tee -a "$SUM"; }

[ -n "${RX_BIN_KEEP:-}" ] || cargo build -q --release -p radixox --features eviction \
  --manifest-path "$ROOT/Cargo.toml" --target-dir "$ROOT/target/evict"

UNIT=""
cleanup() { [ -z "$UNIT" ] || systemctl --user stop "$UNIT.scope" 2>/dev/null || true; UNIT=""; }
trap cleanup EXIT

# serveur dans sa propre scope : nom_de_scope mémoire_max_Mio commande…
start() {
  UNIT="evs-$1-$$"
  systemd-run --user --scope -q --unit="$UNIT" -p MemoryMax="$2M" -p MemorySwapMax=0 "${@:3}" >"$DIR/$1.log" 2>&1 &
  for _ in $(seq 200); do redis-cli -p $PORT PING >/dev/null 2>&1 && return; sleep 0.05; done
  echo "$1 absent" >&2; exit 1
}
peak_mib() {
  local cg; cg=/sys/fs/cgroup$(systemctl --user show -p ControlGroup --value "$UNIT.scope")
  echo $(( $(cat "$cg/memory.peak") >> 20 ))
}
info() { redis-cli -p $PORT INFO | tr -d '\r' | awk -F: -v k="$1" '$1 == k {print $2}'; }
mt() {
  taskset -c $CLIENT_CPUS memtier_benchmark -s 127.0.0.1 -p $PORT --protocol=redis -d 100 --key-prefix 'key:' \
    --distinct-client-seed --randomize --hide-histogram "$@" 2>>"$DIR/mt.err"
}

# une passe : rx|vk taille_Mio maxmemory_Mio → ligne de résultat (et PEAK, HITS globaux)
run() {
  local srv=$1 size=$2 mem=$3
  local cap=$(( size * 1048576 / 100 )) space
  space=$(( cap * 4 ))
  rm -rf "$DIR/data"; mkdir -p "$DIR/data"
  if [ "$srv" = rx ]; then
    start rx "$(( size * 2 + 256 ))" env RADIXOX_PORT=$PORT RADIXOX_DIR="$DIR/data" RADIXOX_CPU_PIN=0 \
      RADIXOX_MAXMEMORY="${mem}mb" RADIXOX_MAXMEMORY_POLICY=$POLICY "$RX_BIN"
  else
    start vk "$(( size * 2 + 256 ))" taskset -c 0,1 valkey-server --port $PORT --bind 127.0.0.1 --save "" \
      --appendonly no --dir "$DIR/data" --server-cpulist 0 --bio-cpulist 1 \
      --maxmemory "${mem}mb" --maxmemory-policy $POLICY
  fi
  local t0=$SECONDS
  mt --threads 2 --clients 4 --pipeline 64 --ratio 1:0 --key-pattern R:R --key-minimum 1 \
    --key-maximum $space --requests $(( cap * 12 / 80 )) >/dev/null
  local fill=$(( SECONDS - t0 ))
  local z=(--threads 6 --clients 10 --pipeline 1 --ratio 1:4 --key-pattern Z:Z --key-zipf-exp 0.99
           --key-minimum 1 --key-maximum $space)
  local slow_pid=""
  if [ -n "${SLOW:-}" ]; then
    python3 "$ROOT/scripts/slow_readers.py" $PORT 7 $(( WARM + TEST_TIME + 2 )) 32 1000 >"$DIR/slow.out" 2>&1 &
    slow_pid=$!
  fi
  mt "${z[@]}" --test-time "$WARM" >/dev/null
  local o; o=$(mt "${z[@]}" --test-time "$TEST_TIME" --print-percentiles 50,99,99.9)
  PEAK=$(peak_mib)
  HITS=$(echo "$o" | awk '$1 == "Gets" {printf "%.1f", 100 * $3 / ($3 + $4)}')
  local ops p99 keys rss extra=""
  ops=$(echo "$o" | awk '$1 == "Totals" {printf "%.0f", $2}')
  p99=$(echo "$o" | awk '$1 == "Totals" {print $7}')
  keys=$(redis-cli -p $PORT DBSIZE)
  rss=$(( $(awk '/VmRSS/ {print $2}' "/proc/$(ss -ltnp | grep ":$PORT " | grep -o 'pid=[0-9]*' | head -1 | cut -d= -f2)/status") >> 10 ))
  if [ "$srv" = rx ]; then
    extra="  -OOM $(info oom_rejected_commands)  infractions $(info maxmemory_cap_violations)  sorties bloquées fermées $(info output_stalled_closed)"
  else
    extra="  clients fermés $(redis-cli -p $PORT INFO | tr -d '\r' | awk -F: '$1 == "client_output_buffer_limit_disconnections" {print $2}')"
  fi
  if [ -n "$slow_pid" ]; then wait "$slow_pid" || true; extra="$extra  [$(cat "$DIR/slow.out")]"; fi
  LINE="$srv maxmemory ${mem} Mio : pic $PEAK Mio (RSS fin $rss), $keys clés, succès $HITS %, $ops ops/s, p99 $p99 ms, remplissage ${fill} s$extra"
  redis-cli -p $PORT SHUTDOWN NOSAVE >/dev/null 2>&1 || true
  sleep 0.5; cleanup
}

for size in $SIZES; do
  say "== $size Mio"
  run rx "$size" "$size"; say "$LINE"
  [ "$PEAK" -le "$size" ] || say "!! RadixOx au-delà de sa limite"
  if [ -n "${RX_ONLY:-}" ]; then
    if [[ " $SLOW_SIZES " == *" $size "* ]]; then
      say "-- $size Mio avec 7 clients lents"
      SLOW=1 run rx "$size" "$size"; say "$LINE"
    fi
    continue
  fi
  forced="VK_MEM_$size"
  if [ -n "${!forced:-}" ]; then
    run vk "$size" "${!forced}"; say "$LINE"
    best="$LINE"; mem=${!forced}
  fi
  # premier essai : le surcoût de Valkey au-delà de maxmemory est presque fixe (~9 Mio
  # mesurés à 64 Mio), plus ~3 % de fragmentation
  mem=$(( size * 97 / 100 - 10 ))
  [ -n "${!forced:-}" ] || best=""
  for try in 1 2 3; do
    [ -z "${!forced:-}" ] || break
    run vk "$size" "$mem"; say "  essai $try : $LINE"
    if [ "$PEAK" -le "$size" ]; then best="$LINE"; fi
    # proportionnel, 1,5 % de marge ; fini si sous la taille à moins de 3 %
    if [ "$PEAK" -le "$size" ] && [ $(( PEAK * 100 )) -ge $(( size * 97 )) ]; then break; fi
    mem=$(( mem * size * 985 / 1000 / PEAK ))
  done
  say "${best:-!! Valkey : aucun essai sous $size Mio}"
  if [[ " $SLOW_SIZES " == *" $size "* ]]; then
    say "-- $size Mio avec 7 clients lents, mêmes réglages"
    SLOW=1 run rx "$size" "$size"; say "$LINE"
    vkmem=$(echo "${best:-}" | awk '{print $3}')
    SLOW=1 run vk "$size" "${vkmem:-$mem}"; say "$LINE"
  fi
done
