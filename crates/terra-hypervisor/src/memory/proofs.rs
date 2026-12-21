use super::allocations::Allocation;
use super::*;

/// The host page size proofs run with, so that tiny buffers hold whole pages.
pub(super) const PAGE_BYTES: usize = 4;
const REGION_BYTES: usize = 16;
const MAX_LEN: usize = 2 * REGION_BYTES + 4;
/// Host pages up to 64 KiB, which covers every supported host.
const MAX_PAGE_SHIFT: u32 = 16;
const SINGLE_BASE: u64 = 4;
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

/// Guest RAM shapes over two 16-byte buffers: one region off zero, and two regions around a
/// hole, as `terra_limits::RamLayout` makes them. Adjacent regions do not fit the
/// solver budget; see `adjacent_regions_refuse_a_range_across_the_seam`.
#[derive(Clone, Copy)]
enum Layout {
    Single,
    Holey,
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

    fn bytes(&self) -> [u8; 2 * REGION_BYTES] {
        let mut bytes = [0; 2 * REGION_BYTES];
        bytes[..REGION_BYTES].copy_from_slice(&self.first.0);
        bytes[REGION_BYTES..].copy_from_slice(&self.second.0);
        bytes
    }

    fn host_address(&mut self, index: usize) -> usize {
        if index < REGION_BYTES {
            self.first.0.as_mut_ptr() as usize + index
        } else {
            self.second.0.as_mut_ptr() as usize + index - REGION_BYTES
        }
    }
}

impl Layout {
    fn memory(self, buffers: &mut Buffers) -> GuestMemory {
        let first = buffers.first.0.as_mut_ptr();
        let second = buffers.second.0.as_mut_ptr();
        let backing = match self {
            Self::Single => backing_over(&[(SINGLE_BASE, first, REGION_BYTES)]),
            Self::Holey => {
                backing_over(&[(0, first, REGION_BYTES), (2 * REGION, second, REGION_BYTES)])
            }
        };
        GuestMemory {
            backing,
            limit: self.limit(),
        }
    }

    /// Index into `Buffers::bytes` of guest byte `addr`, or `None` outside RAM.
    fn index(self, addr: u64) -> Option<usize> {
        match self {
            Self::Single => (SINGLE_BASE..SINGLE_BASE + REGION)
                .contains(&addr)
                .then(|| (addr - SINGLE_BASE) as usize),
            Self::Holey if addr < REGION => Some(addr as usize),
            Self::Holey => (2 * REGION..3 * REGION)
                .contains(&addr)
                .then(|| (addr - REGION) as usize),
        }
    }

    fn region(self, addr: u64) -> u64 {
        match self {
            Self::Single => 0,
            Self::Holey => addr / (2 * REGION),
        }
    }

    /// The error for a non-empty range outside RAM: past the last byte or before the first
    /// is out of range, and inside the span but off a region is unmapped.
    fn refusal(self, addr: u64, len: u64) -> MemoryError {
        let first = match self {
            Self::Single => SINGLE_BASE,
            Self::Holey => 0,
        };
        let end = u128::from(addr) + u128::from(len);
        if addr < first || end > u128::from(self.limit()) {
            MemoryError::OutOfRange
        } else {
            MemoryError::Unmapped
        }
    }

    fn limit(self) -> u64 {
        match self {
            Self::Single => SINGLE_BASE + REGION,
            Self::Holey => 3 * REGION,
        }
    }

    /// Whether the non-empty `addr..addr + len` lies in RAM, spelled without `index`.
    fn covers(self, addr: u64, len: u64) -> bool {
        let end = u128::from(addr) + u128::from(len);
        match self {
            Self::Single => addr >= SINGLE_BASE && end <= u128::from(SINGLE_BASE + REGION),
            Self::Holey => {
                end <= u128::from(REGION) || (addr >= 2 * REGION && end <= u128::from(3 * REGION))
            }
        }
    }
}

