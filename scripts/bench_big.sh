#!/bin/bash
# Chiffres du README à grande échelle : jeux de données de plusieurs Gio, bien au-delà
# des caches (L3 de 32 Mio), comme en production. RadixOx contre Valkey, un serveur à
# la fois.
#
#   DIR=~/aofbench/big scripts/bench_big.sh                     # ~1 h 15, tout
#   DIR=~/aofbench/big SECTIONS="kv" KEYS=2000000 TEST_TIME=3 scripts/bench_big.sh   # essai
#
# Sections :
#   kv     KEYS clés `user:N`, valeurs aléatoires de 64 à 1 024 o (moyenne 544 o) ;
#          chargement, mémoire, GET:SET 9:1 uniforme et Zipf 0,99 en pipeline 1 / 16 / 64
#          sur 1 cœur, puis SCAN par préfixe, BGSAVE sous charge, redémarrage, et
#          mémoire rendue après suppression aléatoire de ~60 % des clés
#   churn  mémoire pendant 3 min d'écritures continues puis au repos
#   cores  même jeu, 2 et 3 cœurs : RadixOx (SQPOLL, envois io-wq) contre Valkey io-threads
#   types  HASHES profils de 5 champs + un classement ZSet de ZMEMBERS membres :
#          mémoire, mélanges réalistes, pipeline 1 / 16
#   uuid   pire cas du radix : KEYS clés UUID (36 o), valeurs de 36 o (scripts/uuidload)
#
# Mémoire = « anon » du cgroup du serveur (processus + enfant de BGSAVE de Valkey, sans
# le cache de pages des fichiers). Débit = memtier, et pour les pipelines le delta de
# total_commands_processed du serveur (memtier ±15 % en pipeline).
#
# Placement (Ryzen 7600X, 6 cœurs, jumeau SMT de N = N+6) : serveur sur le CPU 0, 2e et
# 3e cœurs = CPU 1, 2 ; clients sur 3–5 et 9–11.
set -euo pipefail
export RADIXOX_SAVE=""

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DIR="${DIR:?DIR=<dossier sur disque>}"
SECTIONS="${SECTIONS:-kv churn cores types uuid}"
SERVERS="${SERVERS:-rx vk}"
KEYS="${KEYS:-15000000}"
HASHES="${HASHES:-3000000}"
ZMEMBERS="${ZMEMBERS:-10000000}"
TEST_TIME="${TEST_TIME:-10}"
MEM_MAX="${MEM_MAX:-15G}"
RX_BIN="${RX_BIN:-$ROOT/target/release/radixox}"
OUT="${OUT:-$DIR/results}"
CLIENT_CPUS=3-5,9-11
PORT=6801
UNIT=bigbench
CG=/sys/fs/cgroup/user.slice/user-$(id -u).slice/user@$(id -u).service/app.slice/$UNIT.scope
[ "$(findmnt -n -o FSTYPE -T "$DIR" 2>/dev/null || true)" != tmpfs ] || { echo "$DIR en tmpfs : refusé" >&2; exit 1; }
mkdir -p "$DIR" "$OUT"
SUM="$OUT/summary.txt"
touch "$SUM"

[ -n "${RX_BIN_KEEP:-}" ] || cargo build -q --release -p radixox --manifest-path "$ROOT/Cargo.toml"
cargo build -q --release --manifest-path "$ROOT/scripts/uuidload/Cargo.toml"
UUIDLOAD="$ROOT/scripts/uuidload/target/release/uuidload"

