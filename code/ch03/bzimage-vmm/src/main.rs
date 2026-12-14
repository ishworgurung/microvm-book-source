//! bzimage-vmm, chapter 3: boot a compressed kernel, a bzImage
//! such as /boot/vmlinuz, through the 64-bit entry point.
//!
//! Usage: bzimage-vmm --kernel bzImage [--initrd initramfs.cpio]
//!                    [--mem MiB] [--cmdline-extra "..."]
//!
//! rvmm (in ../src) boots a vmlinux through the PVH entry point.
//! This program boots a bzImage instead. It fills in the zero
//! page (struct boot_params) from the bzImage's setup header,
//! writes page tables and a 64-bit GDT, and starts the vCPU in
//! long mode at the kernel's load address + 0x200, with %rsi
//! holding the zero page's address. The VM, guest memory, the
//! initrd, the command line, CPUID and the devices are set up
//! as in rvmm, with rvmm's own layout.rs and boot.rs.

// rvmm's memory layout and boot helpers, used here unchanged.
#[allow(dead_code)] // rvmm's PVH functions are not used here
#[path = "../../src/boot.rs"]
mod boot;
#[path = "../../src/layout.rs"]
mod layout;

use std::io::{self, Write};
use std::time::Instant;

use boot::{ctx, gdt_entry, segment};
use kvm_bindings::KVM_MAX_CPUID_ENTRIES;
use kvm_bindings::{kvm_pit_config, kvm_regs, kvm_sregs};
use kvm_bindings::{
    kvm_userspace_memory_region, KVM_PIT_SPEAKER_DUMMY,
};
use kvm_ioctls::{Kvm, VcpuExit};
use linux_loader::configurator::linux::LinuxBootConfigurator;
use linux_loader::configurator::{BootConfigurator, BootParams};
use linux_loader::loader::bootparam::setup_header;
use linux_loader::loader::bootparam::{
    boot_e820_entry, boot_params,
};
use linux_loader::loader::bzimage::BzImage;
use linux_loader::loader::KernelLoader;
use vm_memory::{
    Address, Bytes, GuestAddress, GuestMemoryBackend,
};
use vm_memory::{GuestMemoryMmap, GuestMemoryRegion};
use vm_superio::{I8042Device, Serial, Trigger};
use vmm_sys_util::eventfd::{EventFd, EFD_NONBLOCK};

/// The zero page, one 4 KiB page. The kernel finds it through
/// %rsi. (rvmm keeps its memory map here; this program has no
/// separate memory map, because the zero page holds it.)
const ZERO_PAGE: u64 = 0x7000;
/// The boot stack, just below the page tables.
const BOOT_STACK: u64 = 0x8ff0;
/// Page tables that map the first 1 GiB to itself: one PML4,
/// one PDPT and one page directory of 2 MiB pages.
const PML4: u64 = 0x9000;
const PDPT: u64 = 0xa000;
const PD: u64 = 0xb000;
/// Where the kernel is loaded: 16 MiB, the usual pref_address.
const KERNEL_START: u64 = 0x100_0000;
/// The 64-bit entry point is this far after the load address.
const ENTRY_64: u64 = 0x200;
/// Bit 0 of xloadflags: the kernel has a 64-bit entry point.
const XLF_KERNEL_64: u16 = 1;
/// e820 type 1: usable RAM.
const E820_RAM: u32 = 1;

const COM1: u16 = 0x3f8; // ports 0x3f8 to 0x3ff
const COM1_IRQ: u32 = 4;
const I8042_DATA: u16 = 0x60;
const I8042_CMD: u16 = 0x64;
const CMDLINE: &str = "console=ttyS0 reboot=k panic=-1 \
    acpi=off pci=off i8042.noaux i8042.nomux i8042.dumbkbd";

/// vm-superio calls trigger() to raise an interrupt: one write
/// to an eventfd (an irqfd for the UART).
struct EventFdTrigger(EventFd);
impl Trigger for EventFdTrigger {
    type E = io::Error;
    fn trigger(&self) -> io::Result<()> {
        self.0.write(1)
    }
}

