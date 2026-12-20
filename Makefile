# OFS build entry points
#
# Phase P0 targets: build the bootloader and the kernel, then boot them headless
# in QEMU and verify the handoff on the serial port.

CARGO ?= cargo

.PHONY: all uefi kernel test run clean help

all: test

help:
	@echo "make uefi      build the UEFI bootloader"
	@echo "make kernel    build the kernel"
	@echo "make test      build everything and run the P0 smoke test"
	@echo "make run       same as test, keeps artifacts in build/p0"
	@echo "make clean     remove build output and cargo artifacts"

uefi:
	cd boot/uefi && $(CARGO) build --release

kernel:
	cd kernel && $(CARGO) build --release

test: uefi kernel
	./scripts/test-boot.sh

run: uefi kernel
	./scripts/test-boot.sh --keep

clean:
	rm -rf build
	cd boot/uefi && $(CARGO) clean || true
	cd kernel && $(CARGO) clean || true
