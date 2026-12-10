use vm_memory::{
    Bytes, GuestAddress, GuestMemoryBackend, GuestMemoryMmap, GuestMemoryRegion, GuestRegionMmap,
    MemoryRegionAddress, MmapRegion,
};

use super::{DiscardError, MemoryError, MemoryRange};

/// Host transparent huge page size on 4 KiB-page kernels. Guest RAM starts on one, so each guest
/// 2 MiB frame is one host huge page: the hypervisor maps it whole, and reclaiming the frame frees
/// it, not two halves.
pub(super) const HUGE_PAGE_BYTES: usize = 2 << 20;
const RAM_PROTECTION: i32 = libc::PROT_READ | libc::PROT_WRITE;
const RAM_FLAGS: i32 = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;

pub(super) struct Backing {
    memory: GuestMemoryMmap<()>,
    _mappings: Vec<Mapping>,
}

/// One guest RAM region's anonymous mapping, unmapped on drop.
struct Mapping {
    address: usize,
    len: usize,
}

impl Mapping {
    #[allow(unsafe_code)]
    fn new_huge_page_aligned(len: usize) -> Option<Self> {
        let len = len.checked_next_multiple_of(rustix::param::page_size())?;
        let reserved = len.checked_add(HUGE_PAGE_BYTES)?;
        // SAFETY: a new anonymous mapping aliases no Rust object.
        let address = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                reserved,
                RAM_PROTECTION,
                RAM_FLAGS,
                -1,
                0,
            )
        };
        if address == libc::MAP_FAILED {
            return None;
        }
        let address = address as usize;
        let start = address.next_multiple_of(HUGE_PAGE_BYTES);
        // A failed trim leaves only untouched, unreserved address space mapped.
        // SAFETY: both trims lie inside the reservation above and outside the kept range.
        unsafe {
            libc::munmap(address as *mut libc::c_void, start - address);
            libc::munmap(
                (start + len) as *mut libc::c_void,
                address + reserved - start - len,
            );
        }
        // Opts guest RAM back into transparent huge pages where terra limits them to advised
        // memory; failure only costs TLB reach, so it is ignored.
        // SAFETY: MADV_HUGEPAGE changes only how the kernel backs the kept range, never its contents.
        #[cfg(target_os = "linux")]
        unsafe {
            libc::madvise(start as *mut libc::c_void, len, libc::MADV_HUGEPAGE);
        }
        Some(Self {
            address: start,
            len,
        })
    }
}

impl Drop for Mapping {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        // SAFETY: this mapping belongs to the backing being dropped, whose regions go first.
        unsafe {
            libc::munmap(self.address as *mut libc::c_void, self.len);
        }
    }
}

impl Backing {
    #[allow(unsafe_code)]
    pub(super) fn new(sorted_ranges: &[(u64, usize)]) -> Option<Self> {
        let mappings = sorted_ranges
            .iter()
            .map(|&(_, size)| Mapping::new_huge_page_aligned(size))
            .collect::<Option<Vec<_>>>()?;
        let regions = sorted_ranges
            .iter()
            .zip(&mappings)
            .map(|(&(base, size), mapping)| {
                // SAFETY: `mapping` spans at least `size` bytes and lives as long as this backing.
                let region = unsafe {
                    MmapRegion::<()>::build_raw(
                        mapping.address as *mut u8,
                        size,
                        RAM_PROTECTION,
                        RAM_FLAGS,
                    )
                }
                .ok()?;
                GuestRegionMmap::new(region, GuestAddress(base))
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            memory: GuestMemoryMmap::from_regions(regions).ok()?,
            _mappings: mappings,
        })
    }

    pub(super) fn ranges(&self) -> impl Iterator<Item = MemoryRange> + '_ {
        self.memory.iter().map(|region| MemoryRange {
            addr: region.start_addr().0,
            len: region.len(),
        })
    }

    pub(super) fn contains(&self, addr: u64, len: u64) -> bool {
        usize::try_from(len).is_ok_and(|len| self.memory.check_range(GuestAddress(addr), len))
    }

    pub(super) fn read_append(
        &self,
        addr: u64,
        len: usize,
        bytes: &mut Vec<u8>,
    ) -> Result<(), MemoryError> {
        self.memory
            .write_all_volatile_to(GuestAddress(addr), bytes, len)
            .map_err(|_| MemoryError::Unmapped)
    }

    pub(super) fn write(&self, addr: u64, bytes: &[u8]) -> Result<(), MemoryError> {
        self.memory
            .write_slice(bytes, GuestAddress(addr))
            .map_err(|_| MemoryError::Unmapped)
    }

    /// Host address of `addr`, or `None` when `addr..addr + len` leaves the region holding `addr`.
    pub(super) fn host_address_within_region(&self, addr: u64, len: u64) -> Option<*mut u8> {
        let region = self.memory.find_region(GuestAddress(addr))?;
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
