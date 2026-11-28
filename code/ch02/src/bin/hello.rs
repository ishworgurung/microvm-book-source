//! Step 2: the same VM, built with the rust-vmm crates that
//! Firecracker and Cloud Hypervisor use.

use std::error::Error;
use std::io::{self, Write};

use ch02::{COM1, LOAD_ADDR, MEM_SIZE, guest::HELLO16};
use kvm_bindings::kvm_userspace_memory_region;
use kvm_ioctls::{Kvm, VcpuExit, VmFd};
use vm_memory::{
    Address, Bytes, GuestAddress, GuestMemoryBackend, GuestMemoryMmap,
    GuestMemoryRegion,
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// Register every region of `mem` with KVM, one slot each.
pub fn add_memory(vm: &VmFd, mem: &GuestMemoryMmap) -> Result<()> {
    for (slot, region) in mem.iter().enumerate() {
        let host = mem.get_host_address(region.start_addr())?;
        let r = kvm_userspace_memory_region {
            slot: slot as u32,
            flags: 0,
            guest_phys_addr: region.start_addr().raw_value(),
            memory_size: region.len(),
            userspace_addr: host as u64,
        };
        // SAFETY: `mem` owns the mapping, and outlives the VM.
        unsafe { vm.set_user_memory_region(r)? };
    }
    Ok(())
}

fn main() -> Result<()> {
    // 1. The system: Kvm::new() opens /dev/kvm. Unlike raw.rs,
    //    it does not check the API version.
    let kvm = Kvm::new()?;
    // 2. A VM: create_vm() makes the KVM_CREATE_VM ioctl and
    //    keeps the VM's file descriptor in a VmFd. It also asks
    //    KVM_GET_VCPU_MMAP_SIZE for the size of kvm_run.
    let vm = kvm.create_vm()?;

    // 3. Guest memory: from_ranges() maps 2 MiB of anonymous
    //    memory with mmap(), write_slice() copies the guest to
    //    guest-physical address 0x1000, and add_memory()
    //    registers the memory with KVM as memory slot 0
    //    (KVM_SET_USER_MEMORY_REGION).
    let ranges = [(GuestAddress(0), MEM_SIZE)];
    let mem = GuestMemoryMmap::<()>::from_ranges(&ranges)?;
    mem.write_slice(HELLO16, GuestAddress(LOAD_ADDR))?;
    add_memory(&vm, &mem)?;

    // 4. A vCPU: create_vcpu(0) makes the KVM_CREATE_VCPU ioctl
    //    for vCPU 0 and maps its kvm_run region with mmap().
    let mut vcpu = vm.create_vcpu(0)?;
    // 5. Registers: get_sregs() and set_sregs() make the
    //    KVM_GET_SREGS and KVM_SET_SREGS ioctls. As in raw.rs,
    //    the CS selector and base go from their reset values
    //    (0xf000 and 0xffff0000) to 0, so that the address of
    //    each instruction is equal to IP.
    let mut sregs = vcpu.get_sregs()?;
    sregs.cs.base = 0;
    sregs.cs.selector = 0;
    vcpu.set_sregs(&sregs)?;
    // get_regs() and set_regs() make the KVM_GET_REGS and
    // KVM_SET_REGS ioctls: rip = 0x1000, the guest's first
    // instruction, and rflags = 0x2 (bit 1 must be 1).
    let mut regs = vcpu.get_regs()?;
    regs.rip = LOAD_ADDR;
    regs.rflags = 0x2;
    vcpu.set_regs(&regs)?;

    // 6. The run loop: run() makes the KVM_RUN ioctl and turns
    //    what KVM wrote into kvm_run into a VcpuExit value.
    let mut out = io::stdout();
    // Count how many times run() returns. Each return is one trip
    // from the guest to this program and back, so the count shows
    // how costly it is to send output one byte at a time.
    let mut exits = 0;
    loop {
        // Ask KVM to enter the guest (a VM entry). The guest runs
        // until it causes an exit that KVM cannot handle itself.
        // run() then returns that exit. The ? passes any error
        // from run() up to the caller.
        let exit = vcpu.run()?;
        exits += 1;
        match exit {
            // The guest wrote `data` to the COM1 serial port with
            // OUT: print the bytes on this program's stdout. An
            // OUT to any other port goes to the last arm.
            VcpuExit::IoOut(COM1, data) => out.write_all(data)?,
            // The guest executed HLT to wait for an interrupt.
            // This VMM never sends one, so HLT ends the run.
            VcpuExit::Hlt => break,
            // Any other exit is one this VMM does not handle:
            // stop, and return the exit's details as an error.
            other => return Err(format!("{other:?}").into()),
        }
        // Loop round: the next run() resumes the guest at the
        // instruction after the one that caused the exit.
    }
    println!("[hello] guest halted after {exits} exits");
    Ok(())
}
