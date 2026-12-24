//! Native guest RAM allocation and access.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU16};

mod allocations;
#[cfg(target_os = "linux")]
mod huge_pages;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

use allocations::Backing;
pub use allocations::{append_from_guest, copy_to_guest};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MemoryRange {
    pub addr: u64,
    pub len: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DiscardError {
    Invalid,
    Unsupported,
    Io,
}

/// Native RAM mappings shared by the VM and its runtime devices.
#[derive(Clone)]
pub struct GuestMemory {
    backing: Arc<Backing>,
    limit: u64,
}

impl GuestMemory {
    #[must_use]
    pub fn from_layout(layout: terra_limits::RamLayout) -> Option<Self> {
        let ranges = layout
            .regions()
            .map(|region| Some((region.base, usize::try_from(region.size).ok()?)))
            .collect::<Option<Vec<_>>>()?;
        let memory = Self::from_ranges(&ranges)?;
        #[cfg(target_os = "linux")]
        memory
            .backing
            .choose_page_size(huge_pages::estimate_bytes_touched_by_boot(
                memory.mapped_bytes(),
            ));
        Some(memory)
    }

    /// Backs the RAM a booted guest grows into with huge pages if a Linux host has enough of them
    /// free for all guest RAM, and with small pages otherwise.
    pub fn choose_page_size_for_growth(&self) {
        #[cfg(target_os = "linux")]
        self.backing.choose_page_size(self.mapped_bytes());
    }

    /// Allocates the supplied guest-physical mappings.
    #[must_use]
    pub fn from_ranges(ranges: &[(u64, usize)]) -> Option<Self> {
        let mut ranges = ranges.to_vec();
        ranges.sort_unstable_by_key(|(base, _)| *base);
        if ranges.is_empty()
            || ranges
                .iter()
                .any(|&(base, size)| size == 0 || range_end(base, size).is_none())
            || ranges.windows(2).any(|ranges| {
                range_end(ranges[0].0, ranges[0].1).is_none_or(|end| end > ranges[1].0)
            })
        {
            return None;
        }
        let &(last_base, last_size) = ranges.last()?;
        Some(Self {
            backing: Arc::new(Backing::new(&ranges)?),
            limit: range_end(last_base, last_size)?,
        })
    }

    /// Returns the exclusive upper guest address bound.
    #[must_use]
    pub const fn limit(&self) -> u64 {
        self.limit
    }

    #[must_use]
    pub fn mapped_bytes(&self) -> u64 {
        self.backing.ranges().map(|range| range.len).sum()
    }

    /// Returns the guest-physical RAM ranges in ascending address order.
    #[must_use]
    pub fn ranges(&self) -> Vec<MemoryRange> {
        self.backing.ranges().collect()
    }

    /// The host bytes of a guest range, or `None` unless one region holds it whole.
    #[must_use]
    pub fn resolve(&self, addr: u64, len: u64) -> Option<&[AtomicU8]> {
        self.backing.resolve(addr, len)
    }

    /// The aligned 2-byte field at `addr`.
    #[must_use]
    pub fn resolve_u16(&self, addr: u64) -> Option<&AtomicU16> {
        self.backing.resolve_u16(addr)
    }

    #[must_use]
    pub fn contains_range(&self, addr: u64, len: u64) -> bool {
        self.resolve(addr, len).is_some()
    }

    #[must_use]
    pub fn read(&self, addr: u64, len: usize) -> Option<Vec<u8>> {
        let mut bytes = Vec::new();
        append_from_guest(self.resolve(addr, len as u64)?, &mut bytes);
        Some(bytes)
    }

    #[must_use]
    pub fn write(&self, addr: u64, bytes: &[u8]) -> Option<()> {
        copy_to_guest(self.resolve(addr, bytes.len() as u64)?, bytes);
        Some(())
    }

    /// Discards complete host pages after validating the full batch. The guest
    /// must not touch the ranges until this returns: on macOS they leave the VM.
    pub fn discard(&self, ranges: &[MemoryRange]) -> Result<(), DiscardError> {
        let ranges = ranges
            .iter()
            .map(|&range| self.discard_host_range(range))
            .collect::<Result<Vec<_>, _>>()?;
        for (guest_address, host_address, len) in ranges {
            self.backing
                .discard_host_pages(guest_address, host_address, len)?;
        }
        Ok(())
    }

    /// Routes later discards through the Hypervisor.framework VM's mapping.
    #[cfg(target_os = "macos")]
    pub(crate) fn mark_hypervisor_mapped(&self) {
        self.backing.mark_hypervisor_mapped();
    }

    pub(crate) fn host_address(&self, addr: u64) -> Option<*mut u8> {
        self.backing.host_address_within_region(addr, 1)
    }

    /// The guest address, host address and length of the complete host pages in `range`.
    fn discard_host_range(
        &self,
        range: MemoryRange,
    ) -> Result<(u64, *mut u8, usize), DiscardError> {
        if range.len == 0 {
            return Err(DiscardError::Invalid);
        }
        let address = self
            .backing
            .host_address_within_region(range.addr, range.len)
            .ok_or(DiscardError::Invalid)?;
        // One region holds the range, and a region's size is a usize, so the cast is lossless.
        #[allow(clippy::cast_possible_truncation)]
        let length = range.len as usize;
        let (start, length) = full_host_pages(address as usize, length, Backing::host_page_bytes())
            .ok_or(DiscardError::Invalid)?;
        let skipped = (start - address as usize) as u64;
        Ok((range.addr + skipped, start as *mut u8, length))
    }
}

fn range_end(base: u64, size: usize) -> Option<u64> {
    base.checked_add(u64::try_from(size).ok()?)
}

fn full_host_pages(address: usize, len: usize, page: usize) -> Option<(usize, usize)> {
    if page == 0 {
        return None;
    }
    let end = address.checked_add(len)?;
    let start = address.checked_add(page - 1)? / page * page;
    let end = end / page * page;
    (end > start).then(|| (start, end - start))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aliases_share_one_mapping() {
        let first = GuestMemory::from_ranges(&[(0x1000, 0x4000)]).expect("RAM");
        let second = first.clone();
        first.write(0x1200, b"shared").expect("write");
        assert_eq!(second.read(0x1200, 6).expect("read"), b"shared");
    }

    #[test]
    fn ranges_reject_empty_overlapping_and_overflowing_mappings() {
        assert!(GuestMemory::from_ranges(&[]).is_none());
        assert!(GuestMemory::from_ranges(&[(0, 0)]).is_none());
        assert!(GuestMemory::from_ranges(&[(0, 4096), (2048, 4096)]).is_none());
        assert!(GuestMemory::from_ranges(&[(u64::MAX - 1024, 4096)]).is_none());
    }

    #[test]
    fn ranges_are_sorted_and_reported() {
        let memory = GuestMemory::from_ranges(&[(0x2000, 0x1000), (0, 0x1000)]).expect("RAM");
        assert_eq!(
            memory.ranges(),
            [
                MemoryRange {
                    addr: 0,
                    len: 0x1000,
                },
                MemoryRange {
                    addr: 0x2000,
                    len: 0x1000,
                },
            ]
        );
    }

    /// Two regions that touch in guest space are separate host allocations, and one copy never
    /// spans two. `terra_limits` never makes adjacent regions, and the Kani proofs leave them out.
    #[test]
    fn adjacent_regions_refuse_a_range_across_the_seam() {
        let memory = GuestMemory::from_ranges(&[(0, 0x1000), (0x1000, 0x1000)]).expect("RAM");
        assert_eq!(memory.write(0xff0, &[0x42; 32]), None);
        assert_eq!(memory.read(0xff0, 32), None);
        memory.write(0xff0, &[0x42; 16]).expect("write");
        memory.write(0x1000, &[0x42; 16]).expect("write");
        assert!(!memory.contains_range(0x1ff0, 17));
    }

    /// Guest RAM starts on a host huge-page boundary even when its size is not a huge-page
    /// multiple, which the host kernel does not align, nor a host-page multiple, which the
    /// mapping rounds up. A misaligned 2047 MiB box measured 66 partially-mapped huge pages after
    /// reclaim: each reclaimed guest frame split two host huge pages, whose freed halves stay
    /// charged to the host until memory pressure splits them.
    #[cfg(unix)]
    #[test]
    fn guest_ram_starts_on_a_huge_page_boundary() {
        let memory =
            GuestMemory::from_ranges(&[(0, (3 << 20) + 1), (4 << 30, 0x1000)]).expect("RAM");
        for range in memory.ranges() {
            let address = memory.host_address(range.addr).expect("host address") as usize;
            assert!(
                address.is_multiple_of(unix::HUGE_PAGE_BYTES),
                "{range:?} maps at {address:#x}"
            );
            let last = range.addr + range.len - 4;
            memory.write(last, b"tail").expect("write");
            assert_eq!(memory.read(last, 4).expect("read"), b"tail");
        }
    }

    #[cfg(unix)]
    #[test]
    fn discard_zeroes_shared_memory() {
        let page = Backing::host_page_bytes();
        let memory = GuestMemory::from_ranges(&[(0, page * 2)]).expect("RAM");
        let shared = memory.clone();
        memory.write(page as u64, &vec![0x5a; page]).expect("write");
        let result = memory.discard(&[MemoryRange {
            addr: page as u64,
            len: page as u64,
        }]);
        #[cfg(target_os = "macos")]
        if result == Err(DiscardError::Unsupported) {
            return;
        }
        result.expect("discard");
        assert_eq!(shared.read(page as u64, page).expect("read"), vec![0; page]);
    }

    #[test]
    fn discard_does_not_touch_another_mapping() {
        let page = Backing::host_page_bytes();
        let first = GuestMemory::from_ranges(&[(0, page * 2)]).expect("first RAM");
        let second = GuestMemory::from_ranges(&[(0, page)]).expect("second RAM");
        first.write(0, &[0x5a; 64]).expect("write first");
        second.write(0, &[0xa5; 64]).expect("write second");
        let result = first.discard(&[MemoryRange {
            addr: 0,
            len: (page * 2) as u64,
        }]);
        #[cfg(target_os = "macos")]
        if result == Err(DiscardError::Unsupported) {
            return;
        }
        result.expect("discard");
        assert_eq!(second.read(0, 64).expect("read second"), vec![0xa5; 64]);
    }
}

#[cfg(kani)]
pub mod proofs;
