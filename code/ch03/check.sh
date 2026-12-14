#!/bin/sh
# Can this machine run the chapter 3 make targets? Each check
# prints ok or the reason it failed, and a fix.
# Usage: ./check.sh KERNEL [BZIMAGE]   (make check passes both)
kernel=${1:?usage: check.sh KERNEL [BZIMAGE]}
bzimage=${2:-}
ok=1
if [ -r /dev/kvm ] && [ -w /dev/kvm ]; then
    echo "ok   you can read and write /dev/kvm"
else
    echo "FAIL no usable /dev/kvm: run code/ch02's 'make check'"
    echo "     for the reason and the fix"
    ok=0
fi
# rvmm loads an uncompressed vmlinux, which is an ELF file: its
# first four bytes are 0x7f 'E' 'L' 'F'. A bzImage (vmlinuz) is
# not, and rvmm cannot boot it.
if [ ! -r "$kernel" ]; then
    echo "FAIL no kernel at $kernel: the book's kernel is in"
    echo "     code/kernel/vmlinux (or set KERNEL=path/to/vmlinux)"
    ok=0
elif [ "$(head -c 4 "$kernel" | od -An -tx1 | tr -d ' ')" \
       = "7f454c46" ]; then
    echo "ok   $kernel is an ELF file (a vmlinux)"
else
    echo "FAIL $kernel is not an ELF file: rvmm needs a vmlinux,"
    echo "     not a compressed vmlinuz (bzImage)"
    ok=0
fi
# The guest's /init is a static C program (guest/Makefile).
tmp=$(mktemp -d)
echo 'int main(void) { return 0; }' > "$tmp/t.c"
if ${CC:-cc} -static -o "$tmp/t" "$tmp/t.c" 2>/dev/null; then
    echo "ok   ${CC:-cc} links a static program (for /init)"
else
    echo "FAIL ${CC:-cc} cannot link a static program: install"
    echo "     your C library's static part (glibc-static,"
    echo "     libc6-dev or musl)"
    ok=0
fi
rm -rf "$tmp"
for t in cpio curl sha256sum; do
    if command -v "$t" >/dev/null; then
        echo "ok   $t is installed"
    else
        echo "FAIL $t is missing: install it with your package"
        echo "     manager (cpio builds the initrd; curl and"
        echo "     sha256sum fetch BusyBox for make shell)"
        ok=0
    fi
done
# Only make run-bzimage needs a bzImage, so its check is "info".
if [ -n "$bzimage" ]; then
    if [ -r "$bzimage" ]; then
        echo "ok   $bzimage is readable (for make run-bzimage)"
    else
        echo "info $bzimage is not readable: make run-bzimage"
        echo "     boots it (set BZIMAGE=path/to/bzImage)"
    fi
fi
[ "$ok" = 1 ]