/// One symbolic byte stands for all of them, since a loop over 32 bytes exceeds the unwinding.
fn assert_unchanged(buffers: &Buffers, original: &[u8; 2 * REGION_BYTES]) {
    let index = kani::any_where(|index: &usize| *index < original.len());
    assert_eq!(buffers.bytes()[index], original[index]);
}

static HOLEY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static DISCARD_CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// The native discard call, counted from one, that fails; the harness chooses it.
static DISCARD_FAILS_AT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// The layout the stubbed backing checks its ranges against.
#[allow(dead_code)]
fn stubbed_layout() -> Layout {
    if HOLEY.load(std::sync::atomic::Ordering::Relaxed) {
        Layout::Holey
    } else {
        Layout::Single
    }
}

/// Constructs a synthetic resolved token for downstream crates' Kani stubs.
#[must_use]
pub fn stub_resolved_range(token: usize, len: usize) -> ResolvedRange<'static> {
    ResolvedRange {
        location: ResolvedLocation::Region {
            allocation_index: token,
            offset: 0,
        },
        len,
        _memory: core::marker::PhantomData,
    }
}

/// Recovers the synthetic token and length stored by [`stub_resolved_range`].
#[must_use]
pub fn stub_resolved_token(range: ResolvedRange<'_>) -> (usize, usize) {
    match range.location {
        ResolvedLocation::Region {
            allocation_index, ..
        } => (allocation_index, range.len),
        ResolvedLocation::Empty => panic!("expected a stubbed resolved token"),
    }
}

fn assert_in_stubbed_allocation(allocation_index: usize, offset: usize, len: usize) {
    let base = match stubbed_layout() {
        Layout::Single => {
            assert!(allocation_index == 0);
            SINGLE_BASE
        }
        Layout::Holey => {
            assert!(allocation_index < 2);
            allocation_index as u64 * 2 * REGION
        }
    };
    let end = offset.checked_add(len).expect("offset plus len");
    assert!(end <= REGION_BYTES);
    assert!(stubbed_layout().covers(base + offset as u64, len as u64));
}

#[allow(dead_code)]
fn stub_write_resolved(
    _: &Backing,
    allocation_index: usize,
    offset: usize,
    bytes: &[u8],
) -> Result<(), MemoryError> {
    assert_in_stubbed_allocation(allocation_index, offset, bytes.len());
    Ok(())
}

#[allow(dead_code)]
fn stub_read_resolved_append(
    _: &Backing,
    allocation_index: usize,
    offset: usize,
    len: usize,
    _bytes: &mut Vec<u8>,
) -> Result<(), MemoryError> {
    assert_in_stubbed_allocation(allocation_index, offset, len);
    Ok(())
}

#[derive(Clone, Copy)]
enum CopyKind {
    Read,
    ReadAppend,
    Write,
}

/// Every guest-RAM copy reaches the backing only with a range inside RAM, and the copy
/// fails exactly when the range is outside RAM. The stubs assert the first and succeed.
fn copies_reach_the_backing_only_inside_ram(layout: Layout, copy: CopyKind) {
    HOLEY.store(
        matches!(layout, Layout::Holey),
        std::sync::atomic::Ordering::Relaxed,
    );
    let mut buffers = Buffers::any();
    let memory = layout.memory(&mut buffers);
    let addr: u64 = kani::any();
    let source = [0_u8; MAX_LEN];
    let len = kani::any_where(|len: &usize| *len <= MAX_LEN);
    let result = match copy {
        CopyKind::Read => memory.read(addr, len).map(drop),
        CopyKind::ReadAppend => memory.read_append(addr, len, &mut Vec::new()),
        CopyKind::Write => memory.write(addr, &source[..len]),
    };
    let covered = len == 0 && addr <= memory.limit() || len != 0 && layout.covers(addr, len as u64);
    kani::cover!(covered && result.is_ok());
    kani::cover!(!covered && result.is_err());
    assert_eq!(result.is_ok(), covered);
    if let Err(error) = result {
        assert_eq!(error, layout.refusal(addr, len as u64));
    }
    std::mem::forget(memory);
}

