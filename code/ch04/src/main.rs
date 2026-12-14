//! vmm4: chapter 3's VMM plus a virtio-blk disk, a virtio-net
//! card, a virtio-rng device and a virtio-balloon device on the
//! virtio-mmio transport.
//!
//! Usage:
//!   vmm4 --kernel vmlinux [--initrd initramfs.cpio]
//!        [--mem MiB] [--disk disk.img [--ro]] [--tap tap0]
//!        [--pci] [--rng] [--balloon plain|deflate-on-oom|report]
//!        [--no-ioeventfd] [--cmdline-extra "..."]

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use ch04::{
    balloon, blk, kvmstats, machine, net, pci, rng, tap, virtio,
};
use kvm_bindings::{
    kvm_irq_routing_entry, KvmIrqRouting,
    KVM_IRQ_ROUTING_IRQCHIP, KVM_IRQ_ROUTING_MSI,
};
use kvm_ioctls::{IoEventAddress, NoDatamatch, VcpuExit, VmFd};
use virtio::MmioTransport;
use vm_superio::{I8042Device, Serial, Trigger};
use vmm_sys_util::eventfd::{EventFd, EFD_NONBLOCK};

const COM1: u16 = 0x3f8;
const COM1_IRQ: u32 = 4;
const I8042_DATA: u16 = 0x60;
const I8042_CMD: u16 = 0x64;

/// The first virtio device's registers, in the MMIO hole.
/// Each further device sits 4 KiB higher, one IRQ higher.
const VIRTIO_BASE: u64 = 0xd000_0000;
const VIRTIO_IRQ: u32 = 5;

/// A locally administered MAC address (bit 1 of byte 0 set).
const GUEST_MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x01];
/// The balloon demo's control lines. A real host sets the
/// balloon target through its VMM's API; in the demo, the guest
/// program plays that part by printing lines that start with
/// this prefix on the serial console, which vmm4 reads anyway:
///   @vmm4 balloon N   set num_pages to N (4 KiB pages)
///   @vmm4 actual?     vmm4 answers "@vmm4 actual N" on the
///                     guest's serial input
///   @vmm4 moment N    vmm4 prints the host RAM behind guest
///                     memory, labelled with moment N
const CTL_PREFIX: &str = "@vmm4 ";

struct EventFdTrigger(EventFd);
impl Trigger for EventFdTrigger {
    type E = io::Error;
    fn trigger(&self) -> io::Result<()> {
        self.0.write(1)
    }
}

struct Args {
    kernel: String,
    initrd: Option<String>,
    mem_mib: u64,
    disk: Option<String>,
    read_only: bool,
    tap: Option<String>,
    rng: bool,
    /// Put the disk on virtio-pci instead of virtio-mmio.
    pci: bool,
    /// The balloon's optional features, if --balloon is given.
    balloon: Option<u64>,
    ioeventfd: bool,
    cmdline_extra: String,
}

fn parse_args() -> Args {
    let mut a = Args {
        kernel: String::new(),
        initrd: None,
        mem_mib: 256,
        disk: None,
        read_only: false,
        tap: None,
        rng: false,
        pci: false,
        balloon: None,
        ioeventfd: true,
        cmdline_extra: String::new(),
    };
    let mut it = std::env::args().skip(1);
    while let Some(k) = it.next() {
        let mut val = || it.next().expect("missing value");
        match k.as_str() {
            "--kernel" => a.kernel = val(),
            "--initrd" => a.initrd = Some(val()),
            "--mem" => a.mem_mib = val().parse().expect("MiB"),
            "--disk" => a.disk = Some(val()),
            "--ro" => a.read_only = true,
            "--tap" => a.tap = Some(val()),
            "--rng" => a.rng = true,
            "--pci" => a.pci = true,
            "--balloon" => {
                a.balloon = Some(match val().as_str() {
                    "plain" => 0,
                    "deflate-on-oom" => balloon::F_DEFLATE_ON_OOM,
                    "report" => balloon::F_REPORTING,
                    m => panic!(
                        "--balloon {m}: want plain, \
                         deflate-on-oom or report"
                    ),
                })
            }
            "--no-ioeventfd" => a.ioeventfd = false,
            "--cmdline-extra" => a.cmdline_extra = val(),
            _ => panic!("unknown argument {k}"),
        }
    }
    assert!(!a.kernel.is_empty(), "--kernel is required");
    a
}

