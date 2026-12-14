# Build the guest's initramfs: a cpio archive holding /init and,
# if BUSYBOX names a static busybox binary, a shell.
#   make                       out/initramfs.cpio
#   make BUSYBOX=/path/busybox  the same, plus /bin/sh
CC      ?= cc
BUSYBOX ?=
all: out/initramfs.cpio

out/init: init.c
	mkdir -p out
	$(CC) -O2 -Wall -Wextra -static -o $@ $<

# out/busybox-path holds the BUSYBOX value of the last build. It
# is rewritten only when BUSYBOX changes, so switching between
# 'make' and 'make BUSYBOX=...' rebuilds the initramfs.
out/busybox-path: FORCE
	mkdir -p out
	echo '$(BUSYBOX)' | cmp -s - $@ || echo '$(BUSYBOX)' > $@

out/initramfs.cpio: out/init out/busybox-path $(BUSYBOX)
	rm -rf out/root
	mkdir -p out/root/proc out/root/dev out/root/sys out/root/bin \
	  out/root/mnt
	cp out/init out/root/init
	if [ -n "$(BUSYBOX)" ]; then \
	  cp $(BUSYBOX) out/root/bin/busybox; \
	  for c in sh ls cat echo mkdir mount umount sync reboot ps \
	    dmesg uname free ip ping; do \
	    ln -s busybox out/root/bin/$$c; done; \
	fi
	cd out/root && find . | cpio -o -H newc --quiet > ../initramfs.cpio

clean:
	rm -rf out

.PHONY: all clean FORCE
