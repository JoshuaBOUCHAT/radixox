for i in 1 2 3; do RXBIN=/home/joshua/rust/radixox-audit/input/target/rx-fuzz timeout 120 python3 proto.py $i 45 2>&1 | cut -c1-500 | tail -8; done
RXBIN=/home/joshua/rust/radixox-audit/input/target/rx-fuzz-debug timeout 120 python3 proto.py 4 60 2>&1 | cut -c1-700 | tail -8
for i in 1 2; do RXBIN=/home/joshua/rust/radixox-audit/input/target/rx-fuzz NM=$((i*200)) timeout 130 python3 amacdiff.py $i 60 -few 2>&1 | cut -c1-600 | tail -12; done
RXBIN=/home/joshua/rust/radixox-audit/input/target/rx-fuzz-debug NM=300 timeout 130 python3 amacdiff.py 3 60 -few 2>&1 | cut -c1-900 | tail -12
RXBIN=/home/joshua/rust/radixox-audit/input/target/rx-fuzz-debug timeout 130 python3 amacdiff.py 5 40 2>&1 | cut -c1-900 | tail -12
