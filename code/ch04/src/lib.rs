//! Chapter 4: virtio devices for the VMM of chapter 3.
//!
//! * [`virtio`]: the virtio-mmio transport (registers, feature
//!   negotiation, queue set-up, interrupt status).
//! * [`blk`]: virtio-blk, backed by a host file.
//! * [`net`]: virtio-net, backed by a host tap device ([`tap`]).
//! * [`rng`]: virtio-rng, backed by the host's /dev/urandom.
//! * [`balloon`]: virtio-balloon, which frees host pages behind
//!   the guest pages that the guest's driver hands over.
//! * [`pci`]: the virtio-pci transport with MSI-X, for the disk
//!   with `--pci`; [`kvmstats`]: KVM's counters for a vCPU;
//!   [`mptable`]: the MP table that points the guest at the
//!   I/O APIC.
//! * [`boot`], [`machine`]: chapter 3's PVH boot and KVM set-up,
//!   copied so that this directory builds on its own.

pub mod balloon;
pub mod blk;
pub mod boot;
pub mod kvmstats;
pub mod machine;
pub mod mptable;
pub mod net;
pub mod pci;
pub mod rng;
pub mod tap;
pub mod virtio;