fn range_checks_match_ram(layout: Layout) {
    let mut buffers = Buffers::any();
    let memory = layout.memory(&mut buffers);
    let (addr, len): (u64, u64) = (kani::any(), kani::any());
    let covered = len != 0 && layout.covers(addr, len);
    kani::cover!(covered);
    kani::cover!(len != 0 && !covered);
    if len != 0 {
        assert_eq!(memory.contains_range(addr, len), covered);
        let checked = memory.validate_range(addr, len);
        assert_eq!(checked.is_ok(), covered);
        if let Err(error) = checked {
            assert_eq!(error, layout.refusal(addr, len));
        }
    }
    std::mem::forget(memory);
}

/// An empty range is inside RAM exactly when its address is at or below the limit, even in a
/// hole, and it reads and writes nothing.
fn empty_ranges_touch_nothing(layout: Layout) {
    let mut buffers = Buffers::any();
    let original = buffers.bytes();
    let memory = layout.memory(&mut buffers);
    let addr: u64 = kani::any();
    let inside = addr <= memory.limit();
    kani::cover!(inside);
    kani::cover!(!inside);
    assert_eq!(memory.contains_range(addr, 0), inside);
    assert_eq!(memory.read(addr, 0).is_ok(), inside);
    assert_eq!(memory.write(addr, &[]).is_ok(), inside);
    assert_unchanged(&buffers, &original);
    std::mem::forget(memory);
}

fn host_address_is_the_region_byte(layout: Layout) {
    let mut buffers = Buffers::any();
    let memory = layout.memory(&mut buffers);
    let addr: u64 = kani::any();
    let host = memory.host_address(addr);
    let index = layout.index(addr);
    kani::cover!(host.is_some());
    kani::cover!(host.is_none());
    assert_eq!(host.is_some(), index.is_some());
    if let (Some(host), Some(index)) = (host, index) {
        assert_eq!(host as usize, buffers.host_address(index));
    }
    std::mem::forget(memory);
}

fn discard_range_is_complete_pages_in_one_region(layout: Layout) {
    let mut buffers = Buffers::any();
    let memory = layout.memory(&mut buffers);
    let addr: u64 = kani::any();
    let len: u64 = kani::any();
    let result = memory.discard_host_range(MemoryRange { addr, len });
    let in_one_region =
        len > 0 && layout.covers(addr, len) && layout.region(addr) == layout.region(addr + len - 1);
    let first = layout.index(addr).unwrap_or(0);
    let first_page = first.next_multiple_of(PAGE_BYTES);
    let end_page =
        first.saturating_add(usize::try_from(len).unwrap_or(usize::MAX)) / PAGE_BYTES * PAGE_BYTES;
    let has_page = in_one_region && end_page > first_page;
    kani::cover!(result.is_ok());
    kani::cover!(in_one_region && !has_page);
    kani::cover!(!in_one_region && len > 0);
    assert_eq!(result.is_ok(), has_page);
    if let Ok((guest, host, length)) = result {
        assert!(length > 0 && length % PAGE_BYTES == 0 && host as usize % PAGE_BYTES == 0);
        assert!(guest >= addr && guest + length as u64 <= addr + len);
        let index = layout.index(guest).expect("covered");
        assert_eq!(host as usize, buffers.host_address(index));
        assert_eq!(
            layout.region(guest),
            layout.region(guest + length as u64 - 1)
        );
        assert!(layout.covers(guest, length as u64));
    }
    std::mem::forget(memory);
}

macro_rules! per_layout {
    ($check:ident, $($name:ident: $layout:expr => $unwind:literal),+) => {$(
        #[kani::proof]
        #[kani::unwind($unwind)]
        fn $name() {
            $check($layout);
        }
    )+};
}

