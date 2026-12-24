for i in $(seq $2 $3); do timeout 60 python3 /home/joshua/rust/radixox-audit/gc/.target/ztree_repro.py $1 $i 2>&1 | grep "FAUX\|cycles\|MORT\|Err" | tail -4 | cut -c1-200; done
