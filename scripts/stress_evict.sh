#!/bin/bash
# Stress de l'éviction : cache ultra chaud sous maxmemory, avec et sans BGSAVE en boucle.
# L'éviction suit-elle ? (-OOM, dépassements de la limite, pic réel du cgroup, débit)
#
#   scripts/stress_evict.sh                     # 64 et 128 Mio, sans save puis saves en boucle : ~1 min 30
#   SIZES=64 MODES=save scripts/stress_evict.sh
#   POLICY=allkeys-random scripts/stress_evict.sh
#
# Remplissage pipeliné (1,2 × la capacité en clés de 100 o), puis 1:1 SET:GET, Zipf 0,99
# sur 4 × la capacité, 4 threads × 10 clients, pipeline 32, pendant RUN s. Mode `save` :
# un BGSAVE relancé dès que le précédent finit. Relevé INFO toutes les 250 ms (CSV).
# Serveur seul sur le CPU 0, memtier sur 3–5, 9–11 ; cgroup à 2 × maxmemory + 256 Mio
# (pour mesurer le pic réel, pas pour borner).
set -euo pipefail
export RADIXOX_SAVE=""

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SIZES="${SIZES:-64 128}"
MODES="${MODES:-nosave save}"
POLICY="${POLICY:-allkeys-lru}"
RUN="${RUN:-12}"
PIPELINE="${PIPELINE:-32}"
DIR="${DIR:-$ROOT/target/stress-evict}"
RX_BIN="${RX_BIN:-$ROOT/target/evict/release/radixox}"
CLIENT_CPUS=3-5,9-11
PORT=6612
mkdir -p "$DIR"
SUM="$DIR/summary.txt"
: >"$SUM"
say() { echo "$*" | tee -a "$SUM"; }

[ -n "${RX_BIN_KEEP:-}" ] || cargo build -q --release -p radixox --features eviction \
  --manifest-path "$ROOT/Cargo.toml" --target-dir "$ROOT/target/evict"

UNIT=""
cleanup() { [ -z "$UNIT" ] || systemctl --user stop "$UNIT.scope" 2>/dev/null || true; UNIT=""; }
trap cleanup EXIT

info_all() { timeout 2 redis-cli -p $PORT INFO all 2>/dev/null | tr -d '\r'; }
field() { awk -F: -v k="$1" '$1 == k {print $2}'; }
peak_mib() {
  local cg; cg=/sys/fs/cgroup$(systemctl --user show -p ControlGroup --value "$UNIT.scope")
  echo $(( $(cat "$cg/memory.peak") >> 20 ))
}
cur_mib() {
  local cg; cg=/sys/fs/cgroup$(systemctl --user show -p ControlGroup --value "$UNIT.scope")
  echo $(( $(cat "$cg/memory.current") >> 20 ))
}
mt() {
  taskset -c $CLIENT_CPUS memtier_benchmark -s 127.0.0.1 -p $PORT --protocol=redis -d 100 --key-prefix 'key:' \
    --distinct-client-seed --randomize --hide-histogram "$@" 2>/dev/null
}

say "politique $POLICY, 1:1 SET:GET, Zipf 0,99, pipeline $PIPELINE, $RUN s par passe"
say "$(printf '%-5s %-7s %10s %8s %8s %10s %8s %6s %6s %7s %6s %6s' Mio mode ops/s p99ms p99.9ms evict/s oom viol over pic_Mio saves gc)"
for size in $SIZES; do
  cap=$(( size * 1048576 / 100 ))
  space=$(( cap * 4 ))
  for mode in $MODES; do
    rm -rf "$DIR/data"; mkdir -p "$DIR/data"
    UNIT="stev-$size-$mode-$$"
    systemd-run --user --scope -q --unit="$UNIT" -p MemoryMax="$(( size * 2 + 256 ))M" -p MemorySwapMax=0 \
      env RADIXOX_PORT=$PORT RADIXOX_DIR="$DIR/data" RADIXOX_CPU_PIN=0 RADIXOX_SAVE_ZSTD=0 \
      RADIXOX_MAXMEMORY="${size}mb" RADIXOX_MAXMEMORY_POLICY=$POLICY "$RX_BIN" >"$DIR/srv-$size-$mode.log" 2>&1 &
    for _ in $(seq 200); do redis-cli -p $PORT PING >/dev/null 2>&1 && break; sleep 0.05; done
    mt --threads 2 --clients 4 --pipeline 64 --ratio 1:0 --key-pattern R:R --key-minimum 1 \
      --key-maximum $space --requests $(( cap * 12 / 80 )) >/dev/null
    i0=$(info_all)
    ev0=$(field evicted_keys <<<"$i0"); oom0=$(field oom_rejected_commands <<<"$i0")
    sv0=$(field rdb_saves <<<"$i0"); gc0=$(field gc_passes <<<"$i0")
    csv="$DIR/series-$size-$mode.csv"
    echo "t_ms,used_mib,cgroup_mib,evicted,oom,violations,bgsave" >"$csv"
    (
      t0=$(date +%s%N)
      while :; do
        i=$(info_all) || true
        [ -n "$i" ] || { sleep 0.25; continue; }
        if [ "$mode" = save ] && [ "$(field rdb_bgsave_in_progress <<<"$i")" = 0 ]; then
          redis-cli -p $PORT BGSAVE >/dev/null 2>&1 || true
        fi
        echo "$(( ($(date +%s%N) - t0) / 1000000 )),$(( $(field used_memory <<<"$i") >> 20 )),$(cur_mib),$(field evicted_keys <<<"$i"),$(field oom_rejected_commands <<<"$i"),$(field maxmemory_cap_violations <<<"$i"),$(field rdb_bgsave_in_progress <<<"$i")" >>"$csv"
        sleep 0.25
      done
    ) &
    MON=$!
    out=$(mt --threads 4 --clients 10 --pipeline $PIPELINE --ratio 1:1 --key-pattern Z:Z --key-zipf-exp 0.99 \
      --key-minimum 1 --key-maximum $space --test-time $RUN --print-percentiles 50,99,99.9)
    kill $MON 2>/dev/null; wait $MON 2>/dev/null || true
    # la save en cours finit (son dump n'est pas mesuré)
    for _ in $(seq 100); do [ "$(info_all | field rdb_bgsave_in_progress)" = 0 ] && break; sleep 0.1; done
    i1=$(info_all)
    echo "$out" >"$DIR/memtier-$size-$mode.txt"
    tot=$(grep '^Totals' <<<"$out")
    ops=$(awk '{printf "%d", $2}' <<<"$tot")
    p99=$(awk '{print $(NF-2)}' <<<"$tot"); p999=$(awk '{print $(NF-1)}' <<<"$tot")
    ev=$(( $(field evicted_keys <<<"$i1") - ev0 ))
    oom=$(( $(field oom_rejected_commands <<<"$i1") - oom0 ))
    saves=$(( $(field rdb_saves <<<"$i1") - sv0 ))
    gc=$(( $(field gc_passes <<<"$i1") - gc0 ))
    say "$(printf '%-5s %-7s %10s %8s %8s %10s %8s %6s %6s %7s %6s %6s' $size $mode $ops $p99 $p999 $(( ev / RUN )) $oom \
      "$(field maxmemory_cap_violations <<<"$i1")" "$(field maxmemory_cap_over_max <<<"$i1")" "$(peak_mib)" $saves $gc)"
    cleanup
    sleep 0.5
  done
done
say "(oom : -OOM pendant la passe ; viol/over : dépassements de la limite comptés par le serveur et le pire en octets ; pic : memory.peak du cgroup, remplissage compris)"
