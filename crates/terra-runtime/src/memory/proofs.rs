//! The limits and mapping checks of the guest-memory imports and of host DMA.
use super::{GuestRam, ReclaimError, validate_ranges, write_runs};
use crate::component::bindings::memory::GuestRange;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, AtomicU16, Ordering};
use terra_hypervisor::memory::{GuestMemory, MemoryRange};
use terra_limits::{MAX_GUEST_TRANSFER_RANGES, MAX_RECLAIM_REPORT_RANGES, RAM_PAGE_SIZE};

/// Every range the mapping check was asked about and whether it accepted it, in call order.
static RESOLVED: Mutex<[Option<(u64, u64, bool)>; 2]> = Mutex::new([None; 2]);
/// Guest bytes behind every range the stubbed mapping check accepts.
static MAPPED: [AtomicU8; 2] = [AtomicU8::new(0x34), AtomicU8::new(0x12)];

/// The mapping check accepts or refuses arbitrarily; terra-hypervisor's containment proof pins
/// what it accepts and that the bytes it returns are that range.
fn any_resolution(_: &GuestMemory, addr: u64, len: u64) -> Option<&[AtomicU8]> {
    let is_mapped = kani::any();
    let mut asked = RESOLVED.lock().unwrap();
    let next = usize::from(asked[0].is_some());
    assert!(asked[next].replace((addr, len, is_mapped)).is_none());
    is_mapped.then(|| &MAPPED[..len.min(MAPPED.len() as u64) as usize])
}

/// Where the proofs' one RAM region starts. The mapping check itself is stubbed, because the
/// real one runs the solver out of memory here; terra-hypervisor's containment proof pins it.
const REGION_BASE: u64 = 4096;

pub(crate) fn any_guest_ram() -> GuestRam {
    // No copy reaches this region, so one byte stands behind it.
    let host: &'static mut u8 = Box::leak(Box::new(0));
    // SAFETY: `host` is a leaked allocation of 1 byte.
    #[allow(unsafe_code)]
    GuestRam::from_memory(unsafe { GuestMemory::over_buffer(REGION_BASE, host, 1) })
}

/// For all ranges and any byte limit, a copy or transfer resolves exactly when its total fits the
/// limit and the mapping check accepts every range. Past the limit no range reaches the mapping
/// check.
#[kani::proof]
#[kani::stub(GuestMemory::resolve, any_resolution)]
#[kani::unwind(4)]
fn dma_resolves_only_mapped_ranges_within_the_byte_limit() {
    let ram = any_guest_ram();
    let ranges: [GuestRange; 2] = core::array::from_fn(|_| GuestRange {
        offset: kani::any(),
        len: kani::any(),
    });
    let max_bytes: u64 = kani::any();
    let runs = ram.resolve_within(max_bytes, &ranges);
    if let Some(runs) = &runs {
        assert!(runs.len() == ranges.len());
        for (run, range) in runs.iter().zip(&ranges) {
            assert!(run.len() as u64 == range.len.min(MAPPED.len() as u64));
        }
    }
    let total: u128 = ranges.iter().map(|range| u128::from(range.len)).sum();
    let asked = *RESOLVED.lock().unwrap();
    let mut is_accepted = total <= u128::from(max_bytes);
    if is_accepted {
        for (range, asked) in ranges.iter().zip(asked) {
            if is_accepted {
                let (addr, len, is_mapped) = asked.unwrap();
                assert!((addr, len) == (range.offset, range.len));
                is_accepted = is_mapped;
            }
        }
    } else {
        assert!(asked[0].is_none());
    }
    assert!(runs.is_some() == is_accepted);
    kani::cover!(runs.is_some() && total == u128::from(max_bytes));
    kani::cover!(total > u128::from(max_bytes), "too large");
    kani::cover!(
        asked[1].is_some_and(|(_, _, is_mapped)| !is_mapped),
        "unmapped"
    );
}

fn resolution_never_asked(_: &GuestMemory, _: u64, _: u64) -> Option<&[AtomicU8]> {
    panic!("a refused transfer reached the mapping check")
}

#[kani::proof]
#[kani::stub(GuestMemory::resolve, resolution_never_asked)]
#[kani::unwind(2)]
fn dma_with_too_many_ranges_is_refused_whole() {
    let ranges = [GuestRange { offset: 0, len: 1 }; MAX_GUEST_TRANSFER_RANGES + 1];
    let is_refused = any_guest_ram().resolve_runs(&ranges).is_none();
    assert!(is_refused);
    kani::cover!(is_refused);
}

