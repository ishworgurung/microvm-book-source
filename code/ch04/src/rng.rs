//! virtio-rng: an entropy device (spec 5.4).
//!
//! One queue (the "requestq"). Each request is one or more
//! buffers that the device may write to. The device fills them
//! with random bytes from the host's /dev/urandom and reports
//! how many bytes it wrote. It has no configuration space and
//! no device-specific feature bits.

use std::fs::File;
use std::io::Read;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;

use virtio_queue::{Queue, QueueT};
use vm_memory::{Bytes, GuestMemoryMmap};
use vmm_sys_util::eventfd::EventFd;

use crate::virtio::{
    Interrupt, VirtioDevice, VIRTIO_F_VERSION_1,
};

/// Counts the VMM prints when the guest stops.
#[derive(Default)]
pub struct Stats {
    pub requests: AtomicU64,
    pub bytes: AtomicU64,
}

pub struct Rng {
    /// The host's random bytes.
    source: File,
    stats: Arc<Stats>,
}

impl Rng {
    pub fn new(stats: Arc<Stats>) -> std::io::Result<Self> {
        Ok(Rng {
            source: File::open("/dev/urandom")?,
            stats,
        })
    }
}

impl VirtioDevice for Rng {
    fn device_type(&self) -> u32 {
        4
    }

    fn features(&self) -> u64 {
        VIRTIO_F_VERSION_1
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &[256]
    }

    /// virtio-rng has no configuration space.
    fn read_config(&self, _offset: u64, data: &mut [u8]) {
        data.fill(0);
    }

    fn activate(
        &mut self,
        mem: GuestMemoryMmap,
        mut queues: Vec<Queue>,
        kicks: Vec<EventFd>,
        irq: Arc<Interrupt>,
    ) {
        let mut q = queues.remove(0);
        let kick = kicks.into_iter().next().unwrap();
        let mut source =
            self.source.try_clone().expect("clone /dev/urandom");
        let stats = self.stats.clone();
        thread::Builder::new()
            .name("virtio-rng".into())
            .spawn(move || loop {
                // Sleep until the guest kicks.
                if kick.read().is_err() {
                    return;
                }
                if fill_queue(&mem, &mut q, &mut source, &stats) {
                    irq.signal_used();
                }
            })
            .expect("spawn virtio-rng thread");
    }
}

/// Fill every buffer the driver has made available. Returns
/// true if any request went into the used ring, in which case
/// the caller should interrupt the guest.
pub fn fill_queue(
    mem: &GuestMemoryMmap,
    q: &mut Queue,
    source: &mut impl Read,
    stats: &Stats,
) -> bool {
    let mut used = false;
    while let Some(chain) = q.pop_descriptor_chain(mem) {
        let head = chain.head_index();
        let mut len = 0u32;
        for d in chain {
            // The device writes only to write-only buffers.
            if !d.is_write_only() {
                continue;
            }
            let mut buf = vec![0u8; d.len() as usize];
            if source.read_exact(&mut buf).is_err()
                || mem.write_slice(&buf, d.addr()).is_err()
            {
                break;
            }
            len += d.len();
        }
        stats.requests.fetch_add(1, Ordering::Relaxed);
        stats.bytes.fetch_add(len as u64, Ordering::Relaxed);
        if q.add_used(mem, head, len).is_ok() {
            used = true;
        }
    }
    used && q.needs_notification(mem).unwrap_or(true)
}
