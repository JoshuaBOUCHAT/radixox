# un seul vrai dump, base vide, dans la même slice que cap mais sans sa limite de core (accord du coordinateur)
S=/tmp/claude-1000/s/514929468158/scratchpad/loop; cd $S/run; B=$1
R=$(python3 -c "import socket;s=socket.socket();s.bind(('127.0.0.1',0));print(s.getsockname()[1])")
RADIXOX_SAVE="" RADIXOX_DIR=$S/run RADIXOX_PORT=$R systemd-run --user --quiet --scope --slice=audit-loop.slice -p MemorySwapMax=0 -- $B > log 2>&1 &
P=$!; sleep .7; cat /proc/$P/comm; t0=$(date +%s%N); kill -ABRT $P
for i in $(seq 1 200); do ss -ltn | grep -q ":$R " || break; sleep .05; done
echo "port rendu en $(( ($(date +%s%N) - t0)/1000000 )) ms"; [ -d /proc/$P ] && { echo "encore vivant"; kill -9 $P; }
wait $P 2>/dev/null; sleep 1; coredumpctl info $P 2>/dev/null | grep -iE "storage|size"
