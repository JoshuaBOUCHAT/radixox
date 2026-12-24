# withsrv.sh <bin> <cmd avec PORT> ; env du serveur hérité ; serveur arrêté par son PID
S=/tmp/claude-1000/s/514929468158/scratchpad/loop; B=$1; shift
D=$(mktemp -d $S/run/XXXX); export PORT=$(python3 -c "import socket;s=socket.socket();s.bind(('127.0.0.1',0));print(s.getsockname()[1])")
RADIXOX_MAXMEMORY=${MAXMEM-1gb} RADIXOX_SAVE="${SAVE-}" RADIXOX_DIR=$D RADIXOX_PORT=$PORT /home/joshua/rust/radixox-audit/bin/cap loop $B > $D/log 2>&1 &
W=$!; export SRV= D; for i in $(seq 1 3000); do grep -q listening $D/log && break; sleep .1; done
SRV=$(ss -ltnpH "sport = :$PORT" | grep -oP 'pid=\K\d+' | head -1)
timeout 100 bash -c "$*"; echo "rc=$?"; kill -0 $SRV 2>/dev/null && echo vivant || echo arrêté
grep -v "attente groupée" $D/log | sort | uniq -c | sort -rn | head -${LOGN:-8}; kill -9 $SRV 2>/dev/null; wait $W 2>/dev/null; rm -r $D
