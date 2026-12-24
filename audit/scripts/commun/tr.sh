B=$1; D=/home/joshua/rust/radixox-audit/crash/target/tr$$; mkdir -p $D
RADIXOX_PORT=$2 RADIXOX_DIR=$D RADIXOX_SAVE= RADIXOX_APPENDONLY=yes RADIXOX_MAXMEMORY=268435456 strace -f -o $D/st $B > $D/out 2>&1 & 
sleep 2; grep -E "mkdir|fsync|rename|O_DIRECTORY" $D/st | cut -c1-110 | head -12
for r in 1 2 3; do for i in $(seq 40); do valkey-cli -p $2 set k$i 0123456789012345678901234567890123456789 >/dev/null; done; valkey-cli -p $2 bgrewriteaof >/dev/null; sleep 1; a=$(grep -c pread64 $D/st); for i in $(seq 20); do valkey-cli -p $2 set z$i 1 > /dev/null; done; echo "après réécriture $r : pread64 pour 20 SET = $(( $(grep -c pread64 $D/st) - a ))"; done
valkey-cli -p $2 shutdown nosave 2>/dev/null; wait; rm -rf $D
