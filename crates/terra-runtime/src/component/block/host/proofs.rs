//! The block host's disk gates run on a file grant whose handle is a model that records its calls;
//! terra-platform's proofs show what the handle itself admits. The blocking pool is a model that
//! runs each job at once.
use super::*;
use crate::component::block::backing::PackedDisk;
use crate::memory::proofs::any_guest_ram;
use core::pin::pin;
use core::task::{Context, Poll, Waker};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use terra_limits::MAX_GUEST_TRANSFER_BYTES;
use terra_platform::filesystem::disk::DiskHandle;
use terra_platform::guest_runs::total_len;

const READ: u8 = 1;
const WRITE: u8 = 2;
const DISCARD: u8 = 3;
const SYNC: u8 = 4;

static CALLS: AtomicUsize = AtomicUsize::new(0);
static LAST_CALL: AtomicU8 = AtomicU8::new(0);
static LAST_OFFSET: AtomicU64 = AtomicU64::new(0);
static LAST_LENGTH: AtomicU64 = AtomicU64::new(0);
static HANDLE_FAILED: AtomicBool = AtomicBool::new(false);

fn record(call: u8, offset: u64, len: u64) -> Result<(), DiskError> {
    CALLS.fetch_add(1, Ordering::Relaxed);
    LAST_CALL.store(call, Ordering::Relaxed);
    LAST_OFFSET.store(offset, Ordering::Relaxed);
    LAST_LENGTH.store(len, Ordering::Relaxed);
    if kani::any() {
        return Ok(());
    }
    HANDLE_FAILED.store(true, Ordering::Relaxed);
    Err(DiskError::Io)
}

fn read_model(_: &DiskHandle, offset: u64, guest: &[&[AtomicU8]]) -> Result<(), DiskError> {
    record(READ, offset, total_len(guest) as u64)
}

fn write_model(_: &DiskHandle, offset: u64, guest: &[&[AtomicU8]]) -> Result<(), DiskError> {
    record(WRITE, offset, total_len(guest) as u64)
}

/// Also keeps the image decoder, which no file grant reaches, out of the solver.
fn unreached_packed_read(_: &PackedDisk, _: u64, _: &[&[AtomicU8]]) -> Result<(), DiskError> {
    panic!("a file grant reads its handle")
}

fn discard_model(_: &DiskHandle, offset: u64, len: u64) -> Result<(), DiskError> {
    record(DISCARD, offset, len)
}

fn sync_model(_: &DiskHandle) -> Result<(), DiskError> {
    record(SYNC, 0, 0)
}

#[allow(unsafe_code)]
fn file_disk() -> DiskGate {
    const { assert!(AccessMode::ReadOnly as u8 == 0) };
    // SAFETY: DiskHandle holds a descriptor, an integer, an unlocked `Mutex` around a `None` box
    // and AccessMode whose zero value is `ReadOnly` (pinned above); the models never use it, and
    // harnesses forget it.
    let handle = unsafe { std::mem::zeroed::<DiskHandle>() };
    DiskGate(Arc::new(DiskGrant::File(handle)))
}

static POOL_FAILED: AtomicBool = AtomicBool::new(false);

/// The blocking pool, where a job that ran either returns its result or its join fails.
pub(super) async fn run_blocking(job: impl FnOnce() -> Result<(), DiskError>) -> Result<(), ()> {
    let result = job();
    if kani::any() {
        POOL_FAILED.store(true, Ordering::Relaxed);
        return Err(());
    }
    result.map_err(drop)
}

static UNMAPPED: AtomicBool = AtomicBool::new(false);
static MAPPED: [AtomicU8; MAX_GUEST_TRANSFER_BYTES as usize] =
    [const { AtomicU8::new(0) }; MAX_GUEST_TRANSFER_BYTES as usize];

/// Accepts or refuses arbitrarily up to the transfer limit, with all accepted bytes in one run;
/// the DMA proofs show which ranges resolve.
fn any_resolution<'a>(_: &'a GuestRam, ranges: &[GuestRange]) -> Option<Vec<&'a [AtomicU8]>> {
    let total = ranges
        .iter()
        .fold(0_u64, |total, range| total.saturating_add(range.len));
    if total > MAX_GUEST_TRANSFER_BYTES || kani::any() {
        UNMAPPED.store(true, Ordering::Relaxed);
        return None;
    }
    Some(vec![&MAPPED[..total as usize]])
}

