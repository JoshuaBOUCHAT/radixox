cd /home/joshua/rust/radixox-audit/maxmem; C="../bin/cap maxmem cargo"; N=$PWD/target/release/radixox
f(){ grep -E "^error|panicked|^test result|FAILED|save .*over|total :" -A2 | cut -c1-250; }
echo "== nostd small"; RADIXOX_TEST_BIN=$N $C test -p radixox --test maxmemory a_small 2>&1 | f
echo "== base (doit échouer)"; RADIXOX_TEST_BIN=$PWD/target/mm/radixox-base $C test -p radixox --test maxmemory -- a_small a_throttled subscriptions blocked_clients 2>&1 | f
echo "== lib"; $C test -p radixox-lib --lib 2>&1 | f
echo "== oxidart"; $C test -p oxidart --features regex --lib -- bitset zset 2>&1 | f
echo "== radixox lib"; $C test -p radixox --lib 2>&1 | f
echo "== debug glibc"; $C test -p radixox --test maxmemory -- --nocapture 2>&1 | f
echo "== builds"; $C build -p radixox-lib -p valart -p oxidart --no-default-features --features oxidart/regex 2>&1 | tail -1;  $C build -p radixox --lib --no-default-features 2>&1 | tail -1
