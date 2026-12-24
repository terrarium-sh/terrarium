//! Guest-memory policy and bounded access.

use std::sync::atomic::{AtomicU8, Ordering, fence};

use terra_hypervisor::memory::{GuestMemory, append_from_guest, copy_to_guest};
use terra_limits::{MAX_GUEST_COPY_BYTES, MAX_GUEST_TRANSFER_BYTES, MAX_GUEST_TRANSFER_RANGES};
use terra_platform::guest_runs::{runs_after, total_len};

use crate::component::bindings::memory::GuestRange;

/// Guest RAM shared by the VM worker and each device store.
#[derive(Clone)]
pub struct GuestRam(GuestMemory);

impl GuestRam {
    #[must_use]
    pub fn new(size: u64) -> Option<Self> {
        GuestMemory::from_ranges(&[(0, usize::try_from(size).ok()?)]).map(Self)
    }

    #[must_use]
    pub fn from_memory(memory: GuestMemory) -> Self {
        Self(memory)
    }

    #[must_use]
    pub const fn memory(&self) -> &GuestMemory {
        &self.0
    }

    #[must_use]
    pub fn mapped_bytes(&self) -> u64 {
        self.0.mapped_bytes()
    }

    #[must_use]
    pub const fn address_limit(&self) -> u64 {
        self.0.limit()
    }
}

/// Bounded guest-memory access. Every range is checked before a byte moves, so a compromised device
/// cannot reach host memory through a crafted offset; `None` refuses the whole call.
impl GuestRam {
    /// The guest bytes of each range, for a transfer that bypasses the component.
    pub(crate) fn resolve_runs(&self, ranges: &[GuestRange]) -> Option<Vec<&[AtomicU8]>> {
        self.resolve_within(MAX_GUEST_TRANSFER_BYTES, ranges)
    }

    fn resolve_within(&self, max_bytes: u64, ranges: &[GuestRange]) -> Option<Vec<&[AtomicU8]>> {
        if ranges.len() > MAX_GUEST_TRANSFER_RANGES {
            return None;
        }
        let total = ranges
            .iter()
            .try_fold(0_u64, |total, range| total.checked_add(range.len))?;
        if total > max_bytes {
            return None;
        }
        ranges
            .iter()
            .map(|range| self.0.resolve(range.offset, range.len))
            .collect()
    }

    #[must_use]
    pub fn read(&self, sources: &[GuestRange]) -> Option<Vec<u8>> {
        let runs = self.resolve_within(MAX_GUEST_COPY_BYTES, sources)?;
        let mut bytes = Vec::new();
        append_runs(&runs, &mut bytes);
        Some(bytes)
    }

    /// Reads a ring index or flags, ordered after this device's earlier publications and before
    /// its later reads. The guest must align it, as virtio requires.
    #[must_use]
    pub fn read_u16(&self, offset: u64) -> Option<u16> {
        let index = self.0.resolve_u16(offset)?;
        // Queue notification suppression must observe interrupt reenabling after used publication.
        fence(Ordering::SeqCst);
        // A descriptor or payload must not be read before the index that publishes it.
        Some(u16::from_le(index.load(Ordering::Acquire)))
    }

    /// Fills the front of `targets`; refused when they cannot take all of `bytes`.
    #[must_use]
    pub fn write(&self, targets: &[GuestRange], bytes: &[u8]) -> Option<()> {
        let runs = self.resolve_within(MAX_GUEST_COPY_BYTES, targets)?;
        if bytes.len() > total_len(&runs) {
            return None;
        }
        // Used-ring publication must follow the completed payload and ring entries.
        fence(Ordering::Release);
        write_runs(&runs, 0, bytes);
        Some(())
    }
}

/// Copies `bytes` over the guest runs from their byte `start` on, and returns how many fit.
pub(crate) fn write_runs(runs: &[&[AtomicU8]], start: usize, bytes: &[u8]) -> usize {
    let mut written = 0;
    for run in runs_after(runs, start) {
        written += copy_to_guest(run, &bytes[written..]);
    }
    written
}

pub(crate) fn append_runs(runs: &[&[AtomicU8]], target: &mut Vec<u8>) {
    for run in runs {
        append_from_guest(run, target);
    }
}

#[cfg(kani)]
pub(crate) mod proofs;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn guest_bytes(bytes: &[u8]) -> Vec<AtomicU8> {
        bytes.iter().copied().map(AtomicU8::new).collect()
    }

    pub(crate) fn host_bytes(guest: &[AtomicU8]) -> Vec<u8> {
        let mut bytes = Vec::new();
        append_from_guest(guest, &mut bytes);
        bytes
    }
}
