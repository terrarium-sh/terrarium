//! The block host's disk gates. The pure rules are proved for every value; the gates run on a
//! file grant whose handle is the recording model of the backing proofs, and the blocking pool
//! is a model that runs each job at once.
use super::*;
use crate::component::block::backing::proofs::{
    CALLS, CAPACITY_ASKED, DISCARD, LAST_CALL, LAST_ERROR, LAST_LENGTH, LAST_OFFSET, READ, SYNC,
    WRITE, file_grant,
};
use crate::memory::proofs::any_guest_ram;
use core::future::Future;
use core::pin::pin;
use core::task::{Context, Poll, Waker};
use std::sync::atomic::{AtomicBool, Ordering};
use terra_limits::MAX_GUEST_DISCARD_BYTES;

static JOIN_FAILED: AtomicBool = AtomicBool::new(false);
/// The blocking pool: a slot that cannot be taken fails with `Io` before the job runs, and a job
/// that ran either returns its result or its join fails with `Io`.
pub(super) async fn run_blocking<T>(
    _slot: Arc<tokio::sync::Semaphore>,
    job: impl FnOnce() -> Result<T, disk::DiskError>,
) -> Result<T, disk::DiskError> {
    if kani::any() {
        return Err(disk::DiskError::Io);
    }
    let result = job();
    if kani::any() {
        result
    } else {
        JOIN_FAILED.store(true, Ordering::Relaxed);
        Err(disk::DiskError::Io)
    }
}

static UNMAPPED: AtomicBool = AtomicBool::new(false);
static MAPPED: [AtomicU8; MAX_GUEST_TRANSFER_BYTES as usize] =
    [const { AtomicU8::new(0) }; MAX_GUEST_TRANSFER_BYTES as usize];

/// Accepts or refuses arbitrarily, with all accepted bytes in one run; the DMA proofs show which
/// ranges resolve.
fn any_resolution<'a>(_: &'a GuestRam, ranges: &[GuestRange]) -> Option<Vec<&'a [AtomicU8]>> {
    if kani::any() {
        UNMAPPED.store(true, Ordering::Relaxed);
        return None;
    }
    let total: u64 = ranges.iter().map(|range| range.len).sum();
    Some(vec![&MAPPED[..total as usize]])
}

/// Only a packed disk copies decoded bytes.
fn no_decoded_bytes(_: &[&[AtomicU8]], _: usize, _: &[u8]) -> usize {
    panic!("a file grant decoded an image")
}

/// Polls `future` once; the blocking pool model never suspends, so one poll completes it.
fn complete<T>(future: impl Future<Output = T>) -> T {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("one poll completes a disk gate"),
    }
}

/// The gate over a file grant of any capacity and access, as `DiskGate::new` builds it;
/// `the_gate_takes_its_capacity_and_access_from_the_grant` shows `new` does.
fn gate() -> DiskGate {
    DiskGate {
        grant: Arc::new(Mutex::new(file_grant())),
        capacity: kani::any(),
        access: if kani::any() {
            AccessMode::ReadOnly
        } else {
            AccessMode::ReadWrite
        },
        slot: Arc::new(tokio::sync::Semaphore::new(1)),
    }
}

/// The refusal an independent reading of the limits expects, or `None` for an admitted request.
fn expected_refusal(offset: u64, len: u64, limit: u64, capacity: u64) -> Option<disk::DiskError> {
    if len > limit {
        Some(disk::DiskError::TooLarge)
    } else if u128::from(offset) + u128::from(len) > u128::from(capacity) {
        Some(disk::DiskError::OutOfRange)
    } else {
        None
    }
}

fn expected_result(error: u8) -> Result<(), disk::DiskError> {
    match error {
        0 => Ok(()),
        1 => Err(disk::DiskError::OutOfRange),
        2 => Err(disk::DiskError::Readonly),
        _ => Err(disk::DiskError::Io),
    }
}

/// For a request the limits refuse: it comes back as that refusal and reaches no handle. For an
/// admitted one: the handle is called at most once, with exactly `call`, `offset` and `len`, and
/// its result reaches the guest unchanged unless the blocking pool or lock fails with `Io`.
fn assert_reaches_only_inside(
    result: Result<(), disk::DiskError>,
    call: u8,
    offset: u64,
    len: u64,
    refusal: Option<disk::DiskError>,
) {
    let calls = CALLS.load(Ordering::Relaxed);
    if let Some(refusal) = refusal {
        assert!(result == Err(refusal) && calls == 0);
        return;
    }
    assert!(calls <= 1);
    if calls == 1 {
        assert!(LAST_CALL.load(Ordering::Relaxed) == call);
        assert!(LAST_OFFSET.load(Ordering::Relaxed) == offset);
        assert!(LAST_LENGTH.load(Ordering::Relaxed) == len);
        assert_job_result(result);
    } else {
        assert!(result == Err(disk::DiskError::Io));
    }
}