/// The UART's output: stdout, plus the time of the first byte
/// and of each /init line that starts with "INIT-".
struct Console {
    t0: Instant,
    line: Vec<u8>,
    first_byte: Option<f64>,
    marks: Vec<(f64, String)>,
    bytes: u64,
}
impl Write for Console {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let now = ms(self.t0, Instant::now());
        self.first_byte.get_or_insert(now);
        self.bytes += buf.len() as u64;
        for &b in buf {
            if b == b'\n' {
                let l = String::from_utf8_lossy(&self.line);
                if l.starts_with("INIT-") {
                    self.marks.push((now, l.into_owned()));
                }
                self.line.clear();
            } else if b != b'\r' {
                self.line.push(b);
            }
        }
        io::stdout().write_all(buf)?;
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        io::stdout().flush()
    }
}

fn ms(t0: Instant, t: Instant) -> f64 {
    t.duration_since(t0).as_secs_f64() * 1e3
}

struct Args {
    kernel: String,
    initrd: Option<String>,
    mem_mib: u64,
    cmdline_extra: String,
}

fn parse_args() -> Result<Args, String> {
    let mut a = Args {
        kernel: String::new(),
        initrd: None,
        mem_mib: 256,
        cmdline_extra: String::new(),
    };
    let mut it = std::env::args().skip(1);
    while let Some(k) = it.next() {
        let mut val = || it.next().ok_or(format!("{k}: value?"));
        match k.as_str() {
            "--kernel" => a.kernel = val()?,
            "--initrd" => a.initrd = Some(val()?),
            "--mem" => {
                a.mem_mib =
                    val()?.parse().map_err(ctx("--mem"))?
            }
            "--cmdline-extra" => a.cmdline_extra = val()?,
            _ => return Err(format!("unknown argument {k}")),
        }
    }
    if a.kernel.is_empty() {
        return Err(
            "--kernel PATH to a bzImage is required".into()
        );
    }
    Ok(a)
}

fn main() {
    if let Err(e) = parse_args().and_then(run) {
        eprintln!("bzimage-vmm: {e}");
        std::process::exit(1);
    }
}

/// Copy the protected-mode kernel to KERNEL_START. linux-loader
/// checks the "HdrS" magic number at offset 0x202 and returns
/// the setup header from offset 0x1f1 of the file.
fn load_bzimage(
    mem: &GuestMemoryMmap,
    path: &str,
) -> Result<(u64, setup_header, u64), String> {
    let mut file =
        std::fs::File::open(path).map_err(ctx("kernel"))?;
    let size = file.metadata().map_err(ctx("kernel"))?.len();
    let start = Some(GuestAddress(KERNEL_START));
    let himem = Some(GuestAddress(layout::HIMEM_START));
    let k = BzImage::load(mem, start, &mut file, himem)
        .map_err(ctx("bzImage load (need a bzImage)"))?;
    let hdr = k.setup_header.ok_or("no setup header")?;
    let xloadflags = hdr.xloadflags;
    if xloadflags & XLF_KERNEL_64 == 0 {
        return Err("the kernel has no 64-bit entry point".into());
    }
    Ok((k.kernel_load.raw_value(), hdr, size))
}

