#!/bin/bash
# RadixOx et Valkey avec le MÊME maxmemory, sans réglage préalable : on regarde après coup
# ce que chacun fait de la limite (pic réel, clés, dépassement). Valkey en save sans fork
# (`forkless-policy prefer-forkless`, Valkey ≥ 9.2), le plus économe en mémoire des siens.
#
#   scripts/same_limit.sh                 # 512 Mio et 1 Gio : ~7 min
#   SIZES="512 1024 4096" scripts/same_limit.sh
#   SIZES=1024 MODES=tendu SRVS=rx scripts/same_limit.sh   # une seule passe
#   RX_ENV="RADIXOX_SAVE_RESERVE=256mb" …                  # variables de plus pour RadixOx
#
# Par taille, deux scénarios pour chacun :
#   normal  : remplissage pipeliné (1,2 × la capacité en clés de 100 o), puis Zipf 0,99 sur
#             ~4 × la capacité, 1:4 SET:GET, 60 clients sans pipeline, chauffe 10 s, mesure 8 s ;
#   tendu   : pareil, plus 7 clients lents (scripts/slow_readers.py : GET en continu sur les
#             clés chaudes, lecture à 32 Kio/s) et un BGSAVE lancé au début de la mesure.
# Pic cgroup = memory.peak (tout compris, dont le cache des fichiers écrits par la save,
# que le noyau peut reprendre) ; pic anon = max de `anon` de memory.stat, relevé toutes les
# 50 ms (mémoire du processus seule). Cgroup à 2 × la taille + 256 Mio : un dépassement se voit
# au lieu de tuer le serveur.
set -euo pipefail
export RADIXOX_SAVE=""

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SIZES="${SIZES:-512 1024}"
POLICY="${POLICY:-allkeys-lru}"
WARM="${WARM:-10}"
TEST_TIME="${TEST_TIME:-8}"
DIR="${DIR:-$ROOT/target/same-limit}"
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
SAMPLER=""
cleanup() {
  [ -z "$SAMPLER" ] || kill "$SAMPLER" 2>/dev/null || true; SAMPLER=""
  [ -z "$UNIT" ] || systemctl --user stop "$UNIT.scope" 2>/dev/null || true; UNIT=""
}
trap cleanup EXIT

start() {
  UNIT="sl-$1-$$"
  systemd-run --user --scope -q --unit="$UNIT" -p MemoryMax="$2M" -p MemorySwapMax=0 "${@:3}" >"$DIR/$1.log" 2>&1 &
  for _ in $(seq 200); do redis-cli -p $PORT PING >/dev/null 2>&1 && return; sleep 0.05; done
  echo "$1 absent" >&2; exit 1
}
cg() { echo "/sys/fs/cgroup$(systemctl --user show -p ControlGroup --value "$UNIT.scope")"; }
info() { redis-cli -p $PORT INFO | tr -d '\r' | awk -F: -v k="$1" '$1 == k {print $2}'; }
mt() {
  taskset -c $CLIENT_CPUS memtier_benchmark -s 127.0.0.1 -p $PORT --protocol=redis -d 100 --key-prefix 'key:' \
    --distinct-client-seed --randomize --hide-histogram "$@" 2>/dev/null
}

