//! The batch limits and mapping checks of the guest-memory imports.
use super::{
    BoundedMemory, GuestRam, MAX_DISCARD_BYTES, MAX_RANGES, MemoryError, PAGE_BYTES, ReclaimError,
    ReclaimRange, map_discard_error, validate_ranges,
};
use std::sync::Mutex;
use terra_hypervisor::memory::proofs::{stub_resolved_range, stub_resolved_token};
use terra_hypervisor::memory::{
    DiscardError, GuestMemory, MemoryError as PlatformMemoryError, MemoryRange, ResolvedRange,
};
use terra_limits::{
    MAX_BATCH_GUEST_COPY_BYTES, MAX_BATCH_GUEST_COPY_RANGES, MAX_SINGLE_GUEST_COPY_BYTES,
};

/// Four full single copies fill the batch limit, so five ranges can exceed it.
const LIMIT_RANGES: usize = 5;
const MAPPED_RANGES: usize = 2;

/// Every guest range a native copy reached, in call order.
static COPIED: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());
/// Every range the mapping check was asked about and the answer it gave, in call order.
static VALIDATED: Mutex<Vec<(u64, u64, Result<(), PlatformMemoryError>)>> = Mutex::new(Vec::new());

/// The batched native copies succeed: a batch reaches them only for a range the mapping check
/// just accepted, and RAM mappings never change.
fn record_read(
    _: &GuestMemory,
    range: ResolvedRange<'_>,
    _: &mut Vec<u8>,
) -> Result<(), PlatformMemoryError> {
    let (token, len) = stub_resolved_token(range);
    let (addr, validated_len, answer) = VALIDATED.lock().unwrap()[token];
    assert!(answer.is_ok() && len as u64 == validated_len);
    COPIED.lock().unwrap().push((addr, len as u64));
    Ok(())
}

fn record_write(
    _: &GuestMemory,
    range: ResolvedRange<'_>,
    bytes: &[u8],
) -> Result<(), PlatformMemoryError> {
    let (token, len) = stub_resolved_token(range);
    let (addr, validated_len, answer) = VALIDATED.lock().unwrap()[token];
    assert!(answer.is_ok() && len == bytes.len() && len as u64 == validated_len);
    COPIED.lock().unwrap().push((addr, bytes.len() as u64));
    Ok(())
}

/// The mapping check accepts or refuses arbitrarily, with either refusal, so the limit proofs
/// cover every mapping outcome; `resolve_range` is pinned by terra-hypervisor's containment
/// proof.
fn any_validation(
    _: &GuestMemory,
    addr: u64,
    len: u64,
) -> Result<ResolvedRange<'_>, PlatformMemoryError> {
    let answer = if kani::any() {
        Ok(())
    } else if kani::any() {
        Err(PlatformMemoryError::OutOfRange)
    } else {
        Err(PlatformMemoryError::Unmapped)
    };
    let mut validated = VALIDATED.lock().unwrap();
    let token = validated.len();
    validated.push((addr, len, answer));
    answer.map(|()| stub_resolved_range(token, len as usize))
}

/// Where the proofs' one RAM region starts. The mapping check itself is stubbed, because the
/// real one runs the solver out of memory here; terra-hypervisor's containment proof pins it.
const REGION_BASE: u64 = 4096;

fn any_guest_ram() -> GuestRam {
    // Every copy this module reaches is stubbed and the mapping check is stubbed or never
    // asked, so one byte stands behind the region.
    let host: &'static mut u8 = Box::leak(Box::new(0));
    // SAFETY: `host` is a leaked allocation of 1 byte.
    #[allow(unsafe_code)]
    GuestRam::from_memory(unsafe { GuestMemory::over_buffer(REGION_BASE, host, 1) })
}

fn any_ranges<const N: usize>() -> [MemoryRange; N] {
    std::array::from_fn(|_| MemoryRange {
        addr: kani::any(),
        len: kani::any(),
    })
}

