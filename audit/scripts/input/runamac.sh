RXBIN=/home/joshua/rust/radixox-audit/input/target/rx-fuzz NM=45 timeout 130 python3 amacdiff.py 2 60 -few 2>&1 | cut -c1-700 | tail -8
RXBIN=/home/joshua/rust/radixox-audit/input/target/rx-fuzz NM=400 timeout 130 python3 amacdiff.py 6 60 -few 2>&1 | cut -c1-700 | tail -8
RXBIN=/home/joshua/rust/radixox-audit/input/target/rx-fuzz-debug timeout 130 python3 amacdiff.py 5 60 2>&1 | cut -c1-700 | tail -8
RXBIN=/home/joshua/rust/radixox-audit/input/target/rx-fuzz timeout 130 python3 amacdiff.py 7 60 2>&1 | cut -c1-700 | tail -8
