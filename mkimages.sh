#!/bin/sh
# Builds the artifacts needed by `make run-disk`:
#   - rootfs.ext4            (Alpine userspace as an ext4 image)
#   - disk-initramfs.cpio.gz (bootstrap: loads virtio_blk/ext4, switch_root to /dev/vda)
#
# Needs: curl, tar, cpio, gzip, mke2fs, unsquashfs.
# Set MINIROOTFS/MODLOOP to reuse local files instead of downloading.

set -eu

BRANCH=${BRANCH:-latest-stable}
RELEASES="https://dl-cdn.alpinelinux.org/alpine/$BRANCH/releases/x86_64"
NETBOOT="$RELEASES/netboot"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

minirootfs=${MINIROOTFS:-}
if [ -z "$minirootfs" ]; then
    echo "Resolving alpine-minirootfs filename..."
    file=$(curl -fsSL "$RELEASES/latest-releases.yaml" |
        awk '/flavor: alpine-minirootfs/{f=1} f && /file:/{print $2; exit}')
    minirootfs="$work/$file"
    echo "Downloading $file ..."
    curl -fsSL --retry 5 -o "$minirootfs" "$RELEASES/$file"
fi

modloop=${MODLOOP:-}
if [ -z "$modloop" ]; then
    modloop="$work/modloop-virt"
    echo "Downloading modloop-virt ..."
    curl -fsSL --retry 5 -o "$modloop" "$NETBOOT/modloop-virt"
fi

# --- rootfs.ext4 ---------------------------------------------------------
echo "Building rootfs.ext4 ..."
rootfs="$work/rootfs"
mkdir -p "$rootfs"
tar -xzf "$minirootfs" -C "$rootfs"
cat > "$rootfs/init" <<'EOF'
#!/bin/sh
mount -t proc     none /proc
mount -t sysfs    none /sys
mount -t devtmpfs none /dev
mount -t tmpfs    none /tmp
echo
echo "=== Alpine booted from /dev/vda (virtio-blk) ==="
cat /etc/alpine-release
exec /bin/sh </dev/console >/dev/console 2>&1
EOF
chmod 755 "$rootfs/init"
rm -f rootfs.ext4
truncate -s 256M rootfs.ext4
mke2fs -F -t ext4 -q -d "$rootfs" rootfs.ext4

# --- disk-initramfs.cpio.gz ---------------------------------------------
echo "Building disk-initramfs.cpio.gz ..."
unsquashfs -q -f -d "$work/modloop" "$modloop"
version=$(ls "$work/modloop/modules" | head -1)
modules="$work/modloop/modules/$version"

init="$work/initramfs"
mkdir -p "$init"
tar -xzf "$minirootfs" -C "$init"
for f in \
    kernel/drivers/block/virtio_blk.ko \
    kernel/fs/ext4/ext4.ko \
    kernel/fs/jbd2/jbd2.ko \
    kernel/fs/mbcache.ko \
    kernel/lib/crc/crc16.ko ; do
    mkdir -p "$init/lib/modules/$version/$(dirname "$f")"
    cp "$modules/$f" "$init/lib/modules/$version/$f"
done
for f in modules.dep modules.dep.bin modules.alias modules.alias.bin \
         modules.builtin modules.order ; do
    [ -f "$modules/$f" ] && cp "$modules/$f" "$init/lib/modules/$version/$f"
done
cat > "$init/init" <<EOF
#!/bin/sh
export PATH=/bin:/sbin:/usr/bin:/usr/sbin
mount -t proc     none /proc
mount -t sysfs    none /sys
mount -t devtmpfs none /dev
mount -t tmpfs    none /tmp
MM=/lib/modules/$version
insmod \$MM/kernel/lib/crc/crc16.ko
insmod \$MM/kernel/fs/mbcache.ko
insmod \$MM/kernel/fs/jbd2/jbd2.ko
insmod \$MM/kernel/drivers/block/virtio_blk.ko
insmod \$MM/kernel/fs/ext4/ext4.ko
i=0
while [ ! -b /dev/vda ] && [ \$i -lt 100 ]; do sleep 0.1; i=\$((i + 1)); done
mkdir -p /newroot
mount -t ext4 -r /dev/vda /newroot
exec switch_root /newroot /init
EOF
chmod 755 "$init/init"
( cd "$init" && find . -print0 |
    cpio --null -o -H newc 2>/dev/null | gzip -9 ) > disk-initramfs.cpio.gz

echo "Done:"
ls -lh rootfs.ext4 disk-initramfs.cpio.gz
