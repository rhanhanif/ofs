# OFS build entry points
#
# Phase P0 targets: build the bootloaders and the kernel, then boot them headless
# in QEMU and verify the handoff on the serial port.

CARGO ?= cargo
NASM  ?= nasm

.PHONY: all uefi bios kernel bios-image iso test test-uefi test-bios run clean help

all: test

help:
	@echo "make uefi        build the UEFI bootloader"
	@echo "make bios        assemble the legacy BIOS stages and write build/bios/ofs-bios.img"
	@echo "make kernel      build the kernel"
	@echo "make iso         write build/ofs.iso (boots under UEFI and, from USB, on BIOS)"
	@echo "make test        build everything and run both smoke tests (UEFI + BIOS)"
	@echo "make test-uefi   boot the UEFI path headless and check the serial log"
	@echo "make test-bios   boot the BIOS path headless and check the serial log"
	@echo "make run         same as test-uefi, keeps artifacts in build/p0"
	@echo "make clean       remove build output and cargo artifacts"

uefi:
	cd boot/uefi && $(CARGO) build --release

kernel:
	cd kernel && $(CARGO) build --release

bios: bios-image

bios-image: kernel
	./scripts/build-bios-image.sh

iso: uefi kernel
	./scripts/build-iso.sh

test: test-uefi test-bios

test-uefi: uefi kernel
	./scripts/test-boot.sh

test-bios: kernel
	./scripts/test-boot-bios.sh

run: uefi kernel
	./scripts/test-boot.sh --keep

clean:
	rm -rf build
	cd boot/uefi && $(CARGO) clean || true
	cd kernel && $(CARGO) clean || true
