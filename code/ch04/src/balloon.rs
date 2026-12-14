//! virtio-balloon: a device through which the host takes RAM
//! back from the guest (spec 5.5).
//!
//! Two queues: the inflateq (0) and the deflateq (1). Each
//! buffer on them holds 32-bit page frame numbers (PFNs): a
//! guest-physical address shifted right by 12. With free page
//! reporting, a third queue (the reporting queue) carries whole
//! free blocks instead.
//!
//! The configuration space has two 32-bit fields. The VMM writes
//! `num_pages`, the number of 4 KiB pages it wants in the
//! balloon; the driver writes `actual`, the number it holds.
//!
//! For each page the driver puts in the balloon, the device
//! tells the host kernel that it may free the host page behind
//! it: `madvise(MADV_DONTNEED)` on the VMM's mapping of guest
//! memory. Guest memory is private anonymous memory, so the
//! host kernel gives the page a new, zero-filled host page when
//! the guest touches it again. That is why deflating needs no
//! work here.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;

use virtio_queue::{Queue, QueueT};
use vm_memory::{
    Address, Bytes, GuestAddress, GuestMemoryBackend,
    GuestMemoryMmap, GuestMemoryRegion,
};
use vmm_sys_util::eventfd::EventFd;

use crate::virtio::{
    Interrupt, VirtioDevice, VIRTIO_F_VERSION_1,
};

/// Feature bit 2: "give pages back before the OOM killer runs".
pub const F_DEFLATE_ON_OOM: u64 = 1 << 2;
/// Feature bit 5: "the guest reports free blocks by itself".
pub const F_REPORTING: u64 = 1 << 5;

/// A balloon page is 4 KiB, whatever the guest's page size.
const PFN_SHIFT: u64 = 12;
const PAGE: u64 = 1 << PFN_SHIFT;

/// State that the run loop and the device thread share.
#[derive(Default)]
pub struct Shared {
    /// What the VMM wants in the balloon, in 4 KiB pages.
    pub num_pages: AtomicU32,
    /// What the driver says it holds, in 4 KiB pages.
    pub actual: AtomicU32,
    /// Pages and bytes the device has handed back to the host.
    pub inflated: AtomicU64,
    pub deflated: AtomicU64,
    pub reported_bytes: AtomicU64,
}

pub struct Balloon {
    features: u64,
    sizes: Vec<u16>,
    shared: Arc<Shared>,
    mem: GuestMemoryMmap,
}

impl Balloon {
    /// `extra` holds the optional features to offer:
    /// `F_DEFLATE_ON_OOM`, `F_REPORTING`, or neither.
    pub fn new(
        extra: u64,
        shared: Arc<Shared>,
        mem: GuestMemoryMmap,
    ) -> Self {
        // inflateq and deflateq; the reporting queue is the
        // third queue only when that feature is offered.
        let mut sizes = vec![256, 256];
        if extra & F_REPORTING != 0 {
            sizes.push(32);
        }
        Balloon {
            features: VIRTIO_F_VERSION_1 | extra,
            sizes,
            shared,
            mem,
        }
    }
}

impl VirtioDevice for Balloon {
    fn device_type(&self) -> u32 {
        5
    }

    fn features(&self) -> u64 {
        self.features
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &self.sizes
    }

    /// num_pages at offset 0, actual at offset 4, little-endian.
    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let mut cfg = [0u8; 8];
        let n = self.shared.num_pages.load(Ordering::Acquire);
        let a = self.shared.actual.load(Ordering::Acquire);
        cfg[..4].copy_from_slice(&n.to_le_bytes());
        cfg[4..].copy_from_slice(&a.to_le_bytes());
        data.fill(0);
        let start = offset as usize;
        if start < cfg.len() {
            let end = (start + data.len()).min(cfg.len());
            data[..end - start].copy_from_slice(&cfg[start..end]);
        }
    }

    /// The driver writes `actual` after each batch of pages.
    fn write_config(&mut self, offset: u64, data: &[u8]) {
        if offset != 4 || data.len() != 4 {
            return;
        }
        let a = u32::from_le_bytes(data.try_into().unwrap());
        let old = self.shared.actual.swap(a, Ordering::AcqRel);
        // Print every 16 MiB of change, and when the driver
        // reaches the target, so a long deflate stays readable.
        let target =
            self.shared.num_pages.load(Ordering::Acquire);
        let step = (16 << 20) / PAGE as u32;
        if a == target || a / step != old / step {
            eprintln!(
                "[vmm4] balloon: actual = {a} pages ({} MiB), \
                 host RAM {} MiB",
                pages_mib(a as u64),
                resident_mib(&self.mem)
            );
        }
    }

    fn activate(
        &mut self,
        mem: GuestMemoryMmap,
        queues: Vec<Queue>,
        kicks: Vec<EventFd>,
        irq: Arc<Interrupt>,
    ) {
        // One thread per queue: each sleeps on its own kick.
        let names = ["inflateq", "deflateq", "reporting"];
        for (i, (q, kick)) in
            queues.into_iter().zip(kicks).enumerate()
        {
            let (mem, irq) = (mem.clone(), irq.clone());
            let shared = self.shared.clone();
            thread::Builder::new()
                .name(format!("balloon-{}", names[i]))
                .spawn(move || {
                    serve(i, q, kick, mem, irq, shared)
                })
                .expect("spawn balloon thread");
        }
    }
}

