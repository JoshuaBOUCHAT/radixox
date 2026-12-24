# seeds.sh <bin> <de> <n> : passe au-delà des échecs
f=$2; end=$(($2+$3)); fails=0
while [ $f -lt $end ]; do
  o=$(CHAOS_FROM=$f CHAOS_SEEDS=$((end-f)) $1 hostile_kernel --nocapture 2>&1) && break
  g=$(echo "$o" | grep -oP "graine \K\d+" | tail -1); [ -z "$g" ] && { echo "$o" | tail -5; break; }
  echo "$g: $(echo "$o" | grep -A3 panicked | tail -n +1 | tr '\n' ' ' | cut -c1-420)"; f=$((g+1)); fails=$((fails+1)); [ $fails -gt 12 ] && break
done; echo "fini à $f, échecs $fails"