/// Fill in the zero page and write it at ZERO_PAGE.
fn write_zero_page(
    mem: &GuestMemoryMmap,
    hdr: setup_header,
    regions: &[(u64, u64)],
    initrd: Option<(u64, u64)>,
    cmdline_size: usize,
) -> Result<(), String> {
    let mut zp = boot_params::default();
    // The kernel file's fields: the setup header from 0x1f1.
    zp.hdr = hdr;
    // The loader's fields. 0xff: a loader with no assigned ID.
    zp.hdr.type_of_loader = 0xff;
    zp.hdr.cmd_line_ptr = layout::CMDLINE as u32;
    zp.hdr.cmdline_size = cmdline_size as u32;
    if let Some((addr, size)) = initrd {
        zp.hdr.ramdisk_image = addr as u32;
        zp.hdr.ramdisk_size = size as u32;
    }
    // The memory map: RAM below the EBDA, low RAM from 1 MiB,
    // and each region above the MMIO hole.
    let low_end = regions[0].1;
    let mut map = vec![
        (0, layout::EBDA_START),
        (layout::HIMEM_START, low_end - layout::HIMEM_START),
    ];
    map.extend_from_slice(&regions[1..]);
    for (i, &(addr, size)) in map.iter().enumerate() {
        zp.e820_table[i] = boot_e820_entry {
            addr,
            size,
            r#type: E820_RAM,
        };
    }
    zp.e820_entries = map.len() as u8;
    let params = BootParams::new(&zp, GuestAddress(ZERO_PAGE));
    LinuxBootConfigurator::write_bootparams(&params, mem)
        .map_err(ctx("zero page"))
}

/// Page tables that map the first 1 GiB of guest memory to
/// itself, with 2 MiB pages.
fn write_page_tables(
    mem: &GuestMemoryMmap,
) -> Result<(), String> {
    // 0x3: present and writable. PML4[0] -> PDPT[0] -> PD.
    mem.write_obj(PDPT | 0x3, GuestAddress(PML4))
        .map_err(ctx("PML4"))?;
    mem.write_obj(PD | 0x3, GuestAddress(PDPT))
        .map_err(ctx("PDPT"))?;
    // 0x83: present, writable, and a 2 MiB page (bit 7).
    for i in 0..512u64 {
        mem.write_obj((i << 21) | 0x83, GuestAddress(PD + 8 * i))
            .map_err(ctx("page directory"))?;
    }
    Ok(())
}

/// The registers that the 64-bit entry point requires: long
/// mode with paging on, flat segments at the selectors 0x10
/// (__BOOT_CS) and 0x18 (__BOOT_DS), interrupts off, and the
/// zero page's address in %rsi.
fn long_mode_registers(
    mem: &GuestMemoryMmap,
    load: u64,
    sregs: &mut kvm_sregs,
) -> Result<kvm_regs, String> {
    let gdt = [
        gdt_entry(0, 0, 0),            // 0x00: null
        gdt_entry(0, 0, 0),            // 0x08: unused
        gdt_entry(0xa09b, 0, 0xfffff), // 0x10: 64-bit code
        gdt_entry(0xc093, 0, 0xfffff), // 0x18: data, 4 GiB
        gdt_entry(0x008b, 0, 0x67),    // 0x20: TSS, 104 B
    ];
    for (i, e) in gdt.iter().enumerate() {
        let at = GuestAddress(layout::GDT + 8 * i as u64);
        mem.write_obj(*e, at).map_err(ctx("GDT"))?;
    }
    sregs.gdt.base = layout::GDT;
    sregs.gdt.limit = (gdt.len() * 8 - 1) as u16;
    sregs.idt.base = 0;
    sregs.idt.limit = 0;
    sregs.cs = segment(gdt[2], 0x10);
    let data = segment(gdt[3], 0x18);
    sregs.ds = data;
    sregs.es = data;
    sregs.fs = data;
    sregs.gs = data;
    sregs.ss = data;
    sregs.tr = segment(gdt[4], 0x20);
    sregs.cr3 = PML4;
    sregs.cr4 = 0x20; // PAE
    sregs.cr0 = 0x1 | 0x10 | 0x8000_0000; // PE, ET and PG
    sregs.efer = 0x100 | 0x400; // LME and LMA: long mode
    Ok(kvm_regs {
        rip: load + ENTRY_64,
        rsi: ZERO_PAGE,
        rsp: BOOT_STACK,
        rflags: 0x2, // bit 1 is always 1; IF (bit 9) is 0
        ..Default::default()
    })
}

