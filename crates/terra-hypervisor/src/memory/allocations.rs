//! Guest RAM held as one host allocation per region, with every copy confined to one allocation.

use core::sync::atomic::{AtomicU8, AtomicU16, AtomicU32, AtomicU64, Ordering};

use super::MemoryRange;

pub(super) struct Backing {
    pub(super) allocations: Vec<Allocation>,
    /// Whether Hypervisor.framework maps this RAM into the VM, so a discard must unmap it first.
    #[cfg(target_os = "macos")]
    pub(super) is_hypervisor_mapped: core::sync::atomic::AtomicBool,
}

pub(super) struct Allocation {
    pub(super) address: core::ptr::NonNull<u8>,
    pub(super) size: usize,
    pub(super) guest_base: u64,
}

// SAFETY: Backing owns stable allocations; access uses atomics.
#[allow(unsafe_code)]
unsafe impl Send for Backing {}

// SAFETY: Backing lends its allocations only as atomics.
#[allow(unsafe_code)]
unsafe impl Sync for Backing {}

impl Backing {
    pub(super) fn new(sorted_ranges: &[(u64, usize)]) -> Option<Self> {
        let allocations = sorted_ranges
            .iter()
            .map(|&(guest_base, size)| Allocation::new(guest_base, size))
            .collect::<Option<Vec<_>>>()?;
        Some(Self::from_allocations(allocations))
    }

    pub(super) fn from_allocations(allocations: Vec<Allocation>) -> Self {
        Self {
            allocations,
            #[cfg(target_os = "macos")]
            is_hypervisor_mapped: core::sync::atomic::AtomicBool::new(false),
        }
    }

    pub(super) fn ranges(&self) -> impl Iterator<Item = MemoryRange> + '_ {
        self.allocations.iter().map(|allocation| MemoryRange {
            addr: allocation.guest_base,
            len: allocation.size as u64,
        })
    }

    /// The host bytes of a guest range that one allocation holds whole.
    #[allow(unsafe_code)]
    pub(super) fn bytes(&self, addr: u64, len: u64) -> Option<&[AtomicU8]> {
        let host = self.host_address_within_region(addr, len)?;
        // One allocation holds the range, and its size is a usize, so the cast is lossless.
        #[allow(clippy::cast_possible_truncation)]
        let len = len as usize;
        // SAFETY: the allocation holds `len` bytes at `host` and lives as long as `self`, and
        // guest RAM is only accessed atomically.
        Some(unsafe { core::slice::from_raw_parts(host.cast::<AtomicU8>(), len) })
    }

    #[allow(unsafe_code)]
    pub(super) fn field_u16(&self, addr: u64) -> Option<&AtomicU16> {
        // SAFETY: any two bytes are a valid `AtomicU16`.
        match unsafe { self.bytes(addr, 2)?.align_to() } {
            ([], [field], []) => Some(field),
            _ => None,
        }
    }

    pub(super) fn host_address_within_region(&self, addr: u64, len: u64) -> Option<*mut u8> {
        self.allocations.iter().find_map(|allocation| {
            let offset = offset_in_region(allocation.guest_base, allocation.size, addr, len)?;
            Some(allocation.address.as_ptr().wrapping_add(offset))
        })
    }
}

/// Appends all of the guest bytes to `target`.
pub fn append_from_guest(guest: &[AtomicU8], target: &mut Vec<u8>) {
    let old_len = target.len();
    target.resize(old_len + guest.len(), 0);
    load_u64s(guest, &mut target[old_len..]);
}

/// Copies `bytes` over guest bytes up to the shorter length, and returns that length.
pub fn copy_to_guest(guest: &[AtomicU8], bytes: &[u8]) -> usize {
    let len = guest.len().min(bytes.len());
    store_u64s(&guest[..len], &bytes[..len]);
    len
}

/// Defines a load and a store between equally long guest and host bytes. Each aligned `$field`
/// moves in one relaxed atomic access, since vCPUs may use guest RAM concurrently, and the bytes
/// before and after them move in narrower fields.
macro_rules! copies_by_field {
    ($field:ty as $integer:ty: $load:ident, $store:ident; rest: $load_rest:ident, $store_rest:ident) => {
        #[allow(unsafe_code)]
        fn $load(guest: &[AtomicU8], host: &mut [u8]) {
            // SAFETY: any bytes are a valid `$field`. Another host thread touching the same bytes
            // with a different width is undefined in Rust's model; it is accepted because x86 and
            // aarch64 define it.
            let (head, fields, tail) = unsafe { guest.align_to::<$field>() };
            let (host_head, host) = host.split_at_mut(head.len());
            let (host_fields, host_tail) = host.as_chunks_mut();
            $load_rest(head, host_head);
            for (field, host) in fields.iter().zip(host_fields) {
                *host = field.load(Ordering::Relaxed).to_ne_bytes();
            }
            $load_rest(tail, host_tail);
        }

        #[allow(unsafe_code)]
        fn $store(guest: &[AtomicU8], host: &[u8]) {
            // SAFETY: as for the load.
            let (head, fields, tail) = unsafe { guest.align_to::<$field>() };
            let (host_head, host) = host.split_at(head.len());
            let (host_fields, host_tail) = host.as_chunks();
            $store_rest(head, host_head);
            for (field, host) in fields.iter().zip(host_fields) {
                field.store(<$integer>::from_ne_bytes(*host), Ordering::Relaxed);
            }
            $store_rest(tail, host_tail);
        }
    };
}

copies_by_field!(AtomicU64 as u64: load_u64s, store_u64s; rest: load_u32s, store_u32s);
copies_by_field!(AtomicU32 as u32: load_u32s, store_u32s; rest: load_u16s, store_u16s);
copies_by_field!(AtomicU16 as u16: load_u16s, store_u16s; rest: load_bytes, store_bytes);

fn load_bytes(guest: &[AtomicU8], host: &mut [u8]) {
    for (guest, host) in guest.iter().zip(host) {
        *host = guest.load(Ordering::Relaxed);
    }
}

fn store_bytes(guest: &[AtomicU8], host: &[u8]) {
    for (guest, host) in guest.iter().zip(host) {
        guest.store(*host, Ordering::Relaxed);
    }
}

pub(super) fn offset_in_region(base: u64, size: usize, addr: u64, len: u64) -> Option<usize> {
    let offset = addr.checked_sub(base)?;
    if offset.checked_add(len)? > size as u64 {
        return None;
    }
    usize::try_from(offset).ok()
}

#[cfg(kani)]
mod proofs;
