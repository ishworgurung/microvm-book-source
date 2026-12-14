# The guest for the chapter 5 measurements: the book's own kernel
# (code/kernel), a static /init, and a small ext4 data disk.
#   make          build everything below into guest/out/

all: out/vmlinux out/initramfs.cpio out/data.ext4

# The uncompressed ELF kernel (with the PVH entry note).
out/vmlinux: ../../../kernel/vmlinux
	mkdir -p out && cp $< $@

out/init: init.c
	mkdir -p out && $(CC) -O2 -Wall -Wextra -static -o $@ $<

out/initramfs.cpio: out/init
	rm -rf out/root
	mkdir -p out/root/proc out/root/dev out/root/sys
	cp out/init out/root/init
	cd out/root && find . | cpio -o -H newc --quiet > ../initramfs.cpio

# 16 MiB ext4 built from a directory, no root or loop device needed.
out/data.ext4:
	mkdir -p out/disk
	echo "hello from the host's disk image" > out/disk/hello.txt
	mkfs.ext4 -q -F -d out/disk $@ 16M

clean:
	rm -rf out

.PHONY: all clean
