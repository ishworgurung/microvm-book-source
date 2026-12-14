//! kick: one device's request loop, wired two ways and timed.
//!
//! The guest (guest/kick.asm, no operating system) sends N
//! requests, each a 4-byte write to a doorbell address outside
//! its RAM, and waits for the device's interrupts. The device
//! "works" for W microseconds on each request (a busy loop),
//! counts it as completed in memory that the guest can read, and
//! raises IRQ 5.
//!
//! * The run-loop path: no ioeventfd, so every kick is an MMIO
//!   write exit. The vCPU thread does the work itself while the
//!   guest waits, then raises the interrupt with the
//!   KVM_IRQ_LINE ioctl.
//! * The ioeventfd path: KVM signals an eventfd for each kick
//!   and resumes the guest at once. A device thread does the
//!   work and raises the interrupt through an irqfd.
//!
//! Four measurements:
//! 1. all N requests at once, each path;
//! 2. N/4 requests one at a time with no work (W = 0), which
//!    times the loop itself;
//! 3. the guest's time per kick alone, 200,000 kicks with and
//!    without an ioeventfd, and no device;
//! 4. the time from raising an interrupt to the end of the
//!    guest's handler, 20,000 times, with an irqfd and with
//!    KVM_IRQ_LINE, while the guest sleeps in `hlt`.
//!
//! Usage: kick [N] [W]   (defaults: N = 20000, W = 10 µs)

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use ch04::boot;
use kvm_bindings::kvm_userspace_memory_region;
use kvm_ioctls::{
    IoEventAddress, Kvm, NoDatamatch, VcpuExit, VcpuFd, VmFd,
};
use vm_memory::{
    Bytes, GuestAddress, GuestMemoryBackend, GuestMemoryMmap,
};
use vmm_sys_util::eventfd::{EventFd, EFD_NONBLOCK};

/// The guest's machine code, assembled from guest/kick.asm.
const GUEST: &[u8] = include_bytes!("../../guest/kick.bin");

// The addresses and numbers that guest/kick.asm also uses.
const MEM_SIZE: usize = 0x1_0000; // 64 KiB of guest RAM
const LOAD: u64 = 0x1000; // the guest's first instruction
const STACK_TOP: u64 = 0x8000;
const IRQS: u64 = 0x9000; // the mailbox: interrupts taken,
const DONE: u64 = 0x9004; //   requests completed,
const MODE: u64 = 0x9008; //   the mode (guest/kick.asm),
const COUNT: u64 = 0x900c; //  how many requests,
const QUIT: u64 = 0x9010; //   and, in mode 3, "stop".
const DOORBELL: u64 = 0xd_0000; // not RAM
const IRQ: u32 = 5;
// The guest writes to these ports at the moments that the VMM
// times. Each write is one exit: four per run, not per request.
const PORT_START: u16 = 0xe1;
const PORT_SENT: u16 = 0xe2;
const PORT_DONE: u16 = 0xe3;
const PORT_STOP: u16 = 0xf0;

// The guest's modes (MODE in guest/kick.asm).
const ALL_AT_ONCE: u32 = 0;
const ONE_AT_A_TIME: u32 = 1;
const KICKS_ONLY: u32 = 2;
const SLEEP: u32 = 3;

#[derive(Clone, Copy, PartialEq)]
enum Path {
    RunLoop,
    Ioeventfd,
}

/// What one run measured.
struct Result {
    /// From the first kick until the guest had sent them all.
    send_ms: f64,
    /// From the first kick until every request had completed.
    done_ms: f64,
    /// Kicks that stopped the guest and reached the run loop.
    mmio_exits: u64,
    /// Interrupts that the guest's handler took.
    irqs: u32,
}

/// The device's work on one request: keep a CPU busy for `us`
/// microseconds, as a device that takes that long would.
fn work(us: u64) {
    let end = Instant::now() + Duration::from_micros(us);
    while Instant::now() < end {
        std::hint::spin_loop();
    }
}

/// The device has finished request number `n`. It publishes
/// the count first, with release ordering, and only then
/// raises the interrupt, so the guest's handler sees it.
fn complete(mem: &GuestMemoryMmap, n: u32) {
    mem.store(n, GuestAddress(DONE), Ordering::Release)
        .expect("mailbox");
}

fn e<T: std::fmt::Display>(
    what: &'static str,
) -> impl Fn(T) -> String {
    move |err| format!("{what}: {err}")
}

