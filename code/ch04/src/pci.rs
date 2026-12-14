//! virtio-pci: the same devices on a PCI bus, with MSI-X
//! interrupts (virtio spec 4.1), for the comparison in the
//! book's "MMIO or PCI?".
//!
//! The bus has two functions on bus 0:
//!
//! * 00:00.0, a host bridge that does nothing. Linux checks for
//!   one before it trusts the bus (`pci_sanity_check`).
//! * 00:01.0, one virtio device. Its BAR 0 is a 16 KiB memory
//!   window that holds the four virtio structures and the MSI-X
//!   table, at the offsets below.
//!
//! The guest reaches configuration space through two I/O ports:
//! it writes the bus, device, function and register to
//! CONFIG_ADDRESS (0xcf8), then reads or writes CONFIG_DATA
//! (0xcfc). With `acpi=off`, Linux probes this way by itself.
//!
//! Not here: legacy (virtio 0.9) devices, INTx line interrupts,
//! more than one device, bridges, hot-plug and BAR moves. Each
//! is code that a production VMM's PCI bus also needs.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use virtio_queue::{Queue, QueueT};
use vm_memory::GuestMemoryMmap;
use vmm_sys_util::eventfd::EventFd;

use crate::virtio::{
    Interrupt, VirtioDevice, DRIVER_OK, FAILED, FEATURES_OK,
    VIRTIO_F_VERSION_1,
};

pub const CONFIG_ADDRESS: u16 = 0xcf8;
pub const CONFIG_DATA: u16 = 0xcfc;

/// Where BAR 0 sits: in the MMIO hole, above the virtio-mmio
/// windows at 0xd0000000.
pub const BAR0: u64 = 0xe000_0000;
pub const BAR0_SIZE: u64 = 0x4000;

// BAR 0's layout. Each structure is announced to the driver by
// a capability in configuration space (`caps` below).
const COMMON: u64 = 0x0000; // common configuration, 0x38 bytes
const ISR: u64 = 0x1000; // interrupt status, 1 byte
const DEVICE: u64 = 0x2000; // the device's own config space
const NOTIFY: u64 = 0x3000; // one 4-byte doorbell per queue
const MSIX_TABLE: u64 = 0x3800; // 16 bytes per vector
const MSIX_PBA: u64 = 0x3c00; // pending bits, always 0 here

/// Queue i's doorbell is at NOTIFY + i * NOTIFY_MULT.
pub const NOTIFY_MULT: u64 = 4;
/// "No vector": the driver's value for "no interrupt".
const NO_VECTOR: u16 = 0xffff;
/// The KVM interrupt number (GSI) that the device's irqfd is
/// registered on. GSIs 0 to 23 are the I/O APIC's pins, so
/// 24 is the first free one; KVM routes it to an MSI.
pub const MSI_GSI: u32 = 24;

/// The doorbell address of queue `i`, for an ioeventfd.
pub fn notify_addr(i: usize) -> u64 {
    BAR0 + NOTIFY + i as u64 * NOTIFY_MULT
}

/// The two functions on bus 0 and the CONFIG_ADDRESS latch.
pub struct PciBus {
    address: u32,
    pub dev: PciTransport,
}

impl PciBus {
    pub fn new(dev: PciTransport) -> Self {
        PciBus { address: 0, dev }
    }

    /// An `out` to port 0xcf8..=0xcff.
    pub fn io_write(&mut self, port: u16, data: &[u8]) {
        if port == CONFIG_ADDRESS && data.len() == 4 {
            self.address =
                u32::from_le_bytes(data.try_into().unwrap());
            return;
        }
        if let Some((dev, reg)) = self.target(port) {
            if dev == 1 {
                self.dev.config_write(reg, data);
            }
        }
    }

    /// An `in` from port 0xcf8..=0xcff.
    pub fn io_read(&mut self, port: u16, data: &mut [u8]) {
        data.fill(0xff); // "no device here"
        if port == CONFIG_ADDRESS && data.len() == 4 {
            // Linux writes 0x80000000 and reads it back to see
            // that the ports exist.
            data.copy_from_slice(&self.address.to_le_bytes());
            return;
        }
        match self.target(port) {
            Some((0, reg)) => {
                read_bytes(&host_bridge(), reg, data)
            }
            Some((1, reg)) => self.dev.config_read(reg, data),
            _ => {}
        }
    }