say() { echo "$*" | tee -a "$SUM"; }
want() { [[ " $SERVERS " == *" $1 "* ]]; }
now_ms() { echo $(( $(date +%s%N) / 1000000 )); }
stop() {
  systemctl --user stop "$UNIT.scope" 2>/dev/null || true
  for _ in $(seq 200); do ss -ltn | grep -q ":$PORT " || break; sleep 0.05; done
  sleep 0.5
}
trap stop EXIT
# start [env…] commande… : sous plafond mémoire, attend le PING
start() {
  stop
  systemd-run --user --scope -q --unit=$UNIT -p MemoryMax="$MEM_MAX" -p MemorySwapMax=0 "$@" >>"$OUT/server.log" 2>&1 &
  for _ in $(seq 6000); do redis-cli -p $PORT PING 2>/dev/null | grep -q PONG && return; sleep 0.05; done
  echo "serveur absent" >&2; exit 1
}
fresh() { rm -rf "$DIR/data"; mkdir -p "$DIR/data"; }
# rx [VAR=val…] : 1 cœur par défaut
rx() { start env RADIXOX_PORT=$PORT RADIXOX_DIR="$DIR/data" RADIXOX_CPU_PIN=0 "$@" "$RX_BIN"; }
# vk cpus [options…]
vk() {
  local cpus=$1; shift
  start taskset -c "$cpus" valkey-server --port $PORT --bind 127.0.0.1 --save "" --appendonly no \
    --dir "$DIR/data" "$@"
}
# BGSAVE de RadixOx : écritures sur un worker io-wq du CPU 1, sans compression
RX_SAVE=(RADIXOX_FILE_CPUS=1 RADIXOX_SAVE_ZSTD=0)
VK1=(--server-cpulist 0 --bio-cpulist 1 --bgsave-cpulist 1 --aof-rewrite-cpulist 1)
anon() { awk '$1 == "anon" {printf "%d", $2 / 1048576}' "$CG/memory.stat"; }
info() { redis-cli -p $PORT INFO 2>/dev/null | tr -d '\r' | awk -F: -v k="$1" '$1 == k {print $2}'; }
cmds() { info total_commands_processed; }

# memtier : pipeline [args…]
mt() {
  local pipe=$1; shift
  taskset -c $CLIENT_CPUS memtier_benchmark -s 127.0.0.1 -p $PORT --protocol=redis \
    --threads 6 --clients 10 --pipeline "$pipe" --distinct-client-seed --randomize \
    --hide-histogram --print-percentiles 50,99,99.9,99.99 "$@" 2>/dev/null
}
# run titre pipeline [args…] : memtier + débit serveur
run() {
  local title=$1 pipe=$2; shift 2
  # débit serveur sur le milieu de la fenêtre (sans la connexion ni la fin de memtier)
  local f="$OUT/run.$$" c0 t0 c1 t1 o
  mt "$pipe" --test-time "$TEST_TIME" "$@" >"$f" &
  local m=$!
  sleep 2; c0=$(cmds); t0=$(now_ms)
  sleep $((TEST_TIME - 4)); c1=$(cmds); t1=$(now_ms)
  wait $m; o=$(cat "$f"); rm -f "$f"
  echo "$o" >>"$OUT/memtier.log"
  say "$title p$pipe $(echo "$o" | awk '$1 == "Totals" {printf "memtier %9.0f ops/s  p50 %s  p99 %s  p99.9 %s  p99.99 %s ms", $2, $6, $7, $8, $9}')  serveur $(( (c1 - c0) * 1000 / (t1 - t0) )) ops/s"
}

KV=(--key-prefix 'user:' --data-size-range=64-1024 --data-size-pattern=R --random-data)
kv_fill() {
  local t0; t0=$(now_ms)
  mt 64 "${KV[@]}" --threads 4 --clients 4 --ratio 1:0 --key-pattern P:P --key-minimum 1 \
    --key-maximum "$KEYS" --requests allkeys >/dev/null
  local ms=$(( $(now_ms) - t0 )) n; n=$(redis-cli -p $PORT DBSIZE)
  sleep 12
  local a; a=$(anon)
  say "$1 chargement de $n clés : $ms ms ($(( n * 1000 / ms )) clés/s), mémoire $a Mio ($(( a * 1048576 / n )) o/clé, valeurs ~544 o)"
}
kv_runs() {  # titre pipelines…
  local t=$1; shift
  for p in "$@"; do
    run "$t uniforme" "$p" "${KV[@]}" --ratio 1:9 --key-pattern R:R --key-minimum 1 --key-maximum "$KEYS"
  done
  for p in "$@"; do
    run "$t zipf" "$p" "${KV[@]}" --ratio 1:9 --key-pattern Z:Z --key-zipf-exp 0.99 --key-minimum 1 --key-maximum "$KEYS"
  done
}