per_layout!(range_checks_match_ram, range_single: Layout::Single => 3, range_holey: Layout::Holey => 3);
per_layout!(empty_ranges_touch_nothing, empty_holey: Layout::Holey => 3);
per_layout!(host_address_is_the_region_byte, host_holey: Layout::Holey => 3);
#[kani::proof]
#[kani::unwind(3)]
#[kani::stub(Backing::host_page_bytes, page_bytes)]
fn discard_holey() {
    discard_range_is_complete_pages_in_one_region(Layout::Holey);
}

fn can_discard_range(layout: Layout, range: MemoryRange) -> bool {
    let in_one_region = range.len > 0
        && layout.covers(range.addr, range.len)
        && layout.region(range.addr) == layout.region(range.addr + range.len - 1);
    let first = layout.index(range.addr).unwrap_or(0);
    let first_page = first.next_multiple_of(PAGE_BYTES);
    let len = usize::try_from(range.len).unwrap_or(usize::MAX);
    let end_page = first.saturating_add(len) / PAGE_BYTES * PAGE_BYTES;
    in_one_region && end_page > first_page
}

#[allow(dead_code)]
fn record_discard(_: &Backing, addr: u64, host: *mut u8, len: usize) -> Result<(), DiscardError> {
    assert!(len > 0 && len % PAGE_BYTES == 0 && host as usize % PAGE_BYTES == 0);
    assert!(Layout::Holey.covers(addr, len as u64));
    assert!(Layout::Holey.region(addr) == Layout::Holey.region(addr + len as u64 - 1));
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
    let memory = Layout::Holey.memory(&mut buffers);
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
    let first_valid = can_discard_range(Layout::Holey, ranges[0]);
    let second_valid = can_discard_range(Layout::Holey, ranges[1]);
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

#[allow(dead_code)]
fn backing_never_written(_: &Backing, _: usize, _: usize, _: &[u8]) -> Result<(), MemoryError> {
    panic!("a buffer of another length reached the backing")
}

/// A resolved range writes only a buffer of its own length: any other buffer is refused as out of
/// range before the backing is reached.
#[kani::proof]
#[kani::unwind(3)]
#[kani::stub(Backing::write_resolved, backing_never_written)]
fn a_resolved_range_writes_only_a_buffer_of_its_own_length() {
    let mut buffers = Buffers::any();
    let memory = Layout::Holey.memory(&mut buffers);
    let addr: u64 = kani::any();
    let len = kani::any_where(|len: &usize| *len <= MAX_LEN);
    let other = kani::any_where(|other: &usize| *other <= MAX_LEN && *other != len);
    let source = [0_u8; MAX_LEN];
    if let Ok(range) = memory.resolve_range(addr, len as u64) {
        assert!(memory.write_resolved(range, &source[..other]) == Err(MemoryError::OutOfRange));
        kani::cover!(len == 0, "an empty range");
        kani::cover!(len > 0 && other < len, "a shorter buffer");
        kani::cover!(len > 0 && other > len, "a longer buffer");
    }
    std::mem::forget(memory);
}

macro_rules! stubbed_copy {
    ($($name:ident: $layout:expr, $copy:expr);+) => {$(
        #[kani::proof]
        #[kani::unwind(3)]
        #[kani::stub(Backing::write_resolved, stub_write_resolved)]
        #[kani::stub(Backing::read_resolved_append, stub_read_resolved_append)]
        fn $name() {
            copies_reach_the_backing_only_inside_ram($layout, $copy);
        }
    )+};
}

stubbed_copy!(
    read_single: Layout::Single, CopyKind::Read; read_holey: Layout::Holey, CopyKind::Read;
    append_single: Layout::Single, CopyKind::ReadAppend; append_holey: Layout::Holey, CopyKind::ReadAppend;
    write_single: Layout::Single, CopyKind::Write; write_holey: Layout::Holey, CopyKind::Write
);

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
