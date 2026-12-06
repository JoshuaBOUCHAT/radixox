#!/bin/bash
# Profils proches de la production, RadixOx contre Valkey, un cœur chacun.
#
#   scripts/bench_prod.sh                                  # ~3 min (8 profils × 2 serveurs × 8 s)
#   TEST_TIME=5 PROFILES="cache session" scripts/bench_prod.sh   # essai rapide
#   ROUNDS=3 scripts/bench_prod.sh                         # médiane de 3 runs
#   VK_IO_THREADS=4 VK_CPUS=0,1,6,7 scripts/bench_prod.sh  # Valkey multi-thread
#
# Profils (48 connexions memtier sans pipeline, sauf cache-p16) :
#   cache        GET:SET 9:1, Zipf 0,99 sur 500k clés, valeurs de 64 à 1024 o
#   cache-p16    le même en pipeline 16 (client qui regroupe, proxy)
#   session      GET 6, SETEX 2, EXPIRE 2 (glissement) sur 200k sessions, uniforme
#   ratelimit    INCR puis EXPIRE 60 sur 100k compteurs, Zipf
#   profile      HGETALL 5, HGET 3, HINCRBY 1, HSET 1 sur 200k hashes, Zipf
#   queue        LPUSH puis RPOP sur 100 files de 500 tâches de 256 o
#   leaderboard  ZINCRBY 5, ZREVRANK 3, ZSCORE 1, ZREVRANGE 0 9 1 sur un ZSet de 100k
#   pubsub       PUBLISH sur 10 canaux ; 2 abonnés par canal + 4 PSUBSCRIBE ch:* (6 livraisons)
#
# Conditions : comme bench_vs_valkey.sh. Les deux serveurs tournent en même temps,
# thread principal sur le CPU 0, un seul sollicité à la fois, ordre alterné d'un
# profil à l'autre ; memtier sur les CPU 2–5 ; abonnés (redis-cli) sur 7–11.
# Résultats dans $OUT/summary.txt.
set -euo pipefail
export RADIXOX_SAVE="${RADIXOX_SAVE-}"

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="${OUT:-$(mktemp -d /tmp/bench_prod.XXXX)}"
TEST_TIME="${TEST_TIME:-8}"
ROUNDS="${ROUNDS:-1}"
PROFILES="${PROFILES:-cache cache-p16 session ratelimit profile queue leaderboard pubsub}"
CACHE_KEYS="${CACHE_KEYS:-500000}"
SESSIONS=200000 USERS=200000 QUEUES=100 QUEUE_LEN=500 PLAYERS=100000
SERVER_CPU=0
CLIENT_CPUS=2-5
SUB_CPUS=7-11
VK_IO_THREADS="${VK_IO_THREADS:-1}"
if [ -z "${VK_CPUS:-}" ]; then
  VK_CPUS="$SERVER_CPU,1"
  VK_EXTRA=(--server-cpulist "$SERVER_CPU" --bio-cpulist 1 --bgsave-cpulist 1 --aof-rewrite-cpulist 1)
else
  VK_EXTRA=()
fi
RX_PORT=6511
VK_PORT=6512
mkdir -p "$OUT"

if [ -z "${RX_BIN:-}" ]; then
  (cd "$ROOT" && cargo nostd -q)
  RX_BIN="$ROOT/target/release/radixox-nostd"
fi

pids=()
subs=()
cleanup() {
  for p in "${subs[@]}" "${pids[@]}"; do kill "$p" 2>/dev/null || true; done
}
trap cleanup EXIT

systemd-run --user --scope -q -p MemoryMax=4G -p MemorySwapMax=0 \
  env RADIXOX_PORT=$RX_PORT RADIXOX_DIR="$OUT" taskset -c $SERVER_CPU "$RX_BIN" >"$OUT/rx.log" 2>&1 &
pids+=($!)
systemd-run --user --scope -q -p MemoryMax=4G -p MemorySwapMax=0 \
  taskset -c "$VK_CPUS" valkey-server --port $VK_PORT --bind 127.0.0.1 --save "" \
  --appendonly no --io-threads "$VK_IO_THREADS" --dir "$OUT" "${VK_EXTRA[@]}" >"$OUT/vk.log" 2>&1 &
pids+=($!)