const RUN_BYTES: usize = 2;

/// Two runs of guest bytes, each of any length up to `RUN_BYTES`.
struct GuestRuns {
    bytes: [[AtomicU8; RUN_BYTES]; 2],
    lengths: [usize; 2],
}

impl GuestRuns {
    fn any() -> Self {
        Self {
            bytes: core::array::from_fn(|_| core::array::from_fn(|_| AtomicU8::new(kani::any()))),
            lengths: core::array::from_fn(|_| kani::any_where(|len| *len <= RUN_BYTES)),
        }
    }

    fn total(&self) -> usize {
        self.lengths[0] + self.lengths[1]
    }

    fn runs(&self) -> [&[AtomicU8]; 2] {
        [
            &self.bytes[0][..self.lengths[0]],
            &self.bytes[1][..self.lengths[1]],
        ]
    }

    /// Guest byte `index` in transfer order.
    fn byte(&self, index: usize) -> u8 {
        let byte = if index < self.lengths[0] {
            &self.bytes[0][index]
        } else {
            &self.bytes[1][index - self.lengths[0]]
        };
        byte.load(Ordering::Relaxed)
    }
}

/// Copies byte by byte: the solver cannot afford the real copy's wide accesses here, and
/// terra-hypervisor proves that they move the same bytes.
fn copy_bytewise(guest: &[AtomicU8], bytes: &[u8]) -> usize {
    let len = guest.len().min(bytes.len());
    for index in 0..len {
        guest[index].store(bytes[index], Ordering::Relaxed);
    }
    len
}

/// Host bytes fill the guest runs in order from the start byte on, stop where either side ends,
/// and leave every other guest byte alone.
#[kani::proof]
#[kani::stub(terra_hypervisor::memory::copy_to_guest, copy_bytewise)]
#[kani::unwind(6)]
fn writes_fill_the_runs_in_order() {
    let guest = GuestRuns::any();
    let source: [u8; 5] = kani::any();
    let len = kani::any_where(|len: &usize| *len <= source.len());
    let start: usize = kani::any();
    let index = kani::any_where(|index: &usize| *index < guest.total());
    let before = guest.byte(index);
    let written = write_runs(&guest.runs(), start, &source[..len]);
    assert!(written == len.min(guest.total().saturating_sub(start)));
    let expected = if index >= start && index - start < written {
        source[index - start]
    } else {
        before
    };
    assert!(guest.byte(index) == expected);
    kani::cover!(written == 4 && len == 5, "the guest runs end first");
    kani::cover!(
        written == 3 && guest.total() == 4,
        "the host bytes end first"
    );
    kani::cover!(start == 3 && written == 1, "a write inside the second run");
}

/// Guest RAM of two ranges, whose offsets name their run.
static GUEST: [[AtomicU8; RUN_BYTES]; 2] = [const { [const { AtomicU8::new(0) }; RUN_BYTES] }; 2];

fn resolve_run(_: &GuestMemory, addr: u64, len: u64) -> Option<&[AtomicU8]> {
    Some(&GUEST[addr as usize][..len as usize])
}

fn guest_ranges(lengths: [u64; 2]) -> [GuestRange; 2] {
    [0, 1].map(|run| GuestRange {
        offset: run as u64,
        len: lengths[run],
    })
}

/// A write that the ranges cannot take whole is refused and moves no byte; any other one fills
/// them in order.
#[kani::proof]
#[kani::stub(GuestMemory::resolve, resolve_run)]
#[kani::stub(terra_hypervisor::memory::copy_to_guest, copy_bytewise)]
#[kani::unwind(5)]
fn a_write_moves_whole_or_not_at_all() {
    let source: [u8; 4] = kani::any();
    let len = kani::any_where(|len: &usize| *len <= source.len());
    let result = any_guest_ram().write(&guest_ranges([1, 2]), &source[..len]);
    assert!(result.is_some() == (len <= 3));
    let written = if result.is_some() { len } else { 0 };
    let after = [&GUEST[0][0], &GUEST[1][0], &GUEST[1][1]].map(|byte| byte.load(Ordering::Relaxed));
    for (index, byte) in after.into_iter().enumerate() {
        assert!(byte == if index < written { source[index] } else { 0 });
    }
    assert!(GUEST[0][1].load(Ordering::Relaxed) == 0);
    kani::cover!(written == 3, "the ranges are full");
    kani::cover!(result.is_none(), "too many bytes");
}

