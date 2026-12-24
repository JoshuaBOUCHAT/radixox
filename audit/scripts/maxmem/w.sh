cd /home/joshua/rust/radixox-audit/maxmem/target/mm; CAP=../../../bin/cap
$CAP maxmem cargo build --release -p radixox 2>&1 | tail -1
$CAP maxmem python3 -u b.py aof save repl conns cfg mixed
POL=volatile-ttl $CAP maxmem python3 -u b.py mixed
POL=volatile-random $CAP maxmem python3 -u b.py mixed
POL=noeviction $CAP maxmem python3 -u b.py aof conns
