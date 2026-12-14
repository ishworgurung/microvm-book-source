# The guest kernel

Every chapter of *microVMs from Scratch* boots this one guest kernel:
Linux 7.4-rc5, built with the configuration in this directory. It is
the kernel *inside* the VMs. The host's kernel, the one that runs KVM,
is whatever your machine runs.

| File | What it is |
|---|---|
| `vmlinux` | The uncompressed kernel: an ELF file with the PVH entry note. `rvmm` (chapter 3), `vmm4` (chapter 4), Firecracker and Cloud Hypervisor (chapter 5) boot it. |
| `bzImage` | The same kernel, compressed. Chapter 3's `bzimage-vmm` boots it through the 64-bit entry point. |
| `microvm.config` | The book's options, on top of `make tinyconfig` and the kernel's `kvm_guest.config`. Every driver is built in, so the kernel has no modules. |
| `config` | The complete `.config` that the build used. |
| `build-guest-kernel.sh` | Rebuilds `vmlinux`, `bzImage` and `config` from the source below. |

## Source

The kernel is built from the unmodified Linux 7.4-rc5 release:

- URL: <https://git.kernel.org/torvalds/t/linux-7.4-rc5.tar.gz>
- SHA-256 of the tarball:
  `f0571c1b8c3d456aba382c78b3e797ff586532074f06a4650bf4a5347c490899`
- git commit: `fe6ff8d5d675c01793b9f051d16055dd4aa75244`

Linux is licensed under the GNU General Public License, version 2.
The source above, with `microvm.config` and `build-guest-kernel.sh`,
is the complete corresponding source of `vmlinux` and `bzImage`.

## Rebuilding

```console
$ code/kernel/build-guest-kernel.sh
```

The script downloads the tarball into `build/` (or uses one that is
already there), checks its SHA-256 sum, configures and builds the
kernel out of tree, and copies the results here. It needs `gcc`,
`make`, `flex`, `bison`, `bc`, `perl`, `curl` and the libelf and
openssl development headers. On an i9 with DDR5 memory, the build
takes about a minute with every CPU.

The script fixes the kernel's banner to
`Linux version 7.4.0-rc5 (builder@microvm-book) ... #1 SMP PREEMPT
Sun Nov 29 00:00:00 UTC 2026`, so a rebuild prints the same banner.
A rebuild with a different compiler gives the same kernel but not the
same bytes: these files were built with GCC 16.2.1 and GNU ld 2.47.
