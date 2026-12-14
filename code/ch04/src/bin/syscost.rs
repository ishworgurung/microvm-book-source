//! syscost: what one system call on a device thread's path costs.
//!
//! A device thread in the VMM, for every frame that the guest
//! sends, reads its kick eventfd, writes the frame to its tap
//! device and writes to its irqfd. This program times each of
//! those three system calls N times on one thread and prints the
//! median of R rounds in nanoseconds per call.
//!
//! `syscost` times the two eventfd calls. `syscost TAP` also times
//! a write of one full-size frame to the tap interface TAP, which
//! must exist and be up. `make run-syscost` makes one without root,
//! inside a new user and network namespace (`unshare -rn`).

use ch04::tap::Tap;
use std::time::Instant;
use vmm_sys_util::eventfd::{EventFd, EFD_NONBLOCK};

const N: u32 = 1_000_000; // calls per round
const R: usize = 22; // rounds; the median is printed

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

fn main() {
    let fd = EventFd::new(EFD_NONBLOCK).expect("eventfd");
    let (mut w, mut r) = (Vec::new(), Vec::new());
    for _ in 0..R {
        // write(2) of 1, as a device thread's write to its irqfd.
        // The counter only grows (to N), so no write ever blocks.
        let t = Instant::now();
        for _ in 0..N {
            fd.write(1).expect("write");
        }
        let write = t.elapsed().as_nanos() as f64 / N as f64;
        // Empty the counter.
        let _ = fd.read();
        // A write and then a read(2) that finds the count, as a
        // device thread's read of its kick eventfd after a kick.
        let t = Instant::now();
        for _ in 0..N {
            fd.write(1).expect("write");
            fd.read().expect("read");
        }
        let pair = t.elapsed().as_nanos() as f64 / N as f64;
        w.push(write);
        r.push(pair - write);
    }
    // The cost of entering and leaving the kernel alone: getppid(2)
    // does almost no work inside the kernel.
    let mut g = Vec::new();
    for _ in 0..R {
        let t = Instant::now();
        for _ in 0..N {
            // SAFETY: getppid takes no arguments and cannot fail.
            std::hint::black_box(unsafe { libc::getppid() });
        }
        g.push(t.elapsed().as_nanos() as f64 / N as f64);
    }
    println!(
        "getppid:   {:.0} ns per call (median of {R})",
        median(g)
    );
    if let Some(name) = std::env::args().nth(1) {
        let mut tap = Tap::open(&name).expect("open the tap");
        // The 12-byte virtio-net header (all zero: no offloads),
        // then a 1,514-byte Ethernet frame, the largest that the
        // guest sends: to every host (ff:..:ff), from a made-up
        // address, with EtherType 0x88b5, which is reserved for
        // experiments, so the host's network stack drops it.
        let mut buf = vec![0u8; 12 + 1514];
        buf[12..18].fill(0xff);
        buf[18..24].copy_from_slice(&[0x02, 0, 0, 0, 0, 1]);
        buf[24..26].copy_from_slice(&[0x88, 0xb5]);
        let mut t_ns = Vec::new();
        for _ in 0..R {
            let t = Instant::now();
            for _ in 0..N {
                tap.write_frame(&buf).expect("tap write");
            }
            t_ns.push(t.elapsed().as_nanos() as f64 / N as f64);
        }
        println!(
            "tap write: {:.0} ns per call (median of {R})",
            median(t_ns)
        );
    }
    println!(
        "eventfd write: {:.0} ns per call (median of {R})",
        median(w)
    );
    println!(
        "eventfd read:  {:.0} ns per call (median of {R})",
        median(r)
    );
}
