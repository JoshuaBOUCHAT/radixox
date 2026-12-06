#!/bin/bash
# Huge pages transparentes (THP) et queue de latence (MEMORY_ARCH.md §20.4).
#
#   scripts/thp_bench.sh state              # politique THP, blocs de 2 Mio libres, huge pages
#   scripts/thp_bench.sh compact            # (sudo) vide le cache de pages, compacte la mémoire
#   scripts/thp_bench.sh defrag <mode>      # (sudo) always | defer | defer+madvise | madvise | never
#   scripts/thp_bench.sh run                # bench en trois phases (sans sudo)
#
# `run` : RadixOx sans libc (`cargo nostd`) sur le CPU 0, memtier sur 2-5, trois phases :
#   growth    SET de KEYS clés neuves, dans l'ordre (la base grandit : pages neuves, fautes)
#   read      GET aléatoires sur la base chargée, TEST_TIME s (aucune page neuve)
#   overwrite SET aléatoires sur des clés existantes, TEST_TIME s (écritures sans croissance)
# Pour chacune : débit, p50 / p99 / p99.9 / p99.99, deltas de /proc/vmstat (fautes THP,
# replis en 4 Kio, compactages synchrones), RSS et AnonHugePages du serveur.
# Les compteurs de /proc/vmstat sont globaux au système : machine au repos.
#
# Variables : KEYS (1000000), TEST_TIME (8), PIPE (1 16 : une passe par valeur),
# OUT (dossier des JSON memtier), PORT (6503).
# FRAGMENT_GB=<n> : avant les passes, `thp_fragment.py` prend n Gio, les touche, puis rend
# une page de 4 Kio sur deux (sans sudo) : plus de blocs de 2 Mio libres, une faute en huge
# page doit compacter. Prendre n ≈ la mémoire en blocs de 2 Mio libres (`state`) ; la
# moitié reste prise pendant le bench, plus les derniers blocs de 2 Mio libres (pris en huge
# pages), sous systemd-run (MemoryMax = n + 1 Gio).
# Durée : ~(4 + 2 × TEST_TIME) s par valeur de PIPE, plus le build.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
THP=/sys/kernel/mm/transparent_hugepage
KEYS="${KEYS:-1000000}"
TEST_TIME="${TEST_TIME:-8}"
PIPE="${PIPE:-1 16}"
PORT="${PORT:-6503}"
OUT="${OUT:-$(mktemp -d /tmp/thp_bench.XXXX)}"
SERVER_CPU=0
CLIENT_CPUS=2-5
VMSTAT_KEYS='thp_fault_alloc|thp_fault_fallback|thp_collapse_alloc|compact_stall|compact_success|compact_fail|compact_daemon_wake|compact_daemon_migrate_scanned|pgmigrate_success|pgsteal_kswapd|pgsteal_direct|allocstall_normal|allocstall_movable'

die() { echo "thp_bench: $*" >&2; exit 1; }

# Blocs libres d'ordre 9 (2 Mio) et 10 (4 Mio), toutes zones, en Mio.
free_huge_mb() {
  awk '{ for (i = 5; i <= NF; i++) if (i - 5 >= 9) mb += $i * 2 ^ (i - 5 - 9) * 2 } END { printf "%d", mb }' /proc/buddyinfo
}

cmd_state() {
  echo "noyau        $(uname -r)"
  echo "enabled      $(cat $THP/enabled)"
  echo "defrag       $(cat $THP/defrag)"
  echo "max_ptes_none $(cat $THP/khugepaged/max_ptes_none)"
  echo "2 Mio libres $(free_huge_mb) Mio (blocs d'ordre ≥ 9)"
  grep -E '^(MemFree|AnonHugePages|HugePages_Total):' /proc/meminfo | sed 's/^/             /'
}

cmd_compact() {
  echo "avant : $(free_huge_mb) Mio en blocs de 2 Mio libres"
  sync
  echo 3 | sudo tee /proc/sys/vm/drop_caches >/dev/null
  echo 1 | sudo tee /proc/sys/vm/compact_memory >/dev/null
  echo "après : $(free_huge_mb) Mio en blocs de 2 Mio libres"
}

cmd_defrag() {
  local mode=${1:-}
  [ -n "$mode" ] || die "defrag <always|defer|defer+madvise|madvise|never>"
  echo "$mode" | sudo tee $THP/defrag >/dev/null
  echo "defrag : $(cat $THP/defrag)"
}

vmstat_snap() { grep -E "^($VMSTAT_KEYS) " /proc/vmstat; }

# Deltas entre deux relevés, sur une ligne.
vmstat_delta() {
  paste "$1" "$2" | awk '{ printf "%s=%d ", $1, $4 - $2 }'
}

server_pid() { ss -ltnp | grep ":$PORT " | grep -o 'pid=[0-9]*' | head -1 | cut -d= -f2; }

