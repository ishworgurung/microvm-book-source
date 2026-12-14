#!/bin/sh
# Build the guest kernel that every chapter of the book boots, and
# copy it into this directory:
#   vmlinux   the uncompressed kernel (an ELF file with the PVH
#             entry note), for rvmm, vmm4, Firecracker and Cloud
#             Hypervisor
#   bzImage   the same kernel, compressed, for chapter 3's
#             bzimage-vmm
#
# The source is Linux 7.4-rc5 from kernel.org, checked against its
# SHA-256 sum. The configuration is `make tinyconfig`, then the
# kernel's own kvm_guest.config, then this directory's
# microvm.config. The build is out of tree, in build/out/.
#
# Usage: code/kernel/build-guest-kernel.sh
#   BUILD=dir     download, unpack and build in dir (default: build/)
#   JOBS=n        build with n jobs (default: every CPU)
set -eu
cd "$(dirname "$0")"
here=$(pwd)

VER=7.4-rc5
URL=https://git.kernel.org/torvalds/t/linux-$VER.tar.gz
SHA=f0571c1b8c3d456aba382c78b3e797ff586532074f06a4650bf4a5347c490899
BUILD=${BUILD:-$here/build}
TARBALL=$BUILD/linux-$VER.tar.gz
JOBS=${JOBS:-$(nproc)}

# The build tools, each with the package that usually holds it.
for t in gcc make flex bison bc perl curl sha256sum; do
	command -v "$t" >/dev/null || {
		echo "build-guest-kernel.sh: $t is missing: install it" >&2
		exit 1
	}
done
for h in gelf.h openssl/opensslv.h; do
	echo "#include <$h>" | gcc -E -x c - >/dev/null 2>&1 || {
		echo "build-guest-kernel.sh: <$h> is missing: install" \
			"the libelf and openssl development packages" >&2
		exit 1
	}
done

mkdir -p "$BUILD"
[ -f "$TARBALL" ] || curl -fsSL --retry 3 -o "$TARBALL" "$URL"
echo "$SHA  $TARBALL" | sha256sum -c --quiet

src=$BUILD/linux-$VER
if [ ! -f "$src/Makefile" ]; then
	rm -rf "$src"
	mkdir -p "$src"
	tar -xzf "$TARBALL" -C "$src" --strip-components=1
fi

# Fixed values for the kernel's banner ("Linux version ...
# (builder@microvm-book) ... #1 ... <date>"), so that a rebuild
# prints the same banner and does not record who built it.
export KBUILD_BUILD_USER=builder
export KBUILD_BUILD_HOST=microvm-book
export KBUILD_BUILD_VERSION=1
export KBUILD_BUILD_TIMESTAMP="Sun Nov 29 00:00:00 UTC 2026"

out=$BUILD/out
mkdir -p "$out"
make -C "$src" O="$out" tinyconfig
"$src/scripts/kconfig/merge_config.sh" -m -O "$out" "$out/.config" \
	"$src/kernel/configs/kvm_guest.config" "$here/microvm.config"
make -C "$src" O="$out" olddefconfig
make -C "$src" O="$out" -j"$JOBS" vmlinux bzImage

# Every option in microvm.config must have survived: an option
# whose dependencies are missing is dropped without an error.
grep -E '^(CONFIG_[A-Z0-9_]+=y|# CONFIG_[A-Z0-9_]+ is not set)' \
	microvm.config | while read -r line; do
	grep -qxF "$line" "$out/.config" || {
		echo "build-guest-kernel.sh: not in the build: $line" >&2
		echo 1 > "$out/missing"
	}
done
[ ! -f "$out/missing" ] || { rm -f "$out/missing"; exit 1; }

cp "$out/vmlinux" vmlinux
cp "$out/arch/x86/boot/bzImage" bzImage
cp "$out/.config" config
ls -l vmlinux bzImage
sha256sum vmlinux bzImage