/// A read returns the bytes of its ranges in order. The lengths are concrete because the solver
/// cannot afford a vector that grows by a symbolic one.
#[kani::proof]
#[kani::stub(GuestMemory::resolve, resolve_run)]
#[kani::unwind(5)]
fn a_read_returns_its_ranges_in_order() {
    let guest: [u8; 3] = kani::any();
    GUEST[0][0].store(guest[0], Ordering::Relaxed);
    GUEST[1][0].store(guest[1], Ordering::Relaxed);
    GUEST[1][1].store(guest[2], Ordering::Relaxed);
    let bytes = any_guest_ram().read(&guest_ranges([1, 2])).unwrap();
    assert!(bytes.len() == 3);
    for (index, byte) in bytes.iter().enumerate() {
        assert!(*byte == guest[index]);
    }
    kani::cover!(bytes[0] != bytes[1] && bytes[1] != bytes[2]);
}

/// The offset the stubbed field check was asked about.
static FIELD_ASKED: Mutex<Option<u64>> = Mutex::new(None);
static FIELD: AtomicU16 = AtomicU16::new(0);

fn any_field(_: &GuestMemory, addr: u64) -> Option<&AtomicU16> {
    assert!(FIELD_ASKED.lock().unwrap().replace(addr).is_none());
    kani::any::<bool>().then_some(&FIELD)
}

/// For every guest offset, a ring index read returns the little-endian field that
/// terra-hypervisor resolves at exactly that offset, or nothing.
#[kani::proof]
#[kani::stub(GuestMemory::resolve_u16, any_field)]
#[kani::unwind(4)]
fn ring_index_reads_stay_inside_mapped_ram() {
    let (offset, index): (u64, u16) = kani::any();
    FIELD.store(index.to_le(), Ordering::Relaxed);
    let result = any_guest_ram().read_u16(offset);
    assert!(*FIELD_ASKED.lock().unwrap() == Some(offset));
    assert!(result.is_none_or(|result| result == index));
    kani::cover!(result.is_some());
    kani::cover!(result.is_none());
}

/// What the stubbed guest memory reports as its limit; the harness chooses it.
static MEMORY_LIMIT: Mutex<u64> = Mutex::new(0);

fn chosen_limit(_: &GuestMemory) -> u64 {
    *MEMORY_LIMIT.lock().unwrap()
}

/// The address-limit import reports exactly the bound the guest memory gives, whatever it is, so
/// the devices check descriptor addresses against the memory's own limit. That every range the
/// memory accepts ends at or below that limit is terra-hypervisor's containment proof.
#[kani::proof]
#[kani::stub(GuestMemory::limit, chosen_limit)]
#[kani::unwind(4)]
fn the_address_limit_is_the_memory_limit() {
    let ram = any_guest_ram();
    let limit: u64 = kani::any();
    *MEMORY_LIMIT.lock().unwrap() = limit;
    assert!(ram.address_limit() == limit);
    kani::cover!(limit == 0, "an empty bound");
    kani::cover!(limit == u64::MAX, "the largest bound");
}

fn containment_never_asked(_: &GuestMemory, _: u64, _: u64) -> bool {
    panic!("a refused discard batch reached the mapping check")
}

/// Every batch length past `MAX_RECLAIM_REPORT_RANGES` is refused by `check_discard_count`, and
/// `validate_ranges` refuses a batch one past the limit without asking containment.
#[kani::proof]
#[kani::stub(GuestMemory::contains_range, containment_never_asked)]
#[kani::unwind(2)]
fn oversized_discard_batches_of_any_length_are_refused_whole() {
    let count: usize = kani::any();
    let expected = if count > MAX_RECLAIM_REPORT_RANGES {
        Err(ReclaimError::TooLarge)
    } else {
        Ok(())
    };
    assert!(GuestRam::check_discard_count(count) == expected);
    let ram = any_guest_ram();
    let ranges = [MemoryRange {
        addr: 0,
        len: RAM_PAGE_SIZE,
    }; MAX_RECLAIM_REPORT_RANGES + 1];
    assert!(validate_ranges(&ram, &ranges) == Err(ReclaimError::TooLarge));
    kani::cover!(count == MAX_RECLAIM_REPORT_RANGES);
    kani::cover!(count == MAX_RECLAIM_REPORT_RANGES + 1);
    kani::cover!(count == usize::MAX);
}
