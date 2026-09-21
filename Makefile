BIN := target/debug/tinyvm
KERNEL := vmlinuz-virt
INITRAMFS := alpine-initramfs.cpio.gz

.PHONY: build run clean

build:
	cargo build

run: build
	$(BIN) $(KERNEL) $(INITRAMFS)

clean:
	cargo clean
