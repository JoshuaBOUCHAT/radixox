S=/tmp/claude-1000/s/514929468158/scratchpad/loop; cd $S/run
B=${1:-$S/radixox-base}
R=$(python3 -c "import socket;s=socket.socket();s.bind(('127.0.0.1',0));print(s.getsockname()[1])")
RADIXOX_SAVE="" RADIXOX_DIR=$S/run RADIXOX_PORT=$R /home/joshua/rust/radixox-audit/bin/cap loop $B > log 2>&1 &
sleep .7; P=$(pgrep -f "^$B" | tail -1); t0=$(date +%s%N); kill -ABRT $P
for i in $(seq 1 1000); do [ -d /proc/$P ] || break; sleep .1; done
echo "sorti en $(( ($(date +%s%N) - t0)/1000000 )) ms"; [ -d /proc/$P ] && kill -9 $P
coredumpctl info $P 2>/dev/null | grep -iE "storage|size|trunc"
