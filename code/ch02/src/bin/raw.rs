//! Step 1: a virtual machine from nothing but open(), ioctl()
//! and mmap(). Only the struct layouts come from a crate
//! (kvm-bindings, generated from <linux/kvm.h>).

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::ptr::null_mut;

use ch02::{COM1, LOAD_ADDR, MEM_SIZE, guest::HELLO16};
use kvm_bindings::{
    KVM_EXIT_HLT, KVM_EXIT_IO, KVM_EXIT_IO_OUT, kvm_regs, kvm_run, kvm_sregs,
    kvm_userspace_memory_region,
};

// An ioctl request number packs four fields into 32 bits. The
// layout is in the kernel header <asm-generic/ioctl.h>:
//   bits 31 and 30: the direction in which the argument moves:
//                   0 = no struct is passed, 1 = the program
//                   passes a struct to the kernel ("write"),
//                   2 = the kernel fills a struct in ("read")
//   bits 29 to 16:  the size of the struct, in bytes
//   bits 15 to 8:   the "type" byte, which names the driver
//   bits 7 to 0:    the command's number within that driver
// KVM's type byte is 0xae.
const KVMIO: u64 = 0xae;
// A command that passes no struct. Its argument is 0 or a plain
// integer, such as the vCPU number for KVM_CREATE_VCPU, so the
// direction and size are 0. Only the type byte, shifted left
// into bits 15 to 8, and the command number, in bits 7 to 0,
// are set. The kernel's _IO macro computes the same number.
const fn io(nr: u64) -> u64 {
    KVMIO << 8 | nr
}
// A command that passes a struct of type T to the kernel: it
// adds direction 1 in bits 31 and 30, and the size of T in
// bytes in bits 29 to 16, to the number that io() builds. The
// kernel's _IOW macro computes the same number.
const fn iow<T>(nr: u64) -> u64 {
    1 << 30 | (size_of::<T>() as u64) << 16 | io(nr)
}
// A command in which the kernel fills in a struct of type T: the
// same as iow(), but with direction 2. The kernel's _IOR macro
// computes the same number.
const fn ior<T>(nr: u64) -> u64 {
    2 << 30 | (size_of::<T>() as u64) << 16 | io(nr)
}

// Commands on the /dev/kvm file descriptor.
// Returns the version of KVM's API, which must be 12.
const KVM_GET_API_VERSION: u64 = io(0x00);
// Creates a VM and returns a new file descriptor for it.
const KVM_CREATE_VM: u64 = io(0x01);
// Returns how many bytes of memory KVM shares with this program
// for each vCPU, starting with the kvm_run structure, so that
// this program can map those bytes with mmap().
const KVM_GET_VCPU_MMAP_SIZE: u64 = io(0x04);
// Commands on a VM file descriptor.
// Creates a vCPU and returns a new file descriptor for it.
const KVM_CREATE_VCPU: u64 = io(0x41);
// Tells KVM which block of this program's memory is the guest's
// RAM, and at which guest-physical address that RAM starts. The
// details are in the kvm_userspace_memory_region struct that
// this program passes.
const KVM_SET_USER_MEMORY_REGION: u64 =
    iow::<kvm_userspace_memory_region>(0x46);
// Commands on a vCPU file descriptor.
// Runs the guest on the vCPU until a VM exit that KVM does not
// handle itself, then returns to this program.
const KVM_RUN: u64 = io(0x80);
// Sets the general-purpose registers, RIP (the instruction pointer) and
// RFLAGS (the flags register) from the kvm_regs struct this program passes.
const KVM_SET_REGS: u64 = iow::<kvm_regs>(0x82);
// Copies the segment registers, the control registers and the
// other special registers into the kvm_sregs struct that this
// program passes.
const KVM_GET_SREGS: u64 = ior::<kvm_sregs>(0x83);
// Sets the special registers from the kvm_sregs struct that
// this program passes.
const KVM_SET_SREGS: u64 = iow::<kvm_sregs>(0x84);