/// A new VM with the guest loaded and told its mode and count,
/// and its vCPU ready to run the guest's first instruction.
fn new_vm(
    kvm: &Kvm,
    mode: u32,
    n: u32,
) -> std::result::Result<(VmFd, VcpuFd, GuestMemoryMmap), String>
{
    let vm: VmFd = kvm.create_vm().map_err(e("KVM_CREATE_VM"))?;
    // The PIC and the I/O APIC inside KVM: the guest programs
    // the PIC, and both paths raise IRQ 5 on it.
    vm.create_irq_chip().map_err(e("KVM_CREATE_IRQCHIP"))?;
    let mem = GuestMemoryMmap::<()>::from_ranges(&[(
        GuestAddress(0),
        MEM_SIZE,
    )])
    .map_err(e("guest memory"))?;
    let host = mem
        .get_host_address(GuestAddress(0))
        .map_err(e("guest memory"))?;
    let slot = kvm_userspace_memory_region {
        slot: 0,
        guest_phys_addr: 0,
        memory_size: MEM_SIZE as u64,
        userspace_addr: host as u64,
        flags: 0,
    };
    // SAFETY: `mem` owns the mapping and outlives the VM.
    unsafe { vm.set_user_memory_region(slot) }
        .map_err(e("KVM_SET_USER_MEMORY_REGION"))?;
    mem.write_slice(GUEST, GuestAddress(LOAD))
        .map_err(e("guest code"))?;
    mem.write_obj(mode, GuestAddress(MODE))
        .map_err(e("mailbox"))?;
    mem.write_obj(n, GuestAddress(COUNT))
        .map_err(e("mailbox"))?;
    let vcpu = vm.create_vcpu(0).map_err(e("KVM_CREATE_VCPU"))?;
    // Flat 32-bit protected mode with paging off, as for the
    // PVH entry point; then the guest's own start and stack.
    let mut sregs =
        vcpu.get_sregs().map_err(e("KVM_GET_SREGS"))?;
    let mut regs = boot::pvh_registers(&mem, LOAD, &mut sregs)?;
    regs.rsp = STACK_TOP;
    regs.rbx = 0;
    vcpu.set_sregs(&sregs).map_err(e("KVM_SET_SREGS"))?;
    vcpu.set_regs(&regs).map_err(e("KVM_SET_REGS"))?;
    Ok((vm, vcpu, mem))
}

/// Run `vcpu` until the guest writes to PORT_STOP. Returns the
/// time of each marker the guest wrote (start, sent, done) and
/// the number of doorbell writes that reached the run loop.
/// `on_kick` is the device's work for each of those writes.
fn run_guest(
    vcpu: &mut VcpuFd,
    mut on_kick: impl FnMut() -> std::result::Result<(), String>,
) -> std::result::Result<([Option<Instant>; 3], u64), String> {
    let mut t = [None; 3];
    let mut mmio_exits = 0;
    loop {
        match vcpu.run() {
            Ok(VcpuExit::IoOut(port, _)) => match port {
                PORT_START => t[0] = Some(Instant::now()),
                PORT_SENT => t[1] = Some(Instant::now()),
                PORT_DONE => t[2] = Some(Instant::now()),
                PORT_STOP => return Ok((t, mmio_exits)),
                _ => {}
            },
            Ok(VcpuExit::MmioWrite(DOORBELL, _)) => {
                mmio_exits += 1;
                on_kick()?;
            }
            Ok(other) => {
                return Err(format!("unexpected exit {other:?}"))
            }
            Err(err) if err.errno() == libc::EINTR => {}
            Err(err) => return Err(format!("KVM_RUN: {err}")),
        }
    }
}