    /// Which device (on bus 0, function 0) and which register
    /// a CONFIG_DATA access reaches, if the latch is enabled.
    fn target(&self, port: u16) -> Option<(u32, usize)> {
        let a = self.address;
        if !(CONFIG_DATA..=CONFIG_DATA + 3).contains(&port)
            || a & 0x8000_0000 == 0
        {
            return None;
        }
        let (bus, dev, func) =
            ((a >> 16) & 0xff, (a >> 11) & 0x1f, (a >> 8) & 7);
        if bus != 0 || func != 0 {
            return None;
        }
        let reg =
            (a & 0xfc) as usize + (port - CONFIG_DATA) as usize;
        Some((dev, reg))
    }
}

/// 00:00.0: vendor Intel (8086), class 06 00 (host bridge).
fn host_bridge() -> [u8; 64] {
    let mut c = [0u8; 64];
    c[0..4].copy_from_slice(&[0x86, 0x80, 0x00, 0x00]);
    c[0x0a] = 0x00; // subclass: host bridge
    c[0x0b] = 0x06; // class: bridge
    c
}

fn read_bytes(src: &[u8], off: usize, data: &mut [u8]) {
    for (i, b) in data.iter_mut().enumerate() {
        *b = src.get(off + i).copied().unwrap_or(0);
    }
}

/// One virtio device behind PCI configuration space and BAR 0.
pub struct PciTransport {
    device: Box<dyn VirtioDevice>,
    mem: GuestMemoryMmap,
    queues: Vec<Queue>,
    kicks: Vec<EventFd>,
    irq: Arc<Interrupt>,
    /// Configuration space: the fixed part, built once.
    config: [u8; 256],
    command: u16,
    /// The BAR register; reads 0 bits where the size is when
    /// the guest writes all ones to find the size.
    bar: u32,
    msix_control: u16,
    /// address low, address high, data, vector control
    msix_table: Vec<[u32; 4]>,
    queue_vector: Vec<u16>,
    config_vector: u16,
    status: u8,
    device_features_sel: u32,
    driver_features_sel: u32,
    driver_features: u64,
    queue_sel: u16,
    active: bool,
}

impl PciTransport {
    pub fn new(
        device: Box<dyn VirtioDevice>,
        mem: GuestMemoryMmap,
        irqfd: EventFd,
    ) -> std::io::Result<Self> {
        let mut queues = Vec::new();
        let mut kicks = Vec::new();
        for &max in device.queue_max_sizes() {
            queues.push(Queue::new(max).expect("power of 2"));
            kicks.push(EventFd::new(0)?);
        }
        let n = queues.len();
        let irq = Arc::new(Interrupt {
            status: AtomicU32::new(0),
            irqfd,
        });
        let config = config_space(device.device_type(), n + 1);
        Ok(PciTransport {
            device,
            mem,
            queues,
            kicks,
            irq,
            config,
            command: 0,
            bar: BAR0 as u32,
            msix_control: 0,
            // One vector per queue, plus one for config changes.
            msix_table: vec![[0, 0, 0, 1]; n + 1],
            queue_vector: vec![NO_VECTOR; n],
            config_vector: NO_VECTOR,
            status: 0,
            device_features_sel: 0,
            driver_features_sel: 0,
            driver_features: 0,
            queue_sel: 0,
            active: false,
        })
    }

    pub fn kick_fd(&self, i: usize) -> &EventFd {
        &self.kicks[i]
    }

    pub fn num_queues(&self) -> usize {
        self.kicks.len()
    }

    pub fn status(&self) -> u32 {
        self.status as u32
    }

    pub fn driver_features(&self) -> u64 {
        self.driver_features
    }

