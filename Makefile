BIN := target/debug/tinyvm
KERNEL := vmlinuz-virt
INITRAMFS := alpine-initramfs.cpio.gz
ROOTFS := rootfs.ext4

.PHONY: build run run-disk images clean

build:
	cargo build

run: build
	$(BIN) $(KERNEL) $(INITRAMFS)

run-disk: build
	$(BIN) $(KERNEL) --disk $(ROOTFS)

images:
	./mkimages.sh

clean:
	cargo clean
