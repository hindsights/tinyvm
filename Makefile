BIN := target/debug/tinyvm

.PHONY: build run clean

build:
	cargo build

run: build
	$(BIN)

clean:
	cargo clean