/// The MMIO bus: which register window belongs to which device.
struct Bus {
    devices: Vec<(u64, MmioTransport)>,
}

impl Bus {
    fn find(
        &mut self,
        addr: u64,
    ) -> Option<(u64, &mut MmioTransport)> {
        self.devices.iter_mut().find_map(|(base, d)| {
            let off = addr.checked_sub(*base)?;
            (off < virtio::MMIO_SIZE).then_some((off, d))
        })
    }
}

/// Where device `n` lives, and the command-line entry that
/// tells the guest: size@base:irq.
fn slot(n: u64) -> (u64, u32, String) {
    let base = VIRTIO_BASE + n * virtio::MMIO_SIZE;
    let gsi = VIRTIO_IRQ + n as u32;
    let arg = format!(" virtio_mmio.device=4K@{base:#x}:{gsi}");
    (base, gsi, arg)
}

/// Wire one device to KVM and put it on the bus.
fn attach(
    vm: &VmFd,
    bus: &mut Bus,
    dev: MmioTransport,
    irq: &EventFd,
    ioeventfd: bool,
) -> Result<(), String> {
    // The next free slot: device n gets the register window at
    // 0xd0000000 + n * 4 KiB and interrupt line 5 + n.
    let (base, gsi, _) = slot(bus.devices.len() as u64);
    // irqfd: a write to `irq` raises line `gsi` in the guest.
    // The device thread holds a copy of `irq` (signal_used).
    vm.register_irqfd(irq, gsi)
        .map_err(|e| format!("KVM_IRQFD: {e}"))?;
    // ioeventfd: a 4-byte write of value `i` to QueueNotify
    // signals queue i's eventfd inside KVM.
    if ioeventfd {
        let notify = base + virtio::QUEUE_NOTIFY;
        // One registration per virtqueue, all on the same address;
        // the datamatch `i` picks the queue.
        for i in 0..dev.num_queues() {
            let addr = IoEventAddress::Mmio(notify);
            vm.register_ioevent(dev.kick_fd(i), &addr, i as u32)
                .map_err(|e| format!("KVM_IOEVENTFD: {e}"))?;
        }
    }
    // From now on, the run loop sends this window's register
    // accesses to `dev`.
    bus.devices.push((base, dev));
    Ok(())
}

fn main() {
    if let Err(e) = run(parse_args()) {
        eprintln!("vmm4: {e}");
        std::process::exit(1);
    }
}

