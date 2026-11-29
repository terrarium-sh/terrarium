use vm_memory::{
    Bytes, GuestAddress, GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion,
    MemoryRegionAddress,
};

use super::{DiscardError, MemoryError, MemoryRange};

pub(super) struct Backing(GuestMemoryMmap<()>);

impl Backing {
    pub(super) fn new(sorted_ranges: &[(u64, usize)]) -> Option<Self> {
        let ranges: Vec<_> = sorted_ranges
            .iter()
            .map(|&(base, size)| (GuestAddress(base), size))
            .collect();
        let backing = Self(GuestMemoryMmap::from_ranges(&ranges).ok()?);
        #[cfg(target_os = "linux")]
        backing.advise_huge_pages();
        Some(backing)
    }

    /// Opts guest RAM back into transparent huge pages where terra limits them to advised
    /// memory; failure only costs TLB reach, so it is ignored.
    #[cfg(target_os = "linux")]
    #[allow(unsafe_code)]
    fn advise_huge_pages(&self) {
        for region in self.0.iter() {
            let Ok(address) = region.get_host_address(MemoryRegionAddress(0)) else {
                continue;
            };
            let Ok(len) = usize::try_from(region.len()) else {
                continue;
            };
            // SAFETY: the range is exactly one region's live mapping, and MADV_HUGEPAGE changes
            // only how the kernel backs it, never its contents.
            unsafe {
                libc::madvise(address.cast(), len, libc::MADV_HUGEPAGE);
            }
        }
    }

    pub(super) fn ranges(&self) -> impl Iterator<Item = MemoryRange> + '_ {
        self.0.iter().map(|region| MemoryRange {
            addr: region.start_addr().0,
            len: region.len(),
        })
    }

    pub(super) fn contains(&self, addr: u64, len: u64) -> bool {
        usize::try_from(len).is_ok_and(|len| self.0.check_range(GuestAddress(addr), len))
    }

    pub(super) fn read_append(
        &self,
        addr: u64,
        len: usize,
        bytes: &mut Vec<u8>,
    ) -> Result<(), MemoryError> {
        self.0
            .write_all_volatile_to(GuestAddress(addr), bytes, len)
            .map_err(|_| MemoryError::Unmapped)
    }

    pub(super) fn write(&self, addr: u64, bytes: &[u8]) -> Result<(), MemoryError> {
        self.0
            .write_slice(bytes, GuestAddress(addr))
            .map_err(|_| MemoryError::Unmapped)
    }

    /// Host address of `addr`, or `None` when `addr..addr + len` leaves the region holding `addr`.
    pub(super) fn host_address_within_region(&self, addr: u64, len: u64) -> Option<*mut u8> {
        let region = self.0.find_region(GuestAddress(addr))?;
        let offset = addr.checked_sub(region.start_addr().0)?;
        if addr.checked_add(len)? > region.last_addr().0.checked_add(1)? {
            return None;
        }
        region.get_host_address(MemoryRegionAddress(offset)).ok()
    }

    #[allow(unsafe_code)]
    pub(super) fn discard_host_pages(address: *mut u8, len: usize) -> Result<(), DiscardError> {
        // SAFETY: `GuestMemory::discard` confines this full page range to the mapping.
        let zeroed = unsafe {
            libc::madvise(
                address.cast(),
                len,
                #[cfg(target_os = "macos")]
                libc::MADV_ZERO,
                #[cfg(not(target_os = "macos"))]
                libc::MADV_DONTNEED,
            )
        };
        if zeroed != 0 {
            return Err(Self::discard_error());
        }
        // Zeroed macOS pages stay charged to the process until marked reusable.
        // SAFETY: the same range as above.
        #[cfg(target_os = "macos")]
        if unsafe { libc::madvise(address.cast(), len, libc::MADV_FREE_REUSABLE) } != 0 {
            return Err(Self::discard_error());
        }
        Ok(())
    }

    fn discard_error() -> DiscardError {
        #[cfg(target_os = "macos")]
        if matches!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ENOTSUP | libc::EINVAL)
        ) {
            return DiscardError::Unsupported;
        }
        DiscardError::Io
    }

    pub(super) fn host_page_bytes() -> usize {
        rustix::param::page_size()
    }
}