/// Polls `future` once; the blocking pool model never suspends, so one poll completes it.
fn complete<T>(future: impl Future<Output = T>) -> T {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("one poll completes a disk gate"),
    }
}

/// The handle was called at most once, with exactly `call`, `offset` and `len`, and the request
/// succeeds only when that call did and the pool ran it.
fn assert_reaches_only(result: Result<(), ()>, call: u8, offset: u64, len: u64) {
    let calls = CALLS.load(Ordering::Relaxed);
    assert!(calls <= 1);
    if calls == 1 {
        assert!(LAST_CALL.load(Ordering::Relaxed) == call);
        assert!(LAST_OFFSET.load(Ordering::Relaxed) == offset);
        assert!(LAST_LENGTH.load(Ordering::Relaxed) == len);
    }
    let has_succeeded = calls == 1
        && !HANDLE_FAILED.load(Ordering::Relaxed)
        && !POOL_FAILED.load(Ordering::Relaxed);
    assert!(result.is_ok() == has_succeeded);
}

type Transfer<F> = fn(&DiskGate, &GuestRam, u64, Vec<GuestRange>) -> F;

/// For every disk offset and two guest ranges of any address and length, a transfer reaches the
/// grant's handle only at exactly the guest's offset and total length, and only when guest RAM
/// holds the ranges.
fn assert_transfers_reach_only_the_handle<F>(transfer: Transfer<F>, call: u8)
where
    F: Future<Output = Result<(), ()>>,
{
    let disk = file_disk();
    let ram = any_guest_ram();
    let offset: u64 = kani::any();
    let ranges: [GuestRange; 2] = core::array::from_fn(|_| GuestRange {
        offset: kani::any(),
        len: kani::any(),
    });
    let total = ranges[0].len.saturating_add(ranges[1].len);
    let result = complete(transfer(&disk, &ram, offset, ranges.to_vec()));
    let has_moved = CALLS.load(Ordering::Relaxed) == 1;
    let is_unmapped = UNMAPPED.load(Ordering::Relaxed);
    assert!(!(is_unmapped && has_moved));
    assert_reaches_only(result, call, offset, total);
    kani::cover!(result.is_ok() && total > 0, "a transfer moves");
    kani::cover!(result.is_err() && has_moved, "a transfer fails");
    kani::cover!(is_unmapped, "outside guest RAM");
    core::mem::forget((disk, ram));
}

#[kani::proof]
#[kani::unwind(4)]
#[kani::stub(GuestRam::resolve_runs, any_resolution)]
#[kani::stub(DiskHandle::read_at, read_model)]
#[kani::stub(PackedDisk::read_at, unreached_packed_read)]
fn reads_reach_the_disk_only_inside_the_grant() {
    assert_transfers_reach_only_the_handle(DiskGate::read_into_guest, READ);
}

#[kani::proof]
#[kani::unwind(4)]
#[kani::stub(GuestRam::resolve_runs, any_resolution)]
#[kani::stub(DiskHandle::write_at, write_model)]
fn writes_reach_the_disk_only_inside_the_grant() {
    assert_transfers_reach_only_the_handle(DiskGate::write_from_guest, WRITE);
}

/// A discard reaches the grant's handle at most once, as a discard at exactly the guest's offset
/// and length, for every offset and length.
#[kani::proof]
#[kani::unwind(2)]
#[kani::stub(DiskHandle::discard, discard_model)]
fn discards_reach_the_disk_only_inside_the_grant() {
    let disk = file_disk();
    let (offset, len): (u64, u64) = (kani::any(), kani::any());
    let result = complete(disk.discard(offset, len));
    assert_reaches_only(result, DISCARD, offset, len);
    kani::cover!(result.is_ok() && len > 0, "a discard succeeds");
    kani::cover!(result.is_err(), "a discard fails");
    core::mem::forget(disk);
}

/// A sync reaches the grant's handle at most once, and only as a sync.
#[kani::proof]
#[kani::unwind(2)]
#[kani::stub(DiskHandle::sync, sync_model)]
fn a_sync_reaches_the_disk_only_as_a_sync() {
    let disk = file_disk();
    let result = complete(disk.sync());
    assert_reaches_only(result, SYNC, 0, 0);
    kani::cover!(result.is_ok(), "a sync succeeds");
    kani::cover!(result.is_err(), "a sync fails");
    core::mem::forget(disk);
}
