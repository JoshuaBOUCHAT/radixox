#!/bin/bash
# vm.sh <payload dir> <log> [args qemu...] : VM jetable
P=$(realpath $1); L=$(realpath -m $2); shift 2; D=/home/joshua/rust/radixox-audit/crash/target/crashvm; T=$(mktemp /tmp/claude-1000/s/514929468158/scratchpad/crashA/pl.XXXX)
(mkdir -p $T.d; cp -a $P $T.d/p; cd $T.d; find p | cpio -o -H newc --quiet | zstd -1 -q -T1 > $T)
cat $D/base.cpio.zst $T > $T.img; rm -rf $T.d $T
timeout ${VMT:-100} qemu-system-x86_64 -enable-kvm -cpu host -smp ${VMC:-2} -m ${VMM:-1024} -nographic -no-reboot -kernel /boot/vmlinuz-linux-cachyos-eac -initrd $T.img \
 -append "console=ttyS0 quiet loglevel=${LL:-3} panic=-1 ${APP}" -nic none -serial file:$L -monitor none "$@" ; r=$?; rm -f $T.img; exit $r
