//! Guest-memory policy and bounded access.

use crate::component::bindings::memory::{ReadRange, WriteRange};
use terra_hypervisor::memory::{
    DiscardError, GuestMemory, MemoryError as PlatformMemoryError, MemoryRange,
};

use std::sync::atomic::{Ordering, fence};
use terra_limits::MAX_SINGLE_GUEST_COPY_BYTES;
use terra_limits::{MAX_BATCH_GUEST_COPY_BYTES, MAX_BATCH_GUEST_COPY_RANGES};
use terra_limits::{MAX_RECLAIM_REPORT_BYTES, MAX_RECLAIM_REPORT_RANGES, RAM_PAGE_SIZE};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryError {
    OutOfRange,
    TooLarge,
    Unmapped,
}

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

/// Bounded guest-memory access. Every range is checked for arithmetic
/// overflow, mapping, and aggregate limits before anything is copied, so a
/// compromised device cannot reach host memory through a crafted offset.
pub struct BoundedMemory<'a> {
    ram: &'a GuestRam,
}

impl<'a> BoundedMemory<'a> {
    #[must_use]
    pub const fn new(ram: &'a GuestRam) -> Self {
        Self { ram }
    }

    fn copy_len(len: u64) -> Result<usize, MemoryError> {
        if len > MAX_SINGLE_GUEST_COPY_BYTES {
            return Err(MemoryError::TooLarge);
        }
        usize::try_from(len).map_err(|_| MemoryError::TooLarge)
    }

    pub fn read(&self, offset: u64, len: u64) -> Result<Vec<u8>, MemoryError> {
        let len = Self::copy_len(len)?;
        // Queue notification suppression must observe interrupt reenabling after used publication.
        fence(Ordering::SeqCst);
        self.ram
            .memory()
            .read(offset, len)
            .map_err(map_memory_error)
    }

    fn check_batch_count(count: usize) -> Result<(), MemoryError> {
        if count > MAX_BATCH_GUEST_COPY_RANGES {
            return Err(MemoryError::TooLarge);
        }
        Ok(())
    }

    pub(crate) fn read_ranges(&self, ranges: &[ReadRange]) -> Result<Vec<u8>, MemoryError> {
        Self::check_batch_count(ranges.len())?;
        let mut total = 0_u64;
        let mut resolved = Vec::with_capacity(ranges.len());
        for range in ranges {
            Self::copy_len(range.len)?;
            total += range.len;
            if total > MAX_BATCH_GUEST_COPY_BYTES {
                return Err(MemoryError::TooLarge);
            }
            resolved.push(
                self.ram
                    .memory()
                    .resolve_range(range.offset, range.len)
                    .map_err(map_memory_error)?,
            );
        }
        // The loop admits at most `MAX_BATCH_GUEST_COPY_BYTES`, so the cast is lossless.
        #[allow(clippy::cast_possible_truncation)]
        let mut bytes = Vec::with_capacity(total as usize);
        fence(Ordering::SeqCst);
        for range in resolved {
            self.ram
                .memory()
                .read_resolved_append(range, &mut bytes)
                .map_err(map_memory_error)?;
        }
        Ok(bytes)
    }

    pub fn write(&self, offset: u64, data: &[u8]) -> Result<(), MemoryError> {
        Self::copy_len(data.len() as u64)?;
        // Used-ring publication must follow the completed payload and ring entries.
        fence(Ordering::Release);
        self.ram
            .memory()
            .write(offset, data)
            .map_err(map_memory_error)
    }

