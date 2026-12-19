use super::DiscardError;
use super::allocations::{Allocation, Backing};

/// Host transparent huge page size on 4 KiB-page kernels. Guest RAM starts on one, so each guest
/// 2 MiB frame is one host huge page: the hypervisor maps it whole, and reclaiming the frame frees
/// it, not two halves.
pub(super) const HUGE_PAGE_BYTES: usize = 2 << 20;

impl Allocation {
    #[allow(unsafe_code)]
    pub(super) fn new(guest_base: u64, size: usize) -> Option<Self> {
        let len = size.checked_next_multiple_of(Backing::host_page_bytes())?;
        let reserved = len.checked_add(HUGE_PAGE_BYTES)?;
        // SAFETY: a new anonymous mapping aliases no Rust object.
        let address = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                reserved,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        if address == libc::MAP_FAILED {
            return None;
        }
        let raw = address.cast::<u8>();
        let align_offset = raw.addr().next_multiple_of(HUGE_PAGE_BYTES) - raw.addr();
        let start = raw.wrapping_add(align_offset);
        let trailing = reserved - align_offset - len;
        // A failed trim leaves only untouched, unreserved address space mapped.
        // SAFETY: both trims lie inside the reservation above and outside the kept range.
        unsafe {
            if align_offset > 0 {
                libc::munmap(raw.cast(), align_offset);
            }
            if trailing > 0 {
                libc::munmap(start.wrapping_add(len).cast(), trailing);
            }
        }
        // Opts guest RAM back into transparent huge pages where terra limits them to advised
        // memory; failure only costs TLB reach, so it is ignored.
        // SAFETY: MADV_HUGEPAGE changes only how the kernel backs the kept range, never its contents.
        #[cfg(target_os = "linux")]
        unsafe {
            libc::madvise(start.cast(), len, libc::MADV_HUGEPAGE);
        }
        Some(Self {
            address: core::ptr::NonNull::new(start)?,
            size,
            guest_base,
        })
    }
}

impl Drop for Allocation {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        // munmap removes every page holding part of the range, so the rounded-up tail goes too.
        // SAFETY: Backing owns this mapping and drops it with the last guest RAM handle.
        unsafe {
            libc::munmap(self.address.as_ptr().cast(), self.size);
        }
    }
}

impl Backing {
    pub(super) fn host_page_bytes() -> usize {
        rustix::param::page_size()
    }
}

#[cfg(target_os = "macos")]
impl Backing {
    pub(super) fn mark_hypervisor_mapped(&self) {
        self.is_hypervisor_mapped
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    #[allow(unsafe_code)]
    pub(super) fn discard_host_pages(
        &self,
        guest_address: u64,
        address: *mut u8,
        len: usize,
    ) -> Result<(), DiscardError> {
        // Discarded pages that Hypervisor.framework still maps stay charged to this process.
        if self
            .is_hypervisor_mapped
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            crate::hvf::unmap_guest_ram(guest_address, len).map_err(|_| DiscardError::Io)?;
            let discarded = Self::advise_discard(address, len);
            // SAFETY: `GuestMemory::discard_host_range` keeps this range inside the VM's own RAM
            // at its own guest address, and the VM's machine holds that RAM until it is destroyed.
            if let Err(error) = unsafe { crate::hvf::map_guest_ram(address, guest_address, len) } {
                // The guest would read zeros and lose writes in the hole, so the VM stops.
                log::error!(
                    "guest RAM {guest_address:#x}+{len:#x} could not be remapped after a discard: {error}"
                );
                std::process::abort();
            }
            return discarded;
        }
        Self::advise_discard(address, len)
    }

    #[allow(unsafe_code)]
    fn advise_discard(address: *mut u8, len: usize) -> Result<(), DiscardError> {
        // SAFETY: `GuestMemory::discard` confines this full page range to the mapping.
        if unsafe { libc::madvise(address.cast(), len, libc::MADV_ZERO) } != 0 {
            return Err(Self::discard_error());
        }
        // Zeroed macOS pages stay charged to the process until marked reusable.
        // SAFETY: the same range as above.
        if unsafe { libc::madvise(address.cast(), len, libc::MADV_FREE_REUSABLE) } != 0 {
            return Err(Self::discard_error());
        }
        Ok(())
    }

    fn discard_error() -> DiscardError {
        if matches!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ENOTSUP | libc::EINVAL)
        ) {
            DiscardError::Unsupported
        } else {
            DiscardError::Io
        }
    }
}

#[cfg(not(target_os = "macos"))]
impl Backing {
    #[allow(clippy::unused_self, unsafe_code)]
    pub(super) fn discard_host_pages(
        &self,
        _guest_address: u64,
        address: *mut u8,
        len: usize,
    ) -> Result<(), DiscardError> {
        // SAFETY: `GuestMemory::discard` confines this full page range to the mapping.
        let zeroed = unsafe { libc::madvise(address.cast(), len, libc::MADV_DONTNEED) };
        (zeroed == 0).ok_or(DiscardError::Io)
    }
}
