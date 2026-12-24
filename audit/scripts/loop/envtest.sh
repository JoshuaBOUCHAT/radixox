# binaire sans droit de lecture : /proc/self/environ illisible
S=/tmp/claude-1000/s/514929468158/scratchpad/loop; cp $1 $S/x111; chmod 111 $S/x111; mkdir -p $S/envdir; cd $S/envdir
P=$(python3 -c "import socket;s=socket.socket();s.bind(('127.0.0.1',0));print(s.getsockname()[1])")
RADIXOX_SAVE="" RADIXOX_DIR=$S/run RADIXOX_PORT=$P RADIXOX_PASSWORD=secret timeout 1 unshare -rn sh -c "ip link set lo up; exec $S/x111"; rm -f $S/x111