/// What a copy batch must return: its checks replayed in range order against the answers the
/// stubbed mapping check gave. A range over the single-copy limit, or taking the batch over
/// its limit, is `TooLarge` before the mapping check is asked about it, and a range that
/// check refused is that refusal, `OutOfRange` or `Unmapped`. Fails when the batch asked
/// about other ranges than these.
fn expected_copy_result(ranges: &[MemoryRange]) -> Result<(), MemoryError> {
    let validated = VALIDATED.lock().unwrap();
    let mut total = 0_u128;
    let mut asked = 0;
    let mut expected = Ok(());
    for range in ranges {
        total += u128::from(range.len);
        if range.len > MAX_SINGLE_GUEST_COPY_BYTES || total > u128::from(MAX_BATCH_GUEST_COPY_BYTES)
        {
            expected = Err(MemoryError::TooLarge);
            break;
        }
        assert!(asked < validated.len());
        let (addr, len, answer) = validated[asked];
        assert!((addr, len) == (range.addr, range.len));
        asked += 1;
        if let Err(refusal) = answer {
            expected = Err(match refusal {
                PlatformMemoryError::OutOfRange => MemoryError::OutOfRange,
                PlatformMemoryError::Unmapped => MemoryError::Unmapped,
            });
            break;
        }
    }
    assert!(asked == validated.len());
    expected
}

/// Checks a batch's outcome: success exactly when it is permitted, every range copied in
/// order on success, nothing copied otherwise.
fn check_copy_batch_outcome(is_ok: bool, is_permitted: bool, ranges: &[MemoryRange]) {
    assert!(is_ok == is_permitted);
    let copied = COPIED.lock().unwrap();
    assert!(copied.len() == if is_permitted { ranges.len() } else { 0 });
    for (copy, range) in copied.iter().zip(ranges) {
        assert!(*copy == (range.addr, range.len));
    }
}

fn total_bytes(ranges: &[MemoryRange]) -> u128 {
    ranges.iter().map(|range| u128::from(range.len)).sum()
}

/// For five guest-chosen ranges, the fewest that can exceed the batch limit, and every
/// mapping outcome, a batched read copies exactly when each range fits the single-copy
/// limit, the batch fits the batch limit and every range is mapped, and then copies every
/// range in order; otherwise it copies nothing and reports its first refusal in range order,
/// `TooLarge` for a limit and the mapping check's own refusal, `OutOfRange` or `Unmapped`,
/// for a range that check refused.
#[kani::proof]
#[kani::stub(GuestMemory::read_resolved_append, record_read)]
#[kani::stub(GuestMemory::resolve_range, any_validation)]
#[kani::unwind(7)]
fn batched_reads_copy_only_within_the_copy_limits() {
    let ram = any_guest_ram();
    let ranges: [MemoryRange; LIMIT_RANGES] = any_ranges();
    let result = BoundedMemory::new(&ram).read_ranges(&ranges);
    let expected = expected_copy_result(&ranges);
    assert!(result.as_ref().err().copied() == expected.err());
    check_copy_batch_outcome(result.is_ok(), expected.is_ok(), &ranges);
    kani::cover!(result.is_ok() && total_bytes(&ranges) == u128::from(MAX_BATCH_GUEST_COPY_BYTES));
    kani::cover!(matches!(result, Err(MemoryError::OutOfRange)));
    kani::cover!(matches!(result, Err(MemoryError::Unmapped)));
    kani::cover!(
        matches!(result, Err(MemoryError::TooLarge))
            && ranges
                .iter()
                .all(|range| range.len <= MAX_SINGLE_GUEST_COPY_BYTES)
    );
}

