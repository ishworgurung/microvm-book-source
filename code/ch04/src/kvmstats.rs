//! KVM's counters for one vCPU, read without root.
//!
//! KVM_GET_STATS_FD on a vCPU returns a file whose contents are
//! a header, one descriptor per counter (its name, type and
//! where its value is) and the values. KVM keeps them up to
//! date, so reading the values twice and subtracting shows what
//! happened in between: `exits` (every VM exit), `halt_exits`,
//! `mmio_exits` (exits that KVM passed to the VMM), and more.

use std::collections::BTreeMap;
use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::FileExt;

/// _IO(KVMIO, 0xce)
const KVM_GET_STATS_FD: libc::c_ulong = 0xae << 8 | 0xce;

pub struct Stats {
    file: File,
    /// (name, offset of its value in the file) for each plain
    /// counter; histograms are left out.
    counters: Vec<(String, u64)>,
}

impl Stats {
    pub fn open(vcpu: &impl AsRawFd) -> std::io::Result<Stats> {
        // SAFETY: the ioctl takes no argument and returns a new
        // file descriptor, which `File` then owns.
        let fd = unsafe {
            libc::ioctl(vcpu.as_raw_fd(), KVM_GET_STATS_FD as _)
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let file = unsafe { File::from_raw_fd(fd) };
        let u32_at = |off: u64| -> std::io::Result<u32> {
            let mut b = [0u8; 4];
            file.read_exact_at(&mut b, off)?;
            Ok(u32::from_le_bytes(b))
        };
        // The header: flags, name_size, num_desc, id_offset,
        // desc_offset, data_offset.
        let name_size = u32_at(4)? as u64;
        let num = u32_at(8)? as u64;
        let desc_off = u32_at(16)? as u64;
        let data_off = u32_at(20)? as u64;
        let mut counters = Vec::new();
        // Each descriptor: flags, exponent and size, offset,
        // bucket_size (16 bytes), then the name.
        let dsize = 16 + name_size;
        for i in 0..num {
            let d = desc_off + i * dsize;
            let flags = u32_at(d)?;
            let size = u32_at(d + 4)? >> 16;
            let offset = u32_at(d + 8)? as u64;
            let mut name = vec![0u8; name_size as usize];
            file.read_exact_at(&mut name, d + 16)?;
            let end = name.iter().position(|&b| b == 0);
            name.truncate(end.unwrap_or(name.len()));
            // Type (bits 0-3): 0 cumulative, 1 instant, 2 peak;
            // 3 and 4 are histograms with `size` buckets.
            if flags & 0xf <= 2 && size == 1 {
                let n =
                    String::from_utf8_lossy(&name).into_owned();
                counters.push((n, data_off + offset));
            }
        }
        Ok(Stats { file, counters })
    }

    /// Every counter's current value.
    pub fn read(&self) -> BTreeMap<String, u64> {
        let mut m = BTreeMap::new();
        for (name, off) in &self.counters {
            let mut b = [0u8; 8];
            if self.file.read_exact_at(&mut b, *off).is_ok() {
                m.insert(name.clone(), u64::from_le_bytes(b));
            }
        }
        m
    }
}
