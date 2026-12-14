# Chapter 4: virtio-blk and virtio-net on the virtio-mmio transport.
#   make          build vmm4
#   make test     play the guest driver against the devices (no KVM)
#   make disk     a 64 MiB ext4 disk image, made without root
#   make run      boot to chapter 3's busybox shell, with the disk
#   make run-net  the same, plus a tap device (needs CAP_NET_ADMIN)
#   make run-rng  boot with a virtio-rng device; /init reads 1 MiB
#                 from /dev/hwrng and prints how long it took
#   make run-rng-no-ioeventfd  the same, with every kick a VM exit
#   make run-kick one request loop, wired through the run loop and
#                 through ioeventfd and irqfd, timed (no kernel)
#   make run-syscost  time the three system calls that a device
#                 thread makes for each frame (eventfd read, tap
#                 write, eventfd write); no root needed
#   make run-balloon  chapter 4's balloon demo (guest/balloon.c):
#                 malloc, free, inflate a 192 MiB balloon, malloc
#                 again; the second malloc ends in an OOM kill
#   make run-balloon-oom  the same with DEFLATE_ON_OOM: the driver
#                 gives balloon pages back and the malloc succeeds
#   make run-balloon-report  no balloon; free page reporting gives
#                 the freed memory back to the host by itself
#   make run-reads      20,000 reads of 4 KiB from the disk over
#                 virtio-mmio, with KVM's exit counters (MMIO or PCI?)
#   make run-reads-pci  the same with the disk on virtio-pci, MSI-X
#   make guest    reassemble guest/kick.bin from guest/kick.asm
#                 (needs nasm; the .bin is checked in)
#
# KERNEL is the book's own build of Linux 7.4 (../kernel), and
# INITRD is chapter 3's initramfs with BusyBox, which the run targets
# build first with `make initrd` in ../ch03.
CARGO  ?= cargo
VMM    := target/release/vmm4
KERNEL ?= ../kernel/vmlinux
INITRD ?= ../ch03/guest/out/initramfs.cpio
EXTRA  := initcall_blacklist=i8042_init labexit=shell quiet
TAP    ?= tap0
RNG    := initcall_blacklist=i8042_init labmode=rng

all:
	$(CARGO) build --release

test:
	$(CARGO) test --quiet

disk.img:
	truncate -s 64M disk.img
	mkfs.ext4 -q -F disk.img
disk: disk.img

initrd:
	$(MAKE) -C ../ch03 initrd

# make run and make run-net start a shell in the guest. As in chapter
# 3's make shell, the host terminal neither echoes keys nor waits for
# Enter while the VM runs (stty -echo -icanon), so each key reaches
# the guest's serial port at once. The terminal's settings come back
# when vmm4 stops, or on Ctrl-C.
run: CMD = $(VMM) --kernel $(KERNEL) --initrd $(INITRD) \
	  --disk disk.img --cmdline-extra "$(EXTRA)"
run-net: CMD = $(VMM) --kernel $(KERNEL) --initrd $(INITRD) \
	  --disk disk.img --tap $(TAP) --cmdline-extra "$(EXTRA)"
run run-net: all disk.img initrd
	@if [ -t 0 ]; then \
	  saved=$$(stty -g); \
	  trap 'stty "$$saved"; exit 130' INT TERM; \
	  stty -echo -icanon; \
	  $(CMD); rc=$$?; stty "$$saved"; exit $$rc; \
	else \
	  $(CMD); \
	fi

run-rng: all initrd
	$(VMM) --kernel $(KERNEL) --initrd $(INITRD) --rng \
	  --cmdline-extra "$(RNG)"

run-rng-no-ioeventfd: all initrd
	$(VMM) --kernel $(KERNEL) --initrd $(INITRD) --rng \
	  --no-ioeventfd --cmdline-extra "$(RNG)"

run-kick: all
	target/release/kick

run-syscost: all
	unshare -rn sh -c 'ip tuntap add $(TAP) mode tap && \
	  ip link set $(TAP) up && target/release/syscost $(TAP)'

# The balloon demo's initramfs: one static C program as /balloon.
BALLOON_CPIO := guest/out/balloon.cpio
$(BALLOON_CPIO): guest/balloon.c
	mkdir -p guest/out/root/proc guest/out/root/dev
	$(CC) -O2 -Wall -Wextra -static -o guest/out/root/balloon $<
	cd guest/out/root && find . | cpio -o -H newc --quiet > ../balloon.cpio

BALLOON = initcall_blacklist=i8042_init quiet rdinit=/balloon
run-balloon: MODE = plain
run-balloon-oom: MODE = deflate-on-oom
run-balloon-report: MODE = report
run-balloon run-balloon-oom run-balloon-report: all $(BALLOON_CPIO)
	$(VMM) --kernel $(KERNEL) --initrd $(BALLOON_CPIO) --mem 512 \
	  --balloon $(MODE) \
	  --cmdline-extra "$(BALLOON) balloondemo=$(MODE)" </dev/null

# The reads program's initramfs: one static C program as /reads.
READS_CPIO := guest/out/reads.cpio
$(READS_CPIO): guest/reads.c
	mkdir -p guest/out/reads/proc guest/out/reads/dev
	$(CC) -O2 -Wall -Wextra -static -o guest/out/reads/reads $<
	cd guest/out/reads && find . | cpio -o -H newc --quiet > ../reads.cpio

READS = initcall_blacklist=i8042_init quiet rdinit=/reads
run-reads: PCI =
run-reads-pci: PCI = --pci
run-reads run-reads-pci: all disk.img $(READS_CPIO)
	$(VMM) --kernel $(KERNEL) --initrd $(READS_CPIO) --disk disk.img \
	  $(PCI) --cmdline-extra "$(READS)" </dev/null

guest:
	nasm -f bin -o guest/kick.bin guest/kick.asm

clean:
	$(CARGO) clean
	rm -f disk.img

.PHONY: all test disk initrd run run-net run-rng run-rng-no-ioeventfd run-kick run-syscost \
	run-balloon run-balloon-oom run-balloon-report run-reads \
	run-reads-pci guest clean
