//! `DiskHandle` and `PackedImage::read_at` are models that record their calls and results; the
//! handles and images are never used, so a handle is all zeros.
use super::*;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

const LONGEST_BUFFER: usize = 4;
const GUEST: [AtomicU8; LONGEST_BUFFER] = [const { AtomicU8::new(0) }; LONGEST_BUFFER];
const NONE: u8 = 0;
pub(crate) const READ: u8 = 1;
pub(crate) const WRITE: u8 = 2;
pub(crate) const DISCARD: u8 = 3;
pub(crate) const SYNC: u8 = 4;

pub(crate) static CALLS: AtomicUsize = AtomicUsize::new(0);
pub(crate) static LAST_CALL: AtomicU8 = AtomicU8::new(NONE);
pub(crate) static LAST_OFFSET: AtomicU64 = AtomicU64::new(0);
pub(crate) static LAST_LENGTH: AtomicU64 = AtomicU64::new(0);
pub(crate) static LAST_ERROR: AtomicU8 = AtomicU8::new(0);
pub(crate) static CAPACITY_ASKED: AtomicBool = AtomicBool::new(false);
static IMAGE_READS: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn close_model(_descriptor: &mut std::os::fd::OwnedFd) {}

fn record(call: u8, offset: u64, len: u64) -> Result<(), DiskError> {
    CALLS.fetch_add(1, Ordering::Relaxed);
    LAST_CALL.store(call, Ordering::Relaxed);
    LAST_OFFSET.store(offset, Ordering::Relaxed);
    LAST_LENGTH.store(len, Ordering::Relaxed);
    let error = kani::any_where(|choice: &u8| *choice < 4);
    LAST_ERROR.store(error, Ordering::Relaxed);
    match error {
        0 => Ok(()),
        1 => Err(DiskError::OutOfRange),
        2 => Err(DiskError::ReadOnly),
        _ => Err(DiskError::Io),
    }
}

/// The guest bytes of a transfer as two runs, split anywhere.
fn any_runs(guest: &[AtomicU8]) -> [&[AtomicU8]; 2] {
    let split = kani::any_where(|split: &usize| *split <= guest.len());
    guest.split_at(split).into()
}

pub(crate) fn handle_read_model(
    _: &DiskHandle,
    offset: u64,
    guest: &[&[AtomicU8]],
) -> Result<(), DiskError> {
    record(READ, offset, total_len(guest) as u64)
}

pub(crate) fn handle_write_model(
    _: &mut DiskHandle,
    offset: u64,
    guest: &[&[AtomicU8]],
) -> Result<(), DiskError> {
    record(WRITE, offset, total_len(guest) as u64)
}

pub(crate) fn handle_discard_model(
    _: &mut DiskHandle,
    offset: u64,
    len: u64,
) -> Result<(), DiskError> {
    record(DISCARD, offset, len)
}

pub(crate) fn handle_sync_model(_: &DiskHandle) -> Result<(), DiskError> {
    record(SYNC, 0, 0)
}

pub(crate) fn handle_capacity_model(_: &DiskHandle) -> u64 {
    CAPACITY_ASKED.store(true, Ordering::Relaxed);
    LAST_OFFSET.store(kani::any(), Ordering::Relaxed);
    LAST_OFFSET.load(Ordering::Relaxed)
}

pub(crate) fn handle_access_model(_: &DiskHandle) -> AccessMode {
    if kani::any() {
        LAST_ERROR.store(1, Ordering::Relaxed);
        AccessMode::ReadOnly
    } else {
        LAST_ERROR.store(0, Ordering::Relaxed);
        AccessMode::ReadWrite
    }
}

/// The image's lifetime is early-bound, as on `PackedImage::read_at`, so Kani accepts the stub.
pub(crate) fn image_read_model<'a>(
    _: &mut PackedImage<'a>,
    offset: u64,
    buf: &mut [u8],
) -> std::io::Result<()>
where
    'a: 'a,
{
    IMAGE_READS.fetch_add(1, Ordering::Relaxed);
    LAST_OFFSET.store(offset, Ordering::Relaxed);
    LAST_LENGTH.store(buf.len() as u64, Ordering::Relaxed);
    if kani::any() {
        Ok(())
    } else {
        Err(std::io::Error::from(std::io::ErrorKind::Other))
    }
}

fn expected(error: u8) -> Result<(), BackingError> {
    match error {
        0 => Ok(()),
        1 => Err(BackingError::OutOfRange),
        2 => Err(BackingError::ReadOnly),
        _ => Err(BackingError::Io),
    }
}

#[allow(unsafe_code)]
pub(crate) fn file_grant() -> DiskGrant {
    const { assert!(AccessMode::ReadOnly as u8 == 0) };
    // SAFETY: DiskHandle holds a descriptor, an integer and AccessMode whose zero value is
    // `ReadOnly` (pinned above); the models never use it and the closing drop is stubbed out.
    DiskGrant::File(FileDisk(unsafe { std::mem::zeroed() }))
}

fn packed_disk() -> PackedDisk {
    PackedDisk::new(PackedImage::without_blocks(kani::any()))
}