fn assert_job_result(result: Result<(), disk::DiskError>) {
    if JOIN_FAILED.load(Ordering::Relaxed) {
        assert!(result == Err(disk::DiskError::Io));
    } else {
        assert!(result == expected_result(LAST_ERROR.load(Ordering::Relaxed)));
    }
}

/// A request is refused as too large past `max_len`, else as out of range unless it ends inside
/// the capacity without overflow, for every u64.
#[kani::proof]
#[kani::unwind(1)]
fn a_request_is_admitted_only_inside_the_limits() {
    let (offset, len, max_len, capacity): (u64, u64, u64, u64) =
        (kani::any(), kani::any(), kani::any(), kani::any());
    let result = check_request(offset, len, max_len, capacity);
    assert!(result == expected_refusal(offset, len, max_len, capacity).map_or(Ok(()), Err));
    kani::cover!(result.is_ok(), "a request is admitted");
    kani::cover!(result == Err(disk::DiskError::TooLarge), "too large");
    kani::cover!(
        result == Err(disk::DiskError::OutOfRange) && offset.checked_add(len).is_none(),
        "an overflowing range"
    );
}

/// Every backing error reaches the guest as its own error.
#[kani::proof]
#[kani::unwind(4)]
fn backing_errors_reach_the_guest_as_their_own_error() {
    let all = [
        BackingError::OutOfRange,
        BackingError::ReadOnly,
        BackingError::Io,
    ];
    let (first, second) = (
        all[kani::any_where(|index: &usize| *index < 3)],
        all[kani::any_where(|index: &usize| *index < 3)],
    );
    assert!((guest_error(first) == guest_error(second)) == (first == second));
    for error in all {
        let expected = match error {
            BackingError::OutOfRange => disk::DiskError::OutOfRange,
            BackingError::ReadOnly => disk::DiskError::Readonly,
            BackingError::Io => disk::DiskError::Io,
        };
        assert!(guest_error(error) == expected);
    }
    kani::cover!(first != second, "two errors stay apart");
}

type Transfer<F> = fn(&DiskGate, &GuestRam, u64, Vec<GuestRange>) -> F;

/// For every disk offset and two guest ranges of any address and length, a transfer reaches the
/// grant's handle only at exactly the guest's offset and total length, and only when it covers at
/// most `MAX_GUEST_TRANSFER_BYTES`, ends inside the grant's capacity and lies in guest RAM.
fn assert_transfers_stay_inside<F>(transfer: Transfer<F>, call: u8)
where
    F: Future<Output = Result<(), disk::DiskError>>,
{
    let disk = gate();
    let ram = any_guest_ram();
    let offset: u64 = kani::any();
    let ranges: [GuestRange; 2] = core::array::from_fn(|_| GuestRange {
        offset: kani::any(),
        len: kani::any(),
    });
    let total = ranges[0].len.saturating_add(ranges[1].len);
    let refusal = expected_refusal(offset, total, MAX_GUEST_TRANSFER_BYTES, disk.capacity);
    let result = complete(transfer(&disk, &ram, offset, ranges.to_vec()));
    let has_moved = CALLS.load(Ordering::Relaxed) == 1;
    let is_unmapped = UNMAPPED.load(Ordering::Relaxed);
    if refusal.is_none() && is_unmapped && result != Err(disk::DiskError::Io) {
        assert!(result == Err(disk::DiskError::OutOfRange) && !has_moved);
    } else {
        assert_reaches_only_inside(result, call, offset, total, refusal);
    }
    kani::cover!(result.is_ok() && has_moved, "a transfer moves");
    kani::cover!(result.is_err() && has_moved, "a transfer fails");
    kani::cover!(refusal == Some(disk::DiskError::TooLarge), "too large");
    kani::cover!(
        refusal == Some(disk::DiskError::OutOfRange),
        "past the disk"
    );
    kani::cover!(
        result == Err(disk::DiskError::OutOfRange) && is_unmapped,
        "outside guest RAM"
    );
    core::mem::forget((disk, ram));
}

#[kani::proof]
#[kani::unwind(4)]
#[kani::stub(
    std::os::fd::OwnedFd::drop,
    crate::component::block::backing::proofs::close_model
)]
#[kani::stub(GuestRam::resolve_runs, any_resolution)]
#[kani::stub(
    terra_platform::filesystem::disk::DiskHandle::read_at,
    crate::component::block::backing::proofs::handle_read_model
)]
#[kani::stub(
    terra_protocol::packed_image::PackedImage::read_at,
    crate::component::block::backing::proofs::image_read_model
)]
#[kani::stub(crate::memory::write_runs, no_decoded_bytes)]
fn reads_reach_the_disk_only_inside_the_grant() {
    assert_transfers_stay_inside(disk_read_into_guest, READ);
}