# ── kv ───────────────────────────────────────────────────────────────────────
wait_save() { while [ "$(info rdb_bgsave_in_progress)" != 0 ]; do sleep 0.02; done; }
sec_kv() {
  say "== kv : $KEYS clés user:N, valeurs aléatoires 64–1 024 o, GET:SET 9:1, 60 connexions, 1 cœur"
  for srv in $SERVERS; do
    fresh
    if [ $srv = rx ]; then rx "${RX_SAVE[@]}"; else vk 0,1 "${VK1[@]}"; fi
    kv_fill $srv
    # KV_RUNS=0 : save juste après le chargement (mémoire de la save sans écritures passées)
    [ "${KV_RUNS:-1}" = 0 ] || kv_runs "$srv 1c" 1 16 64
    sleep 12
    say "$srv mémoire après les runs (10 % de SET, tailles aléatoires) : $(anon) Mio"
    # SCAN par préfixe
    local t0 n
    for pat in 'user:123456*' 'user:1234*'; do
      t0=$(now_ms); n=$(redis-cli -p $PORT --scan --pattern "$pat" --count 1000 | wc -l)
      say "$srv SCAN MATCH $pat COUNT 1000 : $n clés en $(( $(now_ms) - t0 )) ms (client compris)"
    done
    # BGSAVE sous charge (sans pipeline). RadixOx sans zstd : les valeurs de memtier se
    # répètent d'une clé à l'autre et zstd les réduirait ×30, irréaliste ; LZF de Valkey
    # compresse valeur par valeur, donc presque rien ici.
    local a0; a0=$(anon)
    ( mt 1 "${KV[@]}" --ratio 1:9 --key-pattern R:R --key-minimum 1 --key-maximum "$KEYS" --test-time 90 >"$OUT/save_$srv.txt" ) &
    local m=$! peak=0
    sleep 5
    local c0; c0=$(cmds); t0=$(now_ms)
    redis-cli -p $PORT BGSAVE >/dev/null; sleep 0.05
    while [ "$(info rdb_bgsave_in_progress)" != 0 ]; do
      a=$(anon); [ "$a" -gt "$peak" ] && peak=$a; sleep 0.05
    done
    local ms=$(( $(now_ms) - t0 )) c1; c1=$(cmds)
    wait $m
    local f; f=$(ls "$DIR"/data/dump.* | head -1)
    say "$srv BGSAVE sous charge : $ms ms, dump $(( $(stat -c %s "$f") / 1048576 )) Mio, débit pendant $(( (c1 - c0) * 1000 / ms )) ops/s, mémoire $a0 → pic $peak Mio (+$(( peak - a0 )))"
    say "$srv   charge de 90 s autour du save : $(awk '$1 == "Totals" {printf "%9.0f ops/s  p50 %s  p99 %s  p99.9 %s  p99.99 %s ms", $2, $6, $7, $8, $9}' "$OUT/save_$srv.txt")"
    # redémarrage depuis le dump (sans la charge : on resauve l'état courant)
    redis-cli -p $PORT SAVE >/dev/null
    n=$(redis-cli -p $PORT DBSIZE)
    stop; sync
    t0=$(now_ms)
    if [ $srv = rx ]; then rx "${RX_SAVE[@]}"; else vk 0,1 "${VK1[@]}" --dbfilename "$(basename "$f")"; fi
    while [ "$(redis-cli -p $PORT DBSIZE 2>/dev/null)" != "$n" ]; do sleep 0.02; done
    say "$srv redémarrage avec $n clés : $(( $(now_ms) - t0 )) ms, mémoire $(anon) Mio"
    # suppression aléatoire (~63 % des clés), puis mémoire rendue
    a0=$(anon)
    taskset -c $CLIENT_CPUS memtier_benchmark -s 127.0.0.1 -p $PORT --protocol=redis --threads 4 --clients 4 \
      --pipeline 64 --distinct-client-seed --randomize --hide-histogram --key-prefix '' --key-minimum 1 \
      --key-maximum "$KEYS" --requests $((KEYS / 16)) "--command=DEL user:__key__" --command-key-pattern=R >/dev/null 2>&1
    n=$(redis-cli -p $PORT DBSIZE)
    sleep 30
    say "$srv après suppression aléatoire : $n clés restent, mémoire $a0 → $(anon) Mio après 30 s"
    # activedefrag (non par défaut) demande le jemalloc modifié des sources de Valkey :
    # le paquet de la distribution utilisé ici le refuse, non mesuré.
    stop
  done
}