/// Serve queue `i` until the VMM exits.
fn serve(
    i: usize,
    mut q: Queue,
    kick: EventFd,
    mem: GuestMemoryMmap,
    irq: Arc<Interrupt>,
    shared: Arc<Shared>,
) {
    while kick.read().is_ok() {
        let mut used = false;
        while let Some(chain) = q.pop_descriptor_chain(&mem) {
            let head = chain.head_index();
            for d in chain {
                match i {
                    0 => {
                        inflate(&mem, d.addr(), d.len(), &shared)
                    }
                    1 => {
                        // Deflate: nothing to free or allocate.
                        let n = d.len() as u64 / 4;
                        shared
                            .deflated
                            .fetch_add(n, Ordering::Relaxed);
                    }
                    _ => {
                        // Reporting: the buffer *is* a free block.
                        release(&mem, d.addr(), d.len() as u64);
                        shared.reported_bytes.fetch_add(
                            d.len() as u64,
                            Ordering::Relaxed,
                        );
                    }
                }
            }
            used |= q.add_used(&mem, head, 0).is_ok();
        }
        if used && q.needs_notification(&mem).unwrap_or(true) {
            irq.signal_used();
        }
    }
}

/// One inflateq buffer: an array of 32-bit PFNs.
fn inflate(
    mem: &GuestMemoryMmap,
    buf: GuestAddress,
    len: u32,
    shared: &Shared,
) {
    for k in 0..(len as u64 / 4) {
        let Ok(pfn) =
            mem.read_obj::<u32>(buf.unchecked_add(k * 4))
        else {
            continue;
        };
        // A PFN is a guest-physical address >> 12.
        let gpa = GuestAddress((pfn as u64) << PFN_SHIFT);
        release(mem, gpa, PAGE);
        shared.inflated.fetch_add(1, Ordering::Relaxed);
    }
}

/// Tell the host kernel it may free the host pages behind
/// `len` bytes of guest memory at `gpa`.
fn release(mem: &GuestMemoryMmap, gpa: GuestAddress, len: u64) {
    let Ok(host) = mem.get_host_address(gpa) else {
        return;
    };
    // SAFETY: `host` points into the VMM's own mapping of guest
    // memory, and the guest has promised not to use the range.
    unsafe {
        libc::madvise(
            host.cast(),
            len as usize,
            libc::MADV_DONTNEED,
        );
    }
}

fn pages_mib(pages: u64) -> u64 {
    (pages * PAGE) >> 20
}

/// How much of guest memory has host RAM behind it, in MiB:
/// mincore() reports, for each page of a mapping, whether it is
/// in host RAM.
pub fn resident_mib(mem: &GuestMemoryMmap) -> u64 {
    let mut pages = 0u64;
    for r in mem.iter() {
        let Ok(host) = mem.get_host_address(r.start_addr())
        else {
            continue;
        };
        let len = r.len() as usize;
        let mut vec = vec![0u8; len / PAGE as usize];
        // SAFETY: the range is the region's own mapping, and
        // `vec` has one byte for each of its pages.
        let rc = unsafe {
            libc::mincore(host.cast(), len, vec.as_mut_ptr())
        };
        if rc == 0 {
            pages +=
                vec.iter().filter(|b| *b & 1 != 0).count() as u64;
        }
    }
    pages_mib(pages)
}
