//! The memory-reclaim import: the guest's reported ranges reach the native discard only after
//! guest RAM's checks accept the whole batch.
use super::{discard_reported_ranges, terra};
use crate::memory::proofs::any_guest_ram;
use std::sync::Mutex;
use terra_hypervisor::memory::{DiscardError, GuestMemory, MemoryRange};
use terra_limits::{MAX_RECLAIM_REPORT_BYTES, RAM_PAGE_SIZE};

const REPORTED_RANGES: usize = 2;

/// Every range containment was asked about and the answer it gave, in call order.
static CONTAINED: Mutex<Vec<(u64, u64, bool)>> = Mutex::new(Vec::new());
/// The batch the native discard received, if it was reached.
static DISCARDED: Mutex<Option<Vec<MemoryRange>>> = Mutex::new(None);
/// What the stubbed native discard answers; the harness chooses it.
static NATIVE_ANSWER: Mutex<Result<(), DiscardError>> = Mutex::new(Ok(()));

fn any_containment(_: &GuestMemory, addr: u64, len: u64) -> bool {
    let answer: bool = kani::any();
    CONTAINED.lock().unwrap().push((addr, len, answer));
    answer
}

/// The native discard is reached at most once per batch and answers as the harness chose.
fn record_discard(_: &GuestMemory, ranges: &[MemoryRange]) -> Result<(), DiscardError> {
    let mut discarded = DISCARDED.lock().unwrap();
    assert!(discarded.is_none());
    *discarded = Some(ranges.to_vec());
    *NATIVE_ANSWER.lock().unwrap()
}

fn any_native_answer() -> Result<(), DiscardError> {
    let answer = match kani::any::<u8>() {
        0 => Ok(()),
        1 => Err(DiscardError::Invalid),
        2 => Err(DiscardError::Unsupported),
        _ => Err(DiscardError::Io),
    };
    *NATIVE_ANSWER.lock().unwrap() = answer;
    answer
}

/// The guest's refusal for a batch the checks refuse, replayed in range order against the
/// recorded containment answers: an empty or unaligned range is invalid, a batch past the byte
/// limit is too large, and a range containment refused is invalid. Fails when the import asked
/// containment about other ranges than these.
fn expected_refusal(ranges: &[terra::mem::host::Range]) -> Option<terra::mem::host::Error> {
    let contained = CONTAINED.lock().unwrap();
    let mut total = 0_u128;
    let mut asked = 0;
    let mut refusal = None;
    for range in ranges {
        if range.len == 0 || range.addr % RAM_PAGE_SIZE != 0 || range.len % RAM_PAGE_SIZE != 0 {
            refusal = Some(terra::mem::host::Error::Invalid);
            break;
        }
        total += u128::from(range.len);
        if total > u128::from(MAX_RECLAIM_REPORT_BYTES) {
            refusal = Some(terra::mem::host::Error::TooLarge);
            break;
        }
        assert!(asked < contained.len());
        let (addr, len, answer) = contained[asked];
        assert!((addr, len) == (range.addr, range.len));
        asked += 1;
        if !answer {
            refusal = Some(terra::mem::host::Error::Invalid);
            break;
        }
    }
    assert!(asked == contained.len());
    refusal
}

/// For two guest-reported ranges, every containment answer and every native outcome, the
/// discard import reaches the native discard exactly when every range is non-empty,
/// page-aligned and contained and the batch fits the byte limit, and then hands it exactly the
/// guest's ranges in order; a refused batch reaches nothing and reports its first refusal. The
/// native outcome reaches the guest as itself, with host failures (`Unsupported`, `Io`) as `Io`.
#[kani::proof]
#[kani::stub(GuestMemory::contains_range, any_containment)]
#[kani::stub(GuestMemory::discard, record_discard)]
#[kani::unwind(4)]
fn reported_ranges_reach_the_native_discard_only_when_the_whole_batch_is_valid() {
    let ram = any_guest_ram();
    let ranges: [terra::mem::host::Range; REPORTED_RANGES] =
        std::array::from_fn(|_| terra::mem::host::Range {
            addr: kani::any(),
            len: kani::any(),
        });
    let native_answer = any_native_answer();
    let result = discard_reported_ranges(&ram, &ranges);
    let discarded = DISCARDED.lock().unwrap();
    match expected_refusal(&ranges) {
        Some(refusal) => {
            assert!(result == Err(refusal) && discarded.is_none());
        }
        None => {
            let batch = discarded
                .as_ref()
                .expect("an accepted batch reaches the native discard");
            assert!(batch.len() == REPORTED_RANGES);
            for (discarded, reported) in batch.iter().zip(&ranges) {
                assert!((discarded.addr, discarded.len) == (reported.addr, reported.len));
            }
            let expected = native_answer.map_err(|error| match error {
                DiscardError::Invalid => terra::mem::host::Error::Invalid,
                DiscardError::Unsupported | DiscardError::Io => terra::mem::host::Error::Io,
            });
            assert!(result == expected);
        }
    }
    kani::cover!(
        result.is_ok() && ranges[0].len.saturating_add(ranges[1].len) == MAX_RECLAIM_REPORT_BYTES,
        "a batch of exactly the byte limit is discarded"
    );
    kani::cover!(
        discarded.is_none() && result == Err(terra::mem::host::Error::Invalid),
        "an invalid range"
    );
    kani::cover!(
        result == Err(terra::mem::host::Error::TooLarge)
            && ranges[0].len.checked_add(ranges[1].len).is_none(),
        "a byte count that overflows"
    );
    kani::cover!(
        discarded.is_some() && result == Err(terra::mem::host::Error::Io),
        "a host failure"
    );
    kani::cover!(
        discarded.is_some() && result == Err(terra::mem::host::Error::Invalid),
        "a native refusal"
    );
    kani::cover!(
        ranges.iter().all(|range| range.len > 0
            && range.addr % RAM_PAGE_SIZE == 0
            && range.len % RAM_PAGE_SIZE == 0)
            && result == Err(terra::mem::host::Error::Invalid)
            && discarded.is_none(),
        "a well-formed range containment refuses"
    );
}