# une passe : rx|vk taille_Mio normal|tendu → LINE
run() {
  local srv=$1 size=$2 mode=$3
  local cap=$(( size * 1048576 / 100 )) space
  space=$(( cap * 4 ))
  rm -rf "$DIR/data"; mkdir -p "$DIR/data"
  if [ "$srv" = rx ]; then
    # shellcheck disable=SC2086
    start rx "$(( size * 2 + 256 ))" env ${RX_ENV:-} RADIXOX_PORT=$PORT RADIXOX_DIR="$DIR/data" RADIXOX_CPU_PIN=0 \
      RADIXOX_MAXMEMORY="${size}mb" RADIXOX_MAXMEMORY_POLICY=$POLICY "$RX_BIN"
  else
    start vk "$(( size * 2 + 256 ))" taskset -c 0,1 valkey-server --port $PORT --bind 127.0.0.1 --save "" \
      --appendonly no --dir "$DIR/data" --server-cpulist 0 --bio-cpulist 1 \
      --forkless-infrastructure-enabled yes --forkless-policy prefer-forkless \
      --maxmemory "${size}mb" --maxmemory-policy $POLICY
  fi
  local c; c=$(cg)
  ( m=0; while :; do a=$(awk '$1 == "anon" {print $2}' "$c/memory.stat" 2>/dev/null || echo 0)
      [ "${a:-0}" -gt "$m" ] && m=$a && echo "$m" >"$DIR/anon"; sleep 0.05; done ) &
  SAMPLER=$!
  local t0=$SECONDS
  mt --threads 2 --clients 4 --pipeline 64 --ratio 1:0 --key-pattern R:R --key-minimum 1 \
    --key-maximum $space --requests $(( cap * 12 / 80 )) >/dev/null
  local fill=$(( SECONDS - t0 ))
  local z=(--threads 6 --clients 10 --pipeline 1 --ratio 1:4 --key-pattern Z:Z --key-zipf-exp 0.99
           --key-minimum 1 --key-maximum $space)
  local slow_pid=""
  if [ "$mode" = tendu ]; then
    python3 "$ROOT/scripts/slow_readers.py" $PORT 7 $(( WARM + TEST_TIME + 2 )) 32 1000 >"$DIR/slow.out" 2>&1 &
    slow_pid=$!
  fi
  mt "${z[@]}" --test-time "$WARM" >/dev/null
  [ "$mode" = tendu ] && redis-cli -p $PORT BGSAVE >/dev/null
  local o; o=$(mt "${z[@]}" --test-time "$TEST_TIME" --print-percentiles 50,99,99.9)
  echo "$o" >"$DIR/$srv-$mode-$size.mt"
  local save=""
  if [ "$mode" = tendu ]; then
    for _ in $(seq 600); do [ "$(info rdb_bgsave_in_progress)" = 0 ] && break; sleep 0.1; done
    if [ "$srv" = rx ]; then
      save="  save $(info rdb_last_bgsave_status) $(info rdb_last_bgsave_time_ms) ms"
    else
      save="  save $(info rdb_last_bgsave_status) $(info rdb_last_bgsave_time_sec) s"
    fi
  fi
  kill "$SAMPLER" 2>/dev/null || true; SAMPLER=""
  local peak anon hits ops p99 keys extra=""
  peak=$(( $(cat "$c/memory.peak") >> 20 ))
  anon=$(( $(cat "$DIR/anon" 2>/dev/null || echo 0) >> 20 ))
  hits=$(echo "$o" | awk '$1 == "Gets" {printf "%.1f", 100 * $3 / ($3 + $4)}')
  ops=$(echo "$o" | awk '$1 == "Totals" {printf "%.0f", $2}')
  p99=$(echo "$o" | awk '$1 == "Totals" {print $7}')
  keys=$(redis-cli -p $PORT DBSIZE)
  if [ "$srv" = rx ]; then
    extra="  -OOM $(info oom_rejected_commands)  infractions $(info maxmemory_cap_violations)"
    [ "$mode" = tendu ] && extra="$extra  COW : $(redis-cli -p $PORT INFO | tr -d '\r' | awk -F: '/^save_cow_/ {sub("save_cow_", "", $1); printf "%s=%s ", $1, $2}')"
  else
    extra="  évincées $(info evicted_keys)"
  fi
  [ -z "$slow_pid" ] || { wait "$slow_pid" || true; extra="$extra  [$(cat "$DIR/slow.out")]"; }
  LINE="$srv $mode : pic cgroup $peak Mio, pic anon $anon Mio, $keys clés, succès $hits %, $ops ops/s, p99 $p99 ms, remplissage ${fill} s$save$extra"
  rm -f "$DIR/anon"
  redis-cli -p $PORT SHUTDOWN NOSAVE >/dev/null 2>&1 || true
  sleep 0.5; cleanup
}

say "charge machine : $(cut -d' ' -f1-3 /proc/loadavg)"
for size in $SIZES; do
  say "== maxmemory $size Mio pour les deux"
  for mode in ${MODES:-normal tendu}; do
    for srv in ${SRVS:-rx vk}; do run $srv "$size" $mode; say "$LINE"; done
  done
done