# ── churn ────────────────────────────────────────────────────────────────────
# Mémoire sous écritures continues : 3 min de GET:SET 9:1 sans pipeline (tailles de
# valeur aléatoires, donc chaque SET réalloue), puis 3 min de repos.
sec_churn() {
  say "== churn : mémoire pendant 3 min de GET:SET 9:1 (p1) puis 3 min de repos, $KEYS clés"
  for srv in $SERVERS; do
    fresh
    if [ $srv = rx ]; then rx; else vk 0,1 "${VK1[@]}"; fi
    kv_fill $srv
    mt 1 "${KV[@]}" --ratio 1:9 --key-pattern R:R --key-minimum 1 --key-maximum "$KEYS" --test-time 180 >/dev/null &
    local m=$! line="$srv charge :" prev=0
    for t in 30 60 90 120 150 175; do sleep $((t - prev)); prev=$t; line="$line ${t}s $(anon)"; done
    wait $m; say "$line Mio"
    line="$srv repos :"; prev=0
    for t in 10 30 60 180; do sleep $((t - prev)); prev=$t; line="$line ${t}s $(anon)"; done
    say "$line Mio"
    stop
  done
}

# ── cores ────────────────────────────────────────────────────────────────────
# Même jeu, plus de cœurs. RadixOx garde un seul thread de données ; les cœurs en plus
# vont au thread SQPOLL du noyau (soumissions) et/ou aux workers io-wq (envois).
cores_runs() { for p in 1 16 64; do run "$1 uniforme" $p "${KV[@]}" --ratio 1:9 --key-pattern R:R --key-minimum 1 --key-maximum "$KEYS"; done; }
sec_cores() {
  say "== cores : même jeu, 2 cœurs (CPU 0–1) et 3 cœurs (CPU 0–2)"
  want rx && { fresh; rx RADIXOX_SQPOLL_CPU=1; kv_fill "rx 2c sqpoll"; cores_runs "rx 2c sqpoll"; }
  want vk && { fresh; vk 0-1 --io-threads 2 --server-cpulist 0-1; kv_fill "vk 2c"; cores_runs "vk 2c io-threads 2"; }
  want rx && { fresh; rx RADIXOX_SEND_ASYNC=1 RADIXOX_IOWQ_WORKERS=2 RADIXOX_IOWQ_CPUS=1,2; kv_fill "rx 3c envois"; cores_runs "rx 3c envois io-wq"; }
  want rx && { fresh; rx RADIXOX_SQPOLL_CPU=1 RADIXOX_SEND_ASYNC=1 RADIXOX_IOWQ_WORKERS=1 RADIXOX_IOWQ_CPUS=2; kv_fill "rx 3c sqpoll+envois"; cores_runs "rx 3c sqpoll+envois"; }
  want vk && { fresh; vk 0-2 --io-threads 3 --server-cpulist 0-2; kv_fill "vk 3c"; cores_runs "vk 3c io-threads 3"; }
  stop
}