/// ioctl(2), with errors turned into io::Error.
fn ioctl(fd: RawFd, req: u64, arg: u64) -> io::Result<i32> {
    // SAFETY: each caller passes a request and an argument
    // that match, as <linux/kvm.h> defines them.
    // `req as _`: the request type differs by libc (c_ulong on
    // glibc, c_int on musl), so let the compiler pick.
    let ret = unsafe { libc::ioctl(fd, req as _, arg) };
    if ret < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(ret)
}

/// Turn a new file descriptor number into an owned File,
/// so that it is closed when it goes out of scope.
fn owned(fd: i32) -> File {
    // SAFETY: KVM just returned fd, and no other File owns it.
    unsafe { File::from_raw_fd(fd) }
}

/// mmap(2): `fd` -1 means anonymous memory.
fn mmap(len: usize, flags: i32, fd: RawFd) -> io::Result<*mut u8> {
    let prot = libc::PROT_READ | libc::PROT_WRITE;
    // SAFETY: a fresh mapping; callers use only its `len` bytes.
    let p = unsafe { libc::mmap(null_mut(), len, prot, flags, fd, 0) };
    if p == libc::MAP_FAILED {
        return Err(io::Error::last_os_error());
    }
    Ok(p.cast())
}

fn main() -> io::Result<()> {
    // 1. The system: /dev/kvm.
    let kvm = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .map_err(|e| io::Error::new(e.kind(), format!("/dev/kvm: {e}")))?;
    let version = ioctl(kvm.as_raw_fd(), KVM_GET_API_VERSION, 0)?;
    assert_eq!(version, 12, "KVM API version");

    // 2. A VM: a new file descriptor.
    let vm = owned(ioctl(kvm.as_raw_fd(), KVM_CREATE_VM, 0)?);

    // 3. Guest memory: ordinary anonymous memory in this
    //    process, then registered with KVM as memory slot 0.
    let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS;
    let vm_ram = mmap(MEM_SIZE, flags, -1)?;
    // SAFETY: HELLO16 fits well inside the MEM_SIZE mapping.
    unsafe {
        let dst = vm_ram.add(LOAD_ADDR as usize);
        dst.copy_from_nonoverlapping(HELLO16.as_ptr(), HELLO16.len());
    }
    // Tell KVM: guest-physical address 0 is backed by this
    // host range. The guest never sees this process's addresses.
    let region = kvm_userspace_memory_region {
        slot: 0,
        flags: 0,
        guest_phys_addr: 0,
        memory_size: MEM_SIZE as u64,
        userspace_addr: vm_ram as u64,
    };
    let arg = &region as *const _ as u64;
    ioctl(vm.as_raw_fd(), KVM_SET_USER_MEMORY_REGION, arg)?;

    // 4. A vCPU: another file descriptor, plus the kvm_run
    //    page, shared with KVM, in which KVM reports each exit.
    let vcpu = owned(ioctl(vm.as_raw_fd(), KVM_CREATE_VCPU, 0)?);
    let size = ioctl(kvm.as_raw_fd(), KVM_GET_VCPU_MMAP_SIZE, 0)?;
    let run = mmap(size as usize, libc::MAP_SHARED, vcpu.as_raw_fd())?
        as *const kvm_run;

    // 5. Registers. A new vCPU is in 16-bit real mode, as a PC
    //    is at power-on; point its code segment at address 0.
    // kvm_sregs holds the special registers: the segment
    // registers, the control registers, EFER and the registers
    // that hold the descriptor tables' addresses. default()
    // fills it with zeros, which KVM_GET_SREGS then replaces.
    let mut sregs = kvm_sregs::default();
    // ioctl() takes its argument as a plain integer, so pass
    // the struct's address. KVM_GET_SREGS writes the vCPU's
    // current special registers into it. Read first, then
    // change only the code segment: the rest stays valid.
    let arg = &mut sregs as *mut _ as u64;
    ioctl(vcpu.as_raw_fd(), KVM_GET_SREGS, arg)?;
    // A new vCPU's CS register has base 0xffff0000 and
    // selector 0xf000, the values an x86 CPU has after a
    // reset. In real mode, the address of each instruction
    // is CS base + IP. With the base set to 0, the address is
    // equal to IP, so IP = 0x1000 means address 0x1000.
    // Real mode also keeps the base equal to the selector
    // times 16, so the selector is set to 0 as well.
    sregs.cs.base = 0;
    sregs.cs.selector = 0;
    // KVM_SET_SREGS copies the struct from this program into
    // the vCPU's special registers. As for KVM_GET_SREGS, the
    // struct's address goes to ioctl() as a plain integer.
    // This time the kernel only reads the struct, so the
    // address comes from a *const (read-only) pointer instead
    // of a *mut one. The kernel reads the struct while the
    // ioctl runs, so `sregs` must still exist until the call
    // returns. It does: `sregs` lives until main() ends.
    let arg = &sregs as *const _ as u64;
    ioctl(vcpu.as_raw_fd(), KVM_SET_SREGS, arg)?;
    // kvm_regs holds the general-purpose registers, RIP and
    // RFLAGS. Every field that is not named here stays 0.
    let regs = kvm_regs {
        // Step 3 copied the guest to LOAD_ADDR (0x1000). With
        // the CS base at 0, IP = 0x1000 is that address, so the
        // vCPU starts at the guest's first instruction. A
        // real-mode CPU uses only the low 16 bits of rip: IP.
        rip: LOAD_ADDR,
        // Bit 1 of RFLAGS is reserved and must be 1. Every
        // other flag is 0, which also keeps interrupts off.
        rflags: 0x2,
        ..Default::default()
    };
    // KVM_SET_REGS copies the struct into the vCPU's
    // general-purpose registers, RIP and RFLAGS.
    let arg = &regs as *const _ as u64;
    ioctl(vcpu.as_raw_fd(), KVM_SET_REGS, arg)?;

    // 6. The run loop.
    let mut out = io::stdout();
    loop {
        // KVM_RUN blocks while the guest executes, and returns
        // when the guest does something KVM can't handle itself
        // (port I/O, HLT), or fails with EINTR when a signal
        // arrives for this thread.
        match ioctl(vcpu.as_raw_fd(), KVM_RUN, 0) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                continue; // a signal arrived: run the guest again
            }
            r => r?,
        };
        // SAFETY: KVM filled the shared page before returning.
        // Turn the raw pointer into a shared reference so the
        // fields can be read normally. The reference is made
        // again after every KVM_RUN, because KVM rewrites this
        // page on each exit; a reference kept across the ioctl
        // would be stale.
        let run = unsafe { &*run };
        match run.exit_reason {
            KVM_EXIT_IO => {
                // SAFETY: for this exit, `io` is the live field.
                let io = unsafe { run.__bindgen_anon_1.io };
                // The value written by OUT is not in `io` itself;
                // `data_offset` says where in the kvm_run page it
                // sits, counted from the start of the page.
                let off = io.data_offset as usize;
                // SAFETY: data lies inside the kvm_run mapping.
                let byte = unsafe { *(run as *const _ as *const u8).add(off) };
                // Only OUT to COM1 is a "serial write": forward
                // that byte to this program's stdout, and ignore
                // I/O to any other port.
                if io.direction == KVM_EXIT_IO_OUT as u8 && io.port == COM1 {
                    out.write_all(&[byte])?;
                }
            }
            KVM_EXIT_HLT => {
                println!("[raw] guest halted");
                return Ok(());
            }
            reason => panic!("unexpected exit reason {reason}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The values <linux/kvm.h> gives on x86-64.
    #[test]
    fn request_numbers_match_the_kernel_header() {
        assert_eq!(KVM_GET_API_VERSION, 0xae00);
        assert_eq!(KVM_CREATE_VM, 0xae01);
        assert_eq!(KVM_GET_VCPU_MMAP_SIZE, 0xae04);
        assert_eq!(KVM_CREATE_VCPU, 0xae41);
        assert_eq!(KVM_SET_USER_MEMORY_REGION, 0x4020_ae46);
        assert_eq!(KVM_RUN, 0xae80);
        assert_eq!(KVM_SET_REGS, 0x4090_ae82);
        assert_eq!(KVM_GET_SREGS, 0x8138_ae83);
        assert_eq!(KVM_SET_SREGS, 0x4138_ae84);
    }
}