fn run(args: Args) -> Result<(), String> {
    let t0 = Instant::now();

    // The VM, with the interrupt controllers and timer in KVM.
    let kvm = Kvm::new().map_err(ctx("open /dev/kvm"))?;
    let vm = kvm.create_vm().map_err(ctx("KVM_CREATE_VM"))?;
    vm.set_tss_address(layout::KVM_TSS as usize)
        .map_err(ctx("KVM_SET_TSS_ADDR"))?;
    vm.create_irq_chip().map_err(ctx("KVM_CREATE_IRQCHIP"))?;
    let pit = kvm_pit_config {
        flags: KVM_PIT_SPEAKER_DUMMY,
        ..Default::default()
    };
    vm.create_pit2(pit).map_err(ctx("KVM_CREATE_PIT2"))?;

    // Guest memory, with the MMIO hole, as in rvmm.
    let regions = layout::ram_regions(args.mem_mib << 20);
    let ranges: Vec<(GuestAddress, usize)> = regions
        .iter()
        .map(|&(start, len)| (GuestAddress(start), len as usize))
        .collect();
    let mem = GuestMemoryMmap::<()>::from_ranges(&ranges)
        .map_err(ctx("guest memory"))?;
    for (slot, region) in mem.iter().enumerate() {
        let start = region.start_addr();
        let host = mem
            .get_host_address(start)
            .map_err(ctx("host address"))?;
        let r = kvm_userspace_memory_region {
            slot: slot as u32,
            guest_phys_addr: start.raw_value(),
            memory_size: region.len(),
            userspace_addr: host as u64,
            flags: 0,
        };
        // SAFETY: `mem` owns the mapping and outlives the VM.
        unsafe { vm.set_user_memory_region(r) }
            .map_err(ctx("KVM_SET_USER_MEMORY_REGION"))?;
    }

    // Be the bootloader: the bzImage, the initrd, the command
    // line, the zero page and the page tables.
    let (load, hdr, size) = load_bzimage(&mem, &args.kernel)?;
    // The setup header's initrd_addr_max is the highest address
    // that the initrd may occupy (0x7fff_ffff, 2 GiB, for Linux
    // 7.4), so the initrd ends at that address + 1 or at the end
    // of low RAM, whichever is lower.
    let initrd_end =
        regions[0].1.min(u64::from(hdr.initrd_addr_max) + 1);
    let initrd = match &args.initrd {
        Some(p) => Some(boot::load_initrd(&mem, p, initrd_end)?),
        None => None,
    };
    let mut cmdline = CMDLINE.to_string();
    if !args.cmdline_extra.is_empty() {
        cmdline.push(' ');
        cmdline.push_str(&args.cmdline_extra);
    }
    boot::write_cmdline(&mem, &cmdline)?;
    write_zero_page(
        &mem,
        hdr,
        &regions,
        initrd,
        cmdline.len() + 1,
    )?;
    write_page_tables(&mem)?;

    // The vCPU: CPUID first, then the long-mode registers.
    let mut vcpu =
        vm.create_vcpu(0).map_err(ctx("KVM_CREATE_VCPU"))?;
    let mut cpuid = kvm
        .get_supported_cpuid(KVM_MAX_CPUID_ENTRIES)
        .map_err(ctx("KVM_GET_SUPPORTED_CPUID"))?;
    boot::fix_cpuid(&mut cpuid);
    vcpu.set_cpuid2(&cpuid).map_err(ctx("KVM_SET_CPUID2"))?;
    let mut sregs =
        vcpu.get_sregs().map_err(ctx("KVM_GET_SREGS"))?;
    let regs = long_mode_registers(&mem, load, &mut sregs)?;
    vcpu.set_sregs(&sregs).map_err(ctx("KVM_SET_SREGS"))?;
    vcpu.set_regs(&regs).map_err(ctx("KVM_SET_REGS"))?;
    vcpu.set_fpu(&boot::fpu()).map_err(ctx("KVM_SET_FPU"))?;
    let t_first = Instant::now();

    // The serial console (its interrupt is an irqfd) and the
    // i8042, whose reset line stops the VM.
    let irq =
        EventFd::new(EFD_NONBLOCK).map_err(ctx("eventfd"))?;
    vm.register_irqfd(&irq, COM1_IRQ)
        .map_err(ctx("KVM_IRQFD"))?;
    let console = Console {
        t0,
        line: Vec::new(),
        first_byte: None,
        marks: Vec::new(),
        bytes: 0,
    };
    let mut uart = Serial::new(EventFdTrigger(irq), console);
    let reset =
        EventFd::new(EFD_NONBLOCK).map_err(ctx("eventfd"))?;
    let reset2 = reset.try_clone().map_err(ctx("eventfd"))?;
    let mut i8042 = I8042Device::new(EventFdTrigger(reset2));

    // Copy the packed fields before printing them.
    let (version, xlf) = (hdr.version, hdr.xloadflags);
    let (pref, init) = (hdr.pref_address, hdr.init_size);
    eprintln!(
        "[bzimage-vmm] bzImage {size} B: protocol {version:#x}, \
         xloadflags {xlf:#x}, pref_address {pref:#x}, \
         init_size {} MiB",
        init >> 20
    );
    eprintln!(
        "[bzimage-vmm] kernel at {load:#x}, 64-bit entry \
         {:#x}, zero page {ZERO_PAGE:#x}, {} MiB RAM",
        load + ENTRY_64,
        args.mem_mib
    );

    // The run loop: the serial port, the i8042, and 0x00 for
    // every port with no device.
    let (mut io_in, mut io_out) = (0u64, 0u64);
    let stop = loop {
        match vcpu.run().map_err(ctx("KVM_RUN"))? {
            VcpuExit::IoOut(port, data) => {
                io_out += 1;
                match port {
                    COM1..=0x3ff => {
                        let off = (port - COM1) as u8;
                        uart.write(off, data[0])
                            .map_err(|e| format!("{e:?}"))?;
                    }
                    I8042_DATA | I8042_CMD => {
                        let off = (port - I8042_DATA) as u8;
                        let _ = i8042.write(off, data[0]);
                    }
                    _ => {} // no device: drop the write
                }
            }
            VcpuExit::IoIn(port, data) => {
                io_in += 1;
                match port {
                    COM1..=0x3ff => {
                        let off = (port - COM1) as u8;
                        data[0] = uart.read(off);
                    }
                    I8042_DATA | I8042_CMD => {
                        let off = (port - I8042_DATA) as u8;
                        data[0] = i8042.read(off);
                    }
                    _ => data.fill(0x00), // no device
                }
            }
            VcpuExit::MmioRead(_, data) => data.fill(0xff),
            VcpuExit::MmioWrite(..) => {}
            VcpuExit::Shutdown => break "triple fault",
            other => {
                eprintln!(
                    "[bzimage-vmm] unexpected exit {other:?}"
                )
            }
        }
        if reset.read().is_ok() {
            break "guest reset via i8042 (reboot=k)";
        }
    };
    let t_end = Instant::now();

    // The report, on stderr so stdout is only the console.
    let con = uart.writer();
    eprintln!("\n[bzimage-vmm] stopped: {stop}");
    eprintln!("[bzimage-vmm] timeline (ms since process start):");
    eprintln!(
        "    {:8.1}  first guest instruction",
        ms(t0, t_first)
    );
    if let Some(t) = con.first_byte {
        eprintln!("    {t:8.1}  first console byte");
    }
    for (t, l) in &con.marks {
        let l: String = l.chars().take(60).collect();
        eprintln!("    {t:8.1}  {l}");
    }
    eprintln!("    {:8.1}  VM stopped", ms(t0, t_end));
    eprintln!(
        "[bzimage-vmm] exits to user space: io_in {io_in}, \
         io_out {io_out}"
    );
    eprintln!("[bzimage-vmm] console bytes: {}", con.bytes);
    Ok(())
}