wait_port() {
  for _ in $(seq 50); do redis-cli -p "$1" PING >/dev/null 2>&1 && return; sleep 0.1; done
  echo "serveur absent sur $1" >&2; exit 1
}
server_pid() { ss -ltnp | grep ":$1 " | grep -o 'pid=[0-9]*' | head -1 | cut -d= -f2; }
cpu_ticks() { awk '{print $14 + $15}' "/proc/$1/stat"; }
rss_mb() { awk '/VmRSS/ {printf "%d", $2 / 1024}' "/proc/$1/status"; }
port_of() { [ "$1" = rx ] && echo $RX_PORT || echo $VK_PORT; }

wait_port $RX_PORT; wait_port $VK_PORT
RX_PID=$(server_pid $RX_PORT); VK_PID=$(server_pid $VK_PORT)
echo "RadixOx $(git -C "$ROOT" log -1 --format=%h) pid $RX_PID, Valkey $(valkey-server --version | awk '{print $3}') pid $VK_PID ; résultats dans $OUT"

mt() {  # port json [args…]
  local port=$1 json=$2; shift 2
  taskset -c $CLIENT_CPUS memtier_benchmark -s 127.0.0.1 -p "$port" --protocol=redis \
    --threads 4 --clients 12 --distinct-client-seed --randomize --hide-histogram \
    --print-percentiles 50,99,99.9,99.99 --json-out-file "$json" "$@" >"$json.log" 2>&1
}

# ── Données de départ ────────────────────────────────────────────────────────
python3 "$ROOT/scripts/bench_prod_fill.py" $SESSIONS $USERS $QUEUES $QUEUE_LEN $PLAYERS >"$OUT/fill.resp"
for srv in rx vk; do
  port=$(port_of $srv)
  mt "$port" "$OUT/fill_cache_$srv.json" --threads 1 --clients 1 --pipeline 64 --ratio 1:0 \
    --key-pattern P:P --requests allkeys --key-prefix cache: --key-minimum 1 --key-maximum $CACHE_KEYS \
    --data-size-range 64-1024
  redis-cli -p "$port" --pipe <"$OUT/fill.resp" >"$OUT/fill_$srv.log" 2>&1
  pid=$(server_pid "$port")
  echo "$(rss_mb "$pid")" >"$OUT/rss_fill_$srv.txt"
  echo "  $srv : DBSIZE $(redis-cli -p "$port" DBSIZE), RSS $(cat "$OUT/rss_fill_$srv.txt") Mo"
done

# ── Profils ──────────────────────────────────────────────────────────────────
profile_args() {
  case "$1" in
    cache) echo --pipeline 1 --ratio 1:9 --key-pattern Z:Z --key-zipf-exp 0.99 --key-prefix cache: \
             --key-minimum 1 --key-maximum $CACHE_KEYS --data-size-range 64-1024 ;;
    cache-p16) echo --pipeline 16 --ratio 1:9 --key-pattern Z:Z --key-zipf-exp 0.99 --key-prefix cache: \
             --key-minimum 1 --key-maximum $CACHE_KEYS --data-size-range 64-1024 ;;
    *) echo --pipeline 1 ;;
  esac
}

