# OFS build entry points
#
# Phase P0 targets: build the UEFI bootloader and boot it headless in QEMU.

CARGO ?= cargo
QEMU  ?= qemu-system-x86_64

.PHONY: all uefi test run-uefi clean help

all: test

help:
	@echo "make uefi      build the UEFI bootloader"
	@echo "make test      build and run the P0 QEMU smoke test (UEFI)"
	@echo "make run-uefi  same as test, keeps artifacts in build/p0"
	@echo "make clean     remove build output and cargo artifacts"

uefi:
	$(CARGO) build --release --manifest-path boot/uefi/Cargo.toml

test:
	./scripts/test-boot.sh

run-uefi:
	./scripts/test-boot.sh --keep

clean:
	rm -rf build
	$(CARGO) clean --manifest-path boot/uefi/Cargo.toml || true
