# microVMs from Scratch: source code

Code for the book *microVMs from Scratch: KVM, virtio and Firecracker in Rust*
by Ishwor Gurung. Each directory holds the programs for one chapter.

| Dir   | Chapter                  | What it is                                              | Needs `/dev/kvm` |
|-------|--------------------------|---------------------------------------------------------|------------------|
| `code/ch01` | Trap and emulate        | C programs: `popf`, `cpuid_exit`; `exit_cost`, `page_walk` | `measure` only   |
| `code/ch02` | KVM from userspace      | A VM from `/dev/kvm`: real, protected and long mode     | to run           |
| `code/ch03` | Booting Linux           | `rvmm`, a VMM that boots a Linux kernel                 | to run           |
| `code/ch04` | virtio                  | virtio-blk and virtio-net on virtio-mmio                | to run           |
| `code/ch05` | Production VMMs         | seccomp and lazy restore; a Firecracker snapshot script | to run           |

## Requirements

These follow the book's preface, "What you need", and what the Makefiles run.

**For every chapter**

- Linux on x86-64 (Intel or AMD), preferably directly on the machine and
  not inside a virtual machine. Nested virtualisation works, but each VM exit
  costs many times more, so the timings will not match the book's.
- a C compiler (`gcc` or `clang`) and `make`

**From chapter 2**

- Rust via [rustup](https://rustup.rs). Each chapter pins its toolchain in
  `rust-toolchain.toml`.
- `/dev/kvm` that you can read and write, for the parts that run a guest.
  Many cloud VMs do not expose it. `make -C code/ch02 check` tells you what
  is missing. Chapter 1's two measurement programs (`make measure`) need it too.

**Command-line tools the Makefiles use**

| Tool | Package | Used by |
|------|---------|---------|
| `cpio` | `cpio` | ch03 to ch05: pack the guest's initramfs |
| a C compiler that links static programs | `gcc`, `glibc-static` | ch03: the guest's `init` |
| `curl`, `sha256sum` | `curl`, `coreutils` | ch03 `make shell`; ch05 downloads Firecracker; the kernel build |
| `tar` | `tar` | ch05: unpack the Firecracker download |
| `mkfs.ext4` | `e2fsprogs` | ch04: the guest's disk |
| `ip` | `iproute2` | ch04: the tap network |
| `unshare` | `util-linux` | ch04: a private network namespace |
| `python3` | `python3` | ch05: the `measure/` scripts |
| `nasm` | `nasm` | ch04, only for `make guest`, which rebuilds `kick.bin` |

**The guest kernel** (`code/kernel/`)

Every chapter boots the same kernel, Linux 7.4-rc5. `vmlinux` and `bzImage`
are checked in, so you do not have to build it. To rebuild it with
`code/kernel/build-guest-kernel.sh` you also need `curl`, `flex`, `bison`,
`bc`, `perl` and the libelf and openssl development headers. See
`code/kernel/README.md`.

**Machine size**

- Enough cores and memory for the largest examples. The kernel build takes
  about a minute on an i9 with every core. Chapter 5's guests have 256 MiB
  each, and its 16 GiB `lazy_restore` run needs more than 32 GiB of RAM to
  match the book's numbers.

## Build and run

```sh
git clone git@github.com:ishworgurung/microvm-book-source.git
cd microvm-book-source

make -C code/ch01 run          # one chapter
make -C code/ch01 measure      # exit_cost and page_walk; needs /dev/kvm
make -C code/ch03 test         # unit tests, no /dev/kvm needed
make                           # everything that needs no kernel
```

Every `Makefile` starts with a comment listing its targets. Chapter 4 builds
on chapter 3's initramfs, so build `code/ch03` first.

## CI

`.github/workflows/ch03-boot.yml` boots a real kernel under chapter 3's VMM on
GitHub's KVM-enabled runners, as a check that the code works.

## License

MIT. See [LICENSE](LICENSE).
