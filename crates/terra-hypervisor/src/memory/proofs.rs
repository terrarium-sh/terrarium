use super::allocations::Allocation;
use super::*;

/// The host page size proofs run with, so that tiny buffers hold whole pages.
pub(super) const PAGE_BYTES: usize = 4;
const REGION_BYTES: usize = 16;
/// Host pages up to 64 KiB, which covers every supported host.
const MAX_PAGE_SHIFT: u32 = 16;
const REGION: u64 = REGION_BYTES as u64;

#[allow(dead_code)]
fn page_bytes() -> usize {
    PAGE_BYTES
}

/// A backing over caller-owned buffers, never dropped, so no OS call frees them.
fn backing_over(regions: &[(u64, *mut u8, usize)]) -> Arc<Backing> {
    let backing = Arc::new(Backing::from_allocations(
        regions
            .iter()
            .map(|&(guest_base, host, size)| Allocation {
                address: core::ptr::NonNull::new(host).expect("buffer address"),
                size,
                guest_base,
            })
            .collect(),
    ));
    std::mem::forget(Arc::clone(&backing));
    backing
}

impl GuestMemory {
    /// One region at `base` over the caller's `host` buffer of `size` bytes, for other crates'
    /// proofs over guest RAM.
    ///
    /// # Safety
    ///
    /// `host` must remain valid for reads and writes of `size` bytes for the returned memory's
    /// lifetime.
    #[must_use]
    #[allow(unsafe_code)]
    pub unsafe fn over_buffer(base: u64, host: *mut u8, size: usize) -> Self {
        let size_u64 = u64::try_from(size).expect("buffer size fits u64");
        Self {
            backing: backing_over(&[(base, host, size)]),
            limit: base.checked_add(size_u64).expect("buffer end fits u64"),
        }
    }
}

/// The two Kani-owned buffers behind guest RAM, as one 32-byte view. Separate allocations, so
/// each starts on a proof host page.
#[repr(align(4))]
struct AlignedRegion([u8; REGION_BYTES]);

struct Buffers {
    first: Box<AlignedRegion>,
    second: Box<AlignedRegion>,
}

impl Buffers {
    fn any() -> Self {
        Self {
            first: Box::new(AlignedRegion(kani::any())),
            second: Box::new(AlignedRegion(kani::any())),
        }
    }

    fn host_address(&mut self, index: usize) -> usize {
        if index < REGION_BYTES {
            self.first.0.as_mut_ptr() as usize + index
        } else {
            self.second.0.as_mut_ptr() as usize + index - REGION_BYTES
        }
    }
}

/// Guest RAM as two 16-byte regions around a hole, as `terra_limits::RamLayout` makes them.
/// Adjacent regions do not fit the solver budget; see
/// `adjacent_regions_refuse_a_range_across_the_seam`.
fn holey_memory(buffers: &mut Buffers) -> GuestMemory {
    let first = buffers.first.0.as_mut_ptr();
    let second = buffers.second.0.as_mut_ptr();
    GuestMemory {
        backing: backing_over(&[(0, first, REGION_BYTES), (2 * REGION, second, REGION_BYTES)]),
        limit: 3 * REGION,
    }
}

/// Index into the 32-byte view of guest byte `addr`, or `None` outside RAM.
fn index_of(addr: u64) -> Option<usize> {
    if addr < REGION {
        Some(addr as usize)
    } else {
        (2 * REGION..3 * REGION)
            .contains(&addr)
            .then(|| (addr - REGION) as usize)
    }
}

/// Whether one region holds `addr..addr + len`, spelled without `index_of`.
fn covers(addr: u64, len: u64) -> bool {
    let end = u128::from(addr) + u128::from(len);
    end <= u128::from(REGION) || (addr >= 2 * REGION && end <= u128::from(3 * REGION))
}

static DISCARD_CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// The native discard call, counted from one, that fails; the harness chooses it.
static DISCARD_FAILS_AT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// A range resolves exactly when one region holds it whole, and then to that region's host bytes
/// and below the limit.
#[kani::proof]
#[kani::unwind(3)]
fn resolve_holey() {
    let mut buffers = Buffers::any();
    let memory = holey_memory(&mut buffers);
    let (addr, len): (u64, u64) = (kani::any(), kani::any());
    let guest = memory.resolve(addr, len);
    assert!(guest.is_some() == covers(addr, len));
    if let Some(guest) = guest {
        assert!(guest.len() as u64 == len && addr + len <= memory.limit());
        if len > 0 {
            let index = index_of(addr).expect("covered");
            assert!(guest.as_ptr().addr() == buffers.host_address(index));
        }
    }
    kani::cover!(guest.is_some() && len > 0, "a range in one region");
    kani::cover!(guest.is_some() && len == 0, "an empty range");
    kani::cover!(guest.is_none() && len > 0, "a refused range");
    kani::cover!(guest.is_none() && len == 0, "a refused empty range");
    std::mem::forget(memory);
}

/// Whether one region holds `range` and it covers a complete host page.
fn can_discard_range(range: MemoryRange) -> bool {
    let first = index_of(range.addr).unwrap_or(0);
    let first_page = first.next_multiple_of(PAGE_BYTES);
    let len = usize::try_from(range.len).unwrap_or(usize::MAX);
    let end_page = first.saturating_add(len) / PAGE_BYTES * PAGE_BYTES;
    range.len > 0 && covers(range.addr, range.len) && end_page > first_page
}