    /// The MSI message (address low, address high, data) that
    /// the device's irqfd should deliver: queue 0's vector, once
    /// the driver has enabled MSI-X and filled in that vector.
    /// One irqfd serves the whole device, enough for virtio-blk's
    /// one queue.
    pub fn msi(&self) -> Option<(u32, u32, u32)> {
        let enabled = self.msix_control & 0x8000 != 0;
        let v = *self.queue_vector.first()? as usize;
        let e = self.msix_table.get(v)?;
        (enabled && e[0] != 0).then_some((e[0], e[1], e[2]))
    }

    fn config_read(&self, reg: usize, data: &mut [u8]) {
        let mut c = self.config;
        c[0x04..0x06]
            .copy_from_slice(&self.command.to_le_bytes());
        c[0x10..0x14].copy_from_slice(&self.bar.to_le_bytes());
        c[MSIX_CAP + 2..MSIX_CAP + 4]
            .copy_from_slice(&self.msix_control.to_le_bytes());
        read_bytes(&c, reg, data);
    }

    fn config_write(&mut self, reg: usize, data: &[u8]) {
        let v = le(data);
        match (reg, data.len()) {
            (0x04, 2 | 4) => self.command = v as u16,
            // Writing all ones asks for the size: the BAR then
            // reads back with the size's bits clear.
            (0x10, 4) => {
                self.bar = if v == 0xffff_ffff {
                    !(BAR0_SIZE as u32 - 1)
                } else {
                    v & !(BAR0_SIZE as u32 - 1)
                }
            }
            // Message control: only Enable (bit 15) and Function
            // Mask (bit 14) are writable.
            (r, 2) if r == MSIX_CAP + 2 => {
                let ro = self.msix_control & 0x07ff;
                self.msix_control = ro | (v as u16 & 0xc000);
            }
            (r, 4) if r == MSIX_CAP => {
                let ro = self.msix_control & 0x07ff;
                self.msix_control =
                    ro | ((v >> 16) as u16 & 0xc000);
            }
            _ => {}
        }
        self.msix_control |= (self.msix_table.len() - 1) as u16;
    }

    /// Where BAR 0 is now, for the run loop's address lookup.
    pub fn bar0(&self) -> u64 {
        self.bar as u64 & !(BAR0_SIZE - 1)
    }

    /// A guest read inside BAR 0.
    pub fn bar_read(&self, off: u64, data: &mut [u8]) {
        data.fill(0);
        match off {
            COMMON..0x38 => {
                read_bytes(&self.common(), off as usize, data)
            }
            // Reading the ISR clears it. With MSI-X the driver
            // never needs to: the vector says which queue.
            ISR => {
                let s = self.irq.status.swap(0, Ordering::AcqRel);
                data[0] = s as u8;
            }
            DEVICE..NOTIFY => {
                self.device.read_config(off - DEVICE, data)
            }
            MSIX_TABLE..MSIX_PBA => {
                let (v, w) = (
                    ((off - MSIX_TABLE) / 16) as usize,
                    ((off - MSIX_TABLE) % 16 / 4) as usize,
                );
                if let Some(e) = self.msix_table.get(v) {
                    let b = e[w].to_le_bytes();
                    let n = data.len().min(4);
                    data[..n].copy_from_slice(&b[..n]);
                }
            }
            _ => {}
        }
    }

    /// A guest write inside BAR 0.
    pub fn bar_write(&mut self, off: u64, data: &[u8]) {
        match off {
            COMMON..0x38 => self.common_write(off, data),
            DEVICE..NOTIFY => {
                self.device.write_config(off - DEVICE, data)
            }
            // Reached only when no ioeventfd is registered.
            NOTIFY..MSIX_TABLE => {
                let q = ((off - NOTIFY) / NOTIFY_MULT) as usize;
                if let Some(k) = self.kicks.get(q) {
                    let _ = k.write(1);
                }
            }
            MSIX_TABLE..MSIX_PBA if data.len() == 4 => {
                let (v, w) = (
                    ((off - MSIX_TABLE) / 16) as usize,
                    ((off - MSIX_TABLE) % 16 / 4) as usize,
                );
                if let Some(e) = self.msix_table.get_mut(v) {
                    e[w] = le(data);
                }
            }
            _ => {}
        }
    }

