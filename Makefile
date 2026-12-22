# OFS build entry points
#
# Phase P0 targets: build the bootloaders and the kernel, then boot them headless
# in QEMU and verify the handoff on the serial port.

CARGO ?= cargo
NASM  ?= nasm

.PHONY: all uefi bios kernel bios-image iso test test-uefi test-bios test-iso test-storage test-stress stress budget run clean help

all: test

help:
	@echo "make uefi        build the UEFI bootloader"
	@echo "make bios        build/bios/ofs-bios.img (dd to a USB stick, BIOS boot)"
	@echo "make kernel      build the kernel"
	@echo "make iso         write build/ofs.iso (optical media: UEFI and BIOS)"
	@echo "make test        build everything and run all three smoke tests"
	@echo "make test-iso    boot build/ofs.iso under both firmwares and check the logs"
	@echo "make test-storage boot fifty-seven damaged disks and check every refusal"
	@echo "make test-uefi   boot the UEFI path headless and check the serial log"
	@echo "make test-bios   boot the BIOS disk image headless and check the serial log"
	@echo "make test-stress boot the stress loop for OFS_STRESS_SECONDS and check the counters"
	@echo "make stress      same, for an hour (OFS_STRESS_SECONDS=3600)"
	@echo "make budget      boot under KVM and assert the 2 s budget"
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

test: test-uefi test-bios test-iso

test-uefi: uefi kernel
	./scripts/test-boot.sh

test-bios: kernel
	./scripts/test-boot-bios.sh

test-iso: uefi kernel
	./scripts/test-iso.sh

# SeaBIOS only: under OVMF the firmware repairs a corrupt primary GPT before the
# kernel runs, so the damaged cases would prove nothing (specs/block.md §7.1).
test-storage: kernel
	./scripts/test-storage.sh

test-stress: uefi kernel
	./scripts/test-stress.sh

stress:
	OFS_STRESS_SECONDS=3600 ./scripts/test-stress.sh

budget: uefi kernel
	./scripts/test-boot-budget.sh

run: uefi kernel
	./scripts/test-boot.sh --keep

clean:
	rm -rf build
	cd boot/uefi && $(CARGO) clean || true
	cd kernel && $(CARGO) clean || true