#[kani::proof]
#[kani::unwind(3)]
#[kani::stub(Backing::host_page_bytes, page_bytes)]
fn discard_holey() {
    let mut buffers = Buffers::any();
    let memory = holey_memory(&mut buffers);
    let addr: u64 = kani::any();
    let len: u64 = kani::any();
    let result = memory.discard_host_range(MemoryRange { addr, len });
    let in_one_region = len > 0 && covers(addr, len);
    let has_page = can_discard_range(MemoryRange { addr, len });
    kani::cover!(result.is_ok());
    kani::cover!(in_one_region && !has_page);
    kani::cover!(!in_one_region && len > 0);
    assert_eq!(result.is_ok(), has_page);
    if let Ok((guest, host, length)) = result {
        assert!(length > 0 && length % PAGE_BYTES == 0 && host as usize % PAGE_BYTES == 0);
        assert!(guest >= addr && guest + length as u64 <= addr + len);
        let index = index_of(guest).expect("covered");
        assert_eq!(host as usize, buffers.host_address(index));
        assert!(covers(guest, length as u64));
    }
    std::mem::forget(memory);
}

#[allow(dead_code)]
fn record_discard(_: &Backing, addr: u64, host: *mut u8, len: usize) -> Result<(), DiscardError> {
    assert!(len > 0 && len % PAGE_BYTES == 0 && host as usize % PAGE_BYTES == 0);
    assert!(covers(addr, len as u64));
    let call = DISCARD_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    if call == DISCARD_FAILS_AT.load(std::sync::atomic::Ordering::Relaxed) {
        Err(DiscardError::Io)
    } else {
        Ok(())
    }
}

/// For two symbolic ranges over holey RAM, `GuestMemory::discard` calls the backing only when
/// every range yields complete host pages in one region; if any range fails validation, the
/// backing is called zero times and `DiscardError::Invalid` is returned. A backing failure stops
/// the batch and is returned.
#[kani::proof]
#[kani::unwind(4)]
#[kani::stub(Backing::host_page_bytes, page_bytes)]
#[kani::stub(Backing::discard_host_pages, record_discard)]
fn discard_batch_reaches_backing_only_when_every_range_is_valid() {
    DISCARD_CALLS.store(0, std::sync::atomic::Ordering::Relaxed);
    let fails_at: usize = kani::any();
    DISCARD_FAILS_AT.store(fails_at, std::sync::atomic::Ordering::Relaxed);
    let mut buffers = Buffers::any();
    let memory = holey_memory(&mut buffers);
    let ranges = [
        MemoryRange {
            addr: kani::any(),
            len: kani::any(),
        },
        MemoryRange {
            addr: kani::any(),
            len: kani::any(),
        },
    ];
    let first_valid = can_discard_range(ranges[0]);
    let second_valid = can_discard_range(ranges[1]);
    let all_valid = first_valid && second_valid;
    let result = memory.discard(&ranges);
    let calls = DISCARD_CALLS.load(std::sync::atomic::Ordering::Relaxed);
    let fails = (1..=ranges.len()).contains(&fails_at);
    if all_valid {
        assert!(calls == if fails { fails_at } else { ranges.len() });
        assert!(result == if fails { Err(DiscardError::Io) } else { Ok(()) });
    } else {
        assert!(result == Err(DiscardError::Invalid));
        assert!(calls == 0);
    }
    kani::cover!(all_valid && !fails);
    kani::cover!(all_valid && fails_at == 1, "a failure stops the batch");
    kani::cover!(first_valid && !second_valid);
    kani::cover!(!first_valid);
    std::mem::forget(memory);
}

/// `full_host_pages` returns whole pages inside the range, and the first and last partial
/// pages are all it drops, for every power-of-two page size up to `MAX_PAGE_SHIFT`. A symbolic
/// divisor makes the solver time out, so the loop gives each size a constant divisor.
#[kani::proof]
#[kani::unwind(18)]
fn full_host_pages_returns_whole_pages_inside_the_range() {
    let (address, len): (usize, usize) = (kani::any(), kani::any());
    for shift in 0..=MAX_PAGE_SHIFT {
        let page = 1_usize << shift;
        let result = full_host_pages(address, len, page);
        kani::cover!(shift == 12 && result.is_some());
        kani::cover!(shift == 12 && result.is_none());
        if let Some((start, length)) = result {
            let end = address.checked_add(len).expect("range end");
            assert!(length > 0 && start % page == 0 && length % page == 0);
            assert!(start >= address && start - address < page);
            assert!(start + length <= end && end - (start + length) < page);
        }
    }
    assert_eq!(full_host_pages(address, len, 0), None);
}

/// A whole page-aligned page inside the range always yields a result.
#[kani::proof]
#[kani::unwind(18)]
fn full_host_pages_misses_no_whole_page() {
    let (address, len, block): (usize, usize, usize) = (kani::any(), kani::any(), kani::any());
    for shift in 0..=MAX_PAGE_SHIFT {
        let page = 1_usize << shift;
        let is_whole_page_inside = block % page == 0
            && block >= address
            && block
                .checked_add(page)
                .zip(address.checked_add(len))
                .is_some_and(|(page_end, range_end)| page_end <= range_end);
        kani::cover!(shift == 12 && is_whole_page_inside);
        if is_whole_page_inside {
            assert!(full_host_pages(address, len, page).is_some());
        }
    }
}
