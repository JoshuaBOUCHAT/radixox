S=/tmp/claude-1000/s/514929468158/scratchpad/loop; B=$1; ERR=$2; WHEN=$3; D=$(mktemp -d $S/run/XXXX)
P=$(python3 -c "import socket;s=socket.socket();s.bind(('127.0.0.1',0));print(s.getsockname()[1])")
RADIXOX_DIR=$D RADIXOX_PORT=$P strace -f -o /dev/null -e trace=io_uring_enter -e inject=io_uring_enter:error=$ERR:when=$WHEN $B > $D/log 2>&1 & W=$!
sleep .8; for i in 1 2 3 4 5 6; do timeout 2 valkey-cli -p $P set k$i v 2>&1 | head -1; done | sort | uniq -c
C=$(pgrep -P $W | head -1); [ -n "$C" ] && kill -TERM $C; sleep 1; ls $D; grep -v listening $D/log | cut -c1-160; kill -9 $W 2>/dev/null; wait 2>/dev/null; rm -r $D