server_mem() {  # pid → « RSS Mo, AnonHugePages Mo »
  local rss ahp
  rss=$(awk '/^Rss:/ {print int($2 / 1024)}' "/proc/$1/smaps_rollup")
  ahp=$(awk '/^AnonHugePages:/ {print int($2 / 1024)}' "/proc/$1/smaps_rollup")
  echo "rss=${rss}Mo anon_huge=${ahp}Mo"
}

# Débit et centiles d'un JSON memtier (ligne Totals, toutes commandes confondues).
summary() {
  python3 -I - "$1" <<'EOF'
import json, sys
d = json.load(open(sys.argv[1]))
t = d["ALL STATS"]["Totals"]
p = t.get("Percentile Latencies", {})
def q(k):
    v = p.get(k)
    return f"{v:.3f}" if v is not None else "?"
print(f"ops/s={t['Ops/sec']:.0f} p50={q('p50.00')} p99={q('p99.00')} p99.9={q('p99.90')} p99.99={q('p99.99')} ms")
EOF
}

memtier() {  # pipeline json [args…]
  local pipe=$1 json=$2; shift 2
  taskset -c $CLIENT_CPUS memtier_benchmark -s 127.0.0.1 -p "$PORT" --protocol=redis \
    --threads 4 --clients 20 --pipeline "$pipe" -d 100 \
    --key-prefix 'key:' --key-minimum 1 --key-maximum "$KEYS" \
    --distinct-client-seed --randomize --hide-histogram --print-percentiles 50,99,99.9,99.99 \
    --json-out-file "$json" "$@" >/dev/null 2>&1
}

phase() {  # nom pipeline pid [args memtier…]
  local name=$1 pipe=$2 pid=$3; shift 3
  local json="$OUT/${name}_p${pipe}.json"
  vmstat_snap >"$OUT/vm_before"
  memtier "$pipe" "$json" "$@"
  vmstat_snap >"$OUT/vm_after"
  printf '  %-9s %s\n' "$name" "$(summary "$json")"
  printf '  %-9s %s %s\n' "" "$(server_mem "$pid")" "$(vmstat_delta "$OUT/vm_before" "$OUT/vm_after")"
}

cmd_run() {
  command -v memtier_benchmark >/dev/null || die "memtier_benchmark absent"
  (cd "$ROOT" && cargo nostd -q)
  local bin="$ROOT/target/release/radixox-nostd"
  mkdir -p "$OUT"
  echo "résultats : $OUT ; rev $(git -C "$ROOT" rev-parse --short HEAD)"
  FRAG=
  if [ -n "${FRAGMENT_GB:-}" ]; then
    rm -f "$OUT/frag_ready"
    systemd-run --user --scope -q -p MemoryMax=$((${FRAGMENT_GB%.*} + 1))G -p MemorySwapMax=0 \
      python3 -I "$ROOT/scripts/thp_fragment.py" "$FRAGMENT_GB" "$OUT/frag_ready" &
    FRAG=$!
    trap 'kill $FRAG 2>/dev/null || true' EXIT
    for _ in $(seq 600); do [ -f "$OUT/frag_ready" ] && break; sleep 0.1; done
    [ -f "$OUT/frag_ready" ] || die "fragmentation pas prête"
    echo "mémoire fragmentée : ${FRAGMENT_GB} Gio pris, une page sur deux rendue, reste $(cut -d' ' -f2- "$OUT/frag_ready") en blocs de 2 Mio"
  fi
  cmd_state
  for pipe in $PIPE; do
    systemd-run --user --scope -q -p MemoryMax=4G -p MemorySwapMax=0 \
      env RADIXOX_PORT=$PORT RADIXOX_DIR="$OUT" RADIXOX_SAVE= \
      taskset -c $SERVER_CPU "$bin" >"$OUT/rx_p$pipe.log" 2>&1 &
    local spawn=$!
    for _ in $(seq 50); do redis-cli -p "$PORT" PING >/dev/null 2>&1 && break; sleep 0.1; done
    local pid; pid=$(server_pid) || true
    [ -n "$pid" ] || { kill $spawn 2>/dev/null; die "serveur absent sur $PORT"; }
    echo "── pipeline $pipe (serveur pid $pid, $(server_mem "$pid"))"
    phase growth "$pipe" "$pid" --ratio 1:0 --key-pattern P:P --requests allkeys
    phase read "$pipe" "$pid" --ratio 0:1 --key-pattern R:R --test-time "$TEST_TIME"
    phase overwrite "$pipe" "$pid" --ratio 1:0 --key-pattern R:R --test-time "$TEST_TIME"
    kill "$pid" 2>/dev/null || true
    wait $spawn 2>/dev/null || true
    for _ in $(seq 50); do ss -ltn | grep -q ":$PORT " || break; sleep 0.1; done
  done
  if [ -n "$FRAG" ]; then kill "$FRAG" 2>/dev/null || true; wait "$FRAG" 2>/dev/null || true; fi
}

case "${1:-}" in
  state) cmd_state ;;
  compact) cmd_compact ;;
  defrag) shift; cmd_defrag "$@" ;;
  run) cmd_run ;;
  *) sed -n '2,20p' "$0"; exit 1 ;;
esac
