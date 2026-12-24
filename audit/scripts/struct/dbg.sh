#!/bin/bash
cd /home/joshua/rust/radixox-audit/struct
../bin/cap struct cargo build -p radixox --target-dir target/nostd-dbg 2>&1 | grep -E "^error|Finished"
export RX=$PWD/target/nostd-dbg/debug/radixox; [ -x $RX ] || exit 1
du -sh target/nostd-dbg; cd target/fuzz
R(){ timeout -k 5 600 ../../../bin/cap struct python3 "$@" 2>&1 | cut -c1-600 | tail -7; }
R ttl.py 1 20; R model.py bit 11 20; R model.py keys 11 20; R model.py scan 11 20
for t in str hash set zset zlex list; do R diff.py $t 31 20; done; echo FINI
