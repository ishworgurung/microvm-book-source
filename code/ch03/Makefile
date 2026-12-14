# Chapter 3: boot a Linux kernel in rvmm.
#   make check       can this machine run the targets below?
#   make build       build rvmm (no /dev/kvm needed)
#   make test        unit tests (no /dev/kvm needed)
#   make run         boot KERNEL with the guest initramfs
#   make run-i8042   the same, with the guest's i8042 driver on
#   make run-absent  the same, absent I/O ports reading 0xff
#   make run-memmap  a 4096 MiB guest's memory map
#   make shell       boot to a BusyBox shell
#   make run-bzimage boot BZIMAGE through the 64-bit entry point
#   make run-rdtsc   the cost of one RDTSC instruction, on core 2
#
# The guest kernel is the book's own build of Linux 7.4-rc5, in
# ../kernel (see its README). To boot another kernel, set KERNEL to
# an uncompressed vmlinux built with CONFIG_PVH=y.
KERNEL  ?= ../kernel/vmlinux
INITRD  := guest/out/initramfs.cpio
RVMM    := target/release/rvmm
# bzimage-vmm (in bzimage-vmm/) boots a compressed bzImage through
# the 64-bit entry point and a zero page: by default, the bzImage
# of the same kernel.
BZIMAGE ?= ../kernel/bzImage
BZVMM   := bzimage-vmm/target/release/bzimage-vmm
# RVMM_OPTS passes more options to rvmm, for example
# make run-i8042 RVMM_OPTS=--port-counts
RVMM_OPTS ?=
ARGS    := --kernel $(KERNEL) --initrd $(INITRD) $(RVMM_OPTS)
# Skip the guest's i8042 driver: rvmm's i8042 only resets.
NOKBD   := initcall_blacklist=i8042_init

# make shell puts a statically linked BusyBox in the initrd. By
# default it is busybox.net's x86-64 build, downloaded once into
# guest/ and checked against its SHA-256 sum. To use your own static
# busybox instead, set BUSYBOX=path/to/busybox.
BUSYBOX_VER := 1.35.0
BUSYBOX_BIN := https://busybox.net/downloads/binaries
BUSYBOX_URL := $(BUSYBOX_BIN)/$(BUSYBOX_VER)-x86_64-linux-musl/busybox
BUSYBOX_SHA := 6e123e7f3202a8c1e9b1f94d8941580a25135382b99e8d3e34fb858bba311348
BUSYBOX_DL  := guest/busybox-$(BUSYBOX_VER)
BUSYBOX     ?= $(BUSYBOX_DL)

check:
	./check.sh $(KERNEL) $(BZIMAGE)

build:
	cargo build --release --locked
	cargo build --release --locked --manifest-path bzimage-vmm/Cargo.toml

test:
	cargo test --release --locked
	cargo test --release --locked --manifest-path bzimage-vmm/Cargo.toml

guest:
	$(MAKE) -C guest

run: build guest
	$(RVMM) $(ARGS) --cmdline-extra "$(NOKBD)"

run-i8042: build guest
	$(RVMM) $(ARGS)

run-absent: build guest
	$(RVMM) $(ARGS) --cmdline-extra "$(NOKBD)" --absent-fill 0xff

# Lines the kernel prints about the memory map the VMM gave it.
run-memmap: build guest
	$(RVMM) $(ARGS) --mem 4096 --cmdline-extra "$(NOKBD) loglevel=8" 2>&1 \
	  | grep -aE "BIOS-e820|RAMDISK|Memory: |\[rvmm\] (slot|stopped)"

# guest/Makefile runs in guest/, so it gets an absolute path.
# While the shell runs, the host terminal neither echoes keys nor
# waits for Enter (stty -echo -icanon): the guest's serial driver
# echoes, and the terminal's answers to the shell's questions
# (such as ESC [ 45 ; 5 R for the cursor position) go straight to
# the guest instead of appearing on the screen. Ctrl-C still stops
# rvmm, and the terminal's settings are restored afterwards.
SHELL_CMD = $(RVMM) $(ARGS) --cmdline-extra "$(NOKBD) labexit=shell quiet"
shell: build initrd
	@if [ -t 0 ]; then \
	  saved=$$(stty -g); \
	  trap 'stty "$$saved"; exit 130' INT TERM; \
	  stty -echo -icanon; \
	  $(SHELL_CMD); rc=$$?; stty "$$saved"; exit $$rc; \
	else \
	  $(SHELL_CMD); \
	fi

run-bzimage: build guest
	$(BZVMM) --kernel $(BZIMAGE) --initrd $(INITRD) --cmdline-extra "$(NOKBD)"

# The initramfs with BusyBox, built without booting it. Chapter 4's
# make run uses it too.
initrd: $(BUSYBOX)
	$(MAKE) -C guest BUSYBOX=$(abspath $(BUSYBOX))

$(BUSYBOX_DL):
	curl -fsSL -o $@.part $(BUSYBOX_URL)
	echo "$(BUSYBOX_SHA)  $@.part" | sha256sum -c --quiet
	chmod +x $@.part
	mv $@.part $@

# The RDTSC cost does not need KVM: KVM lets a guest run RDTSC
# without a VM exit, so the host measures the same instruction.
rdtsc/rdtsc: rdtsc/rdtsc.c
	$(CC) -O2 -o $@ $<

run-rdtsc: rdtsc/rdtsc
	taskset -c 2 rdtsc/rdtsc

clean:
	cargo clean
	rm -f rdtsc/rdtsc
	cargo clean --manifest-path bzimage-vmm/Cargo.toml
	$(MAKE) -C guest clean

.PHONY: check build test guest run run-i8042 run-absent run-memmap \
	shell initrd run-bzimage run-rdtsc clean