/// Measurements 1 and 2: send `n` requests through `path`.
fn requests(
    kvm: &Kvm,
    path: Path,
    mode: u32,
    n: u32,
    work_us: u64,
) -> std::result::Result<Result, String> {
    let (vm, mut vcpu, mem) = new_vm(kvm, mode, n)?;

    // The ioeventfd path: KVM signals `kick` for every 4-byte
    // write to DOORBELL, and a write to `irq` raises IRQ 5.
    let stop = Arc::new(AtomicBool::new(false));
    let mut device = None;
    let mut kick_fd = None;
    if path == Path::Ioeventfd {
        let kick = EventFd::new(0).map_err(e("eventfd"))?;
        let irq = EventFd::new(0).map_err(e("eventfd"))?;
        vm.register_ioevent(
            &kick,
            &IoEventAddress::Mmio(DOORBELL),
            NoDatamatch,
        )
        .map_err(e("KVM_IOEVENTFD"))?;
        vm.register_irqfd(&irq, IRQ).map_err(e("KVM_IRQFD"))?;
        kick_fd = Some(kick.try_clone().map_err(e("eventfd"))?);
        let (mem, stop) = (mem.clone(), stop.clone());
        device = Some(thread::spawn(move || {
            let mut done = 0;
            loop {
                // Sleep until the guest kicks. The read returns
                // the number of kicks since the last read.
                let Ok(kicks) = kick.read() else { return };
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                for _ in 0..kicks {
                    work(work_us);
                    done += 1;
                    complete(&mem, done);
                    let _ = irq.write(1);
                }
            }
        }));
    }

    // The run-loop path: the guest waits while this thread
    // does the device's work for each kick.
    let mut done = 0;
    let (t, mmio_exits) = run_guest(&mut vcpu, || {
        work(work_us);
        done += 1;
        complete(&mem, done);
        // A rising edge on the line raises the interrupt.
        vm.set_irq_line(IRQ, true).map_err(e("KVM_IRQ_LINE"))?;
        vm.set_irq_line(IRQ, false).map_err(e("KVM_IRQ_LINE"))
    })?;

    if let (Some(dev), Some(kick)) = (device, kick_fd) {
        stop.store(true, Ordering::Relaxed);
        let _ = kick.write(1); // wake the thread so it can stop
        let _ = dev.join();
    }
    let (t0, t_sent, t_done) = (
        t[0].ok_or("no start marker")?,
        t[1].ok_or("no sent marker")?,
        t[2].ok_or("no done marker")?,
    );
    let ms = |t: Instant| (t - t0).as_secs_f64() * 1e3;
    Ok(Result {
        send_ms: ms(t_sent),
        done_ms: ms(t_done),
        mmio_exits,
        irqs: mem
            .read_obj(GuestAddress(IRQS))
            .map_err(e("mailbox"))?,
    })
}

/// Measurement 3: the guest's time per kick, with nothing else
/// to do. With an ioeventfd, no thread reads the eventfd; its
/// counter shows that KVM saw every kick. Returns the time per
/// kick in ns, the kicks that reached the run loop, and the
/// eventfd's count.
fn kick_cost(
    kvm: &Kvm,
    ioeventfd: bool,
    n: u32,
) -> std::result::Result<(f64, u64, u64), String> {
    let (vm, mut vcpu, _mem) = new_vm(kvm, KICKS_ONLY, n)?;
    let kick =
        EventFd::new(EFD_NONBLOCK).map_err(e("eventfd"))?;
    if ioeventfd {
        vm.register_ioevent(
            &kick,
            &IoEventAddress::Mmio(DOORBELL),
            NoDatamatch,
        )
        .map_err(e("KVM_IOEVENTFD"))?;
    }
    let (t, mmio_exits) = run_guest(&mut vcpu, || Ok(()))?;
    let t0 = t[0].ok_or("no start marker")?;
    let t1 = t[1].ok_or("no sent marker")?;
    let ns = (t1 - t0).as_nanos() as f64 / n as f64;
    Ok((ns, mmio_exits, kick.read().unwrap_or(0)))
}

