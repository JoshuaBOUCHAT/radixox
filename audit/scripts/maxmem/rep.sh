# rep.sh filtre n sortie [args]
cd /home/joshua/rust/radixox-audit/maxmem; mkdir -p target/mm/tmp
for i in $(seq $2); do TMPDIR=$PWD/target/mm/tmp RADIXOX_TEST_BIN=$PWD/target/mm/srvwrap ../bin/cap maxmem cargo nextest run -p radixox --test maxmemory --no-capture $4 $5 -E "test(=$1)" 2>&1 | grep -aE "^total|^sur-|écritures seul|panicked|Err|^test result|-OOM sur|pic .* pour|vue T0" ; done > target/mm/$3