# ── types ────────────────────────────────────────────────────────────────────
sec_types() {
  say "== types : $HASHES profils (hash de 5 champs de 8–64 o) + classement ZSet de $ZMEMBERS membres, 1 cœur"
  local pre=(--key-prefix '' --key-minimum 1)
  for srv in $SERVERS; do
    fresh
    if [ $srv = rx ]; then rx; else vk 0,1 "${VK1[@]}"; fi
    local a0 a1 a2 t0
    a0=$(anon); t0=$(now_ms)
    mt 64 "${pre[@]}" --threads 1 --clients 1 --key-maximum "$HASHES" --requests allkeys --data-size-range=8-64 --random-data \
      "--command=HSET user:__key__ name __data__ email __data__ plan free visits 0 country __data__" --command-key-pattern=P >/dev/null
    sleep 12; a1=$(anon)
    say "$srv Hash : $(redis-cli -p $PORT DBSIZE) hashes en $(( $(now_ms) - t0 )) ms, +$((a1 - a0)) Mio ($(( (a1 - a0) * 1048576 / HASHES )) o/hash)"
    local h=("${pre[@]}" --key-maximum "$HASHES" --data-size-range=8-64 --random-data
      "--command=HGETALL user:__key__" --command-ratio=5 --command-key-pattern=R
      "--command=HGET user:__key__ email" --command-ratio=3 --command-key-pattern=R
      "--command=HINCRBY user:__key__ visits 1" --command-ratio=1 --command-key-pattern=R
      "--command=HSET user:__key__ plan __data__" --command-ratio=1 --command-key-pattern=R)
    for p in 1 16; do run "$srv Hash HGETALL/HGET/HINCRBY/HSET 5/3/1/1" $p "${h[@]}"; done
    # chaque type dans un serveur neuf : mesurer le second par différence lui comptait
    # des pages laissées par le premier (±10 %)
    stop; fresh
    if [ $srv = rx ]; then rx; else vk 0,1 "${VK1[@]}"; fi
    a1=$(anon)
    # ZSet : chaque __key__ prend la clé suivante du motif P (score k, membre player:k+1)
    t0=$(now_ms)
    mt 64 "${pre[@]}" --threads 1 --clients 1 --key-maximum $((ZMEMBERS * 2)) --requests "$ZMEMBERS" \
      "--command=ZADD lb __key__ player:__key__" --command-key-pattern=P >/dev/null
    sleep 12; a2=$(anon)
    say "$srv ZSet : $(redis-cli -p $PORT ZCARD lb) membres en $(( $(now_ms) - t0 )) ms, +$((a2 - a1)) Mio ($(( (a2 - a1) * 1048576 / ZMEMBERS )) o/membre)"
    local z=("${pre[@]}" --key-maximum $((ZMEMBERS * 2))
      "--command=ZINCRBY lb 7 player:__key__" --command-ratio=4 --command-key-pattern=R
      "--command=ZREVRANK lb player:__key__" --command-ratio=3 --command-key-pattern=R
      "--command=ZSCORE lb player:__key__" --command-ratio=1 --command-key-pattern=R
      "--command=ZREVRANGE lb 0 9 WITHSCORES" --command-ratio=1 --command-key-pattern=R
      "--command=ZRANGEBYSCORE lb __key__ +inf LIMIT 0 10" --command-ratio=1 --command-key-pattern=R)
    for p in 1 16; do run "$srv ZSet ZINCRBY/ZREVRANK/ZSCORE/ZREVRANGE top10/ZRANGEBYSCORE page 4/3/1/1/1" $p "${z[@]}"; done
    stop
  done
}

# ── uuid ─────────────────────────────────────────────────────────────────────
sec_uuid() {
  say "== uuid : $KEYS clés UUID (36 o), valeurs 36 o, 1 cœur, 84 connexions (uuidload, débit seulement)"
  for srv in $SERVERS; do
    fresh
    if [ $srv = rx ]; then rx; else vk 0,1 "${VK1[@]}"; fi
    local t0; t0=$(now_ms)
    taskset -c $CLIENT_CPUS "$UUIDLOAD" --port $PORT --keys "$KEYS" --mode load >>"$OUT/uuid.log" 2>&1
    local ms=$(( $(now_ms) - t0 )) a; sleep 12; a=$(anon)
    say "$srv UUID chargement : $ms ms ($(( KEYS * 1000 / ms )) clés/s), mémoire $a Mio ($(( a * 1048576 / KEYS )) o/clé)"
    for p in 1 64; do
      for m in uniform zipf; do
        local o; o=$(taskset -c $CLIENT_CPUS "$UUIDLOAD" --port $PORT --keys "$KEYS" --mode $m --scramble --pipeline $p --time "$TEST_TIME" 2>&1)
        echo "$o" >>"$OUT/uuid.log"
        say "$srv UUID $m 1:4 SET:GET p$p : $(echo "$o" | tail -1)"
      done
    done
    stop
  done
}

say "### bench_big $(date -Iseconds) RadixOx $(git -C "$ROOT" rev-parse --short HEAD), $(valkey-server --version | cut -d' ' -f3), KEYS=$KEYS"
for s in $SECTIONS; do "sec_$s"; done
echo "résultats : $SUM"