/// Measurement 4: while the guest sleeps in `hlt`, raise IRQ 5
/// `n` times, one at a time, and time each one until the
/// guest's handler has counted it. The vCPU runs on its own
/// thread, as it does in a VMM. Returns the latencies in µs,
/// sorted.
fn irq_latency(
    kvm: &Kvm,
    irqfd: bool,
    n: u32,
) -> std::result::Result<Vec<f64>, String> {
    let (vm, mut vcpu, mem) = new_vm(kvm, SLEEP, 0)?;
    let irq = EventFd::new(0).map_err(e("eventfd"))?;
    if irqfd {
        vm.register_irqfd(&irq, IRQ).map_err(e("KVM_IRQFD"))?;
    }
    let raise = || {
        if irqfd {
            irq.write(1).map_err(e("irqfd"))
        } else {
            vm.set_irq_line(IRQ, true)
                .map_err(e("KVM_IRQ_LINE"))?;
            vm.set_irq_line(IRQ, false).map_err(e("KVM_IRQ_LINE"))
        }
    };
    let irqs = |m: &GuestMemoryMmap| -> u32 {
        m.load(GuestAddress(IRQS), Ordering::Acquire)
            .expect("mailbox")
    };
    thread::scope(|s| {
        let vcpu_thread =
            s.spawn(|| run_guest(&mut vcpu, || Ok(())));
        // In mode 3 the guest sets DONE to 1 once its interrupt
        // handler is installed; from then on it sleeps in `hlt`.
        let done = |m: &GuestMemoryMmap| -> u32 {
            m.load(GuestAddress(DONE), Ordering::Acquire)
                .expect("mailbox")
        };
        while done(&mem) == 0 {
            if vcpu_thread.is_finished() {
                return Err("the guest stopped early".into());
            }
            std::hint::spin_loop();
        }
        let mut lat = Vec::with_capacity(n as usize);
        for _ in 0..n {
            let before = irqs(&mem);
            let t0 = Instant::now();
            raise()?;
            while irqs(&mem) == before {
                std::hint::spin_loop();
            }
            lat.push(t0.elapsed().as_nanos() as f64 / 1e3);
        }
        // Tell the guest to stop, and wake it to see that.
        mem.store(1u32, GuestAddress(QUIT), Ordering::Release)
            .map_err(e("mailbox"))?;
        raise()?;
        vcpu_thread
            .join()
            .map_err(|_| "the vCPU thread panicked")??;
        lat.sort_by(f64::total_cmp);
        Ok(lat)
    })
}

fn row(name: &str, r: &Result, n: u32) {
    println!(
        "  {name:<22} sent {:7.1} ms | done {:7.1} ms \
         ({:5.2} µs/request) | MMIO exits {:5} | irqs {:5}",
        r.send_ms,
        r.done_ms,
        r.done_ms * 1e3 / n as f64,
        r.mmio_exits,
        r.irqs
    );
}

/// The median, and the value that 99 per cent of the sorted
/// samples are below.
fn p50_p99(v: &[f64]) -> (f64, f64) {
    (v[v.len() / 2], v[v.len() * 99 / 100])
}

fn die<T>(err: String) -> T {
    eprintln!("kick: {err}");
    std::process::exit(1)
}

fn main() {
    let mut args = std::env::args().skip(1);
    let n: u32 =
        args.next().map_or(20_000, |a| a.parse().unwrap());
    let w: u64 = args.next().map_or(10, |a| a.parse().unwrap());
    let kvm = Kvm::new().expect("open /dev/kvm");
    let go = |path, mode, n, w| {
        requests(&kvm, path, mode, n, w).unwrap_or_else(die)
    };
    println!("{n} requests, {w} µs of device work each\n");
    println!("1) All at once: the guest sends every request,");
    println!("   then waits for them all");
    let (rl, io) = ("run loop, KVM_IRQ_LINE", "ioeventfd, irqfd");
    row(rl, &go(Path::RunLoop, ALL_AT_ONCE, n, w), n);
    row(io, &go(Path::Ioeventfd, ALL_AT_ONCE, n, w), n);
    let n4 = n / 4;
    println!("\n2) One at a time, {n4} requests, no device work");
    row(rl, &go(Path::RunLoop, ONE_AT_A_TIME, n4, 0), n4);
    row(io, &go(Path::Ioeventfd, ONE_AT_A_TIME, n4, 0), n4);

    const KICKS: u32 = 200_000;
    println!("\n3) The guest's time per kick, {KICKS} kicks, no device");
    for (name, ioeventfd) in
        [("no ioeventfd", false), ("ioeventfd", true)]
    {
        let (ns, exits, count) =
            kick_cost(&kvm, ioeventfd, KICKS).unwrap_or_else(die);
        println!(
            "  {name:<22} {ns:6.0} ns per kick | MMIO exits \
             {exits:6} | eventfd count {count:6}"
        );
    }

    const IRQS_SENT: u32 = 20_000;
    println!(
        "\n4) Raising IRQ 5 to a sleeping guest, {IRQS_SENT} \
         times: until its handler has run"
    );
    for (name, irqfd) in
        [("KVM_IRQ_LINE", false), ("irqfd", true)]
    {
        let lat = irq_latency(&kvm, irqfd, IRQS_SENT)
            .unwrap_or_else(die);
        let (p50, p99) = p50_p99(&lat);
        println!(
            "  {name:<22} median {p50:4.1} µs | 99% below \
             {p99:4.1} µs"
        );
    }
}