    /// The common configuration structure (spec 4.1.4.3), as
    /// the driver would read it now.
    fn common(&self) -> [u8; 0x38] {
        let mut c = [0u8; 0x38];
        let feat = self.device.features();
        let fsel = match self.device_features_sel {
            0 => feat as u32,
            1 => (feat >> 32) as u32,
            _ => 0,
        };
        let qs = self.queue_sel as usize;
        let q = self.queues.get(qs);
        let mut put = |off: usize, b: &[u8]| {
            c[off..off + b.len()].copy_from_slice(b)
        };
        put(0x00, &self.device_features_sel.to_le_bytes());
        put(0x04, &fsel.to_le_bytes());
        put(0x08, &self.driver_features_sel.to_le_bytes());
        put(0x10, &self.config_vector.to_le_bytes());
        put(0x12, &(self.queues.len() as u16).to_le_bytes());
        put(0x14, &[self.status]);
        if let Some(q) = q {
            put(0x18, &q.size().to_le_bytes());
            put(0x1a, &self.queue_vector[qs].to_le_bytes());
            let ready = (self.active || q.ready()) as u16;
            put(0x1c, &ready.to_le_bytes());
            // queue_notify_off: queue i's doorbell is the i-th.
            put(0x1e, &self.queue_sel.to_le_bytes());
            put(0x20, &q.desc_table().to_le_bytes());
            put(0x28, &q.avail_ring().to_le_bytes());
            put(0x30, &q.used_ring().to_le_bytes());
        }
        c
    }

    fn common_write(&mut self, off: u64, data: &[u8]) {
        let v = le(data);
        let qs = self.queue_sel as usize;
        let open = !self.active;
        match off {
            0x00 => self.device_features_sel = v,
            0x08 => self.driver_features_sel = v,
            0x0c => {
                let (v, mask) = match self.driver_features_sel {
                    0 => (v as u64, 0xffff_ffff),
                    1 => ((v as u64) << 32, 0xffff_ffff << 32),
                    _ => return,
                };
                self.driver_features =
                    (self.driver_features & !mask) | v;
            }
            0x10 => self.config_vector = self.vector(v),
            0x14 => self.set_status(v as u8),
            0x16 => self.queue_sel = v as u16,
            0x1a if qs < self.queue_vector.len() => {
                self.queue_vector[qs] = self.vector(v)
            }
            _ if !open => {}
            0x18 => self.with_queue(|q| q.set_size(v as u16)),
            0x1c => self.with_queue(|q| q.set_ready(v == 1)),
            // 64-bit addresses arrive as two 32-bit writes.
            0x20 | 0x24 => self.with_queue(|q| {
                let (lo, hi) = half(off, 0x20, v);
                q.set_desc_table_address(lo, hi)
            }),
            0x28 | 0x2c => self.with_queue(|q| {
                let (lo, hi) = half(off, 0x28, v);
                q.set_avail_ring_address(lo, hi)
            }),
            0x30 | 0x34 => self.with_queue(|q| {
                let (lo, hi) = half(off, 0x30, v);
                q.set_used_ring_address(lo, hi)
            }),
            _ => {}
        }
    }

    /// A vector number the driver chose: kept if the table has
    /// it, else "no vector", which tells the driver it failed.
    fn vector(&self, v: u32) -> u16 {
        if (v as usize) < self.msix_table.len() {
            v as u16
        } else {
            NO_VECTOR
        }
    }

    fn with_queue(&mut self, f: impl FnOnce(&mut Queue)) {
        if let Some(q) =
            self.queues.get_mut(self.queue_sel as usize)
        {
            f(q);
        }
    }

