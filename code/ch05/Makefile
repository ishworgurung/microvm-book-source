# Chapter 5: production VMMs.
#   make run     build and run the two programs (no /dev/kvm needed)
#   make fetch   download and checksum Firecracker v1.18.0 into vendor/
#   make fc      run fc-snapshot.sh (needs /dev/kvm) with the book's
#                kernel, ../kernel/vmlinux, or KERNEL=..., and the
#                initrd of measure/guest, whose /init keeps running
#                (labexit=hang) so that the guest can be snapshotted
FC_VER := v1.18.0
TGZ    := firecracker-$(FC_VER)-x86_64.tgz
URL    := https://github.com/firecracker-microvm/firecracker/releases/download/$(FC_VER)
BIN    := target/release
KERNEL ?= ../kernel/vmlinux

all:
	cargo build --release --locked

# `kill` ends the whole process with SIGSYS, so its exit status
# (159 = 128 + 31) is printed instead of stopping make.
run: all
	$(BIN)/seccomp_thread
	-$(BIN)/seccomp_thread kill; echo "exit status $$?"
	$(BIN)/lazy_restore

fetch:
	mkdir -p vendor
	cd vendor && curl -fsSLO $(URL)/$(TGZ) \
	  && curl -fsSLO $(URL)/$(TGZ).sha256.txt \
	  && sha256sum -c $(TGZ).sha256.txt && tar xzf $(TGZ)

INITRD := measure/guest/out/initramfs.cpio

$(INITRD): measure/guest/init.c
	$(MAKE) -C measure/guest out/initramfs.cpio

fc: fetch $(INITRD)
	KERNEL=$(KERNEL) INITRD=$(INITRD) EXTRA_ARGS=labexit=hang \
	  ./fc-snapshot.sh

clean:
	cargo clean
	rm -rf vendor
.PHONY: all run fetch fc clean