/// For two guest-chosen writes of up to one byte past the single-copy limit and every mapping
/// outcome, a batched write writes exactly when each write fits the single-copy limit and
/// every range is mapped, and then writes every range in order; otherwise it writes nothing
/// and reports its first refusal in range order, `TooLarge` for a limit and the mapping
/// check's own refusal, `OutOfRange` or `Unmapped`, for a range that check refused.
#[kani::proof]
#[kani::stub(GuestMemory::write_resolved, record_write)]
#[kani::stub(GuestMemory::resolve_range, any_validation)]
#[kani::unwind(4)]
fn batched_writes_write_only_within_the_copy_limits() {
    let ram = any_guest_ram();
    let data = vec![0_u8; MAX_SINGLE_GUEST_COPY_BYTES as usize + 1];
    let ranges: [MemoryRange; MAPPED_RANGES] = std::array::from_fn(|_| MemoryRange {
        addr: kani::any(),
        len: kani::any_where(|len: &u64| *len <= data.len() as u64),
    });
    let requests: [(u64, &[u8]); MAPPED_RANGES] =
        std::array::from_fn(|index| (ranges[index].addr, &data[..ranges[index].len as usize]));
    let result = BoundedMemory::new(&ram).write_ranges(&requests);
    let expected = expected_copy_result(&ranges);
    assert!(result == expected);
    check_copy_batch_outcome(result.is_ok(), expected.is_ok(), &ranges);
    kani::cover!(result.is_ok());
    kani::cover!(result == Err(MemoryError::OutOfRange));
    kani::cover!(result == Err(MemoryError::Unmapped));
    kani::cover!(
        ranges
            .iter()
            .any(|range| range.len > MAX_SINGLE_GUEST_COPY_BYTES)
    );
}

fn always_mapped(
    _: &GuestMemory,
    addr: u64,
    len: u64,
) -> Result<ResolvedRange<'_>, PlatformMemoryError> {
    let mut validated = VALIDATED.lock().unwrap();
    let token = validated.len();
    validated.push((addr, len, Ok(())));
    Ok(stub_resolved_range(token, len as usize))
}

/// Four full single-copy writes fill the batch limit, so with every range mapped a fifth write
/// of any length up to the single-copy limit is accepted exactly when it is empty, and an
/// over-limit batch writes nothing.
#[kani::proof]
#[kani::stub(GuestMemory::write_resolved, record_write)]
#[kani::stub(GuestMemory::resolve_range, always_mapped)]
#[kani::unwind(7)]
fn batched_writes_stop_at_the_batch_limit() {
    let ram = any_guest_ram();
    let data = vec![0_u8; MAX_SINGLE_GUEST_COPY_BYTES as usize];
    let last_len = kani::any_where(|len: &usize| *len <= data.len());
    let requests: [(u64, &[u8]); LIMIT_RANGES] = std::array::from_fn(|index| {
        let len = if index + 1 == LIMIT_RANGES {
            last_len
        } else {
            data.len()
        };
        (kani::any(), &data[..len])
    });
    let result = BoundedMemory::new(&ram).write_ranges(&requests);
    assert!(result.is_ok() == (last_len == 0));
    assert!(COPIED.lock().unwrap().len() == if last_len == 0 { LIMIT_RANGES } else { 0 });
    assert!(result.is_ok() || result == Err(MemoryError::TooLarge));
    kani::cover!(result.is_ok());
    kani::cover!(result.is_err());
}

fn validation_never_asked(
    _: &GuestMemory,
    _: u64,
    _: u64,
) -> Result<ResolvedRange<'_>, PlatformMemoryError> {
    panic!("a refused batch reached the mapping check")
}

fn native_copy_never_reached(
    _: &GuestMemory,
    _: ResolvedRange<'_>,
    _: &mut Vec<u8>,
) -> Result<(), PlatformMemoryError> {
    panic!("a refused batch reached the native read")
}

fn native_write_never_reached(
    _: &GuestMemory,
    _: ResolvedRange<'_>,
    _: &[u8],
) -> Result<(), PlatformMemoryError> {
    panic!("a refused batch reached the native write")
}

