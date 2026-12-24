#!/bin/bash
# initramfs de base : python, dmsetup, mkfs, valkey, modules du noyau de l'hôte (lecture seule)
set -e
K=7.3.9-1-cachyos-eac; D=$PWD; R=$D/root; rm -rf $R; mkdir -p $R/{proc,sys,dev,tmp,run,etc,usr/bin,usr/lib,mnt,mods,p}
ln -s usr/bin $R/bin; ln -s usr/bin $R/sbin; ln -s usr/lib $R/lib; ln -s usr/lib $R/lib64; ln -s lib $R/usr/lib64
B="bash python3 dmsetup insmod mount umount ip losetup mkfs.ext4 mkfs.xfs mkfs.btrfs valkey-server cat ls sleep sync truncate cp rm e2fsck xfs_repair dmesg"
for b in $B; do p=$(command -v $b); cp -L $p $R/usr/bin/$b; ldd $p | grep -o '/[^ ]*' | while read l; do [ -e $R/usr/lib/$(basename $l) ] || cp -L $l $R/usr/lib/; done; done
V=$(python3 -c 'import sys;print("python%d.%d"%sys.version_info[:2])')
mkdir -p $R/usr/lib/$V; (cd /usr/lib/$V; tar c --exclude=site-packages --exclude=__pycache__ --exclude=test --exclude=idlelib --exclude=tkinter --exclude=ensurepip --exclude='config-*' --exclude=lib2to3 .) | tar x -C $R/usr/lib/$V
for l in $R/usr/lib/$V/lib-dynload/*.so; do ldd $l | grep -o '/[^ ]*' | while read x; do [ -e $R/usr/lib/$(basename $x) ] || cp -L $x $R/usr/lib/; done; done
cp /etc/mke2fs.conf $R/etc/ 2>/dev/null || true
for m in net/core/failover drivers/net/net_failover drivers/net/virtio_net drivers/md/dm-mod drivers/md/dm-log-writes drivers/md/dm-flakey drivers/md/dm-delay drivers/block/loop fs/xfs/xfs; do zstd -dqf /lib/modules/$K/kernel/$m.ko.zst -o $R/mods/$(basename $m).ko; done
ln -s bash $R/usr/bin/sh
cat > $R/init <<'I'
#!/bin/bash
export PATH=/usr/bin HOME=/ PYTHONDONTWRITEBYTECODE=1 NO_COLOR=1
mount -t proc p /proc; mount -t sysfs s /sys; mount -t devtmpfs d /dev; mount -t tmpfs -o size=90% t /tmp
for m in failover net_failover virtio_net dm-mod dm-log-writes dm-flakey dm-delay loop xfs; do insmod /mods/$m.ko || echo "mod $m KO"; done
echo 1 > /proc/sys/vm/overcommit_memory; ip link set lo up; ip addr add 10.0.2.15/24 dev eth0 2>/dev/null; ip link set eth0 up
python3 -u /p/run.py </dev/null; echo "RUN rc=$?"
sync; echo o > /proc/sysrq-trigger; sleep 5
I
chmod +x $R/init; (cd $R; find . | cpio -o -H newc --quiet | zstd -3 -T2 -q > $D/base.cpio.zst); ls -lh $D/base.cpio.zst