fn run(args: Args) -> Result<(), String> {
    let mut cmdline = String::from(
        "console=ttyS0 reboot=k panic=-1 acpi=off \
         i8042.noaux i8042.nomux i8042.dumbkbd",
    );
    // Without --pci there is no PCI bus: tell the guest not to
    // look for one.
    if !args.pci {
        cmdline.push_str(" pci=off");
    }
    // The device list must be on the command line before the
    // kernel is loaded, so open the backends first.
    let disk = match &args.disk {
        Some(p) => Some(
            OpenOptions::new()
                .read(true)
                .write(!args.read_only)
                .open(p)
                .map_err(|e| format!("{p}: {e}"))?,
        ),
        None => None,
    };
    let tap = match &args.tap {
        Some(name) => Some(
            tap::Tap::open(name)
                .map_err(|e| format!("tap {name}: {e}"))?,
        ),
        None => None,
    };
    // One entry per device, in the order `attach` adds them.
    let count = (disk.is_some() && !args.pci) as u64
        + tap.is_some() as u64
        + args.rng as u64
        + args.balloon.is_some() as u64;
    for n in 0..count {
        cmdline.push_str(&slot(n).2);
    }
    let full = format!("{cmdline} {}", args.cmdline_extra);
    let m = machine::build(&machine::Config {
        kernel: &args.kernel,
        initrd: args.initrd.as_deref(),
        mem_mib: args.mem_mib,
        cmdline: full.trim_end(),
    })?;
    let (vm, mut vcpu, mem) = (m.vm, m.vcpu, m.mem);
    eprintln!("[vmm4] cmdline: {}", m.cmdline);

    // Serial port and reset line, as in chapter 3.
    let serial_irq =
        EventFd::new(EFD_NONBLOCK).map_err(|e| e.to_string())?;
    // KVM's routing table, explicitly (see set_routing).
    set_routing(&vm, None)?;
    vm.register_irqfd(&serial_irq, COM1_IRQ)
        .map_err(|e| format!("KVM_IRQFD serial: {e}"))?;
    // The serial port is shared with the thread that feeds it
    // what you type, as in chapter 3's rvmm.
    let serial = Arc::new(Mutex::new(Serial::new(
        EventFdTrigger(serial_irq),
        io::stdout(),
    )));
    spawn_stdin_reader(serial.clone());
    let reset =
        EventFd::new(EFD_NONBLOCK).map_err(|e| e.to_string())?;
    let reset2 = reset.try_clone().map_err(|e| e.to_string())?;
    let mut i8042 = I8042Device::new(EventFdTrigger(reset2));

    // The virtio devices, in the order of the command line.
    let mut bus = Bus {
        devices: Vec::new(),
    };
    let new_irq =
        || EventFd::new(EFD_NONBLOCK).map_err(|e| e.to_string());
    let mut pci_bus = None;
    if let (Some(file), true) = (&disk, args.pci) {
        let file = file.try_clone().map_err(|e| e.to_string())?;
        let dev = blk::Block::new(file, args.read_only)
            .map_err(|e| e.to_string())?;
        let irq = new_irq()?;
        let t = pci::PciTransport::new(
            Box::new(dev),
            mem.clone(),
            irq.try_clone().map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        // The irqfd raises GSI 24, which set_routing points at
        // the MSI that the driver programs.
        vm.register_irqfd(&irq, pci::MSI_GSI)
            .map_err(|e| format!("KVM_IRQFD: {e}"))?;
        // Each queue has its own doorbell, so the ioeventfd
        // needs no datamatch.
        if args.ioeventfd {
            for i in 0..t.num_queues() {
                let a = IoEventAddress::Mmio(pci::notify_addr(i));
                vm.register_ioevent(
                    t.kick_fd(i),
                    &a,
                    NoDatamatch,
                )
                .map_err(|e| format!("KVM_IOEVENTFD: {e}"))?;
            }
        }
        pci_bus = Some(pci::PciBus::new(t));
    }
    if let (Some(file), false) = (disk, args.pci) {
        let dev = blk::Block::new(file, args.read_only)
            .map_err(|e| e.to_string())?;
        let irq = new_irq()?;
        let t = MmioTransport::new(
            Box::new(dev),
            mem.clone(),
            irq.try_clone().map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        attach(&vm, &mut bus, t, &irq, args.ioeventfd)?;
    }
    if let Some(tap) = tap {
        let dev = net::Net::new(tap, GUEST_MAC);
        let irq = new_irq()?;
        let t = MmioTransport::new(
            Box::new(dev),
            mem.clone(),
            irq.try_clone().map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        attach(&vm, &mut bus, t, &irq, args.ioeventfd)?;
    }
    let rng_stats = Arc::new(rng::Stats::default());
    if args.rng {
        let dev = rng::Rng::new(rng_stats.clone())
            .map_err(|e| format!("/dev/urandom: {e}"))?;
        let irq = new_irq()?;
        let t = MmioTransport::new(
            Box::new(dev),
            mem.clone(),
            irq.try_clone().map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        attach(&vm, &mut bus, t, &irq, args.ioeventfd)?;
    }

    let balloon_shared = Arc::new(balloon::Shared::default());
    let mut balloon_irq = None;
    if let Some(extra) = args.balloon {
        let dev = balloon::Balloon::new(
            extra,
            balloon_shared.clone(),
            mem.clone(),
        );
        let irq = new_irq()?;
        let t = MmioTransport::new(
            Box::new(dev),
            mem.clone(),
            irq.try_clone().map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        balloon_irq = Some(t.irq());
        attach(&vm, &mut bus, t, &irq, args.ioeventfd)?;
    }

    // The run loop. Only exits that KVM could not handle
    // itself arrive here; each is counted by kind.
    let mut exits: BTreeMap<&str, u64> = BTreeMap::new();
    let mut line: Vec<u8> = Vec::new();
    let stats = kvmstats::Stats::open(&vcpu)
        .map_err(|e| format!("KVM_GET_STATS_FD: {e}"))?;
    let mut stats_begin = None;
    let mut msi = None;
    let reason = loop {
        let exit =
            vcpu.run().map_err(|e| format!("KVM_RUN: {e}"))?;
        match exit {
            VcpuExit::IoOut(port, data) => {
                *exits.entry("io_out").or_default() += 1;
                match port {
                    COM1..=0x3ff => {
                        let off = (port - COM1) as u8;
                        let _ = serial
                            .lock()
                            .unwrap()
                            .write(off, data[0]);
                        // Offset 0 is the transmit register: one
                        // byte of console output. Collect lines
                        // for the balloon demo's control lines.
                        if off == 0 {
                            if data[0] != b'\n' {
                                line.push(data[0]);
                            } else {
                                let l = String::from_utf8_lossy(
                                    &line,
                                );
                                stats_line(
                                    &l,
                                    &stats,
                                    &mut stats_begin,
                                );
                                if args.balloon.is_some() {
                                    control(
                                        &l,
                                        &balloon_shared,
                                        balloon_irq.as_deref(),
                                        &serial,
                                        &mem,
                                    );
                                }
                                line.clear();
                            }
                        }
                    }
                    I8042_DATA | I8042_CMD => {
                        let off = (port - I8042_DATA) as u8;
                        let _ = i8042.write(off, data[0]);
                    }
                    0xcf8..=0xcff => {
                        if let Some(b) = pci_bus.as_mut() {
                            b.io_write(port, data);
                            update_msi(&vm, &b.dev, &mut msi)?;
                        }
                    }
                    _ => {}
                }
            }
            VcpuExit::IoIn(port, data) => {
                *exits.entry("io_in").or_default() += 1;
                data.fill(0);
                match port {
                    COM1..=0x3ff => {
                        data[0] = serial
                            .lock()
                            .unwrap()
                            .read((port - COM1) as u8)
                    }
                    I8042_DATA | I8042_CMD => {
                        let off = (port - I8042_DATA) as u8;
                        data[0] = i8042.read(off)
                    }
                    0xcf8..=0xcff => {
                        if let Some(b) = pci_bus.as_mut() {
                            b.io_read(port, data);
                        } else {
                            data.fill(0xff);
                        }
                    }
                    _ => {}
                }
            }
            VcpuExit::MmioRead(addr, data) => {
                *exits.entry("mmio_read").or_default() += 1;
                if let Some((b, off)) = in_bar(&mut pci_bus, addr)
                {
                    b.dev.bar_read(off, data);
                    continue;
                }
                match bus.find(addr) {
                    Some((off, dev)) => dev.read(off, data),
                    None => data.fill(0xff),
                }
            }
            VcpuExit::MmioWrite(addr, data) => {
                *exits.entry("mmio_write").or_default() += 1;
                if let Some((b, off)) = in_bar(&mut pci_bus, addr)
                {
                    b.dev.bar_write(off, data);
                    update_msi(&vm, &b.dev, &mut msi)?;
                    continue;
                }
                if let Some((off, dev)) = bus.find(addr) {
                    dev.write(off, data);
                }
            }
            VcpuExit::Shutdown => break "triple fault",
            VcpuExit::Hlt => break "HLT",
            other => {
                eprintln!("[vmm4] unexpected exit {other:?}");
                *exits.entry("other").or_default() += 1;
            }
        }
        if reset.read().is_ok() {
            break "guest reset (reboot=k)";
        }
    };
    let _ = io::stdout().flush();
    eprintln!("\n[vmm4] stopped: {reason}");
    eprintln!("[vmm4] exits to user space: {exits:?}");
    if let Some(b) = &pci_bus {
        eprintln!(
            "[vmm4] virtio-pci at 00:01.0: status {:#x}, \
             features {:#x}",
            b.dev.status(),
            b.dev.driver_features()
        );
    }
    for (base, d) in &bus.devices {
        eprintln!(
            "[vmm4] virtio-mmio at {base:#x}: status {:#x}, \
             features {:#x}",
            d.status(),
            d.driver_features()
        );
    }
    if args.balloon.is_some() {
        let s = &balloon_shared;
        eprintln!(
            "[vmm4] virtio-balloon: {} pages inflated, {} deflated, \
             {} MiB reported",
            s.inflated.load(Ordering::Relaxed),
            s.deflated.load(Ordering::Relaxed),
            s.reported_bytes.load(Ordering::Relaxed) >> 20
        );
    }
    if args.rng {
        eprintln!(
            "[vmm4] virtio-rng: {} requests, {} bytes",
            rng_stats.requests.load(Ordering::Relaxed),
            rng_stats.bytes.load(Ordering::Relaxed)
        );
    }
    Ok(())
}

/// The PCI device and the offset in its BAR 0, if `addr` is
/// inside BAR 0.
fn in_bar(
    pci: &mut Option<pci::PciBus>,
    addr: u64,
) -> Option<(&mut pci::PciBus, u64)> {
    let b = pci.as_mut()?;
    let off = addr.checked_sub(b.dev.bar0())?;
    (off < pci::BAR0_SIZE).then_some((b, off))
}

/// If the driver has changed the MSI that the device's irqfd
/// should deliver, tell KVM.
fn update_msi(
    vm: &VmFd,
    dev: &pci::PciTransport,
    cur: &mut Option<(u32, u32, u32)>,
) -> Result<(), String> {
    let m = dev.msi();
    if m != *cur {
        set_routing(vm, m)?;
        *cur = m;
    }
    Ok(())
}

/// KVM_SET_GSI_ROUTING replaces KVM's whole table of where
/// each GSI goes, so it repeats KVM's default entries (GSIs 0
/// to 15 to the two PICs and the I/O APIC, 16 to 23 to the I/O
/// APIC) and adds GSI 24 as an MSI: a write of `data` to
/// `address`, which KVM delivers to the vCPU's local APIC.
fn set_routing(
    vm: &VmFd,
    msi: Option<(u32, u32, u32)>,
) -> Result<(), String> {
    let mut r =
        KvmIrqRouting::new(0).map_err(|e| e.to_string())?;
    let mut add = |e: kvm_irq_routing_entry| r.push(e).unwrap();
    let chip = |gsi: u32, chip: u32, pin: u32| {
        let mut e = kvm_irq_routing_entry {
            gsi,
            type_: KVM_IRQ_ROUTING_IRQCHIP,
            ..Default::default()
        };
        e.u.irqchip.irqchip = chip;
        e.u.irqchip.pin = pin;
        e
    };
    for gsi in 0..24 {
        if gsi < 16 {
            // chip 0: the master PIC, 1: the slave PIC
            add(chip(gsi, gsi / 8, gsi % 8));
        }
        add(chip(gsi, 2, gsi)); // chip 2: the I/O APIC
    }
    if let Some((lo, hi, data)) = msi {
        let mut e = kvm_irq_routing_entry {
            gsi: pci::MSI_GSI,
            type_: KVM_IRQ_ROUTING_MSI,
            ..Default::default()
        };
        e.u.msi.address_lo = lo;
        e.u.msi.address_hi = hi;
        e.u.msi.data = data;
        add(e);
    }
    vm.set_gsi_routing(&r)
        .map_err(|e| format!("KVM_SET_GSI_ROUTING: {e}"))
}

/// "@vmm4 stats begin" and "@vmm4 stats end" on the console:
/// print how much each of KVM's counters for the vCPU grew in
/// between (counters that grew by fewer than 100 are left out).
fn stats_line(
    line: &str,
    stats: &kvmstats::Stats,
    begin: &mut Option<BTreeMap<String, u64>>,
) {
    if line.contains("@vmm4 stats begin") {
        *begin = Some(stats.read());
    } else if line.contains("@vmm4 stats end") {
        let Some(b) = begin.take() else { return };
        for (k, v) in stats.read() {
            let d = v.wrapping_sub(*b.get(&k).unwrap_or(&0));
            if d >= 100 && !k.ends_with("_ns") {
                eprintln!("[vmm4] kvm {k}: {d}");
            }
        }
    }
}

/// Act on one console line from the guest, if it is one of the
/// balloon demo's control lines (see CTL_PREFIX).
fn control(
    line: &str,
    shared: &balloon::Shared,
    irq: Option<&virtio::Interrupt>,
    serial: &SharedSerial,
    mem: &vm_memory::GuestMemoryMmap,
) {
    // Search, not match at the start: a byte written to offset 0
    // while the guest sets the baud rate (divisor 12) is not
    // console output, but it lands in the line too.
    let Some(at) = line.find(CTL_PREFIX) else {
        return;
    };
    let cmd = line[at + CTL_PREFIX.len()..].trim_end();
    let mut w = cmd.split_whitespace();
    match (w.next(), w.next().and_then(|v| v.parse::<u32>().ok()))
    {
        (Some("balloon"), Some(n)) => {
            // New target: set num_pages, then tell the driver
            // that the configuration space changed.
            shared.num_pages.store(n, Ordering::Release);
            eprintln!(
                "[vmm4] balloon: num_pages = {n} ({} MiB), \
                 config interrupt",
                (n as u64 * 4096) >> 20
            );
            if let Some(irq) = irq {
                irq.signal_config();
            }
        }
        (Some("actual?"), _) => {
            let a = shared.actual.load(Ordering::Acquire);
            let reply = format!("{CTL_PREFIX}actual {a}\n");
            let _ = serial
                .lock()
                .unwrap()
                .enqueue_raw_bytes(reply.as_bytes());
        }
        (Some("moment"), Some(n)) => eprintln!(
            "[vmm4] moment {n}: host RAM behind guest memory: \
             {} MiB",
            balloon::resident_mib(mem)
        ),
        _ => {}
    }
}

/// The guest's serial port, shared between the run loop and the
/// stdin thread.
type SharedSerial = Arc<
    Mutex<
        Serial<
            EventFdTrigger,
            vm_superio::serial::NoEvents,
            io::Stdout,
        >,
    >,
>;

/// Feed what the user types into the UART's receive buffer.
/// enqueue_raw_bytes raises the receive interrupt, through the
/// irqfd, so the guest wakes even if its vCPU is halted.
fn spawn_stdin_reader(serial: SharedSerial) {
    std::thread::spawn(move || {
        let mut buf = [0u8; 64];
        loop {
            let n = match io::stdin().read(&mut buf) {
                Ok(0) | Err(_) => return, // no more input
                Ok(n) => n,
            };
            let _ = serial
                .lock()
                .unwrap()
                .enqueue_raw_bytes(&buf[..n]);
        }
    });
}