    pub(crate) fn write_ranges(&self, ranges: &[WriteRange]) -> Result<(), MemoryError> {
        Self::check_batch_count(ranges.len())?;
        let mut total = 0_u64;
        let mut resolved = Vec::with_capacity(ranges.len());
        for range in ranges {
            let len = range.data.len() as u64;
            Self::copy_len(len)?;
            total += len;
            if total > MAX_BATCH_GUEST_COPY_BYTES {
                return Err(MemoryError::TooLarge);
            }
            resolved.push(
                self.ram
                    .memory()
                    .resolve_range(range.offset, len)
                    .map_err(map_memory_error)?,
            );
        }
        for (resolved, range) in resolved.into_iter().zip(ranges) {
            // Each range publishes after the ones before it, as `write` does: a used-ring index
            // must not become visible before its entries.
            fence(Ordering::Release);
            self.ram
                .memory()
                .write_resolved(resolved, &range.data)
                .map_err(map_memory_error)?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReclaimError {
    Invalid,
    Unsupported,
    TooLarge,
    Io,
}

impl GuestRam {
    fn check_discard_count(count: usize) -> Result<(), ReclaimError> {
        if count > MAX_RECLAIM_REPORT_RANGES {
            return Err(ReclaimError::TooLarge);
        }
        Ok(())
    }

    pub fn discard(&self, ranges: &[MemoryRange]) -> Result<(), ReclaimError> {
        validate_ranges(self, ranges)?;
        self.memory().discard(ranges).map_err(map_discard_error)
    }
}

fn validate_ranges(ram: &GuestRam, ranges: &[MemoryRange]) -> Result<(), ReclaimError> {
    GuestRam::check_discard_count(ranges.len())?;

    let mut total: u64 = 0;
    for range in ranges {
        if range.len == 0 || range.addr % RAM_PAGE_SIZE != 0 || range.len % RAM_PAGE_SIZE != 0 {
            return Err(ReclaimError::Invalid);
        }
        total = total.checked_add(range.len).ok_or(ReclaimError::TooLarge)?;
        if total > MAX_RECLAIM_REPORT_BYTES {
            return Err(ReclaimError::TooLarge);
        }
        if !ram.memory().contains_range(range.addr, range.len) {
            return Err(ReclaimError::Invalid);
        }
    }
    Ok(())
}

const fn map_memory_error(error: PlatformMemoryError) -> MemoryError {
    match error {
        PlatformMemoryError::OutOfRange => MemoryError::OutOfRange,
        PlatformMemoryError::Unmapped => MemoryError::Unmapped,
    }
}

const fn map_discard_error(error: DiscardError) -> ReclaimError {
    match error {
        DiscardError::Invalid => ReclaimError::Invalid,
        DiscardError::Unsupported => ReclaimError::Unsupported,
        DiscardError::Io => ReclaimError::Io,
    }
}

#[cfg(kani)]
pub(crate) mod proofs;

#[cfg(test)]
mod tests {
    use super::*;

    /// The proofs stop at five ranges; a batch of exactly the range limit is accepted in both
    /// directions, and a full single-copy range fills a quarter of the batch limit.
    #[test]
    fn batches_at_the_range_limit_are_accepted() {
        let ram = GuestRam::new(128 * 1024).expect("RAM");
        let memory = BoundedMemory::new(&ram);
        let reads = vec![ReadRange { offset: 0, len: 1 }; MAX_BATCH_GUEST_COPY_RANGES];
        assert_eq!(
            memory.read_ranges(&reads).unwrap().len(),
            MAX_BATCH_GUEST_COPY_RANGES
        );
        let writes = vec![
            WriteRange {
                offset: 0,
                data: b"x".to_vec(),
            };
            MAX_BATCH_GUEST_COPY_RANGES
        ];
        memory.write_ranges(&writes).unwrap();
        let full = vec![
            ReadRange {
                offset: 0,
                len: MAX_SINGLE_GUEST_COPY_BYTES,
            };
            4
        ];
        assert_eq!(
            memory.read_ranges(&full).unwrap().len(),
            usize::try_from(MAX_BATCH_GUEST_COPY_BYTES).unwrap()
        );
    }

    /// The proofs stub the native discard, so this test runs a batch of exactly the byte limit
    /// through the real one, twice: the limit applies to each batch.
    #[test]
    fn discard_limit_applies_to_each_batch() {
        let ram = GuestRam::new(2 * MAX_RECLAIM_REPORT_BYTES).expect("RAM");
        let result = ram.discard(&[MemoryRange {
            addr: 0,
            len: MAX_RECLAIM_REPORT_BYTES,
        }]);
        #[cfg(target_os = "macos")]
        if result == Err(ReclaimError::Unsupported) {
            return;
        }
        result.expect("first discard");
        ram.discard(&[MemoryRange {
            addr: MAX_RECLAIM_REPORT_BYTES,
            len: MAX_RECLAIM_REPORT_BYTES,
        }])
        .expect("second discard");
    }
}
