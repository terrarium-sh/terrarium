//! Guest RAM held as one host allocation per region, with every copy confined to one allocation.

use core::mem::MaybeUninit;
use core::ops::Range;
use core::sync::atomic::{AtomicU8, AtomicU16, AtomicU32, AtomicU64, Ordering};

use super::{MemoryError, MemoryRange};

const WORD_BYTES: usize = size_of::<u64>();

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

// SAFETY: Backing exposes no Rust references into the allocations.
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

    #[allow(unsafe_code)]
    pub(super) fn read_resolved_append(
        &self,
        allocation_index: usize,
        offset: usize,
        len: usize,
        bytes: &mut Vec<u8>,
    ) -> Result<(), MemoryError> {
        let guest = self.resolved_bytes(allocation_index, offset, len)?;
        bytes.reserve(len);
        // SAFETY: `resolved_bytes` confines `0..len` to one allocation.
        unsafe { read_from(guest, &mut bytes.spare_capacity_mut()[..len]) };
        // SAFETY: `read_from` initialized all `len` bytes past the old length.
        unsafe { bytes.set_len(bytes.len() + len) };
        Ok(())
    }

    /// Stores `bytes` with relaxed atomic stores, since vCPUs may access guest RAM concurrently.
    #[allow(unsafe_code)]
    pub(super) fn write_resolved(
        &self,
        allocation_index: usize,
        offset: usize,
        bytes: &[u8],
    ) -> Result<(), MemoryError> {
        let guest = self.resolved_bytes(allocation_index, offset, bytes.len())?;
        let (head, words) = split_at_words(guest, bytes.len());
        let tail = head + words * WORD_BYTES;
        for (index, width) in fields(guest, 0..head).chain(fields(guest, tail..bytes.len())) {
            // SAFETY: `resolved_bytes` confines `index..index + width` to the allocation, and
            // `access_width` aligns the field.
            unsafe { store_field(guest.add(index), &bytes[index..index + width]) };
        }
        let (whole_words, _) = bytes[head..tail].as_chunks::<WORD_BYTES>();
        for (word, value) in whole_words.iter().enumerate() {
            // SAFETY: as above, and `split_at_words` aligns the guest word.
            let guest_word =
                unsafe { AtomicU64::from_ptr(guest.add(head + word * WORD_BYTES).cast()) };
            guest_word.store(u64::from_ne_bytes(*value), Ordering::Relaxed);
        }
        Ok(())
    }

    fn resolved_bytes(
        &self,
        allocation_index: usize,
        offset: usize,
        len: usize,
    ) -> Result<*mut u8, MemoryError> {
        let allocation = self
            .allocations
            .get(allocation_index)
            .ok_or(MemoryError::Unmapped)?;
        let end = offset.checked_add(len).ok_or(MemoryError::Unmapped)?;
        if end > allocation.size {
            return Err(MemoryError::Unmapped);
        }
        Ok(allocation.address.as_ptr().wrapping_add(offset))
    }

    pub(super) fn host_address_within_region(&self, addr: u64, len: u64) -> Option<*mut u8> {
        let (allocation_index, offset) = self.resolve_region(addr, len)?;
        Some(
            self.allocations[allocation_index]
                .address
                .as_ptr()
                .wrapping_add(offset),
        )
    }

    pub(super) fn resolve_region(&self, addr: u64, len: u64) -> Option<(usize, usize)> {
        self.allocations
            .iter()
            .enumerate()
            .find_map(|(index, allocation)| {
                let offset = offset_in_region(allocation.guest_base, allocation.size, addr, len)?;
                Some((index, offset))
            })
    }
}

/// Fills `target` with relaxed atomic loads, since vCPUs may write guest RAM concurrently.
///
/// # Safety
///
/// `guest..guest + target.len()` must lie in one allocation.
#[allow(unsafe_code)]
unsafe fn read_from(guest: *mut u8, target: &mut [MaybeUninit<u8>]) {
    let (head, words) = split_at_words(guest, target.len());
    let tail = head + words * WORD_BYTES;
    for (index, width) in fields(guest, 0..head).chain(fields(guest, tail..target.len())) {
        // SAFETY: the caller confines `index..index + width` to the allocation, and
        // `access_width` aligns the field.
        let field = unsafe { load_field(guest.add(index), width) };
        for (slot, byte) in target[index..index + width].iter_mut().zip(field) {
            slot.write(byte);
        }
    }
    let (whole_words, _) = target[head..tail].as_chunks_mut::<WORD_BYTES>();
    for (word, value) in whole_words.iter_mut().enumerate() {
        // SAFETY: as above, and `split_at_words` aligns the guest word.
        let guest_word = unsafe { AtomicU64::from_ptr(guest.add(head + word * WORD_BYTES).cast()) };
        *value = guest_word
            .load(Ordering::Relaxed)
            .to_ne_bytes()
            .map(MaybeUninit::new);
    }
}