#[kani::proof]
#[kani::unwind(4)]
#[kani::stub(
    std::os::fd::OwnedFd::drop,
    crate::component::block::backing::proofs::close_model
)]
#[kani::stub(GuestRam::resolve_runs, any_resolution)]
#[kani::stub(
    terra_platform::filesystem::disk::DiskHandle::write_at,
    crate::component::block::backing::proofs::handle_write_model
)]
fn writes_reach_the_disk_only_inside_the_grant() {
    assert_transfers_stay_inside(disk_write_from_guest, WRITE);
}

/// A discard reaches the grant's handle only at exactly the guest's offset and length, and only
/// when it covers at most `MAX_GUEST_DISCARD_BYTES` and ends inside the grant's capacity;
/// anything else is refused as too large or out of range. This holds for every offset and
/// length.
#[kani::proof]
#[kani::unwind(2)]
#[kani::stub(
    std::os::fd::OwnedFd::drop,
    crate::component::block::backing::proofs::close_model
)]
#[kani::stub(
    terra_platform::filesystem::disk::DiskHandle::discard,
    crate::component::block::backing::proofs::handle_discard_model
)]
fn discards_reach_the_disk_only_inside_the_grant() {
    let disk = gate();
    let (offset, len): (u64, u64) = (kani::any(), kani::any());
    let refusal = expected_refusal(offset, len, MAX_GUEST_DISCARD_BYTES, disk.capacity);
    let result = complete(disk_discard(&disk, offset, len));
    let result_is_ok = result.is_ok();
    assert_reaches_only_inside(result, DISCARD, offset, len, refusal);
    kani::cover!(
        refusal.is_none() && CALLS.load(Ordering::Relaxed) == 1 && len > 0,
        "a discard reaches the disk"
    );
    kani::cover!(result_is_ok && len > 0, "a discard succeeds");
    kani::cover!(
        refusal == Some(disk::DiskError::TooLarge),
        "an oversized discard is refused"
    );
    kani::cover!(
        refusal == Some(disk::DiskError::OutOfRange),
        "a discard past the disk is refused"
    );
    core::mem::forget(disk);
}

/// A sync reaches the grant's handle at most once, and only as a sync, and its result reaches the
/// guest unchanged unless the blocking pool or lock fails with `Io`.
#[kani::proof]
#[kani::unwind(2)]
#[kani::stub(
    std::os::fd::OwnedFd::drop,
    crate::component::block::backing::proofs::close_model
)]
#[kani::stub(
    terra_platform::filesystem::disk::DiskHandle::read_at,
    crate::component::block::backing::proofs::handle_read_model
)]
#[kani::stub(
    terra_platform::filesystem::disk::DiskHandle::write_at,
    crate::component::block::backing::proofs::handle_write_model
)]
#[kani::stub(
    terra_platform::filesystem::disk::DiskHandle::discard,
    crate::component::block::backing::proofs::handle_discard_model
)]
#[kani::stub(
    terra_platform::filesystem::disk::DiskHandle::sync,
    crate::component::block::backing::proofs::handle_sync_model
)]
fn a_sync_reaches_the_disk_only_as_a_sync() {
    let disk = gate();
    let result = complete(disk_sync(&disk));
    let calls = CALLS.load(Ordering::Relaxed);
    assert!(calls <= 1);
    if calls == 1 {
        assert!(LAST_CALL.load(Ordering::Relaxed) == SYNC);
        assert_job_result(result);
    } else {
        assert!(result == Err(disk::DiskError::Io));
    }
    kani::cover!(result.is_ok(), "a sync succeeds");
    kani::cover!(result == Err(disk::DiskError::Io), "a sync fails");
    core::mem::forget(disk);
}

/// The gate checks every request against the grant's own capacity, and reports the grant's own
/// access, whatever the grant's handle holds.
#[kani::proof]
#[kani::unwind(2)]
#[kani::stub(
    terra_platform::filesystem::disk::DiskHandle::capacity,
    crate::component::block::backing::proofs::handle_capacity_model
)]
#[kani::stub(
    terra_platform::filesystem::disk::DiskHandle::access,
    crate::component::block::backing::proofs::handle_access_model
)]
fn the_gate_takes_its_capacity_and_access_from_the_grant() {
    let unasked = u8::MAX;
    CAPACITY_ASKED.store(false, Ordering::Relaxed);
    LAST_ERROR.store(unasked, Ordering::Relaxed);
    let disk = DiskGate::new(file_grant());
    let access_model = LAST_ERROR.load(Ordering::Relaxed);
    assert!(CAPACITY_ASKED.load(Ordering::Relaxed));
    assert!(disk.capacity == LAST_OFFSET.load(Ordering::Relaxed));
    assert!(access_model != unasked && disk.access.is_read_only() == (access_model == 1));
    kani::cover!(disk.access.is_read_only(), "a read-only grant");
    kani::cover!(!disk.access.is_read_only(), "a writable grant");
    core::mem::forget(disk);
}