run_profile() {  # srv profil json
  local srv=$1 p=$2 json=$3 port
  port=$(port_of "$srv")
  case "$p" in
    cache|cache-p16)
      # shellcheck disable=SC2046
      mt "$port" "$json" $(profile_args "$p") --test-time "$TEST_TIME" ;;
    session)
      mt "$port" "$json" --test-time "$TEST_TIME" --key-prefix sess: --key-minimum 1 --key-maximum $SESSIONS \
        --data-size-range 200-800 \
        --command="GET __key__" --command-ratio=6 --command-key-pattern=R \
        --command="SETEX __key__ 1800 __data__" --command-ratio=2 --command-key-pattern=R \
        --command="EXPIRE __key__ 1800" --command-ratio=2 --command-key-pattern=R ;;
    ratelimit)
      mt "$port" "$json" --test-time "$TEST_TIME" --key-prefix rl: --key-minimum 1 --key-maximum 100000 \
        --key-zipf-exp 0.99 \
        --command="INCR __key__" --command-key-pattern=Z \
        --command="EXPIRE __key__ 60" --command-key-pattern=Z ;;
    profile)
      mt "$port" "$json" --test-time "$TEST_TIME" --key-prefix user: --key-minimum 1 --key-maximum $USERS \
        --key-zipf-exp 0.99 --data-size-range 16-48 \
        --command="HGETALL __key__" --command-ratio=5 --command-key-pattern=Z \
        --command="HGET __key__ name" --command-ratio=3 --command-key-pattern=Z \
        --command="HINCRBY __key__ visits 1" --command-key-pattern=Z \
        --command="HSET __key__ name __data__ email __data__" --command-key-pattern=Z ;;
    queue)
      mt "$port" "$json" --test-time "$TEST_TIME" --key-prefix queue: --key-minimum 1 --key-maximum $QUEUES \
        -d 256 \
        --command="LPUSH __key__ __data__" --command-key-pattern=R \
        --command="RPOP __key__" --command-key-pattern=R ;;
    leaderboard)
      mt "$port" "$json" --test-time "$TEST_TIME" --key-prefix player: --key-minimum 1 --key-maximum $PLAYERS \
        --key-zipf-exp 0.99 \
        --command="ZINCRBY lb 1 __key__" --command-ratio=5 --command-key-pattern=Z \
        --command="ZREVRANK lb __key__" --command-ratio=3 --command-key-pattern=Z \
        --command="ZSCORE lb __key__" --command-key-pattern=Z \
        --command="ZREVRANGE lb 0 9 WITHSCORES" --command-key-pattern=R ;;
    pubsub)
      subs=()
      for c in $(seq 1 10); do
        for _ in 1 2; do
          taskset -c $SUB_CPUS redis-cli -p "$port" SUBSCRIBE "ch:$c" >/dev/null 2>&1 &
          subs+=($!)
        done
      done
      for _ in 1 2 3 4; do
        taskset -c $SUB_CPUS redis-cli -p "$port" PSUBSCRIBE 'ch:*' 'news:*' 'user:?:*' >/dev/null 2>&1 &
        subs+=($!)
      done
      sleep 0.5
      mt "$port" "$json" --test-time "$TEST_TIME" --key-prefix ch: --key-minimum 1 --key-maximum 10 -d 128 \
        --threads 2 --clients 8 \
        --command="PUBLISH __key__ __data__" --command-key-pattern=R
      local alive=0
      for s in "${subs[@]}"; do kill -0 "$s" 2>/dev/null && alive=$((alive + 1)); done
      echo "$alive/${#subs[@]}" >"${json%.json}.subs"
      redis-cli -p "$port" PUBSUB NUMSUB ch:1 >"${json%.json}.numsub" 2>&1 || true
      for s in "${subs[@]}"; do kill "$s" 2>/dev/null || true; done
      wait "${subs[@]}" 2>/dev/null || true
      subs=() ;;
  esac
}

TICK=$(getconf CLK_TCK)
i=0
for round in $(seq "$ROUNDS"); do
  for p in $PROFILES; do
    i=$((i + 1))
    order="rx vk"; [ $((i % 2)) = 0 ] && order="vk rx"
    for srv in $order; do
      pid=$([ $srv = rx ] && echo "$RX_PID" || echo "$VK_PID")
      c0=$(cpu_ticks "$pid")
      run_profile "$srv" "$p" "$OUT/run_${p}_${srv}_r${round}.json"
      c1=$(cpu_ticks "$pid")
      echo "$(( (c1 - c0) * 1000 / TICK ))" >"$OUT/cpu_${p}_${srv}_r${round}.txt"
      echo "  round $round $p $srv : $(python3 -c "import json,sys;print(f\"{json.load(open(sys.argv[1]))['ALL STATS']['Totals']['Ops/sec']:,.0f} ops/s\")" "$OUT/run_${p}_${srv}_r${round}.json")"
    done
  done
done
for srv in rx vk; do
  pid=$([ $srv = rx ] && echo "$RX_PID" || echo "$VK_PID")
  rss_mb "$pid" >"$OUT/rss_end_$srv.txt"
  redis-cli -p "$(port_of $srv)" INFO >"$OUT/info_$srv.txt" 2>&1 || true
done
kill -0 "$RX_PID" 2>/dev/null || echo "!! RadixOx s'est arrêté, voir $OUT/rx.log"

python3 "$ROOT/scripts/bench_prod_summary.py" "$OUT" "$ROUNDS" "$TEST_TIME" "$PROFILES" | tee "$OUT/summary.txt"