pub(super) fn offset_in_region(base: u64, size: usize, addr: u64, len: u64) -> Option<usize> {
    let offset = addr.checked_sub(base)?;
    if offset.checked_add(len)? > u64::try_from(size).ok()? {
        return None;
    }
    usize::try_from(offset).ok()
}

/// The bytes before `guest`'s first aligned word, and the whole aligned words after them, in a
/// copy of `len` bytes.
fn split_at_words(guest: *const u8, len: usize) -> (usize, usize) {
    let head = guest.addr().wrapping_neg() % WORD_BYTES;
    if head >= len {
        return (len, 0);
    }
    (head, (len - head) / WORD_BYTES)
}

/// The fields that cover `range` of a copy at `guest`, as `(index, width)`, each the widest
/// naturally aligned access that fits, so a guest's aligned 2-, 4- or 8-byte field never tears.
fn fields(guest: *const u8, range: Range<usize>) -> impl Iterator<Item = (usize, usize)> {
    let mut index = range.start;
    core::iter::from_fn(move || {
        (index < range.end).then(|| {
            let width = access_width(guest.addr().wrapping_add(index), range.end - index);
            index += width;
            (index - width, width)
        })
    })
}

/// The largest power of two up to a word that divides `address` and fits `remaining`, else 1.
fn access_width(address: usize, remaining: usize) -> usize {
    let mut width = WORD_BYTES;
    while width > 1 && (!address.is_multiple_of(width) || width > remaining) {
        width /= 2;
    }
    width
}

/// Loads the `width`-byte field at `guest` in one access; the bytes past `width` are zero.
///
/// # Safety
///
/// `guest..guest + width` must lie in one allocation, with `guest` aligned to `width`. Another
/// host thread touching the same bytes with a different width is undefined in Rust's model; it
/// is accepted because x86 and aarch64 define it.
#[allow(unsafe_code)]
unsafe fn load_field(guest: *mut u8, width: usize) -> [u8; WORD_BYTES] {
    let mut field = [0; WORD_BYTES];
    // SAFETY: the caller's contract.
    unsafe {
        match width {
            1 => field[0] = AtomicU8::from_ptr(guest).load(Ordering::Relaxed),
            2 => field[..2].copy_from_slice(
                &AtomicU16::from_ptr(guest.cast())
                    .load(Ordering::Relaxed)
                    .to_ne_bytes(),
            ),
            4 => field[..4].copy_from_slice(
                &AtomicU32::from_ptr(guest.cast())
                    .load(Ordering::Relaxed)
                    .to_ne_bytes(),
            ),
            8 => {
                field = AtomicU64::from_ptr(guest.cast())
                    .load(Ordering::Relaxed)
                    .to_ne_bytes();
            }
            _ => unreachable!("access_width returns 1, 2, 4 or 8"),
        }
    }
    field
}

/// Stores `field` at `guest` in one access of its width.
///
/// # Safety
///
/// As for [`load_field`], with `field.len()` as the width.
#[allow(unsafe_code)]
unsafe fn store_field(guest: *mut u8, field: &[u8]) {
    let mut word = [0; WORD_BYTES];
    word[..field.len()].copy_from_slice(field);
    let [b0, b1, b2, b3, ..] = word;
    // SAFETY: the caller's contract.
    unsafe {
        match field.len() {
            1 => AtomicU8::from_ptr(guest).store(b0, Ordering::Relaxed),
            2 => AtomicU16::from_ptr(guest.cast())
                .store(u16::from_ne_bytes([b0, b1]), Ordering::Relaxed),
            4 => AtomicU32::from_ptr(guest.cast())
                .store(u32::from_ne_bytes([b0, b1, b2, b3]), Ordering::Relaxed),
            8 => {
                AtomicU64::from_ptr(guest.cast())
                    .store(u64::from_ne_bytes(word), Ordering::Relaxed);
            }
            _ => unreachable!("access_width returns 1, 2, 4 or 8"),
        }
    }
}

#[cfg(kani)]
mod proofs;