/// Every call on a file grant reaches the held handle once, with the guest's offset and length,
/// and its result reaches the caller unchanged; capacity and access are the handle's.
#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(std::os::fd::OwnedFd::drop, close_model)]
#[kani::stub(DiskHandle::read_at, handle_read_model)]
#[kani::stub(DiskHandle::write_at, handle_write_model)]
#[kani::stub(DiskHandle::discard, handle_discard_model)]
#[kani::stub(DiskHandle::sync, handle_sync_model)]
#[kani::stub(DiskHandle::capacity, handle_capacity_model)]
#[kani::stub(DiskHandle::access, handle_access_model)]
fn a_file_grant_hands_every_call_to_its_handle() {
    let mut grant = file_grant();
    let offset = kani::any();
    let guest = GUEST;
    let len = kani::any_where(|len: &usize| *len <= LONGEST_BUFFER);
    let operation = kani::any_where(|choice: &u8| *choice < 6);
    let result = match operation {
        0 => grant.read_at(offset, &any_runs(&guest[..len])),
        1 => grant.write_at(offset, &any_runs(&guest[..len])),
        2 => grant.discard(offset, len as u64),
        3 => grant.sync(),
        4 => {
            let capacity = grant.capacity();
            assert!(
                CAPACITY_ASKED.load(Ordering::Relaxed)
                    && capacity == LAST_OFFSET.load(Ordering::Relaxed)
                    && CALLS.load(Ordering::Relaxed) == 0
            );
            kani::cover!(operation == 4, "a handle's capacity comes back");
            return;
        }
        _ => {
            let access = grant.access();
            assert!(access.is_read_only() == (LAST_ERROR.load(Ordering::Relaxed) == 1));
            kani::cover!(access.is_read_only(), "a handle's access comes back");
            kani::cover!(
                access == AccessMode::ReadWrite,
                "a handle's read-write access comes back"
            );
            return;
        }
    };
    assert!(CALLS.load(Ordering::Relaxed) == 1);
    let call = [READ, WRITE, DISCARD, SYNC][usize::from(operation)];
    assert!(LAST_CALL.load(Ordering::Relaxed) == call);
    if operation < 3 {
        assert!(LAST_OFFSET.load(Ordering::Relaxed) == offset);
        assert!(LAST_LENGTH.load(Ordering::Relaxed) == len as u64);
    }
    assert!(result == expected(LAST_ERROR.load(Ordering::Relaxed)));
    assert!(IMAGE_READS.load(Ordering::Relaxed) == 0);
    kani::cover!(
        result.is_ok() && operation == 0,
        "a read reaches the handle"
    );
    kani::cover!(
        result.is_ok() && operation == 1,
        "a write reaches the handle"
    );
    kani::cover!(
        result.is_ok() && operation == 2,
        "a discard reaches the handle"
    );
    kani::cover!(
        result.is_ok() && operation == 3,
        "a sync reaches the handle"
    );
    kani::cover!(result == Err(BackingError::OutOfRange), "out of range");
    kani::cover!(result == Err(BackingError::ReadOnly), "read-only");
    kani::cover!(result == Err(BackingError::Io), "an error comes back");
}

/// The runtime's memory proofs show where decoded bytes land.
fn decoded_bytes_model(_: &[&[AtomicU8]], _: usize, bytes: &[u8]) -> usize {
    bytes.len()
}

/// A packed disk reads the image once, with the guest's offset and length, only for a range
/// `check_range` admits, and never touches a handle; a failed decode is `Io`.
#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(PackedImage::read_at, image_read_model)]
#[kani::stub(write_runs, decoded_bytes_model)]
fn a_packed_disk_reads_the_image_only_inside_capacity() {
    let disk = packed_disk();
    let offset = kani::any();
    let guest = GUEST;
    let len = kani::any_where(|len: &usize| *len <= LONGEST_BUFFER);
    let result = BlockBacking::read_at(&disk, offset, &any_runs(&guest[..len]));
    let is_inside = u128::from(offset) + len as u128 <= u128::from(disk.capacity);
    assert!(IMAGE_READS.load(Ordering::Relaxed) == usize::from(is_inside));
    if is_inside {
        assert!(LAST_OFFSET.load(Ordering::Relaxed) == offset);
        assert!(LAST_LENGTH.load(Ordering::Relaxed) == len as u64);
        assert!(result.is_ok() || result == Err(BackingError::Io));
    } else {
        assert!(result == Err(BackingError::OutOfRange));
    }
    kani::cover!(result.is_ok(), "a read reaches the image");
    kani::cover!(result == Err(BackingError::Io), "a failed decode is Io");
    kani::cover!(!is_inside, "a read past capacity is refused");
}

/// A packed disk refuses every write and discard as read-only without touching the image, for
/// every offset and length, and reports read-only access and its capacity.
#[kani::proof]
#[kani::unwind(5)]
#[kani::stub(PackedImage::read_at, image_read_model)]
fn a_packed_disk_is_read_only() {
    let mut disk = packed_disk();
    let (offset, len) = (kani::any(), kani::any());
    let guest = GUEST;
    let write_len = kani::any_where(|len: &usize| *len <= LONGEST_BUFFER);
    assert!(disk.write_at(offset, &any_runs(&guest[..write_len])) == Err(BackingError::ReadOnly));
    assert!(disk.discard(offset, len) == Err(BackingError::ReadOnly));
    assert!(disk.sync().is_ok());
    assert!(IMAGE_READS.load(Ordering::Relaxed) == 0);
    assert!(disk.access() == AccessMode::ReadOnly);
    assert!(BlockBacking::capacity(&disk) == disk.capacity);
    let mut grant = DiskGrant::Packed(disk);
    assert!(grant.write_at(offset, &any_runs(&guest[..write_len])) == Err(BackingError::ReadOnly));
    assert!(grant.discard(offset, len) == Err(BackingError::ReadOnly));
    assert!(grant.sync().is_ok());
    assert!(grant.access() == AccessMode::ReadOnly);
    kani::cover!(
        write_len > 0 && len > 0,
        "non-empty write and discard refused without touching the image"
    );
}