    /// The same steps as MmioTransport's set_status: reset on 0,
    /// check the features at FEATURES_OK, start at DRIVER_OK.
    fn set_status(&mut self, v: u8) {
        if v == 0 {
            // virtio_pci's reset waits until Status reads 0, so
            // clear it even for a running device, whose thread
            // this small VMM does not stop.
            if !self.active {
                self.queues.iter_mut().for_each(|q| q.reset());
                self.driver_features = 0;
            }
            self.status = 0;
            return;
        }
        let mut v = v as u32;
        let new = v & !(self.status as u32);
        if new & FEATURES_OK != 0 {
            let offered = self.device.features();
            let ok = self.driver_features & !offered == 0
                && self.driver_features & VIRTIO_F_VERSION_1 != 0;
            if !ok {
                v &= !FEATURES_OK;
            }
        }
        self.status = v as u8;
        if new & DRIVER_OK != 0 && !self.active {
            let valid = v & FEATURES_OK != 0
                && self
                    .queues
                    .iter()
                    .all(|q| q.ready() && q.is_valid(&self.mem));
            if !valid {
                self.status |= FAILED as u8;
                return;
            }
            let queues = std::mem::take(&mut self.queues);
            for q in &queues {
                let mut s = Queue::new(q.max_size()).unwrap();
                s.set_size(q.size());
                self.queues.push(s);
            }
            let kicks = self
                .kicks
                .iter()
                .map(|k| k.try_clone().expect("dup eventfd"))
                .collect();
            self.device.activate(
                self.mem.clone(),
                queues,
                kicks,
                self.irq.clone(),
            );
            self.active = true;
        }
    }
}

/// Where the MSI-X capability starts in configuration space.
const MSIX_CAP: usize = 0x84;

/// Configuration space of the virtio device: IDs, BAR 0, and a
/// list of capabilities, each pointing at the next.
fn config_space(device_type: u32, vectors: usize) -> [u8; 256] {
    let mut c = [0u8; 256];
    let mut put = |off: usize, b: &[u8]| {
        c[off..off + b.len()].copy_from_slice(b)
    };
    // Vendor 0x1af4: virtio. Modern virtio devices are 0x1040
    // + their type: 0x1042 for a block device.
    put(0x00, &0x1af4u16.to_le_bytes());
    put(0x02, &(0x1040 + device_type as u16).to_le_bytes());
    put(0x06, &0x0010u16.to_le_bytes()); // has capabilities
    put(0x08, &[1]); // revision 1: a modern device
    put(0x09, &[0x00, 0x80, 0x01]); // class 01 80: storage, other
    put(0x2c, &0x1af4u16.to_le_bytes());
    put(0x2e, &0x0040u16.to_le_bytes());
    put(0x34, &[0x40]); // the first capability

    // Vendor-specific capabilities (ID 0x09), one per structure:
    // cfg_type 1 common, 2 notify, 3 ISR, 4 device-specific.
    let virtio_cap =
        |cfg: u8, next: u8, len: u8, off: u64, size| {
            let mut b = vec![0x09, next, len, cfg, 0, 0, 0, 0];
            b.extend_from_slice(&(off as u32).to_le_bytes());
            b.extend_from_slice(&(size as u32).to_le_bytes());
            b
        };
    put(0x40, &virtio_cap(1, 0x50, 16, COMMON, 0x38));
    let mut n = virtio_cap(2, 0x64, 20, NOTIFY, 0x100);
    n.extend_from_slice(&(NOTIFY_MULT as u32).to_le_bytes());
    put(0x50, &n);
    put(0x64, &virtio_cap(3, 0x74, 16, ISR, 1));
    put(0x74, &virtio_cap(4, MSIX_CAP as u8, 16, DEVICE, 0x1000));
    // MSI-X (ID 0x11): table size - 1, then where the table and
    // the pending bits are (offset in BAR 0, BAR number 0).
    put(MSIX_CAP, &[0x11, 0]);
    put(MSIX_CAP + 2, &((vectors - 1) as u16).to_le_bytes());
    put(MSIX_CAP + 4, &(MSIX_TABLE as u32).to_le_bytes());
    put(MSIX_CAP + 8, &(MSIX_PBA as u32).to_le_bytes());
    c
}

fn le(data: &[u8]) -> u32 {
    let mut b = [0u8; 4];
    let n = data.len().min(4);
    b[..n].copy_from_slice(&data[..n]);
    u32::from_le_bytes(b)
}

fn half(
    off: u64,
    low: u64,
    v: u32,
) -> (Option<u32>, Option<u32>) {
    if off == low {
        (Some(v), None)
    } else {
        (None, Some(v))
    }
}