/// Every batch length past the range limit is refused by `check_batch_count`, and a batched read
/// one past the limit is refused as too large before the mapping check or any copy is reached.
#[kani::proof]
#[kani::stub(GuestMemory::resolve_range, validation_never_asked)]
#[kani::stub(GuestMemory::read_resolved_append, native_copy_never_reached)]
#[kani::unwind(2)]
fn oversized_read_batches_of_any_length_are_refused_whole() {
    let count: usize = kani::any();
    assert_eq!(
        BoundedMemory::check_batch_count(count).is_err(),
        count > MAX_BATCH_GUEST_COPY_RANGES
    );
    let ram = any_guest_ram();
    let reads = [MemoryRange { addr: 0, len: 0 }; MAX_BATCH_GUEST_COPY_RANGES + 1];
    assert!(BoundedMemory::new(&ram).read_ranges(&reads) == Err(MemoryError::TooLarge));
    kani::cover!(count == MAX_BATCH_GUEST_COPY_RANGES + 1);
    kani::cover!(count > 1 << 20);
}

/// Every batch length past the range limit is refused by `check_batch_count`, and a batched write
/// one past the limit is refused as too large before the mapping check or any write is reached.
#[kani::proof]
#[kani::stub(GuestMemory::resolve_range, validation_never_asked)]
#[kani::stub(GuestMemory::write_resolved, native_write_never_reached)]
#[kani::unwind(2)]
fn oversized_write_batches_of_any_length_are_refused_whole() {
    let count: usize = kani::any();
    assert_eq!(
        BoundedMemory::check_batch_count(count).is_err(),
        count > MAX_BATCH_GUEST_COPY_RANGES
    );
    let ram = any_guest_ram();
    let writes = [(0_u64, [].as_slice()); MAX_BATCH_GUEST_COPY_RANGES + 1];
    assert!(BoundedMemory::new(&ram).write_ranges(&writes) == Err(MemoryError::TooLarge));
    kani::cover!(count == MAX_BATCH_GUEST_COPY_RANGES + 1);
    kani::cover!(count > 1 << 20);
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

/// What the stubbed native single copy answers; the harness chooses it before the copy.
static NATIVE_ANSWER: Mutex<Result<(), PlatformMemoryError>> = Mutex::new(Ok(()));
const NATIVE_READ_BYTE: u8 = 0xa5;

fn answer_single_read(
    _: &GuestMemory,
    addr: u64,
    len: usize,
) -> Result<Vec<u8>, PlatformMemoryError> {
    COPIED.lock().unwrap().push((addr, len as u64));
    (*NATIVE_ANSWER.lock().unwrap()).map(|()| vec![NATIVE_READ_BYTE])
}

fn answer_single_write(
    _: &GuestMemory,
    addr: u64,
    bytes: &[u8],
) -> Result<(), PlatformMemoryError> {
    COPIED.lock().unwrap().push((addr, bytes.len() as u64));
    *NATIVE_ANSWER.lock().unwrap()
}

/// Chooses any answer the native copy can give and makes the single-copy stubs give it.
fn any_native_answer() -> Result<(), PlatformMemoryError> {
    let answer = if kani::any() {
        Ok(())
    } else if kani::any() {
        Err(PlatformMemoryError::OutOfRange)
    } else {
        Err(PlatformMemoryError::Unmapped)
    };
    *NATIVE_ANSWER.lock().unwrap() = answer;
    answer
}

/// Checks a single copy against the single-copy limit: within it, the native copy is reached
/// once for exactly the requested range and its answer is reported; past it, the copy is
/// `TooLarge` and reaches nothing.
fn check_single_copy_outcome(
    result: Result<(), MemoryError>,
    native_answer: Result<(), PlatformMemoryError>,
    offset: u64,
    len: u64,
) {
    let is_within_limit = len <= MAX_SINGLE_GUEST_COPY_BYTES;
    let expected = if is_within_limit {
        native_answer.map_err(|refusal| match refusal {
            PlatformMemoryError::OutOfRange => MemoryError::OutOfRange,
            PlatformMemoryError::Unmapped => MemoryError::Unmapped,
        })
    } else {
        Err(MemoryError::TooLarge)
    };
    assert!(result == expected);
    let copied = COPIED.lock().unwrap();
    assert!(copied.len() == usize::from(is_within_limit));
    assert!(!is_within_limit || copied[0] == (offset, len));
    kani::cover!(result.is_ok() && len == MAX_SINGLE_GUEST_COPY_BYTES);
    kani::cover!(result == Err(MemoryError::TooLarge));
    kani::cover!(result == Err(MemoryError::OutOfRange));
    kani::cover!(result == Err(MemoryError::Unmapped));
}

/// For every guest-chosen offset and length and every answer of the native read, a single
/// read reaches guest RAM exactly when its length fits the single-copy limit, once and for
/// exactly that range, and then reports the native answer and returns the native bytes; a
/// longer read is `TooLarge` and reaches nothing.
#[kani::proof]
#[kani::stub(GuestMemory::read, answer_single_read)]
#[kani::unwind(3)]
fn single_reads_copy_only_within_the_single_copy_limit() {
    let ram = any_guest_ram();
    let (offset, len): (u64, u64) = kani::any();
    let native_answer = any_native_answer();
    let result = BoundedMemory::new(&ram).read(offset, len);
    if let Ok(bytes) = &result {
        assert!(bytes.len() == 1 && bytes[0] == NATIVE_READ_BYTE);
    }
    check_single_copy_outcome(result.map(|_| ()), native_answer, offset, len);
}

/// For every guest-chosen offset, every write of up to one byte past the single-copy limit
/// and every answer of the native write, a single write reaches guest RAM exactly when its
/// length fits the single-copy limit, once and for exactly that range, and then reports the
/// native answer; a longer write is `TooLarge` and reaches nothing.
#[kani::proof]
#[kani::stub(GuestMemory::write, answer_single_write)]
#[kani::unwind(3)]
fn single_writes_copy_only_within_the_single_copy_limit() {
    let ram = any_guest_ram();
    let data = vec![0_u8; MAX_SINGLE_GUEST_COPY_BYTES as usize + 1];
    let offset: u64 = kani::any();
    let len = kani::any_where(|len: &usize| *len <= data.len());
    let native_answer = any_native_answer();
    let result = BoundedMemory::new(&ram).write(offset, &data[..len]);
    check_single_copy_outcome(result, native_answer, offset, len as u64);
}

const DISCARD_RANGES: usize = 2;

static CONTAINED: Mutex<Vec<(u64, u64, bool)>> = Mutex::new(Vec::new());

fn any_containment(_: &GuestMemory, addr: u64, len: u64) -> bool {
    let answer: bool = kani::any();
    CONTAINED.lock().unwrap().push((addr, len, answer));
    answer
}

fn containment_never_asked(_: &GuestMemory, _: u64, _: u64) -> bool {
    panic!("a refused discard batch reached the mapping check")
}

fn expected_discard_result(ranges: &[ReclaimRange]) -> Result<(), ReclaimError> {
    let contained = CONTAINED.lock().unwrap();
    let mut total = 0_u128;
    let mut asked = 0;
    let mut expected = Ok(());
    for &range in ranges {
        if range.len == 0 || range.addr % PAGE_BYTES != 0 || range.len % PAGE_BYTES != 0 {
            expected = Err(ReclaimError::Invalid);
            break;
        }
        total += u128::from(range.len);
        if total > u128::from(MAX_DISCARD_BYTES) {
            expected = Err(ReclaimError::TooLarge);
            break;
        }
        assert!(asked < contained.len());
        let (addr, len, answer) = contained[asked];
        assert!((addr, len) == (range.addr, range.len));
        asked += 1;
        if !answer {
            expected = Err(ReclaimError::Invalid);
            break;
        }
    }
    assert!(asked == contained.len());
    expected
}

/// Every batch length past `MAX_RANGES` is refused by `check_discard_count`, and
/// `validate_ranges` refuses a batch one past the limit without asking containment.
#[kani::proof]
#[kani::stub(GuestMemory::contains_range, containment_never_asked)]
#[kani::unwind(2)]
fn oversized_discard_batches_of_any_length_are_refused_whole() {
    let count: usize = kani::any();
    let expected = if count > MAX_RANGES {
        Err(ReclaimError::TooLarge)
    } else {
        Ok(())
    };
    assert!(GuestRam::check_discard_count(count) == expected);
    let ram = any_guest_ram();
    let ranges = [ReclaimRange {
        addr: 0,
        len: PAGE_BYTES,
    }; MAX_RANGES + 1];
    assert!(validate_ranges(&ram, &ranges) == Err(ReclaimError::TooLarge));
    kani::cover!(count == MAX_RANGES);
    kani::cover!(count == MAX_RANGES + 1);
    kani::cover!(count == usize::MAX);
}

/// For two symbolic discard ranges and every containment outcome, `validate_ranges` accepts the
/// batch exactly when every range is non-empty, page-aligned, and contained, and the cumulative
/// byte count fits in `MAX_DISCARD_BYTES`; otherwise it returns the first refusal without asking
/// containment about invalid or later ranges.
#[kani::proof]
#[kani::stub(GuestMemory::contains_range, any_containment)]
#[kani::unwind(4)]
fn validate_discard_ranges_enforces_alignment_limit_and_containment() {
    let ram = any_guest_ram();
    let ranges: [ReclaimRange; DISCARD_RANGES] = std::array::from_fn(|_| ReclaimRange {
        addr: kani::any(),
        len: kani::any(),
    });
    let result = validate_ranges(&ram, &ranges);
    let expected = expected_discard_result(&ranges);
    let all_well_formed = ranges
        .iter()
        .all(|range| range.len > 0 && range.addr % PAGE_BYTES == 0 && range.len % PAGE_BYTES == 0);
    assert!(result == expected);
    kani::cover!(
        result.is_ok() && ranges[0].len.saturating_add(ranges[1].len) == MAX_DISCARD_BYTES
    );
    kani::cover!(result == Err(ReclaimError::Invalid) && ranges[0].len == 0);
    kani::cover!(
        result == Err(ReclaimError::Invalid)
            && ranges[0].len > 0
            && ranges[0].addr % PAGE_BYTES != 0
    );
    kani::cover!(
        result == Err(ReclaimError::Invalid)
            && ranges[0].len > 0
            && ranges[0].addr % PAGE_BYTES == 0
            && ranges[0].len % PAGE_BYTES != 0
    );
    kani::cover!(
        result == Err(ReclaimError::TooLarge) && ranges[0].len.checked_add(ranges[1].len).is_none()
    );
    kani::cover!(
        result == Err(ReclaimError::TooLarge)
            && ranges[0]
                .len
                .checked_add(ranges[1].len)
                .is_some_and(|total| total > MAX_DISCARD_BYTES)
    );
    kani::cover!(result == Err(ReclaimError::Invalid) && all_well_formed);
}

/// Every hypervisor discard error maps to its own runtime reclaim error.
#[kani::proof]
#[kani::unwind(2)]
fn discard_errors_map_to_their_reclaim_error() {
    let all = [
        DiscardError::Invalid,
        DiscardError::Unsupported,
        DiscardError::Io,
    ];
    let error = all[kani::any_where(|index: &usize| *index < all.len())];
    let expected = match error {
        DiscardError::Invalid => ReclaimError::Invalid,
        DiscardError::Unsupported => ReclaimError::Unsupported,
        DiscardError::Io => ReclaimError::Io,
    };
    assert!(map_discard_error(error) == expected);
    kani::cover!(error == DiscardError::Invalid);
    kani::cover!(error == DiscardError::Unsupported);
    kani::cover!(error == DiscardError::Io);
}
