//! An Intel MP table for one vCPU (MultiProcessor Specification
//! 1.4), as chapter 3's "More than one vCPU" describes.
//!
//! Without it, and with `acpi=off`, the guest kernel finds no
//! I/O APIC and delivers device interrupts through the two 8259
//! PICs, whose handler costs four port accesses per interrupt.
//! With it, the guest uses the I/O APIC that KVM_CREATE_IRQCHIP
//! made, as it does in Firecracker, which writes the same kind
//! of table (`mptable.rs` in its source).

use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

/// The last kilobyte below 640 KiB, the start of the EBDA,
/// which the memory map leaves out of RAM. The kernel searches
/// it for the floating pointer.
pub const MPTABLE_ADDR: u64 = 0x9fc00;
const IOAPIC_ID: u8 = 1;
const IOAPIC_ADDR: u32 = 0xfec0_0000;
const LAPIC_ADDR: u32 = 0xfee0_0000;

/// Write the floating pointer and the configuration table.
pub fn write(mem: &GuestMemoryMmap) -> Result<(), String> {
    let mut entries: Vec<u8> = Vec::new();
    let mut count = 0u16;
    let mut entry = |b: &[u8]| {
        entries.extend_from_slice(b);
        count += 1;
    };
    // Processor: APIC ID 0, version 0x14, enabled and the BSP.
    let mut cpu = vec![0, 0, 0x14, 0x03];
    cpu.extend_from_slice(&[0; 16]);
    entry(&cpu);
    // Bus 0: ISA, the bus of the PC's legacy interrupt lines.
    entry(&[1, 0, b'I', b'S', b'A', b' ', b' ', b' ']);
    // The I/O APIC: its ID, version 0x11, enabled, its address.
    let mut io = vec![2, IOAPIC_ID, 0x11, 1];
    io.extend_from_slice(&IOAPIC_ADDR.to_le_bytes());
    entry(&io);
    // ISA line i goes to I/O APIC pin i. Flags 0: the bus's
    // default polarity and trigger mode, which for ISA is
    // active-high and edge-triggered.
    for irq in 0..16u8 {
        entry(&[3, 0, 0, 0, 0, irq, IOAPIC_ID, irq]);
    }
    // Local interrupts of every local APIC (ID 0xff): the PICs'
    // output (ExtINT) on LINT0, NMI on LINT1.
    entry(&[4, 3, 0, 0, 0, 0, 0xff, 0]);
    entry(&[4, 1, 0, 0, 0, 0, 0xff, 1]);

    // The configuration table's 44-byte header.
    let len = 44 + entries.len();
    let mut t = Vec::with_capacity(len);
    t.extend_from_slice(b"PCMP");
    t.extend_from_slice(&(len as u16).to_le_bytes());
    t.extend_from_slice(&[4, 0]); // spec revision 1.4, checksum
    t.extend_from_slice(b"VMM4    "); // OEM ID, 8 bytes
    t.extend_from_slice(b"VMM4 MPTABLE"); // product ID, 12
    t.extend_from_slice(&[0; 6]); // no OEM table
    t.extend_from_slice(&count.to_le_bytes());
    t.extend_from_slice(&LAPIC_ADDR.to_le_bytes());
    t.extend_from_slice(&[0; 4]); // no extended entries
    t.extend_from_slice(&entries);
    t[7] = checksum(&t);

    // The 16-byte floating pointer, then the table after it.
    let table = MPTABLE_ADDR + 16;
    let mut fp = Vec::with_capacity(16);
    fp.extend_from_slice(b"_MP_");
    fp.extend_from_slice(&(table as u32).to_le_bytes());
    fp.extend_from_slice(&[1, 4, 0]); // 1 x 16 bytes, rev 1.4
    fp.extend_from_slice(&[0; 5]); // feature 1 = 0: a table
    fp[10] = checksum(&fp);

    mem.write_slice(&fp, GuestAddress(MPTABLE_ADDR))
        .and_then(|_| mem.write_slice(&t, GuestAddress(table)))
        .map_err(|e| format!("MP table: {e}"))
}

/// The byte that makes all bytes add up to 0 modulo 256.
fn checksum(b: &[u8]) -> u8 {
    0u8.wrapping_sub(
        b.iter().fold(0u8, |a, x| a.wrapping_add(*x)),
    )
}
