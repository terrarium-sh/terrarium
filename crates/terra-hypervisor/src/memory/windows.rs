use windows_sys::Win32::System::Memory::{
    DiscardVirtualMemory, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc,
    VirtualFree,
};
use windows_sys::Win32::System::SystemInformation::{GetSystemInfo, SYSTEM_INFO};

use super::DiscardError;
use super::allocations::{Allocation, Backing};

impl Backing {
    #[allow(clippy::unused_self, unsafe_code)]
    pub(super) fn discard_host_pages(
        &self,
        _guest_address: u64,
        address: *mut u8,
        len: usize,
    ) -> Result<(), DiscardError> {
        // SAFETY: `GuestMemory::discard` confines this full page range to the allocation.
        let result = unsafe { DiscardVirtualMemory(address.cast(), len) };
        (result == 0).ok_or(DiscardError::Io)
    }

    #[allow(unsafe_code)]
    pub(super) fn host_page_bytes() -> usize {
        let mut info = core::mem::MaybeUninit::<SYSTEM_INFO>::zeroed();
        // SAFETY: GetSystemInfo initializes SYSTEM_INFO at this valid pointer.
        unsafe {
            GetSystemInfo(info.as_mut_ptr());
            info.assume_init().dwPageSize as usize
        }
    }
}

impl Allocation {
    #[allow(unsafe_code)]
    pub(super) fn new(guest_base: u64, size: usize) -> Option<Self> {
        // SAFETY: VirtualAlloc allocates a new writable mapping or returns null.
        let address = unsafe {
            VirtualAlloc(
                core::ptr::null(),
                size,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_READWRITE,
            )
        };
        Some(Self {
            address: core::ptr::NonNull::new(address.cast())?,
            size,
            guest_base,
        })
    }
}

impl Drop for Allocation {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        // SAFETY: Backing owns this VirtualAlloc allocation.
        unsafe {
            VirtualFree(self.address.as_ptr().cast(), 0, MEM_RELEASE);
        }
    }
}
