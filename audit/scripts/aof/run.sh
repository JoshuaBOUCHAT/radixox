cd /home/joshua/rust/radixox-audit/aof/radixox
URING_SEEDS=$1 timeout 500 ../target/debug/deps/radixox-cd8f3db305860ce9 --exact uring::tests::journal_audit::$2 --nocapture --test-threads=1 > ../target/w/long.txt 2>&1; echo "code $?"
grep -a "panicked\|graine\|test result" -A4 ../target/w/long.txt | cut -c1-1500 | head -30
grep -ac "synchronisation complète" ../target/w/long.txt; grep -ac "reprise après" ../target/w/long.txt; grep -ac "réécriture publiée" ../target/w/long.txt
